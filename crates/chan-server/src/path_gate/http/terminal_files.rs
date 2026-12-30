//! A terminal tenant's two file rows with several arms, the read of
//! `/api/fs/{*path}` and the upload to `/api/fs/upload`: for each, what of
//! the request picks its arm, the arms, and the resolver that consumes the
//! row for one.
//!
//! A terminal tenant has no workspace. No arm of either row runs a typed
//! operation and neither row holds a ticket: the resolver says, once and
//! before anything is read or written, which of the tenant's surfaces the
//! request goes to, and the handler runs that surface's read or upload.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;

use super::endpoint::{GetTerminalFsPath, PostTerminalFsUpload};
use super::row::resolver::Resolver;
use super::Row;
use crate::route_authority::Branch;
use crate::state::StandaloneFilesState;

/// What of a read of `/api/fs/{*path}` on a terminal tenant picks its arm.
pub(crate) struct TerminalFsRead {
    /// Whether the request asks for the download (`?download=1`).
    pub(crate) download: bool,
}

/// The arms of `GET /api/fs/{*path}` on a terminal tenant.
pub(crate) enum TerminalReadArms {
    /// The read of the tenant's Files surface, with the state that serves
    /// it.
    Standalone(Arc<StandaloneFilesState>),
    /// The tenant serves no Files surface: the refusal it answers.
    NoFiles(Response),
    /// The download of the path as the filesystem holds it.
    Filesystem,
    /// The row refused the way out the resolver took: its answer.
    Refused(Response),
}

impl Resolver for GetTerminalFsPath {
    type Input = TerminalFsRead;
    type Arms = TerminalReadArms;

    /// The route owns the path for every read of the tenant, so the choice
    /// between the tenant's surfaces is made here and not by a second
    /// registration, which the router would refuse. A request that asks for
    /// the download takes the filesystem's transfer lane, on a tenant that
    /// serves Files as on one that does not. Any other read is the Files
    /// surface's where the tenant serves one. A tenant that serves none
    /// fetches no file content inline: its one read is the download, and it
    /// is told so.
    async fn resolve(row: Row<Self>, input: TerminalFsRead) -> TerminalReadArms {
        let (branch, arm) = if input.download {
            (Branch::Filesystem, TerminalReadArms::Filesystem)
        } else if let Some(files) = row.state().standalone_files.clone() {
            (Branch::Standalone, TerminalReadArms::Standalone(files))
        } else {
            let refusal = crate::error::err(
                StatusCode::BAD_REQUEST,
                "terminal file route requires ?download=1".into(),
            );
            (Branch::NoFiles, TerminalReadArms::NoFiles(refusal))
        };
        match row.leave(branch) {
            Ok(()) => arm,
            Err(refused) => TerminalReadArms::Refused(*refused),
        }
    }
}

/// What of an upload to `/api/fs/upload` on a terminal tenant picks its arm.
pub(crate) struct TerminalFsUpload {
    /// Whether the request names the Files application (`?app=files`).
    pub(crate) files_app: bool,
}

/// The arms of `POST /api/fs/upload` on a terminal tenant.
pub(crate) enum TerminalUploadArms {
    /// The upload of the tenant's Files surface.
    Standalone,
    /// The upload into a directory of the filesystem, as the request names
    /// it.
    Filesystem,
    /// The row refused the way out the resolver took: its answer.
    Refused(Response),
}

impl Resolver for PostTerminalFsUpload {
    type Input = TerminalFsUpload;
    type Arms = TerminalUploadArms;

    /// The route owns the path for both of the tenant's uploads, so the
    /// choice between them is made here and not by a second registration,
    /// which the router would refuse. A request that names the Files
    /// application takes that surface's upload, on a tenant that serves
    /// Files as on one that does not, which that upload answers for itself.
    /// Every other request, one that names another application among them,
    /// takes the upload into a directory of the filesystem.
    async fn resolve(row: Row<Self>, input: TerminalFsUpload) -> TerminalUploadArms {
        let (branch, arm) = if input.files_app {
            (Branch::Standalone, TerminalUploadArms::Standalone)
        } else {
            (Branch::Filesystem, TerminalUploadArms::Filesystem)
        };
        match row.leave(branch) {
            Ok(()) => arm,
            Err(refused) => TerminalUploadArms::Refused(*refused),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{header, Request};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::super::super::witness::BranchRecord;
    use super::super::test_support::issued;
    use super::super::Issued;
    use super::*;
    use crate::route_authority::{TenantTable, Verb};
    use crate::routes::standalone_fs::test_fixture::files_fixture;
    use crate::state::test_support::make_test_state;
    use crate::state::AppState;

    /// The answer of `state`'s terminal router, as a terminal tenant serves
    /// it, to a GET of `uri`.
    async fn get(state: &Arc<AppState>, uri: &str) -> Response {
        crate::terminal_router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body")
            .to_vec()
    }

    async fn json(response: Response) -> serde_json::Value {
        serde_json::from_slice(&body(response).await).expect("a JSON answer")
    }

    /// The request `issued` names took `branch` of the terminal's read row
    /// and did nothing at the gate ([`assert_took_of`]).
    fn assert_took(state: &AppState, issued: Issued, branch: Branch) {
        assert_took_of(state, Verb::Get, "/api/fs/{*path}", issued, branch);
    }

    /// The request `issued` names took `branch` of the terminal's row of
    /// `verb` on `path` and did nothing at the gate: it was issued no
    /// ticket, its one branch record is the tenant's only one, and no path
    /// was admitted.
    fn assert_took_of(
        state: &AppState,
        verb: Verb,
        path: &'static str,
        issued: Issued,
        branch: Branch,
    ) {
        assert!(!issued.ticket, "{branch:?}: the row holds no ticket");
        let log = state.workspace.gate.test_witness();
        let record = BranchRecord {
            table: TenantTable::Terminal,
            verb,
            path,
            branch,
            nonce: issued.nonce,
        };
        assert_eq!(
            log.branches_of(issued.nonce),
            std::slice::from_ref(&record),
            "{branch:?}"
        );
        assert_eq!(
            log.branches(),
            [record],
            "{branch:?}: no branch of another request"
        );
        assert_eq!(log.admissions(), [], "{branch:?}: no path is admitted");
    }

    /// A read with no download asked, on a tenant that serves Files: the
    /// Files surface answers the file, and the request's branch record says
    /// it took that arm.
    #[tokio::test]
    async fn a_read_on_a_tenant_that_serves_files_takes_the_standalone_arm() {
        let fixture = files_fixture();
        std::fs::write(fixture.root.join("note.md"), "hello").expect("seed the file");
        let response = get(&fixture.state, "/api/fs/note.md").await;
        assert_eq!(response.status(), StatusCode::OK);
        let issued = issued(&response);
        let answer = json(response).await;
        assert_eq!(answer["path"], "note.md");
        assert_eq!(answer["content"], "hello");
        assert_took(&fixture.state, issued, Branch::Standalone);
    }

    /// The same read on a tenant that serves no Files: the refusal that
    /// names the download, under the refusing arm's branch record.
    #[tokio::test]
    async fn a_read_on_a_tenant_with_no_files_takes_the_refusing_arm() {
        let state = make_test_state(false);
        let response = get(&state, "/api/fs/note.md").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let issued = issued(&response);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error": "terminal file route requires ?download=1"})
        );
        assert_took(&state, issued, Branch::NoFiles);
    }

    /// A download takes the filesystem's arm whether or not the tenant
    /// serves Files, and streams the file from where the filesystem holds
    /// it, outside any root the tenant has.
    #[tokio::test]
    async fn a_download_takes_the_filesystem_arm_on_either_tenant() {
        let outside = TempDir::new().expect("a directory of its own");
        let file = outside.path().join("probe.txt");
        std::fs::write(&file, b"download lane probe").expect("seed the file");
        let uri = format!("/api/fs{}?download=1", file.display());
        let fixture = files_fixture();
        for (name, state) in [
            ("a tenant that serves Files", Arc::clone(&fixture.state)),
            ("a tenant with no Files", make_test_state(false)),
        ] {
            let response = get(&state, &uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            let issued = issued(&response);
            assert_eq!(body(response).await, b"download lane probe", "{name}");
            assert_took(&state, issued, Branch::Filesystem);
        }
    }

    const UPLOAD: &str = "/api/fs/upload";

    /// The answer of `state`'s terminal router to an upload to `uri` whose
    /// multipart body names the directory `dir` and then holds one file,
    /// `note.bin`, of the bytes `mine`.
    async fn upload(state: &Arc<AppState>, uri: &str, dir: &str) -> Response {
        let boundary = "terminal-upload-row";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             {dir}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"note.bin\"\r\n\r\n\
             mine\r\n\
             --{boundary}--\r\n"
        );
        crate::terminal_router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    /// An upload that names the Files application takes the Standalone arm.
    /// On a tenant that serves Files the surface creates the file under its
    /// root and answers the path it has there; on a tenant that serves none
    /// the surface's upload answers that it is not served, down the same
    /// arm. Either way the request's branch record says it took that arm.
    #[tokio::test]
    async fn an_upload_that_names_files_takes_the_standalone_arm_on_either_tenant() {
        let fixture = files_fixture();
        let response = upload(&fixture.state, "/api/fs/upload?app=files", "").await;
        assert_eq!(response.status(), StatusCode::OK);
        let served = issued(&response);
        assert_eq!(
            json(response).await,
            serde_json::json!({"path": "note.bin", "size": 4})
        );
        assert_eq!(
            std::fs::read(fixture.root.join("note.bin")).expect("the uploaded file"),
            b"mine"
        );
        assert_took_of(
            &fixture.state,
            Verb::Post,
            UPLOAD,
            served,
            Branch::Standalone,
        );

        let state = make_test_state(false);
        let response = upload(&state, "/api/fs/upload?app=files", "").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let unserved = issued(&response);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error": "files application not served on this tenant"})
        );
        assert_took_of(&state, Verb::Post, UPLOAD, unserved, Branch::Standalone);
    }

    /// An upload that names no application, or another than Files, takes
    /// the filesystem's arm whether or not the tenant serves Files: the file
    /// is created in the directory the request names, outside any root the
    /// tenant has, and the answer names it there.
    #[tokio::test]
    async fn an_upload_that_names_no_files_takes_the_filesystem_arm_on_either_tenant() {
        let fixture = files_fixture();
        for (name, state, uri) in [
            (
                "a tenant that serves Files",
                Arc::clone(&fixture.state),
                "/api/fs/upload",
            ),
            (
                "a tenant with no Files",
                make_test_state(false),
                "/api/fs/upload",
            ),
            (
                "another application named",
                make_test_state(false),
                "/api/fs/upload?app=terminal",
            ),
        ] {
            let outside = TempDir::new().expect("a directory of its own");
            let dir = outside.path().display().to_string();
            let response = upload(&state, uri, &dir).await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            let issued = issued(&response);
            let target = outside.path().join("note.bin");
            assert_eq!(
                json(response).await,
                serde_json::json!({"path": target.display().to_string(), "size": 4}),
                "{name}"
            );
            assert_eq!(
                std::fs::read(&target).expect("the uploaded file"),
                b"mine",
                "{name}"
            );
            assert_took_of(&state, Verb::Post, UPLOAD, issued, Branch::Filesystem);
        }
    }
}
