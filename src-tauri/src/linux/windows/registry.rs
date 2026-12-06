use std::{ffi::OsStr, os::windows::ffi::OsStrExt};

use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
            ERROR_PATH_NOT_FOUND, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
        },
        System::Registry::{
            HKEY, REG_SAM_FLAGS, RRF_NOEXPAND, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ,
            RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
        },
    },
    core::{PCWSTR, PWSTR},
};

use super::InventoryIssue;

const MAX_REG_STRING_BYTES: u32 = 32_768;

pub(super) struct RegKey(pub(super) HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened via `RegOpenKeyExW` and is closed exactly once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

pub(super) fn wide_null(value: &str) -> Option<Vec<u16>> {
    let mut wide: Vec<u16> = OsStr::new(value).encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    Some(wide)
}

pub(super) fn map_win32_code(code: WIN32_ERROR) -> InventoryIssue {
    match code {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => InventoryIssue::SourceMissing,
        ERROR_ACCESS_DENIED => InventoryIssue::PermissionDenied,
        _ => InventoryIssue::ReadFailed,
    }
}

pub(super) fn map_win32_error(error: &windows::core::Error) -> InventoryIssue {
    WIN32_ERROR::from_error(error)
        .map(map_win32_code)
        .unwrap_or(InventoryIssue::ReadFailed)
}

pub(super) fn open_key(
    root: HKEY,
    subkey: &str,
    sam: REG_SAM_FLAGS,
) -> Result<RegKey, WIN32_ERROR> {
    let Some(wide) = wide_null(subkey) else {
        return Err(ERROR_PATH_NOT_FOUND);
    };
    let mut handle = HKEY::default();
    // SAFETY: Read-only registry open with NUL-terminated UTF-16 subkey path.
    let err = unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), None, sam, &mut handle) };
    if err.0 == 0 {
        Ok(RegKey(handle))
    } else {
        Err(err)
    }
}

/// Reads a `REG_SZ` or `REG_EXPAND_SZ` value literally without expanding `%VAR%` strings.
pub(super) fn get_string_unexpanded(
    key: HKEY,
    subkey: Option<&str>,
    value_name: &str,
) -> Result<Option<String>, WIN32_ERROR> {
    let subkey_wide = match subkey {
        Some(text) => Some(wide_null(text).ok_or(ERROR_PATH_NOT_FOUND)?),
        None => None,
    };
    let value_wide = wide_null(value_name).ok_or(ERROR_PATH_NOT_FOUND)?;
    let subkey_ptr = subkey_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));
    let value_ptr = PCWSTR(value_wide.as_ptr());

    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut bytes = 0u32;
    // SAFETY: Querying byte size of a literal string registry value without expansion.
    let err = unsafe {
        RegGetValueW(
            key,
            subkey_ptr,
            value_ptr,
            flags,
            None,
            None,
            Some(&mut bytes),
        )
    };
    match err {
        WIN32_ERROR(0) => {}
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => return Ok(None),
        other => return Err(other),
    }
    if bytes == 0 || bytes > MAX_REG_STRING_BYTES {
        return Ok(None);
    }

    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let mut out_bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` is aligned for `u16` and holds at least `out_bytes` bytes.
    let err = unsafe {
        RegGetValueW(
            key,
            subkey_ptr,
            value_ptr,
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut out_bytes),
        )
    };
    match err {
        WIN32_ERROR(0) => {
            let units = (out_bytes as usize) / 2;
            let slice = &buf[..units.min(buf.len())];
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Ok(Some(String::from_utf16_lossy(&slice[..end])))
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => Ok(None),
        other => Err(other),
    }
}

pub(super) fn get_dword(
    key: HKEY,
    subkey: Option<&str>,
    value_name: &str,
) -> Result<Option<u32>, WIN32_ERROR> {
    let subkey_wide = match subkey {
        Some(text) => Some(wide_null(text).ok_or(ERROR_PATH_NOT_FOUND)?),
        None => None,
    };
    let value_wide = wide_null(value_name).ok_or(ERROR_PATH_NOT_FOUND)?;
    let subkey_ptr = subkey_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));
    let value_ptr = PCWSTR(value_wide.as_ptr());

    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: Reading a 4-byte `REG_DWORD` into stack `u32`.
    let err = unsafe {
        RegGetValueW(
            key,
            subkey_ptr,
            value_ptr,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    match err {
        WIN32_ERROR(0) => Ok(Some(value)),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
        other => Err(other),
    }
}

pub(super) enum SubkeyScan {
    Complete(Vec<String>),
    LimitReached,
}

pub(super) fn enum_subkeys(key: HKEY, max_subkeys: usize) -> Result<SubkeyScan, WIN32_ERROR> {
    let mut names = Vec::new();
    let mut buf = vec![0u16; 260];
    for index in 0..=max_subkeys {
        let mut len = buf.len() as u32;
        // SAFETY: Enumerating subkey names from an open read-only registry handle.
        let err = unsafe {
            RegEnumKeyExW(
                key,
                index as u32,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            return Ok(SubkeyScan::Complete(names));
        }
        if index == max_subkeys {
            return Ok(SubkeyScan::LimitReached);
        }
        if err == ERROR_MORE_DATA {
            // Subkey names in Windows Registry are capped at 255 UTF-16 chars; skip oversized noise.
            continue;
        }
        if err.0 != 0 {
            return Err(err);
        }
        if len > 0 {
            let units = (len as usize).min(buf.len());
            names.push(String::from_utf16_lossy(&buf[..units]));
        }
    }
    Ok(SubkeyScan::LimitReached)
}
