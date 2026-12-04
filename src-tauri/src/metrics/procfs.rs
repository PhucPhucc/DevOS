use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{
    IssueCode,
    storage::{LinuxStorageProbe, Storage, StorageProbe},
    sysfs::{
        DiskIoSample, LinuxThermalProbe, NetworkSample, ThermalProbe, Thermals, read_disk_io,
        read_network,
    },
};

const STAT_LIMIT: usize = 64 * 1_024;
const MEMINFO_LIMIT: usize = 16 * 1_024;
const LOADAVG_LIMIT: usize = 256;
const MAX_LOAD_VALUE: f64 = 1_000_000.0;
pub(super) const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub(super) struct Procfs {
    proc_root: PathBuf,
    sys_root: PathBuf,
    storage_probe: Arc<dyn StorageProbe>,
    thermal_probe: Arc<dyn ThermalProbe>,
}

impl Default for Procfs {
    fn default() -> Self {
        let proc_root = PathBuf::from("/proc");
        let sys_root = PathBuf::from("/sys");
        Self {
            thermal_probe: Arc::new(LinuxThermalProbe::new(sys_root.clone())),
            sys_root,
            storage_probe: Arc::new(LinuxStorageProbe::new(proc_root.clone())),
            proc_root,
        }
    }
}

pub(super) struct ProcfsFastReader {
    proc_root: PathBuf,
    sys_root: PathBuf,
}

impl ProcfsFastReader {
    pub(super) fn read(&self) -> ProcfsFastSample {
        let (cpu, stat_logical_cores) = read_stat(&self.proc_root.join("stat"));
        let (memory, swap) = read_meminfo(&self.proc_root.join("meminfo"));
        let load_average = read_loadavg(&self.proc_root.join("loadavg"), stat_logical_cores);
        let disk_io = read_disk_io(&self.proc_root, &self.sys_root);
        let network = read_network(&self.proc_root, &self.sys_root);

        ProcfsFastSample {
            cpu,
            memory,
            swap,
            load_average,
            disk_io,
            network,
        }
    }
}

impl Procfs {
    pub(super) fn into_parts(
        self,
    ) -> (
        ProcfsFastReader,
        Arc<dyn StorageProbe>,
        Arc<dyn ThermalProbe>,
    ) {
        (
            ProcfsFastReader {
                proc_root: self.proc_root,
                sys_root: self.sys_root,
            },
            self.storage_probe,
            self.thermal_probe,
        )
    }

    #[cfg(test)]
    pub(super) fn read(&self) -> ProcfsSample {
        let fast = ProcfsFastReader {
            proc_root: self.proc_root.clone(),
            sys_root: self.sys_root.clone(),
        }
        .read();
        let storage = self.storage_probe.read_storage();
        let thermals = self.thermal_probe.read_thermals();
        fast.into_sample(storage, thermals)
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path) -> Self {
        let sys_root = root.join("sys");
        Self {
            proc_root: root.to_path_buf(),
            thermal_probe: Arc::new(LinuxThermalProbe::new(sys_root.clone())),
            sys_root,
            storage_probe: Arc::new(super::storage::MissingStorageProbe),
        }
    }

    #[cfg(test)]
    pub(super) fn with_storage(mut self, probe: Arc<dyn StorageProbe>) -> Self {
        self.storage_probe = probe;
        self
    }

    #[cfg(test)]
    pub(super) fn with_thermals(mut self, probe: Arc<dyn ThermalProbe>) -> Self {
        self.thermal_probe = probe;
        self
    }
}

pub(super) struct ProcfsFastSample {
    pub(super) cpu: Result<CpuCounters, IssueCode>,
    pub(super) memory: Result<MemoryBytes, IssueCode>,
    pub(super) swap: Result<SwapBytes, IssueCode>,
    pub(super) load_average: Result<LoadAverageSample, IssueCode>,
    pub(super) disk_io: Result<DiskIoSample, IssueCode>,
    pub(super) network: Result<NetworkSample, IssueCode>,
}

impl ProcfsFastSample {
    pub(super) fn into_sample(self, storage: Storage, thermals: Thermals) -> ProcfsSample {
        ProcfsSample {
            cpu: self.cpu,
            memory: self.memory,
            swap: self.swap,
            load_average: self.load_average,
            storage,
            disk_io: self.disk_io,
            network: self.network,
            thermals,
        }
    }
}

pub(super) struct ProcfsSample {
    pub(super) cpu: Result<CpuCounters, IssueCode>,
    pub(super) memory: Result<MemoryBytes, IssueCode>,
    pub(super) swap: Result<SwapBytes, IssueCode>,
    pub(super) load_average: Result<LoadAverageSample, IssueCode>,
    pub(super) storage: Storage,
    pub(super) disk_io: Result<DiskIoSample, IssueCode>,
    pub(super) network: Result<NetworkSample, IssueCode>,
    pub(super) thermals: Thermals,
}

#[derive(Clone, Copy)]
pub(super) struct CpuCounters([u64; 8]);

impl CpuCounters {
    pub(super) fn usage_since(self, previous: Self) -> Result<f64, IssueCode> {
        let mut total = 0u128;
        let mut idle = 0u128;
        for (index, (current, last)) in self.0.into_iter().zip(previous.0).enumerate() {
            let delta = u128::from(current.checked_sub(last).ok_or(IssueCode::CountersReset)?);
            total += delta;
            if matches!(index, 3 | 4) {
                idle += delta;
            }
        }
        if total == 0 {
            return Err(IssueCode::NoCpuDelta);
        }
        Ok(100.0 * (total - idle) as f64 / total as f64)
    }
}

pub(super) struct MemoryBytes {
    pub(super) total: u64,
    pub(super) available: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SwapBytes {
    Active { total: u64, available: u64 },
    NotConfigured,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LoadAverageSample {
    pub(super) one: f64,
    pub(super) five: f64,
    pub(super) fifteen: f64,
    pub(super) logical_cores: u32,
}

pub(super) fn read_logical_cores(proc_root: &Path) -> Option<u32> {
    read_stat(&proc_root.join("stat"))
        .1
        .or_else(fallback_online_cores)
}

fn read_stat(path: &Path) -> (Result<CpuCounters, IssueCode>, Option<u32>) {
    let mut bytes = Vec::new();
    if let Err(error) =
        File::open(path).and_then(|file| file.take((STAT_LIMIT + 1) as u64).read_to_end(&mut bytes))
    {
        return (Err(source_error(error)), None);
    }
    let text = match checked_text(&bytes, STAT_LIMIT) {
        Ok(text) => text,
        Err(code) => return (Err(code), None),
    };

    let mut lines = text.lines();
    let cpu = match lines.next() {
        Some(first_line) => parse_aggregate_cpu(first_line),
        None => Err(IssueCode::MalformedData),
    };

    let mut core_count = 0u32;
    for line in lines {
        let Some(first_token) = line.split_ascii_whitespace().next() else {
            continue;
        };
        if let Some(digits) = first_token.strip_prefix("cpu")
            && !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            core_count = core_count.saturating_add(1);
        }
    }

    let logical_cores = (core_count > 0).then_some(core_count);
    (cpu, logical_cores)
}

fn parse_aggregate_cpu(line: &str) -> Result<CpuCounters, IssueCode> {
    let mut columns = line.split_ascii_whitespace();
    if columns.next() != Some("cpu") {
        return Err(IssueCode::MalformedData);
    }

    // Linux includes guest time in user and nice. The first eight counters
    // cover the total once, including idle and I/O wait.
    let mut counters = [0; 8];
    for counter in &mut counters {
        *counter = parse_u64(columns.next())?;
    }
    Ok(CpuCounters(counters))
}

fn read_meminfo(path: &Path) -> (Result<MemoryBytes, IssueCode>, Result<SwapBytes, IssueCode>) {
    let mut bytes = Vec::new();
    if let Err(error) = File::open(path).and_then(|file| {
        file.take((MEMINFO_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
    }) {
        let code = source_error(error);
        return (Err(code), Err(code));
    }
    let text = match checked_text(&bytes, MEMINFO_LIMIT) {
        Ok(text) => text,
        Err(code) => return (Err(code), Err(code)),
    };

    let mut mem_total = None;
    let mut mem_available = None;
    let mut mem_invalid = false;

    let mut swap_total = None;
    let mut swap_free = None;
    let mut swap_invalid = false;

    for line in text.lines() {
        let mut columns = line.split_ascii_whitespace();
        match columns.next() {
            Some("MemTotal:") => {
                if parse_kib_slot(&mut columns, &mut mem_total).is_err() {
                    mem_invalid = true;
                }
            }
            Some("MemAvailable:") => {
                if parse_kib_slot(&mut columns, &mut mem_available).is_err() {
                    mem_invalid = true;
                }
            }
            Some("SwapTotal:") => {
                if parse_kib_slot(&mut columns, &mut swap_total).is_err() {
                    swap_invalid = true;
                }
            }
            Some("SwapFree:") => {
                if parse_kib_slot(&mut columns, &mut swap_free).is_err() {
                    swap_invalid = true;
                }
            }
            _ => continue,
        }
    }

    let memory = if mem_invalid {
        Err(IssueCode::MalformedData)
    } else {
        match (mem_total, mem_available) {
            (Some(total), Some(available)) if total > 0 && available <= total => {
                Ok(MemoryBytes { total, available })
            }
            _ => Err(IssueCode::MalformedData),
        }
    };

    let swap = if swap_invalid {
        Err(IssueCode::MalformedData)
    } else {
        match (swap_total, swap_free) {
            (Some(0), Some(0)) => Ok(SwapBytes::NotConfigured),
            (Some(total), Some(free)) if total > 0 && free <= total => Ok(SwapBytes::Active {
                total,
                available: free,
            }),
            _ => Err(IssueCode::MalformedData),
        }
    };

    (memory, swap)
}

fn parse_kib_slot(
    columns: &mut std::str::SplitAsciiWhitespace<'_>,
    slot: &mut Option<u64>,
) -> Result<(), IssueCode> {
    let kib = parse_u64(columns.next())?;
    if columns.next() != Some("kB") || columns.next().is_some() || slot.is_some() {
        return Err(IssueCode::MalformedData);
    }
    let bytes = kib
        .checked_mul(1_024)
        .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
        .ok_or(IssueCode::MalformedData)?;
    *slot = Some(bytes);
    Ok(())
}

fn read_loadavg(path: &Path, stat_cores: Option<u32>) -> Result<LoadAverageSample, IssueCode> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(source_error)?
        .take((LOADAVG_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    let text = checked_text(&bytes, LOADAVG_LIMIT)?;

    let mut columns = text.split_ascii_whitespace();
    let one = parse_load(columns.next())?;
    let five = parse_load(columns.next())?;
    let fifteen = parse_load(columns.next())?;
    let logical_cores = stat_cores
        .or_else(fallback_online_cores)
        .ok_or(IssueCode::MalformedData)?;

    Ok(LoadAverageSample {
        one,
        five,
        fifteen,
        logical_cores,
    })
}

fn parse_load(raw: Option<&str>) -> Result<f64, IssueCode> {
    let raw = raw.ok_or(IssueCode::MalformedData)?;
    let value = raw.parse::<f64>().map_err(|_| IssueCode::MalformedData)?;
    if !value.is_finite() || !(0.0..=MAX_LOAD_VALUE).contains(&value) {
        return Err(IssueCode::MalformedData);
    }
    Ok(value)
}

fn fallback_online_cores() -> Option<u32> {
    // SAFETY: `sysconf(_SC_NPROCESSORS_ONLN)` is a standard thread-safe POSIX query.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if count <= 0 {
        return None;
    }
    u32::try_from(count).ok()
}

pub(super) fn checked_text(bytes: &[u8], limit: usize) -> Result<&str, IssueCode> {
    if bytes.len() > limit {
        return Err(IssueCode::LimitReached);
    }
    std::str::from_utf8(bytes).map_err(|_| IssueCode::MalformedData)
}

pub(super) fn parse_u64(value: Option<&str>) -> Result<u64, IssueCode> {
    value
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse().ok())
        .ok_or(IssueCode::MalformedData)
}

pub(super) fn source_error(error: io::Error) -> IssueCode {
    match error.kind() {
        io::ErrorKind::NotFound => IssueCode::SourceMissing,
        io::ErrorKind::PermissionDenied => IssueCode::PermissionDenied,
        _ => IssueCode::ReadFailed,
    }
}
