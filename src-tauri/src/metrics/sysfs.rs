use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::Read,
    os::fd::AsFd,
    path::Path,
};

use rustix::{
    fs::{Dir, FileType, Mode, OFlags, fstat, open, openat},
    io::Errno,
};
use serde::Serialize;

use super::{
    DataIssue, IssueCode, Source, Status,
    procfs::{checked_text, parse_u64, source_error},
};

const DISKSTATS_LIMIT: usize = 64 * 1_024;
const NETDEV_LIMIT: usize = 32 * 1_024;
const ATTR_BYTES_LIMIT: usize = 128;

const KERNEL_SECTOR_BYTES: u128 = 512;
const MAX_BLOCK_DEVICES: usize = 64;
const MAX_NET_INTERFACES: usize = 256;
const MAX_HWMON_CHIPS: usize = 64;
const MAX_HWMON_INPUTS: usize = 64;
const MAX_HWMON_DIR_ENTRIES: usize = 512;
const MAX_THERMAL_SENSORS: usize = 8;

const MIN_PLAUSIBLE_MILLIDEGREES: i64 = 1;
const MAX_PLAUSIBLE_MILLIDEGREES: i64 = 150_000;
const MAX_CRITICAL_MILLIDEGREES: i64 = 200_000;

const SYSFS_DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const SYSFS_LEAF_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

const EXCLUDED_BLOCK_PREFIXES: &[&str] = &["loop", "ram", "zram", "sr", "fd", "nbd", "mtdblock"];
const EXCLUDED_VIRTUAL_NET_PREFIXES: &[&str] = &[
    "veth", "docker", "br-", "virbr", "podman", "cni", "flannel", "cali",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DiskDeviceCounters {
    pub(super) read_bytes: u128,
    pub(super) write_bytes: u128,
}

#[derive(Clone, Debug)]
pub(super) struct DiskIoSample {
    pub(super) devices: BTreeMap<String, DiskDeviceCounters>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NetIfaceCounters {
    pub(super) rx_bytes: u64,
    pub(super) tx_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum NetLink {
    Up,
    Down,
    LowerLayerDown,
    Dormant,
    Testing,
    NotPresent,
    Unknown,
}

impl NetLink {
    pub(super) fn active(self) -> bool {
        matches!(self, Self::Up | Self::Unknown)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct NetInterface {
    pub(super) inode: u64,
    pub(super) link: NetLink,
    pub(super) included_in_total: bool,
    pub(super) counters: NetIfaceCounters,
}

pub(super) type NetworkSample = BTreeMap<String, NetInterface>;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThermalSensor {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) celsius: f64,
    pub(super) critical_celsius: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Thermals {
    pub(super) status: Status,
    pub(super) sensors: Vec<ThermalSensor>,
    pub(super) issue: Option<DataIssue>,
}

impl Thermals {
    pub(super) fn unavailable(code: IssueCode) -> Self {
        Self {
            status: Status::Unavailable,
            sensors: Vec::new(),
            issue: Some(DataIssue::new(Source::Thermals, code)),
        }
    }
}

pub(super) trait ThermalProbe: Send + Sync {
    fn read_thermals(&self) -> Thermals;
}

pub(super) struct LinuxThermalProbe {
    sys_root: std::path::PathBuf,
}

impl LinuxThermalProbe {
    pub(super) fn new(sys_root: std::path::PathBuf) -> Self {
        Self { sys_root }
    }
}

impl ThermalProbe for LinuxThermalProbe {
    fn read_thermals(&self) -> Thermals {
        read_thermals(&self.sys_root)
    }
}

pub(super) fn read_disk_io(proc_root: &Path, sys_root: &Path) -> Result<DiskIoSample, IssueCode> {
    let mut bytes = Vec::new();
    File::open(proc_root.join("diskstats"))
        .map_err(source_error)?
        .take((DISKSTATS_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    let text = checked_text(&bytes, DISKSTATS_LIMIT)?;

    let sys_block = sys_root.join("block");
    match fs::metadata(&sys_block) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(IssueCode::MalformedData),
        Err(error) => return Err(source_error(error)),
    }

    let mut devices = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut columns = trimmed.split_ascii_whitespace();
        let _major = parse_u64(columns.next())?;
        let _minor = parse_u64(columns.next())?;
        let name = columns.next().ok_or(IssueCode::MalformedData)?;
        if !is_safe_sysfs_name(name) {
            return Err(IssueCode::MalformedData);
        }

        // `/proc/diskstats` exposes at least 11 counters after `<name>` on Linux 2.6+.
        let mut counters = [0u64; 11];
        for slot in &mut counters {
            *slot = parse_u64(columns.next())?;
        }

        if EXCLUDED_BLOCK_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }

        let dev_dir = sys_block.join(name);
        if !fs::metadata(&dev_dir).is_ok_and(|meta| meta.is_dir()) {
            // Partition rows (e.g. `nvme1n1p3`, `sda1`) are absent from `<sys_root>/block`.
            continue;
        }

        if has_backing_slaves(&dev_dir)? {
            // Stacked mappers (e.g. LUKS `dm-0`, LVM, `md0`) are backed by leaf disks already counted.
            continue;
        }

        if devices.len() >= MAX_BLOCK_DEVICES && !devices.contains_key(name) {
            return Err(IssueCode::LimitReached);
        }

        let read_bytes = u128::from(counters[2]) * KERNEL_SECTOR_BYTES;
        let write_bytes = u128::from(counters[6]) * KERNEL_SECTOR_BYTES;
        devices.insert(
            name.to_owned(),
            DiskDeviceCounters {
                read_bytes,
                write_bytes,
            },
        );
    }

    if devices.is_empty() {
        return Err(IssueCode::SourceMissing);
    }

    Ok(DiskIoSample { devices })
}

fn has_backing_slaves(dev_dir: &Path) -> Result<bool, IssueCode> {
    let slaves_dir = dev_dir.join("slaves");
    let mut entries = match fs::read_dir(&slaves_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(source_error(error)),
    };
    if let Some(entry) = entries.next() {
        let _entry = entry.map_err(source_error)?;
        return Ok(true);
    }
    Ok(false)
}

const IFF_UP: u64 = 0x1;

fn parse_net_flags(raw: &str) -> Result<u64, IssueCode> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|_| IssueCode::MalformedData)
    } else {
        trimmed.parse::<u64>().map_err(|_| IssueCode::MalformedData)
    }
}

fn read_net_leaf_attr(dir_fd: impl AsFd, attr_name: &str) -> Result<Option<String>, IssueCode> {
    let fd = match openat(dir_fd, attr_name, SYSFS_LEAF_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::NODEV) => return Ok(None),
        Err(err) => return Err(sysfs_errno(err)),
    };
    let meta = match fstat(&fd) {
        Ok(meta) => meta,
        Err(Errno::NOENT | Errno::NODEV) => return Ok(None),
        Err(err) => return Err(sysfs_errno(err)),
    };
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile {
        return Err(IssueCode::MalformedData);
    }

    let mut bytes = Vec::with_capacity(32);
    if let Err(err) = File::from(fd)
        .take((ATTR_BYTES_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
    {
        if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENODEV)) {
            return Ok(None);
        }
        return Err(source_error(err));
    }
    checked_text(&bytes, ATTR_BYTES_LIMIT).map(|s| Some(s.to_owned()))
}

fn inspect_net_iface(
    sys_net_fd: impl AsFd,
    name: &str,
) -> Result<Option<(u64, NetLink, bool)>, IssueCode> {
    let iface_fd = match openat(sys_net_fd, name, SYSFS_DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::NODEV) => return Ok(None),
        Err(err) => return Err(sysfs_errno(err)),
    };
    let Some(raw_flags) = read_net_leaf_attr(&iface_fd, "flags")? else {
        return Ok(None);
    };
    let flags = parse_net_flags(&raw_flags)?;
    if (flags & libc::IFF_LOOPBACK as u64) != 0 {
        return Ok(None);
    }
    let Some(operstate) = read_net_leaf_attr(&iface_fd, "operstate")? else {
        return Ok(None);
    };
    let link = if (flags & IFF_UP) == 0 {
        NetLink::Down
    } else {
        match operstate.trim() {
            "up" => NetLink::Up,
            "down" => NetLink::Down,
            "lowerlayerdown" => NetLink::LowerLayerDown,
            "dormant" => NetLink::Dormant,
            "testing" => NetLink::Testing,
            "notpresent" => NetLink::NotPresent,
            "unknown" => NetLink::Unknown,
            _ => return Err(IssueCode::MalformedData),
        }
    };
    let inode = fstat(&iface_fd).map_err(sysfs_errno)?.st_ino;
    let hardware_active = link.active()
        && match openat(&iface_fd, "device", SYSFS_DIR_FLAGS, Mode::empty()) {
            Ok(_) => true,
            Err(Errno::NOENT | Errno::NODEV | Errno::NOTDIR) => false,
            Err(err) => return Err(sysfs_errno(err)),
        };
    Ok(Some((inode, link, hardware_active)))
}

pub(super) fn read_network(proc_root: &Path, sys_root: &Path) -> Result<NetworkSample, IssueCode> {
    let mut bytes = Vec::new();
    File::open(proc_root.join("net/dev"))
        .map_err(source_error)?
        .take((NETDEV_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    let text = checked_text(&bytes, NETDEV_LIMIT)?;

    let mut lines = text.lines();
    let Some(_hdr1) = lines.next() else {
        return Err(IssueCode::MalformedData);
    };
    let Some(_hdr2) = lines.next() else {
        return Err(IssueCode::MalformedData);
    };

    let sys_net = sys_root.join("class/net");
    match fs::metadata(&sys_net) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(IssueCode::MalformedData),
        Err(error) => return Err(source_error(error)),
    }
    let sys_net_fd = open(&sys_net, SYSFS_DIR_FLAGS, Mode::empty()).map_err(sysfs_errno)?;

    let mut interfaces = BTreeMap::new();
    let mut seen_non_loopback = 0usize;
    let mut any_hardware_backed = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((raw_name, rest)) = trimmed.split_once(':') else {
            return Err(IssueCode::MalformedData);
        };
        let name = raw_name.trim();
        if !is_safe_sysfs_name(name) {
            return Err(IssueCode::MalformedData);
        };

        let mut cols = rest.split_ascii_whitespace();
        let mut stats = [0u64; 16];
        for slot in &mut stats {
            *slot = parse_u64(cols.next())?;
        }
        if cols.next().is_some() {
            return Err(IssueCode::MalformedData);
        }

        if name == "lo" {
            continue;
        }
        seen_non_loopback += 1;
        if seen_non_loopback > MAX_NET_INTERFACES {
            return Err(IssueCode::LimitReached);
        }
        if name.len() >= libc::IFNAMSIZ
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_@+".contains(&byte))
            || EXCLUDED_VIRTUAL_NET_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }

        let Some((inode, link, hardware_active)) = inspect_net_iface(&sys_net_fd, name)? else {
            continue;
        };
        any_hardware_backed |= hardware_active;
        interfaces.insert(
            name.to_owned(),
            NetInterface {
                inode,
                link,
                included_in_total: hardware_active,
                counters: NetIfaceCounters {
                    rx_bytes: stats[0],
                    tx_bytes: stats[8],
                },
            },
        );
    }

    if !any_hardware_backed {
        for interface in interfaces.values_mut() {
            interface.included_in_total = interface.link.active();
        }
    }
    Ok(interfaces)
}

struct SelectedChipSensor {
    hwmon_index: u32,
    temp_index: u32,
    category_rank: u8,
    base_label: String,
    celsius: f64,
    critical_celsius: Option<f64>,
}

pub(super) fn read_thermals(sys_root: &Path) -> Thermals {
    let hwmon_root = sys_root.join("class/hwmon");
    let class_fd = match open(&hwmon_root, SYSFS_DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(error) => {
            return Thermals {
                status: Status::Unavailable,
                sensors: Vec::new(),
                issue: Some(DataIssue::new(Source::Thermals, sysfs_errno(error))),
            };
        }
    };

    let dir = match Dir::read_from(&class_fd) {
        Ok(dir) => dir,
        Err(error) => {
            return Thermals {
                status: Status::Unavailable,
                sensors: Vec::new(),
                issue: Some(DataIssue::new(Source::Thermals, sysfs_errno(error))),
            };
        }
    };

    let mut chip_entries = Vec::new();
    let mut denied_count = 0u32;

    for entry in dir {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let Some(index) = name
            .strip_prefix("hwmon")
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u32>().ok())
        else {
            continue;
        };
        if chip_entries.len() >= MAX_HWMON_CHIPS {
            return Thermals {
                status: Status::Unavailable,
                sensors: Vec::new(),
                issue: Some(DataIssue::new(Source::Thermals, IssueCode::LimitReached)),
            };
        }
        chip_entries.push((index, name.to_owned()));
    }

    chip_entries.sort_unstable_by_key(|(index, _)| *index);

    let mut selected = Vec::new();
    for (hwmon_index, dir_name) in chip_entries {
        // Follow the `/sys/class/hwmon/hwmon<N>` class symlink intentionally (`SYSFS_DIR_FLAGS` omits `O_NOFOLLOW`),
        // then enforce `O_NOFOLLOW` on every leaf attribute file inside the resolved chip directory.
        let chip_fd = match openat(&class_fd, dir_name.as_str(), SYSFS_DIR_FLAGS, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ACCESS | Errno::PERM) => {
                denied_count += 1;
                continue;
            }
            Err(_) => continue,
        };

        let chip_name = match read_leaf_attr(&chip_fd, "name") {
            Ok(raw) => sanitize_label(raw.trim()),
            Err(IssueCode::SourceMissing) => String::new(),
            Err(IssueCode::PermissionDenied) => {
                denied_count += 1;
                continue;
            }
            Err(_) => continue,
        };

        let Ok(chip_dir) = Dir::read_from(&chip_fd) else {
            continue;
        };

        let mut input_indices = Vec::new();
        let mut scanned_entries = 0usize;
        for entry in chip_dir {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(file_name) = entry.file_name().to_str() else {
                continue;
            };
            if file_name == "." || file_name == ".." {
                continue;
            }
            scanned_entries += 1;
            if scanned_entries > MAX_HWMON_DIR_ENTRIES {
                break;
            }
            let Some(temp_index) = file_name
                .strip_prefix("temp")
                .and_then(|rest| rest.strip_suffix("_input"))
                .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|digits| digits.parse::<u32>().ok())
            else {
                continue;
            };
            input_indices.push(temp_index);
        }
        input_indices.sort_unstable();
        input_indices.dedup();
        input_indices.truncate(MAX_HWMON_INPUTS);

        let mut best: Option<(u8, u32, i64, Option<f64>)> = None;
        for temp_index in input_indices {
            let input_name = format!("temp{temp_index}_input");
            let millidegrees = match read_leaf_attr(&chip_fd, &input_name) {
                Ok(raw) => match raw.trim().parse::<i64>() {
                    Ok(value)
                        if (MIN_PLAUSIBLE_MILLIDEGREES..=MAX_PLAUSIBLE_MILLIDEGREES)
                            .contains(&value) =>
                    {
                        value
                    }
                    _ => continue,
                },
                Err(IssueCode::PermissionDenied) => {
                    denied_count += 1;
                    continue;
                }
                Err(_) => continue,
            };

            let sensor_label = read_leaf_attr(&chip_fd, &format!("temp{temp_index}_label"))
                .map(|s| sanitize_label(s.trim()))
                .unwrap_or_default();
            let priority = sensor_priority(&sensor_label, temp_index);

            let critical_celsius = read_critical_celsius(&chip_fd, temp_index);
            let candidate = (priority, temp_index, millidegrees, critical_celsius);
            if best
                .as_ref()
                .is_none_or(|current| (candidate.0, candidate.1) < (current.0, current.1))
            {
                best = Some(candidate);
            }
        }

        if let Some((_priority, temp_index, millidegrees, critical_celsius)) = best {
            let (category_rank, base_label) = classify_chip_label(&chip_name, hwmon_index);
            selected.push(SelectedChipSensor {
                hwmon_index,
                temp_index,
                category_rank,
                base_label,
                celsius: (millidegrees as f64) / 1_000.0,
                critical_celsius,
            });
        }
    }

    if selected.is_empty() {
        let issue = if denied_count > 0 {
            DataIssue {
                source: Source::Thermals,
                code: IssueCode::PermissionDenied,
                affected_count: denied_count,
            }
        } else {
            DataIssue::new(Source::Thermals, IssueCode::SourceMissing)
        };
        return Thermals {
            status: Status::Unavailable,
            sensors: Vec::new(),
            issue: Some(issue),
        };
    }

    selected.sort_by(|a, b| {
        a.category_rank
            .cmp(&b.category_rank)
            .then_with(|| a.hwmon_index.cmp(&b.hwmon_index))
    });
    selected.truncate(MAX_THERMAL_SENSORS);

    let mut counts: HashMap<String, usize> = HashMap::new();
    for item in &selected {
        *counts.entry(item.base_label.clone()).or_default() += 1;
    }
    let mut indices: HashMap<String, usize> = HashMap::new();

    let sensors = selected
        .into_iter()
        .map(|item| {
            let total_for_label = counts.get(&item.base_label).copied().unwrap_or(1);
            let label = if total_for_label > 1 {
                let next = indices.entry(item.base_label.clone()).or_default();
                *next += 1;
                format!("{} {next}", item.base_label)
            } else {
                item.base_label
            };
            ThermalSensor {
                id: format!("hwmon{}:temp{}", item.hwmon_index, item.temp_index),
                label,
                celsius: item.celsius,
                critical_celsius: item.critical_celsius,
            }
        })
        .collect();

    Thermals {
        status: Status::Ready,
        sensors,
        issue: None,
    }
}

fn read_critical_celsius(chip_fd: impl AsFd, temp_index: u32) -> Option<f64> {
    for suffix in ["crit", "max"] {
        let attr = format!("temp{temp_index}_{suffix}");
        if let Ok(raw) = read_leaf_attr(&chip_fd, &attr)
            && let Ok(milli) = raw.trim().parse::<i64>()
            && (MIN_PLAUSIBLE_MILLIDEGREES..=MAX_CRITICAL_MILLIDEGREES).contains(&milli)
        {
            return Some((milli as f64) / 1_000.0);
        }
    }
    None
}

fn read_leaf_attr(dir_fd: impl AsFd, attr_name: &str) -> Result<String, IssueCode> {
    let fd = openat(dir_fd, attr_name, SYSFS_LEAF_FLAGS, Mode::empty()).map_err(sysfs_errno)?;
    let meta = fstat(&fd).map_err(sysfs_errno)?;
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile {
        return Err(IssueCode::MalformedData);
    }

    let mut bytes = Vec::with_capacity(32);
    File::from(fd)
        .take((ATTR_BYTES_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    checked_text(&bytes, ATTR_BYTES_LIMIT).map(str::to_owned)
}

fn sensor_priority(label: &str, temp_index: u32) -> u8 {
    let lower = label.to_ascii_lowercase();
    if lower.starts_with("package id")
        || matches!(
            lower.as_str(),
            "tctl" | "tdie" | "cpu" | "composite" | "edge" | "gpu" | "soc"
        )
    {
        0
    } else if temp_index == 1 {
        1
    } else {
        2
    }
}

fn classify_chip_label(chip_name: &str, hwmon_index: u32) -> (u8, String) {
    let lower = chip_name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "coretemp" | "k10temp" | "zenpower" | "cpu_thermal" | "x86_pkg_temp"
    ) {
        (0, "CPU".to_owned())
    } else if matches!(
        lower.as_str(),
        "amdgpu" | "nouveau" | "i915" | "xe" | "radeon"
    ) {
        (1, "GPU".to_owned())
    } else if lower == "nvme" {
        (2, "NVMe".to_owned())
    } else if lower == "spd5118" || lower == "jc42" || lower.starts_with("dimm") {
        (3, "Memory".to_owned())
    } else if lower.starts_with("iwlwifi")
        || lower.starts_with("mt79")
        || lower.starts_with("ath")
        || lower.starts_with("rtw")
    {
        (4, "Wi-Fi".to_owned())
    } else if lower == "acpitz"
        || lower == "thinkpad"
        || lower == "dell_smm"
        || lower.starts_with("asus")
        || lower.starts_with("nct")
        || lower.starts_with("it87")
    {
        (5, "Chassis".to_owned())
    } else if chip_name.is_empty() {
        (6, format!("Sensor {hwmon_index}"))
    } else {
        (6, chip_name.to_owned())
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

fn is_safe_sysfs_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        && !name.chars().any(char::is_control)
}

fn sysfs_errno(error: Errno) -> IssueCode {
    match error {
        Errno::NOENT | Errno::NOTDIR => IssueCode::SourceMissing,
        Errno::ACCESS | Errno::PERM => IssueCode::PermissionDenied,
        Errno::LOOP => IssueCode::MalformedData,
        _ => IssueCode::ReadFailed,
    }
}
