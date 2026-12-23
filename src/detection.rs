//! Process-wide concurrency gate for live-room detection.
//!
//! One gate is shared by every platform and by periodic, manual and remote checks.
//! Only the platform metadata/stream resolution is gated; FFmpeg recording sessions
//! never hold a permit. The limit can be changed while the service is running.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

#[derive(Debug)]
pub struct DetectionGate {
    limit: AtomicUsize,
    in_flight: AtomicUsize,
    notify: Notify,
}

#[derive(Debug)]
pub struct DetectionPermit {
    gate: Arc<DetectionGate>,
}

impl DetectionGate {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit.max(1)),
            in_flight: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }

    /// Update the limit for subsequent acquisitions. Already-running detections
    /// are allowed to finish; no new detection starts while at or above the new limit.
    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit.max(1), Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::SeqCst)
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub async fn acquire(self: &Arc<Self>) -> DetectionPermit {
        loop {
            // Register interest before checking capacity so a release between the
            // check and await cannot be lost.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let limit = self.limit.load(Ordering::SeqCst).max(1);
            let mut current = self.in_flight.load(Ordering::SeqCst);
            while current < limit {
                match self.in_flight.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return DetectionPermit { gate: self.clone() },
                    Err(actual) => current = actual,
                }
            }
            notified.await;
        }
    }
}

impl Drop for DetectionPermit {
    fn drop(&mut self) {
        self.gate.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.gate.notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn permit_is_released_on_drop_and_wakes_a_queued_detection() {
        let gate = DetectionGate::new(2);
        let first = gate.acquire().await;
        let second = gate.acquire().await;
        assert_eq!(gate.in_flight(), 2);

        let waiter_gate = gate.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let _permit = waiter_gate.acquire().await;
            let _ = tx.send(waiter_gate.in_flight());
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "third detection must wait while both permits are in use");

        drop(first);
        assert_eq!(gate.in_flight(), 1);
        let observed = tokio::time::timeout(Duration::from_secs(1), &mut rx)
            .await
            .expect("released permit must wake the waiter")
            .unwrap();
        assert_eq!(observed, 2);
        waiter.await.unwrap();
        drop(second);
        assert_eq!(gate.in_flight(), 0);
    }

    #[tokio::test]
    async fn runtime_limit_changes_apply_to_new_acquisitions() {
        let gate = DetectionGate::new(1);
        let first = gate.acquire().await;
        let waiter_gate = gate.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let permit = waiter_gate.acquire().await;
            let _ = tx.send(waiter_gate.in_flight());
            permit
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        gate.set_limit(2);
        let observed = tokio::time::timeout(Duration::from_secs(1), &mut rx)
            .await
            .expect("raising the limit must wake a queued detection")
            .unwrap();
        assert_eq!(observed, 2);
        let second = waiter.await.unwrap();

        // Lowering below the number already running never revokes those permits,
        // but it blocks every new acquisition until in-flight drops below the new limit.
        gate.set_limit(1);
        assert_eq!(gate.limit(), 1);
        let third_gate = gate.clone();
        let (tx3, mut rx3) = tokio::sync::oneshot::channel();
        let third = tokio::spawn(async move {
            let permit = third_gate.acquire().await;
            let _ = tx3.send(third_gate.in_flight());
            permit
        });
        tokio::task::yield_now().await;
        assert!(rx3.try_recv().is_err());
        drop(first);
        tokio::task::yield_now().await;
        assert!(rx3.try_recv().is_err(), "one remaining detection still occupies the lowered limit");
        drop(second);
        let observed = tokio::time::timeout(Duration::from_secs(1), &mut rx3)
            .await
            .expect("dropping below the lowered limit must wake the waiter")
            .unwrap();
        assert_eq!(observed, 1);
        drop(third.await.unwrap());
        assert_eq!(gate.in_flight(), 0);
    }
}
