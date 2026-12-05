use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as BlockingMutex},
    time::{Duration, Instant},
};

use futures_lite::future::{race, zip};
use serde::Serialize;
use tauri::async_runtime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, Semaphore, watch},
    time::timeout,
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HANDLE,
        },
        Graphics::Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE,
            DXGI_ERROR_NOT_FOUND, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
            DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
            IDXGIFactory1,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
            OPEN_EXISTING,
        },
        System::{
            Performance::{
                PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W,
                PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PDH_NO_DATA,
                PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
                PdhGetFormattedCounterArrayW, PdhOpenQueryW,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::CREATE_NO_WINDOW,
        },
    },
    core::{Interface, PCWSTR, w},
};

use super::{BASELINE_MAX_AGE, COALESCE_FOR, MAX_SAFE_INTEGER, sanitize_label};

const MAX_DEVICES: usize = 8;
const MAX_ENGINES_PER_DEVICE: usize = 12;
const MAX_PDH_BUFFER_BYTES: usize = 4 * 1_024 * 1_024;
const MAX_NVIDIA_OUTPUT: usize = 16 * 1_024;
const DXGI_PDH_TIMEOUT: Duration = Duration::from_millis(200);
const NVIDIA_TIMEOUT: Duration = Duration::from_millis(280);
const REAP_TIMEOUT: Duration = Duration::from_millis(50);
const DEDICATED_VRAM_THRESHOLD: u64 = 256 * 1_024 * 1_024;

const VENDOR_AMD: u32 = 0x1002;
const VENDOR_INTEL: u32 = 0x8086;
const VENDOR_NVIDIA: u32 = 0x10DE;
const VENDOR_MICROSOFT: u32 = 0x1414;
const DEVICE_BASIC_RENDER: u32 = 0x008C;

const NVIDIA_QUERY_ARG: &str = "--query-gpu=pci.bus_id,pci.device_id,pci.sub_device_id,name,driver_version,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,clocks.current.graphics";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum GpuIssue {
    Unsupported,
    Sampling,
    MissingTool,
    DriverUnavailable,
    #[allow(dead_code)]
    Sleeping,
    PermissionDenied,
    ReadFailed,
    MalformedData,
    LimitReached,
    Timeout,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Reading<T> {
    pub(super) value: Option<T>,
    pub(super) issue: Option<GpuIssue>,
}

impl<T> From<Result<T, GpuIssue>> for Reading<T> {
    fn from(result: Result<T, GpuIssue>) -> Self {
        match result {
            Ok(value) => Self {
                value: Some(value),
                issue: None,
            },
            Err(issue) => Self {
                value: None,
                issue: Some(issue),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Vendor {
    Amd,
    Intel,
    Nvidia,
    Other,
}

impl Vendor {
    fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            VENDOR_AMD => Self::Amd,
            VENDOR_INTEL => Self::Intel,
            VENDOR_NVIDIA => Self::Nvidia,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum MemoryKind {
    #[allow(dead_code)]
    Shared,
    Dedicated,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EngineReading {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) utilization_percent: Reading<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Device {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) vendor: Vendor,
    pub(super) driver: Option<String>,
    pub(super) utilization_percent: Reading<f64>,
    pub(super) memory_used_bytes: Reading<u64>,
    pub(super) memory_total_bytes: Reading<u64>,
    pub(super) temperature_celsius: Reading<f64>,
    pub(super) power_watts: Reading<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) clock_mhz: Option<Reading<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) memory_kind: Option<MemoryKind>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) engines: Vec<EngineReading>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GpuSnapshot {
    pub(super) sampled_at: String,
    pub(super) devices: Vec<Device>,
    pub(super) issue: Option<GpuIssue>,
    pub(super) truncated: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Demand {
    selected: bool,
    revision: u64,
}

struct PdhSession {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    revision: u64,
    last_collected: Option<Instant>,
}

// SAFETY: `PDH_HQUERY` and `PDH_HCOUNTER` are opaque Win32 handles accessed exclusively while
// holding `GpuSampler::pdh`'s mutex, so moving them across worker threads is sound.
unsafe impl Send for PdhSession {}

impl Drop for PdhSession {
    fn drop(&mut self) {
        if !self.query.is_invalid() {
            // SAFETY: `self.query` was opened by `PdhOpenQueryW` and is closed exactly once here.
            unsafe {
                let _ = PdhCloseQuery(self.query);
            }
        }
    }
}

pub(super) struct GpuSampler {
    demand: watch::Sender<Demand>,
    cache: Mutex<Option<(u64, Instant, GpuSnapshot)>>,
    probe_gate: Arc<Semaphore>,
    pdh: Arc<BlockingMutex<Option<PdhSession>>>,
}

impl Default for GpuSampler {
    fn default() -> Self {
        Self {
            demand: watch::Sender::new(Demand::default()),
            cache: Mutex::new(None),
            probe_gate: Arc::new(Semaphore::new(1)),
            pdh: Arc::new(BlockingMutex::new(None)),
        }
    }
}

impl GpuSampler {
    pub(super) fn select(&self, selected: bool) {
        let changed = self.demand.send_if_modified(|current| {
            if current.selected == selected {
                return false;
            }
            current.revision += 1;
            current.selected = selected;
            true
        });
        if changed && !selected {
            if let Ok(mut pdh) = self.pdh.lock() {
                *pdh = None;
            }
            if let Ok(mut cache) = self.cache.try_lock() {
                *cache = None;
            }
        }
    }

    pub(super) async fn sample(&self, requested_at: Instant) -> Option<GpuSnapshot> {
        let mut changes = self.demand.subscribe();
        let demand = *changes.borrow_and_update();
        if !demand.selected {
            return None;
        }
        race(
            async {
                let mut cache = self.cache.lock().await;
                if let Some((revision, previous, snapshot)) = cache.as_ref()
                    && *revision == demand.revision
                    && requested_at.saturating_duration_since(*previous) < COALESCE_FOR
                {
                    return Some(snapshot.clone());
                }
                let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
                let snapshot = match self.read_dxgi_and_pdh(demand).await {
                    Ok((mut adapters, pdh_result, truncated)) => {
                        let has_nvidia = adapters
                            .iter()
                            .any(|adapter| adapter.vendor == Vendor::Nvidia);
                        let nvidia_result = if has_nvidia {
                            Some(fetch_nvidia_smi().await)
                        } else {
                            None
                        };
                        let devices = build_devices(&mut adapters, pdh_result, nvidia_result);
                        GpuSnapshot {
                            sampled_at,
                            devices,
                            issue: None,
                            truncated,
                        }
                    }
                    Err(issue) => GpuSnapshot {
                        sampled_at,
                        devices: Vec::new(),
                        issue: Some(issue),
                        truncated: false,
                    },
                };
                if *self.demand.borrow() != demand {
                    return None;
                }
                *cache = Some((demand.revision, requested_at, snapshot.clone()));
                Some(snapshot)
            },
            async {
                let _ = changes.changed().await;
                None
            },
        )
        .await
    }

    pub(super) fn timeout_snapshot(&self) -> Option<GpuSnapshot> {
        if !self.demand.borrow().selected {
            return None;
        }
        let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
        Some(GpuSnapshot {
            sampled_at,
            devices: Vec::new(),
            issue: Some(GpuIssue::Timeout),
            truncated: false,
        })
    }

    async fn read_dxgi_and_pdh(
        &self,
        demand: Demand,
    ) -> Result<(Vec<DxgiAdapterInfo>, PdhResult, bool), GpuIssue> {
        let Ok(permit) = Arc::clone(&self.probe_gate).try_acquire_owned() else {
            return Err(GpuIssue::Timeout);
        };
        let changes = self.demand.subscribe();
        let pdh = Arc::clone(&self.pdh);
        let job = async_runtime::spawn_blocking(move || {
            let _permit = permit;
            if *changes.borrow() != demand {
                return Err(GpuIssue::ReadFailed);
            }
            let (adapters, truncated) = enumerate_dxgi_adapters()?;
            if *changes.borrow() != demand {
                return Err(GpuIssue::ReadFailed);
            }
            let pdh_result = if adapters.is_empty() {
                PdhResult::Ready(HashMap::new())
            } else {
                let mut guard = pdh.lock().unwrap_or_else(|poison| poison.into_inner());
                sample_pdh_gpu_engines(&mut guard, demand.revision, Instant::now())
            };
            if *changes.borrow() != demand {
                let mut guard = pdh.lock().unwrap_or_else(|poison| poison.into_inner());
                *guard = None;
                return Err(GpuIssue::ReadFailed);
            }
            Ok((adapters, pdh_result, truncated))
        });
        timeout(DXGI_PDH_TIMEOUT, job)
            .await
            .map_err(|_| GpuIssue::Timeout)?
            .map_err(|_| GpuIssue::ReadFailed)?
    }
}

#[derive(Clone, Debug)]
pub(super) struct DxgiAdapterInfo {
    pub(super) luid_high: u32,
    pub(super) luid_low: u32,
    pub(super) vendor_id: u32,
    pub(super) device_id: u32,
    pub(super) subsys_id: u32,
    pub(super) vendor: Vendor,
    pub(super) name: String,
    pub(super) memory_kind: Option<MemoryKind>,
    pub(super) memory_used_bytes: Result<u64, GpuIssue>,
    pub(super) memory_total_bytes: Result<u64, GpuIssue>,
}

impl DxgiAdapterInfo {
    fn luid_key(&self) -> (u32, u32) {
        (self.luid_high, self.luid_low)
    }

    fn stable_id(&self) -> String {
        format!("luid:{:08x}:{:08x}", self.luid_high, self.luid_low)
    }
}

pub(super) fn classify_memory_usage(
    dedicated_vram: u64,
    shared_sys_mem: u64,
    local_info: Option<(u64, u64)>,     // (current_usage, budget)
    non_local_info: Option<(u64, u64)>, // (current_usage, budget)
) -> (
    Option<MemoryKind>,
    Result<u64, GpuIssue>,
    Result<u64, GpuIssue>,
) {
    let is_discrete =
        dedicated_vram > DEDICATED_VRAM_THRESHOLD || (dedicated_vram > 0 && shared_sys_mem == 0);
    if is_discrete {
        let total_raw = if dedicated_vram > 0 {
            Some(dedicated_vram)
        } else {
            local_info.map(|(_, budget)| budget).filter(|&b| b > 0)
        };
        let total = match total_raw {
            Some(bytes) if bytes <= MAX_SAFE_INTEGER => Ok(bytes),
            Some(_) => Err(GpuIssue::MalformedData),
            None => Err(GpuIssue::Unsupported),
        };
        let used = match (local_info, total) {
            (Some((usage, _)), Ok(max_total)) => Ok(usage.min(max_total)),
            (Some((usage, _)), Err(_)) if usage <= MAX_SAFE_INTEGER => Ok(usage),
            (Some(_), Err(_)) => Err(GpuIssue::MalformedData),
            (None, _) => Err(GpuIssue::Unsupported),
        };
        (Some(MemoryKind::Dedicated), used, total)
    } else {
        // Leave `memory_kind: None` for integrated/UMA GPUs when live DXGI usage/total bytes
        // are available so the UI displays live GPU memory metrics and charts.
        let total_raw = dedicated_vram.saturating_add(shared_sys_mem);
        let fallback_budget = local_info
            .map(|(_, b)| b)
            .unwrap_or(0)
            .saturating_add(non_local_info.map(|(_, b)| b).unwrap_or(0));
        let total_candidate = if total_raw > 0 {
            total_raw
        } else {
            fallback_budget
        };
        let total = if total_candidate == 0 {
            Err(GpuIssue::Unsupported)
        } else if total_candidate <= MAX_SAFE_INTEGER {
            Ok(total_candidate)
        } else {
            Err(GpuIssue::MalformedData)
        };
        let used = match (local_info, non_local_info) {
            (None, None) => Err(GpuIssue::Unsupported),
            (local, non_local) => {
                let raw = local
                    .map(|(u, _)| u)
                    .unwrap_or(0)
                    .saturating_add(non_local.map(|(u, _)| u).unwrap_or(0));
                match total {
                    Ok(max_total) => Ok(raw.min(max_total)),
                    Err(_) if raw <= MAX_SAFE_INTEGER => Ok(raw),
                    Err(_) => Err(GpuIssue::MalformedData),
                }
            }
        };
        (None, used, total)
    }
}

fn decode_utf16_z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn is_software_adapter(desc: &DXGI_ADAPTER_DESC1) -> bool {
    (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0
        || (desc.VendorId == VENDOR_MICROSOFT && desc.DeviceId == DEVICE_BASIC_RENDER)
}

fn enumerate_dxgi_adapters() -> Result<(Vec<DxgiAdapterInfo>, bool), GpuIssue> {
    // SAFETY: `CreateDXGIFactory1` creates a standard read-only DXGI factory COM object.
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|_| GpuIssue::DriverUnavailable)?;

    let mut seen_luids = HashMap::<(u32, u32), ()>::new();
    let mut adapters = Vec::new();
    let mut truncated = false;
    let mut index = 0u32;

    loop {
        // SAFETY: `EnumAdapters1` returns `DXGI_ERROR_NOT_FOUND` once enumeration finishes.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => return Err(GpuIssue::ReadFailed),
        };
        index = index.saturating_add(1);
        if index > 64 {
            truncated = true;
            break;
        }
        // SAFETY: `adapter` is a valid `IDXGIAdapter1` COM interface.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if is_software_adapter(&desc) {
            continue;
        }
        let luid_high = desc.AdapterLuid.HighPart as u32;
        let luid_low = desc.AdapterLuid.LowPart;
        if seen_luids.insert((luid_high, luid_low), ()).is_some() {
            continue;
        }
        if adapters.len() >= MAX_DEVICES {
            truncated = true;
            break;
        }

        let vendor = Vendor::from_pci_id(desc.VendorId);
        let mut name = sanitize_label(&decode_utf16_z(&desc.Description));
        if name.is_empty() {
            name = match vendor {
                Vendor::Amd => "AMD GPU".to_owned(),
                Vendor::Intel => "Intel GPU".to_owned(),
                Vendor::Nvidia => "NVIDIA GPU".to_owned(),
                Vendor::Other => "Graphics Adapter".to_owned(),
            };
        }

        let (local_info, non_local_info) = match adapter.cast::<IDXGIAdapter3>() {
            Ok(adapter3) => {
                let mut local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                // SAFETY: `local` is valid writable storage for `QueryVideoMemoryInfo`.
                let local_res = unsafe {
                    adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut local)
                }
                .ok()
                .map(|()| (local.CurrentUsage, local.Budget));

                let mut non_local = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                // SAFETY: `non_local` is valid writable storage for `QueryVideoMemoryInfo`.
                let non_local_res = unsafe {
                    adapter3.QueryVideoMemoryInfo(
                        0,
                        DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
                        &mut non_local,
                    )
                }
                .ok()
                .map(|()| (non_local.CurrentUsage, non_local.Budget));

                (local_res, non_local_res)
            }
            Err(_) => (None, None),
        };

        let (memory_kind, memory_used_bytes, memory_total_bytes) = classify_memory_usage(
            desc.DedicatedVideoMemory as u64,
            desc.SharedSystemMemory as u64,
            local_info,
            non_local_info,
        );

        adapters.push(DxgiAdapterInfo {
            luid_high,
            luid_low,
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            subsys_id: desc.SubSysId,
            vendor,
            name,
            memory_kind,
            memory_used_bytes,
            memory_total_bytes,
        });
    }

    // Disambiguate identical display names if a multi-GPU system has duplicate models.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for adapter in &adapters {
        *name_counts.entry(adapter.name.clone()).or_default() += 1;
    }
    let mut name_ordinals: HashMap<String, usize> = HashMap::new();
    for adapter in &mut adapters {
        if name_counts.get(&adapter.name).copied().unwrap_or(0) > 1 {
            let ordinal = name_ordinals
                .entry(adapter.name.clone())
                .and_modify(|n| *n += 1)
                .or_insert(1);
            adapter.name = format!("{} #{ordinal}", adapter.name);
        }
    }

    Ok((adapters, truncated))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct PdhAdapterUtilization {
    pub(super) overall_percent: f64,
    pub(super) engines: Vec<EngineReading>,
}

#[derive(Clone, Debug)]
pub(super) enum PdhResult {
    Ready(HashMap<(u32, u32), PdhAdapterUtilization>),
    Sampling,
    Unavailable(GpuIssue),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedEngineInstance {
    pub(super) luid_high: u32,
    pub(super) luid_low: u32,
    pub(super) phys: u32,
    pub(super) eng: u32,
    pub(super) engtype: String,
}

pub(super) fn parse_gpu_engine_instance(name: &str) -> Option<ParsedEngineInstance> {
    // Format: pid_<N>_luid_0x<HIGH>_0x<LOW>_phys_<P>_eng_<E>_engtype_<TYPE>
    let (_, after_luid) = name.split_once("_luid_")?;
    let (high_hex, rest) = after_luid.split_once('_')?;
    let (low_hex, rest) = rest.split_once("_phys_")?;
    let (phys_str, rest) = rest.split_once("_eng_")?;
    let (eng_str, engtype_raw) = rest.split_once("_engtype_")?;

    let luid_high = parse_hex_u32(high_hex)?;
    let luid_low = parse_hex_u32(low_hex)?;
    let phys = phys_str.parse::<u32>().ok()?;
    let eng = eng_str.parse::<u32>().ok()?;
    let engtype = sanitize_label(engtype_raw);
    if engtype.is_empty() {
        return None;
    }

    Some(ParsedEngineInstance {
        luid_high,
        luid_low,
        phys,
        eng,
        engtype,
    })
}

fn parse_hex_u32(raw: &str) -> Option<u32> {
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn friendly_engine_label(raw: &str) -> (String, String) {
    let lower = raw.to_ascii_lowercase();
    let normalized = lower.replace([' ', '-', '_'], "");
    match normalized.as_str() {
        "3d" => ("3d".to_owned(), "3D".to_owned()),
        "compute" | "compute0" | "compute1" => ("compute".to_owned(), "Compute".to_owned()),
        "copy" => ("copy".to_owned(), "Copy".to_owned()),
        "videodecode" => ("video_decode".to_owned(), "Video Decode".to_owned()),
        "videoencode" => ("video_encode".to_owned(), "Video Encode".to_owned()),
        "videoprocessing" => ("video_processing".to_owned(), "Video Processing".to_owned()),
        "videocodec" => ("video_codec".to_owned(), "Video Codec".to_owned()),
        "vr" => ("vr".to_owned(), "VR".to_owned()),
        "overlay" => ("overlay".to_owned(), "Overlay".to_owned()),
        "security" => ("security".to_owned(), "Security".to_owned()),
        "highpriority3d" => ("high_priority_3d".to_owned(), "High Priority 3D".to_owned()),
        "highprioritycompute" => (
            "high_priority_compute".to_owned(),
            "High Priority Compute".to_owned(),
        ),
        _ => {
            let id = lower
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .take(32)
                .collect::<String>();
            let label = raw.chars().take(32).collect::<String>();
            (id, label)
        }
    }
}

pub(super) fn aggregate_pdh_samples<'a>(
    samples: impl IntoIterator<Item = (&'a str, f64)>,
) -> HashMap<(u32, u32), PdhAdapterUtilization> {
    // Sum per-PID samples into each physical engine `(luid, phys, eng, engtype)`.
    let mut per_engine: HashMap<(u32, u32, u32, u32, String), f64> = HashMap::new();
    for (instance_name, value) in samples {
        if !value.is_finite() || value < 0.0 {
            continue;
        }
        let Some(parsed) = parse_gpu_engine_instance(instance_name) else {
            continue;
        };
        let key = (
            parsed.luid_high,
            parsed.luid_low,
            parsed.phys,
            parsed.eng,
            parsed.engtype,
        );
        let entry = per_engine.entry(key).or_insert(0.0);
        *entry = (*entry + value).clamp(0.0, 100.0);
    }

    type EngineByType = BTreeMap<String, (String, f64)>;
    // Group by adapter LUID: overall utilization is max across physical engines,
    // and each engine type takes the max across its physical engine indices.
    let mut per_adapter: HashMap<(u32, u32), (f64, EngineByType)> = HashMap::new();
    for ((luid_high, luid_low, _phys, _eng, engtype), util) in per_engine {
        let clamped = util.clamp(0.0, 100.0);
        let entry = per_adapter
            .entry((luid_high, luid_low))
            .or_insert_with(|| (0.0, BTreeMap::new()));
        if clamped > entry.0 {
            entry.0 = clamped;
        }
        let (eng_id, eng_label) = friendly_engine_label(&engtype);
        entry
            .1
            .entry(eng_id)
            .and_modify(|(_, existing)| {
                if clamped > *existing {
                    *existing = clamped;
                }
            })
            .or_insert((eng_label, clamped));
    }

    per_adapter
        .into_iter()
        .map(|(luid, (overall_percent, by_type))| {
            let mut engines: Vec<EngineReading> = by_type
                .into_iter()
                .map(|(id, (label, pct))| EngineReading {
                    id,
                    label,
                    utilization_percent: Ok(pct).into(),
                })
                .collect();
            engines.sort_by(|left, right| left.label.cmp(&right.label));
            engines.truncate(MAX_ENGINES_PER_DEVICE);
            (
                luid,
                PdhAdapterUtilization {
                    overall_percent,
                    engines,
                },
            )
        })
        .collect()
}

fn open_pdh_session(revision: u64) -> Result<PdhSession, GpuIssue> {
    let mut query = PDH_HQUERY::default();
    // SAFETY: `PdhOpenQueryW` initializes `query` on success.
    let open_status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
    if open_status != ERROR_SUCCESS.0 {
        return Err(if open_status == ERROR_ACCESS_DENIED.0 {
            GpuIssue::PermissionDenied
        } else {
            GpuIssue::Unsupported
        });
    }
    let mut session = PdhSession {
        query,
        counter: PDH_HCOUNTER::default(),
        revision,
        last_collected: None,
    };
    let mut counter = PDH_HCOUNTER::default();
    // SAFETY: `session.query` is a valid open PDH query; English counter name is locale-independent.
    let add_status = unsafe {
        PdhAddEnglishCounterW(
            session.query,
            w!("\\GPU Engine(*)\\Utilization Percentage"),
            0,
            &mut counter,
        )
    };
    if add_status != ERROR_SUCCESS.0 {
        return Err(if add_status == ERROR_ACCESS_DENIED.0 {
            GpuIssue::PermissionDenied
        } else {
            GpuIssue::Unsupported
        });
    }
    session.counter = counter;
    Ok(session)
}

fn sample_pdh_gpu_engines(slot: &mut Option<PdhSession>, revision: u64, now: Instant) -> PdhResult {
    let needs_reopen = match slot.as_ref() {
        None => true,
        Some(session) => {
            session.revision != revision
                || session
                    .last_collected
                    .is_some_and(|prev| now.saturating_duration_since(prev) > BASELINE_MAX_AGE)
        }
    };
    if needs_reopen {
        *slot = None;
        match open_pdh_session(revision) {
            Ok(mut session) => {
                // SAFETY: `session.query` is open and has the GPU Engine counter attached.
                let status = unsafe { PdhCollectQueryData(session.query) };
                if status != ERROR_SUCCESS.0 {
                    return PdhResult::Unavailable(if status == ERROR_ACCESS_DENIED.0 {
                        GpuIssue::PermissionDenied
                    } else {
                        GpuIssue::Unsupported
                    });
                }
                session.last_collected = Some(now);
                *slot = Some(session);
                return PdhResult::Sampling;
            }
            Err(issue) => return PdhResult::Unavailable(issue),
        }
    }

    let Some(session) = slot.as_mut() else {
        return PdhResult::Sampling;
    };
    // SAFETY: `session.query` is a live PDH query with a baseline already collected.
    let collect_status = unsafe { PdhCollectQueryData(session.query) };
    if collect_status != ERROR_SUCCESS.0 {
        *slot = None;
        return PdhResult::Unavailable(if collect_status == ERROR_ACCESS_DENIED.0 {
            GpuIssue::PermissionDenied
        } else {
            GpuIssue::ReadFailed
        });
    }
    session.last_collected = Some(now);

    let mut buffer_bytes: u32 = 0;
    let mut item_count: u32 = 0;
    // SAFETY: Size-query call with `None` buffer returns `PDH_MORE_DATA` and sets `buffer_bytes`.
    let size_status = unsafe {
        PdhGetFormattedCounterArrayW(
            session.counter,
            PDH_FMT_DOUBLE,
            &mut buffer_bytes,
            &mut item_count,
            None,
        )
    };
    if size_status == PDH_NO_DATA {
        return PdhResult::Ready(HashMap::new());
    }
    if size_status != PDH_MORE_DATA && size_status != ERROR_SUCCESS.0 {
        return PdhResult::Unavailable(GpuIssue::ReadFailed);
    }
    if buffer_bytes == 0 || item_count == 0 {
        return PdhResult::Ready(HashMap::new());
    }
    if buffer_bytes as usize > MAX_PDH_BUFFER_BYTES {
        return PdhResult::Unavailable(GpuIssue::LimitReached);
    }

    let words = (buffer_bytes as usize).div_ceil(size_of::<u64>());
    let mut aligned = vec![0u64; words];
    let mut actual_bytes = (words * size_of::<u64>()) as u32;
    let mut actual_count: u32 = 0;
    // SAFETY: `aligned` is 8-byte aligned and sized >= `buffer_bytes` for `PDH_FMT_COUNTERVALUE_ITEM_W`.
    let read_status = unsafe {
        PdhGetFormattedCounterArrayW(
            session.counter,
            PDH_FMT_DOUBLE,
            &mut actual_bytes,
            &mut actual_count,
            Some(aligned.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>()),
        )
    };
    if read_status == PDH_NO_DATA {
        return PdhResult::Ready(HashMap::new());
    }
    if read_status != ERROR_SUCCESS.0 {
        return PdhResult::Unavailable(if read_status == PDH_MORE_DATA {
            GpuIssue::LimitReached
        } else {
            GpuIssue::ReadFailed
        });
    }

    let count = actual_count as usize;
    let max_items = (aligned.len() * size_of::<u64>()) / size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let count = count.min(max_items);

    let mut owned_samples: Vec<(String, f64)> = Vec::with_capacity(count);
    // SAFETY: `aligned` holds `count` initialized `PDH_FMT_COUNTERVALUE_ITEM_W` structs and their
    // trailing NUL-terminated UTF-16 `szName` strings within the same buffer.
    unsafe {
        let items = std::slice::from_raw_parts(
            aligned.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(),
            count,
        );
        for item in items {
            if item.FmtValue.CStatus != PDH_CSTATUS_VALID_DATA
                && item.FmtValue.CStatus != PDH_CSTATUS_NEW_DATA
            {
                continue;
            }
            if item.szName.is_null() {
                continue;
            }
            let Ok(name) = item.szName.to_string() else {
                continue;
            };
            let value = item.FmtValue.Anonymous.doubleValue;
            owned_samples.push((name, value));
        }
    }

    let aggregated = aggregate_pdh_samples(
        owned_samples
            .iter()
            .map(|(name, value)| (name.as_str(), *value)),
    );
    PdhResult::Ready(aggregated)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct NvidiaRow {
    pub(super) vendor_id: u32,
    pub(super) device_id: u32,
    pub(super) subsys_id: u32,
    pub(super) name: Option<String>,
    pub(super) driver_version: Option<String>,
    pub(super) utilization_percent: Result<f64, GpuIssue>,
    pub(super) memory_used_bytes: Result<u64, GpuIssue>,
    pub(super) memory_total_bytes: Result<u64, GpuIssue>,
    pub(super) temperature_celsius: Result<f64, GpuIssue>,
    pub(super) power_watts: Result<f64, GpuIssue>,
    pub(super) clock_mhz: Result<f64, GpuIssue>,
}

fn system32_dir() -> Result<PathBuf, GpuIssue> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is valid writable UTF-16 storage passed to `GetSystemDirectoryW`.
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 {
            return Err(GpuIssue::MissingTool);
        }
        if len < buf.len() {
            let text = String::from_utf16(&buf[..len]).map_err(|_| GpuIssue::MalformedData)?;
            return Ok(PathBuf::from(text));
        }
        if len > 4096 {
            return Err(GpuIssue::LimitReached);
        }
        buf.resize(len + 1, 0);
    }
}

fn verify_pinned_nvidia_smi(system32: &Path) -> Result<PathBuf, GpuIssue> {
    let exe_path = system32.join("nvidia-smi.exe");
    let wide: Vec<u16> = OsStr::new(&exe_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: Opens attribute handle without following reparse points so a spoofed symlink fails closed.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|err| {
        let code = err.code().0 as u32 & 0xFFFF;
        if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
            GpuIssue::MissingTool
        } else if code == ERROR_ACCESS_DENIED.0 {
            GpuIssue::PermissionDenied
        } else {
            GpuIssue::ReadFailed
        }
    })?;
    // SAFETY: `CreateFileW` succeeded and returned an owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` is valid writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }
        .map_err(|_| GpuIssue::ReadFailed)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
    {
        return Err(GpuIssue::PermissionDenied);
    }
    Ok(exe_path)
}

async fn fetch_nvidia_smi() -> Result<Vec<NvidiaRow>, GpuIssue> {
    let system32 = system32_dir()?;
    let exe_path = verify_pinned_nvidia_smi(&system32)?;

    let mut command = Command::new(&exe_path);
    command
        .arg(NVIDIA_QUERY_ARG)
        .arg("--format=csv,noheader,nounits")
        .current_dir(&system32)
        .creation_flags(CREATE_NO_WINDOW.0)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for var in ["SystemRoot", "SystemDrive", "TEMP", "TMP"] {
        if let Some(val) = std::env::var_os(var) {
            command.env(var, val);
        }
    }

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            GpuIssue::MissingTool
        } else if error.kind() == io::ErrorKind::PermissionDenied {
            GpuIssue::PermissionDenied
        } else {
            GpuIssue::ReadFailed
        }
    })?;

    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let result = timeout(NVIDIA_TIMEOUT, async {
        let (output, diagnostic) = zip(read_pipe(stdout), read_pipe(stderr)).await;
        let output = output?;
        let diagnostic = diagnostic?;
        let status = child.wait().await.map_err(|_| GpuIssue::ReadFailed)?;
        let rows = parse_nvidia_csv(&output);
        if !status.success() && !rows.as_ref().is_ok_and(|rows| !rows.is_empty()) {
            let diagnostic = String::from_utf8_lossy(&diagnostic).to_ascii_lowercase();
            return Err(
                if diagnostic.contains("permission") || status.code() == Some(4) {
                    GpuIssue::PermissionDenied
                } else {
                    GpuIssue::DriverUnavailable
                },
            );
        }
        rows
    })
    .await
    .unwrap_or(Err(GpuIssue::Timeout));

    if result.is_err() {
        let _ = timeout(REAP_TIMEOUT, child.kill()).await;
    }
    result
}

async fn read_pipe(pipe: impl tokio::io::AsyncRead + Unpin) -> Result<Vec<u8>, GpuIssue> {
    let mut bytes = Vec::new();
    pipe.take((MAX_NVIDIA_OUTPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| GpuIssue::ReadFailed)?;
    if bytes.len() > MAX_NVIDIA_OUTPUT {
        return Err(GpuIssue::LimitReached);
    }
    Ok(bytes)
}

fn nv_field<T>(
    input: &str,
    parse: impl FnOnce(&str) -> Result<T, GpuIssue>,
) -> Result<T, GpuIssue> {
    match input.trim().trim_matches(['[', ']']) {
        "N/A" | "Not Supported" | "Not Available" => Err(GpuIssue::Unsupported),
        "Insufficient Permissions" => Err(GpuIssue::PermissionDenied),
        value => parse(value),
    }
}

fn parse_nv_float(raw: &str, min: f64, max: f64) -> Result<f64, GpuIssue> {
    let val = raw.parse::<f64>().map_err(|_| GpuIssue::MalformedData)?;
    if !val.is_finite() || val < min || val > max {
        return Err(GpuIssue::MalformedData);
    }
    Ok(val)
}

fn parse_nv_mib(raw: &str) -> Result<u64, GpuIssue> {
    let mib = raw.parse::<u64>().map_err(|_| GpuIssue::MalformedData)?;
    mib.checked_mul(1_024 * 1_024)
        .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
        .ok_or(GpuIssue::MalformedData)
}

pub(super) fn parse_nvidia_csv(raw: &[u8]) -> Result<Vec<NvidiaRow>, GpuIssue> {
    let text = std::str::from_utf8(raw).map_err(|_| GpuIssue::MalformedData)?;
    let mut rows = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(MAX_DEVICES + 1)
    {
        if rows.len() >= MAX_DEVICES {
            return Err(GpuIssue::LimitReached);
        }
        // Prefix columns: pci.bus_id, pci.device_id, pci.sub_device_id
        let mut head = line.splitn(4, ',');
        let _bus_id = head.next().ok_or(GpuIssue::MalformedData)?.trim();
        let pci_dev_raw = head.next().ok_or(GpuIssue::MalformedData)?.trim();
        let pci_sub_raw = head.next().ok_or(GpuIssue::MalformedData)?.trim();
        let rest = head.next().ok_or(GpuIssue::MalformedData)?;

        let pci_dev = parse_hex_u32(pci_dev_raw).ok_or(GpuIssue::MalformedData)?;
        let device_id = pci_dev >> 16;
        let vendor_id = pci_dev & 0xFFFF;
        let subsys_id = parse_hex_u32(pci_sub_raw).unwrap_or(0);

        // Suffix columns from the right so commas inside GPU names cannot shift numeric columns:
        // name, driver_version, util, mem_used, mem_total, temp, power, clock
        let tail: Vec<_> = rest.rsplitn(8, ',').map(str::trim).collect();
        let Ok(
            [
                clock_s,
                power_s,
                temp_s,
                total_s,
                used_s,
                util_s,
                driver_s,
                name_s,
            ],
        ) = <[&str; 8]>::try_from(tail)
        else {
            return Err(GpuIssue::MalformedData);
        };

        let clean_name = sanitize_label(name_s.trim_matches('"'));
        let clean_driver = sanitize_label(driver_s.trim_matches('"'));

        let utilization_percent = nv_field(util_s, |v| parse_nv_float(v, 0.0, 100.0));
        let memory_used_bytes = nv_field(used_s, parse_nv_mib);
        let memory_total_bytes = nv_field(total_s, parse_nv_mib);
        let temperature_celsius = nv_field(temp_s, |v| parse_nv_float(v, -40.0, 150.0));
        let power_watts = nv_field(power_s, |v| parse_nv_float(v, 0.0, 10_000.0));
        let clock_mhz = nv_field(clock_s, |v| parse_nv_float(v, 0.0, 10_000.0));

        rows.push(NvidiaRow {
            vendor_id,
            device_id,
            subsys_id,
            name: (!clean_name.is_empty()).then_some(clean_name),
            driver_version: (!clean_driver.is_empty()).then_some(clean_driver),
            utilization_percent,
            memory_used_bytes,
            memory_total_bytes,
            temperature_celsius,
            power_watts,
            clock_mhz,
        });
    }
    if rows.is_empty() && !text.trim().is_empty() {
        return Err(GpuIssue::MalformedData);
    }
    Ok(rows)
}

pub(super) fn build_devices(
    adapters: &mut [DxgiAdapterInfo],
    pdh_result: PdhResult,
    nvidia_result: Option<Result<Vec<NvidiaRow>, GpuIssue>>,
) -> Vec<Device> {
    let mut nv_rows = match &nvidia_result {
        Some(Ok(rows)) => rows.clone(),
        _ => Vec::new(),
    };
    let nv_err = match &nvidia_result {
        Some(Err(issue)) => Some(*issue),
        _ => None,
    };

    adapters
        .iter()
        .map(|adapter| {
            let mut driver = Some("WDDM".to_owned());
            let mut memory_used = adapter.memory_used_bytes;
            let mut memory_total = adapter.memory_total_bytes;

            let (mut utilization, engines) = match &pdh_result {
                PdhResult::Ready(map) => match map.get(&adapter.luid_key()) {
                    Some(entry) => (Ok(entry.overall_percent), entry.engines.clone()),
                    None => (Ok(0.0), Vec::new()),
                },
                PdhResult::Sampling => (Err(GpuIssue::Sampling), Vec::new()),
                PdhResult::Unavailable(issue) => (Err(*issue), Vec::new()),
            };

            let (temperature, power, clock) = if adapter.vendor == Vendor::Nvidia {
                // Match deterministically by (vendor_id, device_id, subsys_id) first, then (vendor_id, device_id).
                let matched_idx = nv_rows
                    .iter()
                    .position(|row| {
                        row.vendor_id == adapter.vendor_id
                            && row.device_id == adapter.device_id
                            && row.subsys_id == adapter.subsys_id
                    })
                    .or_else(|| {
                        nv_rows.iter().position(|row| {
                            row.vendor_id == adapter.vendor_id && row.device_id == adapter.device_id
                        })
                    });
                if let Some(idx) = matched_idx {
                    let nv = nv_rows.remove(idx);
                    if let Some(ver) = nv.driver_version {
                        driver = Some(format!("WDDM · {ver}"));
                    }
                    // Prefer PDH once ready (and keep PDH engine bars); fall back to nvidia-smi
                    // utilization while PDH is warming up or unavailable.
                    if utilization.is_err() && nv.utilization_percent.is_ok() {
                        utilization = nv.utilization_percent;
                    }
                    if memory_used.is_err() && nv.memory_used_bytes.is_ok() {
                        memory_used = nv.memory_used_bytes;
                    }
                    if memory_total.is_err() && nv.memory_total_bytes.is_ok() {
                        memory_total = nv.memory_total_bytes;
                    }
                    (
                        nv.temperature_celsius,
                        nv.power_watts,
                        Some(nv.clock_mhz.into()),
                    )
                } else {
                    let issue = nv_err.unwrap_or(GpuIssue::MissingTool);
                    (Err(issue), Err(issue), None)
                }
            } else {
                (Err(GpuIssue::Unsupported), Err(GpuIssue::Unsupported), None)
            };

            Device {
                id: adapter.stable_id(),
                name: adapter.name.clone(),
                vendor: adapter.vendor,
                driver,
                utilization_percent: utilization.into(),
                memory_used_bytes: memory_used.into(),
                memory_total_bytes: memory_total.into(),
                temperature_celsius: temperature.into(),
                power_watts: power.into(),
                clock_mhz: clock,
                memory_kind: adapter.memory_kind,
                engines,
            }
        })
        .collect()
}
