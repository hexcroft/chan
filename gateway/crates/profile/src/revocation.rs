//! Durable second-cut settlement for authorization mutations.
//!
//! Postgres is the source of truth. The in-process worker only accelerates due
//! rows; a crash during the entry-credential quiet period leaves a resumable
//! outbox row for the next profile-service process.
//!
//! Every write the worker makes is one statement or one transaction, so a
//! process that dies at any point leaves each row either as it was claimed or
//! as the finished step left it. A claim pushes `next_attempt_at` forward by
//! the claim lease, which is how a row claimed by a process that died is
//! picked up again by the next one.

use std::time::Duration;

use gateway_common::devserver_control_client::{DevserverControlClient, SessionRevocationResult};
use gateway_common::token_revocation::{classify_token_revocation, TokenRevocationCut};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use uuid::Uuid;

const MAX_CONCURRENCY: i64 = 8;
const CLAIM_LEASE_SECONDS: i64 = 15;
const DEFER_SECONDS: i64 = 5;
const RETRY_WINDOW_SECONDS: i64 = 5 * 60;
pub const SETTLEMENT_SECONDS: i64 = gateway_common::devserver_gate::ENTRY_LIFETIME_SECONDS
    + 2 * gateway_common::devserver_gate::ENTRY_CLOCK_SKEW_SECONDS;
// Entry verification accepts the whole last second of skew.
const TOKEN_SETTLEMENT_SECONDS: i64 = SETTLEMENT_SECONDS + 1;
// Identity signs 120-second leases and control tolerates 30 seconds of skew.
const ADMISSION_SETTLEMENT_SECONDS: i64 = 120 + 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevocationJob {
    Subject(Uuid),
    /// All sessions opened by this sign-in token, plus its own tunnel and
    /// devserver sessions if the same credential also carries tunnel scope.
    Token {
        subject_user_id: Uuid,
        token_id: Uuid,
        devserver_id: Option<String>,
    },
    Devserver {
        owner_user_id: Uuid,
        devserver_id: String,
    },
    Exact {
        subject_user_id: Uuid,
        owner_user_id: Uuid,
        devserver_id: String,
    },
    AccountDelete(Uuid),
}

impl RevocationJob {
    fn subject_user_id(&self) -> Uuid {
        match self {
            Self::Subject(id) | Self::AccountDelete(id) => *id,
            Self::Devserver { owner_user_id, .. } => *owner_user_id,
            Self::Token {
                subject_user_id, ..
            }
            | Self::Exact {
                subject_user_id, ..
            } => *subject_user_id,
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Subject(id) | Self::AccountDelete(id) => format!("subject:{id}"),
            Self::Token {
                subject_user_id,
                token_id,
                ..
            } => {
                format!("token:{subject_user_id}:{token_id}")
            }
            Self::Devserver {
                owner_user_id,
                devserver_id,
            } => format!("devserver:{owner_user_id}:{devserver_id}"),
            Self::Exact {
                subject_user_id,
                owner_user_id,
                devserver_id,
            } => format!("exact:{subject_user_id}:{owner_user_id}:{devserver_id}"),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Subject(_) => "subject",
            Self::Token { .. } => "token",
            Self::Devserver { .. } => "devserver",
            Self::Exact { .. } => "exact",
            Self::AccountDelete(_) => "account_delete",
        }
    }

    fn targets(&self) -> (Option<Uuid>, Option<&str>, Option<Uuid>) {
        match self {
            Self::Token {
                token_id,
                devserver_id,
                ..
            } => (None, devserver_id.as_deref(), Some(*token_id)),
            Self::Devserver {
                owner_user_id,
                devserver_id,
            }
            | Self::Exact {
                owner_user_id,
                devserver_id,
                ..
            } => (Some(*owner_user_id), Some(devserver_id), None),
            Self::Subject(_) | Self::AccountDelete(_) => (None, None, None),
        }
    }

    /// Seconds from the confirmed first cut to the next cut and to the
    /// earliest possible completion. Mixed tokens need both quiet windows.
    fn settlement_windows(&self) -> (i64, i64) {
        match self {
            Self::Token {
                devserver_id: Some(_),
                ..
            } => (TOKEN_SETTLEMENT_SECONDS, ADMISSION_SETTLEMENT_SECONDS),
            Self::Token { .. } => (TOKEN_SETTLEMENT_SECONDS, TOKEN_SETTLEMENT_SECONDS),
            _ => (SETTLEMENT_SECONDS, SETTLEMENT_SECONDS),
        }
    }
}

/// Reserve a durable job in the caller's denial transaction. Every generation
/// starts in `pending_first_cut`; no pre-commit timestamp can count toward the
/// quiet window. The worker records the first confirmed post-commit cut and
/// only then starts settlement timing.
pub async fn reserve_tx(
    tx: &mut Transaction<'_, Postgres>,
    job: &RevocationJob,
) -> sqlx::Result<()> {
    let subject = job.subject_user_id();
    // Lock `users` before `control_revocation_jobs` for every job variant so
    // `INSERT`/`UPDATE` on the outbox (whose `subject_user_id` FK acquires
    // `FOR KEY SHARE` on `users`) serializes with `complete`'s `FOR UPDATE` /
    // `DELETE` on `users` while staying compatible with `begin_user_delete`'s
    // `FOR NO KEY UPDATE`. If the subject row is already gone, `account_delete`
    // has already settled their cuts and cascaded their tokens and grants.
    let subject_exists =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR KEY SHARE")
            .bind(subject)
            .fetch_optional(&mut **tx)
            .await?;
    if subject_exists.is_none() {
        return Ok(());
    }
    match job {
        // Neither a subject nor a devserver cut covers every leg of a mixed
        // token, and an exact grant cut reaches sessions opened by other tokens.
        RevocationJob::Token { .. } => {}
        RevocationJob::Subject(_) | RevocationJob::AccountDelete(_) => {
            // Leave `devserver` rows intact: a subject cut only revokes the
            // owner's own sessions and does not evict grantees on a revoked
            // devserver.
            sqlx::query(
                "DELETE FROM control_revocation_jobs \
                 WHERE subject_user_id = $1 AND kind = 'exact'",
            )
            .bind(subject)
            .execute(&mut **tx)
            .await?;
        }
        RevocationJob::Devserver {
            owner_user_id,
            devserver_id,
        } => {
            // A devserver cut revokes every session on (owner, devserver),
            // strictly superseding per-grantee exact rows for that target
            // without touching exact rows for other devservers or owners.
            sqlx::query(
                "DELETE FROM control_revocation_jobs \
                 WHERE owner_user_id = $1 AND devserver_id = $2 AND kind = 'exact'",
            )
            .bind(*owner_user_id)
            .bind(devserver_id.as_str())
            .execute(&mut **tx)
            .await?;
        }
        RevocationJob::Exact {
            subject_user_id,
            owner_user_id,
            devserver_id,
        } => {
            let subject_key = format!("subject:{subject_user_id}");
            if extend_existing(tx, &subject_key).await? {
                return Ok(());
            }
            let devserver_key = format!("devserver:{owner_user_id}:{devserver_id}");
            if extend_existing(tx, &devserver_key).await? {
                return Ok(());
            }
        }
    }

    let (owner, devserver, token) = job.targets();
    sqlx::query(
        "INSERT INTO control_revocation_jobs \
         (job_key, kind, subject_user_id, owner_user_id, devserver_id, token_id, next_attempt_at) \
         VALUES ($1, $2, $3, $4, $5, $6, now()) \
         ON CONFLICT (job_key) DO UPDATE SET \
           token_id = EXCLUDED.token_id, devserver_id = EXCLUDED.devserver_id, \
           kind = CASE \
             WHEN control_revocation_jobs.kind = 'account_delete' OR EXCLUDED.kind = 'account_delete' \
             THEN 'account_delete' ELSE EXCLUDED.kind END, \
           phase = 'pending_first_cut', first_cut_confirmed_at = NULL, \
           settle_not_before = NULL, deadline = NULL, \
           next_attempt_at = now(), attempts = 0, \
           generation = control_revocation_jobs.generation + 1, \
           updated_at = now()",
    )
    .bind(job.key())
    .bind(job.kind())
    .bind(subject)
    .bind(owner)
    .bind(devserver)
    .bind(token)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn extend_existing(tx: &mut Transaction<'_, Postgres>, key: &str) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE control_revocation_jobs SET \
           phase = 'pending_first_cut', first_cut_confirmed_at = NULL, \
           settle_not_before = NULL, deadline = NULL, next_attempt_at = now(), \
           attempts = 0, generation = generation + 1, updated_at = now() \
         WHERE job_key = $1",
    )
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn reserve(pool: &PgPool, job: &RevocationJob) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    reserve_tx(&mut tx, job).await?;
    tx.commit().await
}

/// The caller holds the user and token locks, in that order. Take over a
/// pending give-back even on an already revoked token. A failed reservation
/// rolls the marker clear back along with any denial and audit.
pub(crate) async fn revoke_token_tx(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    token_id: Uuid,
    token_hash: &str,
    raw_scopes: Vec<Option<String>>,
) -> sqlx::Result<TokenRevocationCut> {
    sqlx::query(
        "UPDATE api_tokens SET revoked_at = COALESCE(revoked_at, now()), give_back_pending = false \
         WHERE id = $1 AND user_id = $2 AND (revoked_at IS NULL OR give_back_pending)",
    )
    .bind(token_id)
    .bind(user_id)
    .execute(&mut **tx)
    .await?;

    let scopes: Vec<String> = raw_scopes
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect();
    let cut = classify_token_revocation(token_id, &scopes, token_hash).unwrap_or_else(|_| {
        tracing::warn!(
            %token_id,
            %user_id,
            "api token hash is not a canonical digest; falling back to subject revocation"
        );
        TokenRevocationCut::Subject
    });
    let devserver = |id: &str| RevocationJob::Devserver {
        owner_user_id: user_id,
        devserver_id: id.to_owned(),
    };
    let job = match &cut {
        TokenRevocationCut::Token {
            token_id,
            devserver_id,
        } => RevocationJob::Token {
            subject_user_id: user_id,
            token_id: *token_id,
            devserver_id: devserver_id.clone(),
        },
        TokenRevocationCut::Subject => RevocationJob::Subject(user_id),
        TokenRevocationCut::Devserver { devserver_id } => devserver(devserver_id),
        TokenRevocationCut::SubjectAndDevserver { devserver_id } => {
            reserve_tx(tx, &RevocationJob::Subject(user_id)).await?;
            devserver(devserver_id)
        }
    };
    reserve_tx(tx, &job).await?;
    Ok(cut)
}

async fn recover_give_back(pool: &PgPool, user_id: Uuid, token_id: Uuid) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let user = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM users WHERE id = $1 FOR KEY SHARE SKIP LOCKED",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if user.is_none() {
        return tx.rollback().await;
    }
    let pending = sqlx::query_as::<_, (String, Vec<Option<String>>)>(
        "SELECT token_hash, scopes FROM api_tokens \
         WHERE id = $1 AND user_id = $2 AND give_back_pending FOR UPDATE SKIP LOCKED",
    )
    .bind(token_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((hash, scopes)) = pending {
        revoke_token_tx(&mut tx, user_id, token_id, &hash, scopes).await?;
    }
    tx.commit().await
}

async fn sweep_give_backs(pool: &PgPool, cursor: &mut Option<(Uuid, Uuid)>) -> sqlx::Result<()> {
    // Page over the partial index without taking out-of-order token locks.
    // Even a full batch of locked or failing rows must advance the cursor.
    let (user_id, token_id) = cursor.unzip();
    let pending = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT user_id, id FROM api_tokens WHERE give_back_pending \
         AND ($1::uuid IS NULL OR (user_id, id) > ($1, $2)) \
         ORDER BY user_id, id LIMIT $3",
    )
    .bind(user_id)
    .bind(token_id)
    .bind(MAX_CONCURRENCY)
    .fetch_all(pool)
    .await?;
    *cursor = pending.last().copied();
    for (user_id, token_id) in pending {
        if let Err(error) = recover_give_back(pool, user_id, token_id).await {
            tracing::error!(?error, %user_id, %token_id, "give-back reservation failed");
        }
    }
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
struct JobRow {
    job_key: String,
    kind: String,
    subject_user_id: Uuid,
    owner_user_id: Option<Uuid>,
    devserver_id: Option<String>,
    token_id: Option<Uuid>,
    phase: String,
    attempts: i32,
    generation: i64,
    settlement_due: bool,
    deadline_elapsed: bool,
}

impl JobRow {
    fn job(&self) -> anyhow::Result<RevocationJob> {
        match self.kind.as_str() {
            "subject" => Ok(RevocationJob::Subject(self.subject_user_id)),
            "account_delete" => Ok(RevocationJob::AccountDelete(self.subject_user_id)),
            "token" => Ok(RevocationJob::Token {
                subject_user_id: self.subject_user_id,
                token_id: self
                    .token_id
                    .ok_or_else(|| anyhow::anyhow!("token job missing token"))?,
                devserver_id: self.devserver_id.clone(),
            }),
            "devserver" => {
                let owner_user_id = self
                    .owner_user_id
                    .ok_or_else(|| anyhow::anyhow!("devserver job missing owner"))?;
                let devserver_id = self
                    .devserver_id
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("devserver job missing devserver"))?;
                anyhow::ensure!(
                    owner_user_id == self.subject_user_id,
                    "devserver job owner_user_id {owner_user_id} does not match subject_user_id {}",
                    self.subject_user_id,
                );
                Ok(RevocationJob::Devserver {
                    owner_user_id,
                    devserver_id,
                })
            }
            "exact" => Ok(RevocationJob::Exact {
                subject_user_id: self.subject_user_id,
                owner_user_id: self
                    .owner_user_id
                    .ok_or_else(|| anyhow::anyhow!("exact job missing owner"))?,
                devserver_id: self
                    .devserver_id
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("exact job missing devserver"))?,
            }),
            kind => anyhow::bail!("unknown revocation job kind {kind}"),
        }
    }
}

/// The durable revocation worker: one `process_once` pass per second that
/// claims due outbox rows and drives their cuts through `client`, until
/// `stop` turns true or its sender is dropped. The stop is read between
/// passes, so a pass in flight records the outcome of every attempt it made
/// before the loop returns; `http::serve` bounds that wait and aborts past
/// it, which leaves the claimed rows to their lease like a crash would.
pub async fn run(pool: PgPool, client: DevserverControlClient, mut stop: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut cursor = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => break,
            _ = interval.tick() => {}
        }
        if let Err(error) = sweep_give_backs(&pool, &mut cursor).await {
            tracing::error!(?error, "pending give-back sweep failed");
        }
        if let Err(error) = process_once(&pool, &client).await {
            tracing::error!(?error, "durable revocation worker tick failed");
        }
    }
    tracing::info!("durable revocation worker stopped");
}

pub async fn process_once(pool: &PgPool, client: &DevserverControlClient) -> sqlx::Result<usize> {
    let jobs = sqlx::query_as::<_, JobRow>(
        "WITH due AS ( \
           SELECT job_key FROM control_revocation_jobs \
           WHERE next_attempt_at <= now() \
           ORDER BY next_attempt_at, job_key \
           LIMIT $1 FOR UPDATE SKIP LOCKED \
         ) \
         UPDATE control_revocation_jobs j SET \
           deadline = COALESCE(deadline, now() + make_interval(secs => $3)), \
           next_attempt_at = now() + make_interval(secs => $2), updated_at = now() \
         FROM due WHERE j.job_key = due.job_key \
         RETURNING j.job_key, j.kind, j.subject_user_id, j.owner_user_id, \
                   j.devserver_id, j.token_id, j.phase, j.attempts, j.generation, \
                   (j.phase = 'settling' AND j.settle_not_before <= now()) AS settlement_due, \
                   (j.deadline <= now()) AS deadline_elapsed",
    )
    .bind(MAX_CONCURRENCY)
    .bind(CLAIM_LEASE_SECONDS as f64)
    .bind(RETRY_WINDOW_SECONDS as f64)
    .fetch_all(pool)
    .await?;
    let count = jobs.len();
    let mut tasks = tokio::task::JoinSet::new();
    for row in jobs {
        let pool = pool.clone();
        let client = client.clone();
        tasks.spawn(async move { process_job(&pool, &client, row).await });
    }
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(?error, "durable revocation job update failed"),
            Err(error) => tracing::error!(?error, "durable revocation task failed"),
        }
    }
    Ok(count)
}

fn require_confirmation(result: SessionRevocationResult) -> anyhow::Result<()> {
    anyhow::ensure!(
        result.proxies_confirmed == result.proxies_expected,
        "session revocation confirmed by {}/{} proxies",
        result.proxies_confirmed,
        result.proxies_expected,
    );
    Ok(())
}

async fn cut_devserver(
    client: &DevserverControlClient,
    owner: Uuid,
    devserver_id: &str,
) -> anyhow::Result<()> {
    let (kill, revoke) = tokio::join!(
        client.kill_tunnel(owner, devserver_id),
        client.revoke_devserver_sessions(owner, devserver_id),
    );
    kill?;
    require_confirmation(revoke?)
}

async fn attempt(client: &DevserverControlClient, job: &RevocationJob) -> anyhow::Result<()> {
    let result = match job {
        RevocationJob::Token {
            subject_user_id,
            token_id,
            devserver_id,
        } => {
            let sessions = client.revoke_token_sessions(*subject_user_id, *token_id);
            if let Some(devserver) = devserver_id {
                let (target, token) =
                    tokio::join!(cut_devserver(client, *subject_user_id, devserver), sessions);
                target?;
                token?
            } else {
                sessions.await?
            }
        }
        RevocationJob::Subject(id) | RevocationJob::AccountDelete(id) => {
            let (kill, revoke) = tokio::join!(
                client.kill_owner_tunnels(*id),
                client.revoke_subject_sessions(*id),
            );
            kill?;
            revoke?
        }
        RevocationJob::Devserver {
            owner_user_id,
            devserver_id,
        } => return cut_devserver(client, *owner_user_id, devserver_id).await,
        RevocationJob::Exact {
            subject_user_id,
            owner_user_id,
            devserver_id,
        } => {
            client
                .revoke_sessions_exact(*subject_user_id, *owner_user_id, devserver_id)
                .await?
        }
    };
    require_confirmation(result)
}

async fn process_job(
    pool: &PgPool,
    client: &DevserverControlClient,
    row: JobRow,
) -> sqlx::Result<()> {
    let job = match row.job() {
        Ok(job) => job,
        Err(error) => {
            tracing::error!(?error, key = %row.job_key, "invalid durable revocation job");
            return exhaust(pool, &row, "invalid durable job").await;
        }
    };
    match attempt(client, &job).await {
        Ok(()) if row.phase == "pending_first_cut" => {
            let (next, settle) = job.settlement_windows();
            sqlx::query(
                "UPDATE control_revocation_jobs SET phase = 'settling', \
                 first_cut_confirmed_at = now(), \
                 settle_not_before = now() + make_interval(secs => $4), \
                 next_attempt_at = now() + make_interval(secs => $3), \
                 deadline = now() + make_interval(secs => $5), \
                 attempts = 0, updated_at = now() \
                 WHERE job_key = $1 AND generation = $2",
            )
            .bind(&row.job_key)
            .bind(row.generation)
            .bind(next as f64)
            .bind(settle as f64)
            .bind((settle + RETRY_WINDOW_SECONDS) as f64)
            .execute(pool)
            .await?;
            Ok(())
        }
        Ok(()) if row.settlement_due => complete(pool, &row).await,
        Ok(()) => {
            sqlx::query(
                "UPDATE control_revocation_jobs SET next_attempt_at = settle_not_before, \
                 attempts = 0, updated_at = now() \
                 WHERE job_key = $1 AND generation = $2",
            )
            .bind(&row.job_key)
            .bind(row.generation)
            .execute(pool)
            .await?;
            Ok(())
        }
        Err(error) if row.deadline_elapsed => {
            tracing::error!(?error, key = %row.job_key, "durable revocation retry exhausted");
            exhaust(
                pool,
                &row,
                "data-plane revocation was not confirmed within five minutes",
            )
            .await
        }
        Err(error) => {
            tracing::warn!(?error, key = %row.job_key, "durable revocation attempt failed");
            let attempts = row.attempts.saturating_add(1);
            let delay = retry_delay(attempts);
            sqlx::query(
                "UPDATE control_revocation_jobs SET attempts = $2, \
                 next_attempt_at = LEAST(now() + make_interval(secs => $3), deadline), \
                 updated_at = now() WHERE job_key = $1 AND generation = $4",
            )
            .bind(&row.job_key)
            .bind(attempts)
            .bind(delay.as_secs_f64())
            .bind(row.generation)
            .execute(pool)
            .await?;
            Ok(())
        }
    }
}

async fn wake_deferred_account_delete(pool: &PgPool, owner_user_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE control_revocation_jobs \
         SET next_attempt_at = now(), updated_at = now() \
         WHERE job_key = $1 AND kind = 'account_delete' \
           AND phase = 'settling' AND settle_not_before <= now()",
    )
    .bind(format!("subject:{owner_user_id}"))
    .execute(pool)
    .await?;
    Ok(())
}

async fn complete(pool: &PgPool, row: &JobRow) -> sqlx::Result<()> {
    if row.kind == "account_delete" {
        let mut tx = pool.begin().await?;
        // Lock `users` before `control_revocation_jobs` so finalization
        // serializes cleanly with `reserve_tx(Devserver)`'s `FOR KEY SHARE` on
        // `users` without a lock-order cycle.
        let owner_exists =
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                .bind(row.subject_user_id)
                .fetch_optional(&mut *tx)
                .await?;
        if owner_exists.is_none() {
            tx.rollback().await?;
            return Ok(());
        }
        let current = sqlx::query_scalar::<_, String>(
            "SELECT job_key FROM control_revocation_jobs \
             WHERE job_key = $1 AND generation = $2 AND settle_not_before <= now() \
             FOR UPDATE",
        )
        .bind(&row.job_key)
        .bind(row.generation)
        .fetch_optional(&mut *tx)
        .await?;
        if current.is_none() {
            tx.rollback().await?;
            return Ok(());
        }
        // The user cascade must not discard a pending give-back or the
        // grantee-session coverage of a devserver or mixed-token job.
        let pending = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS( \
               SELECT 1 FROM control_revocation_jobs \
               WHERE subject_user_id = $1 AND kind IN ('devserver', 'token') \
             ) OR EXISTS( \
               SELECT 1 FROM api_tokens WHERE user_id = $1 AND give_back_pending \
             )",
        )
        .bind(row.subject_user_id)
        .fetch_one(&mut *tx)
        .await?;
        if pending {
            sqlx::query(
                "UPDATE control_revocation_jobs \
                 SET next_attempt_at = now() + make_interval(secs => $3), \
                     deadline = now() + make_interval(secs => $4), \
                     attempts = 0, updated_at = now() \
                 WHERE job_key = $1 AND generation = $2",
            )
            .bind(&row.job_key)
            .bind(row.generation)
            .bind(DEFER_SECONDS as f64)
            .bind(RETRY_WINDOW_SECONDS as f64)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(());
        }
        // Ordering only: this account-owned row is removed by the user cascade
        // and is not represented as a durable post-delete audit claim.
        sqlx::query(
            "INSERT INTO auth_audit (user_id, action, note) \
             VALUES ($1, 'account_delete_confirmed', 'data-plane settlement confirmed')",
        )
        .bind(row.subject_user_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(row.subject_user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    } else {
        let deleted = sqlx::query(
            "DELETE FROM control_revocation_jobs WHERE job_key = $1 AND generation = $2",
        )
        .bind(&row.job_key)
        .bind(row.generation)
        .execute(pool)
        .await?;
        if matches!(row.kind.as_str(), "devserver" | "token") && deleted.rows_affected() > 0 {
            wake_deferred_account_delete(pool, row.subject_user_id).await?;
        }
    }
    Ok(())
}

async fn exhaust(pool: &PgPool, row: &JobRow, note: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Lock `users` before `control_revocation_jobs` so `INSERT INTO auth_audit`
    // (whose `user_id` FK acquires `FOR KEY SHARE` on `users`) cannot deadlock
    // against `complete(account_delete)`, `admin_block_user`, or
    // `admin_revoke_user_access`.
    let subject_exists =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR KEY SHARE")
            .bind(row.subject_user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if subject_exists.is_none() {
        tx.rollback().await?;
        return Ok(());
    }
    let current = sqlx::query_scalar::<_, String>(
        "SELECT job_key FROM control_revocation_jobs \
         WHERE job_key = $1 AND generation = $2 FOR UPDATE",
    )
    .bind(&row.job_key)
    .bind(row.generation)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none() {
        tx.rollback().await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO auth_audit (user_id, action, note) \
         VALUES ($1, 'session_revoke_failed', $2)",
    )
    .bind(row.subject_user_id)
    .bind(note)
    .execute(&mut *tx)
    .await?;
    if row.kind == "account_delete" {
        // Retain the deletion intent and unblock guard across control outages.
        // A new generation fences out workers holding the exhausted claim.
        sqlx::query(
            "UPDATE control_revocation_jobs SET phase = 'pending_first_cut', \
             first_cut_confirmed_at = NULL, settle_not_before = NULL, deadline = NULL, \
             attempts = 0, next_attempt_at = now() + make_interval(secs => $3), \
             generation = generation + 1, updated_at = now() \
             WHERE job_key = $1 AND generation = $2",
        )
        .bind(&row.job_key)
        .bind(row.generation)
        .bind(retry_delay(row.attempts.saturating_add(1)).as_secs_f64())
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("DELETE FROM control_revocation_jobs WHERE job_key = $1 AND generation = $2")
            .bind(&row.job_key)
            .bind(row.generation)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if matches!(row.kind.as_str(), "devserver" | "token") {
        wake_deferred_account_delete(pool, row.subject_user_id).await?;
    }
    Ok(())
}

fn retry_delay(attempt: i32) -> Duration {
    const BACKOFF: [u64; 8] = [1, 2, 5, 10, 20, 30, 60, 60];
    Duration::from_secs(BACKOFF[(attempt as usize).saturating_sub(1).min(BACKOFF.len() - 1)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_window_covers_lifetime_and_symmetric_skew() {
        assert_eq!(SETTLEMENT_SECONDS, 40);
    }

    #[test]
    fn token_job_round_trips_with_both_quiet_windows() {
        let subject = Uuid::new_v4();
        let token = Uuid::new_v4();
        for (devserver, windows) in [(None, (41, 41)), (Some("a".repeat(64)), (41, 150))] {
            let job = RevocationJob::Token {
                subject_user_id: subject,
                token_id: token,
                devserver_id: devserver.clone(),
            };
            assert_eq!(job.key(), format!("token:{subject}:{token}"));
            assert_eq!(job.subject_user_id(), subject);
            assert_eq!(job.kind(), "token");
            assert_eq!(job.targets(), (None, devserver.as_deref(), Some(token)));
            assert_eq!(job.settlement_windows(), windows);
            let mut row = JobRow {
                kind: job.kind().into(),
                job_key: job.key(),
                token_id: Some(token),
                ..devserver_job_row(subject, None, devserver)
            };
            assert_eq!(row.job().unwrap(), job);
            row.token_id = None;
            assert!(row.job().is_err());
        }
    }

    #[tokio::test]
    async fn token_attempt_requires_every_matching_cut() {
        use std::sync::{Arc, Mutex};

        use axum::body::Bytes;
        use axum::http::{StatusCode, Uri};
        use axum::response::IntoResponse;
        use axum::{Json, Router};
        use serde_json::{json, Value};

        let subject = Uuid::new_v4();
        let token = Uuid::new_v4();
        let devserver = "c".repeat(64);
        let session_cut = json!({"scope":"token","subject_user_id":subject,"token_id":token});
        let device_cut =
            json!({"scope":"devserver","owner_user_id":subject,"devserver_id":devserver});
        let kill = json!(format!("/admin/v1/tunnels/{subject}/{devserver}/kill"));

        for (mixed, fail) in [
            (false, ""),
            (true, "token"),
            (true, "devserver"),
            (true, "kill"),
            (true, ""),
        ] {
            let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
            let log = calls.clone();
            let control = Router::new().fallback(move |uri: Uri, bytes: Bytes| {
                let log = log.clone();
                async move {
                    if uri.path() != "/admin/v1/sessions/revoke" {
                        log.lock().unwrap().push(json!(uri.path()));
                        return if fail == "kill" {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::NOT_FOUND
                        }
                        .into_response();
                    }
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let confirmed = if body["scope"] == fail { 1 } else { 2 };
                    log.lock().unwrap().push(body);
                    Json(json!({"revoked":0,"proxies_confirmed":confirmed,"proxies_expected":2}))
                        .into_response()
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
            let client =
                DevserverControlClient::new(url.parse().unwrap(), "test-control".into()).unwrap();
            let job = RevocationJob::Token {
                subject_user_id: subject,
                token_id: token,
                devserver_id: mixed.then(|| devserver.clone()),
            };
            let outcome = attempt(&client, &job).await;
            server.abort();
            let _ = server.await;
            assert_eq!(outcome.is_ok(), fail.is_empty(), "{fail}: {outcome:?}");
            let calls = calls.lock().unwrap();
            assert!(calls.contains(&session_cut));
            assert_eq!(calls.len(), if mixed { 3 } else { 1 });
            if mixed {
                assert!(calls.contains(&device_cut));
                assert!(calls.contains(&kill));
            }
        }
    }

    #[test]
    fn devserver_job_metadata_and_key() {
        let owner = Uuid::new_v4();
        let devserver_id = "a".repeat(64);
        let job = RevocationJob::Devserver {
            owner_user_id: owner,
            devserver_id: devserver_id.clone(),
        };
        assert_eq!(job.subject_user_id(), owner);
        assert_eq!(job.key(), format!("devserver:{owner}:{devserver_id}"));
        assert_eq!(job.kind(), "devserver");
        assert_eq!(
            job.targets(),
            (Some(owner), Some(devserver_id.as_str()), None)
        );
    }

    fn devserver_job_row(
        subject_user_id: Uuid,
        owner_user_id: Option<Uuid>,
        devserver_id: Option<String>,
    ) -> JobRow {
        let key_owner = owner_user_id.unwrap_or(subject_user_id);
        let key_devserver = devserver_id.as_deref().unwrap_or("");
        JobRow {
            job_key: format!("devserver:{key_owner}:{key_devserver}"),
            kind: "devserver".to_string(),
            subject_user_id,
            owner_user_id,
            devserver_id,
            token_id: None,
            phase: "pending_first_cut".to_string(),
            attempts: 0,
            generation: 0,
            settlement_due: false,
            deadline_elapsed: false,
        }
    }

    #[test]
    fn job_row_decodes_devserver_and_rejects_malformed_rows() {
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let devserver_id = "b".repeat(64);

        let valid = devserver_job_row(owner, Some(owner), Some(devserver_id.clone()));
        assert_eq!(
            valid.job().expect("valid devserver row decodes"),
            RevocationJob::Devserver {
                owner_user_id: owner,
                devserver_id: devserver_id.clone(),
            }
        );

        let missing_owner = devserver_job_row(owner, None, Some(devserver_id.clone()));
        assert!(missing_owner.job().is_err());

        let missing_devserver = devserver_job_row(owner, Some(owner), None);
        assert!(missing_devserver.job().is_err());

        let mismatched_owner = devserver_job_row(owner, Some(other), Some(devserver_id));
        assert!(mismatched_owner.job().is_err());
    }
}
