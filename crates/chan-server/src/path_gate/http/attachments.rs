//! POST /api/attachments: multipart upload from the editor.
//!
//! The frontend sends one part named `file` and an explicit destination
//! directory. We slugify the original filename and retry occupied names
//! with numbered suffixes. Workspace uploads admit each name separately;
//! draft uploads hold a draft lifetime permit and use its file facade.
//! Both paths use exclusive publication and return a tagged file identity.
//!
//! `dir` is the active document's parent, including an explicit empty
//! value for a user-root document. A draft destination also carries
//! `root=draft` and its current `draft_id`, as parts of the form. The query
//! carries the window alone: a query `root` other than `workspace`, or any
//! query `draft_id`, is refused. Missing document context has no implicit
//! target.
//!
//! The row's resolver reads the form to its end, judges it and sends the
//! request down one of two arms, each with the admit of its operation bound
//! to what the form named ([`Attachment`]): the upload beside a document of
//! the workspace ([`TenantWorkspace::op_attach_file`]) or the upload into a
//! draft ([`TenantWorkspace::op_draft_attach`]). The upload into a draft
//! admits no path at the gate: it reads the cell once for its workspace, in
//! the generation its admit was minted in
//! ([`TenantWorkspace::with_cell_in`]), lets the cell go, and judges the
//! gate's life once more immediately before each write to the draft store,
//! in the job that writes. A gate that closed or left the admit's
//! generation refuses it as busy at either point, with nothing written.

use std::sync::Arc;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chan_workspace::{AtomicWriteKind, ChanError, Workspace};

use super::row::resolver::Resolver;
use crate::error::{err, err_from, err_state};
use crate::extract::Multipart;
use crate::path_gate::doc_sessions::Destination;
use crate::path_gate::endpoint::PostAttachments;
use crate::path_gate::http::files::{
    admit_create, draft_event, editors_closing, editors_frozen_response, make_folders,
    take_back_folders,
};
use crate::path_gate::op::{Admit, AttachFile, DraftAttach};
#[cfg(test)]
use crate::path_gate::op::{Source, TypedOp};
#[cfg(test)]
use crate::path_gate::witness::{Effect, EffectRecord, Step};
use crate::path_gate::{Row, TenantWorkspace};
use crate::route_authority::Branch;
use crate::routes::files::{session_path, FileIdentity, FileRoot, MutationWindowQuery};
use crate::routes::{run_blocking, run_to_end};
use crate::signal::now_unix_secs;
use crate::state::AppState;
use crate::util::{slugify_for_filename, split_filename};

/// One attachment as its request's form named it, read to its end and
/// judged: what each arm of the upload runs on. Only the row's resolver
/// builds one, so an operation is handed the target the resolver judged and
/// no other.
pub(crate) struct Attachment {
    /// The request's query, which names the window the upload is for.
    window: MutationWindowQuery,
    /// The directory the form names: the parent of the document in the
    /// workspace, empty for the root, or the name of the draft.
    dir: String,
    /// The draft's lifetime id: one that is not empty for an attachment of
    /// a draft, and none for an attachment of the workspace.
    draft_id: Option<String>,
    /// The slug of the uploaded name's stem, `file` where the slug is empty.
    stem: String,
    /// The uploaded name's extension in lower case, empty where the name
    /// has none.
    ext: String,
    /// The uploaded bytes, which are not empty.
    bytes: Bytes,
}

/// The arms of `POST /api/attachments` on a workspace tenant.
pub(crate) enum PostAttachmentsArms {
    /// A file beside a document of the workspace: the admit of its upload,
    /// which holds the attachment.
    Workspace(Admit<AttachFile>),
    /// A file of a draft: the admit of its upload, which holds the
    /// attachment.
    Draft(Admit<DraftAttach>),
    /// The request was refused before it took an arm, or the row refused
    /// the way out the resolver took: the answer.
    Refused(Response),
}

impl Resolver for PostAttachments {
    type Input = (MutationWindowQuery, Multipart);
    type Arms = PostAttachmentsArms;

    /// The form's `root` part picks the arm: the upload into a draft for
    /// `draft`, and the upload beside a document of the workspace for
    /// `workspace` or no such part. The form is read to its end first, in
    /// one walk, and judged, and what it named is bound to the arm's admit
    /// as one [`Attachment`], so the operation reads no form and writes at
    /// the target judged here.
    ///
    /// A request is refused here, with no arm taken and its row's ticket
    /// dropped unspent: where its query names a root other than the
    /// workspace's or holds a `draft_id`, before the body is read; where
    /// the body cannot be read as a form; where the form holds no `file`
    /// part or an empty one, an unknown `root`, or no `dir`; where an
    /// attachment of a draft names a `dir` that is not one draft's name, or
    /// holds no `draft_id` or an empty one; and where an attachment of the
    /// workspace holds a `draft_id`.
    async fn resolve(
        row: Row<Self>,
        (window, mut multipart): (MutationWindowQuery, Multipart),
    ) -> PostAttachmentsArms {
        // The parts carry an attachment's identity. A tag in the query would be
        // ignored below and the file written into the same-named user-root
        // directory, so it is refused before the body is read.
        if window.refuses_workspace_identity() {
            return PostAttachmentsArms::Refused(err(
                StatusCode::BAD_REQUEST,
                "an attachment's root and draft_id belong in its multipart form, not the query"
                    .into(),
            ));
        }
        // Walk every multipart field once: we want both the file and
        // its destination, and a streaming multipart parser
        // doesn't let us re-read parts. Order on the wire is up to the
        // client; pick the first `file` field we see and take the last
        // destination field (so a duplicate doesn't silently win the wrong way).
        let mut chosen: Option<(String, Bytes)> = None;
        let mut dir_override: Option<String> = None;
        let mut root_value: Option<String> = None;
        let mut draft_id: Option<String> = None;
        loop {
            match multipart.next_field().await {
                Ok(Some(field)) => {
                    let name = field.name().unwrap_or("").to_owned();
                    match name.as_str() {
                        "file" if chosen.is_none() => {
                            let filename = field.file_name().unwrap_or("").to_owned();
                            let bytes = match field.bytes().await {
                                Ok(b) => b,
                                Err(e) => {
                                    return PostAttachmentsArms::Refused(err(
                                        StatusCode::BAD_REQUEST,
                                        format!("multipart read: {e}"),
                                    ));
                                }
                            };
                            chosen = Some((filename, bytes));
                        }
                        "dir" => match field.text().await {
                            Ok(s) => dir_override = Some(s),
                            Err(e) => {
                                return PostAttachmentsArms::Refused(err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                ));
                            }
                        },
                        "root" => match field.text().await {
                            Ok(s) => root_value = Some(s),
                            Err(e) => {
                                return PostAttachmentsArms::Refused(err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                ));
                            }
                        },
                        "draft_id" => match field.text().await {
                            Ok(s) => draft_id = Some(s),
                            Err(e) => {
                                return PostAttachmentsArms::Refused(err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                ));
                            }
                        },
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    return PostAttachmentsArms::Refused(err(
                        StatusCode::BAD_REQUEST,
                        format!("multipart parse: {e}"),
                    ));
                }
            }
        }

        let Some((original, bytes)) = chosen else {
            return PostAttachmentsArms::Refused(err(
                StatusCode::BAD_REQUEST,
                "missing `file` part in multipart body".into(),
            ));
        };

        if bytes.is_empty() {
            return PostAttachmentsArms::Refused(err(StatusCode::BAD_REQUEST, "empty file".into()));
        }

        let root = match root_value.as_deref() {
            None | Some("workspace") => FileRoot::Workspace,
            Some("draft") => FileRoot::Draft,
            Some(_) => {
                return PostAttachmentsArms::Refused(err(
                    StatusCode::BAD_REQUEST,
                    "unknown attachment root".into(),
                ))
            }
        };
        let Some(dir) = dir_override else {
            return PostAttachmentsArms::Refused(err(
                StatusCode::BAD_REQUEST,
                "open or create a document before uploading an attachment".into(),
            ));
        };
        if root == FileRoot::Draft
            && (dir.is_empty()
                || dir.contains('/')
                || dir.contains('\\')
                || dir == "."
                || dir == "..")
        {
            return PostAttachmentsArms::Refused(err(
                StatusCode::BAD_REQUEST,
                "invalid draft attachment directory".into(),
            ));
        }
        if root == FileRoot::Draft && draft_id.as_deref().is_none_or(str::is_empty) {
            return PostAttachmentsArms::Refused(err(
                StatusCode::BAD_REQUEST,
                "draft_id is required for a draft attachment".into(),
            ));
        }
        if root == FileRoot::Workspace && draft_id.is_some() {
            return PostAttachmentsArms::Refused(err(
                StatusCode::BAD_REQUEST,
                "draft_id requires root=draft".into(),
            ));
        }

        // Filename: <slugified-stem>.<ext>, kept close to what the user
        // pasted / uploaded so the markdown source reads naturally. On
        // collision in the target dir, append `-1`, `-2`, ... until we
        // find a free slot. The slug step strips path separators and
        // disallowed characters so a hostile filename can't escape the
        // chosen dir. Extension is lowercased so the browser's
        // content-type sniffer agrees with the editor's render.
        let (stem, ext) = split_filename(&original);
        let stem_slug = slugify_for_filename(stem);
        let stem_or_default = if stem_slug.is_empty() {
            "file".to_string()
        } else {
            stem_slug
        };
        let ext = ext.map(|e| e.to_ascii_lowercase()).unwrap_or_default();

        let attachment = Attachment {
            window,
            dir,
            draft_id,
            stem: stem_or_default,
            ext,
            bytes,
        };
        if root == FileRoot::Draft {
            return match row.admit_arm::<DraftAttach>(Branch::Draft, attachment) {
                Ok(admit) => PostAttachmentsArms::Draft(admit),
                Err(refused) => PostAttachmentsArms::Refused(*refused),
            };
        }
        match row.admit_arm::<AttachFile>(Branch::Workspace, attachment) {
            Ok(admit) => PostAttachmentsArms::Workspace(admit),
            Err(refused) => PostAttachmentsArms::Refused(*refused),
        }
    }
}

/// The last attempt at a name for an attachment. Every attempt before it
/// tries the uploaded name's slug, bare and then with the attempt's number;
/// this one tries the slug with the time.
const LAST_ATTEMPT: u32 = 1001;

/// The path attempt `attempt` tries for an attachment in `dir`: the slug
/// `stem`, suffixed as the attempt says, with the extension `ext` where
/// there is one.
fn candidate(stem: &str, ext: &str, dir: &str, attempt: u32) -> String {
    let mut name = match attempt {
        0 => stem.to_owned(),
        LAST_ATTEMPT => format!("{stem}-{}", now_unix_secs()),
        n => format!("{stem}-{n}"),
    };
    if !ext.is_empty() {
        name.push('.');
        name.push_str(ext);
    }
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
impl TenantWorkspace {
    /// Note in the tenant's witness log that the draft attachment whose
    /// admit was minted at `source`, in `generation`, holds `pin`.
    fn record_attach_pin(&self, source: Source, generation: u64, pin: &chan_workspace::DraftPin) {
        let record = EffectRecord {
            nonce: source.nonce(),
            generation,
            effect: Effect::DraftPin {
                name: pin.name().to_owned(),
                id: pin.id().to_owned(),
            },
        };
        self.gate.test_witness().effect(record);
    }

    /// Note in the tenant's witness log that the draft attachment whose
    /// admit was minted at `source`, in `generation`, wrote a file of the
    /// draft `pin` holds.
    fn record_attach_write(&self, source: Source, generation: u64, pin: &chan_workspace::DraftPin) {
        let record = EffectRecord {
            nonce: source.nonce(),
            generation,
            effect: Effect::Sidecar {
                op: DraftAttach::ID,
                draft: pin.name().to_owned(),
                id: pin.id().to_owned(),
            },
        };
        self.gate.test_witness().effect(record);
    }
}

impl TenantWorkspace {
    /// Write the attachment bound to the admit as a new file beside a document
    /// of the workspace, in the directory the form named, under the first name
    /// that is free: the uploaded name's slug, then the slug with a numbered
    /// suffix, and last the slug with the time. Each name is tried under an
    /// admission of its own ([`admit_create`]), made in the generation the
    /// request was minted in, with the folders it lacks held and made, is noted
    /// for the request's window before it is published, and is published only
    /// where nothing has it. A name found taken at its preparation or at its
    /// publication lets its admission go, and the next is tried. The work runs
    /// to its end as a task of its own, whatever becomes of the request.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation; a cell that is held or empty; a directory the
    /// workspace refuses; what an admission refuses, 503 `path_busy` where
    /// the gate does not grant it; a close of the editors under way; a name
    /// a live session holds with edits its file lacks; and a publication
    /// the workspace refuses for another reason than a taken name, the
    /// folders made for it taken back.
    pub(crate) async fn op_attach_file(
        &self,
        state: &Arc<AppState>,
        admit: Admit<AttachFile>,
    ) -> Response {
        let (
            Attachment {
                window,
                dir,
                draft_id: _,
                stem,
                ext,
                bytes,
            },
            expected,
        ) = match admit.verify_on(self, state) {
            Ok(admitted) => (admitted.input, admitted.expected),
            Err(refused) => return refused.into_response(),
        };
        // The work below outlives this call's borrow of the state.
        let state = Arc::clone(state);
        let workspace = match self.snapshot().map(|(workspace, _)| workspace) {
            Ok(workspace) => workspace,
            Err(e) => return err_state(&e),
        };
        run_to_end("attachment write", async move {
            for attempt in 0..=LAST_ATTEMPT {
                let rel = match session_path(&candidate(&stem, &ext, &dir, attempt)) {
                    Ok(rel) => rel,
                    Err(error) => return err_from(&error),
                };
                #[cfg(test)]
                if let Err(failed) = run_blocking("attachment pause", {
                    let workspace = Arc::clone(&workspace);
                    let marker = bytes[0];
                    move || tests::pause_before_publish(workspace.root(), marker)
                })
                .await
                {
                    return failed.into_response();
                }
                let admitted = admit_create(&state, &workspace, &rel, expected).await;
                let (paths, folders) = match admitted {
                    Ok(admitted) => admitted,
                    Err(refusal) => return refusal,
                };
                if editors_closing(&state) {
                    return editors_frozen_response("attachment");
                }
                // The name can be taken already or lost at publication. A taken
                // ancestor, on the other hand, defeats every suffix.
                let retry = |error: &ChanError| {
                    attempt < LAST_ATTEMPT
                        && matches!(error, ChanError::PathAlreadyExists(at) if at == &rel)
                };
                match state
                    .workspace
                    .prepare_destination(&rel, &workspace, &paths.lease)
                    .await
                {
                    Ok(Destination::Ready) => {}
                    Ok(Destination::Occupied) => {
                        return err_from(
                            &crate::path_gate::doc_sessions::DocRegistry::removal_unsettled(),
                        );
                    }
                    Ok(Destination::Frozen) => return editors_frozen_response("attachment"),
                    Err(crate::path_gate::Refused::Failed(error)) if retry(&error) => continue,
                    Err(refused) => return super::files::destination_refusal(refused),
                }
                let reservation = state.self_writes.reserve_from(&rel, window.window());
                let result = run_blocking("attachment write", {
                    let state = Arc::clone(&state);
                    let workspace = Arc::clone(&workspace);
                    let cover = paths.lease.share();
                    let rel = rel.clone();
                    let bytes = bytes.clone();
                    move || {
                        let _cover = cover;
                        #[cfg(test)]
                        tests::in_publish_job(workspace.root(), &rel);
                        if editors_closing(&state) {
                            return None;
                        }
                        Some(create_attachment(
                            &workspace,
                            &rel,
                            &folders.missing,
                            &bytes,
                        ))
                    }
                })
                .await;
                if !matches!(result, Ok(Some(Ok(())))) {
                    state.self_writes.cancel(reservation);
                }
                match result {
                    Ok(Some(Ok(()))) => return Json(FileIdentity::workspace(rel)).into_response(),
                    Ok(Some(Err(error))) if retry(&error) => continue,
                    Ok(Some(Err(error))) => return err_from(&error),
                    Ok(None) => return editors_frozen_response("attachment"),
                    Err(failed) => return failed.into_response(),
                }
            }
            unreachable!("the final exclusive publication returns success or an error")
        })
        .await
        .into_response()
    }

    /// Write the attachment bound to the admit as a new file of the draft
    /// the form named, under one pin of the draft, by its name and the
    /// lifetime id the form held, and announce the write for the request's
    /// window. One job on the blocking pool pins the draft and tries the
    /// names in their order, the uploaded name's slug, then the slug with a
    /// numbered suffix, and last the slug with the time, each by an
    /// exclusive create, until one is free.
    ///
    /// The write admits no path at the gate, so the operation looks at the
    /// gate itself. It takes its workspace out of the cell in the
    /// generation its admit was minted in ([`Self::with_cell_in`]), and the
    /// job judges the gate again ([`Self::open_in`]) immediately before
    /// each create, the pin taken and the name picked.
    ///
    /// Refused with nothing written: an admit that is not this tenant's own
    /// for this operation; a gate that is closed or has left the admit's
    /// generation, at either look (503 `path_busy` with `Retry-After: 1`);
    /// a cell that is held or empty in that generation; a draft the
    /// workspace does not pin under that id, one whose lifetime is
    /// another's or retired, or that is closing; and a create the draft
    /// store refuses for another reason than a taken name.
    pub(crate) async fn op_draft_attach(
        &self,
        state: &Arc<AppState>,
        admit: Admit<DraftAttach>,
    ) -> Response {
        let admitted = match admit.verify_on(self, state) {
            Ok(admitted) => admitted,
            Err(refused) => return refused.into_response(),
        };
        let expected = admitted.expected;
        #[cfg(test)]
        let minted = admitted.source;
        let Attachment {
            window,
            dir,
            draft_id,
            stem,
            ext,
            bytes,
        } = admitted.input;
        let workspace = match self.with_cell_in(expected, |cell| Arc::clone(&cell.workspace)) {
            Ok(workspace) => workspace,
            Err(refused) => return refused.into_response(),
        };
        let events_tx = state.events_tx.clone();
        let source_w = window.window().map(str::to_string);
        // The job judges the gate itself, where it is about to write.
        let tenant = self.clone();
        let result = run_blocking("attachment write", move || {
            let pin = workspace.pin_draft(
                &dir,
                draft_id
                    .as_deref()
                    .expect("the resolver binds a lifetime id to an attachment of a draft"),
            )?;
            #[cfg(test)]
            tenant.record_attach_pin(minted, expected, &pin);
            for attempt in 0..=LAST_ATTEMPT {
                let rel = candidate(&stem, &ext, &dir, attempt);
                #[cfg(test)]
                tests::pause_before_publish(workspace.root(), bytes[0]);
                // The draft is pinned and the name is picked: what is left is
                // the create itself. The gate is judged here, the last point
                // this job has before the draft store writes.
                #[cfg(test)]
                tenant.gate.test_witness().step(Step::Released);
                if let Err(moved_on) = tenant.open_in(expected) {
                    return Ok(Err(moved_on));
                }
                match workspace
                    .draft_files()?
                    .create_bytes(&rel, pin.id(), &bytes)
                {
                    Ok(()) => {
                        #[cfg(test)]
                        tenant.record_attach_write(minted, expected, &pin);
                        let identity = FileIdentity::draft(rel, pin.id().to_string());
                        // Drafts have no watcher, so the worker announces the write.
                        #[cfg(test)]
                        crate::routes::announce_hold::after_store(source_w.as_deref());
                        let event =
                            draft_event("modified", identity.clone(), None, source_w.as_deref());
                        let _ = events_tx.send(event);
                        return Ok(Ok(identity));
                    }
                    Err(ChanError::PathAlreadyExists(_)) if attempt < LAST_ATTEMPT => continue,
                    Err(error) => return Err(error),
                }
            }
            unreachable!("the final exclusive publication returns success or an error")
        })
        .await;
        match result {
            Ok(Ok(Ok(identity))) => Json(identity).into_response(),
            Ok(Ok(Err(refused))) => refused.into_response(),
            Ok(Err(error)) => err_from(&error),
            Err(failed) => failed.into_response(),
        }
    }
}

/// The body is buffered before admission. Stage it in the existing
/// folder so a lost parent cannot be recreated outside the held keys.
fn create_attachment(
    workspace: &Workspace,
    rel: &str,
    missing: &[String],
    bytes: &[u8],
) -> chan_workspace::Result<()> {
    let mut made = Vec::new();
    let result = make_folders(workspace, missing, &mut made).and_then(|()| {
        let open = workspace.open_create_stage_in_existing(rel, AtomicWriteKind::Bytes)?;
        let mut staged = workspace.feed_stage(open, |sink| sink.write_chunk(bytes))?;
        workspace.sync_staged_create(&mut staged)?;
        workspace.commit_staged_create_new(staged).map(drop)
    });
    if result.is_err() {
        take_back_folders(workspace, &made, "attachment");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Mutex, OnceLock};
    use std::time::Duration;

    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    struct Pause {
        ready: tokio::sync::oneshot::Sender<()>,
        resume: mpsc::Receiver<()>,
    }

    fn pauses() -> &'static Mutex<HashMap<(PathBuf, u8), Pause>> {
        static PAUSES: OnceLock<Mutex<HashMap<(PathBuf, u8), Pause>>> = OnceLock::new();
        PAUSES.get_or_init(Mutex::default)
    }

    pub(super) fn pause_before_publish(root: &Path, marker: u8) {
        let pause = pauses().lock().unwrap().remove(&(root.into(), marker));
        if let Some(pause) = pause {
            pause.ready.send(()).unwrap();
            pause.resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    type PublishSteps = HashMap<(PathBuf, String), Box<dyn FnOnce() + Send>>;

    fn publish_steps() -> &'static Mutex<PublishSteps> {
        static STEPS: OnceLock<Mutex<PublishSteps>> = OnceLock::new();
        STEPS.get_or_init(Mutex::default)
    }

    /// Run `step` once, in the job of the next workspace attachment whose
    /// name is `rel` under `root`, before that job's look at the editors'
    /// freeze.
    fn at_publish_job(root: &Path, rel: &str, step: impl FnOnce() + Send + 'static) {
        publish_steps()
            .lock()
            .unwrap()
            .insert((root.into(), rel.to_owned()), Box::new(step));
    }

    pub(super) fn in_publish_job(root: &Path, rel: &str) {
        let step = publish_steps()
            .lock()
            .unwrap()
            .remove(&(root.into(), rel.to_owned()));
        if let Some(step) = step {
            step();
        }
    }

    fn attachment_state() -> (tempfile::TempDir, tempfile::TempDir, Arc<AppState>) {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    async fn post_attachment(
        state: &Arc<AppState>,
        dir: &str,
        filename: &str,
        bytes: &[u8],
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        let app = crate::router(Arc::clone(state));
        let mut body = format!(
            "--upload\r\nContent-Disposition: form-data; name=\"dir\"\r\n\r\n{dir}\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--upload--\r\n");
        let request = Request::post("/api/attachments?w=editor")
            .header("content-type", "multipart/form-data; boundary=upload")
            .body(Body::from(body))
            .unwrap();
        let response = crate::path_gate::top_level(app.oneshot(request))
            .await
            .unwrap();
        let status = response.status();
        let retry = response
            .headers()
            .get("retry-after")
            .map(|value| value.to_str().unwrap().to_owned());
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        (status, retry, serde_json::from_slice(&bytes).unwrap())
    }

    async fn upload(state: Arc<AppState>, bytes: &str) -> (StatusCode, String) {
        let (status, _, value) = post_attachment(&state, "", "image.png", bytes.as_bytes()).await;
        (status, value["path"].as_str().unwrap().to_owned())
    }

    #[tokio::test(start_paused = true)]
    async fn attachment_creation_obeys_a_held_suffix_and_a_held_missing_folder() {
        let (_cfg, root, state) = attachment_state();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.write_bytes("top/image.png", b"original").unwrap();
        for (dir, key) in [("./top//", "top/image-1.png"), ("top/a/b", "top/a")] {
            let held = state.workspace.gate.test_hold_key(key).await;
            let (status, retry, body) = post_attachment(&state, dir, "image.png", b"mine").await;
            drop(held);
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{key}: {body}");
            assert_eq!(retry.as_deref(), Some("1"));
            assert_eq!(body["code"], "path_busy");
            assert_eq!(state.workspace.gate.test_keys_in_use(), 0);
            assert!(state.workspace.gate.fences().is_empty());
        }
        assert_eq!(workspace.read("top/image.png").unwrap(), b"original");
        assert_eq!(
            std::fs::read_dir(root.path().join("top")).unwrap().count(),
            1
        );
        assert!(!state.self_writes.should_suppress("top/image-1.png"));
    }

    #[tokio::test]
    async fn attachment_creation_holds_its_folders_and_notes_the_window_before_publish() {
        use crate::self_writes::SelfWriteOrigin;

        let (_cfg, _root, state) = attachment_state();
        let workspace = state.workspace.test_workspace().unwrap();
        workspace.create_dir("top").unwrap();
        let leaf = "top/a/b/image.png";
        let seen = Arc::new(Mutex::new(None));
        let _hook = chan_workspace::judged_publish_hooks::set(&workspace.root().join(leaf), {
            let state = Arc::clone(&state);
            let seen = Arc::clone(&seen);
            move || {
                let keys = ["top", "top/a", "top/a/b", leaf];
                *seen.lock().unwrap() = Some((
                    keys.map(|key| state.workspace.gate.test_users(key)),
                    keys.map(|key| state.workspace.gate.fences().covers(key)),
                    state.self_writes.origin(leaf),
                ));
            }
        });
        let (status, _, answer) = post_attachment(&state, "./top//a/b", "image.png", b"mine").await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["path"], leaf);
        assert_eq!(
            seen.lock().unwrap().take(),
            Some((
                [1; 4],
                [false, false, false, true],
                SelfWriteOrigin::Window("editor".into()),
            ))
        );
        assert_eq!(workspace.read(leaf).unwrap(), b"mine");
        assert_eq!(state.workspace.gate.test_keys_in_use(), 0);
        assert!(state.workspace.gate.fences().is_empty());
    }

    #[tokio::test]
    async fn attachment_creation_takes_back_only_its_own_empty_folders() {
        let (_cfg, root, state) = attachment_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let theirs = workspace.root().join("their");
        let _hook = chan_workspace::judged_publish_hooks::set(&theirs, {
            let theirs = theirs.clone();
            move || std::fs::create_dir(theirs).unwrap()
        });
        let (status, _, body) = post_attachment(&state, "their/a/b", "note.md", &[0xff]).await;
        assert!(!status.is_success(), "{body}");
        assert!(body["error"].as_str().unwrap().contains("UTF-8"), "{body}");
        assert_eq!(
            std::fs::read_dir(root.path().join("their"))
                .unwrap()
                .count(),
            0
        );
        assert!(!state.self_writes.should_suppress("their/a/b/note.md"));
        assert_eq!(state.workspace.gate.test_keys_in_use(), 0);
        assert!(state.workspace.gate.fences().is_empty());
    }

    #[tokio::test]
    async fn an_attachment_refuses_a_dirty_drawing_at_a_free_name() {
        let (_cfg, root, state) = attachment_state();
        let path = "top/board.excalidraw";
        let canvas = crate::path_gate::http::files::dirty_drawing_at_free_name(&state, path).await;
        let (status, _, body) = post_attachment(&state, "top", "board.excalidraw", b"mine").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(
            canvas.session().http_write_view().conflict_mtime_ns,
            Some(None)
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("top")).unwrap().count(),
            0
        );
        assert!(!state.self_writes.should_suppress(path));
    }

    #[tokio::test]
    async fn attachment_creation_refuses_a_dirty_deletion_without_trying_a_suffix() {
        let (_cfg, root, state) = attachment_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let path = "top/note.md";
        workspace.write_text(path, "base").unwrap();
        let page = state
            .workspace
            .docs
            .attach(&workspace, path, "w", None)
            .await
            .unwrap();
        page.push(
            Ok(&workspace),
            0,
            None,
            vec![crate::path_gate::doc_sessions::changes::UpdateJson {
                client_id: "c".into(),
                changes: serde_json::from_value(serde_json::json!([4, [0, "!"]])).unwrap(),
            }],
        )
        .await
        .unwrap();
        assert_eq!(page.session().authority_view().0, "base!");
        assert_eq!(workspace.read_text(path).unwrap(), "base");
        workspace.remove(path).unwrap();

        let (status, _, body) = post_attachment(&state, "top", "note.md", b"mine").await;
        assert!(!status.is_success(), "{body}");
        assert_eq!(
            page.session().http_write_view().conflict_mtime_ns,
            Some(None)
        );
        assert_eq!(page.session().authority_view().0, "base!");
        assert_eq!(
            std::fs::read_dir(root.path().join("top")).unwrap().count(),
            0
        );
        assert!(!state.self_writes.should_suppress(path));
        assert!(!state.self_writes.should_suppress("top/note-1.md"));
    }

    #[tokio::test]
    async fn attachment_creation_retires_a_gone_history_only_after_thaw() {
        let (_cfg, _root, state) = attachment_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let path = "note.md";
        workspace.write_text(path, "same").unwrap();
        let stat = workspace.stat(path).unwrap();
        let id = crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            path,
            b"same",
            stat.mtime_ns,
            7,
        );
        let history =
            || crate::path_gate::doc_sessions::cold_authority(&workspace, path, "same", &stat);
        state.workspace.docs.load_recoveries(&workspace).await;
        workspace.remove(path).unwrap();
        let frozen = state.workspace.scenes.freeze();
        let (status, retry, body) = post_attachment(&state, "", path, b"same").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(retry.as_deref(), Some("1"));
        assert!(!workspace.exists(path));
        assert!(!state.self_writes.should_suppress(path));
        assert_eq!(history(), Some((id, 7)));
        drop(frozen);

        let (status, _, body) = post_attachment(&state, "", path, b"same").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["path"], path);
        assert_eq!(workspace.read(path).unwrap(), b"same");
        assert_eq!(history(), None);
    }

    /// An attachment whose destination's preparation meets a close of the
    /// editors that begins after the upload's own look at the close, as the
    /// preparation retires the stored history of the live session whose
    /// file is gone, answers frozen and writes nothing: 503 with
    /// `Retry-After: 1` naming the attachment, no file at the name or at a
    /// suffix, no note, and no further attempt. What the retirement did
    /// stands, the session removed, its page told and its history retired,
    /// and the session is still the registry's. An upload that went on past
    /// its preparation would find the close ended in its publication's job,
    /// and one that went on to its next suffix would find it ended as that
    /// attempt begins; either would write.
    #[tokio::test]
    async fn an_attachment_whose_preparation_meets_a_freeze_answers_frozen_and_writes_nothing() {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let (_cfg, root, state) = attachment_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let path = "note.md";
        workspace.write_text(path, "same").unwrap();
        let stat = workspace.stat(path).unwrap();
        crate::path_gate::doc_sessions::seed_cold_checkpoint(
            &workspace,
            path,
            b"same",
            stat.mtime_ns,
            7,
        );
        let stored =
            || crate::path_gate::doc_sessions::cold_authority(&workspace, path, "same", &stat);
        let mut page = state
            .workspace
            .docs
            .attach(&workspace, path, "w", None)
            .await
            .unwrap();
        let mut frames = page.take_frames();
        while frames.try_recv().is_ok() {}
        std::fs::remove_file(root.path().join(path)).unwrap();
        assert!(stored().is_some(), "fixture: the history is stored");
        let store = workspace.editor_sessions().unwrap().root().to_path_buf();
        let closes = Arc::new(Mutex::new(Vec::new()));
        // The next attempt's pause, armed once this attempt's close began:
        // the attempt that meets it says so, and is let go once the close
        // has ended.
        let marker = (workspace.root().to_path_buf(), b'm');
        let (ready, next_attempt) = tokio::sync::oneshot::channel();
        let (resume, resumed) = mpsc::channel();
        let pause = Mutex::new(Some(Pause {
            ready,
            resume: resumed,
        }));
        let observing = stages::observe({
            let (docs, closes, marker) = (
                Arc::clone(&state.workspace.docs),
                Arc::clone(&closes),
                marker.clone(),
            );
            move |at, named, reached| {
                if at == store.as_path()
                    && named == "lineage/f/note.md/record"
                    && reached == Stage::Unlink
                {
                    closes.lock().unwrap().push(docs.freeze());
                    if let Some(pause) = pause.lock().unwrap().take() {
                        pauses().lock().unwrap().insert(marker.clone(), pause);
                    }
                }
                Ok(())
            }
        });
        let tried_next = tokio::spawn({
            let closes = Arc::clone(&closes);
            async move {
                let paused = next_attempt.await.is_ok();
                if paused {
                    closes.lock().unwrap().clear();
                    resume.send(()).unwrap();
                }
                paused
            }
        });
        at_publish_job(workspace.root(), path, {
            let closes = Arc::clone(&closes);
            move || closes.lock().unwrap().clear()
        });
        let (status, retry, body) = post_attachment(&state, "", path, b"mine").await;
        drop(observing);
        // An unmet pause is let go, which ends the wait for it.
        pauses().lock().unwrap().remove(&marker);
        let tried_next = tokio::time::timeout(Duration::from_secs(5), tried_next)
            .await
            .unwrap()
            .unwrap();
        let still_held = std::mem::take(&mut *closes.lock().unwrap()).len();
        let registered = state
            .workspace
            .docs
            .get(path)
            .is_some_and(|live| Arc::ptr_eq(&live, page.session()));
        let mut told = false;
        while let Ok(frame) = frames.try_recv() {
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            told |= frame["type"] == "removed";
        }
        assert_eq!(
            (
                (still_held, tried_next),
                (status, retry, body),
                (
                    workspace.exists(path),
                    workspace.exists("note-1.md"),
                    state.self_writes.should_suppress(path),
                ),
                (page.session().is_removed(), told, registered, stored()),
                (
                    state.workspace.gate.test_keys_in_use(),
                    state.workspace.gate.fences().is_empty()
                ),
            ),
            (
                (1, false),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1".to_string()),
                    serde_json::json!({
                        "error": "the workspace is closing or being reset, so the attachment \
                                  was not applied; retry once it is open"
                    }),
                ),
                (false, false, false),
                (true, true, true, None),
                (0, true),
            ),
            "((the closes begun at the record's unlink still held at the end, a next attempt \
             made), (the status, its Retry-After, its body), (a file at the name, a file at the \
             first suffix, the name noted), (the session removed, its page told, the session \
             still registered, the history stored), (the gate's keys in use, its fences empty))"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_attachment_uploads_keep_both_payloads() {
        let state = crate::state::test_support::make_test_state(false);
        let root = tempfile::tempdir().unwrap();
        state
            .workspace
            .library
            .register_workspace(root.path())
            .unwrap();
        let workspace = state.workspace.library.open_workspace(root.path()).unwrap();
        let indexer = Arc::new(crate::path_gate::indexer::Indexer::spawn(
            workspace.clone(),
            state.index_events_tx.subscribe(),
            false,
            chan_workspace::SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            state.events_tx.clone(),
        ));
        *state.workspace.cell.try_write().unwrap() = Some(crate::path_gate::WorkspaceCell {
            workspace: workspace.clone(),
            watch_handle: None,
            indexer,
        });
        let mut controls = Vec::new();
        for marker in [b'f', b's'] {
            let (ready, arrived) = tokio::sync::oneshot::channel();
            let (resume, receiver) = mpsc::channel();
            pauses().lock().unwrap().insert(
                (workspace.root().into(), marker),
                Pause {
                    ready,
                    resume: receiver,
                },
            );
            controls.push((arrived, resume));
        }
        let first = tokio::spawn(upload(state.clone(), "first"));
        let second = tokio::spawn(upload(state, "second"));
        let (first_ready, first_resume) = controls.remove(0);
        let (second_ready, second_resume) = controls.remove(0);
        for ready in [first_ready, second_ready] {
            tokio::time::timeout(Duration::from_secs(5), ready)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(!workspace.exists("image.png"));
        first_resume.send(()).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap();
        second_resume.send(()).unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .unwrap()
            .unwrap();
        let first_bytes = workspace.read(&first.1).unwrap();
        let second_bytes = workspace.read(&second.1).unwrap();
        eprintln!(
            "first={first:?} bytes={first_bytes:?}; second={second:?} bytes={second_bytes:?}"
        );
        assert_eq!((first.0, second.0), (StatusCode::OK, StatusCode::OK));
        assert_ne!(first.1, second.1);
        assert_eq!(first_bytes, b"first");
        assert_eq!(second_bytes, b"second");
    }

    #[tokio::test]
    async fn tagged_draft_upload_does_not_alias_the_user_root() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.create_dir("b").unwrap();
        workspace.write_bytes("b/image.png", b"user bytes").unwrap();
        workspace.create_draft_dir("b").unwrap();
        let id = workspace.draft_id("b").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace.clone(),
        ));
        let mut events = state.events_tx.subscribe();
        let app = crate::router(state);
        let body = format!(
            "--upload\r\nContent-Disposition: form-data; name=\"root\"\r\n\r\ndraft\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"draft_id\"\r\n\r\n{id}\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"dir\"\r\n\r\nb\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.png\"\r\n\r\ndraft bytes\r\n--upload--\r\n"
        );
        let response = app
            .oneshot(
                Request::post("/api/attachments?w=w-1")
                    .header("content-type", "multipart/form-data; boundary=upload")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["root"], "draft");
        assert_eq!(value["path"], "b/image.png");
        assert_eq!(value["draft_id"], id);
        assert_eq!(
            workspace
                .draft_files()
                .unwrap()
                .read("b/image.png", &id)
                .unwrap(),
            b"draft bytes"
        );
        assert_eq!(workspace.read("b/image.png").unwrap(), b"user bytes");
        let frame = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        let event: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(event["type"], "draft");
        assert_eq!(event["event"], "modified");
        assert_eq!(event["source_w"], "w-1");
        assert_eq!(event["source"], value);
    }

    #[tokio::test]
    async fn query_tagged_upload_is_refused_before_a_user_root_write() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.create_dir("b").unwrap();
        workspace.write_bytes("b/image.png", b"user bytes").unwrap();
        workspace.create_draft_dir("b").unwrap();
        let id = workspace.draft_id("b").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace.clone(),
        ));
        let app = crate::router(state);
        let names = |dir: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let user_dir = root.path().join("b");
        let draft_dir = workspace.drafts_dir().join("b");
        let draft_before = names(&draft_dir);
        let body = "--upload\r\nContent-Disposition: form-data; name=\"dir\"\r\n\r\nb\r\n\
                    --upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.png\"\r\n\r\nquery tagged bytes\r\n--upload--\r\n";
        let post = |query: String| {
            app.clone().oneshot(
                Request::post(format!("/api/attachments?{query}"))
                    .header("content-type", "multipart/form-data; boundary=upload")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        let tagged = [
            format!("w=w-1&root=draft&draft_id={id}"),
            "w=w-1&root=draft".to_owned(),
            format!("w=w-1&draft_id={id}"),
            "w=w-1&root=filesystem".to_owned(),
        ];
        let mut answers = Vec::new();
        for query in &tagged {
            let response = crate::path_gate::top_level(post(query.clone()))
                .await
                .unwrap();
            answers.push((query.as_str(), response.status().as_u16()));
        }
        let refused: Vec<_> = tagged
            .iter()
            .map(|query| (query.as_str(), 400_u16))
            .collect();
        assert_eq!(answers, refused);
        assert_eq!(names(&user_dir), ["image.png"]);
        assert_eq!(workspace.read("b/image.png").unwrap(), b"user bytes");
        assert_eq!(names(&draft_dir), draft_before);

        let response = crate::path_gate::top_level(post("w=w-1&root=workspace".to_owned()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["root"], "workspace");
        assert_eq!(value["path"], "b/image-1.png");
        assert_eq!(names(&user_dir), ["image-1.png", "image.png"]);
        assert_eq!(names(&draft_dir), draft_before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_draft_upload_settles_before_discard_and_cannot_restore_the_source() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.create_draft_dir("b").unwrap();
        let id = workspace.draft_id("b").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("b/draft.md", &id, "# seed\n")
            .unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace.clone(),
        ));
        let router = crate::router(state);
        let (ready, arrived) = tokio::sync::oneshot::channel();
        let (resume, released) = mpsc::channel();
        pauses().lock().unwrap().insert(
            (workspace.root().into(), b'h'),
            Pause {
                ready,
                resume: released,
            },
        );
        let body = format!(
            "--upload\r\nContent-Disposition: form-data; name=\"root\"\r\n\r\ndraft\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"draft_id\"\r\n\r\n{id}\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"dir\"\r\n\r\nb\r\n\
             --upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.png\"\r\n\r\nheld bytes\r\n--upload--\r\n"
        );
        let upload_router = router.clone();
        let upload = tokio::spawn(async move {
            upload_router
                .oneshot(
                    Request::post("/api/attachments")
                        .header("content-type", "multipart/form-data; boundary=upload")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(5), arrived)
            .await
            .expect("upload reached its publish pause")
            .unwrap();

        let discard_router = router.clone();
        let source =
            serde_json::json!({"source":{"root":"draft","path":"b/draft.md","draft_id":id}});
        let mut discard = tokio::spawn(async move {
            discard_router
                .oneshot(
                    Request::post("/api/drafts/discard")
                        .header("content-type", "application/json")
                        .body(Body::from(source.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut discard)
                .await
                .is_err(),
            "discard crossed an active upload pin"
        );
        resume.send(()).unwrap();
        let uploaded = tokio::time::timeout(Duration::from_secs(5), upload)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(uploaded.status(), StatusCode::OK);
        let discarded = tokio::time::timeout(Duration::from_secs(5), discard)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(discarded.status(), StatusCode::NO_CONTENT);
        assert!(!workspace.drafts_dir().join("b").exists());
        workspace.create_draft_dir("b").unwrap();
        let next_id = workspace.draft_id("b").unwrap();
        assert_ne!(next_id, id);
        assert!(!workspace.drafts_dir().join("b/image.png").exists());
    }

    /// A workspace attachment whose name another writer takes between
    /// the create's look and its publication takes the next suffix, and the
    /// file that took the name is kept. Each attempt had its own watcher
    /// note: the lost attempt's is withdrawn, the landed one's stays. (That
    /// the publication lands where the filesystem has neither the
    /// no-replace rename nor hard links is pinned in chan-workspace, whose
    /// arm-forcing hook is per thread and test-only:
    /// `rooted_fs::tests::create_bytes_lands_without_the_native_rename_or_hard_links`.)
    #[tokio::test]
    async fn an_attachment_takes_the_next_suffix_past_a_name_taken_at_its_create() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace.clone(),
        ));
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let noted_during = Arc::new(Mutex::new(None));
        let _hook =
            chan_workspace::judged_publish_hooks::set(&workspace.root().join("image.png"), {
                let fired = Arc::clone(&fired);
                let noted_during = Arc::clone(&noted_during);
                let self_writes = Arc::clone(&state.self_writes);
                let rival = root.path().join("image.png");
                move || {
                    fired.store(true, std::sync::atomic::Ordering::SeqCst);
                    *noted_during.lock().unwrap() = Some((
                        self_writes.should_suppress("image.png"),
                        self_writes.should_suppress("image-1.png"),
                    ));
                    std::fs::write(rival, b"theirs").unwrap();
                }
            });

        let (status, path) = upload(state.clone(), "mine").await;

        assert_eq!((status, path.as_str()), (StatusCode::OK, "image-1.png"));
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            *noted_during.lock().unwrap(),
            Some((true, false)),
            "(the first attempt's note names its own name, and not the next one)"
        );
        assert_eq!(
            (
                state.self_writes.should_suppress("image.png"),
                state.self_writes.should_suppress("image-1.png"),
            ),
            (false, true),
            "(the lost attempt's note is withdrawn, the landed one's stays)"
        );
        assert_eq!(workspace.read("image.png").unwrap(), b"theirs");
        assert_eq!(workspace.read("image-1.png").unwrap(), b"mine");
        let temporaries: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| chan_workspace::fs_ops::is_atomic_write_temp_name(name))
            .collect();
        assert_eq!(temporaries, Vec::<String>::new());
    }

    #[tokio::test]
    async fn upload_without_document_directory_is_refused() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        ));
        let app = crate::router(state);
        let body = "--upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.png\"\r\n\r\nbytes\r\n--upload--\r\n";
        let response = app
            .oneshot(
                Request::post("/api/attachments")
                    .header("content-type", "multipart/form-data; boundary=upload")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// The attachment row, whose resolver sends each upload down one of two
    /// arms, through the tenant's own router over a real workspace: what a
    /// request leaves in the gate's records, what an admit another tenant
    /// minted is answered, what a request refused before it took an arm
    /// leaves behind, and what a gate that moved on after the mint refuses
    /// an upload into a draft. No flusher, reconciler or reaper runs on
    /// these tenants, so a tenant's logs hold what its requests did and
    /// nothing else.
    mod typed_ops {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::extract::FromRequest;
        use serde_json::{json, Value};

        use super::*;
        use crate::path_gate::http::test_support::{issued, minted_row, request_admissions};
        use crate::path_gate::http::Issued;
        use crate::path_gate::witness::{AdmissionRecord, BranchRecord};
        use crate::path_gate::{top_level, Op, PathGate};
        use crate::route_authority::{OpId, TenantTable, Verb};
        use crate::self_writes::SelfWriteOrigin;

        const ATTACH: &str = "/api/attachments";
        const BOUNDARY: &str = "attach-row";

        /// One part of an attachment's form: its name, the file name it
        /// carries, if it carries one, and its bytes.
        type Part<'a> = (&'a str, Option<&'a str>, &'a [u8]);

        /// The body of a form that holds `parts`, in their order.
        fn form(parts: &[Part<'_>]) -> Vec<u8> {
            let mut body = Vec::new();
            for &(name, filename, bytes) in parts {
                let filename = filename
                    .map(|filename| format!("; filename=\"{filename}\""))
                    .unwrap_or_default();
                let head = format!(
                    "--{BOUNDARY}\r\n\
                     Content-Disposition: form-data; name=\"{name}\"{filename}\r\n\r\n"
                );
                body.extend_from_slice(head.as_bytes());
                body.extend_from_slice(bytes);
                body.extend_from_slice(b"\r\n");
            }
            body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
            body
        }

        /// The form of an upload of `image.png`, holding `bytes`, beside a
        /// document in the directory `dir` of the workspace.
        fn file_form(dir: &str, bytes: &[u8]) -> Vec<u8> {
            form(&[
                ("dir", None, dir.as_bytes()),
                ("file", Some("image.png"), bytes),
            ])
        }

        /// The form of an upload of `image.png`, holding `bytes`, into the
        /// draft `b` under the lifetime id `id`.
        fn draft_form(id: &str, bytes: &[u8]) -> Vec<u8> {
            form(&[
                ("root", None, &b"draft"[..]),
                ("draft_id", None, id.as_bytes()),
                ("dir", None, &b"b"[..]),
                ("file", Some("image.png"), bytes),
            ])
        }

        /// An upload to `uri` whose body is `body`, declared as a form with
        /// the boundary [`form`] writes.
        fn attach_request(uri: &str, body: Vec<u8>) -> Request<Body> {
            Request::post(uri)
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(Body::from(body))
                .expect("request")
        }

        /// The answer of `state`'s own router to `request`.
        async fn send(state: &Arc<AppState>, request: Request<Body>) -> Response {
            crate::router(Arc::clone(state))
                .oneshot(request)
                .await
                .expect("infallible router")
        }

        /// The status, the `Retry-After` and the JSON body of `response`.
        async fn answer(response: Response) -> (StatusCode, Option<String>, Value) {
            let status = response.status();
            let retry = response
                .headers()
                .get("retry-after")
                .map(|value| value.to_str().unwrap().to_owned());
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            (status, retry, serde_json::from_slice(&bytes).unwrap())
        }

        /// The names in the folder `dir`, sorted; none where it is absent.
        fn names_in(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            names.sort();
            names
        }

        /// The record of the request `issued` names taking `branch` of the
        /// attachment row.
        fn took(branch: Branch, issued: Issued) -> BranchRecord {
            BranchRecord {
                table: TenantTable::Workspace,
                verb: Verb::Post,
                path: ATTACH,
                branch,
                nonce: issued.nonce,
            }
        }

        /// The record of the request `issued` names pinning the draft `b`
        /// under `id`, in `generation`.
        fn pin_record(issued: Issued, generation: u64, id: &str) -> EffectRecord {
            EffectRecord {
                nonce: issued.nonce,
                generation,
                effect: Effect::DraftPin {
                    name: "b".to_owned(),
                    id: id.to_owned(),
                },
            }
        }

        /// The record of the request `issued` names writing a file of the
        /// draft `b` under `id`, in `generation`.
        fn write_record(issued: Issued, generation: u64, id: &str) -> EffectRecord {
            EffectRecord {
                nonce: issued.nonce,
                generation,
                effect: Effect::Sidecar {
                    op: OpId::DraftAttach,
                    draft: "b".to_owned(),
                    id: id.to_owned(),
                },
            }
        }

        /// One admission the gate granted: a create over `keys`, in
        /// `generation`.
        fn created(keys: &[&str], generation: u64) -> AdmissionRecord {
            AdmissionRecord {
                op: Op::Create,
                keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                generation,
            }
        }

        /// A tenant whose workspace holds the draft `b` with one file,
        /// `draft.md`.
        struct Drafted {
            _cfg: tempfile::TempDir,
            root: tempfile::TempDir,
            state: Arc<AppState>,
            workspace: Arc<Workspace>,
            /// The draft's lifetime id.
            id: String,
            /// The draft's folder in the workspace's draft store.
            folder: PathBuf,
        }

        fn drafted() -> Drafted {
            let (cfg, root, state) = attachment_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let id = workspace.create_draft("b", "draft.md", "# seed\n").unwrap();
            let folder = workspace.drafts_dir().join("b");
            Drafted {
                _cfg: cfg,
                root,
                state,
                workspace,
                id,
                folder,
            }
        }

        impl Drafted {
            /// The answer of the tenant's own router to an upload of
            /// `image.png`, holding `bytes`, into the draft under its
            /// lifetime id.
            async fn attach(&self, bytes: &[u8]) -> Response {
                let body = draft_form(&self.id, bytes);
                send(&self.state, attach_request(ATTACH, body)).await
            }

            /// The bytes of `image.png` in the draft, where it holds one.
            fn attached(&self) -> Option<Vec<u8>> {
                std::fs::read(self.folder.join("image.png")).ok()
            }
        }

        /// What a reset or an import that came after a request's mint did
        /// to the gate.
        #[derive(Clone, Copy, Debug)]
        enum Moved {
            NewGeneration,
            Closed,
        }

        impl Moved {
            fn on(self, gate: &PathGate) {
                match self {
                    Self::NewGeneration => gate.test_advance_generation(),
                    Self::Closed => gate.test_close(),
                }
            }
        }

        /// Move `state`'s gate as `moved` says each time an operation of
        /// that tenant that admits no path reaches `at`, and count the
        /// times.
        fn move_gate_at(state: &Arc<AppState>, at: Step, moved: Moved) -> Arc<AtomicUsize> {
            let count = Arc::new(AtomicUsize::new(0));
            state.workspace.gate.test_witness().on_step({
                let gate = Arc::downgrade(&state.workspace.gate);
                let count = Arc::clone(&count);
                move |step: Step| {
                    if step == at {
                        moved.on(&gate.upgrade().expect("the tenant's gate"));
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
            count
        }

        /// What an upload into a draft is answered where the gate has moved
        /// on from the generation the request was minted in: 503
        /// `path_busy` with `Retry-After: 1`, to a request that held its
        /// row's ticket. The request's mint is handed back.
        async fn assert_path_busy(response: Response, name: &str) -> Issued {
            let minted = issued(&response);
            let (status, retry, body) = answer(response).await;
            assert_eq!(
                (status, retry.as_deref(), &body["code"]),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1"),
                    &json!("path_busy")
                ),
                "{name}: {body}"
            );
            assert!(minted.ticket, "{name}: the request was minted");
            minted
        }

        /// What an operation answers an admit that is not its tenant's own.
        async fn assert_identity_refused(response: Response) {
            let (status, _, body) = answer(response).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "operation identity mismatch"})
                )
            );
        }

        /// An upload that names no root takes the Workspace arm on its
        /// row's ticket and admits once: a create over the name it claims
        /// and, by their exact keys, the folder the missing one is made in,
        /// here the root, whose key is the empty string, and the missing
        /// folder. The file holds the uploaded bytes under the name
        /// answered, the write is noted for the window the query names, and
        /// no effect is recorded.
        #[tokio::test]
        async fn a_workspace_attachment_takes_the_workspace_branch_and_admits_its_name() {
            let (_cfg, root, state) = attachment_state();
            let generation = state.workspace.gate.test_generation();
            let log = state.workspace.gate.test_witness();
            let request = attach_request("/api/attachments?w=w-1", file_form("made", b"mine"));
            let response = send(&state, request).await;
            let minted = issued(&response);
            let (status, _, body) = answer(response).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::OK,
                    json!({"root": "workspace", "path": "made/image.png"})
                )
            );
            assert!(minted.ticket, "the row holds a ticket");
            assert_eq!(
                std::fs::read(root.path().join("made/image.png")).ok(),
                Some(b"mine".to_vec())
            );
            assert_eq!(log.branches(), [took(Branch::Workspace, minted)]);
            assert_eq!(
                log.admissions(),
                [created(&["", "made", "made/image.png"], generation)]
            );
            assert_eq!(
                log.effects(),
                [],
                "an attachment of the workspace pins no draft"
            );
            assert_eq!(
                state.self_writes.origin("made/image.png"),
                SelfWriteOrigin::Window("w-1".into())
            );
        }

        #[tokio::test]
        async fn a_workspace_attachments_admission_carries_its_request_and_refused_it_writes_nothing(
        ) {
            for refuse in [false, true] {
                let (_cfg, root, state) = attachment_state();
                let gate = &state.workspace.gate;
                let log = gate.test_witness();
                let request = attach_request("/api/attachments?w=w-1", file_form("made", b"mine"));
                if refuse {
                    log.refuse_admissions(1, None);
                }
                let response = send(&state, request).await;
                let records = request_admissions::<PostAttachments>(
                    log,
                    0,
                    &response,
                    OpId::AttachFile,
                    Some(Branch::Workspace),
                );
                if refuse {
                    assert_path_busy(response, "workspace attachment").await;
                    assert_eq!(records, []);
                    assert_eq!(names_in(root.path()), Vec::<String>::new());
                    assert_eq!(
                        state.self_writes.origin("made/image.png"),
                        SelfWriteOrigin::Unnoted
                    );
                } else {
                    assert_eq!(response.status(), StatusCode::OK);
                    assert_eq!(
                        records,
                        [created(
                            &["", "made", "made/image.png"],
                            gate.test_generation()
                        )]
                    );
                    assert_eq!(
                        std::fs::read(root.path().join("made/image.png")).unwrap(),
                        b"mine"
                    );
                }
            }
        }

        /// An upload whose form names the draft root takes the Draft arm on
        /// its row's ticket, pins the draft once and writes the file, each
        /// recorded under the request's nonce in the generation the request
        /// was minted in, the pin first, and admits nothing at the gate. The
        /// draft holds the uploaded bytes under the name answered, and the
        /// user root holds nothing.
        #[tokio::test]
        async fn a_draft_attachment_takes_the_draft_branch_pins_and_admits_nothing() {
            let fx = drafted();
            let generation = fx.state.workspace.gate.test_generation();
            let log = fx.state.workspace.gate.test_witness();
            let response = fx.attach(b"draft bytes").await;
            let minted = issued(&response);
            let (status, _, body) = answer(response).await;
            assert_eq!(
                (status, body),
                (
                    StatusCode::OK,
                    json!({"root": "draft", "path": "b/image.png", "draft_id": fx.id})
                )
            );
            assert!(minted.ticket, "the row holds a ticket");
            assert_eq!(
                fx.workspace
                    .draft_files()
                    .unwrap()
                    .read("b/image.png", &fx.id)
                    .unwrap(),
                b"draft bytes"
            );
            assert_eq!(log.branches(), [took(Branch::Draft, minted)]);
            assert_eq!(
                log.effects_of(minted.nonce),
                [
                    pin_record(minted, generation, &fx.id),
                    write_record(minted, generation, &fx.id)
                ],
                "the pin, then the write"
            );
            assert_eq!(log.effects().len(), 2, "no effect of another request");
            assert_eq!(
                log.admissions(),
                [],
                "an attachment of a draft admits no path"
            );
            assert_eq!(
                names_in(fx.root.path()),
                Vec::<String>::new(),
                "the user root is left alone"
            );
        }

        /// An upload refused before it took an arm was minted and held its
        /// row's ticket when it was refused. The first two are refused by
        /// the route's extractors, before the handler runs: a query that
        /// names a file root that is none, and a body that declares no
        /// boundary. The others are refused by the row's resolver, in its
        /// order: a query that names the draft root, before the body is
        /// read; a body that never carries its boundary; a form with no
        /// `file` part; an empty file; an unknown root; a form with no
        /// document directory; a draft directory that is a path; a draft
        /// attachment with no lifetime id; and a lifetime id with no draft
        /// root. Each answers 400 in the words of what refused it, leaves
        /// no branch record, admits nothing, pins nothing and writes
        /// nothing, in the user root or in the draft.
        #[tokio::test]
        async fn an_attachment_refused_before_its_arm_takes_no_branch_and_writes_nothing() {
            let fx = drafted();
            let log = fx.state.workspace.gate.test_witness();
            let before = names_in(&fx.folder);
            let id = fx.id.as_bytes();
            let file: Part<'_> = ("file", Some("image.png"), &b"mine"[..]);
            let root_dir: Part<'_> = ("dir", None, &b""[..]);
            let draft_root: Part<'_> = ("root", None, &b"draft"[..]);
            let with_boundary = format!("multipart/form-data; boundary={BOUNDARY}");
            let with_boundary = with_boundary.as_str();
            let tagged = format!("/api/attachments?root=draft&draft_id={}", fx.id);
            let tagged = tagged.as_str();
            for (name, uri, content_type, body, refusal) in [
                (
                    "a query that names no file root",
                    "/api/attachments?root=nowhere",
                    with_boundary,
                    form(&[root_dir, file]),
                    "the query string does not match what this route accepts",
                ),
                (
                    "a body that declares no boundary",
                    ATTACH,
                    "multipart/form-data",
                    form(&[root_dir, file]),
                    "the multipart request has no valid boundary",
                ),
                (
                    "a query that names the draft root",
                    tagged,
                    with_boundary,
                    form(&[root_dir, file]),
                    "an attachment's root and draft_id belong in its multipart form, not the query",
                ),
                (
                    "a body that never carries its boundary",
                    ATTACH,
                    with_boundary,
                    b"not a form".to_vec(),
                    "multipart parse: Error parsing `multipart/form-data` request",
                ),
                (
                    "a form with no file",
                    ATTACH,
                    with_boundary,
                    form(&[root_dir]),
                    "missing `file` part in multipart body",
                ),
                (
                    "an empty file",
                    ATTACH,
                    with_boundary,
                    form(&[root_dir, ("file", Some("image.png"), &b""[..])]),
                    "empty file",
                ),
                (
                    "an unknown root",
                    ATTACH,
                    with_boundary,
                    form(&[("root", None, &b"filesystem"[..]), root_dir, file]),
                    "unknown attachment root",
                ),
                (
                    "a form with no document directory",
                    ATTACH,
                    with_boundary,
                    form(&[file]),
                    "open or create a document before uploading an attachment",
                ),
                (
                    "a draft directory that is a path",
                    ATTACH,
                    with_boundary,
                    form(&[
                        draft_root,
                        ("draft_id", None, id),
                        ("dir", None, &b"b/sub"[..]),
                        file,
                    ]),
                    "invalid draft attachment directory",
                ),
                (
                    "a draft attachment with no lifetime id",
                    ATTACH,
                    with_boundary,
                    form(&[draft_root, ("dir", None, &b"b"[..]), file]),
                    "draft_id is required for a draft attachment",
                ),
                (
                    "a lifetime id with no draft root",
                    ATTACH,
                    with_boundary,
                    form(&[("draft_id", None, id), root_dir, file]),
                    "draft_id requires root=draft",
                ),
            ] {
                let request = Request::post(uri)
                    .header("content-type", content_type)
                    .body(Body::from(body))
                    .expect("request");
                let response = send(&fx.state, request).await;
                let minted = issued(&response);
                let (status, _, body) = answer(response).await;
                assert_eq!(
                    (status, body),
                    (StatusCode::BAD_REQUEST, json!({"error": refusal})),
                    "{name}"
                );
                assert!(
                    minted.ticket,
                    "{name}: the request held its row's ticket when it was refused"
                );
                assert_eq!(log.branches_of(minted.nonce), [], "{name}");
            }
            assert_eq!(log.branches(), [], "a refused upload takes no arm");
            assert_eq!(log.admissions(), [], "a refused upload admits nothing");
            assert_eq!(log.effects(), [], "a refused upload pins nothing");
            assert_eq!(
                names_in(fx.root.path()),
                Vec::<String>::new(),
                "nothing is written in the user root"
            );
            assert_eq!(
                names_in(&fx.folder),
                before,
                "nothing is written in the draft"
            );
        }

        /// The admit of an upload of `image.png`, holding `bytes`, beside a
        /// document of the root, that a real request to `state`'s
        /// attachment row yields through the row's own resolver, on a
        /// multipart body read as the route's handler reads one.
        async fn file_admit(state: &Arc<AppState>, bytes: &[u8]) -> Admit<AttachFile> {
            let row = minted_row::<PostAttachments>(state, ATTACH).await;
            let request = attach_request(ATTACH, file_form("", bytes));
            let multipart = Multipart::from_request(request, &())
                .await
                .expect("a multipart body");
            match row
                .resolve((MutationWindowQuery::default(), multipart))
                .await
            {
                PostAttachmentsArms::Workspace(admit) => admit,
                _ => panic!("a form that names no root takes the Workspace arm"),
            }
        }

        /// The admit of an upload of `image.png`, holding `bytes`, into the
        /// draft `b` under `id`, that a real request to `state`'s attachment
        /// row yields through the row's own resolver, on a multipart body
        /// read as the route's handler reads one.
        async fn draft_admit(state: &Arc<AppState>, id: &str, bytes: &[u8]) -> Admit<DraftAttach> {
            let row = minted_row::<PostAttachments>(state, ATTACH).await;
            let request = attach_request(ATTACH, draft_form(id, bytes));
            let multipart = Multipart::from_request(request, &())
                .await
                .expect("a multipart body");
            match row
                .resolve((MutationWindowQuery::default(), multipart))
                .await
            {
                PostAttachmentsArms::Draft(admit) => admit,
                _ => panic!("a form that names the draft root takes the Draft arm"),
            }
        }

        /// Two tenants in one generation: the admit of an upload beside a
        /// document one minted, handed to the other's operation, is refused
        /// as an invariant broken, with nothing admitted and nothing written
        /// in either workspace. The tenant's own admit, minted the same way,
        /// writes the file under its one admission.
        #[tokio::test]
        async fn another_tenants_attach_admit_writes_nothing() {
            let (_cfg, root, ours) = attachment_state();
            let (_their_cfg, their_root, theirs) = attachment_state();
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let foreign = file_admit(&theirs, b"theirs").await;
            let response = top_level(ours.workspace.op_attach_file(&ours, foreign)).await;
            assert_identity_refused(response).await;
            assert_eq!(names_in(root.path()), Vec::<String>::new());
            assert_eq!(names_in(their_root.path()), Vec::<String>::new());
            assert_eq!(ours.workspace.gate.test_witness().admissions(), []);
            assert_eq!(theirs.workspace.gate.test_witness().admissions(), []);

            let own = file_admit(&ours, b"mine").await;
            let response = top_level(ours.workspace.op_attach_file(&ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                std::fs::read(root.path().join("image.png")).ok(),
                Some(b"mine".to_vec())
            );
            assert_eq!(
                ours.workspace.gate.test_witness().admissions(),
                [created(&["", "image.png"], generation)]
            );
        }

        /// The admit of an upload into a draft that another tenant minted,
        /// naming this tenant's draft by its lifetime id, is refused with
        /// the draft not pinned and nothing written in it; the tenant's own
        /// pins the draft once and writes the file.
        #[tokio::test]
        async fn another_tenants_draft_attach_admit_writes_nothing() {
            let fx = drafted();
            let ours = &fx.state;
            let (_their_cfg, _their_root, theirs) = attachment_state();
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let before = names_in(&fx.folder);
            let foreign = draft_admit(&theirs, &fx.id, b"theirs").await;
            let response = top_level(ours.workspace.op_draft_attach(ours, foreign)).await;
            assert_identity_refused(response).await;
            assert_eq!(names_in(&fx.folder), before);
            assert_eq!(ours.workspace.gate.test_witness().effects(), []);
            assert_eq!(theirs.workspace.gate.test_witness().effects(), []);

            let own = draft_admit(ours, &fx.id, b"mine").await;
            let response = top_level(ours.workspace.op_draft_attach(ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(fx.attached(), Some(b"mine".to_vec()));
            let effects: Vec<_> = ours
                .workspace
                .gate
                .test_witness()
                .effects()
                .into_iter()
                .map(|record| (record.generation, record.effect))
                .collect();
            assert_eq!(
                effects,
                [
                    (
                        generation,
                        Effect::DraftPin {
                            name: "b".to_owned(),
                            id: fx.id.clone(),
                        }
                    ),
                    (
                        generation,
                        Effect::Sidecar {
                            op: OpId::DraftAttach,
                            draft: "b".to_owned(),
                            id: fx.id.clone(),
                        }
                    ),
                ]
            );
            assert_eq!(
                ours.workspace.gate.test_witness().admissions(),
                [],
                "an attachment of a draft admits no path"
            );
        }

        /// A gate that leaves the request's generation, or closes, between
        /// the mint and the operation's first look at it, before the
        /// operation reads the cell: 503 `path_busy` with `Retry-After: 1`.
        /// The request took its arm, and that is all it left: the draft is
        /// not pinned, nothing is written in it and nothing is admitted.
        #[tokio::test]
        async fn a_gate_that_moved_before_the_cell_is_read_refuses_a_draft_attachment() {
            for moved in [Moved::NewGeneration, Moved::Closed] {
                let name = format!("{moved:?}");
                let fx = drafted();
                let before = names_in(&fx.folder);
                // After the mint, the resolver and the admit's verification,
                // before the operation looks at the gate.
                let count = move_gate_at(&fx.state, Step::Verified, moved);
                let response = fx.attach(b"draft bytes").await;
                assert_eq!(count.load(Ordering::SeqCst), 1, "{name}");
                let minted = assert_path_busy(response, &name).await;
                let log = fx.state.workspace.gate.test_witness();
                assert_eq!(log.branches(), [took(Branch::Draft, minted)], "{name}");
                assert_eq!(log.effects(), [], "{name}: no pin and no write");
                assert_eq!(log.admissions(), [], "{name}");
                assert_eq!(names_in(&fx.folder), before, "{name}");
            }
        }

        /// A request minted before a reset's first fence, whose operation
        /// looks at the cell once the reset holds it, the reset having come
        /// before the operation's first look at the gate or between that
        /// look and its read of the cell. Where the reset has closed the
        /// gate into a new generation the request's sample is stale, and it
        /// is told so, 503 `path_busy`, the held cell notwithstanding.
        /// Where it has not, the request meets the held cell in its own
        /// generation and is answered by the cell. Neither pins the draft
        /// or writes in it.
        #[tokio::test]
        async fn a_held_cell_never_hides_a_draft_attachments_stale_generation() {
            for (at, fenced) in [
                (Step::Verified, true),
                (Step::Judged, true),
                (Step::Verified, false),
                (Step::Judged, false),
            ] {
                let name = format!("at {at:?}, fenced {fenced}");
                let fx = drafted();
                let before = names_in(&fx.folder);
                let held = Arc::new(Mutex::new(None));
                fx.state.workspace.gate.test_witness().on_step({
                    let cell = Arc::clone(&fx.state.workspace.cell);
                    let gate = Arc::downgrade(&fx.state.workspace.gate);
                    let held = Arc::clone(&held);
                    move |step: Step| {
                        if step != at {
                            return;
                        }
                        // What a reset does first: the cell's write guard,
                        // then its first fence, which closes the gate into a
                        // new generation.
                        let guard = Arc::clone(&cell)
                            .try_write_owned()
                            .expect("the cell is free");
                        if fenced {
                            let gate = gate.upgrade().expect("the tenant's gate");
                            gate.test_close();
                            gate.test_advance_generation();
                        }
                        *held.lock().unwrap() = Some(guard);
                    }
                });
                let response = fx.attach(b"draft bytes").await;
                assert!(
                    held.lock().unwrap().is_some(),
                    "{name}: the reset took the cell after the mint"
                );
                let minted = if fenced {
                    assert_path_busy(response, &name).await
                } else {
                    let minted = issued(&response);
                    let (status, retry, body) = answer(response).await;
                    assert_eq!(
                        (status, retry.as_deref(), body),
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Some("1"),
                            json!({"error": crate::error::WORKSPACE_BUSY})
                        ),
                        "{name}: a held cell in the request's own generation"
                    );
                    assert!(minted.ticket, "{name}: the request was minted");
                    minted
                };
                let log = fx.state.workspace.gate.test_witness();
                assert_eq!(log.branches(), [took(Branch::Draft, minted)], "{name}");
                assert_eq!(log.effects(), [], "{name}: no pin and no write");
                assert_eq!(log.admissions(), [], "{name}");
                assert_eq!(names_in(&fx.folder), before, "{name}");
            }
        }

        /// A gate that leaves the request's generation, or closes, once the
        /// upload into a draft has read the cell, pinned its draft and
        /// picked its name, before it writes: the job's own judge refuses
        /// it, 503 `path_busy` with `Retry-After: 1`. The pin was taken, and
        /// is recorded; nothing is written in the draft, no write is
        /// recorded and nothing is admitted.
        #[tokio::test]
        async fn a_gate_that_moved_before_the_write_refuses_a_draft_attachment() {
            for moved in [Moved::NewGeneration, Moved::Closed] {
                let name = format!("{moved:?}");
                let fx = drafted();
                let generation = fx.state.workspace.gate.test_generation();
                let before = names_in(&fx.folder);
                // In the upload's job, the draft pinned and the name picked,
                // before the job's own look at the gate.
                let count = move_gate_at(&fx.state, Step::Released, moved);
                let response = fx.attach(b"draft bytes").await;
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    1,
                    "{name}: the upload came to its write once"
                );
                let minted = assert_path_busy(response, &name).await;
                let log = fx.state.workspace.gate.test_witness();
                assert_eq!(log.branches(), [took(Branch::Draft, minted)], "{name}");
                assert_eq!(
                    log.effects(),
                    [pin_record(minted, generation, &fx.id)],
                    "{name}: the pin, and no write"
                );
                assert_eq!(log.admissions(), [], "{name}");
                assert_eq!(names_in(&fx.folder), before, "{name}");
                assert_eq!(fx.attached(), None, "{name}");
            }
        }

        /// An upload into a draft whose name is taken tries the next name,
        /// and its job judges the gate again before that create. With the
        /// gate left alone the second name is written, under the one pin. A
        /// gate that leaves the request's generation, or closes, once the
        /// first name was found taken refuses the second try, 503
        /// `path_busy` with `Retry-After: 1`: the pin is recorded, no write
        /// is, and the draft holds what it held.
        #[tokio::test]
        async fn a_draft_attachment_judges_the_gate_again_before_each_name_it_tries() {
            for moved in [None, Some(Moved::NewGeneration), Some(Moved::Closed)] {
                let name = format!("{moved:?}");
                let fx = drafted();
                let generation = fx.state.workspace.gate.test_generation();
                fx.workspace
                    .draft_files()
                    .unwrap()
                    .create_bytes("b/image.png", &fx.id, b"theirs")
                    .unwrap();
                let before = names_in(&fx.folder);
                let tries = Arc::new(AtomicUsize::new(0));
                fx.state.workspace.gate.test_witness().on_step({
                    let gate = Arc::downgrade(&fx.state.workspace.gate);
                    let tries = Arc::clone(&tries);
                    move |step: Step| {
                        if step != Step::Released {
                            return;
                        }
                        // The first name was found taken, and the second
                        // try's own look at the gate is next.
                        if let (1, Some(moved)) = (tries.fetch_add(1, Ordering::SeqCst), moved) {
                            moved.on(&gate.upgrade().expect("the tenant's gate"));
                        }
                    }
                });
                let response = fx.attach(b"mine").await;
                assert_eq!(
                    tries.load(Ordering::SeqCst),
                    2,
                    "{name}: the upload came to a write twice"
                );
                let second = std::fs::read(fx.folder.join("image-1.png")).ok();
                let log = fx.state.workspace.gate.test_witness();
                if moved.is_some() {
                    let minted = assert_path_busy(response, &name).await;
                    assert_eq!(
                        log.effects(),
                        [pin_record(minted, generation, &fx.id)],
                        "{name}: the pin, and no write"
                    );
                    assert_eq!(second, None, "{name}");
                    assert_eq!(names_in(&fx.folder), before, "{name}");
                } else {
                    let minted = issued(&response);
                    let (status, _, body) = answer(response).await;
                    assert_eq!(
                        (status, &body["path"]),
                        (StatusCode::OK, &json!("b/image-1.png")),
                        "{name}: {body}"
                    );
                    assert_eq!(
                        log.effects(),
                        [
                            pin_record(minted, generation, &fx.id),
                            write_record(minted, generation, &fx.id)
                        ],
                        "{name}: the pin, then the one write"
                    );
                    assert_eq!(second, Some(b"mine".to_vec()), "{name}");
                }
                assert_eq!(
                    fx.attached(),
                    Some(b"theirs".to_vec()),
                    "{name}: the taken name holds what it held"
                );
                assert_eq!(log.admissions(), [], "{name}");
            }
        }
    }
}
