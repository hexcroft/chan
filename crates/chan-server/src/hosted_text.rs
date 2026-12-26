//! The tenant's hosted MCP text adapter ([`HostedAdapter`]): `read_file` and
//! `write_file` of a [`chan_llm::mcp::Server::hosted`] server, never answered
//! through the workspace resolver. A read is answered through the document
//! and drawing registries and the path gate, as the tenant's pages and
//! routes are answered; a write answers busy and issues nothing.
//!
//! Each call is one top-level operation of the path gate. It holds the
//! tenant's state for that call alone, takes the workspace and the gate's
//! generation in one snapshot of the cell without waiting for it, and holds
//! that workspace weak until it first uses it, so no reset's or import's
//! drain waits for a call that is parked. Every admission of the call is
//! checked against that generation, and every wait ends by
//! [`HOSTED_ISSUE_WAIT`] from the call's start, answering busy.
//!
//! A read serves what holds the path: a live document's text, with its base
//! and no time; a live drawing's scene view, with neither; and a cold file's
//! bytes, read under the path's read hold, with the stored clean base where
//! its history proves them and the read's time where the read buffered them.
//! A cold file whose recovery is not settled is refused with no page. A key
//! chan-llm would not take as a base's path is served with no base and no
//! time on every surface.

use std::future::Future;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chan_llm::mcp::{HostedFuture, HostedPage, HostedText, HostedTextError, HostedWritten};
use chan_llm::tools::{text_page, READ_FILE_CAP_BYTES};
use chan_llm::{HostedBase, LlmError};
use chan_workspace::{ChanError, ColdTextRead, Workspace};
use tokio::time::Instant;

use crate::doc_sessions::{classify_cold, ColdAuthority, DocRead, ReadHold};
use crate::path_gate;
use crate::state::{AppState, StateAccessError};

/// How long a hosted call may wait before it issues anything, counted from
/// its start: each of its waits (the gate's admission, a cold read's turn on
/// the blocking pool) ends by then, and the call answers busy.
pub(crate) const HOSTED_ISSUE_WAIT: Duration = Duration::from_secs(2);

/// What a cold read of a file whose recovery is not settled answers, in
/// place of a page.
const UNSETTLED: &str = "the file's recovery is not settled";

/// The tenant's [`HostedText`] adapter. It holds the tenant's state weak: a
/// call that finds it gone answers [`HostedTextError::Closed`].
pub(crate) struct HostedAdapter {
    state: Weak<AppState>,
}

impl HostedAdapter {
    pub(crate) fn new(state: Weak<AppState>) -> Self {
        Self { state }
    }

    /// The frame of a call of `path` ([`Call`]), taken before it touches the
    /// path: the tenant's state, the path's key, one snapshot of the cell and
    /// the gate's generation, and the call's deadline.
    async fn call(&self, path: &str) -> Result<Call, HostedTextError> {
        let deadline = Instant::now() + HOSTED_ISSUE_WAIT;
        let state = self.state.upgrade().ok_or(HostedTextError::Closed)?;
        let key = crate::routes::session_path(path).map_err(other)?;
        let (workspace, generation) = state.try_workspace_at().map_err(|error| match error {
            StateAccessError::Busy | StateAccessError::Reopening => HostedTextError::Busy,
            StateAccessError::Missing => HostedTextError::Closed,
        })?;
        #[cfg(test)]
        holds::SNAPSHOT
            .run_on_pool(&state.workspace_root, &key)
            .await;
        let portable = portable(&key);
        Ok(Call {
            state,
            key,
            workspace,
            generation,
            portable,
            deadline,
        })
    }
}

impl HostedText for HostedAdapter {
    fn read(
        &self,
        path: String,
        offset: u64,
        _expected_base: Option<HostedBase>,
        _cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedPage> {
        hosted(async move { self.call(&path).await?.read(offset).await })
    }

    /// Nothing is issued: a write answers busy once its frame is taken.
    fn write(
        &self,
        path: String,
        _content: String,
        _expected_base: Option<HostedBase>,
        _expected_mtime_ns: Option<i64>,
        _cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedWritten> {
        hosted(async move {
            let _call = self.call(&path).await?;
            Err(HostedTextError::Busy)
        })
    }
}

/// `call` as a hosted future: boxed, lazy, and run as one top-level
/// operation of the path gate, in which each of its admissions is counted.
fn hosted<'a, T>(
    call: impl Future<Output = Result<T, HostedTextError>> + Send + 'a,
) -> HostedFuture<'a, T> {
    Box::pin(path_gate::top_level(call))
}

/// A call's frame ([`HostedAdapter::call`]).
struct Call {
    /// The tenant's state, held for this call alone.
    state: Arc<AppState>,
    /// The path's key, the one spelling the registries and the gate use.
    key: String,
    /// The workspace of the call's snapshot of the cell, weak until the call
    /// first uses it.
    workspace: Weak<Workspace>,
    /// The gate's generation in that snapshot.
    generation: u64,
    /// Whether the key may name a base ([`portable`]).
    portable: bool,
    /// What every wait of the call ends by.
    deadline: Instant,
}

impl Call {
    /// Serve the page of the path from byte `offset`. The path is admitted
    /// for a read in the call's generation by its deadline, and served from
    /// a live document, else a live drawing, else the disk ([`Self::cold`]),
    /// as `GET` serves it.
    async fn read(self, offset: u64) -> Result<HostedPage, HostedTextError> {
        let admitted = self
            .state
            .doc_sessions
            .http_read(&self.key, Some(self.deadline), Some(self.generation))
            .await
            .map_err(|path_gate::Busy| HostedTextError::Busy)?;
        let served = match admitted {
            DocRead::Live(view, evidence) => Served {
                content: cut(&view.content, offset)?,
                size: view.content.len() as u64,
                mtime_ns: None,
                base: view.epoch.map(|epoch| HostedBase {
                    path: self.key.clone(),
                    epoch,
                    version: view.authority_version,
                    checkpoint: evidence.checkpoint,
                }),
            },
            DocRead::Cold { hold, may_label } => {
                let drawing = self.state.scene_sessions.get(&self.key);
                if let Some(session) = drawing.filter(|session| !session.is_removed()) {
                    let view = session.http_read_view();
                    drop(hold);
                    Served {
                        content: cut(&view.content, offset)?,
                        size: view.content.len() as u64,
                        mtime_ns: None,
                        base: None,
                    }
                } else if !may_label {
                    // The path's history is unsettled or retiring, or its
                    // session is closing or removed: a later read may find
                    // it settled.
                    return Err(HostedTextError::Busy);
                } else {
                    self.cold(hold, offset).await?
                }
            }
        };
        Ok(served.page(self.portable))
    }

    /// A cold page, cut on the blocking pool under `hold` ([`ColdJob::run`]).
    /// The call waits for the job until its deadline and answers busy past
    /// it; a job the pool starts after the deadline reads nothing.
    async fn cold(&self, hold: ReadHold, offset: u64) -> Result<Served, HostedTextError> {
        let job = ColdJob {
            workspace: Weak::clone(&self.workspace),
            key: self.key.clone(),
            offset,
            hold,
            deadline: self.deadline,
            #[cfg(test)]
            root: self.state.workspace_root.clone(),
        };
        let cut = tokio::task::spawn_blocking(move || job.run());
        match tokio::time::timeout_at(self.deadline, cut).await {
            Ok(Ok(served)) => served.map_err(|refused| *refused),
            Ok(Err(failed)) => Err(other(ChanError::Io(failed.to_string()))),
            Err(_) => Err(HostedTextError::Busy),
        }
    }
}

/// A cold read's work on the blocking pool, under the path's read hold,
/// which it keeps until its page is cut.
struct ColdJob {
    workspace: Weak<Workspace>,
    key: String,
    offset: u64,
    hold: ReadHold,
    deadline: Instant,
    /// The workspace root the test holds of the call are keyed by.
    #[cfg(test)]
    root: std::path::PathBuf,
}

impl ColdJob {
    /// Read the file and cut its page, or nothing where the pool started the
    /// job at or past the call's deadline, the call having answered busy by
    /// then. The authority of the bytes read is classified before any page
    /// is cut ([`classify_cold`]): a file whose recovery is not settled is
    /// refused with no page; one the stored clean image proves is served that
    /// base and the read's time; any other buffered file is served the read's
    /// time and no base, the buffered read having checked its size, its
    /// times and its end around itself. A file past the buffered bound is
    /// paged from the handle the read admitted, never by opening its name
    /// again, with no base and no time. Its refusal is boxed, since a
    /// [`HostedTextError`] is large to return by value.
    fn run(self) -> Result<Served, Box<HostedTextError>> {
        #[cfg(test)]
        holds::COLD_JOB.run(&self.root, &self.key);
        if Instant::now() >= self.deadline {
            return Err(Box::new(HostedTextError::Busy));
        }
        let workspace = self.workspace.upgrade().ok_or(HostedTextError::Busy)?;
        #[cfg(test)]
        holds::note_cold_read(&self.root, &self.key);
        let read = workspace.read_cold_text(&self.key).map_err(other)?;
        #[cfg(test)]
        holds::COLD_READ.run(&self.root, &self.key);
        let text = match &read {
            ColdTextRead::Buffered { content, stat } => Some((content.as_str(), stat)),
            ColdTextRead::Large(_) => None,
        };
        let base = match classify_cold(&workspace, &self.key, text) {
            ColdAuthority::Proved {
                epoch,
                version,
                checkpoint,
            } => Some(HostedBase {
                path: self.key.clone(),
                epoch,
                version,
                checkpoint: Some(checkpoint),
            }),
            ColdAuthority::Baseless => None,
            ColdAuthority::Uncertain => {
                return Err(Box::new(LlmError::Core(UNSETTLED.into()).into()))
            }
        };
        let served = match read {
            ColdTextRead::Buffered { content, stat } => Served {
                content: cut(&content, self.offset).map_err(HostedTextError::Other)?,
                size: content.len() as u64,
                mtime_ns: stat.mtime_ns,
                base,
            },
            ColdTextRead::Large(reader) => {
                let page = reader.read_bounded_from(READ_FILE_CAP_BYTES, self.offset);
                let (content, stat) = page.map_err(other)?;
                Served {
                    content,
                    size: stat.size,
                    mtime_ns: None,
                    base: None,
                }
            }
        };
        drop(self.hold);
        Ok(served)
    }
}

/// A page as a surface cut it, before it leaves the adapter
/// ([`Self::page`]).
struct Served {
    content: String,
    size: u64,
    mtime_ns: Option<i64>,
    base: Option<HostedBase>,
}

impl Served {
    /// The page as it leaves the adapter. Where the key is not `portable`,
    /// it is served with no base and no time, whatever the surface; else
    /// its base is served as chan-llm decodes it, and one chan-llm would
    /// refuse is left out.
    fn page(self, portable: bool) -> HostedPage {
        if !portable {
            return HostedPage {
                content: self.content,
                size: self.size,
                mtime_ns: None,
                base: None,
            };
        }
        HostedPage {
            content: self.content,
            size: self.size,
            mtime_ns: self.mtime_ns,
            base: self.base.and_then(decoded),
        }
    }
}

/// The page of `text` from byte `offset`, cut as the bounded disk read
/// cuts a file of the same bytes, with its error where the offset falls
/// inside a character.
fn cut(text: &str, offset: u64) -> Result<String, LlmError> {
    text_page(text, offset).map(str::to_owned)
}

/// Whether `key` may name a base: chan-llm's decoder, which every base that
/// crosses the boundary meets, takes a probe base that names it.
fn portable(key: &str) -> bool {
    let probe = HostedBase {
        path: key.to_owned(),
        epoch: "0".repeat(32),
        version: 0,
        checkpoint: None,
    };
    decoded(probe).is_some()
}

/// `base` as chan-llm decodes it from the wire, or none where it refuses it.
fn decoded(base: HostedBase) -> Option<HostedBase> {
    let value = serde_json::to_value(&base).ok()?;
    serde_json::from_value(value).ok()
}

/// A workspace error as chan-llm converts one.
fn other(error: ChanError) -> HostedTextError {
    HostedTextError::Other(LlmError::from(error))
}

/// Steps a test runs at named points of the next hosted call of one path
/// under one workspace root, and how many cold reads reached the disk.
#[cfg(test)]
mod holds {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    type Key = (PathBuf, String);
    type Step = Box<dyn FnOnce() + Send>;

    /// A point of a call a test can run a step at.
    pub(super) struct Hold(Mutex<BTreeMap<Key, Step>>);

    impl Hold {
        const fn new() -> Self {
            Self(Mutex::new(BTreeMap::new()))
        }

        /// Run `step` at this point of the next hosted call of `rel` under
        /// `root`.
        pub(super) fn set(&self, root: &Path, rel: &str, step: impl FnOnce() + Send + 'static) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key(root, rel), Box::new(step));
        }

        fn take(&self, root: &Path, rel: &str) -> Option<Step> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key(root, rel))
        }

        /// Run the step set for `rel` under `root`, if any, on this thread.
        pub(super) fn run(&self, root: &Path, rel: &str) {
            if let Some(step) = self.take(root, rel) {
                step();
            }
        }

        /// [`Self::run`] from async code, on the blocking pool: a step may
        /// wait for its test, which the runtime runs.
        pub(super) async fn run_on_pool(&self, root: &Path, rel: &str) {
            if let Some(step) = self.take(root, rel) {
                tokio::task::spawn_blocking(step)
                    .await
                    .expect("a hosted call's test step returns");
            }
        }
    }

    fn key(root: &Path, rel: &str) -> Key {
        (root.to_path_buf(), rel.to_owned())
    }

    /// After the call's snapshot of the workspace cell, before it first
    /// upgrades the workspace.
    pub(super) static SNAPSHOT: Hold = Hold::new();
    /// In a cold read's job, before it reads the call's deadline.
    pub(super) static COLD_JOB: Hold = Hold::new();
    /// In a cold read's job, once `read_cold_text` admitted the file and
    /// before its authority is classified.
    pub(super) static COLD_READ: Hold = Hold::new();

    static COLD_READS: Mutex<BTreeMap<Key, usize>> = Mutex::new(BTreeMap::new());

    /// Count a cold read's job of `rel` under `root` that reached
    /// `read_cold_text`.
    pub(super) fn note_cold_read(root: &Path, rel: &str) {
        *COLD_READS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key(root, rel))
            .or_default() += 1;
    }

    /// How many cold reads' jobs of `rel` under `root` reached
    /// `read_cold_text`.
    pub(super) fn cold_reads(root: &Path, rel: &str) -> usize {
        COLD_READS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key(root, rel))
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use chan_llm::mcp::{HostedPage, HostedText, HostedTextError};
    use chan_llm::tools::READ_FILE_CAP_BYTES;
    use chan_llm::{HostedBase, HostedCheckpoint, LlmError};
    use chan_workspace::Workspace;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    use super::{holds, HostedAdapter, UNSETTLED};
    use crate::doc_sessions::seed_cold_checkpoint;
    use crate::state::AppState;

    /// A tenant over a workspace of its own, and its hosted adapter.
    struct Fixture {
        _cfg: TempDir,
        root: TempDir,
        state: Arc<AppState>,
        workspace: Arc<Workspace>,
        adapter: HostedAdapter,
    }

    fn fixture() -> Fixture {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            Arc::clone(&workspace),
        ));
        let adapter = HostedAdapter::new(Arc::downgrade(&state));
        Fixture {
            _cfg: cfg,
            root,
            state,
            workspace,
            adapter,
        }
    }

    impl Fixture {
        fn put(&self, rel: &str, text: &str) {
            std::fs::write(self.root.path().join(rel), text).unwrap();
        }

        fn mtime_ns(&self, rel: &str) -> i64 {
            self.workspace.stat(rel).unwrap().mtime_ns.unwrap()
        }

        async fn read(&self, rel: &str, offset: u64) -> Result<HostedPage, HostedTextError> {
            let cancel = Arc::new(AtomicBool::new(false));
            self.adapter
                .read(rel.to_owned(), offset, None, cancel)
                .await
        }

        /// The page the hosted read of `rel` from `offset` serves.
        async fn page(&self, rel: &str, offset: u64) -> HostedPage {
            match self.read(rel, offset).await {
                Ok(page) => page,
                Err(error) => panic!("the hosted read of {rel} answered {error:?}"),
            }
        }

        /// The page the standalone server's bounded read cuts of `rel` from
        /// `offset`.
        fn disk_page(&self, rel: &str, offset: u64) -> String {
            self.workspace
                .read_text_with_stat_bounded_from(rel, READ_FILE_CAP_BYTES, offset)
                .unwrap()
                .0
        }

        fn cold_reads(&self, rel: &str) -> usize {
            holds::cold_reads(self.root.path(), rel)
        }
    }

    fn sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// `page` as a failed comparison shows it, every field whole but a long
    /// content, which is shown by its length and its hash.
    fn shown(page: &HostedPage) -> String {
        let content = if page.content.len() > 64 {
            let (len, hash) = (page.content.len(), sha256(page.content.as_bytes()));
            format!("<{len} bytes, sha256 {hash}>")
        } else {
            format!("{:?}", page.content)
        };
        format!(
            "content {content}, size {}, mtime_ns {:?}, base {:?}",
            page.size, page.mtime_ns, page.base
        )
    }

    fn checkpoint(version: Option<u64>, mtime_ns: i64, bytes: &[u8]) -> HostedCheckpoint {
        let sha256 = sha256(bytes);
        HostedCheckpoint {
            version,
            mtime_ns: Some(mtime_ns.to_string()),
            size: bytes.len() as u64,
            sha256,
        }
    }

    fn base(
        path: &str,
        epoch: String,
        version: u64,
        checkpoint: Option<HostedCheckpoint>,
    ) -> HostedBase {
        HostedBase {
            path: path.to_owned(),
            epoch,
            version,
            checkpoint,
        }
    }

    fn page(
        content: &str,
        size: usize,
        mtime_ns: Option<i64>,
        base: Option<HostedBase>,
    ) -> HostedPage {
        HostedPage {
            content: content.to_owned(),
            size: size as u64,
            mtime_ns,
            base,
        }
    }

    /// More than 3 MiB of numbered lines, each starting with `tag`.
    fn large_text(tag: &str) -> String {
        let mut text = String::new();
        let mut line = 0;
        while text.len() <= 3 * 1024 * 1024 {
            text.push_str(&format!("{tag} {line}\n"));
            line += 1;
        }
        text
    }

    /// A drawing's file of one rectangle per id.
    fn drawing(ids: &[&str]) -> String {
        let elements: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(at, id)| {
                json!({
                    "id": id,
                    "type": "rectangle",
                    "version": 1,
                    "versionNonce": 1,
                    "index": format!("a{}", at + 1),
                    "isDeleted": false,
                })
            })
            .collect();
        json!({
            "type": "excalidraw",
            "version": 2,
            "source": "t",
            "elements": elements,
            "appState": {},
            "files": {},
        })
        .to_string()
    }

    /// Each surface a hosted read serves, page for page: a live document's
    /// text with its base and no time, dirty, flushed clean and loaded from
    /// CRLF bytes, whose checkpoint proves those bytes and not the text
    /// served; a dormant file's bytes with its stored clean base and the
    /// read's time; a cold file with no history, with no base and the read's
    /// time, before any store exists and beside one; a cold file past the
    /// buffered bound, paged as the standalone server pages it, with neither;
    /// and a live drawing's scene view, with neither. Only the cold reads
    /// reach the disk.
    #[tokio::test]
    async fn hosted_reads_serve_each_surface() {
        let fx = fixture();
        let docs = &fx.state.doc_sessions;
        let store = fx.workspace.paths().editor_sessions.clone();
        let mut served = Vec::new();
        let mut expected = Vec::new();

        fx.put("e.md", "plain\n");
        assert!(
            !store.exists(),
            "no editor-session store before the first arm"
        );
        served.push(("cold, no store", fx.page("e.md", 0).await));
        expected.push((
            "cold, no store",
            page("plain\n", 6, Some(fx.mtime_ns("e.md")), None),
        ));

        fx.put("d.md", "same\n");
        let stat = fx.workspace.stat("d.md").unwrap();
        let epoch = seed_cold_checkpoint(&fx.workspace, "d.md", b"same\n", stat.mtime_ns, 7);
        let mtime = fx.mtime_ns("d.md");
        served.push(("dormant", fx.page("d.md", 0).await));
        expected.push((
            "dormant",
            page(
                "same\n",
                5,
                Some(mtime),
                Some(base(
                    "d.md",
                    epoch,
                    7,
                    Some(checkpoint(Some(7), mtime, b"same\n")),
                )),
            ),
        ));

        assert!(store.exists(), "the seeded history made the store");
        served.push(("cold, beside a store", fx.page("e.md", 0).await));
        expected.push((
            "cold, beside a store",
            page("plain\n", 6, Some(fx.mtime_ns("e.md")), None),
        ));

        let large = large_text("big");
        fx.put("big.md", &large);
        let offset = READ_FILE_CAP_BYTES as u64;
        let second = fx.disk_page("big.md", offset);
        assert!(!second.is_empty() && second != fx.disk_page("big.md", 0));
        served.push(("cold, large", fx.page("big.md", offset).await));
        expected.push(("cold, large", page(&second, large.len(), None, None)));

        fx.put("a.md", "disk\n");
        let mtime = fx.mtime_ns("a.md");
        let dirty = docs.attach(&fx.workspace, "a.md", "w", None).await.unwrap();
        dirty.session().apply_replace("local", "live\n").unwrap();
        served.push(("live, dirty", fx.page("a.md", 0).await));
        expected.push((
            "live, dirty",
            page(
                "live\n",
                5,
                None,
                Some(base(
                    "a.md",
                    dirty.session().epoch(),
                    1,
                    Some(checkpoint(Some(0), mtime, b"disk\n")),
                )),
            ),
        ));

        fx.put("b.md", "disk\n");
        let clean = docs.attach(&fx.workspace, "b.md", "w", None).await.unwrap();
        clean.session().apply_replace("local", "clean\n").unwrap();
        assert!(
            crate::doc_sessions::flush_session(
                clean.session(),
                &fx.workspace,
                &fx.state.self_writes
            )
            .await
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("b.md")).unwrap(),
            "clean\n"
        );
        let mtime = fx.mtime_ns("b.md");
        served.push(("live, flushed", fx.page("b.md", 0).await));
        expected.push((
            "live, flushed",
            page(
                "clean\n",
                6,
                None,
                Some(base(
                    "b.md",
                    clean.session().epoch(),
                    1,
                    Some(checkpoint(Some(1), mtime, b"clean\n")),
                )),
            ),
        ));

        fx.put("c.md", "one\r\ntwo\r\n");
        let mtime = fx.mtime_ns("c.md");
        let crlf = docs.attach(&fx.workspace, "c.md", "w", None).await.unwrap();
        served.push(("live, CRLF", fx.page("c.md", 0).await));
        expected.push((
            "live, CRLF",
            page(
                "one\ntwo\n",
                8,
                None,
                Some(base(
                    "c.md",
                    crlf.session().epoch(),
                    0,
                    Some(checkpoint(Some(0), mtime, b"one\r\ntwo\r\n")),
                )),
            ),
        ));

        let on_disk = drawing(&["x"]);
        fx.put("g.excalidraw", &on_disk);
        let scene = fx
            .state
            .scene_sessions
            .attach(&fx.workspace, "g.excalidraw", "w")
            .await
            .unwrap();
        scene
            .session()
            .apply_replace(&drawing(&["x", "y"]))
            .unwrap();
        let (view, _) = scene.session().authority_view();
        assert_ne!(view, on_disk, "the scene view is not the file");
        served.push(("live drawing", fx.page("g.excalidraw", 0).await));
        expected.push(("live drawing", page(&view, view.len(), None, None)));

        let show = |pages: &[(&'static str, HostedPage)]| {
            pages
                .iter()
                .map(|(surface, page)| (*surface, shown(page)))
                .collect::<Vec<_>>()
        };
        assert_eq!(show(&served), show(&expected));
        assert_eq!(served, expected);
        let reads = [
            "e.md",
            "d.md",
            "big.md",
            "a.md",
            "b.md",
            "c.md",
            "g.excalidraw",
        ]
        .map(|rel| (rel, fx.cold_reads(rel)));
        assert_eq!(
            reads,
            [
                ("e.md", 2),
                ("d.md", 1),
                ("big.md", 1),
                ("a.md", 0),
                ("b.md", 0),
                ("c.md", 0),
                ("g.excalidraw", 0),
            ],
            "the cold reads that reached the disk"
        );
    }

    /// A cold file whose recovery is not settled is refused with no page:
    /// one with a recovery mark, one whose lineage record is damaged and, on
    /// Unix, one whose store cannot be read answer the fixed words, and one
    /// whose history is retiring answers busy. A dormant file whose bytes
    /// another program changed has a settled history that proves nothing:
    /// it is served its bytes and the read's time with no base. A file past
    /// the buffered bound is paged from the handle its read admitted: with
    /// another file renamed over its name meanwhile, the page holds the
    /// admitted file's bytes and size.
    #[tokio::test]
    async fn hosted_cold_reads_refuse_uncertain_recovery_and_page_the_admitted_handle() {
        let fx = fixture();
        let store = fx.workspace.paths().editor_sessions.clone();
        let unsettled = |answer: &Result<HostedPage, HostedTextError>| matches!(answer, Err(HostedTextError::Other(LlmError::Core(words))) if words == UNSETTLED);

        fx.put("marked.md", "text\n");
        drop(crate::doc_sessions::recovery::ArmedMark::arm(
            &fx.workspace,
            "marked.md",
        ));
        let marked = fx.read("marked.md", 0).await;

        fx.put("damaged.md", "text\n");
        let stat = fx.workspace.stat("damaged.md").unwrap();
        seed_cold_checkpoint(&fx.workspace, "damaged.md", b"text\n", stat.mtime_ns, 7);
        let record = store.join("lineage/f/damaged.md/record");
        assert!(record.is_file(), "the seeded history's record");
        std::fs::write(&record, "not a lineage record").unwrap();
        let damaged = fx.read("damaged.md", 0).await;

        fx.put("retiring.md", "text\n");
        fx.state.doc_sessions.test_retiring("retiring.md");
        let retiring = fx.read("retiring.md", 0).await;

        fx.put("changed.md", "same\n");
        let stat = fx.workspace.stat("changed.md").unwrap();
        seed_cold_checkpoint(&fx.workspace, "changed.md", b"same\n", stat.mtime_ns, 7);
        fx.put("changed.md", "changed outside\n");
        let changed = fx.page("changed.md", 0).await;

        let admitted = large_text("admitted");
        let renamed = large_text("renamed-over");
        fx.put("held.md", &admitted);
        fx.put("other.md", &renamed);
        fx.put("copy.md", &admitted);
        let offset = READ_FILE_CAP_BYTES as u64;
        let (from, to) = (
            fx.root.path().join("other.md"),
            fx.root.path().join("held.md"),
        );
        holds::COLD_READ.set(fx.root.path(), "held.md", move || {
            std::fs::rename(from, to).unwrap()
        });
        let held = fx.page("held.md", offset).await;
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("held.md")).unwrap(),
            renamed,
            "the other file holds the name"
        );

        assert_eq!(
            (
                unsettled(&marked),
                unsettled(&damaged),
                matches!(retiring, Err(HostedTextError::Busy)),
            ),
            (true, true, true),
            "(the marked file, the damaged lineage, the retiring history): {marked:?}, \
             {damaged:?}, {retiring:?}"
        );
        assert_eq!(
            changed,
            page(
                "changed outside\n",
                16,
                Some(fx.mtime_ns("changed.md")),
                None
            ),
            "a dormant file changed outside chan"
        );
        let paged = page(&fx.disk_page("copy.md", offset), admitted.len(), None, None);
        assert_eq!(
            shown(&held),
            shown(&paged),
            "the large file renamed over after its read admitted it"
        );
        assert_eq!(held, paged);

        #[cfg(unix)]
        unreadable_store(&fx, &store, unsettled).await;
    }

    /// The store made unreadable (mode 000): a cold read of a file in it is
    /// refused as not settled.
    #[cfg(unix)]
    async fn unreadable_store(
        fx: &Fixture,
        store: &std::path::Path,
        unsettled: impl Fn(&Result<HostedPage, HostedTextError>) -> bool,
    ) {
        use std::os::unix::fs::PermissionsExt;
        fx.put("locked.md", "text\n");
        let mode = std::fs::metadata(store).unwrap().permissions();
        std::fs::set_permissions(store, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(store).is_ok();
        let locked = fx.read("locked.md", 0).await;
        std::fs::set_permissions(store, mode).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert!(unsettled(&locked), "the unreadable store: {locked:?}");
    }
}
