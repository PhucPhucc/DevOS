mod gpu;
mod process_signal;
mod processes;
mod procfs;
pub(crate) mod session;
mod storage;
mod sysfs;
#[cfg(test)]
mod tests;

pub(crate) use self::process_signal::{
    PrepareOutcome, PreparedProcessSignal, ProcessSignalAction, ProcessSignalError,
    ProcessSignalOutcome, ProcessSignalResult, parse_process_identity,
};

use std::{
    collections::BTreeMap,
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

use self::{
    procfs::{CpuCounters, LoadAverageSample, MAX_SAFE_INTEGER, Procfs, ProcfsSample, SwapBytes},
    storage::{Storage, StorageProbe},
    sysfs::{
        DiskDeviceCounters, DiskIoSample, NetInterface, NetLink, NetworkSample, ThermalProbe,
        Thermals,
    },
};

const COALESCE_FOR: Duration = Duration::from_secs(1);
const BASELINE_MAX_AGE: Duration = Duration::from_secs(12);
const COMMAND_DEADLINE: Duration = Duration::from_millis(500);
const STORAGE_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const THERMALS_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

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

#[derive(Clone, Copy, Debug)]
pub(crate) enum SampleError {
    Timeout,
    Internal,
    Paused,
}

#[derive(Clone)]
pub(crate) struct Metrics {
    state: Arc<Mutex<SamplingState>>,
    storage_gate: Arc<Semaphore>,
    thermals_gate: Arc<Semaphore>,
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
            thermals_gate: Arc::new(Semaphore::new(1)),
            process_action_gate: Arc::new(Semaphore::new(1)),
            gpu: Arc::new(gpu::GpuSampler::default()),
            processes: Arc::new(processes::ProcessSampler::default()),
            hidden: Arc::new(AtomicBool::new(false)),
            background: Arc::new(AtomicBool::new(false)),
            visibility_generation: Arc::new(AtomicU64::new(0)),
        }
    }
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
            zip(self.snapshot_procfs(now, Procfs::default()), async {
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

    async fn snapshot_procfs(
        &self,
        requested_at: Instant,
        procfs: Procfs,
    ) -> Result<SystemSnapshot, SampleError> {
        let (fast_reader, storage_probe, thermal_probe) = procfs.into_parts();
        let storage_gate = Arc::clone(&self.storage_gate);
        let thermals_gate = Arc::clone(&self.thermals_gate);
        self.run_sample(requested_at, move |paused| async move {
            let fast_paused = paused.clone();
            let fast_job = async_runtime::spawn_blocking(move || {
                if fast_paused() {
                    return Err(SampleError::Paused);
                }
                let fast = fast_reader.read();
                if fast_paused() {
                    return Err(SampleError::Paused);
                }
                let now = Instant::now();
                let sampled_at = OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .map_err(|_| SampleError::Internal)?;
                Ok((fast, now, sampled_at))
            });
            let storage_job = async_runtime::spawn(sample_storage(
                storage_gate,
                storage_probe,
                Arc::clone(&paused),
            ));
            let thermals_job =
                async_runtime::spawn(sample_thermals(thermals_gate, thermal_probe, paused));
            let storage = storage_job
                .await
                .unwrap_or_else(|_| Storage::unavailable(IssueCode::ReadFailed));
            let thermals = thermals_job
                .await
                .unwrap_or_else(|_| Thermals::unavailable(IssueCode::ReadFailed));
            let (fast, now, sampled_at) = fast_job.await.map_err(|_| SampleError::Internal)??;
            Ok((fast.into_sample(storage, thermals), now, sampled_at))
        })
        .await
    }

    #[cfg(test)]
    async fn snapshot_with(
        &self,
        requested_at: Instant,
        read: impl FnOnce() -> ProcfsSample + Send + 'static,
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
        Fut: std::future::Future<Output = Result<(ProcfsSample, Instant, String), SampleError>>,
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

async fn sample_thermals(
    thermals_gate: Arc<Semaphore>,
    thermal_probe: Arc<dyn ThermalProbe>,
    paused: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Thermals {
    if paused() {
        return Thermals::unavailable(IssueCode::ReadFailed);
    }
    let Ok(permit) = thermals_gate.try_acquire_owned() else {
        return Thermals::unavailable(IssueCode::ReadFailed);
    };
    let job = async_runtime::spawn_blocking(move || {
        let _permit = permit;
        if paused() {
            return Thermals::unavailable(IssueCode::ReadFailed);
        }
        thermal_probe.read_thermals()
    });
    match tokio::time::timeout(THERMALS_PROBE_TIMEOUT, job).await {
        Ok(Ok(thermals)) => thermals,
        Ok(Err(_)) | Err(_) => Thermals::unavailable(IssueCode::ReadFailed),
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
        let swap = Swap::from_result(sample.swap);
        let load_average = LoadAverage::from_result(sample.load_average);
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

        SystemSnapshot {
            sampled_at,
            cpu,
            memory,
            swap,
            load_average,
            storage: sample.storage,
            disk_io,
            network,
            thermals: sample.thermals,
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

impl LoadAverage {
    fn from_result(result: Result<LoadAverageSample, IssueCode>) -> Self {
        match result {
            Ok(sample) => Self {
                status: Status::Ready,
                one: Some(sample.one),
                five: Some(sample.five),
                fifteen: Some(sample.fifteen),
                logical_cores: Some(sample.logical_cores),
                issue: None,
            },
            Err(code) => Self {
                status: Status::Unavailable,
                one: None,
                five: None,
                fifteen: None,
                logical_cores: None,
                issue: Some(DataIssue::new(Source::LoadAverage, code)),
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
        reading.interfaces = Some(
            current
                .iter()
                .map(|(name, interface)| {
                    let rate = match comparison {
                        Some((elapsed, previous)) if interface.link.active() => {
                            interface_delta(interface, previous.get(name)).and_then(|delta| {
                                delta
                                    .map(|(rx, tx)| {
                                        bytes_per_sec_pair(rx.into(), tx.into(), elapsed)
                                    })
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
                        id: format!("{name}:{:x}", interface.inode),
                        name: name.clone(),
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
                .collect(),
        );
        reading
    }

    fn aggregate(
        current: &NetworkSample,
        comparison: Option<(u128, &NetworkSample)>,
    ) -> Result<Self, IssueCode> {
        let mut interface_count = 0;
        let (mut total_rx, mut total_tx) = (0_u128, 0_u128);
        let (mut rx_delta, mut tx_delta) = (0_u128, 0_u128);
        let mut complete_delta = comparison.is_some();
        for (name, interface) in current.iter().filter(|(_, info)| info.included_in_total) {
            interface_count += 1;
            total_rx += u128::from(interface.counters.rx_bytes);
            total_tx += u128::from(interface.counters.tx_bytes);
            let previous = comparison
                .and_then(|(_, previous)| previous.get(name))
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
    let Some(previous) = previous.filter(|info| info.inode == current.inode && info.link.active())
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
