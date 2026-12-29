//! The asynchronous operations this host has answered `202` and not finished (ADR-0166 decision 1). The stop waits for
//! them, so that accepted work either runs or is settled as failed.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Default)]
struct Counts {
    waiting: usize,
    running: usize,
    /// Set once by the stop: nothing starts after it.
    closed: bool,
}

/// The node's accepted operations. Every change goes through the watch's own lock, so a start and the closing are
/// ordered: an operation either starts before the closing or never.
pub(crate) struct AcceptedOps(watch::Sender<Counts>);

impl AcceptedOps {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(watch::Sender::new(Counts::default())))
    }

    /// Count an operation that is about to be created; `None` once the stop has closed the door, and no `202` may be
    /// sent then.
    pub(crate) fn accept(self: &Arc<Self>) -> Option<Accepted> {
        let open = self.0.send_if_modified(|c| {
            c.waiting += usize::from(!c.closed);
            !c.closed
        });
        open.then(|| Accepted { ops: self.clone(), started: AtomicBool::new(false) })
    }

    /// Wait until every accepted operation has ended. `quiet` resolves once no request can make another one. At
    /// `start_until`, or when `second` resolves, the ones that have not started are closed out; the wait then goes on
    /// until those are settled and the running ones have ended. Returns how many were closed out.
    pub(crate) async fn drain(
        &self,
        start_until: Instant,
        second: impl Future<Output = ()>,
        quiet: impl Future<Output = ()>,
    ) -> usize {
        let mut counts = self.0.subscribe();
        tokio::select! {
            biased;
            () = async {
                quiet.await;
                let _ = counts.wait_for(|c| c.waiting + c.running == 0).await;
            } => {}
            () = second => {}
            () = tokio::time::sleep_until(start_until) => {}
        }
        let mut unstarted = 0;
        self.0.send_modify(|c| {
            c.closed = true;
            unstarted = c.waiting;
        });
        // The sender lives in `self`, so the wait cannot fail.
        let _ = counts.wait_for(|c| c.waiting + c.running == 0).await;
        unstarted
    }
}

/// One accepted operation, counted until its last holder drops it.
pub(crate) struct Accepted {
    ops: Arc<AcceptedOps>,
    started: AtomicBool,
}

impl Accepted {
    /// Move from waiting to running, or answer `false`: the stop came first and the operation must not run. Called
    /// on the thread that runs the verb, so nothing lies between this check and the run.
    pub(crate) fn start(&self) -> bool {
        let started = self.ops.0.send_if_modified(|c| {
            if c.closed {
                return false;
            }
            c.waiting -= 1;
            c.running += 1;
            true
        });
        self.started.store(started, Ordering::SeqCst);
        started
    }

    /// Resolves once the stop has closed out the operations that have not started.
    pub(crate) async fn closed(&self) {
        let _ = self.ops.0.subscribe().wait_for(|c| c.closed).await;
    }
}

impl Drop for Accepted {
    fn drop(&mut self) {
        let started = *self.started.get_mut();
        self.ops.0.send_modify(|c| if started { c.running -= 1 } else { c.waiting -= 1 });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::future::{pending, ready};
    use std::time::Duration;

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(50)
    }
    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    #[tokio::test]
    async fn with_nothing_accepted_the_stop_does_not_wait_and_the_door_is_closed() {
        let ops = AcceptedOps::new();
        assert_eq!(ops.drain(far(), pending(), ready(())).await, 0);
        assert!(ops.accept().is_none(), "no 202 after the stop has finished waiting");
    }

    #[tokio::test]
    async fn an_operation_that_starts_and_ends_in_time_is_waited_for_and_not_counted() {
        let ops = AcceptedOps::new();
        let op = ops.accept().unwrap();
        let drain = tokio::spawn({
            let ops = ops.clone();
            async move { ops.drain(far(), pending(), ready(())).await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!drain.is_finished(), "the stop waits for an operation that has not started");
        assert!(op.start(), "it may still start after the signal");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!drain.is_finished(), "and then for its end");
        drop(op);
        assert_eq!(drain.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn while_a_request_can_still_start_one_the_door_stays_open() {
        let ops = AcceptedOps::new();
        let (requests_done, requests) = tokio::sync::oneshot::channel::<()>();
        let drain = tokio::spawn({
            let ops = ops.clone();
            async move {
                ops.drain(far(), pending(), async {
                    let _ = requests.await;
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let op = ops.accept().expect("a request in progress may still be answered 202");
        drop(requests_done);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!drain.is_finished(), "its operation is waited for");
        assert!(op.start());
        drop(op);
        assert_eq!(drain.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn past_the_starting_time_nothing_starts_and_the_running_one_is_waited_for() {
        let ops = AcceptedOps::new();
        let (running, waiting) = (ops.accept().unwrap(), ops.accept().unwrap());
        assert!(running.start());
        let drain = tokio::spawn({
            let ops = ops.clone();
            async move { ops.drain(soon(), pending(), pending()).await }
        });
        waiting.closed().await;
        assert!(!waiting.start(), "a run that reaches its check after the closing does not begin");
        assert!(ops.accept().is_none());
        drop(waiting);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!drain.is_finished(), "the running operation completes first");
        drop(running);
        assert_eq!(drain.await.unwrap(), 1, "only the one that did not start is counted");
    }

    #[tokio::test]
    async fn a_second_signal_closes_out_the_waiting_ones_at_once() {
        let ops = AcceptedOps::new();
        let op = ops.accept().unwrap();
        let drain = tokio::spawn({
            let ops = ops.clone();
            async move { ops.drain(far(), ready(()), pending()).await }
        });
        tokio::time::timeout(Duration::from_secs(5), op.closed()).await.expect("closed at the second signal");
        drop(op);
        assert_eq!(drain.await.unwrap(), 1);
    }
}
