use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};

use super::{Device, GpuIssue, Reading, attribute, numbered_name, pci_address, source_error};
use crate::metrics::{BASELINE_MAX_AGE, MAX_SAFE_INTEGER};
use intel_gpu_perf::{
    Counter, Engine, INTEGRATED_SLOT, MAX_ENGINES, discover_engines, engine_label, rapl_counter,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum MemoryKind {
    Shared,
    Dedicated,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EngineReading {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) utilization_percent: Reading<f64>,
}

#[derive(Default)]
pub(super) struct State {
    revision: u64,
    devices: BTreeMap<String, DeviceState>,
}

#[derive(Default)]
struct DeviceState {
    // Cached across samples. Detected CPUs and devices are checked again after observation resumes.
    engines: Option<Result<Vec<Engine>, GpuIssue>>,
    energy: Option<EnergyBaseline>,
    rapl: Option<Result<Counter, GpuIssue>>,
    memory: Option<Result<Memory, GpuIssue>>,
}

impl State {
    pub(super) fn prepare(&mut self, revision: u64) {
        if self.revision != revision {
            self.devices.clear();
            self.revision = revision;
        }
    }

    pub(super) fn retain(&mut self, cards: &[super::Card]) {
        self.devices.retain(|id, _| {
            cards
                .iter()
                .any(|card| card.device.id == *id && card.intel_path.is_some())
        });
    }

    pub(super) fn update(&mut self, root: &Path, path: &Path, device: &mut Device) -> bool {
        let is_i915 = device.driver.as_deref() == Some("i915");
        let pci = pci_address(&device.id);
        let integrated = is_i915 && pci.as_deref() == Some(INTEGRATED_SLOT);
        let state = self.devices.entry(device.id.clone()).or_default();
        if integrated {
            device.memory_kind = Some(MemoryKind::Shared);
        }
        if is_i915 {
            match state.memory.get_or_insert_with(|| memory_regions(path)) {
                Ok(memory) => {
                    device.memory_kind = Some(memory.kind);
                    if let Some(total) = memory.total {
                        device.memory_total_bytes = Ok(total).into();
                        if let Some(used) = memory.used {
                            device.memory_used_bytes = Ok(used).into();
                        }
                    }
                }
                Err(issue) if *issue != GpuIssue::Unsupported => {
                    device.memory_used_bytes = Err(*issue).into();
                    device.memory_total_bytes = Err(*issue).into();
                }
                Err(_) => {}
            }
            if let Some(pci) = pci.as_deref() {
                match state
                    .engines
                    .get_or_insert_with(|| discover_engines(root, pci).map_err(Into::into))
                {
                    Ok(engines) => {
                        device.engines = engines
                            .iter_mut()
                            .filter_map(|engine| {
                                Some(EngineReading {
                                    id: engine.id.clone(),
                                    label: engine_label(&engine.id)?,
                                    utilization_percent: engine.sample().map_err(Into::into).into(),
                                })
                            })
                            .collect();
                        if !device.engines.is_empty()
                            && device.engines.iter().all(|engine| {
                                engine.utilization_percent.issue == Some(GpuIssue::PermissionDenied)
                            })
                        {
                            device.utilization_percent = Err(GpuIssue::PermissionDenied).into();
                        }
                    }
                    Err(issue) => device.utilization_percent = Err(*issue).into(),
                }
            }
        }
        let mut rapl_denied = false;
        if device.power_watts.issue == Some(GpuIssue::Unsupported) {
            let power = match device_energy(path, device.driver.as_deref()) {
                Ok((source, joules)) => {
                    power_from_energy(&mut state.energy, source, joules, Instant::now())
                }
                Err(GpuIssue::Unsupported) if integrated => {
                    state.energy = None;
                    let power = state
                        .rapl
                        .get_or_insert_with(|| rapl_counter(root, path).map_err(Into::into))
                        .as_mut()
                        .map_err(|issue| *issue)
                        .and_then(|counter| counter.rate(10_000.0).map_err(Into::into));
                    rapl_denied = power == Err(GpuIssue::PermissionDenied);
                    power
                }
                Err(issue) => {
                    state.energy = None;
                    Err(issue)
                }
            };
            device.power_watts = power.into();
        }
        rapl_denied
    }
}

fn device_energy(device: &Path, driver: Option<&str>) -> Result<(PathBuf, u64), GpuIssue> {
    let driver = driver.ok_or(GpuIssue::Unsupported)?;
    let hwmon = fs::canonicalize(device.join("hwmon")).map_err(source_error)?;
    if !hwmon.starts_with(device) {
        return Err(GpuIssue::MalformedData);
    }
    for entry in fs::read_dir(hwmon).map_err(source_error)?.take(MAX_ENGINES) {
        let entry = entry.map_err(source_error)?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| numbered_name(name, "hwmon"))
        {
            continue;
        }
        let path = fs::canonicalize(entry.path()).map_err(source_error)?;
        if !path.starts_with(device) {
            continue;
        }
        if attribute(&path.join("name")).as_deref() == Ok(driver) {
            let source = path.join("energy1_input");
            let value = attribute(&source)?
                .parse()
                .map_err(|_| GpuIssue::MalformedData)?;
            return Ok((source, value));
        }
    }
    Err(GpuIssue::Unsupported)
}

type EnergyBaseline = (PathBuf, u64, Instant);

fn power_from_energy(
    previous: &mut Option<EnergyBaseline>,
    source: PathBuf,
    value: u64,
    now: Instant,
) -> Result<f64, GpuIssue> {
    let previous = previous
        .replace((source.clone(), value, now))
        .ok_or(GpuIssue::Sampling)?;
    if previous.0 != source {
        return Err(GpuIssue::Sampling);
    }
    let elapsed = now.saturating_duration_since(previous.2);
    let delta = value.checked_sub(previous.1).ok_or(GpuIssue::Sampling)?;
    if elapsed.is_zero() || elapsed > BASELINE_MAX_AGE {
        return Err(GpuIssue::Sampling);
    }
    let power = delta as f64 / 1_000_000.0 / elapsed.as_secs_f64();
    (0.0..=10_000.0)
        .contains(&power)
        .then_some(power)
        .ok_or(GpuIssue::MalformedData)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Memory {
    kind: MemoryKind,
    total: Option<u64>,
    used: Option<u64>,
}

#[repr(C)]
struct QueryItem {
    id: u64,
    length: i32,
    flags: u32,
    data_ptr: u64,
}

#[repr(C)]
struct Query {
    num_items: u32,
    flags: u32,
    items_ptr: u64,
}

const MEMORY_REGIONS: u64 = 4;
const DRM_IOCTL_I915_QUERY: rustix::ioctl::Opcode =
    rustix::ioctl::opcode::read_write::<Query>(b'd', 0x40 + 0x39);
const REGIONS_HEADER: usize = 16;
const REGION_SIZE: usize = 88;
const MAX_REGIONS: usize = 16;
const MAX_DRM_ENTRIES: usize = 192;

fn memory_regions(device: &Path) -> Result<Memory, GpuIssue> {
    let render = fs::read_dir(device.join("drm"))
        .map_err(source_error)?
        .take(MAX_DRM_ENTRIES)
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| numbered_name(name, "renderD"))
        })
        .ok_or(GpuIssue::Unsupported)?;
    let path = fs::canonicalize(render.path()).map_err(source_error)?;
    if !path.starts_with(device) {
        return Err(GpuIssue::MalformedData);
    }
    let stat = attribute(&path.join("dev"))?;
    let (major, minor) = stat.split_once(':').ok_or(GpuIssue::MalformedData)?;
    let major: u32 = major.parse().map_err(|_| GpuIssue::MalformedData)?;
    let minor: u32 = minor.parse().map_err(|_| GpuIssue::MalformedData)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(Path::new("/dev/dri").join(render.file_name()))
        .map_err(source_error)?;
    let metadata = file.metadata().map_err(source_error)?;
    if !metadata.file_type().is_char_device() || metadata.rdev() != libc::makedev(major, minor) {
        return Err(GpuIssue::MalformedData);
    }

    let mut item = QueryItem {
        id: MEMORY_REGIONS,
        length: 0,
        flags: 0,
        data_ptr: 0,
    };
    let mut query = Query {
        num_items: 1,
        flags: 0,
        items_ptr: (&raw mut item) as usize as u64,
    };
    query_regions(&file, &mut query)?;
    if item.length < 0 {
        return Err(query_error(io::Error::from_raw_os_error(
            item.length.saturating_neg(),
        )));
    }
    let length = usize::try_from(item.length).map_err(|_| GpuIssue::MalformedData)?;
    if !(REGIONS_HEADER..=REGIONS_HEADER + REGION_SIZE * MAX_REGIONS).contains(&length) {
        return Err(GpuIssue::LimitReached);
    }
    let mut storage = [0u64; (REGIONS_HEADER + REGION_SIZE * MAX_REGIONS) / 8];
    item.data_ptr = storage.as_mut_ptr() as usize as u64;
    query_regions(&file, &mut query)?;
    if item.length < 0 {
        return Err(query_error(io::Error::from_raw_os_error(
            item.length.saturating_neg(),
        )));
    }
    if item.length as usize != length {
        return Err(GpuIssue::MalformedData);
    }
    let bytes: Vec<_> = storage
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect();
    parse_memory(&bytes[..length])
}

fn query_regions(file: &File, query: &mut Query) -> Result<(), GpuIssue> {
    // The two caller-owned query buffers are live and aligned for the duration of the ioctl.
    unsafe {
        rustix::ioctl::ioctl(
            file,
            rustix::ioctl::Updater::<DRM_IOCTL_I915_QUERY, _>::new(query),
        )
    }
    .map_err(|error| query_error(io::Error::from_raw_os_error(error.raw_os_error())))
}

fn query_error(error: io::Error) -> GpuIssue {
    intel_gpu_perf::kernel_error(error).into()
}

fn parse_memory(bytes: &[u8]) -> Result<Memory, GpuIssue> {
    let count = u32::from_ne_bytes(
        bytes
            .get(..4)
            .ok_or(GpuIssue::MalformedData)?
            .try_into()
            .unwrap(),
    ) as usize;
    if count == 0 || count > MAX_REGIONS || bytes.len() != REGIONS_HEADER + REGION_SIZE * count {
        return Err(GpuIssue::MalformedData);
    }
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    let mut shared = false;
    for region in bytes[REGIONS_HEADER..].as_chunks::<REGION_SIZE>().0 {
        let kind = u16::from_ne_bytes(region[..2].try_into().unwrap());
        if kind == 0 {
            shared = true;
        }
        if kind != 1 {
            continue;
        }
        let size = u64::from_ne_bytes(region[8..16].try_into().unwrap());
        let available = u64::from_ne_bytes(region[16..24].try_into().unwrap());
        if size == 0 || size > MAX_SAFE_INTEGER || available > size {
            return Err(GpuIssue::MalformedData);
        }
        total = total
            .checked_add(size)
            .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
            .ok_or(GpuIssue::MalformedData)?;
        free += available;
    }
    if total == 0 {
        return if shared {
            Ok(Memory {
                kind: MemoryKind::Shared,
                total: None,
                used: None,
            })
        } else {
            Err(GpuIssue::Unsupported)
        };
    }
    // i915 masks unallocated_size as probed_size for unprivileged callers.
    Ok(Memory {
        kind: MemoryKind::Dedicated,
        total: Some(total),
        used: (free < total).then_some(total - free),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hwmon_power_uses_a_device_counter_and_resets_on_source_change() {
        let root = tempfile::tempdir().unwrap();
        let gt = root.path().join("hwmon/hwmon0");
        let whole_device = root.path().join("hwmon/hwmon1");
        fs::create_dir_all(&gt).unwrap();
        fs::create_dir_all(&whole_device).unwrap();
        fs::write(gt.join("name"), "i915_gt0").unwrap();
        fs::write(gt.join("energy1_input"), "25000000").unwrap();
        fs::write(whole_device.join("name"), "i915").unwrap();
        let source = whole_device.join("energy1_input");
        fs::write(&source, "1000000").unwrap();
        let time = Instant::now();
        let (path, first) = device_energy(root.path(), Some("i915")).unwrap();
        assert_eq!((path, first), (source.clone(), 1_000_000));
        let mut baseline = None;
        assert_eq!(
            power_from_energy(&mut baseline, source.clone(), first, time),
            Err(GpuIssue::Sampling)
        );
        assert_eq!(
            power_from_energy(
                &mut baseline,
                source.clone(),
                5_000_000,
                time + Duration::from_secs(2)
            ),
            Ok(2.0)
        );
        assert_eq!(
            power_from_energy(
                &mut baseline,
                source.clone(),
                100,
                time + Duration::from_secs(4)
            ),
            Err(GpuIssue::Sampling)
        );
        assert_eq!(
            power_from_energy(
                &mut baseline,
                gt.join("energy1_input"),
                100_000_000,
                time + Duration::from_secs(6)
            ),
            Err(GpuIssue::Sampling)
        );
    }

    fn memory_blob(kind: u16, total: u64, free: u64) -> [u8; REGIONS_HEADER + REGION_SIZE] {
        let mut blob = [0; REGIONS_HEADER + REGION_SIZE];
        blob[..4].copy_from_slice(&1u32.to_ne_bytes());
        blob[16..18].copy_from_slice(&kind.to_ne_bytes());
        blob[24..32].copy_from_slice(&total.to_ne_bytes());
        blob[32..40].copy_from_slice(&free.to_ne_bytes());
        blob
    }

    #[test]
    fn memory_regions_separate_shared_ram_from_vram_and_ignore_masked_free_bytes() {
        assert_eq!(
            parse_memory(&memory_blob(0, 64, 64)),
            Ok(Memory {
                kind: MemoryKind::Shared,
                total: None,
                used: None
            })
        );
        assert_eq!(
            parse_memory(&memory_blob(1, 64, 64)),
            Ok(Memory {
                kind: MemoryKind::Dedicated,
                total: Some(64),
                used: None
            })
        );
        assert_eq!(
            parse_memory(&memory_blob(1, 64, 16)),
            Ok(Memory {
                kind: MemoryKind::Dedicated,
                total: Some(64),
                used: Some(48)
            })
        );
        assert_eq!(
            parse_memory(&memory_blob(1, 64, 65)),
            Err(GpuIssue::MalformedData)
        );
        assert_eq!(parse_memory(&[0; 2]), Err(GpuIssue::MalformedData));
    }
}
