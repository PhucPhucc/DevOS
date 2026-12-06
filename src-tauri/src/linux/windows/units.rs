use std::{collections::HashMap, mem::size_of};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, WIN32_ERROR},
        System::{
            Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY},
            Services::{
                CloseServiceHandle, ENUM_SERVICE_STATUS_PROCESSW, ENUM_SERVICE_TYPE,
                EnumServicesStatusExW, OpenSCManagerW, SC_ENUM_PROCESS_INFO, SC_HANDLE,
                SC_MANAGER_ENUMERATE_SERVICE, SERVICE_CONTINUE_PENDING, SERVICE_PAUSE_PENDING,
                SERVICE_PAUSED, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATE_ALL,
                SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_WIN32,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

use super::{
    InventoryIssue, label,
    registry::{RegKey, get_dword, map_win32_code, map_win32_error, open_key},
    sampled_at,
};

const MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MAX_SERVICES: usize = 8_192;
const MAX_ENUM_RETRIES: usize = 4;

const SERVICE_TYPE_WIN32_OWN: u32 = 0x0000_0010;
const SERVICE_TYPE_USER_SERVICE: u32 = 0x0000_0040;
const SERVICES_REGISTRY_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Services";

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UnitScope {
    User,
    System,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnitInventory {
    pub(crate) sampled_at: String,
    pub(crate) units: Vec<UnitSummary>,
    pub(crate) runtime_issue: Option<InventoryIssue>,
    pub(crate) unit_files_issue: Option<InventoryIssue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnitSummary {
    pub(crate) name: String,
    pub(crate) runtime: Option<UnitRuntime>,
    pub(crate) unit_file_state: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnitRuntime {
    pub(crate) description: String,
    pub(crate) load_state: String,
    pub(crate) active_state: String,
    pub(crate) sub_state: String,
}

struct ScHandleGuard(SC_HANDLE);

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is a valid SCM handle returned by `OpenSCManagerW`.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct EnumeratedService {
    raw_name: String,
    display_name: String,
    runtime: UnitRuntime,
}

pub(crate) fn list_units(scope: UnitScope) -> Result<UnitInventory, InventoryIssue> {
    let services = enumerate_scm_services(scope)?;
    let raw_names: Vec<String> = services.iter().map(|svc| svc.raw_name.clone()).collect();
    let services_root = open_key(
        HKEY_LOCAL_MACHINE,
        SERVICES_REGISTRY_SUBKEY,
        KEY_READ | KEY_WOW64_64KEY,
    );
    let (mut startup_states, unit_files_issue) = read_startup_states(services_root, &raw_names);

    let mut units: Vec<UnitSummary> = services
        .into_iter()
        .map(|svc| {
            let unit_file_state = startup_states.remove(&svc.raw_name);
            UnitSummary {
                name: svc.display_name,
                runtime: Some(svc.runtime),
                unit_file_state,
            }
        })
        .collect();
    units.sort_unstable_by(|left, right| left.name.cmp(&right.name));

    Ok(UnitInventory {
        sampled_at: sampled_at(),
        units,
        runtime_issue: None,
        unit_files_issue,
    })
}

fn enumerate_scm_services(scope: UnitScope) -> Result<Vec<EnumeratedService>, InventoryIssue> {
    // SAFETY: Opening the local Service Control Manager strictly with read-only enumerate access.
    let handle =
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ENUMERATE_SERVICE) }
            .map_err(|err| map_win32_error(&err))?;
    if handle.is_invalid() {
        return Err(InventoryIssue::ReadFailed);
    }
    let scm = ScHandleGuard(handle);

    let service_type = match scope {
        UnitScope::User => ENUM_SERVICE_TYPE(SERVICE_TYPE_USER_SERVICE),
        UnitScope::System => SERVICE_WIN32,
    };

    let mut bytes_needed = 0u32;
    let mut services_returned = 0u32;
    // SAFETY: Probing required byte buffer size with `lpservices = None`.
    let probe = unsafe {
        EnumServicesStatusExW(
            scm.0,
            SC_ENUM_PROCESS_INFO,
            service_type,
            SERVICE_STATE_ALL,
            None,
            &mut bytes_needed,
            &mut services_returned,
            None,
            PCWSTR::null(),
        )
    };
    match probe {
        Ok(()) if bytes_needed == 0 => return Ok(Vec::new()),
        Ok(()) => {}
        Err(err) if WIN32_ERROR::from_error(&err) == Some(ERROR_MORE_DATA) => {}
        Err(err) => return Err(map_win32_error(&err)),
    }

    let mut alloc_bytes = (bytes_needed as usize).saturating_add(4096);
    for _ in 0..MAX_ENUM_RETRIES {
        if alloc_bytes == 0 {
            return Ok(Vec::new());
        }
        if alloc_bytes > MAX_BUFFER_BYTES {
            return Err(InventoryIssue::LimitReached);
        }
        let mut backing = vec![0u64; alloc_bytes.div_ceil(8)];
        let buf_len = backing.len() * 8;
        let mut resume_handle = 0u32;
        bytes_needed = 0;
        services_returned = 0;

        // SAFETY: `backing` is 8-byte aligned (satisfying `ENUM_SERVICE_STATUS_PROCESSW` alignment)
        // and valid writable storage for `buf_len` bytes.
        let byte_slice =
            unsafe { std::slice::from_raw_parts_mut(backing.as_mut_ptr().cast::<u8>(), buf_len) };
        let res = unsafe {
            EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                service_type,
                SERVICE_STATE_ALL,
                Some(byte_slice),
                &mut bytes_needed,
                &mut services_returned,
                Some(&mut resume_handle),
                PCWSTR::null(),
            )
        };
        match res {
            Ok(()) => {
                let count = services_returned as usize;
                if count > MAX_SERVICES {
                    return Err(InventoryIssue::LimitReached);
                }
                return decode_scm_entries(&backing, buf_len, count, scope);
            }
            Err(err) if WIN32_ERROR::from_error(&err) == Some(ERROR_MORE_DATA) => {
                alloc_bytes = buf_len
                    .saturating_add(bytes_needed as usize)
                    .saturating_add(4096);
            }
            Err(err) => return Err(map_win32_error(&err)),
        }
    }

    Err(InventoryIssue::LimitReached)
}

fn decode_scm_entries(
    backing: &[u64],
    buf_len: usize,
    count: usize,
    scope: UnitScope,
) -> Result<Vec<EnumeratedService>, InventoryIssue> {
    let struct_bytes = count
        .checked_mul(size_of::<ENUM_SERVICE_STATUS_PROCESSW>())
        .ok_or(InventoryIssue::MalformedData)?;
    if struct_bytes > buf_len {
        return Err(InventoryIssue::MalformedData);
    }

    // SAFETY: `backing` is 8-byte aligned and `struct_bytes <= buf_len`.
    let raw_bytes = unsafe { std::slice::from_raw_parts(backing.as_ptr().cast::<u8>(), buf_len) };
    // SAFETY: `EnumServicesStatusExW` populated `count` valid `ENUM_SERVICE_STATUS_PROCESSW` items.
    let entries = unsafe {
        std::slice::from_raw_parts(
            backing.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
            count,
        )
    };

    let mut seen = HashMap::with_capacity(count);
    let mut result = Vec::with_capacity(count);
    for entry in entries {
        let Some(raw_name) = read_bounded_pwstr_in_buffer(entry.lpServiceName, raw_bytes) else {
            continue;
        };
        let raw_trimmed = raw_name.trim();
        if !valid_windows_service_key_name(raw_trimmed) {
            continue;
        }
        let key_lower = raw_trimmed.to_ascii_lowercase();
        if seen.contains_key(&key_lower) {
            continue;
        }
        seen.insert(key_lower, ());

        let description = read_bounded_pwstr_in_buffer(entry.lpDisplayName, raw_bytes)
            .map(|value| label(value.trim()))
            .unwrap_or_default();
        let status = &entry.ServiceStatusProcess;
        let is_user_service = (status.dwServiceType.0 & SERVICE_TYPE_USER_SERVICE) != 0;
        match scope {
            UnitScope::User if !is_user_service => continue,
            UnitScope::System if is_user_service => continue,
            _ => {}
        }
        let sub_state = if status.dwProcessId != 0 {
            format!("pid {}", status.dwProcessId)
        } else {
            "—".to_owned()
        };

        result.push(EnumeratedService {
            raw_name: raw_trimmed.to_owned(),
            display_name: label(raw_trimmed),
            runtime: UnitRuntime {
                description,
                load_state: format_hosting_kind(status.dwServiceType.0).to_owned(),
                active_state: format_service_state(status.dwCurrentState).to_owned(),
                sub_state,
            },
        });
    }
    Ok(result)
}

fn read_bounded_pwstr_in_buffer(ptr: PWSTR, buf: &[u8]) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let start = buf.as_ptr() as usize;
    let end = start.checked_add(buf.len())?;
    let addr = ptr.0 as usize;
    if addr < start || addr >= end || !addr.is_multiple_of(std::mem::align_of::<u16>()) {
        return None;
    }
    let max_units = (end - addr) / 2;
    // SAFETY: `ptr.0` is non-null, 2-byte aligned, and points within `buf` for `max_units` `u16`s.
    let slice = unsafe { std::slice::from_raw_parts(ptr.0, max_units) };
    let nul_pos = slice.iter().position(|&c| c == 0)?;
    Some(String::from_utf16_lossy(&slice[..nul_pos]))
}

fn valid_windows_service_key_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 256
        && !name.contains('\\')
        && !name.contains('/')
        && !name.contains('\0')
}

pub(super) fn format_hosting_kind(svc_type: u32) -> &'static str {
    if (svc_type & SERVICE_TYPE_USER_SERVICE) != 0 {
        if (svc_type & SERVICE_TYPE_WIN32_OWN) != 0 {
            "user-own"
        } else {
            "user-shared"
        }
    } else if (svc_type & SERVICE_TYPE_WIN32_OWN) != 0 {
        "own-process"
    } else {
        "shared-process"
    }
}

pub(super) fn format_service_state(state: SERVICE_STATUS_CURRENT_STATE) -> &'static str {
    match state {
        SERVICE_RUNNING => "running",
        SERVICE_STOPPED => "stopped",
        SERVICE_START_PENDING => "starting",
        SERVICE_STOP_PENDING => "stopping",
        SERVICE_PAUSED => "paused",
        SERVICE_PAUSE_PENDING => "pausing",
        SERVICE_CONTINUE_PENDING => "continuing",
        _ => "unknown",
    }
}

pub(super) fn format_startup_mode(start: u32, delayed_auto_start: bool) -> Option<&'static str> {
    match start {
        0 => Some("boot"),
        1 => Some("system"),
        2 if delayed_auto_start => Some("automatic (delayed)"),
        2 => Some("automatic"),
        3 => Some("manual"),
        4 => Some("disabled"),
        _ => None,
    }
}

/// Strips a Windows per-user service LUID suffix (`<base>_<hex_luid>`) to locate its template key.
pub(super) fn strip_user_service_luid_suffix(name: &str) -> Option<&str> {
    let (base, suffix) = name.rsplit_once('_')?;
    if !base.is_empty()
        && !suffix.is_empty()
        && suffix.len() <= 16
        && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(base)
    } else {
        None
    }
}

pub(super) fn read_startup_states(
    services_root: Result<RegKey, WIN32_ERROR>,
    raw_names: &[String],
) -> (HashMap<String, String>, Option<InventoryIssue>) {
    let root_key = match services_root {
        Ok(key) => key,
        Err(err) => return (HashMap::new(), Some(map_win32_code(err))),
    };

    let mut states = HashMap::with_capacity(raw_names.len());
    let mut first_issue: Option<InventoryIssue> = None;

    for name in raw_names {
        if !valid_windows_service_key_name(name) {
            continue;
        }
        match lookup_service_startup(root_key.0, name) {
            Ok(Some(mode)) => {
                states.insert(name.clone(), mode.to_owned());
            }
            Ok(None) => {}
            Err(issue) => {
                if first_issue.is_none() {
                    first_issue = Some(issue);
                }
            }
        }
    }

    // Standard users encounter ~18 ACL-restricted PPL/kernel subkeys under `Services`;
    // only surface `unit_files_issue` if no service in the scope resolved startup metadata.
    let issue = if !raw_names.is_empty() && states.is_empty() {
        first_issue
    } else {
        None
    };
    (states, issue)
}

fn lookup_service_startup(
    services_key: HKEY,
    name: &str,
) -> Result<Option<&'static str>, InventoryIssue> {
    let direct = read_single_service_startup(services_key, name);
    if let Ok(Some(mode)) = direct {
        return Ok(Some(mode));
    }

    if let Some(template_base) = strip_user_service_luid_suffix(name)
        && valid_windows_service_key_name(template_base)
    {
        let fallback = read_single_service_startup(services_key, template_base);
        if let Ok(Some(mode)) = fallback {
            return Ok(Some(mode));
        }
        return match (direct, fallback) {
            (Ok(None), Ok(None)) => Ok(None),
            (Err(issue), _) | (_, Err(issue)) => Err(issue),
            _ => Ok(None),
        };
    }

    direct
}

fn read_single_service_startup(
    services_key: HKEY,
    subkey_name: &str,
) -> Result<Option<&'static str>, InventoryIssue> {
    let subkey = match open_key(services_key, subkey_name, KEY_READ | KEY_WOW64_64KEY) {
        Ok(key) => key,
        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => return Ok(None),
        Err(err) => return Err(map_win32_code(err)),
    };
    let start = match get_dword(subkey.0, None, "Start") {
        Ok(Some(value)) => value,
        Ok(None) => return Ok(None),
        Err(err) => return Err(map_win32_code(err)),
    };
    let delayed = get_dword(subkey.0, None, "DelayedAutoStart").ok().flatten() == Some(1);
    Ok(format_startup_mode(start, delayed))
}
