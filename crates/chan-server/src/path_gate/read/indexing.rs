//! The indexing state: the directory coverage the Dashboard draws, read
//! through the scan the view's own indexer keeps of the view's own
//! workspace, so the coverage, the status and the readiness a route answers
//! with are all of one cell. The scan stays here: a route gets the rows and
//! the file the indexer is on, or a stream that writes its frames itself.

use std::sync::Arc;

use axum::body::Bytes;
use chan_workspace::{fs_ops, WorkspaceReadiness};
use serde::Serialize;

use super::super::indexer::spine::{IndexingStateNode, Mode, Scan, Snapshot};
use super::super::indexer::IndexStatus;
use super::{ReadRefused, WorkspaceReadView};
use crate::state::StateAccessError;
use crate::stream_bridge::BridgeSender;

/// A scan of the indexing state, waited for on the view's own indexer and
/// paired with the view, so what it loads is the workspace that indexer
/// covers.
pub(crate) struct IndexingScan {
    scan: Scan,
    view: WorkspaceReadView,
}

/// The directory coverage a scan answered with, and the file the indexer is
/// on where one identifies its activity.
pub(crate) struct IndexingNodes {
    snapshot: Arc<Snapshot>,
    current: Option<String>,
}

impl IndexingNodes {
    /// Every directory row of the coverage, each parent before its children.
    pub(crate) fn nodes(&self) -> &[IndexingStateNode] {
        &self.snapshot.nodes
    }

    /// The workspace-relative file the indexer is on, when its status names
    /// one the workspace still holds as a regular file in scope.
    pub(crate) fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }
}

impl WorkspaceReadView {
    /// Wait for the indexing-state scan of the view's indexer, which one
    /// reader at a time holds. A `stream` scan also marks the coverage as
    /// watched, so for a while the indexer announces the file of each edit.
    pub(crate) async fn indexing_scan(&self, stream: bool) -> IndexingScan {
        IndexingScan {
            scan: self.indexer.spine.acquire(stream).await,
            view: self.clone(),
        }
    }
}

impl IndexingScan {
    /// The whole coverage, loaded at once, with the file the indexer is on
    /// under `status` and `readiness`. It runs the view's final check once
    /// the coverage is loaded. Blocking: a cold scan walks the tree.
    pub(crate) fn nodes(
        self,
        status: &IndexStatus,
        readiness: WorkspaceReadiness,
    ) -> Result<IndexingNodes, ReadRefused<chan_workspace::ChanError>> {
        let IndexingScan { scan, view } = self;
        let workspace: &chan_workspace::Workspace = &view.pinned;
        let outcome = scan
            .load(workspace, None, |_| Ok(()), |_| Ok(()), || false)
            .map(|answer| {
                let (_, current) = current_activity(workspace, status, readiness);
                IndexingNodes {
                    snapshot: answer.snapshot,
                    current: current.map(str::to_owned),
                }
            });
        view.settle(outcome)
    }

    /// The coverage as frames on `frames`: the meta frame, provisional rows
    /// while a cold walk runs, the rows that differ from the revision `since`
    /// names, and the done frame. The view's final check runs before the
    /// done frame, and a view that is no longer current ends the stream with
    /// the check's refusal as its error frame in its place. Any other failure
    /// ends it with its own error frame, but a reader that went away, which
    /// is sent nothing more. Blocking: a cold scan walks the tree.
    pub(crate) fn stream(
        self,
        status: IndexStatus,
        readiness: WorkspaceReadiness,
        since: Option<&str>,
        frames: &BridgeSender<Bytes>,
    ) {
        let IndexingScan { scan, view } = self;
        let result = stream_spine(scan, &view, status, readiness, since, frames);
        if let Err(error) = result {
            if !matches!(error, chan_workspace::ChanError::Cancelled) {
                let _ = send_event(
                    frames,
                    SpineEvent::Error {
                        error: error.to_string(),
                    },
                );
            }
        }
    }
}

/// The words a 503 or a 500 of the same refusal carries
/// ([`err_state`](crate::error::err_state)), for a stream whose status went
/// out with its first frame.
fn refusal_words(refusal: &StateAccessError) -> String {
    match refusal {
        StateAccessError::Busy => crate::error::WORKSPACE_BUSY.to_string(),
        StateAccessError::Reopening => crate::error::WORKSPACE_REOPENING.to_string(),
        StateAccessError::Missing => refusal.to_string(),
    }
}

/// A batch carries the most recent file, while a scan or recovery can
/// have no path at all. Neither changes a directory's committed coverage.
fn activity(status: &IndexStatus, readiness: WorkspaceReadiness) -> (&'static str, Option<&str>) {
    match status {
        IndexStatus::Building { file, .. } if file.is_empty() => ("scanning", None),
        IndexStatus::Building { file, .. } | IndexStatus::Reindexing { file } => (
            "indexing",
            fs_ops::is_indexable_text(file).then_some(file.as_str()),
        ),
        IndexStatus::Idle {
            embedding: Some(progress),
            ..
        } => (
            "embedding",
            progress.file.as_deref().filter(|file| !file.is_empty()),
        ),
        IndexStatus::Idle { .. } if !readiness.is_ready() => ("scanning", None),
        IndexStatus::Idle { .. } => ("idle", None),
        IndexStatus::Error { .. } => ("error", None),
    }
}

/// A watcher can be forgetting a path already gone, or the last file
/// reported by a slow batch can have vanished since its progress tick.
fn current_activity<'a>(
    workspace: &chan_workspace::Workspace,
    status: &'a IndexStatus,
    readiness: WorkspaceReadiness,
) -> (&'static str, Option<&'a str>) {
    let (stage, file) = activity(status, readiness);
    let file = file.filter(|path| {
        workspace.scope_policy().includes(path, false)
            && matches!(
                workspace.classify_workspace_path(path),
                Ok(chan_workspace::WorkspacePath::Regular(_))
            )
    });
    (stage, file)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SpineEvent<'a> {
    Meta {
        root: &'a str,
        mode: Mode,
        activity: &'a str,
        file: Option<&'a str>,
    },
    Nodes {
        nodes: &'a [IndexingStateNode],
    },
    Done {
        revision: &'a str,
    },
    Error {
        error: String,
    },
}

fn send_event(frames: &BridgeSender<Bytes>, event: SpineEvent<'_>) -> chan_workspace::Result<()> {
    let mut line = serde_json::to_vec(&event)
        .map_err(|e| chan_workspace::ChanError::Io(format!("indexing stream: {e}")))?;
    line.push(b'\n');
    if !frames.send(Bytes::from(line)) {
        return Err(chan_workspace::ChanError::Cancelled);
    }
    Ok(())
}

fn stream_spine(
    scan: Scan,
    view: &WorkspaceReadView,
    status: IndexStatus,
    readiness: WorkspaceReadiness,
    since: Option<&str>,
    frames: &BridgeSender<Bytes>,
) -> chan_workspace::Result<()> {
    const BATCH: usize = 128;
    let workspace: &chan_workspace::Workspace = &view.pinned;
    let (activity, file) = current_activity(workspace, &status, readiness);
    let mut pending = Vec::with_capacity(BATCH);
    let flush = |batch: &mut Vec<IndexingStateNode>| -> chan_workspace::Result<()> {
        if !batch.is_empty() {
            send_event(frames, SpineEvent::Nodes { nodes: batch })?;
            batch.clear();
        }
        Ok(())
    };
    let mut seen = 0;
    let mut last = std::time::Instant::now();
    let answer = scan.load(
        workspace,
        since,
        |mode| {
            send_event(
                frames,
                SpineEvent::Meta {
                    root: "",
                    mode,
                    activity,
                    file,
                },
            )
        },
        |path| {
            let Some(path) = path else {
                return flush(&mut pending);
            };
            pending.push(IndexingStateNode::pending(path.to_owned()));
            seen += 1;
            if seen <= 2
                || pending.len() == BATCH
                || last.elapsed() >= std::time::Duration::from_millis(50)
            {
                flush(&mut pending)?;
                last = std::time::Instant::now();
            }
            Ok(())
        },
        || frames.is_closed(),
    )?;
    flush(&mut pending)?;
    if answer.mode != Mode::Unchanged {
        for (i, node) in answer.snapshot.nodes.iter().enumerate() {
            if frames.is_closed() {
                return Err(chan_workspace::ChanError::Cancelled);
            }
            if answer.mode == Mode::Patch
                && answer.previous.as_ref().and_then(|old| old.nodes.get(i)) == Some(node)
            {
                continue;
            }
            if seen > 0 && node.children_count == 0 && node.indexable_files == 0 {
                continue;
            }
            pending.push(node.clone());
            if pending.len() == BATCH {
                flush(&mut pending)?;
            }
        }
        flush(&mut pending)?;
    }
    // The done frame vouches for every frame before it, so it goes out only
    // while the view is still the cell's own.
    match view.still_current() {
        Ok(()) => send_event(
            frames,
            SpineEvent::Done {
                revision: &answer.snapshot.revision,
            },
        ),
        Err(refusal) => send_event(
            frames,
            SpineEvent::Error {
                error: refusal_words(&refusal),
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use chan_workspace::Library;
    use tempfile::TempDir;

    use super::*;
    use crate::path_gate::indexer::EmbedProgress;
    use crate::path_gate::TenantWorkspace;
    use crate::stream_bridge::StreamBridge;

    /// A tenant of its own over a fresh workspace with one note, with what
    /// keeps the two on disk.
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
        workspace.write_text("notes/a.md", "# a\n").expect("a note");
        let tenant = TenantWorkspace::test_over(library, workspace);
        Fixture {
            _config: config,
            _root: root,
            tenant,
        }
    }

    /// What a scan's whole answer was: an answer, the check's refusal, or
    /// its own failure.
    fn told(answer: Result<IndexingNodes, ReadRefused<chan_workspace::ChanError>>) -> String {
        match answer {
            Ok(_) => "current".into(),
            Err(ReadRefused::Stale(StateAccessError::Busy)) => "busy".into(),
            Err(ReadRefused::Stale(StateAccessError::Missing)) => "missing".into(),
            Err(ReadRefused::Stale(StateAccessError::Reopening)) => "reopening".into(),
            Err(ReadRefused::Failed(error)) => format!("failed: {error}"),
        }
    }

    /// Every frame `scan` streams, in order, once its producer returned.
    async fn streamed(
        scan: IndexingScan,
        status: IndexStatus,
        readiness: WorkspaceReadiness,
    ) -> Vec<Bytes> {
        let mut bridge = StreamBridge::spawn(
            &crate::state::test_support::make_test_bulk_transfer_tenant(),
            move |frames| scan.stream(status, readiness, None, frames),
        )
        .unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = bridge.first().await {
            frames.push(frame);
        }
        frames
    }

    /// How a stream ended: its last frame's type, with an error frame's
    /// words.
    fn ending(frames: &[Bytes]) -> String {
        let last: serde_json::Value =
            serde_json::from_slice(frames.last().expect("a frame")).expect("a JSON frame");
        match last["type"].as_str() {
            Some("error") => format!("error: {}", last["error"].as_str().unwrap_or_default()),
            other => other.unwrap_or_default().to_string(),
        }
    }

    /// A batch carries the most recent file, while a scan or an embedding
    /// pass can have none: the activity names its stage either way, and a
    /// file only where the status carries one.
    #[test]
    fn the_activity_names_a_file_only_where_the_status_carries_one() {
        let embed = |file| IndexStatus::Idle {
            indexed_docs: 2,
            indexed_vectors: 0,
            model: String::new(),
            embedding: Some(EmbedProgress {
                done: 1,
                total: 2,
                file,
            }),
        };
        let current = "notes/current.md";
        for (status, phase, file) in [
            (
                IndexStatus::Building {
                    current: 0,
                    total: 0,
                    file: String::new(),
                },
                "scanning",
                None,
            ),
            (
                IndexStatus::Reindexing {
                    file: current.into(),
                },
                "indexing",
                Some(current),
            ),
            (embed(Some(current.into())), "embedding", Some(current)),
            (embed(None), "embedding", None),
        ] {
            assert_eq!(
                activity(&status, WorkspaceReadiness::default()),
                (phase, file)
            );
        }
    }

    /// A scan through a view of a generation the gate has left answers as
    /// the final check does, though the cell still holds the workspace it
    /// loaded: its whole answer is the check's refusal, and its stream ends
    /// with the words of that refusal's 503 as its error frame in place of
    /// the done frame. The same scans answer on the view before that, and on
    /// a view taken after.
    #[tokio::test]
    async fn an_indexing_scan_through_a_view_that_is_not_current_answers_as_the_check() {
        let fx = fixture();
        let answers = |view: WorkspaceReadView| async move {
            let status = view.index_status();
            let readiness = view.readiness();
            let whole = told(view.indexing_scan(false).await.nodes(&status, readiness));
            let frames = streamed(view.indexing_scan(true).await, status, readiness).await;
            (whole, ending(&frames))
        };
        let kept = fx.tenant.read_view().expect("a filled cell");
        let before = answers(kept.clone()).await;
        fx.tenant.gate.test_advance_generation();
        let stale = answers(kept).await;
        let fresh = answers(fx.tenant.read_view().expect("a filled cell")).await;
        let current = || ("current".to_string(), "done".to_string());
        assert_eq!(
            (before, stale, fresh),
            (
                current(),
                (
                    "busy".to_string(),
                    format!("error: {}", crate::error::WORKSPACE_BUSY)
                ),
                current()
            ),
            "(the whole answer, the stream's last frame) on (the view in its generation, the same \
             view once the gate left it, a view taken after)"
        );
    }
}
