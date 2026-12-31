// Library: top-level handle. Owns the registry persisted at
// ~/.chan/config.toml and resolves OS state/cache paths.
//
// In practice apps create one Library at startup and keep it
// alive. Workspaces are opened against it. Cheap to clone (Arc inside).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};

use crate::error::{ChanError, Result};
use crate::file_identity;
use crate::fs_ops::WalkFilter;
use crate::lock::WorkspaceLock;
use crate::paths;
use crate::registry::{
    canonical_form, config_declares_index_excluded_dirs, current_default_index_excluded_dirs,
    index_excluded_dirs_is_stock_default, KnownWorkspace, Registry, RootMatch,
};
use crate::workspace::Workspace;

/// Selects how aggressive `Library::reset_workspace` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResetMode {
    /// Wipe per-workspace chan-managed state (search index, graph DB,
    /// session blobs, app tokens). Keep the registry entry, the
    /// user's notes tree, and the trash.
    State,
    /// `State` plus drop the registry entry. The next `open_workspace`
    /// against this path treats it as a fresh, never-seen workspace.
    Everything,
}

/// What `Library::reset_workspace` removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetReport {
    /// Total file + subdirectory entries removed across the wiped
    /// state directories. Useful as a "removed N items" toast.
    pub removed_entries: usize,
}

/// What [`Library::sweep_orphans`] removed. It counts removals only: a key
/// the sweep kept, skipped or found nothing to remove under adds nothing to
/// either field, so a sweep that removed nothing answers no key and zero.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepReport {
    /// The metadata keys the sweep removed a child directory of, a child
    /// that was empty included. The key's own directory stays, so a key
    /// listed here is still on disk. Sorted, each key once.
    pub removed_metadata_keys: Vec<String>,
    /// The files and subdirectories that were inside the removed child
    /// directories, at every depth, the children themselves not counted. A
    /// key listed for an empty child alone adds zero.
    pub removed_entries: usize,
}

/// Handle to one chan-workspace registry and its co-located sidecar namespace.
#[derive(Clone)]
pub struct Library {
    inner: Arc<LibraryInner>,
}

struct LibraryInner {
    config_path: PathBuf,
    /// Root for per-workspace sidecars. Derived from `config_path` once so an
    /// explicitly located Library never falls back to process-global env.
    chan_home: PathBuf,
    /// Effective transfer cap captured once when this Library opens. Registry
    /// reloads deliberately do not mutate a running process's policy.
    transfer_max_bytes: u64,
    /// In-memory registry. Persisted to `config_path` on every
    /// mutation. The Mutex serializes registry writes so
    /// `register_workspace` calls from concurrent threads don't race.
    /// It is never held across a filesystem call on a workspace root:
    /// every lookup is matched first by `match_root`, and the
    /// holder only re-checks that match against the rows and edits them.
    registry: Mutex<Registry>,
    /// Directory-name blocklist for indexing walks. Loaded from
    /// the registry config so CLI and desktop share the same noise
    /// policy (`node_modules`, `target`, ...). The Mutex lets the
    /// consumer swap the filter at runtime after config changes.
    /// Workspaces capture a snapshot at `open_workspace` time.
    walk_filter: Mutex<Arc<WalkFilter>>,
    /// In-process map of currently-open Workspaces, keyed by canonical
    /// path. Each entry is a `Weak<Workspace>` so the map doesn't
    /// keep workspaces alive past the caller's last `Arc`. The
    /// per-workspace flock already prevents two processes (or two
    /// concurrent opens in this process) from racing on disk; the
    /// map adds two things on top:
    ///
    ///   1. A clearer in-process error: `WorkspaceAlreadyOpen` instead
    ///      of `WorkspaceLocked`. The latter implies cross-process
    ///      contention, which would mislead a developer who is
    ///      really fighting their own forgotten `Arc`.
    ///   2. Defense-in-depth on filesystems where flock is
    ///      unreliable (NFS-mounted metadata roots, certain SMB
    ///      configurations). Even if the kernel-side lock is a
    ///      no-op, the in-process map still serializes within a
    ///      single Library handle.
    ///
    /// Dead entries (Weak that no longer upgrades) are GC'd lazily
    /// on every map access; no background thread.
    live_workspaces: Mutex<HashMap<PathBuf, Weak<Workspace>>>,
    /// The rows and path keys that operations of this process hold: an
    /// exclusive claim, as an unregister holds on its row from the step
    /// that finds it to the end of the registry's update, and a shared use.
    /// Held in memory alone.
    ///
    /// Taken after `registry` when both are needed and never before it. It
    /// is a leaf: nothing is called and no other lock is taken under it, and
    /// a claim's or a use's drop takes it alone.
    operation_claims: Mutex<ClaimLedger>,
}

/// What an operation that must own its registry row is told.
#[derive(Debug)]
#[must_use = "a conflict means nothing was claimed"]
pub enum WorkspaceAdmission<T> {
    /// The operation holds what it asked for.
    Admitted(T),
    /// Another claim or use holds the row or one of the paths. Nothing was
    /// changed, and the caller answers that the workspace is still releasing.
    Conflict,
}

/// How an operation names the registry row it claims
/// ([`Library::claim_row`]). The library applies the three rules in order,
/// under its registry's mutex, to the rows as they are then.
#[derive(Debug, Clone, Copy)]
pub struct RowSelection<'a> {
    /// The path the operation was asked for, as given and lexically
    /// normalized. The row that stores it is the row named.
    pub given: &'a Path,
    /// The root a mounted workspace the caller found was opened at, when it
    /// found one. With no row storing `given`, the row that stores this is
    /// the row named.
    pub opened_at: Option<&'a Path>,
    /// The other paths the operation's work would reach. With neither rule
    /// above naming a row, the first row that goes by one of them, or that
    /// last resolved to `given`, is the row named. The claim asks for each
    /// of them.
    pub keys: &'a [PathBuf],
}

/// One hold in the ledger.
struct LedgerEntry {
    id: u64,
    /// An exclusive claim, which refuses every other hold of its row or its
    /// keys; a shared use refuses only an exclusive claim.
    exclusive: bool,
    /// The metadata key of the row held, which names the state a removal
    /// wipes; `None` for a claim of path keys that no row goes by.
    metadata_key: Option<String>,
    /// The path keys held, compared as given.
    keys: Vec<PathBuf>,
}

#[derive(Default)]
struct ClaimLedger {
    next_id: u64,
    entries: Vec<LedgerEntry>,
}

impl ClaimLedger {
    /// Whether a hold of `metadata_key` and `keys` meets one it cannot stand
    /// beside, the entry `except` aside: two holds conflict when either is
    /// exclusive and they share the metadata key or a path key.
    fn conflicts(
        &self,
        exclusive: bool,
        metadata_key: Option<&str>,
        keys: &[PathBuf],
        except: Option<u64>,
    ) -> bool {
        self.entries.iter().any(|entry| {
            Some(entry.id) != except
                && (exclusive || entry.exclusive)
                && (metadata_key.is_some_and(|key| entry.metadata_key.as_deref() == Some(key))
                    || keys.iter().any(|key| entry.keys.contains(key)))
        })
    }

    fn insert(&mut self, exclusive: bool, metadata_key: Option<String>, keys: Vec<PathBuf>) -> u64 {
        self.next_id += 1;
        self.entries.push(LedgerEntry {
            id: self.next_id,
            exclusive,
            metadata_key,
            keys,
        });
        self.next_id
    }
}

/// One entry of the ledger, which leaves it when this drops.
struct LedgerHold {
    library: Library,
    id: u64,
}

impl Drop for LedgerHold {
    fn drop(&mut self) {
        self.library
            .ledger()
            .entries
            .retain(|entry| entry.id != self.id);
    }
}

/// An exclusive hold on one registry row and on paths, or on paths that no
/// row goes by, from [`Library::claim_row`] or
/// [`Library::claim_unregistered`].
///
/// A claim of a row holds the root the row stores, always, and each further
/// path it asked for that no row storing another root goes by
/// ([`keys`](Self::keys)). A row owns the root it stores, so another row's
/// stale record of having resolved to that root takes nothing from it; and
/// a path another row goes by is that row's, so the claim leaves it out
/// and its holder does not act under it.
///
/// While it stands, a registration, an open, a move, a reset or an unregister
/// of this library that names the row or one of the held paths answers
/// [`ChanError::WorkspaceAlreadyOpen`] and changes nothing, and so does a
/// second claim. A clone shares the hold, which ends when the last clone
/// drops, so work that outlives its caller keeps it by holding a clone.
#[derive(Clone)]
pub struct WorkspaceClaim {
    hold: Arc<LedgerHold>,
    row: Option<Arc<KnownWorkspace>>,
}

impl std::fmt::Debug for WorkspaceClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceClaim")
            .field("row", &self.row.as_ref().map(|row| &row.root_path))
            .finish()
    }
}

impl WorkspaceClaim {
    /// The claimed row as the registry held it when it was claimed. `None`
    /// for a claim of paths that no row goes by.
    pub fn row(&self) -> Option<&KnownWorkspace> {
        self.row.as_deref()
    }

    /// The paths the claim holds, the root its row stores first. A path it
    /// asked for that another row goes by is not among them.
    pub fn keys(&self) -> Vec<PathBuf> {
        self.hold
            .library
            .ledger()
            .entries
            .iter()
            .find(|entry| entry.id == self.hold.id)
            .map(|entry| entry.keys.clone())
            .unwrap_or_default()
    }

    /// Ask for further paths, in one step under the registry's mutex. The
    /// claim takes each one that no row storing another root goes by; a
    /// path another row goes by is left out, which is not a refusal.
    /// `Conflict`, with the claim as it was, when another claim or use
    /// holds one of the paths it would take.
    pub fn extend(&self, keys: &[PathBuf]) -> WorkspaceAdmission<()> {
        let library = &self.hold.library;
        let reg = library.inner.registry.lock().unwrap();
        let own = self.row.as_ref().map(|row| row.root_path.as_path());
        let taken = unowned_paths(&reg.workspaces, own, keys.iter());
        let mut ledger = library.ledger();
        if ledger.conflicts(true, None, &taken, Some(self.hold.id)) {
            return WorkspaceAdmission::Conflict;
        }
        if let Some(entry) = ledger
            .entries
            .iter_mut()
            .find(|entry| entry.id == self.hold.id)
        {
            for key in taken {
                if !entry.keys.contains(&key) {
                    entry.keys.push(key);
                }
            }
        }
        WorkspaceAdmission::Admitted(())
    }

    /// Unregister the claimed row and wipe its chan-managed state, as
    /// [`Library::unregister_workspace`] does, by the root, the metadata key
    /// and the creation time the claim captured: no path is resolved and no
    /// row is looked up again by a name.
    ///
    /// `holder` names the writer lock's holder: the lock records its
    /// canonical form and compares that with its record at a contention, so
    /// it is the canonical root the caller holds the workspace by. It picks
    /// no row.
    ///
    /// Returns `Ok(false)`, having wiped nothing, when no row stores the
    /// claimed root any longer, as after another process removed it, and
    /// for a claim of paths alone. Refuses with
    /// `ChanError::WorkspaceAlreadyOpen`, having wiped nothing, while this
    /// process holds a live `Arc<Workspace>` of the row, and when the rows
    /// that store the root are all of another metadata key or creation
    /// time: another process replaced the registration, and its state is
    /// not this claim's to wipe.
    ///
    /// The row is compared once, before the wipe begins. From there the
    /// claim keeps this library's operations off the row and nothing keeps
    /// another process's: a registration another process puts in the row's
    /// place after the comparison, under the same metadata key, is wiped
    /// and removed with it once this handle has reloaded the registry.
    ///
    /// Before settlement, the wipe checks unfinished moves at the row's
    /// stored root, even when `holder` names another directory. A move
    /// whose private names are in doubt prevents even a discard.
    ///
    /// With [`UnsavedText::Refuse`], the wipe refuses with
    /// [`ChanError::UnsavedRecoveryText`], having wiped nothing and kept the
    /// row, while the row's editor recovery store holds a record or a part
    /// of it cannot be read, or its drafts directory holds a draft or cannot
    /// be read, as seen under the row's writer lock once `settle` has run
    /// there ([`SettleRecords`]).
    pub fn unregister(
        &self,
        holder: &Path,
        unsaved: UnsavedText,
        settle: SettleRecords<'_>,
    ) -> Result<bool> {
        let Some(row) = self.row.as_deref() else {
            return Ok(false);
        };
        #[cfg(any(test, feature = "test-hooks"))]
        let _step = crate::paths::root_stall::UNREGISTER_WORKSPACE.open();
        let library = &self.hold.library;
        // Asked before the lock is taken, so a holder whose filesystem does
        // not answer stops this call here, before it holds the lock.
        let holder = paths::canonicalize_normalized(holder);
        {
            let reg = library.inner.registry.lock().unwrap();
            let mut stored = reg
                .workspaces
                .iter()
                .filter(|known| known.root_path == row.root_path)
                .peekable();
            if stored.peek().is_none() {
                return Ok(false);
            }
            if !stored.any(|known| {
                known.metadata_key == row.metadata_key && known.created_at == row.created_at
            }) {
                return Err(ChanError::WorkspaceAlreadyOpen);
            }
        }
        library.refuse_if_row_live(&row.metadata_key)?;
        let (_lock, _removed) = library.wipe_row_state(
            &row.metadata_key,
            &row.root_path,
            &holder,
            Wipe::Forget(unsaved),
            &crate::progress::NoProgress,
            settle,
        )?;
        // The writer lock is held across the registry update, as
        // `reset_workspace_with` holds it.
        let mut reg = library.inner.registry.lock().unwrap();
        if reg.remove_stored(&row.root_path, &row.metadata_key) {
            reg.save_to(&library.inner.config_path)?;
        }
        Ok(true)
    }
}

/// What a forget does when the workspace's editor recovery store holds
/// records: text that may be in no file, the editor's copy of what a person
/// typed and did not see written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsavedText {
    /// Refuse the forget with [`ChanError::UnsavedRecoveryText`] and change
    /// nothing.
    Refuse,
    /// Wipe the records with the rest: the person accepts losing that text.
    /// This cannot discard the only record of where a move put a user's
    /// file, or a move record the wipe cannot read.
    Discard,
}

impl UnsavedText {
    /// [`Discard`](Self::Discard) when `discard` is set, which a request
    /// carries as a flag, else [`Refuse`](Self::Refuse).
    pub fn discard_if(discard: bool) -> Self {
        if discard {
            Self::Discard
        } else {
            Self::Refuse
        }
    }
}

/// A caller's step that removes, from a workspace's editor recovery store,
/// the records that hold no text a file lacks, which an older release left
/// behind. A forget that keeps text runs this only once it has ruled out
/// unfinished moves, before checking for unsaved text. This crate owns where
/// records are, the caller what one holds (chan-server's
/// `settle_recovery_records`); a caller with no such step passes one that
/// does nothing, and its forget refuses over those records too.
pub type SettleRecords<'a> = &'a (dyn Fn(&crate::SidecarStore) + Sync);

/// The step for a caller that settles nothing ([`SettleRecords`]).
pub fn settle_nothing(_: &crate::SidecarStore) {}

#[cfg(test)]
thread_local! {
    /// Run once, on this thread, by the next wipe of a row's state just
    /// before it takes the row's writer lock: a test's stand-in for another
    /// process that writes to the row's stores and lets the workspace go
    /// in that moment.
    static BEFORE_WIPE_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn before_wipe_lock() {
    if let Some(hook) = BEFORE_WIPE_LOCK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

/// What a wipe of a row's chan-managed state takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wipe {
    /// The regenerable state: the index, graph, session blobs, app tokens
    /// and report.
    State,
    /// That and the editor recovery records, the drafts and their trash and
    /// staging, as an Everything reset does, under the guard over the
    /// recovery store and the drafts, as a forget that does not discard.
    Everything,
    /// As Everything, with a discard skipping the check for unsaved
    /// text. The check for move records still runs.
    Forget(UnsavedText),
}

/// Settlement can erase one half of an interrupted move. Even a forget
/// that discards recovery text must keep the only record of where a move
/// left the user's entry. Only replay can restore that entry.
fn refuse_over_moves(dir: &Path, stored: &Path, wipe: Wipe) -> Result<()> {
    use crate::move_replay::{private_findings, root_proves, sealed_parent, PRIVATE_ROLES};
    use crate::rooted_fs::{PrivateLook, RootedFs};

    let store = match crate::SidecarStore::open_existing(dir.to_path_buf()) {
        Ok(Some(store)) => store,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "a recovery store cannot be opened");
            return Err(ChanError::UnsavedRecoveryText {
                store: dir.to_path_buf(),
                records: Vec::new(),
                unreadable: vec!["./".to_string()],
                drafts: Vec::new(),
            });
        }
    };
    let mut scan = crate::move_intent::scan_in(&store);
    // The lock holder can name another directory. Only the registered
    // root can prove that a private name is absent.
    let proved_root = |open: &crate::MoveIntent| {
        let fs = RootedFs::open(stored.to_path_buf(), 0).ok()?;
        let number = root_proves(&fs, open).ok().flatten()?;
        Some((fs, number))
    };
    for open in &scan.opens {
        let file = open.record_path();
        let Some((fs, number)) = proved_root(open) else {
            scan.unreadable.push(file.clone());
            for path in PRIVATE_ROLES
                .into_iter()
                .filter_map(|role| open.sealed(role))
            {
                scan.unreadable.push(format!("{file}: {path}"));
            }
            continue;
        };
        for finding in private_findings(&fs, open) {
            if !sealed_parent(open, &finding, &number)
                || !matches!(finding.look, PrivateLook::Absent { .. })
            {
                scan.unreadable.push(format!("{file}: {}", finding.path));
            }
        }
    }
    for held in &scan.held {
        let file = held.record_path();
        if proved_root(held.open()).is_none() {
            scan.unreadable.push(file.clone());
        }
        // Replay has already settled every private name except these.
        for debt in held.debts() {
            scan.unreadable.push(format!("{file}: {}", debt.path()));
        }
    }
    let (mut records, mut unreadable) = scan.unresolved(&store);
    let discard = wipe == Wipe::Forget(UnsavedText::Discard);
    if unreadable.is_empty() && (records.is_empty() || discard) {
        return Ok(());
    }

    // Preserve the ordinary refusal's listing of live and set-aside
    // records. Keep the first scan's evidence even if the second
    // read succeeds.
    if !discard {
        if let Err(ChanError::UnsavedRecoveryText {
            records: other,
            unreadable: unread,
            ..
        }) = crate::sidecar_store::refuse_over_unsaved_text(dir, None)
        {
            records.extend(other);
            unreadable.extend(unread);
        }
    }
    records.sort_unstable();
    records.dedup();
    unreadable.sort_unstable();
    unreadable.dedup();
    Err(ChanError::UnsavedRecoveryText {
        store: dir.to_path_buf(),
        records,
        unreadable,
        drafts: Vec::new(),
    })
}

/// A shared hold on one registry row and on path keys, from
/// [`Library::use_row`]. It refuses, and is refused by, a
/// [`WorkspaceClaim`] of the row or of one of the keys, and stands beside
/// any other use. It ends when it drops.
pub struct WorkspaceUse {
    _hold: LedgerHold,
}

impl std::fmt::Debug for WorkspaceUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceUse").finish_non_exhaustive()
    }
}

/// What a registration holds from the cache wipe of a row it found to be a second
/// row for its directory until it has landed on the row answered in that
/// row's place ([`Library::wipe_appended_row`]).
struct AppendedRowDrop {
    stored: PathBuf,
    metadata_key: String,
    /// Keeps every other operation off the row being dropped.
    claim: WorkspaceClaim,
    /// Refuse a claim of each row the registration can land on, so that no
    /// removal of one begins while the wipe runs.
    _lands_on: Vec<WorkspaceUse>,
    /// The dropped row's writer lock, held across the registry's update.
    _lock: WorkspaceLock,
}

/// The paths among `asked` that a claim of the row storing `own` may hold,
/// each once and in the order asked: every one that no row storing another
/// root goes by, by the root it stores or by the path it last resolved to.
fn unowned_paths<'a>(
    rows: &[KnownWorkspace],
    own: Option<&Path>,
    asked: impl Iterator<Item = &'a PathBuf>,
) -> Vec<PathBuf> {
    let mut unowned: Vec<PathBuf> = Vec::new();
    for key in asked {
        if unowned.contains(key) {
            continue;
        }
        let another_rows = rows.iter().any(|other| {
            Some(other.root_path.as_path()) != own && row_goes_by(other, std::slice::from_ref(key))
        });
        if !another_rows {
            unowned.push(key.clone());
        }
    }
    unowned
}

/// Whether `row` goes by one of `keys`.
fn row_goes_by(row: &KnownWorkspace, keys: &[PathBuf]) -> bool {
    keys.iter().any(|key| {
        row.root_path.as_path() == key.as_path() || row.cached_canonical_path() == key.as_path()
    })
}

impl Library {
    /// Open the default Library at `~/.chan/config.toml`. Creates
    /// the parent directory lazily on first save.
    pub fn open() -> Result<Self> {
        Self::open_at(paths::global_config_path())
    }

    /// Open a Library against an explicit config path. Workspace sidecars are
    /// rooted beside this file, so the Library never consults ambient home
    /// state after construction.
    pub fn open_at(config_path: PathBuf) -> Result<Self> {
        Self::load_registry(config_path, true)
    }

    /// Load the default registry without persisting default upgrades.
    /// Opening workspaces or mutating this handle still requires a writer guard.
    pub fn open_read_only() -> Result<Self> {
        Self::open_at_read_only(paths::global_config_path())
    }

    /// Like [`Self::open_read_only`] with an explicit registry path.
    pub fn open_at_read_only(config_path: PathBuf) -> Result<Self> {
        Self::load_registry(config_path, false)
    }

    fn load_registry(config_path: PathBuf, persist_defaults: bool) -> Result<Self> {
        let chan_home = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut registry = Registry::load_from(&config_path)?;
        // Stock-default upgrade: a config whose declared exclusions
        // match the pre-v0.76.0 default exactly gets migrated to the
        // current default (build-system output trees joined the set).
        // A customized list -- including an empty one, and including
        // one that already carries buck-out by hand -- is the user's
        // own and is never touched.
        let upgraded = index_excluded_dirs_is_stock_default(&registry.index_excluded_dirs);
        if upgraded {
            registry.index_excluded_dirs = current_default_index_excluded_dirs();
        }
        if persist_defaults
            && (upgraded
                || (config_path.exists() && !config_declares_index_excluded_dirs(&config_path)))
        {
            if let Err(e) = registry.save_to(&config_path) {
                tracing::warn!(
                    error = %e,
                    path = %config_path.display(),
                    "open library: failed to persist default index_excluded_dirs"
                );
            }
        }
        let walk_filter = Arc::new(WalkFilter::new(registry.index_excluded_dirs.clone()));
        let transfer_max_bytes = registry.transfer.max_bytes;
        Ok(Self {
            inner: Arc::new(LibraryInner {
                config_path,
                chan_home,
                transfer_max_bytes,
                registry: Mutex::new(registry),
                live_workspaces: Mutex::new(HashMap::new()),
                walk_filter: Mutex::new(walk_filter),
                operation_claims: Mutex::new(ClaimLedger::default()),
            }),
        })
    }

    /// The ledger of claims and uses. Its mutex is a leaf, and a poisoned
    /// one is still read: an entry is plain data, complete under every
    /// unwind, and a hold must leave the ledger when it drops.
    fn ledger(&self) -> std::sync::MutexGuard<'_, ClaimLedger> {
        self.inner
            .operation_claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Name one registry row by `selection` and claim it in one step under
    /// the registry's mutex, so that no registration or removal lands
    /// between the selection and the claim.
    ///
    /// The claim holds the row, by its metadata key and the root it stores,
    /// and of the path the row last resolved to and the paths `selection`
    /// asks for, each one that no row storing another root goes by
    /// ([`WorkspaceClaim::keys`]). `Admitted(None)` means the selection
    /// named no row, and nothing is claimed. `Conflict` means another claim
    /// or use holds the row or one of the paths the claim would hold; what
    /// another row goes by is never a conflict. Two rows that store one
    /// root, which only a registry file written outside this library holds,
    /// share every path: the first of them is the row named, and the other
    /// takes nothing from its claim.
    pub fn claim_row(
        &self,
        selection: RowSelection<'_>,
    ) -> WorkspaceAdmission<Option<WorkspaceClaim>> {
        let reg = self.inner.registry.lock().unwrap();
        let rows = &reg.workspaces;
        let stores = |root: &Path| rows.iter().position(|row| row.root_path == root);
        let named = stores(selection.given)
            .or_else(|| selection.opened_at.and_then(stores))
            .or_else(|| {
                rows.iter().position(|row| {
                    row.cached_canonical_path() == selection.given
                        || row_goes_by(row, selection.keys)
                })
            });
        match named {
            Some(index) => self.claim_at(&reg, index, selection.keys),
            None => WorkspaceAdmission::Admitted(None),
        }
    }

    /// Claim the row at `index` of the registry its caller holds, asking
    /// for `asked` beside the row's own two paths.
    fn claim_at(
        &self,
        reg: &Registry,
        index: usize,
        asked: &[PathBuf],
    ) -> WorkspaceAdmission<Option<WorkspaceClaim>> {
        let Some(row) = reg.workspaces.get(index) else {
            return WorkspaceAdmission::Admitted(None);
        };
        let resolved = row.cached_canonical_path().to_path_buf();
        let mut keys = vec![row.root_path.clone()];
        for key in unowned_paths(
            &reg.workspaces,
            Some(row.root_path.as_path()),
            std::iter::once(&resolved).chain(asked),
        ) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        let mut ledger = self.ledger();
        if ledger.conflicts(true, Some(&row.metadata_key), &keys, None) {
            return WorkspaceAdmission::Conflict;
        }
        let id = ledger.insert(true, Some(row.metadata_key.clone()), keys);
        drop(ledger);
        WorkspaceAdmission::Admitted(Some(WorkspaceClaim {
            hold: Arc::new(LedgerHold {
                library: self.clone(),
                id,
            }),
            row: Some(Arc::new(row.clone())),
        }))
    }

    /// Claim `keys` for a directory that has no registration: admitted only
    /// while no registry row goes by any of them and no claim or use holds
    /// one. While the claim stands, a registration of a directory whose
    /// canonical path is one of them answers
    /// [`ChanError::WorkspaceAlreadyOpen`], so its holder can act on what it
    /// keeps under those paths knowing that no registration of them lands
    /// meanwhile.
    pub fn claim_unregistered(&self, keys: &[PathBuf]) -> WorkspaceAdmission<WorkspaceClaim> {
        let reg = self.inner.registry.lock().unwrap();
        if reg.workspaces.iter().any(|row| row_goes_by(row, keys)) {
            return WorkspaceAdmission::Conflict;
        }
        let mut ledger = self.ledger();
        if ledger.conflicts(true, None, keys, None) {
            return WorkspaceAdmission::Conflict;
        }
        let id = ledger.insert(true, None, keys.to_vec());
        drop(ledger);
        WorkspaceAdmission::Admitted(WorkspaceClaim {
            hold: Arc::new(LedgerHold {
                library: self.clone(),
                id,
            }),
            row: None,
        })
    }

    /// Take a shared use of `keys`, the paths its holder goes by, the root
    /// its registry row stores among them, and of the row whose metadata
    /// key is `metadata_key` when the holder knows it. `Conflict` while a
    /// [`WorkspaceClaim`] holds the row or one of the paths; a claim always
    /// holds the root its row stores, so a use that names that root meets
    /// it with or without the key.
    ///
    /// It takes the ledger's mutex alone and asks nothing of the registry,
    /// so a caller may take it while it holds a lock of its own, and it
    /// does not say whether the row is registered.
    pub fn use_row(
        &self,
        metadata_key: Option<&str>,
        keys: &[PathBuf],
    ) -> WorkspaceAdmission<WorkspaceUse> {
        let mut ledger = self.ledger();
        if ledger.conflicts(false, metadata_key, keys, None) {
            return WorkspaceAdmission::Conflict;
        }
        let id = ledger.insert(false, metadata_key.map(str::to_string), keys.to_vec());
        drop(ledger);
        WorkspaceAdmission::Admitted(WorkspaceUse {
            _hold: LedgerHold {
                library: self.clone(),
                id,
            },
        })
    }

    /// Whether a [`WorkspaceClaim`] holds the row whose metadata key is
    /// `metadata_key` or one of `keys`.
    fn claimed(&self, metadata_key: Option<&str>, keys: &[PathBuf]) -> bool {
        self.ledger().conflicts(false, metadata_key, keys, None)
    }

    /// Refuse a registration that would touch a claimed row, give a row a
    /// claimed path as the one it resolves to, or append a row under a
    /// claimed path or metadata key, which is the same folder added again.
    /// Called with the registry's mutex held, before the row is touched.
    /// `own` is the claim the registration itself holds on a row it is
    /// dropping, which refuses it nothing.
    fn refuse_claimed_registration(
        &self,
        reg: &Registry,
        found: &RootMatch,
        own: Option<&WorkspaceClaim>,
    ) -> Result<()> {
        let ledger = self.ledger();
        if ledger.entries.is_empty() {
            return Ok(());
        }
        let except = own.map(|claim| claim.hold.id);
        let canonical = found.canonical().to_path_buf();
        let refused = match reg.find_matched(found) {
            Some(row) => ledger.conflicts(
                false,
                Some(&row.metadata_key),
                &[row.root_path.clone(), canonical],
                except,
            ),
            None => ledger.conflicts(
                false,
                Some(&paths::metadata_key_for_canonical(&canonical)),
                &[canonical],
                except,
            ),
        };
        if refused {
            return Err(ChanError::WorkspaceAlreadyOpen);
        }
        Ok(())
    }

    /// Replace the directory-name blocklist applied to reindex
    /// walks for workspaces opened against this Library. This is mainly
    /// for tests and future config reloads; ordinary callers get
    /// the value loaded from `~/.chan/config.toml`.
    pub fn set_walk_filter(&self, filter: WalkFilter) {
        *self.inner.walk_filter.lock().unwrap() = Arc::new(filter);
    }

    /// Snapshot of the current filter. Cheap clone (Arc).
    pub fn walk_filter(&self) -> Arc<WalkFilter> {
        Arc::clone(&self.inner.walk_filter.lock().unwrap())
    }

    /// Directory containing this registry and its workspace metadata.
    pub fn chan_home(&self) -> &Path {
        &self.inner.chan_home
    }

    /// Path backing this library's registry config.
    pub fn config_path(&self) -> PathBuf {
        self.inner.config_path.clone()
    }

    /// Effective transfer ceiling captured when this Library opened.
    pub fn transfer_max_bytes(&self) -> u64 {
        self.inner.transfer_max_bytes
    }

    /// Snapshot of all registered workspaces, most-recent first.
    pub fn list_workspaces(&self) -> Vec<KnownWorkspace> {
        self.inner.registry.lock().unwrap().workspaces.clone()
    }

    /// Reload the registry config from disk.
    ///
    /// `Library` keeps the registry in memory for cheap list/open calls. Long-lived
    /// embedders such as chan-desktop call this from their `config.toml` watcher
    /// after another process (`chan devserver`, `chan workspace add`, etc.) mutates
    /// the shared registry.
    pub fn reload_registry(&self) -> Result<()> {
        // Serialize reload with same-handle writers. The notify event that
        // triggers a reload can lag behind a local register/remove; reading
        // before this mutex risks applying an older on-disk snapshot after the
        // writer has already saved and updated memory.
        let mut registry_guard = self.inner.registry.lock().unwrap();
        let mut registry = Registry::load_from(&self.inner.config_path)?;
        // What this handle holds in memory alone outlives the reload: each
        // row's resolved path, and the unanswered roots a row was appended
        // beside, which the file never carries.
        registry.keep_unsaved_fields(&registry_guard);
        let walk_filter = Arc::new(WalkFilter::new(registry.index_excluded_dirs.clone()));
        *registry_guard = registry;
        *self.inner.walk_filter.lock().unwrap() = walk_filter;
        Ok(())
    }

    /// Add a workspace to the registry. Idempotent: re-registering an
    /// existing workspace only updates `last_seen_at`, preserving its
    /// metadata key. The directory itself is NOT created here; pass
    /// a path that already exists.
    pub fn register_workspace(&self, root: &Path) -> Result<KnownWorkspace> {
        self.register_workspace_with_name(root, None)
    }

    /// Like [`register_workspace`](Self::register_workspace) but also sets the
    /// workspace's display name. `Some(name)` stores a trimmed name (empty or
    /// whitespace-only clears it); `None` leaves any existing name intact, so
    /// re-registering a workspace without a name never wipes one set earlier.
    ///
    /// One directory keeps one row, with one exception that mends itself. A
    /// row whose stored root resolves elsewhere since it was registered is
    /// found by asking every such root again, each within the alias probe's
    /// two seconds, and a root that has not answered by then is taken not
    /// to be this directory: the registration appends a row, which
    /// remembers that root. A later registration that lands on the appended
    /// row asks the root again, within the same two seconds, and once it
    /// resolves into this directory drops the appended row, wipes its
    /// regenerable state, preserves unsaved sidecars under the dropped key,
    /// and answers the row that stores the root. It drops nothing while
    /// this process holds the
    /// appended row's workspace open, while its writer lock is held, or
    /// while another operation holds a claim on it or on the row that
    /// stores the root, as a removal of that row does: it answers the
    /// appended row and the next registration tries again. While it drops,
    /// a claim of the row that stores the root answers
    /// [`WorkspaceAdmission::Conflict`], so a registration that a claim
    /// refuses has dropped nothing. Only a registration asks or drops;
    /// every other lookup answers the appended row and waits on nothing.
    pub fn register_workspace_with_name(
        &self,
        root: &Path,
        display_name: Option<String>,
    ) -> Result<KnownWorkspace> {
        #[cfg(any(test, feature = "test-hooks"))]
        let _step = crate::paths::root_stall::REGISTER_WORKSPACE.open();
        if !root.exists() {
            return Err(ChanError::WorkspaceRootMissing(root.to_path_buf()));
        }
        let found = self.match_registration(root);
        let superseded = self
            .inner
            .registry
            .lock()
            .unwrap()
            .settle_unanswered(&found);
        // Run without the registry's mutex: the drop wipes caches on disk
        // under the row's writer lock.
        let dropping = superseded.and_then(|(stored, metadata_key)| {
            self.wipe_appended_row(&stored, &metadata_key, &found)
        });
        let mut reg = self.inner.registry.lock().unwrap();
        // A row whose caches were wiped leaves the registry in the section
        // that lands on another row, so its directory is at no time without
        // one.
        let dropped = dropping.as_ref().and_then(|dropping| {
            let index = reg.workspaces.iter().position(|row| {
                row.root_path == dropping.stored && row.metadata_key == dropping.metadata_key
            })?;
            let row = reg.workspaces[index].clone();
            reg.remove_appended(&dropping.stored, &dropping.metadata_key)
                .then_some((index, row))
        });
        let own = dropping.as_ref().map(|dropping| &dropping.claim);
        if let Err(refused) = self.refuse_claimed_registration(&reg, &found, own) {
            // Under a drop's holds this needs a registry that changed
            // beneath them, by a move or by another process's edit, to put
            // a claimed row where the registration lands. The appended row
            // then stays in the registry, and answers.
            let Some((index, row)) = dropped else {
                return Err(refused);
            };
            reg.workspaces.insert(index, row);
        }
        let idx = reg.touch_matched(&found);
        if let Some(name) = display_name {
            let name = name.trim();
            reg.workspaces[idx].display_name = (!name.is_empty()).then(|| name.to_string());
        }
        let entry = reg.workspaces[idx].clone();
        paths::ensure_workspace_metadata_dirs_in(&self.inner.chan_home, &entry.metadata_key)?;
        reg.save_to(&self.inner.config_path)?;
        Ok(entry)
    }

    /// Drop a workspace from the registry AND wipe its per-workspace
    /// chan-managed state (search index, graph DB, session blobs,
    /// app tokens). Equivalent to
    /// `reset_workspace(root, ResetMode::Everything)` plus a `false`
    /// return when the workspace wasn't registered.
    ///
    /// The user's notes tree is never touched; chan-workspace never
    /// writes inside it. The trash is preserved (it holds
    /// recoverable user data, semantically owned by the user even
    /// after the workspace is forgotten).
    ///
    /// Why state is wiped here: the metadata key is deterministic
    /// for a canonical path. Without this wipe, deleting the workspace
    /// directory and re-creating it at the same path would reuse the
    /// old metadata root.
    ///
    /// Preconditions: same as `reset_workspace`. The caller must drop
    /// any open `Arc<Workspace>` for `root` first; otherwise this
    /// returns `ChanError::WorkspaceAlreadyOpen`.
    ///
    /// Returns `Ok(false)` when no registry row matched `root` and
    /// no wipe was attempted.
    ///
    /// Before settlement, an unfinished move prevents the wipe unless
    /// text is discarded. Even then the wipe requires readable move
    /// records, proof of each unfinished move's root and proof that no
    /// private name is left in doubt.
    ///
    /// The wipe takes the editor recovery records and the drafts, text that
    /// may be in no file, only with [`UnsavedText::Discard`]. With
    /// [`UnsavedText::Refuse`] it refuses with
    /// [`ChanError::UnsavedRecoveryText`], having wiped nothing and kept the
    /// row, while the row's recovery store holds a record, in use or set
    /// aside, or a part of it cannot be read, or its drafts directory holds a
    /// draft or cannot be read, as seen under the row's writer lock once
    /// `settle` has swept the records that hold nothing a file lacks
    /// ([`SettleRecords`]).
    pub fn unregister_workspace(
        &self,
        root: &Path,
        unsaved: UnsavedText,
        settle: SettleRecords<'_>,
    ) -> Result<bool> {
        #[cfg(any(test, feature = "test-hooks"))]
        let _step = crate::paths::root_stall::UNREGISTER_WORKSPACE.open();
        // One lookup serves the whole removal: it says whether the
        // workspace is registered, which the return value reflects, and
        // names the row, by the root it stores and its metadata key, for the
        // wipe and for the registry removal. A lookup of a root whose row's
        // cached path is stale waits on the other rows' roots, so each
        // further one would wait again beside a root that does not answer.
        let found = self.match_root(root);
        let Some((stored, metadata_key)) = self.matched_row(&found) else {
            return Ok(false);
        };
        // Held to the end of the wipe and the registry's update, so a
        // registration of the folder meanwhile answers retry and is not
        // dropped with the row.
        let Some(_claim) = self.claim_stored_row(&stored, Some(&metadata_key))? else {
            return Ok(false);
        };
        self.refuse_if_live(root)?;
        self.reset_row(
            root,
            &stored,
            &metadata_key,
            Wipe::Forget(unsaved),
            &crate::progress::NoProgress,
            settle,
        )?;
        Ok(true)
    }

    /// Claim the row that stores `stored`, and under `metadata_key` when
    /// one is given, for an operation of this library that drops it. `None`
    /// when no such row is left; [`ChanError::WorkspaceAlreadyOpen`] when
    /// another operation holds it.
    fn claim_stored_row(
        &self,
        stored: &Path,
        metadata_key: Option<&str>,
    ) -> Result<Option<WorkspaceClaim>> {
        let reg = self.inner.registry.lock().unwrap();
        let named = reg.workspaces.iter().position(|row| {
            row.root_path == stored && metadata_key.is_none_or(|key| row.metadata_key == key)
        });
        let claimed = match named {
            Some(index) => self.claim_at(&reg, index, &[]),
            None => WorkspaceAdmission::Admitted(None),
        };
        match claimed {
            WorkspaceAdmission::Admitted(claim) => Ok(claim),
            WorkspaceAdmission::Conflict => Err(ChanError::WorkspaceAlreadyOpen),
        }
    }

    /// Unregister the registry row that stores `stored`, compared as the
    /// registry stores it, and wipe its chan-managed state as
    /// [`unregister_workspace`](Self::unregister_workspace) does, without
    /// resolving any path to find the row. A caller that holds the row
    /// reaches it so even when its root resolves elsewhere since the
    /// registry was loaded, where a lookup of that root finds another row
    /// or none.
    ///
    /// `holder` names the writer lock's holder: the lock records its
    /// canonical form and compares that with its record at a contention, so
    /// it is the canonical root the caller holds the workspace by. It picks
    /// no row.
    ///
    /// Refuses with `ChanError::WorkspaceAlreadyOpen` while this process
    /// holds a live `Arc<Workspace>` of the row, or while another operation
    /// holds a claim on it. Returns `Ok(false)`, having wiped nothing, when
    /// no row stores `stored`.
    ///
    /// The row is claimed in the step that finds it and the claim stands to
    /// the end of the registry's update ([`WorkspaceClaim::unregister`]), so
    /// a registration of the folder meanwhile answers
    /// `ChanError::WorkspaceAlreadyOpen` and is not dropped with the row.
    /// `unsaved` and `settle` decide the editor recovery records and the
    /// drafts as they do for
    /// [`unregister_workspace`](Self::unregister_workspace).
    pub fn unregister_workspace_row(
        &self,
        stored: &Path,
        holder: &Path,
        unsaved: UnsavedText,
        settle: SettleRecords<'_>,
    ) -> Result<bool> {
        match self.claim_stored_row(stored, None)? {
            Some(claim) => claim.unregister(holder, unsaved, settle),
            None => Ok(false),
        }
    }

    /// Begin the drop of the row a registration found to be a second row
    /// for its directory: appended while another row's stored root had not
    /// answered the alias probe, and that root resolves into the directory
    /// now. Wipes the row's regenerable state while preserving unsaved
    /// sidecars under the dropped key, unlike explicit unregister,
    /// the live check by metadata key and the wipe under the row's writer
    /// lock with the directory's canonical path as the root its record
    /// names, and answers what the registration holds until it has taken
    /// the row out of the registry and landed on another.
    ///
    /// Two holds stand from before the wipe, taken in one step under the
    /// registry's mutex: a claim of the appended row, and a use of every
    /// row `found` can land on once that row is gone. The uses refuse a
    /// claim of such a row, so no removal of the directory's own row begins
    /// while this one's state is wiped, and the registry's mutex is not
    /// held across the cache wipe.
    ///
    /// `None` is a drop that stands down, having changed nothing: the row
    /// stays with the roots it remembers, the registration answers it, and
    /// a later registration tries again. That is what a claim another
    /// operation holds on the row or on a row the registration would land
    /// on, a live handle of the row in this process and a writer lock
    /// another process holds come to; any other failure is logged and
    /// treated the same, since the registration itself can still answer.
    fn wipe_appended_row(
        &self,
        stored: &Path,
        metadata_key: &str,
        found: &RootMatch,
    ) -> Option<AppendedRowDrop> {
        let (claim, lands_on) = {
            let reg = self.inner.registry.lock().unwrap();
            let index = reg
                .workspaces
                .iter()
                .position(|row| row.root_path == stored && row.metadata_key == metadata_key)?;
            let lands = reg.lands_without(found, stored, metadata_key);
            if lands.is_empty() {
                return None;
            }
            let WorkspaceAdmission::Admitted(Some(claim)) = self.claim_at(&reg, index, &[]) else {
                return None;
            };
            let mut lands_on = Vec::with_capacity(lands.len());
            for row in lands {
                match self.use_row(
                    Some(&row.metadata_key),
                    std::slice::from_ref(&row.root_path),
                ) {
                    WorkspaceAdmission::Admitted(held) => lands_on.push(held),
                    WorkspaceAdmission::Conflict => return None,
                }
            }
            (claim, lands_on)
        };
        #[cfg(any(test, feature = "test-hooks"))]
        crate::paths::root_stall::step_point(
            crate::paths::root_stall::REGISTER_HOLDS_DROPPED_ROW,
            stored,
        );
        let wiped = self.refuse_if_row_live(metadata_key).and_then(|()| {
            self.wipe_row_state(
                metadata_key,
                stored,
                found.canonical(),
                Wipe::State,
                &crate::progress::NoProgress,
                &settle_nothing,
            )
        });
        match wiped {
            Ok((lock, _removed)) => {
                let paths =
                    paths::workspace_paths_for_metadata_key_in(&self.inner.chan_home, metadata_key);
                tracing::warn!(
                    metadata_key,
                    editor_sessions = %paths.editor_sessions.display(),
                    drafts = %paths.drafts.display(),
                    drafts_trash = %paths.drafts_trash.display(),
                    "automatic row drop retained unsaved sidecar paths"
                );
                Some(AppendedRowDrop {
                    stored: stored.to_path_buf(),
                    metadata_key: metadata_key.to_string(),
                    claim,
                    _lands_on: lands_on,
                    _lock: lock,
                })
            }
            Err(ChanError::WorkspaceAlreadyOpen | ChanError::WorkspaceLocked) => None,
            Err(error) => {
                tracing::warn!(
                    root = %stored.display(),
                    %error,
                    "could not drop a registry row that its directory's own row supersedes"
                );
                None
            }
        }
    }

    /// Open a workspace handle. The workspace must already be registered;
    /// callers do `register_workspace` first if needed (CLI does both
    /// in one shot for the "point at a directory and go" path).
    pub fn open_workspace(&self, root: &Path) -> Result<Arc<Workspace>> {
        self.open_workspace_with_index_options(root, crate::index::IndexOpenOptions::default())
    }

    /// Open a registered workspace with explicit index dependencies. The model
    /// directory is retained through startup recovery and index-open retries.
    pub fn open_workspace_with_index_options(
        &self,
        root: &Path,
        index_options: crate::index::IndexOpenOptions,
    ) -> Result<Arc<Workspace>> {
        #[cfg(any(test, feature = "test-hooks"))]
        let _step = crate::paths::root_stall::OPEN_WORKSPACE.open();
        let found = self.match_root(root);
        let reg = self.inner.registry.lock().unwrap();
        let entry = reg
            .find_matched(&found)
            .ok_or_else(|| ChanError::WorkspaceNotRegistered(root.to_path_buf()))?
            .clone();
        // A row an operation holds, as a removal holds its own to the end of
        // its unregister, is not opened: the open would take the writer lock
        // that operation needs, or mount a workspace it is about to drop.
        // Asked by the root the row stores: the path it last resolved to can
        // be another row's by now.
        if self.claimed(
            Some(&entry.metadata_key),
            std::slice::from_ref(&entry.root_path),
        ) {
            return Err(ChanError::WorkspaceAlreadyOpen);
        }
        drop(reg);
        // What names the row read, for the look that follows the open.
        let read = (
            entry.root_path.clone(),
            entry.metadata_key.clone(),
            entry.created_at,
        );
        let key = canonical_key(&entry.root_path);
        // In-process pre-check: if we still hold an open handle to this
        // workspace, return WorkspaceAlreadyOpen up front instead of reaching
        // the flock. (A contended flock held by our own pid now also reports
        // WorkspaceAlreadyOpen, so the two agree; the pre-check additionally
        // short-circuits the potentially-slow Workspace::open below.) The lock
        // on `live_workspaces` is held only across the upgrade probe; we drop
        // it before calling Workspace::open so a slow metadata open
        // (canonicalize on a cloud root, sidecar readiness probes) never
        // blocks unrelated workspaces from registering / listing.
        {
            let mut map = self.inner.live_workspaces.lock().unwrap();
            gc_dead_entries(&mut map);
            if let Some(weak) = map.get(&key) {
                if weak.upgrade().is_some() {
                    return Err(ChanError::WorkspaceAlreadyOpen);
                }
            }
        }
        let filter = Arc::clone(&self.inner.walk_filter.lock().unwrap());
        let (workspace, recovery_plan) = Workspace::open(
            entry,
            filter,
            self.inner.transfer_max_bytes,
            &self.inner.chan_home,
            index_options,
        )?;
        #[cfg(any(test, feature = "test-hooks"))]
        crate::paths::root_stall::step_point(
            crate::paths::root_stall::OPEN_HOLDS_LOCK,
            workspace.root(),
        );
        // Nothing held the row while this open asked its root, which can
        // take as long as a mount takes to answer: it can have been dropped,
        // dropped and registered again, or claimed since it was read. The
        // open now holds the workspace's writer lock, and every operation
        // that drops a row holds that lock from before its wipe until the
        // row has left the registry. So the row is read once more here,
        // before the workspace is live: read as it was, no such operation
        // has run and none can until this handle drops; read otherwise, the
        // open lets the lock go by dropping the workspace and stands down.
        self.still_names_its_row(&read, root)?;
        self.inner
            .live_workspaces
            .lock()
            .unwrap()
            .insert(key, Arc::downgrade(&workspace));
        workspace.start_open_recovery(recovery_plan)?;
        Ok(workspace)
    }

    /// Whether the row an open read, named by the root it stores, its
    /// metadata key and its creation time, is still the registry's and is
    /// held by no claim. A row that is gone answers that `root` is not
    /// registered. A row of another metadata key or creation time, which is
    /// the folder dropped and registered again, and a claimed row answer
    /// [`ChanError::WorkspaceAlreadyOpen`]: the caller's retry reads the
    /// row there is then.
    ///
    /// The creation time only makes the open stand down more often: two
    /// registrations of one folder at one instant read as one row, and the
    /// open then holds a workspace of the row that is there.
    fn still_names_its_row(
        &self,
        read: &(PathBuf, String, chrono::DateTime<chrono::Utc>),
        root: &Path,
    ) -> Result<()> {
        let (stored, metadata_key, created_at) = read;
        let reg = self.inner.registry.lock().unwrap();
        let mut rows = reg
            .workspaces
            .iter()
            .filter(|row| row.root_path == *stored)
            .peekable();
        if rows.peek().is_none() {
            return Err(ChanError::WorkspaceNotRegistered(root.to_path_buf()));
        }
        if !rows.any(|row| row.metadata_key == *metadata_key && row.created_at == *created_at)
            || self.claimed(Some(metadata_key), std::slice::from_ref(stored))
        {
            return Err(ChanError::WorkspaceAlreadyOpen);
        }
        Ok(())
    }

    /// Refuse when this process still holds a live `Arc<Workspace>` for
    /// `root`. Every destructive operation over a workspace's sidecars runs
    /// this before reaching for the writer lock: the flock reports the same
    /// clash (a lock held by our own pid answers `WorkspaceAlreadyOpen`),
    /// but the pre-check short-circuits before any slow or destructive work
    /// starts and names the clash precisely. Cross-process safety (a foreign
    /// holder => `WorkspaceLocked`) still rides on the flock.
    pub(crate) fn refuse_if_live(&self, root: &Path) -> Result<()> {
        let key = canonical_key(root);
        let mut map = self.inner.live_workspaces.lock().unwrap();
        gc_dead_entries(&mut map);
        if let Some(weak) = map.get(&key) {
            if weak.upgrade().is_some() {
                return Err(ChanError::WorkspaceAlreadyOpen);
            }
        }
        Ok(())
    }

    /// [`refuse_if_live`](Self::refuse_if_live) for a caller that holds a
    /// registry row: finds this process's live handle of the row by its
    /// metadata key and resolves nothing. By a root's canonical form, a root
    /// that resolves elsewhere since its handle opened finds another
    /// workspace's handle, or none.
    fn refuse_if_row_live(&self, metadata_key: &str) -> Result<()> {
        let mut map = self.inner.live_workspaces.lock().unwrap();
        gc_dead_entries(&mut map);
        if map
            .values()
            .filter_map(Weak::upgrade)
            .any(|workspace| workspace.metadata_key() == metadata_key)
        {
            return Err(ChanError::WorkspaceAlreadyOpen);
        }
        Ok(())
    }

    /// Wipe per-workspace chan-managed state for `root`. The user's
    /// notes tree is never touched (chan-workspace never writes inside
    /// it). The trash is preserved (it holds user-deleted files,
    /// recoverable user data). The lock dir is preserved (it holds
    /// no data, only cross-process coordination).
    ///
    /// Wipe set:
    ///   - search index (`~/.chan/workspaces/<metadata_key>/index/`)
    ///   - graph DB and sqlite sidecars (`.../graph/`)
    ///   - session blobs (`.../sessions/`)
    ///   - app tokens (`.../tokens/`)
    ///   - report artifacts (`.../report/`)
    ///   - editor recovery records (`.../editor-sessions/`) for Everything
    ///
    /// `ResetMode::Everything` additionally drops the registry
    /// entry so the next `open_workspace` treats this path as fresh.
    ///
    /// Preconditions:
    ///   - The caller MUST drop any open `Arc<Workspace>` for `root`
    ///     before calling. We acquire the writer lock briefly to
    ///     verify exclusive access; a FOREIGN process holding it fails
    ///     with `ChanError::WorkspaceLocked`, while this process's own
    ///     lock (a handle we didn't drop) fails with
    ///     `ChanError::WorkspaceAlreadyOpen`.
    ///   - On Unix this is mostly defense-in-depth (open files
    ///     survive unlink). On Windows the lock check is load-
    ///     bearing because removing files-in-use fails.
    ///
    /// Idempotent: calling on a never-opened workspace (no state dirs
    /// on disk) returns `removed_entries = 0` without erroring.
    /// Re-creation of the skeleton happens lazily on the next
    /// `open_workspace` + first `index()` / `graph()` access.
    pub fn reset_workspace(&self, root: &Path, mode: ResetMode) -> Result<ResetReport> {
        self.reset_workspace_with(root, mode, &crate::progress::NoProgress)
    }

    /// `reset_workspace` plus a `ProgressCallback`. Fires one
    /// `ProgressStage::Reset` event per subsystem as it is wiped, so a UI can
    /// surface "wiping `<subsystem>`..." without instrumenting each caller.
    /// Everything adds editor sessions to the five State subsystems.
    /// The label carries the subsystem name; `current` /
    /// `total` count through the fixed subsystem list.
    pub fn reset_workspace_with(
        &self,
        root: &Path,
        mode: ResetMode,
        progress: &dyn crate::progress::ProgressCallback,
    ) -> Result<ResetReport> {
        // A buggy caller might hold a Workspace and call reset_workspace
        // from another thread, expecting the flock to serialize.
        self.refuse_if_live(root)?;
        // Metadata identity comes from the registry's metadata key,
        // not the current filesystem path. An unregistered root has
        // no key in the registry, so there is nothing for this
        // Library to wipe.
        let found = self.match_root(root);
        let Some((stored, metadata_key)) = self.matched_row(&found) else {
            return Ok(ResetReport { removed_entries: 0 });
        };
        // A reset that drops the row holds it as an unregister does. One
        // that keeps the row only stands aside for an operation that holds
        // it: a registration beside it touches a row that stays.
        let _claim = match mode {
            ResetMode::Everything => match self.claim_stored_row(&stored, Some(&metadata_key))? {
                Some(claim) => Some(claim),
                None => return Ok(ResetReport { removed_entries: 0 }),
            },
            ResetMode::State => {
                if self.claimed(Some(&metadata_key), std::slice::from_ref(&stored)) {
                    return Err(ChanError::WorkspaceAlreadyOpen);
                }
                None
            }
        };
        let wipe = match mode {
            ResetMode::State => Wipe::State,
            ResetMode::Everything => Wipe::Everything,
        };
        self.reset_row(
            root,
            &stored,
            &metadata_key,
            wipe,
            progress,
            &settle_nothing,
        )
    }

    /// The root the row `found` names stores and its metadata key, read from
    /// the rows as they are now. `None` when no row matches.
    fn matched_row(&self, found: &RootMatch) -> Option<(PathBuf, String)> {
        self.inner
            .registry
            .lock()
            .unwrap()
            .find_matched(found)
            .map(|row| (row.root_path.clone(), row.metadata_key.clone()))
    }

    /// Wipe the state stored under `metadata_key`, the key of the row that
    /// stores `stored`, and for a [`Wipe::Everything`] or a [`Wipe::Forget`]
    /// drop that row. The removal names the row by both, as the registry
    /// holds it then, and looks nothing up, so a reset looks its root up in
    /// the registry once. A row registered since that lookup for the same
    /// directory has state of its own, which this call did not wipe, and
    /// keeps its registration.
    fn reset_row(
        &self,
        root: &Path,
        stored: &Path,
        metadata_key: &str,
        wipe: Wipe,
        progress: &dyn crate::progress::ProgressCallback,
        settle: SettleRecords<'_>,
    ) -> Result<ResetReport> {
        let (_lock, removed) =
            self.wipe_row_state(metadata_key, stored, root, wipe, progress, settle)?;
        // Hold the writer lock across the registry update so a
        // concurrent open_workspace cannot lazily recreate the state we
        // just wiped, lazily commit a half-formed index/graph dir,
        // and then notice its registry entry has been dropped. The
        // registry mutex composes cleanly here: it's a lock we own,
        // the flock is process-wide, and no path acquires them in
        // the opposite order. _lock is dropped at the end of the
        // function after the registry write completes.
        if matches!(wipe, Wipe::Everything | Wipe::Forget(_)) {
            let mut reg = self.inner.registry.lock().unwrap();
            if reg.remove_stored(stored, metadata_key) {
                reg.save_to(&self.inner.config_path)?;
            }
        }
        Ok(ResetReport {
            removed_entries: removed,
        })
    }

    /// Wipe the chan-managed state stored under `metadata_key`: the index,
    /// graph, session blobs, app tokens and report, plus editor recovery
    /// records, live drafts and draft trash on a [`Wipe::Everything`] and a
    /// [`Wipe::Forget`]. Fire one `ProgressStage::Reset` event per subsystem
    /// as it goes. Takes the workspace's writer lock first, with `holder` as
    /// the root its record names, and returns it with the count of entries
    /// removed, so the caller holds it across its registry update.
    ///
    /// Every removal of a row's recovery records and drafts comes here: a
    /// forget's unregister, by any route, and an Everything reset. Under the
    /// writer lock, before settlement or any removal, [`refuse_over_moves`]
    /// checks the move records against the registered root `stored`, even
    /// on a discard. Before anything is wiped, an Everything reset and a
    /// forget that does not discard the text refuse while the row's recovery
    /// store holds a record or a part of it cannot be read, and while the
    /// row's drafts directory holds a draft that holds text or cannot be
    /// read
    /// ([`refuse_over_unsaved_text`](crate::sidecar_store::refuse_over_unsaved_text)),
    /// so a record or a draft written by any process that held the workspace
    /// before this lock was taken, a mounted workspace's own close included,
    /// is seen. A forget's guard looks once `settle` has swept, under the
    /// same lock, the records an older release left that hold nothing a
    /// file lacks.
    fn wipe_row_state(
        &self,
        metadata_key: &str,
        stored: &Path,
        holder: &Path,
        wipe: Wipe,
        progress: &dyn crate::progress::ProgressCallback,
        settle: SettleRecords<'_>,
    ) -> Result<(WorkspaceLock, usize)> {
        use crate::progress::{ProgressEvent, ProgressStage};
        let workspace_paths =
            paths::workspace_paths_for_metadata_key_in(&self.inner.chan_home, metadata_key);
        #[cfg(test)]
        before_wipe_lock();
        let lock = WorkspaceLock::acquire(&workspace_paths.lock, holder)?;
        if wipe != Wipe::State {
            refuse_over_moves(&workspace_paths.editor_sessions, stored, wipe)?;
        }
        match wipe {
            Wipe::State | Wipe::Forget(UnsavedText::Discard) => {}
            Wipe::Everything => crate::sidecar_store::refuse_over_unsaved_text(
                &workspace_paths.editor_sessions,
                Some(&workspace_paths.drafts),
            )?,
            Wipe::Forget(UnsavedText::Refuse) => {
                if let Ok(Some(store)) =
                    crate::SidecarStore::open_existing(workspace_paths.editor_sessions.clone())
                {
                    settle(&store);
                }
                crate::sidecar_store::refuse_over_unsaved_text(
                    &workspace_paths.editor_sessions,
                    Some(&workspace_paths.drafts),
                )?
            }
        }
        let mut removed = 0;
        let report_dir = workspace_paths
            .report
            .parent()
            .expect("report path has parent");
        let subsystems: [(&str, &Path); 9] = [
            ("index", &workspace_paths.index),
            ("graph", &workspace_paths.graph_dir),
            ("sessions", &workspace_paths.sessions),
            ("tokens", &workspace_paths.tokens),
            ("report", report_dir),
            ("editor-sessions", &workspace_paths.editor_sessions),
            ("Drafts", &workspace_paths.drafts),
            ("drafts-trash", &workspace_paths.drafts_trash),
            ("drafts-staging", &workspace_paths.drafts_staging),
        ];
        let subsystems = if matches!(wipe, Wipe::Everything | Wipe::Forget(_)) {
            &subsystems[..]
        } else {
            &subsystems[..5]
        };
        let total = subsystems.len() as u64;
        for (idx, (name, dir)) in subsystems.iter().enumerate() {
            progress.on_progress(ProgressEvent {
                stage: ProgressStage::Reset,
                current: idx as u64,
                total,
                label: Some((*name).to_string()),
                eta_secs: None,
            });
            removed += wipe_dir(dir)?;
        }
        Ok((lock, removed))
    }

    /// Record an `mv` of a registered workspace's directory. Preserves
    /// the workspace's `metadata_key` and therefore all metadata state,
    /// only rewriting the `root_path` field on the registry row.
    ///
    /// Refuses if:
    ///   - `old` is not registered (`Ok(false)`),
    ///   - `new` does not exist on disk (`WorkspaceRootMissing`),
    ///   - `new` is already registered to a different metadata key
    ///     (`WorkspaceAlreadyRegistered`), since collapsing two
    ///     registry rows onto one path would orphan one workspace's
    ///     metadata under a key the registry no longer references.
    ///   - any `Arc<Workspace>` for `old` is still alive
    ///     (`WorkspaceAlreadyOpen`), since the live workspace is caching
    ///     `entry.root_path` and would silently disagree with the
    ///     registry after the move.
    ///
    /// The caller is responsible for actually moving the directory
    /// on disk (`std::fs::rename(old, new)` or an `mv` from the
    /// shell). This call only updates the registry.
    pub fn move_workspace(&self, old: &Path, new: &Path) -> Result<bool> {
        if !new.exists() {
            return Err(ChanError::WorkspaceRootMissing(new.to_path_buf()));
        }
        self.refuse_if_live(old)?;
        let old_found = self.match_root(old);
        let new_found = self.match_root(new);
        let mut reg = self.inner.registry.lock().unwrap();
        let Some(old_entry) = reg.find_matched(&old_found) else {
            return Ok(false);
        };
        // Neither a row an operation holds nor a path it holds is moved or
        // moved onto.
        if self.claimed(
            Some(&old_entry.metadata_key),
            &[
                old_entry.root_path.clone(),
                new_found.canonical().to_path_buf(),
            ],
        ) {
            return Err(ChanError::WorkspaceAlreadyOpen);
        }
        let old_metadata_key = old_entry.metadata_key.clone();
        if let Some(existing) = reg.find_matched(&new_found) {
            if existing.metadata_key != old_metadata_key {
                return Err(ChanError::WorkspaceAlreadyRegistered(new.to_path_buf()));
            }
            // Same metadata key means `new` is already an alias for
            // this workspace, e.g. an idempotent retry after a partial
            // move. Drop through to set_path.
        }
        let ok = reg.set_path_matched(&old_found, new_found.canonical().to_path_buf());
        if ok {
            reg.save_to(&self.inner.config_path)?;
        }
        Ok(ok)
    }

    /// Per-workspace paths for a registered root. `None` when the
    /// workspace isn't registered, so no metadata identity can resolve.
    /// Use this rather than `paths::workspace_paths_for_metadata_key`
    /// directly so the registry stays the only source of truth for
    /// "which metadata key is this path."
    pub fn workspace_paths_for(&self, root: &Path) -> Option<paths::WorkspacePaths> {
        let found = self.match_root(root);
        let reg = self.inner.registry.lock().unwrap();
        let entry = reg.find_matched(&found)?;
        Some(paths::workspace_paths_for_metadata_key_in(
            &self.inner.chan_home,
            &entry.metadata_key,
        ))
    }

    /// Per-workspace paths for a registry row, from the metadata key it
    /// stores, touching no filesystem: a caller holding the row, such as a
    /// listing, needs no lookup that would resolve the workspace's root.
    pub fn workspace_paths_for_row(&self, row: &KnownWorkspace) -> paths::WorkspacePaths {
        paths::workspace_paths_for_metadata_key_in(&self.inner.chan_home, &row.metadata_key)
    }

    /// Match `root` against the registry without holding its mutex across
    /// any filesystem call: `root` is canonicalized, the rows a stale cache
    /// could hide it behind are copied out under the mutex, and those roots
    /// are re-resolved, each within a bounded wait, after it is released. The
    /// caller takes the mutex again and applies the match, which re-checks
    /// it against the rows as they are then. The other rows are re-resolved
    /// only when no row's cached canonical path is `root`'s, a removal
    /// included, so removing a workspace whose row matches waits on no other
    /// workspace's filesystem, one of which may have stalled.
    fn match_root(&self, root: &Path) -> RootMatch {
        let canonical = canonical_form(root);
        let candidates = self
            .inner
            .registry
            .lock()
            .unwrap()
            .alias_candidates(&canonical, false);
        RootMatch::resolve(canonical, &candidates)
    }

    /// [`match_root`](Self::match_root) for a registration, which alone asks
    /// again the roots that had not answered when the row it lands on was
    /// appended. While one of them still does not answer, each registration
    /// of that directory waits the probe's budget for it.
    fn match_registration(&self, root: &Path) -> RootMatch {
        let canonical = canonical_form(root);
        let candidates = self
            .inner
            .registry
            .lock()
            .unwrap()
            .registration_candidates(&canonical);
        RootMatch::resolve(canonical, &candidates)
    }

    /// Clean the metadata directories whose key no row of the registry
    /// holds. Under each such key of the Library's own `workspaces`
    /// directory it removes the regenerable children a state reset removes
    /// (`index`, `graph`, `sessions`, `tokens`, `report`) and
    /// `drafts-staging`, each with everything inside, and nothing else: the
    /// key's own directory, its `locks`, its trash and every name not
    /// listed here stay. An unregister that left state behind and a
    /// hand-edited registry are what leave such keys.
    ///
    /// A key is cleaned only when all of this holds, and otherwise nothing
    /// of it is removed:
    ///
    /// - Its name holds a real directory, and so does `locks` inside it
    ///   where that exists, and the lock's admission file and lock file,
    ///   where they exist in `locks`, are each a regular file with no
    ///   second name. A link at any of those names is not followed, the
    ///   lock's record file is replaced whatever its name holds, and
    ///   nothing outside the key is created, written or truncated: the
    ///   lock is taken through a handle of the key's directory.
    /// - Its writer lock is free, and is taken with the key's directory
    ///   recorded as the holder. An open workspace, a reset and an
    ///   unregister hold that lock, so a key in use is skipped. The lock
    ///   is tried once: one that is held, for however short a moment,
    ///   skips the key.
    /// - Under the lock, the name still holds the directory the sweep
    ///   opened, `locks` in it still holds the directory the lock was
    ///   taken in, the lock file there is still the file locked, and the
    ///   registry, read again, still has no row for the key.
    /// - None of `editor-sessions`, `Drafts` and `drafts-trash` is there,
    ///   each of which holds text that may be in no file. An entry at one
    ///   of those names keeps the whole key, and so does a look at one that
    ///   fails with anything but "not found".
    ///
    /// The report counts removals only ([`SweepReport`]): a key is listed
    /// where a child directory was removed, an empty one included, and a
    /// child that is missing, or is not a real directory and so is left
    /// where it is, counts as nothing. A second sweep with nothing left to
    /// remove lists no key and counts no entry.
    ///
    /// Side effects besides the removals: the lock try creates `locks` and
    /// its lock files in a key that is a real directory and lacked them, a
    /// key the sweep then keeps included. For every key whose lock it
    /// takes, a key it then keeps included, the lock's holder record is
    /// written into `locks` and synced, the record's file and then that
    /// directory, and removed again when the key is done. While the sweep
    /// holds a key's lock, an open of a workspace registered on that key
    /// in that moment is refused with [`ChanError::WorkspaceLocked`]; it
    /// finds the same lock file free once the sweep has moved on. The
    /// removals are not synced: what is removed can be rebuilt.
    ///
    /// Every look, the lock and every removal go through a handle of the
    /// key's directory and follow no link. A removal that fails is the
    /// sweep's error, and children removed before it stay removed. The call
    /// blocks for the removals, for the write and the two syncs of each
    /// holder record, and for 200 ms more on a child that another writer
    /// keeps filling.
    ///
    /// The registry read is this process's copy. A workspace another
    /// process registers and opens on the key holds the lock; one it
    /// registers and has not opened yet is not seen, and can lose the
    /// regenerable directories its registration made, which its open makes
    /// again.
    pub fn sweep_orphans(&self) -> Result<SweepReport> {
        let known = || -> std::collections::HashSet<String> {
            self.inner
                .registry
                .lock()
                .unwrap()
                .workspaces
                .iter()
                .map(|d| d.metadata_key.clone())
                .collect()
        };
        sweep_orphans_in(
            &paths::workspace_subsystem_dirs_in(&self.inner.chan_home),
            &known,
        )
    }
}

/// The sweep behind [`Library::sweep_orphans`], over the metadata parents
/// `parents`, with `known` answering the registry's metadata keys as they
/// are each time it is called: once per parent to pick the keys no row
/// holds, and once more per such key under that key's writer lock. Both are
/// arguments so that a test can drive the sweep against a directory of its
/// own.
///
/// A parent that does not exist holds nothing to sweep. The sweep holds no
/// mutex of its own. Its second call of `known` is made with the key's
/// writer lock held, so a `known` that takes the registry's mutex takes the
/// two in the order a reset and an unregister do.
fn sweep_orphans_in(
    parents: &[PathBuf],
    known: &dyn Fn() -> std::collections::HashSet<String>,
) -> Result<SweepReport> {
    use std::io::ErrorKind;

    let mut removed_metadata_keys: Vec<String> = Vec::new();
    let mut removed_entries: usize = 0;
    for parent in parents {
        let read = match std::fs::read_dir(parent) {
            Ok(r) => r,
            // Not yet created on a fresh install; nothing to sweep.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(ChanError::io_with_context(e, format!("read {parent:?}"))),
        };
        // Every key is looked at and opened from this handle by its one
        // name, so no link is followed on the way to it.
        let workspaces =
            match cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority()) {
                Ok(dir) => dir,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(ChanError::io_with_context(e, format!("open {parent:?}"))),
            };
        let registered = known();
        for entry in read.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if registered.contains(name_str) {
                continue;
            }
            let path = entry.path();
            // The key must be a real directory, and is opened as that same
            // directory: a link at its name would lead the lock's own
            // directory creation, and every removal, somewhere else.
            let Ok(Some(node)) = file_identity::dir_at(&workspaces, &name) else {
                continue;
            };
            let Ok(Some(key_dir)) = file_identity::open_dir_at(&workspaces, &name, node) else {
                continue;
            };
            if move_point!(&path, "", SweepBeforeLock).is_err() {
                continue;
            }
            // Held by an open workspace or a wipe, or not to be had: the
            // key is somebody's, or nothing about it is known. The lock is
            // taken through the key's handle, in the directory opened: a
            // link put at a name inside the key leads it nowhere else.
            let Ok(lock) = WorkspaceLock::acquire_in(&key_dir, &path) else {
                continue;
            };
            // The directory opened may have left the key's name since, and
            // the lock's directory or file its name in the key. The lock
            // covers what is removed below only while each name still
            // holds what the lock was taken in: an open of a workspace on
            // the key takes the lock by those names.
            let in_place = matches!(
                file_identity::dir_at(&workspaces, &name),
                Ok(Some(now)) if now == node
            );
            if !in_place || !lock.held_in(&key_dir) {
                continue;
            }
            // A row added since the keys were picked makes this a
            // workspace's key. Asked under the lock, which an open of that
            // workspace would hold: none is running on the key.
            if known().contains(name_str) {
                continue;
            }
            let mut unsaved = false;
            for child in ["editor-sessions", "Drafts", "drafts-trash"] {
                let looked = move_point!(&path, child, SweepLook)
                    .and_then(|()| key_dir.symlink_metadata(child));
                unsaved = match looked {
                    Ok(_) => true,
                    Err(e) if e.kind() == ErrorKind::NotFound => false,
                    Err(error) => {
                        // A look that failed did not show the name absent.
                        tracing::warn!(
                            path = %path.display(),
                            child,
                            %error,
                            "an orphaned key's unsaved state could not be looked at"
                        );
                        true
                    }
                };
                if unsaved {
                    break;
                }
            }
            if unsaved {
                tracing::warn!(path = %path.display(), "preserving orphaned unsaved workspace state");
                continue;
            }
            let mut cleaned = false;
            for child in [
                "index",
                "graph",
                "sessions",
                "tokens",
                "report",
                "drafts-staging",
            ] {
                if let Wiped::Removed { entries } = wipe_child(&path, &key_dir, child)? {
                    cleaned = true;
                    removed_entries += entries;
                }
            }
            if cleaned {
                removed_metadata_keys.push(name_str.to_string());
            }
        }
    }
    removed_metadata_keys.sort();
    removed_metadata_keys.dedup();
    Ok(SweepReport {
        removed_metadata_keys,
        removed_entries,
    })
}

/// What became of one named child of a metadata key ([`wipe_child`]).
enum Wiped {
    /// Nothing was removed: the name held nothing, or held something that
    /// is not a real directory, which stays where it is.
    Missing,
    /// The child directory was removed. `entries` is what it held, files
    /// and subdirectories at every depth, itself not counted: zero for a
    /// child that was empty.
    Removed { entries: usize },
}

/// Remove the directory `child` names in a metadata key, `key` being a
/// handle of the key's directory and `path` its path, and say whether one
/// was removed ([`Wiped`]): a directory removed empty and a name that held
/// none are different answers.
///
/// The child is looked at, opened, counted and removed through `key` and
/// no link is followed: a link or a file at the name is not removed, and a
/// link inside the child counts as one entry and is removed as the link it
/// is. A child that will not empty, because another writer is still
/// filling it, is tried again as [`wipe_dir`] tries. A child gone by the
/// time of its removal was not removed here. Any other failure is an error
/// that names the child. The caller holds the key's writer lock.
fn wipe_child(path: &Path, key: &cap_std::fs::Dir, child: &str) -> Result<Wiped> {
    use std::io::ErrorKind;

    /// The entries under `dir` at every depth, no link followed.
    fn count(dir: &cap_std::fs::Dir) -> std::io::Result<usize> {
        let mut entries = 0;
        for entry in dir.entries()? {
            let name = entry?.file_name();
            entries += 1;
            // Only a real directory is gone into, and one that left since
            // it was listed holds nothing to count.
            let node = match file_identity::dir_at(dir, &name) {
                Ok(Some(node)) => node,
                Ok(None) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if let Some(below) = file_identity::open_dir_at(dir, &name, node)? {
                entries += count(&below)?;
            }
        }
        Ok(entries)
    }

    let name = OsStr::new(child);
    let failed = |what: &str, error: std::io::Error| {
        ChanError::io_with_context(error, format!("{what} {:?}", path.join(child)))
    };
    let node = match file_identity::dir_at(key, name) {
        Ok(Some(node)) => node,
        Ok(None) => return Ok(Wiped::Missing),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Wiped::Missing),
        Err(e) => return Err(failed("look at", e)),
    };
    // The child's own handle is closed again before the removal, which an
    // open handle of the directory refuses on Windows.
    let entries = match file_identity::open_dir_at(key, name, node) {
        Ok(Some(dir)) => count(&dir).map_err(|e| failed("count the entries of", e))?,
        Ok(None) => return Ok(Wiped::Missing),
        Err(e) => return Err(failed("open", e)),
    };
    let mut attempt = 0u32;
    loop {
        let removed =
            move_point!(path, child, SweepChildRemove).and_then(|()| key.remove_dir_all(child));
        match removed {
            Ok(()) => return Ok(Wiped::Removed { entries }),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Wiped::Missing),
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(failed("remove", e)),
        }
    }
}

/// Canonical-form key for the live-workspaces map. Falls back to the
/// input path when the filesystem can't canonicalize (workspace root
/// missing or asleep), so the map still tracks "this exact request
/// path" through the rest of the operation.
fn canonical_key(root: &Path) -> PathBuf {
    paths::canonicalize_normalized(root)
}

/// Drop dead entries from the live-workspaces map. A `Weak<Workspace>`
/// whose Arc has been dropped will fail to upgrade; we remove it
/// so the map's footprint stays bounded by the actually-open
/// workspaces, not by every workspace ever opened in the process.
fn gc_dead_entries(map: &mut HashMap<PathBuf, Weak<Workspace>>) {
    map.retain(|_, w| w.strong_count() > 0);
}

/// Recursively delete `dir`, by its path, and return the number of
/// entries (files + subdirectories, not counting `dir` itself) that were
/// inside it: the remover of a registry row's state, under that row's
/// writer lock. The count does not tell a directory removed empty from one
/// that was missing, each of which contributes 0; the orphan sweep, which
/// reports the difference, removes through [`wipe_child`]. Tolerates a
/// race where the directory disappears between the walk and the remove (a
/// concurrent workspace teardown, an external tool) by treating NotFound
/// on remove as zero-impact rather than an error.
fn wipe_dir(dir: &Path) -> Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let count = walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .count();
    // A workspace teardown (forget / unregister) can run while a background
    // indexer reindex is still finishing. That reindex writes to the index dir
    // on a `spawn_blocking` task the teardown cancels but cannot abort
    // mid-write, so it can land a last file between the walk above and the
    // remove below, losing the race to ENOTEMPTY. The cancelled reindex stops
    // within a few ms once it next checks its cancel flag, so retry the remove
    // on a non-empty dir with a short bounded backoff before surfacing it.
    let mut attempt = 0u32;
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(count),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::LOCK_DIR;
    use crate::move_hooks::{self, Point};
    use tempfile::TempDir;

    fn lib() -> (Library, TempDir, TempDir) {
        let cfg = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        (lib, cfg, workspace)
    }

    #[test]
    fn register_then_list() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let workspaces = lib.list_workspaces();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(
            workspaces[0].root_path,
            workspace.path().canonicalize().unwrap()
        );
        assert_eq!(
            workspaces[0].metadata_key,
            paths::metadata_key_for_root(workspace.path())
        );
        assert!(lib
            .workspace_paths_for(workspace.path())
            .unwrap()
            .root
            .is_dir());
    }

    #[test]
    fn open_at_keeps_workspace_metadata_beside_the_injected_config() {
        let cfg = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let entry = lib.register_workspace(workspace.path()).unwrap();

        let expected_root = cfg.path().join("workspaces").join(&entry.metadata_key);
        let paths = lib.workspace_paths_for(workspace.path()).unwrap();
        assert_eq!(paths.root, expected_root);
        assert!(paths.sessions.is_dir());

        let opened = lib.open_workspace(workspace.path()).unwrap();
        assert_eq!(opened.paths().root, expected_root);
    }

    #[test]
    fn reload_registry_picks_up_external_workspace_add() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        let workspace = TempDir::new().unwrap();
        let lib = Library::open_at(config_path.clone()).unwrap();
        let other = Library::open_at(config_path).unwrap();

        other.register_workspace(workspace.path()).unwrap();
        assert!(lib.list_workspaces().is_empty());

        lib.reload_registry().unwrap();
        let workspaces = lib.list_workspaces();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(
            workspaces[0].root_path,
            workspace.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn reload_registry_refreshes_config_derived_fields() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(
            &config_path,
            "index_excluded_dirs = [\"node_modules\"]\nworkspaces = []\n",
        )
        .unwrap();
        let lib = Library::open_at(config_path.clone()).unwrap();
        assert!(lib.walk_filter().is_excluded("node_modules"));
        assert!(!lib.walk_filter().is_excluded("dist"));

        std::fs::write(
            &config_path,
            "index_excluded_dirs = [\"dist\"]\nworkspaces = []\n",
        )
        .unwrap();
        lib.reload_registry().unwrap();

        assert!(!lib.walk_filter().is_excluded("node_modules"));
        assert!(lib.walk_filter().is_excluded("dist"));
    }

    #[test]
    fn read_only_open_preserves_the_registry() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let body = "workspaces = []\n";
        std::fs::write(&path, body).unwrap();
        let lib = Library::open_at_read_only(path.clone()).unwrap();
        assert_eq!(lib.chan_home(), tmp.path());
        assert!(lib.list_workspaces().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        Library::open_at(path.clone()).unwrap();
        assert_ne!(std::fs::read_to_string(path).unwrap(), body);
    }

    #[test]
    fn open_at_upgrades_a_stock_default_exclusion_list() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        // The exact pre-v0.76.0 default set, as materialized into an
        // existing config.toml by an older chan.
        std::fs::write(
            &config_path,
            "index_excluded_dirs = [\".git\", \".hg\", \".svn\", \"node_modules\", \"target\", \"__pycache__\", \".venv\", \"venv\", \".tox\", \".pytest_cache\", \".mypy_cache\", \".ruff_cache\", \".cache\", \"dist\", \"build\"]\nworkspaces = []\n",
        )
        .unwrap();
        let lib = Library::open_at(config_path.clone()).unwrap();
        // The build-system output trees joined the default set...
        for name in ["buck-out", ".buckos", "distfiles", "prebuilt", "vendor"] {
            assert!(
                lib.walk_filter().is_excluded(name),
                "stock default must pick up {name}"
            );
        }
        // ...and the upgrade is persisted back to the file.
        let raw = std::fs::read_to_string(&config_path).unwrap();
        assert!(raw.contains("buck-out"), "upgrade persisted: {raw}");
    }

    #[test]
    fn open_at_leaves_a_customized_exclusion_list_alone() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        // Adding buck-out makes this a customized exclusion list, so migration
        // must leave it intact.
        std::fs::write(
            &config_path,
            "index_excluded_dirs = [\".git\", \".hg\", \".svn\", \"node_modules\", \"target\", \"__pycache__\", \".venv\", \"venv\", \".tox\", \".pytest_cache\", \".mypy_cache\", \".ruff_cache\", \".cache\", \"dist\", \"build\", \"buck-out\"]\nworkspaces = []\n",
        )
        .unwrap();
        let lib = Library::open_at(config_path).unwrap();
        assert!(lib.walk_filter().is_excluded("buck-out"));
        assert!(
            !lib.walk_filter().is_excluded("distfiles"),
            "a customized list is the user's own; no silent union"
        );
    }

    #[test]
    fn open_at_leaves_an_empty_exclusion_list_alone() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(&config_path, "index_excluded_dirs = []\nworkspaces = []\n").unwrap();
        let lib = Library::open_at(config_path).unwrap();
        assert!(
            !lib.walk_filter().is_excluded("target"),
            "explicit empty is a user choice, not a stock default"
        );
    }

    #[test]
    fn register_missing_path_errors() {
        let (lib, _cfg, _workspace) = lib();
        let bogus = std::path::PathBuf::from("/nonexistent/path/to/nowhere/12345");
        let err = lib.register_workspace(&bogus).unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceRootMissing(_)));
    }

    #[test]
    fn unregister_returns_false_when_absent() {
        let (lib, _cfg, workspace) = lib();
        assert!(!lib
            .unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)
            .unwrap());
    }

    /// An unregister by row removes the row that stores the root it is
    /// given, and wipes that row's state, although the root now resolves to
    /// another registered workspace's folder, whose row and state it leaves.
    #[cfg(unix)]
    #[test]
    fn unregister_workspace_row_removes_the_row_that_stores_the_root() {
        use std::os::unix::fs::symlink;
        let (lib, _cfg, holder) = lib();
        std::fs::create_dir_all(holder.path().join("parent").join("ws")).unwrap();
        let first = lib
            .register_workspace(&holder.path().join("parent").join("ws"))
            .unwrap();
        let other_holder = TempDir::new().unwrap();
        std::fs::create_dir_all(other_holder.path().join("ws")).unwrap();
        let other = lib
            .register_workspace(&other_holder.path().join("ws"))
            .unwrap();
        populate_state(&lib, &first.root_path);
        populate_state(&lib, &other.root_path);
        let link = first.root_path.parent().unwrap();
        std::fs::rename(link, holder.path().join("moved")).unwrap();
        symlink(other_holder.path(), link).unwrap();
        assert_eq!(
            paths::canonicalize_normalized(&first.root_path),
            other.root_path,
            "fixture: the stored root does not resolve to the other workspace"
        );

        assert!(
            !lib.unregister_workspace_row(
                &other_holder.path().join("none"),
                &first.root_path,
                UnsavedText::Refuse,
                &settle_nothing
            )
            .unwrap(),
            "a root no row stores was unregistered"
        );
        assert!(lib
            .unregister_workspace_row(
                &first.root_path,
                &first.root_path,
                UnsavedText::Refuse,
                &settle_nothing
            )
            .unwrap());

        let keys: Vec<String> = lib
            .list_workspaces()
            .into_iter()
            .map(|row| row.metadata_key)
            .collect();
        assert_eq!(
            keys,
            vec![other.metadata_key.clone()],
            "the unregister removed another row or kept its own"
        );
        assert!(
            lib.workspace_paths_for_row(&other)
                .tokens
                .join("server.token")
                .exists(),
            "the unregister wiped another row's state"
        );
        assert!(
            !lib.workspace_paths_for_row(&first)
                .tokens
                .join("server.token")
                .exists(),
            "the unregister left its row's state"
        );
    }

    /// A live handle of a row refuses its unregister by row as already open,
    /// although the root the row stores resolves elsewhere now than where
    /// the handle opened it, which is the place its lock's record names.
    #[cfg(unix)]
    #[test]
    fn unregister_workspace_row_refuses_a_live_handle_of_its_row_as_already_open() {
        use std::os::unix::fs::symlink;
        let (lib, _cfg, holder) = lib();
        std::fs::create_dir_all(holder.path().join("parent").join("ws")).unwrap();
        let row = lib
            .register_workspace(&holder.path().join("parent").join("ws"))
            .unwrap();
        let _open = lib.open_workspace(&row.root_path).unwrap();
        let elsewhere = TempDir::new().unwrap();
        std::fs::create_dir_all(elsewhere.path().join("ws")).unwrap();
        let link = row.root_path.parent().unwrap();
        std::fs::rename(link, holder.path().join("moved")).unwrap();
        symlink(elsewhere.path(), link).unwrap();

        let err = lib
            .unregister_workspace_row(
                &row.root_path,
                &row.root_path,
                UnsavedText::Refuse,
                &settle_nothing,
            )
            .unwrap_err();

        assert!(
            matches!(err, ChanError::WorkspaceAlreadyOpen),
            "a live handle of the row did not refuse as already open: {err:?}"
        );
        assert_eq!(lib.list_workspaces().len(), 1, "the refused row went");
    }

    #[test]
    fn open_uses_default_index_excluded_dirs() {
        let (lib, _cfg, _workspace) = lib();
        let filter = lib.walk_filter();
        assert!(filter.is_excluded("node_modules"));
        assert!(filter.is_excluded("NODE_MODULES"));
        assert!(filter.is_excluded("target"));
        assert!(!filter.is_excluded("notes"));
    }

    #[test]
    fn transfer_cap_is_immutable_for_library_and_all_workspace_construction() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        let initial = 8 * 1024 * 1024;
        let reloaded = 16 * 1024 * 1024;
        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {initial}\n"),
        )
        .unwrap();
        let lib = Library::open_at(config_path.clone()).unwrap();
        assert_eq!(lib.transfer_max_bytes(), initial);

        let first_root = TempDir::new().unwrap();
        lib.register_workspace(first_root.path()).unwrap();
        let first = lib.open_workspace(first_root.path()).unwrap();
        assert_eq!(first.transfer_max_bytes(), initial);

        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {reloaded}\n"),
        )
        .unwrap();
        lib.reload_registry().unwrap();
        assert_eq!(
            lib.transfer_max_bytes(),
            initial,
            "a live Library keeps the cap derived when it opened"
        );

        let second_root = TempDir::new().unwrap();
        lib.register_workspace(second_root.path()).unwrap();
        let second = lib.open_workspace(second_root.path()).unwrap();
        assert_eq!(second.transfer_max_bytes(), initial);
    }

    #[test]
    fn open_workspace_ignores_legacy_drafts_dir_name() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(&config_path, "drafts_dir = \"Scratch\"\nworkspaces = []\n").unwrap();
        let lib = Library::open_at(config_path).unwrap();
        let workspace = TempDir::new().unwrap();
        lib.register_workspace(workspace.path()).unwrap();
        let ws = lib.open_workspace(workspace.path()).unwrap();
        assert_eq!(
            ws.drafts_dir(),
            ws.paths().root.canonicalize().unwrap().join("Drafts")
        );
        assert!(!workspace.path().join("Scratch").exists());
    }

    #[cfg(unix)]
    #[test]
    fn draft_store_alias_does_not_refuse_workspace_open() {
        use std::os::unix::fs::symlink;

        for leaf in ["Drafts", "drafts-trash", "drafts-staging"] {
            let (lib, _cfg, root) = lib();
            lib.register_workspace(root.path()).unwrap();
            let paths = paths_of(&lib, root.path());
            std::fs::create_dir_all(&paths.root).unwrap();
            let outside = TempDir::new().unwrap();
            symlink(outside.path(), paths.root.join(leaf)).unwrap();

            let workspace = lib
                .open_workspace(root.path())
                .expect("a refused draft store must not refuse the workspace");
            assert_eq!(workspace.root(), root.path().canonicalize().unwrap());
            let create = workspace.create_draft_dir("untitled").unwrap_err();
            assert!(create.to_string().contains("refusing an aliased store"));
            let preflight = workspace.draft_preflight().unwrap();
            assert_eq!(preflight.len(), 1);
            assert!(preflight[0].message.contains("refusing an aliased store"));
            assert!(!outside.path().join("untitled").exists());
        }
    }

    #[test]
    fn open_preserves_user_empty_index_excluded_dirs() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(&config_path, "index_excluded_dirs = []\nworkspaces = []\n").unwrap();

        let lib = Library::open_at(config_path).unwrap();
        let filter = lib.walk_filter();
        assert!(!filter.is_excluded("node_modules"));
    }

    #[test]
    fn open_persists_default_index_excluded_dirs_into_existing_config() {
        let cfg = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        std::fs::write(&config_path, "workspaces = []\n").unwrap();

        let lib = Library::open_at(config_path.clone()).unwrap();
        assert!(lib.walk_filter().is_excluded("node_modules"));
        let raw = std::fs::read_to_string(config_path).unwrap();
        assert!(raw.contains("index_excluded_dirs"));
        assert!(raw.contains("node_modules"));
    }

    #[test]
    fn walk_filter_excludes_dir_from_reindex() {
        // Library-set filter must reach the indexer: a `node_modules`
        // directory under the workspace should not show up in the search
        // index even when it contains markdown. The editor's file
        // tree still sees it (list_tree is unfiltered) so the user
        // can open files there on demand.
        use crate::SearchMode;
        let (lib, _cfg, workspace) = lib();
        lib.set_walk_filter(WalkFilter::new(["node_modules"]));
        lib.register_workspace(workspace.path()).unwrap();
        std::fs::create_dir_all(workspace.path().join("notes")).unwrap();
        std::fs::write(
            workspace.path().join("notes/a.md"),
            "# alpha\nfoo unique-keep-token bar\n",
        )
        .unwrap();
        std::fs::create_dir_all(workspace.path().join("node_modules/pkg")).unwrap();
        std::fs::write(
            workspace.path().join("node_modules/pkg/README.md"),
            "# junk\nbaz unique-skip-token qux\n",
        )
        .unwrap();
        let d = lib.open_workspace(workspace.path()).unwrap();
        d.reindex(None).unwrap();
        let opts = crate::workspace::SearchOpts {
            mode: SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        let kept = d.search("unique-keep-token", &opts).unwrap();
        assert_eq!(kept.hits.len(), 1, "kept file should be indexed");
        let skipped = d.search("unique-skip-token", &opts).unwrap();
        assert!(
            skipped.hits.is_empty(),
            "skipped file should not be indexed; got {:?}",
            skipped.hits
        );
        // list_tree must still surface the noise dir so the editor's
        // tree view doesn't lie about what's on disk.
        let entries = d.list_tree().unwrap();
        assert!(entries.iter().any(|e| e.path.starts_with("node_modules")));
    }

    #[test]
    fn open_unregistered_errors() {
        let (lib, _cfg, workspace) = lib();
        let err = lib.open_workspace(workspace.path()).unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceNotRegistered(_)));
    }

    /// Populate per-workspace state so we have something to wipe:
    /// reindex (creates index segments + graph DB), put a session
    /// blob, drop a fake token. Also writes a markdown file inside
    /// the workspace so the test can verify reset doesn't touch the
    /// user's notes.
    fn populate_state(lib: &Library, root: &Path) {
        populate_state_with(lib, root, |_| {});
    }

    fn populate_state_with(lib: &Library, root: &Path, opened: impl FnOnce(&Arc<Workspace>)) {
        let workspace = lib.open_workspace(root).unwrap();
        opened(&workspace);
        workspace.stop_open_recovery();
        workspace
            .write_text("notes/keep.md", "kept across reset")
            .unwrap();
        workspace.reindex(None).unwrap();
        workspace.put_session("win-1", b"layout").unwrap();
        let p = workspace.paths();
        std::fs::create_dir_all(&p.tokens).unwrap();
        std::fs::write(p.tokens.join("server.token"), b"deadbeef").unwrap();
    }

    #[test]
    fn populate_state_joins_startup_recovery_before_returning() {
        let (lib, _cfg, root) = lib();
        let row = lib.register_workspace(root.path()).unwrap();
        let paths = paths_of(&lib, root.path());
        std::fs::create_dir_all(&paths.graph_dir).unwrap();
        std::fs::write(paths.graph_dir.join("rebuild.inprogress"), b"").unwrap();
        let (reached, _release) = crate::workspace::arm_open_recovery_pause_for_test(row.root_path);
        let mut weak = None;
        populate_state_with(&lib, root.path(), |workspace| {
            reached
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("startup recovery did not reach the preclaim pause");
            assert_eq!(
                workspace.recovery_status().pending.unwrap().action,
                crate::workspace::RecoveryAction::FullRebuild
            );
            assert!(workspace.recovery_worker_running_for_test());
            weak = Some(Arc::downgrade(workspace));
        });

        let retained = weak.unwrap().upgrade();
        let worker_owns_handle = retained.is_some();
        if let Some(workspace) = retained {
            workspace.stop_open_recovery();
        }
        assert!(
            !worker_owns_handle,
            "populate_state returned while startup recovery still owned the handle"
        );

        let reopened = lib.open_workspace(root.path()).unwrap();
        reopened.stop_open_recovery();
        reopened.reindex(None).unwrap();
        assert!(reopened.recovery_status().is_ready());
        assert!(reopened
            .list_tree()
            .unwrap()
            .iter()
            .any(|entry| entry.path == "notes/keep.md"));
    }

    fn paths_of(lib: &Library, root: &Path) -> paths::WorkspacePaths {
        lib.workspace_paths_for(root)
            .expect("test helper expects a registered workspace")
    }

    fn seed_recovery_record(paths: &paths::WorkspacePaths) -> PathBuf {
        let record = paths.root.join("editor-sessions/v1/documents/a.md.json");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, b"recovery record").unwrap();
        record
    }

    #[test]
    fn workspace_paths_for_returns_none_for_unregistered_root() {
        let (lib, _cfg, workspace) = lib();
        assert!(lib.workspace_paths_for(workspace.path()).is_none());
        lib.register_workspace(workspace.path()).unwrap();
        assert!(lib.workspace_paths_for(workspace.path()).is_some());
    }

    #[test]
    fn move_workspace_preserves_metadata_key_and_metadata_dirs() {
        let (lib, _cfg, workspace_a) = lib();
        let workspace_b = TempDir::new().unwrap();
        lib.register_workspace(workspace_a.path()).unwrap();
        populate_state(&lib, workspace_a.path());

        let key_before = lib.list_workspaces()[0].metadata_key.clone();
        let pa = paths_of(&lib, workspace_a.path());
        assert!(pa.graph_db.exists());

        // Move the workspace's registry entry. The user is responsible
        // for the actual directory move; we simulate that by writing
        // notes into workspace_b after the registry update.
        assert!(lib
            .move_workspace(workspace_a.path(), workspace_b.path())
            .unwrap());

        // Registry now points at workspace_b with the same metadata key.
        // The metadata root on disk is untouched.
        let after = lib.list_workspaces();
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].metadata_key, key_before,
            "metadata key must survive a move"
        );
        assert_eq!(
            after[0].root_path,
            workspace_b.path().canonicalize().unwrap()
        );

        let pb = paths_of(&lib, workspace_b.path());
        assert_eq!(
            pb.graph_db, pa.graph_db,
            "metadata paths follow the metadata key"
        );
        assert!(pb.graph_db.exists(), "graph DB still present after move");
    }

    #[test]
    fn move_workspace_refuses_when_target_missing() {
        let (lib, _cfg, workspace_a) = lib();
        lib.register_workspace(workspace_a.path()).unwrap();
        let missing = std::path::PathBuf::from("/nonexistent/destination/12345");
        let err = lib
            .move_workspace(workspace_a.path(), &missing)
            .unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceRootMissing(_)));
    }

    #[test]
    fn move_workspace_refuses_when_target_is_another_registered_workspace() {
        let (lib, _cfg, workspace_a) = lib();
        let workspace_b = TempDir::new().unwrap();
        lib.register_workspace(workspace_a.path()).unwrap();
        lib.register_workspace(workspace_b.path()).unwrap();
        let err = lib
            .move_workspace(workspace_a.path(), workspace_b.path())
            .unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyRegistered(_)));
        // Both registry rows survive untouched.
        assert_eq!(lib.list_workspaces().len(), 2);
    }

    #[test]
    fn move_workspace_refuses_when_source_is_open() {
        let (lib, _cfg, workspace_a) = lib();
        let workspace_b = TempDir::new().unwrap();
        lib.register_workspace(workspace_a.path()).unwrap();
        let _open = lib.open_workspace(workspace_a.path()).unwrap();
        let err = lib
            .move_workspace(workspace_a.path(), workspace_b.path())
            .unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
    }

    #[test]
    fn move_workspace_returns_false_when_source_unregistered() {
        let (lib, _cfg, _workspace_a) = lib();
        let workspace_b = TempDir::new().unwrap();
        let missing = TempDir::new().unwrap();
        // Source is never registered; destination exists but is irrelevant.
        assert!(!lib
            .move_workspace(missing.path(), workspace_b.path())
            .unwrap());
    }

    #[test]
    fn sweep_orphans_uses_the_injected_library_home() {
        let cfg = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let known = lib.register_workspace(workspace.path()).unwrap();
        let parent = cfg.path().join("workspaces");
        let orphan_key = "-tmp-orphan-01234567";

        std::fs::write(parent.join(&known.metadata_key).join("keep"), b"keep").unwrap();
        std::fs::create_dir_all(parent.join(orphan_key).join("index")).unwrap();
        std::fs::write(parent.join(orphan_key).join("index").join("x"), b"x").unwrap();
        std::fs::write(parent.join(orphan_key).join("junk"), b"junk").unwrap();
        let file = parent.join("not-a-dir");
        std::fs::write(&file, b"keep").unwrap();

        let report = lib.sweep_orphans().unwrap();
        assert_eq!(report.removed_metadata_keys, vec![orphan_key.to_string()]);
        assert_eq!(
            report.removed_entries, 1,
            "the one file of the one child removed"
        );
        assert!(
            parent.join(&known.metadata_key).exists(),
            "known metadata root must survive"
        );
        assert!(
            !parent.join(orphan_key).join("index").exists(),
            "the orphan's index must be gone"
        );
        assert_eq!(
            std::fs::read(parent.join(orphan_key).join("junk")).ok(),
            Some(b"junk".to_vec()),
            "a file the sweep does not name must stay in the orphan's root"
        );
        assert!(file.exists(), "non-directory entry must survive");
    }

    #[test]
    fn sweep_orphans_preserves_keys_with_unsaved_sidecars() {
        let cfg = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let root = cfg.path().join("workspaces");
        let orphan = root.join("-retained-01234567");
        for name in ["editor-sessions", "Drafts", "drafts-trash"] {
            std::fs::create_dir_all(orphan.join(name)).unwrap();
            std::fs::write(orphan.join(name).join("keep"), name).unwrap();
        }

        let report = lib.sweep_orphans().unwrap();

        assert!(report.removed_metadata_keys.is_empty());
        for name in ["editor-sessions", "Drafts", "drafts-trash"] {
            assert_eq!(
                std::fs::read_to_string(orphan.join(name).join("keep")).unwrap(),
                name
            );
        }
    }

    #[test]
    fn sweep_orphans_in_handles_missing_parent_dirs() {
        // Parents that don't exist (fresh install, no workspaces ever
        // opened) must not error: the sweep simply skips them.
        use std::collections::HashSet;
        let root = TempDir::new().unwrap();
        let parents = vec![
            root.path().join("never-created"),
            root.path().join("also-not-here"),
        ];
        let report = sweep_orphans_in(&parents, &HashSet::new).unwrap();
        assert!(report.removed_metadata_keys.is_empty());
        assert_eq!(report.removed_entries, 0);
    }

    /// An open record of one file's move on ext4, its one source a dirty
    /// document: what a recovery store holds while that move is unfinished.
    const OPEN_MOVE: &str = r#"{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"}"#;

    /// The store-relative name the open record is kept under.
    const OPEN_MOVE_FILE: &str = "moves/000102030405060708090a0b0c0d0e0f.json";

    /// A done record: a folder's move, every document of it landed.
    const DONE_MOVE: &str = r#"{"format":1,"intent_id":"505152535455565758595a5b5c5d5e5f","order":"12","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":{"id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03","version":"7"}},{"path":"notes/c.md","epoch":"ffeeddccbbaa99887766554433221100","new_path":"archive/c.md","landed":{"id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690","version":null}}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"clean","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"},{"path":"notes/c.md","new_path":"archive/c.md","kind":"document","state":"dirty","dev":"2049","id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690"}],"files":[],"installed":true,"state":"Done","created_at":"1798400000000","completed_at":"1798400000500","sha256":"9a7e1ee5deb3f43a740609f17f539d88dbd10ecee794a3d8fe5fb975f23c0bb5"}"#;

    /// The store-relative name the done record is kept under.
    const DONE_MOVE_FILE: &str = "moves/505152535455565758595a5b5c5d5e5f.json";

    /// A metadata key no registry row holds.
    const ORPHAN: &str = "-tmp-orphan-01234567";

    /// A library on a home of its own, and that home's `workspaces`.
    fn sweep_home() -> (Library, TempDir, PathBuf) {
        let cfg = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let workspaces = cfg.path().join("workspaces");
        (lib, cfg, workspaces)
    }

    /// A workspace root no row holds yet, the metadata key a registration
    /// of it takes, and that key's directory under `workspaces`.
    fn unregistered(workspaces: &Path) -> (TempDir, String, PathBuf) {
        let root = TempDir::new().unwrap();
        let key = paths::metadata_key_for_root(root.path());
        let key_dir = workspaces.join(&key);
        (root, key, key_dir)
    }

    /// Put `bytes` at `path`, making the folders on the way.
    fn put(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// The names `dir` holds, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The paths of the entries in the metadata archive at `archive`.
    fn archive_entries(archive: &Path) -> Vec<String> {
        let file = std::fs::File::open(archive).unwrap();
        let decoder = zstd::stream::read::Decoder::new(std::io::BufReader::new(file)).unwrap();
        tar::Archive::new(decoder)
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// The file at `path` holds `bytes`.
    #[track_caller]
    fn assert_holds(path: &Path, bytes: &[u8], what: &str) {
        assert_eq!(
            std::fs::read(path).ok().as_deref(),
            Some(bytes),
            "{what}: {}",
            path.display()
        );
    }

    /// A sweep answered `keys` as the keys it removed a child of and
    /// `entries` as what those children held.
    #[track_caller]
    fn assert_swept(swept: &Result<SweepReport>, keys: &[&str], entries: usize, what: &str) {
        let answered = swept
            .as_ref()
            .map(|report| (report.removed_metadata_keys.clone(), report.removed_entries))
            .map_err(|error| error.to_string());
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        assert_eq!(answered, Ok((keys, entries)), "{what}");
    }

    const WIPE_SRC: &str = "d/a.md";
    const WIPE_DST: &str = "d/b.md";

    fn wipe_record(path: &str) -> Vec<u8> {
        format!(r#"{{"path":"{path}","text":"unsaved"}}"#).into_bytes()
    }

    /// The parent stops this move either with its last link at a private
    /// name or with both the old and new recovery pairs still present.
    fn interrupt_for_wipe(child: &crate::move_kill_tests::Child) -> ! {
        use crate::sidecar_store::Outcome;
        use crate::{MoveArm, MoveClass, MoveManifest, MovedPart, PartKind};
        use sha2::{Digest, Sha256};

        let library = Library::open_at(child.config().to_path_buf()).unwrap();
        let workspace = library.open_workspace(child.root()).unwrap();
        workspace.stop_open_recovery();
        let root = workspace.root().to_path_buf();
        let _volume = move_hooks::volume(&root);
        let _dispatch = move_hooks::observe(move |hit| {
            if hit.scope == root {
                match hit.point {
                    Point::Classified(arm) => println!("\ndispatch {arm:?}"),
                    Point::LegTaken(leg) => println!("\ndispatch {leg:?}"),
                    _ => {}
                }
            }
            Ok(())
        });
        let _armed = child.arm(&workspace);
        let mut manifest = MoveManifest::default();
        if child.scenario() == "pair" {
            let store = workspace.editor_sessions().unwrap();
            let image = |bytes: &[u8]| (Sha256::digest(bytes).into(), bytes.len() as u64);
            for (part, before, after, old_token) in [
                (
                    PartKind::Document,
                    wipe_record(WIPE_SRC),
                    wipe_record(WIPE_DST),
                    Some(serde_json::to_string(WIPE_SRC).unwrap()),
                ),
                (PartKind::Journal, whole_journal(), whole_journal(), None),
            ] {
                let name = crate::move_intent::part_rel(WIPE_SRC, part).unwrap();
                put(&store.root().join(name), &before);
                manifest.files.push(MovedPart {
                    path: WIPE_SRC.into(),
                    new_path: WIPE_DST.into(),
                    part,
                    before: image(&before),
                    after: image(&after),
                    old_token,
                });
            }
        }
        let class = MoveClass::classify(&workspace, WIPE_SRC, WIPE_DST).unwrap();
        let rename = workspace
            .plan_rename(WIPE_SRC, WIPE_DST, None, &|| false)
            .unwrap();
        let plan = workspace.plan_move(&class, &rename).unwrap();
        assert_eq!(plan.arm(), MoveArm::Stable);
        let evidence = plan.read_sources(&workspace, manifest).unwrap();
        let sealed = plan.seal(&workspace, evidence).unwrap();
        #[cfg(unix)]
        let _links = (child.scenario() == "detach").then(crate::no_replace::native_off::scope);
        let mut published = workspace.publish_move(sealed).unwrap();
        assert!(matches!(
            published.install_root(&workspace),
            Outcome::Done(())
        ));
        let mut parts = published.verified_parts(&workspace);
        while let Some(part) = parts.next_part() {
            assert!(matches!(parts.install(part.unwrap()), Outcome::Done(())));
        }
        panic!("the child passed its move interruption");
    }

    struct Interrupted {
        library: Library,
        root: PathBuf,
        store: PathBuf,
        open: crate::MoveIntent,
        _home: TempDir,
        _workspace: TempDir,
    }

    fn interrupted_move(test: &str, scenario: &str) -> Interrupted {
        use crate::move_kill_tests::{self, KillAt, Scope};

        let (library, home, workspace) = lib();
        let root = library
            .register_workspace(workspace.path())
            .unwrap()
            .root_path;
        put(&root.join(WIPE_SRC), b"the only copy");
        let store = paths_of(&library, &root).editor_sessions;
        let (scope, point, nth, leg) = match scenario {
            "detach" => (Scope::Tree, Point::DetachSync, 1, "Link"),
            "pair" => (Scope::Store, Point::PartInstalled, 2, "Native"),
            _ => unreachable!(),
        };
        let killed = move_kill_tests::kill(
            &move_kill_tests::test_path(module_path!(), test),
            scenario,
            &KillAt { scope, point, nth },
            &home.path().join("config.toml"),
            &root,
        );
        assert_eq!(killed.dispatch, ["Stable", leg]);
        let records = crate::SidecarStore::open_existing(store.clone())
            .unwrap()
            .unwrap();
        let mut scan = crate::move_intent::scan_in(&records);
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.opens.len(), 1);
        Interrupted {
            library,
            root,
            store,
            open: scan.opens.pop().unwrap(),
            _home: home,
            _workspace: workspace,
        }
    }

    #[cfg(unix)]
    #[test]
    fn offline_wipes_refuse_over_unresolved_moves() {
        use crate::sidecar_store::Outcome;
        use crate::{PendingCause, PrivateDebt, PrivateRole};
        use std::os::unix::fs::MetadataExt;

        if let Some(child) = crate::move_kill_tests::child() {
            interrupt_for_wipe(&child);
        }
        let f = interrupted_move("offline_wipes_refuse_over_unresolved_moves", "detach");
        let (library, root) = (&f.library, &f.root);
        let _volume = move_hooks::volume(root);
        let private = f.open.sealed(PrivateRole::PrivateLeaf).unwrap();
        let leaf = root.join(&private);
        let file = format!("moves/{}.json", f.open.intent_id());
        assert_eq!(std::fs::metadata(&leaf).unwrap().nlink(), 1);
        let holder = TempDir::new().unwrap();
        let no_settle = |_: &crate::SidecarStore| panic!("settlement reached a private name");
        let refused = |answer: Result<bool>, record: &str| {
            let Err(ChanError::UnsavedRecoveryText {
                records,
                unreadable,
                ..
            }) = &answer
            else {
                panic!("wipe over {record} answered {answer:?}");
            };
            assert!(records.iter().any(|path| path == record), "{answer:?}");
            assert!(
                unreadable.contains(&format!("{record}: {private}")),
                "{answer:?}"
            );
            assert!(f.store.join(record).is_file());
            assert_eq!(library.list_workspaces().len(), 1);
        };
        let all_refused = |record: &str| {
            for mode in [UnsavedText::Refuse, UnsavedText::Discard] {
                refused(library.unregister_workspace(root, mode, &no_settle), record);
                refused(
                    library.unregister_workspace_row(root, holder.path(), mode, &no_settle),
                    record,
                );
            }
            refused(
                library
                    .reset_workspace(root, ResetMode::Everything)
                    .map(|_| true),
                record,
            );
        };
        let log = move_hooks::log(&[root]);
        refused(
            library.unregister_workspace_row(root, holder.path(), UnsavedText::Discard, &no_settle),
            &file,
        );
        assert!(log
            .entries()
            .contains(&(Point::PrivateLook, private.clone())));
        drop(log);
        all_refused(&file);
        assert_holds(&leaf, b"the only copy", "the detached file");

        let folder = root.join("d");
        let saved = root.join("saved");
        std::fs::rename(&folder, &saved).unwrap();
        all_refused(&file);
        std::fs::create_dir(&folder).unwrap();
        all_refused(&file);
        {
            let workspace = library.open_workspace(root).unwrap();
            workspace.stop_open_recovery();
            for _ in 0..2 {
                let replay = workspace.replay_moves().unwrap();
                assert_eq!(replay.pending.len(), 1, "{replay:?}");
                let pending = &replay.pending[0];
                assert_eq!(pending.intent_id(), f.open.intent_id());
                assert_eq!(pending.cause(), PendingCause::OtherParent);
                assert_eq!(pending.private_name(), Some(private.as_str()));
                assert!(f.store.join(&file).is_file());
            }
        }
        assert_holds(
            &saved.join(leaf.file_name().unwrap()),
            b"the only copy",
            "the old parent",
        );
        std::fs::remove_dir(&folder).unwrap();
        std::fs::rename(&saved, &folder).unwrap();

        let rescued = root.join("rescued");
        std::fs::rename(&leaf, &rescued).unwrap();
        {
            let _fail = move_hooks::fail_at(root, &private, Point::PrivateLook, 1);
            refused(
                library.unregister_workspace(root, UnsavedText::Discard, &no_settle),
                &file,
            );
        }

        // Both private names read absent under the original parent.
        // The root alone is different.
        let old = holder.path().join("old");
        std::fs::rename(root, &old).unwrap();
        std::fs::create_dir(root).unwrap();
        std::fs::rename(old.join("d"), &folder).unwrap();
        all_refused(&file);
        assert_holds(&old.join("rescued"), b"the only copy", "the old root");
        std::fs::rename(&folder, old.join("d")).unwrap();
        std::fs::remove_dir(root).unwrap();
        std::fs::rename(&old, root).unwrap();
        std::fs::rename(&rescued, &leaf).unwrap();

        let held = {
            let workspace = library.open_workspace(root).unwrap();
            workspace.stop_open_recovery();
            let store = workspace.move_store().unwrap();
            let debt = PrivateDebt::unproved(private.clone(), PrivateRole::PrivateLeaf);
            let Outcome::Done(held) = store.hold(&f.open, &[], &[debt]) else {
                panic!("cannot record the private debt");
            };
            assert!(matches!(store.remove_open(&f.open), Outcome::Done(())));
            held
        };
        let envelope = format!("moves-held/{}.json", held.intent_id());
        all_refused(&envelope);
        assert_holds(&leaf, b"the only copy", "the held file");
        std::fs::rename(&leaf, &rescued).unwrap();
        all_refused(&envelope);

        // The envelope owes no private name once replay has cleared
        // the debt. The root still matters, the former parent does not.
        {
            let workspace = library.open_workspace(root).unwrap();
            workspace.stop_open_recovery();
            let store = workspace.move_store().unwrap();
            assert!(matches!(
                store.clear_private_debt(&held, &private),
                Outcome::Done(_)
            ));
        }
        std::fs::remove_dir(&folder).unwrap();
        {
            let _fail = move_hooks::fail_at(root, "", Point::DomainRead, 1);
            let answer = library.unregister_workspace(root, UnsavedText::Discard, &no_settle);
            assert!(
                matches!(&answer, Err(ChanError::UnsavedRecoveryText { records, .. }) if records.contains(&envelope)),
                "{answer:?}"
            );
        }
        assert!(library
            .unregister_workspace_row(root, holder.path(), UnsavedText::Discard, &no_settle)
            .unwrap());
        assert_holds(&rescued, b"the only copy", "the recovered file");
    }

    #[test]
    fn offline_settlement_never_runs_over_unresolved_move_evidence() {
        use std::sync::atomic::{AtomicBool, Ordering};

        if let Some(child) = crate::move_kill_tests::child() {
            interrupt_for_wipe(&child);
        }
        let f = interrupted_move(
            "offline_settlement_never_runs_over_unresolved_move_evidence",
            "pair",
        );
        let _volume = move_hooks::volume(&f.root);
        let file = format!("moves/{}.json", f.open.intent_id());
        let settled = AtomicBool::new(false);
        let settle = |_: &crate::SidecarStore| settled.store(true, Ordering::SeqCst);
        let forgot = |mode| f.library.unregister_workspace(&f.root, mode, &settle);
        let answer = forgot(UnsavedText::Refuse);
        assert!(
            matches!(&answer, Err(ChanError::UnsavedRecoveryText { records, .. }) if records.contains(&file)),
            "{answer:?}"
        );
        assert!(!settled.load(Ordering::SeqCst));
        for path in [WIPE_SRC, WIPE_DST] {
            let record = f.store.join(format!("v1/documents/{path}.json"));
            let journal = f.store.join(format!("v1/documents/{path}.journal"));
            assert_holds(&record, &wipe_record(path), "recovery record");
            assert_holds(&journal, &whole_journal(), "journal");
        }
        assert!(forgot(UnsavedText::Discard).unwrap());
        assert!(!settled.load(Ordering::SeqCst));
        assert!(!f.store.exists());

        let (library, _cfg, root) = lib();
        library.register_workspace(root.path()).unwrap();
        let store = paths_of(&library, root.path()).editor_sessions;
        let forget = |mode| library.unregister_workspace(root.path(), mode, &settle);
        let bad = store.join(OPEN_MOVE_FILE);
        put(&bad, b"unreadable move");
        for mode in [UnsavedText::Refuse, UnsavedText::Discard] {
            let answer = forget(mode);
            assert!(
                matches!(&answer, Err(ChanError::UnsavedRecoveryText { unreadable, .. }) if unreadable.as_slice() == [OPEN_MOVE_FILE]),
                "{answer:?}"
            );
            assert_holds(&bad, b"unreadable move", "malformed record");
            assert!(!settled.load(Ordering::SeqCst));
        }
        std::fs::remove_file(bad).unwrap();
        put(&store.join(DONE_MOVE_FILE), DONE_MOVE.as_bytes());
        assert!(forget(UnsavedText::Refuse).unwrap());
        assert!(settled.load(Ordering::SeqCst));
        assert!(!store.exists());
    }

    #[test]
    fn a_parked_store_entry_keeps_a_wipe_from_settling_records() {
        let (library, _cfg, root) = lib();
        library.register_workspace(root.path()).unwrap();
        let store = paths_of(&library, root.path()).editor_sessions;
        let dir = store.join("moves-tmp");
        let parked = "moves-tmp/alone";
        let no_settle = |_: &crate::SidecarStore| panic!("settled over a parked entry");
        let forget = |mode| library.unregister_workspace(root.path(), mode, &no_settle);
        put(&store.join(parked), b"draft");
        let refuses = |answer: Result<()>| {
            assert!(
                matches!(&answer, Err(ChanError::UnsavedRecoveryText { records, .. }) if records.as_slice() == [parked]),
                "{answer:?}"
            );
            assert_holds(&store.join(parked), b"draft", "parked entry");
        };
        refuses(crate::sidecar_store::refuse_over_unsaved_text(&store, None));
        refuses(forget(UnsavedText::Refuse).map(|_| ()));
        std::fs::remove_file(store.join(parked)).unwrap();
        crate::sidecar_store::refuse_over_unsaved_text(&store, None).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        put(&dir, b"not a directory");
        for mode in [UnsavedText::Refuse, UnsavedText::Discard] {
            let answer = forget(mode);
            assert!(
                matches!(&answer, Err(ChanError::UnsavedRecoveryText { unreadable, .. }) if unreadable.as_slice() == ["moves-tmp/"]),
                "{answer:?}"
            );
        }
        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir_all(store.join(parked)).unwrap();
        assert!(forget(UnsavedText::Discard).unwrap());
        assert!(!store.exists());
    }

    /// What an offline wipe, the metadata archive and the orphan sweep each
    /// do with a metadata key. A wipe and an archive treat a recovery store
    /// that holds move records as they treat one that holds a document's
    /// record. The sweep removes the regenerable children of a key no row
    /// holds and nothing else of it, under that key's writer lock and
    /// through a handle of its directory, keeps every key it cannot prove
    /// free of unsaved state, and reports removals alone.
    #[test]
    fn offline_wipes_keep_state_reset_set_aside_done_and_export() {
        wipes_and_archives_keep_a_store_that_holds_an_unfinished_move();
        a_sweep_removes_the_named_children_of_an_orphan_key_alone();
        a_sweep_tells_a_child_removed_empty_from_a_child_that_is_missing();
        #[cfg(unix)]
        a_sweep_follows_no_link_at_a_key_or_its_lock_directory();
        #[cfg(unix)]
        a_sweep_tries_no_lock_through_a_link_at_a_lock_file();
        a_sweep_keeps_a_key_with_unsaved_state_or_a_look_that_failed();
        a_sweep_tries_no_lock_of_a_registered_key();
        a_lock_is_held_only_in_the_directory_its_lock_file_is_in();
        #[cfg(unix)]
        a_lock_taken_through_a_keys_handle_makes_its_files_as_one_taken_by_path_does();
        a_sweep_skips_a_key_whose_admission_lock_is_held();
        a_sweep_skips_a_key_whose_lock_is_held();
        a_sweep_skips_a_key_registered_since_it_was_picked();
        #[cfg(unix)]
        a_sweep_skips_a_key_whose_lock_it_took_elsewhere();
        #[cfg(unix)]
        a_lock_file_that_changes_under_an_acquires_look_is_not_locked();
        an_open_beside_a_sweep_of_its_key_is_refused_until_the_sweep_ends();
        a_sweep_retries_a_child_that_will_not_empty_and_passes_one_gone();
    }

    fn wipes_and_archives_keep_a_store_that_holds_an_unfinished_move() {
        // A State reset wipes the regenerable state and keeps the store.
        let (library, _cfg, workspace) = lib();
        library.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&library, workspace.path());
        let open = paths.editor_sessions.join(OPEN_MOVE_FILE);
        put(&open, OPEN_MOVE.as_bytes());
        put(&paths.index.join("x"), b"x");
        let reset = library.reset_workspace(workspace.path(), ResetMode::State);
        assert!(
            reset.is_ok(),
            "a State reset over an open move answered {reset:?}"
        );
        assert_holds(&open, OPEN_MOVE.as_bytes(), "a State reset keeps the store");
        assert!(!paths.index.exists(), "a State reset kept the index");

        // A wipe that takes the store refuses, and lists a record set
        // aside beside the open move.
        let aside = "unusable/scenes/x.excalidraw.json~2";
        put(&paths.editor_sessions.join(aside), b"set aside");
        let refused = library.reset_workspace(workspace.path(), ResetMode::Everything);
        let listed = match &refused {
            Err(ChanError::UnsavedRecoveryText { records, .. }) => Some(records.clone()),
            _ => None,
        };
        assert_eq!(
            listed,
            Some(vec![OPEN_MOVE_FILE.to_string(), aside.to_string()]),
            "an Everything reset over an open move and a record set aside answered {refused:?}"
        );
        assert_holds(
            &open,
            OPEN_MOVE.as_bytes(),
            "a refused reset keeps the store",
        );

        // A store that holds done moves alone holds no wipe back, and goes
        // with the rest.
        for everything in [false, true] {
            let (library, _cfg, workspace) = lib();
            library.register_workspace(workspace.path()).unwrap();
            let paths = paths_of(&library, workspace.path());
            put(
                &paths.editor_sessions.join(DONE_MOVE_FILE),
                DONE_MOVE.as_bytes(),
            );
            let wiped = if everything {
                library
                    .reset_workspace(workspace.path(), ResetMode::Everything)
                    .map(|_| true)
            } else {
                library.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)
            };
            assert!(
                matches!(wiped, Ok(true)),
                "a wipe over done moves alone answered {wiped:?} (an Everything reset: {everything})"
            );
            assert!(
                !paths.editor_sessions.exists(),
                "a wipe over done moves alone kept the store (an Everything reset: {everything})"
            );
            assert!(library.list_workspaces().is_empty());
        }

        // An export leaves the store out, and an import replaces what was
        // exported and keeps the open move.
        let (library, _cfg, workspace) = lib();
        library.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&library, workspace.path());
        let open = paths.editor_sessions.join(OPEN_MOVE_FILE);
        put(&open, OPEN_MOVE.as_bytes());
        let layout = paths.sessions.join("layout.json");
        put(&layout, b"exported");
        let out = TempDir::new().unwrap();
        let archive = out.path().join("metadata.tar.zst");
        let exported = library.export_metadata_archive(
            workspace.path(),
            &archive,
            crate::MetadataExportOptions {
                chan_version: "test-version".into(),
            },
        );
        assert!(exported.is_ok(), "the export answered {exported:?}");
        let entries = archive_entries(&archive);
        assert!(
            entries
                .iter()
                .any(|entry| entry.ends_with("/sessions/layout.json")),
            "the export left a session out: {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry.contains("editor-sessions")),
            "a move record traveled in the metadata archive: {entries:?}"
        );
        put(&layout, b"changed since the export");
        let imported = library.import_metadata_archive(
            workspace.path(),
            &archive,
            crate::MetadataImportOptions {
                rescan: false,
                force_scm: false,
            },
        );
        assert!(imported.is_ok(), "the import answered {imported:?}");
        assert_holds(&layout, b"exported", "an import replaces what was exported");
        assert_holds(&open, OPEN_MOVE.as_bytes(), "an import keeps an open move");
    }

    fn a_sweep_removes_the_named_children_of_an_orphan_key_alone() {
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("index/x"), b"x");
        put(&key.join("junk"), b"junk");
        std::fs::create_dir_all(key.join("locks")).unwrap();
        assert_swept(
            &lib.sweep_orphans(),
            &[ORPHAN],
            1,
            "an orphan holding an index of one file, a file and a lock directory",
        );
        assert!(!key.join("index").exists(), "the orphan's index stayed");
        assert_holds(&key.join("junk"), b"junk", "a file the sweep does not name");
        assert!(
            key.join("locks").is_dir(),
            "the orphan's lock directory went with its index"
        );
        // Nothing is left that the sweep removes.
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "a second sweep of that orphan",
        );
        assert_holds(
            &key.join("junk"),
            b"junk",
            "a file a second sweep does not name",
        );

        // Every child the sweep names, with entries at more than one depth,
        // beside the names it never removes.
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        let removed = [
            "index",
            "graph",
            "sessions",
            "tokens",
            "report",
            "drafts-staging",
        ];
        put(&key.join("index/x"), b"x");
        put(&key.join("graph/a/b/c"), b"c");
        put(&key.join("sessions/s"), b"s");
        put(&key.join("tokens/t"), b"t");
        put(&key.join("report/report.jsonl"), b"r");
        put(&key.join("drafts-staging/staged.1.1.0/draft.md"), b"d");
        let kept = [
            "trash/t",
            "trash-staging/t",
            "staging/t",
            "dashboard.toml",
            "locks/keep",
        ];
        for name in kept {
            put(&key.join(name), b"kept");
        }
        // One file in each of four children, a file under two folders in
        // the graph, and a file under one folder in the staging.
        assert_swept(
            &lib.sweep_orphans(),
            &[ORPHAN],
            9,
            "an orphan holding every child the sweep names",
        );
        for name in removed {
            assert!(!key.join(name).exists(), "the orphan's {name} stayed");
        }
        for name in kept {
            assert_holds(&key.join(name), b"kept", "a name the sweep never removes");
        }

        // A link inside a child is one entry, removed as the link it is.
        #[cfg(unix)]
        {
            let outside = TempDir::new().unwrap();
            put(&outside.path().join("folder/file"), b"kept");
            let (lib, _cfg, workspaces) = sweep_home();
            let key = workspaces.join(ORPHAN);
            std::fs::create_dir_all(key.join("index")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("folder"), key.join("index/link"))
                .unwrap();
            assert_swept(
                &lib.sweep_orphans(),
                &[ORPHAN],
                1,
                "an orphan whose index holds a link to a folder outside",
            );
            assert!(!key.join("index").exists(), "the index with a link stayed");
            assert_holds(
                &outside.path().join("folder/file"),
                b"kept",
                "a file in the folder a child's link named",
            );
        }
    }

    fn a_sweep_tells_a_child_removed_empty_from_a_child_that_is_missing() {
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        std::fs::create_dir_all(key.join("index")).unwrap();
        assert_swept(
            &lib.sweep_orphans(),
            &[ORPHAN],
            0,
            "an orphan holding an empty index",
        );
        assert!(!key.join("index").exists(), "the empty index stayed");
        assert!(key.is_dir(), "the orphan went with its empty index");
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "a second sweep, the index missing",
        );

        // A key holding nothing the sweep names is not one it cleaned.
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("junk"), b"junk");
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "an orphan holding one file the sweep does not name",
        );
        assert_holds(&key.join("junk"), b"junk", "the one file of that orphan");

        // A file at a child's name is no child directory, and stays.
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("index"), b"a file");
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "an orphan whose index is a file",
        );
        assert_holds(&key.join("index"), b"a file", "a file at a child's name");

        // So does a link at one, with what it names.
        #[cfg(unix)]
        {
            let outside = TempDir::new().unwrap();
            put(&outside.path().join("file"), b"kept");
            let (lib, _cfg, workspaces) = sweep_home();
            let key = workspaces.join(ORPHAN);
            std::fs::create_dir_all(&key).unwrap();
            std::os::unix::fs::symlink(outside.path(), key.join("graph")).unwrap();
            assert_swept(
                &lib.sweep_orphans(),
                &[],
                0,
                "an orphan whose graph is a link to a folder outside",
            );
            assert!(
                key.join("graph").is_symlink(),
                "the link at a child's name went"
            );
            assert_holds(
                &outside.path().join("file"),
                b"kept",
                "a file in the folder a link at a child's name named",
            );
        }
    }

    #[cfg(unix)]
    fn a_sweep_follows_no_link_at_a_key_or_its_lock_directory() {
        // A link at a key's name: nothing is looked at, made or removed
        // behind it.
        let outside = TempDir::new().unwrap();
        put(&outside.path().join("index/x"), b"x");
        let (lib, _cfg, workspaces) = sweep_home();
        std::fs::create_dir_all(&workspaces).unwrap();
        std::os::unix::fs::symlink(outside.path(), workspaces.join(ORPHAN)).unwrap();
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "a link at an orphan key's name",
        );
        assert_holds(
            &outside.path().join("index/x"),
            b"x",
            "an index in the folder a key's link named",
        );
        assert_eq!(
            names_in(outside.path()),
            ["index"],
            "the sweep made something in the folder a key's link named"
        );
        assert!(
            workspaces.join(ORPHAN).is_symlink(),
            "the link at a key's name went"
        );

        // A link at the lock directory's name: the lock is not taken
        // through it, and the key is left alone.
        let elsewhere = TempDir::new().unwrap();
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("index/x"), b"x");
        std::os::unix::fs::symlink(elsewhere.path(), key.join("locks")).unwrap();
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "an orphan whose lock directory is a link",
        );
        assert_holds(
            &key.join("index/x"),
            b"x",
            "the index of an orphan whose lock directory is a link",
        );
        assert_eq!(
            names_in(elsewhere.path()),
            Vec::<String>::new(),
            "the sweep took a lock in the folder a lock directory's link named"
        );
    }

    #[cfg(unix)]
    fn a_sweep_tries_no_lock_through_a_link_at_a_lock_file() {
        // The names the cases below put links at are the names a lock try
        // leaves in a key's lock directory.
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("index/x"), b"x");
        assert_swept(
            &lib.sweep_orphans(),
            &[ORPHAN],
            1,
            "an orphan holding an index and no lock directory",
        );
        assert_eq!(
            std::fs::symlink_metadata(key.join(LOCK_DIR))
                .map(|locks| locks.is_dir())
                .map_err(|error| error.kind()),
            Ok(true),
            "the sweep removed from a key whose lock it did not take: a lock try makes the lock \
             directory"
        );
        assert_eq!(
            names_in(&key.join(LOCK_DIR)),
            ["writer.admission", "writer.lock"],
            "the files a lock try leaves in a key's lock directory"
        );

        // A link at the lock file's name, to a file outside the home: a
        // lock taken by path would empty that file, write the holder
        // record into it and empty it again.
        let outside = TempDir::new().unwrap();
        let named = outside.path().join("file");
        put(&named, b"not the lock's");
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("index/x"), b"x");
        std::fs::create_dir_all(key.join(LOCK_DIR)).unwrap();
        std::os::unix::fs::symlink(&named, key.join(LOCK_DIR).join("writer.lock")).unwrap();
        let swept = lib.sweep_orphans();
        assert_holds(
            &named,
            b"not the lock's",
            "the file a link at the lock file's name names",
        );
        assert_swept(&swept, &[], 0, "an orphan whose lock file is a link");
        assert_holds(
            &key.join("index/x"),
            b"x",
            "the index of an orphan whose lock file is a link",
        );

        // A link at the admission file's name, to a path that holds
        // nothing: a lock taken by path would make a file there.
        let outside = TempDir::new().unwrap();
        let (lib, _cfg, workspaces) = sweep_home();
        let key = workspaces.join(ORPHAN);
        put(&key.join("index/x"), b"x");
        std::fs::create_dir_all(key.join(LOCK_DIR)).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("missing"),
            key.join(LOCK_DIR).join("writer.admission"),
        )
        .unwrap();
        let swept = lib.sweep_orphans();
        assert_eq!(
            names_in(outside.path()),
            Vec::<String>::new(),
            "the sweep made what a link at the admission file's name names"
        );
        assert_swept(&swept, &[], 0, "an orphan whose admission file is a link");
        assert_holds(
            &key.join("index/x"),
            b"x",
            "the index of an orphan whose admission file is a link",
        );
    }

    fn a_sweep_keeps_a_key_with_unsaved_state_or_a_look_that_failed() {
        // Each name that holds unsaved state keeps the key by itself: a
        // store with an open move, a draft, and an entry of any kind.
        let held: [(String, &[u8]); 3] = [
            (
                format!("editor-sessions/{OPEN_MOVE_FILE}"),
                OPEN_MOVE.as_bytes(),
            ),
            ("Drafts/untitled-1/draft.md".to_string(), b"typed"),
            ("drafts-trash".to_string(), b""),
        ];
        for (name, bytes) in held {
            let (lib, _cfg, workspaces) = sweep_home();
            let key = workspaces.join(ORPHAN);
            put(&key.join(&name), bytes);
            put(&key.join("index/x"), b"x");
            assert_swept(
                &lib.sweep_orphans(),
                &[],
                0,
                &format!("an orphan holding {name}"),
            );
            assert_holds(&key.join(&name), bytes, "unsaved state under an orphan key");
            assert_holds(
                &key.join("index/x"),
                b"x",
                &format!("the index beside {name}"),
            );
        }

        // A look that fails shows nothing absent: the key is kept, and is
        // cleaned once the look answers.
        for name in ["editor-sessions", "Drafts", "drafts-trash"] {
            let (lib, _cfg, workspaces) = sweep_home();
            let key = workspaces.join(ORPHAN);
            put(&key.join("index/x"), b"x");
            let failing = move_hooks::fail_at(&key, name, Point::SweepLook, 1);
            assert_swept(
                &lib.sweep_orphans(),
                &[],
                0,
                &format!("an orphan whose look at {name} failed"),
            );
            assert_holds(
                &key.join("index/x"),
                b"x",
                &format!("the index of an orphan whose look at {name} failed"),
            );
            drop(failing);
            assert_swept(
                &lib.sweep_orphans(),
                &[ORPHAN],
                1,
                &format!("that orphan once its look at {name} answers"),
            );
        }
    }

    fn a_lock_is_held_only_in_the_directory_its_lock_file_is_in() {
        let home = TempDir::new().unwrap();
        let handle = |dir: &Path| {
            cap_std::fs::Dir::open_ambient_dir(dir, cap_std::ambient_authority()).unwrap()
        };
        // The directory an open and a wipe take a key's lock in is the one
        // the sweep takes it in.
        let of_key = paths::workspace_paths_for_metadata_key_in(home.path(), "key");
        assert_eq!(
            of_key.lock,
            of_key.root.join(LOCK_DIR),
            "the lock directory of a metadata key"
        );

        // A lock taken through a key's handle is held in that key's lock
        // directory: an acquire by that directory's path meets it there
        // and reads this process as its holder, from the lock and from the
        // record file beside it.
        let key = home.path().join("key");
        std::fs::create_dir_all(&key).unwrap();
        let through = WorkspaceLock::acquire_in(&handle(&key), &key);
        assert!(
            through.is_ok(),
            "a free key's lock, through the key's handle, answered {:?}",
            through.as_ref().err()
        );
        let by_path = WorkspaceLock::acquire(&key.join(LOCK_DIR), &key).map(|_| ());
        assert!(
            matches!(by_path, Err(ChanError::WorkspaceAlreadyOpen)),
            "an acquire by the path of a key whose lock is held through its handle answered \
             {by_path:?}"
        );
        let holder = (
            std::process::id(),
            paths::canonicalize_normalized(&key)
                .to_string_lossy()
                .into_owned(),
        );
        let read = crate::lock::read_lock_record(&key.join(LOCK_DIR));
        assert_eq!(
            read.map(|record| (record.pid, record.path)),
            Some(holder.clone()),
            "the holder read by path of a lock held through its key's handle"
        );
        let beside = std::fs::read(key.join(LOCK_DIR).join("writer.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<crate::lock::LockRecord>(&bytes).ok());
        assert_eq!(
            beside.map(|record| (record.pid, record.path)),
            Some(holder),
            "the record file of a lock held through its key's handle"
        );
        // Where a held lock's body can be read, it is the record file's
        // bytes.
        #[cfg(unix)]
        assert_eq!(
            std::fs::read(key.join(LOCK_DIR).join("writer.lock")).ok(),
            std::fs::read(key.join(LOCK_DIR).join("writer.json")).ok(),
            "the body of a lock held through its key's handle, and its record file"
        );

        // It is held in no other key: that key's lock is free to take by
        // path, and once it is taken there, an acquire through that key's
        // handle is refused at once.
        let other = home.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let elsewhere = WorkspaceLock::acquire(&other.join(LOCK_DIR), &other);
        assert!(
            elsewhere.is_ok(),
            "an acquire by the path of another key answered {:?}",
            elsewhere.as_ref().err()
        );
        let refused = WorkspaceLock::acquire_in(&handle(&other), &other).map(|_| ());
        assert!(
            matches!(refused, Err(ChanError::WorkspaceLocked)),
            "an acquire through the handle of a key whose lock is held by path answered \
             {refused:?}"
        );
        // Asked itself, the lock taken through a key's handle is that
        // key's, and one taken by path answers for no key.
        assert_eq!(
            (
                through
                    .as_ref()
                    .is_ok_and(|lock| lock.held_in(&handle(&key))),
                elsewhere
                    .as_ref()
                    .is_ok_and(|lock| lock.held_in(&handle(&other))),
            ),
            (true, false),
            "whether a lock taken through its key's handle is held in that key, and whether a \
             lock taken by path is held in its own"
        );

        // Nor in a key whose lock directory is a link to its own: the
        // acquire through that key's handle fails, and not as one that met
        // a held lock.
        #[cfg(unix)]
        {
            let linked = home.path().join("linked");
            std::fs::create_dir_all(&linked).unwrap();
            std::os::unix::fs::symlink(key.join(LOCK_DIR), linked.join(LOCK_DIR)).unwrap();
            let through_link = WorkspaceLock::acquire_in(&handle(&linked), &linked).map(|_| ());
            assert!(
                matches!(&through_link, Err(error) if !matches!(error, ChanError::WorkspaceLocked)),
                "an acquire through the handle of a key whose lock directory is a link to a \
                 held lock's answered {through_link:?}"
            );
        }

        // Released, it leaves no holder behind in its directory, and the
        // lock there is free to take by path.
        drop(through);
        assert_eq!(
            (
                std::fs::read(key.join(LOCK_DIR).join("writer.lock")).ok(),
                key.join(LOCK_DIR).join("writer.json").exists(),
            ),
            (Some(Vec::new()), false),
            "the lock's body and whether its record file is there, once a lock held through \
             its key's handle is released"
        );
        let again = WorkspaceLock::acquire(&key.join(LOCK_DIR), &key);
        assert!(
            again.is_ok(),
            "an acquire by path once the lock held through the key's handle is released \
             answered {:?}",
            again.as_ref().err()
        );
    }

    fn a_sweep_tries_no_lock_of_a_registered_key() {
        let (lib, _cfg, workspaces) = sweep_home();
        let (root, key, key_dir) = unregistered(&workspaces);
        let row = lib
            .register_workspace(root.path())
            .map(|row| row.metadata_key);
        assert_eq!(
            row.as_ref().ok(),
            Some(&key),
            "the registration answered {row:?}"
        );
        put(&key_dir.join("index/x"), b"x");
        let log = move_hooks::log(&[key_dir.as_path()]);
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "a registered key holding an index",
        );
        assert_eq!(
            log.entries(),
            Vec::<(Point, String)>::new(),
            "the sweep reached a point of a registered key"
        );
        assert_holds(&key_dir.join("index/x"), b"x", "a registered key's index");
    }

    fn a_sweep_skips_a_key_whose_lock_is_held() {
        // A try for the lock that fails before it starts makes nothing in
        // the key and removes nothing from it.
        let (lib, _cfg, workspaces) = sweep_home();
        let key_dir = workspaces.join(ORPHAN);
        put(&key_dir.join("index/x"), b"x");
        let failing = move_hooks::fail_at(&key_dir, "", Point::SweepBeforeLock, 1);
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "an orphan whose lock try failed",
        );
        assert_holds(
            &key_dir.join("index/x"),
            b"x",
            "the index of an orphan whose lock try failed",
        );
        assert!(
            !key_dir.join(LOCK_DIR).exists(),
            "a lock directory was made ahead of the lock try"
        );
        drop(failing);
        assert_swept(
            &lib.sweep_orphans(),
            &[ORPHAN],
            1,
            "that orphan once its lock is tried",
        );

        // A workspace is registered and opened on the key between the
        // sweep's pick of the key and its lock, and holds the lock from
        // then on. It is tried alone, and then with a store it makes there
        // in that same moment.
        for with_store in [false, true] {
            let (lib, _cfg, workspaces) = sweep_home();
            let (root, _key, key_dir) = unregistered(&workspaces);
            put(&key_dir.join("sessions/x"), b"x");
            let store = key_dir.join("editor-sessions").join(OPEN_MOVE_FILE);
            let opened: Arc<Mutex<Option<Result<Arc<Workspace>>>>> = Arc::default();
            let observing = {
                let (lib, root) = (lib.clone(), root.path().to_path_buf());
                let (key_dir, store) = (key_dir.clone(), store.clone());
                let opened = Arc::clone(&opened);
                move_hooks::observe(move |reached| {
                    if reached.scope == key_dir && reached.point == Point::SweepBeforeLock {
                        let workspace = lib
                            .register_workspace(&root)
                            .and_then(|_| lib.open_workspace(&root));
                        if with_store && workspace.is_ok() {
                            put(&store, OPEN_MOVE.as_bytes());
                        }
                        *opened.lock().unwrap() = Some(workspace);
                    }
                    Ok(())
                })
            };
            let log = move_hooks::log(&[key_dir.as_path()]);
            let swept = lib.sweep_orphans();
            drop(observing);
            let opened = opened.lock().unwrap().take();
            assert!(
                matches!(opened, Some(Ok(_))),
                "the open before the sweep's lock answered {opened:?} (a store made: {with_store})"
            );
            assert_swept(
                &swept,
                &[],
                0,
                &format!(
                    "an orphan a workspace opened on before the sweep's lock (a store made: \
                     {with_store})"
                ),
            );
            assert_holds(
                &key_dir.join("sessions/x"),
                b"x",
                "the sessions of the workspace opened meanwhile",
            );
            assert_eq!(
                log.entries(),
                [(Point::SweepBeforeLock, String::new())],
                "a key whose lock is held was looked at or removed from (a store made: \
                 {with_store})"
            );
            if with_store {
                assert_holds(
                    &store,
                    OPEN_MOVE.as_bytes(),
                    "the store of the workspace opened meanwhile",
                );
            }
        }
    }

    fn a_sweep_skips_a_key_registered_since_it_was_picked() {
        let (lib, _cfg, workspaces) = sweep_home();
        let (root, _key, key_dir) = unregistered(&workspaces);
        put(&key_dir.join("sessions/x"), b"x");
        // The row is added between the sweep's pick of the key and its
        // lock, and nothing holds the lock.
        let registered: Arc<Mutex<Option<Result<KnownWorkspace>>>> = Arc::default();
        let observing = {
            let (lib, root, key_dir) = (lib.clone(), root.path().to_path_buf(), key_dir.clone());
            let registered = Arc::clone(&registered);
            move_hooks::observe(move |reached| {
                if reached.scope == key_dir && reached.point == Point::SweepBeforeLock {
                    *registered.lock().unwrap() = Some(lib.register_workspace(&root));
                }
                Ok(())
            })
        };
        let swept = lib.sweep_orphans();
        drop(observing);
        let registered = registered.lock().unwrap().take();
        assert!(
            matches!(registered, Some(Ok(_))),
            "the registration before the sweep's lock answered {registered:?}"
        );
        assert_swept(
            &swept,
            &[],
            0,
            "an orphan registered before the sweep's lock",
        );
        assert_holds(
            &key_dir.join("sessions/x"),
            b"x",
            "the sessions of a workspace registered meanwhile",
        );
    }

    #[cfg(unix)]
    fn a_sweep_skips_a_key_whose_lock_it_took_elsewhere() {
        use crate::lock::AcquireMoment;
        use std::cell::RefCell;
        use std::rc::Rc;
        // The key is renamed aside and another directory put at its name
        // between the sweep's open of it and its lock: the lock is taken
        // in the directory opened, and that directory is not the one at
        // the key's name.
        let (lib, cfg, workspaces) = sweep_home();
        let key_dir = workspaces.join(ORPHAN);
        let aside = cfg.path().join("aside");
        put(&key_dir.join("sessions/x"), b"x");
        let swapped: Arc<Mutex<Option<std::io::Result<()>>>> = Arc::default();
        let observing = {
            let (key_dir, aside, swapped) = (key_dir.clone(), aside.clone(), Arc::clone(&swapped));
            move_hooks::observe(move |reached| {
                if reached.scope == key_dir && reached.point == Point::SweepBeforeLock {
                    let swap = || {
                        std::fs::rename(&key_dir, &aside)?;
                        std::fs::create_dir_all(key_dir.join("sessions"))?;
                        std::fs::write(key_dir.join("sessions/y"), b"y")
                    };
                    *swapped.lock().unwrap() = Some(swap());
                }
                Ok(())
            })
        };
        let swept = lib.sweep_orphans();
        drop(observing);
        let swapped = swapped.lock().unwrap().take();
        assert!(
            matches!(swapped, Some(Ok(()))),
            "replacing the key before the sweep's lock answered {swapped:?}"
        );
        assert_eq!(
            (
                aside.join("locks/writer.lock").is_file(),
                key_dir.join("locks").exists(),
            ),
            (true, false),
            "whether the sweep's lock file is in the directory it opened, which this case \
             needs, and whether a lock directory was made in the one put at the key's name"
        );
        assert_swept(
            &swept,
            &[],
            0,
            "an orphan renamed aside and replaced before the sweep's lock",
        );
        assert_holds(
            &aside.join("sessions/x"),
            b"x",
            "the sessions of the directory that left the key's name",
        );
        assert_holds(
            &key_dir.join("sessions/y"),
            b"y",
            "the sessions of the directory put at the key's name",
        );

        // The lock the sweep holds stops being the key's once the sweep
        // has it: the lock file is removed and another made at its name,
        // or the lock directory is moved aside and another made at its
        // name. An open of a workspace on the key would then take a lock
        // the sweep's does not meet, so the key is left as it is.
        type Replace = fn(&Path) -> std::io::Result<()>;
        let replacements: [(&str, Replace); 2] = [
            ("its lock file removed and made again", |locks| {
                std::fs::remove_file(locks.join("writer.lock"))?;
                std::fs::write(locks.join("writer.lock"), b"")
            }),
            ("its lock directory moved aside and made again", |locks| {
                std::fs::rename(locks, locks.with_file_name("locks-aside"))?;
                std::fs::create_dir(locks)
            }),
        ];
        for (what, replace) in replacements {
            let (lib, _cfg, workspaces) = sweep_home();
            let key_dir = workspaces.join(ORPHAN);
            put(&key_dir.join("sessions/x"), b"x");
            let replaced: Rc<RefCell<Option<std::io::Result<()>>>> = Rc::default();
            let swept = crate::lock::with_acquire_moments(
                {
                    let (locks, replaced) = (key_dir.join("locks"), Rc::clone(&replaced));
                    move |moment| {
                        if moment == AcquireMoment::Acquired {
                            *replaced.borrow_mut() = Some(replace(&locks));
                        }
                    }
                },
                || lib.sweep_orphans(),
            );
            let replaced = replaced.borrow_mut().take();
            assert!(
                matches!(replaced, Some(Ok(()))),
                "an orphan with {what} under the sweep's lock: that answered {replaced:?}"
            );
            assert_swept(
                &swept,
                &[],
                0,
                &format!("an orphan with {what} under the sweep's lock"),
            );
            assert_holds(
                &key_dir.join("sessions/x"),
                b"x",
                &format!("the sessions of an orphan with {what} under the sweep's lock"),
            );
        }
    }

    /// A sweep of the home `lib` is on, during which `plant` is called with
    /// the path of the lock directory of the orphan key at `key_dir`, after
    /// the sweep has opened that key and before it tries the key's lock:
    /// what the sweep answered, and what `plant` answered if it was called.
    fn swept_with_planted(
        lib: &Library,
        key_dir: &Path,
        plant: impl Fn(&Path) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> (Result<SweepReport>, Option<std::io::Result<()>>) {
        let planted: Arc<Mutex<Option<std::io::Result<()>>>> = Arc::default();
        let observing = {
            let (key_dir, planted) = (key_dir.to_path_buf(), Arc::clone(&planted));
            move_hooks::observe(move |reached| {
                if reached.scope == key_dir && reached.point == Point::SweepBeforeLock {
                    *planted.lock().unwrap() = Some(plant(&key_dir.join("locks")));
                }
                Ok(())
            })
        };
        let swept = lib.sweep_orphans();
        drop(observing);
        let planted = planted.lock().unwrap().take();
        (swept, planted)
    }

    /// A link put at an orphan key's lock directory name once the sweep has
    /// opened the key leads the sweep's lock nowhere: a lock file in the
    /// folder the link names keeps its bytes, nothing is made beside it,
    /// and the key is left as it is.
    #[cfg(unix)]
    #[test]
    fn a_sweep_takes_no_lock_through_a_link_put_at_its_lock_directory() {
        const BYTES: &[u8] = b"not this key's";
        let elsewhere = TempDir::new().unwrap();
        let named = elsewhere.path().join("writer.lock");
        put(&named, BYTES);
        let (lib, _cfg, workspaces) = sweep_home();
        let key_dir = workspaces.join(ORPHAN);
        put(&key_dir.join("sessions/x"), b"x");
        let (swept, planted) = swept_with_planted(&lib, &key_dir, {
            let target = elsewhere.path().to_path_buf();
            move |locks| std::os::unix::fs::symlink(&target, locks)
        });
        assert!(
            matches!(planted, Some(Ok(()))),
            "linking the lock directory before the sweep's lock answered {planted:?}"
        );
        assert_holds(
            &named,
            BYTES,
            "a lock file in the folder a link at the lock directory's name names",
        );
        assert_eq!(
            names_in(elsewhere.path()),
            ["writer.lock"],
            "the sweep made something in the folder a link at the lock directory's name names"
        );
        assert_swept(
            &swept,
            &[],
            0,
            "an orphan whose lock directory became a link before the sweep's lock",
        );
        assert_holds(
            &key_dir.join("sessions/x"),
            b"x",
            "the sessions of an orphan whose lock directory became a link",
        );
    }

    /// The sweep locks and writes a lock file only where it is the lock
    /// directory's own: a regular file with no other name, reached without
    /// following a link. With anything else put at the name of one of the
    /// lock's files once the sweep has opened the key, a file outside the
    /// key keeps its bytes, nothing is made beside it, and the key is left
    /// as it is.
    #[test]
    fn a_sweep_takes_no_lock_in_a_file_that_is_not_its_lock_directorys_own() {
        const BYTES: &[u8] = b"not the lock's";

        // An orphan key with sessions to lose and a lock directory that
        // holds nothing yet.
        let orphan = || {
            let (lib, cfg, workspaces) = sweep_home();
            let key_dir = workspaces.join(ORPHAN);
            put(&key_dir.join("sessions/x"), b"x");
            std::fs::create_dir_all(key_dir.join("locks")).unwrap();
            (lib, cfg, key_dir)
        };

        // What is put in the lock directory, given that directory and a
        // folder outside the home that holds `file`. A lock taken by
        // following a link would empty the file the link names, and one
        // taken in a file that has a name outside the key would empty it
        // under that name too.
        type Plant = fn(&Path, &Path) -> std::io::Result<()>;
        let second_name: (&str, Plant) = (
            "a second name of an outside file at the lock file's name",
            |locks, outside| std::fs::hard_link(outside.join("file"), locks.join("writer.lock")),
        );
        #[cfg(unix)]
        let cases: Vec<(&str, Plant)> = {
            use std::os::unix::fs::symlink;
            let links: [(&str, Plant); 4] = [
                (
                    "a link at the lock file's name to a file",
                    |locks, outside| symlink(outside.join("file"), locks.join("writer.lock")),
                ),
                (
                    "a link at the lock file's name to nothing",
                    |locks, outside| symlink(outside.join("missing"), locks.join("writer.lock")),
                ),
                (
                    "a link at the admission file's name to a file",
                    |locks, outside| symlink(outside.join("file"), locks.join("writer.admission")),
                ),
                (
                    "a link at the admission file's name to nothing",
                    |locks, outside| {
                        symlink(outside.join("missing"), locks.join("writer.admission"))
                    },
                ),
            ];
            links.into_iter().chain([second_name]).collect()
        };
        #[cfg(not(unix))]
        let cases = vec![second_name];
        for (what, plant) in cases {
            let outside = TempDir::new().unwrap();
            let named = outside.path().join("file");
            put(&named, BYTES);
            let (lib, _cfg, key_dir) = orphan();
            let (swept, planted) = swept_with_planted(&lib, &key_dir, {
                let outside = outside.path().to_path_buf();
                move |locks| plant(locks, &outside)
            });
            assert!(
                matches!(planted, Some(Ok(()))),
                "{what}: putting it there before the sweep's lock answered {planted:?}"
            );
            assert_holds(&named, BYTES, &format!("{what}: the file outside the key"));
            assert_eq!(
                names_in(outside.path()),
                ["file"],
                "{what}: the sweep made something outside the key"
            );
            assert_swept(&swept, &[], 0, &format!("{what}: the orphan's sweep"));
            assert_holds(
                &key_dir.join("sessions/x"),
                b"x",
                &format!("{what}: the orphan's sessions"),
            );
        }
    }

    /// A lock taken through a key's handle makes the lock directory and the
    /// lock's files with the permission bits an acquire by path gives each,
    /// whether or not a record file was left behind for it to replace.
    #[cfg(unix)]
    fn a_lock_taken_through_a_keys_handle_makes_its_files_as_one_taken_by_path_does() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = TempDir::new().unwrap();
        // The permission bits of a key's lock directory and of the three
        // files a held lock has in it.
        let bits = |key: &Path| {
            let locks = key.join(LOCK_DIR);
            [
                locks.clone(),
                locks.join("writer.admission"),
                locks.join("writer.lock"),
                locks.join("writer.json"),
            ]
            .map(|path| {
                std::fs::symlink_metadata(path)
                    .map(|meta| meta.permissions().mode() & 0o7777)
                    .map_err(|error| error.kind())
            })
        };
        for (left, what) in [
            (None, "no record file left behind"),
            (
                Some(0o640),
                "a record file left behind with bits of its own",
            ),
        ] {
            let by_path = home.path().join(format!("by-path-{}", left.is_some()));
            let through = home.path().join(format!("through-{}", left.is_some()));
            for key in [&by_path, &through] {
                std::fs::create_dir_all(key).unwrap();
                if let Some(mode) = left {
                    let record = key.join(LOCK_DIR).join("writer.json");
                    put(&record, b"{}");
                    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(mode))
                        .unwrap();
                }
            }
            let key =
                cap_std::fs::Dir::open_ambient_dir(&through, cap_std::ambient_authority()).unwrap();
            let held = (
                WorkspaceLock::acquire(&by_path.join(LOCK_DIR), &by_path),
                WorkspaceLock::acquire_in(&key, &through),
            );
            assert!(
                held.0.is_ok() && held.1.is_ok(),
                "{what}: the lock by path answered {:?} and the one through a handle {:?}",
                held.0.as_ref().err(),
                held.1.as_ref().err()
            );
            assert_eq!(
                bits(&through),
                bits(&by_path),
                "{what}: the permission bits of the lock directory, the admission file, the \
                 lock file and the record file, taken through a handle and taken by path"
            );
        }
    }

    /// The admission lock of a key, which an acquire holds while it takes
    /// the writer lock and publishes its record, keeps the sweep off the
    /// key as the writer lock does: the sweep waits for neither.
    fn a_sweep_skips_a_key_whose_admission_lock_is_held() {
        let (lib, _cfg, workspaces) = sweep_home();
        let key_dir = workspaces.join(ORPHAN);
        put(&key_dir.join("sessions/x"), b"x");
        let admission = key_dir.join(LOCK_DIR).join("writer.admission");
        put(&admission, b"");
        let held = crate::lock::open_lock_file(&admission)
            .map_err(|error| error.to_string())
            .and_then(|file| {
                crate::lock::FileLock::try_exclusive(file).map_err(|error| error.to_string())
            });
        assert!(
            held.is_ok(),
            "taking a key's admission lock by hand answered {:?}",
            held.as_ref().err()
        );
        assert_swept(
            &lib.sweep_orphans(),
            &[],
            0,
            "an orphan whose admission lock is held",
        );
        assert_holds(
            &key_dir.join("sessions/x"),
            b"x",
            "the sessions of an orphan whose admission lock is held",
        );
        drop(held);
        assert_swept(
            &lib.sweep_orphans(),
            &[ORPHAN],
            1,
            "that orphan once its admission lock is free",
        );
    }

    /// What an acquire through a key's handle does with a lock file's name
    /// that changes between its look at the name and its open, and with a
    /// name its look refuses. A link, or a second name of a file outside
    /// the key, put at the name in between is neither locked nor written:
    /// the open follows no link, and what it opened is judged again from
    /// its handle. A FIFO at the name is refused by the look, so the
    /// acquire never comes to open it.
    #[cfg(unix)]
    fn a_lock_file_that_changes_under_an_acquires_look_is_not_locked() {
        use crate::lock::AcquireMoment;
        use std::cell::RefCell;
        use std::rc::Rc;
        const BYTES: &[u8] = b"not the lock's";

        // What is put at the lock file's name, given the lock directory
        // and a folder outside the home that holds `file`.
        type Plant = fn(&Path, &Path) -> std::io::Result<()>;
        let cases: [(&str, Plant); 2] = [
            (
                "a link to a file put at the lock file's name after its look",
                |locks, outside| {
                    std::os::unix::fs::symlink(outside.join("file"), locks.join("writer.lock"))
                },
            ),
            (
                "a second name of an outside file put at the lock file's name after its look",
                |locks, outside| {
                    std::fs::hard_link(outside.join("file"), locks.join("writer.lock"))
                },
            ),
        ];
        for (what, plant) in cases {
            let outside = TempDir::new().unwrap();
            let named = outside.path().join("file");
            put(&named, BYTES);
            let (lib, _cfg, workspaces) = sweep_home();
            let key_dir = workspaces.join(ORPHAN);
            put(&key_dir.join("sessions/x"), b"x");
            let planted: Rc<RefCell<Option<std::io::Result<()>>>> = Rc::default();
            let swept = crate::lock::with_acquire_moments(
                {
                    let (locks, outside) = (key_dir.join("locks"), outside.path().to_path_buf());
                    let planted = Rc::clone(&planted);
                    move |moment| {
                        if moment == AcquireMoment::BeforeOpen("writer.lock") {
                            *planted.borrow_mut() = Some(plant(&locks, &outside));
                        }
                    }
                },
                || lib.sweep_orphans(),
            );
            let planted = planted.borrow_mut().take();
            assert!(
                matches!(planted, Some(Ok(()))),
                "{what}: putting it there answered {planted:?}"
            );
            assert_holds(&named, BYTES, &format!("{what}: the file outside the key"));
            assert_eq!(
                names_in(outside.path()),
                ["file"],
                "{what}: the sweep made something outside the key"
            );
            assert_swept(&swept, &[], 0, &format!("{what}: the orphan's sweep"));
            assert_holds(
                &key_dir.join("sessions/x"),
                b"x",
                &format!("{what}: the orphan's sessions"),
            );
        }

        // A FIFO at the admission file's name: the acquire stops at its
        // look, before the moment that precedes the file's open.
        #[cfg(not(target_vendor = "apple"))]
        {
            let (lib, _cfg, workspaces) = sweep_home();
            let key_dir = workspaces.join(ORPHAN);
            put(&key_dir.join("sessions/x"), b"x");
            std::fs::create_dir_all(key_dir.join("locks")).unwrap();
            let locks = cap_std::fs::Dir::open_ambient_dir(
                key_dir.join("locks"),
                cap_std::ambient_authority(),
            )
            .unwrap();
            let made = rustix::fs::mkfifoat(
                &locks,
                "writer.admission",
                rustix::fs::Mode::from_raw_mode(0o600),
            );
            assert!(
                made.is_ok(),
                "making a FIFO at the admission file's name answered {made:?}"
            );
            let reached: Rc<RefCell<Vec<String>>> = Rc::default();
            let swept = crate::lock::with_acquire_moments(
                {
                    let reached = Rc::clone(&reached);
                    move |moment| reached.borrow_mut().push(format!("{moment:?}"))
                },
                || lib.sweep_orphans(),
            );
            assert_eq!(
                *reached.borrow(),
                Vec::<String>::new(),
                "the moments an acquire reached with a FIFO at its admission file's name: the \
                 one before that file's open is among them"
            );
            assert_swept(
                &swept,
                &[],
                0,
                "an orphan with a FIFO at its admission file's name",
            );
            assert_holds(
                &key_dir.join("sessions/x"),
                b"x",
                "the sessions of an orphan with a FIFO at its admission file's name",
            );
        }
    }

    fn an_open_beside_a_sweep_of_its_key_is_refused_until_the_sweep_ends() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        // No wait of this case is as long in a passing run.
        const BOUND: std::time::Duration = std::time::Duration::from_secs(30);

        let (lib, _cfg, workspaces) = sweep_home();
        let (root, key, key_dir) = unregistered(&workspaces);
        put(&key_dir.join("index/x"), b"x");
        put(&key_dir.join("drafts-staging/staged"), b"s");

        // The opener registers the key's workspace and opens it once the
        // sweep has reached the removal of its last child, says what the
        // open answered, and opens again once the sweep is over.
        let (start, started) = mpsc::channel::<()>();
        let (answer, answered) = mpsc::channel::<String>();
        let (end, ended) = mpsc::channel::<()>();
        let opener = {
            let (lib, root) = (lib.clone(), root.path().to_path_buf());
            std::thread::spawn(move || {
                if started.recv_timeout(BOUND).is_err() {
                    return (None, None);
                }
                let first = lib
                    .register_workspace(&root)
                    .and_then(|_| lib.open_workspace(&root));
                let first = match first {
                    Ok(_) => "opened".to_string(),
                    Err(error) => format!("{error:?}"),
                };
                let _ = answer.send(first.clone());
                if ended.recv_timeout(BOUND).is_err() {
                    return (Some(first), None);
                }
                (Some(first), Some(lib.open_workspace(&root)))
            })
        };
        // The removal of the last child is refused once as not empty, after
        // the open beside it has answered: the sweep is inside its retry,
        // every other child gone, while that open runs.
        let tries = Arc::new(AtomicUsize::new(0));
        let in_time: Arc<Mutex<Option<bool>>> = Arc::default();
        let observing = {
            let (key_dir, tries, in_time) =
                (key_dir.clone(), Arc::clone(&tries), Arc::clone(&in_time));
            let answered = Mutex::new(answered);
            move_hooks::observe(move |reached| {
                if reached.scope != key_dir
                    || reached.point != Point::SweepChildRemove
                    || reached.item != "drafts-staging"
                    || tries.fetch_add(1, Ordering::SeqCst) != 0
                {
                    return Ok(());
                }
                let _ = start.send(());
                let answer = answered.lock().unwrap().recv_timeout(BOUND);
                *in_time.lock().unwrap() = Some(answer.is_ok());
                Err(std::io::ErrorKind::DirectoryNotEmpty.into())
            })
        };
        let swept = lib.sweep_orphans();
        // An opener the sweep never started ends its wait here.
        drop(observing);
        let _ = end.send(());
        let joined = opener.join();
        assert!(joined.is_ok(), "the opening thread panicked");
        let (first, second) = joined.unwrap_or((None, None));

        assert_eq!(
            tries.load(Ordering::SeqCst),
            2,
            "the removal of the last child: one try refused as not empty, and one more"
        );
        assert_eq!(
            *in_time.lock().unwrap(),
            Some(true),
            "the open beside the sweep did not answer within {BOUND:?}"
        );
        assert_eq!(
            first.as_deref(),
            Some("WorkspaceLocked"),
            "an open of the key while the sweep held its lock"
        );
        assert_swept(
            &swept,
            &[key.as_str()],
            2,
            "an orphan a workspace was opened on while the sweep removed its last child",
        );
        assert!(
            !key_dir.join("drafts-staging").exists(),
            "the last child stayed after its second try"
        );
        assert!(
            matches!(second, Some(Ok(_))),
            "the open after the sweep answered {second:?}"
        );
        assert!(
            key_dir.join("locks").join("writer.lock").is_file(),
            "the key's lock file went with the sweep"
        );
    }

    fn a_sweep_retries_a_child_that_will_not_empty_and_passes_one_gone() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // A child that never empties is tried once and twenty times more,
        // and is then the sweep's error, which names it.
        let (lib, _cfg, workspaces) = sweep_home();
        let key_dir = workspaces.join(ORPHAN);
        put(&key_dir.join("index/x"), b"x");
        let tries = Arc::new(AtomicUsize::new(0));
        let observing = {
            let (key_dir, tries) = (key_dir.clone(), Arc::clone(&tries));
            move_hooks::observe(move |reached| {
                // Refused a hundred times at most, so that a sweep that
                // tried without end would still end.
                if reached.scope == key_dir
                    && reached.point == Point::SweepChildRemove
                    && tries.fetch_add(1, Ordering::SeqCst) < 100
                {
                    return Err(std::io::ErrorKind::DirectoryNotEmpty.into());
                }
                Ok(())
            })
        };
        let swept = lib.sweep_orphans();
        drop(observing);
        let error = swept.as_ref().err().map(|error| error.to_string());
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains("index")),
            "a sweep of a child that never emptied answered {swept:?}"
        );
        assert_eq!(
            tries.load(Ordering::SeqCst),
            21,
            "the tries at a child that never emptied"
        );
        assert_holds(
            &key_dir.join("index/x"),
            b"x",
            "the file of a child that was never removed",
        );

        // A child another remover took between the sweep's count and its
        // removal was not removed by the sweep.
        let (lib, _cfg, workspaces) = sweep_home();
        let key_dir = workspaces.join(ORPHAN);
        put(&key_dir.join("index/x"), b"x");
        let taken: Arc<Mutex<Option<std::io::Result<()>>>> = Arc::default();
        let observing = {
            let (key_dir, taken) = (key_dir.clone(), Arc::clone(&taken));
            move_hooks::observe(move |reached| {
                if reached.scope == key_dir && reached.point == Point::SweepChildRemove {
                    *taken.lock().unwrap() = Some(std::fs::remove_dir_all(key_dir.join("index")));
                }
                Ok(())
            })
        };
        let swept = lib.sweep_orphans();
        drop(observing);
        let taken = taken.lock().unwrap().take();
        assert!(
            matches!(taken, Some(Ok(()))),
            "removing the child ahead of the sweep answered {taken:?}"
        );
        assert_swept(
            &swept,
            &[],
            0,
            "an orphan whose index another remover took first",
        );
    }

    #[test]
    fn reset_state_wipes_chan_state_and_keeps_user_notes_and_registry() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        populate_state(&lib, workspace.path());

        let p = paths_of(&lib, workspace.path());
        // Sanity: state dirs populated.
        assert!(p.index.exists());
        assert!(p.graph_db.exists());
        assert!(p.sessions.exists());
        assert!(p.tokens.exists());

        let report = lib
            .reset_workspace(workspace.path(), ResetMode::State)
            .unwrap();
        assert!(report.removed_entries > 0);

        // State dirs gone.
        assert!(!p.index.exists());
        assert!(!p.graph_db.parent().unwrap().exists());
        assert!(!p.sessions.exists());
        assert!(!p.tokens.exists());

        // User's notes and the registry survive.
        assert!(workspace.path().join("notes/keep.md").exists());
        let workspaces = lib.list_workspaces();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(
            workspaces[0].root_path,
            workspace.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn reset_everything_also_drops_registry_entry() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        populate_state(&lib, workspace.path());

        lib.reset_workspace(workspace.path(), ResetMode::Everything)
            .unwrap();

        assert!(lib.list_workspaces().is_empty());
        // User's notes still survive (chan-workspace never owns them).
        assert!(workspace.path().join("notes/keep.md").exists());
    }

    #[test]
    fn reset_state_keeps_editor_recovery_records() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let record = seed_recovery_record(&paths_of(&lib, workspace.path()));

        lib.reset_workspace(workspace.path(), ResetMode::State)
            .unwrap();

        assert!(record.is_file(), "a State reset removed unsaved text");
    }

    #[test]
    fn state_reset_keeps_sidecar_drafts_and_everything_reset_forgets_them() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let opened = lib.open_workspace(workspace.path()).unwrap();
        let draft = opened.create_draft_dir("keep").unwrap();
        let keep_id = opened.draft_id("keep").unwrap();
        opened
            .draft_files()
            .unwrap()
            .create_text_new("keep/draft.md", &keep_id, "unsaved text")
            .unwrap();
        opened.create_draft_dir("discard").unwrap();
        let discard_id = opened.draft_id("discard").unwrap();
        opened
            .draft_files()
            .unwrap()
            .create_text_new("discard/draft.md", &discard_id, "discarded text")
            .unwrap();
        opened.discard_draft("discard").unwrap();
        drop(opened);
        let trash = paths.root.join("drafts-trash");

        lib.reset_workspace(workspace.path(), ResetMode::State)
            .unwrap();
        assert!(draft.abs.join("draft.md").is_file());
        assert_eq!(std::fs::read_dir(&trash).unwrap().count(), 1);
        let reopened = lib.open_workspace(workspace.path()).unwrap();
        assert_eq!(reopened.draft_id("keep").unwrap(), keep_id);
        drop(reopened);

        // A draft that holds text refuses an Everything reset until it is
        // saved or discarded; then the reset forgets the drafts and the
        // trash with the rest.
        let refused = lib.reset_workspace(workspace.path(), ResetMode::Everything);
        assert!(
            matches!(
                &refused,
                Err(ChanError::UnsavedRecoveryText { drafts, .. }) if drafts == &["keep".to_string()]
            ),
            "the Everything reset over a draft answered {refused:?}"
        );
        let reopened = lib.open_workspace(workspace.path()).unwrap();
        reopened.discard_draft("keep").unwrap();
        drop(reopened);
        lib.reset_workspace(workspace.path(), ResetMode::Everything)
            .unwrap();
        assert!(
            !paths.root.join("Drafts").exists(),
            "Everything left a draft under a forgotten key"
        );
        assert!(
            !trash.exists(),
            "Everything left discarded drafts under a forgotten key"
        );
    }

    /// A forget that discards the text forgets the sidecar drafts and the
    /// drafts staged in flight with the rest; one that does not refuses
    /// over a draft (`a_forget_refuses_while_the_drafts_hold_a_draft`).
    #[test]
    fn a_forget_that_discards_forgets_sidecar_drafts() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let store = crate::DraftStore::open(&paths.root).unwrap();
        store.create_draft_dir("keep").unwrap();
        store
            .write_primary("keep", "draft.md", "unsaved text")
            .unwrap();
        drop(store);
        std::fs::create_dir_all(paths.drafts_staging.join("staged.1.1.0")).unwrap();

        assert!(lib
            .unregister_workspace(workspace.path(), UnsavedText::Discard, &settle_nothing)
            .unwrap());

        assert!(
            !paths.root.join("Drafts").exists(),
            "unregister left a draft under a forgotten key"
        );
        assert!(
            !paths.drafts_staging.exists(),
            "unregister left a staged draft under a forgotten key"
        );
    }

    /// A forget wipes the editor's recovery store, so while the store holds
    /// a record, in use or set aside, or a part of it cannot be read, every
    /// removal of the row refuses, naming what it found, and changes
    /// nothing: the unregister by root, by stored row and by claim, and an
    /// Everything reset. A forget that discards the text goes ahead and
    /// takes the records with the rest.
    #[test]
    fn a_forget_refuses_while_the_recovery_store_holds_a_record() {
        let (lib, _cfg, workspace) = lib();
        let row = lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let store = paths.editor_sessions.clone();
        let record = seed_recovery_record(&paths);
        let aside = store.join("unusable/scenes/x.excalidraw.json~2");
        std::fs::create_dir_all(aside.parent().unwrap()).unwrap();
        std::fs::write(&aside, b"set aside").unwrap();
        // The atomic writer's temporary, by the exact shape it gives one, is
        // no record.
        std::fs::write(
            store.join("v1/documents/.chan-write-1a2b-0000000000000007"),
            b"",
        )
        .unwrap();
        // One at a time: a claim held across the next would refuse it.
        let mut refusals =
            vec![lib.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)];
        refusals.push(lib.unregister_workspace_row(
            &row.root_path,
            &row.root_path,
            UnsavedText::Refuse,
            &settle_nothing,
        ));
        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");
        refusals.push(claim.unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing));
        drop(claim);
        refusals.push(
            lib.reset_workspace(workspace.path(), ResetMode::Everything)
                .map(|_| true),
        );
        for refused in refusals {
            match refused {
                Err(ChanError::UnsavedRecoveryText {
                    store: named,
                    records,
                    unreadable,
                    ..
                }) => assert_eq!(
                    (named, records, unreadable),
                    (
                        store.clone(),
                        vec![
                            "unusable/scenes/x.excalidraw.json~2".to_string(),
                            "v1/documents/a.md.json".to_string(),
                        ],
                        Vec::<String>::new()
                    )
                ),
                other => panic!("the forget over a record answered {other:?}"),
            }
        }
        assert!(record.is_file(), "a refused forget wiped the record");
        assert!(
            aside.is_file(),
            "a refused forget wiped the record set aside"
        );
        assert_eq!(lib.list_workspaces().len(), 1);

        // A record set aside refuses alone, and the sentence names the store.
        std::fs::remove_file(&record).unwrap();
        let sentence = lib
            .unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)
            .unwrap_err()
            .to_string();
        assert!(
            sentence.contains(store.to_str().unwrap())
                && sentence.contains("unusable/scenes/x.excalidraw.json~2"),
            "{sentence}"
        );

        assert!(lib
            .unregister_workspace(workspace.path(), UnsavedText::Discard, &settle_nothing)
            .unwrap());
        assert!(!aside.exists(), "a forget that discards kept the record");
        assert!(lib.list_workspaces().is_empty());
    }

    /// A forget wipes the drafts, text that is in no file: while the drafts
    /// hold a draft, every removal of the row refuses, naming it, and
    /// changes nothing: the unregister by root, by stored row and by claim.
    /// A forget that discards the text goes ahead and takes the drafts with
    /// the rest.
    #[test]
    fn a_forget_refuses_while_the_drafts_hold_a_draft() {
        let (lib, _cfg, workspace) = lib();
        let row = lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let draft = paths.drafts.join("untitled-1");
        std::fs::create_dir_all(&draft).unwrap();
        std::fs::write(draft.join("draft.md"), b"typed and kept nowhere else").unwrap();
        let refuses = |refused: Result<bool>| match refused {
            Err(error @ ChanError::UnsavedRecoveryText { .. }) => {
                assert!(error.to_string().contains("untitled-1"), "{error}")
            }
            other => panic!("the forget over a draft answered {other:?}"),
        };
        // One at a time: a claim held across the next would refuse it.
        refuses(lib.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing));
        refuses(lib.unregister_workspace_row(
            &row.root_path,
            &row.root_path,
            UnsavedText::Refuse,
            &settle_nothing,
        ));
        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");
        refuses(claim.unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing));
        drop(claim);
        assert!(
            draft.join("draft.md").is_file(),
            "a refused forget wiped the draft"
        );
        assert_eq!(lib.list_workspaces().len(), 1);

        assert!(lib
            .unregister_workspace(workspace.path(), UnsavedText::Discard, &settle_nothing)
            .unwrap());
        assert!(!draft.exists(), "a forget that discards kept the draft");
        assert!(lib.list_workspaces().is_empty());
    }

    /// An Everything reset wipes the drafts, so it refuses as a forget does
    /// while a draft holds text, naming it, and wipes nothing.
    #[test]
    fn an_everything_reset_refuses_while_a_draft_holds_text() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let draft = paths.drafts.join("untitled-1");
        std::fs::create_dir_all(draft.join("assets")).unwrap();
        std::fs::write(draft.join("draft.md"), b"").unwrap();
        std::fs::write(
            draft.join("assets/pasted.png"),
            b"an image kept nowhere else",
        )
        .unwrap();
        let refused = lib.reset_workspace(workspace.path(), ResetMode::Everything);
        assert!(
            matches!(
                &refused,
                Err(error @ ChanError::UnsavedRecoveryText { .. })
                    if error.to_string().contains("untitled-1")
            ),
            "the Everything reset over a draft answered {refused:?}"
        );
        assert!(
            draft.join("assets/pasted.png").is_file(),
            "a refused reset wiped the draft"
        );
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    /// A draft that holds no text refuses nothing: a directory with no file,
    /// or with only its lifetime marker and empty files at any depth. A
    /// forget and an Everything reset both go ahead over such drafts and
    /// wipe them.
    #[test]
    fn a_draft_that_holds_no_text_refuses_nothing() {
        let empty_drafts = |drafts: &Path| {
            std::fs::create_dir_all(drafts.join("untitled-1")).unwrap();
            let untouched = drafts.join("untitled-2");
            std::fs::create_dir_all(untouched.join("assets")).unwrap();
            std::fs::write(untouched.join("draft.md"), b"").unwrap();
            std::fs::write(untouched.join("assets/none.png"), b"").unwrap();
            std::fs::write(
                untouched.join(crate::drafts::WORKSPACE_ID_FILE),
                format!("v1:{}\n", "0".repeat(64)),
            )
            .unwrap();
        };

        let (library, _cfg, workspace) = lib();
        library.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&library, workspace.path());
        empty_drafts(&paths.drafts);
        let forgot =
            library.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing);
        assert!(
            matches!(forgot, Ok(true)),
            "a forget over drafts that hold no text answered {forgot:?}"
        );
        assert!(!paths.drafts.exists(), "the forget kept the empty drafts");

        let (library, _cfg, workspace) = lib();
        library.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&library, workspace.path());
        empty_drafts(&paths.drafts);
        let reset = library.reset_workspace(workspace.path(), ResetMode::Everything);
        assert!(
            reset.is_ok(),
            "an Everything reset over drafts that hold no text answered {reset:?}"
        );
        assert!(!paths.drafts.exists(), "the reset kept the empty drafts");
    }

    /// The forget's guard looks under the row's writer lock: a record that
    /// another process writes just before the forget takes the lock, as it
    /// lets the workspace go, refuses the forget and is kept.
    #[test]
    fn the_forgets_guard_looks_under_the_writer_lock() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let record = paths_of(&lib, workspace.path())
            .editor_sessions
            .join("v1/documents/a.md.json");
        {
            let record = record.clone();
            BEFORE_WIPE_LOCK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
                    std::fs::write(&record, b"written as the other process let go").unwrap();
                }))
            });
        }
        let refused =
            lib.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing);
        assert!(
            matches!(refused, Err(ChanError::UnsavedRecoveryText { .. })),
            "the forget over a record written as it took the lock answered {refused:?}"
        );
        assert!(record.is_file(), "the forget wiped the record");
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    /// A forget's guard looks once the caller's settle step has run on the
    /// recovery store, under the writer lock: a record the step removes,
    /// as one that holds nothing a file lacks, does not refuse the forget.
    #[test]
    fn a_forget_settles_the_records_before_its_guard_looks() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let record = seed_recovery_record(&paths);
        let settled = std::sync::atomic::AtomicBool::new(false);
        let settle = |store: &crate::SidecarStore| {
            settled.store(
                !crate::lock::is_free(&paths.lock),
                std::sync::atomic::Ordering::SeqCst,
            );
            store.remove("v1/documents/a.md.json").unwrap();
        };
        assert!(lib
            .unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle)
            .unwrap());
        assert!(!record.exists());
        assert!(
            settled.load(std::sync::atomic::Ordering::SeqCst),
            "the settle step ran outside the writer lock"
        );
        assert!(lib.list_workspaces().is_empty());
    }

    /// A part of the recovery store the forget cannot read may hold a
    /// record: the forget refuses, naming it and saying to fix its
    /// permissions.
    #[cfg(unix)]
    #[test]
    fn a_forget_refuses_while_a_part_of_the_recovery_store_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let locked = paths_of(&lib, workspace.path())
            .editor_sessions
            .join("v1/documents/sub");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&locked).is_ok();
        let refused =
            lib.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        match refused {
            Err(error @ ChanError::UnsavedRecoveryText { .. }) => {
                let ChanError::UnsavedRecoveryText {
                    records,
                    unreadable,
                    ..
                } = &error
                else {
                    unreachable!()
                };
                assert_eq!(
                    (records.clone(), unreadable.clone()),
                    (Vec::<String>::new(), vec!["v1/documents/sub/".to_string()])
                );
                assert!(error.to_string().contains("permissions"), "{error}");
            }
            other => panic!("the forget over an unreadable part answered {other:?}"),
        }
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    /// The bytes of a journal of one frame, whole.
    fn whole_journal() -> Vec<u8> {
        let mut bytes = crate::journal_frames::MAGIC.to_vec();
        bytes.extend(crate::journal_frames::frame(b"{\"batch\":1}").unwrap());
        bytes
    }

    /// A record and its journal are one document: the forget refuses over
    /// them, naming the document once and listing both files, and keeps
    /// both.
    #[test]
    fn a_forget_refuses_over_a_record_and_its_journal_naming_the_document_once() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let record = seed_recovery_record(&paths);
        let journal = record.with_file_name("a.md.journal");
        std::fs::write(&journal, whole_journal()).unwrap();
        match lib.unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing) {
            Err(error @ ChanError::UnsavedRecoveryText { .. }) => {
                let text = error.to_string();
                let ChanError::UnsavedRecoveryText { records, .. } = error else {
                    unreachable!()
                };
                assert_eq!(
                    records,
                    vec![
                        "v1/documents/a.md.journal".to_string(),
                        "v1/documents/a.md.json".to_string(),
                    ]
                );
                assert_eq!(text.matches("v1/documents/a.md").count(), 1, "{text}");
            }
            other => panic!("the forget over a record and its journal answered {other:?}"),
        }
        assert!(record.is_file() && journal.is_file());
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    /// A journal with no record beside it, whole, holds nothing anyone will
    /// read: the forget goes ahead over it.
    #[test]
    fn a_forget_goes_ahead_over_a_void_journal_alone() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let paths = paths_of(&lib, workspace.path());
        let journal = paths.editor_sessions.join("v1/documents/a.md.journal");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, whole_journal()).unwrap();
        assert!(lib
            .unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)
            .unwrap());
        assert!(!journal.exists());
        assert!(lib.list_workspaces().is_empty());
    }

    #[test]
    fn reset_workspace_rejects_when_workspace_is_open_in_process() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let _open = lib.open_workspace(workspace.path()).unwrap();
        // In-process pre-check fires first: clearer error than the
        // cross-process flock would surface, since we know we're
        // racing ourselves rather than another process.
        let err = lib
            .reset_workspace(workspace.path(), ResetMode::State)
            .unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
    }

    // A second Library handle on the same config has its own live_workspaces
    // map, so reset's in-process pre-check doesn't fire and it reaches the
    // flock. The flock is held by our OWN pid (this OS process), so reset
    // refuses with `WorkspaceAlreadyOpen` -- this chan already has it -- not the
    // cross-process `WorkspaceLocked`. The refusal protects the index either
    // way; a genuinely foreign holder (a separate process, a different pid)
    // still yields `WorkspaceLocked` (see lock.rs
    // `foreign_live_holder_is_workspace_locked`). (`lock::is_contended` maps the
    // Windows LockFileEx error to contention too, so this holds on Windows.)
    #[test]
    fn reset_workspace_refuses_when_another_handle_in_process_holds_lock() {
        let (lib, cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let _open = lib.open_workspace(workspace.path()).unwrap();
        let lib2 = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let err = lib2
            .reset_workspace(workspace.path(), ResetMode::State)
            .unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
    }

    #[test]
    fn second_open_in_same_process_returns_already_open() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let first = lib.open_workspace(workspace.path()).unwrap();
        let err = lib.open_workspace(workspace.path()).unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
        // Once the first handle is dropped, the second open succeeds.
        drop(first);
        let _second = lib.open_workspace(workspace.path()).unwrap();
    }

    #[test]
    fn reset_is_idempotent_on_never_opened_workspace() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let report = lib
            .reset_workspace(workspace.path(), ResetMode::State)
            .unwrap();
        assert_eq!(report.removed_entries, 0);
        // Registry still has it.
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    #[test]
    fn reset_does_not_touch_other_workspaces_state() {
        let (lib, _cfg, workspace_a) = lib();
        let workspace_b = TempDir::new().unwrap();
        lib.register_workspace(workspace_a.path()).unwrap();
        lib.register_workspace(workspace_b.path()).unwrap();
        populate_state(&lib, workspace_a.path());
        populate_state(&lib, workspace_b.path());

        let pa = paths_of(&lib, workspace_a.path());
        let pb = paths_of(&lib, workspace_b.path());

        lib.reset_workspace(workspace_a.path(), ResetMode::State)
            .unwrap();

        // A wiped.
        assert!(!pa.index.exists());
        assert!(!pa.sessions.exists());
        // B intact.
        assert!(pb.index.exists());
        assert!(pb.sessions.exists());

        // Cleanup B so we don't leak state for the next run.
        let _ = lib.reset_workspace(workspace_b.path(), ResetMode::State);
    }

    /// Regression for the "delete-and-recreate at the same path
    /// surfaces stale graph data" bug. Before PR1, `unregister_workspace`
    /// only dropped the registry row; the per-workspace metadata root
    /// lived on. Re-registering the same path reuses the
    /// deterministic metadata key, so unregister must wipe state.
    #[test]
    fn unregister_wipes_state_so_recreate_at_same_path_starts_fresh() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        populate_state(&lib, workspace.path());

        let p = paths_of(&lib, workspace.path());
        assert!(p.graph_db.exists(), "graph DB should exist after populate");
        // The fixture owns recovery because it has no retry driver.
        {
            let d = lib.open_workspace(workspace.path()).unwrap();
            d.stop_open_recovery();
            d.reindex(None).unwrap();
            let entries = d.list_tree().unwrap();
            assert!(entries.iter().any(|e| e.path == "notes/keep.md"));
            assert!(
                d.recovery_status().is_ready(),
                "fixture recovery not ready: root={} status={:?} worker_running={} unowned={} observation={:?}; state samples are separate",
                d.root().display(),
                d.recovery_status(),
                d.recovery_worker_running_for_test(),
                d.recovery_is_unowned(),
                d.recovery_observation_for_test()
            );
            let opts = crate::workspace::SearchOpts {
                mode: crate::SearchMode::Bm25,
                limit: 10,
                scope: None,
            };
            let hits = d.search("kept", &opts).unwrap();
            assert!(hits.hits.iter().any(|hit| hit.path == "notes/keep.md"));
        }

        assert!(lib
            .unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)
            .unwrap());

        // Per-workspace state is gone.
        assert!(!p.index.exists());
        assert!(!p.graph_db.parent().unwrap().exists());
        assert!(!p.sessions.exists());
        assert!(!p.tokens.exists());
        assert!(lib.list_workspaces().is_empty());

        // Re-register at the same path. Sidecar dirs must be absent
        // until the new workspace lazily creates them, and the new
        // workspace's graph must not surface anything until the user
        // reindexes (here: nothing on disk, so nothing to surface).
        std::fs::remove_dir_all(workspace.path().join("notes")).ok();
        lib.register_workspace(workspace.path()).unwrap();
        let d = lib.open_workspace(workspace.path()).unwrap();
        d.reindex(None).unwrap();
        let opts = crate::workspace::SearchOpts {
            mode: crate::SearchMode::Bm25,
            limit: 10,
            scope: None,
        };
        // The token used in populate_state's reindexed file was
        // "kept across reset"; searching for it must return zero
        // results, because the underlying file was removed before
        // this reindex.
        let hits = d.search("kept", &opts).unwrap();
        assert!(
            hits.hits.is_empty(),
            "stale index entries leaked across unregister/re-register; got {:?}",
            hits.hits
        );
    }

    #[test]
    fn unregister_returns_workspace_already_open_when_handle_is_live() {
        // unregister_workspace now wipes state, which requires exclusive
        // access. Holding an open handle must produce a clear error
        // rather than silently leaving the registry row gone and
        // metadata half-wiped.
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        let _open = lib.open_workspace(workspace.path()).unwrap();
        let err = lib
            .unregister_workspace(workspace.path(), UnsavedText::Refuse, &settle_nothing)
            .unwrap_err();
        assert!(matches!(err, ChanError::WorkspaceAlreadyOpen));
        // Registry row survives, because we bailed before touching it.
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    #[test]
    fn reset_state_preserves_trash() {
        let (lib, _cfg, workspace) = lib();
        lib.register_workspace(workspace.path()).unwrap();
        {
            let d = lib.open_workspace(workspace.path()).unwrap();
            d.write_text("doomed.md", "bye").unwrap();
            d.remove("doomed.md").unwrap();
            assert_eq!(d.trash_list().unwrap().len(), 1);
        }
        let p = paths_of(&lib, workspace.path());
        assert!(p.trash.exists());

        lib.reset_workspace(workspace.path(), ResetMode::State)
            .unwrap();

        // Trash survives a State-mode reset.
        assert!(p.trash.exists());
        let d = lib.open_workspace(workspace.path()).unwrap();
        assert_eq!(d.trash_list().unwrap().len(), 1);
    }

    /// A registered root that moved under a symlink keeps its row through
    /// the Library's lookups, whose alias matching runs without the
    /// registry's mutex.
    #[cfg(unix)]
    #[test]
    fn a_relinked_root_keeps_its_row() {
        use std::os::unix::fs::symlink;
        let (lib, _cfg, holder) = lib();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let first = lib.register_workspace(&parent.join("ws")).unwrap();

        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let relinked = moved.join("ws");

        assert!(
            lib.workspace_paths_for(&relinked).is_some(),
            "a lookup missed the relinked root"
        );
        let again = lib.register_workspace(&relinked).unwrap();
        assert_eq!(again.metadata_key, first.metadata_key);
        assert_eq!(
            lib.list_workspaces().len(),
            1,
            "the relinked root was registered a second time"
        );
    }

    /// Unregistering a root looks it up in the registry once. A relinked
    /// root's row is found only by re-resolving the other rows' roots, and
    /// beside a registered root that does not answer that lookup waits out
    /// the alias probe's budget, so the unregister waits that budget once,
    /// not once for each registry step it takes.
    #[cfg(unix)]
    #[test]
    fn unregistering_a_relinked_root_beside_a_stalled_one_waits_one_lookup() {
        use std::os::unix::fs::symlink;
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(1);
        let (lib, _cfg, holder) = lib();
        let hung = TempDir::new().unwrap();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let row = lib.register_workspace(&parent.join("ws")).unwrap();
        lib.register_workspace(hung.path()).unwrap();
        let p = lib.workspace_paths_for_row(&row);
        std::fs::create_dir_all(&p.index).unwrap();
        std::fs::write(p.index.join("kept"), b"state").unwrap();

        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let relinked = moved.join("ws");

        let stall = crate::paths::root_stall::stall(hung.path());
        let started = std::time::Instant::now();
        let removed = crate::registry::with_alias_probe_budget(BUDGET, || {
            lib.unregister_workspace(&relinked, UnsavedText::Refuse, &settle_nothing)
        })
        .expect("unregister the relinked root");
        let waited = started.elapsed();
        assert!(removed, "the relinked root's row was not found");
        assert!(
            waited >= BUDGET,
            "fixture: the lookup did not wait on the stalled root: {waited:?}"
        );
        assert!(
            waited < BUDGET * 2,
            "the unregister waited on the stalled root more than once: {waited:?}"
        );
        assert!(
            lib.list_workspaces()
                .iter()
                .all(|kept| kept.root_path != row.root_path),
            "the relinked root's row is still registered"
        );
        assert!(!p.index.exists(), "the relinked root's state was not wiped");
        drop(stall);
    }

    /// A reset that drops its row drops the row whose state it wiped and no
    /// other. A registration can land between the reset's lookup and its
    /// removal, and when the relinked row's root does not answer that
    /// registration's alias probe in time it appends a row of its own for
    /// the same directory, under the canonical path the reset matched. That
    /// row keeps its registration: its state was not wiped.
    #[cfg(unix)]
    #[test]
    fn a_reset_keeps_a_row_registered_under_its_match_since_its_lookup() {
        use std::os::unix::fs::symlink;
        // Registers `root` once, from the reset's first progress event:
        // after the reset's lookup and before its registry removal.
        struct RegisterDuringTheWipe {
            lib: Library,
            stored: PathBuf,
            root: PathBuf,
            registered: std::sync::Mutex<Option<KnownWorkspace>>,
        }
        impl crate::progress::ProgressCallback for RegisterDuringTheWipe {
            fn on_progress(&self, _: crate::progress::ProgressEvent) {
                let mut registered = self.registered.lock().unwrap();
                if registered.is_some() {
                    return;
                }
                // The registration's own lookup of its root goes through;
                // the probe of the relinked row's root after it is held past
                // the probe's budget.
                let stall = crate::paths::root_stall::stall_after(&self.stored, 1);
                let row = crate::registry::with_alias_probe_budget(
                    std::time::Duration::from_millis(50),
                    || self.lib.register_workspace(&self.root),
                )
                .expect("fixture: register during the wipe");
                assert!(
                    stall.wait_entered(std::time::Duration::from_secs(10)),
                    "fixture: the registration's alias probe never reached the stall"
                );
                *registered = Some(row);
            }
        }
        let (lib, _cfg, holder) = lib();
        let parent = holder.path().join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let row = lib.register_workspace(&parent.join("ws")).unwrap();
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let relinked = std::fs::canonicalize(moved.join("ws")).unwrap();

        let during = RegisterDuringTheWipe {
            lib: lib.clone(),
            stored: row.root_path.clone(),
            root: relinked.clone(),
            registered: std::sync::Mutex::new(None),
        };
        lib.reset_workspace_with(&relinked, ResetMode::Everything, &during)
            .expect("reset the relinked root");
        let later = during
            .registered
            .lock()
            .unwrap()
            .take()
            .expect("fixture: the reset reported no progress");
        assert_ne!(
            later.metadata_key, row.metadata_key,
            "fixture: the registration found the relinked row"
        );
        let kept: Vec<String> = lib
            .list_workspaces()
            .into_iter()
            .map(|kept| kept.metadata_key)
            .collect();
        assert!(
            !kept.contains(&row.metadata_key),
            "the reset kept the row whose state it wiped"
        );
        assert!(
            kept.contains(&later.metadata_key),
            "the reset removed a row registered since its lookup, whose state it did not wipe"
        );
    }

    /// Registers `parent/ws` under `holder`, moves `parent` away and leaves
    /// a link at its old path, so the row's stored root resolves into
    /// `moved/ws`. Answers the row and that directory's canonical path.
    #[cfg(unix)]
    fn relinked_row(lib: &Library, holder: &Path) -> (KnownWorkspace, PathBuf) {
        use std::os::unix::fs::symlink;
        let parent = holder.join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let row = lib.register_workspace(&parent.join("ws")).unwrap();
        let moved = holder.join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        let relinked = std::fs::canonicalize(moved.join("ws")).unwrap();
        (row, relinked)
    }

    /// Registers `root` while the alias probe of `stored` is held past the
    /// probe's budget: the registration's own lookup of its root goes
    /// through, and the probe after it has not answered when the
    /// registration ends. The probe is let go before this returns.
    fn register_beside_a_held_probe(lib: &Library, stored: &Path, root: &Path) -> KnownWorkspace {
        let resolves_above =
            std::fs::canonicalize(stored).is_ok_and(|resolved| root.starts_with(resolved));
        let passes = usize::from(root.starts_with(stored) || resolves_above);
        let stall = crate::paths::root_stall::stall_after(stored, passes);
        let row =
            crate::registry::with_alias_probe_budget(std::time::Duration::from_millis(50), || {
                lib.register_workspace(root)
            })
            .expect("fixture: register beside the held probe");
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "fixture: the registration's alias probe never reached the stall"
        );
        row
    }

    /// Writes a file among the session blobs of `row`, part of the state an
    /// unregister wipes, and answers its path.
    #[cfg(unix)]
    fn state_file(lib: &Library, row: &KnownWorkspace) -> PathBuf {
        let sessions = lib.workspace_paths_for_row(row).sessions;
        std::fs::create_dir_all(&sessions).unwrap();
        let file = sessions.join("kept");
        std::fs::write(&file, b"state").unwrap();
        file
    }

    /// A row a registration appended while the alias probe of a relinked
    /// row's root had not answered is dropped by a later registration, once
    /// that root answers into the appended row's directory: the directory
    /// keeps one row, the relinked one with its state, and the appended
    /// row's state is wiped. What the registration learned of the unanswered
    /// root outlives a reload of the registry.
    #[cfg(unix)]
    #[test]
    fn a_row_appended_beside_an_unanswered_probe_is_dropped_once_its_root_answers() {
        let (lib, _cfg, holder) = lib();
        let (row, relinked) = relinked_row(&lib, holder.path());
        let appended = register_beside_a_held_probe(&lib, &row.root_path, &relinked);
        assert_ne!(
            appended.metadata_key, row.metadata_key,
            "fixture: the registration found the relinked row"
        );
        assert_eq!(
            lib.list_workspaces().len(),
            2,
            "fixture: the registration beside the held probe appended no row"
        );
        let kept = state_file(&lib, &row);
        let wiped = state_file(&lib, &appended);
        let kept_record = seed_recovery_record(&lib.workspace_paths_for_row(&row));
        let wiped_record = seed_recovery_record(&lib.workspace_paths_for_row(&appended));
        let appended_paths = lib.workspace_paths_for_row(&appended);
        let drafts = crate::DraftStore::open_workspace(&appended_paths.root).unwrap();
        drafts.create_draft_dir("keep").unwrap();
        drafts
            .write_primary("keep", "draft.md", "unsaved draft")
            .unwrap();
        drafts.create_draft_dir("discard").unwrap();
        drafts
            .write_primary("discard", "draft.md", "discarded draft")
            .unwrap();
        drafts.discard("discard").unwrap();
        let kept_draft = appended_paths.drafts.join("keep/draft.md");
        assert!(kept_draft.is_file(), "fixture: draft was not seeded");
        assert!(
            appended_paths.drafts_trash.is_dir(),
            "fixture: draft trash was not seeded"
        );

        lib.reload_registry().expect("reload the registry");
        // The root answers at once; the budget only has to outlast a slow
        // start of the probe's thread.
        let answered =
            crate::registry::with_alias_probe_budget(std::time::Duration::from_secs(30), || {
                lib.register_workspace(&relinked)
            })
            .expect("register the directory again");

        let rows = lib.list_workspaces();
        assert_eq!(
            rows.len(),
            1,
            "a row appended beside an unanswered probe outlived its root's answer: {rows:#?}"
        );
        assert_eq!(
            answered.metadata_key, row.metadata_key,
            "the registration answered a row other than the relinked one"
        );
        assert!(kept.exists(), "the relinked row's state was wiped");
        assert!(!wiped.exists(), "the dropped row's state was kept");
        assert!(
            kept_record.is_file(),
            "the relinked row's recovery was wiped"
        );
        assert!(
            wiped_record.is_file(),
            "automatic row cleanup removed unsaved recovery"
        );
        assert_eq!(
            std::fs::read_to_string(&kept_draft).unwrap(),
            "unsaved draft",
            "automatic row cleanup removed unsaved draft bytes"
        );
        assert!(
            appended_paths.drafts_trash.is_dir(),
            "automatic row cleanup removed discarded drafts"
        );
    }

    /// Constructs a duplicate-row drop with fresh and expired trash, then removes the survivor and reuses the orphan key.
    #[cfg(unix)]
    fn orphaned_sidecars_outlive_survivor_removal(
        remove: impl Fn(&Library, &KnownWorkspace, &Path),
    ) {
        let (lib, cfg, holder) = lib();
        let (row, relinked) = relinked_row(&lib, holder.path());
        let appended = register_beside_a_held_probe(&lib, &row.root_path, &relinked);
        assert_ne!(appended.metadata_key, row.metadata_key);
        let survivor_paths = lib.workspace_paths_for_row(&row);
        let orphan_paths = lib.workspace_paths_for_row(&appended);
        seed_recovery_record(&survivor_paths);
        let orphan_record = orphan_paths
            .editor_sessions
            .join("v1/documents/orphan.md.json");
        std::fs::rename(seed_recovery_record(&orphan_paths), &orphan_record).unwrap();

        for (paths, name) in [(&survivor_paths, "survivor"), (&orphan_paths, "orphan")] {
            let store = crate::DraftStore::open_workspace(&paths.root).unwrap();
            store.create_draft_dir(name).unwrap();
            store.write_primary(name, "draft.md", name).unwrap();
            store.create_draft_dir("discarded").unwrap();
            store.write_primary("discarded", "draft.md", name).unwrap();
            store.discard("discarded").unwrap();
        }
        let trash = crate::trash::list(&orphan_paths.drafts_trash).unwrap();
        assert_eq!(trash.len(), 1);
        let trash_dir = orphan_paths.drafts_trash.join(&trash[0].id);
        let store = crate::DraftStore::open_workspace(&orphan_paths.root).unwrap();
        store.create_draft_dir("expired").unwrap();
        store
            .write_primary("expired", "draft.md", "expired orphan")
            .unwrap();
        store.discard("expired").unwrap();
        drop(store);
        let trash = crate::trash::list(&orphan_paths.drafts_trash).unwrap();
        assert_eq!(trash.len(), 2);
        let expired = trash
            .iter()
            .find(|entry| entry.original_path == "Drafts/expired")
            .unwrap();
        let expired_dir = orphan_paths.drafts_trash.join(&expired.id);
        let expired_meta = expired_dir.join("meta.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&expired_meta).unwrap()).unwrap();
        meta["deleted_at"] = (expired.deleted_at - crate::trash::TRASH_RETENTION_SECS - 1).into();
        std::fs::write(&expired_meta, serde_json::to_vec(&meta).unwrap()).unwrap();
        let payloads = [
            orphan_record,
            orphan_paths.drafts.join("orphan/draft.md"),
            orphan_paths.drafts.join("orphan/.chan-draft-id"),
            trash_dir.join("meta.json"),
            trash_dir.join("payload/draft.md"),
            trash_dir.join("payload/.chan-draft-id"),
            expired_meta,
            expired_dir.join("payload/draft.md"),
            expired_dir.join("payload/.chan-draft-id"),
        ];
        let read_payloads = || {
            payloads
                .iter()
                .map(|path| match std::fs::read(path) {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => panic!("reading {}: {error}", path.display()),
                })
                .collect::<Vec<_>>()
        };
        let expected = read_payloads();
        assert!(
            expected.iter().all(Option::is_some),
            "fixture: missing payload"
        );

        lib.reload_registry().unwrap();
        let answered =
            crate::registry::with_alias_probe_budget(std::time::Duration::from_secs(30), || {
                lib.register_workspace(&relinked)
            })
            .unwrap();
        assert_eq!(answered.metadata_key, row.metadata_key);
        let rows = lib.list_workspaces();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].metadata_key, row.metadata_key);
        assert_eq!(
            read_payloads(),
            expected,
            "automatic drop changed unsaved bytes"
        );

        let open = lib.open_workspace(&relinked).unwrap();
        let names: Vec<_> = open
            .list_drafts()
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["survivor"], "survivor discovered orphaned drafts");
        let recovery = open.editor_sessions().unwrap();
        assert!(matches!(
            recovery.classify("v1/documents/a.md.json").unwrap(),
            crate::WorkspacePath::Regular(_)
        ));
        assert!(matches!(
            recovery.classify("v1/documents/orphan.md.json").unwrap(),
            crate::WorkspacePath::Missing
        ));
        drop(open);
        assert_eq!(
            read_payloads(),
            expected,
            "opening the survivor changed orphaned sidecars"
        );

        let files = crate::MiniWorkspace::open(cfg.path(), cfg.path(), 1024 * 1024).unwrap();
        let raw_draft = format!(
            "workspaces/{}/Drafts/orphan/draft.md",
            appended.metadata_key
        );
        assert_eq!(files.read(&raw_draft).unwrap(), b"orphan");
        let swept = lib.sweep_orphans().unwrap();
        assert_eq!(
            read_payloads(),
            expected,
            "orphan sweep changed unsaved bytes"
        );
        assert!(!swept.removed_metadata_keys.contains(&appended.metadata_key));

        remove(&lib, &answered, &relinked);
        assert!(lib.list_workspaces().is_empty());
        for dir in [
            &survivor_paths.editor_sessions,
            &survivor_paths.drafts,
            &survivor_paths.drafts_trash,
        ] {
            assert!(!dir.exists(), "selected row retained {}", dir.display());
        }
        assert_eq!(
            read_payloads(),
            expected,
            "removing the survivor changed orphaned sidecars"
        );
        assert!(!lib
            .unregister_workspace(&relinked, UnsavedText::Refuse, &settle_nothing)
            .unwrap());
        assert!(!lib
            .unregister_workspace_row(
                &appended.root_path,
                &relinked,
                UnsavedText::Refuse,
                &settle_nothing
            )
            .unwrap());
        assert_eq!(
            lib.reset_workspace(&relinked, ResetMode::Everything)
                .unwrap()
                .removed_entries,
            0
        );
        let swept = lib.sweep_orphans().unwrap();
        assert!(!swept.removed_metadata_keys.contains(&appended.metadata_key));
        assert_eq!(
            read_payloads(),
            expected,
            "removal without a row changed orphaned sidecars"
        );

        let reused = lib.register_workspace(&relinked).unwrap();
        assert_eq!(reused.metadata_key, appended.metadata_key);
        assert_eq!(
            read_payloads(),
            expected,
            "registration expired orphaned trash before opening its store"
        );
        let open = lib.open_workspace(&relinked).unwrap();
        assert!(
            !expired_dir.exists(),
            "opening the reused key retained expired trash"
        );
        let remaining_trash = crate::trash::list(&orphan_paths.drafts_trash).unwrap();
        assert_eq!(
            remaining_trash.len(),
            1,
            "opening the reused key changed fresh trash"
        );
        assert_eq!(remaining_trash[0].original_path, "Drafts/discarded");
        let names: Vec<_> = open
            .list_drafts()
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["orphan"], "reused key did not expose its draft");
        let bytes = open
            .editor_sessions()
            .unwrap()
            .read_bytes_bounded("v1/documents/orphan.md.json")
            .unwrap()
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(bytes, b"recovery record");
        drop(open);
        let mut expected_after_reuse = expected.clone();
        expected_after_reuse[6..].fill(None);
        assert_eq!(
            read_payloads(),
            expected_after_reuse,
            "key reuse changed retained bytes"
        );
        remove(&lib, &reused, &relinked);
        for dir in [
            &orphan_paths.editor_sessions,
            &orphan_paths.drafts,
            &orphan_paths.drafts_trash,
        ] {
            assert!(
                !dir.exists(),
                "explicit removal of reused key retained {}",
                dir.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn orphaned_sidecars_outlive_root_unregister() {
        orphaned_sidecars_outlive_survivor_removal(|lib, _row, root| {
            assert!(lib
                .unregister_workspace(root, UnsavedText::Discard, &settle_nothing)
                .unwrap());
        });
    }

    #[cfg(unix)]
    #[test]
    fn orphaned_sidecars_outlive_stored_row_unregister() {
        orphaned_sidecars_outlive_survivor_removal(|lib, row, root| {
            assert!(lib
                .unregister_workspace_row(
                    &row.root_path,
                    root,
                    UnsavedText::Discard,
                    &settle_nothing
                )
                .unwrap());
        });
    }

    #[cfg(unix)]
    #[test]
    fn orphaned_sidecars_outlive_claimed_row_unregister() {
        orphaned_sidecars_outlive_survivor_removal(|lib, row, root| {
            let WorkspaceAdmission::Admitted(Some(claim)) = lib.claim_row(RowSelection {
                given: &row.root_path,
                opened_at: None,
                keys: &[],
            }) else {
                panic!("fixture: selected row was not claimable");
            };
            assert!(claim
                .unregister(root, UnsavedText::Discard, &settle_nothing)
                .unwrap());
        });
    }

    #[cfg(unix)]
    #[test]
    fn orphaned_sidecars_outlive_everything_reset() {
        orphaned_sidecars_outlive_survivor_removal(|lib, _row, root| {
            // An Everything reset never discards the row's recovery records
            // or its drafts: it refuses over them, and goes ahead once the
            // files and the drafts it names are removed.
            match lib.reset_workspace(root, ResetMode::Everything) {
                Err(error @ ChanError::UnsavedRecoveryText { .. }) => {
                    let drafts_dir = error.held_drafts_dir().expect("a drafts directory");
                    let ChanError::UnsavedRecoveryText {
                        store,
                        records,
                        drafts,
                        ..
                    } = error
                    else {
                        unreachable!()
                    };
                    for record in records {
                        std::fs::remove_file(store.join(record)).unwrap();
                    }
                    for draft in drafts {
                        std::fs::remove_dir_all(drafts_dir.join(draft)).unwrap();
                    }
                }
                other => panic!("the reset over a record answered {other:?}"),
            }
            assert!(
                lib.reset_workspace(root, ResetMode::Everything)
                    .unwrap()
                    .removed_entries
                    > 0
            );
        });
    }

    /// A row appended beside an unanswered probe is not dropped while this
    /// process holds its workspace open: a registration answers it, both
    /// rows stay and its state is whole. The first registration after the
    /// handle is let go drops it.
    #[cfg(unix)]
    #[test]
    fn a_row_appended_beside_an_unanswered_probe_is_kept_while_it_is_held_open() {
        const ANSWERS: std::time::Duration = std::time::Duration::from_secs(30);
        let (lib, _cfg, holder) = lib();
        let (row, relinked) = relinked_row(&lib, holder.path());
        let appended = register_beside_a_held_probe(&lib, &row.root_path, &relinked);
        let open = lib
            .open_workspace(&relinked)
            .expect("fixture: open the appended row");
        assert_eq!(
            open.metadata_key(),
            appended.metadata_key,
            "fixture: the open took a row other than the appended one"
        );
        let state = state_file(&lib, &appended);

        let beside =
            crate::registry::with_alias_probe_budget(ANSWERS, || lib.register_workspace(&relinked))
                .expect("register beside the open handle");
        let rows_beside = lib.list_workspaces().len();
        let state_beside = state.exists();

        let handle = Arc::downgrade(&open);
        drop(open);
        let lock_dir = lib.workspace_paths_for_row(&appended).lock;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while handle.strong_count() > 0 || !crate::lock::is_free(&lock_dir) {
            assert!(
                std::time::Instant::now() < deadline,
                "fixture: the appended row's workspace was not let go"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let after =
            crate::registry::with_alias_probe_budget(ANSWERS, || lib.register_workspace(&relinked))
                .expect("register once the handle is let go");
        let rows = lib.list_workspaces();

        assert_eq!(
            beside.metadata_key, appended.metadata_key,
            "a registration beside a held appended row answered another row"
        );
        assert_eq!(
            rows_beside, 2,
            "an appended row was dropped while this process held it open"
        );
        assert!(
            state_beside,
            "an appended row's state was wiped while this process held it open"
        );
        assert_eq!(
            rows.len(),
            1,
            "an appended row outlived the handle that held it: {rows:#?}"
        );
        assert_eq!(
            after.metadata_key, row.metadata_key,
            "the registration after the handle answered a row other than the relinked one"
        );
        assert!(!state.exists(), "the dropped row's state was kept");
    }

    /// A registration that finds a row appended beside its directory's own
    /// drops nothing while another operation holds the directory's row, as
    /// a removal of it does: it answers the appended row, both rows stay
    /// and the appended row's state is whole. The first registration after
    /// that hold ends drops the appended row.
    #[cfg(unix)]
    #[test]
    fn a_registration_drops_no_appended_row_while_its_directorys_row_is_claimed() {
        const ANSWERS: std::time::Duration = std::time::Duration::from_secs(30);
        let (lib, _cfg, holder) = lib();
        let (row, relinked) = relinked_row(&lib, holder.path());
        let appended = register_beside_a_held_probe(&lib, &row.root_path, &relinked);
        assert_ne!(
            appended.metadata_key, row.metadata_key,
            "fixture: the registration found the relinked row"
        );
        let state = state_file(&lib, &appended);
        let claim =
            admitted(claim_of(&lib, &row.root_path, &[])).expect("fixture: the relinked row");

        let beside =
            crate::registry::with_alias_probe_budget(ANSWERS, || lib.register_workspace(&relinked));
        let rows_beside = lib.list_workspaces();
        let state_beside = state.exists();
        drop(claim);
        let after =
            crate::registry::with_alias_probe_budget(ANSWERS, || lib.register_workspace(&relinked))
                .expect("register once the claim has ended");
        let rows = lib.list_workspaces();

        assert!(
            matches!(&beside, Ok(answered) if answered.metadata_key == appended.metadata_key),
            "a registration beside a claim of its directory's row answered {beside:?}"
        );
        assert_eq!(
            rows_beside.len(),
            2,
            "an appended row was dropped while its directory's row was claimed: {rows_beside:#?}"
        );
        assert!(
            state_beside,
            "an appended row's state was wiped while its directory's row was claimed"
        );
        assert_eq!(
            after.metadata_key, row.metadata_key,
            "the registration after the claim answered a row other than the relinked one"
        );
        assert_eq!(
            rows.len(),
            1,
            "an appended row outlived the claim of its directory's row: {rows:#?}"
        );
        assert!(!state.exists(), "the dropped row's state was kept");
    }

    /// While a registration drops the row appended beside its directory's
    /// own, a claim of the directory's row answers retry, so no removal of
    /// that row begins between the registration's look at it and its landing
    /// on it. The registration ends on the directory's row with the appended
    /// one gone, and the claim is admitted once it has.
    #[cfg(unix)]
    #[test]
    fn a_claim_of_a_directorys_row_answers_retry_while_a_registration_drops_the_row_beside_it() {
        const ANSWERS: std::time::Duration = std::time::Duration::from_secs(30);
        let (lib, _cfg, holder) = lib();
        let (row, relinked) = relinked_row(&lib, holder.path());
        let appended = register_beside_a_held_probe(&lib, &row.root_path, &relinked);
        assert_ne!(
            appended.metadata_key, row.metadata_key,
            "fixture: the registration found the relinked row"
        );
        let stall = crate::paths::root_stall::stall_matching(
            &appended.root_path,
            &[crate::paths::root_stall::REGISTER_HOLDS_DROPPED_ROW],
        );
        let registering = lib.clone();
        let registered_root = relinked.clone();
        let registration = std::thread::spawn(move || {
            crate::registry::with_alias_probe_budget(ANSWERS, || {
                registering.register_workspace(&registered_root)
            })
        });
        assert!(
            stall.wait_entered(ANSWERS),
            "fixture: the registration never held the row it drops"
        );

        let during = claim_of(&lib, &row.root_path, &[]);
        let refused = matches!(during, WorkspaceAdmission::Conflict);
        // A claim that was admitted is let go, so that the registration's
        // own outcome is read without it.
        drop(during);
        drop(stall);
        let registered = registration.join().expect("registration thread");
        let rows = lib.list_workspaces();

        assert!(
            refused,
            "a claim of a directory's row was admitted while a registration dropped the row beside it"
        );
        assert!(
            matches!(&registered, Ok(answered) if answered.metadata_key == row.metadata_key),
            "a registration that dropped the row beside its directory's own answered {registered:?}"
        );
        assert_eq!(
            rows.len(),
            1,
            "a registration that held an appended row did not drop it: {rows:#?}"
        );
        assert!(
            admitted(claim_of(&lib, &row.root_path, &[])).is_some(),
            "the directory's row was not there to claim once the registration had ended"
        );
    }

    /// What a registration learned of an unanswered root ends, with no row
    /// dropped, once that root answers into a directory of its own: a later
    /// registration of the row appended beside it asks that root nothing,
    /// and finishes beside the root's stall without entering it.
    #[test]
    fn a_registration_asks_no_root_that_answered_into_another_directory() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(30);
        let (lib, _cfg, first) = lib();
        let second = TempDir::new().unwrap();
        let stored = lib.register_workspace(first.path()).unwrap().root_path;
        let root = std::fs::canonicalize(second.path()).unwrap();
        register_beside_a_held_probe(&lib, &stored, &root);

        crate::registry::with_alias_probe_budget(BOUND, || lib.register_workspace(&root))
            .expect("register beside the root that answers");
        assert_eq!(
            lib.list_workspaces().len(),
            2,
            "a registration dropped a row beside a root that answered into another directory"
        );

        let stall = crate::paths::root_stall::stall(&stored);
        let registering = lib.clone();
        stall
            .finishes_beside(
                "a registration of a row beside a root that had answered",
                BOUND,
                move || {
                    crate::registry::with_alias_probe_budget(
                        std::time::Duration::from_millis(50),
                        || registering.register_workspace(&root),
                    )
                },
            )
            .expect("register beside the stall");
        let entered = stall.entered();
        assert!(
            entered.is_empty(),
            "a registration asked a root that had answered into another directory: {entered:#?}"
        );
        assert_eq!(lib.list_workspaces().len(), 2);
    }

    /// A test that holds one named step of an open holds that step's call in
    /// every build profile, a release build's stripped symbols included.
    #[test]
    fn a_named_step_is_held_in_any_profile() {
        let (lib, _cfg, root) = lib();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let stall = crate::paths::root_stall::stall_matching(
            &stored,
            &[crate::paths::root_stall::OPEN_WORKSPACE],
        );
        let opening = lib.clone();
        let opened_root = stored.clone();
        let open = std::thread::spawn(move || opening.open_workspace(&opened_root).map(|_| ()));
        let held = stall.wait_entered(std::time::Duration::from_secs(10));
        let entered = stall.entered();
        let passed = stall.passed();
        drop(stall);
        open.join()
            .expect("open thread")
            .expect("the open once released");
        assert!(
            held,
            "the seam held nothing: {passed} calls under the root went through"
        );
        assert!(
            entered
                .iter()
                .all(|call| call.contains("Library::open_workspace")),
            "a held call is not the open's: {entered:#?}"
        );
    }

    /// While one registered root hangs, registering a new root does not hold
    /// the registry. The registration's wait on the hung root is stretched past
    /// this test's bound, so a lookup of another registered root and the reload
    /// a registry watcher runs answer within the bound only when the
    /// registration waits without the registry's mutex. The registration
    /// finishes once the hung root answers.
    #[test]
    fn a_hung_root_does_not_hold_the_registry() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(30);
        let (lib, _cfg, registered) = lib();
        let hung = TempDir::new().unwrap();
        let fresh = TempDir::new().unwrap();
        lib.register_workspace(registered.path()).unwrap();
        lib.register_workspace(hung.path()).unwrap();

        let stall = crate::paths::root_stall::stall(hung.path());
        let registering = lib.clone();
        let fresh_root = fresh.path().to_path_buf();
        let (registered_tx, registration) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = crate::registry::with_alias_probe_budget(
                std::time::Duration::from_secs(3600),
                || registering.register_workspace(&fresh_root),
            );
            let _ = registered_tx.send(outcome);
        });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "fixture: registering a new root never consulted the hung root"
        );

        let looking = lib.clone();
        let registered_root = registered.path().to_path_buf();
        let found = stall.finishes_beside(
            "a lookup of a registered root while a new root registers",
            BOUND,
            move || looking.workspace_paths_for(&registered_root),
        );
        assert!(found.is_some(), "the registered root was not found");
        let reloading = lib.clone();
        stall
            .finishes_beside("a registry reload", BOUND, move || {
                reloading.reload_registry()
            })
            .expect("reload");

        drop(stall);
        registration
            .recv_timeout(BOUND)
            .expect("the registration finishes once the hung root answers")
            .expect("register the new root");
        assert_eq!(lib.list_workspaces().len(), 3);
    }

    /// A registration of a folder whose row an unregister is removing answers
    /// that the workspace is still releasing and changes nothing. The
    /// unregister, held here before its wipe, drops the row once it goes on,
    /// so a registration that answered that row would hand its caller one the
    /// registry then loses. Once the unregister has ended, the same
    /// registration makes a row of its own.
    #[test]
    fn a_registration_beside_an_unregister_of_its_row_answers_retry() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(30);
        let (lib, _cfg, root) = lib();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let stall = crate::paths::root_stall::stall_matching(
            &stored,
            &[crate::paths::root_stall::UNREGISTER_WORKSPACE],
        );
        let unregistering = lib.clone();
        let removed_root = stored.clone();
        let unregister = std::thread::spawn(move || {
            unregistering.unregister_workspace_row(
                &removed_root,
                &removed_root,
                UnsavedText::Refuse,
                &settle_nothing,
            )
        });
        assert!(
            stall.wait_entered(BOUND),
            "fixture: the unregister never asked its holder's root"
        );

        let beside = lib.register_workspace(root.path());

        drop(stall);
        let removed = unregister
            .join()
            .expect("unregister thread")
            .expect("the unregister once released");
        assert!(removed, "fixture: the unregister found no row to remove");
        assert!(
            matches!(beside, Err(ChanError::WorkspaceAlreadyOpen)),
            "a registration beside an unregister of its row answered {beside:?}, \
             and the registry then holds {} rows",
            lib.list_workspaces().len()
        );

        let fresh = lib
            .register_workspace(root.path())
            .expect("a registration once the unregister has ended");
        assert_eq!(fresh.root_path, stored);
        assert_eq!(lib.list_workspaces().len(), 1);
        assert!(
            paths_of(&lib, root.path()).sessions.is_dir(),
            "the fresh registration has no metadata directories"
        );
    }

    fn admitted<T>(admission: WorkspaceAdmission<T>) -> T {
        match admission {
            WorkspaceAdmission::Admitted(held) => held,
            WorkspaceAdmission::Conflict => panic!("fixture: the hold was refused"),
        }
    }

    /// Claim the row that stores `stored`, asking for `keys`.
    fn claim_of(
        lib: &Library,
        stored: &Path,
        keys: &[PathBuf],
    ) -> WorkspaceAdmission<Option<WorkspaceClaim>> {
        lib.claim_row(RowSelection {
            given: stored,
            opened_at: None,
            keys,
        })
    }

    /// While a claim holds a row, every operation of the library that names
    /// the row answers that it is still releasing and changes nothing, a
    /// second claim included, and a clone of the claim keeps the hold.
    #[test]
    fn a_claimed_row_refuses_every_operation_that_names_it() {
        let (lib, _cfg, root) = lib();
        let elsewhere = TempDir::new().unwrap();
        let row = lib.register_workspace(root.path()).unwrap();
        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");
        assert_eq!(claim.row(), Some(&row));

        let refusals = [
            ("register", lib.register_workspace(root.path()).err()),
            ("open", lib.open_workspace(root.path()).map(|_| ()).err()),
            (
                "move",
                lib.move_workspace(root.path(), elsewhere.path()).err(),
            ),
            (
                "reset of state",
                lib.reset_workspace(root.path(), ResetMode::State).err(),
            ),
            (
                "reset of everything",
                lib.reset_workspace(root.path(), ResetMode::Everything)
                    .err(),
            ),
            (
                "unregister by path",
                lib.unregister_workspace(root.path(), UnsavedText::Refuse, &settle_nothing)
                    .err(),
            ),
            (
                "unregister by row",
                lib.unregister_workspace_row(
                    &row.root_path,
                    &row.root_path,
                    UnsavedText::Refuse,
                    &settle_nothing,
                )
                .err(),
            ),
        ];
        for (operation, refusal) in refusals {
            assert!(
                matches!(refusal, Some(ChanError::WorkspaceAlreadyOpen)),
                "{operation} of a claimed row answered {refusal:?}"
            );
        }
        assert!(
            matches!(
                claim_of(&lib, &row.root_path, &[]),
                WorkspaceAdmission::Conflict
            ),
            "a second claim of a claimed row was admitted"
        );
        assert_eq!(
            lib.list_workspaces(),
            vec![row.clone()],
            "a refused operation changed the claimed row"
        );

        let shared = claim.clone();
        drop(claim);
        assert!(
            matches!(
                lib.register_workspace(root.path()),
                Err(ChanError::WorkspaceAlreadyOpen)
            ),
            "the hold ended while a clone of the claim lived"
        );
        drop(shared);
        lib.register_workspace(root.path())
            .expect("a registration once every clone of the claim has dropped");
        lib.open_workspace(root.path())
            .expect("an open once the claim has dropped")
            .stop_open_recovery();
    }

    /// A claim holds the paths it is given beside its row's own: a folder
    /// whose canonical path is one of them does not register, a folder it
    /// does not name does, and of further paths it takes the ones no other
    /// row goes by and leaves the others to their rows.
    #[test]
    fn a_claim_holds_the_paths_it_is_given() {
        let (lib, _cfg, root) = lib();
        let named = TempDir::new().unwrap();
        let unnamed = TempDir::new().unwrap();
        let later = TempDir::new().unwrap();
        let row = lib.register_workspace(root.path()).unwrap();
        let named_key = canonical_form(named.path());
        let claim =
            admitted(claim_of(&lib, &row.root_path, &[named_key])).expect("the registered row");

        assert!(
            matches!(
                lib.register_workspace(named.path()),
                Err(ChanError::WorkspaceAlreadyOpen)
            ),
            "a folder at a claimed path registered"
        );
        assert_eq!(lib.list_workspaces().len(), 1);
        let beside = lib
            .register_workspace(unnamed.path())
            .expect("a folder the claim does not name registers beside it");

        assert!(
            matches!(
                claim.extend(std::slice::from_ref(&beside.root_path)),
                WorkspaceAdmission::Admitted(())
            ),
            "a path another row goes by refused the claim"
        );
        assert!(
            !claim.keys().contains(&beside.root_path),
            "a claim took a path another row goes by"
        );
        lib.register_workspace(unnamed.path())
            .expect("a row the claim was not given registers again beside it");
        assert!(
            matches!(
                claim.extend(&[canonical_form(later.path())]),
                WorkspaceAdmission::Admitted(())
            ),
            "a claim was refused a path nothing goes by"
        );
        assert!(
            matches!(
                lib.register_workspace(later.path()),
                Err(ChanError::WorkspaceAlreadyOpen)
            ),
            "a folder at a path the claim took later registered"
        );

        drop(claim);
        lib.register_workspace(named.path())
            .expect("the named folder once the claim has dropped");
        lib.register_workspace(later.path())
            .expect("the later folder once the claim has dropped");
        assert_eq!(lib.list_workspaces().len(), 4);
    }

    /// A claim that asks for a path another row goes by is admitted without
    /// it: the path is that row's, and the row stays free.
    #[test]
    fn a_claim_leaves_out_a_path_another_row_goes_by() {
        let (lib, _cfg, root) = lib();
        let other = TempDir::new().unwrap();
        let row = lib.register_workspace(root.path()).unwrap();
        let other_row = lib.register_workspace(other.path()).unwrap();

        let claim = admitted(claim_of(
            &lib,
            &row.root_path,
            std::slice::from_ref(&other_row.root_path),
        ))
        .expect("the registered row");
        assert_eq!(
            claim.keys(),
            vec![row.root_path.clone()],
            "a claim holds more than its row's own root"
        );
        lib.register_workspace(other.path())
            .expect("the other row is not held by a claim of this one");
        lib.open_workspace(other.path())
            .expect("the other row opens beside a claim of this one")
            .stop_open_recovery();
        drop(claim);
    }

    /// A selection names the row that stores the path given; with none, the
    /// row that stores the root a mounted workspace was opened at; with
    /// neither, the first row that goes by one of the paths asked; and with
    /// none of those, no row, and nothing is claimed.
    #[test]
    fn a_selection_names_its_row_by_three_rules_in_order() {
        let (lib, _cfg, root) = lib();
        let other = TempDir::new().unwrap();
        let unregistered = TempDir::new().unwrap();
        let row = lib.register_workspace(root.path()).unwrap();
        let other_row = lib.register_workspace(other.path()).unwrap();
        let nowhere = canonical_form(unregistered.path());
        let named = |selection: RowSelection<'_>| {
            admitted(lib.claim_row(selection)).map(|claim| claim.row().cloned().unwrap().root_path)
        };

        assert_eq!(
            named(RowSelection {
                given: &row.root_path,
                opened_at: Some(&other_row.root_path),
                keys: std::slice::from_ref(&other_row.root_path),
            }),
            Some(row.root_path.clone()),
            "the row that stores the path given was not the row named"
        );
        assert_eq!(
            named(RowSelection {
                given: &nowhere,
                opened_at: Some(&other_row.root_path),
                keys: std::slice::from_ref(&row.root_path),
            }),
            Some(other_row.root_path.clone()),
            "the row a mounted workspace was opened at was not the row named"
        );
        assert_eq!(
            named(RowSelection {
                given: &nowhere,
                opened_at: None,
                keys: std::slice::from_ref(&other_row.root_path),
            }),
            Some(other_row.root_path.clone()),
            "the row that goes by a path asked was not the row named"
        );
        assert_eq!(
            named(RowSelection {
                given: &nowhere,
                opened_at: None,
                keys: std::slice::from_ref(&nowhere),
            }),
            None,
            "a selection that names no row claimed one"
        );
    }

    /// Two rows where one still records having resolved to the folder the
    /// other stores: `stale` stores a root that was pointed at `folder`, was
    /// registered there, and was then pointed elsewhere, and another
    /// process registered `folder` as a row of its own, `owner`.
    #[cfg(unix)]
    struct StaleCache {
        lib: Library,
        /// The row whose record of `folder` is stale.
        stale: KnownWorkspace,
        /// The row that stores `folder`.
        owner: KnownWorkspace,
        folder: PathBuf,
        /// Where `stale`'s root resolves now.
        elsewhere: PathBuf,
        _dirs: (TempDir, TempDir),
    }

    #[cfg(unix)]
    impl StaleCache {
        fn new() -> Self {
            use std::os::unix::fs::symlink;
            let cfg = TempDir::new().unwrap();
            let holder = TempDir::new().unwrap();
            let config_path = cfg.path().join("config.toml");
            let lib = Library::open_at(config_path.clone()).unwrap();
            for parent in ["first", "second", "third"] {
                std::fs::create_dir_all(holder.path().join(parent).join("ws")).unwrap();
            }
            let stored = lib
                .register_workspace(&holder.path().join("first").join("ws"))
                .unwrap()
                .root_path;
            // Point the stored root at the second folder, and register
            // through it, so the row records that folder.
            std::fs::rename(holder.path().join("first"), holder.path().join("gone")).unwrap();
            symlink(holder.path().join("second"), holder.path().join("first")).unwrap();
            let folder = canonical_form(&holder.path().join("second").join("ws"));
            let landed = lib.register_workspace(&stored).unwrap();
            assert_eq!(
                landed.root_path, stored,
                "fixture: the relinked root made a row"
            );
            assert_eq!(landed.cached_canonical_path(), folder);
            // Point the stored root elsewhere, and let another process
            // register the second folder: it finds no row for it.
            std::fs::remove_file(holder.path().join("first")).unwrap();
            symlink(holder.path().join("third"), holder.path().join("first")).unwrap();
            let elsewhere = canonical_form(&holder.path().join("third").join("ws"));
            let other_process = Library::open_at(config_path).unwrap();
            let owner = other_process.register_workspace(&folder).unwrap();
            assert_eq!(
                owner.root_path, folder,
                "fixture: the folder got no row of its own"
            );
            lib.reload_registry().unwrap();
            let rows = lib.list_workspaces();
            assert_eq!(rows.len(), 2, "fixture: the registry holds {rows:?}");
            let stale = rows
                .iter()
                .find(|row| row.root_path == stored)
                .cloned()
                .expect("fixture: the relinked row");
            assert_eq!(
                stale.cached_canonical_path(),
                folder,
                "fixture: the reload dropped the stale record"
            );
            Self {
                lib,
                stale,
                owner,
                folder,
                elsewhere,
                _dirs: (cfg, holder),
            }
        }

        /// A file in the state of `row`, which its unregister wipes.
        fn sentinel(&self, row: &KnownWorkspace) -> PathBuf {
            let sessions = self.lib.workspace_paths_for_row(row).sessions;
            std::fs::create_dir_all(&sessions).unwrap();
            let file = sessions.join("kept");
            std::fs::write(&file, b"state").unwrap();
            file
        }

        fn stored_roots(&self) -> Vec<PathBuf> {
            let mut roots: Vec<PathBuf> = self
                .lib
                .list_workspaces()
                .into_iter()
                .map(|row| row.root_path)
                .collect();
            roots.sort();
            roots
        }
    }

    /// A row is claimed and removed by the root it stores although another
    /// row still records having resolved to that root: the record is that
    /// row's stale hint, and the other row and its state stay.
    #[cfg(unix)]
    #[test]
    fn a_row_is_removed_by_its_stored_root_beside_another_rows_stale_record() {
        let state = StaleCache::new();
        let kept = state.sentinel(&state.stale);
        let wiped = state.sentinel(&state.owner);

        let claim = admitted(claim_of(
            &state.lib,
            &state.folder,
            std::slice::from_ref(&state.folder),
        ))
        .expect("the row that stores the folder");
        assert_eq!(claim.row(), Some(&state.owner));
        assert_eq!(claim.keys(), vec![state.folder.clone()]);
        assert!(claim
            .unregister(&state.folder, UnsavedText::Refuse, &settle_nothing)
            .expect("unregister"));
        drop(claim);

        assert_eq!(state.stored_roots(), vec![state.stale.root_path.clone()]);
        assert!(!wiped.exists(), "the removed row's state was left");
        assert!(kept.is_file(), "the other row's state was wiped");
    }

    /// A row whose record of the folder it last resolved to is stale is
    /// claimed and removed without that folder, which another row stores:
    /// the claim holds the row's own root and where it resolves now, and
    /// the other row and its state stay.
    #[cfg(unix)]
    #[test]
    fn a_row_with_a_stale_record_is_removed_without_the_folder_another_row_stores() {
        let state = StaleCache::new();
        let wiped = state.sentinel(&state.stale);
        let kept = state.sentinel(&state.owner);

        let claim = admitted(claim_of(
            &state.lib,
            &state.stale.root_path,
            std::slice::from_ref(&state.elsewhere),
        ))
        .expect("the row with the stale record");
        assert_eq!(claim.row(), Some(&state.stale));
        assert_eq!(
            claim.keys(),
            vec![state.stale.root_path.clone(), state.elsewhere.clone()],
            "the claim holds a folder another row stores, or lacks its own"
        );
        state
            .lib
            .register_workspace(&state.folder)
            .expect("the row that stores the folder registers beside the claim");
        assert!(claim
            .unregister(&state.elsewhere, UnsavedText::Refuse, &settle_nothing)
            .expect("unregister"));
        drop(claim);

        assert_eq!(state.stored_roots(), vec![state.folder.clone()]);
        assert!(!wiped.exists(), "the removed row's state was left");
        assert!(kept.is_file(), "the other row's state was wiped");
    }

    /// A claim's unregister wipes the state and drops the row it captured,
    /// and the claim holds the folder until it drops.
    #[test]
    fn a_claims_unregister_wipes_and_drops_the_row_it_captured() {
        let (lib, _cfg, root) = lib();
        let row = lib.register_workspace(root.path()).unwrap();
        let sentinel = paths_of(&lib, root.path()).sessions.join("held");
        std::fs::write(&sentinel, b"state").unwrap();
        let record = seed_recovery_record(&paths_of(&lib, root.path()));
        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");

        assert!(claim
            .unregister(&row.root_path, UnsavedText::Discard, &settle_nothing)
            .expect("unregister"));
        assert!(!sentinel.exists(), "the unregister left the row's state");
        assert!(
            !record.exists(),
            "the unregister that discards kept unsaved text"
        );
        assert!(lib.list_workspaces().is_empty());
        assert!(
            matches!(
                lib.register_workspace(root.path()),
                Err(ChanError::WorkspaceAlreadyOpen)
            ),
            "the folder registered again while its removal's claim stood"
        );
        assert!(
            !claim
                .unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing)
                .expect("a second unregister"),
            "a second unregister found a row"
        );
        drop(claim);
        lib.register_workspace(root.path())
            .expect("the folder once the claim has dropped");
    }

    /// A claim's unregister wipes nothing of a registration another process
    /// made at the claimed root after the claim was taken: it refuses a row
    /// of another creation time, and answers that nothing was removed once
    /// no row stores the root.
    #[test]
    fn a_claims_unregister_leaves_a_row_another_process_put_in_its_place() {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let config_path = cfg.path().join("config.toml");
        let lib = Library::open_at(config_path.clone()).unwrap();
        let other_process = Library::open_at(config_path).unwrap();
        let row = lib.register_workspace(root.path()).unwrap();
        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");

        other_process.reload_registry().unwrap();
        let mut replaced = None;
        for _ in 0..1000 {
            assert!(other_process
                .unregister_workspace(root.path(), UnsavedText::Refuse, &settle_nothing)
                .unwrap());
            let added = other_process.register_workspace(root.path()).unwrap();
            if added.created_at != row.created_at {
                replaced = Some(added);
                break;
            }
        }
        let replaced = replaced.expect("fixture: the clock never moved between two registrations");
        assert_eq!(replaced.metadata_key, row.metadata_key);
        let sentinel = other_process
            .workspace_paths_for(root.path())
            .unwrap()
            .sessions
            .join("kept");
        std::fs::write(&sentinel, b"state of the later registration").unwrap();
        lib.reload_registry().unwrap();

        let refused = claim.unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing);
        assert!(
            matches!(refused, Err(ChanError::WorkspaceAlreadyOpen)),
            "a claim's unregister of a replaced row answered {refused:?}"
        );
        assert!(
            sentinel.is_file(),
            "a claim's unregister wiped a registration made after the claim"
        );
        assert_eq!(lib.list_workspaces().len(), 1);

        assert!(other_process
            .unregister_workspace(root.path(), UnsavedText::Refuse, &settle_nothing)
            .unwrap());
        lib.reload_registry().unwrap();
        assert!(
            !claim
                .unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing)
                .expect("a row that is gone"),
            "a claim's unregister answered that it removed a row that was gone"
        );
    }

    /// A claim of a path that no row goes by is admitted only while that
    /// holds, refuses a registration of the folder while it stands, and
    /// unregisters nothing.
    #[test]
    fn a_claim_of_an_unregistered_path_refuses_its_registration() {
        let (lib, _cfg, root) = lib();
        let key = canonical_form(root.path());
        let claim = admitted(lib.claim_unregistered(std::slice::from_ref(&key)));
        assert!(claim.row().is_none());

        assert!(
            matches!(
                lib.register_workspace(root.path()),
                Err(ChanError::WorkspaceAlreadyOpen)
            ),
            "a folder registered while its path was claimed as unregistered"
        );
        assert!(lib.list_workspaces().is_empty());
        assert!(
            matches!(
                lib.claim_unregistered(std::slice::from_ref(&key)),
                WorkspaceAdmission::Conflict
            ),
            "two claims held one path"
        );
        assert!(!claim
            .unregister(&key, UnsavedText::Refuse, &settle_nothing)
            .expect("a claim of paths alone"));

        drop(claim);
        lib.register_workspace(root.path())
            .expect("the folder once the claim has dropped");
        assert!(
            matches!(
                lib.claim_unregistered(std::slice::from_ref(&key)),
                WorkspaceAdmission::Conflict
            ),
            "a path a row goes by was claimed as unregistered"
        );
    }

    /// A use and a claim of one row refuse each other, by the row's metadata
    /// key or by a path they share, whichever comes first; two uses stand
    /// together, and a use refuses no registration.
    #[test]
    fn a_use_and_a_claim_of_one_row_refuse_each_other() {
        let (lib, _cfg, root) = lib();
        let row = lib.register_workspace(root.path()).unwrap();
        let by_row = std::slice::from_ref(&row.root_path);

        let used = admitted(lib.use_row(Some(&row.metadata_key), by_row));
        let again = admitted(lib.use_row(None, by_row));
        assert!(
            matches!(
                claim_of(&lib, &row.root_path, &[]),
                WorkspaceAdmission::Conflict
            ),
            "a row in use was claimed"
        );
        lib.register_workspace(root.path())
            .expect("a registration beside a use");
        drop(used);
        assert!(
            matches!(
                claim_of(&lib, &row.root_path, &[]),
                WorkspaceAdmission::Conflict
            ),
            "a row was claimed while one of its two uses stood"
        );
        drop(again);

        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");
        assert!(
            matches!(
                lib.use_row(Some(&row.metadata_key), &[]),
                WorkspaceAdmission::Conflict
            ),
            "a claimed row was used by its metadata key"
        );
        assert!(
            matches!(
                lib.use_row(Some("another-key"), by_row),
                WorkspaceAdmission::Conflict
            ),
            "a claimed path was used"
        );
        drop(claim);
        drop(admitted(lib.use_row(Some(&row.metadata_key), by_row)));
    }

    /// Start an open of the row that stores `stored` on a thread of its own
    /// and hold it after it has read its row and before it takes the
    /// workspace's writer lock: an open's first call on its root is its
    /// lookup, and the second follows the row's read. Dropping the stall
    /// lets the open go on.
    fn hold_an_open_after_its_row_read(
        lib: &Library,
        stored: &Path,
    ) -> (
        crate::paths::root_stall::RootStall,
        std::thread::JoinHandle<Result<()>>,
    ) {
        let stall = crate::paths::root_stall::stall_matching_after(
            stored,
            &[crate::paths::root_stall::OPEN_WORKSPACE],
            1,
        );
        let opening = lib.clone();
        let root = stored.to_path_buf();
        let open = std::thread::spawn(move || {
            opening
                .open_workspace(&root)
                .map(|workspace| workspace.stop_open_recovery())
        });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(30)),
            "fixture: the open never asked its root a second time"
        );
        (stall, open)
    }

    /// An open that read its row and was then held on its root, as on a
    /// mount that stopped answering, stands down when it returns to find
    /// the row dropped: it answers no workspace of a row the registry
    /// dropped.
    #[test]
    fn an_open_stands_down_when_its_row_was_dropped_while_it_asked_its_root() {
        an_open_beside_a_row_dropped_while_it_asked_its_root(false);
    }

    /// The same open stands down when the row was dropped and the folder
    /// registered again meanwhile: the row it read is not the row there
    /// is, and it lets the writer lock go, so the row there is opens.
    #[test]
    fn an_open_stands_down_when_its_row_was_dropped_and_registered_again() {
        an_open_beside_a_row_dropped_while_it_asked_its_root(true);
    }

    fn an_open_beside_a_row_dropped_while_it_asked_its_root(added_again: bool) {
        let case = format!("added_again={added_again}");
        let (lib, _cfg, root) = lib();
        let row = lib.register_workspace(root.path()).unwrap();
        let (stall, open) = hold_an_open_after_its_row_read(&lib, &row.root_path);

        assert!(
            lib.unregister_workspace(root.path(), UnsavedText::Refuse, &settle_nothing)
                .expect("an unregister beside an open held before its lock"),
            "{case}: fixture: the unregister found no row"
        );
        if added_again {
            let again = lib.register_workspace(root.path()).unwrap();
            assert_ne!(
                again.created_at, row.created_at,
                "{case}: fixture: the clock did not move between two registrations"
            );
        }
        drop(stall);
        let opened = open.join().expect("open thread");

        if added_again {
            assert!(
                matches!(opened, Err(ChanError::WorkspaceAlreadyOpen)),
                "{case}: an open of a row dropped and registered again answered {opened:?}"
            );
            lib.open_workspace(root.path())
                .expect("an open of the row registered again")
                .stop_open_recovery();
        } else {
            assert!(
                matches!(opened, Err(ChanError::WorkspaceNotRegistered(_))),
                "{case}: an open of a dropped row answered {opened:?}"
            );
            assert!(lib.list_workspaces().is_empty());
        }
    }

    /// An open that read its row before a claim took it stands down when
    /// it returns from its root, and the claim's unregister then finds the
    /// writer lock free.
    #[test]
    fn an_open_stands_down_when_its_row_was_claimed_while_it_asked_its_root() {
        let (lib, _cfg, root) = lib();
        let row = lib.register_workspace(root.path()).unwrap();
        let (stall, open) = hold_an_open_after_its_row_read(&lib, &row.root_path);
        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");

        drop(stall);
        let opened = open.join().expect("open thread");
        assert!(
            matches!(opened, Err(ChanError::WorkspaceAlreadyOpen)),
            "an open of a row claimed since the open read it answered {opened:?}"
        );
        assert!(claim
            .unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing)
            .expect("the claim's unregister once the open has stood down"));
        assert!(lib.list_workspaces().is_empty());
    }

    /// An open that holds the writer lock and an unregister of its row,
    /// claimed meanwhile, both answer that the workspace is still
    /// releasing: the unregister cannot take the lock and wipes nothing,
    /// and the open finds its row claimed and lets the lock go. The row
    /// stays registered with its state, and the unregister's retry removes
    /// it.
    #[test]
    fn an_open_and_an_unregister_that_meet_at_the_writer_lock_both_answer_retry() {
        let (lib, _cfg, root) = lib();
        let row = lib.register_workspace(root.path()).unwrap();
        let sentinel = paths_of(&lib, root.path()).sessions.join("kept");
        std::fs::write(&sentinel, b"state").unwrap();
        let stall = crate::paths::root_stall::stall_matching(
            &row.root_path,
            &[crate::paths::root_stall::OPEN_HOLDS_LOCK],
        );
        let opening = lib.clone();
        let opened_root = row.root_path.clone();
        let open = std::thread::spawn(move || {
            opening
                .open_workspace(&opened_root)
                .map(|workspace| workspace.stop_open_recovery())
        });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(30)),
            "fixture: the open never took the writer lock"
        );

        let claim = admitted(claim_of(&lib, &row.root_path, &[])).expect("the registered row");
        let refused = claim.unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing);
        assert!(
            matches!(refused, Err(ChanError::WorkspaceAlreadyOpen)),
            "an unregister beside an open that holds the writer lock answered {refused:?}"
        );
        drop(stall);
        let opened = open.join().expect("open thread");
        assert!(
            matches!(opened, Err(ChanError::WorkspaceAlreadyOpen)),
            "an open of a row claimed while the open held the writer lock answered {opened:?}"
        );
        assert!(
            sentinel.is_file(),
            "a refused unregister wiped the row's state"
        );
        assert_eq!(lib.list_workspaces().len(), 1);

        assert!(claim
            .unregister(&row.root_path, UnsavedText::Refuse, &settle_nothing)
            .expect("the unregister's retry once the open has let the lock go"));
        assert!(lib.list_workspaces().is_empty());
    }
}
