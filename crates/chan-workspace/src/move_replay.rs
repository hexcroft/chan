//! Replay of a workspace's moves: what is done, after a restart, with the
//! records the move store holds ([`Workspace::replay_moves`]).
//!
//! A pass reads every record of the store, takes for itself every move no
//! value of this process owns, reads that move's records again under the
//! ownership, and proves every record it read again durable at its name
//! before anything is decided from it. Only then is each move settled, in
//! the sequence the store gave the moves: a done record is reported, a held
//! envelope is kept and the open record beside it removed, and the open
//! record of a move that only reserved its private names is settled from
//! what its private names and its source hold. Every other move is reported
//! pending, with what it waits for, and nothing of it is changed.
//!
//! A pass never writes, renames or removes anything in the user's tree:
//! what it finds at a private name is owed, never unlinked. It writes held
//! envelopes and removes open records, held envelopes that hold nothing
//! back and done records past their keeping time, through the store's own
//! calls, and it syncs directories.
//!
//! [`Workspace::replay_moves`]: crate::Workspace::replay_moves

use std::collections::HashSet;
use std::time::SystemTime;

use crate::error::{ChanError, Result};
use crate::file_identity::FileNumber;
use crate::fs_ops;
use crate::move_intent::{
    DoneMapping, HeldMove, LiveOwner, MoveIntent, MoveStore, PrivateDebt, PrivateRole, Scan,
};
use crate::move_private::folder_of;
use crate::move_volume::{root_matches, stamp_proves};
use crate::rooted_fs::{EntryObservation, PrivateLook, RootedFs};
use crate::sidecar_store::Outcome;

/// A move a replay found never begun, its entry still at its source, and
/// ended: its open record is gone
/// ([`MoveReplay::restored`](crate::MoveReplay::restored)). A private name
/// the move reserved that held an entry is owed by the move's held
/// envelope, which the same replay reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredMove {
    intent_id: String,
    src: String,
    dst: String,
}

impl RestoredMove {
    fn of(open: &MoveIntent) -> Self {
        Self {
            intent_id: open.intent_id().to_string(),
            src: open.src().to_string(),
            dst: open.dst().to_string(),
        }
    }

    /// The move's id.
    pub fn intent_id(&self) -> &str {
        &self.intent_id
    }

    /// The path the move was to take its entry from, relative to the
    /// workspace root: the entry is there.
    pub fn src(&self) -> &str {
        &self.src
    }

    /// The path the move was to take its entry to, relative to the
    /// workspace root.
    pub fn dst(&self) -> &str {
        &self.dst
    }
}

/// A move a replay did not settle ([`MoveReplay::pending`](crate::MoveReplay::pending)),
/// with why ([`PendingCause`]). Its records stand as the replay found them
/// or left them, so the move's paths are not settled and nothing may be
/// decided from it; a later replay takes again each of its records that
/// stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMove {
    intent_id: String,
    src: String,
    dst: String,
    cause: PendingCause,
    private_name: Option<String>,
}

impl PendingMove {
    /// The move's id.
    pub fn intent_id(&self) -> &str {
        &self.intent_id
    }

    /// The path the move takes its entry from, relative to the workspace
    /// root.
    pub fn src(&self) -> &str {
        &self.src
    }

    /// The path the move takes its entry to, relative to the workspace
    /// root.
    pub fn dst(&self) -> &str {
        &self.dst
    }

    /// Why the move is not settled.
    pub fn cause(&self) -> PendingCause {
        self.cause
    }

    /// The private name of the move, relative to the workspace root, that
    /// is the cause, where one is.
    pub fn private_name(&self) -> Option<&str> {
        self.private_name.as_deref()
    }
}

/// Why a replay did not settle a move ([`PendingMove`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PendingCause {
    /// A record of the move could not be read again, or is no record, or
    /// its open record could not be proved durable at its name.
    Unproved,
    /// Nothing was decided from what the move is settled from: an open
    /// record that is no reservation, left for a later replay with nothing
    /// looked at; a reservation whose private name, source or workspace
    /// root could not be observed, or whose findings could not be made
    /// durable (the syncs, and the looks and the observation made again
    /// after them); or a move whose replay failed at the test hook that
    /// ends it, reported so in the place of what was found and done for
    /// it, which stands.
    Unobserved,
    /// A private name of the move is not in the folder its record seals, or
    /// no folder was found on the way to it, or the workspace root is not
    /// the one its record was written under.
    OtherParent,
    /// The move's done record could not be proved durable at its name.
    DoneUncertain,
    /// The move's held envelope could not be proved durable at its name, or
    /// the replay's write of one did not answer that it is.
    HoldUncommitted,
    /// The move's records say two things at once: a held envelope that
    /// holds another open record than the one at its name, a done record
    /// beside a held envelope, or a done record no mapping is built from
    /// ([`DoneMapping`]: a history that has not landed, or no completion
    /// time), which the decoder refuses to read. Every record is kept.
    Inconsistent,
    /// What the move was settled as is durable and reported, its held
    /// envelope where it has one, and the removal of its open record did
    /// not answer that the record is durably gone.
    OpenKept,
}

/// What one replay pass did, by move ([`replay`]): what the workspace's
/// public answer is built from.
#[derive(Debug, Default)]
pub(crate) struct ReplayPass {
    /// The store's files that could not be read, or are no record, and the
    /// directories that could not be listed: where there is one, the pass
    /// decided nothing and every other list is empty.
    pub(crate) unreadable: Vec<String>,
    /// The ids of the moves a value of this process owned.
    pub(crate) live: Vec<String>,
    pub(crate) restored: Vec<RestoredMove>,
    pub(crate) completed: Vec<DoneMapping>,
    pub(crate) held: Vec<HeldMove>,
    pub(crate) pending: Vec<PendingMove>,
}

impl ReplayPass {
    fn append(&mut self, mut other: Self) {
        self.unreadable.append(&mut other.unreadable);
        self.live.append(&mut other.live);
        self.restored.append(&mut other.restored);
        self.completed.append(&mut other.completed);
        self.held.append(&mut other.held);
        self.pending.append(&mut other.pending);
    }
}

/// One private name a move's record names, as a look found it
/// ([`private_findings`]).
#[derive(Debug)]
pub(crate) struct PrivateFinding {
    pub(crate) role: PrivateRole,
    /// The name's path, relative to the workspace root.
    pub(crate) path: String,
    pub(crate) look: PrivateLook,
}

/// Look at every private name the open record `open` names, the private
/// name, the probe name and the spare in that sequence, each in the folder
/// at its path ([`RootedFs::look_private`]). Nothing is judged: whether
/// each folder is the one the record seals is [`sealed_parent`]'s to say.
/// Nothing is changed.
pub(crate) fn private_findings(fs: &RootedFs, open: &MoveIntent) -> Vec<PrivateFinding> {
    let roles = [
        PrivateRole::PrivateLeaf,
        PrivateRole::ProbeLeaf,
        PrivateRole::CaseSpare,
    ];
    roles
        .into_iter()
        .filter_map(|role| {
            let path = open.sealed(role)?;
            let look = fs.look_private(&path);
            Some(PrivateFinding { role, path, look })
        })
        .collect()
}

/// Whether the folder `finding` was looked at in is the one the open record
/// `open` seals for that name's role, under a live root numbered
/// `root_number`: the destination's folder for the probe name, the
/// source's for every other. The folder's live number must prove the
/// recorded one by the rule that outlives a restart ([`stamp_proves`]):
/// the record puts that folder on its own root's device, the live folder is
/// on the live root's, and the inode or file id is the recorded one. A
/// finding that found no folder, or made no look, proves nothing.
pub(crate) fn sealed_parent(
    open: &MoveIntent,
    finding: &PrivateFinding,
    root_number: &FileNumber,
) -> bool {
    let (PrivateLook::Absent { parent } | PrivateLook::Occupied { parent }) = &finding.look else {
        return false;
    };
    let (Some(witness), Some((source, destination))) = (open.source_witness(), open.parents())
    else {
        return false;
    };
    let sealed = match finding.role {
        PrivateRole::ProbeLeaf => destination,
        PrivateRole::PrivateLeaf | PrivateRole::CaseSpare | PrivateRole::Beside => source,
    };
    let rooted = sealed.device() == witness.root_number.device();
    stamp_proves(&sealed.stamp(), rooted, parent, root_number)
}

/// The whole number of the workspace root of `fs`, where that root is the
/// one the open record `open` was written under. The root is read once:
/// the number kept with its handle ([`RootedFs::root_held`]) and the
/// volume that handle lies on, read now, must name what the record names
/// ([`root_matches`]): its filesystem, the root's inode or file id, the
/// volume's filesystem id, UUID, or GUID and serial number, and a
/// subvolume it records.
///
/// `Ok(Some(number))`: they do, and `number` is the root's, the one what
/// is found under the root is judged with. `Ok(None)`: both were read and
/// they name another root. `Err`: the root's number or its volume could
/// not be read. An unread root is never answered as another root.
pub(crate) fn root_proves(fs: &RootedFs, open: &MoveIntent) -> Result<Option<FileNumber>> {
    let (root, number) = fs.root_held();
    let Some(number) = number else {
        return Err(ChanError::Io(
            "the workspace root answered no file number when it was opened".to_string(),
        ));
    };
    let domain = fs.domain_at("", &*root).map_err(|error| {
        ChanError::io_with_context(error, "reading the volume that holds the workspace root")
    })?;
    let witness = open.source_witness();
    let proves = witness.is_some_and(|witness| root_matches(&witness.root, &domain, &number));
    Ok(proves.then_some(number))
}

/// One move a pass took for itself: its guard, and what the pass's first
/// read found of its paths, which a report names it by.
struct Owned {
    owner: LiveOwner,
    intent_id: String,
    src: String,
    dst: String,
}

impl Owned {
    /// The move reported pending for `cause`, the private name
    /// `private_name` the cause where one is.
    fn pending(&self, cause: PendingCause, private_name: Option<&str>) -> PendingMove {
        PendingMove {
            intent_id: self.intent_id.clone(),
            src: self.src.clone(),
            dst: self.dst.clone(),
            cause,
            private_name: private_name.map(str::to_string),
        }
    }
}

/// The records of one owned move as read again, before their barrier: the
/// record at `moves/` (open or done) and the held envelope, each where
/// there is one.
struct Read {
    owned: Owned,
    record: Option<MoveIntent>,
    held: Option<HeldMove>,
}

/// The records of one owned move, each with whether its barrier answered
/// `Done` in this pass.
struct Group {
    owned: Owned,
    record: Option<(MoveIntent, bool)>,
    held: Option<(HeldMove, bool)>,
}

impl Group {
    /// The move's place in the sequence of the store's moves.
    fn order(&self) -> u64 {
        match (&self.record, &self.held) {
            (Some((record, _)), _) => record.order(),
            (None, Some((held, _))) => held.open().order(),
            (None, None) => 0,
        }
    }
}

/// Replay every move of `store`, the move store of the workspace whose
/// root `fs` is, once ([`ReplayPass`]). `Err` only where the pass could not
/// go on once it read the store: nothing was then taken or decided.
pub(crate) fn replay(fs: &RootedFs, store: &MoveStore) -> Result<ReplayPass> {
    let mut pass = ReplayPass::default();
    let scan = store.scan();
    if !scan.unreadable.is_empty() {
        pass.unreadable = scan.unreadable;
        return Ok(pass);
    }
    // The first read decides nothing but which moves there are: the
    // sequence and the reserved names only grow with it.
    store.merge(&scan);
    move_point!(fs.root(), "", ReplayScanned).map_err(|error| {
        ChanError::io_with_context(error, "replaying the moves of the workspace")
    })?;

    let mut owned = Vec::new();
    for (intent_id, src, dst) in moves_of(&scan) {
        match store.own(&intent_id) {
            Some(owner) => owned.push(Owned {
                owner,
                intent_id,
                src,
                dst,
            }),
            None => pass.live.push(intent_id),
        }
    }

    // What each move's records are, read again while the pass owns it: an
    // owner that held it between the two reads has finished with it.
    let mut reads = Vec::new();
    for owned in owned {
        let read = store.scan_owned(&owned.owner);
        let mut found = ReplayPass::default();
        if !read.unreadable.is_empty() {
            for unread in &read.unreadable {
                tracing::warn!(file = unread, "a move's record cannot be read again");
            }
            found
                .pending
                .push(owned.pending(PendingCause::Unproved, None));
            finish(fs, owned, found, &mut pass);
            continue;
        }
        let Scan {
            opens, dones, held, ..
        } = read;
        let record = opens.into_iter().chain(dones).next();
        let held = held.into_iter().next();
        if record.is_none() && held.is_none() {
            finish(fs, owned, found, &mut pass);
            continue;
        }
        reads.push(Read {
            owned,
            record,
            held,
        });
    }

    let mut groups = proved(store, reads);
    groups.sort_by(|one, other| {
        let ids = (&one.owned.intent_id, &other.owned.intent_id);
        one.order()
            .cmp(&other.order())
            .then_with(|| ids.0.cmp(ids.1))
    });
    let now = SystemTime::now();
    for group in groups {
        let found = decide(fs, store, &group, now);
        finish(fs, group.owned, found, &mut pass);
    }
    Ok(pass)
}

/// Each move `scan` found a record of, once, by its id, with the paths its
/// first record names, in the scan's sequence.
fn moves_of(scan: &Scan) -> Vec<(String, String, String)> {
    let held = scan.held.iter().map(HeldMove::open);
    let records = scan.opens.iter().chain(&scan.dones).chain(held);
    let mut seen = HashSet::new();
    records
        .filter(|record| seen.insert(record.intent_id()))
        .map(|record| {
            let id = record.intent_id().to_string();
            (id, record.src().to_string(), record.dst().to_string())
        })
        .collect()
}

/// Run the fresh barrier once over every record of `reads`, each with the
/// bytes read under the pass's ownership ([`MoveStore::prove_scan`]), and
/// answer each move's records with what their barrier answered.
fn proved(store: &MoveStore, reads: Vec<Read>) -> Vec<Group> {
    let mut all = Scan::default();
    let mut shapes = Vec::with_capacity(reads.len());
    for Read {
        owned,
        record,
        held,
    } in reads
    {
        let done = match record {
            Some(record) if record.is_done() => {
                all.dones.push(record);
                Some(true)
            }
            Some(record) => {
                all.opens.push(record);
                Some(false)
            }
            None => None,
        };
        shapes.push((owned, done, held.is_some()));
        all.held.extend(held);
    }
    // One answer for each record: the open records', then the done ones',
    // then the envelopes'.
    let mut answers = store.prove_scan(&all).into_iter();
    let mut answer = || matches!(answers.next(), Some(Outcome::Done(())));
    let opens: Vec<_> = all.opens.into_iter().map(|open| (open, answer())).collect();
    let dones: Vec<_> = all.dones.into_iter().map(|done| (done, answer())).collect();
    let held: Vec<_> = all.held.into_iter().map(|held| (held, answer())).collect();
    let (mut opens, mut dones, mut held) = (opens.into_iter(), dones.into_iter(), held.into_iter());
    shapes
        .into_iter()
        .map(|(owned, done, has_held)| Group {
            owned,
            record: match done {
                Some(true) => dones.next(),
                Some(false) => opens.next(),
                None => None,
            },
            held: if has_held { held.next() } else { None },
        })
        .collect()
}

/// End the pass's work on the move `owned`, whose report is `found`: the
/// point that names the end is reached, and only then is the report taken
/// into `pass` and the move let go. Where the point fails, the move is
/// reported pending, unobserved, in place of what was found.
fn finish(fs: &RootedFs, owned: Owned, found: ReplayPass, pass: &mut ReplayPass) {
    match move_point!(fs.root(), &owned.src, IntentReplayed) {
        Ok(()) => pass.append(found),
        Err(error) => {
            let intent = owned.intent_id.as_str();
            tracing::warn!(intent, %error, "the end of a move's replay failed");
            pass.pending
                .push(owned.pending(PendingCause::Unobserved, None));
        }
    }
    let Owned { owner, .. } = owned;
    drop(owner);
}

/// Settle the move `group` holds the records of, from those records and
/// their barriers alone, and answer what is reported of it.
fn decide(fs: &RootedFs, store: &MoveStore, group: &Group, now: SystemTime) -> ReplayPass {
    let mut found = ReplayPass::default();
    let owned = &group.owned;
    let (record, held) = (&group.record, &group.held);

    // Records that contradict each other decide nothing but the cause.
    if let (Some((record, _)), Some((held, _))) = (record, held) {
        if record.is_done() || held.open() != record {
            found
                .pending
                .push(owned.pending(PendingCause::Inconsistent, None));
            return found;
        }
    }
    // A record whose barrier did not answer decides nothing; a held
    // envelope's answers for its move.
    let unproved = match (record, held) {
        (_, Some((_, false))) => Some(PendingCause::HoldUncommitted),
        (Some((record, false)), _) if record.is_done() => Some(PendingCause::DoneUncertain),
        (Some((_, false)), _) => Some(PendingCause::Unproved),
        _ => None,
    };
    if let Some(cause) = unproved {
        found.pending.push(owned.pending(cause, None));
        return found;
    }

    match (record, held) {
        (Some((done, _)), None) if done.is_done() => {
            match store.prune_owned(done, now) {
                Outcome::Done(true) => {}
                // The record was proved in this pass, and stands or may.
                pruned => {
                    if let Outcome::NotDone(error) | Outcome::Unknown(error) = pruned {
                        let intent = done.intent_id();
                        tracing::warn!(intent, %error, "a done move's record was not pruned");
                    }
                    match DoneMapping::of(done) {
                        Some(mapping) => found.completed.push(mapping),
                        // The decoder refuses a done record with a history
                        // that has not landed or with no completion time:
                        // this answers only the `None` the type allows.
                        None => found
                            .pending
                            .push(owned.pending(PendingCause::Inconsistent, None)),
                    }
                }
            }
        }
        // A held envelope decides for its move, ahead of the open record.
        (Some((open, _)), Some((held, _))) => {
            if let Outcome::NotDone(error) | Outcome::Unknown(error) = store.remove_open(open) {
                let intent = open.intent_id();
                tracing::warn!(intent, %error, "a held move's open record was not removed");
                found
                    .pending
                    .push(owned.pending(PendingCause::OpenKept, None));
            }
            found.held.push(held.clone());
        }
        (None, Some((held, _))) => match store.remove_held(held) {
            Outcome::Done(()) => {}
            Outcome::NotDone(_) | Outcome::Unknown(_) => found.held.push(held.clone()),
        },
        (Some((open, _)), None) if open.is_reservation() => {
            reserved(fs, store, owned, open, &mut found)
        }
        (Some(_), None) => {
            found
                .pending
                .push(owned.pending(PendingCause::Unobserved, None));
        }
        (None, None) => {}
    }
    found
}

/// Settle the open record `open` of a reservation, a move that reserved its
/// private names and witnessed nothing at them, so that its entry was never
/// taken from its source and no entry at a private name is proved its own.
///
/// The workspace root is read once and checked first ([`root_proves`]): a
/// root that is another one than the record names, and one that could not
/// be read, keep the move pending, and every look and the source are
/// judged with the number of the root so read. Then every private name is
/// looked at, and the source observed, before anything is judged: a name
/// in another folder than the record seals, or one not observed, and a
/// source not observed, keep the move pending with nothing written. Then
/// what was found is made durable: each folder that holds a private name
/// is synced and each name looked at again, and must hold what it held, or
/// nothing again; and a source that is the move's entry has its folder and
/// every directory above it synced and is observed again holding that
/// entry. Only then is the move settled. Its source intact, every private name
/// that holds an entry is owed in a held envelope that holds no path, and
/// the open record is removed: the move is restored. Its source gone,
/// replaced or of another kind, the envelope holds every path the move
/// carries as well, and the open record is removed.
fn reserved(
    fs: &RootedFs,
    store: &MoveStore,
    owned: &Owned,
    open: &MoveIntent,
    found: &mut ReplayPass,
) {
    let intent = open.intent_id();
    let mut pending = |cause: PendingCause, private_name: Option<&str>| {
        found.pending.push(owned.pending(cause, private_name));
    };
    let root_number = match root_proves(fs, open) {
        Ok(Some(number)) => number,
        Ok(None) => return pending(PendingCause::OtherParent, None),
        Err(error) => {
            tracing::warn!(intent, %error, "a reserved move's root was not read");
            return pending(PendingCause::Unobserved, None);
        }
    };

    let findings = private_findings(fs, open);
    let source = match move_point!(fs.root(), open.src(), ReplaySourceLook) {
        Ok(()) => fs.observe_entry(open.src(), false),
        Err(error) => {
            let context = format!("observing {}", open.src());
            EntryObservation::Unobserved(ChanError::io_with_context(error, context))
        }
    };
    for finding in &findings {
        if let PrivateLook::Unobserved(error) = &finding.look {
            tracing::warn!(intent, %error, "a reserved move's private name was not observed");
            return pending(PendingCause::Unobserved, Some(&finding.path));
        }
        if !sealed_parent(open, finding, &root_number) {
            return pending(PendingCause::OtherParent, Some(&finding.path));
        }
    }
    let intact = match &source {
        EntryObservation::Found(number) => {
            let witness = open.source_witness();
            let proves = witness.is_some_and(|witness| witness.replays(&root_number, number));
            proves.then_some(*number)
        }
        EntryObservation::Unproved(_) => None,
        EntryObservation::Unobserved(error) => {
            tracing::warn!(intent, %error, "a reserved move's source was not observed");
            return pending(PendingCause::Unobserved, None);
        }
    };

    // What was found is made durable before any record is written or
    // removed.
    let durable = closing_barrier(fs, &findings).and_then(|()| match intact {
        Some(number) => visible_durable(fs, open.src(), false, number),
        None => Ok(()),
    });
    if let Err(error) = durable {
        tracing::warn!(intent, %error, "what a reserved move's names hold was not made durable");
        return pending(PendingCause::Unobserved, None);
    }

    // Owed once every name was looked at: each that holds an entry.
    let debts: Vec<PrivateDebt> = findings
        .iter()
        .filter(|finding| matches!(finding.look, PrivateLook::Occupied { .. }))
        .map(|finding| PrivateDebt::unproved(finding.path.clone(), finding.role))
        .collect();
    let held = if intact.is_some() && debts.is_empty() {
        None
    } else {
        let paths = match intact {
            Some(_) => Vec::new(),
            None => open.pending_paths(),
        };
        match store.hold(open, &paths, &debts) {
            Outcome::Done(held) => Some(held),
            Outcome::NotDone(error) | Outcome::Unknown(error) => {
                tracing::warn!(intent, %error, "a reserved move's held envelope was not written");
                return pending(PendingCause::HoldUncommitted, None);
            }
        }
    };
    let removed = store.remove_open(open);
    match removed {
        Outcome::Done(()) => {
            if intact.is_some() {
                found.restored.push(RestoredMove::of(open));
            }
        }
        Outcome::NotDone(error) | Outcome::Unknown(error) => {
            tracing::warn!(intent, %error, "a reserved move's open record was not removed");
            found
                .pending
                .push(owned.pending(PendingCause::OpenKept, None));
        }
    }
    found.held.extend(held);
}

/// The barrier of what the private names of `findings` were found to hold:
/// each folder that holds one of the names is synced once (on Unix; off
/// Unix a folder's sync is no call), whatever the names hold, and then each
/// name is looked at again and must hold what its first look found, an
/// entry or nothing, in the same folder. A name found to hold nothing may
/// have been emptied by an unlink whose sync never ran; this sync is what
/// makes its absence durable. A folder that is no longer the one the names
/// were found in, a sync or a look that fails, and a name that holds
/// anything else, are the error.
fn closing_barrier(fs: &RootedFs, findings: &[PrivateFinding]) -> Result<()> {
    let mut folders: Vec<(&str, FileNumber)> = Vec::new();
    for finding in findings {
        let (PrivateLook::Absent { parent } | PrivateLook::Occupied { parent }) = finding.look
        else {
            return Err(ChanError::Io(format!(
                "the private name {} was not found in a folder",
                finding.path
            )));
        };
        let folder = folder_of(&finding.path);
        if !folders.iter().any(|(synced, _)| *synced == folder) {
            folders.push((folder, parent));
        }
    }
    for (folder, number) in folders {
        let context =
            || format!("syncing the folder {folder:?} that holds private names of a move");
        let opened = fs.open_folder_exact(folder);
        let opened = opened.map_err(|error| ChanError::io_with_context(error, context()))?;
        let Some((dir, _)) = opened.filter(|(_, opened)| *opened == number) else {
            return Err(ChanError::Io(format!(
                "{}: it is no longer the folder its private names were found in",
                context()
            )));
        };
        move_point!(fs.root(), folder, PrivateRemoveSync)
            .map_err(|error| ChanError::io_with_context(error, context()))?;
        fs_ops::sync_dir_observed(&dir)?;
    }
    for finding in findings {
        let again = fs.look_private(&finding.path);
        let same = match (&finding.look, &again) {
            (PrivateLook::Absent { parent }, PrivateLook::Absent { parent: now })
            | (PrivateLook::Occupied { parent }, PrivateLook::Occupied { parent: now }) => {
                parent == now
            }
            _ => false,
        };
        if !same {
            return Err(ChanError::Io(format!(
                "the private name {} no longer holds what it held: {again:?}",
                finding.path
            )));
        }
    }
    Ok(())
}

/// The barrier of an entry found at its visible name `rel`, a folder where
/// `folder` is given, its whole number `number`: the folder that holds the
/// name and every directory above it up to the workspace root are synced,
/// nearest first (on Unix; off Unix a directory's sync is no call), and the
/// name is then observed again holding that very entry. A climb that no
/// longer meets the directories it synced, a sync that fails, and an
/// observation that finds anything else, are the error.
fn visible_durable(fs: &RootedFs, rel: &str, folder: bool, number: FileNumber) -> Result<()> {
    let dirs = folder_of(rel);
    let failed = |error: std::io::Error| {
        ChanError::io_with_context(error, format!("syncing the folders on the way to {rel}"))
    };
    #[cfg(unix)]
    {
        let Some((parent, _)) = fs.open_folder_exact(dirs).map_err(failed)? else {
            return Err(ChanError::Io(format!(
                "syncing the folders on the way to {rel}: its folder is no longer there"
            )));
        };
        let top = fs.climb_top();
        let climb = fs_ops::climb(&parent, Some(top));
        match climb.end {
            fs_ops::ClimbEnd::Met => {}
            fs_ops::ClimbEnd::TreeTop => {
                return Err(ChanError::Io(format!(
                    "the folder of {rel} is no longer under the workspace root"
                )))
            }
            fs_ops::ClimbEnd::Failed(error) => return Err(failed(error)),
        }
        // The folder itself, then each directory above it: the path of
        // each is the folder of the path before it.
        let mut synced = dirs;
        for dir in std::iter::once(&parent).chain(&climb.dirs) {
            move_point!(fs.root(), synced, VisibleSync).map_err(failed)?;
            fs_ops::sync_dir_observed(dir)?;
            synced = folder_of(synced);
        }
        fs_ops::climb_still_meets(&parent, top, &climb.dirs, std::path::Path::new(rel))?;
    }
    #[cfg(not(unix))]
    {
        let mut synced = dirs;
        loop {
            move_point!(fs.root(), synced, VisibleSync).map_err(failed)?;
            if synced.is_empty() {
                break;
            }
            synced = folder_of(synced);
        }
    }
    match fs.observe_entry(rel, folder) {
        EntryObservation::Found(again) if again == number => Ok(()),
        EntryObservation::Found(_) | EntryObservation::Unproved(_) => Err(ChanError::Io(format!(
            "{rel} no longer holds the entry it was found holding"
        ))),
        EntryObservation::Unobserved(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "move_replay_tests.rs"]
mod tests;
