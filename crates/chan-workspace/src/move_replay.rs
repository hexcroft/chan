//! Replay of a workspace's moves: what is done, after a restart, with the
//! records the move store holds ([`Workspace::replay_moves`]).
//!
//! A pass reads every record of the store, takes for itself every move no
//! value of this process owns, reads that move's records again under the
//! ownership, and proves every record it read again durable at its name
//! before anything is decided from it. Only then is each move settled, in
//! the sequence the store gave the moves: a done record is reported, a held
//! envelope is kept and the open record beside it removed, and an open
//! record alone is settled from what the move's private names and its two
//! visible names hold. A move whose entry is at its destination is handed
//! on to be finished. One whose entry is at its source is ended where it
//! only reserved its private names, and otherwise once its original
//! records, aliases and history root are back and proved durable. One
//! whose names show neither is held. Every other move is reported pending,
//! with what it waits for, and nothing more of it is changed.
//!
//! In the user's tree a pass removes witnessed placeholders and redundant
//! links. A private entry with no visible name goes back to the source or
//! to a recorded name beside it, without replacing anything there.
//!
//! [`Workspace::replay_moves`]: crate::Workspace::replay_moves

use std::collections::HashSet;
use std::time::SystemTime;

use crate::error::{ChanError, Result};
use crate::file_identity::{EntryKind3, FileNumber};
use crate::fs_ops;
use crate::move_intent::{
    DoneMapping, HeldMove, HeldPath, LiveOwner, MoveIntent, MoveStore, PrivateDebt, PrivateRole,
    Scan,
};
use crate::move_private::{folder_of, look_named, names_gone, remove_own, restore_private, NameAt};
use crate::move_volume::{root_matches, stamp_proves};
use crate::rooted_fs::{
    beside_leaf_within, EntryObservation, PrivateLook, RootedFs, Unproved, NAME_MAX_BYTES,
};
use crate::sidecar_store::Outcome;

/// A move a replay found with its entry at its source and nothing of it in
/// the editor store to take back, and ended: its open record is gone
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
    inventory: MoveIntent,
    intent_id: String,
    src: String,
    dst: String,
    cause: PendingCause,
    private_name: Option<String>,
}

impl PendingMove {
    /// The first read supplies coverage and charges, never a decision.
    pub fn inventory(&self) -> &MoveIntent {
        &self.inventory
    }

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
    /// Nothing was decided from what the move is settled from: a private
    /// name, the source, the destination or the workspace root could not be
    /// observed; a placeholder could not be removed and proved gone; what
    /// was found could not be made durable (the syncs, and the looks and
    /// the observations made again after them); a private entry could
    /// not be restored or proved durable at its visible name; the
    /// store could not reverse a relocation; or a move whose replay failed at the
    /// test hook that ends it, reported so in the place of what was found
    /// and done for it, which stands. The private name is given where one
    /// is the cause.
    Unobserved,
    /// A private name of the move is not in the folder its record seals, or
    /// no folder was found on the way to it, or the workspace root is not
    /// the one its record was written under.
    OtherParent,
    /// A private name holds an unknown entry, a directory also appears at
    /// a visible name, or no candidate beside the source was free. The
    /// private entry stays in place and the report names it.
    PrivateUnresolved,
    /// A source record could not be restored and proved against its original hash.
    DamagedPart,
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
    /// The moves whose entries were found at their destinations and made
    /// durable there: each one's open record as the pass read it while it
    /// owned the move, with the pass's hold on the move, which goes on with
    /// the record to the value the move is finished through.
    pub(crate) landed: Vec<(MoveIntent, LiveOwner)>,
}

impl ReplayPass {
    fn append(&mut self, mut other: Self) {
        self.unreadable.append(&mut other.unreadable);
        self.live.append(&mut other.live);
        self.restored.append(&mut other.restored);
        self.completed.append(&mut other.completed);
        self.held.append(&mut other.held);
        self.pending.append(&mut other.pending);
        self.landed.append(&mut other.landed);
    }
}

/// The private names a move's record may seal, in the sequence they are
/// looked at and judged. The last name is visible and never unlinked.
pub(crate) const PRIVATE_ROLES: [PrivateRole; 4] = [
    PrivateRole::PrivateLeaf,
    PrivateRole::ProbeLeaf,
    PrivateRole::CaseSpare,
    PrivateRole::Beside,
];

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
    PRIVATE_ROLES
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
    let (PrivateLook::Absent { parent } | PrivateLook::Occupied { parent, .. }) = &finding.look
    else {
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
    inventory: MoveIntent,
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
            inventory: self.inventory.clone(),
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
///
/// A private name whose first look found no folder on its way, whether
/// none is there or one was replaced while it was walked, is in another
/// folder than its record seals and keeps its move pending before any
/// rule; a folder that is not the one found when the pass walks to it
/// again, to remove a placeholder or to sync it, is a failure that keeps
/// the move pending. Neither removes a record or an entry, ends a move or
/// unlinks a name.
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
    for inventory in moves_of(&scan) {
        let intent_id = inventory.intent_id().to_owned();
        match store.own(&intent_id) {
            Some(owner) => owned.push(Owned {
                owner,
                intent_id,
                src: inventory.src().to_owned(),
                dst: inventory.dst().to_owned(),
                inventory: inventory.clone(),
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
            finish(fs, owned, found, None, &mut pass);
            continue;
        }
        let Scan {
            opens, dones, held, ..
        } = read;
        let record = opens.into_iter().chain(dones).next();
        let held = held.into_iter().next();
        if record.is_none() && held.is_none() {
            finish(fs, owned, found, None, &mut pass);
            continue;
        }
        reads.push(Read {
            owned,
            record,
            held,
        });
    }

    settle(fs, store, reads, &mut pass, false);
    Ok(pass)
}

/// An owner can retry exactly one move. Other records can have a
/// different fence owner even when no storage cursor currently owns them.
pub(crate) fn retry(fs: &RootedFs, store: &MoveStore, id: &str) -> Result<ReplayPass> {
    if !crate::move_intent::is_id(id) {
        return Err(ChanError::Io("invalid move id".into()));
    }
    let mut pass = ReplayPass::default();
    let Some(owner) = store.own(id) else {
        pass.live.push(id.to_owned());
        return Ok(pass);
    };
    let scan = store.scan_owned(&owner);
    if !scan.unreadable.is_empty() {
        pass.unreadable = scan.unreadable;
        return Ok(pass);
    }
    let Some(inventory) = moves_of(&scan).next().cloned() else {
        return Ok(pass);
    };
    let owned = Owned {
        owner,
        intent_id: id.to_owned(),
        src: inventory.src().to_owned(),
        dst: inventory.dst().to_owned(),
        inventory,
    };
    let read = Read {
        owned,
        record: scan.opens.into_iter().chain(scan.dones).next(),
        held: scan.held.into_iter().next(),
    };
    settle(fs, store, vec![read], &mut pass, true);
    Ok(pass)
}

fn settle(fs: &RootedFs, store: &MoveStore, reads: Vec<Read>, pass: &mut ReplayPass, retry: bool) {
    let mut groups = proved(store, reads);
    groups.sort_by(|one, other| {
        let ids = (&one.owned.intent_id, &other.owned.intent_id);
        one.order()
            .cmp(&other.order())
            .then_with(|| ids.0.cmp(ids.1))
    });
    let now = SystemTime::now();
    for mut group in groups {
        let (found, landed) = decide(fs, store, &mut group, now, retry);
        let landed = group.record.filter(|_| landed).map(|(open, _)| open);
        finish(fs, group.owned, found, landed, pass);
    }
}

/// Each move in the scan once, in scan order.
fn moves_of(scan: &Scan) -> impl Iterator<Item = &MoveIntent> {
    let held = scan.held.iter().map(HeldMove::open);
    let records = scan.opens.iter().chain(&scan.dones).chain(held);
    let mut seen = HashSet::new();
    records.filter(move |record| seen.insert(record.intent_id()))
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
/// into `pass`. The move is then let go or, where it `landed` with that
/// open record, handed on with the pass's hold on it
/// ([`ReplayPass::landed`]). Where the point fails, the move is reported
/// pending, unobserved, in place of what was found, and let go.
fn finish(
    fs: &RootedFs,
    owned: Owned,
    found: ReplayPass,
    landed: Option<MoveIntent>,
    pass: &mut ReplayPass,
) {
    match move_point!(fs.root(), &owned.src, IntentReplayed) {
        Ok(()) => {
            pass.append(found);
            if let Some(open) = landed {
                pass.landed.push((open, owned.owner));
                return;
            }
        }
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
/// their barriers alone, and answer what is reported of it, and whether its
/// entry landed at its destination, so that it goes on to be finished with
/// the open record the group holds.
fn decide(
    fs: &RootedFs,
    store: &MoveStore,
    group: &mut Group,
    now: SystemTime,
    retry: bool,
) -> (ReplayPass, bool) {
    let mut found = ReplayPass::default();
    let owned = &group.owned;
    let (record, held) = (&group.record, &group.held);

    // Records that contradict each other decide nothing but the cause.
    if let (Some((record, _)), Some((held, _))) = (record, held) {
        if record.is_done() || held.open() != record {
            found
                .pending
                .push(owned.pending(PendingCause::Inconsistent, None));
            return (found, false);
        }
    }
    // A record whose barrier did not answer decides nothing; a held
    // envelope's answers for its move.
    let unproved = match (record, held) {
        (_, Some((_, false))) => Some(PendingCause::HoldUncommitted),
        (Some((record, false)), _) if record.is_done() => Some(PendingCause::DoneUncertain),
        (Some((_, false)), None) => Some(PendingCause::Unproved),
        _ => None,
    };
    if let Some(cause) = unproved {
        found.pending.push(owned.pending(cause, None));
        return (found, false);
    }

    let mut landed = false;
    match (&mut group.record, held) {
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
        // A release whose barrier failed may already be visible. The
        // live owner needs the reproved bytes before it can drop coverage.
        (None, Some((held, _))) if retry => found.held.push(held.clone()),
        (None, Some((held, _))) => match store.remove_held(held) {
            Outcome::Done(()) => {}
            Outcome::NotDone(_) | Outcome::Unknown(_) => found.held.push(held.clone()),
        },
        (Some((open, _)), None) => {
            // The root is read once for the move, before anything under it
            // is looked at.
            let root = root_proves(fs, open);
            if open.is_reservation() {
                reserved(fs, store, owned, open, root, &mut found);
            } else {
                landed = replayed(fs, store, owned, open, root, &mut found);
            }
        }
        (None, None) => {}
    }
    (found, landed)
}

/// Settle the open record `open` of a reservation, a move that reserved its
/// private names and witnessed nothing at them, so that its entry was never
/// taken from its source and no entry at a private name is proved its own.
///
/// `root`, the workspace root read once and checked first ([`root_proves`]): a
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
    root: Result<Option<FileNumber>>,
    found: &mut ReplayPass,
) {
    let intent = open.intent_id();
    let mut pending = |cause: PendingCause, private_name: Option<&str>| {
        found.pending.push(owned.pending(cause, private_name));
    };
    let root_number = match root {
        Ok(Some(number)) => number,
        Ok(None) => return pending(PendingCause::OtherParent, None),
        Err(error) => {
            tracing::warn!(intent, %error, "a reserved move's root was not read");
            return pending(PendingCause::Unobserved, None);
        }
    };

    let findings = private_findings(fs, open);
    let source = source_observed(fs, open, false);
    if let Some((cause, private_name)) = unsealed(open, &findings, &root_number) {
        return pending(cause, Some(private_name));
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
    let paths = match intact {
        Some(_) => Vec::new(),
        None => open.pending_paths(),
    };
    let hold = (intact.is_none() || !debts.is_empty()).then_some((&paths[..], &debts[..]));
    ended(store, owned, open, hold, intact.is_some(), found);
}

/// Observe the source of the move `open`, as a folder where `folder` says
/// so and as a regular file otherwise ([`RootedFs::observe_entry`]), after
/// the test hook named for that look.
fn source_observed(fs: &RootedFs, open: &MoveIntent, folder: bool) -> EntryObservation {
    match move_point!(fs.root(), open.src(), ReplaySourceLook) {
        Ok(()) => fs.observe_entry(open.src(), folder),
        Err(error) => {
            let context = format!("observing {}", open.src());
            EntryObservation::Unobserved(ChanError::io_with_context(error, context))
        }
    }
}

/// The first private name of `findings` that the open record `open` does
/// not have in the folder it seals for it, under a live root numbered
/// `root_number` ([`sealed_parent`]), with why: one not observed, and one
/// found in another folder or in none. `None` where every name was looked
/// at in its sealed folder.
fn unsealed<'a>(
    open: &MoveIntent,
    findings: &'a [PrivateFinding],
    root_number: &FileNumber,
) -> Option<(PendingCause, &'a str)> {
    for finding in findings {
        if let PrivateLook::Unobserved(error) = &finding.look {
            let intent = open.intent_id();
            tracing::warn!(intent, %error, "a move's private name was not observed");
            return Some((PendingCause::Unobserved, &finding.path));
        }
        if !sealed_parent(open, finding, root_number) {
            return Some((PendingCause::OtherParent, &finding.path));
        }
    }
    None
}

/// End the move `open` by its records. Where `hold` gives them, the move's
/// held envelope is written first, holding those paths and owing those
/// private names, and must answer that it is durable before anything else
/// is done; then the open record is removed. The move is reported restored
/// where `restored` says it is to be, once that removal answered that the
/// record is durably gone, and the envelope written is reported held. An
/// envelope not written keeps the move pending with its open record; an
/// open record not removed keeps it pending beside its envelope.
fn ended(
    store: &MoveStore,
    owned: &Owned,
    open: &MoveIntent,
    hold: Option<(&[HeldPath], &[PrivateDebt])>,
    restored: bool,
    found: &mut ReplayPass,
) {
    let intent = open.intent_id();
    let held = match hold {
        None => None,
        Some((paths, debts)) => match store.hold(open, paths, debts) {
            Outcome::Done(held) => Some(held),
            Outcome::NotDone(error) | Outcome::Unknown(error) => {
                tracing::warn!(intent, %error, "a move's held envelope was not written");
                found
                    .pending
                    .push(owned.pending(PendingCause::HoldUncommitted, None));
                return;
            }
        },
    };
    let removed = store.remove_open(open);
    match removed {
        Outcome::Done(()) => {
            if restored {
                found.restored.push(RestoredMove::of(open));
            }
        }
        Outcome::NotDone(error) | Outcome::Unknown(error) => {
            tracing::warn!(intent, %error, "a move's open record was not removed");
            found
                .pending
                .push(owned.pending(PendingCause::OpenKept, None));
        }
    }
    found.held.extend(held);
}

/// What one name of a move holds, as a replay reads it for that move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holds {
    /// Nothing.
    Nothing,
    /// The entry the move's record witnesses, of the kind the move moves:
    /// its whole number.
    Entry(FileNumber),
    /// At a private name, the placeholder the record witnesses there: the
    /// whole number of the folder it was found in, and its own.
    Placeholder {
        parent: FileNumber,
        number: FileNumber,
    },
    /// Any other entry.
    Other,
}

/// Where a move's entry is, from what its two visible names hold
/// ([`landing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Landing {
    /// The destination holds the entry, numbered so, and the source holds
    /// nothing.
    AtDestination(FileNumber),
    /// The source holds the entry, numbered so, and the destination does
    /// not.
    AtSource(FileNumber),
    /// Anything else.
    Ambiguous,
}

/// Settle the open record `open` of a move that is no reservation, from
/// what its private names and its two visible names hold, the workspace
/// root read once for it as `root` ([`root_proves`]). Answers whether the
/// move's entry landed at its destination and was made durable there, so
/// that the move goes on to be finished ([`ReplayPass::landed`]).
///
/// A root that is another one than the record names keeps the move pending
/// where the record seals a private name, which may hold the entry, with
/// nothing looked at; where it seals none, the move is held
/// ([`ambiguous`]). A root that could not be read keeps it pending. Then
/// every private name is looked at, and the source and the destination
/// observed, before anything is judged: a name in another folder than the
/// record seals, or one not observed, and a visible name not observed,
/// keep the move pending with nothing done.
///
/// Then what the private names hold decides, in this order. A name that
/// holds an entry that is neither the move's entry nor the placeholder the
/// record witnesses there keeps the move pending, the entry kept, in this
/// replay and every later one; the move's entry at the spare is such an
/// entry, since no leg puts it there. Each placeholder the record
/// witnesses is removed ([`placeholder_removed`]) and then counts as
/// nothing. The move's entry at a private name must have a durable visible
/// name before its last private link goes. Then each folder that holds a private
/// name is synced and each name looked at again, and must hold nothing in
/// the folder its first look found ([`closing_barrier`]).
///
/// Only then does where the entry is decide ([`Landing`]): at its
/// destination ([`at_destination`]), at its source ([`at_source`]), or
/// neither ([`ambiguous`]). A failure of any step keeps the move pending,
/// and is never taken for a decision.
fn replayed(
    fs: &RootedFs,
    store: &MoveStore,
    owned: &Owned,
    open: &mut MoveIntent,
    root: Result<Option<FileNumber>>,
    found: &mut ReplayPass,
) -> bool {
    let intent = owned.intent_id.as_str();
    let root_number = match root {
        Ok(Some(number)) => number,
        // Under another root nothing the record seals is judged: a private
        // name it seals may hold the entry.
        Ok(None) => {
            if PRIVATE_ROLES
                .into_iter()
                .any(|role| open.sealed(role).is_some())
            {
                let pending = owned.pending(PendingCause::OtherParent, None);
                found.pending.push(pending);
            } else {
                ambiguous(store, owned, open, found);
            }
            return false;
        }
        Err(error) => {
            tracing::warn!(intent, %error, "a move's root was not read");
            let pending = owned.pending(PendingCause::Unobserved, None);
            found.pending.push(pending);
            return false;
        }
    };

    // An unreadable intermediate is never evidence for a held decision.
    for path in open
        .lineage_tmp()
        .into_iter()
        .chain(open.aliases().map(|(_, _, tmp)| tmp))
    {
        if let Err(error) = store.records().spelled(path) {
            tracing::warn!(intent, path, %error, "cannot inspect the move's intermediate name");
            found
                .pending
                .push(owned.pending(PendingCause::Unobserved, None));
            return false;
        }
    }
    let findings = private_findings(fs, open);
    let source = source_observed(fs, open, open.is_folder());
    let destination = fs.observe_entry(open.dst(), open.is_folder());
    if let Some((cause, private_name)) = unsealed(open, &findings, &root_number) {
        found.pending.push(owned.pending(cause, Some(private_name)));
        return false;
    }
    for observed in [&source, &destination] {
        if let EntryObservation::Unobserved(error) = observed {
            tracing::warn!(intent, %error, "a move's visible name was not observed");
            let pending = owned.pending(PendingCause::Unobserved, None);
            found.pending.push(pending);
            return false;
        }
    }

    let holds: Vec<(&PrivateFinding, Holds)> = findings
        .iter()
        .filter(|finding| finding.role != PrivateRole::Beside)
        .map(|finding| (finding, private_holds(open, finding, &root_number)))
        .collect();
    if let Some((finding, _)) = holds.iter().find(|(_, held)| *held == Holds::Other) {
        let pending = owned.pending(PendingCause::PrivateUnresolved, Some(&finding.path));
        found.pending.push(pending);
        return false;
    }
    for (finding, held) in &holds {
        let Holds::Placeholder { parent, number } = *held else {
            continue;
        };
        if let Err(error) = placeholder_removed(fs, &finding.path, parent, number) {
            tracing::warn!(intent, %error, "a move's placeholder was not removed");
            let pending = owned.pending(PendingCause::Unobserved, Some(&finding.path));
            found.pending.push(pending);
            return false;
        }
    }
    let mut source = visible_holds(open, &source, &root_number);
    let mut destination = visible_holds(open, &destination, &root_number);
    let beside = findings
        .iter()
        .find(|name| name.role == PrivateRole::Beside);
    let mut beside = beside.map(|name| private_holds(open, name, &root_number));
    let links: Vec<_> = holds
        .iter()
        .filter_map(|(finding, held)| match held {
            Holds::Entry(number) => Some((*finding, *number)),
            _ => None,
        })
        .collect();
    if let Some((first, number)) = links.first().copied() {
        let Some(parent) = findings.iter().find(|f| f.role == PrivateRole::PrivateLeaf) else {
            found
                .pending
                .push(owned.pending(PendingCause::Unproved, None));
            return false;
        };
        let mut recovery = Recovery {
            fs,
            store,
            open,
            number,
            parent,
        };
        match recovery.restore(&links, source, destination, beside) {
            Ok(()) => {}
            Err(cause) => {
                let name = (cause != PendingCause::Unproved).then_some(first.path.as_str());
                found.pending.push(owned.pending(cause, name));
                return false;
            }
        }
        // Publication may have changed either spelling, including on a
        // volume that folds the two names together.
        let observe = |path: &str| {
            let observation = fs.observe_entry(path, open.is_folder());
            (!matches!(observation, EntryObservation::Unobserved(_)))
                .then(|| visible_holds(open, &observation, &root_number))
        };
        let (Some(src), Some(dst)) = (observe(open.src()), observe(open.dst())) else {
            found
                .pending
                .push(owned.pending(PendingCause::Unobserved, None));
            return false;
        };
        (source, destination) = (src, dst);
        if let Some(path) = open.sealed(PrivateRole::Beside) {
            beside = observe(&path);
            if beside.is_none() {
                found
                    .pending
                    .push(owned.pending(PendingCause::Unobserved, Some(&path)));
                return false;
            }
        }
    }

    // What the private names hold now is made durable before anything is
    // decided from the visible names.
    if let Err(error) = closing_barrier(fs, &emptied(findings)) {
        tracing::warn!(intent, %error, "what a move's private names hold was not made durable");
        let pending = owned.pending(PendingCause::Unobserved, None);
        found.pending.push(pending);
        return false;
    }
    if let Some(Holds::Entry(number)) = beside {
        let path = open.sealed(PrivateRole::Beside);
        if path
            .as_deref()
            .is_none_or(|path| visible_durable(fs, path, open.is_folder(), number).is_err())
        {
            found
                .pending
                .push(owned.pending(PendingCause::Unobserved, path.as_deref()));
            return false;
        }
        ambiguous(store, owned, open, found);
        return false;
    }
    match landing(source, destination) {
        Landing::AtDestination(number) => at_destination(fs, owned, open, number, found),
        Landing::AtSource(number) => {
            at_source(fs, store, owned, open, number, found);
            false
        }
        Landing::Ambiguous => {
            ambiguous(store, owned, open, found);
            false
        }
    }
}

/// One proved entry still named privately. A visible copy must survive a
/// restart before any redundant link can go.
struct Recovery<'a> {
    fs: &'a RootedFs,
    store: &'a MoveStore,
    open: &'a mut MoveIntent,
    number: FileNumber,
    parent: &'a PrivateFinding,
}

impl Recovery<'_> {
    fn restore(
        &mut self,
        links: &[(&PrivateFinding, FileNumber)],
        source: Holds,
        destination: Holds,
        beside: Option<Holds>,
    ) -> std::result::Result<(), PendingCause> {
        let failed = |error: ChanError| {
            tracing::warn!(%error, "could not restore a move's private entry");
            PendingCause::Unobserved
        };
        let rename = self.open.is_folder() || cfg!(not(unix));
        let recorded = self.open.sealed(PrivateRole::Beside);
        let visible = if source == Holds::Entry(self.number) {
            Some(self.open.src())
        } else if destination == Holds::Entry(self.number) && (rename || source == Holds::Nothing) {
            Some(self.open.dst())
        } else if beside == Some(Holds::Entry(self.number)) {
            recorded.as_deref()
        } else {
            None
        };
        if let Some(path) = visible {
            if self.open.is_folder() {
                return Err(PendingCause::PrivateUnresolved);
            }
            visible_durable(self.fs, path, false, self.number).map_err(failed)?;
        } else {
            let first = links[0].0;
            let from = private_parent(self.fs, first).map_err(failed)?;
            let private = NameAt {
                fs: self.fs,
                parent: &from,
                rel: &first.path,
            };
            // The source parent is sealed by P even when Q is the only
            // name still holding the file.
            let dir = private_parent(self.fs, self.parent).map_err(failed)?;
            let to = NameAt {
                fs: self.fs,
                parent: &dir,
                rel: self.open.src(),
            };
            let restored = source == Holds::Nothing
                && restore_private(&private, &to, self.open.is_folder(), false, self.number)
                    .map_err(failed)?;
            if !restored {
                let path = if beside == Some(Holds::Nothing) {
                    recorded.ok_or(PendingCause::Unproved)?
                } else {
                    self.choose_beside(&dir)?
                };
                let to = NameAt {
                    fs: self.fs,
                    parent: &dir,
                    rel: &path,
                };
                if !restore_private(&private, &to, self.open.is_folder(), true, self.number)
                    .map_err(failed)?
                {
                    return Err(PendingCause::Unobserved);
                }
            }
            if rename {
                return Ok(());
            }
        }
        for &(finding, number) in links {
            let dir = private_parent(self.fs, finding).map_err(failed)?;
            let path = &finding.path;
            let at = NameAt {
                fs: self.fs,
                parent: &dir,
                rel: path,
            };
            move_point!(self.fs.root(), path, PrivateRemove)
                .and_then(|()| remove_own(&at, number))
                .map_err(|error| {
                    failed(ChanError::io_with_context(
                        error,
                        format!("removing {path}"),
                    ))
                })?;
            names_gone(self.fs, folder_of(path), &dir, &[path]).map_err(failed)?;
        }
        Ok(())
    }

    fn choose_beside(
        &mut self,
        dir: &cap_std::fs::Dir,
    ) -> std::result::Result<String, PendingCause> {
        let src = self.open.src();
        let (prefix, leaf) = src.split_at(src.rfind('/').map_or(0, |i| i + 1));
        for n in 1..=16 {
            let name = beside_leaf_within(leaf.as_ref(), n, NAME_MAX_BYTES);
            let name = name.into_string().map_err(|_| PendingCause::Unproved)?;
            let path = format!("{prefix}{name}");
            let at = NameAt {
                fs: self.fs,
                parent: dir,
                rel: &path,
            };
            if look_named(&at)
                .map_err(|_| PendingCause::Unobserved)?
                .is_some()
            {
                continue;
            }
            let amended = self
                .open
                .with_beside(name)
                .map_err(|_| PendingCause::Unproved)?;
            if !matches!(
                self.store.record_beside(self.open, &amended),
                Outcome::Done(())
            ) {
                return Err(PendingCause::Unproved);
            }
            *self.open = amended;
            return Ok(path);
        }
        Err(PendingCause::PrivateUnresolved)
    }
}

fn private_parent(fs: &RootedFs, finding: &PrivateFinding) -> Result<cap_std::fs::Dir> {
    let folder = folder_of(&finding.path);
    let opened = fs
        .open_folder_exact(folder)
        .map_err(|error| ChanError::io_with_context(error, format!("opening {folder}")))?;
    if let (
        Some((dir, number)),
        PrivateLook::Occupied { parent, .. } | PrivateLook::Absent { parent },
    ) = (opened, &finding.look)
    {
        if number == *parent {
            return Ok(dir);
        }
    }
    Err(ChanError::Io(format!(
        "the parent of {} changed",
        finding.path
    )))
}

/// Whether the live entry numbered `number` is the one the open record
/// `open` moves, under a live root numbered `root_number`
/// ([`crate::move_volume::MoveWitness::replays`]).
fn proves_entry(open: &MoveIntent, number: &FileNumber, root_number: &FileNumber) -> bool {
    let witness = open.source_witness();
    witness.is_some_and(|witness| witness.replays(root_number, number))
}

/// Whether the private name of `finding` holds the placeholder the open
/// record `open` witnesses there, under a live root numbered
/// `root_number`: a regular file whose live number proves the number the
/// record witnesses for that name by the rule that outlives a restart
/// ([`stamp_proves`]): the record puts the placeholder on its own root's
/// device, the live file is on the live root's, and the inode or the file
/// id is the recorded one. A recorded number is never compared with a live
/// one. Only the private name and the spare are witnessed so.
fn holds_placeholder(
    open: &MoveIntent,
    finding: &PrivateFinding,
    root_number: &FileNumber,
) -> bool {
    let PrivateLook::Occupied {
        number,
        kind: EntryKind3::File,
        ..
    } = &finding.look
    else {
        return false;
    };
    let (Some(recorded), Some(witness)) = (open.witness(finding.role), open.source_witness())
    else {
        return false;
    };
    let rooted = recorded.device() == witness.root_number.device();
    stamp_proves(&recorded.stamp(), rooted, number, root_number)
}

/// What the private name of `finding` was found to hold for the move
/// `open`, under a live root numbered `root_number`: nothing, the
/// placeholder the record witnesses there ([`holds_placeholder`]), the
/// move's entry of the kind it moves, at the private name or the probe
/// name, or anything else.
fn private_holds(open: &MoveIntent, finding: &PrivateFinding, root_number: &FileNumber) -> Holds {
    let (parent, number, kind) = match &finding.look {
        PrivateLook::Occupied {
            parent,
            number,
            kind,
        } => (*parent, *number, *kind),
        PrivateLook::Absent { .. } => return Holds::Nothing,
        // A name not looked at in a folder is not judged here: the caller
        // has `unsealed` send its move pending, in another parent or
        // unobserved, before this is called. Were this reached, the move
        // would stay pending as unresolved with nothing written, where
        // holding nothing would let the closing barrier and the cases read
        // the name as empty.
        PrivateLook::NoParent | PrivateLook::Unobserved(_) => return Holds::Other,
    };
    if holds_placeholder(open, finding, root_number) {
        return Holds::Placeholder { parent, number };
    }
    let moved = if open.is_folder() {
        EntryKind3::Directory
    } else {
        EntryKind3::File
    };
    let entry = finding.role != PrivateRole::CaseSpare
        && kind == moved
        && proves_entry(open, &number, root_number);
    if entry {
        Holds::Entry(number)
    } else {
        Holds::Other
    }
}

/// What the visible name observed as `observation` holds for the move
/// `open`, under a live root numbered `root_number`. A name listed by its
/// folder only in another spelling holds nothing for a move of the case
/// alone, whose source and destination are two spellings of one name: the
/// listing holds the other one.
fn visible_holds(
    open: &MoveIntent,
    observation: &EntryObservation,
    root_number: &FileNumber,
) -> Holds {
    match observation {
        EntryObservation::Found(number) if proves_entry(open, number, root_number) => {
            Holds::Entry(*number)
        }
        EntryObservation::Unproved(Unproved::Absent) => Holds::Nothing,
        EntryObservation::Unproved(Unproved::Spelling) if open.is_case_only() => Holds::Nothing,
        EntryObservation::Found(_)
        | EntryObservation::Unproved(_)
        | EntryObservation::Unobserved(_) => Holds::Other,
    }
}

/// Where a move's entry is, from what its source and its destination hold.
fn landing(source: Holds, destination: Holds) -> Landing {
    match (source, destination) {
        (Holds::Nothing, Holds::Entry(number)) => Landing::AtDestination(number),
        (Holds::Entry(number), destination) if !matches!(destination, Holds::Entry(_)) => {
            Landing::AtSource(number)
        }
        _ => Landing::Ambiguous,
    }
}

/// Remove the placeholder a look found at the private name `rel`, the
/// regular file numbered `number` in the folder numbered `parent`: that
/// folder is walked to again and must carry the number the look read, the
/// name is unlinked only while it still holds that file, a name that holds
/// nothing by then being left ([`remove_own`]), and the folder is synced
/// and the name looked at again ([`names_gone`]). A folder that is not the
/// one found, and anything that fails, is the error, with nothing unlinked
/// or with the unlink made and not proved.
fn placeholder_removed(
    fs: &RootedFs,
    rel: &str,
    parent: FileNumber,
    number: FileNumber,
) -> Result<()> {
    let folder = folder_of(rel);
    let context = || format!("removing the placeholder {rel}");
    let opened = fs.open_folder_exact(folder);
    let opened = opened.map_err(|error| ChanError::io_with_context(error, context()))?;
    let Some((dir, _)) = opened.filter(|(_, opened)| *opened == parent) else {
        return Err(ChanError::Io(format!(
            "{}: its folder is no longer the one it was found in",
            context()
        )));
    };
    let at = NameAt {
        fs,
        parent: &dir,
        rel,
    };
    move_point!(fs.root(), rel, PlaceholderRemove)
        .and_then(|()| remove_own(&at, number))
        .map_err(|error| ChanError::io_with_context(error, context()))?;
    names_gone(fs, folder, &dir, &[rel])
}

/// `findings` as each name is to be found once a replay's rules ran on it:
/// holding nothing, in the folder its first look found it in. A finding
/// made in no folder is as it was found.
fn emptied(findings: Vec<PrivateFinding>) -> Vec<PrivateFinding> {
    let emptied = findings
        .into_iter()
        .filter(|finding| finding.role != PrivateRole::Beside)
        .map(|PrivateFinding { role, path, look }| {
            let look = match look {
                PrivateLook::Absent { parent } | PrivateLook::Occupied { parent, .. } => {
                    PrivateLook::Absent { parent }
                }
                look => look,
            };
            PrivateFinding { role, path, look }
        });
    emptied.collect()
}

/// The move `open`, whose entry was found at its destination, numbered
/// `number`, and nowhere else. The folder of the source, or where it is
/// gone the nearest folder above it, and every directory above it up to
/// the workspace root are synced; then the destination's folder and every
/// directory above it are, and the destination is observed again holding
/// that entry ([`visible_durable`]). A rename that landed is then durable
/// at both of its names, and the move goes on to be finished: `true`. A
/// failure keeps the move pending: `false`.
fn at_destination(
    fs: &RootedFs,
    owned: &Owned,
    open: &MoveIntent,
    number: FileNumber,
    found: &mut ReplayPass,
) -> bool {
    let durable = nearest_folder(fs, folder_of(open.src()))
        .and_then(|source| chain_synced(fs, source, open.src()))
        .and_then(|()| visible_durable(fs, open.dst(), open.is_folder(), number));
    if let Err(error) = durable {
        let intent = open.intent_id();
        tracing::warn!(intent, %error, "a landed move was not made durable");
        let pending = owned.pending(PendingCause::Unobserved, None);
        found.pending.push(pending);
        return false;
    }
    true
}

/// The move `open`, whose entry was found at its source, numbered
/// `number`, and not at its destination. The source's folder and every
/// directory above it are synced and the source is observed again holding
/// that entry ([`visible_durable`]). Reverse any partial installation
/// before removing the open record so a failed step remains retryable.
fn at_source(
    fs: &RootedFs,
    store: &MoveStore,
    owned: &Owned,
    open: &MoveIntent,
    number: FileNumber,
    found: &mut ReplayPass,
) {
    let intent = open.intent_id();
    if let Err(error) = visible_durable(fs, open.src(), open.is_folder(), number) {
        tracing::warn!(intent, %error, "a move's source was not made durable");
        let pending = owned.pending(PendingCause::Unobserved, None);
        found.pending.push(pending);
        return;
    }
    if let Err(cause) = crate::workspace::reverse_store(store.records(), open) {
        found.pending.push(owned.pending(cause, None));
        return;
    }
    ended(store, owned, open, None, true, found);
}

/// The move `open`, whose entry was found neither at its destination alone
/// nor at its source alone, or under a root that is not the one its record
/// names: held. Its held envelope, `moves-held/<intent id>.json`, holds
/// every path the move carries, pending, and is written durable; then its
/// open record, `moves/<intent id>.json`, is removed ([`ended`]). Nothing
/// in the user's tree and nothing else in the store is changed.
fn ambiguous(store: &MoveStore, owned: &Owned, open: &MoveIntent, found: &mut ReplayPass) {
    let paths = open.pending_paths();
    ended(store, owned, open, Some((&paths, &[])), false, found);
}

/// The barrier of what the private names of `findings` are to hold, each
/// finding saying it: each folder that holds one of the names is synced
/// once (on Unix; off Unix a folder's sync is no call), whatever the names
/// hold, and then each name is looked at again and must hold what its
/// finding says, an entry or nothing, in the folder it names. For a
/// reservation the findings are the first looks; for any other move they
/// are what its rules left, each name holding nothing in the folder its
/// first look found ([`emptied`]), whatever that look found there. A name
/// found to hold nothing may have been emptied by an unlink whose sync
/// never ran; this sync is what makes its absence durable. A folder that
/// is no longer the one the names were found in, a sync or a look that
/// fails, and a name that holds anything else, are the error.
fn closing_barrier(fs: &RootedFs, findings: &[PrivateFinding]) -> Result<()> {
    let mut folders: Vec<(&str, FileNumber)> = Vec::new();
    for finding in findings {
        let (PrivateLook::Absent { parent } | PrivateLook::Occupied { parent, .. }) = finding.look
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
            (PrivateLook::Absent { parent }, PrivateLook::Absent { parent: now }) => parent == now,
            (
                PrivateLook::Occupied {
                    parent,
                    number,
                    kind,
                },
                PrivateLook::Occupied {
                    parent: dir,
                    number: entry,
                    kind: ty,
                },
            ) => (parent, number, kind) == (dir, entry, ty),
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
/// name and every directory above it up to the workspace root are synced
/// ([`chain_synced`]), and the name is then observed again holding that
/// very entry. A climb that no longer meets the directories it synced, a
/// sync that fails, and an observation that finds anything else, are the
/// error.
fn visible_durable(fs: &RootedFs, rel: &str, folder: bool, number: FileNumber) -> Result<()> {
    chain_synced(fs, folder_of(rel), rel)?;
    match fs.observe_entry(rel, folder) {
        EntryObservation::Found(again) if again == number => Ok(()),
        EntryObservation::Found(_) | EntryObservation::Unproved(_) => Err(ChanError::Io(format!(
            "{rel} no longer holds the entry it was found holding"
        ))),
        EntryObservation::Unobserved(error) => Err(error),
    }
}

/// The barrier of the names a folder holds or held: the folder at `dirs`,
/// on the way to the visible name `rel`, and every directory above it up
/// to the workspace root are synced, nearest first (on Unix; off Unix a
/// directory's sync is no call). A folder that is not there, a climb that
/// no longer meets the directories it synced, and a sync that fails, are
/// the error.
fn chain_synced(fs: &RootedFs, dirs: &str, rel: &str) -> Result<()> {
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
    Ok(())
}

/// The folder at `dirs`, a root-relative path of directories, or, where no
/// folder is there, the nearest folder above it that is
/// ([`RootedFs::open_folder_exact`]): its path, the workspace root's the
/// last one tried. Nothing is kept open.
fn nearest_folder<'a>(fs: &RootedFs, dirs: &'a str) -> Result<&'a str> {
    let mut dirs = dirs;
    loop {
        let opened = fs.open_folder_exact(dirs).map_err(|error| {
            ChanError::io_with_context(error, format!("opening the folder {dirs:?}"))
        })?;
        match opened {
            Some(_) => return Ok(dirs),
            None if dirs.is_empty() => {
                return Err(ChanError::Io(
                    "the workspace root is not a folder".to_string(),
                ))
            }
            None => dirs = folder_of(dirs),
        }
    }
}

#[cfg(test)]
#[path = "move_replay_tests.rs"]
mod tests;
