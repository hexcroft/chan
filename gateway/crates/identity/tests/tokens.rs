//! Integration tests for personal access tokens (PATs).
//!
//! Each test gets its own throwaway Postgres schema. Exercises the
//! `ApiTokenService` directly (create / validate / revoke / audit)
//! and the `/internal/v1/tokens/validate` endpoint over the live
//! router.

#[path = "support/give_back.rs"]
mod give_back;
#[path = "../../../tests-shared/identity_config.rs"]
mod identity_config;
#[path = "../../../tests-shared/identity_db.rs"]
mod test_db;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default scope set for tests that don't care about scope content.
/// Matches the production default in
/// `identity::api_tokens::DEFAULT_TOKEN_SCOPES`.
fn default_scopes() -> Vec<String> {
    vec!["tunnel".to_string()]
}

/// Audit context with both fields populated, for tests asserting the
/// recorded ip / user_agent. Use `RequestMeta::default()` when the
/// test doesn't care.
fn meta(ip: &str, ua: &str) -> RequestMeta {
    RequestMeta {
        ip: Some(ip.to_string()),
        user_agent: Some(ua.to_string()),
    }
}

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chan_tunnel_proto::gateway_assertion::devserver_id_from_token;
use gateway_common::devserver_control_client::DevserverControlClient;
use gateway_common::token_revocation::{TokenRevocation, TokenRevocationCut};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;

use tokio::sync::mpsc;
use wiremock::matchers::{method as mock_method, path as mock_path};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use give_back::{give_back_pending, with_cuts_settled};
use identity::api_tokens::{CreatedToken, GivenBack, NewToken, RequestMeta, TokenOrigin};
use identity::config::Config;
use identity::http;
use identity::profile_client::ProfileClient;
use identity::providers::github::{GitHubEndpoints, GitHubProvider};
use identity::token_throttle::TokenThrottle;

struct TestEnv {
    router: Router,
    public_router: Router,
    api_tokens: identity::api_tokens::ApiTokenService,
    schema: String,
    admin_url: String,
    pool: PgPool,
    profile: Option<MockServer>,
}

impl TestEnv {
    fn api_tokens_service(&self) -> &identity::api_tokens::ApiTokenService {
        &self.api_tokens
    }

    async fn new() -> Self {
        Self::build(false, None).await
    }

    async fn new_with_policy_required(policy_required: bool) -> Self {
        Self::build(policy_required, None).await
    }

    /// A `TestEnv` whose profile client points at a wiremock server, so
    /// a test can read back what identity posted to profile. The other
    /// constructors aim it at a closed port on purpose: what they
    /// exercise must hold even when profile never answers.
    async fn with_profile_mock() -> Self {
        Self::build(false, Some(MockServer::start().await)).await
    }

    async fn build(policy_required: bool, profile: Option<MockServer>) -> Self {
        let (url, schema, pool, store) =
            test_db::create_schema(test_db::MigrationOrder::GatewayFirst).await;

        // Minimal Config; nothing in the PAT endpoints reads OAuth
        // provider state. We still need a provider configured because
        // Config requires non-empty `providers`.
        let provider = GitHubProvider::new("client".into(), "secret".into()).expect("gh");
        let profile_uri = match &profile {
            Some(server) => server.uri(),
            None => "http://127.0.0.1:65535/".to_string(),
        };
        let profile_client = ProfileClient::new(profile_uri.parse().unwrap(), "unused".into())
            .expect("profile client");

        let api_tokens = identity::api_tokens::ApiTokenService::with_admission_signer(
            pool.clone(),
            devserver_control_proto::AdmissionLeaseSigner::from_base64(
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            )
            .unwrap(),
        )
        .with_policy_required(policy_required);
        let api_tokens_for_state = api_tokens.clone();
        let cfg = Arc::new(Config {
            providers: vec![Arc::new(provider)],
            ..identity_config::test_config(&url, profile_client)
        });
        let (public_router, internal_router) =
            http::routers(cfg, store, api_tokens_for_state, TokenThrottle::new());
        let router = public_router.clone().merge(internal_router);

        Self {
            router,
            public_router,
            api_tokens,
            schema,
            admin_url: url,
            pool,
            profile,
        }
    }

    fn profile(&self) -> &MockServer {
        self.profile.as_ref().expect("built with a profile mock")
    }

    /// Mount profile's devserver-row route for `uid`, answering every
    /// ensure with `template`, and hand back the stream of ensures
    /// identity posts to it.
    async fn row_ensures(&self, uid: Uuid, template: ResponseTemplate) -> RowEnsures {
        let (posts, received) = mpsc::unbounded_channel();
        Mock::given(mock_method("POST"))
            .and(mock_path(format!("/v1/users/{uid}/devservers")))
            .respond_with(RowEnsureResponder { posts, template })
            .mount(self.profile())
            .await;
        RowEnsures { received }
    }

    async fn cleanup(self) {
        self.pool.close().await;
        test_db::pg::drop_schema(&self.admin_url, &self.schema).await;
    }

    /// Insert a user row directly so PAT create has an FK target.
    async fn insert_user(&self) -> Uuid {
        let id = Uuid::new_v4();
        // username is NOT NULL since migration 0003. Mirror the
        // backfill shape so the row passes the unique index across
        // tests that insert multiple users.
        sqlx::query(
            "INSERT INTO users (id, email, username) VALUES \
             ($1, $2, 'u' || substr(replace($1::text, '-', ''), 1, 12))",
        )
        .bind(id)
        .bind(format!("{id}@example.com"))
        .execute(&self.pool)
        .await
        .expect("insert user");
        id
    }
}

/// Bound on every wait for a row ensure. The ensure runs on a task the
/// validate response does not wait for, so a test waits for the POST
/// instead of reading a count the moment the response lands, and the
/// bound turns a hop that never happens into a failure rather than a
/// hang.
const ROW_ENSURE_BOUND: Duration = Duration::from_secs(30);

/// Answers profile's devserver-row route and hands each ensure's JSON
/// body to the test as it arrives, which is before any response delay
/// the template carries.
struct RowEnsureResponder {
    posts: mpsc::UnboundedSender<Value>,
    template: ResponseTemplate,
}

impl Respond for RowEnsureResponder {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let body = serde_json::from_slice(&request.body).expect("json request body");
        let _ = self.posts.send(body);
        self.template.clone()
    }
}

/// The devserver-row ensures profile received, in arrival order.
struct RowEnsures {
    received: mpsc::UnboundedReceiver<Value>,
}

impl RowEnsures {
    /// The next ensure, or a failure once [`ROW_ENSURE_BOUND`] passes.
    async fn next(&mut self) -> Value {
        tokio::time::timeout(ROW_ENSURE_BOUND, self.received.recv())
            .await
            .expect("profile received no devserver row ensure within the bound")
            .expect("row ensure channel stays open")
    }

    /// Every ensure that has already arrived beyond the ones read.
    fn drain(&mut self) -> Vec<Value> {
        let mut rest = Vec::new();
        while let Ok(post) = self.received.try_recv() {
            rest.push(post);
        }
        rest
    }
}

async fn json_post(router: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, v)
}

async fn json_post_with_auth(
    router: &Router,
    uri: &str,
    bearer: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, v)
}

#[tokio::test]
async fn public_router_never_exposes_internal_token_validation() {
    let env = TestEnv::new().await;
    for path in ["/internal", "/internal/v1/tokens/validate"] {
        let (status, _) = json_post_with_auth(
            &env.public_router,
            path,
            "test-internal",
            json!({"token": "chan_pat_sentinel"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "public path {path}");
    }
    env.cleanup().await;
}

#[tokio::test]
async fn pat_create_validate_revoke_audit() {
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;

    let created = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "ci-runner",
                expires_at: None,
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &meta("10.0.0.1", "test-ua"),
        )
        .await
        .expect("create");
    assert!(created.secret.starts_with("chan_pat_"));
    assert_eq!(created.token.label, "ci-runner");

    // Validate succeeds, returns user_id + username, bumps last_used.
    let v = env
        .api_tokens_service()
        .validate(&created.secret, &meta("10.0.0.2", "tunneld"))
        .await
        .expect("validate");
    assert_eq!(v.user_id, uid);
    assert_eq!(v.token_id, created.token.id);
    assert!(v.username.starts_with('u'));

    // Revoke kills the token; subsequent validate is unauthorized.
    let revoked = env
        .api_tokens_service()
        .revoke(uid, created.token.id, &meta("10.0.0.1", "test-ua"))
        .await
        .expect("revoke");
    assert!(revoked);
    assert!(!give_back_pending(&env.pool, created.token.id).await);
    assert!(env
        .api_tokens_service()
        .validate(&created.secret, &RequestMeta::default())
        .await
        .is_err());

    // Audit log records all three actions in reverse chronological
    // order: created -> used -> revoked.
    let entries = env
        .api_tokens_service()
        .audit(uid, created.token.id, 50)
        .await
        .expect("audit");
    let actions: Vec<_> = entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, vec!["revoked", "used", "created"]);

    env.cleanup().await;
}

#[tokio::test]
async fn pat_give_back_reports_unused_before_validation() {
    assert_given_back(false, GivenBack::Unused).await;
}

#[tokio::test]
async fn pat_give_back_reports_used_after_validation() {
    assert_given_back(true, GivenBack::Used).await;
}

async fn assert_given_back(validate: bool, expected: GivenBack) {
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;
    let service = env.api_tokens_service();
    let created = service
        .create(
            NewToken {
                user_id: uid,
                label: "chan-desktop @ host",
                expires_at: None,
                scopes: &["desktop.account".into()],
                origin: TokenOrigin::Desktop,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create");
    if validate {
        service
            .validate_no_audit(&created.secret)
            .await
            .expect("validate once");
    }
    assert_eq!(
        service
            .give_back(uid, created.token.id, &RequestMeta::default())
            .await
            .expect("give back"),
        Some(expected)
    );
    assert_eq!(
        give_back_pending(&env.pool, created.token.id).await,
        validate
    );
    env.cleanup().await;
}

#[tokio::test]
async fn failed_give_back_audit_rolls_back_denial_and_pending_marker() {
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;
    let service = env.api_tokens_service();
    let token = pat_with_scopes(&env, uid, &["mobile.account"]).await;
    let id = service.validate_no_audit(&token).await.unwrap().token_id;
    sqlx::query(
        "ALTER TABLE api_token_audit ADD CONSTRAINT refuse_give_back \
         CHECK (action <> 'revoked_via_mobile')",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    assert!(service
        .give_back_mobile(uid, id, &RequestMeta::default())
        .await
        .is_err());
    assert!(!give_back_pending(&env.pool, id).await);
    assert!(service.validate_no_audit(&token).await.is_ok());
    env.cleanup().await;
}

#[tokio::test]
async fn pat_validate_skips_blocked_user() {
    // Block-flag enforcement is the safety net on top of the
    // admin block path's auto-revoke: even an unrevoked token
    // stops working when the owner's row carries blocked_at.
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;
    let created = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "ci",
                expires_at: None,
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create");

    // Active path works.
    env.api_tokens_service()
        .validate(&created.secret, &RequestMeta::default())
        .await
        .expect("validate ok");

    // Set blocked_at directly (the admin endpoint lives in
    // profile-service; here we exercise the SQL guard).
    sqlx::query("UPDATE users SET blocked_at = now() WHERE id = $1")
        .bind(uid)
        .execute(&env.pool)
        .await
        .unwrap();

    let res = env
        .api_tokens_service()
        .validate(&created.secret, &RequestMeta::default())
        .await;
    assert!(res.is_err(), "blocked-user validate should fail");
    env.cleanup().await;
}

#[tokio::test]
async fn pat_policy_enforces_compatibility_required_user_and_fleet_states() {
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;
    let scopes = default_scopes();
    let created = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "compat",
                expires_at: None,
                scopes: &scopes,
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("missing policy remains compatible by default");

    sqlx::query(
        "INSERT INTO devserver_user_policies \
         (user_id, enabled, max_connected_devservers) VALUES ($1, true, 3)",
    )
    .bind(uid)
    .execute(&env.pool)
    .await
    .unwrap();
    let registration_id = Uuid::new_v4();
    let validated = env
        .api_tokens_service()
        .validate_for_admission(
            &created.secret,
            devserver_control_proto::ProxyId::parse("p1").unwrap(),
            registration_id,
            &RequestMeta::default(),
        )
        .await
        .expect("enabled policy validates");
    let lease = validated.admission_lease.expect("signed lease");
    let signer = devserver_control_proto::AdmissionLeaseSigner::from_base64(
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    )
    .unwrap();
    let verifier = devserver_control_proto::AdmissionLeaseVerifier::from_base64(
        &signer.verifying_key_base64(),
    )
    .unwrap();
    let claims = verifier.verify(&lease, chrono::Utc::now()).unwrap();
    assert_eq!(claims.max_connected_devservers, 3);
    assert_eq!(claims.binding.registration_id, registration_id);

    sqlx::query("UPDATE devserver_user_policies SET enabled = false WHERE user_id = $1")
        .bind(uid)
        .execute(&env.pool)
        .await
        .unwrap();
    assert!(matches!(
        env.api_tokens_service()
            .create(
                NewToken {
                    user_id: uid,
                    label: "disabled",
                    expires_at: None,
                    scopes: &scopes,
                    origin: TokenOrigin::Spa,
                },
                &RequestMeta::default(),
            )
            .await,
        Err(identity::error::Error::DevserverAccessDisabled)
    ));
    assert!(matches!(
        env.api_tokens_service()
            .validate(&created.secret, &RequestMeta::default())
            .await,
        Err(identity::error::Error::Unauthorized)
    ));

    sqlx::query("UPDATE devserver_user_policies SET enabled = true WHERE user_id = $1")
        .bind(uid)
        .execute(&env.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE devserver_fleet_policy SET admissions_enabled = false")
        .execute(&env.pool)
        .await
        .unwrap();
    assert!(matches!(
        env.api_tokens_service()
            .create(
                NewToken {
                    user_id: uid,
                    label: "paused",
                    expires_at: None,
                    scopes: &scopes,
                    origin: TokenOrigin::Admin,
                },
                &RequestMeta::default(),
            )
            .await,
        Err(identity::error::Error::AdminDevserverAccessDisabled)
    ));
    assert!(matches!(
        env.api_tokens_service()
            .validate(&created.secret, &RequestMeta::default())
            .await,
        Err(identity::error::Error::Unauthorized)
    ));
    env.cleanup().await;

    let required = TestEnv::new_with_policy_required(true).await;
    let uid = required.insert_user().await;
    assert!(matches!(
        required
            .api_tokens_service()
            .create(
                NewToken {
                    user_id: uid,
                    label: "missing",
                    expires_at: None,
                    scopes: &scopes,
                    origin: TokenOrigin::Spa,
                },
                &RequestMeta::default(),
            )
            .await,
        Err(identity::error::Error::DevserverAccessDisabled)
    ));
    required.cleanup().await;
}

#[tokio::test]
async fn pat_expired_is_unauthorized() {
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;

    let past = chrono::Utc::now() - chrono::Duration::seconds(60);
    let created = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "stale",
                expires_at: Some(past),
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create");
    assert!(env
        .api_tokens_service()
        .validate(&created.secret, &RequestMeta::default())
        .await
        .is_err());
    env.cleanup().await;
}

#[tokio::test]
async fn pat_audit_scoped_to_owner() {
    let env = TestEnv::new().await;
    let alice = env.insert_user().await;
    let bob = env.insert_user().await;

    let alice_token = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: alice,
                label: "a",
                expires_at: None,
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create");

    // Bob asking for Alice's token audit must 404, not leak rows.
    let res = env
        .api_tokens_service()
        .audit(bob, alice_token.token.id, 50)
        .await;
    assert!(matches!(res, Err(identity::error::Error::NotFound)));

    // Bob revoking Alice's token returns false (no row matched);
    // Alice's token continues to validate.
    let revoked = env
        .api_tokens_service()
        .revoke(bob, alice_token.token.id, &RequestMeta::default())
        .await
        .expect("revoke call");
    assert!(!revoked);
    assert!(env
        .api_tokens_service()
        .validate(&alice_token.secret, &RequestMeta::default())
        .await
        .is_ok());

    env.cleanup().await;
}

#[tokio::test]
async fn pat_validate_endpoint_requires_internal_bearer() {
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;

    let created = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "tunnel",
                expires_at: None,
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create");
    let registration_id = Uuid::new_v4();

    // Missing bearer is rejected.
    let (s, _) = json_post(
        &env.router,
        "/internal/v1/tokens/validate",
        json!({"token": created.secret}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Wrong bearer is rejected.
    let (s, _) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "wrong",
        json!({"token": created.secret}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Correct bearer succeeds and returns user_id + username.
    let (s, v) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": created.secret, "registration_id": registration_id, "proxy_id": "p1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user_id"].as_str().unwrap(), uid.to_string());
    // The response carries the devserver identity (lowercase hex
    // SHA-256 of the PAT). devserver-proxy keys the registry + drv on it.
    let ds = v["devserver_id"].as_str().expect("devserver_id present");
    assert_eq!(ds.len(), 64);
    assert!(ds.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));

    // Garbage token gets unauthorized, not bad-request, so callers
    // can't probe shape.
    let (s, _) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": "not-a-pat"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    env.cleanup().await;
}

#[tokio::test]
async fn pat_validate_endpoint_accepts_display_name() {
    // The tunnel name announce rides the validate exchange as an
    // optional `name` (devserver-proxy's post-registration follow-up).
    // The label refresh through profile is best-effort -- TestEnv's
    // profile client points at a dead port -- so the exchange itself
    // must answer 200 with the unchanged response shape regardless.
    let env = TestEnv::new().await;
    let uid = env.insert_user().await;

    let created = env
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "tunnel",
                expires_at: None,
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create");

    let (s, v) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": created.secret, "name": "office box", "registration_id": Uuid::new_v4(), "proxy_id": "p1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user_id"].as_str().unwrap(), uid.to_string());
    assert!(v["devserver_id"].as_str().is_some());

    env.cleanup().await;
}

/// Mint a PAT carrying `scopes` for `uid` and return its raw secret.
async fn pat_with_scopes(env: &TestEnv, uid: Uuid, scopes: &[&str]) -> String {
    let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_string()).collect();
    env.api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "tunnel",
                expires_at: None,
                scopes: &scopes,
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await
        .expect("create pat")
        .secret
}

/// A `create_devserver` 201 body, as profile answers it.
fn devserver_row(uid: Uuid, devserver_id: &str, label: &str) -> Value {
    json!({
        "id": Uuid::new_v4(),
        "owner_user_id": uid,
        "devserver_id": devserver_id,
        "label": label,
        "created_at": chrono::Utc::now().to_rfc3339(),
    })
}

#[tokio::test]
async fn admission_validate_registers_the_devserver_row() {
    // The admission validate is the tunnel's own dial and its lease
    // refresh. A redial mints nothing and profile derives no devserver
    // id of its own, so a row the sweeper took comes back on this
    // exchange, and profile's `devserver_access` refuses even the owner
    // entry to a devserver with no row: a dial that announces no name
    // must therefore still get one, label-less. The announced name
    // arrives on a separate validate moments later and labels the same
    // row.
    let env = TestEnv::with_profile_mock().await;
    let uid = env.insert_user().await;
    let secret = pat_with_scopes(&env, uid, &["tunnel"]).await;
    let mut ensures = env
        .row_ensures(
            uid,
            ResponseTemplate::new(201).set_body_json(devserver_row(uid, "", "")),
        )
        .await;

    let (s, v) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": secret, "registration_id": Uuid::new_v4(), "proxy_id": "p1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let devserver_id = v["devserver_id"]
        .as_str()
        .expect("devserver_id")
        .to_string();

    let post = ensures.next().await;
    assert_eq!(post["devserver_id"], devserver_id);
    assert_eq!(post["label"], "", "a nameless dial gets a label-less row");
    let extra = ensures.drain();
    assert!(
        extra.is_empty(),
        "one row ensure per admission validate, got {extra:?}"
    );

    env.cleanup().await;
}

#[tokio::test]
async fn name_announce_validate_labels_the_devserver_row() {
    // devserver-proxy forwards the tunnel `Hello` name on a second
    // validate once the registration is accepted. That call carries no
    // proxy_id, and it must still reach profile with the announced
    // label, whichever of the two validates lands first.
    let env = TestEnv::with_profile_mock().await;
    let uid = env.insert_user().await;
    let secret = pat_with_scopes(&env, uid, &["tunnel"]).await;
    let mut ensures = env
        .row_ensures(
            uid,
            ResponseTemplate::new(200).set_body_json(devserver_row(uid, "", "office box")),
        )
        .await;

    let (s, v) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": secret, "name": "office box"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let devserver_id = v["devserver_id"]
        .as_str()
        .expect("devserver_id")
        .to_string();

    let post = ensures.next().await;
    assert_eq!(post["devserver_id"], devserver_id);
    assert_eq!(post["label"], "office box");
    let extra = ensures.drain();
    assert!(
        extra.is_empty(),
        "one row ensure per validate, got {extra:?}"
    );

    env.cleanup().await;
}

#[tokio::test]
async fn admission_validate_without_the_tunnel_scope_registers_nothing() {
    // A PAT that cannot dial can never appear in the tunnel registry,
    // so a row for its id would be a phantom on the dashboard and in
    // the desktop roster. The validate itself still succeeds: the
    // tunnel-server, not this route, refuses the dial. A dialling PAT
    // of the same owner validates second and gives the assertion an
    // ensure to wait for on the same route: the scopeless validate's
    // ensure, had the scope gate let it through, was spawned first and
    // would be the POST waiting here.
    let env = TestEnv::with_profile_mock().await;
    let uid = env.insert_user().await;
    let scopeless = pat_with_scopes(&env, uid, &["desktop.account"]).await;
    let dialling = pat_with_scopes(&env, uid, &["tunnel"]).await;
    let mut ensures = env
        .row_ensures(
            uid,
            ResponseTemplate::new(201).set_body_json(devserver_row(uid, "", "")),
        )
        .await;

    let (s, _) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": scopeless, "registration_id": Uuid::new_v4(), "proxy_id": "p1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": dialling, "registration_id": Uuid::new_v4(), "proxy_id": "p1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let dialling_id = v["devserver_id"]
        .as_str()
        .expect("devserver_id")
        .to_string();

    let post = ensures.next().await;
    assert_eq!(
        post["devserver_id"], dialling_id,
        "the first ensure is the dialling PAT's"
    );
    let extra = ensures.drain();
    assert!(
        extra.is_empty(),
        "a PAT without the tunnel scope registers no row, got {extra:?}"
    );

    env.cleanup().await;
}

/// Longer than the profile client's own total timeout (10 s, set in
/// `gateway_common::profile_client`), so the stalled ensure cannot
/// answer at all while the test runs.
const PROFILE_STALL: Duration = Duration::from_secs(20);

/// What devserver-proxy's `IdentityValidator` gives the whole validate
/// exchange. A validate slower than this is a 502 on the dial and a
/// refused lease refresh on a live tunnel.
const PROXY_VALIDATE_BUDGET: Duration = Duration::from_secs(5);

#[tokio::test]
async fn a_stalled_profile_does_not_hold_the_admission_validate() {
    // Every dial and every 60 s lease refresh of a live tunnel comes
    // through this route on devserver-proxy's budget, and a lease that
    // lapses closes the tunnel. The row ensure is a profile hop on a
    // longer bound than that budget, so it runs detached: profile
    // accepting the POST and answering far too late leaves the validate
    // answering at once with the lease its caller needs.
    let env = TestEnv::with_profile_mock().await;
    let uid = env.insert_user().await;
    let secret = pat_with_scopes(&env, uid, &["tunnel"]).await;
    let mut ensures = env
        .row_ensures(
            uid,
            ResponseTemplate::new(201)
                .set_body_json(devserver_row(uid, "", ""))
                .set_delay(PROFILE_STALL),
        )
        .await;

    let started = Instant::now();
    let (s, v) = json_post_with_auth(
        &env.router,
        "/internal/v1/tokens/validate",
        "test-internal",
        json!({"token": secret, "registration_id": Uuid::new_v4(), "proxy_id": "p1"}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(s, StatusCode::OK);
    assert!(
        elapsed < PROXY_VALIDATE_BUDGET,
        "validate answered in {elapsed:?}, past devserver-proxy's {PROXY_VALIDATE_BUDGET:?}"
    );

    // The normal admission body, not a degraded one.
    assert_eq!(v["user_id"], uid.to_string());
    assert_eq!(v["scopes"], json!(["tunnel"]));
    let devserver_id = v["devserver_id"]
        .as_str()
        .expect("devserver_id")
        .to_string();
    assert!(!v["admission_lease"]
        .as_str()
        .expect("admission_lease")
        .is_empty());
    let expiry =
        chrono::DateTime::parse_from_rfc3339(v["admission_lease_expires_at"].as_str().unwrap())
            .unwrap();
    assert_eq!(expiry.timestamp_subsec_nanos(), 0);

    // The row is still ensured: profile holds the POST, it just has not
    // answered it.
    let post = ensures.next().await;
    assert_eq!(post["devserver_id"], devserver_id);
    assert_eq!(post["label"], "");

    env.cleanup().await;
}

#[tokio::test]
async fn failed_creation_audit_rolls_back_the_pat() {
    let app = TestEnv::new().await;
    let uid = app.insert_user().await;
    sqlx::query("ALTER TABLE api_token_audit ADD CONSTRAINT reject_creation CHECK (action NOT LIKE 'created%')")
        .execute(&app.pool).await.unwrap();
    let result = app
        .api_tokens_service()
        .create(
            NewToken {
                user_id: uid,
                label: "rollback",
                expires_at: None,
                scopes: &default_scopes(),
                origin: TokenOrigin::Spa,
            },
            &RequestMeta::default(),
        )
        .await;
    assert!(result.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM api_tokens WHERE user_id = $1")
        .bind(uid)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "an undelivered PAT must not remain valid");
    app.cleanup().await;
}

const REVOCATION_PROFILE_TOKEN: &str = "test-profile-token";
const REVOCATION_PROFILE_ADMIN_TOKEN: &str = "test-profile-admin-token";
const REVOCATION_IDENTITY_ADMIN_TOKEN: &str = "test-identity-admin-token";
const REVOCATION_CONTROL_TOKEN: &str = "test-control-token";

/// End-to-end single-token revocation fixture pairing real identity and
/// in-process profile-service over one Postgres schema with wiremock
/// devserver-control and GitHub upstreams.
struct RevocationEnv {
    router: Router,
    api_tokens: identity::api_tokens::ApiTokenService,
    pool: PgPool,
    schema: String,
    admin_url: String,
    profile_url: Url,
    control: MockServer,
    github: MockServer,
    stop_profile: tokio::sync::oneshot::Sender<()>,
    profile_server: tokio::task::JoinHandle<()>,
}

impl RevocationEnv {
    async fn new() -> Self {
        let (url, schema, pool, store) =
            test_db::create_schema(test_db::MigrationOrder::SessionsFirst).await;
        sqlx::query("UPDATE feature_flags SET default_enabled = true WHERE key = 'oauth_login'")
            .execute(&pool)
            .await
            .expect("enable oauth_login");

        let profile_app = profile::http::app(profile::http::AppState {
            pool: pool.clone(),
            auth_token: REVOCATION_PROFILE_TOKEN.into(),
            admin_token: Some(REVOCATION_PROFILE_ADMIN_TOKEN.into()),
            wireguard: profile::wireguard::Config::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop_profile, stopped) = tokio::sync::oneshot::channel::<()>();
        let profile_server = tokio::spawn(async move {
            axum::serve(listener, profile_app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let profile_url: Url = format!("http://{address}").parse().unwrap();
        let profile_client =
            ProfileClient::new(profile_url.clone(), REVOCATION_PROFILE_TOKEN.into())
                .expect("profile client")
                .with_admin_token(REVOCATION_PROFILE_ADMIN_TOKEN.into())
                .expect("profile admin token");

        let control = MockServer::start().await;
        let github = MockServer::start().await;
        let github_endpoints = GitHubEndpoints {
            auth: format!("{}/login/oauth/authorize", github.uri()),
            token: format!("{}/login/oauth/access_token", github.uri()),
            user: format!("{}/user", github.uri()),
            emails: format!("{}/user/emails", github.uri()),
        };
        let provider = GitHubProvider::with_endpoints(
            "client-id".into(),
            "client-secret".into(),
            github_endpoints,
        )
        .expect("github provider");

        let api_tokens = identity::api_tokens::ApiTokenService::new(pool.clone());
        let cfg = Arc::new(Config {
            providers: vec![Arc::new(provider)],
            identity_admin_token: REVOCATION_IDENTITY_ADMIN_TOKEN.into(),
            workspace_admin: DevserverControlClient::new(
                control.uri().parse().unwrap(),
                REVOCATION_CONTROL_TOKEN.into(),
            )
            .expect("control client"),
            ..identity_config::test_config(&url, profile_client)
        });
        let router = http::router(cfg, store, api_tokens.clone(), TokenThrottle::new());

        Self {
            router,
            api_tokens,
            pool,
            schema,
            admin_url: url,
            profile_url,
            control,
            github,
            stop_profile,
            profile_server,
        }
    }

    async fn sign_in_owner(&self, email: &str) -> (Uuid, String) {
        let start_req = Request::builder()
            .method(Method::GET)
            .uri("/auth/github")
            .body(Body::empty())
            .unwrap();
        let start_res = self.router.clone().oneshot(start_req).await.unwrap();
        assert_eq!(start_res.status(), StatusCode::SEE_OTHER);
        let location = start_res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("oauth redirect location");
        let state = Url::parse(location)
            .expect("valid authorize url")
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .expect("state query param");
        let pre_cookie = extract_cookie(start_res.headers()).expect("pre-auth cookie");

        Mock::given(mock_method("POST"))
            .and(mock_path("/login/oauth/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "gh-access",
                "token_type": "Bearer",
                "scope": "read:user,user:email",
            })))
            .mount(&self.github)
            .await;
        Mock::given(mock_method("GET"))
            .and(mock_path("/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 999,
                "login": "octocat",
                "name": "Octo Cat",
                "email": email,
            })))
            .mount(&self.github)
            .await;

        let cb_req = Request::builder()
            .method(Method::GET)
            .uri(format!("/auth/github/callback?code=fake&state={state}"))
            .header(header::COOKIE, pre_cookie)
            .body(Body::empty())
            .unwrap();
        let cb_res = self.router.clone().oneshot(cb_req).await.unwrap();
        assert_eq!(cb_res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            cb_res
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/")
        );
        let session_cookie = extract_cookie(cb_res.headers()).expect("authenticated cookie");

        let uid: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
            .bind(email)
            .fetch_one(&self.pool)
            .await
            .expect("created user");
        (uid, session_cookie)
    }

    async fn insert_user(&self) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO users (id, email, username) VALUES \
             ($1, $2, 'u' || substr(replace($1::text, '-', ''), 1, 12))",
        )
        .bind(id)
        .bind(format!("{id}@example.com"))
        .execute(&self.pool)
        .await
        .expect("insert user");
        id
    }

    async fn mint(
        &self,
        uid: Uuid,
        label: &str,
        scopes: &[&str],
        origin: TokenOrigin,
    ) -> CreatedToken {
        let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_string()).collect();
        self.api_tokens
            .create(
                NewToken {
                    user_id: uid,
                    label,
                    expires_at: None,
                    scopes: &scopes,
                    origin,
                },
                &RequestMeta::default(),
            )
            .await
            .expect("mint token")
    }

    async fn spa_delete_token(&self, cookie: &str, token_id: Uuid) -> StatusCode {
        let req = Request::builder()
            .method(Method::DELETE)
            .uri(format!("/api/tokens/{token_id}"))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap().status()
    }

    async fn admin_revoke_token(&self, token_id: Uuid) -> StatusCode {
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/admin/v1/tokens/{token_id}/revoke"))
            .header(
                header::AUTHORIZATION,
                format!("Bearer {REVOCATION_IDENTITY_ADMIN_TOKEN}"),
            )
            .body(Body::empty())
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap().status()
    }

    async fn give_back_token(&self, route: &str, bearer: &str) -> StatusCode {
        let req = Request::builder()
            .method(Method::DELETE)
            .uri(route)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        with_cuts_settled(async {
            let response = self.router.clone().oneshot(req).await.unwrap();
            response.status()
        })
        .await
    }

    async fn profile_admin_revoke_token(
        &self,
        token_id: Uuid,
    ) -> (reqwest::StatusCode, TokenRevocation) {
        let mut url = self.profile_url.clone();
        url.set_path(&format!("/v1/admin/tokens/{token_id}/revoke"));
        let res = reqwest::Client::new()
            .post(url)
            .bearer_auth(REVOCATION_PROFILE_ADMIN_TOKEN)
            .send()
            .await
            .expect("profile admin revoke request");
        let status = res.status();
        let body: TokenRevocation = res.json().await.expect("token revocation json");
        (status, body)
    }

    async fn cleanup(self) {
        let _ = self.stop_profile.send(());
        self.profile_server.await.unwrap();
        self.pool.close().await;
        test_db::pg::drop_schema(&self.admin_url, &self.schema).await;
    }
}

fn extract_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .next()
        .and_then(|v| v.to_str().ok())
        .map(|raw| raw.split(';').next().unwrap_or("").to_string())
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct OutboxRow {
    job_key: String,
    kind: String,
    subject_user_id: Uuid,
    owner_user_id: Option<Uuid>,
    devserver_id: Option<String>,
    phase: String,
}

async fn outbox_rows(pool: &PgPool) -> Vec<OutboxRow> {
    sqlx::query_as::<_, OutboxRow>(
        "SELECT job_key, kind, subject_user_id, owner_user_id, devserver_id, phase \
         FROM control_revocation_jobs \
         ORDER BY job_key",
    )
    .fetch_all(pool)
    .await
    .expect("query control_revocation_jobs")
}

async fn advance_settlement_due(pool: &PgPool, job_key: &str) {
    sqlx::query(
        "UPDATE control_revocation_jobs \
         SET settle_not_before = now() - interval '1 second', \
             next_attempt_at = now() \
         WHERE job_key = $1",
    )
    .bind(job_key)
    .execute(pool)
    .await
    .expect("advance settlement clock");
}

async fn control_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("wiremock records requests")
        .len()
}

async fn control_requests_since(server: &MockServer, start: usize) -> Vec<(String, Value)> {
    server
        .received_requests()
        .await
        .expect("wiremock records requests")
        .into_iter()
        .skip(start)
        .map(|req| {
            let body = if req.body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&req.body).expect("json control body")
            };
            (req.url.path().to_string(), body)
        })
        .collect()
}

fn assert_control_requests(actual: &[(String, Value)], expected: &[(String, Value)]) {
    let normalize = |items: &[(String, Value)]| {
        let mut pairs: Vec<(String, String)> = items
            .iter()
            .map(|(path, body)| (path.clone(), body.to_string()))
            .collect();
        pairs.sort();
        pairs
    };
    assert_eq!(
        normalize(actual),
        normalize(expected),
        "unexpected devserver-control calls"
    );
}

fn session_revoke_ok() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "revoked": 1,
        "tenant_sessions_revoked": 1,
        "proxies_confirmed": 2,
        "proxies_expected": 2,
    }))
}

/// Answer the first single-tunnel kill with `204 No Content` (live tunnel
/// evicted) and subsequent calls with `404 Not Found` (already gone on the
/// post-settlement pass).
async fn mount_devserver_kill_then_gone(
    control: &MockServer,
    owner_user_id: Uuid,
    devserver_id: &str,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(mock_method("POST"))
        .and(mock_path(devserver_kill_path(owner_user_id, devserver_id)))
        .respond_with(move |_req: &MockRequest| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(204)
            } else {
                ResponseTemplate::new(404)
            }
        })
        .mount(control)
        .await;
}

fn devserver_kill_path(owner_user_id: Uuid, devserver_id: &str) -> String {
    format!("/admin/v1/tunnels/{owner_user_id}/{devserver_id}/kill")
}

fn owner_kill_path(owner_user_id: Uuid) -> String {
    format!("/admin/v1/owners/{owner_user_id}/tunnels/kill")
}

fn devserver_session_revoke_body(owner_user_id: Uuid, devserver_id: &str) -> Value {
    json!({
        "scope": "devserver",
        "owner_user_id": owner_user_id,
        "devserver_id": devserver_id,
    })
}

fn subject_session_revoke_body(subject_user_id: Uuid) -> Value {
    json!({
        "scope": "subject",
        "subject_user_id": subject_user_id,
    })
}

#[tokio::test]
async fn tunnel_token_revoke_via_spa_identity_admin_and_profile_admin_cuts_only_target_devserver() {
    let env = RevocationEnv::new().await;
    let (uid, cookie) = env.sign_in_owner("tunnel-owner@example.com").await;

    let t1 = env.mint(uid, "box-1", &["tunnel"], TokenOrigin::Spa).await;
    let t2 = env.mint(uid, "box-2", &["tunnel"], TokenOrigin::Spa).await;
    let t3 = env.mint(uid, "box-3", &["tunnel"], TokenOrigin::Spa).await;
    let d1 = devserver_id_from_token(&t1.secret);
    let d2 = devserver_id_from_token(&t2.secret);
    let d3 = devserver_id_from_token(&t3.secret);
    assert_ne!(d1, d2);
    assert_ne!(d2, d3);
    assert_ne!(d1, d3);

    for devserver_id in [&d1, &d2] {
        Mock::given(mock_method("POST"))
            .and(mock_path(devserver_kill_path(uid, devserver_id)))
            .respond_with(ResponseTemplate::new(204))
            .mount(&env.control)
            .await;
    }
    mount_devserver_kill_then_gone(&env.control, uid, &d3).await;
    Mock::given(mock_method("POST"))
        .and(mock_path("/admin/v1/sessions/revoke"))
        .respond_with(session_revoke_ok())
        .mount(&env.control)
        .await;

    // (a) SPA DELETE /api/tokens/{t1}: cuts only d1 and reserves devserver:{uid}:{d1}.
    let before = control_count(&env.control).await;
    assert_eq!(
        env.spa_delete_token(&cookie, t1.token.id).await,
        StatusCode::ACCEPTED
    );
    let reqs = control_requests_since(&env.control, before).await;
    assert_control_requests(
        &reqs,
        &[
            (devserver_kill_path(uid, &d1), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d1),
            ),
        ],
    );
    assert_eq!(
        outbox_rows(&env.pool).await,
        vec![OutboxRow {
            job_key: format!("devserver:{uid}:{d1}"),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d1.clone()),
            phase: "pending_first_cut".into(),
        }]
    );
    assert!(env.api_tokens.validate_no_audit(&t1.secret).await.is_err());
    assert!(env.api_tokens.validate_no_audit(&t2.secret).await.is_ok());
    assert!(env.api_tokens.validate_no_audit(&t3.secret).await.is_ok());

    // (b) Identity admin POST /admin/v1/tokens/{t2}/revoke: cuts only d2.
    let before = control_count(&env.control).await;
    assert_eq!(
        env.admin_revoke_token(t2.token.id).await,
        StatusCode::ACCEPTED
    );
    let reqs = control_requests_since(&env.control, before).await;
    assert_control_requests(
        &reqs,
        &[
            (devserver_kill_path(uid, &d2), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d2),
            ),
        ],
    );
    let mut expected_rows = vec![
        OutboxRow {
            job_key: format!("devserver:{uid}:{d1}"),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d1.clone()),
            phase: "pending_first_cut".into(),
        },
        OutboxRow {
            job_key: format!("devserver:{uid}:{d2}"),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d2.clone()),
            phase: "pending_first_cut".into(),
        },
    ];
    expected_rows.sort_by(|a, b| a.job_key.cmp(&b.job_key));
    assert_eq!(outbox_rows(&env.pool).await, expected_rows);
    assert!(env.api_tokens.validate_no_audit(&t2.secret).await.is_err());
    assert!(env.api_tokens.validate_no_audit(&t3.secret).await.is_ok());

    // (c) Profile admin POST /v1/admin/tokens/{t3}/revoke + durable worker:
    // clear already-verified d1/d2 rows so process_once exercises only d3.
    sqlx::query("DELETE FROM control_revocation_jobs WHERE job_key IN ($1, $2)")
        .bind(format!("devserver:{uid}:{d1}"))
        .bind(format!("devserver:{uid}:{d2}"))
        .execute(&env.pool)
        .await
        .unwrap();

    let before = control_count(&env.control).await;
    let (status, revocation) = env.profile_admin_revoke_token(t3.token.id).await;
    assert_eq!(status, reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        revocation,
        TokenRevocation {
            owner_user_id: Some(uid),
            cut: TokenRevocationCut::Devserver {
                devserver_id: d3.clone(),
            },
        }
    );
    assert!(control_requests_since(&env.control, before)
        .await
        .is_empty());

    let d3_key = format!("devserver:{uid}:{d3}");
    assert_eq!(
        outbox_rows(&env.pool).await,
        vec![OutboxRow {
            job_key: d3_key.clone(),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d3.clone()),
            phase: "pending_first_cut".into(),
        }]
    );

    let control_client = DevserverControlClient::new(
        env.control.uri().parse().unwrap(),
        REVOCATION_CONTROL_TOKEN.into(),
    )
    .expect("control client");
    // First worker pass: kill_tunnel returns 204 and row enters settling.
    assert_eq!(
        profile::revocation::process_once(&env.pool, &control_client)
            .await
            .unwrap(),
        1
    );
    let reqs = control_requests_since(&env.control, before).await;
    assert_control_requests(
        &reqs,
        &[
            (devserver_kill_path(uid, &d3), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d3),
            ),
        ],
    );
    assert_eq!(
        outbox_rows(&env.pool).await,
        vec![OutboxRow {
            job_key: d3_key.clone(),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d3.clone()),
            phase: "settling".into(),
        }]
    );

    // Post-settlement pass: kill_tunnel returns 404 (already evicted) and the
    // worker still settles and deletes the outbox row.
    advance_settlement_due(&env.pool, &d3_key).await;
    let before_settle = control_count(&env.control).await;
    assert_eq!(
        profile::revocation::process_once(&env.pool, &control_client)
            .await
            .unwrap(),
        1
    );
    let reqs = control_requests_since(&env.control, before_settle).await;
    assert_control_requests(
        &reqs,
        &[
            (devserver_kill_path(uid, &d3), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d3),
            ),
        ],
    );
    assert!(outbox_rows(&env.pool).await.is_empty());
    assert!(env.api_tokens.validate_no_audit(&t3.secret).await.is_err());

    env.cleanup().await;
}

#[tokio::test]
async fn durable_cut_alone_settles_when_first_cut_fails() {
    let env = RevocationEnv::new().await;
    let (uid, cookie) = env.sign_in_owner("durable-fallback@example.com").await;

    let t1 = env.mint(uid, "box-1", &["tunnel"], TokenOrigin::Spa).await;
    let d1 = devserver_id_from_token(&t1.secret);

    // Simulate devserver-control outage during identity's immediate first cut.
    Mock::given(mock_method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&env.control)
        .await;

    let before = control_count(&env.control).await;
    assert_eq!(
        env.spa_delete_token(&cookie, t1.token.id).await,
        StatusCode::ACCEPTED
    );
    let failed_reqs = control_requests_since(&env.control, before).await;
    assert_control_requests(
        &failed_reqs,
        &[
            (devserver_kill_path(uid, &d1), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d1),
            ),
        ],
    );

    let d1_key = format!("devserver:{uid}:{d1}");
    assert_eq!(
        outbox_rows(&env.pool).await,
        vec![OutboxRow {
            job_key: d1_key.clone(),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d1.clone()),
            phase: "pending_first_cut".into(),
        }]
    );

    // Once control recovers, the durable worker completes first cut + settlement.
    let healthy_control = MockServer::start().await;
    mount_devserver_kill_then_gone(&healthy_control, uid, &d1).await;
    Mock::given(mock_method("POST"))
        .and(mock_path("/admin/v1/sessions/revoke"))
        .respond_with(session_revoke_ok())
        .mount(&healthy_control)
        .await;
    let healthy_client = DevserverControlClient::new(
        healthy_control.uri().parse().unwrap(),
        REVOCATION_CONTROL_TOKEN.into(),
    )
    .expect("healthy control client");

    assert_eq!(
        profile::revocation::process_once(&env.pool, &healthy_client)
            .await
            .unwrap(),
        1
    );
    assert_control_requests(
        &control_requests_since(&healthy_control, 0).await,
        &[
            (devserver_kill_path(uid, &d1), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d1),
            ),
        ],
    );
    assert_eq!(
        outbox_rows(&env.pool).await,
        vec![OutboxRow {
            job_key: d1_key.clone(),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(d1.clone()),
            phase: "settling".into(),
        }]
    );

    advance_settlement_due(&env.pool, &d1_key).await;
    let before_settle = control_count(&healthy_control).await;
    assert_eq!(
        profile::revocation::process_once(&env.pool, &healthy_client)
            .await
            .unwrap(),
        1
    );
    assert_control_requests(
        &control_requests_since(&healthy_control, before_settle).await,
        &[
            (devserver_kill_path(uid, &d1), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &d1),
            ),
        ],
    );
    assert!(outbox_rows(&env.pool).await.is_empty());

    env.cleanup().await;
}

#[tokio::test]
async fn legacy_preexisting_tunnel_token_row_cuts_by_derived_devserver_id() {
    let env = RevocationEnv::new().await;
    let uid = env.insert_user().await;

    let secret = "chan_pat_legacy_preexisting_token_secret_for_revocation_test";
    let token_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()));
    let expected_devserver_id = devserver_id_from_token(secret);

    // Insert only the preexisting schema columns to prove revocation needs no
    // backfill or new devserver_id column on api_tokens.
    let token_id: Uuid = sqlx::query_scalar(
        "INSERT INTO api_tokens (user_id, label, token_hash, scopes) \
         VALUES ($1, $2, $3, ARRAY['tunnel']::text[]) \
         RETURNING id",
    )
    .bind(uid)
    .bind("legacy-tunnel")
    .bind(&token_hash)
    .fetch_one(&env.pool)
    .await
    .expect("insert legacy tunnel token");

    Mock::given(mock_method("POST"))
        .and(mock_path(devserver_kill_path(uid, &expected_devserver_id)))
        .respond_with(ResponseTemplate::new(204))
        .mount(&env.control)
        .await;
    Mock::given(mock_method("POST"))
        .and(mock_path("/admin/v1/sessions/revoke"))
        .respond_with(session_revoke_ok())
        .mount(&env.control)
        .await;

    let before = control_count(&env.control).await;
    assert_eq!(env.admin_revoke_token(token_id).await, StatusCode::ACCEPTED);
    assert_control_requests(
        &control_requests_since(&env.control, before).await,
        &[
            (
                devserver_kill_path(uid, &expected_devserver_id),
                Value::Null,
            ),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &expected_devserver_id),
            ),
        ],
    );
    assert_eq!(
        outbox_rows(&env.pool).await,
        vec![OutboxRow {
            job_key: format!("devserver:{uid}:{expected_devserver_id}"),
            kind: "devserver".into(),
            subject_user_id: uid,
            owner_user_id: Some(uid),
            devserver_id: Some(expected_devserver_id),
            phase: "pending_first_cut".into(),
        }]
    );
    assert!(env.api_tokens.validate_no_audit(secret).await.is_err());

    env.cleanup().await;
}

#[tokio::test]
async fn sign_in_tokens_cut_their_sessions_and_only_their_own_optional_tunnel() {
    #[derive(Clone, Copy)]
    enum Route {
        Owner,
        Operator,
        ProfileAdmin,
        Desktop,
        Mobile,
    }

    let env = RevocationEnv::new().await;
    let (uid, cookie) = env.sign_in_owner("mixed-scope@example.com").await;
    let sibling = env
        .mint(uid, "desktop", &["desktop.account"], TokenOrigin::Desktop)
        .await;
    let tunnel = env
        .mint(uid, "other-box", &["tunnel"], TokenOrigin::Spa)
        .await;
    let client = DevserverControlClient::new(
        env.control.uri().parse().unwrap(),
        REVOCATION_CONTROL_TOKEN.into(),
    )
    .unwrap();

    for route in [
        Route::Owner,
        Route::Operator,
        Route::ProfileAdmin,
        Route::Desktop,
        Route::Mobile,
    ] {
        let (scope, origin) = match route {
            Route::Desktop => ("desktop.connect", TokenOrigin::Desktop),
            Route::Operator => ("desktop.account", TokenOrigin::Desktop),
            _ => ("mobile.account", TokenOrigin::Mobile),
        };
        for mixed in [false, true] {
            let mut scopes = vec![scope];
            if mixed {
                scopes.push("tunnel");
            }
            let token = env.mint(uid, "target", &scopes, origin).await;
            env.api_tokens
                .validate_no_audit(&token.secret)
                .await
                .unwrap();
            let id = token.token.id;
            let key = format!("token:{uid}:{id}");
            let devserver = mixed.then(|| devserver_id_from_token(&token.secret));
            let mut expected = vec![(
                "/admin/v1/sessions/revoke".into(),
                json!({"scope": "token", "subject_user_id": uid, "token_id": id}),
            )];
            if let Some(ds) = &devserver {
                expected.push((devserver_kill_path(uid, ds), Value::Null));
                expected.push((
                    "/admin/v1/sessions/revoke".into(),
                    devserver_session_revoke_body(uid, ds),
                ));
            }

            env.control.reset().await;
            // Even if every immediate call fails, no leg may be widened or skipped.
            Mock::given(mock_method("POST"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&env.control)
                .await;
            let action = match route {
                Route::Owner => {
                    assert_eq!(
                        env.spa_delete_token(&cookie, id).await,
                        StatusCode::ACCEPTED
                    );
                    "revoked"
                }
                Route::Operator => {
                    assert_eq!(env.admin_revoke_token(id).await, StatusCode::ACCEPTED);
                    "revoked_via_admin"
                }
                Route::ProfileAdmin => {
                    // Direct admin callers get the legacy shape and rely on the outbox alone.
                    let (status, revocation) = env.profile_admin_revoke_token(id).await;
                    assert_eq!(status, reqwest::StatusCode::ACCEPTED);
                    assert_eq!(revocation.owner_user_id, Some(uid));
                    assert_eq!(
                        revocation.cut,
                        match devserver.clone() {
                            Some(devserver_id) =>
                                TokenRevocationCut::SubjectAndDevserver { devserver_id },
                            None => TokenRevocationCut::Subject,
                        }
                    );
                    "revoked_via_admin"
                }
                Route::Desktop => {
                    assert_eq!(
                        env.give_back_token("/desktop/v1/token", &token.secret)
                            .await,
                        StatusCode::NO_CONTENT
                    );
                    "revoked_via_desktop"
                }
                Route::Mobile => {
                    assert_eq!(
                        env.give_back_token("/mobile/v1/token", &token.secret).await,
                        StatusCode::NO_CONTENT
                    );
                    "revoked_via_mobile"
                }
            };
            let requests = control_requests_since(&env.control, 0).await;
            if matches!(route, Route::ProfileAdmin) {
                assert!(requests.is_empty());
            } else {
                assert_control_requests(&requests, &expected);
            }
            assert_eq!(
                outbox_rows(&env.pool).await,
                vec![OutboxRow {
                    job_key: key.clone(),
                    kind: "token".into(),
                    subject_user_id: uid,
                    owner_user_id: None,
                    devserver_id: devserver.clone(),
                    phase: "pending_first_cut".into(),
                }]
            );
            assert!(!give_back_pending(&env.pool, id).await);
            let actions: Vec<String> = sqlx::query_scalar(
                "SELECT action FROM api_token_audit WHERE token_id = $1 AND action LIKE 'revoked%'",
            )
            .bind(id)
            .fetch_all(&env.pool)
            .await
            .unwrap();
            assert_eq!(actions, [action]);

            env.control.reset().await;
            Mock::given(mock_method("POST"))
                .and(mock_path("/admin/v1/sessions/revoke"))
                .respond_with(session_revoke_ok())
                .mount(&env.control)
                .await;
            if let Some(ds) = &devserver {
                mount_devserver_kill_then_gone(&env.control, uid, ds).await;
            }
            assert_eq!(
                profile::revocation::process_once(&env.pool, &client)
                    .await
                    .unwrap(),
                1
            );
            assert_control_requests(&control_requests_since(&env.control, 0).await, &expected);
            assert_eq!(outbox_rows(&env.pool).await[0].phase, "settling");
            advance_settlement_due(&env.pool, &key).await;
            let before = control_count(&env.control).await;
            assert_eq!(
                profile::revocation::process_once(&env.pool, &client)
                    .await
                    .unwrap(),
                1
            );
            assert_control_requests(
                &control_requests_since(&env.control, before).await,
                &expected,
            );
            assert!(outbox_rows(&env.pool).await.is_empty());
            assert!(env
                .api_tokens
                .validate_no_audit(&token.secret)
                .await
                .is_err());
            assert!(env
                .api_tokens
                .validate_no_audit(&sibling.secret)
                .await
                .is_ok());
            assert!(env
                .api_tokens
                .validate_no_audit(&tunnel.secret)
                .await
                .is_ok());
        }
    }
    env.cleanup().await;
}

#[tokio::test]
async fn null_scope_on_a_used_give_back_preserves_the_broad_cut() {
    let env = RevocationEnv::new().await;
    let uid = env.insert_user().await;
    let token = env
        .mint(
            uid,
            "legacy",
            &["desktop.account", "tunnel"],
            TokenOrigin::Desktop,
        )
        .await;
    let ds = devserver_id_from_token(&token.secret);
    env.api_tokens
        .validate_no_audit(&token.secret)
        .await
        .unwrap();
    sqlx::query("UPDATE api_tokens SET scopes = array_append(scopes, NULL::text) WHERE id = $1")
        .bind(token.token.id)
        .execute(&env.pool)
        .await
        .unwrap();
    assert_eq!(
        env.give_back_token("/desktop/v1/token", &token.secret)
            .await,
        StatusCode::NO_CONTENT
    );
    assert!(!give_back_pending(&env.pool, token.token.id).await);
    assert_control_requests(
        &control_requests_since(&env.control, 0).await,
        &[
            (owner_kill_path(uid), Value::Null),
            (
                "/admin/v1/sessions/revoke".into(),
                subject_session_revoke_body(uid),
            ),
            (
                "/admin/v1/sessions/revoke".into(),
                devserver_session_revoke_body(uid, &ds),
            ),
        ],
    );
    let keys: Vec<_> = outbox_rows(&env.pool)
        .await
        .into_iter()
        .map(|row| row.job_key)
        .collect();
    assert_eq!(
        keys,
        [format!("devserver:{uid}:{ds}"), format!("subject:{uid}")]
    );
    env.cleanup().await;
}

#[tokio::test]
async fn failed_reservation_keeps_the_pending_marker_and_uses_the_same_mixed_cut() {
    let env = RevocationEnv::new().await;
    let uid = env.insert_user().await;
    sqlx::query("ALTER TABLE control_revocation_jobs ADD CONSTRAINT unavailable CHECK (false)")
        .execute(&env.pool)
        .await
        .unwrap();
    for unknown in [false, true] {
        let token = env
            .mint(
                uid,
                "legacy",
                &["desktop.connect", "tunnel"],
                TokenOrigin::Desktop,
            )
            .await;
        let ds = devserver_id_from_token(&token.secret);
        env.api_tokens
            .validate_no_audit(&token.secret)
            .await
            .unwrap();
        if unknown {
            sqlx::query(
                "UPDATE api_tokens SET scopes = array_append(scopes, NULL::text) WHERE id = $1",
            )
            .bind(token.token.id)
            .execute(&env.pool)
            .await
            .unwrap();
        }
        let before = control_count(&env.control).await;
        assert_eq!(
            env.give_back_token("/desktop/v1/token", &token.secret)
                .await,
            StatusCode::NO_CONTENT
        );
        assert!(give_back_pending(&env.pool, token.token.id).await);
        assert!(outbox_rows(&env.pool).await.is_empty());
        let (kill, sessions) = if unknown {
            (owner_kill_path(uid), subject_session_revoke_body(uid))
        } else {
            (
                devserver_kill_path(uid, &ds),
                json!({"scope": "token", "subject_user_id": uid, "token_id": token.token.id}),
            )
        };
        assert_control_requests(
            &control_requests_since(&env.control, before).await,
            &[
                (kill, Value::Null),
                ("/admin/v1/sessions/revoke".into(), sessions),
                (
                    "/admin/v1/sessions/revoke".into(),
                    devserver_session_revoke_body(uid, &ds),
                ),
            ],
        );
    }
    env.cleanup().await;
}
