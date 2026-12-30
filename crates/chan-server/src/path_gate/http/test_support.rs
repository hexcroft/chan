//! What the tests of typed operations share: how they read what a mint
//! issued a request from its response, and how they come by a row or an
//! admit a tenant's own mint and extractor made.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use tower::ServiceExt;

use super::super::op::{Admit, Source, TypedOp};
use super::super::witness::{AdmissionRecord, BranchRecord, Log, Origin};
use super::row::{Endpoint, SingleOp};
use super::{Assembly, Issued, MintWitness, Row, RowKey};
use crate::route_authority::{Branch, OpId, TenantTable, Verb};
use crate::state::AppState;

/// What the mint of `response`'s request issued it.
pub(in crate::path_gate) fn issued(response: &Response) -> Issued {
    response
        .extensions()
        .get::<MintWitness>()
        .expect("the request passed the row's mint")
        .issued
        .expect("the mint issued a slot")
}

/// Check that the request accounts for every admission since its fixture
/// was ready, including work handed to other tasks.
pub(super) fn request_admissions<E: Endpoint>(
    log: &Log,
    since: usize,
    response: &Response,
    op: OpId,
    branch: Option<Branch>,
) -> Vec<AdmissionRecord> {
    let &[(TenantTable::Workspace, row)] = E::ROWS else {
        panic!("expected one workspace row");
    };
    let Issued { nonce, ticket } = issued(response);
    assert!(ticket, "the row holds a ticket");
    let table = TenantTable::Workspace;
    let taken = branch.map(|branch| BranchRecord {
        table,
        verb: row.verb,
        path: row.path,
        branch,
        nonce,
    });
    assert_eq!(log.branches(), taken.as_slice());
    let source = Source::Http {
        table,
        row,
        branch,
        nonce,
    };
    let records = log.admissions_of(nonce);
    let expected: Vec<_> = records
        .iter()
        .cloned()
        .map(|record| (Origin::Request { source, op }, record))
        .collect();
    assert_eq!(log.admissions()[since..], records);
    // The fixture may have admitted paths before any request had an origin.
    let origins = log.admission_origins();
    assert!(
        origins.ends_with(&expected),
        "expected {expected:?}, got {origins:?}"
    );
    if op != OpId::PromoteDraft {
        assert_eq!(log.effects(), []);
    }
    records
}

/// The admit a real request to `state`'s own row of `E` yields on `input`:
/// minted by the row's mint and taken by the row's extractor, in a handler
/// registered at the row through a real assembly, which hands its row out
/// in place of running the operation. `uri` is a request target the row's
/// path matches.
pub(in crate::path_gate) async fn minted_admit<E: SingleOp>(
    state: &Arc<AppState>,
    uri: &str,
    input: <E::Op as TypedOp>::Input,
) -> Admit<E::Op> {
    let &[(table, RowKey { verb, path })] = E::ROWS else {
        panic!("an admit is minted here for an endpoint of one row");
    };
    let (handed, row) = tokio::sync::oneshot::channel();
    let handed = Arc::new(Mutex::new(Some(handed)));
    let capture = move |row: Row<E>| {
        let handed = Arc::clone(&handed);
        async move {
            let handed = handed.lock().unwrap().take().expect("one request");
            let _ = handed.send(row);
        }
    };
    let mut assembly = Assembly::new(&state.workspace, table);
    let (method, router) = match verb {
        Verb::Post => ("POST", assembly.post(path, capture)),
        Verb::Put => ("PUT", assembly.put(path, capture)),
        Verb::Patch => ("PATCH", assembly.patch(path, capture)),
        Verb::Delete => ("DELETE", assembly.delete(path, capture)),
        other => panic!("no capture route for {other:?}"),
    };
    let response = router
        .with_state(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("infallible router");
    assert_eq!(response.status(), StatusCode::OK);
    row.await.expect("the handler took the row").admit(input)
}

/// The row a real request for `uri` to `state`'s own row of `E` yields:
/// minted by the row's mint and taken by the row's extractor, in a handler
/// registered at the row through a real assembly, which hands its row out
/// in place of consuming it. `uri` is a request target the row's path
/// matches. What the test then does with the row, through the endpoint's
/// resolver or its one operation, is what a handler of the row could do.
pub(in crate::path_gate) async fn minted_row<E: Endpoint>(
    state: &Arc<AppState>,
    uri: &str,
) -> Row<E> {
    let &[(table, RowKey { verb, path })] = E::ROWS else {
        panic!("a row is minted here for an endpoint of one row");
    };
    let (handed, row) = tokio::sync::oneshot::channel();
    let handed = Arc::new(Mutex::new(Some(handed)));
    let capture = move |row: Row<E>| {
        let handed = Arc::clone(&handed);
        async move {
            let handed = handed.lock().unwrap().take().expect("one request");
            let _ = handed.send(row);
        }
    };
    let mut assembly = Assembly::new(&state.workspace, table);
    let (method, router) = match verb {
        Verb::Get => ("GET", assembly.get(path, capture)),
        Verb::Post => ("POST", assembly.post(path, capture)),
        Verb::Put => ("PUT", assembly.put(path, capture)),
        Verb::Patch => ("PATCH", assembly.patch(path, capture)),
        Verb::Delete => ("DELETE", assembly.delete(path, capture)),
        other => panic!("no capture route for {other:?}"),
    };
    let response = router
        .with_state(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("infallible router");
    assert_eq!(response.status(), StatusCode::OK);
    row.await.expect("the handler took the row")
}
