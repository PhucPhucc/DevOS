mod procfs;
#[cfg(test)]
mod tests;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tauri::async_runtime::{self, Mutex};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use self::procfs::{CpuCounters, Procfs, ProcfsSample};

const COALESCE_FOR: Duration = Duration::from_secs(1);
const BASELINE_MAX_AGE: Duration = Duration::from_secs(12);
const COMMAND_DEADLINE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum IssueCode {
    SourceMissing,
    PermissionDenied,
    ReadFailed,
    MalformedData,
    CountersReset,
    NoCpuDelta,
    LimitReached,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
enum Source {
    Cpu,
    Memory,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct DataIssue {
    source: Source,
    code: IssueCode,
    affected_count: u32,
}

impl DataIssue {
    fn new(source: Source, code: IssueCode) -> Self {
        Self {
            source,
            code,
            affected_count: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Status {
    Ready,
    Initializing,
    Unavailable,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SystemSnapshot {
    sampled_at: String,
    cpu: Cpu,
    memory: Memory,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cpu {
    status: Status,
    usage_percent: Option<f64>,
    interval_ms: Option<u64>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    status: Status,
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
    used_bytes: Option<u64>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SampleError {
    Timeout,
    Internal,
    Paused,
}

#[derive(Clone, Default)]
pub(crate) struct Metrics {
    state: Arc<Mutex<SamplingState>>,
    hidden: Arc<AtomicBool>,
    visibility_generation: Arc<AtomicU64>,
}

#[derive(Default)]
struct SamplingState {
    visibility_generation: u64,
    baseline: Option<(Instant, CpuCounters)>,
    last: Option<(Instant, SystemSnapshot)>,
}

impl Metrics {
    pub(crate) fn mark_mapped(&self) {
        self.hidden.store(false, Ordering::SeqCst);
    }

    pub(crate) fn mark_unmapped(&self) {
        self.hidden.store(true, Ordering::SeqCst);
        self.visibility_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) async fn snapshot(&self) -> Result<SystemSnapshot, SampleError> {
        self.snapshot_with(Instant::now(), || Procfs::default().read())
            .await
    }

    async fn snapshot_with(
        &self,
        requested_at: Instant,
        read: impl FnOnce() -> ProcfsSample + Send + 'static,
    ) -> Result<SystemSnapshot, SampleError> {
        let visibility = Arc::clone(&self.visibility_generation);
        let generation = visibility.load(Ordering::SeqCst);
        let hidden = Arc::clone(&self.hidden);
        let paused = move || {
            hidden.load(Ordering::SeqCst) || visibility.load(Ordering::SeqCst) != generation
        };
        let deadline = tokio::time::Instant::from_std(requested_at + COMMAND_DEADLINE);
        let lock = Arc::clone(&self.state).lock_owned();
        let mut state = tokio::time::timeout_at(deadline, lock)
            .await
            .map_err(|_| SampleError::Timeout)?;

        if paused() {
            return Err(SampleError::Paused);
        }
        if state.visibility_generation != generation {
            *state = SamplingState {
                visibility_generation: generation,
                ..SamplingState::default()
            };
        }
        if let Some((completed_at, snapshot)) = &state.last
            && requested_at.saturating_duration_since(*completed_at) < COALESCE_FOR
        {
            return Ok(snapshot.clone());
        }

        // The blocking job owns the guard until it finishes, even if an
        // awaiting command times out. Only that job can advance the baseline.
        let job = async_runtime::spawn_blocking(move || {
            if paused() {
                return Err(SampleError::Paused);
            }
            let raw = read();
            if paused() {
                return Err(SampleError::Paused);
            }
            let now = Instant::now();
            let sampled_at = OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(|_| SampleError::Internal)?;
            let snapshot = state.record(raw, now, sampled_at);
            state.last = Some((now, snapshot.clone()));
            Ok(snapshot)
        });

        tokio::time::timeout_at(deadline, job)
            .await
            .map_err(|_| SampleError::Timeout)?
            .map_err(|_| SampleError::Internal)?
    }
}

impl SamplingState {
    fn record(&mut self, sample: ProcfsSample, now: Instant, sampled_at: String) -> SystemSnapshot {
        let cpu = match sample.cpu {
            Ok(counters) => {
                let baseline = self.baseline.replace((now, counters));
                let comparison = baseline.and_then(|(then, previous)| {
                    let interval = now.saturating_duration_since(then);
                    (interval <= BASELINE_MAX_AGE).then_some((interval, previous))
                });
                Cpu::from_comparison(counters, comparison)
            }
            Err(code) => {
                self.baseline = None;
                Cpu::unavailable(code)
            }
        };
        let memory = match sample.memory {
            Ok(bytes) => Memory {
                status: Status::Ready,
                total_bytes: Some(bytes.total),
                available_bytes: Some(bytes.available),
                used_bytes: Some(bytes.total - bytes.available),
                issue: None,
            },
            Err(code) => Memory {
                status: Status::Unavailable,
                total_bytes: None,
                available_bytes: None,
                used_bytes: None,
                issue: Some(DataIssue::new(Source::Memory, code)),
            },
        };
        SystemSnapshot {
            sampled_at,
            cpu,
            memory,
        }
    }
}

impl Cpu {
    fn from_comparison(current: CpuCounters, comparison: Option<(Duration, CpuCounters)>) -> Self {
        let Some((interval, previous)) = comparison else {
            return Self {
                status: Status::Initializing,
                usage_percent: None,
                interval_ms: None,
                issue: None,
            };
        };
        match current.usage_since(previous) {
            Ok(percent) => Self {
                status: Status::Ready,
                usage_percent: Some(percent),
                interval_ms: Some(interval.as_millis() as u64),
                issue: None,
            },
            Err(code) => Self::unavailable(code),
        }
    }

    fn unavailable(code: IssueCode) -> Self {
        Self {
            status: Status::Unavailable,
            usage_percent: None,
            interval_ms: None,
            issue: Some(DataIssue::new(Source::Cpu, code)),
        }
    }
}
