//! A folder's download archive: the preflight that sizes the tar and finds
//! an unreadable entry before a body starts, and the walk that writes it.
//! Both list through the workspace's filter, read each member through its
//! bounded reader and keep a symlink inert, its stored target read here
//! and never followed.

use chan_workspace::BoundedFileReader;

use crate::routes::files::{download_filename, join_rel};

/// Pre-flight for a directory download: confirm every file in the tree is
/// readable and return the encoded archive size before any response body
/// starts. Walks via `Workspace::list` with the same archive paths and filter as
/// `append_workspace_to_archive`, and includes headers, long-name and long-link
/// extensions, content padding, and termination blocks.
///
/// Regular files are opened through the same bounded reader as the archive
/// walk. Symlinks remain inert and contribute their header and stored target.
pub(in crate::path_gate) fn verify_readable_workspace_tree(
    workspace: &chan_workspace::Workspace,
    rel: &str,
) -> chan_workspace::Result<u64> {
    let archive_name = download_filename(rel);
    verify_readable_workspace_entry(workspace, rel, &archive_name)
        .map(|size| size.saturating_add(crate::routes::transfer::TAR_END_OF_ARCHIVE_BYTES))
}

fn verify_readable_workspace_entry(
    workspace: &chan_workspace::Workspace,
    rel: &str,
    archive_rel: &str,
) -> chan_workspace::Result<u64> {
    match workspace
        .classify_workspace_path(rel)
        .map_err(|e| name_preflight_path(rel, e))?
    {
        chan_workspace::WorkspacePath::Special(chan_workspace::PathKind::Symlink) => {
            let target = workspace
                .read_link_contents(rel)
                .map_err(|e| name_preflight_path(rel, e))?;
            Ok(crate::routes::transfer::tar_entry_encoded_size(
                std::path::Path::new(archive_rel),
                Some(&target),
                0,
            ))
        }
        chan_workspace::WorkspacePath::Directory(_) => {
            let mut encoded_bytes = crate::routes::transfer::tar_entry_encoded_size(
                std::path::Path::new(archive_rel),
                None,
                0,
            );
            for child in workspace
                .list(rel)
                .map_err(|e| name_preflight_path(rel, e))?
            {
                let child_rel = join_rel(rel.trim_matches('/'), &child.name);
                let child_archive = join_rel(archive_rel, &child.name);
                encoded_bytes = encoded_bytes.saturating_add(verify_readable_workspace_entry(
                    workspace,
                    &child_rel,
                    &child_archive,
                )?);
            }
            Ok(encoded_bytes)
        }
        _ => {
            let size = workspace
                .read_bytes_bounded(rel)
                .map_err(|e| name_preflight_path(rel, e))?
                .stat()
                .size;
            Ok(crate::routes::transfer::tar_entry_encoded_size(
                std::path::Path::new(archive_rel),
                None,
                size,
            ))
        }
    }
}

/// Name the offending path in a preflight failure. The typed refusals carry
/// their own path; a bare `Io` error is an errno with nothing in it, and a
/// download that fails has to say which entry stopped it.
pub(in crate::path_gate) fn name_preflight_path(
    rel: &str,
    error: chan_workspace::ChanError,
) -> chan_workspace::ChanError {
    match error {
        chan_workspace::ChanError::NotFound(message) => {
            chan_workspace::ChanError::NotFound(format!("cannot read {rel}: {message}"))
        }
        chan_workspace::ChanError::Io(message) => {
            chan_workspace::ChanError::Io(format!("cannot read {rel}: {message}"))
        }
        other => other,
    }
}

/// Append a workspace file, directory tree, or inert symlink to a tar builder. Generic over the writer
/// so the same walk feeds both the on-the-fly download stream (a channel-backed
/// writer) and tests (a `Vec`). Walks via `Workspace::list` to honor the
/// workspace's `.chan`/`.git` filter.
pub(in crate::path_gate) fn append_workspace_to_archive<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    workspace: &chan_workspace::Workspace,
    source_rel: &str,
    archive_rel: &str,
) -> chan_workspace::Result<()> {
    match workspace.classify_workspace_path(source_rel)? {
        chan_workspace::WorkspacePath::Special(chan_workspace::PathKind::Symlink) => {
            let target = workspace.read_link_contents(source_rel)?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder.append_link(&mut header, archive_rel, target)?;
        }
        chan_workspace::WorkspacePath::Directory(_) => {
            append_archive_dir(builder, archive_rel)?;
            for child in workspace.list(source_rel)? {
                let child_source = join_rel(source_rel.trim_matches('/'), &child.name);
                let child_archive = join_rel(archive_rel, &child.name);
                append_workspace_to_archive(builder, workspace, &child_source, &child_archive)?;
            }
        }
        _ => append_archive_file(
            builder,
            archive_rel,
            workspace.read_bytes_bounded(source_rel)?,
        )?,
    }
    Ok(())
}

fn append_archive_dir<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    archive_rel: &str,
) -> chan_workspace::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append_data(&mut header, archive_rel, std::io::empty())?;
    Ok(())
}

fn append_archive_file<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    archive_rel: &str,
    reader: BoundedFileReader,
) -> chan_workspace::Result<()> {
    let size = reader.stat().size;
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, archive_rel, BoundedReaderIo::new(reader))?;
    Ok(())
}

struct BoundedReaderIo {
    reader: BoundedFileReader,
    chunk: Vec<u8>,
    offset: usize,
}

impl BoundedReaderIo {
    fn new(reader: BoundedFileReader) -> Self {
        Self {
            reader,
            chunk: Vec::new(),
            offset: 0,
        }
    }
}

impl std::io::Read for BoundedReaderIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.offset < self.chunk.len() {
                let count = buf.len().min(self.chunk.len() - self.offset);
                buf[..count].copy_from_slice(&self.chunk[self.offset..self.offset + count]);
                self.offset += count;
                return Ok(count);
            }
            match self.reader.next() {
                Some(Ok(chunk)) => {
                    self.chunk = chunk;
                    self.offset = 0;
                }
                Some(Err(error)) => return Err(std::io::Error::other(error.to_string())),
                None => return Ok(0),
            }
        }
    }
}
