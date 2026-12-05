#[path = "windows/disk_io.rs"]
mod disk_io;
#[path = "windows/gpu.rs"]
mod gpu;
#[path = "windows/network.rs"]
mod network;
#[path = "windows/process_signal.rs"]
mod process_signal;
#[path = "windows/processes.rs"]
mod processes;
#[path = "windows/storage.rs"]
mod storage;
#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;

pub(crate) use self::process_signal::{
    PrepareOutcome, PreparedProcessSignal, ProcessSignalAction, ProcessSignalError,
    ProcessSignalOutcome, ProcessSignalResult, parse_process_identity,
};

use std::{
    collections::BTreeMap,
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures_lite::future::zip;
use serde::Serialize;
use tauri::async_runtime::{self, Mutex};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use windows::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, FILETIME},
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};

use self::{
    disk_io::{DiskDeviceCounters, DiskIoSample, read_disk_io},
    network::{NetInterface, NetLink, NetworkSample, read_network},
    storage::{Storage, StorageProbe, WindowsStorageProbe},
};

const COALESCE_FOR: Duration = Duration::from_secs(1);
const BASELINE_MAX_AGE: Duration = Duration::from_secs(12);
const COMMAND_DEADLINE: Duration = Duration::from_millis(500);
const STORAGE_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
pub(super) const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum IssueCode {
    SourceMissing,
    PermissionDenied,
    ReadFailed,
    MalformedData,
    CountersReset,
    NoCpuDelta,
    NoTimeDelta,
    LimitReached,
    UnsupportedFs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Source {
    Cpu,
    Memory,
    Swap,
    LoadAverage,
    Storage,
    DiskIo,
    Network,
    Thermals,
    Processes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum SwapStatus {
    Ready,
    NotConfigured,
    Unavailable,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SystemSnapshot {
    sampled_at: String,
    cpu: Cpu,
    memory: Memory,
    swap: Swap,
    load_average: LoadAverage,
    storage: Storage,
    disk_io: DiskIo,
    network: NetworkIo,
    thermals: Thermals,
    #[serde(skip_serializing_if = "Option::is_none")]
    gpu: Option<gpu::GpuSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    processes: Option<processes::ProcessesSnapshot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cpu {
    status: Status,
    usage_percent: Option<f64>,
    interval_ms: Option<u64>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    status: Status,
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
    used_bytes: Option<u64>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Swap {
    status: SwapStatus,
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
    used_bytes: Option<u64>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct LoadAverage {
    status: Status,
    one: Option<f64>,
    five: Option<f64>,
    fifteen: Option<f64>,
    logical_cores: Option<u32>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskIo {
    status: Status,
    read_bytes_per_sec: Option<u64>,
    write_bytes_per_sec: Option<u64>,
    interval_ms: Option<u64>,
    device_count: Option<u32>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkIo {
    status: Status,
    rx_bytes_per_sec: Option<u64>,
    tx_bytes_per_sec: Option<u64>,
    total_rx_bytes: Option<u64>,
    total_tx_bytes: Option<u64>,
    interval_ms: Option<u64>,
    interface_count: Option<u32>,
    issue: Option<DataIssue>,
    interfaces: Option<Vec<NetworkInterfaceReading>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkInterfaceReading {
    id: String,
    name: String,
    link_state: NetLink,
    included_in_total: bool,
    status: Status,
    rx_bytes_per_sec: Option<u64>,
    tx_bytes_per_sec: Option<u64>,
    total_rx_bytes: Option<u64>,
    total_tx_bytes: Option<u64>,
    issue: Option<IssueCode>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Thermals {
    status: Status,
    sensors: Vec<serde_json::Value>,
    issue: Option<DataIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuCounters {
    idle: u64,
    kernel: u64,
    user: u64,
}

impl CpuCounters {
    fn usage_since(self, previous: Self) -> Result<f64, IssueCode> {
        let idle_delta = self
            .idle
            .checked_sub(previous.idle)
            .ok_or(IssueCode::CountersReset)?;
        let kernel_delta = self
            .kernel
            .checked_sub(previous.kernel)
            .ok_or(IssueCode::CountersReset)?;
        let user_delta = self
            .user
            .checked_sub(previous.user)
            .ok_or(IssueCode::CountersReset)?;
        let total_delta = u128::from(kernel_delta) + u128::from(user_delta);
        if total_delta == 0 {
            return Err(IssueCode::NoCpuDelta);
        }
        // `GetSystemTimes` reports `kernel` inclusive of `idle`; non-atomic per-CPU KPRCB
        // updates can momentarily produce `idle_delta == total_delta + 1` on idle ticks.
        let busy_delta = total_delta.saturating_sub(u128::from(idle_delta));
        let percent = ((busy_delta as f64 / total_delta as f64) * 100.0).clamp(0.0, 100.0);
        if !percent.is_finite() {
            return Err(IssueCode::MalformedData);
        }
        Ok(percent)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MemoryBytes {
    total: u64,
    available: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwapBytes {
    Active { total: u64, available: u64 },
    NotConfigured,
}

struct HostSample {
    cpu: Result<CpuCounters, IssueCode>,
    memory: Result<MemoryBytes, IssueCode>,
    swap: Result<SwapBytes, IssueCode>,
    storage: Storage,
    disk_io: Result<DiskIoSample, IssueCode>,
    network: Result<NetworkSample, IssueCode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleError {
    Timeout,
    Internal,
    Paused,
}

#[derive(Clone)]
struct InFlightSample {
    generation: u64,
    rx: watch::Receiver<Option<Result<SystemSnapshot, SampleError>>>,
}

#[derive(Default)]
struct SamplingState {
    visibility_generation: u64,
    baseline: Option<(Instant, CpuCounters)>,
    disk_baseline: Option<(Instant, BTreeMap<String, DiskDeviceCounters>)>,
    net_baseline: Option<(Instant, NetworkSample)>,
    last: Option<(Instant, SystemSnapshot)>,
    last_started: Option<Instant>,
    in_flight: Option<InFlightSample>,
}

#[derive(Clone)]
pub(crate) struct Metrics {
    state: Arc<Mutex<SamplingState>>,
    storage_gate: Arc<Semaphore>,
    storage_probe: Arc<dyn StorageProbe>,
    process_action_gate: Arc<Semaphore>,
    gpu: Arc<gpu::GpuSampler>,
    processes: Arc<processes::ProcessSampler>,
    hidden: Arc<AtomicBool>,
    background: Arc<AtomicBool>,
    visibility_generation: Arc<AtomicU64>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(SamplingState::default())),
            storage_gate: Arc::new(Semaphore::new(1)),
            storage_probe: Arc::new(WindowsStorageProbe),
            process_action_gate: Arc::new(Semaphore::new(1)),
            gpu: Arc::new(gpu::GpuSampler::default()),
            processes: Arc::new(processes::ProcessSampler::default()),
            hidden: Arc::new(AtomicBool::new(false)),
            background: Arc::new(AtomicBool::new(false)),
            visibility_generation: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Metrics {
    pub(crate) fn mark_mapped(&self) {
        self.hidden.store(false, Ordering::SeqCst);
    }

    pub(crate) fn mark_unmapped(&self) {
        self.hidden.store(true, Ordering::SeqCst);
        if !self.background.load(Ordering::SeqCst) {
            self.visibility_generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn set_background(&self, active: bool) {
        let was_active = self.background.swap(active, Ordering::SeqCst);
        if was_active && !active && self.hidden.load(Ordering::SeqCst) {
            self.visibility_generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    fn with_process_probe(probe: Arc<dyn processes::ProcessProbe>) -> Self {
        Self {
            processes: Arc::new(processes::ProcessSampler::with_probe(probe)),
            ..Self::default()
        }
    }

    pub(crate) fn select_gpu(&self, selected: bool) {
        self.gpu.select(selected);
    }

    pub(crate) fn select_processes(&self, selected: bool) {
        self.processes.select(selected);
    }

    pub(crate) fn try_acquire_process_action(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.process_action_gate)
            .try_acquire_owned()
            .ok()
    }

    pub(crate) async fn invalidate_after_process_signal(&self) {
        self.processes.invalidate_cache().await;
        self.state.lock().await.last_started = None;
    }

    pub(crate) async fn snapshot(&self) -> Result<SystemSnapshot, SampleError> {
        self.observed_snapshot(Instant::now()).await
    }

    async fn observed_snapshot(&self, now: Instant) -> Result<SystemSnapshot, SampleError> {
        if self.hidden.load(Ordering::SeqCst) && !self.background.load(Ordering::SeqCst) {
            return Err(SampleError::Paused);
        }
        let deadline = tokio::time::Instant::from_std(now + COMMAND_DEADLINE);
        let generation = self.visibility_generation.load(Ordering::SeqCst);
        let ((snapshot, gpu), processes) = zip(
            zip(self.snapshot_host(now), async {
                match tokio::time::timeout_at(deadline, self.gpu.sample(now)).await {
                    Ok(gpu) => gpu,
                    Err(_) => self.gpu.timeout_snapshot(),
                }
            }),
            async {
                match tokio::time::timeout_at(deadline, self.processes.sample(now, generation))
                    .await
                {
                    Ok(processes) => processes,
                    Err(_) => self.processes.timeout_snapshot(),
                }
            },
        )
        .await;
        let mut snapshot = snapshot?;
        snapshot.gpu = gpu;
        snapshot.processes = processes;
        Ok(snapshot)
    }

    async fn snapshot_host(&self, requested_at: Instant) -> Result<SystemSnapshot, SampleError> {
        let storage_gate = Arc::clone(&self.storage_gate);
        let storage_probe = Arc::clone(&self.storage_probe);
        self.run_sample(requested_at, move |paused| async move {
            let fast_paused = Arc::clone(&paused);
            let fast_job = async_runtime::spawn_blocking(move || {
                if fast_paused() {
                    return Err(SampleError::Paused);
                }
                let cpu = read_cpu_times();
                let (memory, swap) = read_memory_and_swap();
                let disk_io = read_disk_io();
                let network = read_network();
                if fast_paused() {
                    return Err(SampleError::Paused);
                }
                let now = Instant::now();
                let sampled_at = OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .map_err(|_| SampleError::Internal)?;
                Ok((cpu, memory, swap, disk_io, network, now, sampled_at))
            });
            let storage_job = async_runtime::spawn(sample_storage(
                storage_gate,
                storage_probe,
                Arc::clone(&paused),
            ));
            let storage = storage_job
                .await
                .unwrap_or_else(|_| Storage::unavailable(IssueCode::ReadFailed));
            let (cpu, memory, swap, disk_io, network, now, sampled_at) =
                fast_job.await.map_err(|_| SampleError::Internal)??;
            Ok((
                HostSample {
                    cpu,
                    memory,
                    swap,
                    storage,
                    disk_io,
                    network,
                },
                now,
                sampled_at,
            ))
        })
        .await
    }

    #[cfg(test)]
    async fn snapshot_with(
        &self,
        requested_at: Instant,
        read: impl FnOnce() -> HostSample + Send + 'static,
    ) -> Result<SystemSnapshot, SampleError> {
        self.run_sample(requested_at, move |paused| async move {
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
                Ok((raw, now, sampled_at))
            });
            job.await.map_err(|_| SampleError::Internal)?
        })
        .await
    }

    async fn run_sample<F, Fut>(
        &self,
        requested_at: Instant,
        sample: F,
    ) -> Result<SystemSnapshot, SampleError>
    where
        F: FnOnce(Arc<dyn Fn() -> bool + Send + Sync>) -> Fut,
        Fut: std::future::Future<Output = Result<(HostSample, Instant, String), SampleError>>,
    {
        let visibility = Arc::clone(&self.visibility_generation);
        let generation = visibility.load(Ordering::SeqCst);
        let hidden = Arc::clone(&self.hidden);
        let background = Arc::clone(&self.background);
        let paused: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            (hidden.load(Ordering::SeqCst) && !background.load(Ordering::SeqCst))
                || visibility.load(Ordering::SeqCst) != generation
        });
        let deadline = tokio::time::Instant::from_std(requested_at + COMMAND_DEADLINE);

        let tx = {
            let mut state = tokio::time::timeout_at(deadline, self.state.lock())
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
            if let Some((_, snapshot)) = &state.last
                && state.last_started.is_some_and(|started| {
                    requested_at.saturating_duration_since(started) < COALESCE_FOR
                })
            {
                return Ok(snapshot.clone());
            }
            if let Some(inflight) = &state.in_flight
                && inflight.generation == generation
                && inflight.rx.borrow().is_none()
                && inflight.rx.has_changed().is_ok()
            {
                let mut rx = inflight.rx.clone();
                drop(state);
                return Self::await_in_flight(&mut rx, deadline, paused.as_ref()).await;
            }

            let (tx, rx) = watch::channel(None);
            state.in_flight = Some(InFlightSample { generation, rx });
            tx
        };

        let sampled = tokio::time::timeout_at(deadline, sample(Arc::clone(&paused)))
            .await
            .map_err(|_| SampleError::Timeout)?;
        let (raw, sample_instant, sampled_at) = match sampled {
            Ok(values) => values,
            Err(error) => {
                let _ = tx.send(Some(Err(error)));
                return Err(error);
            }
        };

        let mut state = tokio::time::timeout_at(deadline, self.state.lock())
            .await
            .map_err(|_| SampleError::Timeout)?;

        if paused() || state.visibility_generation != generation {
            if state
                .in_flight
                .as_ref()
                .is_some_and(|inflight| inflight.generation == generation)
            {
                state.in_flight = None;
            }
            let _ = tx.send(Some(Err(SampleError::Paused)));
            return Err(SampleError::Paused);
        }

        if let Some((latest_at, latest_snapshot)) = &state.last
            && sample_instant <= *latest_at
        {
            let snapshot = latest_snapshot.clone();
            state.in_flight = None;
            let _ = tx.send(Some(Ok(snapshot.clone())));
            return Ok(snapshot);
        }

        let snapshot = state.record(raw, sample_instant, sampled_at);
        state.last = Some((sample_instant, snapshot.clone()));
        state.last_started = Some(requested_at);
        state.in_flight = None;
        let _ = tx.send(Some(Ok(snapshot.clone())));
        Ok(snapshot)
    }

    async fn await_in_flight(
        rx: &mut watch::Receiver<Option<Result<SystemSnapshot, SampleError>>>,
        deadline: tokio::time::Instant,
        paused: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SystemSnapshot, SampleError> {
        loop {
            if paused() {
                return Err(SampleError::Paused);
            }
            if let Some(result) = rx.borrow_and_update().clone() {
                return result;
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => return Err(SampleError::Timeout),
            }
        }
    }
}

async fn sample_storage(
    storage_gate: Arc<Semaphore>,
    storage_probe: Arc<dyn StorageProbe>,
    paused: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Storage {
    if paused() {
        return Storage::unavailable(IssueCode::ReadFailed);
    }
    let Ok(permit) = storage_gate.try_acquire_owned() else {
        return Storage::unavailable(IssueCode::ReadFailed);
    };
    let job = async_runtime::spawn_blocking(move || {
        let _permit = permit;
        if paused() {
            return Storage::unavailable(IssueCode::ReadFailed);
        }
        storage_probe.read_storage()
    });
    match tokio::time::timeout(STORAGE_PROBE_TIMEOUT, job).await {
        Ok(Ok(storage)) => storage,
        Ok(Err(_)) | Err(_) => Storage::unavailable(IssueCode::ReadFailed),
    }
}

impl SamplingState {
    fn record(&mut self, sample: HostSample, now: Instant, sampled_at: String) -> SystemSnapshot {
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
        let swap = Swap::from_result(sample.swap);
        let load_average = LoadAverage {
            status: Status::Unavailable,
            one: None,
            five: None,
            fifteen: None,
            logical_cores: None,
            issue: Some(DataIssue::new(
                Source::LoadAverage,
                IssueCode::SourceMissing,
            )),
        };
        let disk_io = match sample.disk_io {
            Ok(current) => {
                let baseline = self.disk_baseline.replace((now, current.devices.clone()));
                let comparison = baseline.and_then(|(then, previous)| {
                    let interval = now.saturating_duration_since(then);
                    (interval <= BASELINE_MAX_AGE).then_some((interval, previous))
                });
                DiskIo::from_comparison(current, comparison)
            }
            Err(code) => {
                self.disk_baseline = None;
                DiskIo::unavailable(code)
            }
        };
        let network = match sample.network {
            Ok(current) => {
                let baseline = self.net_baseline.replace((now, current.clone()));
                let comparison = baseline.and_then(|(then, previous)| {
                    let interval = now.saturating_duration_since(then);
                    (interval <= BASELINE_MAX_AGE).then_some((interval, previous))
                });
                NetworkIo::from_comparison(current, comparison)
            }
            Err(code) => {
                self.net_baseline = None;
                NetworkIo::unavailable(code)
            }
        };
        let thermals = Thermals {
            status: Status::Unavailable,
            sensors: Vec::new(),
            issue: Some(DataIssue::new(Source::Thermals, IssueCode::SourceMissing)),
        };

        SystemSnapshot {
            sampled_at,
            cpu,
            memory,
            swap,
            load_average,
            storage: sample.storage,
            disk_io,
            network,
            thermals,
            gpu: None,
            processes: None,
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

impl Swap {
    fn from_result(result: Result<SwapBytes, IssueCode>) -> Self {
        match result {
            Ok(SwapBytes::Active { total, available }) => Self {
                status: SwapStatus::Ready,
                total_bytes: Some(total),
                available_bytes: Some(available),
                used_bytes: Some(total - available),
                issue: None,
            },
            Ok(SwapBytes::NotConfigured) => Self {
                status: SwapStatus::NotConfigured,
                total_bytes: Some(0),
                available_bytes: Some(0),
                used_bytes: Some(0),
                issue: None,
            },
            Err(code) => Self {
                status: SwapStatus::Unavailable,
                total_bytes: None,
                available_bytes: None,
                used_bytes: None,
                issue: Some(DataIssue::new(Source::Swap, code)),
            },
        }
    }
}

impl DiskIo {
    fn from_comparison(
        current: DiskIoSample,
        comparison: Option<(Duration, BTreeMap<String, DiskDeviceCounters>)>,
    ) -> Self {
        let device_count = current.devices.len() as u32;
        let Some((interval, previous)) = comparison else {
            return Self {
                status: Status::Initializing,
                read_bytes_per_sec: None,
                write_bytes_per_sec: None,
                interval_ms: None,
                device_count: Some(device_count),
                issue: None,
            };
        };
        let elapsed_ns = interval.as_nanos();
        if elapsed_ns == 0 {
            return Self::unavailable(IssueCode::NoTimeDelta);
        }

        let mut matched = 0usize;
        let mut read_delta = 0u128;
        let mut write_delta = 0u128;
        for (name, now_counters) in &current.devices {
            if let Some(prev_counters) = previous.get(name) {
                let Some(rd) = now_counters
                    .read_bytes
                    .checked_sub(prev_counters.read_bytes)
                else {
                    return Self::unavailable(IssueCode::CountersReset);
                };
                let Some(wr) = now_counters
                    .write_bytes
                    .checked_sub(prev_counters.write_bytes)
                else {
                    return Self::unavailable(IssueCode::CountersReset);
                };
                read_delta = read_delta.saturating_add(rd);
                write_delta = write_delta.saturating_add(wr);
                matched += 1;
            }
        }
        if matched < current.devices.len() {
            return Self {
                status: Status::Initializing,
                read_bytes_per_sec: None,
                write_bytes_per_sec: None,
                interval_ms: None,
                device_count: Some(device_count),
                issue: None,
            };
        }

        let Some(read_bps) = rate_bytes_per_sec(read_delta, elapsed_ns) else {
            return Self::unavailable(IssueCode::MalformedData);
        };
        let Some(write_bps) = rate_bytes_per_sec(write_delta, elapsed_ns) else {
            return Self::unavailable(IssueCode::MalformedData);
        };

        Self {
            status: Status::Ready,
            read_bytes_per_sec: Some(read_bps),
            write_bytes_per_sec: Some(write_bps),
            interval_ms: Some(interval.as_millis() as u64),
            device_count: Some(device_count),
            issue: None,
        }
    }

    fn unavailable(code: IssueCode) -> Self {
        Self {
            status: Status::Unavailable,
            read_bytes_per_sec: None,
            write_bytes_per_sec: None,
            interval_ms: None,
            device_count: None,
            issue: Some(DataIssue::new(Source::DiskIo, code)),
        }
    }
}

impl NetworkIo {
    fn from_comparison(
        current: NetworkSample,
        comparison: Option<(Duration, NetworkSample)>,
    ) -> Self {
        let comparison = comparison
            .as_ref()
            .map(|(interval, previous)| (interval.as_nanos(), previous));
        let mut reading = Self::aggregate(&current, comparison).unwrap_or_else(Self::unavailable);
        let mut entries: Vec<_> = current
            .iter()
            .map(|(&luid, interface)| {
                let rate = match comparison {
                    Some((elapsed, previous)) if interface.link.active() => {
                        interface_delta(interface, previous.get(&luid)).and_then(|delta| {
                            delta
                                .map(|(rx, tx)| bytes_per_sec_pair(rx.into(), tx.into(), elapsed))
                                .transpose()
                        })
                    }
                    _ => Ok(None),
                };
                let (status, rate, issue) = match rate {
                    Ok(Some(rate)) => (Status::Ready, Some(rate), None),
                    Ok(None) if interface.link.active() => (Status::Initializing, None, None),
                    Err(IssueCode::CountersReset) => {
                        (Status::Initializing, None, Some(IssueCode::CountersReset))
                    }
                    Ok(None) => (Status::Unavailable, None, None),
                    Err(issue) => (Status::Unavailable, None, Some(issue)),
                };
                let counters = interface.counters;
                NetworkInterfaceReading {
                    id: format!("luid:{luid:016x}"),
                    name: interface.name.clone(),
                    link_state: interface.link,
                    included_in_total: interface.included_in_total,
                    status,
                    rx_bytes_per_sec: rate.map(|(rx, _)| rx),
                    tx_bytes_per_sec: rate.map(|(_, tx)| tx),
                    total_rx_bytes: wire_counter(counters.rx_bytes.into()),
                    total_tx_bytes: wire_counter(counters.tx_bytes.into()),
                    issue,
                }
            })
            .collect();
        entries.sort_by(|left, right| {
            right
                .included_in_total
                .cmp(&left.included_in_total)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.id.cmp(&right.id))
        });
        reading.interfaces = Some(entries);
        reading
    }

    fn aggregate(
        current: &NetworkSample,
        comparison: Option<(u128, &NetworkSample)>,
    ) -> Result<Self, IssueCode> {
        let mut interface_count = 0u32;
        let (mut total_rx, mut total_tx) = (0_u128, 0_u128);
        let (mut rx_delta, mut tx_delta) = (0_u128, 0_u128);
        let mut complete_delta = comparison.is_some();
        for (&luid, interface) in current.iter().filter(|(_, info)| info.included_in_total) {
            interface_count += 1;
            total_rx += u128::from(interface.counters.rx_bytes);
            total_tx += u128::from(interface.counters.tx_bytes);
            let previous = comparison
                .and_then(|(_, previous)| previous.get(&luid))
                .filter(|info| info.included_in_total);
            if let Some((rx, tx)) = interface_delta(interface, previous)? {
                rx_delta += u128::from(rx);
                tx_delta += u128::from(tx);
            } else {
                complete_delta = false;
            }
        }
        if interface_count == 0 {
            return Err(IssueCode::SourceMissing);
        }
        let rate = comparison
            .filter(|_| complete_delta)
            .map(|(elapsed, _)| bytes_per_sec_pair(rx_delta, tx_delta, elapsed))
            .transpose()?;
        Ok(Self {
            status: if rate.is_some() {
                Status::Ready
            } else {
                Status::Initializing
            },
            rx_bytes_per_sec: rate.map(|(rx, _)| rx),
            tx_bytes_per_sec: rate.map(|(_, tx)| tx),
            total_rx_bytes: Some(wire_counter(total_rx).ok_or(IssueCode::MalformedData)?),
            total_tx_bytes: Some(wire_counter(total_tx).ok_or(IssueCode::MalformedData)?),
            interval_ms: comparison
                .filter(|_| rate.is_some())
                .map(|(elapsed, _)| (elapsed / 1_000_000) as u64),
            interface_count: Some(interface_count),
            issue: None,
            interfaces: None,
        })
    }

    fn unavailable(code: IssueCode) -> Self {
        Self {
            status: Status::Unavailable,
            rx_bytes_per_sec: None,
            tx_bytes_per_sec: None,
            total_rx_bytes: None,
            total_tx_bytes: None,
            interval_ms: None,
            interface_count: None,
            issue: Some(DataIssue::new(Source::Network, code)),
            interfaces: None,
        }
    }
}

fn interface_delta(
    current: &NetInterface,
    previous: Option<&NetInterface>,
) -> Result<Option<(u64, u64)>, IssueCode> {
    let Some(previous) = previous.filter(|info| info.luid == current.luid && info.link.active())
    else {
        return Ok(None);
    };
    let rx = current
        .counters
        .rx_bytes
        .checked_sub(previous.counters.rx_bytes);
    let tx = current
        .counters
        .tx_bytes
        .checked_sub(previous.counters.tx_bytes);
    rx.zip(tx).map(Some).ok_or(IssueCode::CountersReset)
}

fn bytes_per_sec_pair(rx: u128, tx: u128, elapsed: u128) -> Result<(u64, u64), IssueCode> {
    if elapsed == 0 {
        return Err(IssueCode::NoTimeDelta);
    }
    rate_bytes_per_sec(rx, elapsed)
        .zip(rate_bytes_per_sec(tx, elapsed))
        .ok_or(IssueCode::MalformedData)
}

fn wire_counter(bytes: u128) -> Option<u64> {
    u64::try_from(bytes)
        .ok()
        .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
}

fn rate_bytes_per_sec(delta_bytes: u128, elapsed_ns: u128) -> Option<u64> {
    let scaled = delta_bytes.checked_mul(1_000_000_000)?;
    wire_counter(scaled / elapsed_ns)
}

pub(super) fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_cpu_times() -> Result<CpuCounters, IssueCode> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: All three output pointers reference valid stack `FILETIME` structs.
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.map_err(
        |err| {
            let code = err.code().0 as u32 & 0xFFFF;
            if code == ERROR_ACCESS_DENIED.0 {
                IssueCode::PermissionDenied
            } else {
                IssueCode::ReadFailed
            }
        },
    )?;
    Ok(CpuCounters {
        idle: filetime_to_u64(idle),
        kernel: filetime_to_u64(kernel),
        user: filetime_to_u64(user),
    })
}

fn parse_memory_status(
    status: &MEMORYSTATUSEX,
) -> (Result<MemoryBytes, IssueCode>, Result<SwapBytes, IssueCode>) {
    let memory = if status.ullTotalPhys == 0
        || status.ullAvailPhys > status.ullTotalPhys
        || status.ullTotalPhys > MAX_SAFE_INTEGER
    {
        Err(IssueCode::MalformedData)
    } else {
        Ok(MemoryBytes {
            total: status.ullTotalPhys,
            available: status.ullAvailPhys,
        })
    };

    let swap = match status.ullTotalPageFile.checked_sub(status.ullTotalPhys) {
        None => Err(IssueCode::MalformedData),
        Some(0) => Ok(SwapBytes::NotConfigured),
        Some(total) if total > MAX_SAFE_INTEGER => Err(IssueCode::MalformedData),
        Some(total) => {
            // `ullAvailPageFile` is remaining commit headroom across RAM + pagefile; clamp to
            // pagefile capacity so committed-but-untouched virtual pages never misreport 100% swap.
            let available = status.ullAvailPageFile.min(total);
            Ok(SwapBytes::Active { total, available })
        }
    };

    (memory, swap)
}

fn read_memory_and_swap() -> (Result<MemoryBytes, IssueCode>, Result<SwapBytes, IssueCode>) {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status.dwLength` is initialized to `size_of::<MEMORYSTATUSEX>()`.
    match unsafe { GlobalMemoryStatusEx(&mut status) } {
        Ok(()) => parse_memory_status(&status),
        Err(err) => {
            let code = if (err.code().0 as u32 & 0xFFFF) == ERROR_ACCESS_DENIED.0 {
                IssueCode::PermissionDenied
            } else {
                IssueCode::ReadFailed
            };
            (Err(code), Err(code))
        }
    }
}

pub(super) fn sanitize_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => {
                out.extend(ch.escape_unicode());
            }
            _ if ch.is_control() => {}
            _ => out.push(ch),
        }
    }
    out.trim().to_owned()
}

pub(crate) mod session {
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

        pub(crate) fn configure(
            &self,
            metrics: &Metrics,
            revision: u64,
            interval: Duration,
        ) -> bool {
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
            let interval = state.interval?;
            state.started = Some(now);
            state.due = Some(now + interval);
            state.sampling_generation = Some(state.generation);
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
}
