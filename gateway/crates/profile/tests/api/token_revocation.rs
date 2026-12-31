use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::post;
use gateway_common::devserver_control_client::DevserverControlClient;
use profile::revocation::{process_once, reserve, RevocationJob};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use super::*;

async fn revoke(
    app: &TestApp,
    owner: Option<Uuid>,
    token: Uuid,
    headers: &[&str],
) -> (StatusCode, Value) {
    let (path, auth) = match owner {
        Some(user) => (format!("/v1/users/{user}/tokens/{token}/revoke"), TOKEN),
        None => (format!("/v1/admin/tokens/{token}/revoke"), ADMIN_TOKEN),
    };
    let mut request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {auth}"))
        .header(header::CONTENT_TYPE, "application/json");
    for value in headers {
        request = request.header("X-Chan-Token-Cut", *value);
    }
    let response = app
        .router
        .clone()
        .oneshot(request.body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn mark_given_back(app: &TestApp, token: Uuid) {
    sqlx::query(
        "UPDATE api_tokens SET revoked_at = now(), last_used_at = now(), give_back_pending = true \
         WHERE id = $1",
    )
    .bind(token)
    .execute(&app.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn token_cut_opt_in_and_pending_takeover_are_atomic_for_both_routes() {
    let app = TestApp::new().await;
    let user = mk_user(&app, "owner@example.com").await.parse().unwrap();
    for (owner, byte) in [(Some(user), 1), (None, 2)] {
        let (id, devserver) = insert_api_token_with_digest(
            &app.pool,
            user,
            "mixed",
            [byte; 32],
            &["desktop.account", "tunnel"],
        )
        .await;
        for bad in [&["2"][..], &["1", "1"], &["1,1"]] {
            assert_eq!(
                revoke(&app, owner, id, bad).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let active: bool =
            sqlx::query_scalar("SELECT revoked_at IS NULL FROM api_tokens WHERE id = $1")
                .bind(id)
                .fetch_one(&app.pool)
                .await
                .unwrap();
        assert!(active);
        mark_given_back(&app, id).await;

        // A failing outbox write must leave the recovery marker intact.
        sqlx::query("ALTER TABLE control_revocation_jobs ADD CONSTRAINT fail_reservation CHECK (kind <> 'token') NOT VALID")
            .execute(&app.pool).await.unwrap();
        assert_eq!(
            revoke(&app, owner, id, &["1"]).await.0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let pending: bool =
            sqlx::query_scalar("SELECT give_back_pending FROM api_tokens WHERE id = $1")
                .bind(id)
                .fetch_one(&app.pool)
                .await
                .unwrap();
        assert!(pending);
        sqlx::query("ALTER TABLE control_revocation_jobs DROP CONSTRAINT fail_reservation")
            .execute(&app.pool)
            .await
            .unwrap();

        let (status, body) = revoke(&app, owner, id, &["1"]).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            body,
            json!({
                "owner_user_id": user,
                "cut": {"scope":"token","token_id":id,"devserver_id":devserver}
            })
        );
        let (status, legacy) = revoke(&app, owner, id, &[]).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            legacy,
            json!({
                "owner_user_id": user,
                "cut": {"scope":"subject_and_devserver","devserver_id":devserver}
            })
        );
        let row: (bool, String, i64, i64) = sqlx::query_as(
            "SELECT t.give_back_pending, j.devserver_id, j.generation, \
                    (SELECT count(*) FROM api_token_audit WHERE token_id = t.id) \
             FROM api_tokens t JOIN control_revocation_jobs j ON j.token_id = t.id \
             WHERE t.id = $1 AND j.kind = 'token' AND j.owner_user_id IS NULL",
        )
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
        assert_eq!(row, (false, devserver, 1, 0));
    }
    app.cleanup().await;
}

async fn start_control(
    healthy: Arc<AtomicBool>,
) -> (DevserverControlClient, tokio::task::JoinHandle<()>) {
    let control = Router::new()
        .route(
            "/admin/v1/owners/{user}/tunnels/kill",
            post(|| async { axum::Json(json!({"killed":0})) }),
        )
        .route(
            "/admin/v1/tunnels/{user}/{devserver}/kill",
            post(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/admin/v1/sessions/revoke",
            post(move || {
                let confirmed = usize::from(healthy.load(Ordering::SeqCst));
                async move {
                    axum::Json(
                        json!({"revoked":0,"proxies_confirmed":confirmed,"proxies_expected":1}),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
    let client = DevserverControlClient::new(url.parse().unwrap(), "test-control".into()).unwrap();
    (client, server)
}

#[tokio::test]
async fn pending_give_backs_recover_past_locked_rows_and_clear_on_subject_fallback() {
    let app = TestApp::new().await;
    let a: Uuid = mk_user(&app, "a@x.com").await.parse().unwrap();
    let b: Uuid = mk_user(&app, "b@x.com").await.parse().unwrap();
    let (first, second) = (a.min(b), a.max(b));
    mark_given_back(&app, insert_api_token(&app.pool, first, "bad hash").await).await;
    for byte in 1..=9 {
        let (id, _) = insert_api_token_with_digest(
            &app.pool,
            second,
            "phone",
            [byte; 32],
            &["mobile.account"],
        )
        .await;
        mark_given_back(&app, id).await;
    }
    let (unknown, _) =
        insert_api_token_with_digest(&app.pool, second, "unknown", [10; 32], &["desktop.account"])
            .await;
    sqlx::query("UPDATE api_tokens SET scopes = array_append(scopes, NULL::text) WHERE id = $1")
        .bind(unknown)
        .execute(&app.pool)
        .await
        .unwrap();
    mark_given_back(&app, unknown).await;

    // One locked user and eight locked tokens fill the first page. A
    // restarted worker must keep moving without waiting on either lock.
    let mut lock = app.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(first)
        .execute(&mut *lock)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM api_tokens WHERE user_id = $1 ORDER BY id LIMIT 8 FOR UPDATE")
        .bind(second)
        .execute(&mut *lock)
        .await
        .unwrap();
    let (client, server) = start_control(Arc::new(AtomicBool::new(true))).await;
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(profile::revocation::run(app.pool.clone(), client, stopped));
    let wait_for_pending = |expected: i64| {
        let pool = &app.pool;
        async move {
            timeout(Duration::from_secs(15), async {
                loop {
                    let remaining: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM api_tokens WHERE give_back_pending",
                    )
                    .fetch_one(pool)
                    .await
                    .unwrap();
                    if remaining == expected {
                        break;
                    }
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the give-back sweep must wrap around locked rows");
        }
    };
    wait_for_pending(9).await;
    lock.rollback().await.unwrap();
    wait_for_pending(0).await;
    stop.send(true).unwrap();
    worker.await.unwrap();
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE kind = 'token'), \
         count(*) FILTER (WHERE kind = 'subject') FROM control_revocation_jobs",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(counts, (11, 9, 2));
    server.abort();
    app.cleanup().await;
}

#[tokio::test]
async fn token_jobs_retry_and_resume_at_the_entry_and_admission_deadlines() {
    let app = TestApp::new().await;
    let user = mk_user(&app, "settle@x.com").await.parse().unwrap();
    let healthy = Arc::new(AtomicBool::new(false));
    let (client, server) = start_control(healthy.clone()).await;
    let (phone, _) =
        insert_api_token_with_digest(&app.pool, user, "phone", [11; 32], &["mobile.account"]).await;
    let (mixed, _) = insert_api_token_with_digest(
        &app.pool,
        user,
        "desktop",
        [12; 32],
        &["desktop.connect", "tunnel"],
    )
    .await;
    for id in [phone, mixed] {
        let (status, body) = revoke(&app, None, id, &["1"]).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["cut"]["scope"], "token");
        assert_eq!(body["cut"]["token_id"], json!(id));
    }
    assert_eq!(process_once(&app.pool, &client).await.unwrap(), 2);
    let failed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM control_revocation_jobs WHERE attempts = 1 AND phase = 'pending_first_cut' AND first_cut_confirmed_at IS NULL",
    ).fetch_one(&app.pool).await.unwrap();
    assert_eq!(failed, 2);
    healthy.store(true, Ordering::SeqCst);
    sqlx::query("UPDATE control_revocation_jobs SET next_attempt_at = now()")
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(process_once(&app.pool, &client).await.unwrap(), 2);
    for (id, settle) in [(phone, 41), (mixed, 150)] {
        let row: (i32, i32, i32) = sqlx::query_as(
            "SELECT EXTRACT(EPOCH FROM next_attempt_at - first_cut_confirmed_at)::int, \
                    EXTRACT(EPOCH FROM settle_not_before - first_cut_confirmed_at)::int, \
                    EXTRACT(EPOCH FROM deadline - settle_not_before)::int \
             FROM control_revocation_jobs WHERE token_id = $1 AND phase = 'settling'",
        )
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
        assert_eq!(row, (41, settle, 300));
    }
    // Bring both jobs to the entry deadline. A fresh worker sees only
    // persisted state and must retain the mixed job.
    sqlx::query(
        "UPDATE control_revocation_jobs SET next_attempt_at = now(), \
         settle_not_before = CASE WHEN token_id = $1 THEN now() ELSE settle_not_before END",
    )
    .bind(phone)
    .execute(&app.pool)
    .await
    .unwrap();
    let (restart, server2) = start_control(healthy).await;
    assert_eq!(process_once(&app.pool, &restart).await.unwrap(), 2);
    let remaining: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT token_id, next_attempt_at = settle_not_before FROM control_revocation_jobs",
    )
    .fetch_all(&app.pool)
    .await
    .unwrap();
    assert_eq!(remaining, vec![(mixed, true)]);
    sqlx::query(
        "UPDATE control_revocation_jobs SET next_attempt_at = now(), settle_not_before = now()",
    )
    .execute(&app.pool)
    .await
    .unwrap();
    assert_eq!(process_once(&app.pool, &restart).await.unwrap(), 1);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM control_revocation_jobs")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(total, 0);
    server.abort();
    server2.abort();
    app.cleanup().await;
}

#[tokio::test]
async fn token_job_ignores_a_late_confirmation_after_retry() {
    use tokio::sync::Notify;

    let app = TestApp::new().await;
    let subject = mk_user(&app, "race@x.com").await.parse().unwrap();
    let (token, devserver) = insert_api_token_with_digest(
        &app.pool,
        subject,
        "desktop",
        [13; 32],
        &["desktop.account", "tunnel"],
    )
    .await;
    let job = RevocationJob::Token {
        subject_user_id: subject,
        token_id: token,
        devserver_id: None,
    };
    reserve(&app.pool, &job).await.unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let replied = Arc::new(AtomicBool::new(false));
    let sent = replied.clone();
    let (seen, go) = (started.clone(), release.clone());
    let control = Router::new().route(
        "/admin/v1/sessions/revoke",
        post(move || {
            let (seen, go) = (seen.clone(), go.clone());
            let sent = sent.clone();
            async move {
                seen.notify_one();
                go.notified().await;
                sent.store(true, Ordering::SeqCst);
                axum::Json(json!({"revoked":0,"proxies_confirmed":1,"proxies_expected":1}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
    let client = DevserverControlClient::new(url.parse().unwrap(), "test-control".into()).unwrap();
    let pool = app.pool.clone();
    let stale = tokio::spawn(async move { process_once(&pool, &client).await });
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("first cut began");
    assert_eq!(
        revoke(&app, Some(subject), token, &["1"]).await.0,
        StatusCode::ACCEPTED
    );
    release.notify_one();
    assert_eq!(stale.await.unwrap().unwrap(), 1);
    assert!(replied.load(Ordering::SeqCst), "the first cut timed out");
    let row: (String, i64, String, bool) = sqlx::query_as(
        "SELECT phase, generation, devserver_id, deadline IS NULL FROM control_revocation_jobs WHERE token_id = $1",
    ).bind(token).fetch_one(&app.pool).await.unwrap();
    assert_eq!(row, ("pending_first_cut".into(), 1, devserver, true));
    server.abort();
    app.cleanup().await;
}

#[tokio::test]
async fn account_delete_waits_for_give_back_and_wakes_on_token_completion_or_exhaustion() {
    let app = TestApp::new().await;
    let healthy = Arc::new(AtomicBool::new(true));
    let (client, server) = start_control(healthy.clone()).await;
    for (email, byte, exhaust) in [("complete@x.com", 14, false), ("exhaust@x.com", 15, true)] {
        let user = mk_user(&app, email).await.parse().unwrap();
        let (token, _) = insert_api_token_with_digest(
            &app.pool,
            user,
            "mixed",
            [byte; 32],
            &["desktop.account", "tunnel"],
        )
        .await;
        mark_given_back(&app, token).await;
        let delete = app
            .req(Method::DELETE, &format!("/v1/users/{user}"), None)
            .await;
        assert_eq!(delete.0, StatusCode::ACCEPTED);
        assert_eq!(process_once(&app.pool, &client).await.unwrap(), 1);

        for pending in [true, false] {
            if !pending {
                assert_eq!(
                    revoke(&app, Some(user), token, &["1"]).await.0,
                    StatusCode::ACCEPTED
                );
                sqlx::query("UPDATE control_revocation_jobs SET next_attempt_at = now() + interval '1 hour' WHERE kind = 'token'")
                    .execute(&app.pool).await.unwrap();
            }
            sqlx::query(
                "UPDATE control_revocation_jobs SET next_attempt_at = now(), settle_not_before = now() \
                 WHERE kind = 'account_delete'",
            ).execute(&app.pool).await.unwrap();
            assert_eq!(process_once(&app.pool, &client).await.unwrap(), 1);
            let deferred: (bool, bool) = sqlx::query_as(
                "SELECT t.give_back_pending, j.next_attempt_at > now() FROM api_tokens t \
                 JOIN control_revocation_jobs j ON j.subject_user_id = t.user_id \
                 WHERE t.id = $1 AND j.kind = 'account_delete'",
            )
            .bind(token)
            .fetch_one(&app.pool)
            .await
            .unwrap();
            assert_eq!(deferred, (pending, true));
        }
        // Make the wake visible independently of the five-second defer timer.
        sqlx::query("UPDATE control_revocation_jobs SET next_attempt_at = now() + interval '1 hour' WHERE kind = 'account_delete'")
            .execute(&app.pool).await.unwrap();
        sqlx::query(
            "UPDATE control_revocation_jobs SET phase = 'settling', first_cut_confirmed_at = now() - interval '151 seconds', \
             settle_not_before = now(), next_attempt_at = now(), deadline = now() WHERE kind = 'token'",
        ).execute(&app.pool).await.unwrap();
        healthy.store(!exhaust, Ordering::SeqCst);
        assert_eq!(process_once(&app.pool, &client).await.unwrap(), 1);
        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auth_audit WHERE user_id = $1 AND action = 'session_revoke_failed'",
        ).bind(user).fetch_one(&app.pool).await.unwrap();
        assert_eq!(audits, i64::from(exhaust));
        healthy.store(true, Ordering::SeqCst);
        assert_eq!(process_once(&app.pool, &client).await.unwrap(), 1);
        let present: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)")
            .bind(user)
            .fetch_one(&app.pool)
            .await
            .unwrap();
        assert!(!present);
    }
    server.abort();
    app.cleanup().await;
}
