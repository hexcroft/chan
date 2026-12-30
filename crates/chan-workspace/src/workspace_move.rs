// The move facade of `Workspace`: a move of an entry of the user root that
// a crash at any point leaves recoverable, from the records it keeps in the
// workspace's editor store.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::{FileStat, RenameDestination, RenamePlan, Workspace, RECOVERY_RECORD_LIMIT};
use crate::error::{ChanError, Result};
use crate::file_identity::{dir_node, open_entry_at, EntryAt, FileJudgment, FileNumber, Opened};
use crate::fs_ops::{self, map_cap_err, WriteFailure};
use crate::move_intent::{
    lineage_root, mint_id, part_rel, relocate_token, DoneMapping, HeldMove, Landed, LiveOwner,
    MoveIntent, MoveStore, OpenParts, PrivateRole, RecordedPart, SourceImage, Standing,
};
pub use crate::move_intent::{PartKind, SourceKind, SourceState};
use crate::move_private::{
    end_sealed, folder_of, look_named, names_gone, publish_case_only, publish_entry, remove_own,
    LegEnds, LegFault, NameAt, SealedNames,
};
#[cfg(unix)]
use crate::move_private::{make_placeholder, publish_file, OwnedPlaceholder, Placeholder};
pub use crate::move_replay::{PendingCause, PendingMove, RestoredMove};
use crate::move_volume::{
    classify_walks, root_matches, same_domain, stamp_proves, Classified, MoveArm, MoveClass,
    MoveWitness, RawDomain, RootFields,
};
use crate::rooted_fs::{
    EntryObservation, Observation, RootedFs, StagedWrite, Unobserved, Unproved, Way, WayEnd,
};
use crate::sidecar_store::{Outcome, Relocated, Spelled, StrictRead};

impl Workspace {
    /// The records of this workspace's moves, kept in its editor store
    /// ([`editor_sessions`](Self::editor_sessions)), which this opens on
    /// first use as that call does: its directory created, and every
    /// directory above it up to the chan home synced. Beyond that the call
    /// reads no file, writes none and makes no directory: a workspace that
    /// never moved anything keeps no move record and no directory for one.
    /// The value lives as long as the workspace, and every call answers the
    /// same one.
    pub fn move_store(&self) -> Result<&MoveStore> {
        if let Some(store) = self.move_store.get() {
            return Ok(store);
        }
        let records = Arc::clone(self.editor_store()?);
        Ok(self.move_store.get_or_init(|| MoveStore::open(records)))
    }

    /// Plan the move `rename` planned, whose class is `class`
    /// ([`MoveClass::classify`] of the same two paths): decide whether it
    /// is carried out as a recorded move, and if so witness its entry and
    /// reserve its private names.
    ///
    /// The plan's [`arm`](MovePlan::arm) is [`MoveArm::Fallback`], and the
    /// call looks at nothing more and syncs nothing, where `class` is the
    /// fallback, where the two paths are the same path, and where the
    /// destination is the source itself under a name that does not change
    /// how the entry's name is stored (on Unix a hard link to the source,
    /// or a folder spelled in another case with the name unchanged): such
    /// a move is renamed as any entry is, and takes no record.
    ///
    /// Otherwise the folder that holds the destination's name is walked to
    /// from the root with no link followed. It must be the folder `rename`
    /// recorded, and the nearest folder on the way that was there when the
    /// class was found, with every folder past it, which was not, must lie
    /// in the volume the class was judged by: anything else is
    /// [`ChanError::WriteConflict`], the tree having changed since. That
    /// folder is then observed as an entry is. Where it, or a folder on
    /// the way to it, is listed only in another spelling than the one
    /// given, as on a volume that holds two spellings of one name equal,
    /// the plan's arm is [`MoveArm::Fallback`] as well, and nothing is
    /// synced: no observation finds an entry through a folder so spelled,
    /// so a move onto it could never be proved to have landed. Any other
    /// failure to prove the folder is an error. On Unix the
    /// destination's folder and every directory above it up to the
    /// workspace root are then synced, so that folders made for the move
    /// are on stable storage before a record names them. The source
    /// is observed: found by its exact spelling on two walks that follow
    /// no link, in the root's volume. A source that is listed only in
    /// another spelling than the one given, itself or a folder on the way
    /// to it, makes the plan's arm [`MoveArm::Fallback`] as the
    /// destination's folder does, with the syncs already made: the rename
    /// every entry gets moves an entry so named, and a record would
    /// refuse it. A source not found in any other way is
    /// [`ChanError::WriteConflict`]. Its whole number is kept with the
    /// root's and with the numbers of the two folders. Private names are
    /// reserved, as names
    /// alone: for a regular file on Unix one in the source's folder and one
    /// in the destination's, and a spare in the source's folder where the
    /// move changes only the stored case of the name; for any other entry
    /// whose move changes only that case, one in the source's folder; and
    /// none otherwise. A name a record of the store already holds is never
    /// reserved. A store with a record that cannot be read refuses the
    /// plan where the plan reserves a name; a plan that reserves none does
    /// not read the store, and its seal is refused instead.
    ///
    /// The call writes no record and makes no file or folder; beyond the
    /// syncs it changes nothing, and it holds no handle when it returns.
    /// The plan is of the tree as this call saw it:
    /// [`MovePlan::seal`] checks it again.
    pub fn plan_move(&self, class: &MoveClass, rename: &RenamePlan) -> Result<MovePlan> {
        let fs = &self.fs;
        let look = &rename.look;
        let from_path = fs_ops::validate_rel(rename.from_path())?;
        let to_path = fs_ops::validate_rel(rename.to_path())?;
        let from = fs_ops::rel_path_text(&from_path);
        let to = fs_ops::rel_path_text(&to_path);
        let reached = |point: std::io::Result<()>, doing: &str| {
            point.map_err(|error| {
                ChanError::io_with_context(error, format!("planning the move of {from}: {doing}"))
            })
        };
        reached(
            move_point!(fs.root(), &from, Classified(class.arm)),
            "taking its class",
        )?;
        if class.from != from || class.to != to {
            return Err(ChanError::Io(format!(
                "the class given is of the move of {} to {}, not of {from} to {to}",
                class.from, class.to
            )));
        }
        if class.arm == MoveArm::Fallback || look.is_noop() {
            return Ok(MovePlan::unrecorded(from, to, look.is_noop()));
        }
        let case_only = fs.is_case_change(look)?;
        if !case_only && look.destination() != RenameDestination::Absent {
            return Ok(MovePlan::unrecorded(from, to, true));
        }
        let folder = look.is_folder();
        let changed = || ChanError::WriteConflict {
            current_mtime_ns: None,
        };

        // The root's handle and the number read at its open, as one view.
        let (root, root_number) = fs.root_held();
        let (from_dirs, to_dirs) = (folder_of(&from), folder_of(&to));
        let way = fs
            .pass_way(&root, to_dirs)
            .map_err(|error| map_cap_err(error, &to_path))?;
        if way.end != WayEnd::Whole {
            return Err(changed());
        }
        let parent = way.passed.last().map_or(&*root, |passed| &passed.dir);
        let reached_folder = dir_node(parent).map_err(|error| map_cap_err(error, &to_path))?;
        if reached_folder != look.folder() {
            return Err(changed());
        }
        // The nearest folder the class found, which a mount may cover
        // since, and every folder past it, which was made since.
        for passed in way.passed.iter().filter(|at| at.upto >= class.ancestor) {
            let read = domain_of(fs, &to_dirs[..passed.upto], &passed.dir)?;
            if !same_domain(&class.root, &read) {
                return Err(changed());
            }
        }
        // The walk reaches a folder under any spelling its volume holds
        // equal to the stored one. A record requires the stored spelling
        // and a fresh proof of the whole path from the root.
        if !to_dirs.is_empty() {
            match fs.observe_entry(to_dirs, true) {
                EntryObservation::Found(_) => {}
                EntryObservation::Unproved(Unproved::Spelling) => {
                    return Ok(MovePlan::unrecorded(from, to, false));
                }
                EntryObservation::Unproved(_) => return Err(changed()),
                EntryObservation::Unobserved(error) => return Err(error),
            }
        }
        #[cfg(unix)]
        {
            let top = fs.climb_top();
            let climb = fs_ops::climb(parent, Some(top));
            match climb.end {
                fs_ops::ClimbEnd::Met => {}
                fs_ops::ClimbEnd::TreeTop => {
                    return Err(ChanError::Io(format!(
                        "the folder of {to} is no longer under the workspace root"
                    )))
                }
                fs_ops::ClimbEnd::Failed(error) => {
                    let context = format!("opening a folder above {to} to sync it");
                    return Err(ChanError::io_with_context(error, context));
                }
            }
            // The folder itself, then each directory above it: the path of
            // each is the folder of the path before it.
            let mut synced = to_dirs;
            for dir in std::iter::once(parent).chain(&climb.dirs) {
                reached(
                    move_point!(fs.root(), synced, ParentChainSync),
                    "syncing the folders on the way to its destination",
                )?;
                fs_ops::sync_dir_observed(dir).map_err(|error| {
                    ChanError::Io(format!(
                        "planning the move of {from}: syncing the folder {synced:?} on the way \
                         to its destination: {error}"
                    ))
                })?;
                synced = folder_of(synced);
            }
            fs_ops::climb_still_meets(parent, top, &climb.dirs, &to_path)?;
        }
        reached(
            move_point!(fs.root(), &from, Planned),
            "observing its source",
        )?;

        let entry = match fs.observe_entry(&from, folder) {
            EntryObservation::Found(number) => number,
            // The rename every entry gets moves an entry given in another
            // spelling than the stored one; a record would refuse it.
            EntryObservation::Unproved(Unproved::Spelling) => {
                return Ok(MovePlan::unrecorded(from, to, false));
            }
            EntryObservation::Unproved(_) => return Err(changed()),
            EntryObservation::Unobserved(error) => return Err(error),
        };
        let Some(root_number) = root_number else {
            return Err(ChanError::Io(format!(
                "planning the move of {from}: the workspace root answered no file number when \
                 it was opened"
            )));
        };
        let witness = MoveWitness::capture(&class.root, root_number, entry).map_err(|error| {
            ChanError::Io(format!(
                "planning the move of {from}: witnessing its source: {error}"
            ))
        })?;
        let source_way = fs
            .pass_way(&root, from_dirs)
            .map_err(|error| map_cap_err(error, &from_path))?;
        if source_way.end != WayEnd::Whole {
            return Err(changed());
        }
        let source_parent = source_way.passed.last();
        let source_parent = source_parent.map_or(&*root, |passed| &passed.dir);
        let parents = (
            fs.dir_number(from_dirs, source_parent)
                .map_err(|error| map_cap_err(error, &from_path))?,
            fs.dir_number(to_dirs, parent)
                .map_err(|error| map_cap_err(error, &to_path))?,
        );
        if parents.0.device() != root_number.device() || parents.1.device() != root_number.device()
        {
            return Err(changed());
        }

        let file = cfg!(unix) && !folder;
        let (private_leaf, probe_leaf, case_spare) = if file || case_only {
            let store = self.move_store()?;
            #[cfg(any(test, feature = "test-hooks"))]
            let _scope = crate::move_hooks::scoped(fs.root(), &from);
            let unread = std::cell::RefCell::new(None);
            let taken = |leaf: &str| match store.name_taken(leaf) {
                Ok(taken) => taken,
                Err(error) => {
                    unread.borrow_mut().get_or_insert(error);
                    false
                }
            };
            let reserve = |wanted: bool| wanted.then(|| fs_ops::reserve_name(&taken));
            let names = (reserve(true), reserve(file), reserve(file && case_only));
            if let Some(error) = unread.into_inner() {
                return Err(error);
            }
            names
        } else {
            (None, None, None)
        };
        Ok(MovePlan {
            from,
            to,
            noop: false,
            sealing: Some(Sealing {
                folder,
                case_only,
                domain: class.root.clone(),
                witness,
                parents,
                private_leaf,
                probe_leaf,
                case_spare,
                nonce: NEXT_PLAN.fetch_add(1, Ordering::Relaxed),
            }),
        })
    }

    /// Publish the sealed move `sealed`: take its entry from its source to
    /// its destination, by renames and links that never replace an entry
    /// and never unlink one that is not the move's own.
    ///
    /// Before anything moves, in this order. The move's open record must
    /// stand: its name holds exactly the bytes this value last wrote,
    /// proved on stable storage ([`MoveStore`]), and the value carries no
    /// change of its record that is unproved. A regular file on Unix must
    /// be sealed whole, its record witnessing its placeholder. The folder
    /// of the source and the folder of the destination, walked to with no
    /// link followed, must be the directories the record seals; their two
    /// handles are held until the call answers, and every rename, link,
    /// unlink and sync goes through them. Any of these that fails is
    /// [`MoveFault::Uncertain`] with nothing moved. Then the source's path
    /// is observed holding the sealed entry and the destination's holding
    /// nothing, and each private name is looked at and holds what the
    /// record seals there.
    ///
    /// Then the entry is moved, each step followed by the sync of the
    /// folder it changed (on Unix) before the next step that depends on
    /// it:
    ///
    /// - A folder, and a file off Unix, by one rename that refuses an
    ///   existing destination ([`MoveLeg::Native`]).
    /// - A regular file on Unix by that rename where the filesystem has
    ///   one, and its placeholder is then unlinked while its name still
    ///   holds it ([`MoveLeg::Native`]). Where the filesystem has none,
    ///   by links ([`MoveLeg::Link`]): the file is linked to its probe
    ///   name and that link removed, renamed onto its placeholder at its
    ///   private name, linked from there to the destination by a call
    ///   that refuses an existing name, and the private name is unlinked.
    /// - A move that changes only the stored case of the entry's name by
    ///   two renames through its private name ([`MoveLeg::CaseOnly`]),
    ///   and the unused spare of a regular file on Unix is then unlinked.
    ///   Where the filesystem has no rename that refuses an existing name
    ///   for such a file, nothing is moved and the answer is
    ///   [`MoveFault::NeedsSpare`]: after
    ///   [`SealedMove::switch_spare`] the same call goes by links.
    ///
    /// `Ok` is a move whose entry was observed at its destination, by its
    /// exact spelling in the root's volume, after the destination's folder
    /// was synced (on Unix: elsewhere a folder's sync does nothing). Beyond
    /// that, each leg verifies what it changed: by one rename, the source's
    /// name was looked at holding nothing after the source's folder was
    /// synced, and for a regular file on Unix the private name was then
    /// unlinked and looked at holding nothing after its folder's sync; by
    /// links, the private name was looked at holding nothing after its
    /// folder's sync; by two renames, the source's spelling was observed
    /// no longer listed, and for a regular file on Unix the spare was looked
    /// at holding nothing after its folder's sync. The value answered owns
    /// the move as `sealed` did, and its record is still the open one.
    ///
    /// An error of a rename or of a link decides nothing by itself.
    /// [`MoveFault::Unpublished`] is answered only on a look made after
    /// the last step, at the move's names through the two folders'
    /// handles: the entry is at its source, or another program's entry is
    /// there that this call never took or put back itself, which is
    /// [`ChanError::WriteConflict`] whatever the failed call said; the
    /// destination does not hold the entry; and each private name holds
    /// nothing or what the record seals there. An entry this call took to
    /// a private name is put back at its source in the same call before
    /// that is answered: a destination taken meanwhile is
    /// [`ChanError::PathAlreadyExists`], and that entry is kept. Anything
    /// else is [`MoveFault::Uncertain`]: the entry may be at its
    /// destination or under a private name the record names, and a move
    /// that landed with a later step failed is uncertain too. Every fault
    /// hands the sealed value back; nothing is recorded by this call, and
    /// the workspace's rename log is not touched.
    pub fn publish_move(
        &self,
        mut sealed: SealedMove,
    ) -> std::result::Result<PublishedMove, MoveFault> {
        let published = sealed.published(self);
        match published {
            Ok(leg) => {
                let SealedMove { open, _owner, .. } = sealed;
                Ok(PublishedMove::new(open, leg, _owner))
            }
            Err(LegFault::Unpublished(error)) => Err(MoveFault::Unpublished {
                error,
                sealed: Box::new(sealed),
            }),
            Err(LegFault::Uncertain(error)) => Err(MoveFault::Uncertain {
                error,
                sealed: Box::new(sealed),
            }),
            #[cfg(unix)]
            Err(LegFault::NeedsSpare) => {
                sealed.needs_spare = true;
                Err(MoveFault::NeedsSpare(Box::new(sealed)))
            }
        }
    }

    /// Replay this workspace's moves from the records its move store holds
    /// ([`move_store`](Self::move_store)), once, and answer what was found
    /// and done for each ([`MoveReplay`]). The caller holds the workspace's
    /// writer lock with its gate admitting no other work, or the claims of
    /// the owner of the workspace's recovery, for the whole call: the call
    /// is unpaced, and assumes no other program writes the tree or the
    /// store meanwhile.
    ///
    /// Every record is read first. A file of the store that cannot be read
    /// or is no record, and a directory of it that cannot be listed, ends
    /// the call there: nothing is decided, and the answer names them alone.
    /// Otherwise every move a value of this process owns is left alone and
    /// named, and the call owns every other one until it is done with it:
    /// it reads that move's records again, and every record it read again
    /// is proved durable at its name (read once more through one handle,
    /// the file, its directory and the store's root synced, on Unix, and
    /// the name looked at again) before anything is decided from it. A
    /// record whose proof fails decides nothing.
    ///
    /// Then each move is settled, in the sequence the store gave the
    /// moves. A done record is reported, and one whose move completed
    /// seven days or more ago is removed and reported nowhere; where that
    /// removal does not answer that the record is durably gone, it is
    /// reported as any other, though its unlink may have been issued. A held
    /// envelope is reported, and the open record of its move removed. A
    /// held envelope that holds nothing back, with no open record beside
    /// it, is removed.
    ///
    /// An open record alone is settled from what the move's private names
    /// and its two visible names hold, every name looked at and the source
    /// and the destination observed before anything is judged, under a
    /// workspace root that must be the one the record was written under.
    /// The open record of a move that only reserved its private names is
    /// settled from what those names and its source hold, and an entry
    /// found at one of them is owed in a held envelope. Any other move stays
    /// pending while one of its private names holds an entry that is
    /// neither its entry nor the placeholder its record witnesses there;
    /// otherwise each such placeholder is unlinked, its folder synced and
    /// its name looked at again. What was found is made durable before any
    /// record is written or the move handed back: each folder that holds
    /// one of the private names is synced and each name looked at again;
    /// the visible name that holds the move's entry, and for an entry found
    /// at its destination the source's folder as well, has its folder and
    /// every directory above it up to the root synced, and is observed
    /// again. Then a move whose entry is at its destination alone is handed
    /// back in [`MoveReplay::resumed`]; one whose entry is at its source
    /// alone is restored once the store proves its original files,
    /// aliases and history root back at their old names. A failed proof
    /// leaves the move pending. A move at neither name alone, or one
    /// under another root that seals no private name, is held, its
    /// envelope holding every path it carries, and its open record removed.
    /// A private entry is restored to the source or to a recorded name
    /// beside it, without replacing a visible entry. A second landing
    /// beside the source keeps the move held. Every other move
    /// is pending. Where the test hook that ends a move's replay fails, the
    /// move is reported pending, unobserved, in the place of what was found
    /// and done for it, which stands.
    ///
    /// The call writes held envelopes and removes open records, held
    /// envelopes and done records, each by the store's own calls; it syncs
    /// directories of the tree and of the store. It removes only proved
    /// placeholders and redundant private links from the tree.
    /// `Err` where the store cannot be opened, and where the call could not
    /// go on once it read the store: nothing was then decided.
    pub fn replay_moves(&self) -> Result<MoveReplay> {
        let pass = crate::move_replay::replay(&self.fs, self.move_store()?)?;
        Ok(MoveReplay::from_pass(pass))
    }
}

impl MoveReplay {
    /// Retry one recorded intent under its own endpoint fences. No other
    /// move is read, reproved or advanced. The caller removes a fully
    /// released envelope after processing the release in memory.
    pub fn retry(workspace: &Workspace, intent_id: &str) -> Result<Self> {
        crate::move_replay::retry(&workspace.fs, workspace.move_store()?, intent_id)
            .map(Self::from_pass)
    }

    fn from_pass(pass: crate::move_replay::ReplayPass) -> Self {
        let resumed = pass.landed.into_iter();
        let resumed =
            resumed.map(|(open, owner)| PublishedMove::new(open, MoveLeg::Replayed, owner));
        MoveReplay {
            unreadable: pass.unreadable,
            live: pass.live,
            resumed: resumed.collect(),
            restored: pass.restored,
            completed: pass.completed,
            held: pass.held,
            pending: pass.pending,
        }
    }
}

/// What one replay of a workspace's moves found and did
/// ([`Workspace::replay_moves`]). A move is in at most one of `live`,
/// `resumed`, `restored`, `completed` and `pending`. `held` may also name a
/// move that is in `restored`, whose private names owe what they hold, or
/// in `pending` with [`PendingCause::OpenKept`], whose open record was not
/// removed beside its envelope.
#[derive(Debug)]
pub struct MoveReplay {
    /// The files of the move store that could not be read or are no
    /// record, and its directories that could not be listed, by
    /// store-relative name: where there is one, no move was decided and
    /// every other list is empty.
    pub unreadable: Vec<String>,
    /// The ids of the moves a value of this process owns: nothing was read
    /// into a decision or done about them.
    pub live: Vec<String>,
    /// The moves whose entries a rename of an earlier process took to their
    /// destinations, each made durable there by this call (the folder of
    /// its source, or where that folder is gone the nearest folder above it
    /// that is there, and the folder of its destination, each with every
    /// directory above it, synced, and the destination observed again
    /// holding the entry), each handed back as
    /// a value with its record as the call read it
    /// ([`MoveLeg::Replayed`]). The caller finishes each as a published
    /// move is finished, from the root of its histories to its done record
    /// ([`PublishedMove`]). Each value owns its move until it is dropped:
    /// meanwhile every replay names the move in `live` and decides nothing
    /// of it, and dropping it leaves the move to the next replay as it
    /// stands.
    pub resumed: Vec<PublishedMove>,
    /// The moves whose entries the call found at their sources, with nothing
    /// of them in the editor store to take back, that the call ended: each
    /// one's open record is gone.
    pub restored: Vec<RestoredMove>,
    /// What each done move did, for every done record the call proved and
    /// did not remove: kept, or due for removal with a removal that did not
    /// answer that the record is durably gone, its unlink perhaps issued. A
    /// move whose replay failed at the test hook that ends it is not here
    /// but pending, unobserved.
    pub completed: Vec<DoneMapping>,
    /// The held envelopes the call proved, or wrote, durable in this call:
    /// each one it kept, and each one that holds nothing back whose removal
    /// did not answer that it is durably gone, its unlink perhaps issued. An
    /// envelope found or written for a move whose replay failed at the test
    /// hook that ends it stands and is not here: the move is pending,
    /// unobserved.
    pub held: Vec<HeldMove>,
    /// The moves the call did not settle, each with why.
    pub pending: Vec<PendingMove>,
}

impl MoveClass {
    /// Decide how a move of the entry at `from` to the name `to`, both
    /// root-relative paths of `workspace`, is carried out.
    ///
    /// The call changes nothing: it walks from the root to the source and
    /// to the nearest folder that exists on the way to the destination, by
    /// each name's exact spelling and with no link followed, and asks the
    /// system where the root, each folder passed and the source itself
    /// live. It reads no file, lists no folder, and holds no handle when it
    /// returns. The destination's own name is not looked at.
    ///
    /// The answer is [`MoveArm::Stable`] only where every one of those reads
    /// lies in the root's domain on a filesystem whose entries a record can
    /// name across a restart. It is [`MoveArm::Fallback`] where that is not
    /// so and the move can still be made: also where a name on either way
    /// holds a link or anything but a folder, and where the source is a link
    /// or a special file, which are found before anything behind them is
    /// read. The class is of the tree as this call saw it; nothing holds the
    /// tree to it afterwards.
    ///
    /// Errors: a path that does not validate; a root that is gone or
    /// unreachable; a source that is absent, as `NotFound`; a source and a
    /// destination on two mounts for certain, as the `Io` error of a
    /// cross-device rename, where two subvolumes of one mount are not two
    /// mounts and stay the fallback's to move or refuse; and any walk, open
    /// or read the system refused, naming the step and the root-relative
    /// path it failed at. A refused read is never answered as a class.
    pub fn classify(workspace: &Workspace, from: &str, to: &str) -> Result<MoveClass> {
        let fs = &workspace.fs;
        let from_path = fs_ops::validate_rel(from)?;
        let to_path = fs_ops::validate_rel(to)?;
        let from = fs_ops::rel_path_text(&from_path);
        let to = fs_ops::rel_path_text(&to_path);
        let absent = || {
            let error = std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no entry to move at {from}"),
            );
            map_cap_err(error, &from_path)
        };

        fs.ensure_root_available()?;
        let root = fs.dir();
        let root_domain = domain_of(fs, "", &*root)?;
        let class = |arm: MoveArm, ancestor: usize| MoveClass {
            arm,
            from: from.clone(),
            to: to.clone(),
            root: root_domain.clone(),
            ancestor,
        };

        let (from_dirs, from_leaf) = from.rsplit_once('/').unwrap_or(("", &from));
        let way = fs
            .pass_way(&root, from_dirs)
            .map_err(|error| map_cap_err(error, &from_path))?;
        if way.end == WayEnd::Short {
            return Err(absent());
        }
        let Some(mut from_domains) = passed_domains(fs, from_dirs, &way)? else {
            return Ok(class(MoveArm::Fallback, 0));
        };
        let folder = way.passed.last().map_or(&*root, |passed| &passed.dir);
        let opened = open_entry_at(folder, std::ffi::OsStr::new(from_leaf)).map_err(|error| {
            ChanError::io_with_context(error, format!("opening the source {from} for its volume"))
        })?;
        match opened {
            EntryAt::Absent => return Err(absent()),
            EntryAt::Other => return Ok(class(MoveArm::Fallback, 0)),
            EntryAt::File(handle) | EntryAt::Directory(handle) => {
                from_domains.push(domain_of(fs, &from, &handle)?);
            }
        }
        drop(way);

        let to_dirs = to.rsplit_once('/').map_or("", |(dirs, _)| dirs);
        let way = fs
            .pass_way(&root, to_dirs)
            .map_err(|error| map_cap_err(error, &to_path))?;
        let Some(to_domains) = passed_domains(fs, to_dirs, &way)? else {
            return Ok(class(MoveArm::Fallback, 0));
        };
        let ancestor = way.passed.last().map_or(0, |passed| passed.upto);
        drop(way);

        let arm = match classify_walks(&root_domain, &from_domains, &to_domains) {
            Classified::Stable => MoveArm::Stable,
            Classified::Fallback => MoveArm::Fallback,
            Classified::CrossDevice => {
                let error = std::io::Error::new(
                    std::io::ErrorKind::CrossesDevices,
                    format!("cannot move {from} to {to}: the two names are on different volumes"),
                );
                return Err(map_cap_err(error, &to_path));
            }
        };
        #[cfg(any(test, feature = "test-hooks"))]
        let arm = crate::move_hooks::forced_class(fs.root(), &from).unwrap_or(arm);
        Ok(class(arm, ancestor))
    }
}

/// Where the entry at `rel` lives, read from `handle`
/// ([`RootedFs::domain_at`]), a failure naming what was being read.
fn domain_of(fs: &RootedFs, rel: &str, handle: &impl Opened) -> Result<RawDomain> {
    fs.domain_at(rel, handle).map_err(|error| {
        let entry = if rel.is_empty() {
            "the workspace root"
        } else {
            rel
        };
        ChanError::io_with_context(error, format!("reading the volume that holds {entry}"))
    })
}

/// Where each directory `way` passed on its walk of `dirs` lives, nearest
/// the root first. `None` is a walk that was blocked: a name on the way
/// holds a link or anything but a folder, and nothing is read of a way a
/// stable move could not take.
fn passed_domains(fs: &RootedFs, dirs: &str, way: &Way) -> Result<Option<Vec<RawDomain>>> {
    if way.end == WayEnd::Blocked {
        return Ok(None);
    }
    way.passed
        .iter()
        .map(|passed| domain_of(fs, &dirs[..passed.upto], &passed.dir))
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

impl Landed {
    /// Observe the regular file at `path`, a root-relative path of
    /// `workspace`: read it whole and prove which file it is.
    ///
    /// The observation walks from the workspace root to the file twice, by
    /// each name's exact spelling and with no link followed, once before the
    /// file is read and once after. On each walk every folder on the way,
    /// and then the file's own name, must be listed by its folder byte for
    /// byte, and must answer the same file number by its name and through
    /// the handle the walk holds. Every folder and the file itself must lie
    /// in the root's own volume, and the path the root is registered at
    /// must hold the directory that was opened, before the first walk and
    /// after the second. The file is read as [`Workspace::look`] reads one:
    /// whole, through one handle, within a look's bound, as text.
    ///
    /// The call changes nothing and syncs nothing. What it found is the
    /// value's to tell ([`Observed`]): the file as read, why the path
    /// vouches for no file, or why nothing could be observed. A path that
    /// does not validate is not observed. The value keeps the one handle
    /// the file was read through and no directory handle.
    pub fn observe(workspace: &Workspace, path: &str) -> Observed {
        let fs = &workspace.fs;
        let (rel, observation) = match fs_ops::validate_rel(path) {
            Ok(validated) => {
                let rel = fs_ops::rel_path_text(&validated);
                let observation = fs.observe_named(&rel);
                (rel, observation)
            }
            Err(error) => {
                let unobserved = Observation::Unobserved(Unobserved::Fault, error);
                (path.to_string(), unobserved)
            }
        };
        Observed { rel, observation }
    }
}

/// What one observation of a file's path found ([`Landed::observe`]): the
/// file as it was read, or why there is none to vouch for.
///
/// A value that read a file keeps the handle the file was read through for
/// as long as it lives, so the file's number is given to no other file
/// meanwhile. On Windows that handle keeps every folder above the file from
/// being renamed: drop the value before renaming one.
pub struct Observed {
    /// The path observed: root-relative as a validated path is spelled, or
    /// as it was given where it does not validate.
    rel: String,
    observation: Observation,
}

/// Whether a live file is the one a vouched image is of
/// ([`Observed::against`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// The observation read the very entry the image names, under the root
    /// the image was recorded under, with the image's length and bytes.
    Proved,
    /// The observation was made and does not prove the image, and why.
    Unproved(Unproved),
    /// No observation was made, and why. [`Unobserved::Changed`] is no
    /// observation where a first proof is wanted, and a difference where
    /// the file had been proved before: the caller knows which it asked.
    Unobserved(Unobserved),
}

impl Observed {
    /// The file read, with its original handle and bytes, for a caller that
    /// needs a durability barrier. Opens its folder again but reads no file.
    /// As for an ordinary look, the barrier rechecks the name and the path.
    pub fn into_looked(self, workspace: &Workspace) -> Result<crate::LookedFile> {
        match self.observation {
            Observation::Read(read) => read.into_looked(&workspace.fs, self.rel),
            Observation::Unobserved(_, error) => Err(error),
            Observation::Unproved(why) => Err(ChanError::Io(format!(
                "no file read at {}: its observation found {}",
                self.rel,
                found(why)
            ))),
        }
    }

    /// Whether this read is of the file previously judged, unwritten by
    /// that judgment's comparison, and with the same whole file number.
    pub fn matches_judgment(&self, judgment: &FileJudgment) -> bool {
        matches!(&self.observation, Observation::Read(read)
            if judgment.still_holds(&read.id) && judgment.matches_number(read.number))
    }

    /// Check that the path `workspace`'s root is registered at still holds
    /// the directory the workspace opened: the root still answers, and the
    /// path's file number, read now with no link followed at its last
    /// component, is the one read from the root's handle at its open.
    /// Another directory at the path, anything else there and nothing
    /// there are [`ChanError::WorkspaceRootMissing`]; a mount that does not
    /// answer is [`ChanError::RootUnavailable`]; a read that fails is an
    /// error too, never `Ok`. Nothing is changed.
    pub fn root_stands(workspace: &Workspace) -> Result<()> {
        workspace.fs.root_stands()
    }

    /// Whether the file this observation read is the one `vouched` is of.
    ///
    /// [`Proof::Proved`] asks all of: the root `vouched` was recorded under
    /// is the live root (its filesystem's name, the root directory's inode
    /// or file id, the volume's own identity, and its subvolume where the
    /// record holds one); the record
    /// put the file on its own root's device; the file read is on the live
    /// root's device or volume and has the recorded inode, or the recorded
    /// file id in all its 128 bits; and it holds the recorded length and
    /// bytes. No device number is compared across the record and the live
    /// tree, since a device number does not outlive a restart. The same
    /// entry with another length or other bytes is [`Unproved::Bytes`]; any
    /// other entry, and an image of another root, is
    /// [`Unproved::Identity`]. An observation that read no file answers
    /// what it found instead.
    pub fn against(&self, vouched: &Landed) -> Proof {
        let read = match &self.observation {
            Observation::Read(read) => read,
            Observation::Unproved(why) => return Proof::Unproved(*why),
            Observation::Unobserved(why, _) => return Proof::Unobserved(*why),
        };
        let root = &read.root;
        let rooted = vouched
            .root
            .as_ref()
            .is_some_and(|recorded| root_matches(recorded, &root.domain, &root.number));
        if !rooted || !stamp_proves(&vouched.stamp, vouched.rooted, &read.number, &root.number) {
            return Proof::Unproved(Unproved::Identity);
        }
        if read.stat.size != vouched.size() || read.sha256 != vouched.sha256() {
            return Proof::Unproved(Unproved::Bytes);
        }
        Proof::Proved
    }

    /// The judgment of the file this observation read, for a write that
    /// replaces it only while the path still names it: strict, so a rewrite
    /// in place, a rename and a link since the read all refuse the write,
    /// and held to the file's whole number at the write's last look, so
    /// another file at the name refuses it whatever its length, times and
    /// bytes. It keeps a clone of the handle the file was read through,
    /// made here. An observation that read no file has none to judge, and
    /// the error says what it found; a clone that fails is the error.
    pub fn judgment(&self) -> Result<FileJudgment> {
        let rel = &self.rel;
        match &self.observation {
            Observation::Read(read) => {
                let handle = read.file.try_clone().map_err(|error| {
                    let context = format!("cloning the handle {rel} was read through");
                    ChanError::io_with_context(error, context)
                })?;
                Ok(FileJudgment::of_read(handle.into_std(), read.id))
            }
            Observation::Unproved(why) => Err(ChanError::Io(format!(
                "no file to judge at {rel}: its observation found {}",
                found(*why)
            ))),
            Observation::Unobserved(_, error) => Err(ChanError::Io(format!(
                "no file to judge at {rel}: it was not observed: {error}"
            ))),
        }
    }

    /// The file number of the file this observation read, or `None` where
    /// it read none.
    pub fn number(&self) -> Option<FileNumber> {
        match &self.observation {
            Observation::Read(read) => Some(read.number),
            _ => None,
        }
    }

    /// The stat taken with the observed bytes, or `None` where no file
    /// was read. This does not look up the path again.
    pub fn stat(&self) -> Option<&FileStat> {
        match &self.observation {
            Observation::Read(read) => Some(&read.stat),
            _ => None,
        }
    }

    /// The file this observation read as an image no record vouches for:
    /// its length, its digest, no version, and the entry and the root it
    /// was read as. A later observation proves that image as it proves a
    /// recorded one ([`against`](Self::against)). On a volume a move record
    /// cannot name, the image is of no root and nothing proves it. `None`
    /// where the observation read no file.
    pub fn evidence(&self) -> Option<Landed> {
        let Observation::Read(read) = &self.observation else {
            return None;
        };
        let root = &read.root;
        Some(Landed::read(
            read.stat.size,
            read.sha256,
            read.number.stamp(),
            read.number.device() == root.number.device(),
            RootFields::live(&root.domain, &root.number),
        ))
    }

    /// The same refusal a text read would give for the observed bytes,
    /// without reopening the path. No refusal for text or an unread file.
    pub fn text_error(&self) -> Option<ChanError> {
        crate::rooted_fs::text_read_words(&self.rel, self.bytes()?)
    }

    /// The bytes of the file this observation read, unchanged, or `None`
    /// where it read none.
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.observation {
            Observation::Read(read) => Some(&read.bytes),
            _ => None,
        }
    }
}

impl Landed {
    /// Replace the file `judgment` judged at `rel`, a root-relative path of
    /// `workspace`, with `text`, and answer which file the name holds
    /// after.
    ///
    /// The write is [`Workspace::write_text_judged_reported`]'s in every
    /// check, step, sync and failure: `text` is held to an editable-text
    /// name and the text budget, staged in a temporary beside the file,
    /// synced, and renamed over the file only while the root and the folder
    /// are the ones the path names and the path still names the judged
    /// file; the folder and every directory above it up to the root are
    /// synced after. A judgment of an observation
    /// ([`Observed::judgment`]) is strict and compares whole file numbers
    /// at that last look. A failure carries its error and whether the name
    /// may hold `text`, as that write's does.
    ///
    /// Beside that write, the temporary is pinned before its writable
    /// handle closes, by a second handle that reads and writes nothing and
    /// is held through the rename and its syncs. Then `rel` is walked once
    /// more from the root with no link followed and its name is opened
    /// once, and the pin is dropped. Where that handle is of the pinned
    /// temporary, [`PublishedFile::number`] and [`PublishedFile::stat`]
    /// are both read from it. A pin that cannot be taken, a step of that
    /// look that fails, and a path that by that look leads to anything
    /// else (another program's entry at the name, or another folder at the
    /// path of the file's folder, renamed aside), fail nothing: the write
    /// is published, the number is `None` and the stat is the one that
    /// write answers.
    pub fn write_judged(
        workspace: &Workspace,
        rel: &str,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<PublishedFile, WriteFailure> {
        let (stat, number) = workspace
            .fs
            .write_text_judged_numbered(rel, judgment, text)?;
        Ok(PublishedFile { stat, number })
    }

    /// [`write_judged`](Self::write_judged) from the temporary `staged`
    /// made ([`Workspace::stage_atomic_stream`]), which may hold another
    /// body: the temporary then holds `text` alone. The write is
    /// [`Workspace::publish_staged_text_judged`]'s in every check, step,
    /// sync and failure, with the same pin and the same answer beside it.
    pub fn publish_staged(
        workspace: &Workspace,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<PublishedFile, WriteFailure> {
        let (stat, number) = workspace
            .fs
            .publish_staged_text_judged_numbered(staged, judgment, text)?;
        Ok(PublishedFile { stat, number })
    }
}

/// What a numbered publication left at its file's name
/// ([`Landed::write_judged`], [`Landed::publish_staged`]).
#[derive(Debug)]
pub struct PublishedFile {
    stat: FileStat,
    number: Option<FileNumber>,
}

impl PublishedFile {
    /// The stat of the file at the path after the publication and its
    /// syncs. With a [`number`](Self::number) it is the stat of the file
    /// this call wrote, read from the same handle as the number. With none
    /// it is taken by the path, as the write without a number answers it,
    /// and is of whatever file the path holds by then.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// The whole number of the file the path named at the publication's
    /// last look, made from the root with no link followed after its syncs,
    /// where that file was the temporary this publication pinned before the
    /// rename: the file this call wrote, and no file another program put at
    /// the name or under another folder at the path. `None` where the
    /// temporary could not be pinned, where a step of that look failed,
    /// and where the path led to anything else by it; the write was
    /// published all the same.
    pub fn number(&self) -> Option<FileNumber> {
        self.number
    }
}

/// Tells one plan of a move from every other of this process, so that
/// evidence is sealed only by the plan it was read for.
static NEXT_PLAN: AtomicU64 = AtomicU64::new(0);

/// The id a record built only to be checked or measured is given: no
/// record is written under it.
const UNSEALED_ID: &str = "00000000000000000000000000000000";

/// The plan of one move ([`Workspace::plan_move`]): how the move is
/// carried out and, for a recorded move, what the plan saw of its entry,
/// of the two folders and of the root, with the private names reserved for
/// it. It holds no handle and no record, and nothing on disk stands for
/// it: a plan that is dropped leaves nothing behind.
#[derive(Debug)]
pub struct MovePlan {
    /// The source and the destination, root-relative as they are stored.
    from: String,
    to: String,
    noop: bool,
    /// What a recorded move seals; `None` for a move that takes no record.
    sealing: Option<Sealing>,
}

/// What the plan of a recorded move saw and reserved.
#[derive(Debug)]
struct Sealing {
    folder: bool,
    case_only: bool,
    /// The read of the root's volume the move's class was judged by.
    domain: RawDomain,
    witness: MoveWitness,
    /// The whole numbers of the source's folder and of the destination's.
    parents: (FileNumber, FileNumber),
    private_leaf: Option<String>,
    probe_leaf: Option<String>,
    case_spare: Option<String>,
    nonce: u64,
}

/// Everything a move carries beside its entry, as its caller found it: the
/// document histories, the files the editor represents and the files of
/// the editor store that go with them, the entries of the store renamed
/// where they stand, and whether the root of the histories goes through a
/// name of the move's own on its way. Every path is relative to the
/// workspace root, or to the store's root for a store entry, spelled as it
/// is stored; every `path` is the move's source or lies under it, and its
/// `new_path` is the same path under the destination. Each list is sorted
/// as a move record keeps it ([`MovePlan::read_sources`] says what is
/// refused).
#[derive(Clone, Debug, Default)]
pub struct MoveManifest {
    /// The document histories the move carries, sorted by `path`.
    pub lineages: Vec<MovedLineage>,
    /// The files the move represents, sorted by `path`: one for each
    /// history, a document, and one for each scene, a drawing.
    pub sources: Vec<MoveSource>,
    /// The files of the editor store the move carries, sorted by `path`
    /// and then by part.
    pub files: Vec<MovedPart>,
    /// Store entries renamed where they stand, in the place of being
    /// carried file by file, as a volume that holds two spellings of a
    /// name as one entry asks: fewer slashes in `from` first, then by
    /// `from`.
    pub aliases: Vec<MoveAlias>,
    /// Whether the root of the histories goes through a name between its
    /// name at the source and its name at the destination: the move's own
    /// name in the editor store's `moves-tmp` directory, which its record
    /// names as `moves-tmp/<intent id>-root` once the seal gives the move
    /// its id. The root's two names must then be in one directory, as they
    /// are for a change of the case of a name, and the manifest must
    /// declare a history, in `lineages` or as a part that is a history's
    /// record or tail: a move that declares none moves no root
    /// ([`MovePlan::read_sources`] refuses a manifest that declares it
    /// otherwise).
    pub lineage_tmp: bool,
}

/// One document history a move carries.
#[derive(Clone, Debug)]
pub struct MovedLineage {
    /// The document's path at the source.
    pub path: String,
    /// The history's epoch: 32 lowercase hex digits.
    pub epoch: String,
    /// The document's path at the destination.
    pub new_path: String,
}

/// One file a move represents: a document or a drawing the editor keeps
/// state for.
#[derive(Clone, Debug)]
pub struct MoveSource {
    /// The file's path at the source.
    pub path: String,
    /// The file's path at the destination.
    pub new_path: String,
    /// Whether the file is a document or a drawing.
    pub kind: SourceKind,
    /// How the editor held the file.
    pub state: SourceState,
    /// The image the caller vouches for the file by, where it has one. The
    /// move is then sealed with the file as observed only where the
    /// observation proves this very image, and with this image otherwise.
    pub vouched: Option<Landed>,
}

/// One file of the editor store a move carries.
#[derive(Clone, Debug)]
pub struct MovedPart {
    /// The path of the document or drawing the file belongs to, at the
    /// source.
    pub path: String,
    /// That path at the destination.
    pub new_path: String,
    /// Which file of the store it is.
    pub part: PartKind,
    /// The SHA-256 and the length in bytes of the file before the move.
    pub before: ([u8; 32], u64),
    /// The SHA-256 and the length in bytes of the file after the move.
    pub after: ([u8; 32], u64),
    /// The path the file records as its own, as the file spells it, where
    /// the move rewrites it.
    pub old_token: Option<String>,
}

/// One entry of the editor store a move renames where it stands, in the
/// place of carrying the files under it one by one: the store's name of a
/// file the move carries, or a directory above such names, which the
/// destination's name in the store spells otherwise. The entry goes
/// through a name of the move's own in the store's `moves-tmp` directory
/// between its two names, which the move's record names as
/// `moves-tmp/<intent id>-a<k>`, `k` the alias's place in the manifest's
/// sequence. The files under `to` are then the same files before the
/// move and after it: none is created at its new name or removed at its
/// old one.
#[derive(Clone, Debug)]
pub struct MoveAlias {
    /// The entry's name before the move, relative to the store's root, as
    /// the store spells it.
    pub from: String,
    /// The name it takes, in the same directory: the new name of a file
    /// the move carries ([`MovedPart`]), or a directory above it, as the
    /// destination spells it.
    pub to: String,
}

/// What [`MovePlan::read_sources`] read for one plan: the manifest, found
/// valid, and what each file it represents is sealed as. It holds no
/// handle and stands for nothing on disk: dropped, it leaves nothing
/// behind. Only the plan it was read for seals it.
#[derive(Debug)]
pub struct SourceEvidence {
    manifest: MoveManifest,
    /// One for each source of the manifest, in its sequence.
    sources: Vec<SourceImage>,
    nonce: u64,
}

impl MovePlan {
    /// The plan of a move that takes no record.
    fn unrecorded(from: String, to: String, noop: bool) -> Self {
        Self {
            from,
            to,
            noop,
            sealing: None,
        }
    }

    /// Whether planning proved the rename unnecessary. A second name
    /// for the source can be a hard link or a change of stored case.
    /// Only the former can skip both the flush and the rename.
    pub fn is_noop(&self) -> bool {
        self.noop
    }

    /// The refusal of a plan that takes no record to be read for or
    /// sealed.
    fn takes_no_record(&self) -> ChanError {
        ChanError::Io(format!(
            "the move of {} to {} takes no record: it is renamed as any entry is",
            self.from, self.to
        ))
    }

    /// How the move is carried out: [`MoveArm::Stable`] for a move that is
    /// recorded, which this plan seals, and [`MoveArm::Fallback`] for one
    /// that is renamed as any entry is, which this plan refuses to read
    /// for and to seal.
    pub fn arm(&self) -> MoveArm {
        match self.sealing {
            Some(_) => MoveArm::Stable,
            None => MoveArm::Fallback,
        }
    }

    /// The private names reserved for the move, as paths relative to the
    /// workspace root: the one in the source's folder, the one in the
    /// destination's, then the spare in the source's folder, each where
    /// the plan reserved one. Nothing is at any of them yet.
    pub fn reserved(&self) -> Vec<String> {
        let Some(sealing) = &self.sealing else {
            return Vec::new();
        };
        let (source, destination) = (folder_of(&self.from), folder_of(&self.to));
        let names = [
            (source, &sealing.private_leaf),
            (destination, &sealing.probe_leaf),
            (source, &sealing.case_spare),
        ];
        let under = |(folder, leaf): (&str, &Option<String>)| {
            let leaf = leaf.as_ref()?;
            Some(if folder.is_empty() {
                leaf.clone()
            } else {
                format!("{folder}/{leaf}")
            })
        };
        names.into_iter().filter_map(under).collect()
    }

    /// Read what the move is sealed with: check `manifest`, observe every
    /// file it represents, and measure the records the move can write.
    ///
    /// In this order, and nothing is read before the manifest is found
    /// valid. The manifest is refused where a move record of it would be
    /// refused by a reader: a path not spelled as it is stored, a path
    /// that is not the source or under it, a new path that is not that
    /// path under the destination, a list out of its sequence or with a
    /// path twice, a history without a document as its source, a scene
    /// without a drawing as its source, an epoch or a name of the wrong
    /// shape, a root of the histories declared to go through a name
    /// between (`lineage_tmp`) whose two names, the directories of the
    /// histories of the source and of the destination, are not in one
    /// directory, or by a manifest that declares no history, neither in
    /// `lineages` nor as a part that is a history's record or tail. An
    /// entry of the store renamed where it stands (`aliases`) is refused
    /// unless its two names are in one directory with another last
    /// component, each name of the aliases once, its `to` the new name of
    /// a document's record or journal or of a drawing's record the
    /// manifest carries, or for a folder's move a directory above that name
    /// no higher than the destination's own directory in the store (for a
    /// file's move, that name alone), or a name under the
    /// destination's directory of histories, which holds a history's
    /// record or tail the manifest carries; and an alias may not lie under
    /// the old name of an alias before it. The names between are the
    /// move's own: the record built here to be checked and measured names
    /// them for a placeholder id as long as the id the seal mints, so the
    /// names count in the measure below as they do in the sealed record.
    /// It is also refused where a journal is carried without the record
    /// of its document.
    ///
    /// Then each represented file is observed once
    /// ([`Landed::observe`]): read whole, by its exact spelling, in the
    /// root's volume. A file with no vouched image must be read, and must
    /// be on the device of the workspace root. A file with one is sealed
    /// as read where the observation proves that image, and as the image
    /// otherwise, whatever the observation found; an image that is not of
    /// an entry of this workspace root is refused.
    ///
    /// Last, the move is refused
    /// ([`ChanError::WriteTooLarge`]) where its open record with every
    /// history landed, its done record, or a held envelope of it with a
    /// draft for every represented path would be longer than a record may
    /// be.
    ///
    /// The call writes no record, makes no file and syncs nothing, and the
    /// value it answers holds no handle. A plan that takes no record
    /// ([`arm`](Self::arm)) refuses.
    pub fn read_sources(
        &self,
        workspace: &Workspace,
        manifest: MoveManifest,
    ) -> Result<SourceEvidence> {
        let Some(sealing) = &self.sealing else {
            return Err(self.takes_no_record());
        };
        let fs = &workspace.fs;
        let refused = |why: &str| {
            ChanError::Io(format!(
                "the manifest of the move of {} to {} is refused: {why}",
                self.from, self.to
            ))
        };
        if let Some(why) = Self::misplaced(&manifest) {
            return Err(refused(why));
        }
        // A record of the manifest with nothing read yet: what a reader
        // would refuse of it is refused here.
        let unread = SourceImage {
            stamp: sealing.witness.root_number.stamp(),
            len: 0,
            sha256: [0; 32],
        };
        let unread = vec![unread; manifest.sources.len()];
        let draft = MoveIntent::open(&self.parts(sealing, UNSEALED_ID, &manifest, &unread, 0))
            .map_err(refused)?;
        drop(unread);

        let mut sources = Vec::with_capacity(manifest.sources.len());
        for source in &manifest.sources {
            move_point!(fs.root(), &source.path, SourceLook).map_err(|error| {
                let context = format!("observing the represented file {}", source.path);
                ChanError::io_with_context(error, context)
            })?;
            let observed = Landed::observe(workspace, &source.path);
            sources.push(sealing.sealed(source, &observed)?);
        }

        let longest = draft.longest_record(&sources).map_err(refused)?;
        if longest > RECOVERY_RECORD_LIMIT {
            return Err(ChanError::WriteTooLarge {
                kind: "move record",
                size: longest,
                limit: RECOVERY_RECORD_LIMIT,
            });
        }
        Ok(SourceEvidence {
            manifest,
            sources,
            nonce: sealing.nonce,
        })
    }

    /// Why `manifest` is refused by a rule a reader of a record does not
    /// ask, or `None`: a journal carried without its document's record.
    fn misplaced(manifest: &MoveManifest) -> Option<&'static str> {
        let of = |kind: PartKind| manifest.files.iter().filter(move |part| part.part == kind);
        let documents: std::collections::HashSet<&str> = of(PartKind::Document)
            .map(|part| part.path.as_str())
            .collect();
        if !of(PartKind::Journal).all(|part| documents.contains(part.path.as_str())) {
            return Some("a journal is carried without the record of its document");
        }
        None
    }

    /// What the open record of this move is built from, with `sources` as
    /// what each file `manifest` represents is sealed as.
    fn parts<'a>(
        &'a self,
        sealing: &'a Sealing,
        intent_id: &'a str,
        manifest: &'a MoveManifest,
        sources: &'a [SourceImage],
        created_at: u64,
    ) -> OpenParts<'a> {
        OpenParts {
            intent_id,
            src: &self.from,
            dst: &self.to,
            folder: sealing.folder,
            case_only: sealing.case_only,
            witness: &sealing.witness,
            parents: sealing.parents,
            private_leaf: sealing.private_leaf.as_deref(),
            probe_leaf: sealing.probe_leaf.as_deref(),
            case_spare: sealing.case_spare.as_deref(),
            manifest,
            sources,
            created_at,
        }
    }

    /// Seal the move: write its open record and, for a regular file on
    /// Unix, make its placeholder and record that placeholder's witness.
    /// `evidence` is what [`read_sources`](Self::read_sources) of this
    /// very plan answered; it may have aged, and no represented file is
    /// read again: a file that changed since is sealed as it was read.
    ///
    /// In this order:
    ///
    /// 1. What the plan saw must still stand: the evidence is this plan's;
    ///    the folder of the source and the folder of the destination,
    ///    walked to with no link followed, are the directories the plan
    ///    numbered; and the source's name holds the entry the plan
    ///    numbered. Anything else is `Unsealed`
    ///    ([`ChanError::WriteConflict`] for a tree that changed), with
    ///    nothing written.
    /// 2. The move is given an id no value of this process owns, and is
    ///    owned by the value answered from here on.
    /// 3. Its open record is created in the workspace's editor store with
    ///    the next place in the store's sequence
    ///    ([`MoveStore`]): synced in a temporary, given its name only
    ///    while nothing has it, its directory and the store's root synced
    ///    (on Unix), and read back. A record that was not written is
    ///    `Unsealed`; one that may be written is `Uncertain`.
    ///
    /// A folder, and every entry off Unix, is sealed there. For a regular
    /// file on Unix:
    ///
    /// 4. The placeholder is made at the private name in the source's
    ///    folder, or at the spare where the move changes only the stored
    ///    case of the name: an empty file with no permission bits, by a
    ///    create that takes the name only while nothing has it. A name
    ///    that holds an entry is another program's: it is left untouched,
    ///    and the seal ends as below
    ///    ([`ChanError::PathAlreadyExists`] naming it).
    /// 5. The placeholder is synced, its folder is synced, and its name
    ///    must hold the file its handle made.
    /// 6. The open record is replaced, only over its own bytes, by one
    ///    that holds the placeholder's whole number, with the same syncs
    ///    as its creation. A replacement that is not done is tried once
    ///    more, which proves a record that was written and writes one that
    ///    was not.
    ///
    /// A seal that fails after its open record was written ends itself in
    /// the same call: its own placeholder is unlinked while its name still
    /// holds the file the handle made, the folder is synced and the name
    /// looked at again, and then the open record is removed, its absence
    /// synced. Where all of that is done the answer is `Unsealed`, and
    /// nothing of the move is on disk. Where any of it is not, the answer
    /// is `Uncertain` with the sealed value, which keeps the placeholder's
    /// handle while the record does not witness it:
    /// [`SealedMove::unwind`] ends it later, or dropping it leaves it to
    /// recovery.
    ///
    /// `Ok` is a move whose open record is at its name, durably on Unix,
    /// with its placeholder witnessed where it has one. A plan that takes
    /// no record ([`arm`](Self::arm)) is `Unsealed`.
    pub fn seal(
        self,
        workspace: &Workspace,
        evidence: SourceEvidence,
    ) -> std::result::Result<SealedMove, MoveFault> {
        let Some(sealing) = &self.sealing else {
            return Err(MoveFault::Unsealed(self.takes_no_record()));
        };
        let fs = &workspace.fs;
        let source_folder = match sealing.stands(fs, &self.from, &self.to, &evidence) {
            Ok(folder) => folder,
            Err(error) => return Err(MoveFault::Unsealed(error)),
        };
        let store = match workspace.move_store() {
            Ok(store) => store,
            Err(error) => return Err(MoveFault::Unsealed(error)),
        };
        let (intent_id, owner) = loop {
            let minted = mint_id();
            if let Some(owner) = store.own(&minted) {
                break (minted, owner);
            }
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let created_at = now.map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
        let parts = self.parts(
            sealing,
            &intent_id,
            &evidence.manifest,
            &evidence.sources,
            created_at,
        );
        let mut open = match MoveIntent::open(&parts) {
            Ok(open) => open,
            Err(why) => {
                return Err(MoveFault::Unsealed(ChanError::Io(format!(
                    "the move of {} to {} is not sealed: {why}",
                    self.from, self.to
                ))))
            }
        };
        let written = store.seal_open(&mut open);
        let sealed = SealedMove {
            open,
            unproved: None,
            _owner: owner,
            #[cfg(unix)]
            placeholder: None,
            needs_spare: false,
        };
        match written {
            Outcome::Done(()) => {}
            Outcome::NotDone(error) => return Err(MoveFault::Unsealed(error)),
            Outcome::Unknown(error) => {
                return Err(MoveFault::Uncertain {
                    error,
                    sealed: Box::new(sealed),
                })
            }
        }
        #[cfg(unix)]
        let sealed = sealed.with_placeholder(fs, store, &source_folder)?;
        drop(source_folder);
        Ok(sealed)
    }
}

impl Sealing {
    /// What the represented file `source` is sealed as, `observed` being
    /// its one observation: the file as read, or the image its caller
    /// vouches for it by where the observation does not prove that image.
    fn sealed(&self, source: &MoveSource, observed: &Observed) -> Result<SourceImage> {
        let path = &source.path;
        let root_number = &self.witness.root_number;
        if let Some(vouched) = &source.vouched {
            if observed.against(vouched) != Proof::Proved {
                // The image is carried as it was vouched for. A record
                // puts every file it names on the device of its root, so
                // the image must be of an entry of this root, and is
                // stamped with the root's device as it is numbered now.
                let recorded = vouched.root.as_ref();
                let rooted = vouched.rooted
                    && recorded.is_some_and(|root| root_matches(root, &self.domain, root_number));
                if !rooted {
                    return Err(ChanError::Io(format!(
                        "the image vouched for {path} is not of an entry of this workspace root"
                    )));
                }
                let mut stamp = root_number.stamp();
                stamp.id.clone_from(&vouched.stamp.id);
                return Ok(SourceImage {
                    stamp,
                    len: vouched.size(),
                    sha256: vouched.sha256(),
                });
            }
        }
        let read = match &observed.observation {
            Observation::Read(read) => read,
            Observation::Unproved(why) => {
                return Err(ChanError::Io(format!(
                    "the represented file {path} is not sealed: its observation found {}",
                    found(*why)
                )))
            }
            Observation::Unobserved(_, error) => {
                return Err(ChanError::Io(format!(
                    "the represented file {path} is not sealed: it was not observed: {error}"
                )))
            }
        };
        if read.number.device() != root_number.device() {
            return Err(ChanError::Io(format!(
                "the represented file {path} is not sealed: it is not on the device of the \
                 workspace root"
            )));
        }
        Ok(SourceImage {
            stamp: read.number.stamp(),
            len: read.stat.size,
            sha256: read.sha256,
        })
    }

    /// Check, for a seal, that what this plan saw still stands, and answer
    /// the folder that holds the source's name, opened as the directory
    /// the plan numbered: `evidence` was read for this plan; the folders
    /// of `from` and of `to` are the directories the plan numbered
    /// ([`sealed_folder`]); and the name `from` holds the entry the plan
    /// numbered. No represented file is read.
    fn stands(
        &self,
        fs: &RootedFs,
        from: &str,
        to: &str,
        evidence: &SourceEvidence,
    ) -> Result<cap_std::fs::Dir> {
        let looked = |error: std::io::Error| {
            ChanError::io_with_context(error, format!("checking the source {from} before its seal"))
        };
        move_point!(fs.root(), from, SealCheck).map_err(looked)?;
        if evidence.nonce != self.nonce {
            return Err(ChanError::Io(format!(
                "the evidence given for the move of {from} was read for another plan"
            )));
        }
        let source_folder = sealed_folder(fs, folder_of(from), self.parents.0)?;
        drop(sealed_folder(fs, folder_of(to), self.parents.1)?);
        let source = NameAt {
            fs,
            parent: &source_folder,
            rel: from,
        };
        let named = look_named(&source).map_err(looked)?;
        if named.map(|(number, _)| number) != Some(self.witness.entry) {
            return Err(ChanError::WriteConflict {
                current_mtime_ns: None,
            });
        }
        Ok(source_folder)
    }
}

/// Open the folder at `dirs`, a root-relative path of directories, as the
/// directory a move numbered `sealed`: walked to with no link followed
/// ([`RootedFs::open_folder_exact`]), its whole number the one given. A
/// path that leads to no folder, or to another directory, is
/// [`ChanError::WriteConflict`].
fn sealed_folder(fs: &RootedFs, dirs: &str, sealed: FileNumber) -> Result<cap_std::fs::Dir> {
    match fs.open_folder_exact(dirs) {
        Ok(Some((folder, number))) if number == sealed => Ok(folder),
        Ok(_) => Err(ChanError::WriteConflict {
            current_mtime_ns: None,
        }),
        Err(error) => {
            let folder = if dirs.is_empty() {
                "the workspace root"
            } else {
                dirs
            };
            let context = format!("opening {folder} as a folder of a move");
            Err(ChanError::io_with_context(error, context))
        }
    }
}

/// A move whose open record was written ([`MovePlan::seal`]), and that is
/// not published: [`Workspace::publish_move`] moves its entry, and until
/// that answers `Ok` the value is what the move is known by. The value
/// owns its move in this process for as long as it lives: no other value
/// is given the move meanwhile, and dropping it, alone or inside the fault
/// that carries it, leaves the move to recovery with its record, whatever
/// it made and wherever its entry is as they are.
#[derive(Debug)]
pub struct SealedMove {
    /// The open record as this value last knew it written.
    open: MoveIntent,
    /// The record that takes its place, where the write of it is not
    /// proved: the name may hold either.
    unproved: Option<MoveIntent>,
    _owner: LiveOwner,
    /// The placeholder this value made, kept while no proved record
    /// witnesses it: its handle is the only proof that the file is this
    /// move's.
    #[cfg(unix)]
    placeholder: Option<OwnedPlaceholder>,
    /// Set where a publication of this value answered
    /// [`MoveFault::NeedsSpare`], and cleared once a later publication took
    /// a leg or the spare was switched in: while it is set nothing of the
    /// move was moved, and only then may the spare be switched in.
    needs_spare: bool,
}

/// Why a step of a move did not go through, and what stands of the move.
#[derive(Debug)]
pub enum MoveFault {
    /// The move is not sealed: no record of it is at its name and nothing
    /// of it is on disk.
    Unsealed(ChanError),
    /// The move's record may stand, and with it what the move made: its
    /// placeholder may be at its private name, a change of its record may
    /// be unproved, its entry may be at its destination or under a
    /// private name its record names. Nothing may be decided from it.
    /// [`SealedMove::unwind`] ends a move whose entry is still at its
    /// source, and can be called again after any failure; it refuses for
    /// as long as what it found stands: the entry at its destination, an
    /// entry it cannot prove its own at a private name, a source that
    /// holds nothing. Dropping the value leaves the move to recovery.
    Uncertain {
        error: ChanError,
        sealed: Box<SealedMove>,
    },
    /// The filesystem has no rename that refuses an existing name, and the
    /// move changes the stored case of a regular file's name: nothing was
    /// moved. [`SealedMove::switch_spare`] makes the move one that goes by
    /// links, and [`Workspace::publish_move`] is then called again;
    /// [`SealedMove::unwind`] ends it.
    NeedsSpare(Box<SealedMove>),
    /// The move is not published, its record stands, and a look made after
    /// the last step found where everything is: the entry at its source,
    /// or with [`ChanError::WriteConflict`] another program's entry there,
    /// the destination not holding the entry, and each private name
    /// holding nothing or what the record seals there. `error` says why.
    /// [`SealedMove::unwind`] ends the move.
    Unpublished {
        error: ChanError,
        sealed: Box<SealedMove>,
    },
}

/// How a move's entry was taken to its destination
/// ([`Workspace::publish_move`]), or that a replay found it there
/// ([`Workspace::replay_moves`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoveLeg {
    /// By one rename that refuses an existing destination.
    Native,
    /// By links, through the move's private name: a regular file on a
    /// filesystem with no such rename.
    Link,
    /// By two renames through the move's private name: a move that
    /// changes only the stored case of the entry's name.
    CaseOnly,
    /// The leg of a value [`Workspace::replay_moves`] handed back: a rename
    /// of an earlier process took the entry to its destination.
    Replayed,
}

/// A move whose entry is at its destination
/// ([`Workspace::publish_move`], or [`Workspace::replay_moves`] for a move
/// an earlier process published), its record at its name. The value owns
/// its move in this process as the sealed value did, or as the replay
/// that handed it back did, for as long as it lives, and finishes it in
/// this order: the root of its histories
/// ([`install_root`](Self::install_root)), each part
/// ([`verified_parts`](Self::verified_parts)), the installed switch
/// ([`mark_installed`](Self::mark_installed)), the files at the source's
/// names ([`remove_sources`](Self::remove_sources)) and the done record
/// ([`commit`](Self::commit)). Dropping it at any point leaves the move to
/// recovery as it stands: its entry at the destination, its record open,
/// installed or done, the root of its histories, its parts and the
/// source's files wherever the calls made so far left them.
#[derive(Debug)]
pub struct PublishedMove {
    /// The move's record, as this value last proved it written: the open
    /// record its sealed value wrote or its replay proved, then the
    /// installed one, then the done one.
    open: MoveIntent,
    leg: MoveLeg,
    /// Whether [`install_root`](Self::install_root) answered `Done` in this
    /// value.
    root_installed: bool,
    /// The first step of the cursor of verified parts not installed yet
    /// ([`VerifiedParts`]).
    position: usize,
    /// Whether a cursor answered that no step is left, after the root was
    /// installed in this value.
    ended: bool,
    /// What each represented file was found to be, by its place in the
    /// record's sources, once its step was installed.
    relations: Vec<Option<Relation>>,
    /// A record of this move whose write is not proved: the name may hold
    /// it or `open`, and the next call that writes settles it first.
    unproved: Option<MoveIntent>,
    /// How many keys of the source's files, documents and drawings in the
    /// record's sequence, are removed.
    keys_removed: usize,
    /// Whether [`remove_sources`](Self::remove_sources) found no source
    /// file left.
    sources_removed: bool,
    /// The value's hold on its move, in the set of the move store that
    /// sealed it or replayed it.
    owner: LiveOwner,
}

/// What a file a move represents is at its destination, against the image
/// the move's record seals it as ([`PublishedMove::mark_installed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Relation {
    /// The sealed file, holding the sealed bytes.
    Same,
    /// The sealed file, holding other bytes.
    Rewritten,
    /// Another file, nothing, an entry that is not a regular file of the
    /// workspace root's volume, spelled as the destination is, or a file a
    /// look does not read: longer than a look's bound, or not text.
    Contradicted,
}

/// The parts of a published move, one at a time, each read and verified
/// before it is handed out ([`PublishedMove::verified_parts`]): the entries
/// of the editor store renamed where they stand, the histories' files at
/// the root's new name, each document's journal and then its record, each
/// drawing's record, and last each file the move represents, at its
/// destination.
pub struct VerifiedParts<'a> {
    published: &'a mut PublishedMove,
    workspace: &'a Workspace,
    /// Whether this cursor answered an error or the end.
    over: bool,
}

/// One part of a published move, read and verified ([`VerifiedParts`]).
#[derive(Debug)]
pub struct VerifiedPart {
    intent_id: String,
    /// Its step in the move's cursor.
    position: usize,
    kind: Option<PartKind>,
    path: String,
    new_path: String,
    bytes: Vec<u8>,
    found: Found,
}

/// What the cursor's `next_part` found of one step, and so what its install
/// does.
#[derive(Debug)]
enum Found {
    /// An entry renamed where it stands, wherever its renames left it.
    Alias,
    /// A file of the store the move does not carry by an alias, read at
    /// its name before the move holding its image before it, or at its new
    /// name holding its image after it.
    Fresh { after: bool },
    /// A file an alias carries, read at its new name holding its image
    /// before the move or after it.
    Carried { after: bool },
    /// A history's file at the root's new name, which the root's move took
    /// there.
    InRoot,
    /// A file the move represents, and what it is at its destination.
    Related(Relation),
}

/// One step of a published move's cursor, by its place among the
/// record's aliases, files or sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Alias(usize),
    Part(usize),
    Source(usize),
}

/// The steps of the cursor of the move `open` records, in their order:
/// its aliases, parents first; the histories' files; each document's
/// journal and then its record; each drawing's record; each represented
/// file.
fn items(open: &MoveIntent) -> Vec<Item> {
    let parts: Vec<RecordedPart<'_>> = open.parts().collect();
    let mut items: Vec<Item> = (0..open.aliases().count()).map(Item::Alias).collect();
    let of = |kinds: &[PartKind]| {
        let placed = parts.iter().enumerate();
        let picked: Vec<usize> = placed
            .filter(|(_, part)| kinds.contains(&part.part()))
            .map(|(at, _)| at)
            .collect();
        picked
    };
    items.extend(
        of(&[PartKind::Lineage, PartKind::Tail])
            .into_iter()
            .map(Item::Part),
    );
    let mut pairs = of(&[PartKind::Document, PartKind::Journal]);
    let journal_first = |at: &usize| {
        let part = &parts[*at];
        (part.path(), part.part() == PartKind::Document)
    };
    pairs.sort_by(|one, other| journal_first(one).cmp(&journal_first(other)));
    items.extend(pairs.into_iter().map(Item::Part));
    items.extend(of(&[PartKind::Scene]).into_iter().map(Item::Part));
    items.extend((0..open.sources().count()).map(Item::Source));
    items
}

/// The files of the store at the source's names that the move `open`
/// records, by key in the record's sequence: each document's record and
/// then its journal, each drawing's record, by their place among the
/// record's files.
fn source_keys(open: &MoveIntent) -> Vec<Vec<usize>> {
    let mut keys: Vec<Vec<usize>> = Vec::new();
    let mut last: Option<&str> = None;
    for (at, part) in open.parts().enumerate() {
        if !matches!(
            part.part(),
            PartKind::Document | PartKind::Journal | PartKind::Scene
        ) {
            continue;
        }
        match keys.last_mut() {
            Some(key) if last == Some(part.path()) => key.push(at),
            _ => keys.push(vec![at]),
        }
        last = Some(part.path());
    }
    keys
}

/// The number of the entry a look found, of whatever spelling.
fn number_of(spelled: Spelled) -> Option<FileNumber> {
    match spelled {
        Spelled::Listed { number, .. } | Spelled::Folded { number } => Some(number),
        Spelled::Absent => None,
    }
}

fn held_conflict() -> ChanError {
    ChanError::WriteConflict {
        current_mtime_ns: None,
    }
}

/// Every spelling a carried file can occupy, walking the alias legs
/// backwards from the destination, children before parents.
fn carried_names(new: &str, aliases: &[(&str, &str, &str)]) -> Vec<String> {
    let mut rel = new.to_string();
    let mut names = vec![rel.clone()];
    for &(from, to, tmp) in aliases.iter().rev() {
        if let Some(rest) = rel
            .strip_prefix(to)
            .filter(|r| r.is_empty() || r.starts_with('/'))
        {
            names.push(format!("{tmp}{rest}"));
            rel = format!("{from}{rest}");
            names.push(rel.clone());
        }
    }
    names
}

impl HeldMove {
    fn locations(&self, path: &crate::HeldPath, kind: PartKind) -> Result<Vec<String>> {
        let open = self.open();
        let new = part_rel(&path.new_path, kind)?;
        let mut names = carried_names(&new, &open.aliases().collect::<Vec<_>>());
        if matches!(kind, PartKind::Lineage | PartKind::Tail) {
            if let Some(tmp) = open.lineage_tmp() {
                let root = lineage_root(open.dst(), open.is_folder())?;
                let rest = new.strip_prefix(&root).ok_or_else(held_conflict)?;
                names.push(format!("{tmp}{rest}"));
            }
        }
        let old = part_rel(&path.path, kind)?;
        if !names.contains(&old) {
            names.push(old);
        }
        Ok(names)
    }

    /// Read one part of a pending path through the move's hashes. The
    /// answer gives its location and its original bytes, even for a copy
    /// whose path token has already changed. Every copy must agree. None
    /// means the move declared no such part and every location was empty.
    pub fn read_part(
        &self,
        store: &crate::SidecarStore,
        path: &str,
        kind: PartKind,
    ) -> Result<Option<(String, Vec<u8>)>> {
        let row = self
            .paths()
            .iter()
            .find(|p| p.path == path && p.phase == crate::HeldPhase::Pending)
            .ok_or_else(held_conflict)?;
        let part = self
            .open()
            .parts()
            .find(|p| p.path() == path && p.part() == kind);
        let mut answer = None;
        let mut listed = Vec::new();
        let mut folded = Vec::new();
        for name in self.locations(row, kind)? {
            let spelling = store.spelled(&name)?;
            let Some(number) = number_of(spelling) else {
                continue;
            };
            if !exact_part(store, &name, spelling)? {
                folded.push(number);
                continue;
            }
            listed.push(number);
            let part = part.as_ref().ok_or_else(held_conflict)?;
            let StrictRead::Bytes(bytes) = store.read_strict(&name, RECOVERY_RECORD_LIMIT)? else {
                return Err(held_conflict());
            };
            let bytes = if part.is_before(&bytes) {
                bytes
            } else {
                inverted(part, &bytes)?
            };
            answer = Some((name, bytes));
        }
        if part.is_some() && answer.is_none() || folded.iter().any(|n| !listed.contains(n)) {
            return Err(held_conflict());
        }
        Ok(answer)
    }

    pub(crate) fn remove_parts(&self, store: &crate::SidecarStore, path: &str) -> Result<()> {
        let row = self
            .paths()
            .iter()
            .find(|p| p.path == path && p.phase == crate::HeldPhase::Retiring)
            .ok_or_else(held_conflict)?;
        for kind in [
            PartKind::Document,
            PartKind::Scene,
            PartKind::Journal,
            PartKind::Tail,
            PartKind::Lineage,
        ] {
            let part = self
                .open()
                .parts()
                .find(|p| p.path() == path && p.part() == kind);
            let locations = self.locations(row, kind)?;
            for name in &locations {
                if !exact_part(store, name, store.spelled(name)?)? {
                    continue;
                }
                let part = part.as_ref().ok_or_else(held_conflict)?;
                let StrictRead::Bytes(bytes) = store.read_strict(name, RECOVERY_RECORD_LIMIT)?
                else {
                    return Err(held_conflict());
                };
                if !part.is_before(&bytes) && !part.is_after(&bytes) {
                    return Err(held_conflict());
                }
                store.remove_checked(name, &bytes).into_result()?;
            }
            for name in locations {
                store.prove_absent(&name).into_result()?;
            }
        }
        Ok(())
    }

    /// Clear one private debt only once a fresh walk in the sealed parent
    /// proves it absent or proves another occupant. A reservation has no
    /// witness, so an occupied reservation always keeps its locator.
    pub fn clear_resolved_debt(&self, workspace: &Workspace) -> Result<Self> {
        use crate::move_replay::{private_findings, root_proves, sealed_parent};
        use crate::rooted_fs::PrivateLook;
        let fs = &workspace.fs;
        let root = root_proves(fs, self.open())?.ok_or_else(held_conflict)?;
        for finding in private_findings(fs, self.open()) {
            let Some(debt) = self.debts().iter().find(|d| d.path() == finding.path) else {
                continue;
            };
            if !sealed_parent(self.open(), &finding, &root) {
                continue;
            }
            let parent = match finding.look {
                PrivateLook::Absent { parent } => parent,
                PrivateLook::Occupied { parent, number, .. }
                    if debt.witness().is_some_and(|stamp| {
                        number.device() == root.device() && number.stamp().id != stamp.id
                    }) =>
                {
                    parent
                }
                _ => continue,
            };
            let folder = folder_of(debt.path());
            let Some((dir, number)) = fs.open_folder_exact(folder)? else {
                continue;
            };
            if number != parent {
                continue;
            }
            move_point!(fs.root(), folder, PrivateRemoveSync)?;
            fs_ops::sync_dir_observed(&dir)?;
            let same = match (finding.look, fs.look_private(debt.path())) {
                (PrivateLook::Absent { .. }, PrivateLook::Absent { parent: now }) => now == parent,
                (
                    PrivateLook::Occupied { number, .. },
                    PrivateLook::Occupied {
                        parent: now,
                        number: other,
                        ..
                    },
                ) => now == parent && number == other,
                _ => false,
            };
            if same {
                return workspace
                    .move_store()?
                    .clear_private_debt(self, debt.path())
                    .into_result();
            }
        }
        Err(held_conflict())
    }
}

/// A folded lookup is never a license to unlink the other spelling.
/// Check each component of an occupied path, including the directory
/// under which a case-only folder move carries a whole subtree.
fn exact_part(store: &crate::SidecarStore, name: &str, spelling: Spelled) -> Result<bool> {
    if !matches!(spelling, Spelled::Listed { .. }) {
        return Ok(false);
    }
    for (at, _) in name.match_indices('/') {
        if store.aliases(&name[..at])? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Undo a move of the editor store after its user entry was proved
/// durable at the source. An interruption can leave any prefix of these
/// steps visible. Prove the entire source set before deleting even the
/// first copy at the destination.
pub(crate) fn reverse_store(
    store: &crate::SidecarStore,
    open: &MoveIntent,
) -> std::result::Result<(), PendingCause> {
    let failed = |cause| {
        move |error: ChanError| {
            tracing::warn!(intent = open.intent_id(), %error, "restoring a move's editor store");
            cause
        }
    };
    let damaged = failed(PendingCause::DamagedPart);
    let unobserved = failed(PendingCause::Unobserved);
    let parts: Vec<_> = open.parts().collect();
    let aliases: Vec<_> = open.aliases().collect();
    let mut copies = Vec::new();
    for step in items(open).into_iter().rev() {
        let Item::Part(at) = step else { continue };
        let part = &parts[at];
        if matches!(part.part(), PartKind::Lineage | PartKind::Tail) {
            continue;
        }
        let old = part_rel(part.path(), part.part()).map_err(damaged)?;
        let new = part_rel(part.new_path(), part.part()).map_err(damaged)?;
        if open.carries(&new) {
            restore_carried(store, part, &aliases, &old, &new).map_err(damaged)?;
        } else {
            restore_copy(store, part, &old, &new).map_err(damaged)?;
            copies.push((part, old, new));
        }
    }

    // An alias may be under the destination name of an earlier one.
    // Put children back before changing the spelling of their parent.
    for (from, to, tmp) in aliases.into_iter().rev() {
        store
            .relocate(to, Some(tmp), from, Relocated::DirectoryOrFile)
            .into_result()
            .map_err(unobserved)?;
    }
    if open.declares_history() {
        let from = lineage_root(open.src(), open.is_folder()).map_err(unobserved)?;
        let to = lineage_root(open.dst(), open.is_folder()).map_err(unobserved)?;
        move_point!(store.root(), open.src(), ReverseRoot)
            .map_err(ChanError::from)
            .map_err(unobserved)?;
        store
            .relocate(&to, open.lineage_tmp(), &from, Relocated::Directory)
            .into_result()
            .map_err(unobserved)?;
    }
    for part in &parts {
        let rel = part_rel(part.path(), part.part()).map_err(damaged)?;
        let new = part_rel(part.new_path(), part.part()).map_err(damaged)?;
        if matches!(part.part(), PartKind::Lineage | PartKind::Tail) || open.carries(&new) {
            let bytes = before_image(store, part, &rel).map_err(damaged)?;
            store.reprove(&rel, &bytes).into_result().map_err(damaged)?;
        }
    }
    for (part, old, new) in copies {
        drop_copy(store, part, &old, &new).map_err(damaged)?;
    }
    Ok(())
}

/// Restore just the path token, including the exact escapes that were
/// sealed. A journal is identical on both sides of a move.
fn inverted(part: &RecordedPart<'_>, after: &[u8]) -> Result<Vec<u8>> {
    let invalid = || ChanError::WriteConflict {
        current_mtime_ns: None,
    };
    if !part.is_after(after) {
        return Err(invalid());
    }
    let before = match part.old_token() {
        Some(token) if matches!(part.part(), PartKind::Document | PartKind::Scene) => {
            let current = serde_json::to_string(part.new_path()).map_err(|_| invalid())?;
            relocate_token(after, &current, token).ok_or_else(invalid)?
        }
        _ => after.to_vec(),
    };
    if !part.is_before(&before) {
        return Err(invalid());
    }
    Ok(before)
}

fn before_image(
    store: &crate::SidecarStore,
    part: &RecordedPart<'_>,
    rel: &str,
) -> Result<Vec<u8>> {
    match store.read_strict(rel, RECOVERY_RECORD_LIMIT)? {
        StrictRead::Bytes(bytes) if part.is_before(&bytes) => Ok(bytes),
        _ => Err(ChanError::WriteConflict {
            current_mtime_ns: None,
        }),
    }
}

fn restore_copy(
    store: &crate::SidecarStore,
    part: &RecordedPart<'_>,
    old: &str,
    new: &str,
) -> Result<()> {
    let conflict = || ChanError::WriteConflict {
        current_mtime_ns: None,
    };
    let origin = number_of(store.spelled(old)?);
    let target = store.spelled(new)?;
    if matches!(target, Spelled::Folded { .. }) || (origin.is_some() && origin == number_of(target))
    {
        return Err(conflict());
    }
    if origin.is_some() {
        let before = before_image(store, part, old)?;
        store.reprove(old, &before).into_result()?;
    } else {
        let StrictRead::Bytes(bytes) = store.read_strict(new, RECOVERY_RECORD_LIMIT)? else {
            return Err(conflict());
        };
        let before = inverted(part, &bytes)?;
        store.publish_exclusive(old, &before).into_result()?;
    }
    Ok(())
}

fn drop_copy(
    store: &crate::SidecarStore,
    part: &RecordedPart<'_>,
    old: &str,
    new: &str,
) -> Result<()> {
    let conflict = || ChanError::WriteConflict {
        current_mtime_ns: None,
    };
    let source = number_of(store.spelled(old)?).ok_or_else(conflict)?;
    match store.spelled(new)? {
        Spelled::Absent => store.prove_absent(new).into_result(),
        Spelled::Listed { number, .. } if number != source => {
            match store.read_strict(new, RECOVERY_RECORD_LIMIT)? {
                StrictRead::Bytes(bytes) if part.is_after(&bytes) => {
                    store.remove_checked(new, &bytes).into_result()
                }
                _ => Err(conflict()),
            }
        }
        _ => Err(conflict()),
    }
}

/// Walk the possible spellings backwards, including a directory parked
/// under the move's own intermediate. The same file can have two names
/// while a link-based rename is interrupted. Only its alias legs can
/// finish that unlink, and a replacement must not split the links.
fn restore_carried(
    store: &crate::SidecarStore,
    part: &RecordedPart<'_>,
    aliases: &[(&str, &str, &str)],
    old: &str,
    new: &str,
) -> Result<()> {
    let conflict = || ChanError::WriteConflict {
        current_mtime_ns: None,
    };
    let names = carried_names(new, aliases);
    let rel = names.last().expect("the destination is always a candidate");
    let mut holder = None;
    let origin = number_of(store.spelled(old)?);
    let mut number = origin;
    let mut linked = false;
    for name in &names {
        let found = store.spelled(name)?;
        if let Some(other) = number_of(found) {
            if number.is_some_and(|held| held != other) {
                return Err(conflict());
            }
            number = Some(other);
        }
        if matches!(found, Spelled::Listed { .. }) && holder.replace(name).is_some() {
            linked = true;
        }
    }
    let name = holder.ok_or_else(conflict)?;
    if name == rel && origin != number {
        return Err(conflict());
    }
    let StrictRead::Bytes(bytes) = store.read_strict(name, RECOVERY_RECORD_LIMIT)? else {
        return Err(conflict());
    };
    if part.is_before(&bytes) {
        store.reprove(name, &bytes).into_result()?;
    } else if linked {
        return Err(conflict());
    } else {
        let before = inverted(part, &bytes)?;
        store.replace_checked(name, &bytes, &before).into_result()?;
    }
    Ok(())
}

impl PublishedMove {
    /// The value of the move whose open record is `open`, owned through
    /// `owner`, its entry taken to its destination by `leg`: nothing of the
    /// move is finished in it yet.
    fn new(open: MoveIntent, leg: MoveLeg, owner: LiveOwner) -> Self {
        let relations = vec![None; open.sources().count()];
        Self {
            open,
            leg,
            root_installed: false,
            position: 0,
            ended: false,
            relations,
            unproved: None,
            keys_removed: 0,
            sources_removed: false,
            owner,
        }
    }

    /// The move's open record.
    pub fn intent(&self) -> &MoveIntent {
        &self.open
    }

    /// How the entry was taken to its destination.
    pub fn leg(&self) -> MoveLeg {
        self.leg
    }

    /// Take the root of the move's histories in the workspace's editor
    /// store, the directory that holds the histories of the source's
    /// documents, to the name of the destination's, through the name
    /// between that the record declares where it declares one: the move's
    /// own name in the store's `moves-tmp` directory,
    /// `moves-tmp/<intent id>-root`, which no other entry of the store is
    /// given, so each of the two renames takes the root from one directory
    /// of the store to another.
    ///
    /// A move whose record declares no history, neither a moved lineage nor
    /// a part that is a history's record or tail, moves no root: the call
    /// looks at no name of the store and renames and removes nothing, and
    /// whatever stands at the source's name and at the destination's is
    /// left as it is. A history its caller did not declare stays at the
    /// source's name.
    ///
    /// On replay with the installed switch already written, the call
    /// only proves the root at its destination or the absence of every
    /// name. A source or intermediate that still holds it refuses replay.
    ///
    /// For a move still to install, what the store holds at the two or
    /// three names decides, looked at first by its directory's listing and
    /// its number, so a name another spelling of the root answers for is
    /// never taken for an entry of its own. The root is a directory: any
    /// other kind of entry at one of the names refuses the call, before
    /// anything is moved or removed. The root at the source's name
    /// is renamed, to the name between and then to the destination's, each
    /// rename refusing a name that holds anything and followed by the syncs
    /// of both of its directories (on Unix; off Unix a directory sync is no
    /// call) and a look at both names; the first makes `moves-tmp` where it
    /// is absent, and syncs the store's root that holds it (on Unix),
    /// before it renames. Found at the name between, it is proved there
    /// first and then renamed. Found at the destination's name, it is
    /// proved there. Found at no name, the absence of each is made durable
    /// on Unix. A root found where a rename would have put it is proved by
    /// syncing the directory of every name (on Unix; off Unix a directory
    /// sync is no call), and by looking at the names
    /// again, so a rename that an earlier call or process made, and whose
    /// syncs failed or never ran, is `Done` only once those syncs ran in
    /// this call. Where the root is at the source's name or the name
    /// between and the destination's name holds another directory, a tree
    /// of empty directories that the histories of a document once there
    /// left, that tree is removed before the root is renamed onto the name,
    /// each directory after every directory in it and each removal synced
    /// in its directory (on Unix); a tree that holds anything but
    /// directories refuses the root, with nothing removed. Nothing else is
    /// deleted, and nothing is copied or replaced. The call takes no claim
    /// on the move's records, since it writes none: this value is the
    /// move's one owner in the process and the workspace lock keeps every
    /// other process out. `workspace` must be the one whose move store
    /// ([`Workspace::move_store`]) gave this value its move.
    ///
    /// `Done`: the move declares no history, or the root is at the
    /// destination's name, or no name holds it, durably on Unix (off Unix a
    /// directory sync is no call); every later call with that workspace
    /// answers `Done` and does nothing. `NotDone`: the root was not moved
    /// by this call, though empty directories at the destination's name
    /// may have been removed, each removal synced: `workspace` is not the
    /// one whose move store owns the move (nothing is read), the store
    /// could not be opened or looked at, a rename or the first removal
    /// failed with nothing renamed or removed, or what it holds fits no
    /// move of the root (`ChanError::PathAlreadyExists`: two names hold an
    /// entry, the destination's name holds a tree that is not empty
    /// directories alone, one name holds what is not a directory, or a name
    /// answers for an entry that no name of the three holds). `Unknown`: a rename, a removal or a sync
    /// this call made, or a rename it found in place, may not be durable;
    /// the same call again settles it.
    pub fn install_root(&mut self, workspace: &Workspace) -> Outcome<()> {
        if let Err(error) = self.owned(workspace, "installing the histories of") {
            return Outcome::NotDone(error);
        }
        if self.root_installed {
            return Outcome::Done(());
        }
        // A move that declares no history has no root to move: what stands
        // at either name is not its.
        if self.open.declares_history() {
            let store = match workspace.editor_store() {
                Ok(store) => store,
                Err(error) => return Outcome::NotDone(error),
            };
            let folder = self.open.is_folder();
            let roots = (
                lineage_root(self.open.src(), folder),
                lineage_root(self.open.dst(), folder),
            );
            let (from, to) = match roots {
                (Ok(from), Ok(to)) => (from, to),
                (Err(error), _) | (_, Err(error)) => return Outcome::NotDone(error),
            };
            let lineage_tmp = self.open.lineage_tmp();
            // An installed move can only reprove where the root was
            // left. No later process may substitute a new source for it.
            let installed = if self.open.is_installed() {
                let mut gone = vec![from.as_str()];
                gone.extend(lineage_tmp);
                match store.spelled(&to) {
                    Ok(Spelled::Listed {
                        kind: crate::file_identity::EntryKind3::Directory,
                        ..
                    }) => store.reprove_placed(Some(&to), &gone),
                    Ok(Spelled::Absent) => {
                        gone.push(&to);
                        store.reprove_placed(None, &gone)
                    }
                    Ok(_) => Outcome::NotDone(ChanError::PathAlreadyExists(to)),
                    Err(error) => Outcome::NotDone(error),
                }
            } else {
                store.relocate(&from, lineage_tmp, &to, Relocated::Directory)
            };
            match installed {
                Outcome::Done(()) => {}
                other => return other,
            }
        }
        if let Err(error) = move_point!(workspace.fs.root(), self.open.src(), RootInstalled) {
            let context = format!("installing the histories of {}", self.open.src());
            return Outcome::Unknown(ChanError::io_with_context(error, context));
        }
        self.root_installed = true;
        Outcome::Done(())
    }

    /// Refuse a `workspace` that is not the one whose move store
    /// ([`Workspace::move_store`]) gave this value its move, for the call
    /// `doing` names: nothing is read. The hold this value keeps on its
    /// move is in that store's set alone, so it excludes every other value
    /// of the process there and nowhere else.
    fn owned(&self, workspace: &Workspace, doing: &str) -> std::result::Result<(), ChanError> {
        let owned = workspace.move_store.get();
        if owned.is_some_and(|store| self.owner.is_of(store)) {
            return Ok(());
        }
        Err(ChanError::Io(format!(
            "{doing} {}: the move is not owned by the move store of {}",
            self.open.src(),
            workspace.root().display()
        )))
    }

    /// The parts of the move, one at a time, to be verified and installed
    /// in their order ([`VerifiedParts`]): `workspace` must be the one
    /// whose move store gave this value its move. A cursor starts at the
    /// first part this value has not installed, so a new one takes up
    /// where an earlier one stopped. Nothing is read until the cursor's
    /// [`next_part`](VerifiedParts::next_part) is called.
    pub fn verified_parts<'a>(&'a mut self, workspace: &'a Workspace) -> VerifiedParts<'a> {
        VerifiedParts {
            published: self,
            workspace,
            over: false,
        }
    }

    /// Write the installed switch: the move's record is replaced, only over
    /// its own bytes, by one in which every history the move carries landed
    /// as its represented file is sealed, by its number, its length and its
    /// digest, with the version `versions` gives that file's path, `None`
    /// included. The record is synced in a temporary, renamed over its name
    /// with nothing unlinked, its directory and the store's root are
    /// synced (on Unix), and it is read back ([`MoveStore`]). Nothing else
    /// is written.
    ///
    /// Refused, with nothing read or written, unless a cursor of this value
    /// ([`verified_parts`](Self::verified_parts)) answered that no part is
    /// left, after the root of the histories was installed in this value
    /// ([`install_root`](Self::install_root)): every part installed and
    /// every represented file related. Refused too where `versions` has no
    /// entry for the path of a history the move carries.
    ///
    /// `Done` answers each represented file's path with what the file is at
    /// its destination ([`Relation`]), in the record's sequence: the record
    /// is installed at its name, durably on Unix. Every later call answers
    /// the same and writes nothing. `NotDone`: nothing was replaced; a
    /// refusal above, another call that has the move's records, or a name
    /// that holds anything but the record this value last wrote.
    /// `Unknown`: the name may hold either record; the same call again,
    /// with the same versions, settles it, and until then no other step of
    /// the move is taken.
    pub fn mark_installed(
        &mut self,
        workspace: &Workspace,
        versions: &std::collections::HashMap<String, Option<u64>>,
    ) -> Outcome<Vec<(String, Relation)>> {
        if let Err(error) = self.owned(workspace, "installing the move of") {
            return Outcome::NotDone(error);
        }
        if !self.ended {
            return Outcome::NotDone(ChanError::Io(format!(
                "installing the move of {}: its parts are not all verified and installed",
                self.open.src()
            )));
        }
        if self.open.is_installed() {
            return Outcome::Done(self.related());
        }
        let next = match self.open.installed(versions) {
            Ok(next) => next,
            Err(why) => {
                return Outcome::NotDone(ChanError::Io(format!(
                    "installing the move of {}: {why}",
                    self.open.src()
                )))
            }
        };
        if self.unproved.as_ref().is_some_and(|change| *change != next) {
            return Outcome::NotDone(ChanError::Io(format!(
                "installing the move of {}: another change of its record is not proved",
                self.open.src()
            )));
        }
        let store = match workspace.move_store() {
            Ok(store) => store,
            Err(error) => return Outcome::NotDone(error),
        };
        match store.installed(&self.open, &next) {
            Outcome::Done(()) => {
                self.open = next;
                self.unproved = None;
                Outcome::Done(self.related())
            }
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(error) => {
                self.unproved = Some(next);
                Outcome::Unknown(error)
            }
        }
    }

    /// Each represented file's path with what it was found to be, in the
    /// record's sequence, from this value's memory.
    fn related(&self) -> Vec<(String, Relation)> {
        let found = self.open.sources().zip(&self.relations);
        let related =
            found.filter_map(|((path, _, _), relation)| Some((path.to_string(), (*relation)?)));
        related.collect()
    }

    /// The exact document and drawing keys the next removal pass may
    /// touch. The cursor can advance partway even on a failed barrier.
    pub fn remaining_sources(&self, limit: usize) -> Vec<String> {
        let parts: Vec<_> = self.open.parts().collect();
        source_keys(&self.open)
            .iter()
            .skip(self.keys_removed)
            .take(limit)
            .filter_map(|key| parts.get(*key.first()?).map(|part| part.path().to_owned()))
            .collect()
    }

    /// Remove the files the move took from the source's names in the
    /// editor store, at most `keys` documents or drawings in this call, in
    /// the record's sequence, each document's record and then its journal.
    /// `workspace` must be the one whose move store gave this value its
    /// move.
    ///
    /// No file is removed by its name alone. Each is looked at, at its name
    /// before the move and at its new name, by its directory's listing and
    /// its number: a name that holds nothing has its absence made durable,
    /// with nothing unlinked; a name that holds the very file the new name
    /// holds, listed there or answered for by another spelling (a file an
    /// alias carried, or a second name of the new file), is left as it is;
    /// any other file, listed or answered for by another spelling, is read
    /// at the name and unlinked only while it holds exactly its image
    /// before the move, its directory then synced (on Unix). A file of
    /// other bytes is not this move's to remove. Nothing is removed before
    /// the installed switch ([`mark_installed`](Self::mark_installed)) is
    /// written and every part verified in this value, even where the
    /// switch was found already written on replay.
    ///
    /// `Done(n)`: `n` keys are left; `Done(0)` once none is, and every
    /// later call answers it. `NotDone`: no file was removed by this call:
    /// the installed switch is not written, nothing being read, or a file
    /// was not removed before any other was (one of other bytes, a look or
    /// a read that failed). `Unknown`: a removal or a sync may not be
    /// durable, or a file was not removed after this call removed another.
    /// The same call again settles it and goes on from the key it stopped
    /// at, a name found holding nothing having its absence made durable.
    pub fn remove_sources(&mut self, workspace: &Workspace, keys: usize) -> Outcome<usize> {
        if let Err(error) = self.owned(workspace, "removing the source files of") {
            return Outcome::NotDone(error);
        }
        if !self.open.is_installed() || !self.ended {
            return Outcome::NotDone(ChanError::Io(format!(
                "removing the source files of {}: the move is not installed",
                self.open.src()
            )));
        }
        if self.sources_removed {
            return Outcome::Done(0);
        }
        let store = match workspace.editor_store() {
            Ok(store) => store,
            Err(error) => return Outcome::NotDone(error),
        };
        let all = source_keys(&self.open);
        let parts: Vec<RecordedPart<'_>> = self.open.parts().collect();
        let end = all.len().min(self.keys_removed.saturating_add(keys));
        let mut done = self.keys_removed;
        // Whether a file may have been removed in this call: from then on
        // a file not removed leaves the call's effect partly made.
        let mut removed = false;
        for key in all.get(self.keys_removed..end).unwrap_or_default() {
            for part in key.iter().filter_map(|at| parts.get(*at)) {
                let failed = match remove_source(store, part) {
                    Outcome::Done(unlinked) => {
                        removed |= unlinked;
                        continue;
                    }
                    Outcome::NotDone(error) if removed => Outcome::Unknown(error),
                    Outcome::NotDone(error) => Outcome::NotDone(error),
                    Outcome::Unknown(error) => Outcome::Unknown(error),
                };
                self.keys_removed = done;
                return failed;
            }
            done += 1;
        }
        self.keys_removed = done;
        let left = all.len() - done;
        if left == 0 {
            if let Err(error) = move_point!(workspace.fs.root(), self.open.src(), SourcesRemoved) {
                let context = format!("removing the source files of {}", self.open.src());
                return Outcome::Unknown(ChanError::io_with_context(error, context));
            }
            self.sources_removed = true;
        }
        Outcome::Done(left)
    }

    /// Write the done record: the move's installed record is replaced,
    /// only over its own bytes, by its done record, with its completion
    /// time, every history and represented file kept, and the files and
    /// aliases it carried and every private name dropped. The record is
    /// synced in a temporary, renamed over its name with nothing unlinked,
    /// its directory and the store's root are synced (on Unix), and it is
    /// read back ([`MoveStore`]). `workspace` must be the one whose move
    /// store gave this value its move. Refused, with nothing read or
    /// written, until [`remove_sources`](Self::remove_sources) found no
    /// source file left in this value.
    ///
    /// `Done` answers where the move took each history
    /// ([`DoneMapping`]), from the done record: it is at its name, durably
    /// on Unix, and the move is complete. Every later call answers the
    /// same and writes nothing. The value still owns the move until it is
    /// dropped. `NotDone`: nothing was replaced; a refusal above, another
    /// call that has the move's records, or a name that holds anything but
    /// the record this value last wrote. `Unknown`: the name may hold
    /// either record; the same call again settles it, with the same done
    /// record. Where the done record was proved and only the test hook at
    /// the move's end failed, the same call again answers `Done` and does
    /// not reach that hook again.
    pub fn commit(&mut self, workspace: &Workspace) -> Outcome<DoneMapping> {
        if let Err(error) = self.owned(workspace, "completing the move of") {
            return Outcome::NotDone(error);
        }
        if self.open.is_done() {
            return mapping(&self.open);
        }
        if !self.sources_removed {
            return Outcome::NotDone(ChanError::Io(format!(
                "completing the move of {}: its source files are not all removed",
                self.open.src()
            )));
        }
        let unproved = self.unproved.clone().filter(MoveIntent::is_done);
        let next = match unproved {
            Some(done) => done,
            None => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                let completed_at = now.map_or(0, |since| {
                    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                });
                match self.open.done(completed_at) {
                    Ok(done) => done,
                    Err(why) => {
                        return Outcome::NotDone(ChanError::Io(format!(
                            "completing the move of {}: {why}",
                            self.open.src()
                        )))
                    }
                }
            }
        };
        let store = match workspace.move_store() {
            Ok(store) => store,
            Err(error) => return Outcome::NotDone(error),
        };
        match store.completed(&self.open, &next) {
            Outcome::Done(()) => {
                self.open = next;
                self.unproved = None;
            }
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => {
                self.unproved = Some(next);
                return Outcome::Unknown(error);
            }
        }
        if let Err(error) = move_point!(workspace.fs.root(), self.open.src(), Finished) {
            let context = format!("completing the move of {}", self.open.src());
            return Outcome::Unknown(ChanError::io_with_context(error, context));
        }
        mapping(&self.open)
    }
}

/// Where the done record `done` took each history, or why it says none.
fn mapping(done: &MoveIntent) -> Outcome<DoneMapping> {
    match DoneMapping::of(done) {
        Some(mapping) => Outcome::Done(mapping),
        None => Outcome::NotDone(ChanError::Io(format!(
            "the record of the move of {} is not a done record",
            done.src()
        ))),
    }
}

/// Remove the file `part` of a move at its name before the move, by
/// [`PublishedMove::remove_sources`]'s rule, in the editor store `store`.
/// `Done(true)` where the name was found holding the source file and the
/// checked removal answered `Done`, which may have unlinked it;
/// `Done(false)` where nothing was unlinked.
fn remove_source(store: &crate::SidecarStore, part: &RecordedPart<'_>) -> Outcome<bool> {
    let names = (
        part_rel(part.path(), part.part()),
        part_rel(part.new_path(), part.part()),
    );
    let (old, new) = match names {
        (Ok(old), Ok(new)) => (old, new),
        (Err(error), _) | (_, Err(error)) => return Outcome::NotDone(error),
    };
    if let Err(error) = move_point!(store.root(), &old, PairRemove) {
        let context = format!("removing the source file {old}");
        return Outcome::NotDone(ChanError::io_with_context(error, context));
    }
    let target = match store.spelled(&new) {
        Ok(spelled) => number_of(spelled),
        Err(error) => return Outcome::NotDone(error),
    };
    let unlinked = |removed: Outcome<()>, made: bool| match removed {
        Outcome::Done(()) => Outcome::Done(made),
        Outcome::NotDone(error) => Outcome::NotDone(error),
        Outcome::Unknown(error) => Outcome::Unknown(error),
    };
    match store.spelled(&old) {
        Ok(Spelled::Absent) => unlinked(store.prove_absent(&old), false),
        // The new name's own file, under its old name or another spelling
        // of it.
        Ok(Spelled::Listed { number, .. } | Spelled::Folded { number })
            if Some(number) == target =>
        {
            Outcome::Done(false)
        }
        // Another file, at the name or at the entry another spelling of it
        // answers with: read and removed through the name.
        Ok(Spelled::Listed { .. } | Spelled::Folded { .. }) => {
            match store.read_strict(&old, RECOVERY_RECORD_LIMIT) {
                Ok(StrictRead::Bytes(bytes)) if part.is_before(&bytes) => {
                    unlinked(store.remove_checked(&old, &bytes), true)
                }
                Ok(StrictRead::Absent) => unlinked(store.prove_absent(&old), false),
                Ok(_) => Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None,
                }),
                Err(error) => Outcome::NotDone(error),
            }
        }
        Err(error) => Outcome::NotDone(error),
    }
}

impl VerifiedParts<'_> {
    /// Read and verify the next part of the move, the first this value has
    /// not installed: `None` once every part is installed, which is what
    /// [`PublishedMove::mark_installed`] waits for. Until the root of the
    /// histories was installed in this value
    /// ([`PublishedMove::install_root`]) the answer is an error and nothing
    /// is read. Called again before the part answered is installed
    /// ([`install`](Self::install)), it reads and answers that same part.
    /// After an error, and after `None`, this cursor answers `None`; a new
    /// one reads the same part again.
    ///
    /// Each kind of part is read where it is. An entry of the store
    /// renamed where it stands is looked at under its name before the move,
    /// by its directory's listing and its number: an entry still there must
    /// be the old entry of what the move carries there, so no other entry
    /// is renamed in its place; where its renames left it is for its
    /// install to judge. A history's file is read at the root's new name. A
    /// document's or a drawing's file an alias carries is read at its new
    /// name, its old spelling holding nothing or another spelling of the
    /// same file; any other is read at its old name, holding its image
    /// before the move, or at its new name, holding its image after it, and
    /// its two names must not be one file. On replay after the installed
    /// switch, each file must be at its new name holding its image after
    /// the move, and each entry that carries one must be there too.
    /// A represented file is observed
    /// at its destination ([`Landed::observe`]) and related to the image
    /// the record seals it as.
    ///
    /// An error is a part whose bytes match neither of its images, two
    /// names of one file the move does not declare, a file not observed, a
    /// look or a read that failed: nothing of it is installed. The call
    /// writes nothing, and the part answered holds no handle.
    pub fn next_part(&mut self) -> Option<Result<VerifiedPart>> {
        if self.over {
            return None;
        }
        let read = self.read();
        self.over = !matches!(read, Some(Ok(_)));
        read
    }

    /// [`next_part`](Self::next_part) before its end: the step at the
    /// value's place read and verified, `None` once no step is left.
    fn read(&mut self) -> Option<Result<VerifiedPart>> {
        let published = &mut *self.published;
        if let Err(error) = published.owned(self.workspace, "verifying the parts of") {
            return Some(Err(error));
        }
        if !published.root_installed && published.open.declares_history() {
            return Some(Err(ChanError::Io(format!(
                "verifying the parts of {}: the root of its histories is not installed",
                published.open.src()
            ))));
        }
        let Some(&item) = items(&published.open).get(published.position) else {
            published.ended = true;
            return None;
        };
        Some(verified(published, self.workspace, item))
    }

    /// Install `part`, a part answered for the step this value is at, by
    /// its kind: an
    /// entry renamed where it stands is moved between its recorded names
    /// through the move's own name in `moves-tmp`, resuming from wherever
    /// it is; a file the move does not carry by an alias is created at its
    /// new name, a journal with its bytes and a record with the path it
    /// records changed, only where nothing has the name, or accepted where
    /// the name holds exactly those bytes, proved durable there; a file an
    /// alias carried is never created: where it holds its image after the
    /// move it is proved durable there, and a record holding its image
    /// before is replaced in place, over exactly those bytes, by its image
    /// after, nothing unlinked. The bytes written are checked against the
    /// image after the move first. A history's file and a represented file
    /// need nothing.
    ///
    /// Each write is synced, its directory and every directory above it up
    /// to the store's root synced (on Unix), and read back or proved. A
    /// part of another move, or one answered for another step, is refused;
    /// one an earlier cursor of this value answered for this step is
    /// installed as one of this cursor's.
    ///
    /// `Done`: the part is installed, durably on Unix, and the cursor goes
    /// on to the next. `NotDone`: nothing was written for it; it is read
    /// again by the next call of [`next_part`](Self::next_part). `Unknown`: it
    /// may be written; reading it again and installing it settles it.
    pub fn install(&mut self, part: VerifiedPart) -> Outcome<()> {
        let published = &mut *self.published;
        if let Err(error) = published.owned(self.workspace, "installing a part of") {
            return Outcome::NotDone(error);
        }
        let item = items(&published.open).get(part.position).copied();
        let ours = part.intent_id == published.open.intent_id()
            && part.position == published.position
            && !published.ended;
        let Some(item) = item.filter(|_| ours) else {
            return Outcome::NotDone(ChanError::Io(format!(
                "installing a part of {}: it is not the part its cursor answered last",
                published.open.src()
            )));
        };
        let store = match self.workspace.editor_store() {
            Ok(store) => store,
            Err(error) => return Outcome::NotDone(error),
        };
        let (installed, named) = match (item, &part.found) {
            (Item::Alias(at), Found::Alias) => match published.open.aliases().nth(at) {
                Some((from, to, tmp)) => {
                    let relocated = if published.open.is_installed() {
                        store.reprove_placed(Some(to), &[from, tmp])
                    } else {
                        store.relocate(from, Some(tmp), to, Relocated::DirectoryOrFile)
                    };
                    (relocated, Some(to.to_string()))
                }
                None => (refused_part(&part), None),
            },
            (Item::Part(at), Found::Fresh { after } | Found::Carried { after }) => {
                let carried = matches!(part.found, Found::Carried { .. });
                match published.open.parts().nth(at) {
                    Some(recorded) => {
                        let written = write_part(store, &recorded, &part.bytes, *after, carried);
                        (written, part_rel(recorded.new_path(), recorded.part()).ok())
                    }
                    None => (refused_part(&part), None),
                }
            }
            (Item::Part(_), Found::InRoot) => (Outcome::Done(()), None),
            (Item::Source(at), Found::Related(relation)) => match published.relations.get_mut(at) {
                Some(slot) => {
                    *slot = Some(*relation);
                    (Outcome::Done(()), None)
                }
                None => (refused_part(&part), None),
            },
            _ => (refused_part(&part), None),
        };
        match installed {
            Outcome::Done(()) => {}
            failed => return failed,
        }
        if let Some(named) = named {
            if let Err(error) = move_point!(store.root(), &named, PartInstalled) {
                let context = format!("installing the store part {named}");
                return Outcome::Unknown(ChanError::io_with_context(error, context));
            }
        }
        published.position += 1;
        Outcome::Done(())
    }
}

/// The refusal of a part that is not the one its step of the cursor
/// names.
fn refused_part(part: &VerifiedPart) -> Outcome<()> {
    Outcome::NotDone(ChanError::Io(format!(
        "the part {} of the move is not the one its cursor's step names",
        part.path
    )))
}

/// Read and verify the step `item` of the cursor of `published`
/// ([`VerifiedParts::next_part`]).
fn verified(published: &PublishedMove, workspace: &Workspace, item: Item) -> Result<VerifiedPart> {
    let store = workspace.editor_store()?;
    let open = &published.open;
    let answer = |kind, path: &str, new_path: &str, bytes, found| VerifiedPart {
        intent_id: open.intent_id().to_string(),
        position: published.position,
        kind,
        path: path.to_string(),
        new_path: new_path.to_string(),
        bytes,
        found,
    };
    let refused = |name: &str, why: &str| {
        ChanError::Io(format!(
            "verifying the part {name} of the move of {}: {why}",
            open.src()
        ))
    };
    match item {
        Item::Alias(at) => {
            let (from, to, _) = open
                .aliases()
                .nth(at)
                .ok_or_else(|| refused(open.src(), "its record has no such alias"))?;
            // The entry still at its name before the move must be the old
            // entry of what the move carries there, so that no other entry
            // of the store is renamed in its place. Where its renames left
            // it, and whether its three names fit a move of it, is for its
            // install to judge.
            if let Spelled::Listed { number, .. } = store.spelled(from)? {
                let origin = open
                    .alias_origin(at)
                    .ok_or_else(|| refused(from, "it holds no part of the move"))?;
                let same = origin == from || number_of(store.spelled(&origin)?) == Some(number);
                if !same {
                    return Err(refused(
                        from,
                        &format!("it is not the entry {origin} the move carries there"),
                    ));
                }
            }
            Ok(answer(None, from, to, Vec::new(), Found::Alias))
        }
        Item::Part(at) => {
            let part = open
                .parts()
                .nth(at)
                .ok_or_else(|| refused(open.src(), "its record has no such part"))?;
            let kind = part.part();
            let (old, new) = (
                part_rel(part.path(), kind)?,
                part_rel(part.new_path(), kind)?,
            );
            let read = |rel: &str| match store.read_strict(rel, RECOVERY_RECORD_LIMIT)? {
                StrictRead::Bytes(bytes) => Ok(Some(bytes)),
                StrictRead::Absent => Ok(None),
                _ => Err(refused(rel, "it is not a regular file within the bound")),
            };
            let neither = || refused(&new, "its bytes are neither of its images");
            let found = |bytes: Vec<u8>, how| {
                Ok(answer(Some(kind), part.path(), part.new_path(), bytes, how))
            };
            if matches!(kind, PartKind::Lineage | PartKind::Tail) {
                return match read(&new)? {
                    Some(bytes) if part.is_after(&bytes) || part.is_before(&bytes) => {
                        found(bytes, Found::InRoot)
                    }
                    _ => Err(neither()),
                };
            }
            let (at_old, at_new) = (store.spelled(&old)?, store.spelled(&new)?);
            if open.carries(&new) {
                if !matches!(at_new, Spelled::Listed { .. }) {
                    return Err(refused(
                        &new,
                        "the alias that carries it left no file there",
                    ));
                }
                if at_old != Spelled::Absent && number_of(at_old) != number_of(at_new) {
                    return Err(refused(&old, "its old name holds another file"));
                }
                return match read(&new)? {
                    Some(bytes) if part.is_after(&bytes) => {
                        found(bytes, Found::Carried { after: true })
                    }
                    Some(bytes) if !open.is_installed() && part.is_before(&bytes) => {
                        found(bytes, Found::Carried { after: false })
                    }
                    _ => Err(neither()),
                };
            }
            if number_of(at_old).is_some() && number_of(at_old) == number_of(at_new) {
                return Err(refused(
                    &new,
                    "its two names are one file, which no alias declares",
                ));
            }
            if !open.is_installed() && number_of(at_old).is_some() {
                if let Some(bytes) = read(&old)?.filter(|bytes| part.is_before(bytes)) {
                    return found(bytes, Found::Fresh { after: false });
                }
                return Err(refused(&old, "its source is not the recorded file"));
            }
            if matches!(at_new, Spelled::Listed { .. }) {
                if let Some(bytes) = read(&new)?.filter(|bytes| part.is_after(bytes)) {
                    return found(bytes, Found::Fresh { after: true });
                }
            }
            Err(neither())
        }
        Item::Source(at) => {
            let (path, new_path, image) = open
                .sources()
                .nth(at)
                .ok_or_else(|| refused(open.src(), "its record has no such source"))?;
            let image = image.ok_or_else(|| refused(path, "its record seals no image of it"))?;
            let observed = Landed::observe(workspace, new_path);
            let relation = match observed.against(&image) {
                Proof::Proved => Relation::Same,
                Proof::Unproved(Unproved::Bytes) => Relation::Rewritten,
                // Every observation made is a relation, a file a look does
                // not read included: only a file not observed is the error.
                Proof::Unproved(_) => Relation::Contradicted,
                Proof::Unobserved(why) => {
                    return Err(refused(new_path, &format!("it is not observed ({why:?})")))
                }
            };
            drop(observed);
            Ok(answer(
                None,
                path,
                new_path,
                Vec::new(),
                Found::Related(relation),
            ))
        }
    }
}

/// Write the store file `part` of a move from `bytes`, as
/// [`VerifiedParts::install`] does: `after` where they are its image after
/// the move, `carried` where an alias carried it to its new name.
fn write_part(
    store: &crate::SidecarStore,
    part: &RecordedPart<'_>,
    bytes: &[u8],
    after: bool,
    carried: bool,
) -> Outcome<()> {
    let rel = match part_rel(part.new_path(), part.part()) {
        Ok(rel) => rel,
        Err(error) => return Outcome::NotDone(error),
    };
    let refused = |why: &str| {
        Outcome::NotDone(ChanError::Io(format!(
            "installing the store file {rel}: {why}"
        )))
    };
    // A journal keeps its bytes; a record names the path it is the record
    // of, which the move changes.
    let next = match (after, part.part(), part.old_token()) {
        (false, PartKind::Document | PartKind::Scene, Some(token)) => {
            let to = match serde_json::to_string(part.new_path()) {
                Ok(to) => to,
                Err(_) => return refused("its new path cannot be spelled"),
            };
            match relocate_token(bytes, token, &to) {
                Some(next) => next,
                None => return refused("it does not record the path its move names"),
            }
        }
        _ => bytes.to_vec(),
    };
    if !part.is_after(&next) {
        return refused("the bytes it would hold are not its image after the move");
    }
    let proved = |done: Outcome<crate::sidecar_store::ProvedFile>| match done {
        Outcome::Done(_) => Outcome::Done(()),
        Outcome::NotDone(error) => Outcome::NotDone(error),
        Outcome::Unknown(error) => Outcome::Unknown(error),
    };
    if after {
        // A target found already installed must still be there. In
        // particular a replay cannot replace a missing installed target.
        return proved(store.reprove(&rel, &next));
    }
    if carried {
        // Never created: its new name already holds it.
        return if next == bytes {
            proved(store.reprove(&rel, &next))
        } else {
            proved(store.replace_checked(&rel, bytes, &next))
        };
    }
    match store.read_strict(&rel, RECOVERY_RECORD_LIMIT) {
        Ok(StrictRead::Absent) => proved(store.publish_exclusive(&rel, &next)),
        Ok(StrictRead::Bytes(found)) if found == next => proved(store.reprove(&rel, &next)),
        Ok(_) => Outcome::NotDone(ChanError::PathAlreadyExists(rel)),
        Err(error) => Outcome::NotDone(error),
    }
}

impl VerifiedPart {
    /// Which file of the store the part is, or `None` for an entry of the
    /// store renamed where it stands and for a file the move represents.
    pub fn kind(&self) -> Option<PartKind> {
        self.kind
    }

    /// The part's path before the move: the path of the document or the
    /// drawing it belongs to, relative to the workspace root, or for an
    /// entry renamed where it stands its name in the store before the
    /// move, relative to the store's root.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The part's path after the move, as [`path`](Self::path) is.
    pub fn new_path(&self) -> &str {
        &self.new_path
    }

    /// The bytes read of a file of the store, at most a record's bound;
    /// none for an entry renamed where it stands and for a file the move
    /// represents.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl SealedMove {
    /// The move's id: its record is `moves/<id>.json` in the workspace's
    /// editor store.
    pub fn intent_id(&self) -> &str {
        self.open.intent_id()
    }

    /// Make this move, which changes the stored case of a regular file's
    /// name, one that goes by links ([`MoveFault::NeedsSpare`]): its open
    /// record is replaced, only over its own bytes, by one whose private
    /// name is the spare and whose placeholder is the spare's, and that
    /// seals no spare. The record is synced in a temporary, renamed over
    /// its name with nothing unlinked, its directory and the store's root
    /// are synced (on Unix), and it is read back ([`MoveStore`]). Nothing
    /// in the user's tree is renamed, made or removed: the placeholder at
    /// the spare is where it was, and is the move's private name from
    /// here on.
    ///
    /// Only a value whose publication answered [`MoveFault::NeedsSpare`],
    /// and that no publication since took a leg for, is switched: once a
    /// leg is taken the entry may be under the private name the record
    /// names now, which a switch would leave named by no record. A
    /// publication refused before any leg leaves the value as it was.
    ///
    /// `Done`: the value holds the new record, which is at its name,
    /// durably on Unix. `NotDone`: nothing was replaced; a value that does
    /// not need its spare, a move that seals no witnessed spare, and a
    /// value that carries another unproved change of its record, are
    /// refused so, with nothing read or written.
    /// `Unknown`: the name may hold either record; the same call again
    /// settles it, and until then [`Workspace::publish_move`] refuses the
    /// value and [`unwind`](Self::unwind) ends the move by whichever record
    /// it finds.
    pub fn switch_spare(&mut self, workspace: &Workspace) -> Outcome<()> {
        let refused = |why: &str| {
            Outcome::NotDone(ChanError::Io(format!(
                "the move of {} does not take its spare: {why}",
                self.open.src()
            )))
        };
        if !self.needs_spare {
            return refused("no publication answered that it needs its spare since its last leg");
        }
        let next = match self.open.switched() {
            Ok(next) => next,
            Err(why) => return refused(why),
        };
        if self.unproved.as_ref().is_some_and(|change| *change != next) {
            return refused("another change of its record is not proved");
        }
        let store = match workspace.move_store() {
            Ok(store) => store,
            Err(error) => return Outcome::NotDone(error),
        };
        let switched = store.switch(&self.open, &next);
        match &switched {
            Outcome::Done(()) => {
                self.open = next;
                self.unproved = None;
                self.needs_spare = false;
            }
            Outcome::Unknown(_) => self.unproved = Some(next),
            Outcome::NotDone(_) => {}
        }
        switched
    }

    /// The steps of [`Workspace::publish_move`]: the record proved, the
    /// two folders opened as the directories it seals, and the leg the
    /// move takes. Once a leg was taken the value no longer needs its
    /// spare, whatever the leg answers; a refusal before that leaves the
    /// mark as it was.
    fn published(&mut self, workspace: &Workspace) -> std::result::Result<MoveLeg, LegFault> {
        let record = &self.open;
        let (from, to) = (record.src(), record.dst());
        let unsure = |why: &str| {
            LegFault::Uncertain(ChanError::Io(format!(
                "the move of {from} is not published: {why}"
            )))
        };
        if self.unproved.is_some() {
            return Err(unsure("a change of its record is not proved"));
        }
        let store = workspace.move_store().map_err(LegFault::Uncertain)?;
        match store.prove_open(record) {
            Outcome::Done(()) => {}
            Outcome::NotDone(error) | Outcome::Unknown(error) => {
                return Err(LegFault::Uncertain(error))
            }
        }
        let (Some(entry), Some((source_number, destination_number))) =
            (record.entry(), record.parents())
        else {
            return Err(unsure("its record names no entry"));
        };
        let private = record.sealed(PrivateRole::PrivateLeaf);
        let probe = record.sealed(PrivateRole::ProbeLeaf);
        let spare = record.sealed(PrivateRole::CaseSpare);
        let (at_private, at_spare) = (
            record.witness(PrivateRole::PrivateLeaf),
            record.witness(PrivateRole::CaseSpare),
        );
        let names = SealedNames {
            entry,
            folder: record.is_folder(),
            case_only: record.is_case_only(),
            private: private.as_deref().map(|rel| (rel, at_private)),
            probe: probe.as_deref(),
            spare: spare.as_deref().map(|rel| (rel, at_spare)),
            taken: std::cell::Cell::new(false),
        };
        // A regular file on Unix goes by its placeholder, at its private
        // name or at its spare: its record must witness one.
        #[cfg(unix)]
        if !names.folder {
            let placeholder = match names.spare {
                Some((_, witness)) => witness,
                None => names.private.and_then(|(_, witness)| witness),
            };
            if placeholder.is_none() {
                return Err(unsure("its record witnesses no placeholder"));
            }
        }
        let fs = &workspace.fs;
        let source_folder =
            sealed_folder(fs, folder_of(from), source_number).map_err(LegFault::Uncertain)?;
        let destination_folder =
            sealed_folder(fs, folder_of(to), destination_number).map_err(LegFault::Uncertain)?;
        let ends = LegEnds {
            from: NameAt {
                fs,
                parent: &source_folder,
                rel: from,
            },
            to: NameAt {
                fs,
                parent: &destination_folder,
                rel: to,
            },
        };
        let leg = || {
            // A regular file on Unix whose move is no change of case, or
            // is one whose record took its spare as its private name.
            #[cfg(unix)]
            if !names.folder && (!names.case_only || names.spare.is_none()) {
                return publish_file(&ends, &names);
            }
            if names.case_only {
                publish_case_only(&ends, &names)
            } else {
                publish_entry(&ends, &names)
            }
        };
        let answer = leg();
        if names.taken.get() {
            self.needs_spare = false;
        }
        answer
    }

    /// End a sealed move no rename of which stands: prove that its entry
    /// was not moved, remove what it made, and remove its record.
    ///
    /// In this order, each step trusting no earlier answer:
    ///
    /// 1. The record's name is read strictly. A name that holds nothing
    ///    goes straight to the last step; one that holds anything but a
    ///    record of this value refuses.
    /// 2. The proof, by looks alone. The two folders, walked to with no
    ///    link followed, are the directories the record seals, the
    ///    destination's whether or not a private name is sealed in it. The
    ///    destination, observed, is not the sealed entry. The source,
    ///    observed, holds an entry: the sealed one or another program's. Each
    ///    private name holds nothing or what this move put there: at the
    ///    private name and at the spare its placeholder, by the number
    ///    the record witnesses or by the handle this value kept; at the
    ///    probe name a link of the sealed entry, the source's name holding
    ///    that entry. Anything else refuses, with nothing changed.
    /// 3. A link at the probe name is unlinked, once the source's folder
    ///    was synced and the source's name still holds the sealed entry.
    /// 4. The placeholder is unlinked, while its name still holds it.
    /// 5. The barrier, on Unix: the destination's folder is synced where
    ///    the record seals a probe name, and the source's folder is
    ///    synced whatever the private names held. Then the private names
    ///    are looked at again and must hold nothing, and the source is
    ///    observed again and must hold what it held.
    /// 6. The record is removed, only while its name holds it, and the
    ///    store's directory is synced (on Unix); a name that holds nothing
    ///    is synced as holding nothing
    ///    ([`MoveStore::remove_open`]).
    ///
    /// `Ok` means that nothing of the move is on disk, durably on Unix,
    /// and the value is gone: the move is owned by nobody. Any refusal or
    /// failure hands the value back in [`MoveFault::Uncertain`] with the
    /// record still at its name unless the last step itself failed; the
    /// call can be made again, and a step found already made is made
    /// durable before it counts.
    pub fn unwind(self, workspace: &Workspace) -> std::result::Result<(), MoveFault> {
        match self.unwound(workspace) {
            Ok(()) => Ok(()),
            Err(error) => Err(MoveFault::Uncertain {
                error,
                sealed: Box::new(self),
            }),
        }
    }

    fn unwound(&self, workspace: &Workspace) -> Result<()> {
        let store = workspace.move_store()?;
        match store.standing(&self.open, self.unproved.as_ref())? {
            Standing::Absent => {}
            Standing::Holds(record) => self.clear_tree(&workspace.fs, record)?,
            Standing::Other => {
                return Err(ChanError::Io(format!(
                    "the record of move {} is not one this value wrote",
                    self.intent_id()
                )))
            }
        }
        match end_sealed(store, &self.open, self.unproved.as_ref(), None) {
            Outcome::Done(()) => Ok(()),
            Outcome::NotDone(error) | Outcome::Unknown(error) => Err(error),
        }
    }

    /// Prove that the entry of the move `record` seals was not moved,
    /// remove what the move made in the tree, and make that durable: every
    /// step of [`unwind`](Self::unwind) between the read of the record and
    /// its removal.
    fn clear_tree(&self, fs: &RootedFs, record: &MoveIntent) -> Result<()> {
        let (from, to, folder) = (record.src(), record.dst(), record.is_folder());
        let refused =
            |why: &str| ChanError::Io(format!("the move of {from} is not unwound: {why}"));
        let looked = |error: std::io::Error| {
            ChanError::io_with_context(error, format!("unwinding the move of {from}"))
        };
        let (Some(entry), Some((source_number, destination_number))) =
            (record.entry(), record.parents())
        else {
            return Err(refused("its record names no entry"));
        };

        let destination_folder = sealed_folder(fs, folder_of(to), destination_number)?;
        match fs.observe_entry(to, folder) {
            EntryObservation::Found(number) if number == entry => {
                return Err(refused("its entry is at the destination"));
            }
            EntryObservation::Found(_) | EntryObservation::Unproved(_) => {}
            EntryObservation::Unobserved(error) => return Err(error),
        }
        let held = source_holds(fs, from, folder)?;
        let source_folder = sealed_folder(fs, folder_of(from), source_number)?;
        let source = NameAt {
            fs,
            parent: &source_folder,
            rel: from,
        };

        // The private names of the source's folder, and the placeholder
        // found at each.
        let private = [PrivateRole::PrivateLeaf, PrivateRole::CaseSpare];
        let private: Vec<(PrivateRole, String)> = private
            .into_iter()
            .filter_map(|role| Some((role, record.sealed(role)?)))
            .collect();
        let mut placeholders = Vec::new();
        for (role, rel) in &private {
            let at = NameAt {
                fs,
                parent: &source_folder,
                rel,
            };
            match look_named(&at).map_err(looked)? {
                None => {}
                Some((number, _)) if self.made(record, *role, &at, number)? => {
                    placeholders.push((rel.as_str(), number));
                }
                Some(_) => {
                    return Err(refused(&format!(
                        "its private name {rel} holds an entry it cannot prove its own"
                    )))
                }
            }
        }
        // The probe name, in the destination's folder.
        let probe = record.sealed(PrivateRole::ProbeLeaf);
        let probe = probe.as_ref().map(|rel| NameAt {
            fs,
            parent: &destination_folder,
            rel,
        });
        let linked = match &probe {
            None => false,
            Some(at) => match look_named(at).map_err(looked)? {
                None => false,
                Some((number, _)) if number == entry && held == Some(entry) => true,
                Some(_) => {
                    return Err(refused(&format!(
                        "its probe name {} holds an entry it cannot prove its own",
                        at.rel
                    )))
                }
            },
        };

        if let (true, Some(at)) = (linked, &probe) {
            move_point!(fs.root(), folder_of(from), VisibleSync).map_err(looked)?;
            fs_ops::sync_dir_observed(&source_folder)?;
            let named = look_named(&source).map_err(looked)?;
            if named.map(|(number, _)| number) != Some(entry) {
                return Err(refused("its source no longer holds its entry"));
            }
            move_point!(fs.root(), at.rel, ProbeRemove).map_err(looked)?;
            remove_own(at, entry).map_err(looked)?;
        }
        for (rel, number) in placeholders {
            let at = NameAt {
                fs,
                parent: &source_folder,
                rel,
            };
            move_point!(fs.root(), rel, PlaceholderRemove).map_err(looked)?;
            remove_own(&at, number).map_err(looked)?;
        }
        let private: Vec<&str> = private.iter().map(|(_, rel)| rel.as_str()).collect();
        closing_barrier(&source, &private, probe.as_ref(), folder, held)
    }

    /// Whether the regular file numbered `number`, found at the name `at`
    /// that `record` seals for `role`, is the placeholder this move made
    /// there: the one `record` witnesses, or the one whose handle this
    /// value kept. Once the record witnesses the placeholder, the witnessed
    /// number is the only proof: the handle is closed by then, so a file
    /// that was given the placeholder's freed number at the same name is
    /// not told from it.
    fn made(
        &self,
        record: &MoveIntent,
        role: PrivateRole,
        at: &NameAt<'_>,
        number: FileNumber,
    ) -> Result<bool> {
        if record.witness(role) == Some(number) {
            return Ok(true);
        }
        #[cfg(unix)]
        if let Some(owned) = &self.placeholder {
            let kept = owned.number(at).map_err(|error| {
                let context = format!("reading the number of the placeholder made at {}", at.rel);
                ChanError::io_with_context(error, context)
            })?;
            return Ok(kept == number);
        }
        #[cfg(not(unix))]
        let _ = at;
        Ok(false)
    }

    /// Make the placeholder of this sealed move and record its witness:
    /// the steps of [`MovePlan::seal`] after the open record, for a
    /// regular file. `folder` is the source's folder, as the seal opened
    /// it. A move that seals no name for a placeholder is answered as it
    /// is.
    #[cfg(unix)]
    fn with_placeholder(
        mut self,
        fs: &RootedFs,
        store: &MoveStore,
        folder: &cap_std::fs::Dir,
    ) -> std::result::Result<Self, MoveFault> {
        if self.open.is_folder() {
            return Ok(self);
        }
        let spare = self.open.sealed(PrivateRole::CaseSpare);
        let Some(rel) = spare.or_else(|| self.open.sealed(PrivateRole::PrivateLeaf)) else {
            return Ok(self);
        };
        let at = NameAt {
            fs,
            parent: folder,
            rel: &rel,
        };
        let made = make_placeholder(&at);
        let owned = match made {
            Ok(owned) => owned,
            Err(refused) => {
                let error = match refused {
                    Placeholder::Occupied => ChanError::PathAlreadyExists(rel.clone()),
                    Placeholder::Failed(error) => {
                        ChanError::io_with_context(error, format!("making the placeholder {rel}"))
                    }
                };
                return Err(self.ended(store, None, error));
            }
        };
        let durable = placed(&owned, &at);
        self.placeholder = Some(owned);
        let number = match durable {
            Ok(number) => number,
            Err(error) => return Err(self.ended(store, Some(&at), error)),
        };
        let witnessed = match self.open.witnessed(number) {
            Ok(witnessed) => witnessed,
            Err(why) => {
                let error = ChanError::Io(format!(
                    "the witness of the placeholder {rel} is not recorded: {why}"
                ));
                return Err(self.ended(store, Some(&at), error));
            }
        };
        let mut amended = store.amend(&self.open, &witnessed);
        if !matches!(amended, Outcome::Done(())) {
            // The same call again: a record that was written is proved,
            // and one that was not is written.
            amended = store.amend(&self.open, &witnessed);
        }
        match amended {
            Outcome::Done(()) => {
                self.open = witnessed;
                self.placeholder = None;
                Ok(self)
            }
            Outcome::NotDone(error) | Outcome::Unknown(error) => {
                self.unproved = Some(witnessed);
                Err(self.ended(store, Some(&at), error))
            }
        }
    }

    /// End this sealed move inside the seal that failed with `error`
    /// ([`end_sealed`]), `at` being the name of its placeholder where it
    /// made one: `Unsealed` where every step was done, `Uncertain` with
    /// the value otherwise, the placeholder's handle kept.
    #[cfg(unix)]
    fn ended(self, store: &MoveStore, at: Option<&NameAt<'_>>, error: ChanError) -> MoveFault {
        let own = match (&self.placeholder, at) {
            (Some(owned), Some(at)) => match owned.number(at) {
                Ok(number) => Some((at, number)),
                Err(unread) => {
                    tracing::warn!(
                        placeholder = at.rel,
                        error = %unread,
                        "a placeholder's number cannot be read, so it is left with its record"
                    );
                    return MoveFault::Uncertain {
                        error,
                        sealed: Box::new(self),
                    };
                }
            },
            _ => None,
        };
        match end_sealed(store, &self.open, self.unproved.as_ref(), own) {
            Outcome::Done(()) => MoveFault::Unsealed(error),
            Outcome::NotDone(left) | Outcome::Unknown(left) => {
                tracing::warn!(
                    intent = self.intent_id(),
                    error = %left,
                    "a seal that failed could not end its move"
                );
                MoveFault::Uncertain {
                    error,
                    sealed: Box::new(self),
                }
            }
        }
    }
}

/// Make the placeholder `owned`, just made at the name `at`, durable, and
/// answer its whole number: its file is synced through its handle, its
/// folder is synced, and its name must hold the file the handle answers
/// the number of.
#[cfg(unix)]
fn placed(owned: &OwnedPlaceholder, at: &NameAt<'_>) -> Result<FileNumber> {
    let rel = at.rel;
    let failed = |error: std::io::Error| {
        ChanError::io_with_context(error, format!("making the placeholder {rel} durable"))
    };
    move_point!(at.fs.root(), rel, PlaceholderFileSync).map_err(failed)?;
    owned.sync()?;
    move_point!(at.fs.root(), folder_of(rel), PlaceholderDirSync).map_err(failed)?;
    fs_ops::sync_dir_observed(at.parent)?;
    move_point!(at.fs.root(), rel, PlaceholderCheck).map_err(failed)?;
    let number = owned.number(at).map_err(failed)?;
    match look_named(at).map_err(failed)? {
        Some((named, _)) if named == number => Ok(number),
        _ => Err(ChanError::Io(format!(
            "the placeholder {rel} is no longer the file made at its name"
        ))),
    }
}

/// What the source's name `from` holds, for an unwind: the whole number of
/// an entry of the kind the move seals, or `None` for an entry of another
/// kind, which is another program's. A name that holds nothing, that is
/// spelled another way or that leads out of the root's volume, and an
/// observation that could not be made, are errors: the entry is then at no
/// name this move knows.
fn source_holds(fs: &RootedFs, from: &str, folder: bool) -> Result<Option<FileNumber>> {
    match fs.observe_entry(from, folder) {
        EntryObservation::Found(number) => Ok(Some(number)),
        EntryObservation::Unproved(Unproved::Kind) => Ok(None),
        EntryObservation::Unproved(why) => Err(ChanError::Io(format!(
            "the move of {from} is not unwound: its source holds {}",
            found(why)
        ))),
        EntryObservation::Unobserved(error) => Err(error),
    }
}

/// The barrier that closes an unwind, after its removals: what it found
/// absent or removed is made durable and looked at again, before the
/// move's record goes. The destination's folder is synced where the move
/// seals a probe name (`probe`), and the source's folder is synced
/// whatever the private names held (on Unix; off Unix a directory sync is
/// no call). Then every private name of the source's folder (`private`)
/// and the probe name must hold nothing, and the source's name must hold
/// what it held before the removals (`held`).
fn closing_barrier(
    source: &NameAt<'_>,
    private: &[&str],
    probe: Option<&NameAt<'_>>,
    folder: bool,
    held: Option<FileNumber>,
) -> Result<()> {
    let (fs, from) = (source.fs, source.rel);
    let looked = |error: std::io::Error| {
        ChanError::io_with_context(error, format!("unwinding the move of {from}"))
    };
    if let Some(at) = probe {
        move_point!(fs.root(), folder_of(at.rel), ProbeRemoveSync).map_err(looked)?;
        fs_ops::sync_dir_observed(at.parent)?;
    }
    names_gone(fs, folder_of(from), source.parent, private)?;
    if let Some(at) = probe {
        if look_named(at).map_err(looked)?.is_some() {
            return Err(ChanError::PathAlreadyExists(at.rel.to_string()));
        }
    }
    if source_holds(fs, from, folder)? != held {
        return Err(ChanError::Io(format!(
            "the move of {from} is not unwound: its source changed while it was unwound"
        )));
    }
    Ok(())
}

/// What an observation that vouches for no file found, in words.
fn found(why: Unproved) -> &'static str {
    match why {
        Unproved::Spelling => "the name only in another spelling",
        Unproved::Kind => "an entry of another kind",
        Unproved::Domain => "an entry outside the root's volume",
        Unproved::Identity => "another file",
        Unproved::Bytes => "other bytes",
        Unproved::Absent => "nothing",
        Unproved::CannotBeRead => "a file a look does not read",
    }
}

#[cfg(test)]
#[path = "workspace_move_tests.rs"]
mod tests;

// The link rewrite of a move that issues its items one at a time: planning
// again the items it has not renamed yet, keeping the notes of the items it
// has, and composing what those items recorded with the rename log as it
// stands when the notes are visited.

/// The notes of the items of a move that have renamed, taken out of the
/// move's [`RewritePreview`](super::RewritePreview) item by item
/// ([`retain`](super::RewritePreview::retain)) and kept until the move's
/// link rewrite visits them: each item's pairs with the count of the rename
/// log's changes its record answered, and each note with its path at
/// planning, the planned pairs the graph knew it to link to, and the
/// identity planning took of it. A pinned note's handle stays open in it,
/// and a note recorded on the Windows folder path stays a record, holding
/// no handle, until [`reopen_records`](Self::reopen_records) opens it
/// again. Nothing else of a retained item or note changes.
///
/// A move makes one with [`new`](Self::new), retains into it after each
/// item's record, reopens what it holds as records once its last item is
/// retained ([`reopen_records`](Self::reopen_records)), marks its release
/// with [`mark_released`](Self::mark_released) while its fences still cover
/// every endpoint, and then either composes it with the log
/// ([`RewritePlan::compose`](super::RewritePlan::compose)) or, where its
/// cutoff has passed, names every note as a conflict
/// ([`into_conflicts`](Self::into_conflicts)). Dropping it lets every pin
/// go.
#[derive(Debug, Default)]
pub struct RetainedLinks {
    /// Each retained item, in the order they were retained.
    items: Vec<RetainedItem>,
    /// Each retained note, no two at one path at planning.
    candidates: Vec<RetainedCandidate>,
    /// The count of the log's changes at the move's release, once marked.
    released_at: Option<u64>,
}

/// A retained item: the pairs its rename recorded, those of them that moved
/// a file, and the count of the rename log's changes its record answered.
#[derive(Debug)]
struct RetainedItem {
    pairs: Vec<(String, String)>,
    moved: Vec<(String, String)>,
    recorded_at: u64,
}

/// A retained note, as planning listed it: its path then, the old paths of
/// the planned pairs the graph knew it to link to, whether that list can be
/// relied on to name every pair of the move it links to, whether the
/// caller's live check took its path, and its identity.
#[derive(Debug)]
struct RetainedCandidate {
    now: String,
    links_to: std::collections::BTreeSet<String>,
    vouched: bool,
    had_live: bool,
    identity: super::Identity,
}

impl RetainedLinks {
    /// A prefix that holds no item and no note, and is not marked released.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reopen each retained note planning recorded in place of pinning it,
    /// in the order the notes were retained, and keep the reopened handle
    /// as the note's identity pin where it is still the file planning read.
    /// Planning records a file only on the Windows folder path, a file a
    /// folder item of the move holds, so on any other platform, where no
    /// test seam selects that path, this has nothing to do. The rule a
    /// record is accepted by is the one
    /// [`reopen_after_record`](super::RewritePreview::reopen_after_record)
    /// documents: the handle becomes the pin only where the identity read
    /// from it equals the record's in all four fields and at most the
    /// record's length + 1 bytes read through it are exactly that length
    /// with that SHA-256. Anything else leaves the note unpinned, and the
    /// hand-out refuses it ([`ComposedPlan::targets`]), as it refuses a
    /// record this never ran for.
    ///
    /// A record is opened at the path its file has now, as far as the move
    /// knows: where a retained item moved the file, the last path the
    /// retained items gave it, whichever item the note left with; its path
    /// at planning otherwise. It is never opened at the planned destination
    /// of an item that was not retained, which another writer may hold.
    ///
    /// The caller runs it once, after the move's last item is retained and
    /// before the move lets its fences go and marks its release, under the
    /// move's share and within its cutoff. Nothing holds a caller to that
    /// order. Run between two items it pins the files of a later folder
    /// item that left as backlinks, and on Windows those handles refuse
    /// that folder's rename.
    ///
    /// `cancelled` is asked before each record and before each chunk read;
    /// once it answers yes, that record and every later one are left
    /// unpinned, with no error, since the renames stand by then. It opens
    /// and reads the file at each record's path once, takes no lock, and
    /// changes no file and nothing of any other note.
    pub fn reopen_records(&mut self, workspace: &super::Workspace, cancelled: &dyn Fn() -> bool) {
        let moved_to = destinations(&self.items);
        let stopped = std::cell::Cell::new(false);
        let stop = || {
            if !stopped.get() && cancelled() {
                stopped.set(true);
            }
            stopped.get()
        };
        for candidate in &mut self.candidates {
            let super::Identity::Recorded(record) = candidate.identity else {
                continue;
            };
            let name = moved_to
                .get(candidate.now.as_str())
                .map_or(candidate.now.as_str(), String::as_str);
            candidate.identity = super::reopen_record(workspace, name, &record, &stop);
        }
    }

    /// Mark the move's release: keep the count of the rename log's changes
    /// as it stands now, read under the log's mutex. The caller runs it
    /// while the move's fences still cover every retained endpoint, so that
    /// a change of the log counted by then cannot have touched one of them:
    /// a composition takes such a change, erased by a later clear, as no
    /// cause of doubt. Only the first call samples; a later one changes
    /// nothing, so a call made after the fences went cannot count a foreign
    /// change as fenced. A prefix never marked is composed counting from
    /// each item's own record.
    ///
    /// It takes the log's mutex for that one read, with nothing else held,
    /// and so can wait behind another thread's record, which persists the
    /// log under that mutex. It touches no file.
    pub fn mark_released(&mut self, workspace: &super::Workspace) {
        let _log = workspace
            .rename_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.released_at.is_none() {
            self.released_at = Some(
                workspace
                    .rename_log_changes
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        }
    }

    /// Give the prefix up, and answer every retained note as a conflict:
    /// each note's last known path, sorted, each path once. A file a
    /// retained item moved is named by the path the move last gave it, and
    /// any other note by its path at planning. It is what a link rewrite
    /// that visits nothing counts, where its cutoff passed before it could
    /// compose. Every pin is let go, its handle closed; nothing else is
    /// touched, and no lock is taken.
    pub fn into_conflicts(self) -> Vec<String> {
        let moved_to = destinations(&self.items);
        let paths: std::collections::BTreeSet<String> = self
            .candidates
            .iter()
            .map(|candidate| {
                moved_to
                    .get(candidate.now.as_str())
                    .map_or(candidate.now.as_str(), String::as_str)
                    .to_owned()
            })
            .collect();
        paths.into_iter().collect()
    }
}

impl super::RewritePreview {
    /// Move the notes of an item that has renamed out of the preview into
    /// `into`, once the item's [`record_renames`](super::Workspace::record_renames)
    /// has returned: `renamed` is the plan that renamed, matched to its
    /// planned item by its source and destination, and `recorded` the plan
    /// that record answered. It answers whether it retained an item now:
    /// `false`, with nothing changed, where the preview plans no item with
    /// that source and destination, or the one it plans was retained
    /// before.
    ///
    /// What leaves, with its identity as it stands (a pin stays open, a
    /// record of the Windows folder path stays a record): every candidate
    /// the item moves, and every candidate planning reached as a backlink
    /// or as a destination, whichever item or log entry it reached them
    /// through, so all of those leave with the first item retained. What
    /// stays is what planning reached only as the moved file of items not
    /// yet retained. The preview keeps the count of the pins and records
    /// that left and the paths now held outside it, each note's path at
    /// planning and each moved file's new path, for
    /// [`replan_suffix`](Self::replan_suffix), which lists none of those
    /// paths again and plans within what is left of the allowance; and
    /// from the first item retained, whether or not it left a path, the
    /// graph is taken to vouch for no note a later planning lists. So
    /// `retain` runs before any `replan_suffix` that follows the item's
    /// record: a replan lets go what the preview still holds, a recorded
    /// item's unretained notes included, and a `retain` after it answers
    /// `false`.
    ///
    /// `recorded` must be the answer of the record that recorded `renamed`:
    /// the item keeps that answer's count of the log's changes, by which a
    /// composition tells whether a clear of the log followed the item's
    /// record. With any other plan (one no record answered, or another
    /// record's) that is told wrongly, and the item's pairs can be taken as
    /// uncertain, its notes refused, or left untranslated. One record may
    /// record several plans, each then retained with that one answer.
    ///
    /// A move that retains never calls
    /// [`reopen_after_record`](Self::reopen_after_record), which reopens
    /// every record still in the preview, a later folder item's included:
    /// the records that left are reopened by
    /// [`RetainedLinks::reopen_records`], once, after the move's last item.
    /// `retain` reads nothing of a reservation, so it may run before or
    /// after the item's reservation is finished. It takes no lock and
    /// touches no file.
    pub fn retain(
        &mut self,
        into: &mut RetainedLinks,
        renamed: &super::RenamePlan,
        recorded: &super::RewritePlan,
    ) -> bool {
        let Some(index) = self.items.iter().position(|item| {
            !item.retained && item.from == renamed.from_path() && item.to == renamed.to_path()
        }) else {
            return false;
        };
        // The item stays, marked, so the item indices the candidates left
        // in the preview hold stay good.
        self.items[index].retained = true;
        let moved: Vec<(String, String)> = renamed
            .moved_files()
            .map(|(old, new)| (old.clone(), new.clone()))
            .collect();
        // From here on an item is retained, whether or not it leaves a path.
        let held = self
            .retained_paths
            .get_or_insert_with(std::collections::HashSet::new);
        for candidate in std::mem::take(&mut self.candidates) {
            if !(candidate.backlink || candidate.destination || candidate.moved.contains(&index)) {
                self.candidates.push(candidate);
                continue;
            }
            if matches!(
                candidate.identity,
                super::Identity::Pinned(_) | super::Identity::Recorded(_)
            ) {
                self.retained_pins += 1;
            }
            held.insert(candidate.now.clone());
            into.candidates.push(RetainedCandidate {
                now: candidate.now,
                links_to: candidate.links_to,
                vouched: candidate.vouched,
                had_live: candidate.had_live,
                identity: candidate.identity,
            });
        }
        // A file met later at a moved file's new path is that moved file:
        // no later planning takes it as a candidate of its own.
        for (_, new) in &moved {
            held.insert(new.clone());
        }
        into.items.push(RetainedItem {
            pairs: renamed.renamed().to_vec(),
            moved,
            recorded_at: recorded.recorded_at,
        });
        true
    }

    /// Plan again the link rewrite of the items of the move not yet renamed,
    /// once [`stands`](Self::stands) has answered `None`. `suffix` holds
    /// those items' plans, in the order they will be renamed; `live` and
    /// `cancelled` are as
    /// [`preview_rewrite`](super::Workspace::preview_rewrite) takes them.
    /// `workspace` must be the workspace that planned this preview, which
    /// keeps its own handle of that workspace's revision.
    ///
    /// In this order: the preview lets go all it holds, each planned item
    /// and each candidate with its identity pin; `cancelled` is asked once,
    /// before the rename log's mutex is taken, a yes being
    /// [`ChanError::Cancelled`], so a
    /// replan asked past its cutoff reads no log and waits behind no
    /// record's persistence; then `suffix` is planned as `preview_rewrite`
    /// plans from its read of the log on: the log and its revision read
    /// again under the log's mutex, one graph snapshot, and one look per
    /// candidate that is not live. No candidate is listed at a path
    /// [`retain`](Self::retain) holds outside the preview, a retained note's
    /// path at planning or a retained moved file's new path: such a path is
    /// not asked of `live`, looked at or pinned again, so what was retained
    /// of it is its only capture, a suffix item's own file included where
    /// it left as a backlink. The allowance of identity pins is the one
    /// `preview_rewrite` read for this preview, less the pins and records
    /// `retain` moved out: the descriptor table is not read again, and the
    /// preview's own pins are let go before any is taken, so the move never
    /// holds more than that one allowance, on a second replan as on the
    /// first.
    ///
    /// On `Ok` the preview holds the new planning and expects the revision
    /// it read. A reservation an earlier planning of this preview answered
    /// advances nothing this planning expects: while one is held the
    /// revision read is odd, and the preview does not stand, also once that
    /// reservation is finished. On `Err` (a cancel, or a graph that cannot
    /// be read) the preview holds no item, no candidate and no pin, and does
    /// not stand until a later call answers `Ok`; what was retained is
    /// untouched. It changes no file, no graph row, and neither the log nor
    /// its revision.
    pub fn replan_suffix(
        &mut self,
        workspace: &super::Workspace,
        suffix: &[super::RenamePlan],
        live: &dyn Fn(&str) -> bool,
        cancelled: &dyn Fn() -> bool,
    ) -> crate::error::Result<()> {
        self.candidates.clear();
        self.items.clear();
        // An odd expectation never stands: it is what the preview keeps
        // where the planning below fails.
        self.expected = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        if cancelled() {
            return Err(crate::error::ChanError::Cancelled);
        }
        let planned = workspace.plan_rewrite(
            suffix,
            self.allowance.saturating_sub(self.retained_pins),
            self.retained_paths.as_ref(),
            live,
            cancelled,
        )?;
        self.expected = planned.expected;
        self.items = planned.items;
        self.candidates = planned.candidates;
        Ok(())
    }
}

/// One read of the rename log under its mutex: the map, its revision, and
/// the two counts of its changes.
struct LogRead {
    map: std::collections::HashMap<String, String>,
    revision: u64,
    changes: u64,
    cleared_at: u64,
}

/// Read the rename log of `workspace` under one hold of its mutex, a
/// poisoned one taken as it is, with nothing else held.
fn read_log(workspace: &super::Workspace) -> LogRead {
    let log = workspace
        .rename_log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    LogRead {
        map: log.clone(),
        revision: workspace
            .rename_log_revision
            .load(std::sync::atomic::Ordering::Acquire),
        changes: workspace
            .rename_log_changes
            .load(std::sync::atomic::Ordering::Relaxed),
        cleared_at: workspace
            .rename_log_cleared_at
            .load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// Each file the retained items moved, by its first old path, mapped to the
/// last path the items gave it: a later pair that moves a file again from
/// where an earlier one left it is the same file's entry.
fn destinations(items: &[RetainedItem]) -> std::collections::HashMap<String, String> {
    // Where a file the items moved is now, mapped to its first old path.
    let mut at: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (old, new) in items.iter().flat_map(|item| &item.moved) {
        let first = at.remove(old).unwrap_or_else(|| old.clone());
        map.insert(first.clone(), new.clone());
        at.insert(new.clone(), first);
    }
    map
}

/// What the retained items' records and a read of the rename log compose
/// to: the link rewrite to visit the retained notes with, and the old paths
/// whose translation cannot be told.
struct Composition {
    plan: super::RewritePlan,
    uncertain: std::collections::BTreeSet<String>,
}

/// The map the pairs of `pairs` leave once each, in order, is redirected
/// into an empty map: every value equal to a pair's old path is made that
/// pair's new path, then the old path is set to the new one. It is made in
/// one pass from the last pair, linear in the pairs: `onward` holds where
/// the pairs after the one at hand take a path, so a pair's old path ends
/// at its new path taken through `onward`, and the first pair the walk
/// meets for an old path is that path's last.
fn closed(pairs: &[(&String, &String)]) -> std::collections::HashMap<String, String> {
    let mut onward: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (old, new) in pairs.iter().rev() {
        let last = onward.get(new.as_str()).copied().unwrap_or(new.as_str());
        onward.insert(old.as_str(), last);
        map.entry((*old).clone()).or_insert_with(|| last.to_owned());
    }
    map
}

/// Compose the pairs of `items` with `log`, the rename log as read, in the
/// order the events happened: the retained items' records first, among
/// themselves, then what the log has recorded since its last clear. Nothing
/// a retained pair says is applied to a value the log holds now. Its cost
/// is linear in the log's entries and the items' pairs, and one pass over
/// the items' distinct records for each item.
///
/// An item's record is still in the log exactly where no clear followed it,
/// which the counts say: `cleared_at` is then below the item's count. Its
/// pairs are left as the log maps them, since the log has folded every later
/// rename into them. Whether the log holds a pair's key is never that test.
///
/// For an item a clear took, the changes of the log that clear erased are
/// counted from the later of the item's record and the release mark
/// (`released_at`; a release never marked counts from the record), less the
/// retained items' own records in that span, counted as records, since one
/// record advances the count once however many plans it recorded. Where any
/// is left, a rename this move did not make and did not fence may have
/// moved the pair's file on unseen: each of the item's pairs is uncertain.
/// A pair is uncertain too where the log now holds an entry at its old
/// path, made since the clear by a rename from that name, which the one key
/// cannot tell from the pair's own file. The log's entry is left as it is.
///
/// Every other pair a clear took is closed among the items' own pairs, in
/// record order, and entered with its new path taken once through the log
/// as read. The log's own entries are never rewritten, so a newer mapping
/// whose destination reuses a pair's old path keeps its destination.
///
/// The plan's moved files are each file the items moved, taken once by its
/// first old path, at the path the composed map gives that old path. A file
/// whose old path is uncertain is left out. Where two of them come to one
/// path, two files are said to be at one name: both old paths are
/// uncertain and the path is no moved file's.
///
/// The pairs a clear took are certain together or not at all. A pair closed
/// onto an uncertain pair, or one an uncertain pair was closed onto, would
/// be taken through the log at a name that is another file's. So where any
/// old path is uncertain after all that, by any of those causes, every pair
/// entered for a clear is taken out again: its old path is uncertain, and
/// its file is no moved file of the plan. The composed map is then the log
/// as read, and a pair the log still holds applies as the log maps it.
fn composed(
    log: &std::collections::HashMap<String, String>,
    cleared_at: u64,
    released_at: Option<u64>,
    items: &[RetainedItem],
) -> Composition {
    let records: std::collections::BTreeSet<u64> =
        items.iter().map(|item| item.recorded_at).collect();
    let mut uncertain = std::collections::BTreeSet::new();
    // The pairs a clear took that nothing of their own makes uncertain, in
    // record order.
    let mut certain: Vec<(&String, &String)> = Vec::new();
    for item in items {
        if cleared_at < item.recorded_at {
            continue;
        }
        let base = item.recorded_at.max(released_at.unwrap_or(0));
        let own = records
            .iter()
            .filter(|&&at| base < at && at <= cleared_at)
            .count() as u64;
        let foreign = cleared_at.saturating_sub(base).saturating_sub(own);
        for (old, new) in &item.pairs {
            if foreign > 0 || log.contains_key(old) {
                uncertain.insert(old.clone());
            } else {
                certain.push((old, new));
            }
        }
    }
    let cleared = closed(&certain);
    let mut effective = log.clone();
    for (old, value) in &cleared {
        let onward = log.get(value).unwrap_or(value).clone();
        effective.insert(old.clone(), onward);
    }
    let heads = destinations(items);
    // Each path a moved file comes to, with the old paths that come to it.
    let mut reached: std::collections::HashMap<&String, Vec<&String>> =
        std::collections::HashMap::new();
    for old in heads.keys() {
        if uncertain.contains(old) {
            continue;
        }
        if let Some(projected) = effective.get(old) {
            reached.entry(projected).or_default().push(old);
        }
    }
    let mut view: Vec<(String, String)> = Vec::new();
    for (projected, olds) in reached {
        if olds.len() == 1 {
            view.push((olds[0].clone(), projected.clone()));
        } else {
            uncertain.extend(olds.into_iter().cloned());
        }
    }
    // Certain together or not at all: no pair entered for a clear has a key
    // the log holds, so taking each out leaves the log as read.
    if !uncertain.is_empty() {
        for old in cleared.into_keys() {
            effective.remove(&old);
            uncertain.insert(old);
        }
        view.retain(|(old, _)| !uncertain.contains(old));
    }
    let mut plan = super::RewritePlan::new(
        effective,
        view.iter().map(|(old, projected)| (old, projected)),
    );
    for old in &uncertain {
        plan.uncertain_links.insert(old.clone());
        if let Some(stem) = old.strip_suffix(".md") {
            plan.uncertain_links.insert(stem.to_owned());
        }
    }
    Composition { plan, uncertain }
}

impl super::RewritePlan {
    /// Compose what a move's retained items recorded with the rename log as
    /// it stands now, and answer the plan its link rewrite visits the
    /// retained notes with ([`ComposedPlan`]). `retained` is taken by
    /// value, since the pass that composes is the one that ends its pins.
    ///
    /// The log, its revision and its two counts of changes are read
    /// together under one hold of the log's mutex. An odd revision (a
    /// record is outstanding) cannot be composed with: `retained` is handed
    /// back unchanged as the `Err`, its pins still open, for the caller to
    /// try again within its cutoff or to give up
    /// ([`RetainedLinks::into_conflicts`]).
    ///
    /// The composition follows the order the events happened in, never the
    /// plan a record answered: an item whose record the log still holds is
    /// taken as the log maps it now; an item whose record a clear of the
    /// log took is entered again, its new path taken once through what the
    /// log has recorded since, where nothing says its file may have moved
    /// unseen. Where a change of the log that was neither this move's nor
    /// made before its release mark was erased by that clear, where another
    /// rename took the item's old name after the clear, or where two files
    /// the items moved come to one path, the pair is uncertain: nothing is
    /// composed from it, and the notes it concerns are refused
    /// ([`ComposedPlan::targets`], [`ComposedPlan::path_of`]).
    ///
    /// The pairs a clear took are certain together or not at all: where any
    /// pair is uncertain, by any of those causes, every pair a clear took is
    /// uncertain with it and none of them is entered, since a pair entered
    /// beside an uncertain one of the same move can be taken through the
    /// log at a name that is another file's. The composed map is then the
    /// log as it stands, and an item whose record the log still holds
    /// applies as the log maps it.
    ///
    /// One limit is the log's own, the one
    /// [`rewrite`](super::RewritePlan::rewrite) documents: where another
    /// file took the old name of a pair the log still holds and was renamed
    /// from it, that rename overwrote the pair's entry, the pair maps to
    /// that file's destination, and nothing here can tell. It reaches back
    /// through a chain: a pair a clear took follows what the log holds at
    /// its new path, so where a later item of the move renamed its file on
    /// after the clear and another file then took that middle name and was
    /// renamed from it, the earlier pair maps to that other file's
    /// destination too, with nothing uncertain.
    ///
    /// It takes the log's mutex for that one read, with nothing else held,
    /// and so can wait behind another thread's record, which persists the
    /// log under that mutex; a caller runs it under a share or an
    /// admission, never under an exclusive hold. It touches no file.
    pub fn compose(
        workspace: &super::Workspace,
        retained: RetainedLinks,
    ) -> std::result::Result<ComposedPlan, RetainedLinks> {
        let read = read_log(workspace);
        if !read.revision.is_multiple_of(2) {
            return Err(retained);
        }
        let RetainedLinks {
            items,
            candidates,
            released_at,
        } = retained;
        let composition = composed(&read.map, read.cleared_at, released_at, &items);
        let moved_to = destinations(&items);
        let notes = candidates
            .into_iter()
            .map(|candidate| {
                (
                    candidate.now,
                    ComposedNote {
                        links_to: candidate.links_to,
                        vouched: candidate.vouched,
                        had_live: candidate.had_live,
                        identity: candidate.identity,
                    },
                )
            })
            .collect();
        Ok(ComposedPlan {
            items,
            released_at,
            destinations: moved_to,
            notes,
            plan: composition.plan,
            uncertain: composition.uncertain,
            revision: read.revision,
            changes: read.changes,
            handed: false,
            refused: Vec::new(),
        })
    }
}

/// The link rewrite of a move's retained items, composed with the rename
/// log ([`RewritePlan::compose`](super::RewritePlan::compose)): the plan to
/// rewrite each note with, the notes to visit, and which of them cannot be
/// translated. It holds every retained note for its life, each pinned
/// note's handle until the note is handed out or refused.
///
/// The caller takes the notes once ([`targets`](Self::targets)), reads what
/// that refused ([`conflicts`](Self::conflicts)), and then, before each
/// note's visit and under that visit's admission, composes again where the
/// log moved ([`revalidate`](Self::revalidate)), asks where the note is now
/// ([`path_of`](Self::path_of)) and rewrites it with the current plan
/// ([`plan`](Self::plan)). A note whose `path_of` answers `None` is not
/// visited, and counting it is the caller's, as counting a pin that does
/// not match is.
#[derive(Debug)]
pub struct ComposedPlan {
    /// The retained items, for a later composition.
    items: Vec<RetainedItem>,
    /// The release mark of the retained prefix.
    released_at: Option<u64>,
    /// Each file the items moved, by its first old path, mapped to the last
    /// path the items gave it.
    destinations: std::collections::HashMap<String, String>,
    /// Every retained note, by its path at planning.
    notes: std::collections::BTreeMap<String, ComposedNote>,
    /// The last composition's link rewrite.
    plan: super::RewritePlan,
    /// The old paths the last composition could not translate.
    uncertain: std::collections::BTreeSet<String>,
    /// The log's revision the last composition read.
    revision: u64,
    /// The count of the log's changes the last composition read.
    changes: u64,
    /// The notes were handed out.
    handed: bool,
    /// What the hand-out refused, each by its last known path.
    refused: Vec<String>,
}

/// A note of a [`ComposedPlan`]: what its retained note kept, its path at
/// planning being its key.
#[derive(Debug)]
struct ComposedNote {
    links_to: std::collections::BTreeSet<String>,
    vouched: bool,
    had_live: bool,
    identity: super::Identity,
}

/// Whether the translation of the note planned at `now` is uncertain under
/// `uncertain`, the old paths that cannot be translated: its own old path
/// is one of them; or the graph vouches for what it links to and that list
/// names one of them; or the graph does not, and there is any, since a link
/// the graph never answered for may name it.
fn is_uncertain(
    uncertain: &std::collections::BTreeSet<String>,
    now: &str,
    note: &ComposedNote,
) -> bool {
    uncertain.contains(now)
        || if note.vouched {
            note.links_to.iter().any(|old| uncertain.contains(old))
        } else {
            !uncertain.is_empty()
        }
}

impl ComposedPlan {
    /// Compose again where the rename log moved since the last composition,
    /// before a note's visit and under that visit's admission. The log is
    /// read as [`RewritePlan::compose`](super::RewritePlan::compose) reads
    /// it. `None`: the revision is odd (a record is outstanding), nothing
    /// is changed, and the plan as it stands is not to be written from.
    /// `Some(false)`: the revision and the count of changes are those the
    /// last composition read, and nothing is changed. `Some(true)`: the
    /// plan and the set of uncertain pairs are replaced by a composition
    /// with the log as it stands now, so [`plan`](Self::plan) and
    /// [`path_of`](Self::path_of) answer by it from then on;
    /// [`conflicts`](Self::conflicts) and the targets handed out are not
    /// changed.
    ///
    /// It takes the log's mutex for one read, with nothing else held, and
    /// so can wait behind another thread's record, which persists the log
    /// under that mutex. It touches no file.
    pub fn revalidate(&mut self, workspace: &super::Workspace) -> Option<bool> {
        let read = read_log(workspace);
        if !read.revision.is_multiple_of(2) {
            return None;
        }
        if read.revision == self.revision && read.changes == self.changes {
            return Some(false);
        }
        let composition = composed(&read.map, read.cleared_at, self.released_at, &self.items);
        self.plan = composition.plan;
        self.uncertain = composition.uncertain;
        self.revision = read.revision;
        self.changes = read.changes;
        Some(true)
    }

    /// The link rewrite of the last composition: each note's new text is
    /// its [`rewrite`](super::RewritePlan::rewrite) at the path
    /// [`path_of`](Self::path_of) answers for it. The borrow ends at the
    /// next [`revalidate`](Self::revalidate), which may replace the plan.
    pub fn plan(&self) -> &super::RewritePlan {
        &self.plan
    }

    /// Hand the retained notes out, once, in the order of their paths at
    /// planning; a second call answers nothing and changes nothing. For
    /// each note:
    ///
    /// - one that is no file the retained items moved, planned at a path
    ///   that is such a file's last destination, is dropped and is no
    ///   conflict: the moved file is the note at that path;
    /// - one nothing proves (not live, and holding no pin: planning found
    ///   no regular file or had no allowance left, or recorded it on the
    ///   Windows folder path and no reopen made the record a pin), and one
    ///   whose translation is uncertain under this composition, is refused:
    ///   its identity is let go and its last known path joins
    ///   [`conflicts`](Self::conflicts);
    /// - any other gets a target. A file the retained items moved is never
    ///   live and takes its pin. Any other note is live where the caller's
    ///   live check took it at planning, a pin planning took of it let go,
    ///   and takes its pin otherwise.
    ///
    /// A note's translation is uncertain where its own old path is
    /// uncertain; where the graph was asked about every pair of the move
    /// for it and knows it to link to an uncertain pair; and, for a note
    /// the graph cannot vouch for (reached only as a destination of the
    /// log, or first listed by a planning made after an item was retained),
    /// where any pair is uncertain.
    ///
    /// A target's [`path`](super::RewriteTarget::path) is the note's last
    /// known path at this hand-out, by which the caller names it: a moved
    /// file's path under this composition, any other note's path at
    /// planning. It is not the visit's path once the log moves, which
    /// [`path_of`](Self::path_of) answers. No path is left out for not
    /// being a note the graph indexes: the visit answers that.
    ///
    /// It closes the handles of the notes it refuses and of the live notes
    /// it hands out, takes no lock, and reads no file.
    pub fn targets(&mut self) -> Vec<super::RewriteTarget> {
        if self.handed {
            return Vec::new();
        }
        self.handed = true;
        let taken: std::collections::HashSet<&String> = self.destinations.values().collect();
        let mut targets = Vec::new();
        for (now, note) in &mut self.notes {
            let moved = self.destinations.contains_key(now);
            if !moved && taken.contains(now) {
                continue;
            }
            let live = !moved && note.had_live;
            let certain = !self.uncertain.contains(now);
            let path = match self.destinations.get(now) {
                Some(destination) => self
                    .plan
                    .effective
                    .get(now)
                    .filter(|_| certain)
                    .unwrap_or(destination)
                    .clone(),
                None => now.clone(),
            };
            if !(live || matches!(note.identity, super::Identity::Pinned(_)))
                || is_uncertain(&self.uncertain, now, note)
            {
                note.identity = super::Identity::Unpinned;
                self.refused.push(path);
                continue;
            }
            let identity = if live {
                super::Identity::Live
            } else {
                std::mem::take(&mut note.identity)
            };
            note.identity = super::Identity::Unpinned;
            targets.push(super::RewriteTarget {
                path,
                planned_at: now.clone(),
                live,
                identity,
            });
        }
        targets
    }

    /// Where the note of `target` is under the current composition: a file
    /// the retained items moved at the path the composed map gives its old
    /// path, any other note at its path at planning. A note another rename
    /// moved since is not followed: its visit finds no file of its pin
    /// there, and the caller counts it. `None` where the note's translation
    /// is uncertain now, which the caller counts as a conflict by
    /// [`path`](super::RewriteTarget::path), and where this plan holds no
    /// note at the target's path at planning. The note is found by
    /// [`planned_at`](super::RewriteTarget::planned_at) alone. It takes no
    /// lock and reads no file.
    pub fn path_of(&self, target: &super::RewriteTarget) -> Option<String> {
        let now = target.planned_at();
        let note = self.notes.get(now)?;
        if is_uncertain(&self.uncertain, now, note) {
            return None;
        }
        let moved = self
            .plan
            .effective
            .get(now)
            .filter(|_| self.destinations.contains_key(now));
        Some(moved.map_or(now, String::as_str).to_owned())
    }

    /// What the hand-out refused, each note by its last known path then, in
    /// the order of the notes' paths at planning: empty before
    /// [`targets`](Self::targets), fixed by it, and never changed by a
    /// later composition. A note refused at its visit is the caller's to
    /// count. It takes no lock and reads no file.
    pub fn conflicts(&self) -> Vec<String> {
        self.refused.clone()
    }
}

#[cfg(test)]
#[path = "workspace_rename_log_tests.rs"]
mod rename_log_tests;
