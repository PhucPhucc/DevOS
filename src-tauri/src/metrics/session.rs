use std::{collections::VecDeque, sync::Mutex, time::Duration};

use futures_lite::future::race;
use serde::Serialize;
use tokio::{
    sync::{Notify, watch},
    time::{Instant, sleep_until, timeout},
};

use super::{COALESCE_FOR, COMMAND_DEADLINE, Metrics, SystemSnapshot};

const HISTORY_LIMIT: usize = 60;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorSample {
    sequence: u64,
    snapshot: Option<SystemSnapshot>,
}

#[derive(Default)]
struct SessionState {
    revision: u64,
    generation: u64,
    sequence: u64,
    interval: Option<Duration>,
    due: Option<Instant>,
    started: Option<Instant>,
    sampling_generation: Option<u64>,
    history: VecDeque<MonitorSample>,
}

impl SessionState {
    fn samples_after(&self, sequence: Option<u64>) -> Vec<MonitorSample> {
        self.history
            .iter()
            .skip_while(|sample| sequence.is_some_and(|cursor| sample.sequence <= cursor))
            .cloned()
            .collect()
    }
}

pub(crate) struct SystemMonitorSession {
    state: Mutex<SessionState>,
    changed: Notify,
    completed: watch::Sender<()>,
}

impl Default for SystemMonitorSession {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changed: Notify::new(),
            completed: watch::Sender::new(()),
        }
    }
}

impl SystemMonitorSession {
    pub(crate) fn reserve_configuration(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.revision += 1;
        state.revision
    }

    pub(crate) fn configure(&self, metrics: &Metrics, revision: u64, interval: Duration) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.revision != revision {
            return false;
        }
        state.interval = Some(interval);
        state.due = Some(
            state
                .started
                .map_or_else(Instant::now, |start| start + interval),
        );
        metrics.set_background(true);
        self.changed.notify_one();
        true
    }

    pub(crate) fn stop(&self, metrics: &Metrics) {
        let mut state = self.state.lock().unwrap();
        state.revision += 1;
        state.generation += 1;
        state.interval = None;
        state.due = None;
        state.started = None;
        state.history.clear();
        metrics.set_background(false);
        self.changed.notify_one();
        self.completed.send_replace(());
    }

    pub(crate) fn invalidate_coalesce(&self) {
        self.state.lock().unwrap().started = None;
    }

    pub(crate) async fn read(
        &self,
        refresh: bool,
        after_sequence: Option<u64>,
    ) -> Option<Vec<MonitorSample>> {
        let (generation, mut changes) = {
            let mut state = self.state.lock().unwrap();
            state.interval?;
            if !refresh && !state.history.is_empty() {
                return Some(state.samples_after(after_sequence));
            }
            if refresh && state.sampling_generation != Some(state.generation) {
                let now = Instant::now();
                if state
                    .started
                    .is_some_and(|started| now < started + COALESCE_FOR)
                {
                    return Some(state.samples_after(after_sequence));
                }
                state.due = Some(now);
                self.changed.notify_one();
            }
            (state.generation, self.completed.subscribe())
        };
        // The worker owns dispatch. Concurrent manual requests await the same completion.
        // Return the latest buffer on timeout so it can still report a stale reading.
        let _ = timeout(COMMAND_DEADLINE, changes.changed()).await;
        let state = self.state.lock().unwrap();
        (state.generation == generation).then(|| state.samples_after(after_sequence))
    }

    pub(crate) async fn run(&self, metrics: Metrics) {
        loop {
            let due = self.state.lock().unwrap().due;
            let Some(due) = due else {
                self.changed.notified().await;
                continue;
            };
            race(sleep_until(due), self.changed.notified()).await;
            let now = Instant::now();
            let Some(generation) = self.claim(now) else {
                continue;
            };
            let snapshot = metrics.observed_snapshot(now.into_std()).await.ok();
            self.finish(generation, snapshot);
        }
    }

    fn claim(&self, now: Instant) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        if state.due? > now {
            return None;
        }
        state.sampling_generation = Some(state.generation);
        state.started = Some(now);
        state.due = Some(now + state.interval?);
        Some(state.generation)
    }

    fn finish(&self, generation: u64, snapshot: Option<SystemSnapshot>) {
        let mut state = self.state.lock().unwrap();
        state.sampling_generation = None;
        if state.generation == generation {
            state.sequence += 1;
            let sequence = state.sequence;
            if state.history.len() == HISTORY_LIMIT {
                state.history.pop_front();
            }
            state
                .history
                .push_back(MonitorSample { sequence, snapshot });
            self.completed.send_replace(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scheduler_uses_the_configured_interval_and_bounds_its_history() {
        let session = SystemMonitorSession::default();
        let metrics = Metrics::default();
        let interval = Duration::from_secs(1);
        assert!(session.configure(&metrics, session.reserve_configuration(), interval));
        let now = Instant::now();
        for tick in 0..65 {
            let due = now + interval * tick;
            let generation = session.claim(due).unwrap();
            session.finish(generation, None);
            assert!(session.claim(due + Duration::from_millis(999)).is_none());
        }
        let state = session.state.lock().unwrap();
        assert_eq!(state.history.len(), 60);
        assert_eq!(state.history.front().unwrap().sequence, 6);
        assert_eq!(state.history.back().unwrap().sequence, 65);
        assert_eq!(state.samples_after(Some(62)).len(), 3);
        assert!(state.samples_after(Some(65)).is_empty());
    }

    #[test]
    fn stop_invalidates_pending_configuration_and_discards_in_flight_history() {
        let session = SystemMonitorSession::default();
        let metrics = Metrics::default();
        let interval = Duration::from_secs(2);
        assert!(session.configure(&metrics, session.reserve_configuration(), interval));
        let generation = session.claim(Instant::now()).unwrap();
        let pending = session.reserve_configuration();
        metrics.mark_unmapped();
        assert!(metrics.background.load(std::sync::atomic::Ordering::SeqCst));
        session.stop(&metrics);
        assert!(!metrics.background.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!session.configure(&metrics, pending, interval));
        session.finish(generation, None);
        assert!(session.state.lock().unwrap().history.is_empty());
        assert!(session.claim(Instant::now()).is_none());
    }
}
