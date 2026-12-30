//! The private names of a move in the user's tree: the hidden names its
//! record seals beside its source and its destination, the placeholder a
//! seal makes at one of them, the end of a sealed move whose entry was
//! never renamed, and the legs: the renames and links that take a sealed
//! entry to its destination, through a private name where the filesystem
//! or the move asks for one.
//!
//! A private name is one the atomic writer's own temporaries are spelled
//! as, so no listing shows it. What a move leaves at one is its own only by
//! proof: a placeholder by the handle that made it, or by the whole number
//! the move's record witnesses it by. Nothing here infers ownership from a
//! name, a mode or a length, and an entry that is not proved the move's is
//! never unlinked.
//!
//! A leg never replaces and never unlinks an entry at a destination, and
//! every rename, link and unlink it makes is followed by the sync of the
//! folder it changed (on Unix: elsewhere a folder's sync does nothing)
//! before the next step that depends on it. It answers
//! that the move is not published only on what it then finds at the
//! move's names, looked at through the two folders its own calls acted
//! through: an error of a call decides nothing by itself.

use std::ffi::OsStr;
use std::io;

use cap_std::fs::Dir;

use crate::error::{ChanError, Result};
use crate::file_identity::{EntryKind3, FileNumber};
use crate::fs_ops;
use crate::move_intent::{MoveIntent, MoveStore, Standing};
use crate::no_replace;
#[cfg(unix)]
use crate::no_replace::{Detaching, MoveError, Refusal};
use crate::rooted_fs::{EntryObservation, RootedFs, Unproved};
use crate::sidecar_store::Outcome;
use crate::MoveLeg;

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

/// Unlink the name `at` while it holds `link`, the whole number and the
/// kind of an entry its caller also found at another name, one it linked
/// there itself or one it found at both names: that entry keeps its other
/// name. `Ok(true)`: the name was unlinked.
/// `Ok(false)`: the name already held nothing. A name that holds an entry
/// of another number or of another kind is an error of kind
/// `AlreadyExists`, and that entry is left; so is a look or an unlink that
/// fails, a folder's among them. The look and the unlink are two calls;
/// nothing is synced.
#[cfg(unix)]
fn remove_link(at: &NameAt<'_>, link: (FileNumber, EntryKind3)) -> io::Result<bool> {
    match look_named(at)? {
        None => Ok(false),
        Some(held) if held == link => {
            at.parent.remove_file(at.leaf())?;
            Ok(true)
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "the private name {} holds an entry that is not the one found at its other name",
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
    let reached = move_point!(fs.root(), folder, PlaceholderRemoveSync);
    gone_after_sync(reached, fs, folder, parent, names)
}

/// [`names_gone`] for a sync named to the test observers by another point:
/// `reached` is what that point answered, an error being the sync's
/// failure.
fn gone_after_sync(
    reached: io::Result<()>,
    fs: &RootedFs,
    folder: &str,
    parent: &Dir,
    names: &[&str],
) -> Result<()> {
    let context = || format!("syncing the folder that held private names of a move, {folder:?}");
    reached.map_err(|error| ChanError::io_with_context(error, context()))?;
    fs_ops::sync_dir_observed(parent).map_err(|error| sync_failed(error, context()))?;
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

/// The two visible names of a move, each in its opened folder: the source
/// and the destination, with the handle of the folder that holds each and
/// each name's root-relative path. The two handles are of the directories
/// the move's record seals, and every rename, link, unlink and sync of a
/// leg goes through them. Neither is a handle of the entry moved or of
/// anything under it.
pub(crate) struct LegEnds<'a> {
    pub(crate) from: NameAt<'a>,
    pub(crate) to: NameAt<'a>,
}

impl<'a> LegEnds<'a> {
    /// The name at `rel` in the source's folder.
    fn beside_source(&self, rel: &'a str) -> NameAt<'a> {
        NameAt {
            fs: self.from.fs,
            parent: self.from.parent,
            rel,
        }
    }

    /// The name at `rel` in the destination's folder.
    fn beside_destination(&self, rel: &'a str) -> NameAt<'a> {
        NameAt {
            fs: self.to.fs,
            parent: self.to.parent,
            rel,
        }
    }
}

/// What a move's record seals of its entry and of its private names: the
/// entry's whole number, whether it is a folder, whether the move changes
/// only the stored case of its name, and each private name as its
/// root-relative path, the private name and the spare each with the whole
/// number of the placeholder the record witnesses there; and whether a leg
/// given them was taken.
pub(crate) struct SealedNames<'a> {
    pub(crate) entry: FileNumber,
    pub(crate) folder: bool,
    pub(crate) case_only: bool,
    /// The private name, in the source's folder.
    pub(crate) private: Option<(&'a str, Option<FileNumber>)>,
    /// The probe name, in the destination's folder.
    pub(crate) probe: Option<&'a str>,
    /// The spare, in the source's folder.
    pub(crate) spare: Option<(&'a str, Option<FileNumber>)>,
    /// Set by a leg where it is taken ([`MoveLeg`]): a leg that answers
    /// without it has taken no entry to a private name.
    pub(crate) taken: std::cell::Cell<bool>,
}

/// Why a leg did not publish its move.
pub(crate) enum LegFault {
    /// Nothing of the move stands but its record and what its seal made:
    /// a look made after the last step, through the folders' handles,
    /// found the entry at its source, or another program's entry there
    /// that this call never took or put back, and every private name
    /// holding nothing or what the record seals there.
    Unpublished(ChanError),
    /// Anything else: the entry may be at its destination or under a
    /// private name, or a look could not say.
    Uncertain(ChanError),
    /// The filesystem has no rename that refuses an existing name, and the
    /// move changes the stored case of a regular file's name: nothing was
    /// moved, and the move goes by its spare.
    #[cfg(unix)]
    NeedsSpare,
}

/// What a look at a name answers ([`look_named`]).
type Held = Option<(FileNumber, EntryKind3)>;

/// Where a closing look finds the entry of a move.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stands {
    /// At the source's name.
    Source,
    /// The source's name holds another entry, and the destination's does
    /// not hold the move's.
    Other,
    /// At the destination's name.
    Destination,
    /// At neither name.
    Nowhere,
}

/// What a closing look found: where the entry stands, and whether every
/// private name holds nothing or what the record seals there.
struct Closing {
    stands: Stands,
    clean: bool,
}

/// Whether `held` is the placeholder a record witnesses as `witness`.
fn is_placeholder(held: Held, witness: Option<FileNumber>) -> bool {
    matches!(
        (held, witness),
        (Some((number, EntryKind3::File)), Some(witness)) if number == witness
    )
}

/// The answer of a step that failed with `error` and left the move
/// uncertain.
fn uncertain(error: io::Error, doing: impl std::fmt::Display) -> LegFault {
    LegFault::Uncertain(ChanError::io_with_context(error, doing))
}

/// The error of a rename or a link to the destination that was refused: a
/// taken destination is named, any other error is the call's own.
fn refused(error: io::Error, ends: &LegEnds<'_>) -> ChanError {
    if error.kind() == io::ErrorKind::AlreadyExists {
        return ChanError::PathAlreadyExists(ends.to.rel.to_string());
    }
    let context = format!("moving {} to {}", ends.from.rel, ends.to.rel);
    ChanError::io_with_context(error, context)
}

/// The refusal of a filesystem that has neither a rename that refuses an
/// existing name nor a way around it for this entry.
fn unsupported(ends: &LegEnds<'_>) -> ChanError {
    ChanError::NoReplaceUnsupported {
        path: ends.to.fs.root().join(ends.to.rel),
    }
}

/// Sync `parent`, the folder at the root-relative path `folder` (on Unix:
/// elsewhere this does nothing), once `reached`, the point named for the
/// sync, answered: its error is the sync's failure. Either error names
/// the folder.
fn synced(reached: io::Result<()>, parent: &Dir, folder: &str) -> Result<()> {
    let context = || format!("syncing the folder {folder:?} of a move");
    reached.map_err(|error| ChanError::io_with_context(error, context()))?;
    fs_ops::sync_dir_observed(parent).map_err(|error| sync_failed(error, context()))
}

/// `error`, the failure of a folder's sync, with `context` put before its
/// message as [`ChanError::io_with_context`] puts it: a missing path stays
/// [`ChanError::NotFound`], any other I/O failure [`ChanError::Io`], and
/// any other error is answered as it is.
fn sync_failed(error: ChanError, context: impl std::fmt::Display) -> ChanError {
    match error {
        ChanError::NotFound(message) => ChanError::NotFound(format!("{context}: {message}")),
        ChanError::Io(message) => ChanError::Io(format!("{context}: {message}")),
        other => other,
    }
}

/// Rename the entry at `from` to the name `to` by a call that refuses an
/// existing name: a folder by [`no_replace::move_dir_between`], anything
/// else by [`no_replace::rename_native`]. `Ok(false)`: the filesystem has
/// no such rename for a file, and nothing was done.
fn rename_no_replace(from: &NameAt<'_>, to: &NameAt<'_>, folder: bool) -> io::Result<bool> {
    let (from_leaf, to_leaf) = (OsStr::new(from.leaf()), OsStr::new(to.leaf()));
    if folder {
        no_replace::move_dir_between(from.parent, from_leaf, to.parent, to_leaf).map(|()| true)
    } else {
        no_replace::rename_native(from.parent, from_leaf, to.parent, to_leaf)
    }
}

/// Restore a private entry without replacing a visible one. Only a
/// refused rename can send the caller looking for a different name.
/// A failed sync may already have left the entry at its new name.
pub(crate) fn restore_private(
    from: &NameAt<'_>,
    to: &NameAt<'_>,
    folder: bool,
    _beside: bool,
    number: FileNumber,
) -> Result<bool> {
    let error =
        |err| ChanError::io_with_context(err, format!("restoring {} at {}", from.rel, to.rel));
    let kind = if folder {
        EntryKind3::Directory
    } else {
        EntryKind3::File
    };
    #[cfg(any(test, feature = "test-hooks"))]
    let sync_point = {
        use crate::move_hooks::Point;
        let (publish, sync) = if _beside {
            (Point::BesidePublish, Point::BesidePublishSync)
        } else {
            (Point::RestoreSource, Point::RestoreSourceSync)
        };
        crate::move_hooks::reach_at(from.fs.root(), to.rel, publish).map_err(error)?;
        sync
    };
    if look_named(from).map_err(error)? != Some((number, kind)) {
        return Err(ChanError::Io(format!(
            "{} no longer holds the moved entry",
            from.rel
        )));
    }
    if folder || cfg!(not(unix)) {
        match rename_no_replace(from, to, folder) {
            Ok(true) => {}
            Ok(false) => {
                return Err(ChanError::Io(format!(
                    "cannot restore {} by rename",
                    from.rel
                )))
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(err) => return Err(error(err)),
        }
    } else {
        #[cfg(unix)]
        match no_replace::link_private(
            from.parent,
            OsStr::new(from.leaf()),
            to.parent,
            OsStr::new(to.leaf()),
        ) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(err) => return Err(error(err)),
        }
    }
    let parent = folder_of(to.rel);
    #[cfg(any(test, feature = "test-hooks"))]
    let reached = crate::move_hooks::reach_at(from.fs.root(), parent, sync_point);
    #[cfg(not(any(test, feature = "test-hooks")))]
    let reached = Ok(());
    synced(reached, to.parent, parent)?;
    if look_named(to).map_err(error)? != Some((number, kind)) {
        return Err(ChanError::Io(format!(
            "the restored entry is missing at {}",
            to.rel
        )));
    }
    Ok(true)
}

/// The closing look of a leg: what the move's names hold now, each looked
/// at through the handle of the folder the leg's own calls acted through,
/// so that the answer is of what this call did whatever became of the
/// paths since.
///
/// Two names that both hold the entry are one name under two spellings
/// where the move changes only the stored case of the name, on a volume
/// that holds the two equal: a look by name cannot tell which is stored,
/// so the listing is asked, by an observation of each path
/// ([`RootedFs::observe_entry`]). For any other move they are two names of
/// one entry, and the look cannot say.
fn close(ends: &LegEnds<'_>, sealed: &SealedNames<'_>) -> Result<Closing> {
    let looked = |at: &NameAt<'_>| {
        look_named(at).map_err(|error| {
            let context = format!("looking at {} after a step of its move", at.rel);
            ChanError::io_with_context(error, context)
        })
    };
    let is_entry = |held: Held| held.map(|(number, _)| number == sealed.entry);
    let source = is_entry(looked(&ends.from)?);
    let destination = is_entry(looked(&ends.to)?);
    let stands = match (source, destination) {
        (Some(true), Some(true)) if sealed.case_only => spelled(ends, sealed)?,
        (Some(true), Some(true)) => {
            return Err(ChanError::Io(format!(
                "{} and {} both hold the entry of the move",
                ends.from.rel, ends.to.rel
            )))
        }
        (_, Some(true)) => Stands::Destination,
        (Some(true), _) => Stands::Source,
        (Some(false), _) => Stands::Other,
        (None, _) => Stands::Nowhere,
    };
    let mut clean = true;
    for (rel, witness) in [sealed.private, sealed.spare].into_iter().flatten() {
        let held = looked(&ends.beside_source(rel))?;
        clean &= held.is_none() || is_placeholder(held, witness);
    }
    if let Some(rel) = sealed.probe {
        // A link of the source the record names, while the source has its
        // name.
        let held = looked(&ends.beside_destination(rel))?;
        let linked = stands == Stands::Source
            && matches!(held, Some((number, EntryKind3::File)) if number == sealed.entry);
        clean &= held.is_none() || linked;
    }
    Ok(Closing { stands, clean })
}

/// Under which of its two spellings the entry of a change of case is
/// listed, where a look by name finds it under both: the source's path
/// observed as found is the source, the destination's the destination, and
/// neither is an error.
fn spelled(ends: &LegEnds<'_>, sealed: &SealedNames<'_>) -> Result<Stands> {
    let listed = |rel: &str| match ends.from.fs.observe_entry(rel, sealed.folder) {
        EntryObservation::Found(number) => Ok(number == sealed.entry),
        EntryObservation::Unproved(_) => Ok(false),
        EntryObservation::Unobserved(error) => Err(error),
    };
    if listed(ends.from.rel)? {
        return Ok(Stands::Source);
    }
    if listed(ends.to.rel)? {
        return Ok(Stands::Destination);
    }
    Err(ChanError::Io(format!(
        "the entry of the move of {} is listed under neither of its spellings",
        ends.from.rel
    )))
}

/// What a leg that stopped with `error` answers, by what its closing look
/// found: the move is not published only where the entry is at its source
/// or another program's entry is, which is then the write conflict
/// whatever `error` says, and every private name is clean. Anything else,
/// a look that failed included, is uncertain.
fn fault(closing: Result<Closing>, error: ChanError) -> LegFault {
    match closing {
        Ok(Closing {
            stands: Stands::Source,
            clean: true,
        }) => LegFault::Unpublished(error),
        Ok(Closing {
            stands: Stands::Other,
            clean: true,
        }) => LegFault::Unpublished(ChanError::WriteConflict {
            current_mtime_ns: None,
        }),
        Ok(_) | Err(_) => LegFault::Uncertain(error),
    }
}

/// [`fault`] of a closing look made now.
fn refuse(ends: &LegEnds<'_>, sealed: &SealedNames<'_>, error: ChanError) -> LegFault {
    fault(close(ends, sealed), error)
}

/// The looks every leg begins with, nothing having moved: the source's
/// path is observed holding the sealed entry, the destination's path is
/// observed holding nothing (or, for a change of case, listed only in the
/// source's spelling), and each private name holds what the record seals
/// there: the private name its witnessed placeholder or nothing, the probe
/// name nothing, the spare its witnessed placeholder. A source that is not
/// the sealed entry is the write conflict and a destination that holds an
/// entry is named, each only where a closing look agrees; an observation
/// or a look that cannot be made is uncertain.
fn revalidate(ends: &LegEnds<'_>, sealed: &SealedNames<'_>) -> std::result::Result<(), LegFault> {
    let fs = ends.from.fs;
    let mut refusal = match fs.observe_entry(ends.from.rel, sealed.folder) {
        EntryObservation::Found(number) if number == sealed.entry => None,
        EntryObservation::Found(_) | EntryObservation::Unproved(_) => {
            Some(ChanError::WriteConflict {
                current_mtime_ns: None,
            })
        }
        EntryObservation::Unobserved(error) => return Err(LegFault::Uncertain(error)),
    };
    if refusal.is_none() {
        refusal = match fs.observe_entry(ends.to.rel, sealed.folder) {
            EntryObservation::Unproved(Unproved::Absent) => None,
            EntryObservation::Unproved(Unproved::Spelling) if sealed.case_only => None,
            EntryObservation::Found(_) | EntryObservation::Unproved(_) => {
                Some(ChanError::PathAlreadyExists(ends.to.rel.to_string()))
            }
            EntryObservation::Unobserved(error) => return Err(LegFault::Uncertain(error)),
        };
    }
    if refusal.is_none() {
        refusal = private_names_amiss(ends, sealed)?;
    }
    match refusal {
        None => Ok(()),
        Some(error) => Err(refuse(ends, sealed, error)),
    }
}

/// The error of a private name `rel` found not holding what the record of
/// its move seals there before the leg's step that needs it.
fn amiss(rel: &str) -> ChanError {
    ChanError::Io(format!(
        "the private name {rel} does not hold what the record of its move seals there"
    ))
}

/// The first private name of a move that does not hold what its record
/// seals there before a leg begins, as the error that names it; `None`
/// where each does.
fn private_names_amiss(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
) -> std::result::Result<Option<ChanError>, LegFault> {
    let looked = |at: &NameAt<'_>| {
        look_named(at)
            .map_err(|error| uncertain(error, format!("looking at the private name {}", at.rel)))
    };
    if let Some((rel, witness)) = sealed.private {
        let held = looked(&ends.beside_source(rel))?;
        let stands = match witness {
            Some(_) => is_placeholder(held, witness),
            None => held.is_none(),
        };
        if !stands {
            return Ok(Some(amiss(rel)));
        }
    }
    if let Some(rel) = sealed.probe {
        if looked(&ends.beside_destination(rel))?.is_some() {
            return Ok(Some(amiss(rel)));
        }
    }
    if let Some((rel, witness)) = sealed.spare {
        if !is_placeholder(looked(&ends.beside_source(rel))?, witness) {
            return Ok(Some(amiss(rel)));
        }
    }
    Ok(None)
}

/// The destination's path observed holding the sealed entry: the proof
/// that a rename or a link landed, by the entry's exact spelling in the
/// root's volume. Anything else is uncertain.
fn arrived(ends: &LegEnds<'_>, sealed: &SealedNames<'_>) -> std::result::Result<(), LegFault> {
    match ends.to.fs.observe_entry(ends.to.rel, sealed.folder) {
        EntryObservation::Found(number) if number == sealed.entry => Ok(()),
        EntryObservation::Found(_) | EntryObservation::Unproved(_) => {
            Err(LegFault::Uncertain(ChanError::Io(format!(
                "the destination {} is not observed holding the entry moved from {}",
                ends.to.rel, ends.from.rel
            ))))
        }
        EntryObservation::Unobserved(error) => Err(LegFault::Uncertain(error)),
    }
}

/// The steps that follow a rename that took the entry from its source to
/// its destination: the source's folder is synced, the destination's
/// folder is synced, the destination is observed holding the sealed entry
/// ([`arrived`]) and the source's name is looked at and holds nothing. A
/// step that fails leaves the move uncertain.
fn landed(ends: &LegEnds<'_>, sealed: &SealedNames<'_>) -> std::result::Result<(), LegFault> {
    let root = ends.from.fs.root();
    let (source_folder, destination_folder) = (folder_of(ends.from.rel), folder_of(ends.to.rel));
    let reached = move_point!(root, source_folder, NativeSourceSync);
    synced(reached, ends.from.parent, source_folder).map_err(LegFault::Uncertain)?;
    let reached = move_point!(root, destination_folder, NativeDestSync);
    synced(reached, ends.to.parent, destination_folder).map_err(LegFault::Uncertain)?;
    arrived(ends, sealed)?;
    match look_named(&ends.from) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(LegFault::Uncertain(ChanError::Io(format!(
            "the source {} holds an entry after its move landed",
            ends.from.rel
        )))),
        Err(error) => Err(uncertain(
            error,
            format!("looking at the source {} after its move", ends.from.rel),
        )),
    }
}

/// Reach the end of a publication and answer its leg.
fn published(ends: &LegEnds<'_>, leg: MoveLeg) -> std::result::Result<MoveLeg, LegFault> {
    move_point!(ends.from.fs.root(), ends.from.rel, Published).map_err(|error| {
        let doing = format!("ending the publication of the move of {}", ends.from.rel);
        uncertain(error, doing)
    })?;
    Ok(leg)
}

/// Publish a sealed move of a folder, or of a file off Unix, that is no
/// change of case: one rename from the source to the destination.
///
/// After the looks every leg begins with ([`revalidate`]), the entry is
/// renamed by a call that refuses an existing destination: a folder by
/// [`no_replace::move_dir_between`], which takes no entry to a private
/// name, a file by [`no_replace::rename_native`]. An error of the rename
/// decides nothing: a closing look does. A rename found to have landed
/// goes on; a filesystem with no such rename for a file, and any rename
/// that moved nothing, is the move not published where the look agrees.
/// Then the source's folder is synced and the destination's folder is
/// synced (on Unix: elsewhere a folder's sync does nothing), the
/// destination is observed holding the sealed entry and the
/// source's name is looked at and holds nothing; a failure of any of
/// these, and an entry at the destination that is not the sealed one, is
/// uncertain. No private name is used, and no handle of the moved entry or
/// of anything under it is open at the rename.
pub(crate) fn publish_entry(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
) -> std::result::Result<MoveLeg, LegFault> {
    revalidate(ends, sealed)?;
    let (root, from) = (ends.from.fs.root(), ends.from.rel);
    sealed.taken.set(true);
    let renamed = move_point!(root, from, LegTaken(crate::MoveLeg::Native))
        .and_then(|()| move_point!(root, from, NativeRename))
        .and_then(|()| rename_no_replace(&ends.from, &ends.to, sealed.folder));
    match renamed {
        Ok(true) => {}
        Ok(false) => return Err(refuse(ends, sealed, unsupported(ends))),
        Err(error) => {
            let closing = close(ends, sealed);
            let there = matches!(&closing, Ok(found) if found.stands == Stands::Destination);
            if !there {
                return Err(fault(closing, refused(error, ends)));
            }
        }
    }
    landed(ends, sealed)?;
    published(ends, MoveLeg::Native)
}

/// Publish a sealed move that changes only the stored case of its entry's
/// name: two renames, through the private name in the entry's folder.
///
/// After the looks every leg begins with ([`revalidate`]):
///
/// 1. The entry is renamed from its source spelling to the private name,
///    which holds nothing, by a call that refuses an existing name. For a
///    regular file on Unix a filesystem with no such rename is
///    [`LegFault::NeedsSpare`], nothing moved. An error decides nothing:
///    the sealed entry found at the private name goes on, a private name
///    that holds nothing lets a closing look answer, and any other entry
///    there is uncertain, with nothing put back.
/// 2. The folder is synced (on Unix: elsewhere a folder's sync does
///    nothing) and the private name must hold the sealed entry. On a
///    failure whatever the private name holds is put back.
/// 3. The entry is renamed from the private name to its destination
///    spelling, by a call that refuses an existing name. On a refusal the
///    entry is put back, and a taken spelling is named.
/// 4. The folder is synced (on Unix), and the destination's path is observed
///    holding the sealed entry while the source's path is observed listing
///    it no longer: the listing holds the new spelling byte for byte.
/// 5. For a regular file on Unix the spare's placeholder, which was not
///    used, is unlinked while its name still holds it, and the folder is
///    synced.
///
/// A put-back is one rename of the private name back to the source
/// spelling by a call that refuses an existing name, the folder's sync (on
/// Unix), and a look that finds the source's name holding what the private
/// name held and the private name holding nothing; only then, and where a
/// closing look agrees, is the move not published. Every other failure is
/// uncertain.
pub(crate) fn publish_case_only(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
) -> std::result::Result<MoveLeg, LegFault> {
    revalidate(ends, sealed)?;
    let fs = ends.from.fs;
    let (root, from, to) = (fs.root(), ends.from.rel, ends.to.rel);
    let Some((private, _)) = sealed.private else {
        return Err(LegFault::Uncertain(ChanError::Io(format!(
            "the move of {from} seals no private name to change its case through"
        ))));
    };
    let private = ends.beside_source(private);
    let (source_folder, destination_folder) = (folder_of(from), folder_of(to));

    let first = move_point!(root, from, CaseFirstLeg)
        .and_then(|()| rename_no_replace(&ends.from, &private, sealed.folder));
    #[cfg(unix)]
    if matches!(first, Ok(false)) && !sealed.folder {
        return Err(LegFault::NeedsSpare);
    }
    sealed.taken.set(true);
    let taken = move_point!(root, from, LegTaken(crate::MoveLeg::CaseOnly));
    match first {
        Ok(true) => {}
        Ok(false) => return Err(refuse(ends, sealed, unsupported(ends))),
        // The sealed entry at the private name was taken there by the
        // rename, whatever it answered: the next step judges it.
        Err(error) => match look_named(&private) {
            Ok(Some((number, _))) if number == sealed.entry => {}
            Ok(None) => return Err(refuse(ends, sealed, refused(error, ends))),
            Ok(Some(_)) => {
                return Err(LegFault::Uncertain(ChanError::Io(format!(
                "the private name {} holds another entry after {from} was renamed to it: {error}",
                private.rel
            ))))
            }
            Err(looked) => {
                let doing = format!("looking at the private name {}", private.rel);
                return Err(uncertain(looked, doing));
            }
        },
    }
    let at_private = taken
        .map_err(|error| {
            ChanError::io_with_context(error, format!("changing the case of {from} by two renames"))
        })
        .and_then(|()| {
            let reached = move_point!(root, source_folder, CaseFirstSync);
            synced(reached, ends.from.parent, source_folder)
        })
        .and_then(|()| match look_named(&private) {
            Ok(Some((number, _))) if number == sealed.entry => Ok(()),
            Ok(_) => Err(ChanError::WriteConflict {
                current_mtime_ns: None,
            }),
            Err(error) => {
                let doing = format!("looking at the private name {}", private.rel);
                Err(ChanError::io_with_context(error, doing))
            }
        });
    if let Err(error) = at_private {
        return Err(restore_case(ends, sealed, &private, error));
    }

    let second = move_point!(root, to, CaseSecondLeg)
        .and_then(|()| rename_no_replace(&private, &ends.to, sealed.folder));
    match second {
        Ok(true) => {}
        Ok(false) => return Err(restore_case(ends, sealed, &private, unsupported(ends))),
        Err(error) => return Err(restore_case(ends, sealed, &private, refused(error, ends))),
    }
    let reached = move_point!(root, destination_folder, CaseSecondSync);
    synced(reached, ends.to.parent, destination_folder).map_err(LegFault::Uncertain)?;
    arrived(ends, sealed)?;
    match fs.observe_entry(from, sealed.folder) {
        EntryObservation::Unproved(Unproved::Absent | Unproved::Spelling) => {}
        EntryObservation::Found(_) | EntryObservation::Unproved(_) => {
            return Err(LegFault::Uncertain(ChanError::Io(format!(
                "the source spelling {from} is still listed after its change of case"
            ))))
        }
        EntryObservation::Unobserved(error) => return Err(LegFault::Uncertain(error)),
    }
    #[cfg(unix)]
    if let Some((spare, Some(witness))) = sealed.spare {
        let spare = ends.beside_source(spare);
        let removed =
            move_point!(root, spare.rel, SpareRemove).and_then(|()| remove_own(&spare, witness));
        if let Err(error) = removed {
            return Err(uncertain(
                error,
                format!("removing the spare {}", spare.rel),
            ));
        }
        let reached = move_point!(root, source_folder, SpareRemoveSync);
        gone_after_sync(reached, fs, source_folder, ends.from.parent, &[spare.rel])
            .map_err(LegFault::Uncertain)?;
    }
    published(ends, MoveLeg::CaseOnly)
}

/// Put back what the private name `private` holds at the source's
/// spelling, for a change of case that stopped with `error` after its
/// first rename, and answer the leg: one rename by a call that refuses an
/// existing name, the folder's sync (on Unix), and a look that finds the
/// source's name holding what the private name held and the private name
/// holding nothing. Only then does a closing look answer, the move not
/// published with `error` for the sealed entry and with the write conflict
/// for another program's entry this call had taken. A private name that
/// holds nothing has nothing to put back, and nothing makes the source's
/// state durable in this call: that is uncertain too. Every failure is
/// uncertain, the entry left where it is.
fn restore_case(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
    private: &NameAt<'_>,
    error: ChanError,
) -> LegFault {
    let (root, from) = (ends.from.fs.root(), ends.from.rel);
    let source_folder = folder_of(from);
    let (taken, kind) = match look_named(private) {
        Ok(Some(held)) => held,
        Ok(None) => {
            return LegFault::Uncertain(ChanError::Io(format!(
                "the private name {} holds nothing to put back at {from}: {error}",
                private.rel
            )))
        }
        Err(looked) => {
            return uncertain(
                looked,
                format!("looking at the private name {}", private.rel),
            )
        }
    };
    let back = move_point!(root, from, RestoreSource)
        .and_then(|()| rename_no_replace(private, &ends.from, kind == EntryKind3::Directory));
    match back {
        Ok(true) => {}
        Ok(false) => return LegFault::Uncertain(unsupported(ends)),
        Err(unmoved) => return uncertain(unmoved, format!("putting the entry back at {from}")),
    }
    let reached = move_point!(root, source_folder, RestoreSourceSync);
    if let Err(unsynced) = synced(reached, ends.from.parent, source_folder) {
        return LegFault::Uncertain(unsynced);
    }
    match put_back(ends, private, taken) {
        Ok(true) => refuse(ends, sealed, error),
        Ok(false) => LegFault::Uncertain(ChanError::Io(format!(
            "the entry put back at {from} is not found there"
        ))),
        Err(looked) => uncertain(looked, format!("looking at {from} after it was put back")),
    }
}

/// Whether the source's name holds the entry numbered `taken` and the
/// private name `private` holds nothing: what a put-back must leave.
fn put_back(ends: &LegEnds<'_>, private: &NameAt<'_>, taken: FileNumber) -> io::Result<bool> {
    let restored = matches!(look_named(&ends.from)?, Some((number, _)) if number == taken);
    Ok(restored && look_named(private)?.is_none())
}

/// Publish a sealed move of a regular file on Unix.
///
/// After the looks every leg begins with ([`revalidate`]), a move that is
/// no change of case tries one rename from the source to the destination
/// by the platform's call that refuses an existing destination
/// ([`no_replace::rename_native`]). An error of it decides nothing: a
/// closing look does, and a rename found to have landed goes on. After the
/// rename the source's folder is synced, the destination's folder is
/// synced, the destination is observed holding the sealed entry and the
/// source's name holding nothing; then the placeholder at the private name
/// is unlinked while its name still holds the file the record witnesses,
/// and the source's folder is synced. A failure after the rename is
/// uncertain.
///
/// Where the filesystem has no such rename, and for a change of case whose
/// record took its spare as its private name, the move goes by links,
/// each step followed by its folder's sync:
///
/// 1. The source is linked to the probe name in the destination's folder,
///    which must then hold the sealed entry, and the probe name is
///    unlinked while it still holds it: a link the filesystem refuses is
///    found while the source still has its name. A probe name found
///    holding a link of whatever the source's name holds now is unlinked
///    before a closing look answers; any other entry there is left.
/// 2. The private name and the source are looked at again, and the source
///    is renamed onto the placeholder at the private name, which must then
///    hold the sealed entry. Another entry found there took the source's
///    name before the rename: it is put back, whatever the sync answered.
/// 3. The entry is linked from the private name to the destination by a
///    call that refuses an existing name, and the destination is observed
///    holding it. A refused link puts the entry back at its source.
/// 4. The private name is unlinked while it still holds the sealed entry.
///
/// A put-back is one link of the private name to the source's name by a
/// call that refuses an existing name, the source's folder synced, the
/// source's name looked at, the private name unlinked while it holds what
/// was put back, and the folder synced and looked at again. A destination
/// that holds an entry is never replaced or unlinked, and once the source
/// was renamed onto the private name the move is not published only where
/// the source's name holds again what that rename took.
#[cfg(unix)]
pub(crate) fn publish_file(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
) -> std::result::Result<MoveLeg, LegFault> {
    revalidate(ends, sealed)?;
    if sealed.case_only {
        return link_leg(ends, sealed);
    }
    let (root, from) = (ends.from.fs.root(), ends.from.rel);
    let renamed = move_point!(root, from, NativeRename)
        .and_then(|()| rename_no_replace(&ends.from, &ends.to, false));
    match renamed {
        Ok(true) => {}
        Ok(false) => return link_leg(ends, sealed),
        Err(error) => {
            let closing = close(ends, sealed);
            let there = matches!(&closing, Ok(found) if found.stands == Stands::Destination);
            if !there {
                return Err(fault(closing, refused(error, ends)));
            }
        }
    }
    sealed.taken.set(true);
    move_point!(root, from, LegTaken(crate::MoveLeg::Native))
        .map_err(|error| uncertain(error, format!("moving {from} by one rename")))?;
    landed(ends, sealed)?;
    if let Some((private, Some(witness))) = sealed.private {
        let private = ends.beside_source(private);
        let removed = move_point!(root, private.rel, PlaceholderRemove)
            .and_then(|()| remove_own(&private, witness));
        if let Err(error) = removed {
            return Err(uncertain(
                error,
                format!("removing the placeholder {}", private.rel),
            ));
        }
        let source_folder = folder_of(from);
        names_gone(
            ends.from.fs,
            source_folder,
            ends.from.parent,
            &[private.rel],
        )
        .map_err(LegFault::Uncertain)?;
    }
    published(ends, MoveLeg::Native)
}

/// Why the steps of a link leg before its last link stopped.
#[cfg(unix)]
enum Stop {
    /// A step failed while the source had its name: a closing look
    /// answers.
    Before(ChanError),
    /// The probe was linked and not proved: a link of what the source's
    /// name holds is unlinked from the probe name before a closing look
    /// answers ([`unprobed`]).
    Probe(ChanError),
    /// The source was renamed onto the private name, and the leg's answer
    /// is made.
    After(LegFault),
}

/// The link leg of [`publish_file`]: the probe, the detach, the link to
/// the destination and the removal of the private name.
#[cfg(unix)]
fn link_leg(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
) -> std::result::Result<MoveLeg, LegFault> {
    let fs = ends.from.fs;
    let (root, from, to) = (fs.root(), ends.from.rel, ends.to.rel);
    let (Some((private, Some(witness))), Some(probe)) = (sealed.private, sealed.probe) else {
        return Err(LegFault::Uncertain(ChanError::Io(format!(
            "the move of {from} seals no witnessed private name and probe name to go by"
        ))));
    };
    let private = ends.beside_source(private);
    let probe = ends.beside_destination(probe);
    let (source_folder, destination_folder) = (folder_of(from), folder_of(to));

    sealed.taken.set(true);
    let begun = move_point!(root, from, LegTaken(crate::MoveLeg::Link))
        .and_then(|()| move_point!(root, probe.rel, ProbeLink));
    if let Err(error) = begun {
        let error = ChanError::io_with_context(error, format!("linking {from} to its probe name"));
        return Err(refuse(ends, sealed, error));
    }
    let (mut stop, mut renaming) = (None, false);
    let mut between = |at: Detaching| {
        let stopped = match at {
            Detaching::ProbeLinked => probe_linked(ends, sealed, &probe),
            Detaching::ProbeRemoved => probe_removed(ends, sealed, &private, witness),
            Detaching::Detached => detached(ends, sealed, &private),
        };
        match stopped {
            None => {
                // The rename onto the private name is issued next.
                renaming |= matches!(at, Detaching::ProbeRemoved);
                Ok(())
            }
            Some(why) => {
                stop = Some(why);
                Err(io::Error::other("a step of the move stopped it"))
            }
        }
    };
    let taken = no_replace::detach_planned(
        ends.from.parent,
        OsStr::new(ends.from.leaf()),
        ends.to.parent,
        OsStr::new(private.leaf()),
        OsStr::new(probe.leaf()),
        &mut between,
    );
    if let Err(refusal) = taken {
        return Err(match stop {
            Some(Stop::After(answer)) => answer,
            Some(Stop::Before(error)) => refuse(ends, sealed, error),
            Some(Stop::Probe(error)) => unprobed(ends, sealed, &probe, error),
            None if renaming => {
                unrenamed(ends, sealed, &private, witness, link_refused(refusal, ends))
            }
            None => refuse(ends, sealed, link_refused(refusal, ends)),
        });
    }

    let linked = move_point!(root, to, LinkDest).and_then(|()| {
        no_replace::link_private(
            ends.from.parent,
            OsStr::new(private.leaf()),
            ends.to.parent,
            OsStr::new(ends.to.leaf()),
        )
    });
    if let Err(error) = linked {
        let refusal = refused(error, ends);
        let entry = (sealed.entry, EntryKind3::File);
        return Err(restore_linked(ends, sealed, &private, entry, refusal));
    }
    let reached = move_point!(root, destination_folder, LinkDestSync);
    synced(reached, ends.to.parent, destination_folder).map_err(LegFault::Uncertain)?;
    arrived(ends, sealed)?;
    let removed = move_point!(root, private.rel, PrivateRemove)
        .and_then(|()| remove_own(&private, sealed.entry));
    if let Err(error) = removed {
        return Err(uncertain(
            error,
            format!("removing the private name {}", private.rel),
        ));
    }
    let reached = move_point!(root, source_folder, PrivateRemoveSync);
    gone_after_sync(reached, fs, source_folder, ends.from.parent, &[private.rel])
        .map_err(LegFault::Uncertain)?;
    published(ends, MoveLeg::Link)
}

/// The error of a detach whose own call refused: a filesystem that cannot
/// link the file, or the error of the call that failed.
#[cfg(unix)]
fn link_refused(refusal: MoveError, ends: &LegEnds<'_>) -> ChanError {
    match refusal.refusal {
        Refusal::Unsupported => unsupported(ends),
        other => {
            let context = format!("taking {} to its private name", ends.from.rel);
            ChanError::io_with_context(other.into_io(), context)
        }
    }
}

/// After the probe's link: the destination's folder is synced and the
/// probe name must hold the sealed entry as a regular file; then it is
/// unlinked while it still holds that entry ([`remove_own`]). A probe
/// name that holds anything else by then is left, and stops the leg.
#[cfg(unix)]
fn probe_linked(ends: &LegEnds<'_>, sealed: &SealedNames<'_>, probe: &NameAt<'_>) -> Option<Stop> {
    let root = ends.from.fs.root();
    let folder = folder_of(ends.to.rel);
    let reached = move_point!(root, folder, ProbeLinkSync);
    let proved = synced(reached, ends.to.parent, folder).and_then(|()| match look_named(probe) {
        Ok(Some((number, EntryKind3::File))) if number == sealed.entry => Ok(()),
        Ok(_) => Err(ChanError::Io(format!(
            "the probe name {} does not hold a link of {}",
            probe.rel, ends.from.rel
        ))),
        Err(error) => {
            let doing = format!("looking at the probe name {}", probe.rel);
            Err(ChanError::io_with_context(error, doing))
        }
    });
    if let Err(error) = proved {
        return Some(Stop::Probe(error));
    }
    let removed =
        move_point!(root, probe.rel, ProbeRemove).and_then(|()| remove_own(probe, sealed.entry));
    removed.err().map(|error| {
        let doing = format!("removing the probe name {}", probe.rel);
        Stop::Before(ChanError::io_with_context(error, doing))
    })
}

/// After the probe's removal: the destination's folder is synced, the
/// private name must still hold its placeholder and the source's name the
/// sealed entry, and the detach is named. A private name that does not
/// hold its placeholder is named as the looks every leg begins with name
/// it; a source that does not hold the sealed entry is the write conflict.
#[cfg(unix)]
fn probe_removed(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
    private: &NameAt<'_>,
    witness: FileNumber,
) -> Option<Stop> {
    let (root, from) = (ends.from.fs.root(), ends.from.rel);
    let folder = folder_of(ends.to.rel);
    let reached = move_point!(root, folder, ProbeRemoveSync);
    if let Err(error) = synced(reached, ends.to.parent, folder) {
        return Some(Stop::Before(error));
    }
    let stand = || -> io::Result<Option<ChanError>> {
        if !is_placeholder(look_named(private)?, Some(witness)) {
            return Ok(Some(amiss(private.rel)));
        }
        let source = look_named(&ends.from)?;
        let holds = matches!(source, Some((number, EntryKind3::File)) if number == sealed.entry);
        Ok((!holds).then_some(ChanError::WriteConflict {
            current_mtime_ns: None,
        }))
    };
    match stand() {
        Ok(None) => {}
        Ok(Some(error)) => return Some(Stop::Before(error)),
        Err(error) => {
            let doing = format!("looking at {from} and its private name before its rename");
            return Some(Stop::Before(ChanError::io_with_context(error, doing)));
        }
    }
    let reached = move_point!(root, from, Detach);
    reached.err().map(|error| {
        let doing = format!("renaming {from} onto its private name");
        Stop::Before(ChanError::io_with_context(error, doing))
    })
}

/// After the source was renamed onto the private name: the source's
/// folder is synced, and whatever that sync answered the private name is
/// looked at. The sealed entry there goes on where the sync succeeded and
/// is uncertain where it failed; another entry took the source's name
/// before the rename and is put back ([`restore_linked`]); nothing there
/// is uncertain.
#[cfg(unix)]
fn detached(ends: &LegEnds<'_>, sealed: &SealedNames<'_>, private: &NameAt<'_>) -> Option<Stop> {
    let root = ends.from.fs.root();
    let folder = folder_of(ends.from.rel);
    let reached = move_point!(root, folder, DetachSync);
    let sync = synced(reached, ends.from.parent, folder);
    let answer = match look_named(private) {
        Ok(Some((number, _))) if number == sealed.entry => {
            return sync
                .err()
                .map(|error| Stop::After(LegFault::Uncertain(error)));
        }
        Ok(Some(other)) => restore_linked(ends, sealed, private, other, swapped()),
        Ok(None) => LegFault::Uncertain(ChanError::Io(format!(
            "the private name {} holds nothing after {} was renamed onto it",
            private.rel, ends.from.rel
        ))),
        Err(error) => uncertain(
            error,
            format!("looking at the private name {}", private.rel),
        ),
    };
    Some(Stop::After(answer))
}

/// The error of a leg that took another program's entry from the source's
/// name and gave it back.
#[cfg(unix)]
fn swapped() -> ChanError {
    ChanError::WriteConflict {
        current_mtime_ns: None,
    }
}

/// The answer of a detach whose rename onto the private name was issued
/// and failed with `error`, where no step of the leg stopped it: the
/// private name is looked at first, then the source's name. An entry at
/// the private name that is neither the placeholder the record witnesses
/// nor the sealed one, while the source's name holds nothing, was taken
/// from the source's name by the rename before it failed, and is put back
/// ([`restore_linked`]). Anything else, a look that fails included, is a
/// closing look's to answer.
#[cfg(unix)]
fn unrenamed(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
    private: &NameAt<'_>,
    witness: FileNumber,
    error: ChanError,
) -> LegFault {
    let taken = look_named(private).and_then(|held| match held {
        Some((number, kind)) if number != witness && number != sealed.entry => {
            Ok(look_named(&ends.from)?.is_none().then_some((number, kind)))
        }
        _ => Ok(None),
    });
    match taken {
        Ok(Some(taken)) => restore_linked(ends, sealed, private, taken, swapped()),
        Ok(None) | Err(_) => refuse(ends, sealed, error),
    }
}

/// Put back at the source's name the entry `taken`, by its whole number
/// and its kind, that the private name `private` holds, and answer the
/// leg: the sealed entry, after its link to the destination was refused
/// with `error`, or another program's entry that the rename onto the
/// private name took from the source's name, which only this call knows
/// (`error` the write conflict). One link of the private name to the
/// source's name by a call that refuses an existing name, the source's
/// folder synced, the source's name looked at and holding that entry, the
/// private name unlinked while it still holds that number and kind
/// ([`remove_link`]), and the folder synced and the private name looked at
/// again. Only that whole success lets a closing look answer that the move
/// is not published. Every failure is uncertain, the entry left where it
/// is.
#[cfg(unix)]
fn restore_linked(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
    private: &NameAt<'_>,
    taken: (FileNumber, EntryKind3),
    error: ChanError,
) -> LegFault {
    let fs = ends.from.fs;
    let (root, from) = (fs.root(), ends.from.rel);
    let folder = folder_of(from);
    let back = move_point!(root, from, RestoreSource).and_then(|()| {
        let (hidden, visible) = (OsStr::new(private.leaf()), OsStr::new(ends.from.leaf()));
        no_replace::link_private(ends.from.parent, hidden, ends.from.parent, visible)
    });
    if let Err(unlinked) = back {
        return uncertain(unlinked, format!("linking the entry back to {from}"));
    }
    let reached = move_point!(root, folder, RestoreSourceSync);
    if let Err(unsynced) = synced(reached, ends.from.parent, folder) {
        return LegFault::Uncertain(unsynced);
    }
    match look_named(&ends.from) {
        Ok(Some((held, _))) if held == taken.0 => {}
        Ok(_) => {
            return LegFault::Uncertain(ChanError::Io(format!(
                "the entry linked back to {from} is not found there"
            )))
        }
        Err(looked) => return uncertain(looked, format!("looking at {from} after its link")),
    }
    let removed =
        move_point!(root, private.rel, PrivateRemove).and_then(|()| remove_link(private, taken));
    if let Err(kept) = removed {
        return uncertain(kept, format!("removing the private name {}", private.rel));
    }
    let reached = move_point!(root, folder, PrivateRemoveSync);
    if let Err(unsynced) = gone_after_sync(reached, fs, folder, ends.from.parent, &[private.rel]) {
        return LegFault::Uncertain(unsynced);
    }
    refuse(ends, sealed, error)
}

/// End a link leg whose probe was linked and not proved, with `error`:
/// the probe name is unlinked only where it holds an entry whose number
/// the source's name holds now, looked at after the probe name, a link
/// this call made of whatever had the source's name at the link
/// ([`remove_link`] with the number and the kind found at the probe
/// name); any other occupant is left. Then the destination's folder is
/// synced. Both done, a closing look answers; anything else is uncertain.
#[cfg(unix)]
fn unprobed(
    ends: &LegEnds<'_>,
    sealed: &SealedNames<'_>,
    probe: &NameAt<'_>,
    error: ChanError,
) -> LegFault {
    let root = ends.from.fs.root();
    let folder = folder_of(ends.to.rel);
    let removed = move_point!(root, probe.rel, ProbeRemove).and_then(|()| {
        let Some(linked) = look_named(probe)? else {
            return Ok(false);
        };
        let source = look_named(&ends.from)?;
        if source.is_some_and(|(held, _)| held == linked.0) {
            return remove_link(probe, linked);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "the probe name {} holds an entry that is not a link of {}",
                probe.rel, ends.from.rel
            ),
        ))
    });
    if let Err(kept) = removed {
        return uncertain(kept, format!("removing the probe name {}", probe.rel));
    }
    let reached = move_point!(root, folder, ProbeRemoveSync);
    if let Err(unsynced) = synced(reached, ends.to.parent, folder) {
        return LegFault::Uncertain(unsynced);
    }
    refuse(ends, sealed, error)
}
