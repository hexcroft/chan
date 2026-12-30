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
//! drain waits for a call that is parked. A gate closed to the call answers
//! it busy right after that snapshot, before anything of the workspace is
//! looked at; one that closes later refuses the call's first admission. Every
//! admission of the call is made in that generation, and the gate refuses one
//! once a reset or an import began another. A wait before the call issues
//! anything ends by [`HOSTED_ISSUE_WAIT`] from the call's start, answering
//! busy with nothing issued, wherever ending it leaves nothing done; the few
//! a cut could leave half done run on and are named where they wait (on the
//! disk path the job that opens the stage, the body's feed, and the eviction
//! or retirement before its publication), and each issue point reads the
//! deadline again, so nothing issues past it. A settlement of a document
//! session's standing intent, which a merge runs first, is not cut either,
//! but the call waits for its record slot and for it only until the deadline:
//! a settlement begun runs on to its end in a task of its own. A disk-path
//! write that published nothing takes back the folders it made under
//! admissions of their own, bounded by their own waits and made in the call's
//! generation, after its answer is decided: where its call stopped waiting
//! for its commit's job at the deadline, once that job has ended, on a task
//! of its own.
//!
//! A call runs as a typed operation of the tenant
//! ([`TenantWorkspace::op_hosted_read`],
//! [`TenantWorkspace::op_hosted_write`]) on an admit of its own source,
//! which the adapter mints from the call's snapshot, in its generation, for
//! the tool that was called ([`HostedAdapter::dispatch`]). Only the adapter
//! mints an admit of this source. The two operations check theirs before
//! they ask the gate anything and take no other, and the operations a
//! route's row runs refuse one.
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
//! names are its claims, which the session judges once its lifecycle and the
//! file at the path let the write through, and before it takes an equal
//! text; a write that names neither is merged into a session with a stored
//! history, and otherwise names the head of the session's view, judged again
//! on a head that moved under it until its deadline. A path no document
//! session takes (none and no stored history, a removed session's, a history
//! proved gone) is written on the disk path, with no lineage: a base is
//! stale there, a time is judged against the file, and a write that names
//! neither over an empty path creates only. A live drawing takes the write
//! as its scene, judged against the file the session last wrote or read
//! and merged into edits it holds unwritten, with no lineage either.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use chan_llm::mcp::{HostedFuture, HostedPage, HostedText, HostedTextError, HostedWritten};
use chan_llm::tools::{text_page, READ_FILE_CAP_BYTES};
use chan_llm::{HostedBase, HostedCheckpoint, LlmError};
use chan_workspace::{ChanError, ColdTextRead, Published, Workspace, WorkspacePath};
use tokio::time::Instant;

use crate::path_gate::doc_sessions::{
    classify_cold, AttachError, ColdAuthority, DocRead, DocSession, HttpReplaceOutcome, Issue,
    PathHold, MCP_CLIENT,
};
use crate::path_gate::host::HostedAdapterToken;
use crate::path_gate::http::files::{
    editors_closing, held_preconditions, write_hosted_text, write_session_under, DiskWrite,
    DiskWriteError, FolderLookFailed, HostedIssue, ReadFileInput, SessionWrite, WriteFileInput,
    WriteLease, SESSION_WRITE_DISPATCHES,
};
use crate::path_gate::http::Nonce;
use crate::path_gate::op::{Admit, Admitted, McpOp, McpTool, OpRefused, ReadFile, WriteFile};
use crate::path_gate::scene_sessions::scene::{Scene, SceneError};
use crate::path_gate::scene_sessions::{
    flush_session_under as flush_scene_session_under, SceneSession,
};
use crate::path_gate::{self, Op, PathGate, TenantWorkspace};
use crate::self_writes::{AuthorClaims, WritePreconditions};
use crate::state::{AppState, StateAccessError};

/// How long a hosted call may wait before it issues anything, counted from
/// its start. Each of its waits that can end without leaving anything done
/// ends by then and the call answers busy: the cell, each admission, the
/// inventory of the history index, the look at a path's history, a detached
/// load, a merge's io lock and its job, the looks at a file, the diff, the
/// record slot, the disk path's lane, its look at the folders and its
/// commit job before its issue point, a scene job before its issue point
/// and a cold read's job. The few that cannot end so run on, as the
/// module's doc names them, and the issue point after them reads this
/// deadline again.
pub(crate) const HOSTED_ISSUE_WAIT: Duration = Duration::from_secs(2);

/// What a cold read of a file whose recovery is not settled answers, in
/// place of a page.
const UNSETTLED: &str = "the file's recovery is not settled";

/// What a write whose look at the path did not return answers.
const LOOK_FAILED: &str = "the look at the path did not return";

/// What a hosted operation answers an admit that is not its tenant's own,
/// not its own to run, or not a hosted call's: the words a route's
/// operation answers one with.
const IDENTITY: &str = "operation identity mismatch";

/// How long a write that named nothing waits before its session judges it
/// again, after a refusal whose head moved under it: the gate's own pace.
const REJUDGE_PACE: Duration = Duration::from_millis(10);

/// The tenant's [`HostedText`] adapter. It holds the tenant's state weak: a
/// call that finds it gone answers [`HostedTextError::Closed`].
pub(crate) struct HostedAdapter {
    state: Weak<AppState>,
}

/// A hosted call, dispatched: the tool it names, the nonce drawn for it,
/// and the gate and the generation of the call's one snapshot of the
/// tenant's cell. A hosted admit is made from one and from nothing else
/// ([`Admit::from_call`]). Only [`HostedAdapter::dispatch`] builds one, its
/// last field being private to this module, so no hosted admit names a
/// generation that no call's snapshot read.
pub(in crate::path_gate) struct Dispatched {
    pub(in crate::path_gate) tool: McpTool,
    /// The call's nonce. No record of a hosted call reads it: an admit's
    /// source names what it was minted for by one whatever the source.
    pub(in crate::path_gate) nonce: Nonce,
    /// The gate of the tenant the call was dispatched on.
    pub(in crate::path_gate) gate: Weak<PathGate>,
    /// The gate's generation in the call's snapshot of the cell.
    pub(in crate::path_gate) generation: u64,
    _built_here: (),
}

/// What the opening of a hosted call read for it, before the call touched
/// its path ([`HostedAdapter::dispatch`]).
struct Frame {
    /// The path's key, the one spelling the registries and the gate use.
    key: String,
    /// The workspace of the call's snapshot of the cell, weak until the call
    /// first uses it.
    workspace: Weak<Workspace>,
    /// What the call's waits before it issues anything end by, where ending
    /// them leaves nothing done ([`HOSTED_ISSUE_WAIT`]).
    deadline: Instant,
}

/// What a hosted read runs on: the call's frame, and the byte offset its
/// page starts at. Its fields are private to this module, so only the
/// adapter binds one to an admit, and no route does.
pub(crate) struct HostedRead {
    frame: Frame,
    offset: u64,
}

/// What a hosted write runs on: the call's frame, the text, the base and
/// the file time the write names, each where given, and the call's cancel
/// flag. Its fields are private to this module, as [`HostedRead`]'s are.
pub(crate) struct HostedWrite {
    frame: Frame,
    content: String,
    base: Option<HostedBase>,
    mtime_ns: Option<i64>,
    cancel: Arc<AtomicBool>,
}

impl HostedAdapter {
    /// The adapter of the tenant whose state `state` is. The token is the
    /// host's to make ([`HostedAdapterToken`]), so the tenant's MCP server
    /// factory is the one production caller.
    pub(in crate::path_gate) fn new(state: Weak<AppState>, _token: HostedAdapterToken) -> Self {
        Self { state }
    }

    /// The adapter of `state`'s tenant for this module's tests, which build
    /// one over a test tenant with no MCP server factory.
    #[cfg(test)]
    fn test_new(state: Weak<AppState>) -> Self {
        Self { state }
    }

    /// The opening of a call of `tool` on `path`, before it touches the
    /// path, and the admit of the call's operation `O`. In order: the call's
    /// deadline; the tenant's state, closed where it is gone; the path's
    /// key, or the workspace's refusal of the path; one snapshot of the cell
    /// and the gate's generation ([`TenantWorkspace::snapshot_at`]), busy
    /// where the cell is held or being filled again and closed where it is
    /// empty. The admit is minted from that snapshot, in its generation, on
    /// what `bind` makes of the frame, so a call refused above holds none.
    /// It waits for nothing and holds no lock once the snapshot returned.
    /// Its refusal is boxed, since a [`HostedTextError`] is large to return
    /// by value.
    ///
    /// The tool is the caller's to name, and [`Admit::verify`] holds the
    /// admit to it: one minted for a tool whose operation is not `O` is
    /// refused by the operation it reaches.
    fn dispatch<O: McpOp>(
        &self,
        tool: McpTool,
        path: &str,
        bind: impl FnOnce(Frame) -> O::Input,
    ) -> Result<(Arc<AppState>, Admit<O>), Box<HostedTextError>> {
        let deadline = Instant::now() + HOSTED_ISSUE_WAIT;
        let state = self.state.upgrade().ok_or(HostedTextError::Closed)?;
        let key = crate::routes::session_path(path).map_err(other)?;
        let tenant = &state.workspace;
        let (workspace, generation) = tenant.snapshot_at().map_err(|error| match error {
            StateAccessError::Busy | StateAccessError::Reopening => HostedTextError::Busy,
            StateAccessError::Missing => HostedTextError::Closed,
        })?;
        let call = Dispatched {
            tool,
            nonce: Nonce::draw(),
            gate: Arc::downgrade(&tenant.gate),
            generation,
            _built_here: (),
        };
        let frame = Frame {
            key,
            workspace,
            deadline,
        };
        let admit = Admit::from_call(call, bind(frame));
        Ok((state, admit))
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
        hosted(async move {
            let (state, admit) = self
                .dispatch::<ReadFile>(McpTool::ReadFile, &path, |frame| {
                    ReadFileInput::Hosted(HostedRead { frame, offset })
                })
                .map_err(|answer| *answer)?;
            state.workspace.op_hosted_read(&state, admit).await
        })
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
            let (state, admit) = self
                .dispatch::<WriteFile>(McpTool::WriteFile, &path, |frame| {
                    WriteFileInput::Hosted(HostedWrite {
                        frame,
                        content,
                        base: expected_base,
                        mtime_ns: expected_mtime_ns,
                        cancel,
                    })
                })
                .map_err(|answer| *answer)?;
            state.workspace.op_hosted_write(&state, admit).await
        })
    }
}

impl TenantWorkspace {
    /// Serve the page of a hosted read, on the admit its call was
    /// dispatched with. The admit is checked first: this tenant's own and
    /// the read's ([`Admit::verify`]), minted by the hosted adapter
    /// ([`Admitted::from_mcp`]), and binding a hosted read. Any other is
    /// refused as an invariant broken ([`IDENTITY`]), with nothing admitted
    /// or read. A closed gate or a change of generation answers busy before
    /// any inventory, look or admission. The read's first admission checks
    /// that generation again ([`Call::read`]).
    async fn op_hosted_read(
        &self,
        state: &Arc<AppState>,
        admit: Admit<ReadFile>,
    ) -> Result<HostedPage, HostedTextError> {
        let admitted = admit
            .verify_on(self, state)
            .and_then(Admitted::from_mcp)
            .map_err(admit_refused)?;
        let HostedRead { frame, offset } = match admitted.input {
            ReadFileInput::Hosted(read) => read,
            ReadFileInput::Http(_) => return Err(admit_refused(OpRefused::Identity)),
        };
        if !self.gate.open_in(admitted.expected) {
            return Err(HostedTextError::Busy);
        }
        #[cfg(test)]
        holds::SNAPSHOT
            .run_on_pool(&state.workspace.root, &frame.key)
            .await;
        Call::new(state, frame, admitted.expected)
            .read(offset)
            .await
    }

    /// Replace the text of a hosted write's path, on the admit its call was
    /// dispatched with. The admit is checked as a read's is
    /// ([`Self::op_hosted_read`]), for the write and a hosted write's input,
    /// and any other is refused with nothing admitted or written. A closed
    /// gate or a change of generation answers busy before any inventory,
    /// look, lane slot or admission ([`Call::write`]).
    async fn op_hosted_write(
        &self,
        state: &Arc<AppState>,
        admit: Admit<WriteFile>,
    ) -> Result<HostedWritten, HostedTextError> {
        let admitted = admit
            .verify_on(self, state)
            .and_then(Admitted::from_mcp)
            .map_err(admit_refused)?;
        let HostedWrite {
            frame,
            content,
            base,
            mtime_ns,
            cancel,
        } = match admitted.input {
            WriteFileInput::Hosted(write) => write,
            WriteFileInput::Http(_) => return Err(admit_refused(OpRefused::Identity)),
        };
        if !self.gate.open_in(admitted.expected) {
            return Err(HostedTextError::Busy);
        }
        #[cfg(test)]
        holds::SNAPSHOT
            .run_on_pool(&state.workspace.root, &frame.key)
            .await;
        Call::new(state, frame, admitted.expected)
            .write(content, base, mtime_ns, cancel)
            .await
    }
}

/// What a hosted operation answers an admit it refuses. An identity that
/// does not hold is an invariant broken, answered as an ordinary error in
/// the words a route's operation answers it with; no check of an admit
/// answers anything else, and a busy gate or cell would be the call's busy.
fn admit_refused(refused: OpRefused) -> HostedTextError {
    match refused {
        OpRefused::Identity => HostedTextError::Other(LlmError::Core(IDENTITY.into())),
        OpRefused::Busy | OpRefused::State(_) => HostedTextError::Busy,
    }
}

/// `call` as a hosted future: boxed, lazy, and run as one top-level
/// operation of the path gate, in which each of its admissions is counted.
fn hosted<'a, T>(
    call: impl Future<Output = Result<T, HostedTextError>> + Send + 'a,
) -> HostedFuture<'a, T> {
    Box::pin(path_gate::top_level(call))
}

/// A hosted call under way, its admit checked: its frame ([`Frame`]), the
/// tenant's state and the generation the admit was minted in.
struct Call {
    /// The tenant's state, held for this call alone.
    state: Arc<AppState>,
    /// The path's key, the one spelling the registries and the gate use.
    key: String,
    /// The workspace of the call's snapshot of the cell, weak until the call
    /// first uses it.
    workspace: Weak<Workspace>,
    /// The gate's generation in that snapshot, as the call's admit carried
    /// it.
    generation: u64,
    /// Whether the key may name a base ([`portable`]).
    portable: bool,
    /// What the call's waits before it issues anything end by, where ending
    /// them leaves nothing done ([`HOSTED_ISSUE_WAIT`]).
    deadline: Instant,
}

impl Call {
    /// The call of `frame` on the tenant of `state`, in `generation`.
    fn new(state: &Arc<AppState>, frame: Frame, generation: u64) -> Self {
        let Frame {
            key,
            workspace,
            deadline,
        } = frame;
        let portable = portable(&key);
        Self {
            state: Arc::clone(state),
            key,
            workspace,
            generation,
            portable,
            deadline,
        }
    }

    /// Serve the page of the path from byte `offset`. The path is admitted
    /// for a read in the call's generation by its deadline, and served from
    /// a live document, else a live drawing, else the disk ([`Self::cold`]),
    /// as `GET` serves it.
    async fn read(self, offset: u64) -> Result<HostedPage, HostedTextError> {
        let admitted = self
            .state
            .workspace
            .docs
            .http_read(&self.key, Some(self.deadline), self.generation)
            .await
            .map_err(held_or_busy)?;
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
                let drawing = self.state.workspace.scenes.get(&self.key);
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
    async fn cold(&self, hold: PathHold, offset: u64) -> Result<Served, HostedTextError> {
        let job = ColdJob {
            workspace: Weak::clone(&self.workspace),
            key: self.key.clone(),
            offset,
            hold,
            deadline: self.deadline,
            #[cfg(test)]
            root: self.state.workspace.root.clone(),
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
            let written = self.dispatch(&content, claims, &cancel).await;
            #[cfg(test)]
            holds::note_answer(&self.state.workspace.root, &self.key, &written);
            #[cfg(test)]
            holds::ENDED.run(&self.state.workspace.root, &self.key);
            written
        })
        .await;
        written.unwrap_or(Err(HostedTextError::Unrecorded))
    }

    /// The write's dispatch, as `PUT` dispatches one: to the live document
    /// session that holds the path, pinned or loaded detached from a stored
    /// history by the call's deadline in its generation
    /// ([`crate::path_gate::doc_sessions::DocRegistry::http_writer`]), and written
    /// through under one admission of the path ([`Self::session_write`]);
    /// else to the live drawing that holds the path, not removed
    /// ([`Self::drawing_write`]); else, where no session takes the path
    /// (none and no stored history, a removed session's, or a history
    /// proved gone), to the disk path ([`Self::disk_write`]). A pass a
    /// session closed under, or whose disk path found a session at the
    /// path, dispatches the write again, with its claims, at most
    /// [`SESSION_WRITE_DISPATCHES`] times, then busy; so is a close of the
    /// editors under way.
    async fn dispatch(
        &self,
        content: &str,
        mut claims: Option<AuthorClaims>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<HostedWritten, HostedTextError> {
        let issue = Issue {
            cancel,
            deadline: Some(self.deadline.into_std()),
        };
        for dispatch in 0..SESSION_WRITE_DISPATCHES {
            if dispatch > 0 {
                #[cfg(test)]
                crate::path_gate::http::files::judged_again_hold::run(
                    &self.state.workspace.root,
                    &self.key,
                );
                if editors_closing(&self.state) {
                    return Err(HostedTextError::Busy);
                }
            }
            let workspace = self.workspace.upgrade().ok_or(HostedTextError::Busy)?;
            let writer = self
                .state
                .workspace
                .docs
                .http_writer(
                    &workspace,
                    &self.key,
                    true,
                    Some(self.deadline),
                    self.generation,
                )
                .await
                .map_err(|error| self.lookup_refused(error))?;
            // A removed session takes no write: its pin goes here, and the
            // disk path's admission evicts it.
            if let Some(writer) = writer.filter(|writer| writer.session.diverts_http_write()) {
                #[cfg(test)]
                holds::SELECTED
                    .run_on_pool(&self.state.workspace.root, &self.key)
                    .await;
                let hold = self
                    .state
                    .workspace
                    .docs
                    .admit_write(&self.key, Some(self.deadline), self.generation)
                    .await
                    .map_err(held_or_busy)?;
                let written = self
                    .session_write(
                        &workspace,
                        &writer.session,
                        &hold,
                        content,
                        claims.as_ref(),
                        issue,
                    )
                    .await?;
                if let Some(written) = written {
                    return Ok(written);
                }
                continue;
            }
            let drawing = self.state.workspace.scenes.get(&self.key);
            if let Some(drawing) = drawing.filter(|session| session.diverts_http_write()) {
                let written = self
                    .drawing_write(&workspace, &drawing, content, claims.as_ref(), cancel)
                    .await?;
                if let Some(written) = written {
                    return Ok(written);
                }
                continue;
            }
            let written = self
                .disk_write(workspace, content, &mut claims, cancel)
                .await?;
            if let Some(written) = written {
                return Ok(written);
            }
        }
        Err(HostedTextError::Busy)
    }

    /// The write through `session`, the live drawing at the path, as one
    /// issue of the call's ([`SceneSession::apply_hosted`]). A drawing holds
    /// no lineage, so a base the write names is stale, with none to name,
    /// before anything is issued ([`stale_without_lineage`]), and so is a
    /// claim of a document session's head ([`AuthorClaims::Links`]), which a
    /// move's link rewrite makes and no hosted call does: it is refused
    /// before the admission, nothing taken. Otherwise the path is admitted
    /// for the write by the call's deadline in its generation, and under that
    /// one admission the session takes the body on the blocking pool
    /// ([`DrawingJob::run`]) and its forced flush writes the file
    /// ([`flush_scene_session_under`]), so no other write through the gate
    /// comes between the look at the file, the take and the flush.
    /// The wait for the job before its issue point (its turn on the pool,
    /// its parse of the body and its look at the file) ends by the call's
    /// deadline too: past it the call takes the write's issue from the job
    /// ([`IssueTurn`]) and answers busy, as a job that met the deadline at
    /// its issue point answers, and the job takes nothing once it gets
    /// there. A job that took the issue first is waited for to its end, its
    /// take answered.
    /// Another program's write of the file in between is not excluded: the
    /// flush writes only over the file of the session's token and meets any
    /// other as a change on disk.
    ///
    /// A time the write names other than the session's token, a file at the
    /// path that is not the one the session last wrote or read, a write that
    /// creates only (it found the path empty, so the session's file was made
    /// since, one holding the write's own scene included) and a merge into
    /// edits the session holds unwritten that it cannot make are the write
    /// conflict, naming the session's token; a session in conflict is the
    /// write conflict too, naming the time of the conflict's disk side. The
    /// session's edits are never replaced unseen, and a file made meanwhile
    /// is kept. A body that is no scene is chan-llm's tool error, and one
    /// taken past the session's budget its too-large error. A freeze of the
    /// editors, a deadline passed and a cancel flag read at the job's issue
    /// point are busy, busy and cancelled, nothing taken. A body taken whose
    /// forced flush did not land is unflushed; one that did is written;
    /// neither names a time or a base, which a drawing serves neither of.
    /// `None` where a close took the session or it turned removed, nothing
    /// taken, for the next pass.
    async fn drawing_write(
        &self,
        workspace: &Arc<Workspace>,
        session: &Arc<SceneSession>,
        content: &str,
        claims: Option<&AuthorClaims>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<HostedWritten>, HostedTextError> {
        if !self.state.workspace.gate.open_in(self.generation) {
            return Err(HostedTextError::Busy);
        }
        if let Some(stale) = stale_without_lineage(claims) {
            return Err(stale);
        }
        let (mtime_ns, create_only) = match claims {
            Some(AuthorClaims::Hosted {
                mtime_ns,
                create_only,
                ..
            }) => (*mtime_ns, *create_only),
            Some(AuthorClaims::Links { .. }) => {
                return Err(HostedTextError::Stale { current_base: None });
            }
            None => (None, false),
        };
        let lease = self
            .state
            .workspace
            .gate
            .admit(
                Op::Write,
                self.generation,
                vec![self.key.clone()],
                Some(self.deadline),
            )
            .await
            .map_err(|path_gate::Busy| HostedTextError::Busy)?;
        let live = self.state.workspace.scenes.get(&self.key);
        if !live.is_some_and(|live| Arc::ptr_eq(session, &live)) {
            return Ok(None);
        }
        #[cfg(test)]
        holds::SCENE_JOB
            .run_on_pool(&self.state.workspace.root, &self.key)
            .await;
        let turn = Arc::new(IssueTurn::new());
        let job = DrawingJob {
            state: Arc::clone(&self.state),
            workspace: Arc::clone(workspace),
            session: Arc::clone(session),
            body: content.to_owned(),
            mtime_ns,
            create_only,
            cancel: Arc::clone(cancel),
            deadline: self.deadline,
            turn: Arc::clone(&turn),
            cover: lease.share(),
        };
        let taken = crate::routes::run_blocking("mcp drawing write", move || job.run());
        tokio::pin!(taken);
        let taken = match tokio::time::timeout_at(self.deadline, &mut taken).await {
            Ok(taken) => taken,
            Err(_) if turn.give_up() => Ok(DrawingTake::Late),
            Err(_) => taken.await,
        };
        let outcome = match taken {
            Ok(DrawingTake::Taken(Ok(outcome))) => outcome,
            Ok(DrawingTake::Taken(Err(error @ SceneError::Invalid(_)))) => {
                return Err(HostedTextError::Other(LlmError::Tool(error.to_string())));
            }
            Ok(DrawingTake::Taken(Err(SceneError::TooLarge { bytes, limit }))) => {
                return Err(HostedTextError::Other(LlmError::WriteTooLarge {
                    kind: "scene".to_owned(),
                    size: bytes,
                    limit,
                }));
            }
            Ok(DrawingTake::Look(error)) => return Err(other(error)),
            Ok(DrawingTake::Cancelled) => return Err(HostedTextError::Cancelled),
            Ok(DrawingTake::Late) => return Err(HostedTextError::Busy),
            Err(failed) => return Err(HostedTextError::Other(LlmError::Core(failed.words()))),
        };
        match outcome {
            HttpReplaceOutcome::Applied { .. } => {
                let flushed =
                    flush_scene_session_under(session, workspace, &self.state.self_writes, lease)
                        .await;
                if !flushed {
                    return Err(HostedTextError::Unflushed { applied_base: None });
                }
                Ok(Some(HostedWritten {
                    mtime_ns: None,
                    applied_base: None,
                }))
            }
            HttpReplaceOutcome::Stale { disk_mtime_ns, .. }
            | HttpReplaceOutcome::PreconditionRequired { disk_mtime_ns, .. }
            | HttpReplaceOutcome::Conflicted { disk_mtime_ns, .. }
            | HttpReplaceOutcome::FileAtPath { disk_mtime_ns, .. } => {
                Err(HostedTextError::Other(LlmError::WriteConflict {
                    current_mtime_ns: disk_mtime_ns,
                }))
            }
            HttpReplaceOutcome::Frozen => Err(HostedTextError::Busy),
            HttpReplaceOutcome::Closed | HttpReplaceOutcome::Removed => Ok(None),
        }
    }

    /// The write on the disk path, where no document session takes the path
    /// ([`write_hosted_text`]), as one issue of the call's: its deadline,
    /// generation and cancel flag, and a turn of its own by which the commit's
    /// job and the call take the write's issue ([`IssueTurn`]). No lineage
    /// holds the file there, so a base it names is stale, with none to name,
    /// before anything is issued ([`stale_without_lineage`]). A write that
    /// names neither a base nor a time over a path a look finds empty creates
    /// only, and keeps that claim for every later pass: a file another writer
    /// makes meanwhile, one holding the write's own text included, is kept and
    /// answered as the write conflict, here or by a session that took the path
    /// since. A publication whose admission finds the path's history gone and
    /// no file at the name creates only too, for its own pass alone: such a
    /// file put at the name before its commit is the write conflict there. A
    /// time it names is judged against the file before any equal body is
    /// taken. `None` where a session took the path while the body was staged,
    /// nothing written, for the next pass to send the write to it. No lineage
    /// is answered, and a time only for the written file that held the body
    /// ([`Self::disk_answer`]).
    async fn disk_write(
        &self,
        workspace: Arc<Workspace>,
        content: &str,
        claims: &mut Option<AuthorClaims>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<HostedWritten>, HostedTextError> {
        if !self.state.workspace.gate.open_in(self.generation) {
            return Err(HostedTextError::Busy);
        }
        if let Some(stale) = stale_without_lineage(claims.as_ref()) {
            return Err(stale);
        }
        if claims.is_none() && self.path_is_empty(&workspace).await? {
            *claims = Some(AuthorClaims::Hosted {
                base: None,
                mtime_ns: None,
                create_only: true,
            });
        }
        let create_only = matches!(
            claims,
            Some(AuthorClaims::Hosted {
                create_only: true,
                ..
            })
        );
        let preconditions = WritePreconditions {
            if_absent: create_only,
            claims: claims.clone(),
            ..WritePreconditions::default()
        };
        let hosted = HostedIssue {
            deadline: self.deadline,
            cancel: Arc::clone(cancel),
            turn: Arc::new(IssueTurn::new()),
            body: Arc::from(content),
        };
        let written = write_hosted_text(
            &self.state,
            workspace,
            self.key.clone(),
            preconditions,
            hosted,
            self.generation,
        )
        .await;
        self.disk_answer(written).map_err(|refused| *refused)
    }

    /// Whether a look at the path now finds nothing there, as a write
    /// through a session classifies it: the look runs on the blocking pool
    /// and ends by the call's deadline, past it busy.
    async fn path_is_empty(&self, workspace: &Arc<Workspace>) -> Result<bool, HostedTextError> {
        let look = crate::routes::run_blocking("mcp write look", {
            let (workspace, key) = (Arc::clone(workspace), self.key.clone());
            move || workspace.classify_workspace_path(&key)
        });
        match tokio::time::timeout_at(self.deadline, look).await {
            Err(_) => Err(HostedTextError::Busy),
            Ok(Ok(Ok(looked))) => Ok(matches!(looked, WorkspacePath::Missing)),
            Ok(Ok(Err(error))) => Err(other(error)),
            Ok(Err(failed)) => Err(HostedTextError::Other(LlmError::Core(failed.words()))),
        }
    }

    /// What the disk path's end answers: a written file's time where its
    /// handle held the body after the commit, and only where the key may
    /// name one ([`portable`]); no lineage. `None` where a session took the
    /// path. A publication not confirmed is unflushed with no base, and one
    /// whose call failed without telling is unrecorded; a commit that left
    /// nothing at the name, a failed look or stage is the workspace's error
    /// as chan-llm converts it, the create-only refusal of an entry the
    /// publication's admission found at the name included; a job of the
    /// write that did not return is its words. The lane's refusals, a freeze
    /// (one the publication's admission met included), a removed session
    /// that admission cannot evict yet and a deadline missed are busy; a
    /// cancel flag read before the issue point, or at it, is cancelled. Its
    /// refusal is boxed, since a [`HostedTextError`] is large to return by
    /// value.
    fn disk_answer(
        &self,
        written: Result<DiskWrite, DiskWriteError>,
    ) -> Result<Option<HostedWritten>, Box<HostedTextError>> {
        let refused = match written {
            Ok(DiskWrite::Written(_, mtime_ns)) => {
                return Ok(Some(HostedWritten {
                    mtime_ns: mtime_ns.filter(|_| self.portable),
                    applied_base: None,
                }));
            }
            Ok(DiskWrite::Unchanged(_)) => {
                return Ok(Some(HostedWritten {
                    mtime_ns: None,
                    applied_base: None,
                }));
            }
            Ok(DiskWrite::SessionTook) => return Ok(None),
            Ok(DiskWrite::Unconfirmed(_)) => HostedTextError::Unflushed { applied_base: None },
            Ok(DiskWrite::Frozen | DiskWrite::Busy | DiskWrite::LaneEnded) => HostedTextError::Busy,
            Ok(DiskWrite::Abandoned) => HostedTextError::Cancelled,
            Err(DiskWriteError::Lane(_)) => HostedTextError::Busy,
            Err(DiskWriteError::Held(intent)) => held_or_busy(path_gate::Refused::Held(intent)),
            Err(
                DiskWriteError::Look(FolderLookFailed::Look(error)) | DiskWriteError::Stage(error),
            ) => other(error),
            Err(DiskWriteError::Look(FolderLookFailed::Task(failed))) => {
                HostedTextError::Other(LlmError::Core(failed.words()))
            }
            Err(DiskWriteError::Task(words)) => HostedTextError::Other(LlmError::Core(words)),
            Err(DiskWriteError::Commit(failure)) => match failure.published {
                Published::No => other(failure.error),
                Published::Unknown => HostedTextError::Unrecorded,
            },
        };
        Err(Box::new(refused))
    }

    /// The write through `session` under `hold`, the write's admission of
    /// the path, whose shares its look, merge, step and forced flush run
    /// under ([`write_session_under`]), as one update of [`MCP_CLIENT`]. Its
    /// `claims` are its conditions, and a refusal of them is stale. Without
    /// them it names what [`held_preconditions`] reads, nothing over a
    /// stored history, which the session merges, and otherwise the head of
    /// the session's view. A refusal whose own view shows another head than
    /// the one read before the attempt (a push landed between) is judged
    /// again on the head the session holds now, until the call's deadline,
    /// so a write that named nothing is never answered stale; one of the
    /// head the write was judged on (a merge the session cannot make, a
    /// file it has not proved, an intent that still stands) is one no later
    /// judgment changes, and is the write conflict, nothing applied. `None`
    /// where a close took the session first, nothing applied.
    async fn session_write(
        &self,
        workspace: &Arc<Workspace>,
        session: &Arc<DocSession>,
        hold: &PathHold,
        content: &str,
        claims: Option<&AuthorClaims>,
        issue: Issue<'_>,
    ) -> Result<Option<HostedWritten>, HostedTextError> {
        loop {
            let (preconditions, named) = match claims {
                Some(claims) => {
                    let preconditions = WritePreconditions {
                        claims: Some(claims.clone()),
                        ..WritePreconditions::default()
                    };
                    (preconditions, None)
                }
                None => {
                    let (preconditions, view) = held_preconditions(session);
                    (preconditions, Some(view))
                }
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
                self.generation,
            )
            .await;
            match written {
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
                        let Some(named) = named else {
                            let current_base = self.base(epoch, view.authority_version, checkpoint);
                            return Err(HostedTextError::Stale { current_base });
                        };
                        let moved = named.epoch.as_deref() != Some(epoch.as_str())
                            || named.authority_version != view.authority_version;
                        if !moved {
                            return Err(HostedTextError::Other(LlmError::WriteConflict {
                                current_mtime_ns: view.disk_mtime_ns,
                            }));
                        }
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
            }
            if Instant::now() >= self.deadline {
                return Err(HostedTextError::Busy);
            }
            tokio::time::sleep(REJUDGE_PACE).await;
        }
    }

    /// What a refused lookup of the path's session answers: busy while a
    /// close of the editors is under way, whatever the error, since the path
    /// may be served again once it ends, and busy for the freeze the lookup
    /// met itself, whatever the freeze is by now; else by the error.
    fn lookup_refused(&self, error: AttachError) -> HostedTextError {
        if editors_closing(&self.state) {
            return HostedTextError::Busy;
        }
        match error {
            AttachError::Busy | AttachError::Frozen => HostedTextError::Busy,
            AttachError::Workspace(error) => other(error),
            error @ (AttachError::MoveUnverified
            | AttachError::LegacyUnverified
            | AttachError::Moved { .. }
            | AttachError::Task(_)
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
    hold: PathHold,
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

/// A hosted write's work through a live drawing on the blocking pool, under
/// a share of the write's admission of the path ([`Call::drawing_write`]).
struct DrawingJob {
    state: Arc<AppState>,
    workspace: Arc<Workspace>,
    session: Arc<SceneSession>,
    body: String,
    /// The file time the write names, where it names one.
    mtime_ns: Option<i64>,
    /// Whether the write creates only: it named neither a base nor a time
    /// and found the path empty.
    create_only: bool,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    /// The write's issue, which the job takes at its issue point unless its
    /// call gave it up past the deadline first.
    turn: Arc<IssueTurn>,
    /// The share of the admission the look at the file and the take run
    /// under.
    cover: path_gate::Lease,
}

/// What a drawing's job came to ([`DrawingJob::run`]).
enum DrawingTake {
    /// The look at the path failed.
    Look(ChanError),
    /// The call's flag was set at the issue point: nothing taken.
    Cancelled,
    /// The call's deadline had passed at the issue point, or the call gave
    /// the issue up past it first: nothing taken.
    Late,
    /// The session's answer to the body.
    Taken(Result<HttpReplaceOutcome, SceneError>),
}

impl DrawingJob {
    /// Parse the body and look at the path, then, at the write's issue
    /// point, read the call's flag, then its deadline, then take the write's
    /// issue ([`IssueTurn::issue`]), immediately before the session takes
    /// the parsed body judged against what the look found and the write's
    /// claims ([`SceneSession::apply_hosted`]): a set flag is cancelled
    /// whatever the time, and a deadline passed or an issue the call gave
    /// up first is late, nothing taken either way. The parse comes first so
    /// that the take past the issue point is as short as it can be. Past
    /// that point the take runs whatever the call does.
    fn run(self) -> DrawingTake {
        let _cover = self.cover;
        let incoming = Scene::parse(&self.body);
        #[cfg(test)]
        holds::SCENE_LOOK.run(&self.state.workspace.root, &self.session.path);
        let looked = match self.workspace.classify_workspace_path(&self.session.path) {
            Ok(WorkspacePath::Regular(stat)) => Some(stat),
            Ok(_) => None,
            Err(error) => return DrawingTake::Look(error),
        };
        if self.cancel.load(Ordering::SeqCst) {
            return DrawingTake::Cancelled;
        }
        if Instant::now() >= self.deadline {
            return DrawingTake::Late;
        }
        #[cfg(test)]
        holds::SCENE_TURN.run(&self.state.workspace.root, &self.session.path);
        if !self.turn.issue() {
            return DrawingTake::Late;
        }
        #[cfg(test)]
        holds::SCENE_ISSUED.run(&self.state.workspace.root, &self.session.path);
        let editors = self.state.workspace.scenes.freezes();
        let taken = self.session.apply_hosted(
            &self.body,
            incoming,
            self.mtime_ns,
            self.create_only,
            looked.as_ref(),
            editors,
        );
        DrawingTake::Taken(taken)
    }
}

/// Which of a write's job and its call has the write's issue: the job at its
/// issue point (a drawing's scene job, or the disk path's commit job, which
/// takes it before it answers an equal body too), or the call once its
/// deadline passed with the job not yet there. Whichever takes it first has
/// it, so a call that gave it up answers busy for a job that will take
/// nothing, and one that could not give it up waits for the job's take to
/// end.
pub(crate) struct IssueTurn(AtomicU8);

impl IssueTurn {
    const OPEN: u8 = 0;
    const ISSUED: u8 = 1;
    const GIVEN_UP: u8 = 2;

    fn new() -> Self {
        Self(AtomicU8::new(Self::OPEN))
    }

    /// The job's take at its issue point: false where the call gave the
    /// issue up first.
    pub(crate) fn issue(&self) -> bool {
        self.take(Self::ISSUED)
    }

    /// The call's take past its deadline: false where the job issued first.
    pub(crate) fn give_up(&self) -> bool {
        self.take(Self::GIVEN_UP)
    }

    /// Whether the call gave the issue up: a job that finds it so takes
    /// nothing and looks at nothing more.
    pub(crate) fn given_up(&self) -> bool {
        self.0.load(Ordering::SeqCst) == Self::GIVEN_UP
    }

    fn take(&self, to: u8) -> bool {
        self.0
            .compare_exchange(Self::OPEN, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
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

/// What a write naming a base answers on a surface with no lineage (a file
/// on the disk path, a live drawing): a base names the lineage of a
/// document session's history, which such a surface cannot hold, so a
/// supplied one is stale there, with no base to name, before anything is
/// issued. None where the write names no base.
fn stale_without_lineage(claims: Option<&AuthorClaims>) -> Option<HostedTextError> {
    match claims {
        Some(AuthorClaims::Hosted { base: Some(_), .. }) => {
            Some(HostedTextError::Stale { current_base: None })
        }
        _ => None,
    }
}

fn held_or_busy(refused: path_gate::Refused<std::convert::Infallible>) -> HostedTextError {
    match refused {
        path_gate::Refused::Busy => HostedTextError::Busy,
        path_gate::Refused::Held(_) => {
            HostedTextError::Other(LlmError::Core(AttachError::MoveUnverified.to_string()))
        }
        path_gate::Refused::Failed(never) => match never {},
    }
}

/// A workspace error as chan-llm converts one.
fn other(error: ChanError) -> HostedTextError {
    HostedTextError::Other(LlmError::from(error))
}

/// Steps a test runs at named points of the next hosted call of one path
/// under one workspace root, how many cold reads reached the disk, and what
/// a write's task answered.
#[cfg(test)]
mod holds {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    use chan_llm::mcp::{HostedTextError, HostedWritten};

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
    /// In a write's dispatch, once a pass has selected the live document
    /// session it writes through and before the write is admitted to the
    /// path, so no key of the path is held.
    pub(super) static SELECTED: Hold = Hold::new();
    /// In a write's own task, once its dispatch has returned and let go of
    /// what it held, before the task ends.
    pub(super) static ENDED: Hold = Hold::new();
    /// In a write through a live drawing, once the path is admitted and
    /// the session is still the one at the path, before its scene job is
    /// handed to the blocking pool.
    pub(super) static SCENE_JOB: Hold = Hold::new();
    /// In a write's scene job on the blocking pool, before its look at the
    /// path.
    pub(super) static SCENE_LOOK: Hold = Hold::new();
    /// In a write's scene job, once it read the call's deadline not yet
    /// passed and before it takes the write's issue.
    pub(super) static SCENE_TURN: Hold = Hold::new();
    /// In a write's scene job, once it took the write's issue and before
    /// the session takes the body.
    pub(super) static SCENE_ISSUED: Hold = Hold::new();
    /// In a cold read's job, before it reads the call's deadline.
    pub(super) static COLD_JOB: Hold = Hold::new();
    /// In a cold read's job, once `read_cold_text` admitted the file and
    /// before its authority is classified.
    pub(super) static COLD_READ: Hold = Hold::new();

    static COLD_READS: Mutex<BTreeMap<Key, usize>> = Mutex::new(BTreeMap::new());
    static ANSWERS: Mutex<BTreeMap<Key, String>> = Mutex::new(BTreeMap::new());

    /// Keep what the task of a hosted write of `rel` under `root` answered,
    /// in place of an earlier write's, for a test whose call was dropped
    /// before the answer came.
    pub(super) fn note_answer(
        root: &Path,
        rel: &str,
        written: &Result<HostedWritten, HostedTextError>,
    ) {
        ANSWERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key(root, rel), format!("{written:?}"));
    }

    /// What the task of the last hosted write of `rel` under `root` that
    /// ended answered, as `{:?}` prints it.
    pub(super) fn answered(root: &Path, rel: &str) -> Option<String> {
        ANSWERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key(root, rel))
            .cloned()
    }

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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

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
    use tokio::task::JoinHandle;

    use super::{holds, Call, HostedAdapter, HostedWrite, HOSTED_ISSUE_WAIT, UNSETTLED};
    use crate::path_gate::doc_sessions::changes::{ChangeSetJson, Section, UpdateJson};
    use crate::path_gate::doc_sessions::{
        seed_cold_checkpoint, DocAttachHandle, DocSession, OutItem, RecordGate, Resume, MCP_CLIENT,
    };
    use crate::path_gate::files::WriteFileInput;
    use crate::path_gate::http::files::SESSION_WRITE_DISPATCHES;
    use crate::path_gate::op::{Admitted, McpTool, WriteFile};
    use crate::path_gate::scene_sessions::{SceneAttachHandle, SceneSession};
    use crate::path_gate::session::doc::WireUpdate;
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
        fixture_with_transfer(None)
    }

    fn fixture_with_transfer(tenant: Option<crate::bulk_transfer::BulkTransferTenant>) -> Fixture {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let mut state = crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            Arc::clone(&workspace),
        );
        if let Some(tenant) = tenant {
            state.bulk_transfer = tenant;
        }
        let state = Arc::new(state);
        let adapter = HostedAdapter::test_new(Arc::downgrade(&state));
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

        /// The call a hosted write of `rel` runs as: dispatched by the
        /// adapter, its admit checked as the write's operation checks it,
        /// in the generation the admit carries. The write's own text and
        /// claims are left out: the test runs a part of the write on it.
        fn write_call(&self, rel: &str) -> Call {
            let cancel = Arc::new(AtomicBool::new(false));
            let dispatched = self
                .adapter
                .dispatch::<WriteFile>(McpTool::WriteFile, rel, |frame| {
                    WriteFileInput::Hosted(HostedWrite {
                        frame,
                        content: String::new(),
                        base: None,
                        mtime_ns: None,
                        cancel,
                    })
                });
            let (state, admit) = dispatched.expect("the adapter dispatched the write");
            let checked = admit.verify(&state.workspace).and_then(Admitted::from_mcp);
            let Ok(admitted) = checked else {
                panic!("the tenant's own hosted admit names the write");
            };
            let frame = match admitted.input {
                WriteFileInput::Hosted(write) => write.frame,
                WriteFileInput::Http(_) => panic!("the adapter binds a write a hosted input"),
            };
            Call::new(&state, frame, admitted.expected)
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
            let docs = &copy.state.workspace.docs;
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
            let docs = &fx.state.workspace.docs;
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
        let docs = &fx.state.workspace.docs;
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
            crate::path_gate::doc_sessions::flush_session(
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
            .workspace
            .scenes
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
        drop(crate::path_gate::doc_sessions::recovery::ArmedMark::arm(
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
        fx.state.workspace.docs.test_retiring("retiring.md");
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
            .workspace
            .docs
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
        let flushed_now = crate::path_gate::doc_sessions::flush_session(
            &session,
            &fx.workspace,
            &fx.state.self_writes,
        )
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
        let flushed_now = crate::path_gate::doc_sessions::flush_session(
            &session,
            &fx.workspace,
            &fx.state.self_writes,
        )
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

    /// A hosted write's claims are judged before an equal text is taken,
    /// and claims that hold stand for the session's position.
    ///
    /// A write that names nothing over a session whose stored history holds
    /// a typed edit the write overlaps is refused by the session's merge,
    /// which no later judgment changes: a write conflict at once. Over a
    /// dirty head, a base one version old with the head's own text, the
    /// head's base beside a file time, and the head's base with no
    /// checkpoint are each stale, and the head's base takes the text whole,
    /// unmerged. A fresh session (nothing recorded since
    /// its attach) takes a write naming nothing, only its base, or only its
    /// clean checkpoint's time, and refuses another version or another time
    /// as stale; one holding no file time refuses its own base once another
    /// program put a file at its path. A fresh session's write that names
    /// nothing, met by a page's push after its view, is judged again on the
    /// new head and lands once, both edits kept. On the disk path, a body
    /// equal to the file with another time is a write conflict. A claimed
    /// time is held against the file as a look under the slot finds it, over
    /// a fresh and a persisted session alike. Every refusal leaves the
    /// session's version, its record, the page's frames and the file as
    /// they were, nothing flushed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_writes_judge_claims_before_equality() {
        let fx = Arc::new(fixture());
        a_refused_merge_is_a_conflict(&fx).await;
        a_dirty_head_refuses_claims_that_do_not_hold(&fx).await;
        a_fresh_session_takes_claims_that_hold(&fx).await;
        a_write_naming_nothing_is_judged_again_on_a_moved_head(&fx).await;
        a_disk_write_judges_its_time_before_an_equal_body(&fx).await;
        claimed_times_are_held_against_the_file_under_the_slot(&fx).await;
    }

    /// A page's unflushed edit inside the line a write that names nothing
    /// changes, over a stored history: the merge refuses the write, which
    /// answers a write conflict with the file's time well before the call's
    /// deadline, the session's version, its record, the page's frames and
    /// the file as they were.
    async fn a_refused_merge_is_a_conflict(fx: &Fixture) {
        let old = "one\ntwo\nthree\n";
        fx.put("m.md", old);
        let mut page = Page::attach(fx, "m.md", None).await;
        let session = Arc::clone(page.handle.session());
        page.push(fx, 0, 5, old.len() as u64, "X").await;
        page.frames();
        assert!(
            session.holds_history(),
            "fixture: the push stored a history"
        );
        let stat = fx.workspace.stat("m.md").unwrap();
        let before = kept(fx, &session, "m.md");
        let started = std::time::Instant::now();
        let written = fx.write("m.md", "one\nTWO\nthree\n", None, None).await;
        let elapsed = started.elapsed();
        let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: stat.mtime_ns,
        }));
        assert_eq!(
            (
                answer(&written),
                kept(fx, &session, "m.md") == before,
                page.frames()
            ),
            (answer(&conflict), true, vec![]),
            "a merge the session refuses: (the answer, version, record and file as they \
             were, the page's frames)"
        );
        assert!(
            elapsed < HOSTED_ISSUE_WAIT / 2,
            "the refused merge answered after {elapsed:?}"
        );
    }

    /// A session's version, its record and its file.
    fn kept(
        fx: &Fixture,
        session: &DocSession,
        rel: &str,
    ) -> (u64, BTreeMap<String, Vec<u8>>, String) {
        (
            session.http_read_view().authority_version,
            fx.store(),
            fx.text(rel),
        )
    }

    /// Over a dirty head, a base one version old with the head's own text,
    /// the head's base beside a time other than the session's, and the
    /// head's base with no checkpoint are each stale with the head's base.
    /// The head's base, which holds, takes the write's text whole, the
    /// page's edit the text leaves out included: a claimed write is never
    /// merged as one that names nothing is.
    async fn a_dirty_head_refuses_claims_that_do_not_hold(fx: &Fixture) {
        fx.put("d.md", "one\ntwo\n");
        let mut page = Page::attach(fx, "d.md", None).await;
        let session = Arc::clone(page.handle.session());
        page.push(fx, 0, 3, 8, "!").await;
        page.frames();
        let head = fx.base("d.md").await;
        let text = session.http_read_view().content;
        assert_eq!(
            (head.version, text.as_str()),
            (1, "one!\ntwo\n"),
            "fixture: the dirty head"
        );
        let changed = "one!\nTWO\n";
        let arms = [
            (
                "a base one version old, the head's own text",
                text.as_str(),
                HostedBase {
                    version: 0,
                    ..head.clone()
                },
                None,
            ),
            (
                "the head's base beside another time",
                changed,
                head.clone(),
                Some(fx.mtime_ns("d.md") + 1),
            ),
            (
                "the head's base with no checkpoint",
                changed,
                HostedBase {
                    checkpoint: None,
                    ..head.clone()
                },
                None,
            ),
        ];
        let stale = Err(HostedTextError::Stale {
            current_base: Some(head.clone()),
        });
        let (mut seen, mut owed) = (Vec::new(), Vec::new());
        for (label, text, base, mtime_ns) in arms {
            let before = kept(fx, &session, "d.md");
            let written = fx.write("d.md", text, Some(base), mtime_ns).await;
            let after = kept(fx, &session, "d.md");
            seen.push((label, answer(&written), after == before, page.frames()));
            owed.push((label, answer(&stale), true, vec![]));
        }
        assert_eq!(
            seen, owed,
            "over a dirty head: (the answer, version, record and file as they were, the \
             page's frames)"
        );

        let written = fx
            .write("d.md", "one\nTWO\n", Some(head.clone()), None)
            .await;
        let applied = HostedBase {
            version: head.version + 1,
            ..head
        };
        assert_eq!(
            (answer(&written), session.http_read_view().content),
            (
                answer(&Ok(HostedWritten {
                    mtime_ns: None,
                    applied_base: Some(applied),
                })),
                "one\nTWO\n".to_owned()
            ),
            "the head's base over a dirty head: (the answer, the head)"
        );
    }

    /// The base and the time a fresh session's write names, from the base a
    /// read served and the file's time.
    type Names = fn(&HostedBase, i64) -> (Option<HostedBase>, Option<i64>);

    /// A fresh session (nothing recorded since its attach) takes a write
    /// that names nothing, only its base, or only its clean checkpoint's
    /// time, each as one `$mcp` update over the base it was read at; it
    /// refuses a base of another version, or another time, as stale with
    /// nothing applied. A session holding no file time, whose file another
    /// program replaced, refuses its own base as the write conflict the new
    /// file's time names.
    async fn a_fresh_session_takes_claims_that_hold(fx: &Fixture) {
        let landing: [(&str, &str, Names); 3] = [
            ("naming nothing", "f1.md", |_, _| (None, None)),
            ("only its base", "f2.md", |base, _| {
                (Some(base.clone()), None)
            }),
            ("only its time", "f3.md", |_, mtime| (None, Some(mtime))),
        ];
        let (mut seen, mut owed) = (Vec::new(), Vec::new());
        for (label, rel, names) in landing {
            fx.put(rel, "one\n");
            let mut page = Page::attach(fx, rel, None).await;
            let fresh = !page.handle.session().holds_history();
            let read = fx.base(rel).await;
            let (base, mtime_ns) = names(&read, fx.mtime_ns(rel));
            let written = fx.write(rel, "ONE\n", base, mtime_ns).await;
            seen.push((
                label,
                fresh,
                answer(&written),
                kinds(&page.frames()),
                fx.text(rel),
            ));
            let applied = HostedBase {
                version: read.version + 1,
                ..read
            };
            owed.push((
                label,
                true,
                answer(&Ok(HostedWritten {
                    mtime_ns: None,
                    applied_base: Some(applied),
                })),
                vec![frame("updates", 0, &[(MCP_CLIENT, false)]), flushed()],
                "ONE\n".to_owned(),
            ));
        }
        assert_eq!(
            seen, owed,
            "a fresh session: (whether it was fresh, the answer, the page's frames, the file)"
        );

        let refused: [(&str, &str, Names); 2] = [
            ("a base of another version", "f4.md", |base, _| {
                let other = HostedBase {
                    version: base.version + 1,
                    ..base.clone()
                };
                (Some(other), None)
            }),
            ("another time", "f5.md", |_, mtime| (None, Some(mtime + 1))),
        ];
        let (mut seen, mut owed) = (Vec::new(), Vec::new());
        for (label, rel, names) in refused {
            fx.put(rel, "one\n");
            let mut page = Page::attach(fx, rel, None).await;
            let session = Arc::clone(page.handle.session());
            let read = fx.base(rel).await;
            let (base, mtime_ns) = names(&read, fx.mtime_ns(rel));
            let before = kept(fx, &session, rel);
            let written = fx.write(rel, "ONE\n", base, mtime_ns).await;
            let after = kept(fx, &session, rel);
            seen.push((label, answer(&written), after == before, page.frames()));
            let stale = Err(HostedTextError::Stale {
                current_base: Some(read),
            });
            owed.push((label, answer(&stale), true, vec![]));
        }
        assert_eq!(
            seen, owed,
            "a fresh session: (the answer, version, record and file as they were, the page's \
             frames)"
        );

        fx.put("nt.md", "hello\n");
        std::fs::OpenOptions::new()
            .write(true)
            .open(fx.root.path().join("nt.md"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH - Duration::from_secs(86_400))
            .unwrap();
        let mut page = Page::attach(fx, "nt.md", None).await;
        let session = Arc::clone(page.handle.session());
        assert_eq!(
            (session.token(), session.holds_history()),
            (None, false),
            "fixture: a file timed before 1970 gives the session no file time"
        );
        let read = fx.base("nt.md").await;
        std::fs::remove_file(fx.root.path().join("nt.md")).unwrap();
        fx.put("nt.md", "theirs\n");
        let theirs = fx.mtime_ns("nt.md");
        let written = fx.write("nt.md", "mine\n", Some(read), None).await;
        let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: Some(theirs),
        }));
        assert_eq!(
            (
                answer(&written),
                session.http_read_view().content,
                fx.text("nt.md"),
                page.frames()
            ),
            (
                answer(&conflict),
                "hello\n".to_owned(),
                "theirs\n".to_owned(),
                vec![]
            ),
            "a session with no file time, another program's file at its path: (the answer, \
             the session's text, the file, the page's frames)"
        );
    }

    /// A fresh session's write that names nothing names the head of the
    /// view it read. A page's push on another line, landing while the write
    /// waits for the slot, moves the head, and the write is judged again on
    /// the new one, merged with the push: it lands once, both edits kept.
    async fn a_write_naming_nothing_is_judged_again_on_a_moved_head(fx: &Arc<Fixture>) {
        fx.put("p.md", "one\ntwo\n");
        let mut page = Page::attach(fx, "p.md", None).await;
        let session = Arc::clone(page.handle.session());
        let read = fx.base("p.md").await;
        let (entered, at_slot) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_write_before_slot(RecordGate {
            entered,
            release: released,
        });
        let writing = tokio::spawn({
            let fx = Arc::clone(fx);
            async move { fx.write("p.md", "one\nTWO\n", None, None).await }
        });
        tokio::time::timeout(BOUND, at_slot)
            .await
            .expect("the write waits for the slot")
            .expect("the write is held before the slot");
        page.push(fx, 0, 3, 8, "!").await;
        page.frames();
        release.send(()).expect("the write is held before the slot");
        let written = tokio::time::timeout(BOUND, writing)
            .await
            .expect("the write ends once let go")
            .unwrap();
        let landed = "one!\nTWO\n";
        let applied = HostedBase { version: 2, ..read };
        assert_eq!(
            (
                answer(&written),
                kinds(&page.frames()),
                session.http_read_view().content,
                fx.text("p.md")
            ),
            (
                answer(&Ok(HostedWritten {
                    mtime_ns: None,
                    applied_base: Some(applied),
                })),
                vec![frame("updates", 1, &[(MCP_CLIENT, false)]), flushed()],
                landed.to_owned(),
                landed.to_owned()
            ),
            "a push after the write's view: (the answer, the page's frames, the head, the file)"
        );
    }

    /// On the disk path, a body equal to the file's bytes naming a time
    /// other than the file's is the write conflict naming the file's time,
    /// nothing written.
    async fn a_disk_write_judges_its_time_before_an_equal_body(fx: &Fixture) {
        fx.put("cold.md", "cold\n");
        let mtime = fx.mtime_ns("cold.md");
        let written = fx.write("cold.md", "cold\n", None, Some(mtime + 1)).await;
        let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: Some(mtime),
        }));
        assert_eq!(
            (
                answer(&written),
                fx.text("cold.md"),
                fx.mtime_ns("cold.md"),
                fx.state.workspace.docs.get("cold.md").is_none()
            ),
            (answer(&conflict), "cold\n".to_owned(), mtime, true),
            "an equal body with another time on the disk path: (the answer, the file, its \
             time, no session)"
        );
    }

    /// Write `bytes` over `path` in place, from its start, and put the
    /// modification time it had back.
    fn rewrite_in_place(path: &Path, bytes: &[u8]) {
        use std::io::Write as _;
        let modified = std::fs::metadata(path).unwrap().modified().unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
        file.set_modified(modified).unwrap();
    }

    /// A claimed file time holds only for the file a look under the slot
    /// finds: over a fresh session and over a persisted one (an edit
    /// recorded and flushed since its attach), each clean, another
    /// program's bytes of the same length with the time put back, written
    /// while the write waits for the slot, make the time stale alone,
    /// beside the head's base and with the head's own text, nothing
    /// applied; with no such rewrite the first two land once over the head
    /// and the third answers the head.
    async fn claimed_times_are_held_against_the_file_under_the_slot(fx: &Arc<Fixture>) {
        let claims = [
            ("its time alone", false, false),
            ("its time beside the head's base", true, false),
            ("its time with the head's own text", false, true),
        ];
        let (mut seen, mut owed) = (Vec::new(), Vec::new());
        let mut at = 0;
        for persisted in [false, true] {
            for (claim, with_base, equal) in claims {
                for rewritten in [true, false] {
                    at += 1;
                    let rel = format!("t{at}.md");
                    fx.put(&rel, "alpha\n");
                    let mut page = Page::attach(fx, &rel, None).await;
                    let session = Arc::clone(page.handle.session());
                    if persisted {
                        page.push(fx, 0, 5, 6, "!").await;
                        let flushed_now = crate::path_gate::doc_sessions::flush_session(
                            &session,
                            &fx.workspace,
                            &fx.state.self_writes,
                        )
                        .await;
                        assert!(flushed_now, "fixture: the persisted session flushed clean");
                        page.frames();
                    }
                    let head = fx.base(&rel).await;
                    let mtime = fx.mtime_ns(&rel);
                    let current = session.http_read_view().content;
                    let text = if equal {
                        current.clone()
                    } else {
                        format!("{current}more\n")
                    };
                    let (entered, at_slot) = tokio::sync::oneshot::channel();
                    let (release, released) = tokio::sync::oneshot::channel();
                    session.test_hold_next_write_before_slot(RecordGate {
                        entered,
                        release: released,
                    });
                    let writing = tokio::spawn({
                        let (fx, rel, base) =
                            (Arc::clone(fx), rel.clone(), with_base.then(|| head.clone()));
                        async move { fx.write(&rel, &text, base, Some(mtime)).await }
                    });
                    tokio::time::timeout(BOUND, at_slot)
                        .await
                        .expect("the write waits for the slot")
                        .expect("the write is held before the slot");
                    if rewritten {
                        let other = current.to_uppercase();
                        rewrite_in_place(&fx.root.path().join(&rel), other.as_bytes());
                    }
                    let before = kept(fx, &session, &rel);
                    release.send(()).expect("the write is held before the slot");
                    let written = tokio::time::timeout(BOUND, writing)
                        .await
                        .expect("the write ends once let go")
                        .unwrap();
                    let after = kept(fx, &session, &rel);
                    let label = (persisted, claim, rewritten);
                    seen.push((
                        label,
                        answer(&written),
                        after == before,
                        kinds(&page.frames()),
                    ));
                    let (answered, unchanged, frames) = if rewritten {
                        let stale = Err(HostedTextError::Stale {
                            current_base: Some(head.clone()),
                        });
                        (stale, true, vec![])
                    } else if equal {
                        let applied = Ok(HostedWritten {
                            mtime_ns: None,
                            applied_base: Some(head.clone()),
                        });
                        (applied, true, vec![])
                    } else {
                        let applied = Ok(HostedWritten {
                            mtime_ns: None,
                            applied_base: Some(HostedBase {
                                version: head.version + 1,
                                ..head.clone()
                            }),
                        });
                        let landed = vec![
                            frame("updates", head.version, &[(MCP_CLIENT, false)]),
                            flushed(),
                        ];
                        (applied, false, landed)
                    };
                    owed.push((label, answer(&answered), unchanged, frames));
                }
            }
        }
        assert_eq!(
            seen, owed,
            "a claimed time, (persisted, the claim, the file rewritten while the write waited \
             for the slot): (the answer, version, record and file as they were, the page's \
             frames)"
        );
    }

    /// A step a durability observer runs at the first sync of `folder`
    /// after the publication call that gives `leaf` its name there; every
    /// other operation goes on.
    #[cfg(unix)]
    fn after_publication(
        folder: chan_workspace::fs_ops::durability_hooks::Node,
        leaf: &'static str,
        act: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
    ) -> impl Fn(&chan_workspace::fs_ops::durability_hooks::Op) -> std::io::Result<()>
           + Send
           + Sync
           + 'static {
        use chan_workspace::fs_ops::durability_hooks::Op;
        let (published, acted) = (AtomicBool::new(false), AtomicBool::new(false));
        move |op| match op {
            Op::Publish { dir, leaf: named } if *dir == folder && named == leaf => {
                published.store(true, Ordering::SeqCst);
                Ok(())
            }
            Op::SyncDir(dir)
                if *dir == folder
                    && published.load(Ordering::SeqCst)
                    && !acted.swap(true, Ordering::SeqCst) =>
            {
                act()
            }
            _ => Ok(()),
        }
    }

    /// What a hosted write of `body` over `notes/<leaf>`, a cold file with
    /// no history, answers with its call's cancel flag set right after its
    /// issue point, and whether that point was reached; `observer` sees each
    /// sync and publication call meanwhile.
    #[cfg(unix)]
    async fn reported(
        fx: &Fixture,
        leaf: &'static str,
        body: &str,
        observer: impl Fn(&chan_workspace::fs_ops::durability_hooks::Op) -> std::io::Result<()>
            + Send
            + Sync
            + 'static,
    ) -> (String, bool) {
        let rel = format!("notes/{leaf}");
        let cancel = Arc::new(AtomicBool::new(false));
        crate::path_gate::http::files::issue_point_hold::set(
            fx.workspace.root(),
            &rel,
            Box::new({
                let cancel = Arc::clone(&cancel);
                move || cancel.store(true, Ordering::SeqCst)
            }),
        );
        let _observer = chan_workspace::fs_ops::durability_hooks::observe(observer);
        let written = fx
            .adapter
            .write(rel, body.to_owned(), None, None, Arc::clone(&cancel))
            .await;
        (answer(&written), cancel.load(Ordering::SeqCst))
    }

    /// A hosted write on the disk path answers what its commit published,
    /// whatever its call's cancel flag says once its issue point passed (the
    /// test sets it right there): the written file's time where the one
    /// look after the publication held the file the write made and that
    /// file holds the body, never the time of another file renamed over the
    /// name between that look's open of the name and its stat, nor of one
    /// at the name right after that look; no time where another file was
    /// renamed over the name before that look, where another file held the
    /// name at the look and the written one was put back right after it, or
    /// where the file was rewritten in place with other bytes of the same
    /// length and its time put back; unflushed with no base where the name
    /// was gone at the look or the folder's sync failed; unrecorded where
    /// the publication call itself failed. A write to a missing path creates
    /// only: a file another writer makes, and a page attaches to, while the
    /// write is held before its first admission, is kept and answered as
    /// the write conflict, whether it holds other text or the write's own,
    /// the session's text and the file as that writer left them. So is a
    /// drawing another writer makes there and a canvas attaches to, whether
    /// it holds other elements or the write's own scene, the write sent on
    /// to the drawing's scene job, which refuses it: the scene, its version
    /// and the file as that writer left them, the canvas hearing nothing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_disk_writes_report_their_publication() {
        use chan_workspace::fs_ops::{durability_hooks, published_dir_sync_faults};
        let fx = Arc::new(fixture());
        let notes = fx.root.path().join("notes");
        std::fs::create_dir(&notes).unwrap();
        let folder = durability_hooks::node(&notes).unwrap();
        for leaf in [
            "a.md", "b.md", "c.md", "d.md", "e.md", "f.md", "g.md", "h.md", "i.md",
        ] {
            std::fs::write(notes.join(leaf), "old\n").unwrap();
        }
        std::fs::write(fx.root.path().join("other.md"), "other\n").unwrap();
        std::fs::write(fx.root.path().join("theirs.md"), "theirs\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(fx.root.path().join("theirs.md"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();
        let body = "written\n";
        let path = |leaf: &str| notes.join(leaf);
        let unflushed = answer(&Err(HostedTextError::Unflushed { applied_base: None }));
        let untimed = answer(&Ok(HostedWritten {
            mtime_ns: None,
            applied_base: None,
        }));

        let (no_fault, reached_a) = reported(&fx, "a.md", body, |_| Ok(())).await;
        let timed = answer(&Ok(HostedWritten {
            mtime_ns: Some(fx.mtime_ns("notes/a.md")),
            applied_base: None,
        }));

        let renamed_over = after_publication(folder, "b.md", {
            let (from, to) = (fx.root.path().join("other.md"), path("b.md"));
            move || std::fs::rename(&from, &to)
        });
        let (renamed, reached_b) = reported(&fx, "b.md", body, renamed_over).await;

        let aside = fx.root.path().join("c.aside");
        let put_back = chan_workspace::written_look_hooks::after_look(
            &fx.workspace.root().join("notes/c.md"),
            {
                let (aside, target) = (aside.clone(), path("c.md"));
                move || std::fs::rename(aside, target).unwrap()
            },
        );
        let theirs_at_look = after_publication(folder, "c.md", {
            let (target, aside, theirs) = (path("c.md"), aside, fx.root.path().join("theirs.md"));
            move || {
                std::fs::rename(&target, &aside)?;
                std::fs::rename(&theirs, &target)
            }
        });
        let (swapped, reached_c) = reported(&fx, "c.md", body, theirs_at_look).await;
        drop(put_back);

        // Right after the one look, the folder is swapped for one whose
        // h.md is another file B of its own time: the name holds B, and the
        // written file A, which the look's handle keeps, is left as it was,
        // its change time unmoved, as a rename over A itself would move it.
        // The folder is swapped back once the write answered.
        let (aside, other_folder) = (
            fx.root.path().join("notes.a"),
            fx.root.path().join("notes.b"),
        );
        std::fs::create_dir(&other_folder).unwrap();
        std::fs::write(other_folder.join("h.md"), "late\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(other_folder.join("h.md"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
            .unwrap();
        let swap = chan_workspace::written_look_hooks::after_look(
            &fx.workspace.root().join("notes/h.md"),
            {
                let (notes, aside, other_folder) =
                    (notes.clone(), aside.clone(), other_folder.clone());
                move || {
                    std::fs::rename(&notes, &aside).unwrap();
                    std::fs::rename(&other_folder, &notes).unwrap();
                }
            },
        );
        let (after_look, reached_h) = reported(&fx, "h.md", body, |_| Ok(())).await;
        drop(swap);
        let at_the_name = (
            std::fs::read_to_string(path("h.md")).ok(),
            fx.mtime_ns("notes/h.md"),
        );
        std::fs::rename(&notes, &other_folder).unwrap();
        std::fs::rename(&aside, &notes).unwrap();
        let written_time = fx.mtime_ns("notes/h.md");
        assert!(
            at_the_name.0.as_deref() == Some("late\n") && at_the_name.1 != written_time,
            "fixture: the name held B, of another time than A's, once the write answered: \
             {at_the_name:?}, A's time {written_time}"
        );
        let held_time = answer(&Ok(HostedWritten {
            mtime_ns: Some(written_time),
            applied_base: None,
        }));

        // Between the one look's open of the name and its stat, another file
        // B of its own time is renamed over the name, its folder left in
        // place, the written file A linked at another name first to be read
        // after: the look's handle holds A, so only a stat read by name meets
        // B. The link and the rename move A's change time before the look
        // reads it through the handle, so the check of A against the body
        // still holds.
        let (kept, late) = (fx.root.path().join("i.kept"), fx.root.path().join("i.late"));
        std::fs::write(&late, "late\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&late)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(7_200))
            .unwrap();
        let replace = chan_workspace::written_look_hooks::after_open(
            &fx.workspace.root().join("notes/i.md"),
            {
                let (target, kept, late) = (path("i.md"), kept.clone(), late.clone());
                move || {
                    std::fs::hard_link(&target, &kept).unwrap();
                    std::fs::rename(&late, &target).unwrap();
                }
            },
        );
        let (after_open, reached_i) = reported(&fx, "i.md", body, |_| Ok(())).await;
        drop(replace);
        let opened_file = (std::fs::read_to_string(&kept).ok(), fx.mtime_ns("i.kept"));
        let name_time = fx.mtime_ns("notes/i.md");
        assert!(
            opened_file.0.as_deref() == Some(body) && opened_file.1 != name_time,
            "fixture: A held the body, of another time than B's at the name once the write \
             answered: {opened_file:?}, B's time {name_time}"
        );
        let opened_time = answer(&Ok(HostedWritten {
            mtime_ns: Some(opened_file.1),
            applied_base: None,
        }));

        let in_place = after_publication(folder, "d.md", {
            let target = path("d.md");
            move || {
                rewrite_in_place(&target, b"WRITTEN\n");
                Ok(())
            }
        });
        let (rewritten, reached_d) = reported(&fx, "d.md", body, in_place).await;

        let removed_name = after_publication(folder, "e.md", {
            let target = path("e.md");
            move || std::fs::remove_file(&target)
        });
        let (removed, reached_e) = reported(&fx, "e.md", body, removed_name).await;

        let sync_fault = published_dir_sync_faults::fail_next(&notes).unwrap();
        let (sync_failed, reached_f) = reported(&fx, "f.md", body, |_| Ok(())).await;
        drop(sync_fault);

        let call_fails = move |op: &durability_hooks::Op| match op {
            durability_hooks::Op::Publish { dir, leaf } if *dir == folder && leaf == "g.md" => {
                Err(std::io::Error::other("injected publication failure"))
            }
            _ => Ok(()),
        };
        let (call_failed, reached_g) = reported(&fx, "g.md", body, call_fails).await;

        let read = |leaf: &str| std::fs::read_to_string(path(leaf)).ok();
        assert_eq!(
            [
                ("no fault", no_fault, reached_a, read("a.md")),
                (
                    "renamed over before the look",
                    renamed,
                    reached_b,
                    read("b.md")
                ),
                (
                    "another file at the look, put back after",
                    swapped,
                    reached_c,
                    read("c.md")
                ),
                (
                    "another file at the name after the look",
                    after_look,
                    reached_h,
                    read("h.md")
                ),
                (
                    "another file at the name between the look's open and its stat",
                    after_open,
                    reached_i,
                    read("i.md")
                ),
                (
                    "rewritten in place, its time put back",
                    rewritten,
                    reached_d,
                    read("d.md")
                ),
                (
                    "the name removed before the look",
                    removed,
                    reached_e,
                    read("e.md")
                ),
                (
                    "the folder's sync failed",
                    sync_failed,
                    reached_f,
                    read("f.md")
                ),
                (
                    "the publication call failed",
                    call_failed,
                    reached_g,
                    read("g.md")
                ),
            ],
            [
                ("no fault", timed, true, Some(body.to_owned())),
                (
                    "renamed over before the look",
                    untimed.clone(),
                    true,
                    Some("other\n".to_owned())
                ),
                (
                    "another file at the look, put back after",
                    untimed.clone(),
                    true,
                    Some(body.to_owned())
                ),
                (
                    "another file at the name after the look",
                    held_time,
                    true,
                    Some(body.to_owned())
                ),
                (
                    "another file at the name between the look's open and its stat",
                    opened_time,
                    true,
                    Some("late\n".to_owned())
                ),
                (
                    "rewritten in place, its time put back",
                    untimed,
                    true,
                    Some("WRITTEN\n".to_owned())
                ),
                (
                    "the name removed before the look",
                    unflushed.clone(),
                    true,
                    None
                ),
                (
                    "the folder's sync failed",
                    unflushed,
                    true,
                    Some(body.to_owned())
                ),
                (
                    "the publication call failed",
                    answer(&Err(HostedTextError::Unrecorded)),
                    true,
                    Some("old\n".to_owned())
                ),
            ],
            "each publication: (the answer, the issue point passed with the flag then set, \
             the file)"
        );

        let (mut seen, mut owed) = (Vec::new(), Vec::new());
        for (label, rel, theirs) in [
            ("other text", "new1.md", "theirs\n"),
            ("the write's own text", "new2.md", body),
        ] {
            let (reached_tx, reached) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            crate::path_gate::http::files::create_plan_hold::set(
                fx.workspace.root(),
                rel,
                Box::new(move || {
                    let _ = reached_tx.send(());
                    let _ = released.recv_timeout(BOUND);
                }),
            );
            let writing = tokio::spawn({
                let fx = Arc::clone(&fx);
                async move { fx.write(rel, body, None, None).await }
            });
            tokio::time::timeout(BOUND, reached)
                .await
                .expect("the write is held before its first admission")
                .unwrap();
            fx.put(rel, theirs);
            let mtime = fx.mtime_ns(rel);
            let mut page = Page::attach(&fx, rel, None).await;
            let session = Arc::clone(page.handle.session());
            release.send(()).unwrap();
            let written = tokio::time::timeout(BOUND, writing)
                .await
                .expect("the write ends once let go")
                .unwrap();
            seen.push((
                label,
                answer(&written),
                session.http_read_view().content,
                fx.text(rel),
                page.frames(),
            ));
            let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
                current_mtime_ns: Some(mtime),
            }));
            owed.push((
                label,
                answer(&conflict),
                theirs.to_owned(),
                theirs.to_owned(),
                vec![],
            ));
        }
        assert_eq!(
            seen, owed,
            "a create-only write, another writer's file and a page at its path meanwhile: \
             (the answer, the session's text, the file, the page's frames)"
        );

        let ours = drawing(&["w"]);
        let (mut scenes, mut owed_scenes) = (Vec::new(), Vec::new());
        for (label, rel, theirs) in [
            ("other elements", "new1.excalidraw", drawing(&["t"])),
            ("the write's own scene", "new2.excalidraw", ours.clone()),
        ] {
            let (reached_tx, reached) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            crate::path_gate::http::files::create_plan_hold::set(
                fx.workspace.root(),
                rel,
                Box::new(move || {
                    let _ = reached_tx.send(());
                    let _ = released.recv_timeout(BOUND);
                }),
            );
            let job_ran = Arc::new(AtomicBool::new(false));
            holds::SCENE_JOB.set(fx.root.path(), rel, {
                let job_ran = Arc::clone(&job_ran);
                move || job_ran.store(true, Ordering::SeqCst)
            });
            let writing = tokio::spawn({
                let (fx, ours) = (Arc::clone(&fx), ours.clone());
                async move { fx.write(rel, &ours, None, None).await }
            });
            tokio::time::timeout(BOUND, reached)
                .await
                .expect("the write is held before its first admission")
                .unwrap();
            fx.put(rel, &theirs);
            let mtime = fx.mtime_ns(rel);
            let (scene, mut frames) = canvas(&fx, rel).await;
            let session = Arc::clone(scene.session());
            let before = scene_kept(&fx, &session, rel);
            release.send(()).unwrap();
            let written = tokio::time::timeout(BOUND, writing)
                .await
                .expect("the write ends once let go")
                .unwrap();
            scenes.push((
                label,
                answer(&written),
                job_ran.load(Ordering::SeqCst),
                scene_kept(&fx, &session, rel) == before,
                fx.mtime_ns(rel) == mtime,
                heard(&mut frames),
            ));
            let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
                current_mtime_ns: Some(mtime),
            }));
            owed_scenes.push((label, answer(&conflict), true, true, true, vec![]));
        }
        assert_eq!(
            scenes, owed_scenes,
            "a create-only write, another writer's drawing and a canvas at its path meanwhile: \
             (the answer, the write sent to the drawing's scene job, the scene, its version \
             and the file as they were, the file's time as it was, the canvas's frames)"
        );
    }

    /// A hosted write goes to the disk path where no document session takes
    /// its path: a session another program's removal of its file left
    /// removed, still registered, is evicted and the write lands create-only
    /// with no `$mcp` update sent or recorded, and one whose slot still owes
    /// the store a step is busy, nothing written and the session left
    /// registered; a history retiring with no file at its name is retired
    /// and the write lands create-only, and a file another writer puts at
    /// the name before the commit, or before the admission's own look at the
    /// name, is kept and answered as the write conflict naming its time; a
    /// freeze that admission finds is busy at once, even once it is let go
    /// before the write reads it. A write whose session a close takes at
    /// each of its dispatches, a page attaching again between them, is busy
    /// once they run out, nothing applied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_writes_take_a_removed_session_and_a_gone_history_to_the_disk_path() {
        let fx = Arc::new(fixture());
        a_removed_session_is_evicted_for_the_disk_path(&fx).await;
        an_unsettled_removal_is_busy(&fx).await;
        a_gone_history_is_retired_for_the_disk_path(&fx).await;
        a_gone_history_meets_its_admission(&fx).await;
        sessions_closed_at_every_dispatch_answer_busy(&fx).await;
    }

    /// The text and the time of `rel`'s file, none where no file is there.
    fn file_of(fx: &Fixture, rel: &str) -> (Option<String>, Option<i64>) {
        let text = std::fs::read_to_string(fx.root.path().join(rel)).ok();
        let mtime_ns = fx.workspace.stat(rel).ok().and_then(|stat| stat.mtime_ns);
        (text, mtime_ns)
    }

    /// How many files of the editor-session store hold the `$mcp` author.
    fn mcp_records(fx: &Fixture) -> usize {
        let author = MCP_CLIENT.as_bytes();
        fx.store()
            .values()
            .filter(|bytes| bytes.windows(author.len()).any(|at| at == author))
            .count()
    }

    /// A clean session whose file another program removed, the removal
    /// reconciled so the session is removed and still registered.
    async fn a_removed_session_is_evicted_for_the_disk_path(fx: &Fixture) {
        use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};
        let docs = &fx.state.workspace.docs;
        fx.put("r.md", "one\n");
        let mut page = Page::attach(fx, "r.md", None).await;
        let session = Arc::clone(page.handle.session());
        std::fs::remove_file(fx.root.path().join("r.md")).unwrap();
        let removal = WatchEvent::file(WatchKind::Removed, "r.md", WorkspaceGeneration::default());
        docs.reconcile_event(&fx.workspace, removal).await;
        session.test_backdate_pending_removal();
        docs.reconcile_pending(&fx.workspace).await;
        assert!(
            session.is_removed()
                && docs
                    .get("r.md")
                    .is_some_and(|live| Arc::ptr_eq(&live, &session)),
            "fixture: the session is removed and still registered"
        );
        page.frames();
        let written = fx.write("r.md", "two\n", None, None).await;
        let updates = page
            .frames()
            .iter()
            .filter(|frame| frame["type"] == "updates")
            .count();
        let (text, mtime_ns) = file_of(fx, "r.md");
        let landed = answer(&Ok(HostedWritten {
            mtime_ns,
            applied_base: None,
        }));
        assert_eq!(
            (
                answer(&written),
                text,
                docs.get("r.md").is_none(),
                updates,
                mcp_records(fx)
            ),
            (landed, Some("two\n".to_owned()), true, 0, 0),
            "a removed session: (the answer, the file, the session evicted, the page's updates \
             frames, the store's `$mcp` records)"
        );
    }

    /// A clean session whose file another program removed, the removal
    /// reconciled so the session is removed and still registered, whose slot
    /// still owes the store a step, as a removal whose history's retirement
    /// failed leaves it. Nothing here runs the step that would settle it, so
    /// the disk path's admission cannot evict the session: the write is
    /// busy, nothing written or recorded, and the session stays registered,
    /// its slot as it was.
    async fn an_unsettled_removal_is_busy(fx: &Fixture) {
        use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};
        let docs = &fx.state.workspace.docs;
        fx.put("u.md", "one\n");
        let page = Page::attach(fx, "u.md", None).await;
        let session = Arc::clone(page.handle.session());
        std::fs::remove_file(fx.root.path().join("u.md")).unwrap();
        let removal = WatchEvent::file(WatchKind::Removed, "u.md", WorkspaceGeneration::default());
        docs.reconcile_event(&fx.workspace, removal).await;
        session.test_backdate_pending_removal();
        docs.reconcile_pending(&fx.workspace).await;
        session.test_unsettle_lineage();
        let registered = || {
            docs.get("u.md")
                .is_some_and(|live| Arc::ptr_eq(&live, &session))
        };
        assert!(
            session.is_removed() && registered() && session.test_lineage_unsettled(),
            "fixture: the session is removed, still registered, its lineage unsettled"
        );
        let written = fx.write("u.md", "two\n", None, None).await;
        assert_eq!(
            (
                answer(&written),
                file_of(fx, "u.md").0,
                mcp_records(fx),
                registered(),
                session.test_lineage_unsettled(),
                fx.state.workspace.gate.test_users("u.md"),
                temporaries(fx.root.path()),
            ),
            (busy(), None, 0, true, true, 0, Vec::<String>::new()),
            "an unsettled removal: (the answer, the file, the store's `$mcp` records, the \
             session still registered, its lineage still unsettled, the path's holders and \
             waiters, the temporaries left)"
        );
    }

    /// A history retiring with no file at its name: the write lands
    /// create-only once it is retired; a file another writer puts at the
    /// name while the write is held at its commit's handover is kept.
    async fn a_gone_history_is_retired_for_the_disk_path(fx: &Fixture) {
        let docs = &fx.state.workspace.docs;
        docs.test_retiring("g1.md");
        let written = fx.write("g1.md", "new\n", None, None).await;
        let (text, mtime_ns) = file_of(fx, "g1.md");
        let landed = answer(&Ok(HostedWritten {
            mtime_ns,
            applied_base: None,
        }));

        docs.test_retiring("g2.md");
        crate::path_gate::http::files::commit_handover_hold::set(
            fx.workspace.root(),
            "g2.md",
            Box::new({
                let path = fx.root.path().join("g2.md");
                move || std::fs::write(path, "theirs\n").unwrap()
            }),
        );
        let kept_theirs = fx.write("g2.md", "new\n", None, None).await;
        let (theirs, theirs_mtime_ns) = file_of(fx, "g2.md");
        let conflict = answer(&Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: theirs_mtime_ns,
        })));
        assert_eq!(
            (answer(&written), text, answer(&kept_theirs), theirs),
            (
                landed,
                Some("new\n".to_owned()),
                conflict,
                Some("theirs\n".to_owned())
            ),
            "a gone history: (the answer, the file; with another writer's file at its commit, \
             the answer, the file)"
        );
    }

    /// How many times the next hosted write of `rel` is judged again, at the
    /// hook a classic write is judged again at.
    fn judged_again(fx: &Fixture, rel: &str) -> Arc<AtomicUsize> {
        let judged = Arc::new(AtomicUsize::new(0));
        crate::path_gate::http::files::judged_again_hold::set(
            fx.workspace.root(),
            rel,
            Box::new({
                let judged = Arc::clone(&judged);
                move || {
                    judged.fetch_add(1, Ordering::SeqCst);
                }
            }),
        );
        judged
    }

    /// A history retiring with no file at its name, whose disk-path
    /// admission meets what the look at its history did not: a file another
    /// writer puts at the name before the admission's preparation looks
    /// there is kept, and the write, which creates only there, is the write
    /// conflict, naming the time of the file that look found; a freeze the
    /// preparation finds, let go before the write reads what its admission
    /// answered, is busy at once, nothing written and the write not judged
    /// again.
    async fn a_gone_history_meets_its_admission(fx: &Fixture) {
        use crate::path_gate::doc_sessions::job_holds;
        let docs = &fx.state.workspace.docs;
        let root = fx.workspace.root();

        docs.test_retiring("g3.md");
        job_holds::DESTINATION.set(root, "g3.md", {
            let path = fx.root.path().join("g3.md");
            move || std::fs::write(path, "theirs\n").unwrap()
        });
        let judged_g3 = judged_again(fx, "g3.md");
        let made_meanwhile = fx.write("g3.md", "new\n", None, None).await;

        docs.test_retiring("g4.md");
        let (freeze, steps) = (Arc::new(Mutex::new(None)), Arc::new(AtomicUsize::new(0)));
        job_holds::DESTINATION.set(root, "g4.md", {
            let (docs, freeze, steps) = (Arc::clone(docs), Arc::clone(&freeze), Arc::clone(&steps));
            move || {
                *freeze.lock().unwrap() = Some(docs.freeze());
                steps.fetch_add(1, Ordering::SeqCst);
            }
        });
        job_holds::ADMITTED.set(root, "g4.md", {
            let (freeze, steps) = (Arc::clone(&freeze), Arc::clone(&steps));
            move || {
                if freeze.lock().unwrap().take().is_some() {
                    steps.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let judged_g4 = judged_again(fx, "g4.md");
        let frozen_meanwhile = fx.write("g4.md", "new\n", None, None).await;

        let conflict = answer(&Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: file_of(fx, "g3.md").1,
        })));
        assert_eq!(
            [
                (
                    "a file put at the name before the admission's look",
                    answer(&made_meanwhile),
                    file_of(fx, "g3.md").0,
                    judged_g3.load(Ordering::SeqCst),
                ),
                (
                    "a freeze the admission found, let go before its answer is read",
                    answer(&frozen_meanwhile),
                    file_of(fx, "g4.md").0,
                    judged_g4.load(Ordering::SeqCst),
                ),
            ],
            [
                (
                    "a file put at the name before the admission's look",
                    conflict,
                    Some("theirs\n".to_owned()),
                    0
                ),
                (
                    "a freeze the admission found, let go before its answer is read",
                    busy(),
                    None,
                    0
                ),
            ],
            "a gone history's admission: (the answer, the file, the times judged again)"
        );
        assert_eq!(
            steps.load(Ordering::SeqCst),
            2,
            "fixture: the freeze was taken in the preparation and let go after the admission"
        );
    }

    /// Close the session a pass selects, at the hold between its selection
    /// and its admission, for each pass from this one on.
    fn close_each_selected(
        state: Arc<AppState>,
        root: std::path::PathBuf,
        closed: Arc<AtomicUsize>,
    ) {
        let at = root.clone();
        holds::SELECTED.set(&at, "x.md", move || {
            if let Some(session) = state.workspace.docs.get("x.md") {
                session.test_close();
            }
            if closed.fetch_add(1, Ordering::SeqCst) + 1 < SESSION_WRITE_DISPATCHES {
                close_each_selected(state, root, closed);
            }
        });
    }

    /// Attach a page to `x.md` again where the write is judged again, for
    /// each such point from this one on, keeping each page's handle.
    fn attach_each_time_judged_again(fx: &Arc<Fixture>, pages: Arc<Mutex<Vec<DocAttachHandle>>>) {
        let fx_again = Arc::clone(fx);
        crate::path_gate::http::files::judged_again_hold::set(
            fx.workspace.root(),
            "x.md",
            Box::new(move || {
                let runtime = tokio::runtime::Handle::current();
                let attach = fx_again.state.workspace.docs.attach(
                    &fx_again.workspace,
                    "x.md",
                    "w-again",
                    None,
                );
                let page = tokio::task::block_in_place(|| runtime.block_on(attach)).unwrap();
                let mut kept = pages.lock().unwrap();
                kept.push(page);
                if kept.len() < SESSION_WRITE_DISPATCHES - 1 {
                    drop(kept);
                    attach_each_time_judged_again(&fx_again, Arc::clone(&pages));
                }
            }),
        );
    }

    /// A write whose session a close takes at each of its dispatches, a
    /// page attaching again where it is judged again, runs out of
    /// dispatches and is busy, nothing applied.
    async fn sessions_closed_at_every_dispatch_answer_busy(fx: &Arc<Fixture>) {
        fx.put("x.md", "x\n");
        let first = Page::attach(fx, "x.md", None).await;
        let closed = Arc::new(AtomicUsize::new(0));
        let pages = Arc::new(Mutex::new(Vec::new()));
        close_each_selected(
            Arc::clone(&fx.state),
            fx.root.path().to_path_buf(),
            Arc::clone(&closed),
        );
        attach_each_time_judged_again(fx, Arc::clone(&pages));
        let written = fx.write("x.md", "y\n", None, None).await;
        let attached = pages.lock().unwrap().len();
        drop(first);
        assert_eq!(
            (
                answer(&written),
                closed.load(Ordering::SeqCst),
                attached,
                fx.text("x.md"),
                mcp_records(fx)
            ),
            (
                answer(&Err(HostedTextError::Busy)),
                SESSION_WRITE_DISPATCHES,
                SESSION_WRITE_DISPATCHES - 1,
                "x\n".to_owned(),
                0
            ),
            "a session closed at every dispatch: (the answer, the sessions closed, the pages \
             attached again, the file, the store's `$mcp` records)"
        );
    }

    /// A call's closed answer, as `{:?}` prints it.
    fn closed() -> String {
        format!("{:?}", Err::<(), _>(HostedTextError::Closed))
    }

    /// A read's answer with its page left out, as `{:?}` prints it.
    fn read_answer(read: Result<HostedPage, HostedTextError>) -> String {
        format!("{:?}", read.map(|_| ()))
    }

    /// A read and a write of a tenant whose state is gone: each closed,
    /// before anything of the workspace is looked at.
    async fn calls_of_a_gone_state() -> Arm {
        let Fixture {
            _cfg,
            root,
            state,
            workspace,
            adapter,
        } = fixture();
        std::fs::write(root.path().join("a.md"), "kept\n").unwrap();
        let file = || {
            let text = std::fs::read_to_string(root.path().join("a.md")).ok();
            (
                text,
                workspace.stat("a.md").ok().and_then(|stat| stat.mtime_ns),
            )
        };
        let kept = file();
        let alone = Arc::strong_count(&state) == 1;
        drop(state);
        let cancel = || Arc::new(AtomicBool::new(false));
        let read = adapter.read("a.md".to_owned(), 0, None, cancel()).await;
        let written = adapter
            .write("a.md".to_owned(), "new\n".to_owned(), None, None, cancel())
            .await;
        arm(
            "a gone state",
            (
                alone,
                read_answer(read),
                answer(&written),
                file(),
                holds::cold_reads(root.path(), "a.md"),
                crate::path_gate::doc_sessions::job_holds::inventories(workspace.root()),
            ),
            (true, closed(), closed(), kept, 0, 0),
        )
    }

    /// A read and a write while a reset or an import would hold the
    /// tenant's workspace cell: each busy at once, before any admission of
    /// the gate or any look at the workspace.
    async fn calls_while_the_cell_is_held() -> Arm {
        let fx = fixture();
        fx.put("a.md", "kept\n");
        let kept = file_of(&fx, "a.md");
        let cell = fx.state.workspace.cell.write().await;
        let read = fx.read("a.md", 0).await;
        let written = fx.write("a.md", "new\n", None, None).await;
        drop(cell);
        arm(
            "a held cell",
            (
                read_answer(read),
                answer(&written),
                file_of(&fx, "a.md"),
                fx.cold_reads("a.md"),
                crate::path_gate::doc_sessions::job_holds::inventories(fx.workspace.root()),
                fx.state.workspace.gate.test_attempts(),
            ),
            (busy(), busy(), kept, 0, 0, 0),
        )
    }

    /// A read and a write while the gate is closed, as a reset's or an
    /// import's root fence closes it: each busy at once, before the history
    /// index is inventoried, the read reading no file, the write writing
    /// none and leaving nothing in the folder or the store, and nothing
    /// holding the path.
    async fn calls_through_a_closed_gate() -> Arm {
        let fx = fixture();
        fx.put("a.md", "kept\n");
        let (kept, store) = (file_of(&fx, "a.md"), fx.store());
        fx.state.workspace.gate.test_close();
        let read = fx.read("a.md", 0).await;
        let written = fx.write("a.md", "new\n", None, None).await;
        arm(
            "a closed gate",
            (
                read_answer(read),
                answer(&written),
                file_of(&fx, "a.md"),
                fx.cold_reads("a.md"),
                crate::path_gate::doc_sessions::job_holds::inventories(fx.workspace.root()),
                fx.store() == store,
                temporaries(fx.root.path()),
                fx.state.workspace.gate.test_users("a.md"),
            ),
            (busy(), busy(), kept, 0, 0, true, vec![], 0),
        )
    }

    /// A read and a write while the gate is closed of a path whose folder on
    /// the way is a file: each busy, as every call through a closed gate is,
    /// never the failure a look at that path would answer, since no look is
    /// made.
    async fn calls_through_a_closed_gate_past_a_file() -> Arm {
        let fx = fixture();
        fx.put("f", "a file\n");
        let kept = file_of(&fx, "f");
        fx.state.workspace.gate.test_close();
        let read = fx.read("f/a.md", 0).await;
        let written = fx.write("f/a.md", "new\n", None, None).await;
        arm(
            "a closed gate, a file on the way",
            (
                read_answer(read),
                answer(&written),
                file_of(&fx, "f"),
                crate::path_gate::doc_sessions::job_holds::inventories(fx.workspace.root()),
            ),
            (busy(), busy(), kept, 0),
        )
    }

    /// A write whose session a close takes once the write's lookup selected
    /// it: judged again, at the hook a classic write is judged again at, it
    /// finds no session and no stored history, and lands on the disk path,
    /// answered with its written file's time and no base, with no `$mcp`
    /// update sent or recorded.
    async fn a_session_closed_after_its_lookup() -> Arm {
        let fx = Arc::new(fixture());
        fx.put("x.md", "x\n");
        let mut page = Page::attach(&fx, "x.md", None).await;
        let session = Arc::clone(page.handle.session());
        holds::SELECTED.set(fx.root.path(), "x.md", move || session.test_close());
        let judged = Arc::new(AtomicUsize::new(0));
        crate::path_gate::http::files::judged_again_hold::set(
            fx.workspace.root(),
            "x.md",
            Box::new({
                let judged = Arc::clone(&judged);
                move || {
                    judged.fetch_add(1, Ordering::SeqCst);
                }
            }),
        );
        let written = fx.write("x.md", "y\n", None, None).await;
        let (text, mtime_ns) = file_of(&fx, "x.md");
        let landed = answer(&Ok(HostedWritten {
            mtime_ns,
            applied_base: None,
        }));
        let updates = page
            .frames()
            .iter()
            .filter(|frame| frame["type"] == "updates")
            .count();
        arm(
            "a session a close took after its lookup",
            (
                answer(&written),
                judged.load(Ordering::SeqCst),
                text,
                updates,
                mcp_records(&fx),
            ),
            (landed, 1, Some("y\n".to_owned()), 0, 0),
        )
    }

    /// A hosted call answers by the tenant's state: closed where the
    /// tenant's state is gone and busy where its workspace cell is held or
    /// the gate is closed, none of them reaching the history index or the
    /// file, the gate admitting nothing; busy through a closed gate also
    /// where a look at the path would fail. A write whose session a close
    /// takes after its lookup is judged again and lands on the disk path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_calls_answer_closed_and_busy_by_state() {
        let arms = vec![
            calls_of_a_gone_state().await,
            calls_while_the_cell_is_held().await,
            calls_through_a_closed_gate().await,
            calls_through_a_closed_gate_past_a_file().await,
            a_session_closed_after_its_lookup().await,
        ];
        let (seen, owed): (Vec<_>, Vec<_>) = arms.into_iter().unzip();
        assert_eq!(
            seen, owed,
            "each arm: (a gone state, a held cell) the read's and the write's answers, the \
             file, the cold reads, the inventories begun, and for a held cell the gate's \
             attempts; (a closed gate) the answers, the file, the cold reads, the inventories \
             begun, the store as it was, the temporaries left, the path's holders and \
             waiters; (a closed gate, a file on the way) the answers, the file on the way, \
             the inventories begun; (a session closed after its lookup) the answer, the times \
             judged again, the file, the page's updates frames, the store's `$mcp` records"
        );
    }

    /// A base no history holds: the key's, and nothing else of a session's.
    fn unlinked(rel: &str) -> HostedBase {
        base(rel, "0".repeat(32), 0, None)
    }

    /// An element of a drawing, as a canvas sends one.
    fn element(id: &str, version: u64, nonce: u64, index: &str) -> Value {
        json!({
            "id": id,
            "type": "rectangle",
            "version": version,
            "versionNonce": nonce,
            "index": index,
            "isDeleted": false,
        })
    }

    /// A drawing's file of `elements`.
    fn scene_of(elements: &[Value]) -> String {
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

    /// The ids of the elements a drawing's text holds, the deleted ones left
    /// out.
    fn drawn(text: &str) -> Vec<String> {
        let scene: Value = serde_json::from_str(text).unwrap();
        scene["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|element| element["isDeleted"] != json!(true))
            .map(|element| element["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The strings `items` names, as a test compares ids and frame types.
    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    /// A canvas attached to the drawing at `rel`, its first frames taken.
    async fn canvas(fx: &Fixture, rel: &str) -> (SceneAttachHandle, UnboundedReceiver<String>) {
        let mut handle = fx
            .state
            .workspace
            .scenes
            .attach(&fx.workspace, rel, "w")
            .await
            .unwrap();
        let mut frames = handle.take_frames();
        heard(&mut frames);
        (handle, frames)
    }

    /// The types of the frames `frames` holds now.
    fn heard(frames: &mut UnboundedReceiver<String>) -> Vec<String> {
        std::iter::from_fn(|| frames.try_recv().ok())
            .map(|frame| {
                let frame: Value = serde_json::from_str(&frame).unwrap();
                frame["type"].as_str().unwrap_or_default().to_owned()
            })
            .collect()
    }

    /// The types of `frames`.
    fn types_of(frames: &[Value]) -> Vec<String> {
        frames
            .iter()
            .map(|frame| frame["type"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// A drawing session's version and scene, and its file's text.
    fn scene_kept(fx: &Fixture, session: &SceneSession, rel: &str) -> (u64, String, String) {
        let view = session.http_read_view();
        (view.authority_version, view.content, fx.text(rel))
    }

    /// The names of the write temporaries in `dir`.
    fn temporaries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter(|name| chan_workspace::fs_ops::is_atomic_write_temp_name(name))
            .collect()
    }

    /// A base names the history of a document session, which neither a
    /// live drawing nor a cold file with no history holds: a write naming
    /// one beside the time each holds is stale with no base to name, before
    /// anything is issued, the scene, its version, the file and the
    /// canvas's frames as they were. Without a base the cold write lands on
    /// the disk path, answered with its written file's time and no base. To
    /// a missing path it creates only: a file another writer puts at the
    /// name while the write is held at its commit's handover is kept, and
    /// the write is the write conflict naming that file's time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_write_refuses_a_base_without_lineage_before_issue() {
        let fx = fixture();
        let stale = answer(&Err(HostedTextError::Stale { current_base: None }));

        fx.put("g.excalidraw", &drawing(&["x"]));
        let (scene, mut frames) = canvas(&fx, "g.excalidraw").await;
        let session = Arc::clone(scene.session());
        let before = scene_kept(&fx, &session, "g.excalidraw");
        let written = fx
            .write(
                "g.excalidraw",
                &drawing(&["x", "y"]),
                Some(unlinked("g.excalidraw")),
                session.token(),
            )
            .await;
        let drawing_arm = (
            answer(&written),
            scene_kept(&fx, &session, "g.excalidraw") == before,
            heard(&mut frames),
        );

        fx.put("c.md", "cold\n");
        let mtime = fx.mtime_ns("c.md");
        let written = fx
            .write("c.md", "new\n", Some(unlinked("c.md")), Some(mtime))
            .await;
        let cold_arm = (
            answer(&written),
            fx.text("c.md"),
            fx.mtime_ns("c.md") == mtime,
        );
        let written = fx.write("c.md", "new\n", None, Some(mtime)).await;
        let timed = answer(&Ok(HostedWritten {
            mtime_ns: Some(fx.mtime_ns("c.md")),
            applied_base: None,
        }));
        let landed_arm = (answer(&written), fx.text("c.md"));

        crate::path_gate::http::files::commit_handover_hold::set(
            fx.workspace.root(),
            "n.md",
            Box::new({
                let path = fx.root.path().join("n.md");
                move || std::fs::write(path, "theirs\n").unwrap()
            }),
        );
        let written = fx.write("n.md", "new\n", None, None).await;
        let (theirs, theirs_mtime_ns) = file_of(&fx, "n.md");
        let conflict = answer(&Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: theirs_mtime_ns,
        })));
        assert_eq!(
            (
                drawing_arm,
                cold_arm,
                landed_arm,
                (answer(&written), theirs)
            ),
            (
                (stale.clone(), true, vec![]),
                (stale, "cold\n".to_owned(), true),
                (timed, "new\n".to_owned()),
                (conflict, Some("theirs\n".to_owned())),
            ),
            "(a drawing given a base: the answer, scene and file as they were, the canvas's \
             frames), (a cold file given a base: the answer, the file, its time as it was), \
             (the cold file given its time alone: the answer, the file), (a missing path \
             another writer's file reaches before the commit: the answer, the file)"
        );
    }

    /// A claim of a document session's head, which a move's link rewrite
    /// makes and no hosted call does, names a lineage a drawing cannot hold:
    /// given to a live drawing's write, run as a hosted call runs, it is
    /// stale with no base to name, refused before anything is admitted or
    /// taken: the scene, its version and the file as they were, the canvas
    /// hearing nothing, and nothing held of the drawing's key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_rewrite_claim_on_a_drawing_is_refused_before_anything_is_taken() {
        let fx = fixture();
        fx.put("g.excalidraw", &drawing(&["x"]));
        let (scene, mut frames) = canvas(&fx, "g.excalidraw").await;
        let session = Arc::clone(scene.session());
        let before = scene_kept(&fx, &session, "g.excalidraw");
        let claims = crate::self_writes::AuthorClaims::Links {
            epoch: "0123456789abcdef0123456789abcdef".into(),
            version: before.0,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let body = drawing(&["x", "y"]);
        let written: Result<Option<HostedWritten>, HostedTextError> =
            crate::path_gate::top_level(async {
                let call = fx.write_call("g.excalidraw");
                call.drawing_write(&fx.workspace, &session, &body, Some(&claims), &cancel)
                    .await
            })
            .await;
        let stale: Result<Option<HostedWritten>, HostedTextError> =
            Err(HostedTextError::Stale { current_base: None });
        assert_eq!(
            (
                format!("{written:?}"),
                scene_kept(&fx, &session, "g.excalidraw") == before,
                heard(&mut frames),
                fx.state.workspace.gate.test_users("g.excalidraw"),
            ),
            (format!("{stale:?}"), true, vec![], 0),
            "(the answer, the scene, its version and the file as they were, the canvas's \
             frames, the holders and waiters of the drawing's key)"
        );
    }

    /// What a hosted write reports where it did not end written: a document
    /// write whose forced flush fails is unflushed with the base it was
    /// accepted at, the session holding its text over the file; a drawing's,
    /// on Unix with its folder read-only, is unflushed with no base, the
    /// scene holding the body over the file; a write whose session's record
    /// slot a page's push holds past the write's deadline is busy, nothing
    /// applied; and one whose step's append to the store fails is
    /// unrecorded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_write_reports_unflushed_and_unrecorded() {
        let fx = Arc::new(fixture());
        a_document_flush_that_fails_is_unflushed(&fx).await;
        #[cfg(unix)]
        a_drawing_flush_that_fails_is_unflushed(&fx).await;
        a_slot_held_past_the_deadline_is_busy(&fx).await;
        a_failed_append_is_unrecorded(&fx).await;
    }

    /// A document's forced flush that fails after the write was accepted:
    /// the fault puts a folder at the file's name, which the flush cannot
    /// replace.
    async fn a_document_flush_that_fails_is_unflushed(fx: &Fixture) {
        fx.put("u.md", "one\n");
        let page = Page::attach(fx, "u.md", None).await;
        let session = Arc::clone(page.handle.session());
        let read = fx.base("u.md").await;
        session.test_fail_after_preflight();
        let written = fx.write("u.md", "ONE\n", Some(read.clone()), None).await;
        let unflushed = Err(HostedTextError::Unflushed {
            applied_base: Some(HostedBase {
                version: read.version + 1,
                ..read
            }),
        });
        assert_eq!(
            (
                answer(&written),
                session.http_read_view().content,
                file_of(fx, "u.md").0
            ),
            (answer(&unflushed), "ONE\n".to_owned(), None),
            "a document's failed flush: (the answer, the head, the text at the file's name)"
        );
    }

    /// A drawing's forced flush that fails after the scene took the body:
    /// the folder is read-only, which the flush's preflight refuses.
    #[cfg(unix)]
    async fn a_drawing_flush_that_fails_is_unflushed(fx: &Fixture) {
        use std::os::unix::fs::PermissionsExt;
        fx.put("u.excalidraw", &drawing(&["x"]));
        let (scene, _frames) = canvas(fx, "u.excalidraw").await;
        let file = fx.text("u.excalidraw");
        let permissions = std::fs::metadata(fx.root.path()).unwrap().permissions();
        std::fs::set_permissions(fx.root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let written = fx
            .write("u.excalidraw", &drawing(&["x", "y"]), None, None)
            .await;
        std::fs::set_permissions(fx.root.path(), permissions).unwrap();
        assert_eq!(
            (
                answer(&written),
                drawn(&scene.session().http_read_view().content),
                fx.text("u.excalidraw") == file
            ),
            (
                answer(&Err(HostedTextError::Unflushed { applied_base: None })),
                owned(&["x", "y"]),
                true
            ),
            "a drawing's failed flush: (the answer, the scene's elements, the file as it was)"
        );
    }

    /// How many `$mcp` updates `frames` carry.
    fn mcp_updates(frames: &[Value]) -> usize {
        frames
            .iter()
            .filter(|frame| frame["type"] == "updates")
            .flat_map(|frame| frame["updates"].as_array().cloned().unwrap_or_default())
            .filter(|update| update["clientID"] == MCP_CLIENT)
            .count()
    }

    /// A write that waits for its session's record slot, which a page's
    /// push holds at its commit, past the write's deadline, shortened for
    /// the test: busy, nothing applied, recorded or sent.
    async fn a_slot_held_past_the_deadline_is_busy(fx: &Arc<Fixture>) {
        fx.put("s.md", "one\n");
        let mut page = Page::attach(fx, "s.md", None).await;
        let session = Arc::clone(page.handle.session());
        let read = fx.base("s.md").await;
        let (entered, at_commit) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_push_commit(RecordGate {
            entered,
            release: released,
        });
        let pushing = tokio::spawn({
            let fx = Arc::clone(fx);
            async move {
                page.push(&fx, 0, 3, 4, "!").await;
                page
            }
        });
        tokio::time::timeout(BOUND, at_commit)
            .await
            .expect("the push reaches its commit")
            .expect("the push is held at its commit");
        let docs = &fx.state.workspace.docs;
        let length = docs.write_deadline_length();
        let records = mcp_records(fx);
        docs.test_set_push_deadline(Duration::from_millis(50));
        let written = fx.write("s.md", "ONE\n", Some(read), None).await;
        docs.test_set_push_deadline(length);
        release.send(()).expect("the push waits at its commit");
        let mut page = tokio::time::timeout(BOUND, pushing)
            .await
            .expect("the push ends once let go")
            .unwrap();
        assert_eq!(
            (
                answer(&written),
                session.http_read_view().content,
                mcp_records(fx) == records,
                mcp_updates(&page.frames())
            ),
            (
                answer(&Err(HostedTextError::Busy)),
                "one!\n".to_owned(),
                true,
                0
            ),
            "a slot held past the write's deadline: (the answer, the head, the store's `$mcp` \
             records as they were, the page's `$mcp` updates)"
        );
    }

    /// A write whose step's append to the session's journal fails once the
    /// step was issued: a page's two pushes first record the session and
    /// start its journal, so the write's step is an append to it.
    async fn a_failed_append_is_unrecorded(fx: &Fixture) {
        use chan_workspace::sidecar_store::stages::{observe, Stage};
        fx.put("f.md", "one\n");
        let mut page = Page::attach(fx, "f.md", None).await;
        page.push(fx, 0, 3, 4, "!").await;
        page.push(fx, 1, 4, 5, "?").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        let read = fx.base("f.md").await;
        let store = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
        let fired = Arc::new(AtomicUsize::new(0));
        let failing = observe({
            let fired = Arc::clone(&fired);
            move |at, named, stage| {
                if at == store.as_path()
                    && named == "v1/documents/f.md.journal"
                    && stage == Stage::AppendSync
                {
                    fired.fetch_add(1, Ordering::SeqCst);
                    return Err(std::io::Error::other("injected append failure"));
                }
                Ok(())
            }
        });
        let written = fx.write("f.md", "ONE\n", Some(read), None).await;
        drop(failing);
        assert_eq!(
            (
                answer(&written),
                fired.load(Ordering::SeqCst),
                session.http_read_view().content
            ),
            (
                answer(&Err(HostedTextError::Unrecorded)),
                1,
                "one!?\n".to_owned()
            ),
            "a failed append: (the answer, the faults reached, the head)"
        );
    }

    /// A hosted write of `content` over `rel` naming `base`, run as a task
    /// of its own with a cancel flag of its own: the flag, and the task,
    /// whose abort drops the call.
    fn spawn_write(
        fx: &Arc<Fixture>,
        rel: &str,
        content: &str,
        base: Option<HostedBase>,
    ) -> (
        Arc<AtomicBool>,
        JoinHandle<Result<HostedWritten, HostedTextError>>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let writing = tokio::spawn({
            let (fx, rel, content) = (Arc::clone(fx), rel.to_owned(), content.to_owned());
            let cancel = Arc::clone(&cancel);
            async move { fx.adapter.write(rel, content, base, None, cancel).await }
        });
        (cancel, writing)
    }

    /// Once the write `writing` is parked at the hold `reached` tells of,
    /// set its call's flag `cancel`, as a dropped request sets it, and drop
    /// the call: none and whether the call was still waiting then, or what
    /// the write answered where it ended before it parked.
    async fn cancel_parked(
        reached: tokio::sync::oneshot::Receiver<()>,
        mut writing: JoinHandle<Result<HostedWritten, HostedTextError>>,
        cancel: &AtomicBool,
    ) -> (Option<String>, bool) {
        let ended = tokio::time::timeout(BOUND, async {
            tokio::select! {
                at = reached => {
                    at.expect("the hold tells the write reached it");
                    None
                }
                ended = &mut writing => Some(answer(&ended.unwrap())),
            }
        })
        .await
        .expect("the write parks at its hold or ends");
        if ended.is_some() {
            return (ended, false);
        }
        cancel.store(true, Ordering::SeqCst);
        writing.abort();
        let waiting = writing.await.is_err_and(|error| error.is_cancelled());
        (None, waiting)
    }

    /// Tell `ended` when the task of the next hosted write of `rel` ends.
    fn on_end(fx: &Fixture, rel: &str) -> tokio::sync::oneshot::Receiver<()> {
        let (end, ended) = tokio::sync::oneshot::channel();
        holds::ENDED.set(fx.root.path(), rel, move || {
            let _ = end.send(());
        });
        ended
    }

    /// How many holders and waiters `rel`'s key has once the write's task
    /// `ended` tells of has ended.
    async fn users_once_ended(
        fx: &Fixture,
        rel: &str,
        ended: tokio::sync::oneshot::Receiver<()>,
    ) -> usize {
        tokio::time::timeout(BOUND, ended)
            .await
            .expect("the write's task ends")
            .expect("the write's task tells its end");
        fx.state.workspace.gate.test_users(rel)
    }

    /// How many holders and waiters `rel`'s key has once the write that
    /// held it let it go.
    async fn let_go(fx: &Fixture, rel: &str) -> usize {
        let key = tokio::time::timeout(BOUND, fx.state.workspace.gate.test_hold_key(rel))
            .await
            .expect("the write lets its path go");
        drop(key);
        fx.state.workspace.gate.test_users(rel)
    }

    /// A step for a hold on the blocking pool that tells the test it runs
    /// and waits for the test's release.
    fn held_step() -> (
        Box<dyn FnOnce() + Send>,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let step = Box::new(move || {
            let _ = reached_tx.send(());
            let _ = released.recv_timeout(BOUND);
        });
        (step, reached, release)
    }

    /// One arm of a write parked at its issue point: where it parked, whether
    /// its call was still waiting when dropped, its path's holders and
    /// waiters once its task ended, whether what it writes to is as it was,
    /// and what it left behind (the frames a page heard, or the write
    /// temporaries in the file's folder).
    type Parked = (&'static str, Option<String>, bool, usize, bool, Vec<String>);

    /// A cold file's write parked at the hold `hold` sets, its call's flag
    /// set there, the call dropped and then let go, as an arm of
    /// [`Parked`]. Its path is read once the write has ended, its commit job
    /// included, which can outlast the write's task where the call stopped
    /// waiting for that job at its deadline.
    async fn cold_parked(
        fx: &Arc<Fixture>,
        label: &'static str,
        rel: &str,
        hold: fn(&Path, &str, Box<dyn FnOnce() + Send>),
    ) -> Parked {
        fx.put(rel, "cold\n");
        let before = (fx.text(rel), fx.mtime_ns(rel));
        let (step, reached, release) = held_step();
        hold(fx.workspace.root(), rel, step);
        let ended = on_end(fx, rel);
        let write_end = on_write_end(fx, rel);
        let (cancel, writing) = spawn_write(fx, rel, "new\n", None);
        let (at, waiting) = cancel_parked(reached, writing, &cancel).await;
        let _ = release.send(());
        tokio::time::timeout(BOUND, write_end)
            .await
            .expect("the write ends")
            .expect("the write tells its end");
        let users = users_once_ended(fx, rel, ended).await;
        let unchanged = (fx.text(rel), fx.mtime_ns(rel)) == before;
        (
            label,
            at,
            waiting,
            users,
            unchanged,
            temporaries(fx.root.path()),
        )
    }

    /// A hosted write parked at its issue point, its call's flag set there,
    /// the call dropped and then let go, issues nothing and lets its path go:
    /// a document's, held with its step ready under the slot, leaves the
    /// session's version, its record, the file and the page's frames as they
    /// were, and the slot free for the page's next push; a drawing's, held
    /// before its scene job, leaves the scene, its version, the file and the
    /// canvas's frames, its task answering cancelled whatever the time, since
    /// its job reads the flag before the deadline; a cold file's, held at its
    /// commit's handover or in its commit job before the issue point reads
    /// the flag, leaves the file and no write temporary.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_hosted_write_before_issue_applies_nothing() {
        let fx = Arc::new(fixture());
        let mut seen: Vec<Parked> = Vec::new();

        fx.put("a.md", "one\n");
        let mut page = Page::attach(&fx, "a.md", None).await;
        let session = Arc::clone(page.handle.session());
        let read = fx.base("a.md").await;
        let before = kept(&fx, &session, "a.md");
        let (entered, at_issue) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_write_before_issue(RecordGate {
            entered,
            release: released,
        });
        let ended = on_end(&fx, "a.md");
        let (cancel, writing) = spawn_write(&fx, "a.md", "ONE\n", Some(read));
        let (at, waiting) = cancel_parked(at_issue, writing, &cancel).await;
        let _ = release.send(());
        let users = users_once_ended(&fx, "a.md", ended).await;
        let unchanged = kept(&fx, &session, "a.md") == before;
        seen.push((
            "a document",
            at,
            waiting,
            users,
            unchanged,
            types_of(&page.frames()),
        ));
        page.push(&fx, 0, 3, 4, "!").await;

        fx.put("g.excalidraw", &drawing(&["x"]));
        let (scene, mut frames) = canvas(&fx, "g.excalidraw").await;
        let session = Arc::clone(scene.session());
        let before = scene_kept(&fx, &session, "g.excalidraw");
        let (step, reached, release) = held_step();
        holds::SCENE_JOB.set(fx.root.path(), "g.excalidraw", step);
        let ended = on_end(&fx, "g.excalidraw");
        let (cancel, writing) = spawn_write(&fx, "g.excalidraw", &drawing(&["x", "y"]), None);
        let (at, waiting) = cancel_parked(reached, writing, &cancel).await;
        let _ = release.send(());
        let users = users_once_ended(&fx, "g.excalidraw", ended).await;
        let unchanged = scene_kept(&fx, &session, "g.excalidraw") == before;
        let drawing_answered = holds::answered(fx.root.path(), "g.excalidraw");
        seen.push((
            "a drawing",
            at,
            waiting,
            users,
            unchanged,
            heard(&mut frames),
        ));

        let label = "a cold file at its commit's handover";
        let hold = crate::path_gate::http::files::commit_handover_hold::set;
        seen.push(cold_parked(&fx, label, "h.md", hold).await);
        let label = "a cold file in its commit job";
        let hold = crate::path_gate::http::files::issue_point_hold::set_before;
        seen.push(cold_parked(&fx, label, "i.md", hold).await);

        let owed: Vec<Parked> = seen
            .iter()
            .map(|(label, ..)| (*label, None, true, 0, true, vec![]))
            .collect();
        let cancelled = answer(&Err(HostedTextError::Cancelled));
        assert_eq!(
            (seen, drawing_answered),
            (owed, Some(cancelled)),
            "a write cancelled at its issue point: (where it parked, its call still waiting \
             when dropped, the path's holders and waiters once its task ended, what it writes \
             to as it was, the frames heard or the temporaries left), and what the drawing's \
             task answered"
        );
    }

    /// A hosted write whose call is dropped once its issue point passed,
    /// its flag set as a dropped request sets it, lands and lets its path
    /// go: a document's, held at its commit with its step done, is one
    /// `$mcp` update to the page, flushed to the file; a cold file's, held in
    /// its commit job right after its issue point, writes its bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_hosted_write_after_issue_lands() {
        let fx = Arc::new(fixture());
        fx.put("l.md", "one\n");
        let mut page = Page::attach(&fx, "l.md", None).await;
        let session = Arc::clone(page.handle.session());
        let read = fx.base("l.md").await;
        let (entered, at_commit) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_push_commit(RecordGate {
            entered,
            release: released,
        });
        let (cancel, writing) = spawn_write(&fx, "l.md", "ONE\n", Some(read));
        let (at, waiting) = cancel_parked(at_commit, writing, &cancel).await;
        let _ = release.send(());
        let users = let_go(&fx, "l.md").await;
        assert_eq!(
            (at, waiting, users, kinds(&page.frames()), fx.text("l.md")),
            (
                None,
                true,
                0,
                vec![frame("updates", 0, &[(MCP_CLIENT, false)]), flushed()],
                "ONE\n".to_owned()
            ),
            "a document's write dropped at its commit: (where it parked, its call still \
             waiting when dropped, the path's holders and waiters once let go, the page's \
             frames, the file)"
        );

        fx.put("k.md", "cold\n");
        let (step, reached, release) = held_step();
        crate::path_gate::http::files::issue_point_hold::set(fx.workspace.root(), "k.md", step);
        let (cancel, writing) = spawn_write(&fx, "k.md", "new\n", None);
        let (at, waiting) = cancel_parked(reached, writing, &cancel).await;
        let _ = release.send(());
        let users = let_go(&fx, "k.md").await;
        assert_eq!(
            (at, waiting, users, fx.text("k.md")),
            (None, true, 0, "new\n".to_owned()),
            "a cold write dropped past its issue point: (where it parked, its call still \
             waiting when dropped, the path's holders and waiters once let go, the file)"
        );
    }

    /// How long past its deadline a hosted call held past it may take to
    /// answer. A wait the deadline does not end answers only once the test
    /// lets its hold go, after this. Wide for a loaded host, and still well
    /// inside [`BOUND`], how long a held step waits for its release, so the
    /// hold is held whenever the call answers within it.
    const PAST_DEADLINE: Duration = Duration::from_secs(4);

    /// An arm of the waits a hosted call binds and bounds: its label and
    /// what it came to, beside its label and what it owes, each as `{:?}`
    /// prints it.
    type Arm = ((&'static str, String), (&'static str, String));

    fn arm<T: std::fmt::Debug>(label: &'static str, seen: T, owed: T) -> Arm {
        ((label, format!("{seen:?}")), (label, format!("{owed:?}")))
    }

    /// A call's busy answer, as `{:?}` prints it.
    fn busy() -> String {
        format!("{:?}", Err::<(), _>(HostedTextError::Busy))
    }

    /// What a call run as a task of its own answered, as `{:?}` prints it,
    /// or that its task did not return.
    fn ended<T: std::fmt::Debug>(ended: Result<T, tokio::task::JoinError>) -> String {
        match ended {
            Ok(answered) => format!("{answered:?}"),
            Err(error) => format!("the call's task did not return: {error}"),
        }
    }

    /// What the call `calling`, started at `start`, answered by its deadline
    /// and [`PAST_DEADLINE`] past it, as `{:?}` prints it, or none where it
    /// had not answered by then, with the call still waiting. How long after
    /// its start its wait ended is printed, for a run that reads it.
    async fn by_deadline<T: std::fmt::Debug>(
        label: &str,
        start: tokio::time::Instant,
        mut calling: JoinHandle<Result<T, HostedTextError>>,
    ) -> (
        Option<String>,
        Option<JoinHandle<Result<T, HostedTextError>>>,
    ) {
        let by = start + HOSTED_ISSUE_WAIT + PAST_DEADLINE;
        let answered = tokio::time::timeout_at(by, &mut calling).await.ok();
        eprintln!(
            "held past its deadline, {label}: the call's wait ended {:?} after its start",
            start.elapsed()
        );
        match answered {
            Some(answered) => (Some(ended(answered)), None),
            None => (None, Some(calling)),
        }
    }

    /// Whether a call [`by_deadline`] left waiting ended within the test's
    /// bound, or had ended already.
    async fn to_its_end<T>(calling: Option<JoinHandle<T>>) -> bool {
        match calling {
            Some(calling) => tokio::time::timeout(BOUND, calling).await.is_ok(),
            None => true,
        }
    }

    /// A hosted read of `rel` from its start, run as a task of its own.
    fn spawn_read(fx: &Arc<Fixture>, rel: &str) -> JoinHandle<Result<HostedPage, HostedTextError>> {
        let (fx, rel) = (Arc::clone(fx), rel.to_owned());
        tokio::spawn(async move { fx.read(&rel, 0).await })
    }

    /// A read and a write parked after their snapshot of the cell, before
    /// they first use its workspace, while a reset (or an import) of the
    /// workspace runs to its end, its drain of the old workspace included:
    /// a parked call holds the workspace weak, so the swap is not held up
    /// by it. Let go, each is busy, and neither file is changed.
    async fn calls_parked_through_a_swap(import: bool) -> Arm {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let label = if import { "an import" } else { "a reset" };
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        std::fs::write(root.path().join("r.md"), "read\n").unwrap();
        std::fs::write(root.path().join("w.md"), "write\n").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        ));
        let adapter = Arc::new(HostedAdapter::test_new(Arc::downgrade(&state)));
        let archive_dir = TempDir::new().unwrap();
        let archive = import.then(|| {
            let path = archive_dir.path().join("metadata.tar.zst");
            let options = chan_workspace::MetadataExportOptions {
                chan_version: "test".into(),
            };
            state
                .workspace
                .library
                .export_metadata_archive(&state.workspace.root, &path, options)
                .unwrap();
            std::fs::read(path).unwrap()
        });
        let (read_step, read_at, read_release) = held_step();
        let (write_step, write_at, write_release) = held_step();
        holds::SNAPSHOT.set(&state.workspace.root, "r.md", read_step);
        holds::SNAPSHOT.set(&state.workspace.root, "w.md", write_step);
        let reading = tokio::spawn({
            let adapter = Arc::clone(&adapter);
            let cancel = Arc::new(AtomicBool::new(false));
            async move { adapter.read("r.md".to_owned(), 0, None, cancel).await }
        });
        let writing = tokio::spawn({
            let adapter = Arc::clone(&adapter);
            let cancel = Arc::new(AtomicBool::new(false));
            async move {
                let (rel, body) = ("w.md".to_owned(), "new\n".to_owned());
                adapter.write(rel, body, None, None, cancel).await
            }
        });
        let parked = tokio::time::timeout(BOUND, async {
            read_at.await.is_ok() && write_at.await.is_ok()
        })
        .await
        .unwrap_or(false);
        let request = match &archive {
            Some(archive) => {
                let mut body = b"--import\r\nContent-Disposition: form-data; name=\"rescan\"\r\n\r\nfalse\r\n--import\r\nContent-Disposition: form-data; name=\"file\"; filename=\"metadata.tar.zst\"\r\n\r\n".to_vec();
                body.extend_from_slice(archive);
                body.extend_from_slice(b"\r\n--import--\r\n");
                Request::post("/import")
                    .header("content-type", "multipart/form-data; boundary=import")
                    .body(Body::from(body))
                    .unwrap()
            }
            None => Request::post("/reset")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"mode":"workspace"}"#))
                .unwrap(),
        };
        let app = axum::Router::new()
            .route(
                "/reset",
                axum::routing::post(crate::path_gate::lifecycle::storage::api_storage_reset),
            )
            .route(
                "/import",
                axum::routing::post(crate::path_gate::lifecycle::metadata::api_metadata_import),
            )
            .with_state(Arc::clone(&state));
        // Within the held calls' own bound, so a swap held up by them is
        // seen as one that did not end, never as one let go by their end.
        let swapped =
            tokio::time::timeout(BOUND / 2, crate::path_gate::top_level(app.oneshot(request)))
                .await;
        let status = swapped.ok().map(|answer| answer.unwrap().status());
        let _ = read_release.send(());
        let _ = write_release.send(());
        let read = tokio::time::timeout(BOUND, reading).await.ok().map(ended);
        let written = tokio::time::timeout(BOUND, writing).await.ok().map(ended);
        let files = (
            std::fs::read_to_string(root.path().join("r.md")).unwrap(),
            std::fs::read_to_string(root.path().join("w.md")).unwrap(),
        );
        arm(
            label,
            (parked, status, read, written, files),
            (
                true,
                Some(StatusCode::OK),
                Some(busy()),
                Some(busy()),
                ("read\n".to_owned(), "write\n".to_owned()),
            ),
        )
    }

    /// A read and a write whose gate generation advanced after their
    /// snapshot of the cell, the workspace still alive, are each busy.
    /// The read reads nothing and the write writes nothing.
    async fn calls_of_an_advanced_generation_are_busy() -> Arm {
        let fx = fixture();
        fx.put("g.md", "one\n");
        let advance = || {
            let gate = Arc::clone(&fx.state.workspace.gate);
            move || gate.test_advance_generation()
        };
        holds::SNAPSHOT.set(fx.root.path(), "g.md", advance());
        let read = fx.read("g.md", 0).await;
        holds::SNAPSHOT.set(fx.root.path(), "g.md", advance());
        let written = fx.write("g.md", "two\n", None, None).await;
        arm(
            "an advanced generation",
            (
                format!("{read:?}"),
                fx.cold_reads("g.md"),
                answer(&written),
                fx.text("g.md"),
            ),
            (busy(), 0, busy(), "one\n".to_owned()),
        )
    }

    /// A write from a task that runs no operation of the path gate lands:
    /// the call is an operation of its own.
    async fn a_write_from_an_unscoped_task_lands() -> Arm {
        let fx = Arc::new(fixture());
        fx.put("n.md", "one\n");
        let written = tokio::spawn({
            let fx = Arc::clone(&fx);
            async move { fx.write("n.md", "two\n", None, None).await }
        })
        .await;
        let landed = match written {
            Ok(Ok(_)) => Ok("landed"),
            written => Err(ended(written)),
        };
        arm(
            "an unscoped task",
            (landed, fx.text("n.md")),
            (Ok("landed"), "two\n".to_owned()),
        )
    }

    /// A write of a dirty head's own text, its flag set where its session
    /// is about to take the equal text, is cancelled: the forced flush that
    /// would write the head does not run, the file and the dirty head are as
    /// they were, and no page hears anything.
    async fn an_equal_body_cancelled_at_its_acceptance() -> Arm {
        let fx = Arc::new(fixture());
        fx.put("q.md", "one\n");
        let mut page = Page::attach(&fx, "q.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        let before = (
            kept(&fx, &session, "q.md"),
            session.http_read_view().content,
        );
        let cancel = Arc::new(AtomicBool::new(false));
        session.test_on_next_equal_acceptance({
            let cancel = Arc::clone(&cancel);
            move || cancel.store(true, Ordering::SeqCst)
        });
        let written = fx
            .adapter
            .write("q.md".to_owned(), "one!\n".to_owned(), None, None, cancel)
            .await;
        let after = (
            kept(&fx, &session, "q.md"),
            session.http_read_view().content,
        );
        arm(
            "an equal body",
            (
                answer(&written),
                after == before,
                mcp_updates(&page.frames()),
            ),
            (answer(&Err(HostedTextError::Cancelled)), true, 0),
        )
    }

    /// The first inventory of a registry's history index held past a
    /// write's deadline: the write is busy by then, nothing written. A wait
    /// for the inventory that begins once that write ended, the inventory
    /// still held, joins it and ends with it, so the registry begins one
    /// inventory in all; and a write after it lands.
    async fn an_inventory_held_past_the_deadline() -> Arm {
        use crate::path_gate::doc_sessions::job_holds;
        let fx = Arc::new(fixture());
        fx.put("v.md", "one\n");
        let root = fx.workspace.root().to_path_buf();
        let (step, mut reached, release) = held_step();
        job_holds::INVENTORY.set(&root, "", step);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, "v.md", "two\n", None);
        let (answered, writing) = by_deadline("an inventory", start, writing).await;
        let parked = reached.try_recv().is_ok();
        let joining = tokio::spawn({
            let fx = Arc::clone(&fx);
            async move {
                fx.state
                    .workspace
                    .docs
                    .ensure_inventory(&fx.workspace)
                    .await
            }
        });
        let _ = release.send(());
        let ended = to_its_end(writing).await;
        let joined = tokio::time::timeout(BOUND, joining).await.is_ok();
        let file = fx.text("v.md");
        let later = fx.write("v.md", "three\n", None, None).await.is_ok();
        arm(
            "an inventory",
            (
                parked,
                answered,
                ended,
                joined,
                job_holds::inventories(&root),
                file,
                later,
            ),
            (true, Some(busy()), true, true, 1, "one\n".to_owned(), true),
        )
    }

    /// The disk path's admission over a registry whose records were never
    /// loaded, its first inventory of the history index held past the
    /// cutoff the admission was given: busy by the cutoff, nothing admitted.
    /// Let go, that one inventory ends and nothing holds the path.
    async fn a_disk_paths_inventory_held_past_the_cutoff() -> Arm {
        use crate::path_gate::doc_sessions::{job_holds, DiskAdmission};
        use crate::path_gate::{self, Refused};
        let fx = Arc::new(fixture());
        fx.put("d.md", "cold\n");
        let root = fx.workspace.root().to_path_buf();
        let (step, mut reached, release) = held_step();
        job_holds::INVENTORY.set(&root, "", step);
        let label = "a disk path's inventory";
        let start = tokio::time::Instant::now();
        let cutoff = start + HOSTED_ISSUE_WAIT;
        let admitting = tokio::spawn({
            let fx = Arc::clone(&fx);
            path_gate::top_level(async move {
                let admitted = fx
                    .state
                    .workspace
                    .docs
                    .disk_writer(
                        &fx.workspace,
                        "d.md",
                        path_gate::ROOT_KEY,
                        Some(cutoff),
                        fx.state.workspace.gate.test_generation(),
                    )
                    .await;
                match admitted {
                    Ok(admitted) => Ok(matches!(admitted, DiskAdmission::Writer(_))),
                    Err(Refused::Busy | Refused::Held(_)) => Err(HostedTextError::Busy),
                    Err(Refused::Failed(error)) => Err(super::other(error)),
                }
            })
        });
        let (answered, admitting) = by_deadline(label, start, admitting).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        let ended = to_its_end(admitting).await;
        let inventory = fx.state.workspace.docs.ensure_inventory(&fx.workspace);
        let ensured = tokio::time::timeout(BOUND, inventory).await.is_ok();
        arm(
            label,
            (
                parked,
                answered,
                ended,
                ensured,
                job_holds::inventories(&root),
                fx.state.workspace.gate.test_users("d.md"),
            ),
            (true, Some(busy()), true, true, 1, 0),
        )
    }

    /// The look at a path's history held past a write's deadline: over a
    /// stored history, the lookup's, before any load; over a cold file with
    /// none, the disk path's, under its publication's admission. Busy by
    /// the deadline; once the look is let go and the write ended, nothing
    /// is loaded or written, and no write temporary is left.
    async fn a_history_look_held_past_the_deadline(disk: bool) -> Arm {
        use crate::path_gate::doc_sessions::{attach_loads, job_holds};
        let fx = Arc::new(fixture());
        let (label, rel) = if disk {
            ("a disk path's history look", "c.md")
        } else {
            ("a lookup's history look", "h.md")
        };
        fx.put(rel, "same\n");
        if !disk {
            let stat = fx.workspace.stat(rel).unwrap();
            seed_cold_checkpoint(&fx.workspace, rel, b"same\n", stat.mtime_ns, 7);
        }
        let root = fx.workspace.root().to_path_buf();
        let (step, mut reached, release) = held_step();
        job_holds::HISTORY.set(&root, rel, step);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, rel, "changed\n", None);
        let (answered, writing) = by_deadline(label, start, writing).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        to_its_end(writing).await;
        let users = let_go(&fx, rel).await;
        arm(
            label,
            (
                parked,
                answered,
                users,
                attach_loads::begun(&root, rel),
                fx.state.workspace.docs.get(rel).is_none(),
                fx.text(rel),
                temporaries(fx.root.path()),
            ),
            (true, Some(busy()), 0, 0, true, "same\n".to_owned(), vec![]),
        )
    }

    /// A dormant file's detached load held in its job before the job reads
    /// the write's deadline, past it: busy by the deadline; let go, the job
    /// loads nothing, no session is at the path, and the file is as it was.
    async fn a_detached_load_held_past_the_deadline() -> Arm {
        use crate::path_gate::doc_sessions::{attach_loads, job_holds};
        let fx = Arc::new(fixture());
        fx.put("l.md", "same\n");
        let stat = fx.workspace.stat("l.md").unwrap();
        seed_cold_checkpoint(&fx.workspace, "l.md", b"same\n", stat.mtime_ns, 7);
        let root = fx.workspace.root().to_path_buf();
        let (step, mut reached, release) = held_step();
        job_holds::LOAD.set(&root, "l.md", step);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, "l.md", "changed\n", None);
        let (answered, writing) = by_deadline("a detached load", start, writing).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        to_its_end(writing).await;
        let users = let_go(&fx, "l.md").await;
        arm(
            "a detached load",
            (
                parked,
                answered,
                users,
                attach_loads::begun(&root, "l.md"),
                fx.state.workspace.docs.get("l.md").is_none(),
                fx.text("l.md"),
            ),
            (true, Some(busy()), 0, 0, true, "same\n".to_owned()),
        )
    }

    /// A session with a stored history, its head dirty with a page's push,
    /// and a write that names nothing, which the session merges under its
    /// io lock: with that lock held by the test past the write's deadline
    /// and the write parked at it (`io lock`), or with the merge's job held
    /// in its work past it (`merge`), busy by the deadline. Let go, nothing
    /// is applied, recorded or flushed, and the page hears nothing.
    async fn a_merge_held_past_the_deadline(at_the_lock: bool) -> Arm {
        use crate::path_gate::doc_sessions::StoreGate;
        let label = if at_the_lock {
            "a merge's io lock"
        } else {
            "a merge's job"
        };
        let fx = Arc::new(fixture());
        fx.put("m.md", "one\n");
        let mut page = Page::attach(&fx, "m.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        let before = kept(&fx, &session, "m.md");
        let (entered, at_job) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (landed, _landed) = std::sync::mpsc::channel();
        let (io, mut at_lock) = if at_the_lock {
            let at_lock = session.test_on_next_merge_io_wait();
            (Some(session.test_io_lock().lock().await), Some(at_lock))
        } else {
            session.test_hold_in_next_off_lock_job(StoreGate {
                entered,
                release: released,
                landed,
            });
            (None, None)
        };
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, "m.md", "one!\ntwo\n", None);
        let (answered, writing) = by_deadline(label, start, writing).await;
        let parked = match &mut at_lock {
            Some(at_lock) => at_lock.try_recv().is_ok(),
            None => at_job.try_recv().is_ok(),
        };
        drop(io);
        let _ = release.send(());
        to_its_end(writing).await;
        let users = let_go(&fx, "m.md").await;
        arm(
            label,
            (
                parked,
                answered,
                users,
                kept(&fx, &session, "m.md") == before,
                mcp_updates(&page.frames()),
            ),
            (true, Some(busy()), 0, true, 0),
        )
    }

    /// A write of `content` over `rel` that names nothing, held where
    /// `session` merges it once it holds the io lock, until a deadline
    /// counted from there has passed, as the call's has, then let go:
    /// whether it parked there, and what the call answered.
    async fn merge_held_past_the_deadline(
        fx: &Arc<Fixture>,
        session: &DocSession,
        rel: &str,
        content: &str,
    ) -> (bool, Option<String>) {
        let (entered, at_merge) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_merge(RecordGate {
            entered,
            release: released,
        });
        let (_, writing) = spawn_write(fx, rel, content, None);
        let parked = tokio::time::timeout(BOUND, at_merge)
            .await
            .is_ok_and(|at_merge| at_merge.is_ok());
        let parked_at = tokio::time::Instant::now();
        tokio::time::sleep_until(parked_at + HOSTED_ISSUE_WAIT).await;
        let _ = release.send(());
        let written = tokio::time::timeout(BOUND, writing).await.ok().map(ended);
        (parked, written)
    }

    /// A session with a stored history, its head dirty with a page's push
    /// and an intent of that head standing in its slot, maybe published,
    /// and a write that names nothing, held once it holds the io lock and
    /// before it reads its deadline to settle that intent, past the
    /// deadline: busy once let go, no settlement begun, the intent still
    /// standing, nothing applied, recorded or written, and the page hears
    /// nothing.
    async fn a_settlement_past_the_deadline() -> Arm {
        let fx = Arc::new(fixture());
        fx.put("p.md", "one\n");
        let mut page = Page::attach(&fx, "p.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        session.test_leave_a_maybe_published_intent();
        let before = kept(&fx, &session, "p.md");
        let (parked, written) =
            merge_held_past_the_deadline(&fx, &session, "p.md", "one!\ntwo\n").await;
        let users = let_go(&fx, "p.md").await;
        arm(
            "a settlement",
            (
                parked,
                written,
                users,
                session.test_maybe_published_intent(),
                kept(&fx, &session, "p.md") == before,
                mcp_updates(&page.frames()),
            ),
            (true, Some(busy()), 0, (true, true), true, 0),
        )
    }

    /// A session with a stored history, its head dirty with a page's push,
    /// and a write that names nothing, held once it holds the io lock and
    /// before it reads its deadline to begin its merge's job, past the
    /// deadline: busy once let go, the io lock free when it answers, since
    /// no job began to hold it through a merge whose text nobody reads.
    /// Nothing is applied, recorded or written, and the page hears nothing.
    async fn a_merge_begun_past_the_deadline() -> Arm {
        use crate::path_gate::doc_sessions::StoreGate;
        let fx = Arc::new(fixture());
        fx.put("b.md", "one\n");
        let mut page = Page::attach(&fx, "b.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        let before = kept(&fx, &session, "b.md");
        let (entered, at_job) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (landed, _landed) = std::sync::mpsc::channel();
        session.test_hold_in_next_off_lock_job(StoreGate {
            entered,
            release: released,
            landed,
        });
        let (parked, written) =
            merge_held_past_the_deadline(&fx, &session, "b.md", "one!\ntwo\n").await;
        let io_free = session.test_io_lock().try_lock().is_ok();
        let _ = release.send(());
        let users = let_go(&fx, "b.md").await;
        arm(
            "a merge past the deadline",
            (
                parked,
                written,
                io_free,
                at_job.try_recv().is_ok(),
                users,
                kept(&fx, &session, "b.md") == before,
                mcp_updates(&page.frames()),
            ),
            (true, Some(busy()), true, false, 0, true, 0),
        )
    }

    /// A write over a live drawing whose scene job is held before its look
    /// at the file past the write's deadline: busy by the deadline, as a
    /// job that met the deadline at its issue point answers. Let go, the
    /// job takes nothing: the scene, its version, the file and the canvas's
    /// frames are as they were.
    async fn a_scene_look_held_past_the_deadline() -> Arm {
        let fx = Arc::new(fixture());
        let rel = "s.excalidraw";
        fx.put(rel, &drawing(&["x"]));
        let (scene, mut frames) = canvas(&fx, rel).await;
        let session = Arc::clone(scene.session());
        let before = scene_kept(&fx, &session, rel);
        let (step, mut reached, release) = held_step();
        holds::SCENE_LOOK.set(fx.root.path(), rel, step);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, rel, &drawing(&["x", "y"]), None);
        let (answered, writing) = by_deadline("a scene job", start, writing).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        to_its_end(writing).await;
        let users = let_go(&fx, rel).await;
        arm(
            "a scene job",
            (
                parked,
                answered,
                users,
                scene_kept(&fx, &session, rel) == before,
                heard(&mut frames),
            ),
            (true, Some(busy()), 0, true, vec![]),
        )
    }

    /// A write over a live drawing whose scene job read the write's deadline
    /// before it passed and is held there, before it takes the write's
    /// issue, past the deadline: the call gives the issue up and is busy by
    /// the deadline. Let go, the job finds the issue given up and takes
    /// nothing: the scene, its version, the file and the canvas's frames
    /// are as they were.
    async fn a_scene_turn_held_past_the_deadline() -> Arm {
        let fx = Arc::new(fixture());
        let rel = "t.excalidraw";
        fx.put(rel, &drawing(&["x"]));
        let (scene, mut frames) = canvas(&fx, rel).await;
        let session = Arc::clone(scene.session());
        let before = scene_kept(&fx, &session, rel);
        let (step, mut reached, release) = held_step();
        holds::SCENE_TURN.set(fx.root.path(), rel, step);
        let label = "a scene job before its issue";
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, rel, &drawing(&["x", "y"]), None);
        let (answered, writing) = by_deadline(label, start, writing).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        to_its_end(writing).await;
        let users = let_go(&fx, rel).await;
        arm(
            label,
            (
                parked,
                answered,
                users,
                scene_kept(&fx, &session, rel) == before,
                heard(&mut frames),
            ),
            (true, Some(busy()), 0, true, vec![]),
        )
    }

    /// A write over a live drawing whose scene job took the write's issue
    /// and is held there, before the session takes the body, past the
    /// deadline: the call cannot give the issue up, so it still waits once
    /// the deadline and the slack have passed. Let go, the session takes
    /// the body and its forced flush writes the file: the call answers
    /// written, and the scene's version, the scene and the file changed.
    async fn a_scene_issue_held_past_the_deadline() -> Arm {
        let fx = Arc::new(fixture());
        let rel = "u.excalidraw";
        fx.put(rel, &drawing(&["x"]));
        let (scene, _frames) = canvas(&fx, rel).await;
        let session = Arc::clone(scene.session());
        let before = scene_kept(&fx, &session, rel);
        let (step, mut reached, release) = held_step();
        holds::SCENE_ISSUED.set(fx.root.path(), rel, step);
        let label = "a scene job past its issue";
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, rel, &drawing(&["x", "y"]), None);
        let (answered, writing) = by_deadline(label, start, writing).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        let written = match writing {
            Some(writing) => tokio::time::timeout(BOUND, writing).await.ok().map(ended),
            None => None,
        };
        let users = let_go(&fx, rel).await;
        let after = scene_kept(&fx, &session, rel);
        let written_owed = answer(&Ok(HostedWritten {
            mtime_ns: None,
            applied_base: None,
        }));
        arm(
            label,
            (
                parked,
                answered,
                written,
                users,
                (
                    after.0 != before.0,
                    after.1 != before.1,
                    after.2 != before.2,
                ),
            ),
            (true, None, Some(written_owed), 0, (true, true, true)),
        )
    }

    /// A cold write's look at the folders above its path held past its
    /// deadline: busy by the deadline; let go, the file is as it was and no
    /// write temporary is left.
    async fn a_folder_look_held_past_the_deadline() -> Arm {
        use crate::path_gate::doc_sessions::job_holds;
        let fx = Arc::new(fixture());
        fx.put("f.md", "cold\n");
        let (step, mut reached, release) = held_step();
        job_holds::FOLDERS.set(fx.workspace.root(), "f.md", step);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, "f.md", "new\n", None);
        let (answered, writing) = by_deadline("a folder look", start, writing).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        to_its_end(writing).await;
        let users = let_go(&fx, "f.md").await;
        arm(
            "a folder look",
            (
                parked,
                answered,
                users,
                fx.text("f.md"),
                temporaries(fx.root.path()),
            ),
            (true, Some(busy()), 0, "cold\n".to_owned(), vec![]),
        )
    }

    /// A cold read whose job is held before it reads the call's deadline,
    /// past it: busy by the deadline; let go, the job reads nothing.
    async fn a_cold_read_held_past_the_deadline() -> Arm {
        let fx = Arc::new(fixture());
        fx.put("r.md", "cold\n");
        let (step, mut reached, release) = held_step();
        holds::COLD_JOB.set(fx.root.path(), "r.md", step);
        let start = tokio::time::Instant::now();
        let reading = spawn_read(&fx, "r.md");
        let (answered, reading) = by_deadline("a cold read", start, reading).await;
        let parked = reached.try_recv().is_ok();
        let _ = release.send(());
        to_its_end(reading).await;
        let users = let_go(&fx, "r.md").await;
        arm(
            "a cold read",
            (parked, answered, users, fx.cold_reads("r.md")),
            (true, Some(busy()), 0, 0),
        )
    }

    /// A cold write's commit job held before its issue point reads the
    /// call's flag and deadline until the deadline has passed, as a job the
    /// pool starts late: busy, nothing written and no write temporary left.
    async fn a_commit_job_past_the_deadline() -> Arm {
        // Other tests can occupy both transfer workers past this call's
        // deadline. Here the commit job itself must reach the hold.
        let (_lane, tenant) = crate::bulk_transfer::test_support::isolated_tenant();
        let fx = Arc::new(fixture_with_transfer(Some(tenant)));
        fx.put("j.md", "cold\n");
        let (step, reached, release) = held_step();
        crate::path_gate::http::files::issue_point_hold::set_before(
            fx.workspace.root(),
            "j.md",
            step,
        );
        let (_, writing) = spawn_write(&fx, "j.md", "new\n", None);
        let parked = tokio::time::timeout(BOUND, reached)
            .await
            .is_ok_and(|reached| reached.is_ok());
        // The call took its deadline before its job reached the hold, so a
        // deadline counted from there has passed for the call as well.
        let parked_at = tokio::time::Instant::now();
        tokio::time::sleep_until(parked_at + HOSTED_ISSUE_WAIT).await;
        let _ = release.send(());
        let written = tokio::time::timeout(BOUND, writing).await.ok().map(ended);
        let users = let_go(&fx, "j.md").await;
        arm(
            "a commit job",
            (
                parked,
                written,
                users,
                fx.text("j.md"),
                temporaries(fx.root.path()),
            ),
            (true, Some(busy()), 0, "cold\n".to_owned(), vec![]),
        )
    }

    /// What the hosted write `writing` answered by the issue wait and half a
    /// second past it, counted from now, as `{:?}` prints it, or none where
    /// it still waited then; then, where it waited, it is driven to its end
    /// once `let_go` has run, within the test's bound.
    async fn answered_by_the_wait(
        mut writing: JoinHandle<Result<HostedWritten, HostedTextError>>,
        let_go: impl FnOnce(),
    ) -> Option<String> {
        let by = HOSTED_ISSUE_WAIT + Duration::from_millis(500);
        let answered = tokio::time::timeout(by, &mut writing).await.ok().map(ended);
        let_go();
        if answered.is_none() {
            let _ = tokio::time::timeout(BOUND, writing).await;
        }
        answered
    }

    /// A session with a stored history, its head dirty with a page's push
    /// and an intent of that head standing in its slot, maybe published,
    /// and a write that names nothing while another step holds the slot
    /// past the write's deadline: the settlement the merge runs first waits
    /// for the slot only to the deadline, so the call is busy by it with the
    /// io lock free, nothing settled and no merge run, the answer the
    /// settlement's wait's and not the write's own step's. Once the slot is
    /// let go the path has no holder and the intent still stands, and the
    /// flusher's pass settles it, the file holding the intent's bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_settlement_whose_slot_is_held_past_the_deadline_is_busy_by_it() {
        let fx = Arc::new(fixture());
        fx.put("slot.md", "one\n");
        let mut page = Page::attach(&fx, "slot.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        session.test_leave_a_maybe_published_intent();
        let slot = session.test_hold_slot().await;
        let at_lock = session.test_on_next_merge_io_wait();
        let (_, writing) = spawn_write(&fx, "slot.md", "one!\ntwo\n", None);
        let waited = tokio::time::timeout(BOUND, at_lock)
            .await
            .is_ok_and(|at_lock| at_lock.is_ok());
        let mut io_free = None;
        let answered = answered_by_the_wait(writing, || {
            io_free = Some(session.test_io_lock().try_lock().is_ok());
            drop(slot);
        })
        .await;
        let users = let_go(&fx, "slot.md").await;
        let merges = session.test_merges_run();
        let standing = session.test_maybe_published_intent();
        crate::path_gate::doc_sessions::flush_session(
            &session,
            &fx.workspace,
            &fx.state.self_writes,
        )
        .await;
        assert_eq!(
            (
                waited,
                answered,
                io_free,
                users,
                merges,
                standing,
                session.test_maybe_published_intent(),
                fx.text("slot.md"),
            ),
            (
                true,
                Some(busy()),
                Some(true),
                0,
                0,
                (true, true),
                (false, false),
                "one!\n".to_owned(),
            ),
            "a settlement whose slot another step holds past the write's deadline: (the write \
             reached the io lock, its answer by the issue wait and half a second, the io lock \
             free then, the path's holders and waiters once the slot is let go, the merges the \
             write ran, (an intent maybe published in the slot, one outstanding in the state) \
             then and once the flusher's pass ran, the file)"
        );
    }

    /// A session with a stored history, its head dirty with a page's push
    /// and an intent of that head standing in its slot, maybe published,
    /// and a write that names nothing whose settlement of that intent began
    /// and is held before it publishes the intent again, past the write's
    /// deadline: the settlement runs in a task of its own, which holds the
    /// io lock, and the call is busy by the deadline. Let go, the settlement
    /// runs to its end: the file holds the intent's bytes, the intent is
    /// settled, the write's text is not taken, and the io lock and the path
    /// are let go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_settlement_held_past_the_deadline_runs_on_while_the_write_is_busy() {
        let fx = Arc::new(fixture());
        fx.put("held.md", "one\n");
        let mut page = Page::attach(&fx, "held.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        session.test_leave_a_maybe_published_intent();
        let (entered, at_publication) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        session.test_hold_next_write(RecordGate {
            entered,
            release: released,
        });
        let (_, writing) = spawn_write(&fx, "held.md", "one!\ntwo\n", None);
        let held = tokio::time::timeout(BOUND, at_publication)
            .await
            .is_ok_and(|at_publication| at_publication.is_ok());
        let mut io_held = None;
        let answered = answered_by_the_wait(writing, || {
            io_held = Some(session.test_io_lock().try_lock().is_err());
            let _ = release.send(());
        })
        .await;
        let users = let_go(&fx, "held.md").await;
        let io_free = crate::path_gate::doc_sessions::io_free(session.test_io_lock()).await;
        assert_eq!(
            (
                held,
                answered,
                io_held,
                users,
                io_free,
                session.test_maybe_published_intent(),
                fx.text("held.md"),
                session.http_read_view().content,
            ),
            (
                true,
                Some(busy()),
                Some(true),
                0,
                true,
                (false, false),
                "one!\n".to_owned(),
                "one!\n".to_owned(),
            ),
            "a settlement held before its publication past the write's deadline: (it reached \
             its hold, the write's answer by the issue wait and half a second, the io lock held \
             then, the path's holders and waiters once let go, the io lock free, (an intent \
             maybe published in the slot, one outstanding in the state), the file, the \
             session's text)"
        );
    }

    /// A session with a stored history, its head dirty with a page's push
    /// and an intent of that head standing in its slot, maybe published,
    /// and a write that names nothing, with a hook on where the session's
    /// next push or whole-text write lets go of the slot: the settlement the
    /// merge runs first is neither, so the hook runs where the write's own
    /// step lets go of it, the write's text the session's by then. The write
    /// lands with one merge run, over the intent the settlement settled, and
    /// the file holds its text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_writes_release_hook_runs_at_its_own_step_not_at_its_settlement() {
        let fx = Arc::new(fixture());
        fx.put("hook.md", "one\n");
        let mut page = Page::attach(&fx, "hook.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        session.test_leave_a_maybe_published_intent();
        let (seen, at_release) = std::sync::mpsc::channel();
        let weak = Arc::downgrade(&session);
        session.test_on_next_push_release(move |_| {
            let text = weak
                .upgrade()
                .map(|session| session.http_read_view().content);
            let _ = seen.send(text);
        });
        let (_, writing) = spawn_write(&fx, "hook.md", "one!\ntwo\n", None);
        let written = tokio::time::timeout(BOUND, writing)
            .await
            .ok()
            .and_then(Result::ok)
            .map(|written| written.is_ok());
        let released = tokio::task::block_in_place(|| at_release.recv_timeout(BOUND).ok());
        let users = let_go(&fx, "hook.md").await;
        assert_eq!(
            (
                written,
                released,
                session.test_merges_run(),
                users,
                session.test_maybe_published_intent(),
                fx.text("hook.md"),
                session.http_read_view().content,
            ),
            (
                Some(true),
                Some(Some("one!\ntwo\n".to_owned())),
                1,
                0,
                (false, false),
                "one!\ntwo\n".to_owned(),
                "one!\ntwo\n".to_owned(),
            ),
            "a write over a standing intent with a hook on the slot's next release: (the write \
             answered written, the session's text where the hook ran, the merges the write ran, \
             the path's holders and waiters, (an intent maybe published in the slot, one \
             outstanding in the state), the file, the session's text)"
        );
    }

    /// A session with a stored history, its head dirty with a page's push,
    /// and a write that names nothing whose merge's job is held before its
    /// work past the write's deadline: the call is busy by the deadline, and
    /// the job, let go past it, runs no merge, and lets the io lock and the
    /// path go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_merge_job_let_go_past_the_deadline_runs_no_merge() {
        use crate::path_gate::doc_sessions::StoreGate;
        let fx = Arc::new(fixture());
        fx.put("merge.md", "one\n");
        let mut page = Page::attach(&fx, "merge.md", None).await;
        page.push(&fx, 0, 3, 4, "!").await;
        page.frames();
        let session = Arc::clone(page.handle.session());
        let (entered, at_job) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (landed, job_ended) = std::sync::mpsc::channel();
        session.test_hold_in_next_off_lock_job(StoreGate {
            entered,
            release: released,
            landed,
        });
        let (_, writing) = spawn_write(&fx, "merge.md", "one!\ntwo\n", None);
        let answered = tokio::time::timeout(BOUND, writing).await.ok().map(ended);
        let parked = at_job.try_recv().is_ok();
        let _ = release.send(());
        let job_ended = tokio::task::block_in_place(|| job_ended.recv_timeout(BOUND).is_ok());
        let users = let_go(&fx, "merge.md").await;
        let io_free = crate::path_gate::doc_sessions::io_free(session.test_io_lock()).await;
        assert_eq!(
            (
                answered,
                parked,
                job_ended,
                session.test_merges_run(),
                users,
                io_free,
                session.http_read_view().content,
            ),
            (Some(busy()), true, true, 0, 0, true, "one!\n".to_owned()),
            "a merge's job held before its work past the write's deadline: (the call's answer, \
             the job reached its hold, the job ended once let go, the merges it ran, the path's \
             holders and waiters, the io lock free, the session's text)"
        );
    }

    /// A hosted call holds its workspace weak and binds its admissions to the
    /// gate generation of its snapshot: a read and a write parked between
    /// that snapshot and their first use of the workspace are busy, nothing
    /// changed, once a reset or an import ran to its end meanwhile, its
    /// drain included, and once the generation advanced over the same
    /// workspace. A write from a task outside any operation of the path gate
    /// lands, and one of a dirty head's own text whose flag is set where the
    /// session takes it is cancelled. Every wait of a call before it issues
    /// anything ends by its deadline: the first inventory of the history
    /// index (the disk path's admission's too), the look at a path's
    /// history, a detached load, a merge's io lock and its job, a drawing's
    /// scene job, a disk-path write's look at its folders and a cold read's
    /// job, each held past it, are busy by the deadline, and once let go
    /// issue nothing; a disk-path commit job that meets the deadline at its
    /// issue point, and a merge that meets it where it would settle a
    /// standing intent or begin its job, are busy too, nothing begun. A
    /// drawing's job and its call take the write's issue in either order: a
    /// job held between its read of the deadline and its take of the issue
    /// finds it given up and takes nothing, and a call whose job took it
    /// waits past its deadline for the take and answers written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_calls_bind_one_generation_and_bound_their_waits() {
        let arms = vec![
            calls_parked_through_a_swap(false).await,
            calls_parked_through_a_swap(true).await,
            calls_of_an_advanced_generation_are_busy().await,
            a_write_from_an_unscoped_task_lands().await,
            an_equal_body_cancelled_at_its_acceptance().await,
            an_inventory_held_past_the_deadline().await,
            a_disk_paths_inventory_held_past_the_cutoff().await,
            a_history_look_held_past_the_deadline(false).await,
            a_history_look_held_past_the_deadline(true).await,
            a_detached_load_held_past_the_deadline().await,
            a_merge_held_past_the_deadline(true).await,
            a_merge_held_past_the_deadline(false).await,
            a_merge_begun_past_the_deadline().await,
            a_settlement_past_the_deadline().await,
            a_scene_look_held_past_the_deadline().await,
            a_scene_turn_held_past_the_deadline().await,
            a_scene_issue_held_past_the_deadline().await,
            a_folder_look_held_past_the_deadline().await,
            a_cold_read_held_past_the_deadline().await,
            a_commit_job_past_the_deadline().await,
        ];
        let (seen, owed): (Vec<_>, Vec<_>) = arms.into_iter().unzip();
        assert_eq!(
            seen, owed,
            "each arm: (a swap) parked, the swap's status, the read's and the write's answers, \
             the files; (held past the deadline) parked, the answer by the deadline and its \
             slack, the path's holders and waiters once let go, what it reads or writes as it \
             was"
        );
    }

    /// Store `bytes` at `path` under a modification time of their own, as
    /// another program's save does.
    fn saved_elsewhere(path: &Path, bytes: &str) {
        std::fs::write(path, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_234_567))
            .unwrap();
    }

    /// What a hosted write of `body` over the cold file `rel`, which holds
    /// `old`, claiming the file's time, answers where another program saves
    /// `saved` over it between the commit's look at the file's stat and the
    /// read that judges the body; and the conflict naming that save's time,
    /// the file and whether the save's time differs from the claimed one.
    async fn claimed_over_a_late_save(
        fx: &Fixture,
        rel: &str,
        old: &str,
        saved: &str,
        body: &str,
    ) -> ((String, String, bool), String) {
        fx.put(rel, old);
        let claimed = fx.mtime_ns(rel);
        let path = fx.root.path().join(rel);
        let saved = saved.to_owned();
        crate::path_gate::http::files::after_preflight_hold::set(
            fx.workspace.root(),
            rel,
            Box::new(move || saved_elsewhere(&path, &saved)),
        );
        let written = fx.write(rel, body, None, Some(claimed)).await;
        let now = fx.mtime_ns(rel);
        let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: Some(now),
        }));
        (
            (answer(&written), fx.text(rel), now != claimed),
            answer(&conflict),
        )
    }

    /// A hosted write on the disk path whose body another program saved
    /// over the file, under a time of its own, between the commit's look at
    /// the file's stat and the read that finds the body equal, is judged on
    /// the file that read found: its claimed time is the write conflict
    /// naming the save's time, the save kept, not an equal body taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_claimed_time_meets_equal_bytes_saved_after_the_look_as_a_conflict() {
        let fx = fixture();
        let (seen, conflict) = claimed_over_a_late_save(&fx, "t.md", "aaa", "bbb", "bbb").await;
        assert_eq!(
            seen,
            (conflict, "bbb".to_owned(), true),
            "a claimed time over its own bytes saved after the look: (the answer, the file, \
             the save's time not the claimed one)"
        );
    }

    /// A hosted write on the disk path whose file another program saved
    /// with other bytes of the body's length, under a time of its own,
    /// between the commit's look at the file's stat and the read that finds
    /// the two differ, is judged on the file that read found: its claimed
    /// time is the write conflict naming the save's time, the save kept,
    /// not written over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_claimed_time_meets_same_length_bytes_saved_after_the_look_as_a_conflict() {
        let fx = fixture();
        let (seen, conflict) =
            claimed_over_a_late_save(&fx, "change.md", "aaa", "ccc", "bbb").await;
        assert_eq!(
            seen,
            (conflict, "ccc".to_owned(), true),
            "a claimed time over other bytes of its length saved after the look: (the \
             answer, the file, the save's time not the claimed one)"
        );
    }

    /// What a hosted write of `body` over the cold file `rel`, which holds
    /// `old`, claiming the file's time, answers where `meanwhile` runs on the
    /// file's path between the commit's look at the file's stat and the read
    /// that compares the body with it; and the file's bytes then, none where
    /// it is gone.
    async fn claimed_over_a_late_change(
        fx: &Fixture,
        rel: &str,
        old: &str,
        body: &str,
        meanwhile: fn(&Path),
    ) -> (String, Option<Vec<u8>>) {
        fx.put(rel, old);
        let claimed = fx.mtime_ns(rel);
        let path = fx.root.path().join(rel);
        crate::path_gate::http::files::after_preflight_hold::set(
            fx.workspace.root(),
            rel,
            Box::new({
                let path = path.clone();
                move || meanwhile(&path)
            }),
        );
        let written = fx.write(rel, body, None, Some(claimed)).await;
        (answer(&written), std::fs::read(&path).ok())
    }

    /// A hosted write on the disk path claiming the file's time, of a body
    /// of the file's length, whose file another program removes, or saves
    /// with bytes of that length that are not UTF-8, between the commit's
    /// look at the file's stat and the read that compares the body with it:
    /// that read fails, and the write is judged as over no file, its claimed
    /// time the write conflict naming none. Nothing is published, over the
    /// saved file or at the removed one's name, and no write temporary is
    /// left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_claimed_time_whose_judging_read_fails_is_a_conflict() {
        let fx = fixture();
        let removed = claimed_over_a_late_change(&fx, "removed.md", "aaa", "bbb", |path| {
            std::fs::remove_file(path).unwrap();
        })
        .await;
        let not_text = claimed_over_a_late_change(&fx, "bytes.md", "aaa", "bbb", |path| {
            std::fs::write(path, [0x80, 0x81, 0x82]).unwrap();
        })
        .await;
        let conflict = answer(&Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: None,
        })));
        assert_eq!(
            (removed, not_text, temporaries(fx.root.path())),
            (
                (conflict.clone(), None),
                (conflict, Some(vec![0x80, 0x81, 0x82])),
                vec![]
            ),
            "a claimed time whose judging read fails: (the answer and the file once the file \
             was removed after the look), (the same once it was saved with bytes that are not \
             UTF-8), the temporaries left"
        );
    }

    /// A hosted write over a cold file whose publication's admission finds
    /// the path's history retiring and no file at the name creates only, as
    /// a write whose call found the path empty does: a file another writer
    /// puts back at the name before the commit, holding the write's own
    /// bytes, is kept and answered as the write conflict naming its time,
    /// not taken as an equal body.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_disk_write_admitted_create_only_is_refused_by_its_bytes_put_back() {
        use crate::path_gate::doc_sessions::job_holds;
        let fx = fixture();
        fx.put("gone.md", "old\n");
        let path = fx.root.path().join("gone.md");
        job_holds::FOLDERS.set(fx.workspace.root(), "gone.md", {
            let (docs, path) = (Arc::clone(&fx.state.workspace.docs), path.clone());
            move || {
                std::fs::remove_file(&path).unwrap();
                docs.test_retiring("gone.md");
            }
        });
        crate::path_gate::http::files::commit_handover_hold::set(
            fx.workspace.root(),
            "gone.md",
            Box::new(move || std::fs::write(&path, "new\n").unwrap()),
        );
        let written = fx.write("gone.md", "new\n", None, None).await;
        let conflict = Err(HostedTextError::Other(LlmError::WriteConflict {
            current_mtime_ns: Some(fx.mtime_ns("gone.md")),
        }));
        assert_eq!(
            (answer(&written), fx.text("gone.md")),
            (answer(&conflict), "new\n".to_owned()),
            "a create-only admission met by the write's own bytes put back: (the answer, \
             the file)"
        );
    }

    /// Tell `ended` once the next disk-path write of `rel` has ended, its
    /// commit job, its take-back and its provisional hold included
    /// ([`crate::path_gate::http::files::write_end_hold`]).
    fn on_write_end(fx: &Fixture, rel: &str) -> tokio::sync::oneshot::Receiver<()> {
        let (end, ended) = tokio::sync::oneshot::channel();
        crate::path_gate::http::files::write_end_hold::set(
            fx.workspace.root(),
            rel,
            Box::new(move || {
                let _ = end.send(());
            }),
        );
        ended
    }

    /// Whether the write `ended` tells of ended within the test's bound.
    async fn write_ended(ended: tokio::sync::oneshot::Receiver<()>) -> bool {
        tokio::time::timeout(BOUND, ended)
            .await
            .is_ok_and(|ended| ended.is_ok())
    }

    /// What [`commit_job_held_past_the_deadline`] saw: whether the job
    /// parked, what the call answered by the deadline and its slack, whether
    /// the write ended once let go, what the commit job itself answered, the
    /// path's holders and waiters once let go, whether the file is as it
    /// was, and the write temporaries left.
    type HeldJob = (
        bool,
        Option<String>,
        bool,
        Option<&'static str>,
        usize,
        bool,
        Vec<String>,
    );

    /// A hosted write over a cold file whose commit job `hold` holds, with
    /// `body`, until the call's deadline and [`PAST_DEADLINE`] have passed,
    /// then let go, as a [`HeldJob`].
    async fn commit_job_held_past_the_deadline(
        fx: &Arc<Fixture>,
        label: &str,
        rel: &str,
        body: &str,
        hold: fn(&Path, &str, Box<dyn FnOnce() + Send>),
    ) -> HeldJob {
        fx.put(rel, "cold\n");
        let before = (fx.text(rel), fx.mtime_ns(rel));
        let (step, reached, release) = held_step();
        hold(fx.workspace.root(), rel, step);
        let end = on_write_end(fx, rel);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(fx, rel, body, None);
        let parked = tokio::time::timeout(BOUND, reached)
            .await
            .is_ok_and(|reached| reached.is_ok());
        let (answered, writing) = by_deadline(label, start, writing).await;
        let _ = release.send(());
        to_its_end(writing).await;
        let ended = write_ended(end).await;
        let job = crate::path_gate::http::files::commit_answers::answered(fx.workspace.root(), rel);
        let users = let_go(fx, rel).await;
        let unchanged = (fx.text(rel), fx.mtime_ns(rel)) == before;
        (
            parked,
            answered,
            ended,
            job,
            users,
            unchanged,
            temporaries(fx.root.path()),
        )
    }

    /// A hosted write's commit job held before its issue point reads the
    /// call's flag and deadline, past the deadline: the call gives the
    /// write's issue up and is busy by the deadline, the job still held.
    /// Let go, the job finds the deadline passed and answers busy itself,
    /// publishes nothing and ends, its path let go, the file as it was and
    /// no write temporary left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_commit_job_held_before_its_issue_point_is_busy_by_the_deadline() {
        let fx = Arc::new(fixture());
        let label = "a commit job before its issue point";
        let hold = crate::path_gate::http::files::issue_point_hold::set_before;
        let seen = commit_job_held_past_the_deadline(&fx, label, "held.md", "new\n", hold).await;
        assert_eq!(
            seen,
            (true, Some(busy()), true, Some("busy"), 0, true, vec![]),
            "{label}: (parked, the answer by the deadline and its slack, the write ended, what \
             the job answered, the path's holders and waiters once let go, the file as it was, \
             the temporaries left)"
        );
    }

    /// A hosted write of the file's own bytes whose commit job is held after
    /// its look at the file's stat and before the read that finds the body
    /// equal, past the deadline: the call is busy by the deadline, the job
    /// still held. Let go after the call answered, the job finds the
    /// deadline passed and answers busy itself, not the equal body; it ends,
    /// its path let go and the file as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_commit_job_held_before_an_equal_body_is_busy_by_the_deadline() {
        let fx = Arc::new(fixture());
        let label = "a commit job before an equal body";
        let hold = crate::path_gate::http::files::after_preflight_hold::set;
        let seen = commit_job_held_past_the_deadline(&fx, label, "equal.md", "cold\n", hold).await;
        assert_eq!(
            seen,
            (true, Some(busy()), true, Some("busy"), 0, true, vec![]),
            "{label}: (parked, the answer by the deadline and its slack, the write ended, what \
             the job answered, the path's holders and waiters once let go, the file as it was, \
             the temporaries left)"
        );
    }

    /// A hosted write of the file's own bytes whose call's flag is set while
    /// its commit job is held before the read that finds the body equal, well
    /// before the deadline: let go, the job reads the flag before it answers
    /// the equal body, and the call is cancelled, not answered written; the
    /// path is let go and the file is as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_equal_body_whose_flag_is_set_before_its_answer_is_cancelled() {
        let fx = Arc::new(fixture());
        fx.put("flag.md", "same\n");
        let before = (fx.text("flag.md"), fx.mtime_ns("flag.md"));
        let (step, reached, release) = held_step();
        crate::path_gate::http::files::after_preflight_hold::set(
            fx.workspace.root(),
            "flag.md",
            step,
        );
        let (cancel, writing) = spawn_write(&fx, "flag.md", "same\n", None);
        let parked = tokio::time::timeout(BOUND, reached)
            .await
            .is_ok_and(|reached| reached.is_ok());
        cancel.store(true, Ordering::SeqCst);
        let _ = release.send(());
        let written = tokio::time::timeout(BOUND, writing).await.ok().map(ended);
        let users = let_go(&fx, "flag.md").await;
        let unchanged = (fx.text("flag.md"), fx.mtime_ns("flag.md")) == before;
        assert_eq!(
            (parked, written, users, unchanged),
            (
                true,
                Some(answer(&Err(HostedTextError::Cancelled))),
                0,
                true
            ),
            "an equal body whose flag is set before its answer: (parked, the answer, the \
             path's holders and waiters once let go, the file as it was)"
        );
    }

    /// A hosted write into folders the path lacks whose commit job is held
    /// before its issue point, past the deadline: the call is busy by the
    /// deadline, the folders it made still there while the job holds its
    /// temporary in them. Once the job ends, the write takes them back and
    /// only then lets their provisional hold go, though its call has
    /// answered: the folders are still provisional when the take-back of the
    /// last of them has run, no folder is left, the path is let go and none
    /// of the folders is provisional.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_write_that_gave_up_takes_back_its_folders_once_its_job_ends() {
        let fx = Arc::new(fixture());
        let rel = "top/leaf/item.md";
        let made_folders = ["top".to_owned(), "top/leaf".to_owned()];
        let (step, reached, release) = held_step();
        crate::path_gate::http::files::issue_point_hold::set_before(fx.workspace.root(), rel, step);
        let (held_tx, mut held_at_take_back) = tokio::sync::oneshot::channel();
        crate::path_gate::http::files::take_back_hold::set(
            fx.workspace.root(),
            "top",
            Box::new({
                let (folders, made) = (
                    Arc::clone(&fx.state.workspace.provisional),
                    made_folders.clone(),
                );
                move || {
                    let _ = held_tx.send(!folders.settled_since(folders.mark(), &made));
                }
            }),
        );
        let end = on_write_end(&fx, rel);
        let start = tokio::time::Instant::now();
        let (_, writing) = spawn_write(&fx, rel, "new\n", None);
        let parked = tokio::time::timeout(BOUND, reached)
            .await
            .is_ok_and(|reached| reached.is_ok());
        let label = "a commit job in folders it made";
        let (answered, writing) = by_deadline(label, start, writing).await;
        let made = fx.root.path().join("top/leaf").is_dir();
        let _ = release.send(());
        to_its_end(writing).await;
        let ended = write_ended(end).await;
        let users = let_go(&fx, rel).await;
        let folders = &fx.state.workspace.provisional;
        let settled = folders.settled_since(folders.mark(), &made_folders);
        assert_eq!(
            (
                parked,
                answered,
                made,
                ended,
                held_at_take_back.try_recv().ok(),
                fx.root.path().join("top").exists(),
                users,
                settled
            ),
            (true, Some(busy()), true, true, Some(true), false, 0, true),
            "{label}: (parked, the answer by the deadline and its slack, the folders there \
             then, the write ended, the folders provisional once the take-back of the top one \
             ran, the top folder left, the path's holders and waiters once let go, no folder \
             provisional)"
        );
    }

    /// A hosted write whose commit job is handed over only once the call's
    /// deadline has passed, as a job the pool starts late: the job looks at
    /// nothing (neither the file's stat nor its bytes) and the call is busy,
    /// nothing written, the path let go and no write temporary left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_commit_job_handed_over_past_the_deadline_looks_at_nothing() {
        let fx = Arc::new(fixture());
        fx.put("late.md", "cold\n");
        let before = (fx.text("late.md"), fx.mtime_ns("late.md"));
        let looked = Arc::new(AtomicBool::new(false));
        crate::path_gate::http::files::after_preflight_hold::set(
            fx.workspace.root(),
            "late.md",
            Box::new({
                let looked = Arc::clone(&looked);
                move || looked.store(true, Ordering::SeqCst)
            }),
        );
        let (step, reached, release) = held_step();
        crate::path_gate::http::files::commit_handover_hold::set(
            fx.workspace.root(),
            "late.md",
            step,
        );
        let end = on_write_end(&fx, "late.md");
        let (_, writing) = spawn_write(&fx, "late.md", "new\n", None);
        let parked = tokio::time::timeout(BOUND, reached)
            .await
            .is_ok_and(|reached| reached.is_ok());
        // The call took its deadline before its write reached the hold, so a
        // deadline counted from there has passed for the call as well.
        let parked_at = tokio::time::Instant::now();
        tokio::time::sleep_until(parked_at + HOSTED_ISSUE_WAIT).await;
        let _ = release.send(());
        let written = tokio::time::timeout(BOUND, writing).await.ok().map(ended);
        let ended = write_ended(end).await;
        let users = let_go(&fx, "late.md").await;
        let unchanged = (fx.text("late.md"), fx.mtime_ns("late.md")) == before;
        assert_eq!(
            (
                parked,
                written,
                looked.load(Ordering::SeqCst),
                ended,
                users,
                unchanged,
                temporaries(fx.root.path())
            ),
            (true, Some(busy()), false, true, 0, true, vec![]),
            "a commit job handed over past the deadline: (parked, the answer, the job looked \
             at the file, the write ended, the path's holders and waiters once let go, the \
             file as it was, the temporaries left)"
        );
    }

    /// A hosted write whose commit job read the call's flag and deadline
    /// before the deadline passed and is held there, before it takes the
    /// write's issue, past the deadline: the call gives the issue up and is
    /// busy by the deadline. Let go, the job finds the issue given up,
    /// answers busy itself and publishes nothing: the file is as it was, the
    /// path let go and no write temporary left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_commit_job_held_before_its_issue_finds_it_given_up() {
        let fx = Arc::new(fixture());
        let label = "a commit job before it takes its issue";
        let hold = crate::path_gate::http::files::issue_point_hold::set_turn;
        let seen = commit_job_held_past_the_deadline(&fx, label, "turn.md", "new\n", hold).await;
        assert_eq!(
            seen,
            (true, Some(busy()), true, Some("busy"), 0, true, vec![]),
            "{label}: (parked, the answer by the deadline and its slack, the write ended, what \
             the job answered, the path's holders and waiters once let go, the file as it was, \
             the temporaries left)"
        );
    }

    /// One refused arm of a drawing's write: what it answered, whether the
    /// scene, its version and the file are as they were, and the frames
    /// the canvas heard.
    type Refused = (&'static str, String, bool, Vec<String>);

    /// What a hosted write of `body` over the drawing `canvas` is attached
    /// to, naming `base` and `mtime_ns`, answers, as a refused arm.
    async fn drawing_refused(
        fx: &Fixture,
        canvas: &SceneAttachHandle,
        frames: &mut UnboundedReceiver<String>,
        label: &'static str,
        body: &str,
        base: Option<HostedBase>,
        mtime_ns: Option<i64>,
    ) -> Refused {
        let rel = canvas.session().path.clone();
        let before = scene_kept(fx, canvas.session(), &rel);
        let written = fx.write(&rel, body, base, mtime_ns).await;
        let unchanged = scene_kept(fx, canvas.session(), &rel) == before;
        (label, answer(&written), unchanged, heard(frames))
    }

    /// A hosted write over a live drawing takes the body as the drawing's
    /// file stands: a clean session takes it as one scene update and writes
    /// it, answered with no time and no base; a dirty one merges it with the
    /// element a canvas pushed, keeping both in the scene and the file. A
    /// body that changes the field a canvas changed, a time other than the
    /// session's token, and a file another program rewrote before the
    /// session met it are each the write conflict naming that token; a base
    /// is stale with none to name; editors a close holds frozen are busy; a
    /// body that is no scene is chan-llm's tool error, and one past the
    /// session's budget its too-large error, naming a scene; a scene job
    /// that panics, before its issue point or past it, is the job's failure
    /// in its words; and, on Unix, a look at the path that fails (a folder
    /// on the way that is a file) is the workspace's error as chan-llm
    /// converts it. In each refusal the scene, its version, the file and the
    /// canvas's frames are as they were.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosted_drawing_writes_judge_the_file_and_merge_dirty_scenes() {
        let fx = fixture();
        let x = element("x", 1, 1, "a1");
        let (y, z) = (element("y", 1, 2, "a2"), element("z", 1, 3, "a3"));
        let untimed = answer(&Ok(HostedWritten {
            mtime_ns: None,
            applied_base: None,
        }));

        fx.put("clean.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (clean, mut clean_frames) = canvas(&fx, "clean.excalidraw").await;
        let body = scene_of(&[x.clone(), y.clone()]);
        let written = fx.write("clean.excalidraw", &body, None, None).await;
        let view = clean.session().http_read_view().content;
        let file = fx.text("clean.excalidraw");
        let clean_arm = (
            answer(&written),
            drawn(&view),
            drawn(&file),
            file == view,
            heard(&mut clean_frames),
        );

        fx.put("dirty.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (dirty, mut dirty_frames) = canvas(&fx, "dirty.excalidraw").await;
        dirty.push(vec![y.clone()], None, None).unwrap();
        heard(&mut dirty_frames);
        assert!(
            dirty.session().test_durable().3,
            "fixture: the canvas's element is unflushed"
        );
        let body = scene_of(&[x.clone(), z.clone()]);
        let written = fx.write("dirty.excalidraw", &body, None, None).await;
        let view = dirty.session().http_read_view().content;
        let file = fx.text("dirty.excalidraw");
        let dirty_arm = (
            answer(&written),
            drawn(&view),
            drawn(&file),
            file == view,
            heard(&mut dirty_frames),
        );
        assert_eq!(
            (clean_arm, dirty_arm),
            (
                (
                    untimed.clone(),
                    owned(&["x", "y"]),
                    owned(&["x", "y"]),
                    true,
                    owned(&["update", "flush"])
                ),
                (
                    untimed,
                    owned(&["x", "y", "z"]),
                    owned(&["x", "y", "z"]),
                    true,
                    owned(&["update", "flush"])
                ),
            ),
            "(a clean drawing, a dirty one): (the answer, the scene's elements, the file's, \
             the file holds the scene, the canvas's frames)"
        );

        let angled = |mut element: Value, angle: u64| {
            element["angle"] = json!(angle);
            element
        };
        let (mut seen, mut owed) = (Vec::new(), Vec::new());
        let conflict = |token: Option<i64>| {
            answer(&Err(HostedTextError::Other(LlmError::WriteConflict {
                current_mtime_ns: token,
            })))
        };

        fx.put("same.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (same, mut frames) = canvas(&fx, "same.excalidraw").await;
        same.push(vec![angled(element("x", 2, 4, "a1"), 10)], None, None)
            .unwrap();
        heard(&mut frames);
        let label = "a body changing the field a canvas changed";
        let body = scene_of(&[angled(x.clone(), 20)]);
        seen.push(drawing_refused(&fx, &same, &mut frames, label, &body, None, None).await);
        owed.push((label, conflict(same.session().token()), true, vec![]));

        let body = scene_of(&[x.clone(), y.clone()]);
        fx.put("timed.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (timed, mut frames) = canvas(&fx, "timed.excalidraw").await;
        let token = timed.session().token();
        let label = "a time other than the session's token";
        let other_time = token.map(|token| token + 1);
        seen.push(drawing_refused(&fx, &timed, &mut frames, label, &body, None, other_time).await);
        owed.push((label, conflict(token), true, vec![]));

        fx.put("theirs.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (theirs, mut frames) = canvas(&fx, "theirs.excalidraw").await;
        fx.put(
            "theirs.excalidraw",
            &scene_of(&[x.clone(), element("w", 1, 5, "a2")]),
        );
        let label = "a file another program rewrote";
        seen.push(drawing_refused(&fx, &theirs, &mut frames, label, &body, None, None).await);
        owed.push((label, conflict(theirs.session().token()), true, vec![]));

        fx.put("based.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (based, mut frames) = canvas(&fx, "based.excalidraw").await;
        let label = "a base";
        let base = Some(unlinked("based.excalidraw"));
        seen.push(drawing_refused(&fx, &based, &mut frames, label, &body, base, None).await);
        let stale = Err(HostedTextError::Stale { current_base: None });
        owed.push((label, answer(&stale), true, vec![]));

        fx.put("frozen.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (frozen, mut frames) = canvas(&fx, "frozen.excalidraw").await;
        let label = "editors frozen";
        let freeze = fx.state.workspace.scenes.freeze();
        seen.push(drawing_refused(&fx, &frozen, &mut frames, label, &body, None, None).await);
        drop(freeze);
        owed.push((label, answer(&Err(HostedTextError::Busy)), true, vec![]));

        fx.put("invalid.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (invalid, mut frames) = canvas(&fx, "invalid.excalidraw").await;
        let label = "a body that is no scene";
        let refused = drawing_refused(
            &fx,
            &invalid,
            &mut frames,
            label,
            "{not a scene",
            None,
            None,
        )
        .await;
        let tool = refused
            .1
            .starts_with("Err(Other(Tool(\"invalid excalidraw scene");
        seen.push((refused.0, tool.to_string(), refused.2, refused.3));
        owed.push((label, true.to_string(), true, vec![]));

        fx.put("large.excalidraw", &scene_of(std::slice::from_ref(&x)));
        let (large, mut frames) = canvas(&fx, "large.excalidraw").await;
        let label = "a scene past the session's budget";
        let mut padded = element("p", 1, 6, "a2");
        let limit = chan_workspace::TEXT_WRITE_LIMIT;
        padded["customData"] = json!({ "pad": "p".repeat(limit as usize) });
        let large_body = scene_of(&[x.clone(), padded]);
        let refused =
            drawing_refused(&fx, &large, &mut frames, label, &large_body, None, None).await;
        let too_large = refused
            .1
            .starts_with("Err(Other(WriteTooLarge { kind: \"scene\", size: ")
            && refused.1.ends_with(&format!(", limit: {limit} }}))"));
        let answered = if too_large {
            "the scene's too-large error".to_owned()
        } else {
            refused.1
        };
        seen.push((refused.0, answered, refused.2, refused.3));
        owed.push((
            label,
            "the scene's too-large error".to_owned(),
            true,
            vec![],
        ));

        for (label, rel, hold) in [
            (
                "a scene job that panics before its issue",
                "early.excalidraw",
                &holds::SCENE_TURN,
            ),
            (
                "a scene job that panics past its issue",
                "late.excalidraw",
                &holds::SCENE_ISSUED,
            ),
        ] {
            fx.put(rel, &scene_of(std::slice::from_ref(&x)));
            let (panicking, mut frames) = canvas(&fx, rel).await;
            hold.set(fx.root.path(), rel, || panic!("a test's scene job panics"));
            let refused =
                drawing_refused(&fx, &panicking, &mut frames, label, &body, None, None).await;
            let core = refused
                .1
                .starts_with("Err(Other(Core(\"mcp drawing write task panicked: ");
            let answered = if core {
                "the job's failure in its words".to_owned()
            } else {
                refused.1
            };
            seen.push((refused.0, answered, refused.2, refused.3));
            owed.push((
                label,
                "the job's failure in its words".to_owned(),
                true,
                vec![],
            ));
        }

        // A look that fails: the drawing's folder is a file when the job
        // looks, and is put back once the write answered.
        #[cfg(unix)]
        {
            let rel = "fold/look.excalidraw";
            std::fs::create_dir(fx.root.path().join("fold")).unwrap();
            fx.put(rel, &scene_of(std::slice::from_ref(&x)));
            let (looked, mut frames) = canvas(&fx, rel).await;
            let label = "a look at the path that fails";
            let before = scene_kept(&fx, looked.session(), rel);
            let (folder, aside) = (
                fx.root.path().join("fold"),
                fx.root.path().join("fold.aside"),
            );
            holds::SCENE_LOOK.set(fx.root.path(), rel, {
                let (folder, aside) = (folder.clone(), aside.clone());
                move || {
                    std::fs::rename(&folder, &aside).unwrap();
                    std::fs::write(&folder, "a file\n").unwrap();
                }
            });
            let written = fx.write(rel, &body, None, None).await;
            let failed = fx.workspace.classify_workspace_path(rel).map(|_| ());
            std::fs::remove_file(&folder).unwrap();
            std::fs::rename(&aside, &folder).unwrap();
            let unchanged = scene_kept(&fx, looked.session(), rel) == before;
            seen.push((label, answer(&written), unchanged, heard(&mut frames)));
            let owed_error = match failed {
                Err(error) => answer(&Err(super::other(error))),
                Ok(()) => "the look at a folder that is a file did not fail".to_owned(),
            };
            owed.push((label, owed_error, true, vec![]));
        }

        assert_eq!(
            seen, owed,
            "a refused drawing write: (the answer, or for a body that is no scene, one past \
             the budget or a job that panics whether it is the tool error, the too-large error \
             or the job's failure, scene, version and file as they were, the canvas's frames)"
        );
    }

    /// The admit a hosted call holds and the source that minted it. Only the
    /// adapter mints a hosted admit, from its call's snapshot and for the
    /// tool that was called, and the operation it reaches refuses it where
    /// it is another tenant's, another tool's or of a generation the gate
    /// has left. The operations a route's row runs refuse a hosted admit,
    /// and the hosted operations refuse a row's. No flusher, reconciler or
    /// reaper runs on these tenants, so a tenant's admission log holds what
    /// its calls and requests admitted and nothing else.
    mod admit_source {
        use axum::body::Body;
        use axum::http::{HeaderMap, Request, StatusCode};
        use axum::response::Response;
        use tower::ServiceExt;

        use super::super::{Frame, HostedRead, IDENTITY};
        use super::*;
        use crate::path_gate::endpoint::{GetFsPath, PutFsPath};
        use crate::path_gate::files::{
            GetFsPathArms, GetFsPathInput, PutFsPathArms, PutFsPathInput, PutWrite, ReadFileInput,
            ReadFileQuery, WriteFileQuery,
        };
        use crate::path_gate::http::Assembly;
        use crate::path_gate::op::{Admit, ReadFile};
        use crate::path_gate::witness::AdmissionRecord;
        use crate::path_gate::{top_level, Op, Row};
        use crate::route_authority::{Branch, TenantTable};
        use crate::self_writes::WritePreconditions;

        /// The file every test here reads and writes.
        const NOTE: &str = "note.md";

        /// The row of the workspace's table that reads a file and the one
        /// that writes it.
        const FS_PATH: &str = "/api/fs/{*path}";

        /// A hosted operation's answer to an admit it refuses, as `{:?}`
        /// prints it.
        fn identity() -> String {
            let refusal = HostedTextError::Other(LlmError::Core(IDENTITY.into()));
            format!("{:?}", Err::<(), _>(refusal))
        }

        /// What a route's operation answers an admit it refuses.
        async fn assert_identity_refused(response: Response, name: &str) {
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{name}"
            );
            assert_eq!(
                body_json(response).await,
                json!({"error": "operation identity mismatch"}),
                "{name}"
            );
        }

        async fn body_json(response: Response) -> Value {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        /// Every admission the tenant's gate granted so far.
        fn admissions(fx: &Fixture) -> Vec<AdmissionRecord> {
            fx.state.workspace.gate.test_witness().admissions()
        }

        /// What the adapter binds of a read of a call's frame from its
        /// start.
        fn read_of(frame: Frame) -> ReadFileInput {
            ReadFileInput::Hosted(HostedRead { frame, offset: 0 })
        }

        /// What the adapter binds of a write of `content` that names
        /// neither a base nor a time.
        fn write_of(content: &str) -> impl FnOnce(Frame) -> WriteFileInput {
            let content = content.to_owned();
            move |frame| {
                WriteFileInput::Hosted(HostedWrite {
                    frame,
                    content,
                    base: None,
                    mtime_ns: None,
                    cancel: Arc::new(AtomicBool::new(false)),
                })
            }
        }

        /// What the read row's handler binds of a request for the note.
        fn read_request() -> GetFsPathInput {
            GetFsPathInput {
                path: NOTE.to_owned(),
                query: ReadFileQuery::default(),
                headers: HeaderMap::new(),
            }
        }

        /// The admit the tenant's adapter mints for a read of the note.
        fn hosted_read(fx: &Fixture) -> Admit<ReadFile> {
            let dispatched = fx
                .adapter
                .dispatch::<ReadFile>(McpTool::ReadFile, NOTE, read_of);
            dispatched.expect("the adapter dispatched the read").1
        }

        /// The admit the tenant's adapter mints for a write of `content` to
        /// the note.
        fn hosted_write(fx: &Fixture, content: &str) -> Admit<WriteFile> {
            let dispatched =
                fx.adapter
                    .dispatch::<WriteFile>(McpTool::WriteFile, NOTE, write_of(content));
            dispatched.expect("the adapter dispatched the write").1
        }

        /// One request for the note to `router`, a route of `state`'s own
        /// that a capture handler answers.
        async fn sent(state: &Arc<AppState>, router: axum::Router<Arc<AppState>>, method: &str) {
            let request = Request::builder()
                .method(method)
                .uri("/api/fs/note.md")
                .body(Body::empty())
                .expect("request");
            let response = router
                .with_state(Arc::clone(state))
                .oneshot(request)
                .await
                .expect("infallible router");
            assert_eq!(response.status(), StatusCode::OK);
        }

        /// The row a real `GET` of the note yields at the tenant's own read
        /// row: minted by the row's mint and taken by the row's extractor,
        /// in a handler registered at the row through a real assembly,
        /// which hands its row out in place of consuming it.
        async fn read_row(state: &Arc<AppState>) -> Row<GetFsPath> {
            let (handed, row) = tokio::sync::oneshot::channel();
            let handed = Arc::new(Mutex::new(Some(handed)));
            let capture = move |row: Row<GetFsPath>| {
                let handed = Arc::clone(&handed);
                async move {
                    let handed = handed.lock().unwrap().take().expect("one request");
                    let _ = handed.send(row);
                }
            };
            let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
            sent(state, assembly.get(FS_PATH, capture), "GET").await;
            row.await.expect("the handler took the row")
        }

        /// [`read_row`], for a real `PUT` of the note at the tenant's own
        /// write row.
        async fn write_row(state: &Arc<AppState>) -> Row<PutFsPath> {
            let (handed, row) = tokio::sync::oneshot::channel();
            let handed = Arc::new(Mutex::new(Some(handed)));
            let capture = move |row: Row<PutFsPath>| {
                let handed = Arc::clone(&handed);
                async move {
                    let handed = handed.lock().unwrap().take().expect("one request");
                    let _ = handed.send(row);
                }
            };
            let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
            sent(state, assembly.put(FS_PATH, capture), "PUT").await;
            row.await.expect("the handler took the row")
        }

        /// The admit of a read of the note that a real request to the
        /// tenant's read row yields through the row's own resolver.
        async fn row_read(state: &Arc<AppState>) -> Admit<ReadFile> {
            match read_row(state).await.resolve(read_request()).await {
                GetFsPathArms::Workspace(admit) => admit,
                _ => panic!("a read that names no root takes the Workspace arm"),
            }
        }

        /// The admit of a write of `body` to the note that a real request
        /// to the tenant's write row yields through the row's own resolver.
        async fn row_write(state: &Arc<AppState>, body: &'static str) -> Admit<WriteFile> {
            let input = PutFsPathInput {
                path: NOTE.to_owned(),
                query: WriteFileQuery::default(),
                body: Body::from(body),
            };
            match write_row(state).await.resolve(input).await {
                PutFsPathArms::Workspace(admit) => admit,
                _ => panic!("a write that names no root takes the Workspace arm"),
            }
        }

        /// The admit a real request's read row lets out down its Workspace
        /// arm on the input the tenant's adapter binds to a read of the
        /// note: an admit a row minted over a hosted call's own input, which
        /// code of the gate's own tree could make and no route can.
        async fn row_read_on_a_hosted_input(fx: &Fixture) -> Admit<ReadFile> {
            let Ok(hosted) = hosted_read(fx).verify(&fx.state.workspace) else {
                panic!("the tenant's own hosted admit names the read");
            };
            let row = read_row(&fx.state).await;
            match row.admit_arm::<ReadFile>(Branch::Workspace, hosted.input) {
                Ok(admit) => admit,
                Err(_) => panic!("the read row's Workspace arm runs the read"),
            }
        }

        /// [`row_read_on_a_hosted_input`], for a write of `content` at the
        /// tenant's write row.
        async fn row_write_on_a_hosted_input(fx: &Fixture, content: &str) -> Admit<WriteFile> {
            let Ok(hosted) = hosted_write(fx, content).verify(&fx.state.workspace) else {
                panic!("the tenant's own hosted admit names the write");
            };
            let row = write_row(&fx.state).await;
            match row.admit_arm::<WriteFile>(Branch::Workspace, hosted.input) {
                Ok(admit) => admit,
                Err(_) => panic!("the write row's Workspace arm runs the write"),
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_writes_admissions_carry_its_calls_origin() {
            use crate::path_gate::op::Source;
            use crate::path_gate::witness::Origin;
            use crate::route_authority::OpId;

            let fx = fixture();
            fx.put(NOTE, "one\n");
            let tenant = &fx.state.workspace;
            let own = hosted_write(&fx, "written\n");
            let written = top_level(tenant.op_hosted_write(&fx.state, own)).await;
            assert!(written.is_ok(), "{written:?}");
            let log = tenant.gate.test_witness();
            let records = log.admission_origins();
            let Some((
                Origin::Request {
                    source:
                        Source::Mcp {
                            tool: McpTool::WriteFile,
                            nonce,
                        },
                    op: OpId::WriteFile,
                },
                _,
            )) = records.first()
            else {
                panic!("missing hosted write: {records:?}");
            };
            assert_eq!(log.admissions_of(*nonce), log.admissions());
            assert!(records
                .iter()
                .all(|(origin, record)| origin == &records[0].0
                    && record.op == Op::Write
                    && record.keys.iter().any(|key| key == NOTE)));
            assert_eq!(fx.text(NOTE), "written\n");
        }

        /// Two tenants in one generation: a hosted read's admit and a
        /// hosted write's that one tenant's adapter minted, handed to the
        /// other's operations, are refused as an invariant broken, with
        /// nothing admitted at either gate, no file read and none written,
        /// and neither store touched. The tenant's own admits, minted the
        /// same way, read the note under one admission and write it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_operation_refuses_an_admit_another_tenant_minted() {
            let (ours, theirs) = (fixture(), fixture());
            let tenant = &ours.state.workspace;
            let generation = tenant.gate.test_generation();
            assert_eq!(generation, theirs.state.workspace.gate.test_generation());
            ours.put(NOTE, "ours\n");
            theirs.put(NOTE, "theirs\n");
            let stores = (ours.store(), theirs.store());

            let foreign = hosted_read(&theirs);
            let read = top_level(tenant.op_hosted_read(&ours.state, foreign)).await;
            assert_eq!(read_answer(read), identity());
            let foreign = hosted_write(&theirs, "new\n");
            let written = top_level(tenant.op_hosted_write(&ours.state, foreign)).await;
            assert_eq!(answer(&written), identity());
            assert_eq!(admissions(&ours), []);
            assert_eq!(admissions(&theirs), []);
            assert_eq!((ours.cold_reads(NOTE), theirs.cold_reads(NOTE)), (0, 0));
            assert_eq!(
                (ours.text(NOTE), theirs.text(NOTE)),
                ("ours\n".to_owned(), "theirs\n".to_owned())
            );
            assert!(
                (ours.store(), theirs.store()) == stores,
                "a refused admit left a record in a store"
            );

            let own = hosted_read(&ours);
            let read = top_level(tenant.op_hosted_read(&ours.state, own)).await;
            assert_eq!(
                read.map(|page| page.content)
                    .map_err(|error| format!("{error:?}")),
                Ok("ours\n".to_owned())
            );
            let read_once = AdmissionRecord {
                op: Op::Read,
                keys: vec![NOTE.to_owned()],
                generation,
            };
            assert_eq!(admissions(&ours), std::slice::from_ref(&read_once));
            let own = hosted_write(&ours, "written\n");
            let written = top_level(tenant.op_hosted_write(&ours.state, own)).await;
            assert!(written.is_ok(), "{written:?}");
            assert_eq!(ours.text(NOTE), "written\n");
            let log = admissions(&ours);
            let (first, writes) = log.split_first().expect("the read's admission");
            assert_eq!(first, &read_once);
            assert!(
                !writes.is_empty()
                    && writes.iter().all(|record| record.op == Op::Write
                        && record.generation == generation
                        && record.keys.iter().any(|key| key == NOTE)),
                "the write's admissions: {writes:?}"
            );
            assert_eq!(admissions(&theirs), []);
        }

        /// Two tenants in one generation, each holding the note: a hosted
        /// read's admit and a hosted write's that the tenant's own adapter
        /// minted, handed to its own operations with the other tenant's
        /// state, are refused as an invariant broken before the call looks
        /// at anything: nothing is admitted at either gate, no cold read
        /// runs, and neither text nor either store changes. The same
        /// admits' likes, with the tenant's own state, read the tenant's
        /// note and write it. No call hands an operation another tenant's
        /// state; the test does.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_operation_runs_on_no_other_tenants_state() {
            let (ours, theirs) = (fixture(), fixture());
            let tenant = &ours.state.workspace;
            let generation = tenant.gate.test_generation();
            assert_eq!(generation, theirs.state.workspace.gate.test_generation());
            ours.put(NOTE, "ours\n");
            theirs.put(NOTE, "theirs\n");
            let stores = (ours.store(), theirs.store());

            let own = hosted_read(&ours);
            let read = top_level(tenant.op_hosted_read(&theirs.state, own)).await;
            assert_eq!(read_answer(read), identity());
            let own = hosted_write(&ours, "new\n");
            let written = top_level(tenant.op_hosted_write(&theirs.state, own)).await;
            assert_eq!(answer(&written), identity());
            assert_eq!(admissions(&ours), []);
            assert_eq!(admissions(&theirs), []);
            assert_eq!((ours.cold_reads(NOTE), theirs.cold_reads(NOTE)), (0, 0));
            assert_eq!(
                (ours.text(NOTE), theirs.text(NOTE)),
                ("ours\n".to_owned(), "theirs\n".to_owned())
            );
            assert!(
                (ours.store(), theirs.store()) == stores,
                "a refused admit left a record in a store"
            );

            let own = hosted_read(&ours);
            let read = top_level(tenant.op_hosted_read(&ours.state, own)).await;
            assert_eq!(
                read.map(|page| page.content)
                    .map_err(|error| format!("{error:?}")),
                Ok("ours\n".to_owned())
            );
            let own = hosted_write(&ours, "written\n");
            let written = top_level(tenant.op_hosted_write(&ours.state, own)).await;
            assert!(written.is_ok(), "{written:?}");
            assert_eq!(
                (ours.text(NOTE), theirs.text(NOTE)),
                ("written\n".to_owned(), "theirs\n".to_owned())
            );
            assert!(
                admissions(&ours)
                    .iter()
                    .all(|record| record.generation == generation),
                "the tenant's own calls admit in its generation"
            );
            assert_eq!(admissions(&theirs), []);
            assert_eq!(theirs.cold_reads(NOTE), 0);
        }

        /// An admit the adapter minted for one tool, handed to the
        /// operation of the other: refused as an invariant broken, with
        /// nothing admitted, read or written. The tool is named where the
        /// call is dispatched, so the adapter's own calls, each minted for
        /// the tool that was called, read the note and write it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_operation_refuses_an_admit_minted_for_the_other_tool() {
            let fx = fixture();
            fx.put(NOTE, "kept\n");
            let tenant = &fx.state.workspace;
            let for_a_write = fx
                .adapter
                .dispatch::<ReadFile>(McpTool::WriteFile, NOTE, read_of);
            let (_state, for_a_write) = for_a_write.expect("the adapter dispatched the call");
            let for_a_read =
                fx.adapter
                    .dispatch::<WriteFile>(McpTool::ReadFile, NOTE, write_of("new\n"));
            let (_state, for_a_read) = for_a_read.expect("the adapter dispatched the call");

            let read = top_level(tenant.op_hosted_read(&fx.state, for_a_write)).await;
            let written = top_level(tenant.op_hosted_write(&fx.state, for_a_read)).await;
            assert_eq!(
                (read_answer(read), answer(&written)),
                (identity(), identity())
            );
            assert_eq!(admissions(&fx), []);
            assert_eq!(
                (fx.cold_reads(NOTE), fx.text(NOTE)),
                (0, "kept\n".to_owned())
            );

            assert_eq!(fx.page(NOTE, 0).await.content, "kept\n");
            let written = fx.write(NOTE, "new\n", None, None).await;
            assert!(written.is_ok(), "{written:?}");
            assert_eq!(fx.text(NOTE), "new\n");
        }

        /// The operations a route's row runs, handed an admit the tenant's
        /// own adapter minted for the same operation: refused, 500
        /// `operation identity mismatch`, with nothing admitted, read or
        /// written, whether the admit binds what the adapter binds or what
        /// a route's handler binds, which the input alone would let
        /// through. The row's own admits read the note and write it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_route_operation_refuses_an_admit_a_hosted_call_minted() {
            let fx = fixture();
            fx.put(NOTE, "kept\n");
            let state = &fx.state;
            let tenant = &state.workspace;

            let over_a_request =
                fx.adapter
                    .dispatch::<ReadFile>(McpTool::ReadFile, NOTE, |_frame| {
                        ReadFileInput::Http(read_request())
                    });
            let (_state, over_a_request) = over_a_request.expect("the adapter dispatched");
            let reads = [
                ("a read on a hosted call's input", hosted_read(&fx)),
                ("a read on a request's input", over_a_request),
            ];
            for (name, admit) in reads {
                let response = top_level(tenant.op_read_file(state, admit)).await;
                assert_identity_refused(response, name).await;
            }

            let over_a_request =
                fx.adapter
                    .dispatch::<WriteFile>(McpTool::WriteFile, NOTE, |_frame| {
                        WriteFileInput::Http(PutWrite {
                            path: NOTE.to_owned(),
                            preconditions: WritePreconditions::default(),
                            body: Body::from("new\n"),
                        })
                    });
            let (_state, over_a_request) = over_a_request.expect("the adapter dispatched");
            let writes = [
                (
                    "a write on a hosted call's input",
                    hosted_write(&fx, "new\n"),
                ),
                ("a write on a request's input", over_a_request),
            ];
            for (name, admit) in writes {
                let response = top_level(tenant.op_write_file(state, admit)).await;
                assert_identity_refused(response, name).await;
            }
            assert_eq!(admissions(&fx), []);
            assert_eq!(fx.text(NOTE), "kept\n");

            let own = row_read(state).await;
            let response = top_level(tenant.op_read_file(state, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_json(response).await["content"], "kept\n");
            let own = row_write(state, "written\n").await;
            let response = top_level(tenant.op_write_file(state, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(fx.text(NOTE), "written\n");
        }

        /// Each hosted operation, handed an admit a real request's row of
        /// the same tenant minted for the same operation: refused as an
        /// invariant broken, with nothing admitted, read or written,
        /// whether the admit binds what the row's resolver binds or a
        /// hosted call's own input, which the input alone would let
        /// through.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_operation_refuses_an_admit_a_route_minted() {
            let fx = fixture();
            fx.put(NOTE, "kept\n");
            let state = &fx.state;
            let tenant = &state.workspace;

            let reads = [
                ("a read on a request's input", row_read(state).await),
                (
                    "a read on a hosted call's input",
                    row_read_on_a_hosted_input(&fx).await,
                ),
            ];
            for (name, admit) in reads {
                let read = top_level(tenant.op_hosted_read(state, admit)).await;
                assert_eq!(read_answer(read), identity(), "{name}");
            }
            let writes = [
                (
                    "a write on a request's input",
                    row_write(state, "new\n").await,
                ),
                (
                    "a write on a hosted call's input",
                    row_write_on_a_hosted_input(&fx, "new\n").await,
                ),
            ];
            for (name, admit) in writes {
                let written = top_level(tenant.op_hosted_write(state, admit)).await;
                assert_eq!(answer(&written), identity(), "{name}");
            }
            assert_eq!(admissions(&fx), []);
            assert_eq!(
                (fx.cold_reads(NOTE), fx.text(NOTE)),
                (0, "kept\n".to_owned())
            );
        }

        /// Neither surface has document lineage. A generation change takes
        /// precedence over judging the base, even after the entry check.
        async fn check_base_after_generation_change(fx: &Fixture, path: &str, content: &str) {
            let (state, admit) = fx
                .adapter
                .dispatch::<WriteFile>(McpTool::WriteFile, path, |frame| {
                    WriteFileInput::Hosted(HostedWrite {
                        frame,
                        content: content.to_owned(),
                        base: Some(unlinked(path)),
                        mtime_ns: None,
                        cancel: Arc::new(AtomicBool::new(false)),
                    })
                })
                .expect("the adapter dispatched the write");
            let gate = Arc::clone(&state.workspace.gate);
            gate.test_advance_generation();
            let at_entry = top_level(state.workspace.op_hosted_write(&state, admit)).await;
            let task = holds::answered(fx.root.path(), path);

            holds::SNAPSHOT.set(fx.root.path(), path, move || gate.test_advance_generation());
            let after_entry = fx.write(path, content, Some(unlinked(path)), None).await;
            assert_eq!(
                (answer(&at_entry), answer(&after_entry)),
                (busy(), busy()),
                "{path} before entry and after the snapshot"
            );
            assert_eq!(task, None, "a call stale at entry starts no write task");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_write_with_a_base_is_busy_after_a_generation_change_on_disk() {
            let fx = fixture();
            fx.put(NOTE, "kept\n");
            check_base_after_generation_change(&fx, NOTE, "new\n").await;
            assert_eq!(fx.text(NOTE), "kept\n");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_write_with_a_base_is_busy_after_a_generation_change_on_a_live_drawing() {
            let fx = fixture();
            let path = "g.excalidraw";
            fx.put(path, &drawing(&["x"]));
            let (scene, mut frames) = canvas(&fx, path).await;
            let before = scene_kept(&fx, scene.session(), path);
            check_base_after_generation_change(&fx, path, &drawing(&["x", "y"])).await;
            assert_eq!(scene_kept(&fx, scene.session(), path), before);
            assert!(heard(&mut frames).is_empty());
        }

        /// A hosted admit runs in the generation of its call's snapshot,
        /// which it carries: where the gate began a new generation since
        /// the call was dispatched, the gate open and the workspace alive,
        /// the read and the write are each busy, the read reading nothing
        /// and the write writing nothing.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_admit_runs_in_the_generation_of_its_calls_snapshot() {
            let fx = fixture();
            fx.put(NOTE, "kept\n");
            let tenant = &fx.state.workspace;
            let (read, write) = (hosted_read(&fx), hosted_write(&fx, "new\n"));
            tenant.gate.test_advance_generation();
            let read = top_level(tenant.op_hosted_read(&fx.state, read)).await;
            let written = top_level(tenant.op_hosted_write(&fx.state, write)).await;
            assert_eq!((read_answer(read), answer(&written)), (busy(), busy()));
            assert_eq!(
                (fx.cold_reads(NOTE), fx.text(NOTE)),
                (0, "kept\n".to_owned())
            );
        }

        /// A hosted read and a hosted write whose calls were dispatched
        /// before the gate began a new generation, the gate open and the
        /// workspace alive, are each refused before admission. Both are
        /// busy, nothing is read cold, the file is as it was, and the gate
        /// granted no admission of the note at all.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_call_of_an_advanced_generation_is_refused_before_admission() {
            let fx = fixture();
            fx.put(NOTE, "kept\n");
            let tenant = &fx.state.workspace;
            let (read, write) = (hosted_read(&fx), hosted_write(&fx, "new\n"));
            tenant.gate.test_advance_generation();
            let read = top_level(tenant.op_hosted_read(&fx.state, read)).await;
            let written = top_level(tenant.op_hosted_write(&fx.state, write)).await;
            assert_eq!((read_answer(read), answer(&written)), (busy(), busy()));
            assert_eq!(
                (fx.cold_reads(NOTE), fx.text(NOTE)),
                (0, "kept\n".to_owned())
            );
            let of_the_note: Vec<AdmissionRecord> = admissions(&fx)
                .into_iter()
                .filter(|record| record.keys.iter().any(|key| key == NOTE))
                .collect();
            assert_eq!(of_the_note, [], "no admission of the note was granted");
        }
    }
}
