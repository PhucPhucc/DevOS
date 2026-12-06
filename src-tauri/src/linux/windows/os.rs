use std::{
    ffi::OsStr,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};

use serde::Serialize;
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
            OPEN_EXISTING,
        },
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY},
            SystemInformation::{
                GetNativeSystemInfo, GetSystemDirectoryW, OSVERSIONINFOW,
                PROCESSOR_ARCHITECTURE_AMD64, PROCESSOR_ARCHITECTURE_ARM64,
                PROCESSOR_ARCHITECTURE_INTEL, SYSTEM_INFO,
            },
        },
    },
    core::{PCWSTR, s, w},
};

use super::{
    InventoryIssue, label, non_empty_label,
    registry::{
        SubkeyScan, enum_subkeys, get_dword, get_string_unexpanded, map_win32_code, open_key,
    },
    sampled_at,
};

const CURRENT_VERSION_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
const APP_MODEL_UNLOCK_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock";
const FILE_SYSTEM_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\FileSystem";
const LXSS_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
const MAX_WSL_DISTRO_SCAN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HostPlatform {
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WindowsFeatureState {
    Enabled,
    Disabled,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WslStatus {
    Configured,
    Installed,
    NotInstalled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowsEnvironment {
    pub(crate) developer_mode: WindowsFeatureState,
    pub(crate) long_paths: WindowsFeatureState,
    pub(crate) wsl_status: WslStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum DistributionReading {
    Ready {
        name: String,
        id: Option<String>,
        version_id: Option<String>,
    },
    Unavailable {
        issue: InventoryIssue,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OsInfo {
    pub(crate) platform: HostPlatform,
    pub(crate) sampled_at: String,
    pub(crate) distribution: DistributionReading,
    pub(crate) kernel_release: Option<String>,
    pub(crate) architecture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) windows_environment: Option<WindowsEnvironment>,
}

pub(crate) fn read_os_info() -> OsInfo {
    let version = rtl_get_version();
    let build_number = version.map(|(_, _, build)| build);
    let architecture = host_architecture().map(str::to_owned);

    let (distribution, ubr) = match read_current_version(build_number) {
        Ok((dist, ubr)) => (dist, ubr),
        Err(issue) => (DistributionReading::Unavailable { issue }, None),
    };

    let kernel_release = version.map(|(major, minor, build)| match ubr {
        Some(revision) => label(&format!("{major}.{minor}.{build}.{revision}")),
        None => label(&format!("{major}.{minor}.{build}")),
    });

    let windows_environment = Some(WindowsEnvironment {
        developer_mode: read_dword_feature_flag(
            HKEY_LOCAL_MACHINE,
            APP_MODEL_UNLOCK_SUBKEY,
            "AllowDevelopmentWithoutDevLicense",
        ),
        long_paths: read_dword_feature_flag(
            HKEY_LOCAL_MACHINE,
            FILE_SYSTEM_SUBKEY,
            "LongPathsEnabled",
        ),
        wsl_status: detect_wsl_status(),
    });

    OsInfo {
        platform: HostPlatform::Windows,
        sampled_at: sampled_at(),
        distribution,
        kernel_release,
        architecture,
        windows_environment,
    }
}

pub(super) fn host_architecture() -> Option<&'static str> {
    let mut info = SYSTEM_INFO::default();
    // SAFETY: `GetNativeSystemInfo` writes into the valid `SYSTEM_INFO` out-pointer.
    unsafe { GetNativeSystemInfo(&mut info) };
    // SAFETY: `Anonymous.Anonymous.wProcessorArchitecture` is the active Win32 union arm.
    let arch = unsafe { info.Anonymous.Anonymous.wProcessorArchitecture };
    match arch {
        PROCESSOR_ARCHITECTURE_AMD64 => Some("x86_64"),
        PROCESSOR_ARCHITECTURE_ARM64 => Some("aarch64"),
        PROCESSOR_ARCHITECTURE_INTEL => Some("x86"),
        _ => None,
    }
}

fn rtl_get_version() -> Option<(u32, u32, u32)> {
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;

    // SAFETY: `ntdll.dll` is permanently loaded in every Win32 process.
    let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll")) }.ok()?;
    // SAFETY: Resolving `RtlGetVersion` from already-loaded `ntdll.dll`.
    let proc = unsafe { GetProcAddress(ntdll, s!("RtlGetVersion")) }?;
    // SAFETY: `RtlGetVersion` has signature `NTSTATUS (WINAPI *)(PRTL_OSVERSIONINFOW)`.
    let rtl_get_version: RtlGetVersionFn = unsafe { std::mem::transmute(proc) };

    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.dwOSVersionInfoSize` is set to the exact struct size.
    let status = unsafe { rtl_get_version(&mut info) };
    if status == 0 {
        Some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
    } else {
        None
    }
}

pub(super) fn normalize_windows_product_name(
    product_name: &str,
    build_number: Option<u32>,
) -> String {
    if build_number.is_some_and(|build| build >= 22_000) {
        if product_name == "Windows 10" {
            return "Windows 11".to_owned();
        }
        if let Some(rest) = product_name.strip_prefix("Windows 10 ") {
            return format!("Windows 11 {rest}");
        }
        if product_name == "Microsoft Windows 10" {
            return "Microsoft Windows 11".to_owned();
        }
        if let Some(rest) = product_name.strip_prefix("Microsoft Windows 10 ") {
            return format!("Microsoft Windows 11 {rest}");
        }
    }
    product_name.to_owned()
}

/// Reads strictly non-PII OS identity fields from `CurrentVersion`.
/// Never reads `RegisteredOwner`, `RegisteredOrganization`, `ProductId`, or `DigitalProductId`.
fn read_current_version(
    build_number: Option<u32>,
) -> Result<(DistributionReading, Option<u32>), InventoryIssue> {
    let key = open_key(
        HKEY_LOCAL_MACHINE,
        CURRENT_VERSION_SUBKEY,
        KEY_READ | KEY_WOW64_64KEY,
    )
    .map_err(map_win32_code)?;

    let product_name = get_string_unexpanded(key.0, None, "ProductName")
        .map_err(map_win32_code)?
        .and_then(|raw| non_empty_label(&normalize_windows_product_name(raw.trim(), build_number)));
    let edition_id = get_string_unexpanded(key.0, None, "EditionID")
        .map_err(map_win32_code)?
        .and_then(|raw| non_empty_label(&raw));
    let display_version = get_string_unexpanded(key.0, None, "DisplayVersion")
        .map_err(map_win32_code)?
        .and_then(|raw| non_empty_label(&raw));
    let release_id = get_string_unexpanded(key.0, None, "ReleaseId")
        .map_err(map_win32_code)?
        .and_then(|raw| non_empty_label(&raw));
    let ubr = get_dword(key.0, None, "UBR").ok().flatten();

    let name = product_name
        .or_else(|| edition_id.clone())
        .ok_or(InventoryIssue::MalformedData)?;
    Ok((
        DistributionReading::Ready {
            name,
            id: edition_id,
            version_id: display_version.or(release_id),
        },
        ubr,
    ))
}

pub(super) fn read_dword_feature_flag(
    root: HKEY,
    subkey: &str,
    value_name: &str,
) -> WindowsFeatureState {
    let key = match open_key(root, subkey, KEY_READ | KEY_WOW64_64KEY) {
        Ok(key) => key,
        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => {
            return WindowsFeatureState::Disabled;
        }
        Err(_) => return WindowsFeatureState::Unknown,
    };
    match get_dword(key.0, None, value_name) {
        Ok(Some(1)) => WindowsFeatureState::Enabled,
        Ok(Some(0) | None) => WindowsFeatureState::Disabled,
        Ok(Some(_)) | Err(_) => WindowsFeatureState::Unknown,
    }
}

fn detect_wsl_status() -> WslStatus {
    let Some(system32) = system32_dir() else {
        return WslStatus::NotInstalled;
    };
    let wsl_exe = system32.join("wsl.exe");
    if !is_regular_non_reparse_file(&wsl_exe) {
        return WslStatus::NotInstalled;
    }
    let Ok(lxss_key) = open_key(HKEY_CURRENT_USER, LXSS_SUBKEY, KEY_READ) else {
        return WslStatus::Installed;
    };
    if has_wsl_distro_subkey(lxss_key.0) {
        WslStatus::Configured
    } else {
        WslStatus::Installed
    }
}

pub(super) fn has_wsl_distro_subkey(lxss_key: HKEY) -> bool {
    let subkeys = match enum_subkeys(lxss_key, MAX_WSL_DISTRO_SCAN) {
        Ok(SubkeyScan::Complete(names)) => names,
        Ok(SubkeyScan::LimitReached) => return true,
        Err(_) => return false,
    };
    for name in subkeys {
        if name.eq_ignore_ascii_case("AppxInstallerCache") {
            continue;
        }
        let has_distro_name = get_string_unexpanded(lxss_key, Some(&name), "DistributionName")
            .ok()
            .flatten()
            .is_some_and(|val| !val.trim().is_empty());
        let looks_like_guid = name.starts_with('{') && name.ends_with('}') && name.len() > 2;
        if has_distro_name || looks_like_guid {
            return true;
        }
    }
    false
}

fn system32_dir() -> Option<PathBuf> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `GetSystemDirectoryW` writes up to `buf.len()` UTF-16 code units.
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
        if len > 4096 {
            return None;
        }
        buf.resize(len + 1, 0);
    }
}

pub(super) fn is_regular_non_reparse_file(path: &Path) -> bool {
    let mut wide: Vec<u16> = OsStr::new(path).encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return false;
    }
    wide.push(0);
    // SAFETY: Opening file metadata handle only with `FILE_FLAG_OPEN_REPARSE_POINT`.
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
    };
    let Ok(handle) = raw else {
        return false;
    };
    if handle.is_invalid() {
        return false;
    }
    // SAFETY: `handle` is a valid non-invalid kernel file handle owned by this scope.
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `owned` is an open handle and `info` is valid writable storage.
    if unsafe { GetFileInformationByHandle(HANDLE(owned.as_raw_handle()), &mut info) }.is_err() {
        return false;
    }
    (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
}
