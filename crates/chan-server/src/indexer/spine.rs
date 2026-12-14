//! Directory coverage for the Dashboard. Only the directory rows survive
//! a load. Activity changes at file speed and is deliberately independent.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chan_workspace::{fs_ops, ChanError, Result, WatchEvent, WatchKind, Workspace};
use serde::Serialize;

/// One cache per open indexer. Waiting behind a cold scan takes no blocking
/// thread, and the watcher never takes the scan lock.
#[derive(Default)]
pub(crate) struct Spine {
    tree: AtomicU64,
    observed: Mutex<Option<Instant>>,
    latest: Arc<tokio::sync::Mutex<Option<Arc<Snapshot>>>>,
}

impl Spine {
    pub(super) fn invalidate(&self) {
        self.tree.fetch_add(1, Ordering::Release);
    }

    pub(super) fn note_watch(&self, event: &WatchEvent) {
        // A content edit changes coverage at the next BM25 commit. A
        // creation or removal also changes the denominator. Some platforms
        // cannot tell a removed directory from a removed file.
        if event.kind != WatchKind::Modified
            && (event.is_dir
                || event.kind != WatchKind::Created
                || event.path.as_deref().is_none_or(fs_ops::is_indexable_text))
        {
            self.invalidate();
        }
    }

    /// Avoid sending per-edit frames to workspaces with no Dashboard
    /// reading them. Allow several missed three-second polls.
    pub(super) fn observed(&self) -> bool {
        self.observed
            .lock()
            .is_ok_and(|last| last.is_some_and(|when| when.elapsed() < Duration::from_secs(15)))
    }

    pub(crate) async fn acquire(&self, stream: bool) -> Scan {
        if stream {
            if let Ok(mut last) = self.observed.lock() {
                *last = Some(Instant::now());
            }
        }
        let latest = self.latest.clone().lock_owned().await;
        Scan {
            latest,
            tree: self.tree.load(Ordering::Acquire),
        }
    }
}

pub(crate) struct Scan {
    latest: tokio::sync::OwnedMutexGuard<Option<Arc<Snapshot>>>,
    tree: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Tree {
    change: u64,
    policy: u64,
    recovery: u64,
}

pub(crate) struct Snapshot {
    tree: Tree,
    reader: u64,
    // An orphan still in BM25 cannot contribute to a live directory. If
    // there were any, recheck membership on the next commit too.
    orphans: bool,
    pub(crate) revision: String,
    pub(crate) nodes: Vec<IndexingStateNode>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Replace,
    Patch,
    Unchanged,
}

pub(crate) struct Answer {
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) mode: Mode,
    pub(crate) previous: Option<Arc<Snapshot>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IndexingStateNode {
    pub(crate) path: String,
    pub(crate) state: IndexingDirectoryState,
    pub(crate) children_count: usize,
    pub(crate) indexable_files: usize,
    pub(crate) indexed_files: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IndexingDirectoryState {
    Indexed,
    Indexing,
    Pending,
}

impl IndexingStateNode {
    pub(crate) fn pending(path: String) -> Self {
        Self {
            path,
            state: IndexingDirectoryState::Pending,
            children_count: 0,
            indexable_files: 0,
            indexed_files: 0,
        }
    }

    fn update_state(&mut self) {
        self.state = if self.indexable_files > 0 && self.indexed_files == self.indexable_files {
            IndexingDirectoryState::Indexed
        } else {
            IndexingDirectoryState::Pending
        };
    }
}

pub(crate) fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _name)| parent)
}

impl Scan {
    /// The opening frame precedes even the BM25 term scan. A cold walk
    /// publishes provisional directory names as it sees them, parent first.
    /// Only complete answers enter the cache. A change during the scan
    /// leaves its original generation attached, so the next read refreshes.
    pub(crate) fn load(
        mut self,
        workspace: &Workspace,
        since: Option<&str>,
        start: impl FnOnce(Mode) -> Result<()>,
        mut preview: impl FnMut(Option<&str>) -> Result<()>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Answer> {
        workspace.ensure_root_available()?;
        let policy = workspace.scope_policy();
        let tree = Tree {
            change: self.tree,
            policy: policy.generation().get(),
            recovery: workspace.generation().get(),
        };
        let reader = workspace.index_reader_generation()?;
        let previous = self.latest.as_ref().filter(|snap| snap.tree == tree);
        let held = previous.is_some_and(|snap| Some(snap.revision.as_str()) == since);
        if let Some(snapshot) = previous.filter(|snap| snap.reader == reader) {
            let mode = if held { Mode::Unchanged } else { Mode::Replace };
            start(mode)?;
            return Ok(Answer {
                snapshot: snapshot.clone(),
                mode,
                previous: None,
            });
        }
        // Patch only when reusing exactly the same rows. Even a walk
        // triggered by an orphan can observe a newly removed directory.
        let reusable = previous.filter(|snap| !snap.orphans);
        let mode = if held && reusable.is_some() {
            Mode::Patch
        } else {
            Mode::Replace
        };
        start(mode)?;
        let (nodes, orphans) = if let Some(previous) = reusable {
            let paths = workspace.indexed_path_set(&cancelled)?;
            refresh_coverage(&previous.nodes, paths, &cancelled)?
        } else {
            // The directory-only budget is independent of how many files
            // the tree contains. The walker reads no per-file stat data.
            let root = workspace.root();
            // The recursive walk descends immediately. Publish the whole
            // first tier before paying for either BM25 or a deep subtree.
            preview(Some(""))?;
            let mut top = Vec::new();
            for entry in fs_ops::walk_workspace_level_scoped(root, &policy) {
                if cancelled() {
                    return Err(ChanError::Cancelled);
                }
                if entry.file_type().is_dir() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if top.len() == fs_ops::LIST_TREE_LIMIT {
                        return Err(ChanError::ListingTooLarge {
                            observed: top.len() + 1,
                            limit: fs_ops::LIST_TREE_LIMIT,
                        });
                    }
                    preview(Some(&name))?;
                    top.push(name);
                }
            }
            preview(None)?;
            let entries = fs_ops::walk_workspace_scoped(root, &policy).filter_map(|entry| {
                let rel = entry.path().strip_prefix(root).ok()?;
                Some((fs_ops::rel_path_text(rel), entry.file_type().is_dir()))
            });
            let mut paths = workspace.indexed_path_set(&cancelled)?;
            let nodes = walk(
                top,
                entries,
                &mut paths,
                |dir| preview(Some(dir)),
                &cancelled,
            )?;
            (nodes, !paths.is_empty())
        };
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let snapshot = Arc::new(Snapshot {
            tree,
            reader,
            orphans,
            revision: format!("{:016x}", rand::random::<u64>()),
            nodes,
        });
        let previous = self.latest.replace(snapshot.clone());
        Ok(Answer {
            snapshot,
            mode,
            previous,
        })
    }
}

/// The walk sees a parent before its children. Accumulate direct counts
/// only, then roll them up once per directory in reverse path order.
pub(crate) fn walk(
    top: Vec<String>,
    entries: impl IntoIterator<Item = (String, bool)>,
    paths: &mut HashSet<String>,
    mut preview: impl FnMut(&str) -> Result<()>,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<IndexingStateNode>> {
    let mut root = IndexingStateNode::pending(String::new());
    root.children_count = top.len();
    let mut rows = BTreeMap::from([(String::new(), root)]);
    for path in top {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        rows.insert(path.clone(), IndexingStateNode::pending(path));
    }
    for (path, is_dir) in entries {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        if !is_dir && !fs_ops::is_indexable_text(&path) {
            continue;
        }
        if is_dir && !path.contains('/') && rows.contains_key(&path) {
            continue;
        }
        let Some(parent) = rows.get_mut(parent_dir(&path)) else {
            continue;
        };
        if is_dir {
            parent.children_count += 1;
            if rows.len() > fs_ops::LIST_TREE_LIMIT {
                return Err(ChanError::ListingTooLarge {
                    observed: rows.len(),
                    limit: fs_ops::LIST_TREE_LIMIT,
                });
            }
            preview(&path)?;
            rows.insert(path.clone(), IndexingStateNode::pending(path));
        } else {
            parent.indexable_files += 1;
            parent.indexed_files += usize::from(paths.remove(&path));
        }
    }
    let mut nodes: Vec<_> = rows.into_values().collect();
    roll_up(&mut nodes, true, &cancelled)?;
    Ok(nodes)
}

fn refresh_coverage(
    previous: &[IndexingStateNode],
    paths: HashSet<String>,
    cancelled: impl Fn() -> bool,
) -> Result<(Vec<IndexingStateNode>, bool)> {
    let mut nodes = previous.to_vec();
    for node in &mut nodes {
        node.indexed_files = 0;
    }
    let mut orphans = false;
    for path in paths {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let parent = parent_dir(&path);
        if let Ok(i) = nodes.binary_search_by(|node| node.path.as_str().cmp(parent)) {
            nodes[i].indexed_files += 1;
        } else {
            orphans = true;
        }
    }
    roll_up(&mut nodes, false, &cancelled)?;
    Ok((nodes, orphans))
}

fn roll_up(
    nodes: &mut [IndexingStateNode],
    eligible: bool,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    for i in (0..nodes.len()).rev() {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let (above, here) = nodes.split_at_mut(i);
        let node = &mut here[0];
        node.update_state();
        let parent = parent_dir(&node.path);
        if let Ok(j) = above.binary_search_by(|n| n.path.as_str().cmp(parent)) {
            above[j].indexed_files += node.indexed_files;
            if eligible {
                above[j].indexable_files += node.indexable_files;
            }
        }
    }
    Ok(())
}
