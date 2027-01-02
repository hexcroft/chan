//! `POST /api/open` on a workspace tenant: the resolver of the row, and the
//! typed operation its Workspace arm runs.
//!
//! The row has three arms, and what the request names picks one. A graph
//! link is queued for the asking window and touches no workspace state. A
//! path is probed against the workspace once
//! ([`probe_open`](control::probe_open)): one that leaves the workspace is
//! handed to the host here, inside the resolver, since the forward reads
//! the tenant's scope, and the arm carries the host's answer; one that
//! stays is opened by [`TenantWorkspace::op_open_path`] on the admit that
//! binds what the probe found, so the path is never judged against the tree
//! a second time.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_shell::{is_vnc_uri, parse_vnc_uri, VncTarget, GRAPH_LINK_PREFIX};

use super::super::control::{self, OpenError, OpenInput, OpenRoutingError, Probe, RoutedOpen};
use super::super::op::{Admit, Admitted, OpenPath};
use super::super::TenantWorkspace;
use super::endpoint::PostOpen;
use super::row::resolver::Resolver;
use super::Row;
use crate::error::err;
use crate::route_authority::Branch;
use crate::routes::open::{home_relative, OpenRequest};
use crate::routes::run_blocking;
use crate::state::AppState;

/// The arms of `POST /api/open`.
pub(crate) enum OpenArms {
    /// The target lies in the workspace: the admit of its open, which holds
    /// the asking window, what the probe found of the target and the
    /// workspace the probe judged it against.
    Workspace(Admit<OpenPath>),
    /// The target is a graph link: the asking window and the link, for the
    /// handler to queue.
    GraphLink { window_id: String, link: String },
    /// The target is a VNC URI: the asking window and parsed target, for the
    /// handler to queue.
    Vnc {
        window_id: String,
        target: VncTarget,
    },
    /// The target lies outside the workspace: what the host answered the
    /// forward, which has already run.
    HostOpen(Result<RoutedOpen, OpenRoutingError>),
    /// The request was refused before it took an arm, or the row refused
    /// the way out the resolver took: the answer.
    Refused(Response),
}

impl Resolver for PostOpen {
    type Input = OpenRequest;
    type Arms = OpenArms;

    /// The request is judged in this order, and a refusal ahead of an arm
    /// takes none: no window named, a window that is not connected, no
    /// target. A graph link then takes its arm. A path needs the
    /// tenant's workspace, whose cell is read once without waiting; it is
    /// made absolute against the workspace's root, or against the server's
    /// home for a `~` under `must_exist`, and under `must_exist` a path that
    /// is missing or is neither a file nor a folder is refused.
    ///
    /// The probe comes last and runs once. A target outside the workspace
    /// leaves through the host arm before the host is asked, so a row with
    /// no such arm asks no host, and the host is then asked with the path,
    /// the window, the focus and the choice for a missing file exactly as
    /// the request gave them; a tenant with no host answers the guidance
    /// through the same arm. A target that stays takes the Workspace arm on
    /// the row's ticket, its admit bound to the probe's own resolution.
    async fn resolve(row: Row<Self>, req: OpenRequest) -> OpenArms {
        let state = Arc::clone(row.state());
        let window_id = req.window_id.trim().to_string();
        if window_id.is_empty() {
            return OpenArms::Refused(err(StatusCode::BAD_REQUEST, "window_id is required".into()));
        }
        if let Err(error) =
            crate::control_socket::require_connected_window(&state.session_registry, &window_id)
        {
            return OpenArms::Refused(err(StatusCode::BAD_REQUEST, error));
        }
        let target = req.target.trim().to_string();
        if target.is_empty() {
            return OpenArms::Refused(err(StatusCode::BAD_REQUEST, "target is required".into()));
        }
        if target.starts_with(GRAPH_LINK_PREFIX) {
            return match row.leave(Branch::GraphLink) {
                Ok(()) => OpenArms::GraphLink {
                    window_id,
                    link: target,
                },
                Err(refused) => OpenArms::Refused(*refused),
            };
        }
        if is_vnc_uri(&target) {
            let parsed = match parse_vnc_uri(&target) {
                Ok(parsed) => parsed,
                Err(message) => {
                    return OpenArms::Refused(err(StatusCode::BAD_REQUEST, message));
                }
            };
            return match row.leave(Branch::VncUri) {
                Ok(()) => OpenArms::Vnc {
                    window_id,
                    target: parsed,
                },
                Err(refused) => OpenArms::Refused(*refused),
            };
        }
        let workspace = match state.workspace.snapshot() {
            Ok((workspace, _)) => workspace,
            Err(e) => return OpenArms::Refused(crate::error::err_state(&e)),
        };
        // Relative targets resolve against the workspace root (the launcher has
        // no cwd, unlike `cs open`); absolute ones pass verbatim. A link's `~/`
        // is the home of the user the server runs as, as its shell would read it.
        let requested = match home_relative(&target).filter(|_| req.must_exist) {
            Some(rest) => match dirs::home_dir() {
                Some(home) => home.join(rest),
                None => {
                    return OpenArms::Refused(err(
                        StatusCode::BAD_REQUEST,
                        "the server has no home directory to expand ~ against".into(),
                    ));
                }
            },
            None => PathBuf::from(&target),
        };
        let requested = if requested.is_absolute() {
            requested
        } else {
            workspace.root().join(requested)
        };
        // Under must_exist neither opener, the workspace's or the routed
        // standalone window's, creates anything: each refuses, with its own
        // reason, a path it cannot lstat (one that is missing, escapes its root,
        // or was removed after the check below). The check itself refuses a
        // special file.
        let missing = if req.must_exist {
            chan_library::MissingPath::Refuse
        } else {
            chan_library::MissingPath::Create
        };
        if req.must_exist {
            // A path that does not exist answers 404 before anything is routed,
            // and one that is neither a file nor a directory (a FIFO, a device,
            // a socket, reached directly or through a symlink) is refused: a link
            // opens a file or a folder.
            let probe = requested.clone();
            match run_blocking("open", move || std::fs::metadata(probe)).await {
                Err(failed) => return OpenArms::Refused(failed.into_response()),
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    return OpenArms::Refused(err(
                        StatusCode::NOT_FOUND,
                        format!("not found: {}", requested.display()),
                    ));
                }
                Ok(Ok(meta)) if !meta.is_file() && !meta.is_dir() => {
                    return OpenArms::Refused(err(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "cannot open {}: not a regular file or directory",
                            requested.display()
                        ),
                    ));
                }
                Ok(_) => {}
            }
        }
        let resolved = match control::probe_open(workspace.root(), &requested).await {
            Ok(Probe::Inside(resolved)) => resolved,
            Ok(Probe::Escapes) => {
                if let Err(refused) = row.leave(Branch::HostOpen) {
                    return OpenArms::Refused(*refused);
                }
                return OpenArms::HostOpen(
                    control::forward_open(
                        &state.workspace,
                        &requested,
                        &window_id,
                        true,
                        missing,
                        &state.session_registry,
                        &state.events_tx,
                    )
                    .await,
                );
            }
            Err(error) => {
                return OpenArms::Refused(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                ));
            }
        };
        let input = OpenInput {
            window_id,
            resolved,
            missing,
            workspace,
            destination: None,
            focus: true,
        };
        match row.admit_arm::<OpenPath>(Branch::Workspace, input) {
            Ok(admit) => OpenArms::Workspace(admit),
            Err(refused) => OpenArms::Refused(*refused),
        }
    }
}

impl TenantWorkspace {
    /// Open the path the request names in the window that asked, on what
    /// the request's probe found of it: an entry that exists is queued for
    /// the window as what it is, a folder to browse, a text file to edit,
    /// any other file revealed in its folder, and a file that is missing is
    /// created empty and queued, unless the request refuses to create. The
    /// answer is the queued acknowledgement.
    ///
    /// Only the create admits at the gate: one create of the path, with the
    /// folder it is made in held beside it. An entry that exists is opened
    /// under no admission.
    ///
    /// Refused with nothing queued and nothing made: an admit that is not
    /// this tenant's own for this operation, or that no route's mint made,
    /// the control socket minting admits of the open too; a path the probe
    /// could not name; a path that cannot be opened; and a create the gate,
    /// the editors or the workspace refuse.
    pub(crate) async fn op_open_path(
        &self,
        state: &Arc<AppState>,
        admit: Admit<OpenPath>,
    ) -> Result<String, OpenError> {
        let admitted = admit.verify_on(self, state)?;
        let admitted = Admitted::from_http(admitted)?;
        open_for_http(self, state, admitted.input, admitted.expected).await
    }
}

/// The local body of an open, for a request over HTTP, on `tenant`, which
/// verified the open's admit: the window's command rides the tenant's
/// events, and a create runs on the tenant's own state, which a request in
/// hand keeps alive, admitted in the generation `expected` the request was
/// minted in.
async fn open_for_http(
    tenant: &TenantWorkspace,
    state: &Arc<AppState>,
    input: OpenInput,
    expected: u64,
) -> Result<String, OpenError> {
    control::open_path(
        tenant,
        input,
        || Some(Arc::clone(state)),
        &state.session_registry,
        &state.events_tx,
        expected,
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use axum::body::Body;
    use axum::http::{header, Request};
    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tokio::sync::broadcast;
    use tower::ServiceExt;

    use super::super::test_support::{issued, minted_row, request_admissions};
    use super::super::Issued;
    use super::*;
    use crate::path_gate::control::resolutions;
    use crate::path_gate::witness::{AdmissionRecord, BranchRecord};
    use crate::path_gate::{top_level, Op};
    use crate::route_authority::{OpId, TenantTable, Verb};
    use crate::routes::open::tests::{guidance, test_state};

    const OPEN: &str = "/api/open";

    /// One `POST /api/open` through the tenant's own router, with `body` as
    /// it is and the fixture's bearer.
    async fn post(state: &Arc<AppState>, body: String) -> Response {
        crate::router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(OPEN)
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    /// An open of `target` for the fixture's window, which is connected.
    async fn open(state: &Arc<AppState>, target: &str) -> Response {
        post(
            state,
            json!({"window_id": "w-1", "target": target}).to_string(),
        )
        .await
    }

    /// The status of `response` and its JSON body.
    async fn answer(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).expect("a JSON answer"),
        )
    }

    /// The root the tenant's workspace resolves paths against: what its
    /// resolutions are counted under.
    fn pinned_root(state: &AppState) -> PathBuf {
        let (workspace, _) = state.workspace.snapshot().expect("a live workspace");
        workspace.root().to_path_buf()
    }

    /// The record of the request `issued` names taking `branch` of the
    /// open row.
    fn took(branch: Branch, issued: Issued) -> BranchRecord {
        BranchRecord {
            table: TenantTable::Workspace,
            verb: Verb::Post,
            path: OPEN,
            branch,
            nonce: issued.nonce,
        }
    }

    /// The window commands queued on `rx` so far, oldest first.
    fn commands(rx: &mut broadcast::Receiver<String>) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(frame) => {
                    let frame: Value = serde_json::from_str(&frame).expect("a JSON frame");
                    if frame["type"] == "window_command" {
                        frames.push(frame);
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => return frames,
                Err(error) => panic!("lost event evidence: {error}"),
            }
        }
    }

    /// The names in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("a readable folder")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn an_opens_create_carries_its_request_and_refused_it_creates_nothing() {
        for refuse in [false, true] {
            let (_cfg, root, mut rx, state, _guard) = test_state();
            let before = names_in(root.path());
            let gate = &state.workspace.gate;
            let log = gate.test_witness();
            if refuse {
                log.refuse_admissions(1, None);
            }
            let response = open(&state, "fresh.md").await;
            let records = request_admissions::<PostOpen>(
                log,
                0,
                &response,
                OpId::OpenPath,
                Some(Branch::Workspace),
            );
            if refuse {
                assert_eq!(response.headers()[header::RETRY_AFTER], "1");
                assert_eq!(
                    answer(response).await,
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"error":"path busy","code":"path_busy"}),
                    )
                );
                assert_eq!(records, []);
                assert_eq!(names_in(root.path()), before);
                assert_eq!(commands(&mut rx), [] as [Value; 0]);
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    records,
                    [AdmissionRecord {
                        op: Op::Create,
                        keys: vec![String::new(), "fresh.md".into()],
                        generation: gate.test_generation(),
                    }]
                );
                assert_eq!(std::fs::read(root.path().join("fresh.md")).unwrap(), b"");
                assert_eq!(commands(&mut rx)[0]["path"], "fresh.md");
            }
        }
    }

    /// An open of a missing file in the root takes the Workspace arm on its
    /// row's ticket and makes the file under one admission: a create of the
    /// file's path with the root's key, the folder it is made in, held
    /// beside it, in the gate's generation at admission, which this fixture
    /// leaves at the one the request was minted in. The file is queued for
    /// the asking window, and the path was resolved against the tree once.
    #[tokio::test]
    async fn a_missing_target_in_the_root_is_created_under_one_admission() {
        let (_cfg, root, mut rx, state, _guard) = test_state();
        let tree = pinned_root(&state);
        let before = names_in(root.path());
        let generation = state.workspace.gate.test_generation();
        let log = state.workspace.gate.test_witness();
        assert_eq!(resolutions(&tree), 0, "fixture: nothing resolved yet");

        let response = open(&state, "fresh.md").await;
        let issued = issued(&response);
        assert!(issued.ticket, "the row holds a ticket");
        assert_eq!(
            answer(response).await,
            (
                StatusCode::OK,
                json!({"message": "open request queued for fresh.md"})
            )
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("fresh.md")).ok(),
            Some(String::new()),
            "the file is made empty"
        );
        let mut after = before;
        after.push("fresh.md".to_owned());
        after.sort();
        assert_eq!(names_in(root.path()), after, "and nothing else is made");
        assert_eq!(
            commands(&mut rx),
            [json!({
                "type": "window_command", "window_id": "w-1", "command": "open_file",
                "focus": true, "path": "fresh.md",
            })]
        );
        assert_eq!(log.branches(), [took(Branch::Workspace, issued)]);
        assert_eq!(
            log.admissions(),
            [AdmissionRecord {
                op: Op::Create,
                keys: vec![String::new(), "fresh.md".to_owned()],
                generation,
            }],
            "one create of the path, the root's key beside it"
        );
        assert_eq!(log.effects(), []);
        assert_eq!(
            resolutions(&tree),
            1,
            "the probe's resolution is the request's only one"
        );
    }

    /// An open of a file that exists takes the Workspace arm, queues the
    /// file for the asking window and admits nothing: only a create holds
    /// a path. The path was resolved against the tree once.
    #[tokio::test]
    async fn an_existing_file_opens_with_no_admission() {
        let (_cfg, root, mut rx, state, _guard) = test_state();
        std::fs::write(root.path().join("notes.md"), "hello\n").unwrap();
        let tree = pinned_root(&state);
        let before = names_in(root.path());
        let log = state.workspace.gate.test_witness();

        let response = open(&state, "notes.md").await;
        let issued = issued(&response);
        assert!(issued.ticket, "the row holds a ticket");
        assert_eq!(
            answer(response).await,
            (
                StatusCode::OK,
                json!({"message": "open request queued for notes.md"})
            )
        );
        assert_eq!(
            commands(&mut rx),
            [json!({
                "type": "window_command", "window_id": "w-1", "command": "open_file",
                "focus": true, "path": "notes.md",
            })]
        );
        assert_eq!(log.branches(), [took(Branch::Workspace, issued)]);
        assert_eq!(log.admissions(), [], "an entry that exists holds no path");
        assert_eq!(log.effects(), []);
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes.md")).ok(),
            Some("hello\n".to_owned())
        );
        assert_eq!(names_in(root.path()), before, "nothing is made");
        assert_eq!(resolutions(&tree), 1);
    }

    /// A graph link takes its own arm, is queued for the asking window as
    /// the request sent it, and reaches no workspace state: nothing is
    /// admitted and no path is resolved.
    #[tokio::test]
    async fn a_graph_link_takes_its_branch_and_admits_nothing() {
        let (_cfg, _root, mut rx, state, _guard) = test_state();
        let tree = pinned_root(&state);
        let log = state.workspace.gate.test_witness();
        let link = "chan://graph?scope=fs&select=notes.md";

        let response = open(&state, link).await;
        let issued = issued(&response);
        assert!(
            issued.ticket,
            "the row holds a ticket, which this arm leaves unspent"
        );
        assert_eq!(
            answer(response).await,
            (
                StatusCode::OK,
                json!({"message": "graph link request queued"})
            )
        );
        assert_eq!(
            commands(&mut rx),
            [json!({
                "type": "window_command", "window_id": "w-1", "command": "open_graph_link",
                "focus": true, "link": link,
            })]
        );
        assert_eq!(log.branches(), [took(Branch::GraphLink, issued)]);
        assert_eq!(log.admissions(), []);
        assert_eq!(log.effects(), []);
        assert_eq!(resolutions(&tree), 0, "a link is no path to resolve");
    }

    /// `state` served by `host`: its tenant's scope names the host.
    #[cfg(unix)]
    fn hosted(state: &mut Arc<AppState>, host: &Arc<dyn chan_library::HostControl>) {
        let scope = chan_library::UnserveScope::Host(Arc::downgrade(host));
        let state = Arc::get_mut(state).expect("the fixture's state is not shared yet");
        state.workspace = state.workspace.test_with_scope(scope);
    }

    /// An open of a path outside the workspace takes the host arm and asks
    /// the host once, with the path, the asking window, the focus and the
    /// choice for a missing file as the request gave them. Nothing of the
    /// workspace is admitted, planned or made, and the path was resolved
    /// against the tree once. Under `must_exist` the host is told to create
    /// nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_escaping_target_is_forwarded_once_and_admits_nothing() {
        let (_cfg, root, mut rx, mut state, _guard) = test_state();
        let fake = Arc::new(crate::control_socket::FakeHost::routing(
            "outside.md",
            "w-outside",
            Some(("/terminal".into(), "standalone-token".into())),
        ));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        hosted(&mut state, &host);
        let tree = pinned_root(&state);
        let before = names_in(root.path());
        let log = state.workspace.gate.test_witness();
        let outside = TempDir::new().unwrap();
        let path = outside.path().join("outside.md");

        let response = open(&state, path.to_str().unwrap()).await;
        let first = issued(&response);
        assert!(
            first.ticket,
            "the row holds a ticket, which this arm leaves unspent"
        );
        assert_eq!(
            answer(response).await,
            (
                StatusCode::OK,
                json!({
                    "message": "open request queued for outside.md in standalone window \
                                w-outside (opening)",
                    "window": "w-outside",
                })
            )
        );
        assert_eq!(
            fake.open_requests(),
            [(path.clone(), "w-1".to_owned())],
            "the host is asked once, for the path and the window the request named"
        );
        assert_eq!(fake.open_focus(), [true]);
        assert_eq!(fake.open_missing(), [chan_library::MissingPath::Create]);
        assert_eq!(
            commands(&mut rx),
            [json!({
                "type": "window_command", "window_id": "w-1", "command": "open_window",
                "focus": true, "window": "w-outside", "prefix": "/terminal",
                "token": "standalone-token", "path": "outside.md",
            })],
            "the one command is the host's window, offered to the asking page"
        );
        assert_eq!(log.branches(), [took(Branch::HostOpen, first)]);
        assert_eq!(log.admissions(), [], "a forward admits no path");
        assert_eq!(log.effects(), []);
        assert!(!path.exists(), "the tenant makes nothing outside its root");
        assert_eq!(names_in(root.path()), before, "and nothing inside it");
        assert_eq!(resolutions(&tree), 1);

        // A path that exists, under must_exist: the host is told to create
        // nothing.
        std::fs::write(&path, "x\n").unwrap();
        let body = json!({"window_id": "w-1", "target": path, "must_exist": true});
        let response = post(&state, body.to_string()).await;
        let second = issued(&response);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            fake.open_requests(),
            [(path.clone(), "w-1".to_owned()), (path, "w-1".to_owned())]
        );
        assert_eq!(
            fake.open_missing(),
            [
                chan_library::MissingPath::Create,
                chan_library::MissingPath::Refuse
            ]
        );
        assert_eq!(
            log.branches(),
            [
                took(Branch::HostOpen, first),
                took(Branch::HostOpen, second)
            ]
        );
        assert_eq!(log.admissions(), []);
        assert_eq!(resolutions(&tree), 2, "one resolution for each request");
    }

    /// An open of a path outside the workspace on a tenant with no host
    /// takes the host arm all the same and answers the guidance: nothing is
    /// admitted or made, and the path was resolved against the tree once.
    #[tokio::test]
    async fn an_escaping_target_with_no_host_answers_the_guidance() {
        let (_cfg, root, mut rx, state, _guard) = test_state();
        let tree = pinned_root(&state);
        let before = names_in(root.path());
        let log = state.workspace.gate.test_witness();
        let outside = TempDir::new().unwrap();
        let path = outside.path().join("outside.md");

        let response = open(&state, path.to_str().unwrap()).await;
        let issued = issued(&response);
        assert_eq!(
            answer(response).await,
            (StatusCode::BAD_REQUEST, json!({"error": guidance(&path)}))
        );
        assert_eq!(log.branches(), [took(Branch::HostOpen, issued)]);
        assert_eq!(log.admissions(), []);
        assert_eq!(log.effects(), []);
        assert_eq!(commands(&mut rx), [] as [Value; 0]);
        assert!(!path.exists(), "a refused open makes nothing");
        assert_eq!(names_in(root.path()), before);
        assert_eq!(resolutions(&tree), 1);
    }

    /// A request its resolver refuses ahead of the probe was minted and
    /// held its row's ticket when it was refused, and took no arm: no
    /// window named, a window that is not connected, no target, and a path
    /// that is missing under `must_exist`. Each answers its own refusal and
    /// status, leaves no branch record, admits nothing, queues nothing and
    /// resolves no path.
    #[tokio::test]
    async fn a_request_refused_before_its_probe_takes_no_branch() {
        let (_cfg, root, mut rx, state, _guard) = test_state();
        let tree = pinned_root(&state);
        let before = names_in(root.path());
        let log = state.workspace.gate.test_witness();
        let missing = tree.join("fresh.md");
        for (body, status, refusal) in [
            (
                json!({"window_id": " ", "target": "fresh.md"}),
                StatusCode::BAD_REQUEST,
                "window_id is required".to_owned(),
            ),
            (
                json!({"window_id": "w-offline", "target": "fresh.md"}),
                StatusCode::BAD_REQUEST,
                "window \"w-offline\" is not connected".to_owned(),
            ),
            (
                json!({"window_id": "w-1", "target": "   "}),
                StatusCode::BAD_REQUEST,
                "target is required".to_owned(),
            ),
            (
                json!({"window_id": "w-1", "target": "fresh.md", "must_exist": true}),
                StatusCode::NOT_FOUND,
                format!("not found: {}", missing.display()),
            ),
        ] {
            let response = post(&state, body.to_string()).await;
            let issued = issued(&response);
            assert!(
                issued.ticket,
                "{body}: the request held its row's ticket when it was refused"
            );
            assert_eq!(
                answer(response).await,
                (status, json!({"error": refusal})),
                "{body}"
            );
            assert_eq!(log.branches_of(issued.nonce), [], "{body}");
        }
        assert_eq!(log.branches(), []);
        assert_eq!(log.admissions(), [], "a refused request admits nothing");
        assert_eq!(log.effects(), []);
        assert_eq!(commands(&mut rx), [] as [Value; 0]);
        assert_eq!(names_in(root.path()), before, "nothing is made");
        assert_eq!(resolutions(&tree), 0, "no refusal reached the probe");
    }

    /// An open whose body is not JSON passed its row's mint and is refused
    /// by the body's extractor: the context it was issued is dropped
    /// unused, so no arm is taken, nothing is admitted and no path is
    /// resolved.
    #[tokio::test]
    async fn an_open_with_a_malformed_body_is_minted_and_takes_no_branch() {
        let (_cfg, root, mut rx, state, _guard) = test_state();
        let tree = pinned_root(&state);
        let before = names_in(root.path());
        let log = state.workspace.gate.test_witness();

        let response = post(&state, "{".to_owned()).await;
        let minted = issued(&response);
        assert_eq!(
            answer(response).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "the request body is not valid JSON"})
            )
        );
        assert!(
            minted.ticket,
            "the request held its row's ticket when its body was refused"
        );
        assert_eq!(log.branches(), []);
        assert_eq!(log.admissions(), [], "a rejected request admits nothing");
        assert_eq!(log.effects(), []);
        assert_eq!(commands(&mut rx), [] as [Value; 0]);
        assert_eq!(names_in(root.path()), before);
        assert_eq!(resolutions(&tree), 0);
    }

    /// The admit of an open of the missing `fresh.md` that a real request
    /// to `state`'s open row yields through the row's own resolver.
    async fn workspace_admit(state: &Arc<AppState>) -> Admit<OpenPath> {
        let row = minted_row::<PostOpen>(state, OPEN).await;
        let request = OpenRequest {
            window_id: "w-1".into(),
            target: "fresh.md".into(),
            must_exist: false,
        };
        match row.resolve(request).await {
            OpenArms::Workspace(admit) => admit,
            _ => panic!("a path in the workspace takes the Workspace arm"),
        }
    }

    /// An open of a missing file whose row was minted in one generation and
    /// resolved once the gate began another, the gate open: the resolver
    /// takes the tenant's workspace with no look at the generation, so the
    /// request takes the Workspace arm, and the create's admission is made
    /// in the generation the request was minted in, which the gate left.
    /// The open answers 503 `path_busy` with `Retry-After: 1`: nothing is
    /// admitted, made or queued.
    #[tokio::test]
    async fn an_open_whose_generation_moved_before_its_create_creates_nothing() {
        let (_cfg, root, mut rx, state, _guard) = test_state();
        let before = names_in(root.path());
        let log = state.workspace.gate.test_witness();
        let row = minted_row::<PostOpen>(&state, OPEN).await;
        state.workspace.gate.test_advance_generation();
        let request = OpenRequest {
            window_id: "w-1".into(),
            target: "fresh.md".into(),
            must_exist: false,
        };
        let admit = match row.resolve(request).await {
            OpenArms::Workspace(admit) => admit,
            _ => panic!("a path in the workspace takes the Workspace arm"),
        };
        let refused = top_level(state.workspace.op_open_path(&state, admit))
            .await
            .expect_err("a create in a generation the gate left is refused");
        let response = refused.into_response();
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        assert_eq!(
            answer(response).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "path busy", "code": "path_busy"})
            )
        );
        assert_eq!(log.admissions(), [], "nothing is admitted");
        assert_eq!(names_in(root.path()), before, "nothing is made");
        assert_eq!(commands(&mut rx), [] as [Value; 0], "nothing is queued");
    }

    /// Two tenants in one generation: an open's admit one minted, handed
    /// to the other's operation, is refused as an invariant broken, with
    /// nothing admitted, nothing made in either workspace and no window
    /// command queued. The tenant's own admit, minted the same way, makes
    /// the file and queues it.
    #[tokio::test]
    async fn another_tenants_open_admit_opens_nothing() {
        let (_cfg, root, mut rx, ours, _guard) = test_state();
        let (_their_cfg, their_root, mut their_rx, theirs, _their_guard) = test_state();
        let generation = ours.workspace.gate.test_generation();
        assert_eq!(generation, theirs.workspace.gate.test_generation());
        let (before, their_before) = (names_in(root.path()), names_in(their_root.path()));

        let foreign = workspace_admit(&theirs).await;
        let refused = top_level(ours.workspace.op_open_path(&ours, foreign))
            .await
            .expect_err("another tenant's admit is refused");
        assert_eq!(
            answer(refused.into_response()).await,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "operation identity mismatch"})
            )
        );
        for (state, dir, names) in [
            (&ours, root.path(), &before),
            (&theirs, their_root.path(), &their_before),
        ] {
            let log = state.workspace.gate.test_witness();
            assert_eq!(log.admissions(), []);
            assert_eq!(log.effects(), []);
            assert_eq!(&names_in(dir), names, "nothing is made");
        }
        assert_eq!(commands(&mut rx), [] as [Value; 0]);
        assert_eq!(commands(&mut their_rx), [] as [Value; 0]);

        let own = workspace_admit(&ours).await;
        let message = top_level(ours.workspace.op_open_path(&ours, own))
            .await
            .expect("the tenant's own admit opens");
        assert_eq!(message, "open request queued for fresh.md");
        assert!(root.path().join("fresh.md").is_file());
        assert_eq!(
            ours.workspace.gate.test_witness().admissions(),
            [AdmissionRecord {
                op: Op::Create,
                keys: vec![String::new(), "fresh.md".to_owned()],
                generation,
            }]
        );
        assert_eq!(commands(&mut rx).len(), 1, "the file is queued once");
    }
}
