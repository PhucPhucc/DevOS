use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::Mutex as StdMutex,
    task::Poll,
    time::Duration,
};

use tokio::sync::{Notify, watch};

pub const OBSERVER_LEASE_DURATION: Duration = Duration::from_secs(8);

pub struct ObserverLease {
    pub(super) state: StdMutex<ObserverLeaseState>,
    notify: Notify,
}

pub(super) struct ObserverLeaseState {
    last_observed_at: Option<tokio::time::Instant>,
    lease_duration: Duration,
}

impl Default for ObserverLease {
    fn default() -> Self {
        Self::new(OBSERVER_LEASE_DURATION)
    }
}

impl ObserverLease {
    pub fn new(lease_duration: Duration) -> Self {
        Self {
            state: StdMutex::new(ObserverLeaseState {
                last_observed_at: None,
                lease_duration,
            }),
            notify: Notify::new(),
        }
    }

    pub fn refresh(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.last_observed_at = Some(tokio::time::Instant::now());
        }
        self.notify.notify_waiters();
    }

    pub fn is_observed_now(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(last) = state.last_observed_at else {
            return false;
        };
        tokio::time::Instant::now().saturating_duration_since(last) <= state.lease_duration
    }

    #[cfg(test)]
    pub fn set_lease_duration_for_test(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lease_duration = duration;
    }

    pub async fn wait_until_observed_or_cancelled(
        &self,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        loop {
            let notified = self.notify.notified();
            if *cancel_rx.borrow() {
                return false;
            }
            if self.is_observed_now() {
                return true;
            }
            if race_with_cancel(notified, cancel_rx).await.is_none() {
                return false;
            }
        }
    }
}

pub(crate) async fn race_with_cancel<T, F: Future<Output = T>>(
    fut: F,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<T> {
    if *cancel_rx.borrow() {
        return None;
    }
    let mut fut = pin!(fut);
    let mut cancelled = pin!(cancel_rx.wait_for(|&flag| flag));
    poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        if let Poll::Ready(output) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn observer_lease_refreshes_expires_wakes_and_cancels() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let lease = Arc::new(ObserverLease::default());
            assert!(!lease.is_observed_now());
            lease.set_lease_duration_for_test(Duration::from_millis(30));

            let (cancel_tx, mut cancel_rx) = watch::channel(false);
            let lease_waker = Arc::clone(&lease);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                lease_waker.refresh();
            });
            assert!(lease.wait_until_observed_or_cancelled(&mut cancel_rx).await);
            assert!(lease.is_observed_now());

            tokio::time::sleep(Duration::from_millis(45)).await;
            assert!(!lease.is_observed_now());

            let _ = cancel_tx.send(true);
            assert!(!lease.wait_until_observed_or_cancelled(&mut cancel_rx).await);
            assert!(
                race_with_cancel(std::future::pending::<()>(), &mut cancel_rx)
                    .await
                    .is_none()
            );
        });
    }
}
