// The removal facade of `Workspace`: a delete to the trash reserved, planned
// and issued in separate calls, so a caller can take its own locks between
// them, keep the issue itself to a constant number of renames, and learn
// where the content is when a step is refused.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use cap_std::fs::Dir;

use super::Workspace;
use crate::error::{ChanError, Result};
use crate::file_identity::{dir_at, dir_node, file_at, NodeId};
use crate::fs_ops;
use crate::no_replace;
use crate::rooted_fs::{describe_cap_file_kind, move_to_free_name, FreeName, RemovalLook};
use crate::trash::{self, DeleteIntent, IntentMode, PAYLOAD, PROBE, TRASH_RETENTION_SECS};

#[path = "workspace_removal_staged.rs"]
mod staged;
#[cfg(test)]
#[path = "workspace_removal_staged_tests.rs"]
mod staged_tests;
pub(crate) use staged::replay_staged;
pub use staged::{RemovalCheck, RemovalProgress, RemovalRelease, StagedRemoval};

/// How a removal moves its source into the trash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalMode {
    /// A rename takes the source into its trash entry: the folder that holds
    /// the source and the trash are on one filesystem. A reservation in this
    /// mode is tentative until [`Workspace::plan_removal`] has proved it with
    /// a rename.
    SameDevice,
    /// The source's folder is on another device than the trash, or a rename
    /// between them was refused as crossing devices: the source has to be
    /// copied, which [`Workspace::remove_planned`] does not do and
    /// [`Workspace::stage_removal`] does.
    CrossDevice,
}

/// A removal [`Workspace::reserve_removal`] reserved: its trash entry, made
/// and marked as a delete in flight, the hidden name its source takes while
/// it moves, and how it moves. It holds no handle and does nothing when
/// dropped: a reservation dropped without
/// [`discard_removal`](Workspace::discard_removal),
/// [`remove_planned`](Workspace::remove_planned) or
/// [`stage_removal`](Workspace::stage_removal) leaves its entry for the
/// replay at the workspace's next open, which removes it.
#[derive(Debug)]
pub struct RemovalReservation {
    intent: DeleteIntent,
    tombstone: String,
    entry: PathBuf,
    proven: bool,
}

impl RemovalReservation {
    /// The trash entry's id, the one [`Workspace::trash_list`] reports for
    /// the source once it is removed.
    pub fn id(&self) -> &str {
        &self.intent.trash_id
    }

    /// How the removal moves its source: `CrossDevice` is final, and
    /// `SameDevice` is final once [`Workspace::plan_removal`] has answered.
    pub fn mode(&self) -> RemovalMode {
        match self.intent.mode {
            IntentMode::SameDevice => RemovalMode::SameDevice,
            IntentMode::CrossDevice => RemovalMode::CrossDevice,
        }
    }

    /// The source's workspace-relative path, its components joined by `/`.
    pub fn source_path(&self) -> &str {
        &self.intent.source_path
    }

    /// The hidden name the source takes while it moves, as a
    /// workspace-relative path spelled as [`source_path`](Self::source_path)
    /// is: the source's folder joined with `.chan-trash-del-<id>`, that name
    /// alone for a source at the top of the workspace. Nothing lists, walks,
    /// indexes, watches or copies an entry under it.
    pub fn tombstone_path(&self) -> &str {
        &self.tombstone
    }

    /// The last component of [`tombstone_path`](Self::tombstone_path).
    fn tombstone_leaf(&self) -> &str {
        &self.intent.tombstone
    }
}

/// What [`Workspace::plan_removal`] found of a removal's source, with nothing
/// changed: its kind and identity, the identity of the folder that holds it,
/// what the walk of a folder counted, and the deletes under a folder that
/// had not finished. [`Workspace::remove_planned`] removes the source only
/// while it is still what the plan recorded. It holds no handle.
#[derive(Clone, Debug)]
pub struct RemovalPlan {
    path: String,
    look: RemovalLook,
    size: u64,
    entries: usize,
    unread: usize,
    unsettled: Vec<String>,
}

impl RemovalPlan {
    /// The source's workspace-relative path, its components joined by `/`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the source is a folder; it is a regular file otherwise.
    pub fn is_folder(&self) -> bool {
        self.look.is_folder()
    }

    /// The bytes the trash entry records: the summed lengths of the regular
    /// files the walk of a folder found, or a file's length when the plan
    /// looked at it.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The entries the walk of a folder kept, of every kind, the folder
    /// itself included; 1 for a file.
    pub fn entry_count(&self) -> usize {
        self.entries
    }

    /// The entries the walk of a folder could not read. They are no
    /// refusal: the rename of the folder takes them with the rest, and only
    /// [`size`](Self::size) misses what is in them.
    pub fn unread(&self) -> usize {
        self.unread
    }

    /// The sources of the deletes under a folder that had not finished when
    /// the plan was made, sorted, each once, as a rename's plan names them
    /// ([`RenamePlan::unsettled`](crate::RenamePlan::unsettled)): the
    /// folder's rename would take their hidden names into the trash with it,
    /// where the replay at the workspace's next open does not look, so a
    /// caller refuses a plan with any. Empty for a file.
    pub fn unsettled(&self) -> &[String] {
        &self.unsettled
    }
}

/// A removal [`Workspace::remove_planned`] or [`Workspace::remove_staged`]
/// issued: the source, or its copy, is in its trash entry. One that crossed
/// devices also carries what the rest of it needs: the copy's manifest, the
/// verdict of each entry's last check and the files copied again. It holds
/// no handle and does nothing when dropped: one dropped before
/// [`release_leftovers`](Workspace::release_leftovers) leaves its intent
/// for the replay at the next open, which finishes it.
#[derive(Debug)]
pub struct RemovalIssued {
    trash_id: String,
    mode: RemovalMode,
    path: String,
    is_folder: bool,
    complete: bool,
    staged: Option<Box<staged::Published>>,
}

impl RemovalIssued {
    /// The trash entry's id, as [`Workspace::trash_list`] reports it.
    pub fn trash_id(&self) -> &str {
        &self.trash_id
    }

    /// How the source was moved.
    pub fn mode(&self) -> RemovalMode {
        self.mode
    }

    /// The removed source's workspace-relative path, its components joined
    /// by `/`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the removed source was a folder; it was a regular file
    /// otherwise.
    pub fn is_folder(&self) -> bool {
        self.is_folder
    }

    /// Whether the trash entry is final: listed, restorable, and owing the
    /// removal no more work. A same-device removal is complete once it
    /// answers, even where unlinking its marker or its intent failed, which
    /// is logged and left to the replay at the next open. A cross-device
    /// removal never is: its original waits under the hidden name until
    /// [`release_leftovers`](Workspace::release_leftovers) consumes it.
    pub fn is_complete(&self) -> bool {
        self.complete
    }
}

/// A removal [`Workspace::remove_planned`] or [`Workspace::remove_staged`]
/// refused, with where the content is now. Every refusal is final: the
/// reservation, or the stage, is spent.
#[derive(Debug)]
pub struct RemovalFailure {
    /// Why the removal was refused. A source that is no longer what the plan
    /// recorded, or a folder that holds it that is not, is
    /// [`ChanError::WriteConflict`] with no time.
    pub error: ChanError,
    /// Where the source's content is.
    pub content: RemovalContent,
}

impl std::fmt::Display for RemovalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for RemovalFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<RemovalFailure> for ChanError {
    fn from(failure: RemovalFailure) -> Self {
        failure.error
    }
}

/// Where a refused removal left the source's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemovalContent {
    /// At the source's own path, as it was; the trash entry is gone.
    InPlace,
    /// At this workspace-relative path beside the source's, because another
    /// entry took the source's name meanwhile; the trash entry is gone.
    MovedTo(String),
    /// Under the hidden name ([`RemovalReservation::tombstone_path`]), from
    /// where nothing could move it back. The trash entry keeps its intent,
    /// and the replay at the next open gives it a visible name.
    AtTombstone,
    /// In the trash entry, from where nothing could move it back. The entry
    /// keeps its intent, and the replay at the next open makes it an
    /// ordinary, restorable trash entry. For
    /// [`Workspace::remove_staged`] that is the copy, and the original waits
    /// under the hidden name until that replay checks it against the copy,
    /// removes what checks out and gives the rest a visible name.
    InTrashForReplay,
}

/// What [`Workspace::forget_removed`] did in each store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForgetRemoved {
    /// The graph's rows.
    pub graph: Forgot,
    /// The search index's entries.
    pub index: Forgot,
}

/// What [`Workspace::forget_removed`] did in one store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forgot {
    /// Every row of the removed path is gone.
    Done,
    /// A lock the forget needs was still held elsewhere at the deadline: the
    /// rows not yet dropped stay for the next reindex.
    Busy,
    /// The store is not open in this process, and was not opened: its rows
    /// stay for the next reindex.
    Unopened,
    /// The store refused, which is logged: its rows stay for the next
    /// reindex.
    Failed,
}

impl Workspace {
    /// Reserve the removal of `rel` to the trash ([`RemovalReservation`]),
    /// writing nothing in the workspace. In this order:
    ///
    /// - `rel` is validated (`PathEmpty`, `PathEscape`); a path any of whose
    ///   names is in the reserved namespace
    ///   ([`fs_ops::is_atomic_write_temp_name`]: a writer's temporary, or
    ///   another removal's hidden name) is `ProtectedPath` naming `rel`;
    ///   and its last name is looked at through the root without following
    ///   it: nothing there is `NotFound` (`not found: <path>`), and an entry
    ///   that is neither a regular file nor a folder `SpecialFile`, with no
    ///   trash entry made;
    /// - expired trash entries are swept ([`trash::sweep_expired`], its
    ///   errors ignored), the only sweep of any removal call, and the stages
    ///   of cross-device removals whose entry holds no intent (refused or
    ///   given up) are removed (`trash::reclaim_stages`), with no lock of
    ///   the caller's held;
    /// - the folder that holds the source is opened and its identity read;
    /// - a trash entry is made by an exclusive `create_dir`, retried with a
    ///   fresh id when another removal took the name, and the trash folder
    ///   is synced (and, where the trash folder itself had to be made, each
    ///   folder above one made, up to one that existed), so the entry's
    ///   name is durable before its intent counts for anything;
    /// - the device of the folder that holds the source is compared with the
    ///   entry's: another device makes the mode
    ///   [`CrossDevice`](RemovalMode::CrossDevice), final; the same device
    ///   makes it [`SameDevice`](RemovalMode::SameDevice), tentative until
    ///   [`plan_removal`](Self::plan_removal) proves it;
    /// - the entry's `delete-intent.json` (source, hidden name, id, mode) and
    ///   its `recover-me.txt` marker are written, each synced, so no sweep,
    ///   listing, restore or empty of any release takes the entry from here
    ///   on.
    ///
    /// From the `create_dir` until the intent and the marker have landed it
    /// holds the process's lock of trash entry births, under which the
    /// sweep, an empty trash, a purge by id and a restore read the entries
    /// they decide on, so none reclaims or restores the entry while it is
    /// still bare; it does nothing in the workspace while it holds the lock.
    /// A failure once the entry exists removes it before answering. Its cost
    /// is the sweep, the reclaim, a handful of syscalls, a folder sync and
    /// two synced writes in the trash.
    pub fn reserve_removal(&self, rel: &str) -> Result<RemovalReservation> {
        let rel_path = self.rel(rel)?;
        let source = fs_ops::rel_path_text(&rel_path);
        if rel_path
            .iter()
            .any(|name| fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()))
        {
            return Err(ChanError::ProtectedPath(source));
        }
        let meta = match self.fs.dir().symlink_metadata(&rel_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(ChanError::NotFound(format!("not found: {source}")));
            }
            Err(error) => return Err(fs_ops::map_cap_err(error, &rel_path)),
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() || !(file_type.is_dir() || file_type.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&file_type).to_string(),
                path: self.root().join(&rel_path),
            });
        }
        let _ = trash::sweep_expired(&self.paths.trash, TRASH_RETENTION_SECS);
        trash::reclaim_stages(&self.paths.trash, &trash::staging_root(&self.paths.root));
        // Read before the lock of entry births: a stalled workspace root
        // would otherwise hold every workspace's reservations behind it.
        let folder = self.source_folder(&rel_path)?;
        let _births = trash::hold_entry_births(&self.paths.trash);
        let (id, entry) = trash::reserve_entry(&self.paths.trash)?;
        let intent = DeleteIntent::new(&id, &source, IntentMode::SameDevice);
        let tombstone = fs_ops::rel_path_text(&rel_path.with_file_name(&intent.tombstone));
        let mut reservation = RemovalReservation {
            intent,
            tombstone,
            entry,
            proven: false,
        };
        if let Err(error) = mark_reserved(&mut reservation, folder) {
            if let Err(cleanup) = std::fs::remove_dir_all(&reservation.entry) {
                tracing::warn!(
                    entry = %reservation.entry.display(),
                    %cleanup,
                    "remove: a refused reservation's trash entry could not be removed"
                );
            }
            return Err(error);
        }
        Ok(reservation)
    }

    /// The identity of the folder that holds the source at `rel_path`, whose
    /// device [`reserve_removal`](Self::reserve_removal) compares with the
    /// trash entry's; `None` where a test forced every removal of this
    /// workspace across devices, which compares nothing.
    fn source_folder(&self, rel_path: &Path) -> Result<Option<NodeId>> {
        #[cfg(any(test, feature = "test-hooks"))]
        if removal_hooks::forced_cross_device(&self.paths.trash) {
            return Ok(None);
        }
        let (parent, _) = self.fs.removal_parent(rel_path)?;
        dir_node(&parent)
            .map(Some)
            .map_err(|error| fs_ops::map_cap_err(error, rel_path))
    }

    /// Give up `reservation` before its removal is issued: an empty folder
    /// left under its hidden name beside the source (a device probe) is
    /// removed by a nonrecursive `rmdir`, and then the trash entry with its
    /// intent and marker. An entry that holds anything besides its intent,
    /// its marker, a staged copy's `staged.json` and an empty `probe` folder
    /// (a moved source, or a private name the no-replace fallback left in
    /// it) is kept and logged, and the answer is still `Ok`: the replay at
    /// the next open owns it. An error is the failure to remove the entry,
    /// which the replay at the next open then removes.
    pub fn discard_removal(&self, reservation: RemovalReservation) -> Result<()> {
        if let Ok(rel_path) = self.rel(&reservation.intent.source_path) {
            if let Ok((parent, _)) = self.fs.removal_parent(&rel_path) {
                match parent.remove_dir(reservation.tombstone_leaf()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => tracing::warn!(
                        tombstone = %reservation.tombstone,
                        %error,
                        "remove: the hidden name of a discarded removal was left as it was"
                    ),
                }
            }
        }
        discard_entry(&reservation.entry)
    }

    /// Plan the removal `reservation` reserved ([`RemovalPlan`]), moving
    /// nothing of the source. The caller holds whatever keeps the source and
    /// its hidden name still, as for a rename's plan. In this order:
    ///
    /// - the source, looked at in the folder that holds it without following
    ///   it (`NotFound`, `SpecialFile` as
    ///   [`reserve_removal`](Self::reserve_removal) answers them), recorded
    ///   as [`copy_source`](Self::copy_source) records one, and that folder
    ///   by its identity;
    /// - a folder walked once, to its end, on its own filesystem, following
    ///   no link and skipping no name (`.git`, `.chan` and `.hg` included),
    ///   with `cancelled` asked before each entry (`Cancelled` on a yes):
    ///   [`RemovalPlan::size`] sums its regular files, and
    ///   [`RemovalPlan::entry_count`] and [`RemovalPlan::unread`] count;
    /// - for a folder, one listing of the trash for the deletes in it or
    ///   under it that have not finished ([`RemovalPlan::unsettled`]), with
    ///   `cancelled` asked before each trash entry (`Cancelled` on a yes), a
    ///   trash that cannot be listed being the error; the reservation's own
    ///   entry never counts, since its source is not in a folder under
    ///   itself;
    /// - while the mode is tentative, the device probe, through the handle of
    ///   the folder that holds the source: an empty folder made under the
    ///   hidden name by an exclusive `mkdir`, renamed into the trash entry
    ///   by a rename that refuses an existing name, and removed there. Its
    ///   success proves [`SameDevice`](RemovalMode::SameDevice). A rename
    ///   refused as crossing devices removes the probe where it was and turns
    ///   the mode to [`CrossDevice`](RemovalMode::CrossDevice), rewriting the
    ///   intent (synced) before answering, so the intent names the final mode
    ///   before anything of the source moves. Any other refusal removes the
    ///   probe, by nonrecursive `rmdir` only, and is the answer, the
    ///   reservation left for [`discard_removal`](Self::discard_removal).
    ///
    /// Once it has answered a plan, the mode is final. It sweeps nothing and
    /// holds no handle once it returns.
    pub fn plan_removal(
        &self,
        reservation: &mut RemovalReservation,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RemovalPlan> {
        let rel_path = self.rel(&reservation.intent.source_path)?;
        let (look, parent) = self.fs.look_removal(&rel_path)?;
        let (size, entries, unread) = if look.is_folder() {
            walk_folder(&self.root().join(&rel_path), cancelled)?
        } else {
            (look.file_len(), 1, 0)
        };
        let unsettled = if look.is_folder() {
            trash::unfinished_under(
                &self.paths.trash,
                &self.fs,
                &reservation.intent.source_path,
                cancelled,
            )?
        } else {
            Vec::new()
        };
        if !reservation.proven {
            self.prove_device(reservation, &rel_path, &parent)?;
        }
        Ok(RemovalPlan {
            path: reservation.intent.source_path.clone(),
            look,
            size,
            entries,
            unread,
            unsettled,
        })
    }

    /// The device probe of [`plan_removal`](Self::plan_removal), in the
    /// folder `parent` that holds the source at `rel_path`.
    fn prove_device(
        &self,
        reservation: &mut RemovalReservation,
        rel_path: &Path,
        parent: &Dir,
    ) -> Result<()> {
        let entry = open_entry(&reservation.entry)
            .map_err(|error| entry_error(&reservation.entry, error))?;
        let probed = self.probe(parent, OsStr::new(reservation.tombstone_leaf()), &entry);
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&self.root().join(rel_path), removal_hooks::Step::Probed);
        match probed {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::CrossesDevices => {
                let mut intent = reservation.intent.clone();
                intent.mode = IntentMode::CrossDevice;
                trash::write_intent(&reservation.entry, &intent)?;
                reservation.intent = intent;
            }
            Err(error) => {
                return Err(fs_ops::map_cap_err(
                    error,
                    &rel_path.with_file_name(reservation.tombstone_leaf()),
                ))
            }
        }
        reservation.proven = true;
        Ok(())
    }

    /// Make the empty folder `tombstone` in `parent`, rename it into the
    /// trash entry `entry` as `probe`, and remove it there. A refused rename
    /// removes it where it was.
    fn probe(&self, parent: &Dir, tombstone: &OsStr, entry: &Dir) -> std::io::Result<()> {
        parent.create_dir(tombstone)?;
        if let Err(error) = self.probe_rename(parent, tombstone, entry) {
            if let Err(cleanup) = parent.remove_dir(tombstone) {
                tracing::warn!(?tombstone, %cleanup, "remove: a device probe could not be removed");
            }
            return Err(error);
        }
        entry.remove_dir(PROBE)
    }

    /// The probe's rename, or the failure a test injected in its place.
    fn probe_rename(&self, parent: &Dir, tombstone: &OsStr, entry: &Dir) -> std::io::Result<()> {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(kind) = removal_hooks::probe_failure(&self.paths.trash) {
            return Err(std::io::Error::new(kind, "injected device probe failure"));
        }
        no_replace::move_owned(parent, Path::new(tombstone), entry, Path::new(PROBE))
    }

    /// Issue the removal `plan` planned under `reservation` ([`RemovalIssued`]),
    /// or refuse it ([`RemovalFailure`]), either way spending the
    /// reservation. A [`CrossDevice`](RemovalMode::CrossDevice) reservation
    /// is refused before anything is touched (`Io`, the content
    /// [`InPlace`](RemovalContent::InPlace), the reservation discarded), as is
    /// one that is not the plan's own. Then the checks: the root
    /// ([`ChanError::WorkspaceRootMissing`] and its kin), the folder that
    /// holds the source the folder the plan recorded, and the source what it
    /// recorded (a folder the same folder; a file the same file and still a
    /// regular file, whatever was written to it since, so it is removed with
    /// its bytes as they are), else [`ChanError::WriteConflict`] with no
    /// time. Then, through the handle of that checked folder:
    ///
    /// - a folder is renamed to its hidden name, by a rename that refuses an
    ///   existing name; the entry under that name is judged by its identity,
    ///   and another one goes back (`WriteConflict`); it is renamed into the
    ///   trash entry as its `payload`; `meta.json` is written with the plan's
    ///   size;
    /// - a file is renamed straight into the trash entry as its `payload`,
    ///   judged there (the same file, still a regular file; another entry
    ///   goes back, `WriteConflict`), and `meta.json` is written with the
    ///   length the payload has.
    ///
    /// Once `meta.json` has landed the removal has happened: the marker and
    /// then the intent are unlinked, a failure of either logged and left to
    /// the replay at the next open (a marker that stays keeps the intent, so
    /// the replay sees the entry), and the answer is complete. Its work is
    /// constant: it walks nothing, sizes nothing, sweeps nothing and leaves
    /// the graph and the index alone ([`forget_removed`](Self::forget_removed)
    /// is the caller's next step).
    ///
    /// A refusal says where the content is ([`RemovalContent`]). A check or
    /// the first rename refused moves nothing: the entry is discarded,
    /// `InPlace`. A refused move into the entry, or a judged entry that is
    /// not the source, sends what moved back to the source's name by a rename
    /// that refuses an existing one (`InPlace`), else to the first free name
    /// beside it (`MovedTo`), and the entry is discarded; where neither works
    /// the entry keeps its intent and marker, the content
    /// [`AtTombstone`](RemovalContent::AtTombstone) or
    /// [`InTrashForReplay`](RemovalContent::InTrashForReplay) for the replay.
    /// A refused `meta.json` is unlinked first, in case the write landed
    /// before it failed, and the payload goes back the same way, a folder by
    /// way of its hidden name; a payload that cannot leave the entry is
    /// `InTrashForReplay`, and a folder back under its hidden name with no
    /// name free `AtTombstone`. A folder the filesystem will not rename even
    /// within its own folder (an overlayfs lower-layer directory answers
    /// `EXDEV` there) cannot be removed this way: the first rename's error
    /// is the answer, `InPlace`.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    pub fn remove_planned(
        &self,
        plan: &RemovalPlan,
        reservation: RemovalReservation,
    ) -> std::result::Result<RemovalIssued, RemovalFailure> {
        if reservation.mode() == RemovalMode::CrossDevice {
            return Err(self.refuse(
                reservation,
                ChanError::Io("a cross-device removal is published through its stage".into()),
            ));
        }
        if !reservation.proven || plan.path != reservation.intent.source_path {
            return Err(self.refuse(
                reservation,
                ChanError::Io("the removal plan was not made for this reservation".into()),
            ));
        }
        let (parent, rel_path) = match self.check_planned(plan) {
            Ok(checked) => checked,
            Err(error) => return Err(self.refuse(reservation, error)),
        };
        // The entry's handle lives only in this block, so a refusal that
        // discards the entry does it with the handle closed: Windows does
        // not remove a directory while a handle opened without delete
        // sharing, as cap-std opens every directory, is open on it.
        let placed = {
            let entry = match open_entry(&reservation.entry) {
                Ok(entry) => entry,
                Err(error) => {
                    let error = entry_error(&reservation.entry, error);
                    return Err(self.refuse(reservation, error));
                }
            };
            #[cfg(any(test, feature = "test-hooks"))]
            removal_hooks::run(&self.root().join(&rel_path), removal_hooks::Step::Checked);
            Removal {
                parent: &parent,
                entry: &entry,
                rel_path: &rel_path,
                #[cfg(any(test, feature = "test-hooks"))]
                hook_path: self.root().join(&rel_path),
            }
            .place(plan, &reservation)
        };
        if let Err(failure) = placed {
            return Err(discard_refused(&reservation, failure));
        }
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(
            &self.root().join(&rel_path),
            removal_hooks::Step::MetaPublished,
        );
        // The intent stays while the marker does, so the replay at the next
        // open comes back to an entry that kept its marker.
        if let Err(error) = trash::clear_marker(&reservation.entry) {
            tracing::warn!(
                entry = %reservation.entry.display(),
                %error,
                "remove: the marker and the intent of a finished removal are left for the replay",
            );
        } else if let Err(error) = trash::clear_intent(&reservation.entry) {
            tracing::warn!(
                entry = %reservation.entry.display(),
                %error,
                "remove: the intent of a finished removal is left for the replay",
            );
        }
        Ok(RemovalIssued {
            trash_id: reservation.intent.trash_id,
            mode: RemovalMode::SameDevice,
            path: plan.path.clone(),
            is_folder: plan.is_folder(),
            complete: true,
            staged: None,
        })
    }

    /// The checks of [`remove_planned`](Self::remove_planned), answering the
    /// checked handle of the folder that holds the source and the source's
    /// validated path.
    fn check_planned(&self, plan: &RemovalPlan) -> Result<(Dir, PathBuf)> {
        self.fs.ensure_root_available()?;
        let rel_path = self.rel(&plan.path)?;
        let (parent, leaf) = self.fs.removal_parent(&rel_path)?;
        let folder = dir_node(&parent).map_err(|error| fs_ops::map_cap_err(error, &rel_path))?;
        if folder != plan.look.parent() {
            return Err(drifted());
        }
        if !plan
            .look
            .holds(&parent, leaf)
            .map_err(|error| fs_ops::map_cap_err(error, &rel_path))?
        {
            return Err(drifted());
        }
        Ok((parent, rel_path))
    }

    /// Refuse `reservation` with nothing of its source moved: the
    /// reservation is discarded and the content is in place.
    fn refuse(&self, reservation: RemovalReservation, error: ChanError) -> RemovalFailure {
        if let Err(discard) = self.discard_removal(reservation) {
            tracing::warn!(
                %discard,
                "remove: a refused removal's trash entry is left for the replay",
            );
        }
        RemovalFailure {
            error,
            content: RemovalContent::InPlace,
        }
    }

    /// Drop the graph's rows and the search index's entries at `rel` and
    /// under it, after its removal, waiting for no lock past `deadline`:
    /// every graph, BM25 and vector lock is tried every 10 ms until then
    /// and, still held, the store is [`Busy`](Forgot::Busy), its rows left
    /// for the next reindex. A store this process has not opened is
    /// [`Unopened`](Forgot::Unopened) and is not opened by this call.
    ///
    /// The graph drops what [`GraphView::forget_under`](crate::graph::GraphView::forget_under)
    /// drops. The index drops each path it knows that is `rel` or begins with
    /// `rel/`, read by a walk of its reader's path terms (no lock taken) that
    /// stops at `deadline` as `Busy`, then commits; between two paths it
    /// gives up once `deadline` has passed, also `Busy`, keeping what it
    /// dropped. It runs on the caller's thread, records nothing to replay, and
    /// a failure is logged and answered [`Failed`](Forgot::Failed).
    pub fn forget_removed(&self, rel: &str, deadline: Instant) -> ForgetRemoved {
        let rel = match self.rel(rel) {
            Ok(rel_path) => fs_ops::rel_path_text(&rel_path),
            Err(error) => {
                tracing::warn!(
                    %rel,
                    %error,
                    "remove: nothing to forget for a path that is not a workspace path",
                );
                return ForgetRemoved {
                    graph: Forgot::Failed,
                    index: Forgot::Failed,
                };
            }
        };
        let graph = match self.graph.get() {
            None => Forgot::Unopened,
            Some(graph) => match graph.forget_under_until(&rel, deadline) {
                Ok(true) => Forgot::Done,
                Ok(false) => Forgot::Busy,
                Err(error) => {
                    tracing::warn!(
                        %rel,
                        ?error,
                        "remove: the graph could not forget a removed path",
                    );
                    Forgot::Failed
                }
            },
        };
        let index = match self.index.get() {
            None => Forgot::Unopened,
            Some(index) => {
                let under = format!("{rel}/");
                let mut gone = std::collections::BTreeSet::new();
                let forgot = index
                    .visit_paths(
                        || Instant::now() >= deadline,
                        |path| {
                            if path == rel || path.starts_with(&under) {
                                gone.insert(path.to_owned());
                            }
                        },
                    )
                    .and_then(|visited| {
                        if visited {
                            index.forget_many_until(gone, deadline)
                        } else {
                            Ok(false)
                        }
                    })
                    .map_err(|error| error.to_string());
                match forgot {
                    Ok(true) => Forgot::Done,
                    Ok(false) => Forgot::Busy,
                    Err(error) => {
                        tracing::warn!(
                            %rel,
                            %error,
                            "remove: the index could not forget a removed path",
                        );
                        Forgot::Failed
                    }
                }
            }
        };
        ForgetRemoved { graph, index }
    }
}

/// One removal past its checks: the checked folder that holds the source,
/// the trash entry, and the source's path.
struct Removal<'a> {
    parent: &'a Dir,
    entry: &'a Dir,
    rel_path: &'a Path,
    #[cfg(any(test, feature = "test-hooks"))]
    hook_path: PathBuf,
}

impl Removal<'_> {
    /// The source's last name.
    fn leaf(&self) -> &OsStr {
        self.rel_path.file_name().unwrap_or_default()
    }

    /// Move the source into the entry ([`move_folder`](Self::move_folder),
    /// [`move_file`](Self::move_file)) and write its `meta.json`, taking the
    /// payload back where that write is refused. A refusal says where the
    /// content is and leaves the entry for the caller to discard
    /// ([`discard_refused`]) once its handle is closed.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn place(
        &self,
        plan: &RemovalPlan,
        reservation: &RemovalReservation,
    ) -> std::result::Result<(), RemovalFailure> {
        let size = if plan.is_folder() {
            self.move_folder(plan, reservation)?
        } else {
            self.move_file(plan)?
        };
        let Err(error) = trash::write_meta(&reservation.entry, &plan.path, size, plan.is_folder())
        else {
            return Ok(());
        };
        // A write that answers an error can have landed: a meta.json beside
        // no payload would read as a finished delete.
        if let Err(unlink) = trash::clear_meta(&reservation.entry) {
            tracing::warn!(
                entry = %reservation.entry.display(),
                %unlink,
                "remove: the meta.json of a refused removal could not be unlinked",
            );
        }
        let content = self.payload_back(plan, reservation);
        Err(RemovalFailure { error, content })
    }

    /// Move a folder into the entry by way of its hidden name, judging it
    /// there, and answer the size its `meta.json` records. Both renames take
    /// names only this removal owns ([`no_replace::move_owned`]).
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn move_folder(
        &self,
        plan: &RemovalPlan,
        reservation: &RemovalReservation,
    ) -> std::result::Result<u64, RemovalFailure> {
        let tombstone = Path::new(reservation.tombstone_leaf());
        if let Err(error) =
            no_replace::move_owned(self.parent, Path::new(self.leaf()), self.parent, tombstone)
        {
            return Err(RemovalFailure {
                error: self.refused(error),
                content: RemovalContent::InPlace,
            });
        }
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&self.hook_path, removal_hooks::Step::Tombstoned);
        let judged = dir_at(self.parent, tombstone.as_os_str());
        if !matches!(judged, Ok(Some(node)) if node == plan.look.node()) {
            let content = self.back(self.parent, tombstone, RemovalContent::AtTombstone);
            return Err(RemovalFailure {
                error: drifted(),
                content,
            });
        }
        if let Err(error) =
            no_replace::move_owned(self.parent, tombstone, self.entry, Path::new(PAYLOAD))
        {
            let content = self.back(self.parent, tombstone, RemovalContent::AtTombstone);
            return Err(RemovalFailure {
                error: self.refused(error),
                content,
            });
        }
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&self.hook_path, removal_hooks::Step::PayloadPlaced);
        Ok(plan.size)
    }

    /// Move a file straight into the entry, judging it there, and answer the
    /// size its `meta.json` records: the length the payload has. The rename
    /// takes a name only this removal owns ([`no_replace::move_owned`]), so
    /// an interrupted one leaves the file at its name or as the payload.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn move_file(&self, plan: &RemovalPlan) -> std::result::Result<u64, RemovalFailure> {
        if let Err(error) = no_replace::move_owned(
            self.parent,
            Path::new(self.leaf()),
            self.entry,
            Path::new(PAYLOAD),
        ) {
            return Err(RemovalFailure {
                error: self.refused(error),
                content: RemovalContent::InPlace,
            });
        }
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&self.hook_path, removal_hooks::Step::PayloadPlaced);
        match file_at(self.entry, OsStr::new(PAYLOAD)) {
            Ok(Some(file)) if file.node() == plan.look.node() => Ok(file.len()),
            _ => {
                let content = self.back(
                    self.entry,
                    Path::new(PAYLOAD),
                    RemovalContent::InTrashForReplay,
                );
                Err(RemovalFailure {
                    error: drifted(),
                    content,
                })
            }
        }
    }

    /// Send the payload of a removal whose `meta.json` was refused back: a
    /// folder by way of its hidden name, a file straight to the source's
    /// folder.
    fn payload_back(&self, plan: &RemovalPlan, reservation: &RemovalReservation) -> RemovalContent {
        if !plan.is_folder() {
            return self.back(
                self.entry,
                Path::new(PAYLOAD),
                RemovalContent::InTrashForReplay,
            );
        }
        let tombstone = Path::new(reservation.tombstone_leaf());
        match no_replace::move_between(self.entry, Path::new(PAYLOAD), self.parent, tombstone) {
            Ok(()) => self.back(self.parent, tombstone, RemovalContent::AtTombstone),
            Err(error) => {
                tracing::error!(
                    payload = %reservation.entry.join(PAYLOAD).display(),
                    error = %error.refusal.into_io(),
                    "remove: a removed folder could not leave its trash entry, kept for the replay"
                );
                RemovalContent::InTrashForReplay
            }
        }
    }

    /// Give the entry `from` in `from_dir` the source's name, else the first
    /// free name beside it, answering where it went; where neither works it
    /// stays, which `stays` names.
    fn back(&self, from_dir: &Dir, from: &Path, stays: RemovalContent) -> RemovalContent {
        match move_to_free_name(from_dir, from, self.parent, self.leaf()) {
            Ok(placed) => self.placed(placed),
            Err(error) => {
                tracing::error!(
                    source = %self.rel_path.display(),
                    from = %from.display(),
                    %error,
                    "remove: a refused removal could not put its source back, kept for the replay"
                );
                stays
            }
        }
    }

    /// What a [`move_to_free_name`] that placed the source answers.
    fn placed(&self, placed: FreeName) -> RemovalContent {
        match placed {
            FreeName::AtName => RemovalContent::InPlace,
            FreeName::Beside(leaf) => {
                RemovalContent::MovedTo(fs_ops::rel_path_text(&self.rel_path.with_file_name(leaf)))
            }
        }
    }

    /// The error of a refused move of the source.
    fn refused(&self, error: std::io::Error) -> ChanError {
        fs_ops::map_cap_err(error, self.rel_path)
    }
}

/// The refusal `failure` of the removal `reservation` reserved, its trash
/// entry discarded unless the content is left there, or under the hidden
/// name, for the replay. The caller has closed every handle on the entry:
/// Windows does not remove a directory while a handle opened without delete
/// sharing, as cap-std opens every directory, is open on it.
fn discard_refused(reservation: &RemovalReservation, failure: RemovalFailure) -> RemovalFailure {
    match failure.content {
        RemovalContent::AtTombstone | RemovalContent::InTrashForReplay => {}
        RemovalContent::InPlace | RemovalContent::MovedTo(_) => {
            if let Err(discard) = discard_entry(&reservation.entry) {
                tracing::warn!(
                    %discard,
                    "remove: a refused removal's trash entry is left for the replay",
                );
            }
        }
    }
    failure
}

/// The write conflict with no time that a source, or the folder that holds
/// it, no longer what the plan recorded answers.
fn drifted() -> ChanError {
    ChanError::WriteConflict {
        current_mtime_ns: None,
    }
}

/// Decide `reservation`'s mode by device, `folder` being the identity of the
/// folder that holds its source (`None`: across devices, as a test forced),
/// and write its intent and marker ([`Workspace::reserve_removal`]). It
/// touches only the trash entry, under the caller's lock of entry births,
/// and closes the entry's handle before it answers.
fn mark_reserved(reservation: &mut RemovalReservation, folder: Option<NodeId>) -> Result<()> {
    let cross = match folder {
        None => true,
        Some(folder) => {
            let entry = open_entry(&reservation.entry)
                .map_err(|error| entry_error(&reservation.entry, error))?;
            !folder.same_device(
                &dir_node(&entry).map_err(|error| entry_error(&reservation.entry, error))?,
            )
        }
    };
    if cross {
        reservation.intent.mode = IntentMode::CrossDevice;
        reservation.proven = true;
    }
    trash::write_intent(&reservation.entry, &reservation.intent)?;
    trash::mark_in_flight(&reservation.entry, &reservation.intent.source_path)
}

/// Open a trash entry by its path in the chan home, outside the workspace.
fn open_entry(entry: &Path) -> std::io::Result<Dir> {
    Dir::open_ambient_dir(entry, cap_std::ambient_authority())
}

/// A failure in the trash entry `entry`, outside the workspace: always
/// `Io`, never `NotFound`, which a caller reads as the source missing.
fn entry_error(entry: &Path, error: std::io::Error) -> ChanError {
    ChanError::Io(format!("trash entry {}: {error}", entry.display()))
}

/// Remove the trash entry `entry` while it holds nothing but its intent, its
/// marker, its `staged.json` and an empty `probe` folder
/// ([`trash::discard_reservation`]); anything else in it may be the source,
/// and the entry is kept for the replay at the next open (logged). An entry
/// already gone is fine.
fn discard_entry(entry: &Path) -> Result<()> {
    match trash::discard_reservation(entry) {
        Ok(true) => Ok(()),
        Ok(false) => {
            tracing::warn!(
                entry = %entry.display(),
                "remove: a discarded removal's trash entry holds more than its reservation; \
                 kept for the replay"
            );
            Ok(())
        }
        Err(error) => Err(entry_error(entry, error)),
    }
}

/// The walk of a removal's source folder at `abs`: every entry, the folder
/// itself included, on its own filesystem, no link followed, not even one
/// put at `abs` itself since the plan looked at it, and no name skipped,
/// `cancelled` asked before each. Answers the summed lengths of its regular
/// files, the entries it kept and the entries it could not read (a walk
/// error, or a regular file whose length could not be read).
pub(super) fn walk_folder(abs: &Path, cancelled: &dyn Fn() -> bool) -> Result<(u64, usize, usize)> {
    #[cfg(any(test, feature = "test-hooks"))]
    super::listing_limit_test_hooks::record_walk_built(abs);
    let (mut size, mut kept, mut unread) = (0u64, 0usize, 0usize);
    for walked in walkdir::WalkDir::new(abs)
        .follow_links(false)
        .follow_root_links(false)
        .same_file_system(true)
    {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let Ok(entry) = walked else {
            unread += 1;
            continue;
        };
        if entry.file_type().is_file() {
            match entry.metadata() {
                Ok(meta) => size = size.saturating_add(meta.len()),
                Err(_) => {
                    unread += 1;
                    continue;
                }
            }
        }
        kept += 1;
    }
    Ok((size, kept, unread))
}

/// Steps inside the removal facade for a test that pauses a removal or kills
/// the process at one, and seams for the device decision and the index
/// locks.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the source's absolute path, its
/// workspace's root ([`Workspace::root`]) joined with the source's path, and
/// the step, runs once, when a removal of that source reaches the step, and
/// the guard [`at`] returns removes a hook no removal ran. A hook may block
/// or end the process. The device seams are keyed by the workspace's trash
/// folder and hold until their guard is dropped.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod removal_hooks {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Arc, LazyLock, Mutex, PoisonError};
    use std::time::Duration;

    use super::Workspace;

    /// Where in a removal a hook runs.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Step {
        /// In [`Workspace::plan_removal`], after the device probe, whatever
        /// it answered, before its answer is acted on.
        Probed,
        /// In [`Workspace::remove_planned`] and
        /// [`Workspace::remove_staged`], after every check, before the
        /// first rename.
        Checked,
        /// After the source took its hidden name (a folder in
        /// [`Workspace::remove_planned`], a folder or a file in
        /// [`Workspace::remove_staged`]), before it is judged.
        Tombstoned,
        /// After the source, or a staged copy, was renamed into its trash
        /// entry, before `meta.json` is written (and, for a file
        /// [`Workspace::remove_planned`] moves, before it is judged).
        PayloadPlaced,
        /// After `meta.json` landed: on one device before the marker and
        /// the intent are unlinked, across devices before the emptied stage
        /// is removed.
        MetaPublished,
        /// In [`Workspace::stage_removal`], after `staged.json` landed,
        /// before the call answers.
        Staged,
        /// In [`Workspace::verify_removal`], once per call, before the first
        /// entry is checked.
        Verifying,
        /// In [`Workspace::recopy_drifted`], for each file copied again,
        /// after the file under the hidden name is opened and its marks are
        /// read, before its first byte is copied.
        Recopying,
        /// In [`Workspace::remove_verified`], after a call that removed at
        /// least one entry, before it answers.
        BatchRemoved,
    }

    type Key = (PathBuf, Step);
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);
    static FORCED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    static PROBE_FAILURES: LazyLock<Mutex<HashMap<PathBuf, std::io::ErrorKind>>> =
        LazyLock::new(Default::default);

    /// Removes its hook if no removal ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once when a removal of the source at `path` reaches
    /// `step`.
    pub fn at(path: &Path, step: Step, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        let key = (path.to_path_buf(), step);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    pub(super) fn run(path: &Path, step: Step) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(path.to_path_buf(), step));
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Ends a device seam when dropped.
    pub struct Guard {
        trash: PathBuf,
        probe: bool,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if self.probe {
                PROBE_FAILURES
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&self.trash);
            } else {
                FORCED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&self.trash);
            }
        }
    }

    /// Make every reservation of `workspace` decide
    /// [`CrossDevice`](super::RemovalMode::CrossDevice), final, with no
    /// device compared and no probe run.
    pub fn force_cross_device(workspace: &Workspace) -> Guard {
        let trash = workspace.paths.trash.clone();
        FORCED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trash.clone());
        Guard {
            trash,
            probe: false,
        }
    }

    /// Make the device probe's rename in `workspace` answer an error of
    /// `kind` in its place.
    pub fn fail_probe(workspace: &Workspace, kind: std::io::ErrorKind) -> Guard {
        let trash = workspace.paths.trash.clone();
        PROBE_FAILURES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trash.clone(), kind);
        Guard { trash, probe: true }
    }

    pub(super) fn forced_cross_device(trash: &Path) -> bool {
        FORCED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(trash)
    }

    pub(super) fn probe_failure(trash: &Path) -> Option<std::io::ErrorKind> {
        PROBE_FAILURES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(trash)
            .copied()
    }

    /// The longest a helper thread holds the writers for a guard nobody
    /// drops, so a lost guard cannot wedge a test run.
    const HOLD_CAP: Duration = Duration::from_secs(30);

    /// The graph writer and the BM25 writer of a workspace, held by a helper
    /// thread until dropped, or for 30 s at most. It is `Send`, so it can be
    /// held across an `.await`, and a wait for either lock from any thread,
    /// the one that took the hold included, waits for that helper thread.
    pub struct IndexLockHold {
        release: Option<mpsc::Sender<()>>,
        holder: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for IndexLockHold {
        fn drop(&mut self) {
            drop(self.release.take());
            if let Some(holder) = self.holder.take() {
                let _ = holder.join();
            }
        }
    }

    /// Open `workspace`'s graph and index on a helper thread, which then
    /// takes their writers and holds them ([`IndexLockHold`]), standing in
    /// for a long write. Answers once both are held.
    pub fn hold_index_locks(workspace: &Arc<Workspace>) -> IndexLockHold {
        let workspace = Arc::clone(workspace);
        let (held_tx, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let graph = workspace.graph().expect("the graph opens");
            let index = workspace.index().expect("the index opens");
            let _graph = graph.hold_writer_for_test();
            let _bm25 = index.hold_bm25_writer_for_test();
            let _ = held_tx.send(());
            let _ = released.recv_timeout(HOLD_CAP);
        });
        if held.recv().is_err() {
            let _ = holder.join();
            panic!("the helper thread did not take the index writers");
        }
        IndexLockHold {
            release: Some(release),
            holder: Some(holder),
        }
    }
}
