//! Reads behind the graph routes: the whole-tree walk of one graph load and
//! the lookups that stand in for its files over the listing cap, the classes
//! of the paths a load draws, the graph database's query results, the
//! backlinks of one path, and a language's page of the code report.
//!
//! A read of the workspace's root or of its scope policy is a trusted read:
//! its body is here, and it runs the view's final check once its work is
//! done. The graph database's queries and the workspace's own read methods
//! are answered as they are. The report's language page is owned
//! maintenance, so it runs on the tenant with a view as its argument.

use std::sync::atomic::{AtomicBool, Ordering};

use chan_workspace::{
    resolve_link_target as resolve_link_dst, ChanError, Edge, EdgeKind, HeadingRow, LinkSpellings,
    LinkTarget, PathClass, Report, ReportFileStats, ResolvedLink, Tag, TreeEntry, WorkspacePath,
};

use super::super::TenantWorkspace;
use super::{ReadRefused, WorkspaceReadView};
use crate::state::StateAccessError;

/// The whole-tree walk of one graph load, which the link resolver's file
/// and directory sets and the folder layer share.
pub(crate) enum TreeWalk {
    /// Every regular file and every directory in the workspace's scope,
    /// workspace-relative POSIX paths. The files are the link resolver's
    /// universe beside the indexed ones, so a link to any file on disk
    /// (LICENSE, a `.rs` source, a script) lands on that file instead of a
    /// ghost. The directories let the graph tell a link to a folder
    /// (`[notes](../alex/)`) from a ghost and drop its edge, since a folder
    /// link carries no between-file meaning.
    Listed {
        files: std::collections::BTreeSet<String>,
        dirs: std::collections::BTreeSet<String>,
    },
    /// The listing is over the cap. The graph looks each link target that
    /// is a file up on disk instead (`link_targets_on_disk`). `dirs` holds
    /// every directory in scope, from `walk_directories`, or is `None` when
    /// the directories are over the cap too.
    OverCap {
        dirs: Option<std::collections::BTreeSet<String>>,
    },
    /// The listing failed otherwise. The graph answers with the indexed
    /// files alone as the resolver's universe and, in workspace scope, no
    /// tree layer, rather than failing the request.
    Failed,
}

impl TreeWalk {
    /// Walk the workspace's tree once. Over the listing cap the listing's
    /// partial result is gone before the directories are walked, so the
    /// load holds at most one cap's worth of walked paths at a time.
    fn of(workspace: &chan_workspace::Workspace, cancel: Option<&AtomicBool>) -> Self {
        #[cfg(test)]
        tree_walks::record(workspace.root(), tree_walks::Walk::Listing);
        match workspace.list_tree_filtered_unified_cancelable(cancel) {
            Ok(entries) => {
                let mut files = std::collections::BTreeSet::new();
                let mut dirs = std::collections::BTreeSet::new();
                for entry in entries {
                    if entry.is_dir {
                        dirs.insert(entry.path);
                    } else {
                        files.insert(entry.path);
                    }
                }
                TreeWalk::Listed { files, dirs }
            }
            Err(chan_workspace::ChanError::ListingTooLarge { .. }) => TreeWalk::OverCap {
                dirs: walk_directories(workspace, directory_walk_limit(workspace.root()), cancel),
            },
            Err(_) => TreeWalk::Failed,
        }
    }
}

/// The bound a graph load gives the directories-only walk of the workspace
/// at `root`: the listing cap, so that walk holds at most as many paths as
/// the listing it stands in for.
#[cfg_attr(
    not(test),
    expect(unused_variables, reason = "only a test lowers the bound per root")
)]
fn directory_walk_limit(root: &std::path::Path) -> usize {
    #[cfg(test)]
    if let Some(limit) = tree_walks::directory_limit(root) {
        return limit;
    }
    chan_workspace::fs_ops::LIST_TREE_LIMIT
}

/// Every directory in the workspace's scope, workspace-relative POSIX
/// paths, or `None` once more than `limit` of them arrive.
///
/// It takes the walk the whole-tree listing collects
/// (`walk_workspace_scoped` under the workspace's scope policy) and keeps
/// its directories, so it reaches exactly the directories the listing
/// lists: real directories inside the policy (excluded directories,
/// `.gitignore`), entered only through such directories, on the root's
/// file system (a mount point is listed and not entered). Each directory's
/// files are read past in its listing, neither held nor read for metadata,
/// so the walk holds at most `limit` paths; a graph load passes the
/// listing cap, which bounds the directories as it bounds the listing.
fn walk_directories(
    workspace: &chan_workspace::Workspace,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Option<std::collections::BTreeSet<String>> {
    #[cfg(test)]
    tree_walks::record(workspace.root(), tree_walks::Walk::Directories);
    let root = workspace.root();
    let policy = workspace.scope_policy();
    let mut dirs = std::collections::BTreeSet::new();
    for entry in chan_workspace::fs_ops::walk_workspace_scoped(root, &policy) {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        if !entry.file_type().is_dir() {
            continue;
        }
        if dirs.len() >= limit {
            return None;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            dirs.insert(chan_workspace::fs_ops::rel_path_text(rel));
        }
    }
    Some(dirs)
}

/// How many whole-tree walks graph loads have taken, as calls of
/// `TreeWalk::of` and `walk_directories`, per workspace root and kind of
/// walk, so a test can read the walks of one load, and a lowered bound on
/// the directories-only walk.
#[cfg(test)]
pub(crate) mod tree_walks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    /// A kind of whole-tree walk.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Walk {
        /// The listing of every file and directory in scope.
        Listing,
        /// The walk of the directories in scope alone, over the listing cap.
        Directories,
    }

    static TAKEN: LazyLock<Mutex<HashMap<(PathBuf, Walk), usize>>> =
        LazyLock::new(Default::default);

    pub(super) fn record(root: &Path, walk: Walk) {
        *TAKEN
            .lock()
            .unwrap()
            .entry((root.to_path_buf(), walk))
            .or_default() += 1;
    }

    /// The walks of kind `walk` the graph loads of the workspace at `root`
    /// have taken.
    pub(crate) fn taken(root: &Path, walk: Walk) -> usize {
        TAKEN
            .lock()
            .unwrap()
            .get(&(root.to_path_buf(), walk))
            .copied()
            .unwrap_or(0)
    }

    static DIRECTORY_LIMITS: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(Default::default);

    /// A lowered bound on one workspace's directories-only walk, held until
    /// it is dropped.
    pub(crate) struct LoweredDirectoryWalk(PathBuf);

    impl Drop for LoweredDirectoryWalk {
        fn drop(&mut self) {
            DIRECTORY_LIMITS.lock().unwrap().remove(&self.0);
        }
    }

    /// Bound the directories-only walk of the workspace at `root` at `limit`
    /// directories, in place of the listing cap.
    pub(crate) fn lower_directory_walk(root: &Path, limit: usize) -> LoweredDirectoryWalk {
        let previous = DIRECTORY_LIMITS
            .lock()
            .unwrap()
            .insert(root.to_path_buf(), limit);
        assert!(previous.is_none(), "the directory walk is lowered already");
        LoweredDirectoryWalk(root.to_path_buf())
    }

    pub(super) fn directory_limit(root: &Path) -> Option<usize> {
        DIRECTORY_LIMITS.lock().unwrap().get(root).copied()
    }
}

/// What graph loads have read per path, per workspace root and kind of
/// read, so a test can read what one load paid for each path.
#[cfg(test)]
pub(crate) mod path_reads {
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    /// A kind of per-path read.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Read {
        /// A node's class, read by `path_class_for_graph`.
        Class,
        /// A link target, or a directory above one, looked up on disk by
        /// `link_targets_on_disk`.
        Lookup,
    }

    type Taken = HashMap<(PathBuf, Read), BTreeMap<String, usize>>;

    static TAKEN: LazyLock<Mutex<Taken>> = LazyLock::new(Default::default);

    pub(super) fn record(root: &Path, read: Read, path: &str) {
        *TAKEN
            .lock()
            .unwrap()
            .entry((root.to_path_buf(), read))
            .or_default()
            .entry(path.to_string())
            .or_default() += 1;
    }

    /// How many reads of kind `read` the graph loads of the workspace at
    /// `root` have made of each path.
    pub(crate) fn taken(root: &Path, read: Read) -> BTreeMap<String, usize> {
        TAKEN
            .lock()
            .unwrap()
            .get(&(root.to_path_buf(), read))
            .cloned()
            .unwrap_or_default()
    }
}

/// The link targets in `edges` that are on disk, as `(files,
/// directories)`, for a graph whose whole-tree listing is over the cap
/// and lists no file. A target is looked up as the resolver's first
/// candidate spells it (percent-decoded, workspace-rooted), and only when
/// that is the walk's own spelling. It is kept as the walk keeps an entry:
/// every directory above it is one the walk enters, and the target is a
/// regular file inside the scope policy (excluded directories,
/// `.gitignore`) or a directory the walk lists.
///
/// `walked_dirs` is every directory the walk lists, from the
/// directories-only walk, and answers for the directories above a target
/// and for a folder target, so only a file target is statted. Without it
/// (the directories are over the cap too) each of those directories is
/// an lstat instead, kept when it is a real directory (a symlinked one
/// stops it, as the walk follows no symlink) inside the scope policy.
/// Every lookup goes through the workspace's capability sandbox, so no
/// `..` or symlink leaves the root.
///
/// It finds what the walk would list, with two differences: on a
/// case-folding volume a wrong-case spelling finds a file the walk lists
/// under its stored spelling only, and a file inside a mount point inside
/// the root is found where the walk does not descend. With `walked_dirs`
/// both hold for the last component only, since the set spells each
/// directory as the walk does and holds none below a mount point. The
/// resolver's other candidates match indexed Markdown files only, so an
/// extensionless link to a text file (`[[todo]]` for `todo.txt`) and a
/// source-relative spelling of a non-Markdown file stay dropped over the
/// cap.
///
/// Cost: one lstat per distinct link target that is not an indexed file
/// or a walked directory, on every graph load over the cap, and without
/// `walked_dirs` one per distinct directory above those targets too.
/// Under the cap the walk's sets answer and nothing is statted.
fn link_targets_on_disk(
    workspace: &chan_workspace::Workspace,
    edges: &[chan_workspace::Edge],
    indexed: &std::collections::BTreeSet<&str>,
    walked_dirs: Option<&std::collections::BTreeSet<String>>,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    let policy = workspace.scope_policy();
    // Without the walked directories, each directory above a target is
    // read once per call. The walk reaches an entry only through real
    // directories its scope keeps.
    let mut ancestors = std::collections::HashMap::new();
    let mut walk_descends = |dir: &str| -> bool {
        if let Some(walked) = walked_dirs {
            return walked.contains(dir);
        }
        if let Some(&descends) = ancestors.get(dir) {
            return descends;
        }
        #[cfg(test)]
        path_reads::record(workspace.root(), path_reads::Read::Lookup, dir);
        let real_dir = matches!(
            workspace.classify_workspace_path(dir),
            Ok(WorkspacePath::Directory(_))
        );
        let descends = real_dir && policy.includes(dir, true);
        ancestors.insert(dir.to_string(), descends);
        descends
    };
    let no_files = std::collections::BTreeSet::<&str>::new();
    let mut seen = std::collections::HashSet::new();
    let mut files = std::collections::BTreeSet::new();
    let mut dirs = std::collections::BTreeSet::new();
    for edge in edges {
        if !matches!(edge.kind, EdgeKind::Link) {
            continue;
        }
        // With no file to match, the resolver answers the decoded target.
        let decoded = resolve_link_dst(&edge.src, &edge.dst, &no_files);
        let target = decoded.trim_start_matches('/');
        if indexed.contains(target) || !seen.insert(target.to_string()) {
            continue;
        }
        let walk_spelling = chan_workspace::fs_ops::validate_rel(target)
            .ok()
            .map(|rel| chan_workspace::fs_ops::rel_path_text(&rel));
        if walk_spelling.as_deref() != Some(target) {
            continue;
        }
        if !target
            .match_indices('/')
            .all(|(at, _)| walk_descends(&target[..at]))
        {
            continue;
        }
        if walked_dirs.is_some_and(|walked| walked.contains(target)) {
            dirs.insert(target.to_string());
            continue;
        }
        #[cfg(test)]
        path_reads::record(workspace.root(), path_reads::Read::Lookup, target);
        match workspace.classify_workspace_path(target) {
            Ok(WorkspacePath::Regular(_)) if policy.includes(target, false) => {
                files.insert(target.to_string());
            }
            Ok(WorkspacePath::Directory(_))
                if walked_dirs.is_none() && policy.includes(target, true) =>
            {
                dirs.insert(target.to_string());
            }
            _ => {}
        }
    }
    (files, dirs)
}

/// The class on disk of the graph node at `path`, `None` where it has none
/// to read.
fn path_class_for_graph(workspace: &chan_workspace::Workspace, path: &str) -> Option<PathClass> {
    #[cfg(test)]
    path_reads::record(workspace.root(), path_reads::Read::Class, path);
    chan_workspace::fs_ops::classify_path(workspace.root(), path).ok()
}

/// What a graph load reads of the tree on disk. Each runs the view's final
/// check once its work is done, so a view that is no longer current answers
/// as the check does and never with what it read of a workspace the cell
/// has let go. Blocking: each reads the disk.
impl WorkspaceReadView {
    /// The whole-tree walk of the pinned workspace ([`TreeWalk`]), which
    /// stops once `cancel` is set.
    pub(crate) fn tree_walk(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<TreeWalk, StateAccessError> {
        let walk = TreeWalk::of(&self.pinned, cancel);
        self.still_current()?;
        Ok(walk)
    }

    /// The link targets in `edges` that are on disk, as `(files,
    /// directories)`, for a load whose whole-tree listing is over the cap
    /// ([`link_targets_on_disk`], which states what it finds and what it
    /// costs). `indexed` is the indexed files, which are not looked up, and
    /// `walked_dirs` every directory the directories-only walk listed, when
    /// that walk was within its bound.
    pub(crate) fn link_targets_on_disk(
        &self,
        edges: &[Edge],
        indexed: &std::collections::BTreeSet<&str>,
        walked_dirs: Option<&std::collections::BTreeSet<String>>,
    ) -> Result<
        (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ),
        StateAccessError,
    > {
        let found = link_targets_on_disk(&self.pinned, edges, indexed, walked_dirs);
        self.still_current()?;
        Ok(found)
    }

    /// The class on disk of the node at `path`, `None` where it has none to
    /// read. For a caller that learns one path at a time which nodes it
    /// classifies; one with its whole list takes
    /// [`graph_path_classes`](Self::graph_path_classes).
    pub(crate) fn graph_path_class(
        &self,
        path: &str,
    ) -> Result<Option<PathClass>, StateAccessError> {
        let class = path_class_for_graph(&self.pinned, path);
        self.still_current()?;
        Ok(class)
    }

    /// The class on disk of the node at each of `paths`, in their order,
    /// `None` where a path has none to read: one final check for the whole
    /// list.
    pub(crate) fn graph_path_classes<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p str>,
    ) -> Result<Vec<Option<PathClass>>, StateAccessError> {
        let classes = paths
            .into_iter()
            .map(|path| path_class_for_graph(&self.pinned, path))
            .collect();
        self.still_current()?;
        Ok(classes)
    }
}

/// The workspace's own read methods the graph routes call, each answered by
/// the pinned workspace as it is, with no final check.
impl WorkspaceReadView {
    /// Whether `rel` is a regular file in the workspace root
    /// ([`Workspace::exists`](chan_workspace::Workspace::exists)).
    pub(crate) fn exists(&self, rel: &str) -> bool {
        self.pinned.exists(rel)
    }

    /// Whether a full rebuild holds the index
    /// ([`Workspace::is_reindexing`](chan_workspace::Workspace::is_reindexing)).
    pub(crate) fn is_reindexing(&self) -> bool {
        self.pinned.is_reindexing()
    }

    /// The link picker's candidates for `q`, at most `limit`
    /// ([`Workspace::link_targets`](chan_workspace::Workspace::link_targets)).
    pub(crate) fn link_targets(
        &self,
        q: &str,
        limit: u32,
    ) -> chan_workspace::Result<Vec<LinkTarget>> {
        self.pinned.link_targets(q, limit)
    }

    /// The file a link target names, as written in a note
    /// ([`Workspace::resolve_link`](chan_workspace::Workspace::resolve_link)).
    pub(crate) fn resolve_link(&self, target: &str) -> Option<ResolvedLink> {
        self.pinned.resolve_link(target)
    }

    /// Every file and directory under `prefix` that the workspace's scope
    /// keeps
    /// ([`Workspace::list_tree_prefix_filtered_unified`](chan_workspace::Workspace::list_tree_prefix_filtered_unified)).
    pub(crate) fn list_tree_prefix_filtered_unified(
        &self,
        prefix: &str,
    ) -> chan_workspace::Result<Vec<TreeEntry>> {
        self.pinned.list_tree_prefix_filtered_unified(prefix)
    }

    /// The code report when one is ready, with no scan
    /// ([`Workspace::ready_report`](chan_workspace::Workspace::ready_report)).
    pub(crate) fn ready_report(&self) -> Option<Report> {
        self.pinned.ready_report()
    }
}

/// The graph database's queries. Each opens the graph inside the call and
/// answers an owned result, so no handle on the graph leaves the view; none
/// runs the final check.
impl WorkspaceReadView {
    /// Every indexed file, in path order
    /// ([`GraphView::files`](chan_workspace::GraphView::files)).
    pub(crate) fn graph_files(&self) -> chan_workspace::Result<Vec<String>> {
        self.pinned.graph()?.files()
    }

    /// Every tag with its count
    /// ([`GraphView::tags`](chan_workspace::GraphView::tags)).
    pub(crate) fn graph_tags(&self) -> chan_workspace::Result<Vec<Tag>> {
        self.pinned.graph()?.tags()
    }

    /// The edges that leave `nodes`, of `kinds` or of every kind when
    /// `kinds` is empty
    /// ([`GraphView::edges_from`](chan_workspace::GraphView::edges_from)).
    pub(crate) fn graph_edges_from(
        &self,
        nodes: &[String],
        kinds: &[EdgeKind],
    ) -> chan_workspace::Result<Vec<Edge>> {
        self.pinned.graph()?.edges_from(nodes, kinds)
    }

    /// The edges that leave the file `rel`
    /// ([`GraphView::neighbors`](chan_workspace::GraphView::neighbors)).
    pub(crate) fn graph_neighbors(&self, rel: &str) -> chan_workspace::Result<Vec<Edge>> {
        self.pinned.graph()?.neighbors(rel)
    }

    /// The headings of the file `rel`, in document order
    /// ([`GraphView::headings_of`](chan_workspace::GraphView::headings_of)).
    pub(crate) fn graph_headings_of(&self, rel: &str) -> chan_workspace::Result<Vec<HeadingRow>> {
        self.pinned.graph()?.headings_of(rel)
    }

    /// The links that land on `path`, sorted by their source, each with
    /// `path` as its `dst` whatever spelling the index stores. `emit` is
    /// given each as it is found, in the index's order, and ends the read
    /// with [`ChanError::Cancelled`] by answering `false`.
    pub(crate) fn backlinks<F>(&self, path: &str, mut emit: F) -> chan_workspace::Result<Vec<Edge>>
    where
        F: FnMut(&Edge) -> bool,
    {
        let graph = self.pinned.graph()?;

        // The index stores a link's target normalized by its spelling alone
        // (a wikilink made workspace-rooted, a Markdown link joined to its
        // note's folder), and resolution can still move it: a
        // source-relative wikilink, an extensionless one, a percent-encoded
        // one. So the SQL backlinks(dst=?) query would miss links. Every
        // link of every indexed file is resolved as a graph load under the
        // cap resolves it, against the indexed files and every file the
        // whole-tree listing lists, and kept when it lands on `path`.
        // Neither set is built: a link none of whose spellings is `path` is
        // skipped unread, and for the others each spelling up to `path` is
        // looked up, in the index first and then on the disk, once per
        // call. The answer is the one a complete listing gives, under the
        // listing cap or over it.
        let files = graph.files()?;
        let indexed: std::collections::BTreeSet<&str> = files.iter().map(String::as_str).collect();
        let mut listed = self.pinned.listed_files();

        let mut out: Vec<Edge> = Vec::new();
        for f in &files {
            let edges = graph.neighbors(f)?;
            for e in edges {
                if !matches!(e.kind, EdgeKind::Link) {
                    continue;
                }
                let lands = LinkSpellings::new(&e.src, &e.dst).resolves_to(path, |spelling| {
                    indexed.contains(spelling) || listed.lists(spelling)
                });
                if lands {
                    let edge = Edge {
                        src: e.src,
                        dst: path.to_string(),
                        kind: e.kind,
                        anchor: e.anchor,
                    };
                    if !emit(&edge) {
                        return Err(ChanError::Cancelled);
                    }
                    out.push(edge);
                }
            }
        }
        out.sort_by(|a, b| a.src.cmp(&b.src));
        Ok(out)
    }
}

/// One page of the code report's files of a language.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LanguagePage<'a> {
    /// The language, in any case.
    pub(crate) language: &'a str,
    /// The directory the files are under; the workspace root when empty.
    pub(crate) dir: &'a str,
    /// How many of the matching files, in path order, come before the page.
    pub(crate) offset: usize,
    /// The most files the page holds.
    pub(crate) limit: usize,
}

impl TenantWorkspace {
    /// The files of `page` from the code report of the workspace `view`
    /// pins, in path order. A cold report, or one kept under an older
    /// scope, is scanned first, and that scan stops once `cancel` is set.
    /// It refuses a view of another tenant, and runs the view's final check
    /// once the page is read. Blocking.
    pub(crate) fn maintained_language_page(
        &self,
        view: &WorkspaceReadView,
        page: LanguagePage<'_>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<ReportFileStats>, ReadRefused<ChanError>> {
        self.own_view(view).map_err(ReadRefused::Stale)?;
        let outcome =
            view.pinned
                .language_page(page.language, page.dir, page.offset, page.limit, cancel);
        view.settle(outcome)
    }
}

#[cfg(test)]
impl WorkspaceReadView {
    /// The root of the pinned workspace, for a test hook that is keyed by
    /// it.
    pub(crate) fn test_root(&self) -> &std::path::Path {
        self.pinned.root()
    }
}

/// [`walk_directories`], for a test outside this module tree.
#[cfg(test)]
pub(crate) fn test_walk_directories(
    workspace: &chan_workspace::Workspace,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Option<std::collections::BTreeSet<String>> {
    walk_directories(workspace, limit, cancel)
}

/// [`directory_walk_limit`], for a test outside this module tree.
#[cfg(test)]
pub(crate) fn test_directory_walk_limit(root: &std::path::Path) -> usize {
    directory_walk_limit(root)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use chan_workspace::{Library, PathKind};
    use tempfile::TempDir;

    use super::*;

    /// A tenant of its own over a fresh workspace that holds Rust sources
    /// at three depths and a note, with what keeps the two on disk.
    struct Fixture {
        _config: TempDir,
        _root: TempDir,
        tenant: TenantWorkspace,
    }

    fn fixture() -> Fixture {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library = Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        for path in ["lib/d.rs", "src/a.rs", "src/b.rs", "src/sub/c.rs"] {
            workspace
                .write_text(path, "fn f() {}\n")
                .expect("a counted file");
        }
        workspace.write_text("notes/n.md", "# N\n").expect("a note");
        let tenant = TenantWorkspace::test_over(library, workspace);
        Fixture {
            _config: config,
            _root: root,
            tenant,
        }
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

    /// The paths of a language page, or how the read was refused.
    fn page_of(
        tenant: &TenantWorkspace,
        view: &WorkspaceReadView,
        page: LanguagePage<'_>,
    ) -> Result<Vec<String>, String> {
        match tenant.maintained_language_page(view, page, None) {
            Ok(rows) => Ok(rows.into_iter().map(|row| row.path).collect()),
            Err(ReadRefused::Stale(error)) => Err(told::<()>(Err(error)).into()),
            Err(ReadRefused::Failed(error)) => Err(format!("failed: {error}")),
        }
    }

    /// Every trusted read of a graph load answers as the final check does,
    /// with nothing of what it read, on a view of a generation the gate has
    /// left, though the cell still holds the workspace it read. The same
    /// reads answer on the view before that and on a view taken after.
    #[test]
    fn every_trusted_graph_read_of_a_view_that_is_not_current_answers_as_the_check() {
        let fx = fixture();
        let link = Edge {
            src: "notes/n.md".into(),
            dst: "src/a.rs".into(),
            kind: EdgeKind::Link,
            anchor: None,
        };
        let indexed = BTreeSet::new();
        let answers = |view: &WorkspaceReadView| {
            [
                told(view.tree_walk(None)),
                told(view.link_targets_on_disk(std::slice::from_ref(&link), &indexed, None)),
                told(view.graph_path_class("src/a.rs")),
                told(view.graph_path_classes(["src", "src/a.rs"])),
            ]
        };
        let kept = fx.tenant.read_view().expect("a filled cell");
        let before = answers(&kept);
        fx.tenant.gate.test_advance_generation();
        let stale = answers(&kept);
        let fresh = answers(&fx.tenant.read_view().expect("a filled cell"));
        assert_eq!(
            (before, stale, fresh),
            (["current"; 4], ["busy"; 4], ["current"; 4]),
            "[tree_walk, link_targets_on_disk, graph_path_class, graph_path_classes] on (the \
             view in its generation, the same view once the gate left it, a view taken after)"
        );
    }

    /// What the trusted reads of a graph load answer on a current view is
    /// what the tree holds: the walk lists the files and the directories,
    /// the lookup finds a link's target that is a file on disk and none that
    /// is not there, and the class batch answers each path in the order
    /// given, `None` for a path with no class to read, as the one-path read
    /// answers the same path.
    #[test]
    fn the_trusted_graph_reads_answer_what_the_tree_holds() {
        let fx = fixture();
        let view = fx.tenant.read_view().expect("a filled cell");
        let TreeWalk::Listed { files, dirs } = view.tree_walk(None).expect("a current view") else {
            panic!("fixture: the walk is not under the listing cap");
        };
        let link = |dst: &str| Edge {
            src: "notes/n.md".into(),
            dst: dst.into(),
            kind: EdgeKind::Link,
            anchor: None,
        };
        let found = view
            .link_targets_on_disk(
                &[link("src/a.rs"), link("src/gone.rs")],
                &BTreeSet::new(),
                None,
            )
            .expect("a current view");
        let kind = |class: Option<PathClass>| class.map(|class| class.kind);
        let paths = ["src/a.rs", "src", "../outside", ""];
        let batch: Vec<Option<PathKind>> = view
            .graph_path_classes(paths)
            .expect("a current view")
            .into_iter()
            .map(kind)
            .collect();
        let single: Vec<Option<PathKind>> = paths
            .iter()
            .map(|path| kind(view.graph_path_class(path).expect("a current view")))
            .collect();
        let set = |paths: &[&str]| -> BTreeSet<String> {
            paths.iter().map(|path| path.to_string()).collect()
        };
        assert_eq!(
            (files, dirs, found, batch, single),
            (
                set(&[
                    "lib/d.rs",
                    "notes/n.md",
                    "src/a.rs",
                    "src/b.rs",
                    "src/sub/c.rs"
                ]),
                set(&["lib", "notes", "src", "src/sub"]),
                (set(&["src/a.rs"]), BTreeSet::new()),
                vec![
                    Some(PathKind::RegularFile),
                    Some(PathKind::Directory),
                    None,
                    Some(PathKind::Directory)
                ],
                vec![
                    Some(PathKind::RegularFile),
                    Some(PathKind::Directory),
                    None,
                    Some(PathKind::Directory)
                ],
            ),
            "(the walk's files, its directories, the link targets found on disk as (files, \
             directories), the classes of [a file, a folder, a path out of the root, the root] \
             read as one batch, the same read one path at a time)"
        );
    }

    /// A language page is the page its four values name: the files of the
    /// language under the directory, in path order, past `offset` of them
    /// and no more than `limit`. It answers as the final check does on a
    /// view of a generation the gate has left and on a view of another
    /// tenant, and answers the page on the view before that and on a view
    /// taken after.
    #[test]
    fn a_language_page_is_the_page_asked_for_and_answers_as_the_check_once_its_view_is_not_current()
    {
        let (ours, theirs) = (fixture(), fixture());
        let page = LanguagePage {
            language: "rust",
            dir: "src",
            offset: 1,
            limit: 2,
        };
        let kept = ours.tenant.read_view().expect("a filled cell");
        let before = page_of(&ours.tenant, &kept, page);
        ours.tenant.gate.test_advance_generation();
        let stale = page_of(&ours.tenant, &kept, page);
        let fresh = page_of(
            &ours.tenant,
            &ours.tenant.read_view().expect("a filled cell"),
            page,
        );
        let foreign = page_of(
            &ours.tenant,
            &theirs.tenant.read_view().expect("a filled cell"),
            page,
        );
        let asked = || -> Result<Vec<String>, String> {
            Ok(vec!["src/b.rs".to_string(), "src/sub/c.rs".to_string()])
        };
        let busy = || -> Result<Vec<String>, String> { Err("busy".to_string()) };
        assert_eq!(
            (before, stale, fresh, foreign),
            (asked(), busy(), asked(), busy()),
            "the Rust files under src, past the first and two at most, on (the view in its \
             generation, the same view once the gate left it, a view taken after, a view of \
             another tenant)"
        );
    }
}
