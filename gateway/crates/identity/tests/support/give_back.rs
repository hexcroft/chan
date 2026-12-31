use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

pub async fn give_back_pending(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT give_back_pending FROM api_tokens WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the token row is kept")
}

/// The handler carries its subscriber into each detached cut with
/// `with_current_subscriber`. Its last drop therefore follows both the
/// request and every cut, even when the cut has not yet been polled.
/// Drop the `TraceLayer` response inside `request`. Its body holds a span
/// that keeps the subscriber alive and prevents completion.
pub async fn with_cuts_settled<F: std::future::Future>(request: F) -> F::Output {
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    struct Finished(Option<tokio::sync::oneshot::Sender<()>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Finished {}

    impl Drop for Finished {
        fn drop(&mut self) {
            if let Some(finished) = self.0.take() {
                let _ = finished.send(());
            }
        }
    }

    let (finished, completion) = tokio::sync::oneshot::channel();
    let subscriber = tracing_subscriber::registry().with(Finished(Some(finished)));
    let response = request.with_subscriber(subscriber).await;
    tokio::time::timeout(Duration::from_secs(10), completion)
        .await
        .expect("the request and its detached cuts finish")
        .expect("the last subscriber drop signals completion");
    response
}
