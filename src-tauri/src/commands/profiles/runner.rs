use std::sync::{Arc, Mutex};

use serde::Serialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::repositories::profiles::{Id, Profile, Step};

use super::super::ErrorCode;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum RunState {
    Running,
    Cancelling,
    Succeeded,
    Failed,
    Unconfirmed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum StepState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unconfirmed,
    Skipped,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Reason {
    Cancelled,
    PriorStepFailed,
    PriorStepUnconfirmed,
    LaunchUnconfirmed,
    #[cfg(any(target_os = "linux", test))]
    JobUnconfirmed,
    #[cfg(target_os = "linux")]
    JobFailed,
    #[serde(untagged)]
    Error(ErrorCode),
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunSummary {
    pub(crate) run_id: Id,
    profile_id: Id,
    state: RunState,
}

impl RunSummary {
    pub(crate) fn active(&self) -> bool {
        matches!(self.state, RunState::Running | RunState::Cancelling)
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::commands) struct Run {
    #[serde(flatten)]
    pub(super) summary: RunSummary,
    profile_name: String,
    revision: i64,
    started_at: String,
    ended_at: Option<String>,
    cancel_requested_at: Option<String>,
    steps: Vec<StepResult>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StepResult {
    #[serde(flatten)]
    step: Step,
    target: String,
    state: StepState,
    started_at: Option<String>,
    ended_at: Option<String>,
    reason: Option<Reason>,
    service_run_id: Option<String>,
    queued: Option<Queued>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Queued {
    #[cfg(any(target_os = "linux", test))]
    Yes,
    #[cfg(target_os = "linux")]
    Unknown,
}

pub(super) enum Outcome {
    Success(Option<String>),
    Failure(Reason),
    Unconfirmed {
        reason: Reason,
        service_run_id: Option<String>,
        queued: Option<Queued>,
    },
}

pub(crate) struct ProfileRunner {
    state: Mutex<State>,
    pub(super) session: Uuid,
    changed: Notify,
    pub(super) edits: tokio::sync::Mutex<()>,
    pub(super) previews: tokio::sync::Semaphore,
}

#[derive(Default)]
struct State {
    closing: bool,
    confirming: Option<Id>,
    latest: Option<Run>,
}

impl ProfileRunner {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::default(),
            changed: Notify::new(),
            edits: tokio::sync::Mutex::new(()),
            previews: tokio::sync::Semaphore::new(1),
            session: Uuid::new_v4(),
        }
    }

    pub(super) fn reserve(self: &Arc<Self>, id: Id) -> Option<Reservation> {
        let mut state = self.state.lock().unwrap();
        if state.closing || state.confirming.is_some() || state.active() {
            return None;
        }
        state.confirming = Some(id);
        Some(Reservation {
            runner: self.clone(),
            id,
        })
    }

    pub(super) fn edit_allowed(&self, profile: Option<Id>) -> bool {
        let state = self.state.lock().unwrap();
        !state.closing
            && profile.is_none_or(|profile| {
                state.confirming != Some(profile)
                    && !state.latest.as_ref().is_some_and(|run| {
                        run.summary.profile_id == profile && run.summary.active()
                    })
            })
    }

    pub(crate) fn latest(&self) -> Option<RunSummary> {
        self.state
            .lock()
            .unwrap()
            .latest
            .as_ref()
            .map(|run| run.summary.clone())
    }

    pub(super) fn snapshot(&self, id: Id) -> Option<Run> {
        self.state
            .lock()
            .unwrap()
            .latest
            .as_ref()
            .filter(|run| run.summary.run_id == id)
            .cloned()
    }

    pub(super) fn cancel(&self, id: Id) -> Option<Run> {
        let mut state = self.state.lock().unwrap();
        let run = state
            .latest
            .as_mut()
            .filter(|run| run.summary.run_id == id)?;
        if run.summary.state == RunState::Running {
            run.summary.state = RunState::Cancelling;
            run.cancel_requested_at = Some(now());
            self.changed.notify_waiters();
        }
        Some(run.clone())
    }

    pub(crate) fn pause_for_close(&self) -> Option<Id> {
        let mut state = self.state.lock().unwrap();
        state.closing = true;
        state
            .latest
            .as_ref()
            .filter(|run| run.summary.active())
            .map(|run| run.summary.run_id)
    }

    pub(crate) fn cancel_for_close(&self, id: Id) {
        self.cancel(id);
    }

    pub(crate) fn reopen(&self) {
        self.state.lock().unwrap().closing = false;
        self.changed.notify_waiters();
    }

    pub(crate) async fn wait_idle(&self) {
        loop {
            let wake = self.changed.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            if !self.state.lock().unwrap().active() {
                return;
            }
            wake.await;
        }
    }

    pub(super) async fn drive<T, Fut: Future<Output = Outcome>>(
        &self,
        id: Id,
        steps: Vec<T>,
        mut execute: impl FnMut(T) -> Fut,
    ) {
        for (position, step) in steps.into_iter().enumerate() {
            if !self.claim(id, position).await {
                return;
            }
            let outcome = execute(step).await;
            if self.record(id, position, outcome) {
                return;
            }
        }
    }

    async fn claim(&self, id: Id, position: usize) -> bool {
        loop {
            let wake = self.changed.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                let closing = state.closing;
                let run = state
                    .latest
                    .as_mut()
                    .filter(|run| run.summary.run_id == id)
                    .expect("active profile run");
                if run.summary.state == RunState::Cancelling {
                    run.finish(RunState::Cancelled, Reason::Cancelled);
                    self.changed.notify_waiters();
                    return false;
                }
                if !closing {
                    run.steps[position].state = StepState::Running;
                    run.steps[position].started_at = Some(now());
                    return true;
                }
            }
            wake.await;
        }
    }

    fn record(&self, id: Id, position: usize, outcome: Outcome) -> bool {
        let mut state = self.state.lock().unwrap();
        let run = state
            .latest
            .as_mut()
            .filter(|run| run.summary.run_id == id)
            .expect("active profile run");
        let last = position + 1 == run.steps.len();
        let step = &mut run.steps[position];
        step.ended_at = Some(now());
        let terminal = match outcome {
            Outcome::Success(run_id) => {
                step.service_run_id = run_id;
                step.state = StepState::Succeeded;
                last.then_some((RunState::Succeeded, Reason::Cancelled))
            }
            Outcome::Failure(reason) => {
                step.reason = Some(reason);
                step.state = StepState::Failed;
                Some((RunState::Failed, Reason::PriorStepFailed))
            }
            Outcome::Unconfirmed {
                reason,
                service_run_id,
                queued,
            } => {
                step.reason = Some(reason);
                step.state = StepState::Unconfirmed;
                step.service_run_id = service_run_id;
                step.queued = queued;
                Some((RunState::Unconfirmed, Reason::PriorStepUnconfirmed))
            }
        };
        if let Some((end, reason)) = terminal {
            run.finish(end, reason);
            self.changed.notify_waiters();
            true
        } else {
            false
        }
    }
}

impl State {
    fn active(&self) -> bool {
        self.latest.as_ref().is_some_and(|run| run.summary.active())
    }
}

impl Run {
    fn finish(&mut self, state: RunState, reason: Reason) {
        let ended_at = now();
        for step in self
            .steps
            .iter_mut()
            .filter(|step| step.state == StepState::Pending)
        {
            step.state = StepState::Skipped;
            step.reason = Some(reason);
            step.ended_at = Some(ended_at.clone());
        }
        self.summary.state = state;
        self.ended_at = Some(ended_at);
    }
}

pub(super) struct Reservation {
    runner: Arc<ProfileRunner>,
    id: Id,
}

impl Reservation {
    pub(super) fn accept(self, profile: Profile, targets: Vec<String>) -> Option<Id> {
        let mut state = self.runner.state.lock().unwrap();
        if state.closing {
            return None;
        }
        let run_id = Id(Uuid::new_v4());
        state.latest = Some(Run {
            summary: RunSummary {
                run_id,
                profile_id: self.id,
                state: RunState::Running,
            },
            profile_name: profile.summary.name,
            revision: profile.summary.revision,
            started_at: now(),
            ended_at: None,
            cancel_requested_at: None,
            steps: profile
                .steps
                .into_iter()
                .zip(targets)
                .map(|(step, target)| StepResult {
                    step,
                    target,
                    state: StepState::Pending,
                    started_at: None,
                    ended_at: None,
                    reason: None,
                    service_run_id: None,
                    queued: None,
                })
                .collect(),
        });
        Some(run_id)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.runner.state.lock().unwrap().confirming = None;
    }
}

pub(super) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("UTC timestamp")
}

#[cfg(all(test, windows))]
impl ProfileRunner {
    pub(crate) fn begin_test_run(self: &Arc<Self>, profile: Profile, targets: Vec<String>) -> Id {
        let profile_id = Id(Uuid::parse_str(&profile.summary.id).expect("uuid"));
        self.reserve(profile_id)
            .expect("reserve profile run")
            .accept(profile, targets)
            .expect("accept profile run")
    }

    pub(crate) async fn drive_test<T, Fut: Future<Output = Option<String>>>(
        &self,
        id: Id,
        steps: Vec<T>,
        mut execute: impl FnMut(T) -> Fut,
    ) {
        self.drive(id, steps, |step| {
            let fut = execute(step);
            async move { Outcome::Success(fut.await) }
        })
        .await;
    }

    pub(crate) fn snapshot_json(&self, id: Id) -> Option<serde_json::Value> {
        self.snapshot(id)
            .map(|run| serde_json::to_value(run).expect("serialize run"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::profiles::{Action, Summary};

    fn fixture(runner: &Arc<ProfileRunner>) -> (Id, Id) {
        let profile_id = Id(Uuid::new_v4());
        let steps: Vec<_> = (0..3)
            .map(|position| Step {
                id: Uuid::new_v4().to_string(),
                position,
                action: Action::StartUserUnit {
                    unit_name: format!("fixture{position}.service"),
                },
            })
            .collect();
        let reservation = runner.reserve(profile_id).unwrap();
        assert!(!runner.edit_allowed(Some(profile_id)));
        assert!(runner.reserve(Id(Uuid::new_v4())).is_none());
        let run_id = reservation
            .accept(
                Profile {
                    summary: Summary {
                        id: profile_id.0.to_string(),
                        name: "Fixture".into(),
                        revision: 1,
                        created_at: now(),
                        updated_at: now(),
                        step_count: 3,
                    },
                    steps,
                },
                vec![
                    "fixture0.service".into(),
                    "fixture1.service".into(),
                    "fixture2.service".into(),
                ],
            )
            .unwrap();
        (profile_id, run_id)
    }

    #[test]
    fn cancellation_settles_claimed_step_and_skips_unclaimed_steps() {
        tauri::async_runtime::block_on(async {
            let runner = Arc::new(ProfileRunner::new());
            let (profile, run) = fixture(&runner);
            runner
                .drive(run, vec![0, 1, 2], |position| {
                    let runner = &runner;
                    async move {
                        assert_eq!(position, 0);
                        let cancelled = runner.cancel(run).unwrap();
                        assert_eq!(cancelled.steps[0].state, StepState::Running);
                        assert_eq!(cancelled.summary.state, RunState::Cancelling);
                        assert_eq!(
                            runner.cancel(run).unwrap().cancel_requested_at,
                            cancelled.cancel_requested_at
                        );
                        Outcome::Success(None)
                    }
                })
                .await;
            runner.wait_idle().await;
            let result = runner.snapshot(run).unwrap();
            assert_eq!(result.summary.state, RunState::Cancelled);
            assert_eq!(
                result
                    .steps
                    .iter()
                    .map(|step| step.state)
                    .collect::<Vec<_>>(),
                [StepState::Succeeded, StepState::Skipped, StepState::Skipped]
            );
            assert!(runner.edit_allowed(Some(profile)));
        });
    }

    #[test]
    fn failure_and_uncertainty_stop_the_sequence_even_when_cancel_is_requested() {
        tauri::async_runtime::block_on(async {
            for uncertain in [false, true] {
                let runner = Arc::new(ProfileRunner::new());
                let (_, run) = fixture(&runner);
                runner
                    .drive(run, vec![0, 1, 2], |position| {
                        let runner = &runner;
                        async move {
                            match position {
                                0 => Outcome::Success(None),
                                1 => {
                                    runner.cancel(run);
                                    if uncertain {
                                        Outcome::Unconfirmed {
                                            reason: Reason::JobUnconfirmed,
                                            service_run_id: None,
                                            queued: Some(Queued::Yes),
                                        }
                                    } else {
                                        Outcome::Failure(Reason::Error(ErrorCode::PermissionDenied))
                                    }
                                }
                                _ => panic!("never dispatch a step after failure or uncertainty"),
                            }
                        }
                    })
                    .await;
                let result = runner.snapshot(run).unwrap();
                assert_eq!(
                    result.summary.state,
                    if uncertain {
                        RunState::Unconfirmed
                    } else {
                        RunState::Failed
                    }
                );
                assert_eq!(result.steps[0].state, StepState::Succeeded);
                assert_eq!(result.steps[2].state, StepState::Skipped);
                assert!(result.cancel_requested_at.is_some());
                let json = serde_json::to_value(result).unwrap();
                if uncertain {
                    assert_eq!(json["steps"][1]["queued"], "yes");
                } else {
                    assert_eq!(json["steps"][1]["reason"], "PERMISSION_DENIED");
                }
            }
        });
    }

    #[test]
    fn close_blocks_run_admission_and_cancel_before_claim_dispatches_nothing() {
        tauri::async_runtime::block_on(async {
            let runner = Arc::new(ProfileRunner::new());
            let (profile, run) = fixture(&runner);
            assert_eq!(runner.pause_for_close(), Some(run));
            runner.cancel_for_close(run);
            runner
                .drive(run, vec![(); 3], |_| async {
                    panic!("cancelled before claim")
                })
                .await;
            runner.wait_idle().await;
            assert_eq!(
                runner.snapshot(run).unwrap().summary.state,
                RunState::Cancelled
            );
            assert!(runner.reserve(profile).is_none());
            runner.reopen();
            assert!(runner.reserve(profile).is_some());
        });
    }

    #[test]
    fn close_prompt_parks_the_next_step_until_resume_or_cancel() {
        tauri::async_runtime::block_on(async {
            for keep_open in [true, false] {
                let runner = Arc::new(ProfileRunner::new());
                let (_, run) = fixture(&runner);
                let drive = runner.drive(run, vec![0, 1, 2], |position| {
                    if position == 0 {
                        assert_eq!(runner.pause_for_close(), Some(run));
                    } else {
                        assert!(
                            keep_open,
                            "no further dispatch after confirming cancellation"
                        );
                    }
                    async { Outcome::Success(None) }
                });
                tokio::pin!(drive);

                std::future::poll_fn(|cx| {
                    assert!(drive.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                let paused = runner.snapshot(run).unwrap();
                assert_eq!(paused.steps[0].state, StepState::Succeeded);
                assert!(
                    paused.steps[1..].iter().all(|step| {
                        step.state == StepState::Pending && step.started_at.is_none()
                    })
                );

                if keep_open {
                    runner.reopen();
                } else {
                    runner.cancel_for_close(run);
                }
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    drive.as_mut().await;
                    runner.wait_idle().await;
                })
                .await
                .expect("dialog response must release the parked runner");

                let settled = runner.snapshot(run).unwrap();
                if keep_open {
                    assert_eq!(settled.summary.state, RunState::Succeeded);
                    assert!(
                        settled
                            .steps
                            .iter()
                            .all(|step| step.state == StepState::Succeeded)
                    );
                } else {
                    assert_eq!(settled.summary.state, RunState::Cancelled);
                    assert_eq!(settled.steps[0].state, StepState::Succeeded);
                    assert!(settled.steps[1..].iter().all(|step| {
                        step.state == StepState::Skipped && step.started_at.is_none()
                    }));
                }
            }
        });
    }
}
