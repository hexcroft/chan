//! The tenant's hosted MCP text adapter ([`HostedAdapter`]): `read_file` and
//! `write_file` of a [`chan_llm::mcp::Server::hosted`] server, never answered
//! through the workspace resolver. A read is answered through the document
//! and drawing registries and the path gate, as the tenant's pages and
//! routes are answered; a write goes through the live document session that
//! holds its path, as one `$mcp` update recorded before any page hears it.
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
//!
//! A write runs in a task of its own to its end, so a dropped call ends only
//! its wait. It is dispatched as `PUT` dispatches one: to the document
//! session that holds the path, loaded detached where a stored history holds
//! it, judged again where a close took the session. A base or a file time it
//! names are its claims, which the session judges before anything else of
//! the write; a write that names neither is merged into a session with a
//! stored history, and otherwise names the head of the session's view,
//! judged again on a head that moved under it until its deadline. A path no
//! live document session takes answers busy.

use std::future::Future;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chan_llm::mcp::{HostedFuture, HostedPage, HostedText, HostedTextError, HostedWritten};
use chan_llm::tools::{text_page, READ_FILE_CAP_BYTES};
use chan_llm::{HostedBase, HostedCheckpoint, LlmError};
use chan_workspace::{ChanError, ColdTextRead, Workspace};
use tokio::time::Instant;

use crate::doc_sessions::{
    classify_cold, AttachError, ColdAuthority, DocRead, DocSession, HttpReplaceOutcome, Issue,
    ReadHold, MCP_CLIENT,
};
use crate::path_gate;
use crate::routes::{
    editors_closing, held_preconditions, write_session_under, SessionWrite, WriteLease,
    SESSION_WRITE_DISPATCHES,
};
use crate::self_writes::{AuthorClaims, WritePreconditions};
use crate::state::{AppState, StateAccessError};

/// How long a hosted call may wait before it issues anything, counted from
/// its start: each of its waits (the gate's admission, a cold read's turn on
/// the blocking pool) ends by then, and the call answers busy.
pub(crate) const HOSTED_ISSUE_WAIT: Duration = Duration::from_secs(2);

/// What a cold read of a file whose recovery is not settled answers, in
/// place of a page.
const UNSETTLED: &str = "the file's recovery is not settled";

/// What a write whose look at the path did not return answers.
const LOOK_FAILED: &str = "the look at the path did not return";

/// How long a write that named nothing waits before its session judges it
/// again, after a refusal of the head it named: the gate's own pace.
const REJUDGE_PACE: Duration = Duration::from_millis(10);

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

    fn write(
        &self,
        path: String,
        content: String,
        expected_base: Option<HostedBase>,
        expected_mtime_ns: Option<i64>,
        cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedWritten> {
        hosted(async move {
            let call = self.call(&path).await?;
            call.write(content, expected_base, expected_mtime_ns, cancel)
                .await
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

    /// Replace the text of the path with `content`, applying only while the
    /// `base` and the file time `mtime_ns` it names, each where given, are
    /// current ([`AuthorClaims::Hosted`]). The write runs in a task of its
    /// own to its end ([`crate::routes::run_to_end`]), which this awaits: a
    /// dropped call ends only the wait, and the task reads `cancel` at the
    /// write's issue point, where a set flag answers cancelled with nothing
    /// stored, fanned or written ([`Issue`]). A task that did not return may
    /// have issued its step, so its outcome is not known.
    async fn write(
        self,
        content: String,
        base: Option<HostedBase>,
        mtime_ns: Option<i64>,
        cancel: Arc<AtomicBool>,
    ) -> Result<HostedWritten, HostedTextError> {
        let claims = (base.is_some() || mtime_ns.is_some()).then_some(AuthorClaims::Hosted {
            base,
            mtime_ns,
            create_only: false,
        });
        let written = crate::routes::run_to_end("mcp write", async move {
            self.dispatch(&content, claims.as_ref(), &cancel).await
        })
        .await;
        written.unwrap_or(Err(HostedTextError::Unrecorded))
    }

    /// The write's dispatch, as `PUT` dispatches one: to the live document
    /// session that holds the path, pinned or loaded detached from a stored
    /// history by the call's deadline in its generation
    /// ([`crate::doc_sessions::DocRegistry::http_writer`]), and written
    /// through under one admission of the path ([`Self::session_write`]). A
    /// session a close took first is looked up again, at most
    /// [`SESSION_WRITE_DISPATCHES`] times, then busy; so is a close of the
    /// editors under way. A path no live document session takes (a removed
    /// session, a drawing's, or no session and no stored history) answers
    /// busy, nothing issued.
    async fn dispatch(
        &self,
        content: &str,
        claims: Option<&AuthorClaims>,
        cancel: &AtomicBool,
    ) -> Result<HostedWritten, HostedTextError> {
        let issue = Issue {
            cancel,
            deadline: Some(self.deadline.into_std()),
        };
        for dispatch in 0..SESSION_WRITE_DISPATCHES {
            if dispatch > 0 && editors_closing(&self.state) {
                return Err(HostedTextError::Busy);
            }
            let workspace = self.workspace.upgrade().ok_or(HostedTextError::Busy)?;
            let writer = self
                .state
                .doc_sessions
                .http_writer(
                    &workspace,
                    &self.key,
                    true,
                    Some(self.deadline),
                    Some(self.generation),
                )
                .await
                .map_err(|error| self.lookup_refused(error))?;
            let Some(writer) = writer.filter(|writer| writer.session.diverts_http_write()) else {
                return Err(HostedTextError::Busy);
            };
            let hold = self
                .state
                .doc_sessions
                .admit_write(&self.key, Some(self.deadline), Some(self.generation))
                .await
                .map_err(|path_gate::Busy| HostedTextError::Busy)?;
            let written = self
                .session_write(&workspace, &writer.session, &hold, content, claims, issue)
                .await?;
            if let Some(written) = written {
                return Ok(written);
            }
        }
        Err(HostedTextError::Busy)
    }

    /// The write through `session` under `hold`, the write's admission of
    /// the path, whose shares its look, merge, step and forced flush run
    /// under ([`write_session_under`]), as one update of [`MCP_CLIENT`]. Its
    /// `claims` are its conditions; without them it names what
    /// [`held_preconditions`] reads, nothing over a stored history, which
    /// the session merges, and otherwise the head of the session's view,
    /// read again where the session refused the head it named, until the
    /// call's deadline: a write that named nothing is never answered stale.
    /// `None` where a close took the session first, nothing applied.
    async fn session_write(
        &self,
        workspace: &Arc<Workspace>,
        session: &Arc<DocSession>,
        hold: &ReadHold,
        content: &str,
        claims: Option<&AuthorClaims>,
        issue: Issue<'_>,
    ) -> Result<Option<HostedWritten>, HostedTextError> {
        loop {
            let preconditions = match claims {
                Some(claims) => WritePreconditions {
                    claims: Some(claims.clone()),
                    ..WritePreconditions::default()
                },
                None => held_preconditions(session),
            };
            let written = write_session_under(
                &self.state,
                workspace,
                session,
                preconditions,
                content,
                WriteLease::Held(hold.lease().share()),
                None,
                MCP_CLIENT,
                issue,
            )
            .await;
            let refused = match written {
                SessionWrite::Written {
                    version,
                    epoch,
                    checkpoint,
                    ..
                } => {
                    return Ok(Some(HostedWritten {
                        mtime_ns: None,
                        applied_base: self.base(epoch, version, checkpoint),
                    }));
                }
                SessionWrite::Unflushed {
                    version,
                    epoch,
                    checkpoint,
                } => {
                    return Err(HostedTextError::Unflushed {
                        applied_base: self.base(epoch, version, checkpoint),
                    });
                }
                SessionWrite::Refused {
                    outcome,
                    epoch,
                    view,
                    checkpoint,
                } => match outcome {
                    HttpReplaceOutcome::Stale { .. }
                    | HttpReplaceOutcome::PreconditionRequired { .. } => {
                        let current_base = self.base(epoch, view.authority_version, checkpoint);
                        HostedTextError::Stale { current_base }
                    }
                    HttpReplaceOutcome::Conflicted { disk_mtime_ns, .. }
                    | HttpReplaceOutcome::FileAtPath { disk_mtime_ns, .. } => {
                        return Err(HostedTextError::Other(LlmError::WriteConflict {
                            current_mtime_ns: disk_mtime_ns,
                        }));
                    }
                    HttpReplaceOutcome::Closed | HttpReplaceOutcome::Removed => return Ok(None),
                    HttpReplaceOutcome::Frozen | HttpReplaceOutcome::Applied { .. } => {
                        return Err(HostedTextError::Busy);
                    }
                },
                SessionWrite::Frozen | SessionWrite::Unrecorded { issued: false } => {
                    return Err(HostedTextError::Busy);
                }
                SessionWrite::Unrecorded { issued: true } => {
                    return Err(HostedTextError::Unrecorded);
                }
                SessionWrite::Cancelled => return Err(HostedTextError::Cancelled),
                SessionWrite::TooLarge(words) => {
                    return Err(HostedTextError::Other(LlmError::Core(words)));
                }
                SessionWrite::Look(error) => return Err(other(error)),
                SessionWrite::Task(_) => {
                    return Err(HostedTextError::Other(LlmError::Core(LOOK_FAILED.into())));
                }
                SessionWrite::Gone => return Ok(None),
            };
            if claims.is_some() {
                return Err(refused);
            }
            if Instant::now() >= self.deadline {
                return Err(HostedTextError::Busy);
            }
            tokio::time::sleep(REJUDGE_PACE).await;
        }
    }

    /// What a refused lookup of the path's session answers: busy while a
    /// close of the editors is under way, whatever the error, since the path
    /// may be served again once it ends; else by the error.
    fn lookup_refused(&self, error: AttachError) -> HostedTextError {
        if editors_closing(&self.state) {
            return HostedTextError::Busy;
        }
        match error {
            AttachError::Busy => HostedTextError::Busy,
            AttachError::Workspace(error) => other(error),
            error @ (AttachError::Task(_)
            | AttachError::Unsettled(_)
            | AttachError::RecordTooLarge) => {
                HostedTextError::Other(LlmError::Core(error.to_string()))
            }
        }
    }

    /// The base `{key, epoch, version, checkpoint}` as it leaves the adapter,
    /// by the rule a page's base leaves by ([`Served::page`]): none where the
    /// key may not name one, else as chan-llm decodes it.
    fn base(
        &self,
        epoch: String,
        version: u64,
        checkpoint: Option<HostedCheckpoint>,
    ) -> Option<HostedBase> {
        let base = HostedBase {
            path: self.key.clone(),
            epoch,
            version,
            checkpoint,
        };
        self.portable.then(|| decoded(base)).flatten()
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

    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::Duration;

    use chan_llm::mcp::{HostedPage, HostedText, HostedTextError, HostedWritten};
    use chan_llm::tools::READ_FILE_CAP_BYTES;
    use chan_llm::{HostedBase, HostedCheckpoint, LlmError};
    use chan_workspace::Workspace;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::{holds, HostedAdapter, UNSETTLED};
    use crate::doc_sessions::changes::{ChangeSetJson, Section, UpdateJson};
    use crate::doc_sessions::{
        seed_cold_checkpoint, DocAttachHandle, OutItem, RecordGate, Resume, MCP_CLIENT,
    };
    use crate::routes::doc::WireUpdate;
    use crate::state::AppState;

    /// How long a test waits for a step it expects.
    const BOUND: Duration = Duration::from_secs(10);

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

        /// What the hosted write of `content` over `rel` answers, naming
        /// `base` and `mtime_ns` where given.
        async fn write(
            &self,
            rel: &str,
            content: &str,
            base: Option<HostedBase>,
            mtime_ns: Option<i64>,
        ) -> Result<HostedWritten, HostedTextError> {
            let cancel = Arc::new(AtomicBool::new(false));
            self.adapter
                .write(rel.to_owned(), content.to_owned(), base, mtime_ns, cancel)
                .await
        }

        /// The base the hosted read of `rel` serves.
        async fn base(&self, rel: &str) -> HostedBase {
            let page = self.page(rel, 0).await;
            page.base
                .unwrap_or_else(|| panic!("the hosted read of {rel} served no base"))
        }

        fn text(&self, rel: &str) -> String {
            std::fs::read_to_string(self.root.path().join(rel)).unwrap()
        }

        /// Every file of the editor-session store, by its path in the store.
        fn store(&self) -> BTreeMap<String, Vec<u8>> {
            let mut files = BTreeMap::new();
            let store = self.workspace.paths().editor_sessions.clone();
            collect(&store, &store, &mut files);
            files
        }

        /// The text the first attach of `rel` is served over a copy of the
        /// workspace and its editor-session store, as a process that
        /// crashed now would load it, and the frames an attach that resumes
        /// at `resume` (a version and its history) there is served.
        async fn loaded_copy(
            &self,
            rel: &str,
            resume: Option<(u64, &str)>,
        ) -> (String, Vec<Value>) {
            let copy = fixture();
            copy_tree(self.root.path(), copy.root.path());
            copy_tree(
                &self.workspace.paths().editor_sessions,
                &copy.workspace.paths().editor_sessions,
            );
            let docs = &copy.state.doc_sessions;
            let mut first = docs
                .attach(&copy.workspace, rel, "w-copy", None)
                .await
                .unwrap();
            let served = drained(first.take_frames());
            let doc = served
                .first()
                .and_then(|frame| frame["doc"].as_str())
                .unwrap_or_default()
                .to_owned();
            let Some((version, epoch)) = resume else {
                return (doc, vec![]);
            };
            let resume = Resume {
                version,
                epoch: Some(epoch),
            };
            let mut resumed = docs
                .attach(&copy.workspace, rel, "w-resumed", Some(resume))
                .await
                .unwrap();
            (doc, drained(resumed.take_frames()))
        }
    }

    fn collect(store: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(store, &path, files);
            } else {
                let name = path.strip_prefix(store).unwrap().display().to_string();
                files.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }

    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        let Ok(entries) = std::fs::read_dir(from) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
            }
        }
    }

    /// Every frame `frames` holds now.
    fn drained(mut frames: UnboundedReceiver<String>) -> Vec<Value> {
        let mut drained = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            drained.push(serde_json::from_str(&frame).unwrap());
        }
        drained
    }

    /// A page attached to a document: named, with its client id and its
    /// frames on the wire stream, or not.
    struct Page {
        handle: DocAttachHandle,
        frames: Frames,
        client: &'static str,
        seq: u64,
    }

    enum Frames {
        Text(UnboundedReceiver<String>),
        Wire(UnboundedReceiver<OutItem>),
    }

    impl Page {
        /// A page of `rel`, its first frames taken.
        async fn attach(fx: &Fixture, rel: &str, named: Option<&'static str>) -> Self {
            let docs = &fx.state.doc_sessions;
            let mut page = match named {
                Some(client) => {
                    let mut handle = docs
                        .attach_wire(&fx.workspace, rel, client, None, Some(client), None, false)
                        .await
                        .unwrap();
                    let frames = Frames::Wire(handle.take_items());
                    Page {
                        handle,
                        frames,
                        client,
                        seq: 0,
                    }
                }
                None => {
                    let mut handle = docs.attach(&fx.workspace, rel, "w", None).await.unwrap();
                    let frames = Frames::Text(handle.take_frames());
                    Page {
                        handle,
                        frames,
                        client: "unnamed",
                        seq: 0,
                    }
                }
            };
            page.frames();
            page
        }

        /// Every frame the page was sent since its last look.
        fn frames(&mut self) -> Vec<Value> {
            let mut frames = Vec::new();
            loop {
                let frame = match &mut self.frames {
                    Frames::Text(rx) => rx.try_recv().ok(),
                    Frames::Wire(rx) => rx.try_recv().ok().map(|item| match item {
                        OutItem::Frame(frame) => frame,
                        OutItem::ErrorClose { frame, .. } => frame,
                    }),
                };
                let Some(frame) = frame else {
                    return frames;
                };
                frames.push(serde_json::from_str(&frame).unwrap());
            }
        }

        /// Push one edit, `text` inserted at `at` of a text `len` long, at
        /// `version`; a named page numbers it, the same number again for an
        /// edit sent again.
        async fn push(&mut self, fx: &Fixture, version: u64, at: u64, len: u64, text: &str) {
            let changes = insertion(at, len, text);
            let epoch = self.handle.session().epoch();
            let read = std::time::Instant::now();
            let workspace = Ok(&fx.workspace);
            let pushed = if matches!(self.frames, Frames::Wire(_)) {
                let update = WireUpdate {
                    client_id: self.client.to_owned(),
                    changes,
                    seq: Some(json!(self.seq + 1)),
                };
                let pushed =
                    self.handle
                        .push_wire_at(read, workspace, version, Some(&epoch), vec![update]);
                pushed
                    .await
                    .map(drop)
                    .map_err(|refused| format!("{:?}", refused.error()))
            } else {
                let update = UpdateJson {
                    client_id: self.client.to_owned(),
                    changes,
                };
                let pushed = self
                    .handle
                    .push(workspace, version, Some(&epoch), vec![update]);
                pushed.await.map(drop).map_err(|error| format!("{error:?}"))
            };
            pushed.unwrap_or_else(|error| panic!("{}'s push answered {error}", self.client));
        }

        /// A push that landed: the next one is numbered after it.
        fn landed(&mut self) {
            self.seq += 1;
        }
    }

    /// The change set that inserts `text` at `at` of a text `len` long.
    fn insertion(at: u64, len: u64, text: &str) -> ChangeSetJson {
        let mut sections = Vec::new();
        if at > 0 {
            sections.push(Section::Retain(at));
        }
        sections.push(Section::Edit {
            del: 0,
            lines: vec![text.to_owned()],
        });
        if len > at {
            sections.push(Section::Retain(len - at));
        }
        ChangeSetJson { sections }
    }

    /// `at` mapped through `changes`, as a page maps the position of an
    /// edit it has not pushed: a position inside or at the start of a
    /// replaced span, or at an insertion, goes before what was inserted
    /// there. ASCII text, so a byte is a UTF-16 unit.
    fn mapped(at: u64, changes: &ChangeSetJson) -> u64 {
        let (mut old, mut new) = (0, 0);
        for section in &changes.sections {
            match section {
                Section::Retain(len) => {
                    if old + len > at {
                        return new + (at - old);
                    }
                    old += len;
                    new += len;
                }
                Section::Edit { del, lines } => {
                    if old + del > at || (*del == 0 && old == at) {
                        return new;
                    }
                    let inserted = lines.iter().map(|line| line.len() as u64).sum::<u64>()
                        + lines.len().saturating_sub(1) as u64;
                    old += del;
                    new += inserted;
                }
            }
        }
        new + (at - old)
    }

    /// The change set of the one update of an `updates` frame.
    fn changes_of(frame: &Value) -> ChangeSetJson {
        serde_json::from_value(frame["updates"][0]["changes"].clone()).unwrap()
    }

    /// A frame as a test compares it: its type, the version it names, and
    /// for an `updates` frame each update's author and whether it carries a
    /// number.
    type Kind = (String, Option<u64>, Vec<(String, bool)>);

    /// Each frame as a test compares it ([`Kind`]).
    fn kinds(frames: &[Value]) -> Vec<Kind> {
        frames
            .iter()
            .map(|frame| {
                let updates = frame["updates"]
                    .as_array()
                    .map(|updates| {
                        updates
                            .iter()
                            .map(|update| {
                                let author = update["clientID"].as_str().unwrap_or_default();
                                (author.to_owned(), update.get("seq").is_some())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let kind = frame["type"].as_str().unwrap_or_default().to_owned();
                (kind, frame["version"].as_u64(), updates)
            })
            .collect()
    }

    /// One frame of each kind as `kinds` shows it.
    fn frame(kind: &str, version: u64, updates: &[(&str, bool)]) -> Kind {
        let updates = updates
            .iter()
            .map(|(author, numbered)| (author.to_string(), *numbered))
            .collect();
        (kind.to_owned(), Some(version), updates)
    }

    /// A forced flush's frame as `kinds` shows it.
    fn flushed() -> Kind {
        ("flush".to_owned(), None, vec![])
    }

    /// The `updates` and `snapshot` frames of an attach's catch-up.
    fn catch_up(frames: &[Value]) -> Vec<Value> {
        frames
            .iter()
            .filter(|frame| matches!(frame["type"].as_str(), Some("updates" | "snapshot")))
            .cloned()
            .collect()
    }

    /// A hosted write's answer as a test compares it.
    fn answer(written: &Result<HostedWritten, HostedTextError>) -> String {
        format!("{written:?}")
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

    /// A hosted write through a live document is one `$mcp` update,
    /// recorded before any page hears it. Held at its commit once its step
    /// is `Done`, neither a named nor an unnamed page has a frame, the
    /// session still holds the old text, and a load over a copy taken then
    /// serves the new one. Released, each page has exactly one `updates`
    /// frame, from H to H+1, of one `$mcp` update with no number, then the
    /// forced flush's; the file holds the text; and the applied base names
    /// H+1 with the checkpoint the session held when it took the write, not
    /// the one its flush left. An equal text sends no frame and answers the
    /// head as its base.
    ///
    /// Over pushed, unflushed edits on the line the write changes, the
    /// write lands once; a page detached before it resumes with the `$mcp`
    /// update among its `updates`, no snapshot; no page hears a conflict
    /// held or a snapshot (a resume restates the conflict state, none held).
    /// Each page holds an edit on that line it never pushed: pushed at the
    /// old head it is stale, and mapped through the frames the page heard
    /// since, as a page maps it, it lands, and the head, a load over a copy
    /// and the file after the next flush hold the write's text with both
    /// edits, the record the write's step and then theirs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_write_records_one_mcp_update_before_echo() {
        let fx = Arc::new(fixture());
        let old = "alpha\nbeta\ngamma\n";
        let new = "alpha\nBETA\ngamma\n";
        fx.put("a.md", old);
        let mut named = Page::attach(&fx, "a.md", Some("named")).await;
        let mut unnamed = Page::attach(&fx, "a.md", None).await;
        let session = Arc::clone(named.handle.session());
        let epoch = session.epoch();
        let read = fx.base("a.md").await;

        let (entered, at_commit) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_push_commit(RecordGate {
            entered,
            release: released,
        });
        let mut writing = tokio::spawn({
            let (fx, read) = (Arc::clone(&fx), read.clone());
            async move { fx.write("a.md", new, Some(read), None).await }
        });
        let ended_first = tokio::time::timeout(BOUND, async {
            tokio::select! {
                at = at_commit => at.ok().map(|()| None),
                ended = &mut writing => Some(Some(answer(&ended.unwrap()))),
            }
        })
        .await
        .expect("the write reaches its commit or ends");
        let while_held = (
            ended_first,
            named.frames(),
            unnamed.frames(),
            session.http_read_view().content,
            fx.loaded_copy("a.md", None).await.0,
        );
        assert_eq!(
            while_held,
            (Some(None), vec![], vec![], old.to_owned(), new.to_owned()),
            "held at its commit: (the write had not ended, each page's frames, the head, a \
             load over a copy)"
        );
        release.send(()).expect("the write waits at its commit");
        let written = tokio::time::timeout(BOUND, writing)
            .await
            .expect("the write ends once its commit is let go")
            .unwrap();
        let applied = HostedBase {
            version: 1,
            ..read.clone()
        };
        let landed_once = vec![frame("updates", 0, &[(MCP_CLIENT, false)]), flushed()];
        assert_eq!(
            (
                answer(&written),
                kinds(&named.frames()),
                kinds(&unnamed.frames()),
                fx.text("a.md"),
            ),
            (
                answer(&Ok(HostedWritten {
                    mtime_ns: None,
                    applied_base: Some(applied),
                })),
                landed_once.clone(),
                landed_once,
                new.to_owned(),
            ),
            "released: (the answer, each page's frames, the file)"
        );

        let head = fx.base("a.md").await;
        let equal = fx.write("a.md", new, Some(head.clone()), None).await;
        assert_eq!(
            (
                answer(&equal),
                named.frames(),
                unnamed.frames(),
                fx.base("a.md").await
            ),
            (
                answer(&Ok(HostedWritten {
                    mtime_ns: None,
                    applied_base: Some(head.clone()),
                })),
                vec![],
                vec![],
                head.clone()
            ),
            "an equal text: (the answer, each page's frames, the head)"
        );

        // A page detached at the head; both pages push an edit to the line
        // the write changes, unflushed.
        let detached_at = head.version;
        drop(Page::attach(&fx, "a.md", None).await);
        named.push(&fx, 1, 10, 17, "n").await;
        named.landed();
        unnamed.frames();
        unnamed.push(&fx, 2, 11, 18, "u").await;
        named.frames();
        unnamed.frames();
        let pushed = "alpha\nBETAnu\ngamma\n";
        assert_eq!(
            (session.http_read_view().content, fx.text("a.md")),
            (pushed.to_owned(), new.to_owned()),
            "fixture: both pushes are in the head and not in the file"
        );
        // Each page's edit on that line, never pushed.
        let (named_at, unnamed_at) = (8, 9);

        let author = "alpha\nBETAnu!\ngamma\n";
        let read = fx.base("a.md").await;
        assert_eq!(read.version, 3, "fixture: the head after both pushes");
        let written = fx.write("a.md", author, Some(read.clone()), None).await;
        let named_heard = named.frames();
        let unnamed_heard = unnamed.frames();
        let mut resumed = fx
            .state
            .doc_sessions
            .attach(
                &fx.workspace,
                "a.md",
                "w-resumed",
                Some(Resume {
                    version: detached_at,
                    epoch: Some(&epoch),
                }),
            )
            .await
            .unwrap();
        let resumed_frames = drained(resumed.take_frames());
        let landed_once = vec![frame("updates", 3, &[(MCP_CLIENT, false)]), flushed()];
        assert_eq!(
            (
                answer(&written),
                kinds(&named_heard),
                kinds(&unnamed_heard),
                fx.text("a.md"),
                kinds(&catch_up(&resumed_frames)),
            ),
            (
                answer(&Ok(HostedWritten {
                    mtime_ns: None,
                    applied_base: Some(HostedBase {
                        version: 4,
                        ..read.clone()
                    }),
                })),
                landed_once.clone(),
                landed_once,
                author.to_owned(),
                vec![frame(
                    "updates",
                    detached_at,
                    &[("named", true), ("unnamed", false), (MCP_CLIENT, false)],
                )],
            ),
            "over pushed edits: (the answer, each page's frames, the file, the updates and \
             snapshots of a page that resumes at the version it detached at)"
        );

        // The edits the pages never pushed, sent at the old head, then
        // mapped through what each page heard since and sent again.
        let by_author = changes_of(&named_heard[0]);
        let author_len = author.len() as u64;
        unnamed
            .push(&fx, 3, unnamed_at, pushed.len() as u64, "U")
            .await;
        named.push(&fx, 3, named_at, pushed.len() as u64, "N").await;
        let named_stale = named.frames();
        let unnamed_stale = unnamed.frames();
        let named_to = mapped(named_at, &by_author);
        named.push(&fx, 4, named_to, author_len, "N").await;
        named.landed();
        let named_landed = named.frames();
        let unnamed_heard_named = unnamed.frames();
        let by_named = changes_of(&unnamed_heard_named[0]);
        let unnamed_to = mapped(mapped(unnamed_at, &by_author), &by_named);
        unnamed.push(&fx, 5, unnamed_to, author_len + 1, "U").await;
        let unnamed_landed = unnamed.frames();
        let mut expected = author.to_owned();
        expected.insert(named_to as usize, 'N');
        expected.insert(unnamed_to as usize, 'U');
        let (loaded, copy_resumed) = fx.loaded_copy("a.md", Some((3, &epoch))).await;
        let head = session.http_read_view().content;
        let flushed_now =
            crate::doc_sessions::flush_session(&session, &fx.workspace, &fx.state.self_writes)
                .await;
        let heard: Vec<Value> = [
            &named_heard,
            &unnamed_heard,
            &resumed_frames,
            &named_stale,
            &unnamed_stale,
            &named_landed,
            &unnamed_heard_named,
            &unnamed_landed,
            &named.frames(),
            &unnamed.frames(),
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
        let conflicts_and_snapshots = heard
            .iter()
            .filter(|frame| match frame["type"].as_str() {
                Some("snapshot") => true,
                Some("conflict") => frame["active"] == json!(true),
                _ => false,
            })
            .count();
        assert_eq!(
            (
                kinds(&named_stale),
                kinds(&unnamed_stale),
                kinds(&named_landed),
                kinds(&unnamed_landed),
                head,
                loaded,
                kinds(&catch_up(&copy_resumed)),
                flushed_now,
                fx.text("a.md"),
                conflicts_and_snapshots,
            ),
            (
                vec![frame("push-stale", 4, &[])],
                vec![frame("push-stale", 4, &[])],
                vec![
                    frame("updates", 4, &[("named", true)]),
                    frame("push-ok", 5, &[])
                ],
                vec![
                    frame("updates", 5, &[("unnamed", false)]),
                    frame("push-ok", 6, &[])
                ],
                expected.clone(),
                expected.clone(),
                vec![frame(
                    "updates",
                    3,
                    &[(MCP_CLIENT, false), ("named", true), ("unnamed", false)]
                )],
                true,
                expected,
                0,
            ),
            "the pages' unpushed edits: (each page's answer at the old head, then once \
             mapped, the head, a load over a copy, the updates and snapshots of a resume \
             at the write's head there, the next flush, the file, the conflicts and \
             snapshots any page heard)"
        );
    }

    /// What a hosted write of `text` naming `base` answers over the session
    /// of `a.md`, which `page` is attached to, beside what a stale answer
    /// with the live base read before it would be: each with whether the
    /// session's version and its record are as they were, and the page's
    /// frames since.
    async fn judged(
        fx: &Fixture,
        page: &mut Page,
        label: &'static str,
        text: &str,
        base: HostedBase,
    ) -> (Judged, Judged) {
        let session = Arc::clone(page.handle.session());
        let before = (session.http_read_view().authority_version, fx.store());
        let live = fx.base("a.md").await;
        let written = fx.write("a.md", text, Some(base), None).await;
        let after = (session.http_read_view().authority_version, fx.store());
        let stale = Err(HostedTextError::Stale {
            current_base: Some(live),
        });
        (
            (label, answer(&written), after == before, page.frames()),
            (label, answer(&stale), true, vec![]),
        )
    }

    /// A write's answer, whether the session's version and record are as
    /// they were, and the page's frames since.
    type Judged = (&'static str, String, bool, Vec<Value>);

    /// A hosted write's base must name the live head whole: another history,
    /// another version, another spelling of the key, or the same head with
    /// another checkpoint (a flush landed between the read and the write),
    /// and a base a page's push left behind, each answer stale with the
    /// live base; a session in conflict answers a write conflict. In each
    /// the session's version, its record and the page's frames are as they
    /// were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_write_judges_the_whole_base() {
        let fx = fixture();
        fx.put("a.md", "one\ntwo\n");
        let mut page = Page::attach(&fx, "a.md", None).await;
        let session = Arc::clone(page.handle.session());
        let text = "one\nTWO\n";
        let mut seen = Vec::new();
        let mut owed = Vec::new();

        let live = fx.base("a.md").await;
        for (label, base) in [
            (
                "another history",
                HostedBase {
                    epoch: "f".repeat(32),
                    ..live.clone()
                },
            ),
            (
                "another version",
                HostedBase {
                    version: live.version + 1,
                    ..live.clone()
                },
            ),
            (
                "another spelling of the key",
                HostedBase {
                    path: "A.md".into(),
                    ..live.clone()
                },
            ),
        ] {
            let (judged, stale) = judged(&fx, &mut page, label, text, base).await;
            seen.push(judged);
            owed.push(stale);
        }
        assert_eq!(
            seen, owed,
            "each base of another head: (the answer, version and record as they were, the \
             page's frames)"
        );
        let (mut seen, mut owed) = (Vec::new(), Vec::new());

        page.push(&fx, 0, 3, 8, "!").await;
        page.frames();
        let dirty = fx.base("a.md").await;
        let flushed_now =
            crate::doc_sessions::flush_session(&session, &fx.workspace, &fx.state.self_writes)
                .await;
        page.frames();
        let flushed = fx.base("a.md").await;
        assert_eq!(
            (flushed_now, dirty.version, dirty.epoch == flushed.epoch),
            (true, flushed.version, true),
            "fixture: the flush landed and moved the checkpoint alone"
        );
        assert_ne!(dirty.checkpoint, flushed.checkpoint);
        let (judged_now, stale) = judged(&fx, &mut page, "another checkpoint", text, dirty).await;
        seen.push(judged_now);
        owed.push(stale);

        page.push(&fx, 1, 0, 9, "0").await;
        page.frames();
        let (judged_now, stale) =
            judged(&fx, &mut page, "a page's push since", text, flushed).await;
        seen.push(judged_now);
        owed.push(stale);

        let stat = fx.workspace.stat("a.md").unwrap();
        session.test_force_conflict("other\n".into(), &stat);
        page.frames();
        let live = fx.base("a.md").await;
        let (judged_now, _) = judged(&fx, &mut page, "a conflicted session", text, live).await;
        seen.push(judged_now);
        let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: stat.mtime_ns,
        }));
        owed.push(("a conflicted session", answer(&conflict), true, vec![]));

        assert_eq!(
            seen, owed,
            "each base the head left behind, and a conflict: (the answer, version and record \
             as they were, the page's frames)"
        );
    }
}
