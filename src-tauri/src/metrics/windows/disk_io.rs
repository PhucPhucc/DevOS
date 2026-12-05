use std::{
    collections::BTreeMap,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};

use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_DEV_NOT_EXIST, ERROR_FILE_NOT_FOUND,
            ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_READY, ERROR_PATH_NOT_FOUND, GetLastError, HANDLE,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            QueryDosDeviceW,
        },
        System::{
            IO::DeviceIoControl,
            Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE},
        },
    },
    core::PCWSTR,
};

use super::IssueCode;

const MAX_BLOCK_DEVICES: usize = 64;
const DOS_DEVICES_INITIAL_U16: usize = 16 * 1024;
const DOS_DEVICES_MAX_U16: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DiskDeviceCounters {
    pub(super) read_bytes: u128,
    pub(super) write_bytes: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiskIoSample {
    pub(super) devices: BTreeMap<String, DiskDeviceCounters>,
}

pub(super) fn parse_physical_drive_names(utf16_multi_sz: &[u16]) -> Vec<u32> {
    let mut indices = Vec::new();
    for slice in utf16_multi_sz.split(|&ch| ch == 0) {
        if slice.is_empty() {
            break;
        }
        let Ok(name) = String::from_utf16(slice) else {
            continue;
        };
        let Some(suffix) = name.strip_prefix("PhysicalDrive") else {
            continue;
        };
        if !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && let Ok(index) = suffix.parse::<u32>()
        {
            indices.push(index);
        }
    }
    indices.sort_unstable();
    indices.dedup();
    indices.truncate(MAX_BLOCK_DEVICES);
    indices
}

fn discover_physical_drives() -> Result<Vec<u32>, IssueCode> {
    let mut cap = DOS_DEVICES_INITIAL_U16;
    loop {
        let mut buf = vec![0u16; cap];
        // SAFETY: Passing `PCWSTR::null()` enumerates all DOS device names into `buf`.
        let len = unsafe { QueryDosDeviceW(PCWSTR::null(), Some(&mut buf)) } as usize;
        if len > 0 {
            return Ok(parse_physical_drive_names(&buf[..len]));
        }
        // SAFETY: `GetLastError` reads thread-local last error set by `QueryDosDeviceW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_INSUFFICIENT_BUFFER {
            let next = cap.saturating_mul(2);
            if next > DOS_DEVICES_MAX_U16 {
                return Err(IssueCode::LimitReached);
            }
            cap = next;
            continue;
        }
        if err == ERROR_ACCESS_DENIED {
            return Err(IssueCode::PermissionDenied);
        }
        return Err(IssueCode::ReadFailed);
    }
}

fn map_disk_error(err: windows::core::Error) -> IssueCode {
    let code = err.code().0 as u32 & 0xFFFF;
    if code == ERROR_ACCESS_DENIED.0 {
        IssueCode::PermissionDenied
    } else if code == ERROR_FILE_NOT_FOUND.0
        || code == ERROR_PATH_NOT_FOUND.0
        || code == ERROR_NOT_READY.0
        || code == ERROR_DEV_NOT_EXIST.0
    {
        IssueCode::SourceMissing
    } else {
        IssueCode::ReadFailed
    }
}

fn read_single_physical_drive(index: u32) -> Result<DiskDeviceCounters, IssueCode> {
    let device_path: Vec<u16> = format!(r"\\.\PhysicalDrive{index}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `device_path` is NUL-terminated UTF-16; `dwDesiredAccess = 0` requests
    // metadata/IOCTL-only access without reading raw sectors or requiring elevation.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(device_path.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(map_disk_error)?;
    // SAFETY: `CreateFileW` returned a valid owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let mut perf = DISK_PERFORMANCE::default();
    let mut returned: u32 = 0;
    // SAFETY: `handle` is open and `perf` has size `size_of::<DISK_PERFORMANCE>()`.
    unsafe {
        DeviceIoControl(
            HANDLE(handle.as_raw_handle()),
            IOCTL_DISK_PERFORMANCE,
            None,
            0,
            Some((&raw mut perf).cast()),
            size_of::<DISK_PERFORMANCE>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(map_disk_error)?;

    if (returned as usize) < size_of::<DISK_PERFORMANCE>()
        || perf.BytesRead < 0
        || perf.BytesWritten < 0
    {
        return Err(IssueCode::MalformedData);
    }

    Ok(DiskDeviceCounters {
        read_bytes: perf.BytesRead as u128,
        write_bytes: perf.BytesWritten as u128,
    })
}

pub(super) fn read_disk_io() -> Result<DiskIoSample, IssueCode> {
    let drives = discover_physical_drives()?;
    if drives.is_empty() {
        return Err(IssueCode::SourceMissing);
    }
    let mut devices = BTreeMap::new();
    let mut saw_permission_denied = false;
    let mut saw_read_failed = false;
    for index in drives {
        match read_single_physical_drive(index) {
            Ok(counters) => {
                devices.insert(format!("PhysicalDrive{index}"), counters);
            }
            Err(IssueCode::PermissionDenied) => saw_permission_denied = true,
            Err(IssueCode::SourceMissing) => {}
            Err(_) => saw_read_failed = true,
        }
    }
    if devices.is_empty() {
        return Err(if saw_permission_denied {
            IssueCode::PermissionDenied
        } else if saw_read_failed {
            IssueCode::ReadFailed
        } else {
            IssueCode::SourceMissing
        });
    }
    Ok(DiskIoSample { devices })
}
