//! A terminal tenant's read of `/api/fs/{*path}`: what of the request picks
//! its arm, the arms, and the resolver that consumes the row for one.
//!
//! A terminal tenant has no workspace. No arm of the row runs a typed
//! operation and the row holds no ticket: the resolver says, once and before
//! anything is read, which of the tenant's surfaces the request goes to, and
//! the handler runs that surface's read.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;

use super::endpoint::GetTerminalFsPath;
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

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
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
    /// and did nothing at the gate: it was issued no ticket, its one branch
    /// record is the tenant's only one, and no path was admitted.
    fn assert_took(state: &AppState, issued: Issued, branch: Branch) {
        assert!(!issued.ticket, "{branch:?}: the row holds no ticket");
        let log = state.gate.test_witness();
        let record = BranchRecord {
            table: TenantTable::Terminal,
            verb: Verb::Get,
            path: "/api/fs/{*path}",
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
}
