use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use super::IssueCode;

const CPU_LINE_LIMIT: usize = 1_024;
const MEMINFO_LIMIT: usize = 16 * 1_024;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub(super) struct Procfs(PathBuf);

impl Default for Procfs {
    fn default() -> Self {
        Self(PathBuf::from("/proc"))
    }
}

impl Procfs {
    pub(super) fn read(&self) -> ProcfsSample {
        ProcfsSample {
            cpu: read_cpu(&self.0.join("stat")),
            memory: read_memory(&self.0.join("meminfo")),
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path) -> Self {
        Self(root.to_path_buf())
    }
}

pub(super) struct ProcfsSample {
    pub(super) cpu: Result<CpuCounters, IssueCode>,
    pub(super) memory: Result<MemoryBytes, IssueCode>,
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

fn read_cpu(path: &Path) -> Result<CpuCounters, IssueCode> {
    let reader = BufReader::new(File::open(path).map_err(source_error)?);
    let mut line = Vec::new();
    reader
        .take((CPU_LINE_LIMIT + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(source_error)?;
    let line = checked_text(&line, CPU_LINE_LIMIT)?;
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

fn read_memory(path: &Path) -> Result<MemoryBytes, IssueCode> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(source_error)?
        .take((MEMINFO_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    let text = checked_text(&bytes, MEMINFO_LIMIT)?;
    let mut total = None;
    let mut available = None;

    for line in text.lines() {
        let mut columns = line.split_ascii_whitespace();
        let slot = match columns.next() {
            Some("MemTotal:") => &mut total,
            Some("MemAvailable:") => &mut available,
            _ => continue,
        };
        let kib = parse_u64(columns.next())?;
        if columns.next() != Some("kB") || columns.next().is_some() || slot.is_some() {
            return Err(IssueCode::MalformedData);
        }
        *slot = kib
            .checked_mul(1_024)
            .filter(|bytes| *bytes <= MAX_SAFE_INTEGER);
        if slot.is_none() {
            return Err(IssueCode::MalformedData);
        }
    }

    match (total, available) {
        (Some(total), Some(available)) if total > 0 && available <= total => {
            Ok(MemoryBytes { total, available })
        }
        _ => Err(IssueCode::MalformedData),
    }
}

fn checked_text(bytes: &[u8], limit: usize) -> Result<&str, IssueCode> {
    if bytes.len() > limit {
        return Err(IssueCode::LimitReached);
    }
    std::str::from_utf8(bytes).map_err(|_| IssueCode::MalformedData)
}

fn parse_u64(value: Option<&str>) -> Result<u64, IssueCode> {
    value
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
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
