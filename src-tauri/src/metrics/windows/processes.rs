use std::{
    collections::HashMap,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_lite::future::race;
use serde::Serialize;
use tauri::async_runtime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    time::timeout,
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
            ERROR_NO_MORE_FILES, FILETIME, HANDLE, STILL_ACTIVE,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            SystemInformation::{GetSystemInfo, SYSTEM_INFO},
            Threading::{
                ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetExitCodeProcess, GetProcessTimes,
                OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
    },
    core::PWSTR,
};

use super::{DataIssue, IssueCode, MAX_SAFE_INTEGER, Source, Status, filetime_to_u64};

pub(super) const MAX_TOOLHELP_ENTRIES: usize = 16_384;
pub(super) const MAX_PROCESSES: usize = 4_096;
pub(super) const COMM_BYTES: usize = 64;
pub(super) const BUDGET_CHECK_STRIDE: usize = 64;
pub(super) const PROCESS_SCAN_TIMEOUT: Duration = Duration::from_millis(250);
pub(super) const FILETIME_TICKS_PER_SEC: u64 = 10_000_000;
const MAX_IMAGE_PATH_CHARS: usize = 4_096;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProcessEntry {
    pub(super) id: String,
    pub(super) pid: u32,
    pub(super) name: String,
    pub(super) cpu_status: Status,
    pub(super) cpu_percent: Option<f64>,
    pub(super) cpu_issue: Option<IssueCode>,
    pub(super) memory_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProcessesSnapshot {
    pub(super) sampled_at: String,
    pub(super) status: Status,
    #[serde(serialize_with = "serialize_processes")]
    pub(super) processes: Option<Arc<[ProcessEntry]>>,
    pub(super) truncated: bool,
    pub(super) issue: Option<DataIssue>,
}

fn serialize_processes<S: serde::Serializer>(
    processes: &Option<Arc<[ProcessEntry]>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match processes {
        Some(entries) => serializer.collect_seq(entries.iter()),
        None => serializer.serialize_none(),
    }
}

impl ProcessesSnapshot {
    pub(super) fn unavailable(sampled_at: String, code: IssueCode) -> Self {
        Self::unavailable_issue(sampled_at, DataIssue::new(Source::Processes, code))
    }

    pub(super) fn unavailable_issue(sampled_at: String, issue: DataIssue) -> Self {
        Self {
            sampled_at,
            status: Status::Unavailable,
            processes: None,
            truncated: false,
            issue: Some(issue),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ProcessKey {
    pub(crate) pid: u32,
    pub(crate) start_time_ticks: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HostConstants {
    pub(super) clk_tck: u64,
    pub(super) logical_cores: u32,
}

impl HostConstants {
    pub(super) fn detect() -> Result<Self, IssueCode> {
        // SAFETY: `GetActiveProcessorCount` is a thread-safe Win32 topology query.
        let mut logical_cores = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        if logical_cores == 0 {
            let mut info = SYSTEM_INFO::default();
            // SAFETY: `info` is a valid mutable `SYSTEM_INFO` struct.
            unsafe { GetSystemInfo(&mut info) };
            logical_cores = info.dwNumberOfProcessors;
        }
        if logical_cores == 0 {
            return Err(IssueCode::MalformedData);
        }
        Ok(Self {
            clk_tck: FILETIME_TICKS_PER_SEC,
            logical_cores,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RawProcessSample {
    pub(super) key: ProcessKey,
    pub(super) name: String,
    pub(super) cpu_ticks: u64,
    pub(super) memory_bytes: u64,
}

#[derive(Clone, Debug)]
pub(super) struct RawProcessInventory {
    pub(super) host: HostConstants,
    pub(super) samples: Vec<RawProcessSample>,
    pub(super) truncated: bool,
    pub(super) issue: Option<DataIssue>,
}

pub(super) trait ProcessProbe: Send + Sync {
    fn scan(
        &self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RawProcessInventory, DataIssue>;
}

#[derive(Default)]
struct WindowsProcessProbe;

impl ProcessProbe for WindowsProcessProbe {
    fn scan(
        &self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RawProcessInventory, DataIssue> {
        let host =
            HostConstants::detect().map_err(|code| DataIssue::new(Source::Processes, code))?;
        scan_live_windows_processes(host, deadline, cancelled)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ToolhelpCandidate {
    pub(super) pid: u32,
    pub(super) ppid: u32,
    pub(super) exe_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PidProbeOutcome {
    Live(RawProcessSample),
    Exited,
    AccessDenied,
    Failed(IssueCode),
}

#[derive(Default)]
struct ScanIssues {
    permission_denied: u32,
    limit_reached: u32,
    malformed_data: u32,
    read_failed: u32,
}

impl ScanIssues {
    fn add(&mut self, code: IssueCode, count: u32) {
        match code {
            IssueCode::PermissionDenied => {
                self.permission_denied = self.permission_denied.saturating_add(count);
            }
            IssueCode::LimitReached => {
                self.limit_reached = self.limit_reached.saturating_add(count);
            }
            IssueCode::MalformedData => {
                self.malformed_data = self.malformed_data.saturating_add(count);
            }
            _ => {
                self.read_failed = self.read_failed.saturating_add(count);
            }
        }
    }

    fn into_issue(self) -> Option<DataIssue> {
        let (code, affected_count) = if self.permission_denied > 0 {
            (IssueCode::PermissionDenied, self.permission_denied)
        } else if self.limit_reached > 0 {
            (IssueCode::LimitReached, self.limit_reached)
        } else if self.malformed_data > 0 {
            (IssueCode::MalformedData, self.malformed_data)
        } else if self.read_failed > 0 {
            (IssueCode::ReadFailed, self.read_failed)
        } else {
            return None;
        };
        Some(DataIssue {
            source: Source::Processes,
            code,
            affected_count,
        })
    }
}

fn win32_code(err: &windows::core::Error) -> u32 {
    err.code().0 as u32 & 0xFFFF
}

fn check_budget(deadline: Instant, cancelled: &dyn Fn() -> bool) -> Result<(), DataIssue> {
    if cancelled() || Instant::now() >= deadline {
        Err(DataIssue::new(Source::Processes, IssueCode::ReadFailed))
    } else {
        Ok(())
    }
}

pub(super) fn is_nt_kernel_pseudo_process(pid: u32, ppid: u32, exe_name: &str) -> bool {
    if pid == 0 || pid == 4 {
        return true;
    }
    if ppid != 0 && ppid != 4 {
        return false;
    }
    let trimmed = exe_name.trim();
    trimmed.eq_ignore_ascii_case("system")
        || trimmed.eq_ignore_ascii_case("[system process]")
        || trimmed.eq_ignore_ascii_case("registry")
        || trimmed.eq_ignore_ascii_case("secure system")
        || trimmed.eq_ignore_ascii_case("memory compression")
        || trimmed.eq_ignore_ascii_case("vmmem")
}

pub(super) fn sanitize_process_name_bounded(raw: &str) -> Option<String> {
    let basename = raw.rsplit(['\\', '/']).next().unwrap_or(raw).trim();
    let mut out = String::with_capacity(basename.len().min(COMM_BYTES));
    for ch in basename.chars() {
        match ch {
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => {
                let escaped: String = ch.escape_unicode().collect();
                if out.len().saturating_add(escaped.len()) > COMM_BYTES {
                    break;
                }
                out.push_str(&escaped);
            }
            _ if ch.is_control() => {}
            _ => {
                if out.len().saturating_add(ch.len_utf8()) > COMM_BYTES {
                    break;
                }
                out.push(ch);
            }
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(super) fn decode_utf16_z(buf: &[u16]) -> String {
    let len = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

pub(super) fn query_process_image_basename(handle: &OwnedHandle) -> Option<String> {
    let mut cap = 260usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut size = cap as u32;
        // SAFETY: `handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION` and `buf` holds `size` UTF-16 units.
        match unsafe {
            QueryFullProcessImageNameW(
                HANDLE(handle.as_raw_handle()),
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
        } {
            Ok(()) => {
                let len = (size as usize).min(buf.len());
                let raw = String::from_utf16_lossy(&buf[..len]);
                let basename = raw
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or(raw.as_str())
                    .trim();
                return (!basename.is_empty()).then(|| basename.to_owned());
            }
            Err(err) if win32_code(&err) == ERROR_INSUFFICIENT_BUFFER.0 => {
                let next = cap.saturating_mul(2);
                if next > MAX_IMAGE_PATH_CHARS {
                    return None;
                }
                cap = next;
            }
            Err(_) => return None,
        }
    }
}

pub(super) fn scan_from_entries<I, F>(
    host: HostConstants,
    entries: I,
    mut probe_pid: F,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<RawProcessInventory, DataIssue>
where
    I: IntoIterator<Item = Result<ToolhelpCandidate, IssueCode>>,
    F: FnMut(u32, &str) -> PidProbeOutcome,
{
    check_budget(deadline, cancelled)?;

    let mut issues = ScanIssues::default();
    let mut truncated = false;
    let mut candidates: Vec<(u32, String)> = Vec::new();

    for (entry_index, item) in entries.into_iter().enumerate() {
        if entry_index.is_multiple_of(BUDGET_CHECK_STRIDE) {
            check_budget(deadline, cancelled)?;
        }
        if entry_index >= MAX_TOOLHELP_ENTRIES {
            truncated = true;
            issues.add(IssueCode::LimitReached, 1);
            break;
        }
        let candidate = item.map_err(|code| DataIssue::new(Source::Processes, code))?;
        if is_nt_kernel_pseudo_process(candidate.pid, candidate.ppid, &candidate.exe_name) {
            continue;
        }
        candidates.push((candidate.pid, candidate.exe_name));
    }

    candidates.sort_unstable_by_key(|(pid, _)| *pid);
    candidates.dedup_by_key(|(pid, _)| *pid);
    if candidates.len() > MAX_PROCESSES {
        let excess = u32::try_from(candidates.len() - MAX_PROCESSES).unwrap_or(u32::MAX);
        candidates.truncate(MAX_PROCESSES);
        truncated = true;
        issues.add(IssueCode::LimitReached, excess);
    }

    let mut samples = Vec::with_capacity(candidates.len());
    let mut denied: u32 = 0;

    for (idx, (pid, exe_name)) in candidates.into_iter().enumerate() {
        if idx.is_multiple_of(BUDGET_CHECK_STRIDE) {
            check_budget(deadline, cancelled)?;
        }
        match probe_pid(pid, &exe_name) {
            PidProbeOutcome::Live(sample) => samples.push(sample),
            PidProbeOutcome::Exited => {}
            PidProbeOutcome::AccessDenied => {
                // PPL / Session 0 processes deny standard-user limited queries; omit them quietly
                // when other processes succeed so healthy Windows hosts display the green Live badge.
                denied = denied.saturating_add(1);
            }
            PidProbeOutcome::Failed(code) => issues.add(code, 1),
        }
    }

    let issue = issues.into_issue();
    if samples.is_empty() {
        if denied > 0 {
            return Err(DataIssue {
                source: Source::Processes,
                code: IssueCode::PermissionDenied,
                affected_count: denied,
            });
        }
        if let Some(issue) = issue {
            return Err(issue);
        }
    }

    Ok(RawProcessInventory {
        host,
        samples,
        truncated,
        issue,
    })
}

fn scan_live_windows_processes(
    host: HostConstants,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<RawProcessInventory, DataIssue> {
    check_budget(deadline, cancelled)?;

    // SAFETY: `CreateToolhelp32Snapshot` with `TH32CS_SNAPPROCESS` takes a point-in-time process list.
    let raw_snapshot =
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|err| {
            let code = if win32_code(&err) == ERROR_ACCESS_DENIED.0 {
                IssueCode::PermissionDenied
            } else {
                IssueCode::ReadFailed
            };
            DataIssue::new(Source::Processes, code)
        })?;
    if raw_snapshot.is_invalid() {
        return Err(DataIssue::new(Source::Processes, IssueCode::ReadFailed));
    }
    // SAFETY: `raw_snapshot` was validated non-null and not `INVALID_HANDLE_VALUE`.
    let snapshot_handle = unsafe { OwnedHandle::from_raw_handle(raw_snapshot.0) };

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut first = true;
    let iter = std::iter::from_fn(move || {
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let res = if first {
            first = false;
            // SAFETY: `snapshot_handle` is a valid Toolhelp snapshot and `entry.dwSize` is initialized.
            unsafe { Process32FirstW(HANDLE(snapshot_handle.as_raw_handle()), &mut entry) }
        } else {
            // SAFETY: `snapshot_handle` is a valid Toolhelp snapshot and `entry.dwSize` is initialized.
            unsafe { Process32NextW(HANDLE(snapshot_handle.as_raw_handle()), &mut entry) }
        };
        match res {
            Ok(()) => Some(Ok(ToolhelpCandidate {
                pid: entry.th32ProcessID,
                ppid: entry.th32ParentProcessID,
                exe_name: decode_utf16_z(&entry.szExeFile),
            })),
            Err(err) if win32_code(&err) == ERROR_NO_MORE_FILES.0 => None,
            Err(err) if win32_code(&err) == ERROR_ACCESS_DENIED.0 => {
                Some(Err(IssueCode::PermissionDenied))
            }
            Err(_) => Some(Err(IssueCode::ReadFailed)),
        }
    });

    scan_from_entries(host, iter, probe_live_windows_pid, deadline, cancelled)
}

fn probe_live_windows_pid(pid: u32, toolhelp_exe: &str) -> PidProbeOutcome {
    // SAFETY: Requests `PROCESS_QUERY_LIMITED_INFORMATION` only (never `PROCESS_VM_READ`).
    let raw_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(err) => {
            let code = win32_code(&err);
            return if code == ERROR_INVALID_PARAMETER.0 {
                PidProbeOutcome::Exited
            } else if code == ERROR_ACCESS_DENIED.0 {
                PidProbeOutcome::AccessDenied
            } else {
                PidProbeOutcome::Failed(IssueCode::ReadFailed)
            };
        }
    };
    if raw_handle.is_invalid() {
        return PidProbeOutcome::Failed(IssueCode::ReadFailed);
    }
    // SAFETY: `raw_handle` is an owned process handle validated non-invalid.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw_handle.0) };
    let h = HANDLE(handle.as_raw_handle());

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `h` has `PROCESS_QUERY_LIMITED_INFORMATION` and all output pointers are valid.
    if let Err(err) =
        unsafe { GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user) }
    {
        let code = win32_code(&err);
        return if code == ERROR_INVALID_PARAMETER.0 {
            PidProbeOutcome::Exited
        } else if code == ERROR_ACCESS_DENIED.0 {
            PidProbeOutcome::AccessDenied
        } else {
            PidProbeOutcome::Failed(IssueCode::ReadFailed)
        };
    }

    let mut exit_code: u32 = 0;
    // SAFETY: `h` has `PROCESS_QUERY_LIMITED_INFORMATION` and `exit_code` is writable.
    if let Err(err) = unsafe { GetExitCodeProcess(h, &mut exit_code) } {
        let code = win32_code(&err);
        return if code == ERROR_INVALID_PARAMETER.0 {
            PidProbeOutcome::Exited
        } else if code == ERROR_ACCESS_DENIED.0 {
            PidProbeOutcome::AccessDenied
        } else {
            PidProbeOutcome::Failed(IssueCode::ReadFailed)
        };
    }

    let exit_ticks = filetime_to_u64(exit);
    if exit_ticks != 0 || exit_code != STILL_ACTIVE.0 as u32 {
        return PidProbeOutcome::Exited;
    }

    let start_time_ticks = filetime_to_u64(creation);
    if start_time_ticks == 0 {
        return PidProbeOutcome::Failed(IssueCode::MalformedData);
    }

    let Some(cpu_ticks) = filetime_to_u64(kernel).checked_add(filetime_to_u64(user)) else {
        return PidProbeOutcome::Failed(IssueCode::MalformedData);
    };

    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `h` has `PROCESS_QUERY_LIMITED_INFORMATION` and `pmc.cb` equals the struct size.
    let mem_ok = unsafe {
        K32GetProcessMemoryInfo(h, &mut pmc, size_of::<PROCESS_MEMORY_COUNTERS>() as u32)
    };
    if !mem_ok.as_bool() {
        let err = windows::core::Error::from_thread();
        let code = win32_code(&err);
        // Check whether the process exited concurrently while reading working set counters.
        let mut latest_exit: u32 = 0;
        if code == ERROR_INVALID_PARAMETER.0
            || (unsafe { GetExitCodeProcess(h, &mut latest_exit) }.is_ok()
                && latest_exit != STILL_ACTIVE.0 as u32)
        {
            return PidProbeOutcome::Exited;
        }
        return if code == ERROR_ACCESS_DENIED.0 {
            PidProbeOutcome::AccessDenied
        } else {
            PidProbeOutcome::Failed(IssueCode::ReadFailed)
        };
    }
    let memory_bytes = (pmc.WorkingSetSize as u64).min(MAX_SAFE_INTEGER);

    let name = sanitize_process_name_bounded(toolhelp_exe).or_else(|| {
        query_process_image_basename(&handle).and_then(|raw| sanitize_process_name_bounded(&raw))
    });
    let Some(name) = name else {
        return PidProbeOutcome::Failed(IssueCode::MalformedData);
    };

    PidProbeOutcome::Live(RawProcessSample {
        key: ProcessKey {
            pid,
            start_time_ticks,
        },
        name,
        cpu_ticks,
        memory_bytes,
    })
}

#[derive(Default)]
pub(super) struct BaselineState {
    demand_revision: u64,
    visibility_generation: u64,
    sampled_at_mono: Option<Instant>,
    ticks_by_process: HashMap<ProcessKey, u64>,
    cache: Option<(Instant, ProcessesSnapshot)>,
}

impl BaselineState {
    pub(super) fn record_inventory(
        &mut self,
        raw: RawProcessInventory,
        now_mono: Instant,
        sampled_at: String,
    ) -> ProcessesSnapshot {
        let comparison_interval = self.sampled_at_mono.and_then(|previous| {
            let interval = now_mono.saturating_duration_since(previous);
            (interval <= super::BASELINE_MAX_AGE).then_some(interval)
        });
        let zero_delta = comparison_interval == Some(Duration::ZERO);
        let mut next_ticks = HashMap::with_capacity(raw.samples.len());
        let mut entries = Vec::with_capacity(raw.samples.len());

        for sample in raw.samples {
            let id = format!("{}:{}", sample.key.pid, sample.key.start_time_ticks);
            let (cpu_status, cpu_percent, cpu_issue, stored_ticks) = if let Some(interval) =
                comparison_interval
                && let Some(&previous_ticks) = self.ticks_by_process.get(&sample.key)
            {
                let elapsed_ns = interval.as_nanos();
                if elapsed_ns == 0 {
                    (
                        Status::Unavailable,
                        None,
                        Some(IssueCode::NoTimeDelta),
                        previous_ticks,
                    )
                } else if let Some(delta_ticks) = sample.cpu_ticks.checked_sub(previous_ticks) {
                    if delta_ticks == 0 {
                        (Status::Ready, Some(0.0), None, sample.cpu_ticks)
                    } else {
                        let denom = elapsed_ns
                            .saturating_mul(u128::from(raw.host.clk_tck))
                            .saturating_mul(u128::from(raw.host.logical_cores));
                        let numer = u128::from(delta_ticks).saturating_mul(100_000_000_000u128);
                        if denom == 0 {
                            (
                                Status::Unavailable,
                                None,
                                Some(IssueCode::MalformedData),
                                sample.cpu_ticks,
                            )
                        } else {
                            let percent = ((numer as f64) / (denom as f64)).clamp(0.0, 100.0);
                            (Status::Ready, Some(percent), None, sample.cpu_ticks)
                        }
                    }
                } else {
                    (
                        Status::Initializing,
                        None,
                        Some(IssueCode::CountersReset),
                        sample.cpu_ticks,
                    )
                }
            } else {
                (Status::Initializing, None, None, sample.cpu_ticks)
            };

            next_ticks.insert(sample.key, stored_ticks);
            entries.push(ProcessEntry {
                id,
                pid: sample.key.pid,
                name: sample.name,
                cpu_status,
                cpu_percent,
                cpu_issue,
                memory_bytes: sample.memory_bytes,
            });
        }

        if !zero_delta {
            self.sampled_at_mono = Some(now_mono);
        }
        self.ticks_by_process = next_ticks;

        ProcessesSnapshot {
            sampled_at,
            status: Status::Ready,
            processes: Some(Arc::from(entries)),
            truncated: raw.truncated,
            issue: raw.issue,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Demand {
    selected: bool,
    revision: u64,
}

pub(super) struct ProcessSampler {
    demand: watch::Sender<Demand>,
    state: Mutex<BaselineState>,
    scan_gate: Arc<Semaphore>,
    probe: Arc<dyn ProcessProbe>,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self {
            demand: watch::Sender::new(Demand::default()),
            state: Mutex::default(),
            scan_gate: Arc::new(Semaphore::new(1)),
            probe: Arc::new(WindowsProcessProbe),
        }
    }
}

impl ProcessSampler {
    #[cfg(test)]
    pub(super) fn with_probe(probe: Arc<dyn ProcessProbe>) -> Self {
        Self {
            probe,
            ..Self::default()
        }
    }

    pub(super) fn select(&self, selected: bool) {
        let changed = self.demand.send_if_modified(|current| {
            if current.selected == selected {
                return false;
            }
            current.revision += 1;
            current.selected = selected;
            true
        });
        if changed
            && !selected
            && let Ok(mut state) = self.state.try_lock()
        {
            let revision = self.demand.borrow().revision;
            *state = BaselineState {
                demand_revision: revision,
                ..BaselineState::default()
            };
        }
    }

    pub(super) async fn invalidate_cache(&self) {
        self.state.lock().await.cache = None;
    }

    pub(super) fn timeout_snapshot(&self) -> Option<ProcessesSnapshot> {
        if !self.demand.borrow().selected {
            return None;
        }
        let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
        Some(ProcessesSnapshot::unavailable(
            sampled_at,
            IssueCode::ReadFailed,
        ))
    }

    pub(super) async fn sample(
        &self,
        requested_at: Instant,
        visibility_generation: u64,
    ) -> Option<ProcessesSnapshot> {
        let mut changes = self.demand.subscribe();
        let demand = *changes.borrow_and_update();
        if !demand.selected {
            return None;
        }
        race(
            async {
                let mut state = self.state.lock().await;
                if state.demand_revision != demand.revision
                    || state.visibility_generation != visibility_generation
                {
                    *state = BaselineState {
                        demand_revision: demand.revision,
                        visibility_generation,
                        ..BaselineState::default()
                    };
                }
                if let Some((cached_at, snapshot)) = &state.cache
                    && requested_at.saturating_duration_since(*cached_at) < super::COALESCE_FOR
                {
                    return Some(snapshot.clone());
                }

                let Ok(permit) = Arc::clone(&self.scan_gate).try_acquire_owned() else {
                    let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
                    state.sampled_at_mono = None;
                    state.ticks_by_process.clear();
                    let snapshot =
                        ProcessesSnapshot::unavailable(sampled_at, IssueCode::ReadFailed);
                    state.cache = Some((requested_at, snapshot.clone()));
                    return Some(snapshot);
                };

                let probe = Arc::clone(&self.probe);
                let scan_changes = self.demand.subscribe();
                let job = async_runtime::spawn_blocking(move || {
                    let _permit = permit;
                    let deadline = Instant::now() + PROCESS_SCAN_TIMEOUT;
                    let cancelled = || *scan_changes.borrow() != demand;
                    let raw = probe.scan(deadline, &cancelled)?;
                    let now_mono = Instant::now();
                    let sampled_at = OffsetDateTime::now_utc()
                        .format(&Rfc3339)
                        .map_err(|_| DataIssue::new(Source::Processes, IssueCode::ReadFailed))?;
                    Ok::<_, DataIssue>((raw, now_mono, sampled_at))
                });

                let outcome = timeout(PROCESS_SCAN_TIMEOUT, job).await;
                if *self.demand.borrow() != demand {
                    *state = BaselineState {
                        demand_revision: self.demand.borrow().revision,
                        ..BaselineState::default()
                    };
                    return None;
                }

                let snapshot = match outcome {
                    Ok(Ok(Ok((raw, now_mono, sampled_at)))) => {
                        state.record_inventory(raw, now_mono, sampled_at)
                    }
                    Ok(Ok(Err(issue))) => {
                        state.sampled_at_mono = None;
                        state.ticks_by_process.clear();
                        let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
                        ProcessesSnapshot::unavailable_issue(sampled_at, issue)
                    }
                    Ok(Err(_)) | Err(_) => {
                        state.sampled_at_mono = None;
                        state.ticks_by_process.clear();
                        let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
                        ProcessesSnapshot::unavailable(sampled_at, IssueCode::ReadFailed)
                    }
                };
                state.cache = Some((requested_at, snapshot.clone()));
                Some(snapshot)
            },
            async {
                let _ = changes.changed().await;
                None
            },
        )
        .await
    }
}
