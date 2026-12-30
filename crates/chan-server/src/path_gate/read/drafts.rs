//! Draft reads: the rows of the drafts list, the shape of one draft and the
//! paths a terminal is handed. Each pins its draft by name and lifetime id
//! here and reads under the pin, so a draft that is closing is told from one
//! that is gone. No pin they take leaves this module, and a draft's place
//! on disk leaves it only as a display string.
//!
//! A draft file's text, its text stream and its bytes are read under the
//! pin the request already holds, in the workspace the pin was taken in,
//! which the caller hands over beside it. The bytes leave in a
//! [`BinaryBody`], which holds that pin until its stream ends.

use std::sync::Arc;

use axum::body::Bytes;
use chan_workspace::{ChanError, DraftInspection, DraftPin, Workspace};
use serde::Serialize;

use super::binary::{BinaryBody, BinaryPlan};
use super::warnings::{workspace_warnings, WorkspaceWarning};
use super::{ReadRefused, WorkspaceReadView};
use crate::path_gate::http::files::ReadFileResult;
use crate::routes::files::{
    ndjson_bytes, resolve_range, FileIdentity, FileRoot, FileStreamEvent, RangeOutcome,
};

#[derive(Serialize)]
struct DraftListRow {
    name: String,
    primary: FileIdentity,
    has_attachments: bool,
    busy: bool,
}

/// The drafts list as its route answers it: the drafts that can be opened,
/// and the warnings of the store and of the rows that cannot.
#[derive(Serialize)]
pub(crate) struct DraftList {
    drafts: Vec<DraftListRow>,
    warnings: Vec<WorkspaceWarning>,
}

/// A file of a draft as a request names it: the draft's bare name, the
/// lifetime id the request holds for it, and the file's path under the
/// draft capability root, whose first component is that name.
#[derive(Clone, Copy)]
pub(crate) struct DraftSource<'a> {
    pub(crate) name: &'a str,
    pub(crate) id: &'a str,
    pub(crate) path: &'a str,
}

impl WorkspaceReadView {
    /// The drafts list. Each draft is pinned by the id it has when it is
    /// read and inspected under the pin; one whose pin is refused while the
    /// same lifetime is still there is a busy row, one that went meanwhile
    /// is left out, and a broken one is a warning at its place in the store.
    /// A store the preflight refuses answers its warnings and no draft.
    /// Blocking. It runs the view's final check.
    pub(crate) fn draft_rows(&self) -> Result<DraftList, ReadRefused<ChanError>> {
        let outcome = list_drafts_sync(&self.pinned);
        self.settle(outcome)
    }

    /// The shape of the draft `source` names: the draft is pinned by its
    /// name and id, a stale or retired id being refused, `source.path` is
    /// checked to be a file of that lifetime, and the draft is inspected
    /// under the pin. Blocking. It runs the view's final check.
    pub(crate) fn inspect_draft_source(
        &self,
        source: DraftSource<'_>,
    ) -> Result<DraftInspection, ReadRefused<ChanError>> {
        let outcome = inspect_pinned(&self.pinned, source);
        self.settle(outcome)
    }

    /// The absolute path of each of `sources` for a terminal on this
    /// machine, in their order, as display strings. Each draft is pinned by
    /// its name and id, its file is checked to be a regular file of that
    /// lifetime, and the pin is let go before the next. The first source
    /// that is refused is the read's error. Blocking. It runs the view's
    /// final check.
    pub(crate) fn draft_terminal_paths(
        &self,
        sources: &[DraftSource<'_>],
    ) -> Result<Vec<String>, ReadRefused<ChanError>> {
        let outcome = terminal_paths(&self.pinned, sources);
        self.settle(outcome)
    }
}

fn inspect_pinned(
    workspace: &Arc<Workspace>,
    source: DraftSource<'_>,
) -> Result<DraftInspection, ChanError> {
    // Held to the end, so the draft cannot close while it is checked and
    // inspected.
    let _pin = workspace.pin_draft(source.name, source.id)?;
    workspace
        .draft_files()?
        .check_file(source.path, source.id)?;
    workspace.inspect_draft(source.name)
}

fn terminal_paths(
    workspace: &Arc<Workspace>,
    sources: &[DraftSource<'_>],
) -> Result<Vec<String>, ChanError> {
    let mut paths = Vec::with_capacity(sources.len());
    for source in sources {
        let pin = workspace.pin_draft(source.name, source.id)?;
        let absolute = workspace
            .draft_files()?
            .terminal_path(source.path, pin.id())?;
        paths.push(absolute.to_string_lossy().into_owned());
    }
    Ok(paths)
}

fn list_drafts_sync(
    workspace: &Arc<chan_workspace::Workspace>,
) -> Result<DraftList, chan_workspace::ChanError> {
    let mut warnings = workspace_warnings(workspace);
    if warnings
        .iter()
        .any(|warning| warning.kind == "draft_preflight_failed")
    {
        return Ok(DraftList {
            drafts: Vec::new(),
            warnings,
        });
    }
    let mut drafts = Vec::new();
    for draft in workspace.list_drafts()? {
        if warnings.iter().any(|warning| {
            warning.kind == "broken_draft"
                && warning.draft_name.as_deref() == Some(draft.name.as_str())
        }) {
            continue;
        }
        let id = match workspace.draft_id(&draft.name) {
            Ok(id) => id,
            Err(chan_workspace::ChanError::NotFound(_)) => continue,
            Err(error) => {
                warnings.push(broken_row_warning(&draft, error)?);
                continue;
            }
        };
        // Held until the row is read, so the draft cannot close under its
        // inspection.
        let _pin = match workspace.pin_draft(&draft.name, &id) {
            Ok(pin) => pin,
            Err(
                chan_workspace::ChanError::StaleDraft { .. }
                | chan_workspace::ChanError::BusyDraft { .. },
            ) => {
                // A row can disappear or be replaced after enumeration.
                // Only the same still-present lifetime can be closing.
                match workspace.draft_id(&draft.name) {
                    Ok(current) if current == id => {
                        drafts.push(busy_draft_row(workspace, &draft, id));
                    }
                    Ok(_) | Err(chan_workspace::ChanError::NotFound(_)) => {}
                    Err(error) => warnings.push(broken_row_warning(&draft, error)?),
                }
                continue;
            }
            Err(chan_workspace::ChanError::NotFound(_)) => continue,
            Err(error) => {
                warnings.push(broken_row_warning(&draft, error)?);
                continue;
            }
        };
        let info = match workspace.inspect_draft(&draft.name) {
            Ok(info) => info,
            Err(chan_workspace::ChanError::NotFound(_)) => continue,
            Err(error) => {
                warnings.push(draft_row_warning(
                    &draft,
                    "broken_draft",
                    error.to_string(),
                    Some(FileIdentity::draft(draft.name.clone(), id)),
                ));
                continue;
            }
        };
        drafts.push(DraftListRow {
            primary: FileIdentity::draft(format!("{}/{}", draft.name, info.primary_path), id),
            name: draft.name,
            has_attachments: info.has_attachments,
            busy: false,
        });
    }
    Ok(DraftList { drafts, warnings })
}

fn busy_draft_row(
    workspace: &chan_workspace::Workspace,
    draft: &chan_workspace::DraftRef,
    id: String,
) -> DraftListRow {
    // Inspection is a read and takes no draft permit. If the closing
    // lifecycle has already moved the files, the bare-name source still
    // carries the lifetime the client needs to keep its tab alive.
    let (path, has_attachments) = match workspace.inspect_draft(&draft.name) {
        Ok(info) => (
            format!("{}/{}", draft.name, info.primary_path),
            info.has_attachments,
        ),
        Err(_) => (draft.name.clone(), false),
    };
    DraftListRow {
        name: draft.name.clone(),
        primary: FileIdentity::draft(path, id),
        has_attachments,
        busy: true,
    }
}

/// Classify a failed read of one row. A broken draft is that draft's own
/// fault and becomes its warning, named by its bare-name source so the
/// client can discard it. Any other error is the workspace's, such as a
/// missing or unreachable root, and fails the list as a whole.
fn broken_row_warning(
    draft: &chan_workspace::DraftRef,
    error: chan_workspace::ChanError,
) -> Result<WorkspaceWarning, chan_workspace::ChanError> {
    match error {
        chan_workspace::ChanError::DraftBroken { .. } => Ok(draft_row_warning(
            draft,
            "broken_draft",
            error.to_string(),
            Some(FileIdentity {
                root: FileRoot::Draft,
                path: draft.name.clone(),
                draft_id: None,
            }),
        )),
        error => Err(error),
    }
}

fn draft_row_warning(
    draft: &chan_workspace::DraftRef,
    kind: &'static str,
    message: String,
    source: Option<FileIdentity>,
) -> WorkspaceWarning {
    WorkspaceWarning {
        kind,
        path: draft.abs.to_string_lossy().into_owned(),
        message,
        source,
        draft_name: Some(draft.name.clone()),
    }
}

/// The text of the draft file at `path` for the editor, read under `pin`
/// in `workspace`, the workspace the pin was taken in: its content and
/// stat, `Binary` for a file that is not editable text and `TooLarge` past
/// the editor's limit. Blocking.
pub(in crate::path_gate) fn read_draft_text(
    workspace: &Workspace,
    pin: &DraftPin,
    path: &str,
) -> chan_workspace::Result<ReadFileResult> {
    let files = workspace.draft_files()?;
    match chan_workspace::fs_ops::classify(path) {
        chan_workspace::fs_ops::FileClass::Image | chan_workspace::fs_ops::FileClass::Pdf => {
            return Ok(ReadFileResult::Binary);
        }
        chan_workspace::fs_ops::FileClass::Other if !files.sniff_is_text(path, pin.id()) => {
            return Ok(ReadFileResult::Binary);
        }
        _ => {}
    }
    let stat = files.stat(path, pin.id())?;
    if stat.size > chan_workspace::TEXT_WRITE_LIMIT {
        return Ok(ReadFileResult::TooLarge {
            size: stat.size,
            limit: chan_workspace::TEXT_WRITE_LIMIT,
        });
    }
    match files.read_text_with_stat(path, pin.id()) {
        Ok((content, stat)) => Ok(ReadFileResult::Text {
            content,
            mtime: stat.mtime,
            mtime_ns: stat.mtime_ns,
            authority: None,
            writable: files.ensure_writable(path, pin.id()).is_ok(),
            path_class: None,
        }),
        Err(chan_workspace::ChanError::NotEditableText(_)) => Ok(ReadFileResult::Binary),
        Err(error) => Err(error),
    }
}

/// The text of the draft file at `path` as NDJSON frames (its metadata,
/// the chunks, the end), each handed to `emit`, read under `pin` in
/// `workspace`, the workspace the pin was taken in. Blocking.
pub(in crate::path_gate) fn stream_draft_text<F>(
    workspace: &Workspace,
    pin: &DraftPin,
    path: &str,
    mut emit: F,
) -> chan_workspace::Result<()>
where
    F: FnMut(Bytes) -> bool,
{
    let files = workspace.draft_files()?;
    let mut encode_error = None;
    files.read_text_with_stat_chunked(
        path,
        pin.id(),
        chan_workspace::TEXT_READ_CHUNK_SIZE,
        |event| {
            let event = match event {
                chan_workspace::TextReadEvent::Meta(stat) => FileStreamEvent::Meta {
                    path,
                    size: stat.size,
                    mtime: stat.mtime,
                    mtime_ns: stat.mtime_ns.map(|ns| ns.to_string()),
                    authority_version: None,
                    authority_epoch: None,
                    disk_conflicted: false,
                    conflict_disk_mtime_ns: None,
                    conflict_disk_side: None,
                    path_class: None,
                    writable: files.ensure_writable(path, pin.id()).is_ok(),
                    max_editable_bytes: chan_workspace::TEXT_WRITE_LIMIT,
                },
                chan_workspace::TextReadEvent::Chunk(content) => FileStreamEvent::Chunk {
                    content,
                    bytes: content.len(),
                },
                chan_workspace::TextReadEvent::Done => FileStreamEvent::Done,
            };
            match ndjson_bytes(&event) {
                Ok(bytes) => emit(bytes),
                Err(error) => {
                    encode_error = Some(chan_workspace::ChanError::Io(format!(
                        "failed to encode draft stream event: {error}"
                    )));
                    false
                }
            }
        },
    )?;
    encode_error.map_or(Ok(()), Err)
}

/// The bytes of the draft file at `path`, the whole of it or the range
/// `range_header` asks for, read in `workspace`, the workspace `pin` was
/// taken in, under `pin`, which the body holds until its stream ends.
/// Blocking.
pub(in crate::path_gate) fn draft_binary_body(
    workspace: &Workspace,
    pin: DraftPin,
    path: &str,
    range_header: Option<&str>,
) -> chan_workspace::Result<BinaryBody> {
    let files = workspace.draft_files()?;
    let stat = files.stat(path, pin.id())?;
    let outcome = if stat.is_dir {
        RangeOutcome::Full
    } else {
        resolve_range(range_header, stat.size)
    };
    let plan = match outcome {
        RangeOutcome::Full => files
            .read_bytes_bounded(path, pin.id())
            .map(BinaryPlan::Full),
        RangeOutcome::Slice { start, len } => files
            .read_bytes_bounded_slice(path, pin.id(), start, len)
            .map(|reader| {
                if reader.slice().1 == 0 {
                    BinaryPlan::Unsatisfiable(reader.stat().clone())
                } else {
                    BinaryPlan::Partial(reader)
                }
            }),
        RangeOutcome::Unsatisfiable => Ok(BinaryPlan::Unsatisfiable(stat)),
    }?;
    Ok(BinaryBody::pinned(plan, pin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_broken_draft_becomes_its_rows_warning() {
        let draft = chan_workspace::DraftRef {
            name: "untitled".into(),
            abs: "/sidecar/Drafts/untitled".into(),
        };
        let broken = chan_workspace::ChanError::DraftBroken {
            name: "untitled".into(),
            message: "draft identity is unavailable".into(),
        };
        let warning = broken_row_warning(&draft, broken).unwrap();
        assert_eq!(warning.draft_name.as_deref(), Some("untitled"));
        let wire = serde_json::to_value(&warning).unwrap();
        assert_eq!(wire["kind"], "broken_draft");
        assert_eq!(wire["path"], "/sidecar/Drafts/untitled");
        assert_eq!(
            wire["source"],
            serde_json::json!({"root": "draft", "path": "untitled"})
        );

        let missing = chan_workspace::ChanError::WorkspaceRootMissing("/gone".into());
        assert!(matches!(
            broken_row_warning(&draft, missing),
            Err(chan_workspace::ChanError::WorkspaceRootMissing(_))
        ));
        let unavailable = chan_workspace::ChanError::RootUnavailable {
            path: "/stalled".into(),
            reason: "transport endpoint is not connected".into(),
        };
        assert!(matches!(
            broken_row_warning(&draft, unavailable),
            Err(chan_workspace::ChanError::RootUnavailable { .. })
        ));
    }
}
