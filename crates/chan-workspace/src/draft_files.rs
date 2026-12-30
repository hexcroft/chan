//! Capability-rooted file operations for a registered workspace's drafts.
//!
//! The root is only `<metadata_key>/Drafts`, never the metadata key itself.
//! Every public path begins with one draft name and is checked against its
//! durable lifetime ID before the rooted filesystem opens it. Callers hold
//! the current `Arc<Workspace>` and a draft operation permit throughout a
//! write; this facade owns neither, so a reset cannot be bypassed through
//! an independently cached handle.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::drafts::{self, WORKSPACE_ID_FILE};
use crate::error::{ChanError, Result};
use crate::fs_ops::{self, AtomicWriteKind, AtomicWriteSink};
use crate::rooted_fs::{ListPolicy, RootedFs};
use crate::workspace::{
    BoundedFileReader, DirEntry, FileStat, TextReadEvent, Workspace, WorkspacePath, WritableFile,
};

/// One operation boundary per draft name in a live Workspace. It is not
/// process-wide state: reset drops the owner after all pinned operations
/// finish, and a new Workspace reopens the preserved marker IDs.
///
/// Locks are taken in one order: the table, then a gate's state. Nothing
/// waits or touches a file while either is held; only a lifecycle that
/// drains pins waits, on its gate's state alone.
#[derive(Default)]
pub(crate) struct DraftOperations {
    table: Arc<Mutex<DraftGateTable>>,
}

/// The gate of each draft name, and the lifetimes chan retired, by name.
///
/// A retired lifetime stays for the Workspace's life, one name and one ID
/// per retirement, and is never pruned: a caller can hold a retired ID for
/// as long as it likes before it tries the draft's lifecycle, and once the
/// lifetime's gate has given way to a later draft of the name only this
/// entry still refuses it. Only chan's own retirements go in (a
/// lifecycle's, a promotion's, a discard's), never a gate that a look at
/// the marker replaced: that look may be older than what put the gate
/// there.
#[derive(Default)]
struct DraftGateTable {
    gates: HashMap<String, Arc<DraftGate>>,
    retired: HashMap<String, HashSet<String>>,
}

impl DraftGateTable {
    fn holds_retired(&self, name: &str, id: &str) -> bool {
        self.retired.get(name).is_some_and(|ids| ids.contains(id))
    }

    fn record_retired(&mut self, name: &str, id: &str) {
        self.retired
            .entry(name.to_string())
            .or_default()
            .insert(id.to_string());
    }

    /// The gate of `name` for the lifetime `id`, which the caller read in
    /// the draft's marker. Another lifetime's gate that is pinned or
    /// closing refuses `id` as stale: the two cannot both be the draft at
    /// that name. One that is idle or retired is an earlier draft of a
    /// reused name and gives way to a new gate.
    fn gate(&mut self, name: &str, id: &str) -> Result<Arc<DraftGate>> {
        if let Some(existing) = self.gates.get(name) {
            if existing.id == id {
                return Ok(Arc::clone(existing));
            }
            if !existing.state().idle() {
                return Err(stale_draft(name));
            }
        }
        Ok(self.install(name, id, DraftGateState::default()))
    }

    fn install(&mut self, name: &str, id: &str, state: DraftGateState) -> Arc<DraftGate> {
        let gate = Arc::new(DraftGate {
            id: id.to_string(),
            state: Mutex::new(state),
            drained: Condvar::new(),
        });
        self.gates.insert(name.to_string(), Arc::clone(&gate));
        gate
    }
}

struct DraftGate {
    id: String,
    state: Mutex<DraftGateState>,
    drained: Condvar,
}

impl DraftGate {
    fn state(&self) -> MutexGuard<'_, DraftGateState> {
        lock(&self.state)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct DraftGateState {
    active: usize,
    closing: bool,
    retired: bool,
}

impl DraftGateState {
    /// Whether a new pin or lifecycle of this gate's own lifetime may start.
    /// A retired lifetime never comes back, so its holder refetches the
    /// draft; a closing one reopens if its lifecycle is dropped unfinished,
    /// so its holder retries. `retire` leaves `closing` set, which is why
    /// `retired` is looked at first.
    fn admit(&self, name: &str) -> Result<()> {
        if self.retired {
            Err(stale_draft(name))
        } else if self.closing {
            Err(busy_draft(name))
        } else {
            Ok(())
        }
    }

    /// No pin and no lifecycle that can still reopen the draft: a gate in
    /// this state is a lifetime nothing is working on.
    fn idle(&self) -> bool {
        self.active == 0 && (self.retired || !self.closing)
    }
}

/// Keeps both the draft lifetime and its owning Workspace live through an
/// HTTP request, a WebSocket push or a background writer.
pub struct DraftPin {
    /// Held, never read. A storage reset, a metadata import or a close
    /// waits for the Workspace's last strong reference to drop, so while
    /// the pin lives the Workspace, and the writer lock it owns, are not
    /// let go under the read or write the pin guards.
    _workspace: Arc<Workspace>,
    gate: Arc<DraftGate>,
    name: String,
    id: String,
}

impl DraftPin {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for DraftPin {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.active -= 1;
        if state.active == 0 {
            self.gate.drained.notify_all();
        }
    }
}

/// Exclusive draft boundary. The server settles live authority while this
/// is held, then publishes discard or promotion and retires the lifetime.
/// Dropping an unfinished boundary reopens the still-live source.
pub struct DraftLifecycle {
    workspace: Arc<Workspace>,
    table: Arc<Mutex<DraftGateTable>>,
    gate: Arc<DraftGate>,
    name: String,
    id: String,
    finished: bool,
}

impl DraftLifecycle {
    pub(crate) fn workspace(&self) -> &Arc<Workspace> {
        &self.workspace
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The source was durably removed or moved. Old pins now refuse even
    /// if a new draft reuses its visible name, and so does a try for this
    /// lifetime, however many drafts take the name after it.
    pub fn retire(&mut self) {
        let mut table = lock(&self.table);
        table.record_retired(&self.name, &self.id);
        let mut state = self.gate.state();
        state.retired = true;
        self.finished = true;
        self.gate.drained.notify_all();
    }
}

impl Drop for DraftLifecycle {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = self.gate.state();
            state.closing = false;
            self.gate.drained.notify_all();
        }
    }
}

impl DraftOperations {
    fn table(&self) -> MutexGuard<'_, DraftGateTable> {
        lock(&self.table)
    }

    fn lifecycle(
        &self,
        workspace: Arc<Workspace>,
        gate: Arc<DraftGate>,
        name: &str,
        id: &str,
    ) -> DraftLifecycle {
        DraftLifecycle {
            workspace,
            table: Arc::clone(&self.table),
            gate,
            name: name.to_string(),
            id: id.to_string(),
            finished: false,
        }
    }

    pub(crate) fn pin(&self, workspace: Arc<Workspace>, name: &str, id: &str) -> Result<DraftPin> {
        let mut table = self.table();
        if table.holds_retired(name, id) {
            return Err(stale_draft(name));
        }
        let gate = table.gate(name, id)?;
        {
            let mut state = gate.state();
            state.admit(name)?;
            state.active += 1;
        }
        drop(table);
        Ok(DraftPin {
            _workspace: workspace,
            gate,
            name: name.to_string(),
            id: id.to_string(),
        })
    }

    /// This wait runs on the server's blocking pool. A long upload gets
    /// five seconds to finish; on timeout the source remains writable.
    /// Another lifecycle of the same lifetime is not waited for: it may
    /// still retire the draft, so the caller hears busy at once.
    pub(crate) fn begin(
        &self,
        workspace: Arc<Workspace>,
        name: &str,
        id: &str,
    ) -> Result<DraftLifecycle> {
        let gate = {
            let mut table = self.table();
            if table.holds_retired(name, id) {
                return Err(stale_draft(name));
            }
            let gate = table.gate(name, id)?;
            let mut state = gate.state();
            state.admit(name)?;
            state.closing = true;
            drop(state);
            gate
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = gate.state();
        while state.active > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.closing = false;
                gate.drained.notify_all();
                return Err(busy_draft(name));
            }
            let (next, _) = gate
                .drained
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
        drop(state);
        Ok(self.lifecycle(workspace, gate, name, id))
    }

    /// [`begin`](Self::begin) for a caller that holds other locks: it looks
    /// at no file and never waits. `None` while a pin is live or another
    /// lifecycle of this lifetime is closing, with the draft left as it was,
    /// so the caller can let its locks go and try again.
    ///
    /// Memory alone cannot tell which lifetime the marker holds, so a gate
    /// of another lifetime gives way only once it is retired: one that is
    /// merely idle may be the draft on disk, and `id` a stale caller's.
    pub(crate) fn try_begin(
        &self,
        workspace: Arc<Workspace>,
        name: &str,
        id: &str,
    ) -> Result<Option<DraftLifecycle>> {
        let mut table = self.table();
        if table.holds_retired(name, id) {
            return Err(stale_draft(name));
        }
        let closing = || DraftGateState {
            closing: true,
            ..DraftGateState::default()
        };
        let gate = match table.gates.get(name) {
            Some(existing) if existing.id == id => {
                let gate = Arc::clone(existing);
                let mut state = gate.state();
                if state.retired {
                    return Err(stale_draft(name));
                }
                if state.closing || state.active > 0 {
                    return Ok(None);
                }
                state.closing = true;
                drop(state);
                gate
            }
            Some(existing) => {
                let gives_way = existing.state().retired;
                if !gives_way {
                    return Err(stale_draft(name));
                }
                table.install(name, id, closing())
            }
            None => table.install(name, id, closing()),
        };
        drop(table);
        Ok(Some(self.lifecycle(workspace, gate, name, id)))
    }

    /// The draft `name`'s marker was just read to hold the lifetime `id`.
    /// An idle gate of another lifetime gives way to a gate of `id`, so a
    /// try for that other lifetime is stale and one for `id` can start. A
    /// gate that is pinned, or closing under a lifecycle that can still
    /// reopen it, is left as it is: whatever is working on it meets the
    /// marker itself. A retired `id` never gets a gate back, and the
    /// lifetime given way is not recorded as retired: the look that read
    /// `id` may be older than the one that put that gate there.
    pub(crate) fn observe_id(&self, name: &str, id: &str) {
        let mut table = self.table();
        if table.holds_retired(name, id) {
            return;
        }
        if let Some(existing) = table.gates.get(name) {
            if existing.id == id {
                return;
            }
            let state = existing.state();
            if state.active > 0 {
                return;
            }
            if state.closing && !state.retired {
                return;
            }
        }
        table.install(name, id, DraftGateState::default());
    }

    /// The lifetime `id` no longer has the name `name`: chan removed it,
    /// and a lifetime ID never comes back. It is retired for good, whatever
    /// gate the name has now.
    pub(crate) fn observe_absent(&self, name: &str, id: &str) {
        let mut table = self.table();
        table.record_retired(name, id);
        if let Some(gate) = table.gates.get(name).filter(|gate| gate.id == id) {
            gate.state().retired = true;
        }
    }
}

pub(crate) fn stale_draft(name: &str) -> ChanError {
    ChanError::StaleDraft {
        name: name.to_string(),
    }
}

fn busy_draft(name: &str) -> ChanError {
    ChanError::BusyDraft {
        name: name.to_string(),
    }
}

pub struct DraftFiles {
    fs: RootedFs,
}

impl DraftFiles {
    pub(crate) fn open(root: &Path, transfer_max_bytes: u64) -> Result<Self> {
        Ok(Self {
            fs: RootedFs::open(root.to_path_buf(), transfer_max_bytes)?,
        })
    }

    pub fn root(&self) -> &Path {
        self.fs.root()
    }

    pub fn transfer_max_bytes(&self) -> u64 {
        self.fs.transfer_max_bytes()
    }

    pub fn check_file(&self, rel: &str, draft_id: &str) -> Result<String> {
        self.checked(rel, draft_id, true)
    }

    pub fn check_dir(&self, rel: &str, draft_id: &str) -> Result<String> {
        self.checked(rel, draft_id, false)
    }

    fn checked(&self, rel: &str, draft_id: &str, require_file: bool) -> Result<String> {
        self.fs.ensure_root_available()?;
        let rel = fs_ops::rel_path_text(&fs_ops::validate_rel(rel)?);
        let mut parts = rel.split('/');
        let name = parts.next().ok_or(ChanError::PathEmpty)?;
        drafts::validate_name(name)?;
        let next = parts.next();
        if require_file && next.is_none() {
            return Err(ChanError::PathEmpty);
        }
        if next.is_some_and(|part| part.eq_ignore_ascii_case(WORKSPACE_ID_FILE)) {
            return Err(ChanError::ProtectedPath(rel));
        }
        let marker = format!("{name}/{WORKSPACE_ID_FILE}");
        match self.fs.classify_workspace_path(&marker)? {
            WorkspacePath::Regular(stat) if stat.size == 68 => {}
            _ => {
                return Err(ChanError::DraftBroken {
                    name: name.to_string(),
                    message: "draft identity marker is missing or invalid".into(),
                })
            }
        }
        let marker_bytes = self.fs.read(&marker)?;
        let marker_text =
            std::str::from_utf8(&marker_bytes).map_err(|_| ChanError::DraftBroken {
                name: name.to_string(),
                message: "draft identity marker is not UTF-8".into(),
            })?;
        let actual = drafts::parse_workspace_id(name, marker_text)?;
        if actual != draft_id {
            return Err(stale_draft(name));
        }
        Ok(rel)
    }

    pub fn list(&self, dir: &str, draft_id: &str) -> Result<Vec<DirEntry>> {
        let dir = self.check_dir(dir, draft_id)?;
        let mut entries = self.fs.list_with(
            &dir,
            ListPolicy {
                hide_internal_top_level: false,
                skip_non_utf8: true,
            },
        )?;
        if !dir.contains('/') {
            entries.retain(|entry| !entry.name.eq_ignore_ascii_case(WORKSPACE_ID_FILE));
        }
        Ok(entries)
    }

    pub fn classify(&self, rel: &str, draft_id: &str) -> Result<WorkspacePath> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.classify_workspace_path(&rel)
    }

    pub fn stat(&self, rel: &str, draft_id: &str) -> Result<FileStat> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.stat(&rel)
    }

    pub fn sniff_is_text(&self, rel: &str, draft_id: &str) -> bool {
        self.check_file(rel, draft_id)
            .is_ok_and(|rel| self.fs.sniff_is_text(&rel))
    }

    pub fn read(&self, rel: &str, draft_id: &str) -> Result<Vec<u8>> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.read(&rel)
    }

    pub fn read_text_with_stat(&self, rel: &str, draft_id: &str) -> Result<(String, FileStat)> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.read_text_with_stat(&rel)
    }

    pub fn read_text_with_stat_chunked<F>(
        &self,
        rel: &str,
        draft_id: &str,
        chunk_size: usize,
        on_event: F,
    ) -> Result<()>
    where
        F: FnMut(TextReadEvent<'_>) -> bool,
    {
        let rel = self.check_file(rel, draft_id)?;
        self.fs
            .read_text_with_stat_chunked(&rel, chunk_size, on_event)
    }

    pub fn read_bytes_bounded(&self, rel: &str, draft_id: &str) -> Result<BoundedFileReader> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.read_bytes_bounded(&rel)
    }

    pub fn read_bytes_bounded_slice(
        &self,
        rel: &str,
        draft_id: &str,
        start: u64,
        len: u64,
    ) -> Result<BoundedFileReader> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.read_bytes_bounded_slice(&rel, start, len)
    }

    pub fn ensure_writable(&self, rel: &str, draft_id: &str) -> Result<WritableFile> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.ensure_writable(&rel)
    }

    /// The file a write at `rel` would replace, by a look that makes no
    /// folder ([`crate::Workspace::writable_target`]).
    pub fn writable_target(&self, rel: &str, draft_id: &str) -> Result<WritableFile> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.writable_target(&rel)
    }

    pub fn write_text(&self, rel: &str, draft_id: &str, content: &str) -> Result<()> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.write_text(&rel, content)
    }

    pub fn write_text_if_unchanged(
        &self,
        rel: &str,
        draft_id: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> Result<()> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs
            .write_text_if_unchanged(&rel, expected_mtime_ns, expected_disk, content)
    }

    pub fn write_atomic_stream<F>(
        &self,
        rel: &str,
        draft_id: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.write_atomic_stream(&rel, kind, feed)
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream) for a write judged
    /// create-only: the file takes its name only where nothing has it, so a
    /// file put at the path after the caller's look is kept and the write is
    /// [`ChanError::WriteConflict`], naming that file's time.
    pub fn write_atomic_stream_create_only<F>(
        &self,
        rel: &str,
        draft_id: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let rel = self.check_file(rel, draft_id)?;
        self.fs
            .write_atomic_stream_as(&rel, kind, fs_ops::Publication::CreateOnly, feed)
    }

    pub fn create_text_new(&self, rel: &str, draft_id: &str, content: &str) -> Result<()> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.create_text_new(&rel, content)
    }

    pub fn create_bytes(&self, rel: &str, draft_id: &str, content: &[u8]) -> Result<()> {
        let rel = self.check_file(rel, draft_id)?;
        self.fs.create_bytes(&rel, content)
    }

    /// Absolute path for same-machine terminal delivery after validation.
    pub fn terminal_path(&self, rel: &str, draft_id: &str) -> Result<PathBuf> {
        let rel = self.check_file(rel, draft_id)?;
        if !matches!(
            self.fs.classify_workspace_path(&rel)?,
            WorkspacePath::Regular(_)
        ) {
            return Err(ChanError::NotFound(format!(
                "not a regular draft file: {rel}"
            )));
        }
        self.fs.resolve_physical_path(&rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Library;

    #[test]
    fn facade_reaches_only_the_named_live_draft_and_hides_its_marker() {
        let config = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.create_draft_dir("a").unwrap();
        workspace.create_draft_dir("b").unwrap();
        let a_id = workspace.draft_id("a").unwrap();
        let files = workspace.draft_files().unwrap();

        files.create_text_new("a/draft.md", &a_id, "# a\n").unwrap();
        files
            .create_bytes("a/image.png", &a_id, &[1, 2, 3])
            .unwrap();
        assert_eq!(
            files.read_text_with_stat("a/draft.md", &a_id).unwrap().0,
            "# a\n"
        );
        assert_eq!(files.read("a/image.png", &a_id).unwrap(), [1, 2, 3]);
        assert_eq!(
            files.terminal_path("a/image.png", &a_id).unwrap(),
            workspace.drafts_dir().join("a/image.png")
        );
        assert!(!files
            .list("a", &a_id)
            .unwrap()
            .iter()
            .any(|e| e.name == WORKSPACE_ID_FILE));
        assert!(matches!(
            files.read("a/.chan-draft-id", &a_id),
            Err(ChanError::ProtectedPath(_))
        ));
        assert!(matches!(
            files.read("a/.CHAN-DRAFT-ID", &a_id),
            Err(ChanError::ProtectedPath(_))
        ));
        assert!(matches!(
            files.create_bytes("a/.CHAN-DRAFT-ID", &a_id, b"replacement"),
            Err(ChanError::ProtectedPath(_))
        ));
        #[cfg(target_os = "linux")]
        {
            std::fs::write(workspace.drafts_dir().join("a/.CHAN-DRAFT-ID"), b"other").unwrap();
            assert!(!files
                .list("a", &a_id)
                .unwrap()
                .iter()
                .any(|entry| entry.name.eq_ignore_ascii_case(WORKSPACE_ID_FILE)));
        }
        assert!(files.read("b/draft.md", &a_id).is_err());
        assert!(files.read("../token", &a_id).is_err());
        assert!(matches!(
            files.check_file("a/\0marked.md", &a_id),
            Err(ChanError::PathEscape)
        ));
        assert!(!root.path().join("Drafts").exists());
    }

    #[test]
    fn draft_lifecycle_timeout_is_busy_while_the_lifetime_survives() {
        let config = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.create_draft_dir("a").unwrap();
        let id = workspace.draft_id("a").unwrap();
        let operations = DraftOperations::default();
        let held = operations.pin(workspace.clone(), "a", &id).unwrap();

        let result = operations.begin(workspace.clone(), "a", &id);
        assert!(result.err().unwrap().to_string().contains("busy"));
        drop(held);
        assert!(operations.pin(workspace, "a", &id).is_ok());
    }

    /// A registered workspace holding the draft `a`, and that draft's
    /// lifetime ID.
    fn one_draft() -> (tempfile::TempDir, tempfile::TempDir, Arc<Workspace>, String) {
        let config = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.create_draft_dir("a").unwrap();
        let id = workspace.draft_id("a").unwrap();
        (config, root, workspace, id)
    }

    /// What a try answered, for an assertion's message.
    fn told(tried: &Result<Option<DraftLifecycle>>) -> String {
        match tried {
            Ok(Some(_)) => "a lifecycle".to_string(),
            Ok(None) => "none".to_string(),
            Err(error) => format!("{error:?}"),
        }
    }

    /// A try while a pin is live answers `None` and leaves the draft open:
    /// another pin is taken, and once every pin is gone the try takes the
    /// lifecycle.
    #[test]
    fn a_draft_lifecycle_try_is_none_while_a_pin_is_live_and_leaves_the_draft_open() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let held = operations.pin(workspace.clone(), "a", &id).unwrap();

        let tried = operations.try_begin(workspace.clone(), "a", &id);
        assert!(matches!(tried, Ok(None)), "while pinned: {}", told(&tried));
        let second = operations.pin(workspace.clone(), "a", &id);
        assert!(
            second.is_ok(),
            "a pin after the refused try: {:?}",
            second.err()
        );
        drop(second);
        drop(held);
        let tried = operations.try_begin(workspace, "a", &id);
        assert!(
            matches!(tried, Ok(Some(_))),
            "once unpinned: {}",
            told(&tried)
        );
    }

    /// A try while a lifecycle of the same lifetime is closing, begun or
    /// taken by an earlier try, answers `None`.
    #[test]
    fn a_draft_lifecycle_try_is_none_while_its_own_lifecycle_is_closing() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let begun = operations.begin(workspace.clone(), "a", &id).unwrap();
        let tried = operations.try_begin(workspace.clone(), "a", &id);
        assert!(matches!(tried, Ok(None)), "while begun: {}", told(&tried));
        drop(begun);
        let first = operations.try_begin(workspace.clone(), "a", &id);
        assert!(
            matches!(first, Ok(Some(_))),
            "once reopened: {}",
            told(&first)
        );
        let tried = operations.try_begin(workspace, "a", &id);
        assert!(matches!(tried, Ok(None)), "while tried: {}", told(&tried));
    }

    /// Once a lifecycle retires the lifetime, a pin, a lifecycle and a try
    /// of it are stale: the draft it named is gone for good.
    #[test]
    fn a_retired_draft_lifetime_refuses_a_pin_a_lifecycle_and_a_try_as_stale() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let mut lifecycle = operations.begin(workspace.clone(), "a", &id).unwrap();
        lifecycle.retire();
        drop(lifecycle);

        let pinned = operations.pin(workspace.clone(), "a", &id);
        assert!(
            matches!(pinned, Err(ChanError::StaleDraft { .. })),
            "pin: {:?}",
            pinned.err()
        );
        let begun = operations.begin(workspace.clone(), "a", &id);
        assert!(
            matches!(begun, Err(ChanError::StaleDraft { .. })),
            "begin: {:?}",
            begun.err()
        );
        let tried = operations.try_begin(workspace, "a", &id);
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "try: {}",
            told(&tried)
        );
    }

    /// A try for another lifetime of the name, while the lifetime that holds
    /// the name is pinned or closing, is stale and never busy: the two
    /// cannot both be the draft at that name.
    #[test]
    fn a_draft_lifecycle_try_for_another_lifetime_is_stale_while_the_name_is_pinned_or_closing() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let held = operations.pin(workspace.clone(), "a", &id).unwrap();
        let tried = operations.try_begin(workspace.clone(), "a", "another");
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "while pinned: {}",
            told(&tried)
        );
        drop(held);

        let begun = operations.begin(workspace.clone(), "a", &id).unwrap();
        let tried = operations.try_begin(workspace, "a", "another");
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "while closing: {}",
            told(&tried)
        );
        drop(begun);
    }

    /// The lifecycle a try takes closes the draft: a pin and a lifecycle of
    /// the same lifetime are busy while it is held, and once it is dropped
    /// unfinished the draft reopens to a pin.
    #[test]
    fn a_draft_lifecycle_taken_by_a_try_keeps_pins_out_as_busy_and_reopens_when_dropped() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let tried = operations.try_begin(workspace.clone(), "a", &id);
        assert!(matches!(tried, Ok(Some(_))), "{}", told(&tried));

        let pinned = operations.pin(workspace.clone(), "a", &id);
        assert!(
            matches!(pinned, Err(ChanError::BusyDraft { .. })),
            "pin: {:?}",
            pinned.err()
        );
        let begun = operations.begin(workspace.clone(), "a", &id);
        assert!(
            matches!(begun, Err(ChanError::BusyDraft { .. })),
            "begin: {:?}",
            begun.err()
        );
        drop(tried);
        let pinned = operations.pin(workspace, "a", &id);
        assert!(
            pinned.is_ok(),
            "a pin once the lifecycle is dropped: {:?}",
            pinned.err()
        );
    }

    /// A try answers at once while a pin is held on another thread: it never
    /// waits for the pin to end, which a step holding other locks cannot
    /// afford.
    #[test]
    fn a_draft_lifecycle_try_answers_at_once_while_a_pin_is_held_on_another_thread() {
        let (_config, _root, workspace, id) = one_draft();
        let held = workspace.pin_draft("a", &id).unwrap();
        let (answer_tx, answer_rx) = std::sync::mpsc::channel();
        let trying = {
            let (workspace, id) = (Arc::clone(&workspace), id.clone());
            std::thread::spawn(move || {
                let tried = workspace.try_begin_draft_lifecycle("a", &id);
                let _ = answer_tx.send(told(&tried));
            })
        };
        let answer = answer_rx.recv_timeout(Duration::from_secs(2));
        assert_eq!(
            answer,
            Ok("none".to_string()),
            "the try's answer within two seconds"
        );
        drop(held);
        trying.join().unwrap();
    }

    /// While a lifecycle that can still reopen the draft is held (a
    /// promotion, a discard or a recovery's keep before it retires), a pin
    /// and a second lifecycle of the same lifetime are busy, to be retried,
    /// not stale.
    #[test]
    fn a_draft_pin_or_lifecycle_while_its_lifecycle_can_still_reopen_is_busy() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let begun = operations.begin(workspace.clone(), "a", &id).unwrap();

        let pinned = operations.pin(workspace.clone(), "a", &id);
        assert!(
            matches!(pinned, Err(ChanError::BusyDraft { .. })),
            "pin: {:?}",
            pinned.err()
        );
        let second = operations.begin(workspace, "a", &id);
        assert!(
            matches!(second, Err(ChanError::BusyDraft { .. })),
            "begin: {:?}",
            second.err()
        );
        drop(begun);
    }

    /// A pin or a lifecycle for another lifetime of the name, while the
    /// lifetime that holds it is closing, is stale and never busy: retrying
    /// it cannot help.
    #[test]
    fn a_draft_pin_or_lifecycle_for_another_lifetime_while_the_name_is_closing_is_stale() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let begun = operations.begin(workspace.clone(), "a", &id).unwrap();

        let pinned = operations.pin(workspace.clone(), "a", "another");
        assert!(
            matches!(pinned, Err(ChanError::StaleDraft { .. })),
            "pin: {:?}",
            pinned.err()
        );
        let second = operations.begin(workspace, "a", "another");
        assert!(
            matches!(second, Err(ChanError::StaleDraft { .. })),
            "begin: {:?}",
            second.err()
        );
        drop(begun);
    }

    /// Once the lifetime that held a name is retired, a try for the lifetime
    /// of a new draft at that name takes its lifecycle: the retired gate
    /// gives way, as it does to a pin.
    #[test]
    fn a_draft_lifecycle_try_takes_a_reused_name_once_its_old_lifetime_retired() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let mut lifecycle = operations.begin(workspace.clone(), "a", &id).unwrap();
        lifecycle.retire();

        let tried = operations.try_begin(workspace, "a", "another");
        assert!(matches!(tried, Ok(Some(_))), "{}", told(&tried));
    }

    /// A try answers from memory alone: with the draft's marker gone it
    /// still answers by its pins, `None` while one is live and a lifecycle
    /// once none is. The marker is its caller's to look at.
    #[test]
    fn a_draft_lifecycle_try_answers_from_memory_with_the_marker_gone() {
        let (_config, _root, workspace, id) = one_draft();
        let held = workspace.pin_draft("a", &id).unwrap();
        std::fs::remove_file(workspace.drafts_dir().join("a").join(WORKSPACE_ID_FILE)).unwrap();

        let tried = workspace.try_begin_draft_lifecycle("a", &id);
        assert!(matches!(tried, Ok(None)), "while pinned: {}", told(&tried));
        drop(held);
        let tried = workspace.try_begin_draft_lifecycle("a", &id);
        assert!(
            matches!(tried, Ok(Some(_))),
            "once unpinned: {}",
            told(&tried)
        );
    }

    /// A stale draft's refusal tells its holder to refetch the draft's
    /// identity and a busy one's to retry the same request; the server's
    /// answers carry these words.
    #[test]
    fn a_stale_draft_says_refetch_its_identity_and_a_busy_one_says_retry() {
        assert_eq!(
            stale_draft("untitled").to_string(),
            "draft `untitled` closed or its name was reused; refetch its identity"
        );
        assert_eq!(
            busy_draft("untitled").to_string(),
            "draft `untitled` is closing or busy; retry the same lifecycle request"
        );
    }

    /// A lifetime that retired, its name since taken by another lifetime
    /// that retired too, is stale to a pin, a lifecycle and a try alike: the
    /// table's record of retired lifetimes answers before any gate does.
    #[test]
    fn a_retired_lifetime_whose_gate_gave_way_is_stale_to_a_pin_a_lifecycle_and_a_try() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        operations
            .begin(workspace.clone(), "a", &id)
            .unwrap()
            .retire();
        drop(operations.pin(workspace.clone(), "a", "next").unwrap());
        operations
            .begin(workspace.clone(), "a", "next")
            .unwrap()
            .retire();

        let pinned = operations.pin(workspace.clone(), "a", &id);
        assert!(
            matches!(pinned, Err(ChanError::StaleDraft { .. })),
            "pin: {:?}",
            pinned.err()
        );
        let begun = operations.begin(workspace.clone(), "a", &id);
        assert!(
            matches!(begun, Err(ChanError::StaleDraft { .. })),
            "begin: {:?}",
            begun.err()
        );
        let tried = operations.try_begin(workspace, "a", &id);
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "try: {}",
            told(&tried)
        );
    }

    /// A look that finds another lifetime in the marker leaves a pinned
    /// gate and a closing one as they are: a try for the lifetime seen is
    /// stale while either holds the name, and the pinned or closing
    /// lifetime carries on.
    #[test]
    fn a_lifetime_seen_on_disk_leaves_a_pinned_or_closing_gate_of_another_lifetime_alone() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        let held = operations.pin(workspace.clone(), "a", &id).unwrap();
        operations.observe_id("a", "seen");
        let tried = operations.try_begin(workspace.clone(), "a", "seen");
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "while pinned: {}",
            told(&tried)
        );
        drop(held);

        let begun = operations.begin(workspace.clone(), "a", &id).unwrap();
        operations.observe_id("a", "seen");
        let tried = operations.try_begin(workspace.clone(), "a", "seen");
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "while closing: {}",
            told(&tried)
        );
        let own = operations.try_begin(workspace.clone(), "a", &id);
        assert!(matches!(own, Ok(None)), "its own try: {}", told(&own));
        drop(begun);
        let pinned = operations.pin(workspace, "a", &id);
        assert!(pinned.is_ok(), "once reopened: {:?}", pinned.err());
    }

    /// A look that finds a new lifetime in the marker takes the name from a
    /// retired gate, so a try for any third lifetime is stale; a later look
    /// that still finds the retired lifetime gives it no gate back.
    #[test]
    fn a_lifetime_seen_on_disk_takes_a_retired_name_and_a_retired_lifetime_seen_takes_nothing() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        operations
            .begin(workspace.clone(), "a", &id)
            .unwrap()
            .retire();
        operations.observe_id("a", "next");

        let tried = operations.try_begin(workspace.clone(), "a", "third");
        assert!(
            matches!(tried, Err(ChanError::StaleDraft { .. })),
            "a third lifetime: {}",
            told(&tried)
        );
        operations.observe_id("a", &id);
        let tried = operations.try_begin(workspace, "a", "next");
        assert!(
            matches!(tried, Ok(Some(_))),
            "the lifetime seen: {}",
            told(&tried)
        );
    }

    /// A look at the marker that reads an earlier lifetime after the draft
    /// that has the name was created and seen, a stale look, never retires
    /// that draft: once it is seen again its pins and its lifecycle start.
    #[test]
    fn a_stale_look_at_an_earlier_lifetime_never_retires_the_draft_that_has_the_name() {
        let (_config, _root, workspace, id) = one_draft();
        let operations = DraftOperations::default();
        operations.observe_id("a", &id);
        operations.observe_id("a", "earlier");
        operations.observe_id("a", &id);

        let pinned = operations.pin(workspace.clone(), "a", &id);
        assert!(pinned.is_ok(), "pin: {:?}", pinned.err());
        drop(pinned);
        let tried = operations.try_begin(workspace, "a", &id);
        assert!(matches!(tried, Ok(Some(_))), "try: {}", told(&tried));
    }

    #[cfg(unix)]
    #[test]
    fn facade_refuses_symlinked_draft_content() {
        let config = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let draft = workspace.create_draft_dir("a").unwrap();
        let id = workspace.draft_id("a").unwrap();
        std::os::unix::fs::symlink(root.path(), draft.abs.join("escape")).unwrap();

        assert!(workspace
            .draft_files()
            .unwrap()
            .read("a/escape/secret.txt", &id)
            .is_err());
    }
}
