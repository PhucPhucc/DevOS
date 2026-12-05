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
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_DEV_NOT_EXIST, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DRIVE,
            ERROR_NOT_READY, ERROR_PATH_NOT_FOUND, HANDLE,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_NAME_NORMALIZED,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
            GETFINALPATHNAMEBYHANDLE_FLAGS, GetDiskFreeSpaceExW, GetDriveTypeW,
            GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
            GetVolumePathNameW, OPEN_EXISTING, QueryDosDeviceW, VOLUME_NAME_DOS,
        },
        System::SystemInformation::GetSystemDirectoryW,
    },
    core::PCWSTR,
};

use super::{DataIssue, IssueCode, MAX_SAFE_INTEGER, Source, Status, sanitize_label};

const DRIVE_UNKNOWN_TYPE: u32 = 0;
const DRIVE_NO_ROOT_DIR_TYPE: u32 = 1;
const DRIVE_REMOVABLE_TYPE: u32 = 2;
const DRIVE_FIXED_TYPE: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum StorageMountId {
    Root,
    Home,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StorageMount {
    pub(super) id: StorageMountId,
    pub(super) label: String,
    pub(super) mount_point: String,
    pub(super) filesystem: String,
    pub(super) shared_home: bool,
    pub(super) total_bytes: u64,
    pub(super) used_bytes: u64,
    pub(super) available_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Storage {
    pub(super) status: Status,
    pub(super) mounts: Vec<StorageMount>,
    pub(super) issue: Option<DataIssue>,
}

impl Storage {
    pub(super) fn unavailable(code: IssueCode) -> Self {
        Self {
            status: Status::Unavailable,
            mounts: Vec::new(),
            issue: Some(DataIssue::new(Source::Storage, code)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProbedVolume {
    pub(super) volume_serial: u64,
    pub(super) mount_point: String,
    pub(super) filesystem: String,
    pub(super) total_bytes: u64,
    pub(super) used_bytes: u64,
    pub(super) available_bytes: u64,
}

pub(super) trait StorageProbe: Send + Sync {
    fn system_dir(&self) -> Result<PathBuf, IssueCode>;
    fn home_dir(&self) -> Option<PathBuf>;
    fn probe_volume(&self, path: &Path) -> Result<ProbedVolume, IssueCode>;

    fn read_storage(&self) -> Storage {
        read_storage_with(self.system_dir(), self.home_dir(), |path| {
            self.probe_volume(path)
        })
    }
}

#[derive(Default)]
pub(super) struct WindowsStorageProbe;

impl StorageProbe for WindowsStorageProbe {
    fn system_dir(&self) -> Result<PathBuf, IssueCode> {
        let mut buf = vec![0u16; 260];
        loop {
            // SAFETY: `buf` is valid writable UTF-16 storage passed to `GetSystemDirectoryW`.
            let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
            if len == 0 {
                return Err(IssueCode::SourceMissing);
            }
            if len < buf.len() {
                let text = String::from_utf16(&buf[..len]).map_err(|_| IssueCode::MalformedData)?;
                return Ok(PathBuf::from(text));
            }
            if len > 4096 {
                return Err(IssueCode::LimitReached);
            }
            buf.resize(len + 1, 0);
        }
    }

    fn home_dir(&self) -> Option<PathBuf> {
        let raw = std::env::var_os("USERPROFILE")?;
        if raw.is_empty() || raw.as_encoded_bytes().contains(&0) {
            return None;
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return None;
        }
        Some(path)
    }

    fn probe_volume(&self, path: &Path) -> Result<ProbedVolume, IssueCode> {
        probe_windows_volume(path)
    }
}

pub(super) fn read_storage_with(
    system_dir: Result<PathBuf, IssueCode>,
    home_dir: Option<PathBuf>,
    mut probe_volume: impl FnMut(&Path) -> Result<ProbedVolume, IssueCode>,
) -> Storage {
    let sys_path = match system_dir {
        Ok(path) => path,
        Err(code) => return Storage::unavailable(code),
    };
    let sys = match probe_volume(&sys_path) {
        Ok(volume) => volume,
        Err(code) => return Storage::unavailable(code),
    };

    let Some(home_path) = home_dir else {
        return Storage {
            status: Status::Ready,
            mounts: vec![mount_from_volume(
                StorageMountId::Root,
                "System",
                false,
                sys,
            )],
            issue: None,
        };
    };

    match probe_volume(&home_path) {
        Ok(home) if same_volume(&sys, &home) => Storage {
            status: Status::Ready,
            mounts: vec![mount_from_volume(
                StorageMountId::Root,
                "System & Home",
                true,
                sys,
            )],
            issue: None,
        },
        Ok(home) => Storage {
            status: Status::Ready,
            mounts: vec![
                mount_from_volume(StorageMountId::Root, "System", false, sys),
                mount_from_volume(StorageMountId::Home, "Home", false, home),
            ],
            issue: None,
        },
        Err(code) => Storage {
            status: Status::Ready,
            mounts: vec![mount_from_volume(
                StorageMountId::Root,
                "System",
                false,
                sys,
            )],
            issue: Some(DataIssue::new(Source::Storage, code)),
        },
    }
}

fn same_volume(left: &ProbedVolume, right: &ProbedVolume) -> bool {
    (left.volume_serial != 0 && left.volume_serial == right.volume_serial)
        || left.mount_point.eq_ignore_ascii_case(&right.mount_point)
}

fn mount_from_volume(
    id: StorageMountId,
    label: &str,
    shared_home: bool,
    volume: ProbedVolume,
) -> StorageMount {
    StorageMount {
        id,
        label: label.to_owned(),
        mount_point: volume.mount_point,
        filesystem: volume.filesystem,
        shared_home,
        total_bytes: volume.total_bytes,
        used_bytes: volume.used_bytes,
        available_bytes: volume.available_bytes,
    }
}

fn wide_null(value: &OsStr) -> Result<Vec<u16>, IssueCode> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(IssueCode::SourceMissing);
    }
    wide.push(0);
    Ok(wide)
}

fn map_win32_error(err: windows::core::Error) -> IssueCode {
    let code = err.code().0 as u32 & 0xFFFF;
    if code == ERROR_ACCESS_DENIED.0 {
        IssueCode::PermissionDenied
    } else if code == ERROR_FILE_NOT_FOUND.0
        || code == ERROR_PATH_NOT_FOUND.0
        || code == ERROR_INVALID_DRIVE.0
        || code == ERROR_NOT_READY.0
        || code == ERROR_DEV_NOT_EXIST.0
    {
        IssueCode::SourceMissing
    } else {
        IssueCode::ReadFailed
    }
}

fn is_unc_path_str(raw: &str) -> bool {
    raw.starts_with(r"\\") && !raw.starts_with(r"\\?\")
        || raw.len() >= 8 && raw[..8].eq_ignore_ascii_case(r"\\?\UNC\")
}

fn extract_drive_letter(path: &str) -> Option<char> {
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    let mut chars = stripped.chars();
    let letter = chars.next()?;
    if letter.is_ascii_alphabetic() && chars.next() == Some(':') {
        Some(letter.to_ascii_uppercase())
    } else {
        None
    }
}

fn check_not_subst_drive(drive: char) -> Result<(), IssueCode> {
    let device_name: Vec<u16> = format!("{drive}:\0").encode_utf16().collect();
    let mut target = vec![0u16; 512];
    // SAFETY: `device_name` is NUL-terminated UTF-16 and `target` is valid writable storage.
    let len = unsafe { QueryDosDeviceW(PCWSTR(device_name.as_ptr()), Some(&mut target)) } as usize;
    if len == 0 {
        return Err(IssueCode::SourceMissing);
    }
    let first_nul = target[..len].iter().position(|&c| c == 0).unwrap_or(len);
    let mapping = String::from_utf16_lossy(&target[..first_nul]);
    if mapping.starts_with(r"\??\") {
        return Err(IssueCode::UnsupportedFs);
    }
    Ok(())
}

fn normalize_mount_point(raw_volume_root: &str) -> Result<String, IssueCode> {
    if is_unc_path_str(raw_volume_root) {
        return Err(IssueCode::UnsupportedFs);
    }
    let stripped = raw_volume_root
        .strip_prefix(r"\\?\")
        .unwrap_or(raw_volume_root);
    let mut chars = stripped.chars();
    let Some(first) = chars.next() else {
        return Err(IssueCode::MalformedData);
    };
    let normalized = if first.is_ascii_alphabetic() && chars.as_str().starts_with(':') {
        format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
    } else {
        stripped.to_owned()
    };
    let clean = sanitize_label(&normalized);
    if clean.is_empty() {
        return Err(IssueCode::MalformedData);
    }
    Ok(clean)
}

fn normalize_filesystem_name(raw: &str) -> Result<String, IssueCode> {
    let clean = sanitize_label(raw);
    let lower = clean.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "smb" | "smb2" | "smb3" | "cifs" | "nfs" | "nfs4" | "webdav" | "mrxsmb"
    ) {
        return Err(IssueCode::UnsupportedFs);
    }
    if lower.is_empty() {
        Ok("other".to_owned())
    } else {
        Ok(lower)
    }
}

fn probe_windows_volume(path: &Path) -> Result<ProbedVolume, IssueCode> {
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(IssueCode::SourceMissing);
    }
    if let Some(raw) = path.to_str() {
        if is_unc_path_str(raw) {
            return Err(IssueCode::UnsupportedFs);
        }
        if let Some(drive) = extract_drive_letter(raw) {
            check_not_subst_drive(drive)?;
        }
    }

    let wide = wide_null(path.as_os_str())?;
    // SAFETY: `wide` is NUL-terminated UTF-16; opens existing directory metadata handle only.
    let raw_handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(map_win32_error)?;
    // SAFETY: `CreateFileW` succeeded and returned a valid kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw_handle.0) };

    let mut final_buf = vec![0u16; 512];
    let final_path = loop {
        // SAFETY: `handle` is open and `final_buf` is valid writable UTF-16 storage.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(handle.as_raw_handle()),
                &mut final_buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0),
            )
        } as usize;
        if len == 0 {
            return Err(IssueCode::ReadFailed);
        }
        if len < final_buf.len() {
            break String::from_utf16(&final_buf[..len]).map_err(|_| IssueCode::MalformedData)?;
        }
        if len > 4096 {
            return Err(IssueCode::LimitReached);
        }
        final_buf.resize(len + 1, 0);
    };

    if is_unc_path_str(&final_path) {
        return Err(IssueCode::UnsupportedFs);
    }
    if let Some(drive) = extract_drive_letter(&final_path) {
        check_not_subst_drive(drive)?;
    }

    let final_wide = wide_null(OsStr::new(&final_path))?;
    let mut vol_root_buf = vec![0u16; final_wide.len().max(260) + 1];
    // SAFETY: `final_wide` is NUL-terminated UTF-16 and `vol_root_buf` is writable storage.
    unsafe { GetVolumePathNameW(PCWSTR(final_wide.as_ptr()), &mut vol_root_buf) }
        .map_err(map_win32_error)?;
    let vol_end = vol_root_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(vol_root_buf.len());
    let vol_root_raw =
        String::from_utf16(&vol_root_buf[..vol_end]).map_err(|_| IssueCode::MalformedData)?;
    let mount_point = normalize_mount_point(&vol_root_raw)?;
    if let Some(drive) = extract_drive_letter(&mount_point) {
        check_not_subst_drive(drive)?;
    }

    let vol_root_wide = wide_null(OsStr::new(&vol_root_raw))?;
    // SAFETY: `vol_root_wide` is NUL-terminated UTF-16.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(vol_root_wide.as_ptr())) };
    match drive_type {
        DRIVE_FIXED_TYPE | DRIVE_REMOVABLE_TYPE => {}
        DRIVE_UNKNOWN_TYPE | DRIVE_NO_ROOT_DIR_TYPE => return Err(IssueCode::SourceMissing),
        _ => return Err(IssueCode::UnsupportedFs),
    }

    let mut serial_32: u32 = 0;
    let mut fs_name_buf = [0u16; 64];
    // SAFETY: `handle` is open and all output pointers/slices are valid writable memory.
    unsafe {
        GetVolumeInformationByHandleW(
            HANDLE(handle.as_raw_handle()),
            None,
            Some(&mut serial_32),
            None,
            None,
            Some(&mut fs_name_buf),
        )
    }
    .map_err(map_win32_error)?;
    let fs_end = fs_name_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name_buf.len());
    let fs_raw = String::from_utf16_lossy(&fs_name_buf[..fs_end]);
    let filesystem = normalize_filesystem_name(&fs_raw)?;

    let mut file_id = FILE_ID_INFO::default();
    // SAFETY: `handle` is open and `file_id` matches `size_of::<FILE_ID_INFO>()`.
    let volume_serial = if unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&raw mut file_id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .is_ok()
        && file_id.VolumeSerialNumber != 0
    {
        file_id.VolumeSerialNumber
    } else {
        u64::from(serial_32)
    };

    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: `vol_root_wide` is NUL-terminated UTF-16 and output pointers are valid writable u64s.
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(vol_root_wide.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
    }
    .map_err(map_win32_error)?;

    if total_bytes == 0 || total_bytes > MAX_SAFE_INTEGER {
        return Err(IssueCode::MalformedData);
    }
    let total_free = total_free.min(total_bytes);
    let available_bytes = free_avail.min(total_bytes);
    let used_bytes = total_bytes.saturating_sub(total_free);
    if available_bytes > MAX_SAFE_INTEGER || used_bytes > MAX_SAFE_INTEGER {
        return Err(IssueCode::MalformedData);
    }

    Ok(ProbedVolume {
        volume_serial,
        mount_point,
        filesystem,
        total_bytes,
        used_bytes,
        available_bytes,
    })
}
