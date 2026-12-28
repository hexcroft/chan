//! Server-wide state shared across handlers.
//!
//! `AppState` is the immutable boot bundle every route reaches into.
//! `WorkspaceCell` wraps the live `Arc<Workspace>` plus its watcher and indexer
//! so `/api/storage/reset` can swap them wholesale without restarting
//! the process.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, Weak};

use chan_workspace::{Library, WatchEvent, WatchHandle, Workspace};
use tokio::sync::{broadcast, watch};

use crate::path_gate::indexer;
use crate::self_writes::SelfWrites;
use crate::terminal_sessions::Registry as TerminalRegistry;
use crate::{EditorPrefs, ServerConfig};

/// Server state shared across all handlers.
pub struct AppState {
    pub library: Library,
    /// Tenant lifecycle scope, including the weak host used to route outside opens.
    pub unserve: chan_library::UnserveScope,
    /// Workspace root resolved at boot. Stays stable for the server's
    /// lifetime even when `workspace_cell` is swapped during a reset
    /// (the swap reopens against the same root).
    pub workspace_root: PathBuf,
    /// Live workspace + its watcher, behind an async RwLock so
    /// /api/storage/reset can drop and reopen them without restarting the
    /// process. Always `Some` outside the brief swap window inside reset
    /// itself; handlers take a fallible nonblocking snapshot so reset
    /// contention never parks an async worker ([`WorkspaceCellLock`]).
    pub workspace_cell: Arc<WorkspaceCellLock>,
    pub token: Option<String>,
    /// Canonical URL prefix the SPA prepends to fetch and WebSocket
    /// URLs, injected into the shell as `<meta name="chan-prefix">`.
    /// Immutable, initialized from `ServeConfig::prefix` alongside the axum
    /// router's nesting, and shared with `TenantArtifacts` when a host mounts
    /// the tenant. Devserver tenants retain their own prefixes when the
    /// tunnel connects. Empty when served at root.
    pub prefix: Arc<str>,
    /// Snapshot of `ServeConfig::settings_disabled`. Immutable for
    /// the server's lifetime: true only on a `--no-settings` serve (the
    /// kiosk / shared-workstation mode where the operator at the keyboard
    /// is not the workspace owner), false everywhere else, including
    /// devserver tenants (which run settings-enabled and authenticate the
    /// owner through the gateway) and ordinary local serves. `serve_static`
    /// reads it to inject the `<meta name="chan-settings-disabled">`
    /// tag, and the `tunnel_guard::settings_guard` middleware reads
    /// it to refuse the settings-write routes server-side.
    pub settings_disabled: bool,
    /// Last activity timestamp (unix seconds). Bumped by HTTP
    /// middleware on every request, by `ws_upgrade` on connect,
    /// and by `ws_pump` on every successful frame send. The idle
    /// watcher task compares this against `now` to decide when to
    /// trigger a graceful shutdown. Always present; the watcher
    /// task only runs when `--timeout` is set.
    pub last_activity: Arc<AtomicU64>,
    /// Pre-serialized JSON-envelope frames: `{"type": "watch",
    /// "event": ...}`, `{"type": "progress", "event": ...}`, etc.
    /// One channel; the `type` field tells the frontend what to do.
    pub events_tx: broadcast::Sender<String>,
    /// Raw watcher events feeding the background indexer. Lives at
    /// AppState scope (not just inside WorkspaceCell) so the bridge
    /// constructor at /api/storage/reset time can reuse the same
    /// channel without resubscribing the indexer to a fresh one.
    pub index_events_tx: broadcast::Sender<WatchEvent>,
    /// chan-server's own preferences from server.toml.
    pub server_config: Mutex<ServerConfig>,
    /// Editor preferences: fonts / theme / pane widths / line
    /// spacing / date format. Persisted to
    /// `~/.chan/preferences.toml`; mutated through the
    /// /api/config PATCH path.
    pub editor_prefs: Mutex<EditorPrefs>,
    pub config_revision: AtomicU64,
    pub config_write_serial: Mutex<()>,
    /// Recently-written paths for the watcher dedupe. Every server-
    /// side write notes its target here; WatchBroadcast checks the
    /// queue before forwarding so an editor save doesn't bounce
    /// back as an "external edit" event.
    pub self_writes: Arc<SelfWrites>,
    /// Long-lived PTY session registry. WebSocket terminal routes
    /// attach/detach to entries here; the PTY itself outlives a
    /// browser reload until explicit close, workspace close, shutdown,
    /// cap eviction, or idle prune.
    pub terminal_sessions: Arc<TerminalRegistry>,
    /// The tenant's path gate, shared with both editor registries: every
    /// registered path operation is admitted through it
    /// ([`crate::path_gate`]).
    pub gate: Arc<crate::path_gate::PathGate>,
    /// Live co-editing document sessions. The doc WebSocket route
    /// attaches editors here; the flusher and reconciler tasks keep
    /// the sessions and the disk in step. Survives `/api/storage/
    /// reset` structurally (the registry object persists) but reset
    /// closes every session via `close_all` before the cell swap.
    pub doc_sessions: Arc<crate::path_gate::doc_sessions::DocRegistry>,
    /// Live Excalidraw scene sessions. The scene WebSocket route
    /// attaches canvases here; the scene flusher and reconciler tasks
    /// keep the sessions and the disk in step. Same reset semantics as
    /// `doc_sessions`.
    pub scene_sessions: Arc<crate::path_gate::scene_sessions::SceneRegistry>,
    /// The folders streamed disk-path writes must make and those a move's
    /// destination lacked, provisional until the write or the move has
    /// ended, its take-back of them included ([`ProvisionalFolders`]): what
    /// a caller asks before it acts on a folder one of them may still
    /// remove.
    pub(crate) provisional_folders: Arc<ProvisionalFolders>,
    /// Process-wide shutdown signal. Fires once SIGINT/SIGTERM or
    /// the idle-timeout watcher trip. Long-lived handlers (e.g.
    /// `/ws`) observe this to close their sockets promptly so axum's
    /// graceful drain returns in milliseconds instead of holding
    /// open until the hard deadline.
    pub shutdown_rx: watch::Receiver<bool>,
    /// Per-directory scoped watcher pub/sub. The File Browser /
    /// Graph send `sub`/`unsub` frames over `/ws`; this registry
    /// refcounts subscribers per directory and the watcher bridge
    /// routes scoped `fs` frames here (derived from the single
    /// recursive feed). Survives `/api/storage/reset`:
    /// the rebuilt bridge re-references the same registry so live
    /// subscriptions keep flowing onto the new workspace's events.
    pub scope_registry: Arc<crate::bus::ScopeRegistry>,
    /// `cs terminal survey` blocked-transport registry. The control
    /// socket parks a oneshot here per in-flight survey and awaits it;
    /// the SPA reply route (`POST /api/survey/reply`) completes it. Shared
    /// so both ends reach the same map. Survives nothing in particular: a
    /// survey is in-memory and transient by nature.
    ///
    /// Read only by the `POST /api/survey/reply` route; the producer
    /// side (the control socket's `register`/`cancel`) gets its own
    /// clone in `build_app`.
    pub survey_bus: Arc<crate::survey::SurveyBus>,
    /// `cs pane` blocked-transport registry. Same shape + lifecycle as
    /// `survey_bus`: the control socket parks a oneshot here per in-flight
    /// `cs pane` query and awaits it; the SPA reply route (`POST
    /// /api/window/reply`) completes it with the layout snapshot. Shared so
    /// both ends reach the same map; transient in-memory state.
    pub window_bus: Arc<crate::window_bus::WindowBus>,
    /// `cs session handover` blocked-transport registry. Same shape and
    /// lifecycle as `survey_bus`/`window_bus`: the control socket parks the
    /// requester's oneshot here and the leader's answer (`POST
    /// /api/session/handover/reply`, or the leader's own CLI) completes it.
    pub handover_bus: Arc<crate::handover_bus::HandoverBus>,
    /// In-memory per-window session-blob store for workspace-LESS tenants
    /// (standalone terminal windows). A workspace tenant persists layout via
    /// `Workspace::{put,get}_session` on disk; a terminal tenant has no
    /// workspace dir, so its `/api/session` blobs live here, keyed by the
    /// `?w=<window-label>` id. Tenant-scoped: survives a webview reload
    /// (Cmd+R re-attaches to the surviving PTYs) and is dropped when the
    /// window closes and the tenant is torn down. Unused on workspace
    /// tenants, which take the disk path in the session handlers.
    pub ephemeral_sessions: Mutex<HashMap<String, Vec<u8>>>,
    /// The filesystem sibling of `ephemeral_sessions`: in-memory layout blobs
    /// for windows holding browser/editor tabs on a store-less terminal
    /// tenant, addressed with `?app=files`. A separate map (and, on disk, a
    /// separate `files/` child of the terminal blob dir) keeps those layouts
    /// out of the plain namespace, so the same window booted against a host
    /// that serves no filesystem never restores tabs whose routes are not
    /// there.
    pub ephemeral_files_sessions: Mutex<HashMap<String, Vec<u8>>>,
    /// On-disk per-window session-blob store for a PERSISTED terminal tenant  --
    /// the desktop's standalone `/terminal` tenant and a standalone devserver
    /// terminal -- so its pane/tab layout survives a relaunch (with fresh shells;
    /// the PTYs themselves don't survive). `Some(dir)` ⇒ the session handlers
    /// read/write [`crate::terminal_blob`] at `dir`, keyed by the
    /// `?w=<window-label>`, instead of `ephemeral_sessions`; `None` ⇒ the
    /// in-memory store above (control terminals, whose layout is ephemeral by
    /// design).
    pub terminal_session_dir: Option<std::path::PathBuf>,
    /// Which window ids currently hold a `/ws` socket (refcounted; see
    /// the module docs). Feeds `GET /api/windows` and `cs window list`
    /// with the connected/saved split.
    pub window_presence: Arc<crate::window_presence::WindowPresence>,
    /// The per-tenant leader/followers session: who is connected, who
    /// leads, and the live/disconnecting/disconnected/gone lifecycle. The
    /// `/ws` pump joins it per socket; `cs session` reads and drives it.
    /// Layered over `window_presence` (which still backs the connected
    /// flag); see the `session_presence` module docs.
    pub session_registry: Arc<crate::session_presence::SessionRegistry>,
    /// This tenant's connections in the library-wide client roster.
    pub client_sessions: chan_library::client_sessions::ClientTenant,
    /// Window commands parked for a window that has no socket YET, drained by
    /// its first `/ws` attach. Only the routed-open path parks (a `cs open`
    /// whose path belongs to a window the server just minted); every other
    /// window command still refuses a disconnected target, because there the
    /// caller named the window and a missing one is the caller's mistake.
    pub pending_window_commands: Arc<chan_library::pending_window_commands::PendingWindowCommands>,
    /// Per-window in-flight transfer count (refcounted; see the module
    /// docs). Reported by the SPA over `/ws` and read by the desktop close
    /// guard (`WorkspaceHost::tenant_has_active_transfer`).
    pub window_transfers: Arc<crate::window_transfers::WindowTransfers>,
    /// Desktop-written, server-read map of window id -> OS title + kind.
    /// Empty unless chan-desktop is the embedder; `GET /api/windows` reads
    /// it to show the real OS title alongside each `{id, connected, saved}`
    /// row. `cs window list` prints the library's window records instead.
    pub window_titles: crate::window_titles::SharedWindowTitles,
    /// This tenant's admission handle onto the process-wide bulk transfer
    /// lane. Deliberately the tenant handle and not the lane itself: routes
    /// must be able to submit and cancel without being able to shut the lane
    /// down or to observe another tenant's queue.
    pub bulk_transfer: crate::bulk_transfer::BulkTransferTenant,
    /// Live tracked transfers, scoped to this tenant's routing keys.
    pub(crate) transfers: Arc<crate::routes::transfer::TransferRegistry>,
    /// Random id minted when this tenant was built, exposed via
    /// `GET /api/health`. The SPA compares it across `/ws` reconnects:
    /// a CHANGED id means the process behind the window was restarted
    /// (a remote `chan serve` bounced) -- its PTYs and in-memory state
    /// are gone, so the SPA reloads itself instead of sitting on a
    /// stale view with stuck terminals until a manual Cmd+R.
    pub instance_id: String,
    /// The standalone filesystem surface's state bundle, present only on a
    /// shared terminal tenant that constructed a supported one. Workspace
    /// tenants and unsupported terminal tenants carry `None`; the file routes
    /// and the `/ws` scope plumbing read it directly and never touch
    /// `workspace_cell`. Its presence is also what the served SPA shell
    /// advertises, so a standalone terminal window knows whether it can offer
    /// the file browser and the editor.
    pub standalone_files: Option<Arc<StandaloneFilesState>>,
    /// The tenant's stop as its editor pages hear of it: whether it is the
    /// process's exit or a close for good, when the tenant's tasks have
    /// ended, and the editor sockets still telling their pages
    /// (`chan_library::TenantStop`). Shared with the tenant's task owner.
    pub tenant_stop: Arc<chan_library::TenantStop>,
    /// Set while a removal's or a turn-off's hold on this tenant's editors
    /// is in flight (`routes::HoldClaim`): one runs at a time, and a close
    /// that comes meanwhile is answered at once.
    pub(crate) editor_hold_in_flight: std::sync::atomic::AtomicBool,
    /// Set while the tenant owes its cell a workspace: a reset or an import
    /// let the workspace go and could not reopen it, and the tenant asks for
    /// it again on a timer (`routes::metadata::owe_a_reopen`). A request
    /// that finds the cell empty meanwhile is told to retry
    /// ([`StateAccessError::Reopening`]) rather than that the workspace is
    /// missing.
    pub(crate) reopen_owed: std::sync::atomic::AtomicBool,
    /// A test state's own fixture resources. Last, so they outlive every
    /// other field of the state.
    #[cfg(test)]
    pub(crate) test_fixture: test_support::TestFixture,
}

/// Everything the standalone filesystem surface owns beyond the plain
/// terminal tenant: the `/`-rooted capability filesystem, the scoped
/// non-recursive watch manager producing this tenant's `fs` frames, the
/// mutation bus attributing its own writes, and optionally the
/// per-library draft store. Drafts nest here rather than beside it on
/// `AppState` because they are meaningless without the file surface:
/// draft paths are wire paths over this capability root, and the draft
/// routes attribute their mutations through this same bus.
pub struct StandaloneFilesState {
    pub fs: Arc<chan_workspace::MiniWorkspace>,
    pub watcher: Arc<crate::standalone_watch::ScopedWatchManager>,
    pub mutations: Arc<crate::standalone_mutations::StandaloneMutationBus>,
    /// `Some` only when the embedder injected a store root AND the store
    /// both constructed and mapped onto the capability root as a wire
    /// path. Its presence is the drafts capability the served shell
    /// advertises; `None` serves files without drafts.
    pub drafts: Option<Arc<StandaloneDrafts>>,
}

/// The per-library draft store plus the wire-path prefix its drafts are
/// served under (e.g. `home/user/.chan/Drafts`), precomputed once at
/// construction because every route response and name-extraction path
/// needs it.
pub struct StandaloneDrafts {
    pub store: chan_workspace::DraftStore,
    pub wire_root: String,
}

/// Workspace + its notify watcher. Replaced wholesale by /api/storage/
/// reset: drop the cell, run chan-workspace's reset_workspace, reopen, store
/// a fresh cell. The watch_handle is `Option` only because reset
/// must take it out before dropping the inner Workspace (the watcher
/// holds a callback that references the same broadcast channel; we
/// keep it tidy by dropping the handle first).
pub struct WorkspaceCell {
    pub workspace: Arc<Workspace>,
    pub watch_handle: Option<WatchHandle>,
    /// Background indexer for the live workspace. Replaced wholesale
    /// on /api/storage/reset (the new workspace needs a fresh indexer
    /// pinned to its `Arc<Workspace>`). Drop = abort = workers stop.
    pub indexer: Arc<indexer::Indexer>,
}

/// The lock over a tenant's [`WorkspaceCell`]. Handlers, sockets and the
/// session tasks look into it without waiting (`try_read`): a held cell
/// answers busy. A storage reset, a metadata import and a hold on the
/// editors take its write guard for their whole span and await their work
/// with it held, and whatever waits for it waits in async code: no thread of
/// the blocking pool waits for the cell, so a holder whose work needs that
/// pool always finds a thread.
pub type WorkspaceCellLock = tokio::sync::RwLock<Option<WorkspaceCell>>;

/// What a mutation of a set of prefixes holds from its admission
/// ([`AppState::admit_mutation`]): the keys of every path it may touch, the
/// claim whose fences keep a new admission from adding a path under the
/// prefixes, and the lease it hands to the session and history work it does
/// on those paths. It holds them to its end, or until it turns into its
/// fenced state ([`Self::into_fenced`]), which lets the keys and the lease
/// go and keeps the claim. The claim goes first when it drops, then the
/// keys and the tree.
pub(crate) struct MutationPaths {
    /// The paths whose keys the lease holds, sorted: the prefixes, the paths
    /// held by their exact keys beside them, and every indexed history and
    /// live document and drawing at or under the prefixes.
    pub(crate) keys: Vec<String>,
    _claim: crate::path_gate::doc_sessions::Claim,
    pub(crate) lease: crate::path_gate::Lease,
}

/// A mutation's paths in their fenced state ([`MutationPaths::into_fenced`]):
/// the claim and the sealed keys, with no lease.
pub(crate) type FencedPaths = crate::path_gate::Fenced<crate::path_gate::doc_sessions::Claim>;

/// The folders a streamed disk-path write must make, registered as
/// provisional from before its stage job starts until the write has ended,
/// its take-back of them included, and every folder a move's destination
/// lacked, registered from before its seal's job is spawned until the move
/// has ended (`routes::files::seal_move`): for each folder, how many live
/// holds ([`ProvisionalHold`]) name it, and a count of the holds of a folder
/// or more that were let go. While a hold names a folder, the write or the
/// move that holds it may still remove that folder, if the write ends with
/// its file not holding its body or the move renames nothing.
///
/// A caller that must not build on such a folder takes a mark
/// ([`Self::mark`]) before its look at its folders, under its lease, and asks
/// [`Self::settled_since`] after it, with the folders it found: true means no
/// hold names any of them and none was let go between the two, so none of
/// them was provisional at any time in between.
///
/// An entry is a folder's workspace-relative path exactly as
/// [`chan_workspace::MissingFolders::missing`] holds it, which is the
/// spelling the gate's keys and `session_path` use
/// (`chan_workspace::fs_ops::rel_path_text`): `/` between components, no
/// leading or trailing slash, no empty or `.` component. The root is never an
/// entry. A caller of [`Self::settled_since`] spells its folders so.
///
/// The lock is a `std` one, held across no await and no file operation; a
/// poisoned one is recovered, as the sessions' state locks are.
#[derive(Default)]
pub(crate) struct ProvisionalFolders(Mutex<(HashMap<String, usize>, u64)>);

impl ProvisionalFolders {
    fn lock(&self) -> std::sync::MutexGuard<'_, (HashMap<String, usize>, u64)> {
        // A poisoned lock is recovered: nothing done under the guard panics,
        // so no change of the counts is left half made.
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Register `folders` as provisional until the returned hold drops: each
    /// is counted up once. A hold of no folder registers nothing, and its
    /// drop counts no release.
    pub(crate) fn hold(self: &Arc<Self>, folders: &[String]) -> ProvisionalHold {
        if !folders.is_empty() {
            let mut held = self.lock();
            for folder in folders {
                *held.0.entry(folder.clone()).or_default() += 1;
            }
        }
        ProvisionalHold {
            registry: Arc::clone(self),
            folders: folders.to_vec(),
        }
    }

    /// How many holds of a folder or more were let go so far: the mark a
    /// caller takes before its look, for [`Self::settled_since`].
    pub(crate) fn mark(&self) -> u64 {
        self.lock().1
    }

    /// Whether no hold was let go since `mark` and none names any of
    /// `folders`, spelled as entries are. An empty list answers by the mark
    /// alone: true while no hold was let go since it.
    pub(crate) fn settled_since(&self, mark: u64, folders: &[String]) -> bool {
        let held = self.lock();
        held.1 == mark && folders.iter().all(|folder| !held.0.contains_key(folder))
    }
}

/// A streamed write's registration of the folders it makes, or a move's of
/// the folders its destination lacked, as provisional
/// ([`ProvisionalFolders::hold`]): its drop counts each folder down, removes
/// an entry that reaches zero, and counts one release.
pub(crate) struct ProvisionalHold {
    registry: Arc<ProvisionalFolders>,
    folders: Vec<String>,
}

impl Drop for ProvisionalHold {
    fn drop(&mut self) {
        if self.folders.is_empty() {
            return;
        }
        let mut held = self.registry.lock();
        for folder in &self.folders {
            if let Some(count) = held.0.get_mut(folder) {
                *count -= 1;
                if *count == 0 {
                    held.0.remove(folder);
                }
            }
        }
        held.1 += 1;
    }
}

impl MutationPaths {
    /// The mutation turned into its fenced state
    /// ([`Mutation::into_fenced`](crate::path_gate::Mutation::into_fenced)):
    /// the claim's fences stay raised and the sealed keys are kept, and the
    /// keys and the tree go once the lease's last share drops, so a caller
    /// turns once every job it gave a share to has returned. Its owner
    /// re-enters, with the tree shared
    /// ([`Fenced::reenter`](crate::path_gate::Fenced::reenter)) or, for a
    /// checked change of names, exclusive
    /// ([`Fenced::reenter_exclusive`](crate::path_gate::Fenced::reenter_exclusive)).
    /// A workspace copy, a move, a folder's delete and the delete of a file
    /// on another device are the mutations that turn; a move and a folder's
    /// delete re-enter exclusive for their renames, and every other re-entry
    /// is shared. Meanwhile only the claimed
    /// prefixes are refused: an exact key beside them (a copy's
    /// destination folder, the root's key for a copy into the root) is free to
    /// any admission, so what it guards is looked at again under the
    /// re-entered lease, and a mutation of no prefix keeps nothing refused.
    pub(crate) fn into_fenced(self) -> FencedPaths {
        crate::path_gate::Mutation {
            claim: self._claim,
            keys: self.keys,
            lease: self.lease,
        }
        .into_fenced()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StateAccessError {
    #[error("workspace cell busy")]
    Busy,
    #[error("workspace cell missing outside a reset or import window")]
    Missing,
    /// The cell is empty and the tenant is asking for its workspace again.
    #[error("workspace is being reopened")]
    Reopening,
}

impl AppState {
    fn try_workspace_cell(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, Option<WorkspaceCell>>, StateAccessError> {
        self.workspace_cell
            .try_read()
            .map_err(|_| StateAccessError::Busy)
    }

    /// Snapshot the current workspace Arc without waiting for a reset
    /// writer. The read guard lives only for the duration of the clone. The
    /// returned Arc keeps the workspace alive even if a reset swaps
    /// the cell out a moment later, so callers don't need to hold
    /// the lock through their I/O.
    pub fn try_workspace(&self) -> Result<Arc<Workspace>, StateAccessError> {
        let cell = self.try_workspace_cell()?;
        let Some(cell) = cell.as_ref() else {
            return Err(self.empty_cell());
        };
        Ok(cell.workspace.clone())
    }

    /// Snapshot the current workspace and the gate's generation together,
    /// under one read guard of the cell, without waiting for a reset writer:
    /// a busy cell is [`StateAccessError::Busy`] at once. A reset or an
    /// import holds the cell's writer while it closes the gate into a new
    /// generation, so the two are of one workspace. The workspace comes back
    /// weak, never as the strong clone [`Self::try_workspace`] answers: a
    /// hosted call that holds it while it waits keeps no reset's or import's
    /// drain from completing, and checks each lease it is admitted to
    /// against the generation
    /// ([`Lease::in_generation`](crate::path_gate::Lease::in_generation)),
    /// so none reaches a workspace swapped in after the snapshot.
    pub(crate) fn try_workspace_at(&self) -> Result<(Weak<Workspace>, u64), StateAccessError> {
        let cell = self.try_workspace_cell()?;
        let Some(cell) = cell.as_ref() else {
            return Err(self.empty_cell());
        };
        Ok((Arc::downgrade(&cell.workspace), self.gate.generation()))
    }

    /// Snapshot the live indexer Arc without waiting for a reset writer.
    pub fn try_indexer(&self) -> Result<Arc<indexer::Indexer>, StateAccessError> {
        Ok(self.try_workspace_and_indexer()?.1)
    }

    /// Keep a directory coverage cache paired with its workspace across
    /// resets. Full-text reader generations are local to an open workspace.
    pub(crate) fn try_workspace_and_indexer(
        &self,
    ) -> Result<(Arc<Workspace>, Arc<indexer::Indexer>), StateAccessError> {
        let cell = self.try_workspace_cell()?;
        let Some(cell) = cell.as_ref() else {
            return Err(self.empty_cell());
        };
        Ok((cell.workspace.clone(), cell.indexer.clone()))
    }

    /// What an empty cell is: a workspace being reopened while the tenant
    /// owes it one, else missing.
    fn empty_cell(&self) -> StateAccessError {
        if self.reopen_owed.load(std::sync::atomic::Ordering::SeqCst) {
            StateAccessError::Reopening
        } else {
            StateAccessError::Missing
        }
    }

    /// The sorted unique paths a mutation of `prefixes` must hold: the
    /// prefixes themselves, the paths `exact` names beside them, and every
    /// indexed history at or under the prefixes, as the document index names
    /// them
    /// ([`DocRegistry::indexed_paths`](crate::path_gate::doc_sessions::DocRegistry::indexed_paths)),
    /// and every live document and drawing at or under them. An index whose
    /// inventory is incomplete is the error.
    fn mutation_inventory(
        &self,
        prefixes: &[String],
        exact: &[String],
    ) -> Result<Vec<String>, chan_workspace::ChanError> {
        let mut paths = self.doc_sessions.indexed_paths(prefixes)?;
        for prefix in prefixes {
            paths.extend(self.doc_sessions.paths_at_or_under(prefix));
            paths.extend(self.scene_sessions.paths_at_or_under(prefix));
        }
        paths.extend_from_slice(exact);
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    /// Whether every path of the tenant's inventory at or under `prefixes`
    /// now ([`Self::mutation_inventory`], with no exact path) is one of
    /// `sealed`, sorted: a subset, never an equality. A move sweeps its
    /// destinations once it is admitted, retiring histories and evicting
    /// sessions, so its inventory may have lost paths since its seal; what
    /// this refuses is a path that came. It takes the history index's lock
    /// and each registry's map lock, each a `std` lock held across no await
    /// and no file operation, and its work grows with the index's rows
    /// times the prefixes. An inventory that fails is the error.
    pub(crate) fn inventory_stands(
        &self,
        prefixes: &[String],
        sealed: &[String],
    ) -> Result<bool, chan_workspace::ChanError> {
        let inventory = self.mutation_inventory(prefixes, &[])?;
        Ok(inventory
            .iter()
            .all(|path| sealed.binary_search(path).is_ok()))
    }

    /// Admit `op` to a mutation of `prefixes`, the one entry of every route
    /// that creates, deletes, moves or transfers paths: the gate's mutation
    /// admission
    /// ([`PathGate::admit_mutation`](crate::path_gate::PathGate::admit_mutation))
    /// over this tenant's inventory ([`Self::mutation_inventory`]), the
    /// prefixes claimed in the document index over the histories it names. A
    /// standing claim lets go of everything and the gate tries again until
    /// the admission's deadline, where it answers busy. An inventory that
    /// changed under the keys is planned again once, and a second change
    /// answers busy at once. An inventory that fails is the admission's
    /// failure.
    ///
    /// `exact` names paths held by their exact keys alone beside the
    /// prefixes, a create's folders, a copy's destination folder and the
    /// folders a move's destination lacks: they join the inventory, so the
    /// lease holds them in the gate's one order and each look again at the
    /// inventory takes them, and they are neither claimed nor looked under,
    /// so a create never fences the folder it creates in, a copy never fences
    /// the folder it copies into, and the root's key
    /// ([`ROOT_KEY`](crate::path_gate::ROOT_KEY)) never covers the tree.
    /// `cutoff` ends the admission earlier than its own deadline, as the
    /// gate's cutoff does.
    pub(crate) async fn admit_mutation(
        &self,
        workspace: &Arc<Workspace>,
        op: crate::path_gate::Op,
        prefixes: &[String],
        exact: &[String],
        cutoff: Option<tokio::time::Instant>,
    ) -> Result<MutationPaths, crate::path_gate::Refused<chan_workspace::ChanError>> {
        let docs = &self.doc_sessions;
        docs.ensure_inventory(workspace).await;
        let inventory = || self.mutation_inventory(prefixes, exact);
        let claim = |_: &[String]| {
            let indexed = docs.indexed_paths(prefixes)?;
            docs.try_claim(prefixes, &indexed)
        };
        let admitted = self
            .gate
            .admit_mutation(op, cutoff, inventory, claim)
            .await?;
        Ok(MutationPaths {
            keys: admitted.keys,
            _claim: admitted.claim,
            lease: admitted.lease,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Minimal `AppState` builder for tests that exercise the
    //! middleware / handlers but don't need a real workspace on disk.
    //! The `workspace_cell` is intentionally left `None`: callers that
    //! try to reach into it receive `StateAccessError::Missing`.
    //!
    //! The `Library` is opened against a tempfile so that
    //! `list_workspaces` returns an empty Vec and registry writes don't
    //! pollute the developer's `~/.chan/config.toml`.

    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::time::Duration;

    use chan_workspace::Library;
    use tokio::sync::{broadcast, watch};

    use super::AppState;
    use crate::self_writes::SelfWrites;
    use crate::terminal_sessions::{Registry as TerminalRegistry, RegistryConfig};
    use crate::{EditorPrefs, ServerConfig};

    /// How long a handler is driven while the blocking pool is held. A
    /// handler whose work waits on the pool cannot finish in any amount of
    /// time, so this bounds only how long a chain of other awaits can hide
    /// inline work from the pin.
    const HELD_FOR: Duration = Duration::from_millis(50);

    /// Drive a handler while the runtime's sole blocking worker is occupied,
    /// and fail if it completes. The caller must use a runtime with
    /// `max_blocking_threads(1)`.
    ///
    /// The handler is polled again each time it is woken during `HELD_FOR`,
    /// so work behind a yield or another await that needs no pool thread
    /// completes, and fails, while the pool is held. Work done inline right
    /// before or right after the handler awaits a pool task is invisible
    /// here: the handler is pending either way. A route whose work has an
    /// effect a test can observe proves those two cases with
    /// [`assert_uses_blocking_pool_with_effect`].
    pub async fn assert_uses_blocking_pool<F: std::future::Future>(future: F) -> F::Output {
        pin_blocking_pool(future, None).await
    }

    /// [`assert_uses_blocking_pool`], plus proof from the handler's effect
    /// that its work ran on the pool and nowhere else. `effect` reports
    /// whether that work has happened (the created file exists, the deleted
    /// one is gone). It must be false once the handler has been driven with
    /// the pool held, which fails work done inline before a pool await. The
    /// pool is then released and drained while the handler goes unpolled,
    /// and it must be true, which fails work done inline after a pool await:
    /// that runs only when the handler is polled again. The handler must
    /// queue its blocking work while the pool is held, as a route that
    /// awaits `run_blocking` directly does.
    pub async fn assert_uses_blocking_pool_with_effect<F: std::future::Future>(
        future: F,
        effect: impl Fn() -> bool,
    ) -> F::Output {
        pin_blocking_pool(future, Some(&effect)).await
    }

    async fn pin_blocking_pool<F: std::future::Future>(
        future: F,
        effect: Option<&dyn Fn() -> bool>,
    ) -> F::Output {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        tokio::pin!(future);
        let completed_while_held = tokio::time::timeout(HELD_FOR, future.as_mut())
            .await
            .is_ok();
        let effect_while_held = effect.is_some_and(|effect| effect());
        release_tx.send(()).unwrap();
        assert!(
            !completed_while_held,
            "blocking handler completed on the runtime thread while the blocking pool was occupied"
        );
        assert!(
            !effect_while_held,
            "blocking handler's work took effect while the blocking pool was occupied, \
             so it ran on the runtime thread"
        );
        tokio::time::timeout(Duration::from_secs(5), blocker)
            .await
            .unwrap()
            .unwrap();
        if let Some(effect) = effect {
            // One blocking thread runs its queue in order, so a task queued
            // now runs after everything the handler queued while the pool was
            // held, and the handler is not polled while this waits.
            tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(|| ()))
                .await
                .unwrap()
                .unwrap();
            assert!(
                effect(),
                "blocking handler's work had not taken effect once the blocking pool drained, \
                 so it runs on the runtime thread when the handler is polled"
            );
        }
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("handler did not complete after the blocking pool was released")
    }

    /// A distinct tenant handle over one lane shared by the whole test
    /// binary. Per-call lanes would spawn two OS threads for every test that
    /// builds an `AppState` and never join them, since a test state has no
    /// teardown point. Sharing one lane keeps that bounded while still giving
    /// each caller its own tenant identity, which is the property the
    /// admission contract actually depends on.
    pub fn make_test_bulk_transfer_tenant() -> crate::bulk_transfer::BulkTransferTenant {
        static LANE: OnceLock<Arc<crate::bulk_transfer::BulkTransferLane>> = OnceLock::new();
        LANE.get_or_init(crate::bulk_transfer::BulkTransferLane::new)
            .tenant()
    }

    /// What a test state owns for its fixture: the private directory its
    /// library keeps the registry in, and the sender of its shutdown
    /// channel, which no test trips. Both go when the state's last owner
    /// drops it, so the directory is removed and the receiver sees the
    /// channel close.
    #[derive(Default)]
    pub struct TestFixture {
        _registry_dir: Option<tempfile::TempDir>,
        _shutdown_tx: Option<watch::Sender<bool>>,
    }

    /// Owned workspace-less state rooted at the caller's fixture directory.
    /// Callers can override fields before wrapping it in an Arc.
    pub fn base_app_state(library: Library, workspace_root: PathBuf) -> AppState {
        base_app_state_under(library, workspace_root, ServerConfig::default())
    }

    /// [`base_app_state`] under `server_config`, from which the terminal
    /// registry takes its settings as a served tenant's does.
    fn base_app_state_under(
        library: Library,
        workspace_root: PathBuf,
        server_config: ServerConfig,
    ) -> AppState {
        let terminal = server_config.terminal.clone();
        let (events_tx, _) = broadcast::channel::<String>(1);
        let (index_events_tx, _) = broadcast::channel::<chan_workspace::WatchEvent>(1);
        // Tests don't run the signal watcher, so nothing trips this
        // channel: the receiver stays on `false` while the state, which
        // owns the sender, lives.
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // A test state serves at once, as a tenant serves once its records
        // are loaded.
        let gate = crate::path_gate::PathGate::new();
        gate.enable();
        AppState {
            library,
            unserve: chan_library::UnserveScope::Unsupported,
            workspace_root: workspace_root.clone(),
            workspace_cell: Arc::new(tokio::sync::RwLock::new(None)),
            token: None,
            prefix: Arc::from(""),
            settings_disabled: false,
            events_tx,
            index_events_tx,
            server_config: Mutex::new(server_config),
            editor_prefs: Mutex::new(EditorPrefs::default()),
            config_revision: AtomicU64::new(1),
            config_write_serial: Mutex::new(()),
            self_writes: Arc::new(SelfWrites::new()),
            last_activity: Arc::new(AtomicU64::new(0)),
            terminal_sessions: Arc::new(TerminalRegistry::new(RegistryConfig {
                workspace_root,
                mcp_socket_path: None,
                control_socket: chan_library::terminal_sessions::ControlSocketEnv::None,
                terminal,
            })),
            doc_sessions: Arc::new(crate::path_gate::doc_sessions::DocRegistry::with_gate(
                Arc::clone(&gate),
            )),
            scene_sessions: Arc::new(crate::path_gate::scene_sessions::SceneRegistry::with_gate(
                Arc::clone(&gate),
            )),
            provisional_folders: Arc::default(),
            gate,
            shutdown_rx,
            scope_registry: Arc::new(crate::bus::ScopeRegistry::new()),
            survey_bus: Arc::new(crate::survey::SurveyBus::new()),
            window_bus: Arc::new(crate::window_bus::WindowBus::new()),
            handover_bus: Arc::new(crate::handover_bus::HandoverBus::new()),
            ephemeral_sessions: Mutex::new(HashMap::new()),
            ephemeral_files_sessions: Mutex::new(HashMap::new()),
            terminal_session_dir: None,
            window_presence: Arc::new(crate::window_presence::WindowPresence::new()),
            session_registry: Arc::new(crate::session_presence::SessionRegistry::new()),
            client_sessions: Default::default(),
            pending_window_commands: std::sync::Arc::new(Default::default()),
            window_transfers: Arc::new(crate::window_transfers::WindowTransfers::new()),
            window_titles: Arc::new(crate::window_titles::WindowTitles::new()),
            bulk_transfer: make_test_bulk_transfer_tenant(),
            transfers: Arc::default(),
            instance_id: "test-instance".to_string(),
            tenant_stop: Arc::default(),
            editor_hold_in_flight: std::sync::atomic::AtomicBool::new(false),
            reopen_owed: std::sync::atomic::AtomicBool::new(false),
            standalone_files: None,
            test_fixture: TestFixture {
                _registry_dir: None,
                _shutdown_tx: Some(shutdown_tx),
            },
        }
    }

    /// Attach an already-open workspace and indexer to the base's index channel.
    /// The caller can seed and index its workspace before starting the indexer.
    pub fn workspace_app_state(
        library: Library,
        workspace_root: PathBuf,
        workspace: Arc<chan_workspace::Workspace>,
    ) -> AppState {
        let base = base_app_state(library, workspace_root);
        let indexer = Arc::new(crate::path_gate::indexer::Indexer::spawn(
            workspace.clone(),
            base.index_events_tx.subscribe(),
            false,
            chan_workspace::SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            base.events_tx.clone(),
        ));
        AppState {
            workspace_cell: Arc::new(tokio::sync::RwLock::new(Some(super::WorkspaceCell {
                workspace,
                watch_handle: None,
                indexer,
            }))),
            ..base
        }
    }

    /// Build an `AppState` with the two policy bools set to the
    /// requested values and everything else stubbed to defaults.
    /// The returned `AppState` is safe to wrap in `Arc` and hand to
    /// axum extractors; workspace access returns `StateAccessError::Missing`.
    pub fn make_test_state(settings_disabled: bool) -> Arc<AppState> {
        make_test_state_with_transfer_max_bytes(settings_disabled, None)
    }

    /// Build a workspace-less test state with an explicit transfer ceiling.
    pub fn make_test_state_with_transfer_max_bytes(
        settings_disabled: bool,
        transfer_max_bytes: Option<u64>,
    ) -> Arc<AppState> {
        make_test_state_inner(
            settings_disabled,
            transfer_max_bytes,
            None,
            ServerConfig::default(),
        )
    }

    /// Build a workspace-less test state whose `/api` surface is bearer-gated,
    /// so a test can tell an admitted request apart from one the token check
    /// never ran on. The tokenless builders leave `auth_middleware` a no-op.
    pub fn make_test_state_with_token(token: &str) -> Arc<AppState> {
        make_test_state_inner(
            false,
            None,
            Some(token.to_string()),
            ServerConfig::default(),
        )
    }

    /// `make_test_state` with program status on, in the server config and in
    /// the registry built from it, for the tests of that feature: it is off
    /// unless a config says otherwise.
    #[cfg(unix)]
    pub fn make_test_state_with_program_status() -> Arc<AppState> {
        let mut server_config = ServerConfig::default();
        server_config.terminal.program_status = true;
        make_test_state_inner(false, None, None, server_config)
    }

    fn make_test_state_inner(
        settings_disabled: bool,
        transfer_max_bytes: Option<u64>,
        token: Option<String>,
        server_config: ServerConfig,
    ) -> Arc<AppState> {
        // The library writes its registry under this directory, so the
        // state owns it (`TestFixture`) for as long as anything holds the
        // state.
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_path = tmp.path().join("config.toml");
        if let Some(max_bytes) = transfer_max_bytes {
            std::fs::write(
                &config_path,
                format!("workspaces = []\n[transfer]\nmax_bytes = {max_bytes}\n"),
            )
            .expect("write transfer config");
        }
        let lib = Library::open_at(config_path).expect("open library");
        let mut state = base_app_state_under(lib, PathBuf::from("/dev/null"), server_config);
        state.settings_disabled = settings_disabled;
        state.token = token;
        state.test_fixture._registry_dir = Some(tmp);
        Arc::new(state)
    }

    /// A test state owns its registry directory and its shutdown sender for
    /// as long as any owner holds it: registry writes persist and reopen,
    /// and the receiver stays open on `false`. Once the last owner drops,
    /// the directory is gone from disk and the receiver sees the channel
    /// close.
    #[test]
    fn a_test_state_owns_its_registry_directory_and_shutdown_sender() {
        let state = make_test_state(false);
        let config_path = state.library.config_path();
        let registry_dir = config_path
            .parent()
            .expect("registry directory")
            .to_path_buf();
        assert!(
            registry_dir.starts_with(std::env::temp_dir()),
            "fixture: the registry directory is private to the test's temp root"
        );
        let shutdown = state.shutdown_rx.clone();
        let retained = state.clone();
        drop(state);
        assert!(
            registry_dir.is_dir(),
            "a retained owner keeps the registry directory"
        );

        // A registry write recreates a missing directory, so the check
        // above, not this write, is what shows the state still owns it.
        let workspace = tempfile::tempdir().expect("workspace root");
        let registered = retained
            .library
            .register_workspace(workspace.path())
            .expect("a retained owner writes the registry");
        let reopened = Library::open_at(config_path).expect("reopen the registry");
        assert!(
            reopened
                .list_workspaces()
                .iter()
                .any(|known| known.root_path == registered.root_path),
            "a registry write persists and reopens while an owner holds the state"
        );
        drop(reopened);
        assert!(
            !*shutdown.borrow(),
            "nothing trips a test state's shutdown channel"
        );
        assert!(
            shutdown.has_changed().is_ok(),
            "the shutdown sender lives while an owner holds the state"
        );

        drop(retained);
        assert!(
            !registry_dir.exists(),
            "the last owner's drop removes the registry directory"
        );
        assert!(
            shutdown.has_changed().is_err(),
            "the shutdown receiver sees the channel close with the last owner"
        );
    }

    /// The provisional folders: a folder is settled for a mark only while no
    /// hold names it and no hold of a folder was let go since the mark. A
    /// hold of `t` and `t/tasks` leaves `t/tasks` unsettled and `u` settled; a
    /// second hold of `t/tasks`, taken and let go, leaves it unsettled for a
    /// mark taken after that, by the first hold; once the first is let go too,
    /// it is unsettled for a mark taken before that release and settled for
    /// one taken after; and a hold of no folder, taken and let go, moves no
    /// mark.
    #[test]
    fn a_provisional_folder_is_settled_only_with_no_hold_and_no_release_since_a_mark() {
        let folders = Arc::new(super::ProvisionalFolders::default());
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let mark = folders.mark();
        let first = folders.hold(&names(&["t", "t/tasks"]));
        let first_held = (
            folders.settled_since(mark, &names(&["t/tasks"])),
            folders.settled_since(mark, &names(&["u"])),
        );
        let second = folders.hold(&names(&["t/tasks"]));
        drop(second);
        let after_second = folders.mark();
        let second_let_go = folders.settled_since(after_second, &names(&["t/tasks"]));
        drop(first);
        let after_first = folders.mark();
        let first_let_go = (
            folders.settled_since(after_second, &names(&["t/tasks"])),
            folders.settled_since(after_first, &names(&["t/tasks"])),
        );
        drop(folders.hold(&[]));
        let none_let_go = (
            folders.mark() == after_first,
            folders.settled_since(after_first, &names(&["t", "t/tasks"])),
        );
        assert_eq!(
            (first_held, second_let_go, first_let_go, none_let_go),
            ((false, true), false, (false, true), (true, true)),
            "((the first held: t/tasks settled, u settled), the second let go: t/tasks settled \
             for a mark after it, (the first let go: t/tasks settled for a mark before it, for \
             one after it), (a hold of no folder let go: the mark unmoved, t and t/tasks still \
             settled))"
        );
    }

    /// One hold of several folders names each of them: while a hold of `t`
    /// and `t/tasks` lives, a fresh mark is not settled for `u` beside
    /// `t/tasks`, in either order, nor for `t` alone, and is for `u` alone and
    /// for no folder. An empty list answers by the mark alone: once the hold
    /// is let go it is settled for the mark of then and not for a mark from
    /// before that release.
    #[test]
    fn a_provisional_hold_of_several_folders_names_each_of_them() {
        let folders = Arc::new(super::ProvisionalFolders::default());
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let held = folders.hold(&names(&["t", "t/tasks"]));
        let mark = folders.mark();
        let while_held = (
            folders.settled_since(mark, &names(&["u", "t/tasks"])),
            folders.settled_since(mark, &names(&["t/tasks", "u"])),
            folders.settled_since(mark, &names(&["t"])),
            folders.settled_since(mark, &names(&["u"])),
            folders.settled_since(mark, &[]),
        );
        drop(held);
        let let_go = (
            folders.settled_since(folders.mark(), &[]),
            folders.settled_since(mark, &[]),
        );
        assert_eq!(
            (while_held, let_go),
            ((false, false, false, true, true), (true, false)),
            "((while the hold lives: u and t/tasks, t/tasks and u, t, u, no folder), (the hold \
             let go: no folder for a mark of then, for the mark from before the release))"
        );
    }

    #[test]
    fn try_workspace_reports_missing_cell() {
        let state = make_test_state(false);

        assert!(matches!(
            state.try_workspace(),
            Err(super::StateAccessError::Missing)
        ));
    }

    /// How long the contention test's writer holds the cell if the test
    /// never releases it. Reaching it means the access parked the runtime's
    /// only thread on the writer, and the test fails.
    const WRITER_WATCHDOG: Duration = Duration::from_secs(30);

    /// A held writer makes `try_workspace` answer `Busy` without parking the
    /// runtime's only thread: the access and an unrelated task both finish
    /// while the writer still holds the cell, and the test releases the
    /// writer only after both have. A watchdog thread releases it in the
    /// test's place after [`WRITER_WATCHDOG`], and the test then fails.
    #[tokio::test(flavor = "current_thread")]
    async fn try_workspace_answers_busy_while_a_writer_holds_the_cell() {
        let state = make_test_state(false);
        let cell = state.workspace_cell.clone();
        let (held_tx, held_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _guard = cell.blocking_write();
            held_tx.send(()).expect("report the held writer");
            // The test or the watchdog sends the release; a test that
            // panics first drops its sender, which releases it as well.
            let _ = release_rx.recv();
        });
        held_rx.recv().expect("the writer holds the workspace cell");

        let rescued = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let watchdog = std::thread::spawn({
            let rescued = rescued.clone();
            let release_tx = release_tx.clone();
            move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(WRITER_WATCHDOG)
                {
                    rescued.store(true, Ordering::SeqCst);
                    let _ = release_tx.send(());
                }
            }
        });

        // The access is spawned first, so an access that blocks parks the
        // only runtime thread before the unrelated task can run.
        let access_state = state.clone();
        let access = tokio::spawn(async move { access_state.try_workspace().map(|_| ()) });
        let progress = tokio::spawn(tokio::task::yield_now());
        let access = access.await.expect("access task");
        progress.await.expect("unrelated task");
        let _ = done_tx.send(());
        let _ = release_tx.send(());
        writer.join().expect("workspace cell writer");
        watchdog.join().expect("writer watchdog");

        assert!(
            !rescued.load(Ordering::SeqCst),
            "the watchdog released the writer: the access waited for it instead of \
             answering busy (access: {access:?})"
        );
        assert!(
            matches!(access, Err(super::StateAccessError::Busy)),
            "a held writer makes the access answer busy: {access:?}"
        );
    }

    #[test]
    fn try_indexer_reports_busy_cell() {
        let state = make_test_state(false);
        let _writer = state
            .workspace_cell
            .try_write()
            .expect("workspace cell writer");

        assert!(matches!(
            state.try_indexer(),
            Err(super::StateAccessError::Busy)
        ));
    }

    /// The runtime the blocking-pool pins need: one blocking thread.
    fn one_blocking_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
    }

    /// A wrong handler: its filesystem work runs on the runtime thread behind
    /// one yield, so it is pending when first polled.
    async fn yield_then_write_inline(target: PathBuf) {
        tokio::task::yield_now().await;
        std::fs::write(target, "inline").unwrap();
    }

    #[test]
    #[should_panic(
        expected = "blocking handler completed on the runtime thread while the blocking pool was occupied"
    )]
    fn the_pin_fails_a_handler_that_yields_before_working_inline() {
        let dir = tempfile::tempdir().unwrap();
        one_blocking_thread_runtime().block_on(assert_uses_blocking_pool(yield_then_write_inline(
            dir.path().join("target.md"),
        )));
    }

    /// A wrong handler: its filesystem work runs on the runtime thread and it
    /// then awaits a pool task, so it is pending with its work already done.
    async fn write_inline_then_await_the_pool(target: PathBuf) {
        std::fs::write(target, "inline").unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
    }

    /// A wrong handler: it awaits a pool task and then does its filesystem
    /// work on the runtime thread, once it is polled again.
    async fn await_the_pool_then_write_inline(target: PathBuf) {
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        std::fs::write(target, "inline").unwrap();
    }

    /// The shape the pins exist to accept: the filesystem work is the pool
    /// task itself.
    async fn write_on_the_pool(target: PathBuf) {
        tokio::task::spawn_blocking(move || std::fs::write(target, "pooled").unwrap())
            .await
            .unwrap();
    }

    /// The plain pin's documented limit, pinned so its doc cannot drift from
    /// it: inline work beside a pool await leaves the handler pending while
    /// the pool is held, so the pin passes both wrong handlers.
    #[test]
    fn the_plain_pin_passes_inline_work_beside_a_pool_await() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before.md");
        let after = dir.path().join("after.md");
        let runtime = one_blocking_thread_runtime();
        runtime.block_on(assert_uses_blocking_pool(write_inline_then_await_the_pool(
            before.clone(),
        )));
        runtime.block_on(assert_uses_blocking_pool(await_the_pool_then_write_inline(
            after.clone(),
        )));
        assert_eq!(std::fs::read_to_string(before).unwrap(), "inline");
        assert_eq!(std::fs::read_to_string(after).unwrap(), "inline");
    }

    #[test]
    #[should_panic(expected = "work took effect while the blocking pool was occupied")]
    fn the_effect_pin_fails_inline_work_before_a_pool_await() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.md");
        one_blocking_thread_runtime().block_on(assert_uses_blocking_pool_with_effect(
            write_inline_then_await_the_pool(target.clone()),
            || target.exists(),
        ));
    }

    #[test]
    #[should_panic(expected = "work had not taken effect once the blocking pool drained")]
    fn the_effect_pin_fails_inline_work_after_a_pool_await() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.md");
        one_blocking_thread_runtime().block_on(assert_uses_blocking_pool_with_effect(
            await_the_pool_then_write_inline(target.clone()),
            || target.exists(),
        ));
    }

    #[test]
    fn the_effect_pin_passes_work_done_on_the_pool() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.md");
        one_blocking_thread_runtime().block_on(assert_uses_blocking_pool_with_effect(
            write_on_the_pool(target.clone()),
            || target.exists(),
        ));
        assert_eq!(std::fs::read_to_string(target).unwrap(), "pooled");
    }
}
