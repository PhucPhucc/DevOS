use std::time::Duration;

use serde::Serialize;
use tokio::time::timeout;
use windows::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND},
    System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
        REG_SAM_FLAGS,
    },
};

use super::{
    InventoryIssue, non_empty_label,
    os::host_architecture,
    registry::{
        SubkeyScan, enum_subkeys, get_dword, get_string_unexpanded, map_win32_code, open_key,
    },
    sampled_at,
};

const QUERY_DEADLINE: Duration = Duration::from_secs(3);
const MAX_PACKAGES: usize = 30_000;
const MAX_SUBKEYS_PER_HIVE: usize = 65_536;

const USER_UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const SYSTEM_UNINSTALL_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WindowsPackageSource {
    WinUser,
    WinSystem64,
    WinSystem32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowsPackageSourceEntry {
    pub(crate) source: WindowsPackageSource,
    pub(crate) reading: PackageReading,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(crate) enum PackageReading {
    Ready { packages: Vec<InstalledPackage> },
    Unavailable { issue: InventoryIssue },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstalledPackage {
    pub(crate) name: String,
    pub(crate) architecture: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) branch: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackageInventory {
    pub(crate) sampled_at: String,
    pub(crate) native: Option<serde_json::Value>,
    pub(crate) flatpak_user: PackageReading,
    pub(crate) flatpak_system: PackageReading,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) windows_sources: Option<Vec<WindowsPackageSourceEntry>>,
}

pub(crate) async fn list_packages() -> PackageInventory {
    let task = tokio::task::spawn_blocking(read_all_windows_sources);
    let windows_sources = match timeout(QUERY_DEADLINE, task).await {
        Ok(Ok(sources)) => sources,
        Ok(Err(_)) => unavailable_sources(InventoryIssue::ReadFailed),
        Err(_) => unavailable_sources(InventoryIssue::TimedOut),
    };

    PackageInventory {
        sampled_at: sampled_at(),
        native: None,
        flatpak_user: PackageReading::Unavailable {
            issue: InventoryIssue::SourceMissing,
        },
        flatpak_system: PackageReading::Unavailable {
            issue: InventoryIssue::SourceMissing,
        },
        windows_sources: Some(windows_sources),
    }
}

fn unavailable_sources(issue: InventoryIssue) -> Vec<WindowsPackageSourceEntry> {
    [
        WindowsPackageSource::WinUser,
        WindowsPackageSource::WinSystem64,
        WindowsPackageSource::WinSystem32,
    ]
    .into_iter()
    .map(|source| WindowsPackageSourceEntry {
        source,
        reading: PackageReading::Unavailable { issue },
    })
    .collect()
}

struct UninstallHiveSpec<'a> {
    source: WindowsPackageSource,
    root: HKEY,
    subkey: &'static str,
    sam: REG_SAM_FLAGS,
    default_arch: Option<&'a str>,
    missing_is_empty: bool,
}

fn read_all_windows_sources() -> Vec<WindowsPackageSourceEntry> {
    let arch64 = host_architecture();
    let specs = [
        UninstallHiveSpec {
            source: WindowsPackageSource::WinUser,
            root: HKEY_CURRENT_USER,
            subkey: USER_UNINSTALL_SUBKEY,
            sam: KEY_READ,
            default_arch: None,
            missing_is_empty: true,
        },
        UninstallHiveSpec {
            source: WindowsPackageSource::WinSystem64,
            root: HKEY_LOCAL_MACHINE,
            subkey: SYSTEM_UNINSTALL_SUBKEY,
            sam: KEY_READ | KEY_WOW64_64KEY,
            default_arch: arch64,
            missing_is_empty: false,
        },
        UninstallHiveSpec {
            source: WindowsPackageSource::WinSystem32,
            root: HKEY_LOCAL_MACHINE,
            subkey: SYSTEM_UNINSTALL_SUBKEY,
            sam: KEY_READ | KEY_WOW64_32KEY,
            default_arch: Some("x86"),
            missing_is_empty: false,
        },
    ];

    let mut remaining_budget = MAX_PACKAGES;
    let mut entries = Vec::with_capacity(specs.len());
    for spec in specs {
        let reading = read_uninstall_hive(
            spec.root,
            spec.subkey,
            spec.sam,
            spec.default_arch,
            spec.missing_is_empty,
            remaining_budget,
        );
        if let PackageReading::Ready { ref packages } = reading {
            remaining_budget = remaining_budget.saturating_sub(packages.len());
        }
        entries.push(WindowsPackageSourceEntry {
            source: spec.source,
            reading,
        });
    }
    entries
}

/// Reads an `Uninstall` registry hive strictly read-only.
/// Only accesses `SystemComponent`, `DisplayName`, `DisplayVersion`, and `Publisher` (never `UninstallString` or PII).
pub(super) fn read_uninstall_hive(
    root: HKEY,
    subkey_path: &str,
    sam: REG_SAM_FLAGS,
    default_arch: Option<&str>,
    missing_is_empty: bool,
    max_packages: usize,
) -> PackageReading {
    let root_key = match open_key(root, subkey_path, sam) {
        Ok(key) => key,
        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) if missing_is_empty => {
            return PackageReading::Ready {
                packages: Vec::new(),
            };
        }
        Err(err) => {
            return PackageReading::Unavailable {
                issue: map_win32_code(err),
            };
        }
    };

    let subkeys = match enum_subkeys(root_key.0, MAX_SUBKEYS_PER_HIVE) {
        Ok(SubkeyScan::Complete(names)) => names,
        Ok(SubkeyScan::LimitReached) => {
            return PackageReading::Unavailable {
                issue: InventoryIssue::LimitReached,
            };
        }
        Err(err) => {
            return PackageReading::Unavailable {
                issue: map_win32_code(err),
            };
        }
    };

    let arch_value = default_arch.and_then(non_empty_label);
    let mut packages = Vec::new();
    for subkey_name in subkeys {
        let Ok(entry_key) = open_key(root_key.0, &subkey_name, sam) else {
            continue;
        };
        if is_system_component(entry_key.0) {
            continue;
        }
        let Some(display_name) = get_string_unexpanded(entry_key.0, None, "DisplayName")
            .ok()
            .flatten()
            .and_then(|raw| non_empty_label(&raw))
        else {
            continue;
        };
        let version = get_string_unexpanded(entry_key.0, None, "DisplayVersion")
            .ok()
            .flatten()
            .and_then(|raw| non_empty_label(&raw));
        let publisher = get_string_unexpanded(entry_key.0, None, "Publisher")
            .ok()
            .flatten()
            .and_then(|raw| non_empty_label(&raw));

        packages.push(InstalledPackage {
            name: display_name,
            architecture: arch_value.clone(),
            version,
            branch: publisher,
        });
        if packages.len() > MAX_PACKAGES {
            return PackageReading::Unavailable {
                issue: InventoryIssue::LimitReached,
            };
        }
    }

    packages.sort_unstable();
    packages.dedup();
    if packages.len() > max_packages {
        return PackageReading::Unavailable {
            issue: InventoryIssue::LimitReached,
        };
    }
    PackageReading::Ready { packages }
}

fn is_system_component(entry_key: HKEY) -> bool {
    if get_dword(entry_key, None, "SystemComponent").ok().flatten() == Some(1) {
        return true;
    }
    get_string_unexpanded(entry_key, None, "SystemComponent")
        .ok()
        .flatten()
        .is_some_and(|raw| raw.trim() == "1")
}
