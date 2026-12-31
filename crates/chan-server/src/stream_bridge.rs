//! Stream responses on the tenant's transfer lane. Reader backpressure
//! occupies a slot up to the stall bound, leaving Tokio's blocking pool
//! available for unrelated filesystem jobs.

use axum::body::{Body, Bytes};
use futures::{stream, Stream, StreamExt};
use tokio::sync::mpsc;

use crate::bulk_transfer::{BulkCancel, BulkFull, BulkJob, BulkOutcome, BulkTransferTenant};

/// Frames a bridge producer may queue ahead of its reader. Small on purpose:
/// the channel is backpressure, not a buffer. The stall bound counts from the
/// moment a send blocks on a full channel, so a producer that computes for a
/// long time before its first frame holds its thread for that compute time
/// plus the bound when its reader has stopped.
pub(crate) const BRIDGE_CAPACITY: usize = 8;

/// A blocking producer bridged onto a response body through a bounded
/// channel, with the transfer stall bound on every send.
///
/// Dropping the body cancels the job, even while it is queued.
pub(crate) struct StreamBridge<T> {
    rx: mpsc::Receiver<T>,
    job: BulkJob<()>,
}

/// The producer's end of a [`StreamBridge`].
pub(crate) struct BridgeSender<T> {
    tx: mpsc::Sender<T>,
    signal: BulkCancel,
}

impl<T> BridgeSender<T> {
    /// Check between sends so a disconnected reader stops a long walk even
    /// when the producer has no new frame to send.
    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed() || self.signal.is_cancelled()
    }

    /// Queue a frame, waiting for room within the bound. `false` once the
    /// reader is gone or the bound elapsed; the producer stops at the first
    /// `false`, and after a stall every later send refuses at once.
    pub(crate) fn send(&self, frame: T) -> bool {
        self.signal.send(&self.tx, frame).is_ok()
    }
}

impl<T: Send + 'static> StreamBridge<T> {
    /// Admit the producer before committing a response status.
    pub(crate) fn spawn(
        lane: &BulkTransferTenant,
        produce: impl FnOnce(&BridgeSender<T>) + Send + 'static,
    ) -> Result<Self, BulkFull> {
        let (tx, rx) = mpsc::channel(BRIDGE_CAPACITY);
        let job = lane.submit(move |signal| {
            produce(&BridgeSender {
                tx,
                signal: signal.clone(),
            });
        })?;
        Ok(Self { rx, job })
    }

    /// The first frame, which decides the response status. `None` when the
    /// producer returned without one.
    pub(crate) async fn first(&mut self) -> Option<T> {
        self.rx.recv().await
    }

    /// The body: `first`, then every later frame through `render`. When the
    /// bound stopped the producer, the body ends with an error instead of an
    /// end of stream, so a client that resumes reading cannot take the frames
    /// it got for a complete response.
    pub(crate) fn into_body(
        self,
        first: Bytes,
        render: impl FnMut(T) -> Bytes + Send + 'static,
    ) -> Body {
        Body::from_stream(self.into_stream(first, render))
    }

    /// The bytes [`Self::into_body`] sends, as a stream, for a route that
    /// encodes them on the way.
    pub(crate) fn into_stream(
        self,
        first: Bytes,
        mut render: impl FnMut(T) -> Bytes + Send + 'static,
    ) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
        let rest = self.frames().map(move |frame| frame.map(&mut render));
        stream::once(async move { Ok::<Bytes, std::io::Error>(first) }).chain(rest)
    }

    /// Every frame the producer queues, then the stall error when the bound
    /// stopped it. Fused: a poll past the end answers the end again, where
    /// the unfold alone panics. A layer over the body may ask once more
    /// after the end, as the graph route's compression does.
    fn frames(self) -> impl Stream<Item = Result<T, std::io::Error>> + Send {
        let Self { rx, job } = self;
        let frames = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|frame| (Ok(frame), rx))
        });
        // Only the job knows whether EOF means success. Its slot is
        // released independently of the reader polling for this outcome.
        let end = stream::once(job.outcome()).filter_map(|outcome| async move {
            let error = match outcome {
                BulkOutcome::Done(()) => return None,
                BulkOutcome::Stalled => std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "stream stalled without channel progress",
                ),
                BulkOutcome::Cancelled | BulkOutcome::ClientCancelled => {
                    std::io::Error::other("stream producer cancelled")
                }
            };
            Some(Err(error))
        });
        frames.chain(end).fuse()
    }
}

impl StreamBridge<std::io::Result<Bytes>> {
    /// The body of a raw byte stream, which has no leading frame to decide
    /// its status with: every chunk as produced, a read error as the item
    /// that ends it, and the stall error when the bound stopped the producer.
    pub(crate) fn into_raw_body(self) -> Body {
        Body::from_stream(self.frames().map(|frame| frame.and_then(|chunk| chunk)))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::future::Future;
    use std::time::Duration;

    #[tokio::test]
    async fn a_full_lane_refuses_a_response_before_starting_its_producer() {
        let (_lane, tenant) = crate::bulk_transfer::test_support::isolated_tenant();
        let (_releases, _held) = crate::bulk_transfer::test_support::saturate_admission(&tenant);
        let result = super::StreamBridge::<()>::spawn(&tenant, |_| panic!("producer ran"));
        assert!(matches!(result, Err(crate::bulk_transfer::BulkFull)));
    }

    #[test]
    fn an_unread_response_leaves_the_blocking_pool_free() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_lane, tenant) = crate::bulk_transfer::test_support::isolated_tenant();
            let (filled, waiting) = tokio::sync::oneshot::channel();
            let bridge = super::StreamBridge::spawn(&tenant, move |frames| {
                for _ in 0..super::BRIDGE_CAPACITY {
                    assert!(frames.send(()));
                }
                filled.send(()).unwrap();
                assert!(!frames.send(()));
            })
            .unwrap();
            waiting.await.unwrap();
            let ping =
                tokio::time::timeout(Duration::from_secs(2), tokio::task::spawn_blocking(|| ()))
                    .await;
            drop(bridge);
            assert!(
                matches!(ping, Ok(Ok(()))),
                "reader held the only blocking thread"
            );
        });
    }

    /// Hold the response unread until its private lane is free. Short
    /// responses fit in the channel, longer ones must reach the stall bound
    /// and report the failure when drained.
    pub(crate) fn drain_after_release<F, Fut>(
        lane: &crate::bulk_transfer::BulkTransferTenant,
        respond: F,
    ) -> Result<axum::body::Bytes, axum::Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = axum::response::Response>,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                crate::bulk_transfer::test_support::drain_after_release(lane, respond().await).await
            })
    }
}
