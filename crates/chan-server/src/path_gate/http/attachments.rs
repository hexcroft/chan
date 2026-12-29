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

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chan_workspace::{AtomicWriteKind, ChanError, Workspace};

use crate::error::{err, err_from, err_state};
use crate::extract::{Multipart, Query};
use crate::path_gate::doc_sessions::Destination;
use crate::routes::files::{
    admit_create, draft_event, editors_closing, editors_frozen_response, make_folders,
    session_path, take_back_folders, FileIdentity, FileRoot, MutationWindowQuery,
};
use crate::routes::{run_blocking, run_to_end};
use crate::signal::now_unix_secs;
use crate::state::AppState;
use crate::util::{slugify_for_filename, split_filename};

pub async fn api_post_attachment(
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    mut multipart: Multipart,
) -> Response {
    // The parts carry an attachment's identity. A tag in the query would be
    // ignored below and the file written into the same-named user-root
    // directory, so it is refused before the body is read.
    if window.refuses_workspace_identity() {
        return err(
            StatusCode::BAD_REQUEST,
            "an attachment's root and draft_id belong in its multipart form, not the query".into(),
        );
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
                                return err(
                                    StatusCode::BAD_REQUEST,
                                    format!("multipart read: {e}"),
                                );
                            }
                        };
                        chosen = Some((filename, bytes));
                    }
                    "dir" => match field.text().await {
                        Ok(s) => dir_override = Some(s),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    "root" => match field.text().await {
                        Ok(s) => root_value = Some(s),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    "draft_id" => match field.text().await {
                        Ok(s) => draft_id = Some(s),
                        Err(e) => {
                            return err(StatusCode::BAD_REQUEST, format!("multipart read: {e}"));
                        }
                    },
                    _ => {}
                }
            }
            Ok(None) => break,
            Err(e) => {
                return err(StatusCode::BAD_REQUEST, format!("multipart parse: {e}"));
            }
        }
    }

    let Some((original, bytes)) = chosen else {
        return err(
            StatusCode::BAD_REQUEST,
            "missing `file` part in multipart body".into(),
        );
    };

    if bytes.is_empty() {
        return err(StatusCode::BAD_REQUEST, "empty file".into());
    }

    let root = match root_value.as_deref() {
        None | Some("workspace") => FileRoot::Workspace,
        Some("draft") => FileRoot::Draft,
        Some(_) => return err(StatusCode::BAD_REQUEST, "unknown attachment root".into()),
    };
    let Some(dir) = dir_override else {
        return err(
            StatusCode::BAD_REQUEST,
            "open or create a document before uploading an attachment".into(),
        );
    };
    if root == FileRoot::Draft
        && (dir.is_empty() || dir.contains('/') || dir.contains('\\') || dir == "." || dir == "..")
    {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid draft attachment directory".into(),
        );
    }
    if root == FileRoot::Draft && draft_id.as_deref().is_none_or(str::is_empty) {
        return err(
            StatusCode::BAD_REQUEST,
            "draft_id is required for a draft attachment".into(),
        );
    }
    if root == FileRoot::Workspace && draft_id.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            "draft_id requires root=draft".into(),
        );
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

    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(e) => return err_state(&e),
    };
    const LAST_ATTEMPT: u32 = 1001;
    let candidate = move |dir: &str, attempt: u32| {
        let mut name = match attempt {
            0 => stem_or_default.clone(),
            LAST_ATTEMPT => format!("{stem_or_default}-{}", now_unix_secs()),
            n => format!("{stem_or_default}-{n}"),
        };
        if !ext.is_empty() {
            name.push('.');
            name.push_str(&ext);
        }
        if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        }
    };

    if root == FileRoot::Draft {
        let events_tx = state.events_tx.clone();
        let source_w = window.window().map(str::to_string);
        let result = run_blocking("attachment write", move || {
            let pin = workspace.pin_draft(&dir, draft_id.as_deref().expect("checked above"))?;
            for attempt in 0..=LAST_ATTEMPT {
                let rel = candidate(&dir, attempt);
                #[cfg(test)]
                tests::pause_before_publish(workspace.root(), bytes[0]);
                match pin
                    .workspace()
                    .draft_files()?
                    .create_bytes(&rel, pin.id(), &bytes)
                {
                    Ok(()) => {
                        let identity = FileIdentity::draft(rel, pin.id().to_string());
                        // Drafts have no watcher, so the worker announces the write.
                        #[cfg(test)]
                        crate::routes::announce_hold::after_store(source_w.as_deref());
                        let event =
                            draft_event("modified", identity.clone(), None, source_w.as_deref());
                        let _ = events_tx.send(event);
                        return Ok(identity);
                    }
                    Err(ChanError::PathAlreadyExists(_)) if attempt < LAST_ATTEMPT => continue,
                    Err(error) => return Err(error),
                }
            }
            unreachable!("the final exclusive publication returns success or an error")
        })
        .await;
        return match result {
            Ok(Ok(identity)) => Json(identity).into_response(),
            Ok(Err(error)) => err_from(&error),
            Err(failed) => failed.into_response(),
        };
    }

    run_to_end("attachment write", async move {
        for attempt in 0..=LAST_ATTEMPT {
            let rel = match session_path(&candidate(&dir, attempt)) {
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
            let (paths, folders) = match admit_create(&state, &workspace, &rel).await {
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
                .doc_sessions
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
                Err(error) => {
                    if retry(&error) {
                        continue;
                    }
                    return err_from(&error);
                }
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
        let app = axum::Router::new()
            .route("/api/attachments", axum::routing::post(api_post_attachment))
            .with_state(Arc::clone(state));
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
        let workspace = state.try_workspace().unwrap();
        workspace.write_bytes("top/image.png", b"original").unwrap();
        for (dir, key) in [("./top//", "top/image-1.png"), ("top/a/b", "top/a")] {
            let held = state.gate.test_hold_key(key).await;
            let (status, retry, body) = post_attachment(&state, dir, "image.png", b"mine").await;
            drop(held);
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{key}: {body}");
            assert_eq!(retry.as_deref(), Some("1"));
            assert_eq!(body["code"], "path_busy");
            assert_eq!(state.gate.test_keys_in_use(), 0);
            assert!(state.gate.fences().is_empty());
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
        let workspace = state.try_workspace().unwrap();
        workspace.create_dir("top").unwrap();
        let leaf = "top/a/b/image.png";
        let seen = Arc::new(Mutex::new(None));
        let _hook = chan_workspace::judged_publish_hooks::set(&workspace.root().join(leaf), {
            let state = Arc::clone(&state);
            let seen = Arc::clone(&seen);
            move || {
                let keys = ["top", "top/a", "top/a/b", leaf];
                *seen.lock().unwrap() = Some((
                    keys.map(|key| state.gate.test_users(key)),
                    keys.map(|key| state.gate.fences().covers(key)),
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
        assert_eq!(state.gate.test_keys_in_use(), 0);
        assert!(state.gate.fences().is_empty());
    }

    #[tokio::test]
    async fn attachment_creation_takes_back_only_its_own_empty_folders() {
        let (_cfg, root, state) = attachment_state();
        let workspace = state.try_workspace().unwrap();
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
        assert_eq!(state.gate.test_keys_in_use(), 0);
        assert!(state.gate.fences().is_empty());
    }

    #[tokio::test]
    async fn attachment_creation_refuses_a_dirty_deletion_without_trying_a_suffix() {
        let (_cfg, root, state) = attachment_state();
        let workspace = state.try_workspace().unwrap();
        let path = "top/note.md";
        workspace.write_text(path, "base").unwrap();
        let page = state
            .doc_sessions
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
        let workspace = state.try_workspace().unwrap();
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
        state.doc_sessions.load_recoveries(&workspace).await;
        workspace.remove(path).unwrap();
        let frozen = state.scene_sessions.freeze();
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
        let workspace = state.try_workspace().unwrap();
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
            .doc_sessions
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
                Arc::clone(&state.doc_sessions),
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
            .doc_sessions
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
                    state.gate.test_keys_in_use(),
                    state.gate.fences().is_empty()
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
        state.library.register_workspace(root.path()).unwrap();
        let workspace = state.library.open_workspace(root.path()).unwrap();
        let indexer = Arc::new(crate::path_gate::indexer::Indexer::spawn(
            workspace.clone(),
            state.index_events_tx.subscribe(),
            false,
            chan_workspace::SearchAggression::Conservative,
            Arc::new(chan_workspace::NoProgress),
            state.events_tx.clone(),
        ));
        *state.workspace_cell.try_write().unwrap() = Some(crate::state::WorkspaceCell {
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
        let app = axum::Router::new()
            .route("/api/attachments", axum::routing::post(api_post_attachment))
            .with_state(state);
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
        let app = axum::Router::new()
            .route("/api/attachments", axum::routing::post(api_post_attachment))
            .with_state(state);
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
        let app = axum::Router::new()
            .route("/api/attachments", axum::routing::post(api_post_attachment))
            .with_state(state);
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
}
