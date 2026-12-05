use std::{
    collections::HashMap,
    ffi::CStr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_lite::future::race;
use rustix::{
    fs::{Dir, FileType, Mode, OFlags, fstat, open, openat},
    io::{Errno, read as fd_read},
};
use serde::Serialize;
use tauri::async_runtime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    time::timeout,
};

use super::{
    DataIssue, IssueCode, Source, Status,
    procfs::{MAX_SAFE_INTEGER, parse_u64, read_logical_cores},
    sysfs::sanitize_label,
};

const MAX_PROC_DIR_ENTRIES: usize = 16_384;
pub(super) const MAX_PROCESSES: usize = 4_096;
pub(super) const STAT_FILE_LIMIT: usize = 4_096;
pub(super) const COMM_BYTES: usize = 64;
const BUDGET_CHECK_STRIDE: usize = 64;
pub(super) const PROCESS_SCAN_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) const PROC_DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
pub(super) const PIN_PID_DIR_FLAGS: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
pub(super) const STAT_FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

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

#[derive(Clone, Copy, Debug)]
pub(super) struct HostConstants {
    pub(super) clk_tck: u64,
    pub(super) page_size: u64,
    pub(super) logical_cores: u32,
}

impl HostConstants {
    pub(super) fn detect(proc_root: &Path) -> Result<Self, IssueCode> {
        let clk_tck = sysconf_positive(libc::_SC_CLK_TCK)?;
        let page_size = sysconf_positive(libc::_SC_PAGESIZE)?;
        let logical_cores = read_logical_cores(proc_root)
            .filter(|&cores| cores > 0)
            .ok_or(IssueCode::MalformedData)?;
        Ok(Self {
            clk_tck,
            page_size,
            logical_cores,
        })
    }
}

fn sysconf_positive(name: libc::c_int) -> Result<u64, IssueCode> {
    // SAFETY: `sysconf` is a standard thread-safe POSIX query for kernel constants.
    let value = unsafe { libc::sysconf(name) };
    u64::try_from(value)
        .ok()
        .filter(|&v| v > 0)
        .ok_or(IssueCode::MalformedData)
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

struct LinuxProcessProbe {
    proc_root: PathBuf,
}

impl Default for LinuxProcessProbe {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
        }
    }
}

impl ProcessProbe for LinuxProcessProbe {
    fn scan(
        &self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RawProcessInventory, DataIssue> {
        let host = HostConstants::detect(&self.proc_root)
            .map_err(|code| DataIssue::new(Source::Processes, code))?;
        scan_proc_root(&self.proc_root, host, deadline, cancelled, None)
    }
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

fn check_budget(deadline: Instant, cancelled: &dyn Fn() -> bool) -> Result<(), DataIssue> {
    if cancelled() || Instant::now() >= deadline {
        Err(DataIssue::new(Source::Processes, IssueCode::ReadFailed))
    } else {
        Ok(())
    }
}

pub(super) fn scan_proc_root(
    proc_root: &Path,
    host: HostConstants,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
    on_visit: Option<&dyn Fn(u32)>,
) -> Result<RawProcessInventory, DataIssue> {
    check_budget(deadline, cancelled)?;
    let proc_dir = open(proc_root, PROC_DIR_FLAGS, Mode::empty())
        .map_err(|err| DataIssue::new(Source::Processes, proc_errno(err)))?;
    let entries = Dir::read_from(&proc_dir)
        .map_err(|err| DataIssue::new(Source::Processes, proc_errno(err)))?;

    let mut issues = ScanIssues::default();
    let mut truncated = false;
    let mut pids = Vec::new();
    for (entry_index, entry) in entries.enumerate() {
        if entry_index.is_multiple_of(BUDGET_CHECK_STRIDE) {
            check_budget(deadline, cancelled)?;
        }
        if entry_index >= MAX_PROC_DIR_ENTRIES {
            truncated = true;
            issues.add(IssueCode::LimitReached, 1);
            break;
        }
        let entry = entry.map_err(|err| DataIssue::new(Source::Processes, proc_errno(err)))?;
        if let Some(pid) = parse_canonical_pid(entry.file_name().to_bytes()) {
            pids.push(pid);
        }
    }

    pids.sort_unstable();
    pids.dedup();
    if pids.len() > MAX_PROCESSES {
        let excess = u32::try_from(pids.len() - MAX_PROCESSES).unwrap_or(u32::MAX);
        pids.truncate(MAX_PROCESSES);
        truncated = true;
        issues.add(IssueCode::LimitReached, excess);
    }

    let mut samples = Vec::with_capacity(pids.len());
    let mut pid_buf = [0u8; 16];
    let mut stat_buf = [0u8; STAT_FILE_LIMIT + 1];

    for (idx, pid) in pids.into_iter().enumerate() {
        if idx.is_multiple_of(BUDGET_CHECK_STRIDE) {
            check_budget(deadline, cancelled)?;
        }
        if let Some(hook) = on_visit {
            hook(pid);
        }
        let pid_cstr = format_pid_cstr(pid, &mut pid_buf);
        let pid_dir = match openat(&proc_dir, pid_cstr, PIN_PID_DIR_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::SRCH) => continue,
            Err(Errno::ACCESS | Errno::PERM) => {
                issues.add(IssueCode::PermissionDenied, 1);
                continue;
            }
            Err(Errno::LOOP | Errno::NOTDIR) => {
                issues.add(IssueCode::MalformedData, 1);
                continue;
            }
            Err(_) => {
                issues.add(IssueCode::ReadFailed, 1);
                continue;
            }
        };

        let stat_fd = match openat(&pid_dir, c"stat", STAT_FILE_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::SRCH) => continue,
            Err(Errno::ACCESS | Errno::PERM) => {
                issues.add(IssueCode::PermissionDenied, 1);
                continue;
            }
            Err(Errno::LOOP | Errno::ISDIR) => {
                issues.add(IssueCode::MalformedData, 1);
                continue;
            }
            Err(_) => {
                issues.add(IssueCode::ReadFailed, 1);
                continue;
            }
        };

        match fstat(&stat_fd) {
            Ok(meta) if FileType::from_raw_mode(meta.st_mode) == FileType::RegularFile => {}
            Ok(_) => {
                issues.add(IssueCode::MalformedData, 1);
                continue;
            }
            Err(Errno::NOENT | Errno::SRCH) => continue,
            Err(Errno::ACCESS | Errno::PERM) => {
                issues.add(IssueCode::PermissionDenied, 1);
                continue;
            }
            Err(_) => {
                issues.add(IssueCode::ReadFailed, 1);
                continue;
            }
        }

        let len = match read_bounded(&stat_fd, &mut stat_buf) {
            Ok(Some(len)) => len,
            Ok(None) => continue,
            Err(code) => {
                issues.add(code, 1);
                continue;
            }
        };
        if len > STAT_FILE_LIMIT {
            issues.add(IssueCode::LimitReached, 1);
            continue;
        }

        match parse_proc_stat_sample(pid, &stat_buf[..len], host.page_size) {
            Ok(Some(sample)) => samples.push(sample),
            Ok(None) => {}
            Err(code) => issues.add(code, 1),
        }
    }

    let issue = issues.into_issue();
    if samples.is_empty()
        && let Some(issue) = issue
    {
        return Err(issue);
    }

    Ok(RawProcessInventory {
        host,
        samples,
        truncated,
        issue,
    })
}

pub(super) struct ParsedProcStat<'a> {
    pub(super) raw_comm: &'a [u8],
    pub(super) sanitized_name: String,
    pub(super) state: char,
    pub(super) ppid: u32,
    pub(super) pgrp: u32,
    pub(super) utime: u64,
    pub(super) stime: u64,
    pub(super) start_time_ticks: u64,
    pub(super) vsize: u64,
    pub(super) rss_pages: u64,
}

pub(super) fn is_kernel_thread(pid: u32, ppid: u32, vsize: u64) -> bool {
    (pid == 2 || ppid == 2) && vsize == 0
}

pub(super) fn read_bounded(
    stat_fd: &rustix::fd::OwnedFd,
    buf: &mut [u8],
) -> Result<Option<usize>, IssueCode> {
    let mut total = 0;
    while total < buf.len() {
        match fd_read(stat_fd, &mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(Errno::INTR) => continue,
            Err(Errno::NOENT | Errno::SRCH) => return Ok(None),
            Err(Errno::ACCESS | Errno::PERM) => return Err(IssueCode::PermissionDenied),
            Err(_) => return Err(IssueCode::ReadFailed),
        }
    }
    Ok(Some(total))
}

pub(super) fn parse_proc_stat(
    expected_pid: u32,
    bytes: &[u8],
) -> Result<ParsedProcStat<'_>, IssueCode> {
    let lparen = bytes
        .iter()
        .position(|&b| b == b'(')
        .ok_or(IssueCode::MalformedData)?;
    if parse_canonical_pid(bytes[..lparen].trim_ascii()) != Some(expected_pid) {
        return Err(IssueCode::MalformedData);
    }
    let rparen = bytes
        .windows(2)
        .rposition(|w| w == b") ")
        .filter(|&rparen| rparen > lparen)
        .ok_or(IssueCode::MalformedData)?;
    let raw_comm = &bytes[lparen + 1..rparen];
    if raw_comm.is_empty() || raw_comm.len() > COMM_BYTES {
        return Err(IssueCode::MalformedData);
    }
    let sanitized_name = sanitize_label(&String::from_utf8_lossy(raw_comm));
    if sanitized_name.is_empty() {
        return Err(IssueCode::MalformedData);
    }

    let after = std::str::from_utf8(&bytes[rparen + 2..]).map_err(|_| IssueCode::MalformedData)?;
    let mut fields = after.split_ascii_whitespace();
    let state_token = fields.next().ok_or(IssueCode::MalformedData)?;
    if state_token.len() != 1 || !state_token.as_bytes()[0].is_ascii_graphic() {
        return Err(IssueCode::MalformedData);
    }
    let state = state_token.as_bytes()[0] as char;
    let ppid = parse_u32_pid(fields.next())?;
    let pgrp = parse_u32_pid(fields.next())?;
    for _ in 0..8 {
        fields.next().ok_or(IssueCode::MalformedData)?;
    }
    let utime = parse_u64(fields.next())?;
    let stime = parse_u64(fields.next())?;
    for _ in 0..6 {
        fields.next().ok_or(IssueCode::MalformedData)?;
    }
    let start_time_ticks = parse_u64(fields.next())?;
    let vsize = parse_u64(fields.next())?;
    let rss_pages = parse_u64(fields.next())?;

    Ok(ParsedProcStat {
        raw_comm,
        sanitized_name,
        state,
        ppid,
        pgrp,
        utime,
        stime,
        start_time_ticks,
        vsize,
        rss_pages,
    })
}

fn parse_proc_stat_sample(
    expected_pid: u32,
    bytes: &[u8],
    page_size: u64,
) -> Result<Option<RawProcessSample>, IssueCode> {
    let stat = parse_proc_stat(expected_pid, bytes)?;

    // Exclude Linux kernel threads and dead/zombie tasks from live process inventory.
    if is_kernel_thread(expected_pid, stat.ppid, stat.vsize) || matches!(stat.state, 'Z' | 'X') {
        return Ok(None);
    }

    let cpu_ticks = stat
        .utime
        .checked_add(stat.stime)
        .ok_or(IssueCode::MalformedData)?;
    let memory_bytes = stat
        .rss_pages
        .checked_mul(page_size)
        .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
        .ok_or(IssueCode::MalformedData)?;

    Ok(Some(RawProcessSample {
        key: ProcessKey {
            pid: expected_pid,
            start_time_ticks: stat.start_time_ticks,
        },
        name: stat.sanitized_name,
        cpu_ticks,
        memory_bytes,
    }))
}

pub(super) fn parse_canonical_pid(bytes: &[u8]) -> Option<u32> {
    let (&first, rest) = bytes.split_first()?;
    if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let pid = std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()?;
    (pid <= i32::MAX as u32).then_some(pid)
}

fn parse_u32_pid(raw: Option<&str>) -> Result<u32, IssueCode> {
    let value = parse_u64(raw)?;
    u32::try_from(value)
        .ok()
        .filter(|&pid| pid <= i32::MAX as u32)
        .ok_or(IssueCode::MalformedData)
}

pub(super) fn format_pid_cstr(pid: u32, buf: &mut [u8; 16]) -> &CStr {
    let mut tmp = [0u8; 12];
    let mut n = pid;
    let mut idx = tmp.len();
    loop {
        idx -= 1;
        tmp[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let len = tmp.len() - idx;
    buf[..len].copy_from_slice(&tmp[idx..]);
    buf[len] = 0;
    CStr::from_bytes_with_nul(&buf[..=len]).expect("decimal digits contain no interior NUL")
}

fn proc_errno(error: Errno) -> IssueCode {
    match error {
        Errno::NOENT | Errno::NOTDIR => IssueCode::SourceMissing,
        Errno::ACCESS | Errno::PERM => IssueCode::PermissionDenied,
        Errno::LOOP => IssueCode::MalformedData,
        _ => IssueCode::ReadFailed,
    }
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
            probe: Arc::new(LinuxProcessProbe::default()),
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

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{PermissionsExt, symlink},
        sync::{
            Barrier,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use super::*;

    struct RestorePermissions(PathBuf);

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, Permissions::from_mode(0o755));
        }
    }

    struct RootProbe {
        root: PathBuf,
        host: HostConstants,
        calls: Arc<AtomicUsize>,
    }

    impl ProcessProbe for RootProbe {
        fn scan(
            &self,
            deadline: Instant,
            cancelled: &dyn Fn() -> bool,
        ) -> Result<RawProcessInventory, DataIssue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            scan_proc_root(&self.root, self.host, deadline, cancelled, None)
        }
    }

    struct StatFixture<'a> {
        pid: u32,
        comm: &'a str,
        state: char,
        ppid: u32,
        utime: u64,
        stime: u64,
        cutime: u64,
        cstime: u64,
        starttime: u64,
        vsize: u64,
        rss_pages: i64,
    }

    impl Default for StatFixture<'_> {
        fn default() -> Self {
            Self {
                pid: 1,
                comm: "proc",
                state: 'S',
                ppid: 1,
                utime: 0,
                stime: 0,
                cutime: 0,
                cstime: 0,
                starttime: 100,
                vsize: 4096,
                rss_pages: 10,
            }
        }
    }

    fn write_stat_entry(root: &Path, dir_pid: u32, s: StatFixture<'_>) {
        let dir = root.join(dir_pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let line = format!(
            "{} ({}) {} {} 1 1 0 -1 4194304 0 0 0 0 {} {} {} {} 20 0 1 0 {} {} {} \
             18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
            s.pid,
            s.comm,
            s.state,
            s.ppid,
            s.utime,
            s.stime,
            s.cutime,
            s.cstime,
            s.starttime,
            s.vsize,
            s.rss_pages,
        );
        fs::write(dir.join("stat"), line).unwrap();
    }

    fn test_host(logical_cores: u32) -> HostConstants {
        HostConstants {
            clk_tck: 100,
            page_size: 4096,
            logical_cores,
        }
    }

    #[test]
    fn unselected_process_sampler_stays_idle_and_clears_state_on_deselect() {
        async_runtime::block_on(async {
            let root = tempfile::tempdir().unwrap();
            write_stat_entry(
                root.path(),
                100,
                StatFixture {
                    pid: 100,
                    comm: "worker",
                    utime: 10,
                    stime: 5,
                    starttime: 500,
                    rss_pages: 100,
                    ..Default::default()
                },
            );
            let calls = Arc::new(AtomicUsize::new(0));
            struct CountingProbe {
                root: PathBuf,
                calls: Arc<AtomicUsize>,
            }
            impl ProcessProbe for CountingProbe {
                fn scan(
                    &self,
                    deadline: Instant,
                    cancelled: &dyn Fn() -> bool,
                ) -> Result<RawProcessInventory, DataIssue> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    scan_proc_root(&self.root, test_host(4), deadline, cancelled, None)
                }
            }

            let sampler = ProcessSampler::with_probe(Arc::new(CountingProbe {
                root: root.path().to_path_buf(),
                calls: Arc::clone(&calls),
            }));
            assert!(sampler.sample(Instant::now(), 0).await.is_none());
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            sampler.select(true);
            let t0 = Instant::now();
            let first = sampler.sample(t0, 0).await.unwrap();
            assert_eq!(first.status, Status::Ready);
            assert_eq!(
                first.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            sampler.select(false);
            assert!(
                sampler
                    .sample(t0 + Duration::from_secs(2), 0)
                    .await
                    .is_none()
            );

            // Re-enabling starts fresh with Initializing instead of reusing old ticks.
            sampler.select(true);
            let third = sampler
                .sample(t0 + Duration::from_secs(2), 0)
                .await
                .unwrap();
            assert_eq!(
                third.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn first_sample_normalizes_cpu_across_cores_ignores_children_and_distinguishes_zero_and_pid_reuse()
     {
        let root = tempfile::tempdir().unwrap();
        // Kernel thread (pid 2 and child ppid 2 with vsize 0) must be excluded.
        write_stat_entry(
            root.path(),
            2,
            StatFixture {
                pid: 2,
                comm: "kthreadd",
                ppid: 0,
                utime: 10,
                starttime: 0,
                vsize: 0,
                rss_pages: 0,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            12,
            StatFixture {
                pid: 12,
                comm: "kworker/0:1",
                state: 'I',
                ppid: 2,
                utime: 10,
                starttime: 5,
                vsize: 0,
                rss_pages: 0,
                ..Default::default()
            },
        );
        // PID 1 (starttime 0) and user-space zombie (ppid != 2, vsize 0, rss 0) are retained.
        write_stat_entry(
            root.path(),
            1,
            StatFixture {
                pid: 1,
                comm: "systemd",
                ppid: 0,
                utime: 50,
                stime: 10,
                cutime: 999,
                cstime: 999,
                starttime: 0,
                vsize: 65536,
                rss_pages: 1024,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            4200,
            StatFixture {
                pid: 4200,
                comm: "devos-worker",
                state: 'R',
                utime: 100,
                stime: 20,
                cutime: 500,
                cstime: 500,
                starttime: 1000,
                vsize: 32768,
                rss_pages: 250,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            4201,
            StatFixture {
                pid: 4201,
                comm: "tiny-proc",
                state: 'S',
                utime: 5,
                stime: 5,
                starttime: 1200,
                vsize: 0,
                rss_pages: 0,
                ..Default::default()
            },
        );
        // Dead and zombie processes ('Z' / 'X') are excluded from the live inventory.
        write_stat_entry(
            root.path(),
            4202,
            StatFixture {
                pid: 4202,
                comm: "zombie-child",
                state: 'Z',
                utime: 5,
                stime: 5,
                starttime: 1201,
                vsize: 0,
                rss_pages: 0,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            4203,
            StatFixture {
                pid: 4203,
                comm: "dead-child",
                state: 'X',
                utime: 5,
                stime: 5,
                starttime: 1202,
                vsize: 0,
                rss_pages: 0,
                ..Default::default()
            },
        );

        let host = test_host(4);
        let t0 = Instant::now();
        let raw0 = scan_proc_root(
            root.path(),
            host,
            t0 + Duration::from_secs(1),
            &|| false,
            None,
        )
        .unwrap();
        let mut state = BaselineState::default();
        let snap0 = state.record_inventory(raw0, t0, "2026-12-05T00:00:00Z".into());
        let rows0 = snap0.processes.as_ref().unwrap();
        assert_eq!(rows0.len(), 3);
        assert_eq!(rows0[0].id, "1:0");
        assert_eq!(rows0[0].cpu_status, Status::Initializing);
        assert_eq!(rows0[0].cpu_percent, None);
        assert_eq!(rows0[0].memory_bytes, 1024 * 4096);
        assert_eq!(rows0[1].id, "4200:1000");
        assert_eq!(rows0[2].id, "4201:1200");
        assert_eq!(rows0[2].memory_bytes, 0);

        // Second sample after 2s across 4 cores (capacity = 2s * 100 * 4 = 800 ticks):
        // - PID 1: +80 self ticks (+9000 cutime ignored) => 80 / 800 * 100 = 10.0%
        // - PID 4200: +0 ticks => measured 0.0%
        // - PID 4201: replaced by a new process reusing PID 4201 with starttime 2050 => Initializing
        write_stat_entry(
            root.path(),
            1,
            StatFixture {
                pid: 1,
                comm: "systemd",
                ppid: 0,
                utime: 110,
                stime: 30,
                cutime: 9999,
                cstime: 9999,
                starttime: 0,
                vsize: 65536,
                rss_pages: 1024,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            4200,
            StatFixture {
                pid: 4200,
                comm: "devos-worker",
                utime: 100,
                stime: 20,
                starttime: 1000,
                vsize: 32768,
                rss_pages: 250,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            4201,
            StatFixture {
                pid: 4201,
                comm: "reused-proc",
                utime: 50,
                stime: 10,
                starttime: 2050,
                vsize: 16384,
                rss_pages: 10,
                ..Default::default()
            },
        );

        let t1 = t0 + Duration::from_secs(2);
        let raw1 = scan_proc_root(
            root.path(),
            host,
            t1 + Duration::from_secs(1),
            &|| false,
            None,
        )
        .unwrap();
        let snap1 = state.record_inventory(raw1, t1, "2026-12-05T00:00:02Z".into());
        let rows1 = snap1.processes.as_ref().unwrap();
        assert_eq!(rows1[0].cpu_status, Status::Ready);
        assert_eq!(rows1[0].cpu_percent, Some(10.0));
        assert_eq!(rows1[1].cpu_status, Status::Ready);
        assert_eq!(rows1[1].cpu_percent, Some(0.0));
        assert_eq!(rows1[2].id, "4201:2050");
        assert_eq!(rows1[2].cpu_status, Status::Initializing);
        assert_eq!(rows1[2].cpu_percent, None);
        assert_eq!(rows1[2].cpu_issue, None);

        // Verify JSON payload excludes cmdline, environ, exe, cwd, uid, and gid.
        let json = serde_json::to_value(&snap1).unwrap();
        let serialized_row = json["processes"][0].as_object().unwrap();
        assert_eq!(serialized_row.len(), 7);
        for key in [
            "id",
            "pid",
            "name",
            "cpuStatus",
            "cpuPercent",
            "cpuIssue",
            "memoryBytes",
        ] {
            assert!(serialized_row.contains_key(key));
        }
    }

    #[test]
    fn comm_sanitization_and_malformed_or_oversized_records_keep_siblings_valid() {
        let root = tempfile::tempdir().unwrap();
        // Valid comm with spaces, nested ')', control char, and Unicode bidi override.
        write_stat_entry(
            root.path(),
            10,
            StatFixture {
                pid: 10,
                comm: "my ) \x07\u{202e}worker",
                utime: 1,
                ..Default::default()
            },
        );
        // Symlinked PID directory (must be rejected with ELOOP -> MalformedData).
        symlink(root.path().join("10"), root.path().join("11")).unwrap();
        // Directory named "stat" instead of regular file.
        fs::create_dir_all(root.path().join("12/stat")).unwrap();
        // Mismatched internal PID.
        write_stat_entry(
            root.path(),
            13,
            StatFixture {
                pid: 999,
                comm: "wrong-pid",
                ..Default::default()
            },
        );
        // Negative RSS pages.
        write_stat_entry(
            root.path(),
            14,
            StatFixture {
                pid: 14,
                comm: "neg-rss",
                rss_pages: -5,
                ..Default::default()
            },
        );
        // Oversized comm (> 64 bytes).
        let long_comm = "a".repeat(65);
        write_stat_entry(
            root.path(),
            15,
            StatFixture {
                pid: 15,
                comm: &long_comm,
                ..Default::default()
            },
        );
        // Empty comm after sanitization.
        write_stat_entry(
            root.path(),
            16,
            StatFixture {
                pid: 16,
                comm: "\x07\x08",
                ..Default::default()
            },
        );
        // Leading-zero non-canonical entry "017" and non-numeric entry "self" must be ignored.
        write_stat_entry(
            root.path(),
            17,
            StatFixture {
                pid: 17,
                comm: "ok",
                ..Default::default()
            },
        );
        fs::rename(root.path().join("17"), root.path().join("017")).unwrap();
        fs::create_dir_all(root.path().join("self")).unwrap();
        // Oversized stat file (> 4096 bytes) triggers LimitReached which outranks MalformedData.
        let big_dir = root.path().join("18");
        fs::create_dir_all(&big_dir).unwrap();
        fs::write(big_dir.join("stat"), vec![b'1'; STAT_FILE_LIMIT + 10]).unwrap();

        let raw = scan_proc_root(
            root.path(),
            test_host(2),
            Instant::now() + Duration::from_secs(1),
            &|| false,
            None,
        )
        .unwrap();
        assert_eq!(raw.samples.len(), 1);
        assert_eq!(raw.samples[0].key.pid, 10);
        assert_eq!(raw.samples[0].name, "my ) \\u{202e}worker");
        assert_eq!(
            raw.issue,
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::LimitReached,
                affected_count: 1,
            })
        );
    }

    #[test]
    fn mid_read_process_exit_is_silent_and_prunes_baseline() {
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            10,
            StatFixture {
                pid: 10,
                comm: "steady",
                utime: 10,
                starttime: 50,
                rss_pages: 5,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            20,
            StatFixture {
                pid: 20,
                comm: "ephemeral",
                utime: 20,
                starttime: 60,
                rss_pages: 5,
                ..Default::default()
            },
        );

        let host = test_host(2);
        let t0 = Instant::now();
        let mut state = BaselineState::default();
        let raw0 = scan_proc_root(
            root.path(),
            host,
            t0 + Duration::from_secs(1),
            &|| false,
            None,
        )
        .unwrap();
        let snap0 = state.record_inventory(raw0, t0, "2026-12-05T00:00:00Z".into());
        assert_eq!(snap0.processes.as_ref().unwrap().len(), 2);
        assert!(state.ticks_by_process.contains_key(&ProcessKey {
            pid: 20,
            start_time_ticks: 60
        }));

        // Delete PID 20 right as scan visits it.
        let path_for_hook = root.path().to_path_buf();
        let t1 = t0 + Duration::from_secs(1);
        let raw1 = scan_proc_root(
            root.path(),
            host,
            t1 + Duration::from_secs(1),
            &|| false,
            Some(&|pid| {
                if pid == 20 {
                    let _ = fs::remove_dir_all(path_for_hook.join("20"));
                }
            }),
        )
        .unwrap();
        let snap1 = state.record_inventory(raw1, t1, "2026-12-05T00:00:01Z".into());
        assert_eq!(snap1.status, Status::Ready);
        assert_eq!(snap1.issue, None);
        let rows = snap1.processes.as_ref().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, 10);
        assert!(!state.ticks_by_process.contains_key(&ProcessKey {
            pid: 20,
            start_time_ticks: 60
        }));
    }

    #[test]
    fn permission_denial_handles_partial_and_total_failure() {
        let root = tempfile::tempdir().unwrap();
        let host = test_host(2);
        let deadline = Instant::now() + Duration::from_secs(1);

        // 1. Mixed readable + denied PIDs.
        write_stat_entry(
            root.path(),
            10,
            StatFixture {
                pid: 10,
                comm: "visible",
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            20,
            StatFixture {
                pid: 20,
                comm: "secret",
                ..Default::default()
            },
        );
        let denied_dir = root.path().join("20");
        let _guard_pid = RestorePermissions(denied_dir.clone());
        fs::set_permissions(&denied_dir, Permissions::from_mode(0o000)).unwrap();

        let mixed = scan_proc_root(root.path(), host, deadline, &|| false, None).unwrap();
        assert_eq!(mixed.samples.len(), 1);
        assert_eq!(
            mixed.issue,
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::PermissionDenied,
                affected_count: 1,
            })
        );

        // 2. All PIDs denied returns Err(PermissionDenied) -> snapshot Unavailable.
        fs::remove_dir_all(root.path().join("10")).unwrap();
        let err = scan_proc_root(root.path(), host, deadline, &|| false, None).unwrap_err();
        assert_eq!(err.code, IssueCode::PermissionDenied);
        drop(_guard_pid);

        // 3. Unreadable /proc root returns Err(PermissionDenied).
        let _guard_root = RestorePermissions(root.path().to_path_buf());
        fs::set_permissions(root.path(), Permissions::from_mode(0o000)).unwrap();
        let root_err = scan_proc_root(root.path(), host, deadline, &|| false, None).unwrap_err();
        assert_eq!(root_err.code, IssueCode::PermissionDenied);
    }

    #[test]
    fn counter_reset_zero_delta_stale_baseline_and_visibility_generation_reset() {
        let host = test_host(2);
        let sample = |ticks: u64| RawProcessInventory {
            host,
            samples: vec![RawProcessSample {
                key: ProcessKey {
                    pid: 50,
                    start_time_ticks: 900,
                },
                name: "app".into(),
                cpu_ticks: ticks,
                memory_bytes: 8192,
            }],
            truncated: false,
            issue: None,
        };

        let mut state = BaselineState::default();
        let t0 = Instant::now();
        let s0 = state.record_inventory(sample(200), t0, "t0".into());
        assert_eq!(
            s0.processes.as_ref().unwrap()[0].cpu_status,
            Status::Initializing
        );

        // Zero elapsed time -> NoTimeDelta.
        let s_zero = state.record_inventory(sample(210), t0, "t_zero".into());
        let row_zero = &s_zero.processes.as_ref().unwrap()[0];
        assert_eq!(row_zero.cpu_status, Status::Unavailable);
        assert_eq!(row_zero.cpu_issue, Some(IssueCode::NoTimeDelta));

        // Counter regression -> Initializing + CountersReset.
        let t1 = t0 + Duration::from_secs(1);
        let s_reset = state.record_inventory(sample(150), t1, "t1".into());
        let row_reset = &s_reset.processes.as_ref().unwrap()[0];
        assert_eq!(row_reset.cpu_status, Status::Initializing);
        assert_eq!(row_reset.cpu_issue, Some(IssueCode::CountersReset));

        // > 12s gap expires baseline -> Initializing without CountersReset.
        let t2 = t1 + Duration::from_secs(13);
        let s_expired = state.record_inventory(sample(300), t2, "t2".into());
        let row_expired = &s_expired.processes.as_ref().unwrap()[0];
        assert_eq!(row_expired.cpu_status, Status::Initializing);
        assert_eq!(row_expired.cpu_issue, None);

        // Adaptive visibility_generation bump clears cached snapshot and baselines.
        async_runtime::block_on(async {
            struct FixedProbe(RawProcessSample);
            impl ProcessProbe for FixedProbe {
                fn scan(
                    &self,
                    _deadline: Instant,
                    _cancelled: &dyn Fn() -> bool,
                ) -> Result<RawProcessInventory, DataIssue> {
                    Ok(RawProcessInventory {
                        host: test_host(2),
                        samples: vec![self.0.clone()],
                        truncated: false,
                        issue: None,
                    })
                }
            }
            let sampler = ProcessSampler::with_probe(Arc::new(FixedProbe(RawProcessSample {
                key: ProcessKey {
                    pid: 50,
                    start_time_ticks: 900,
                },
                name: "app".into(),
                cpu_ticks: 100,
                memory_bytes: 8192,
            })));
            sampler.select(true);
            let now = Instant::now();
            let a = sampler.sample(now, 0).await.unwrap();
            assert_eq!(
                a.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );
            let b = sampler
                .sample(now + Duration::from_secs(2), 0)
                .await
                .unwrap();
            assert_eq!(b.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);
            // Bumping visibility_generation resets baseline back to Initializing.
            let c = sampler
                .sample(now + Duration::from_secs(3), 1)
                .await
                .unwrap();
            assert_eq!(
                c.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );
        });
    }

    #[test]
    fn max_processes_truncates_deterministically_by_ascending_pid() {
        let root = tempfile::tempdir().unwrap();
        for pid in (1..=(MAX_PROCESSES as u32 + 5)).rev() {
            write_stat_entry(
                root.path(),
                pid,
                StatFixture {
                    pid,
                    comm: "p",
                    starttime: 10,
                    rss_pages: 1,
                    ..Default::default()
                },
            );
        }
        let raw = scan_proc_root(
            root.path(),
            test_host(2),
            Instant::now() + Duration::from_secs(5),
            &|| false,
            None,
        )
        .unwrap();
        assert!(raw.truncated);
        assert_eq!(raw.samples.len(), MAX_PROCESSES);
        assert_eq!(raw.samples.first().unwrap().key.pid, 1);
        assert_eq!(raw.samples.last().unwrap().key.pid as usize, MAX_PROCESSES);
        assert_eq!(
            raw.issue,
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::LimitReached,
                affected_count: 5,
            })
        );
    }

    #[test]
    fn hung_process_probe_times_out_without_spawning_duplicate_blocked_workers() {
        async_runtime::block_on(async {
            struct HungProbe {
                calls: Arc<AtomicUsize>,
                gate: Arc<Barrier>,
            }
            impl ProcessProbe for HungProbe {
                fn scan(
                    &self,
                    _deadline: Instant,
                    _cancelled: &dyn Fn() -> bool,
                ) -> Result<RawProcessInventory, DataIssue> {
                    if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        self.gate.wait();
                    }
                    Ok(RawProcessInventory {
                        host: test_host(2),
                        samples: Vec::new(),
                        truncated: false,
                        issue: None,
                    })
                }
            }
            let calls = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(Barrier::new(2));
            let sampler = ProcessSampler::with_probe(Arc::new(HungProbe {
                calls: Arc::clone(&calls),
                gate: Arc::clone(&gate),
            }));
            sampler.select(true);

            let t0 = Instant::now();
            let first = sampler.sample(t0, 0).await.unwrap();
            assert_eq!(first.status, Status::Unavailable);
            assert_eq!(first.processes, None);
            assert_eq!(first.issue.unwrap().code, IssueCode::ReadFailed);

            // While worker 1 still holds the 1-permit semaphore, a post-coalesce request fails fast.
            let second = sampler
                .sample(t0 + Duration::from_secs(2), 0)
                .await
                .unwrap();
            assert_eq!(second.status, Status::Unavailable);
            assert_eq!(second.issue.unwrap().code, IssueCode::ReadFailed);
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            // Release worker 1, wait for its permit drop, and confirm recovery after coalesce.
            gate.wait();
            while sampler.scan_gate.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
            let third = sampler
                .sample(t0 + Duration::from_secs(4), 0)
                .await
                .unwrap();
            assert_eq!(third.status, Status::Ready);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn pid_reuse_with_fewer_ticks_resets_to_initializing_and_prunes_old_key_across_async_scans() {
        let host = test_host(4);
        let t0 = Instant::now();
        let make_raw = |start_time_ticks, cpu_ticks| RawProcessInventory {
            host,
            samples: vec![RawProcessSample {
                key: ProcessKey {
                    pid: 4201,
                    start_time_ticks,
                },
                name: "reused".into(),
                cpu_ticks,
                memory_bytes: 4096,
            }],
            truncated: false,
            issue: None,
        };

        let mut baseline = BaselineState::default();
        let first_sync = baseline.record_inventory(make_raw(1200, 1000), t0, "t0".into());
        assert_eq!(
            first_sync.processes.as_ref().unwrap()[0].cpu_status,
            Status::Initializing
        );
        // Replacement PID with fewer ticks than the exited process (1000 -> 5) must emit Initializing with cpu_issue: None.
        let reused_sync =
            baseline.record_inventory(make_raw(2050, 5), t0 + Duration::from_secs(2), "t1".into());
        let reused_row = &reused_sync.processes.as_ref().unwrap()[0];
        assert_eq!(reused_row.id, "4201:2050");
        assert_eq!(reused_row.cpu_status, Status::Initializing);
        assert_eq!(reused_row.cpu_percent, None);
        assert_eq!(reused_row.cpu_issue, None);

        async_runtime::block_on(async {
            let root = tempfile::tempdir().unwrap();
            write_stat_entry(
                root.path(),
                4201,
                StatFixture {
                    pid: 4201,
                    comm: "old-proc",
                    utime: 1000,
                    starttime: 1200,
                    rss_pages: 50,
                    ..Default::default()
                },
            );
            let sampler = ProcessSampler::with_probe(Arc::new(RootProbe {
                root: root.path().to_path_buf(),
                host,
                calls: Arc::new(AtomicUsize::new(0)),
            }));
            sampler.select(true);

            let s1 = sampler.sample(t0, 0).await.unwrap();
            let row1 = &s1.processes.as_ref().unwrap()[0];
            assert_eq!(row1.id, "4201:1200");
            assert_eq!(row1.cpu_status, Status::Initializing);
            assert_eq!(row1.cpu_issue, None);
            {
                let state = sampler.state.lock().await;
                assert!(state.ticks_by_process.contains_key(&ProcessKey {
                    pid: 4201,
                    start_time_ticks: 1200,
                }));
            }

            write_stat_entry(
                root.path(),
                4201,
                StatFixture {
                    pid: 4201,
                    comm: "new-proc",
                    utime: 5,
                    starttime: 2050,
                    rss_pages: 25,
                    ..Default::default()
                },
            );
            let s2 = sampler
                .sample(t0 + Duration::from_secs(2), 0)
                .await
                .unwrap();
            let row2 = &s2.processes.as_ref().unwrap()[0];
            assert_eq!(row2.id, "4201:2050");
            assert_eq!(row2.cpu_status, Status::Initializing);
            assert_eq!(row2.cpu_percent, None);
            assert_eq!(row2.cpu_issue, None);
            {
                let state = sampler.state.lock().await;
                assert!(!state.ticks_by_process.contains_key(&ProcessKey {
                    pid: 4201,
                    start_time_ticks: 1200,
                }));
                assert_eq!(
                    state.ticks_by_process.get(&ProcessKey {
                        pid: 4201,
                        start_time_ticks: 2050,
                    }),
                    Some(&5)
                );
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
            write_stat_entry(
                root.path(),
                4201,
                StatFixture {
                    pid: 4201,
                    comm: "new-proc",
                    utime: 15,
                    starttime: 2050,
                    rss_pages: 25,
                    ..Default::default()
                },
            );
            let s3 = sampler
                .sample(t0 + Duration::from_secs(4), 0)
                .await
                .unwrap();
            let row3 = &s3.processes.as_ref().unwrap()[0];
            assert_eq!(row3.id, "4201:2050");
            assert_eq!(row3.cpu_status, Status::Ready);
            assert!(
                row3.cpu_percent
                    .is_some_and(|pct| pct > 0.0 && pct <= 100.0)
            );
            assert_eq!(row3.cpu_issue, None);
        });
    }

    #[test]
    fn rapid_deselect_reselect_under_coalesce_invalidates_cached_snapshot_and_baseline() {
        async_runtime::block_on(async {
            let root = tempfile::tempdir().unwrap();
            write_stat_entry(
                root.path(),
                100,
                StatFixture {
                    pid: 100,
                    comm: "worker",
                    utime: 20,
                    starttime: 500,
                    ..Default::default()
                },
            );
            let calls = Arc::new(AtomicUsize::new(0));
            let sampler = ProcessSampler::with_probe(Arc::new(RootProbe {
                root: root.path().to_path_buf(),
                host: test_host(2),
                calls: Arc::clone(&calls),
            }));
            sampler.select(true);

            let t0 = Instant::now();
            let s1 = sampler.sample(t0, 0).await.unwrap();
            assert_eq!(
                s1.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );

            tokio::time::sleep(Duration::from_millis(10)).await;
            let s2 = sampler
                .sample(t0 + Duration::from_secs(2), 0)
                .await
                .unwrap();
            assert_eq!(s2.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            // Re-enable within < 1s COALESCE_FOR after deselecting.
            sampler.select(false);
            sampler.select(true);
            let s3 = sampler
                .sample(t0 + Duration::from_millis(2200), 0)
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert_eq!(
                s3.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );

            // Even if select(false) skips try_lock() while state is locked and cache stays populated,
            // demand_revision invalidates state.cache and BaselineState before the COALESCE_FOR check.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let s4 = sampler
                .sample(t0 + Duration::from_secs(4), 0)
                .await
                .unwrap();
            assert_eq!(s4.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);
            assert_eq!(calls.load(Ordering::SeqCst), 4);

            {
                let _held_state = sampler.state.lock().await;
                sampler.select(false);
                assert!(sampler.state.try_lock().is_err());
            }
            sampler.select(true);
            let s5 = sampler
                .sample(t0 + Duration::from_millis(4200), 0)
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 5);
            assert_eq!(
                s5.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );
        });
    }

    #[test]
    fn mid_scan_deselect_cancels_via_barrier_and_returns_none() {
        async_runtime::block_on(async {
            struct BarrierProbe {
                entered: Arc<tokio::sync::Barrier>,
                saw_cancel: Arc<AtomicBool>,
            }
            impl ProcessProbe for BarrierProbe {
                fn scan(
                    &self,
                    deadline: Instant,
                    cancelled: &dyn Fn() -> bool,
                ) -> Result<RawProcessInventory, DataIssue> {
                    tokio::runtime::Handle::current().block_on(self.entered.wait());
                    let wait_until = deadline + Duration::from_secs(2);
                    while !cancelled() {
                        if Instant::now() >= wait_until {
                            return Ok(RawProcessInventory {
                                host: test_host(2),
                                samples: Vec::new(),
                                truncated: false,
                                issue: None,
                            });
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    Err(DataIssue::new(Source::Processes, IssueCode::ReadFailed))
                }
            }

            let entered = Arc::new(tokio::sync::Barrier::new(2));
            let saw_cancel = Arc::new(AtomicBool::new(false));
            let sampler = Arc::new(ProcessSampler::with_probe(Arc::new(BarrierProbe {
                entered: Arc::clone(&entered),
                saw_cancel: Arc::clone(&saw_cancel),
            })));
            sampler.select(true);

            let task = async_runtime::spawn({
                let sampler = Arc::clone(&sampler);
                async move { sampler.sample(Instant::now(), 0).await }
            });

            entered.wait().await;
            sampler.select(false);

            let result = tokio::time::timeout(Duration::from_millis(100), task)
                .await
                .expect("mid-scan deselect should cancel before PROCESS_SCAN_TIMEOUT")
                .unwrap();
            assert!(result.is_none());

            while sampler.scan_gate.available_permits() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert!(saw_cancel.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn stat_file_permission_denial_and_async_total_denial_clear_baseline_and_recover() {
        let root = tempfile::tempdir().unwrap();
        let host = test_host(2);
        let deadline = Instant::now() + Duration::from_secs(1);

        write_stat_entry(
            root.path(),
            10,
            StatFixture {
                pid: 10,
                comm: "visible",
                utime: 10,
                starttime: 100,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            20,
            StatFixture {
                pid: 20,
                comm: "denied-stat",
                utime: 20,
                starttime: 200,
                ..Default::default()
            },
        );
        let stat_20 = root.path().join("20/stat");
        let _guard_stat = RestorePermissions(stat_20.clone());
        fs::set_permissions(&stat_20, Permissions::from_mode(0o000)).unwrap();

        // Readable PID dir + 0o000 stat file hits openat(pid_dir, "stat") -> PermissionDenied.
        let mixed = scan_proc_root(root.path(), host, deadline, &|| false, None).unwrap();
        assert_eq!(mixed.samples.len(), 1);
        assert_eq!(mixed.samples[0].key.pid, 10);
        assert_eq!(
            mixed.issue,
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::PermissionDenied,
                affected_count: 1,
            })
        );

        fs::remove_dir_all(root.path().join("10")).unwrap();
        let total_stat_err =
            scan_proc_root(root.path(), host, deadline, &|| false, None).unwrap_err();
        assert_eq!(
            total_stat_err,
            DataIssue {
                source: Source::Processes,
                code: IssueCode::PermissionDenied,
                affected_count: 1,
            }
        );
        drop(_guard_stat);
        fs::remove_dir_all(root.path().join("20")).unwrap();

        async_runtime::block_on(async {
            write_stat_entry(
                root.path(),
                10,
                StatFixture {
                    pid: 10,
                    comm: "worker",
                    utime: 10,
                    starttime: 100,
                    ..Default::default()
                },
            );
            let sampler = ProcessSampler::with_probe(Arc::new(RootProbe {
                root: root.path().to_path_buf(),
                host,
                calls: Arc::new(AtomicUsize::new(0)),
            }));
            sampler.select(true);

            let t0 = Instant::now();
            let s1 = sampler.sample(t0, 0).await.unwrap();
            assert_eq!(
                s1.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );

            tokio::time::sleep(Duration::from_millis(20)).await;
            write_stat_entry(
                root.path(),
                10,
                StatFixture {
                    pid: 10,
                    comm: "worker",
                    utime: 20,
                    starttime: 100,
                    ..Default::default()
                },
            );
            let s2 = sampler
                .sample(t0 + Duration::from_secs(2), 0)
                .await
                .unwrap();
            assert_eq!(s2.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);

            let stat_10 = root.path().join("10/stat");
            let guard = RestorePermissions(stat_10.clone());
            fs::set_permissions(&stat_10, Permissions::from_mode(0o000)).unwrap();

            let denied = sampler
                .sample(t0 + Duration::from_secs(4), 0)
                .await
                .unwrap();
            assert_eq!(denied.status, Status::Unavailable);
            assert_eq!(denied.processes, None);
            assert_eq!(
                denied.issue,
                Some(DataIssue {
                    source: Source::Processes,
                    code: IssueCode::PermissionDenied,
                    affected_count: 1,
                })
            );
            {
                let state = sampler.state.lock().await;
                assert!(state.ticks_by_process.is_empty());
                assert!(state.sampled_at_mono.is_none());
            }

            drop(guard);
            tokio::time::sleep(Duration::from_millis(20)).await;
            write_stat_entry(
                root.path(),
                10,
                StatFixture {
                    pid: 10,
                    comm: "worker",
                    utime: 30,
                    starttime: 100,
                    ..Default::default()
                },
            );
            let recovered = sampler
                .sample(t0 + Duration::from_secs(6), 0)
                .await
                .unwrap();
            assert_eq!(recovered.status, Status::Ready);
            assert_eq!(recovered.issue, None);
            let row = &recovered.processes.as_ref().unwrap()[0];
            assert_eq!(row.cpu_status, Status::Initializing);
            assert_eq!(row.cpu_percent, None);
            assert_eq!(row.cpu_issue, None);
        });
    }

    #[test]
    fn scan_issues_precedence_and_cpu_percent_clamp() {
        let issues = ScanIssues::default();
        assert!(issues.into_issue().is_none());

        let mut only_read = ScanIssues::default();
        only_read.add(IssueCode::ReadFailed, 2);
        only_read.add(IssueCode::SourceMissing, 1);
        assert_eq!(
            only_read.into_issue(),
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::ReadFailed,
                affected_count: 3,
            })
        );

        let mut malformed_beats_read = ScanIssues::default();
        malformed_beats_read.add(IssueCode::ReadFailed, 5);
        malformed_beats_read.add(IssueCode::MalformedData, 2);
        assert_eq!(
            malformed_beats_read.into_issue(),
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::MalformedData,
                affected_count: 2,
            })
        );

        let mut limit_beats_malformed = ScanIssues::default();
        limit_beats_malformed.add(IssueCode::ReadFailed, 5);
        limit_beats_malformed.add(IssueCode::MalformedData, 4);
        limit_beats_malformed.add(IssueCode::LimitReached, 3);
        assert_eq!(
            limit_beats_malformed.into_issue(),
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::LimitReached,
                affected_count: 3,
            })
        );

        let mut perm_beats_all = ScanIssues::default();
        perm_beats_all.add(IssueCode::ReadFailed, 5);
        perm_beats_all.add(IssueCode::MalformedData, 4);
        perm_beats_all.add(IssueCode::LimitReached, 3);
        perm_beats_all.add(IssueCode::PermissionDenied, 1);
        assert_eq!(
            perm_beats_all.into_issue(),
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::PermissionDenied,
                affected_count: 1,
            })
        );

        // > 100% capacity delta (500 ticks over 1s on 2 cores = 250%) clamps to 100.0%.
        let host = test_host(2);
        let make_raw = |cpu_ticks| RawProcessInventory {
            host,
            samples: vec![RawProcessSample {
                key: ProcessKey {
                    pid: 77,
                    start_time_ticks: 50,
                },
                name: "burst".into(),
                cpu_ticks,
                memory_bytes: 4096,
            }],
            truncated: false,
            issue: None,
        };
        let mut baseline = BaselineState::default();
        let t0 = Instant::now();
        baseline.record_inventory(make_raw(100), t0, "t0".into());
        let clamped =
            baseline.record_inventory(make_raw(600), t0 + Duration::from_secs(1), "t1".into());
        let row = &clamped.processes.as_ref().unwrap()[0];
        assert_eq!(row.cpu_status, Status::Ready);
        assert_eq!(row.cpu_percent, Some(100.0));
        assert_eq!(row.cpu_issue, None);
    }

    #[test]
    fn exit_between_openat_pid_and_stat_and_exit_of_only_process() {
        let root = tempfile::tempdir().unwrap();
        let host = test_host(2);
        let deadline = Instant::now() + Duration::from_secs(1);

        write_stat_entry(
            root.path(),
            10,
            StatFixture {
                pid: 10,
                comm: "steady",
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            20,
            StatFixture {
                pid: 20,
                comm: "vanishing-stat",
                ..Default::default()
            },
        );

        let path_for_hook = root.path().to_path_buf();
        let partial = scan_proc_root(
            root.path(),
            host,
            deadline,
            &|| false,
            Some(&|pid| {
                if pid == 20 {
                    let _ = fs::remove_file(path_for_hook.join("20/stat"));
                }
            }),
        )
        .unwrap();
        assert_eq!(partial.samples.len(), 1);
        assert_eq!(partial.samples[0].key.pid, 10);
        assert_eq!(partial.issue, None);

        // Exit of the ONLY process must return an empty inventory Ok, never Err.
        fs::remove_dir_all(root.path().join("10")).unwrap();
        fs::remove_dir_all(root.path().join("20")).unwrap();
        write_stat_entry(
            root.path(),
            30,
            StatFixture {
                pid: 30,
                comm: "only-proc",
                ..Default::default()
            },
        );
        let path_for_only = root.path().to_path_buf();
        let only_exited = scan_proc_root(
            root.path(),
            host,
            deadline,
            &|| false,
            Some(&|pid| {
                if pid == 30 {
                    let _ = fs::remove_dir_all(path_for_only.join("30"));
                }
            }),
        )
        .unwrap();
        assert!(only_exited.samples.is_empty());
        assert!(!only_exited.truncated);
        assert_eq!(only_exited.issue, None);

        let mut baseline = BaselineState::default();
        let snap = baseline.record_inventory(only_exited, Instant::now(), "t0".into());
        assert_eq!(snap.status, Status::Ready);
        assert!(snap.processes.as_ref().unwrap().is_empty());
        assert_eq!(snap.issue, None);
    }

    #[test]
    fn max_proc_dir_entries_bounds_async_4096_truncation_and_budget_check_stride() {
        let host = test_host(2);

        // 1. > 16,384 mixed PIDs + non-PIDs -> truncated: true + LimitReached.
        // Place valid PIDs before and after non-PIDs so FIFO, LIFO (tmpfs), and hash readdir all hit PIDs before 16,384.
        let mixed_root = tempfile::tempdir().unwrap();
        for pid in 1..=200 {
            write_stat_entry(
                mixed_root.path(),
                pid,
                StatFixture {
                    pid,
                    comm: "p",
                    ..Default::default()
                },
            );
        }
        for idx in 0..MAX_PROC_DIR_ENTRIES {
            fs::File::create(mixed_root.path().join(format!("nonpid_{idx}"))).unwrap();
        }
        for pid in 10_001..=10_200 {
            write_stat_entry(
                mixed_root.path(),
                pid,
                StatFixture {
                    pid,
                    comm: "p",
                    ..Default::default()
                },
            );
        }
        let mixed = scan_proc_root(
            mixed_root.path(),
            host,
            Instant::now() + Duration::from_secs(10),
            &|| false,
            None,
        )
        .unwrap();
        assert!(mixed.truncated);
        assert!(!mixed.samples.is_empty());
        assert_eq!(
            mixed.issue,
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::LimitReached,
                affected_count: 1,
            })
        );

        // 2. >= 16,385 non-PID entries (no valid PIDs) -> Err(LimitReached).
        let nonpid_root = tempfile::tempdir().unwrap();
        for idx in 0..=MAX_PROC_DIR_ENTRIES {
            fs::File::create(nonpid_root.path().join(format!("entry_{idx}"))).unwrap();
        }
        let nonpid_err = scan_proc_root(
            nonpid_root.path(),
            host,
            Instant::now() + Duration::from_secs(10),
            &|| false,
            None,
        )
        .unwrap_err();
        assert_eq!(
            nonpid_err,
            DataIssue {
                source: Source::Processes,
                code: IssueCode::LimitReached,
                affected_count: 1,
            }
        );

        // 3. 4,096-process async ProcessSampler::sample() preserves truncated + LimitReached across scans.
        async_runtime::block_on(async {
            struct Truncated4096Probe {
                host: HostConstants,
                tick_offset: Arc<AtomicUsize>,
            }
            impl ProcessProbe for Truncated4096Probe {
                fn scan(
                    &self,
                    _deadline: Instant,
                    _cancelled: &dyn Fn() -> bool,
                ) -> Result<RawProcessInventory, DataIssue> {
                    let offset = self.tick_offset.fetch_add(1, Ordering::SeqCst) as u64 * 10;
                    let samples = (1..=MAX_PROCESSES as u32)
                        .map(|pid| RawProcessSample {
                            key: ProcessKey {
                                pid,
                                start_time_ticks: 100,
                            },
                            name: "bulk".into(),
                            cpu_ticks: 100 + offset,
                            memory_bytes: 4096,
                        })
                        .collect();
                    Ok(RawProcessInventory {
                        host: self.host,
                        samples,
                        truncated: true,
                        issue: Some(DataIssue {
                            source: Source::Processes,
                            code: IssueCode::LimitReached,
                            affected_count: 5,
                        }),
                    })
                }
            }

            let sampler = ProcessSampler::with_probe(Arc::new(Truncated4096Probe {
                host,
                tick_offset: Arc::new(AtomicUsize::new(0)),
            }));
            sampler.select(true);

            let t0 = Instant::now();
            let s1 = sampler.sample(t0, 0).await.unwrap();
            assert_eq!(s1.status, Status::Ready);
            assert!(s1.truncated);
            assert_eq!(
                s1.issue,
                Some(DataIssue {
                    source: Source::Processes,
                    code: IssueCode::LimitReached,
                    affected_count: 5,
                })
            );
            assert_eq!(s1.processes.as_ref().unwrap().len(), MAX_PROCESSES);
            assert_eq!(
                s1.processes.as_ref().unwrap()[0].cpu_status,
                Status::Initializing
            );

            tokio::time::sleep(Duration::from_millis(10)).await;
            let s2 = sampler
                .sample(t0 + Duration::from_secs(2), 0)
                .await
                .unwrap();
            assert_eq!(s2.status, Status::Ready);
            assert!(s2.truncated);
            assert_eq!(
                s2.issue,
                Some(DataIssue {
                    source: Source::Processes,
                    code: IssueCode::LimitReached,
                    affected_count: 5,
                })
            );
            assert_eq!(s2.processes.as_ref().unwrap().len(), MAX_PROCESSES);
            assert_eq!(s2.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);
        });

        // 4. Mid-loop BUDGET_CHECK_STRIDE (64) cancelled() and deadline -> Err(ReadFailed).
        let stride_root = tempfile::tempdir().unwrap();
        for pid in 1..=(BUDGET_CHECK_STRIDE as u32 + 16) {
            write_stat_entry(
                stride_root.path(),
                pid,
                StatFixture {
                    pid,
                    comm: "stride",
                    ..Default::default()
                },
            );
        }

        // Dir enumeration stride check (entry_index == 64 triggers 3rd check_budget call).
        let dir_checks = AtomicUsize::new(0);
        let dir_cancel_err = scan_proc_root(
            stride_root.path(),
            host,
            Instant::now() + Duration::from_secs(5),
            &|| dir_checks.fetch_add(1, Ordering::SeqCst) >= 2,
            None,
        )
        .unwrap_err();
        assert_eq!(dir_cancel_err.code, IssueCode::ReadFailed);
        assert_eq!(dir_checks.load(Ordering::SeqCst), 3);

        // PID scan stride check via cancelled().
        let pid_cancel = AtomicBool::new(false);
        let visited_cancel = AtomicUsize::new(0);
        let pid_cancel_err = scan_proc_root(
            stride_root.path(),
            host,
            Instant::now() + Duration::from_secs(5),
            &|| pid_cancel.load(Ordering::SeqCst),
            Some(&|_| {
                if visited_cancel.fetch_add(1, Ordering::SeqCst) + 1 == 10 {
                    pid_cancel.store(true, Ordering::SeqCst);
                }
            }),
        )
        .unwrap_err();
        assert_eq!(pid_cancel_err.code, IssueCode::ReadFailed);
        assert_eq!(visited_cancel.load(Ordering::SeqCst), BUDGET_CHECK_STRIDE);

        // PID scan stride check via expired deadline.
        let visited_deadline = AtomicUsize::new(0);
        let deadline_err = scan_proc_root(
            stride_root.path(),
            host,
            Instant::now() + Duration::from_millis(15),
            &|| false,
            Some(&|_| {
                if visited_deadline.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }),
        )
        .unwrap_err();
        assert_eq!(deadline_err.code, IssueCode::ReadFailed);
        assert_eq!(visited_deadline.load(Ordering::SeqCst), BUDGET_CHECK_STRIDE);
    }

    #[test]
    fn symlinked_stat_comm_with_rparen_space_and_truncated_stat() {
        let host = test_host(2);
        let deadline = Instant::now() + Duration::from_secs(1);

        let root = tempfile::tempdir().unwrap();
        // comm containing ") " relies on rposition parsing the final ") ".
        write_stat_entry(
            root.path(),
            10,
            StatFixture {
                pid: 10,
                comm: "a) b",
                utime: 12,
                stime: 3,
                starttime: 444,
                rss_pages: 8,
                ..Default::default()
            },
        );
        // Symlinked stat file inside readable PID dir (O_NOFOLLOW -> ELOOP -> MalformedData).
        fs::create_dir_all(root.path().join("20")).unwrap();
        symlink(root.path().join("10/stat"), root.path().join("20/stat")).unwrap();
        // Truncated < 24-field stat (23 fields: stops after vsize, missing rss_pages).
        fs::create_dir_all(root.path().join("30")).unwrap();
        fs::write(
            root.path().join("30/stat"),
            "30 (short) S 1 1 1 0 -1 4194304 0 0 0 0 1 1 0 0 20 0 1 0 100 4096\n",
        )
        .unwrap();

        let mixed = scan_proc_root(root.path(), host, deadline, &|| false, None).unwrap();
        assert_eq!(mixed.samples.len(), 1);
        assert_eq!(mixed.samples[0].key.pid, 10);
        assert_eq!(mixed.samples[0].name, "a) b");
        assert_eq!(mixed.samples[0].cpu_ticks, 15);
        assert_eq!(mixed.samples[0].memory_bytes, 8 * 4096);
        assert_eq!(
            mixed.issue,
            Some(DataIssue {
                source: Source::Processes,
                code: IssueCode::MalformedData,
                affected_count: 2,
            })
        );

        let symlink_only = tempfile::tempdir().unwrap();
        fs::create_dir_all(symlink_only.path().join("20")).unwrap();
        symlink(
            root.path().join("10/stat"),
            symlink_only.path().join("20/stat"),
        )
        .unwrap();
        let symlink_err =
            scan_proc_root(symlink_only.path(), host, deadline, &|| false, None).unwrap_err();
        assert_eq!(
            symlink_err,
            DataIssue {
                source: Source::Processes,
                code: IssueCode::MalformedData,
                affected_count: 1,
            }
        );

        let truncated_only = tempfile::tempdir().unwrap();
        fs::create_dir_all(truncated_only.path().join("30")).unwrap();
        fs::write(
            truncated_only.path().join("30/stat"),
            "30 (short) S 1 1 1 0 -1 4194304 0 0 0 0 1 1 0 0 20 0 1 0 100 4096\n",
        )
        .unwrap();
        let truncated_err =
            scan_proc_root(truncated_only.path(), host, deadline, &|| false, None).unwrap_err();
        assert_eq!(
            truncated_err,
            DataIssue {
                source: Source::Processes,
                code: IssueCode::MalformedData,
                affected_count: 1,
            }
        );
    }
}
