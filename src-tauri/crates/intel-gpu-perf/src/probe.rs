use std::{
    collections::BTreeMap,
    fs, io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Counter, Engine, INTEGRATED_SLOT, Issue, MAX_DEVICES, attribute, discover_engines,
    numbered_name, pci_address, rapl_counter, source_error,
};

pub const READY: [u8; 8] = *b"DGPU\0\0\0\x01";
pub const SAMPLE: u8 = 1;
pub const MAX_FRAME: usize = 16 * 1024;
const MAX_DRM_ENTRIES: usize = 256;

pub fn executable_group(metadata: &fs::Metadata) -> Option<libc::gid_t> {
    (metadata.is_file()
        && metadata.uid() == 0
        && metadata.gid() != 0
        && metadata.mode() & 0o7777 == 0o750)
        .then_some(metadata.gid())
}

pub fn in_group(group: libc::gid_t) -> io::Result<bool> {
    if unsafe { libc::getegid() } == group {
        return Ok(true);
    }
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if !(0..=65_536).contains(&count) {
        return Err(io::Error::last_os_error());
    }
    let mut groups = vec![0; count as usize];
    let filled = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    if !(0..=count).contains(&filled) {
        return Err(io::Error::last_os_error());
    }
    Ok(groups[..filled as usize].contains(&group))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSample {
    pub pci: String,
    pub engines: Vec<EngineSample>,
    pub power: Result<f64, Issue>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineSample {
    pub id: String,
    pub utilization: Result<f64, Issue>,
}

pub struct Probe(Vec<Device>);

struct Device {
    pci: String,
    path: PathBuf,
    identity: (u64, u64),
    engines: Vec<Engine>,
    rapl: Result<Counter, Issue>,
}

impl Probe {
    pub fn open() -> Result<Self, Issue> {
        let root = Path::new("/sys");
        let sysfs = fs::File::open(root).map_err(source_error)?;
        let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // The filesystem must be the kernel's sysfs before privileged discovery.
        if unsafe { libc::fstatfs(sysfs.as_raw_fd(), info.as_mut_ptr()) } < 0 {
            return Err(source_error(io::Error::last_os_error()));
        }
        if unsafe { info.assume_init() }.f_type != libc::SYSFS_MAGIC {
            return Err(Issue::Unsupported);
        }
        let mut devices = Vec::new();
        for (pci, path) in discover_devices(root)? {
            let identity = device_identity(&path)?;
            // Check again immediately before opening descriptors.
            if !runtime_active(&path) {
                continue;
            }
            let engines = discover_engines(root, &pci).unwrap_or_default();
            let rapl = if pci == INTEGRATED_SLOT {
                rapl_counter(root, &path)
            } else {
                Err(Issue::Unsupported)
            };
            devices.push(Device {
                pci,
                path,
                identity,
                engines,
                rapl,
            });
        }
        Ok(Self(devices))
    }

    pub fn sample(&mut self) -> Result<Vec<DeviceSample>, Issue> {
        self.0
            .iter_mut()
            .map(|device| {
                if device_identity(&device.path)? != device.identity
                    || !runtime_active(&device.path)
                {
                    // Exit and close the descriptors before asking the caller to retry.
                    return Err(Issue::ReadFailed);
                }
                Ok(DeviceSample {
                    pci: device.pci.clone(),
                    engines: device
                        .engines
                        .iter_mut()
                        .map(|engine| EngineSample {
                            id: engine.id.clone(),
                            utilization: engine.sample(),
                        })
                        .collect(),
                    power: device
                        .rapl
                        .as_mut()
                        .map_err(|issue| *issue)
                        .and_then(|counter| counter.rate(10_000.0)),
                })
            })
            .collect()
    }
}

fn device_identity(path: &Path) -> Result<(u64, u64), Issue> {
    let metadata = fs::symlink_metadata(path).map_err(source_error)?;
    if !metadata.is_dir() {
        return Err(Issue::MalformedData);
    }
    Ok((metadata.dev(), metadata.ino()))
}

fn runtime_active(path: &Path) -> bool {
    matches!(
        attribute(&path.join("power/runtime_status")).as_deref(),
        Ok("active" | "unsupported")
    )
}

fn discover_devices(root: &Path) -> Result<BTreeMap<String, PathBuf>, Issue> {
    let mut devices = BTreeMap::new();
    for (index, entry) in fs::read_dir(root.join("class/drm"))
        .map_err(source_error)?
        .enumerate()
    {
        if index == MAX_DRM_ENTRIES {
            return Err(Issue::LimitReached);
        }
        let entry = entry.map_err(source_error)?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| numbered_name(name, "card"))
        {
            continue;
        }
        let Ok(path) = fs::canonicalize(entry.path().join("device")) else {
            continue;
        };
        let Some(pci) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(pci_address)
        else {
            continue;
        };
        if !path.starts_with(root.join("devices"))
            || attribute(&path.join("vendor")).as_deref() != Ok("0x8086")
            || !fs::read_link(path.join("driver"))
                .ok()
                .is_some_and(|driver| driver.ends_with("i915"))
            || !runtime_active(&path)
        {
            continue;
        }
        if devices.len() == MAX_DEVICES && !devices.contains_key(&pci) {
            return Err(Issue::LimitReached);
        }
        devices.insert(pci, path);
    }
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn helper_selects_only_live_i915_pci_devices_under_sysfs() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for (index, pci, vendor, driver, runtime) in [
            (0, "0000:00:02.0", "0x8086", "i915", "active"),
            (1, "0000:01:00.0", "0x8086", "i915", "suspended"),
            (2, "0000:02:00.0", "0x8086", "xe", "active"),
            (3, "0000:03:00.0", "0x10de", "i915", "active"),
        ] {
            let device = root.join("devices").join(pci);
            let card = root.join(format!("class/drm/card{index}"));
            fs::create_dir_all(device.join("power")).unwrap();
            fs::create_dir_all(&card).unwrap();
            fs::write(device.join("vendor"), vendor).unwrap();
            fs::write(device.join("power/runtime_status"), runtime).unwrap();
            symlink(
                format!("/sys/bus/pci/drivers/{driver}"),
                device.join("driver"),
            )
            .unwrap();
            symlink(device, card.join("device")).unwrap();
        }
        assert_eq!(
            discover_devices(root)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            [INTEGRATED_SLOT]
        );
    }
}
