//! Reads of a tenant's workspace for the code outside the path gate.
//!
//! A [`WorkspaceReadView`] is one look at the tenant's cell
//! ([`TenantWorkspace::read_view`]): the workspace and the indexer the cell
//! held and the generation its gate was in, the three taken under one read
//! of the cell. Its methods answer with owned data: names, rows, text and
//! display strings. No workspace, handle, reader or physical path leaves it.
//!
//! A read that needs more than the workspace's own read methods (the root,
//! the library's rows, a draft's pin, the editor registries) is a trusted
//! read: its body lives in this module tree, and it runs the view's final
//! check ([`WorkspaceReadView::still_current`]) once its work is done and
//! before it answers. A view kept across a reset or an import so answers as
//! the check does, never with what it read of a workspace the cell has let
//! go.
//!
//! A binary file's body ([`BinaryBody`]), a folder's download archive and a
//! draft file's reads live here too. They read the workspace or the draft
//! pin their caller hands them and run no final check of their own.

use std::sync::Arc;

use chan_workspace::{
    BootstrapTree, ContactNode, DashboardConfig, EffectiveSearchMode, Mention, ReportFileStats,
    SearchOpts, SearchResult, TreeEntry, Workspace, WorkspaceReadiness, WorkspaceSearchRequest,
    WorkspaceSearchResult,
};

use super::indexer::{IndexStatus, Indexer, IndexerHealth};
use super::TenantWorkspace;
use crate::state::StateAccessError;

mod archive;
mod binary;
mod drafts;
mod fs_graph;
mod graph;
mod indexing;
mod library;
mod listing;
mod maintenance;
mod preflight;
mod root;
mod terminal;
mod warnings;

#[cfg(test)]
pub(in crate::path_gate) use archive::name_preflight_path;
pub(in crate::path_gate) use archive::{
    append_workspace_to_archive, verify_readable_workspace_tree,
};
pub(crate) use binary::BinaryBody;
pub(in crate::path_gate) use binary::{binary_plan_sync, strong_file_etag, BinaryPlan};
pub(crate) use drafts::DraftSource;
pub(in crate::path_gate) use drafts::{draft_binary_body, read_draft_text, stream_draft_text};
pub use fs_graph::build_fs_graph;
#[cfg(test)]
pub(crate) use graph::{path_reads, test_directory_walk_limit, test_walk_directories, tree_walks};
pub(crate) use graph::{LanguagePage, TreeWalk};
pub(crate) use library::MetadataExport;
pub(crate) use maintenance::ReportScope;
pub(crate) use terminal::{SpawnDir, TerminalAttach};
pub(crate) use warnings::WorkspaceWarning;

/// One look at a tenant's cell: the workspace and the indexer it held, and
/// the generation the tenant's gate was in, all of one cell state. Clones
/// share the pin.
#[derive(Clone)]
pub(crate) struct WorkspaceReadView {
    pinned: Arc<Workspace>,
    indexer: Arc<Indexer>,
    generation: u64,
    /// The tenant the view was taken from: the cell and the gate its final
    /// check looks at again, and what its trusted reads read beside the
    /// workspace.
    tenant: TenantWorkspace,
}

/// Why a trusted read has no answer.
#[derive(Debug)]
pub(crate) enum ReadRefused<E> {
    /// The view is no longer the cell's own: what its final check answered.
    Stale(StateAccessError),
    /// The read failed on a view that is still current.
    Failed(E),
}

impl TenantWorkspace {
    /// A view of the cell as it is now, taken without waiting: a cell a
    /// reset or an import holds is [`StateAccessError::Busy`], and an empty
    /// one is being reopened or missing, as it is to every other look at the
    /// cell. The workspace, the indexer and the gate's generation are read
    /// under one read guard of the cell, and a generation begins only under
    /// the cell's write guard, so the three are of one cell state.
    pub(crate) fn read_view(&self) -> Result<WorkspaceReadView, StateAccessError> {
        let cell = self.cell.try_read().map_err(|_| StateAccessError::Busy)?;
        let Some(cell) = cell.as_ref() else {
            return Err(self.empty_cell());
        };
        Ok(WorkspaceReadView {
            pinned: Arc::clone(&cell.workspace),
            indexer: Arc::clone(&cell.indexer),
            generation: self.gate.sampled().0,
            tenant: self.clone(),
        })
    }

    /// The view of `cell`, the tenant's cell as an operation holds it, in
    /// `generation`: the generation the operation judged the gate to be in
    /// under the cell's read guard. It is the view [`Self::read_view`] takes
    /// under such a guard, so an operation that reads the cell once writes
    /// through the workspace it took there and answers from a view of the
    /// same cell state.
    pub(in crate::path_gate) fn view_in(
        &self,
        cell: &super::WorkspaceCell,
        generation: u64,
    ) -> WorkspaceReadView {
        WorkspaceReadView {
            pinned: Arc::clone(&cell.workspace),
            indexer: Arc::clone(&cell.indexer),
            generation,
            tenant: self.clone(),
        }
    }

    /// Whether `view` was taken from this tenant, by its gate's identity. A
    /// read this tenant runs on a view refuses another tenant's view as it
    /// refuses one that is no longer current.
    fn own_view(&self, view: &WorkspaceReadView) -> Result<(), StateAccessError> {
        if Arc::ptr_eq(&self.gate, &view.tenant.gate) {
            Ok(())
        } else {
            Err(StateAccessError::Busy)
        }
    }
}

impl WorkspaceReadView {
    /// The view's final check: whether the cell still holds the workspace
    /// and the indexer the view pinned, with the gate still in the view's
    /// generation. One read of the cell, taken without waiting: a held cell
    /// and a cell in any other state are [`StateAccessError::Busy`], and an
    /// empty one is being reopened or missing.
    ///
    /// The indexer and the generation are compared beside the workspace
    /// because a reset or an import that could not go through puts the same
    /// workspace back with a fresh indexer in a new generation: a view from
    /// before it is not current, though the workspace it pins is the cell's.
    pub(in crate::path_gate) fn still_current(&self) -> Result<(), StateAccessError> {
        let tenant = &self.tenant;
        let cell = tenant.cell.try_read().map_err(|_| StateAccessError::Busy)?;
        let Some(cell) = cell.as_ref() else {
            return Err(tenant.empty_cell());
        };
        if Arc::ptr_eq(&cell.workspace, &self.pinned)
            && Arc::ptr_eq(&cell.indexer, &self.indexer)
            && tenant.gate.sampled().0 == self.generation
        {
            Ok(())
        } else {
            Err(StateAccessError::Busy)
        }
    }

    /// The answer of a trusted read whose work came to `outcome`: the final
    /// check's refusal where the view is no longer current, whatever the
    /// work came to, else the outcome. A read that failed because its
    /// workspace left the cell so answers as the check does.
    fn settle<T, E>(&self, outcome: Result<T, E>) -> Result<T, ReadRefused<E>> {
        self.still_current().map_err(ReadRefused::Stale)?;
        outcome.map_err(ReadRefused::Failed)
    }

    /// The workspace the view pins and the generation its gate was in, the
    /// two of one cell state: what an operation of this module tree runs on
    /// where the command it serves was given the view.
    pub(in crate::path_gate) fn pinned_in(&self) -> (&Arc<Workspace>, u64) {
        (&self.pinned, self.generation)
    }

    /// The structural spine of the workspace root
    /// ([`Workspace::bootstrap`]). Blocking: it walks the root.
    pub(crate) fn bootstrap(&self) -> chan_workspace::Result<BootstrapTree> {
        self.pinned.bootstrap()
    }

    /// The names of the directories the workspace's listing walk admits,
    /// one at each step: `.git`, `.chan` and reserved atomic-write subtrees
    /// are not entered. No listing of the tree is built and no entry is
    /// counted: the walk of the physical root advances only as a name is
    /// taken, on the thread that takes it. A name that is not Unicode is
    /// spelled as the walk's own filter spells it.
    ///
    /// It runs no final check. The names serve the look an operation takes
    /// before its write, and the operation judges the gate's life again
    /// after the look ([`TenantWorkspace::open_in`]).
    pub(in crate::path_gate) fn directory_names(&self) -> impl Iterator<Item = String> {
        chan_workspace::fs_ops::walk_workspace(self.pinned.root())
            .filter(|entry| entry.file_type().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
    }
}

/// The workspace's own read methods, each answered by the pinned workspace
/// or indexer as it is, with no final check: what they read is the
/// workspace's own, and none of it is a physical path, a handle or a row of
/// the library. Those that touch the disk or the index block, and are
/// called on the blocking pool.
impl WorkspaceReadView {
    /// The workspace's readiness ([`Workspace::readiness`]).
    pub(crate) fn readiness(&self) -> WorkspaceReadiness {
        self.pinned.readiness()
    }

    /// The index status of the pinned indexer ([`Indexer::snapshot`]).
    pub(crate) fn index_status(&self) -> IndexStatus {
        self.indexer.snapshot()
    }

    /// The health of the pinned indexer ([`Indexer::health_snapshot`]).
    pub(crate) fn index_health(&self) -> IndexerHealth {
        self.indexer.health_snapshot()
    }

    /// Every file of the tree ([`Workspace::list_tree`]).
    pub(crate) fn list_tree(&self) -> chan_workspace::Result<Vec<TreeEntry>> {
        self.pinned.list_tree()
    }

    /// A text file's content ([`Workspace::read_text`]).
    pub(crate) fn read_text(&self, rel: &str) -> chan_workspace::Result<String> {
        self.pinned.read_text(rel)
    }

    /// The search mode a content query runs in
    /// ([`Workspace::effective_search_mode`]).
    pub(crate) fn effective_search_mode(&self) -> chan_workspace::Result<EffectiveSearchMode> {
        self.pinned.effective_search_mode()
    }

    /// A content query ([`Workspace::search`]).
    pub(crate) fn search(
        &self,
        query: &str,
        opts: &SearchOpts,
    ) -> chan_workspace::Result<SearchResult> {
        self.pinned.search(query, opts)
    }

    /// A bounded retrieval and traversal ([`Workspace::workspace_search`]).
    pub(crate) fn workspace_search(
        &self,
        request: &WorkspaceSearchRequest,
    ) -> chan_workspace::Result<WorkspaceSearchResult> {
        self.pinned.workspace_search(request)
    }

    /// The machine-wide excluded directory names the workspace opened with
    /// ([`Workspace::global_excluded_dirs`]).
    pub(crate) fn global_excluded_dirs(&self) -> Vec<String> {
        self.pinned.global_excluded_dirs()
    }

    /// The workspace's own excluded directory names
    /// ([`Workspace::excluded_dirs`]).
    pub(crate) fn excluded_dirs(&self) -> chan_workspace::Result<Vec<String>> {
        self.pinned.excluded_dirs()
    }

    /// The excluded directory names the workspace's walk skips
    /// ([`Workspace::effective_excluded_dirs`]).
    pub(crate) fn effective_excluded_dirs(&self) -> chan_workspace::Result<Vec<String>> {
        self.pinned.effective_excluded_dirs()
    }

    /// The workspace's opt-in to hybrid search
    /// ([`Workspace::semantic_enabled`]).
    #[cfg(feature = "embeddings")]
    pub(crate) fn semantic_enabled(&self) -> chan_workspace::Result<bool> {
        self.pinned.semantic_enabled()
    }

    /// The workspace's embedding model ([`Workspace::semantic_model`]).
    #[cfg(feature = "embeddings")]
    pub(crate) fn semantic_model(&self) -> chan_workspace::Result<String> {
        self.pinned.semantic_model()
    }

    /// Why the workspace's embedding model stands in for another
    /// ([`Workspace::semantic_model_note`]).
    #[cfg(feature = "embeddings")]
    pub(crate) fn semantic_model_note(&self) -> chan_workspace::Result<Option<String>> {
        self.pinned.semantic_model_note()
    }

    /// The workspace's dashboard config ([`Workspace::dashboard_snapshot`]).
    pub(crate) fn dashboard_snapshot(&self) -> chan_workspace::Result<DashboardConfig> {
        self.pinned.dashboard_snapshot()
    }

    /// The stored screensaver PIN hash
    /// ([`Workspace::screensaver_pin_hash`]).
    pub(crate) fn screensaver_pin_hash(&self) -> chan_workspace::Result<Option<Vec<u8>>> {
        self.pinned.screensaver_pin_hash()
    }

    /// A session blob ([`Workspace::get_session`]).
    pub(crate) fn get_session(&self, key: &str) -> chan_workspace::Result<Option<Vec<u8>>> {
        self.pinned.get_session(key)
    }

    /// The session keys ([`Workspace::list_sessions`]).
    pub(crate) fn list_sessions(&self) -> chan_workspace::Result<Vec<String>> {
        self.pinned.list_sessions()
    }

    /// Every contact note ([`Workspace::contacts`]).
    pub(crate) fn contacts(&self) -> chan_workspace::Result<Vec<ContactNode>> {
        self.pinned.contacts()
    }

    /// The contact notes `query` matches, at most `limit`
    /// ([`Workspace::contacts_filtered`]).
    pub(crate) fn contacts_filtered(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> chan_workspace::Result<Vec<ContactNode>> {
        self.pinned.contacts_filtered(query, limit)
    }

    /// Every mention in the graph with its count
    /// ([`GraphView::mentions`](chan_workspace::GraphView::mentions)).
    pub(crate) fn graph_mentions(&self) -> chan_workspace::Result<Vec<Mention>> {
        self.pinned.graph()?.mentions()
    }

    /// Whether the workspace keeps a code report
    /// ([`Workspace::reports_enabled`]).
    pub(crate) fn reports_enabled(&self) -> chan_workspace::Result<bool> {
        self.pinned.reports_enabled()
    }

    /// One file's code report row, counted alone with no scan
    /// ([`Workspace::file_report`]).
    pub(crate) fn file_report(
        &self,
        path: &str,
    ) -> chan_workspace::Result<Option<ReportFileStats>> {
        self.pinned.file_report(path)
    }

    /// The files the active code report pass has examined and discovered
    /// ([`Workspace::report_progress`]).
    pub(crate) fn report_progress(&self) -> (usize, usize) {
        self.pinned.report_progress()
    }

    /// One directory's entries ([`Workspace::list`]).
    pub(crate) fn list(&self, rel: &str) -> chan_workspace::Result<Vec<chan_workspace::DirEntry>> {
        self.pinned.list(rel)
    }

    /// A path's metadata, a symlink's own ([`Workspace::stat`]).
    pub(crate) fn stat(&self, rel: &str) -> chan_workspace::Result<chan_workspace::FileStat> {
        self.pinned.stat(rel)
    }

    /// Whether a file's content reads as text ([`Workspace::sniff_is_text`]).
    pub(crate) fn sniff_is_text(&self, rel: &str) -> bool {
        self.pinned.sniff_is_text(rel)
    }

    /// Every entry at or under `prefix` ([`Workspace::list_tree_prefix`]).
    pub(crate) fn list_tree_prefix(&self, prefix: &str) -> chan_workspace::Result<Vec<TreeEntry>> {
        self.pinned.list_tree_prefix(prefix)
    }

    /// Whether the workspace's walk skips a directory named `name`
    /// ([`Workspace::walk_filter`]).
    pub(crate) fn is_excluded_dir(&self, name: &str) -> bool {
        self.pinned.walk_filter().is_excluded(name)
    }
}

#[cfg(test)]
impl TenantWorkspace {
    /// A tenant of its own over `workspace`, a row of `library`, for a test
    /// that holds a bare workspace and reads it through a view: a filled
    /// cell, the workspace's root, an open gate, registries of its own, an
    /// indexer that does nothing ([`Indexer::test_inert`]) and no host.
    pub(crate) fn test_over(library: chan_workspace::Library, workspace: Arc<Workspace>) -> Self {
        let gate = super::PathGate::enabled();
        let root = workspace.root().to_path_buf();
        let cell = super::WorkspaceCell {
            workspace,
            watch_handle: None,
            indexer: Arc::new(Indexer::test_inert()),
        };
        Self::assemble(super::TenantParts {
            cell: Arc::new(tokio::sync::RwLock::new(Some(cell))),
            root,
            library,
            gate: Arc::clone(&gate),
            docs: Arc::new(super::doc_sessions::DocRegistry::with_gate(Arc::clone(
                &gate,
            ))),
            scenes: Arc::new(super::scene_sessions::SceneRegistry::with_gate(Arc::clone(
                &gate,
            ))),
            provisional: Arc::default(),
            reopen_owed: Arc::default(),
            scope: chan_library::UnserveScope::Unsupported,
        })
    }
}

#[cfg(test)]
impl WorkspaceReadView {
    /// Whether the view pins `workspace` itself: what a test outside this
    /// module tree compares, the pin never leaving the view.
    pub(crate) fn test_same_workspace(&self, workspace: &Arc<Workspace>) -> bool {
        Arc::ptr_eq(&self.pinned, workspace)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use chan_workspace::{ChanError, Library};
    use tempfile::TempDir;

    use super::super::WorkspaceCell;
    use super::*;

    /// A tenant of its own over a fresh workspace, with what keeps the two
    /// on disk.
    struct Fixture {
        _config: TempDir,
        _root: TempDir,
        library: Library,
        workspace: Arc<Workspace>,
        tenant: TenantWorkspace,
    }

    fn fixture() -> Fixture {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        let tenant = TenantWorkspace::test_over(library.clone(), Arc::clone(&workspace));
        Fixture {
            _config: config,
            _root: root,
            library,
            workspace,
            tenant,
        }
    }

    /// Put `workspace` and `indexer` in `tenant`'s cell, in the generation
    /// the gate is in.
    fn fill(tenant: &TenantWorkspace, workspace: &Arc<Workspace>, indexer: &Arc<Indexer>) {
        *tenant.cell.try_write().expect("a free cell") = Some(WorkspaceCell {
            workspace: Arc::clone(workspace),
            watch_handle: None,
            indexer: Arc::clone(indexer),
        });
    }

    /// What a check, or a read that only the check can refuse, answered.
    fn told<T>(answer: Result<T, StateAccessError>) -> &'static str {
        match answer {
            Ok(_) => "current",
            Err(StateAccessError::Busy) => "busy",
            Err(StateAccessError::Missing) => "missing",
            Err(StateAccessError::Reopening) => "reopening",
        }
    }

    /// What a trusted read that can fail of its own answered.
    fn told_read<T>(answer: Result<T, ReadRefused<ChanError>>) -> String {
        match answer {
            Ok(_) => "current".into(),
            Err(ReadRefused::Stale(error)) => told::<()>(Err(error)).into(),
            Err(ReadRefused::Failed(error)) => format!("failed: {error}"),
        }
    }

    /// A view passes its final check for as long as the cell holds what it
    /// pinned in the generation it was taken in: again on a second look, and
    /// beside a later view of the same cell.
    #[test]
    fn a_view_is_current_while_its_cell_stands() {
        let fx = fixture();
        let view = fx.tenant.read_view().expect("a filled cell");
        let first = told(view.still_current());
        let later = fx.tenant.read_view().expect("a filled cell");
        assert_eq!(
            (
                first,
                told(view.still_current()),
                told(later.still_current())
            ),
            ("current", "current", "current"),
            "(the view at once, the view again, a later view of the same cell)"
        );
    }

    /// A view made of a cell an operation holds, in the generation the
    /// operation judged, pins that cell's workspace and is current while
    /// the gate stays in that generation, as a view taken by a look at the
    /// cell is; once the gate leaves the generation it is busy.
    #[test]
    fn a_view_made_of_a_held_cell_is_of_that_cell_in_its_generation() {
        let fx = fixture();
        let generation = fx.tenant.gate.test_generation();
        let view = {
            let cell = fx.tenant.cell.try_read().expect("a free cell");
            fx.tenant
                .view_in(cell.as_ref().expect("a filled cell"), generation)
        };
        let made = (
            view.test_same_workspace(&fx.workspace),
            told(view.still_current()),
        );
        fx.tenant.gate.test_advance_generation();
        assert_eq!(
            (made, told(view.still_current())),
            ((true, "current"), "busy"),
            "((the view pins the cell's workspace, its check in its generation), its check once \
             the gate left it)"
        );
    }

    /// The directory names come from a walk in progress and not from a
    /// listing built ahead of it: a directory made under one the walk has
    /// named and not yet read is met by the same walk.
    #[test]
    fn the_look_walks_the_tree_as_it_goes() {
        let fx = fixture();
        let root = fx.workspace.root().to_path_buf();
        std::fs::create_dir_all(root.join("a").join("b")).expect("two directories");
        let late = root.join("a").join("b").join("Late");
        let view = fx.tenant.read_view().expect("a filled cell");
        let mut names = view.directory_names().inspect(|name| {
            if name == "a" {
                std::fs::create_dir(&late).expect("a directory made under way");
            }
        });
        assert!(
            names.any(|name| name == "Late"),
            "a directory made while the walk was under way was not met, so the names were \
             listed ahead of the look"
        );
        assert!(
            late.is_dir(),
            "fixture: the walk never named the first directory"
        );
    }

    /// A gate that began a new generation leaves a view of the one before
    /// busy, with the cell holding the very workspace and indexer the view
    /// pinned; a view taken in the new generation is current.
    #[test]
    fn a_view_of_a_generation_the_gate_left_is_busy() {
        let fx = fixture();
        let view = fx.tenant.read_view().expect("a filled cell");
        fx.tenant.gate.test_advance_generation();
        let fresh = fx.tenant.read_view().expect("a filled cell");
        assert_eq!(
            (told(view.still_current()), told(fresh.still_current())),
            ("busy", "current"),
            "(the view from before the new generation, a view taken in it)"
        );
    }

    /// A cell that holds the view's workspace with another indexer, in the
    /// view's generation, leaves the view busy: the shape a restore after a
    /// refused reset has, but for its generation.
    #[test]
    fn a_view_whose_indexer_left_the_cell_is_busy() {
        let fx = fixture();
        let view = fx.tenant.read_view().expect("a filled cell");
        fill(&fx.tenant, &fx.workspace, &Arc::new(Indexer::test_inert()));
        let fresh = fx.tenant.read_view().expect("a filled cell");
        assert_eq!(
            (
                view.test_same_workspace(&fx.workspace),
                fresh.test_same_workspace(&fx.workspace),
                told(view.still_current()),
                told(fresh.still_current())
            ),
            (true, true, "busy", "current"),
            "(the old view pins the cell's workspace, the new one too, the old view's check, \
             the new view's)"
        );
    }

    /// A cell that holds another workspace with the view's own indexer, in
    /// the view's generation, leaves the view busy.
    #[test]
    fn a_view_whose_workspace_left_the_cell_is_busy() {
        let fx = fixture();
        let other_root = TempDir::new().expect("another root");
        fx.library
            .register_workspace(other_root.path())
            .expect("register");
        let other = fx
            .library
            .open_workspace(other_root.path())
            .expect("open another workspace");
        let view = fx.tenant.read_view().expect("a filled cell");
        fill(&fx.tenant, &other, &view.indexer);
        let fresh = fx.tenant.read_view().expect("a filled cell");
        assert_eq!(
            (
                fresh.test_same_workspace(&other),
                told(view.still_current()),
                told(fresh.still_current())
            ),
            (true, "busy", "current"),
            "(the new view pins the other workspace, the old view's check, the new view's)"
        );
    }

    /// A view checked while its cell is held, or empty, answers as a look at
    /// that cell does: busy while a writer holds it, missing once it is
    /// empty, and reopening while the tenant owes the empty cell a workspace.
    #[test]
    fn a_view_checked_on_a_held_or_an_empty_cell_answers_as_the_cell_does() {
        let fx = fixture();
        let view = fx.tenant.read_view().expect("a filled cell");
        let mut writer = fx.tenant.cell.try_write().expect("a free cell");
        let held = (told(view.still_current()), told(fx.tenant.read_view()));
        *writer = None;
        drop(writer);
        let empty = (told(view.still_current()), told(fx.tenant.read_view()));
        fx.tenant.reopen_owed.store(true, Ordering::SeqCst);
        let owed = (told(view.still_current()), told(fx.tenant.read_view()));
        assert_eq!(
            (held, empty, owed),
            (
                ("busy", "busy"),
                ("missing", "missing"),
                ("reopening", "reopening")
            ),
            "(the kept view's check, a new view) on a held cell, an empty cell, an empty cell \
             owed a workspace"
        );
    }

    /// Every trusted read answers as the final check does, with nothing of
    /// what it read, on a view of a generation the gate has left, though the
    /// cell still holds the workspace it read. The same reads answer on the
    /// view before that, and on a view taken after.
    #[test]
    fn every_trusted_read_of_a_view_that_is_not_current_answers_as_the_check() {
        let fx = fixture();
        fx.workspace
            .create_draft("untitled", "draft.md", "kept")
            .expect("a draft");
        let id = fx.workspace.draft_id("untitled").expect("the draft's id");
        let source = DraftSource {
            name: "untitled",
            id: &id,
            path: "untitled/draft.md",
        };
        let answers = |view: &WorkspaceReadView| {
            [
                told(fx.tenant.workspace_entry(view)).to_string(),
                told(view.workspace_warnings()).to_string(),
                told(view.recovery_warnings()).to_string(),
                told_read(view.draft_rows()),
                told_read(view.inspect_draft_source(source)),
                told_read(view.draft_terminal_paths(&[source])),
            ]
        };
        let kept = fx.tenant.read_view().expect("a filled cell");
        let before = answers(&kept);
        fx.tenant.gate.test_advance_generation();
        let stale = answers(&kept);
        let fresh = answers(&fx.tenant.read_view().expect("a filled cell"));
        let all = |answer: &str| -> [String; 6] { std::array::from_fn(|_| answer.to_string()) };
        assert_eq!(
            (before, stale, fresh),
            (all("current"), all("busy"), all("current")),
            "[workspace_entry, workspace_warnings, recovery_warnings, draft_rows, \
             inspect_draft_source, draft_terminal_paths] on (the view in its generation, the \
             same view once the gate left it, a view taken after)"
        );
    }

    /// The library's reads answer without a view: every registered row as
    /// display strings in the registry's order, the library's transfer
    /// ceiling, and an archive of the tenant's own root, whose manifest
    /// names the metadata key of the tenant's row though another root was
    /// registered after it.
    #[test]
    fn the_library_reads_answer_strings_and_the_tenants_own_archive() {
        let fx = fixture();
        let other_root = TempDir::new().expect("another root");
        fx.library
            .register_workspace(other_root.path())
            .expect("register");
        let rows = fx.library.list_workspaces();
        let shown: Vec<(String, String, String)> = rows
            .iter()
            .map(|row| {
                (
                    row.root_path.to_string_lossy().into_owned(),
                    row.metadata_key.clone(),
                    row.last_seen_at.to_rfc3339(),
                )
            })
            .collect();
        let own_key = rows
            .iter()
            .find(|row| row.root_path.as_path() == fx.workspace.root())
            .map(|row| row.metadata_key.clone())
            .expect("the tenant's row");
        let known: Vec<(String, String, String)> = fx
            .tenant
            .known_workspaces()
            .into_iter()
            .map(|row| (row.path, row.metadata_key, row.last_seen_at))
            .collect();
        let export = fx
            .tenant
            .export_metadata("test".into())
            .expect("an archive of the tenant's root");
        assert_eq!(
            (
                shown.len(),
                known,
                fx.tenant.transfer_max_bytes(),
                export.source_metadata_key,
                export.bytes.is_empty()
            ),
            (2, shown, fx.library.transfer_max_bytes(), own_key, false),
            "(rows registered, the rows as shown, the transfer ceiling, the archive's source \
             key, whether the archive is empty)"
        );
    }

    /// A read a tenant runs on a view refuses the view of another tenant as
    /// one that is not current, though that view is current for its own
    /// tenant, and answers its own view with the root that view pins.
    #[test]
    fn a_tenant_refuses_to_read_through_another_tenants_view() {
        let (ours, theirs) = (fixture(), fixture());
        let own = ours.tenant.read_view().expect("a filled cell");
        let foreign = theirs.tenant.read_view().expect("a filled cell");
        let root = ours
            .tenant
            .workspace_entry(&own)
            .map(|entry| entry.root)
            .expect("the tenant's own view");
        assert_eq!(
            (
                root,
                told(foreign.still_current()),
                told(ours.tenant.workspace_entry(&foreign)),
                told(theirs.tenant.workspace_entry(&foreign))
            ),
            (
                ours.workspace.root().to_string_lossy().into_owned(),
                "current",
                "busy",
                "current"
            ),
            "(the root our own view answers, their view's check, our read on their view, their \
             read on it)"
        );
    }
}
