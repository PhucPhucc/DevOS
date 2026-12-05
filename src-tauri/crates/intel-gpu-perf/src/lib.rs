#![cfg(target_os = "linux")]

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{FromRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub mod probe;

const BASELINE_MAX_AGE: Duration = Duration::from_secs(12);
pub const MAX_DEVICES: usize = 8;
pub const MAX_ENGINES: usize = 12;
const MAX_PMU_ENTRIES: usize = 192;
const MAX_ATTRIBUTE: usize = 160;
pub const INTEGRATED_SLOT: &str = "0000:00:02.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Issue {
    Unsupported,
    Sampling,
    PermissionDenied,
    ReadFailed,
    MalformedData,
    LimitReached,
}

fn source_error(error: io::Error) -> Issue {
    match error.kind() {
        io::ErrorKind::NotFound => Issue::Unsupported,
        io::ErrorKind::PermissionDenied => Issue::PermissionDenied,
        _ => Issue::ReadFailed,
    }
}

fn pmu_root(root: &Path, name: &str) -> PathBuf {
    root.join("bus/event_source/devices").join(name)
}

pub fn discover_engines(root: &Path, pci: &str) -> Result<Vec<Engine>, Issue> {
    if pci_address(pci).as_deref() != Some(pci) {
        return Err(Issue::Unsupported);
    }
    let name = if pci == INTEGRATED_SLOT {
        "i915".to_owned()
    } else {
        format!("i915_{}", pci.replace(':', "_"))
    };
    discover_pmu_engines(&pmu_root(root, &name))
}

fn discover_pmu_engines(pmu: &Path) -> Result<Vec<Engine>, Issue> {
    let event_type = parse_decimal(&attribute(&pmu.join("type"))?)?;
    let cpus = attribute(&pmu.join("cpumask"))?;
    let cpu = cpu_ids(&cpus)?.next().ok_or(Issue::MalformedData)?;
    let dir = pmu.join("events");
    let mut names = Vec::new();
    for (index, entry) in fs::read_dir(&dir).map_err(source_error)?.enumerate() {
        if index == MAX_PMU_ENTRIES {
            return Err(Issue::LimitReached);
        }
        let entry = entry.map_err(source_error)?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_suffix("-busy")) else {
            continue;
        };
        if engine_label(id).is_some() {
            names.push(id.to_owned());
        }
    }
    names.sort_unstable();
    names.truncate(MAX_ENGINES);
    Ok(names
        .into_iter()
        .map(|id| {
            let name = format!("{id}-busy");
            let counter = (|| {
                if attribute(&dir.join(format!("{name}.unit")))? != "ns" {
                    return Err(Issue::Unsupported);
                }
                let config = event_config(&attribute(&dir.join(name))?, "config")?;
                Counter::open(event_type, config, cpu, 100.0)
            })();
            Engine { id, counter }
        })
        .collect())
}

pub fn engine_label(id: &str) -> Option<String> {
    let (prefix, instance) = id.split_at(id.find(|ch: char| ch.is_ascii_digit())?);
    let instance: u8 = instance.parse().ok()?;
    let kind = match prefix {
        "rcs" => "Render",
        "vcs" => "Video",
        "vecs" => "Video enhance",
        "bcs" => "Copy",
        "ccs" => "Compute",
        _ => return None,
    };
    Some(format!("{kind} {instance}"))
}

pub struct Engine {
    pub id: String,
    counter: Result<Counter, Issue>,
}

impl Engine {
    pub fn sample(&mut self) -> Result<f64, Issue> {
        self.counter.as_mut().map_err(|issue| *issue)?.rate(100.0)
    }
}

// The first 64 bytes are PERF_ATTR_SIZE_VER0 from linux/perf_event.h.
#[repr(C)]
#[derive(Default)]
struct PerfAttribute {
    event_type: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

const _: () = assert!(size_of::<PerfAttribute>() == 64);

#[derive(Clone, Copy)]
struct CounterSample {
    value: u64,
    enabled: u64,
    running: u64,
    at: Instant,
}

pub struct Counter {
    file: File,
    scale: f64,
    baseline: Option<CounterSample>,
}

impl Counter {
    fn open(event_type: u32, config: u64, cpu: i32, scale: f64) -> Result<Self, Issue> {
        const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1;
        const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 2;
        const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 8;
        let attr = PerfAttribute {
            event_type,
            size: size_of::<PerfAttribute>() as u32,
            config,
            read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
            ..PerfAttribute::default()
        };
        // This opens one kernel-advertised counting event. The descriptor is owned by File.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                &attr,
                -1i32,
                cpu,
                -1i32,
                PERF_FLAG_FD_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(kernel_error(io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(fd as RawFd) };
        Ok(Self {
            file,
            scale,
            baseline: None,
        })
    }

    pub fn rate(&mut self, maximum: f64) -> Result<f64, Issue> {
        let mut bytes = [0; 24];
        if let Err(error) = self.file.read_exact(&mut bytes) {
            self.baseline = None;
            return Err(kernel_error(error));
        }
        let word = |start| u64::from_ne_bytes(bytes[start..start + 8].try_into().unwrap());
        let now = CounterSample {
            value: word(0),
            enabled: word(8),
            running: word(16),
            at: Instant::now(),
        };
        counter_rate(self.baseline.replace(now), now, self.scale, maximum)
    }
}

fn counter_rate(
    previous: Option<CounterSample>,
    now: CounterSample,
    scale: f64,
    maximum: f64,
) -> Result<f64, Issue> {
    let previous = previous.ok_or(Issue::Sampling)?;
    if now.at.saturating_duration_since(previous.at) > BASELINE_MAX_AGE {
        return Err(Issue::Sampling);
    }
    let delta = now
        .value
        .checked_sub(previous.value)
        .ok_or(Issue::Sampling)?;
    let running = now
        .running
        .checked_sub(previous.running)
        .ok_or(Issue::Sampling)?;
    let enabled = now
        .enabled
        .checked_sub(previous.enabled)
        .ok_or(Issue::Sampling)?;
    // A multiplexed interval would be an estimate over part of the measurement window.
    if running == 0 || running != enabled {
        return Err(Issue::Sampling);
    }
    let value = delta as f64 * scale / running as f64;
    (0.0..=maximum)
        .contains(&value)
        .then_some(value)
        .ok_or(Issue::MalformedData)
}

pub fn rapl_counter(root: &Path, device: &Path) -> Result<Counter, Issue> {
    let pmu = pmu_root(root, "power");
    let event = pmu.join("events/energy-gpu");
    let config = event_config(&attribute(&event)?, "event")?;
    if attribute(&pmu.join("events/energy-gpu.unit"))? != "Joules" {
        return Err(Issue::Unsupported);
    }
    let scale = attribute(&pmu.join("events/energy-gpu.scale"))?
        .parse::<f64>()
        .map_err(|_| Issue::MalformedData)?;
    if !(0.0 < scale && scale <= 1.0) {
        return Err(Issue::MalformedData);
    }
    let event_type = parse_decimal(&attribute(&pmu.join("type"))?)?;
    let local = attribute(&device.join("local_cpulist"))?;
    let package = unique_package(root, cpu_ids(&local)?)?;
    let candidates = attribute(&pmu.join("cpumask"))?;
    let cpu = cpu_ids(&candidates)?
        .take(64)
        .find(|&cpu| physical_package(root, cpu) == Ok(package))
        .ok_or(Issue::Unsupported)?;
    // Joules per nanosecond become watts after scaling by 10^9.
    Counter::open(event_type, config, cpu, scale * 1_000_000_000.0)
}

fn event_config(value: &str, key: &str) -> Result<u64, Issue> {
    let (name, hex) = value.split_once("=0x").ok_or(Issue::MalformedData)?;
    if name != key {
        return Err(Issue::MalformedData);
    }
    u64::from_str_radix(hex, 16).map_err(|_| Issue::MalformedData)
}

fn parse_decimal<T: std::str::FromStr>(value: &str) -> Result<T, Issue> {
    value.parse().map_err(|_| Issue::MalformedData)
}

fn cpu_ids(value: &str) -> Result<impl Iterator<Item = i32>, Issue> {
    let ranges = value
        .split(',')
        .map(|range| {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            let first: i32 = parse_decimal(first)?;
            let last: i32 = parse_decimal(last)?;
            if first < 0 || first > last || last > 1_048_575 {
                return Err(Issue::MalformedData);
            }
            Ok(first..=last)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ranges.into_iter().flatten())
}

fn physical_package(root: &Path, cpu: i32) -> Result<i32, Issue> {
    let package: i32 = parse_decimal(&attribute(&root.join(format!(
        "devices/system/cpu/cpu{cpu}/topology/physical_package_id"
    )))?)?;
    (package >= 0).then_some(package).ok_or(Issue::Unsupported)
}

fn unique_package(root: &Path, mut cpus: impl Iterator<Item = i32>) -> Result<i32, Issue> {
    let first = cpus.next().ok_or(Issue::MalformedData)?;
    let package = physical_package(root, first)?;
    for (index, cpu) in cpus.enumerate() {
        if index >= 255 || physical_package(root, cpu)? != package {
            return Err(Issue::Unsupported);
        }
    }
    Ok(package)
}

pub fn attribute(path: &Path) -> Result<String, Issue> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(source_error)?;
    if !file.metadata().map_err(source_error)?.is_file() {
        return Err(Issue::MalformedData);
    }
    let mut bytes = Vec::new();
    file.take((MAX_ATTRIBUTE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    if bytes.len() > MAX_ATTRIBUTE {
        return Err(Issue::LimitReached);
    }
    String::from_utf8(bytes)
        .map(|value| value.trim().to_owned())
        .map_err(|_| Issue::MalformedData)
}

pub fn pci_address(value: &str) -> Option<String> {
    let (domain, address) = value.split_once(':')?;
    let bytes = address.as_bytes();
    if !matches!(domain.len(), 4 | 8)
        || bytes.len() != 7
        || bytes[2] != b':'
        || bytes[5] != b'.'
        || !domain
            .bytes()
            .chain(bytes[..2].iter().copied())
            .chain(bytes[3..5].iter().copied())
            .chain(bytes[6..].iter().copied())
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let domain = u32::from_str_radix(domain, 16).ok()?;
    Some(format!("{domain:04x}:{}", address.to_ascii_lowercase()))
}

pub fn numbered_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

pub fn kernel_error(error: io::Error) -> Issue {
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EPERM) => Issue::PermissionDenied,
        Some(libc::EINVAL | libc::ENOTTY | libc::ENODEV | libc::EOPNOTSUPP | libc::ENOSYS) => {
            Issue::Unsupported
        }
        _ => source_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_and_power_counters_keep_measured_zero_and_reject_reset_and_multiplexed_data() {
        let time = Instant::now();
        let before = CounterSample {
            value: 50,
            enabled: 10,
            running: 10,
            at: time,
        };
        let next = CounterSample {
            value: 250_000_050,
            enabled: 1_000_000_010,
            running: 1_000_000_010,
            at: time + Duration::from_secs(1),
        };
        assert_eq!(counter_rate(Some(before), next, 100.0, 100.0), Ok(25.0));
        assert_eq!(
            counter_rate(
                Some(before),
                CounterSample { value: 50, ..next },
                100.0,
                100.0
            ),
            Ok(0.0)
        );
        assert_eq!(counter_rate(None, next, 100.0, 100.0), Err(Issue::Sampling));
        assert_eq!(
            counter_rate(
                Some(before),
                CounterSample { value: 10, ..next },
                100.0,
                100.0
            ),
            Err(Issue::Sampling)
        );
        assert_eq!(
            counter_rate(
                Some(before),
                CounterSample {
                    running: 11,
                    ..next
                },
                100.0,
                100.0
            ),
            Err(Issue::Sampling)
        );
        assert_eq!(
            counter_rate(
                Some(before),
                CounterSample {
                    at: time + Duration::from_secs(13),
                    ..next
                },
                100.0,
                100.0
            ),
            Err(Issue::Sampling)
        );
        assert_eq!(
            counter_rate(
                Some(before),
                CounterSample {
                    value: 2_000_000_050,
                    ..next
                },
                1.0,
                10_000.0
            ),
            Ok(2.0)
        );
        assert_eq!(
            kernel_error(io::Error::from_raw_os_error(libc::EACCES)),
            Issue::PermissionDenied
        );
    }

    #[test]
    fn maps_rapl_to_a_unique_gpu_package_and_only_names_engine_events() {
        let root = tempfile::tempdir().unwrap();
        for (cpu, package) in [(0, "2"), (1, "2"), (2, "3")] {
            let path = root
                .path()
                .join(format!("devices/system/cpu/cpu{cpu}/topology"));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("physical_package_id"), package).unwrap();
        }
        assert_eq!(unique_package(root.path(), cpu_ids("0-1").unwrap()), Ok(2));
        assert_eq!(
            unique_package(root.path(), cpu_ids("0-1,2").unwrap()),
            Err(Issue::Unsupported)
        );
        assert_eq!(engine_label("rcs0").as_deref(), Some("Render 0"));
        assert_eq!(engine_label("vcs1").as_deref(), Some("Video 1"));
        assert_eq!(engine_label("vcs0-sema"), None);
        assert_eq!(event_config("event=0x04", "event"), Ok(4));
    }
}
