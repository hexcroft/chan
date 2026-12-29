//! The private names of a move in the user's tree: the hidden names its
//! record seals beside its source and its destination, the placeholder a
//! seal makes at one of them, and the end of a sealed move whose entry was
//! never renamed.
//!
//! A private name is one the atomic writer's own temporaries are spelled
//! as, so no listing shows it. What a move leaves at one is its own only by
//! proof: a placeholder by the handle that made it, or by the whole number
//! the move's record witnesses it by. Nothing here infers ownership from a
//! name, a mode or a length, and an entry that is not proved the move's is
//! never unlinked.

use std::ffi::OsStr;
use std::io;

use cap_std::fs::Dir;

use crate::error::{ChanError, Result};
use crate::file_identity::{EntryKind3, FileNumber};
use crate::fs_ops;
use crate::move_intent::{MoveIntent, MoveStore, Standing};
use crate::rooted_fs::RootedFs;
use crate::sidecar_store::Outcome;

/// One name in its opened folder: the root the name is under, the handle
/// of the folder that holds it, and the name's root-relative path, whose
/// last component is the name. Every number read of the name is made
/// through the root for that path ([`RootedFs::number_at`]).
pub(crate) struct NameAt<'a> {
    pub(crate) fs: &'a RootedFs,
    pub(crate) parent: &'a Dir,
    pub(crate) rel: &'a str,
}

impl NameAt<'_> {
    /// The name itself: the last component of its path.
    fn leaf(&self) -> &str {
        self.rel.rsplit('/').next().unwrap_or(self.rel)
    }
}

/// The root-relative path of the folder that holds the name at `rel`: the
/// empty string for a name in the root.
pub(crate) fn folder_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Look at the name `at` with no link followed: the whole number and the
/// kind of the entry it holds, `None` where it holds nothing. Nothing is
/// opened on Unix, and nothing is changed.
pub(crate) fn look_named(at: &NameAt<'_>) -> io::Result<Option<(FileNumber, EntryKind3)>> {
    at.fs
        .number_at(at.rel, || FileNumber::at(at.parent, OsStr::new(at.leaf())))
}

/// Unlink the name `at` while it holds the regular file numbered `expect`,
/// the one file its caller proved its own. `Ok(true)`: the file was
/// unlinked. `Ok(false)`: the name already held nothing. A name that holds
/// any other entry is an error of kind `AlreadyExists`, and that entry is
/// left; so is a look or an unlink that fails. The look and the unlink are
/// two calls; nothing is synced.
pub(crate) fn remove_own(at: &NameAt<'_>, expect: FileNumber) -> io::Result<bool> {
    match look_named(at)? {
        None => Ok(false),
        Some((number, EntryKind3::File)) if number == expect => {
            at.parent.remove_file(at.leaf())?;
            Ok(true)
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "the private name {} holds an entry that is not this move's",
                at.rel
            ),
        )),
    }
}

/// The barrier of private names a move removed from one folder, or found
/// to hold nothing there: `parent`, the folder at the root-relative path
/// `folder`, is synced (on Unix), and then each of `names`, root-relative
/// paths of names in that folder, is looked at again and must hold
/// nothing. An absence found is no more durable than one made, so the sync
/// runs whatever was unlinked, with no name given as well. A sync or a
/// look that fails is the error, and so is a name that holds an entry
/// (`ChanError::PathAlreadyExists`), which is left.
pub(crate) fn names_gone(fs: &RootedFs, folder: &str, parent: &Dir, names: &[&str]) -> Result<()> {
    move_point!(fs.root(), folder, PlaceholderRemoveSync).map_err(|error| {
        let context = format!("syncing the folder that held private names of a move, {folder:?}");
        ChanError::io_with_context(error, context)
    })?;
    fs_ops::sync_dir_observed(parent)?;
    for rel in names {
        let at = NameAt { fs, parent, rel };
        let held = look_named(&at).map_err(|error| {
            ChanError::io_with_context(error, format!("looking again at the private name {rel}"))
        })?;
        if held.is_some() {
            return Err(ChanError::PathAlreadyExists((*rel).to_string()));
        }
    }
    Ok(())
}

/// A placeholder a seal made at a private name, by the handle that made
/// it: the only proof that the file is the seal's own. While the value
/// lives the file's number is given to no other file.
#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct OwnedPlaceholder {
    handle: cap_std::fs::File,
}

#[cfg(unix)]
impl OwnedPlaceholder {
    /// The placeholder's whole number, read now from the handle that made
    /// it, as a number of the name `at` it was made at.
    pub(crate) fn number(&self, at: &NameAt<'_>) -> io::Result<FileNumber> {
        at.fs
            .number_at(at.rel, || FileNumber::of_handle(&self.handle))
    }

    /// Sync the placeholder's file, data and metadata, through its handle.
    pub(crate) fn sync(&self) -> Result<()> {
        fs_ops::sync_temp(&self.handle)
    }
}

/// Why no placeholder was made at a private name.
#[cfg(unix)]
pub(crate) enum Placeholder {
    /// The name holds an entry. It is another program's: it was not made
    /// here, and it is left as it is.
    Occupied,
    /// The create failed in any other way. Whatever the name holds was not
    /// made through a handle this caller has, and is left as an occupant
    /// is.
    Failed(io::Error),
}

/// Make the placeholder of a seal at the private name `at`: an empty file
/// with no permission bits, by a create that takes the name only while
/// nothing has it ([`fs_ops::claim_named`]), and answer the handle that
/// made it. Nothing is synced.
#[cfg(unix)]
pub(crate) fn make_placeholder(
    at: &NameAt<'_>,
) -> std::result::Result<OwnedPlaceholder, Placeholder> {
    let made = move_point!(at.fs.root(), at.rel, PlaceholderCreate)
        .and_then(|()| fs_ops::claim_named(at.parent, at.leaf()));
    match made {
        Ok(handle) => Ok(OwnedPlaceholder { handle }),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(Placeholder::Occupied),
        Err(error) => Err(Placeholder::Failed(error)),
    }
}

/// End a sealed move whose entry no rename took: remove what is left of it
/// in the tree and in the store, the record last.
///
/// With `own`, the name of a placeholder and the whole number of the file
/// its caller proved its own: the placeholder is unlinked while its name
/// still holds that file, a name that already holds nothing being left
/// ([`remove_own`]); then its folder is synced (on Unix) and the name
/// looked at again ([`names_gone`]). A name that holds another entry stops
/// here, with that entry and the record left. With no `own`, nothing in
/// the tree is touched, looked at or synced.
///
/// Then the record: `moves/<intent id>.json` is read strictly, and
/// whichever of this owner's records it holds, `open` or `unproved`, is
/// removed while the name still holds those bytes, with `moves/` synced
/// (on Unix) ([`MoveStore::remove_open`]); a name that holds nothing is
/// synced as holding nothing; any other bytes are left.
///
/// `Done`: every step was made, so nothing of the move is in the store,
/// and the placeholder given is gone, durably on Unix. Anything else:
/// the record may still be at its name. `NotDone` says nothing was removed
/// from the store.
pub(crate) fn end_sealed(
    store: &MoveStore,
    open: &MoveIntent,
    unproved: Option<&MoveIntent>,
    own: Option<(&NameAt<'_>, FileNumber)>,
) -> Outcome<()> {
    if let Some((at, number)) = own {
        let removed = move_point!(at.fs.root(), at.rel, PlaceholderRemove)
            .and_then(|()| remove_own(at, number));
        if let Err(error) = removed {
            let context = format!("removing the placeholder {}", at.rel);
            return Outcome::Unknown(ChanError::io_with_context(error, context));
        }
        if let Err(error) = names_gone(at.fs, folder_of(at.rel), at.parent, &[at.rel]) {
            return Outcome::Unknown(error);
        }
    }
    let record = match store.standing(open, unproved) {
        Ok(Standing::Absent) => open,
        Ok(Standing::Holds(record)) => record,
        Ok(Standing::Other) => {
            return Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None,
            })
        }
        Err(error) => return Outcome::NotDone(error),
    };
    store.remove_open(record)
}
