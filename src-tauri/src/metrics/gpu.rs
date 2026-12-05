mod intel;
mod intel_helper;

use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as BlockingMutex},
    time::{Duration, Instant},
};

use futures_lite::future::{race, zip};
use intel_gpu_perf::{MAX_DEVICES, numbered_name, pci_address};
use serde::Serialize;
use tauri::async_runtime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, Semaphore, watch},
    time::timeout,
};

const MAX_ENTRIES: usize = 256;
const MAX_OUTPUT: usize = 16 * 1024;
const SYSFS_TIMEOUT: Duration = Duration::from_millis(100);
const NVIDIA_TIMEOUT: Duration = Duration::from_millis(280);
const REAP_TIMEOUT: Duration = Duration::from_millis(50);
const NVIDIA_SMI: &str = "/usr/bin/nvidia-smi";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum GpuIssue {
    Unsupported,
    Sampling,
    MissingTool,
    DriverUnavailable,
    Sleeping,
    PermissionDenied,
    ReadFailed,
    MalformedData,
    LimitReached,
    Timeout,
}

impl From<intel_gpu_perf::Issue> for GpuIssue {
    fn from(issue: intel_gpu_perf::Issue) -> Self {
        use intel_gpu_perf::Issue;
        match issue {
            Issue::Unsupported => Self::Unsupported,
            Issue::Sampling => Self::Sampling,
            Issue::PermissionDenied => Self::PermissionDenied,
            Issue::ReadFailed => Self::ReadFailed,
            Issue::MalformedData => Self::MalformedData,
            Issue::LimitReached => Self::LimitReached,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Reading<T> {
    value: Option<T>,
    issue: Option<GpuIssue>,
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
enum Vendor {
    Amd,
    Intel,
    Nvidia,
    Other,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    id: String,
    name: String,
    vendor: Vendor,
    driver: Option<String>,
    utilization_percent: Reading<f64>,
    memory_used_bytes: Reading<u64>,
    memory_total_bytes: Reading<u64>,
    temperature_celsius: Reading<f64>,
    power_watts: Reading<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clock_mhz: Option<Reading<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_kind: Option<intel::MemoryKind>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    engines: Vec<intel::EngineReading>,
    #[serde(skip_serializing_if = "Option::is_none")]
    intel_counter_access: Option<intel_helper::Access>,
}

impl Device {
    fn unavailable(
        id: String,
        vendor: Vendor,
        driver: Option<String>,
        name: String,
        issue: GpuIssue,
    ) -> Self {
        Self {
            id,
            name,
            vendor,
            driver,
            utilization_percent: Err(issue).into(),
            memory_used_bytes: Err(issue).into(),
            memory_total_bytes: Err(issue).into(),
            temperature_celsius: Err(issue).into(),
            power_watts: Err(issue).into(),
            clock_mhz: None,
            memory_kind: None,
            engines: Vec::new(),
            intel_counter_access: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GpuSnapshot {
    sampled_at: String,
    devices: Vec<Device>,
    pub(super) issue: Option<GpuIssue>,
    truncated: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Demand {
    selected: bool,
    revision: u64,
}

pub(super) struct GpuSampler {
    demand: watch::Sender<Demand>,
    pub(super) cache: Mutex<Option<(u64, Instant, GpuSnapshot)>>,
    sysfs_gate: Arc<Semaphore>,
    intel: Arc<BlockingMutex<intel::State>>,
    intel_helper: Arc<Mutex<intel_helper::State>>,
}

impl Default for GpuSampler {
    fn default() -> Self {
        Self {
            demand: watch::Sender::new(Demand::default()),
            cache: Mutex::new(None),
            sysfs_gate: Arc::new(Semaphore::new(1)),
            intel: Arc::default(),
            intel_helper: Arc::default(),
        }
    }
}

impl GpuSampler {
    pub(super) fn select(&self, selected: bool) {
        let mut stopped_at = None;
        let changed = self.demand.send_if_modified(|current| {
            if current.selected == selected {
                return false;
            }
            current.revision += 1;
            current.selected = selected;
            if !selected {
                stopped_at = Some(current.revision);
            }
            true
        });
        if changed
            && !selected
            && let Ok(mut intel) = self.intel.try_lock()
        {
            *intel = intel::State::default();
        }
        if let Some(revision) = stopped_at {
            let helper = Arc::clone(&self.intel_helper);
            async_runtime::spawn(async move { helper.lock().await.stop_before(revision).await });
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
                    && requested_at.saturating_duration_since(*previous) < super::COALESCE_FOR
                {
                    return Some(snapshot.clone());
                }
                let sampled_at = OffsetDateTime::now_utc().format(&Rfc3339).ok()?;
                let snapshot = match self.discover(demand).await {
                    Ok((mut cards, truncated)) => {
                        let nvidia_ids: Vec<String> = cards
                            .iter()
                            .filter_map(|card| card.nvidia_target.clone())
                            .collect();
                        let (_, nvidia_readings) = zip(
                            async {
                                self.intel_helper
                                    .lock()
                                    .await
                                    .update(&mut cards, demand.revision)
                                    .await;
                            },
                            fetch_nvidia(&nvidia_ids),
                        )
                        .await;
                        if let Some(readings) = nvidia_readings {
                            apply_nvidia(&mut cards, readings);
                        }
                        GpuSnapshot {
                            sampled_at,
                            devices: cards.into_iter().map(|card| card.device).collect(),
                            issue: None,
                            truncated,
                        }
                    }
                    Err(issue) => {
                        self.intel_helper.lock().await.stop().await;
                        GpuSnapshot {
                            sampled_at,
                            devices: Vec::new(),
                            issue: Some(issue),
                            truncated: false,
                        }
                    }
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

    async fn discover(&self, demand: Demand) -> Result<(Vec<Card>, bool), GpuIssue> {
        let Ok(permit) = Arc::clone(&self.sysfs_gate).try_acquire_owned() else {
            return Err(GpuIssue::Timeout);
        };
        // An owned permit stays with the blocking job even if the tab closes or the read times out.
        let changes = self.demand.subscribe();
        let intel = Arc::clone(&self.intel);
        let job = async_runtime::spawn_blocking(move || {
            let _permit = permit;
            let root = Path::new("/sys");
            let cancelled = || *changes.borrow() != demand;
            let (mut cards, truncated) = read_cards(root, cancelled)?;
            let mut intel = intel.lock().unwrap_or_else(|state| state.into_inner());
            intel.prepare(demand.revision);
            intel.retain(&cards);
            for card in &mut cards {
                if cancelled() {
                    break;
                }
                if let Some(path) = &card.intel_path {
                    card.rapl_denied = intel.update(root, path, &mut card.device);
                }
            }
            if cancelled() {
                *intel = intel::State::default();
            }
            Ok((cards, truncated))
        });
        timeout(SYSFS_TIMEOUT, job)
            .await
            .map_err(|_| GpuIssue::Timeout)?
            .map_err(|_| GpuIssue::ReadFailed)?
    }
}

struct Card {
    device: Device,
    nvidia_target: Option<String>,
    intel_path: Option<PathBuf>,
    intel_identity: Option<(u64, u64)>,
    rapl_denied: bool,
}

fn read_cards(root: &Path, cancelled: impl Fn() -> bool) -> Result<(Vec<Card>, bool), GpuIssue> {
    let entries = match fs::read_dir(root.join("class/drm")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        entries => entries.map_err(source_error)?,
    };
    let mut cards = BTreeMap::new();
    for (index, entry) in entries.enumerate() {
        if cancelled() {
            return Err(GpuIssue::ReadFailed);
        }
        if index == MAX_ENTRIES {
            return Ok((cards.into_values().collect(), true));
        }
        let entry = entry.map_err(source_error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| numbered_name(name, "card")) else {
            continue;
        };
        let card = match read_card(root, &entry.path().join("device"), name) {
            Ok(Some(card)) => card,
            Ok(None) => continue,
            Err(issue) => Card {
                device: Device::unavailable(
                    name.to_owned(),
                    Vendor::Other,
                    None,
                    format!("GPU · {name}"),
                    issue,
                ),
                nvidia_target: None,
                intel_path: None,
                intel_identity: None,
                rapl_denied: false,
            },
        };
        if cards.contains_key(&card.device.id) {
            continue;
        }
        if cards.len() == MAX_DEVICES {
            return Ok((cards.into_values().collect(), true));
        }
        cards.insert(card.device.id.clone(), card);
    }
    Ok((cards.into_values().collect(), false))
}

fn read_card(root: &Path, path: &Path, card_name: &str) -> Result<Option<Card>, GpuIssue> {
    let device_path = match fs::canonicalize(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        path => path.map_err(source_error)?,
    };
    if !device_path.starts_with(root.join("devices")) {
        return Err(GpuIssue::MalformedData);
    }
    let pci = device_path
        .file_name()
        .and_then(|value| value.to_str())
        .and_then(pci_address);
    let id = pci.clone().unwrap_or_else(|| card_name.to_owned());
    let mut early_issue = None;
    let (vendor, label) = match attribute(&device_path.join("vendor")).as_deref() {
        Ok("0x1002") => (Vendor::Amd, "AMD GPU"),
        Ok("0x10de") => (Vendor::Nvidia, "NVIDIA GPU"),
        Ok("0x8086") => (Vendor::Intel, "Intel GPU"),
        Ok(_) => (Vendor::Other, "GPU"),
        Err(issue) => {
            early_issue = Some(*issue);
            (Vendor::Other, "GPU")
        }
    };
    let driver = fs::read_link(device_path.join("driver"))
        .ok()
        .and_then(|path| path.file_name()?.to_str().and_then(safe_label));
    let chip = attribute(&device_path.join("device")).ok().filter(|value| {
        value.len() == 6
            && value.starts_with("0x")
            && value[2..].bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    let name = chip.map_or_else(
        || format!("{label} · {card_name}"),
        |chip| format!("{label} · {chip}"),
    );

    let power = fs::canonicalize(device_path.join("power"))
        .map_err(source_error)
        .and_then(|power| {
            if !power.starts_with(&device_path) {
                return Err(GpuIssue::MalformedData);
            }
            attribute(&power.join("runtime_status"))
        });

    let issue = early_issue.or(match power.as_deref() {
        Ok("suspended" | "suspending" | "resuming") => Some(GpuIssue::Sleeping),
        _ if vendor == Vendor::Nvidia && driver.is_none() => Some(GpuIssue::DriverUnavailable),
        Err(issue)
            if supports_nvidia(vendor, driver.as_deref()) && *issue != GpuIssue::Unsupported =>
        {
            Some(*issue)
        }
        _ => None,
    });
    let mut device = Device::unavailable(
        id,
        vendor,
        driver,
        name,
        issue.unwrap_or(GpuIssue::Unsupported),
    );
    if let (Vendor::Intel, Some("i915")) = (vendor, device.driver.as_deref()) {
        device.clock_mhz = Some(
            issue
                .map_or_else(|| intel_clock(&device_path, card_name), Err)
                .into(),
        );
    }
    let mut nvidia_target = None;
    if issue.is_none() {
        match (vendor, device.driver.as_deref()) {
            (Vendor::Amd, Some("amdgpu")) => {
                device.utilization_percent =
                    sys_number(&device_path, "gpu_busy_percent", 1.0, 100.0).into();
                device.memory_used_bytes = sys_bytes(&device_path, "mem_info_vram_used").into();
                device.memory_total_bytes = sys_bytes(&device_path, "mem_info_vram_total").into();
                read_hwmon(&device_path, &mut device);
            }
            (Vendor::Intel, Some("i915" | "xe")) => read_hwmon(&device_path, &mut device),
            (Vendor::Nvidia, Some("nvidia")) => nvidia_target = pci,
            _ => {}
        }
    }
    let intel_identity =
        if issue.is_none() && vendor == Vendor::Intel && device.driver.as_deref() == Some("i915") {
            fs::metadata(&device_path)
                .ok()
                .map(|meta| (meta.dev(), meta.ino()))
        } else {
            None
        };
    Ok(Some(Card {
        device,
        nvidia_target,
        intel_path: (issue.is_none() && vendor == Vendor::Intel).then_some(device_path),
        intel_identity,
        rapl_denied: false,
    }))
}

fn supports_nvidia(vendor: Vendor, driver: Option<&str>) -> bool {
    vendor == Vendor::Nvidia && driver == Some("nvidia")
}

fn intel_clock(device: &Path, card_name: &str) -> Result<f64, GpuIssue> {
    let card = fs::canonicalize(device.join("drm").join(card_name)).map_err(source_error)?;
    if !card.starts_with(device) {
        return Err(GpuIssue::MalformedData);
    }
    let gt = fs::canonicalize(card.join("gt/gt0")).map_err(source_error);
    let actual = match gt {
        Ok(gt) if gt.starts_with(&card) => sys_number(&gt, "rps_act_freq_mhz", 1.0, 10_000.0),
        Ok(_) => Err(GpuIssue::MalformedData),
        Err(issue) => Err(issue),
    };
    if actual == Err(GpuIssue::Unsupported) {
        return sys_number(&card, "gt_act_freq_mhz", 1.0, 10_000.0);
    }
    actual
}

fn read_hwmon(device_path: &Path, device: &mut Device) {
    let dir = match fs::read_dir(device_path.join("hwmon")) {
        Ok(dir) => dir,
        Err(error) => {
            let issue = source_error(error);
            device.temperature_celsius = Err(issue).into();
            device.power_watts = Err(issue).into();
            return;
        }
    };
    for entry in dir.take(MAX_DEVICES).flatten() {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| numbered_name(name, "hwmon"))
        {
            continue;
        }
        let Ok(path) = fs::canonicalize(entry.path()) else {
            continue;
        };
        if !path.starts_with(device_path) {
            continue;
        }
        if device.vendor == Vendor::Intel
            && attribute(&path.join("name")).ok().as_deref() != device.driver.as_deref()
        {
            continue;
        }
        if device.temperature_celsius.issue == Some(GpuIssue::Unsupported) {
            device.temperature_celsius = sys_number(&path, "temp1_input", 1000.0, 200.0).into();
        }
        if device.power_watts.issue == Some(GpuIssue::Unsupported) {
            let mut power = sys_number(&path, "power1_average", 1_000_000.0, 10_000.0);
            if power == Err(GpuIssue::Unsupported) {
                power = sys_number(&path, "power1_input", 1_000_000.0, 10_000.0);
            }
            device.power_watts = power.into();
        }
    }
}

fn attribute(path: &Path) -> Result<String, GpuIssue> {
    intel_gpu_perf::attribute(path).map_err(Into::into)
}

fn sys_number(root: &Path, attr: &str, scale: f64, max: f64) -> Result<f64, GpuIssue> {
    number(&attribute(&root.join(attr))?, scale, max)
}

fn sys_bytes(root: &Path, attr: &str) -> Result<u64, GpuIssue> {
    bytes(&attribute(&root.join(attr))?, 1)
}

fn number(field: &str, scale: f64, maximum: f64) -> Result<f64, GpuIssue> {
    let value = field.parse::<f64>().map_err(|_| GpuIssue::MalformedData)? / scale;
    (0.0..=maximum)
        .contains(&value)
        .then_some(value)
        .ok_or(GpuIssue::MalformedData)
}

fn bytes(field: &str, multiplier: u64) -> Result<u64, GpuIssue> {
    field
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(multiplier))
        .filter(|&number| number <= super::MAX_SAFE_INTEGER)
        .ok_or(GpuIssue::MalformedData)
}

fn safe_label(label: &str) -> Option<String> {
    // Preserve ordinary display text without exposing control or bidi formatting characters.
    let clean: String = label.chars()
        .filter(|character| !character.is_control() && !matches!(character,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'))
        .take(80).collect();
    (!clean.trim().is_empty()).then(|| clean.trim().to_owned())
}

fn source_error(error: io::Error) -> GpuIssue {
    match error.kind() {
        io::ErrorKind::NotFound => GpuIssue::Unsupported,
        io::ErrorKind::PermissionDenied => GpuIssue::PermissionDenied,
        _ => GpuIssue::ReadFailed,
    }
}

async fn fetch_nvidia(ids: &[String]) -> Option<Result<BTreeMap<String, [String; 6]>, GpuIssue>> {
    if ids.is_empty() {
        return None;
    }
    let mut command = Command::new(NVIDIA_SMI);
    command.env_clear().env("PATH", "/usr/bin:/bin").env("LC_ALL", "C").current_dir("/")
        .args([
            "--query-gpu=pci.bus_id,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
            "--id",
            &ids.join(","),
        ]);
    Some(run_nvidia(command, NVIDIA_TIMEOUT).await)
}

fn apply_nvidia(cards: &mut [Card], readings: Result<BTreeMap<String, [String; 6]>, GpuIssue>) {
    for card in cards {
        let Some(id) = card.nvidia_target.as_deref() else {
            continue;
        };
        let fields = readings
            .as_ref()
            .map_err(|issue| *issue)
            .and_then(|rows| rows.get(id).ok_or(GpuIssue::DriverUnavailable));
        let device = &mut card.device;
        match fields {
            Ok(row) => {
                if let Some(name) = safe_label(&row[0]) {
                    device.name = name;
                }
                device.utilization_percent =
                    nv_field(&row[1], |value| number(value, 1.0, 100.0)).into();
                device.memory_used_bytes =
                    nv_field(&row[2], |value| bytes(value, 1_048_576)).into();
                device.memory_total_bytes =
                    nv_field(&row[3], |value| bytes(value, 1_048_576)).into();
                device.temperature_celsius =
                    nv_field(&row[4], |value| number(value, 1.0, 200.0)).into();
                device.power_watts = nv_field(&row[5], |value| number(value, 1.0, 10_000.0)).into();
            }
            Err(issue) => {
                *device = Device::unavailable(
                    device.id.clone(),
                    device.vendor,
                    device.driver.clone(),
                    device.name.clone(),
                    issue,
                )
            }
        }
    }
}

fn nv_field<T>(
    input: &str,
    parse: impl FnOnce(&str) -> Result<T, GpuIssue>,
) -> Result<T, GpuIssue> {
    match input.trim_matches(['[', ']']) {
        "N/A" | "Not Supported" | "Not Available" => Err(GpuIssue::Unsupported),
        "Insufficient Permissions" => Err(GpuIssue::PermissionDenied),
        value => parse(value),
    }
}

async fn run_nvidia(
    mut command: Command,
    deadline: Duration,
) -> Result<BTreeMap<String, [String; 6]>, GpuIssue> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                GpuIssue::MissingTool
            } else {
                source_error(error)
            }
        })?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let result = timeout(deadline, async {
        let (output, diagnostic) = zip(read_pipe(stdout), read_pipe(stderr)).await;
        let output = output?;
        let diagnostic = diagnostic?;
        let status = child.wait().await.map_err(source_error)?;
        let rows = parse_nvidia(&output);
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
    pipe.take((MAX_OUTPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(source_error)?;
    if bytes.len() > MAX_OUTPUT {
        return Err(GpuIssue::LimitReached);
    }
    Ok(bytes)
}

fn parse_nvidia(raw: &[u8]) -> Result<BTreeMap<String, [String; 6]>, GpuIssue> {
    let text = std::str::from_utf8(raw).map_err(|_| GpuIssue::MalformedData)?;
    let mut rows = BTreeMap::new();
    for line in text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(MAX_DEVICES + 1)
    {
        let Some((bus, rest)) = line.split_once(',') else {
            continue;
        };
        let Some(id) = pci_address(bus.trim()) else {
            continue;
        };
        // The five numerical fields use the C locale. Split from the end so a quoted
        // model name containing a comma cannot shift the numerical columns.
        let fields: Vec<_> = rest.rsplitn(6, ',').map(str::trim).collect();
        let Ok([power, temp, total, used, load, name]) = <[&str; 6]>::try_from(fields) else {
            continue;
        };
        let fields = [name.trim_matches('"'), load, used, total, temp, power];
        if rows.len() >= MAX_DEVICES || rows.insert(id, fields.map(str::to_owned)).is_some() {
            return Err(GpuIssue::MalformedData);
        }
    }
    if rows.is_empty() && !text.trim().is_empty() {
        return Err(GpuIssue::MalformedData);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, path::PathBuf};

    fn fixture_card(
        root: &Path,
        card: u8,
        slot: &str,
        vendor: &str,
        driver: Option<&str>,
        state: &str,
    ) -> PathBuf {
        let device = root.join("devices").join(slot);
        let entry = root.join("class/drm").join(format!("card{card}"));
        fs::create_dir_all(device.join("power")).unwrap();
        fs::create_dir_all(&entry).unwrap();
        symlink(&device, entry.join("device")).unwrap();
        fs::write(device.join("vendor"), vendor).unwrap();
        fs::write(device.join("device"), "0x1234").unwrap();
        fs::write(device.join("power/runtime_status"), state).unwrap();
        if let Some(driver) = driver {
            symlink(
                root.join("bus/pci/drivers").join(driver),
                device.join("driver"),
            )
            .unwrap();
        }
        device
    }

    #[test]
    fn reads_hybrid_devices_without_inventing_intel_load_or_probing_sleeping_nvidia() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let amd = fixture_card(root, 2, "0000:04:00.0", "0x1002", Some("amdgpu"), "active");
        let intel = fixture_card(root, 0, "0000:00:02.0", "0x8086", Some("i915"), "active");
        let intel_card = intel.join("drm/card0");
        let intel_gt = intel_card.join("gt/gt0");
        fs::create_dir_all(&intel_gt).unwrap();
        fs::write(intel_card.join("gt_act_freq_mhz"), "900").unwrap();
        fs::write(intel_gt.join("rps_act_freq_mhz"), "1450").unwrap();
        fixture_card(
            root,
            1,
            "0000:01:00.0",
            "0x10de",
            Some("nvidia"),
            "suspended",
        );
        fixture_card(root, 3, "0000:05:00.0", "0x10de", None, "active");
        let hwmon = amd.join("hwmon/hwmon2");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(amd.join("gpu_busy_percent"), "0\n").unwrap();
        fs::write(amd.join("mem_info_vram_used"), "536870912\n").unwrap();
        fs::write(amd.join("mem_info_vram_total"), "4294967296\n").unwrap();
        fs::write(hwmon.join("temp1_input"), "47500\n").unwrap();
        fs::write(hwmon.join("power1_average"), "13500000\n").unwrap();

        let (cards, truncated) = read_cards(root, || false).unwrap();
        assert!(!truncated);
        assert_eq!(cards.len(), 4);
        assert_eq!(
            cards[0].device.utilization_percent.issue,
            Some(GpuIssue::Unsupported)
        );
        assert_eq!(
            cards[0].device.clock_mhz.as_ref().unwrap().value,
            Some(1450.0)
        );
        assert_eq!(
            cards[1].device.utilization_percent.issue,
            Some(GpuIssue::Sleeping)
        );
        assert!(cards[1].nvidia_target.is_none());
        let gpu = &cards[2].device;
        assert_eq!(gpu.utilization_percent.value, Some(0.0));
        assert_eq!(gpu.memory_used_bytes.value, Some(536_870_912));
        assert_eq!(gpu.memory_total_bytes.value, Some(4_294_967_296));
        assert_eq!(gpu.temperature_celsius.value, Some(47.5));
        assert_eq!(gpu.power_watts.value, Some(13.5));
        assert_eq!(
            cards[3].device.utilization_percent.issue,
            Some(GpuIssue::DriverUnavailable)
        );

        fs::write(amd.join("mem_info_vram_used"), "bad").unwrap();
        fs::write(hwmon.join("temp1_input"), "999999999").unwrap();
        let (cards, _) = read_cards(root, || false).unwrap();
        assert_eq!(
            cards[2].device.memory_used_bytes.issue,
            Some(GpuIssue::MalformedData)
        );
        assert_eq!(
            cards[2].device.temperature_celsius.issue,
            Some(GpuIssue::MalformedData)
        );
        assert_eq!(cards[2].device.utilization_percent.value, Some(0.0));

        fs::write(intel_gt.join("rps_act_freq_mhz"), "0").unwrap();
        assert_eq!(intel_clock(&intel, "card0"), Ok(0.0));
        fs::remove_file(intel_gt.join("rps_act_freq_mhz")).unwrap();
        assert_eq!(intel_clock(&intel, "card0"), Ok(900.0));
    }

    #[test]
    fn parses_nvidia_model_and_each_metric_without_treating_na_as_zero() {
        let rows = parse_nvidia(
            b"00000000:01:00.0, \"GPU, Model\", 0, 512, 4096, [N/A], 12.35\n\
              00000000:02:00.0, Second GPU, [Not Supported], x, 2048, 45, [Insufficient Permissions]\n",
        ).unwrap();
        let first = &rows["0000:01:00.0"];
        assert_eq!(first[0], "GPU, Model");
        assert_eq!(
            nv_field(&first[1], |field| number(field, 1.0, 100.0)),
            Ok(0.0)
        );
        assert_eq!(
            nv_field(&first[2], |field| bytes(field, 1024 * 1024)),
            Ok(536_870_912)
        );
        assert_eq!(
            nv_field(&first[4], |field| number(field, 1.0, 200.0)),
            Err(GpuIssue::Unsupported)
        );
        assert_eq!(
            nv_field(&first[5], |field| number(field, 1.0, 100.0)),
            Ok(12.35)
        );
        let second = &rows["0000:02:00.0"];
        assert_eq!(
            nv_field(&second[2], |field| bytes(field, 1024 * 1024)),
            Err(GpuIssue::MalformedData)
        );
        assert_eq!(
            nv_field(&second[5], |field| number(field, 1.0, 100.0)),
            Err(GpuIssue::PermissionDenied)
        );
        assert_eq!(
            parse_nvidia(b"untrusted diagnostic\n"),
            Err(GpuIssue::MalformedData)
        );
        assert!(pci_address("0000:-i:00.0").is_none());
        assert!(pci_address("0000::1:0..0").is_none());
    }

    #[test]
    fn a_failed_nvidia_query_preserves_the_valid_rows_it_already_returned() {
        async_runtime::block_on(async {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                "printf '%s\\n' '00000000:01:00.0, GPU, 1, 50, 4096, 40, 12'; exit 6",
            ]);
            let rows = run_nvidia(command, NVIDIA_TIMEOUT).await.unwrap();
            assert_eq!(rows["0000:01:00.0"][1], "1");
        });
    }

    #[test]
    fn missing_nvidia_binary_and_timeout_are_distinct_and_the_probe_is_reaped() {
        let fixture = tempfile::tempdir().unwrap();
        async_runtime::block_on(async {
            let missing = Command::new(fixture.path().join("missing-nvidia-smi"));
            assert_eq!(
                run_nvidia(missing, NVIDIA_TIMEOUT).await,
                Err(GpuIssue::MissingTool)
            );

            let pid_path = fixture.path().join("probe.pid");
            let mut slow = Command::new("/bin/sh");
            slow.env("GPU_FIXTURE_PID", &pid_path).args([
                "-c",
                "printf '%s' \"$$\" > \"$GPU_FIXTURE_PID\"; exec /usr/bin/sleep 5",
            ]);
            assert_eq!(
                run_nvidia(slow, Duration::from_millis(150)).await,
                Err(GpuIssue::Timeout)
            );
            let pid = fs::read_to_string(pid_path)
                .unwrap()
                .parse::<u32>()
                .unwrap();
            assert!(!Path::new("/proc").join(pid.to_string()).exists());
        });
    }

    #[test]
    fn an_unselected_gpu_sampler_stays_idle() {
        async_runtime::block_on(async {
            let sampler = GpuSampler::default();
            assert!(sampler.sample(Instant::now()).await.is_none());
            sampler.select(true);
            sampler.select(false);
            assert!(sampler.sample(Instant::now()).await.is_none());
            assert!(sampler.cache.lock().await.is_none());
        });
    }
}
