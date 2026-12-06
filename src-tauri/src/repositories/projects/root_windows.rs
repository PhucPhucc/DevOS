use std::{
    ffi::OsStr,
    fmt::Write as _,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
};

use windows::{
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND,
            ERROR_INVALID_NAME, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, HANDLE,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_ID_INFO, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FileIdInfo,
            GETFINALPATHNAMEBYHANDLE_FLAGS, GetDriveTypeW, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW,
            GetVolumeInformationByHandleW, OPEN_EXISTING, QueryDosDeviceW, VOLUME_NAME_DOS,
        },
        System::Threading::GetCurrentProcess,
    },
    core::PCWSTR,
};

use super::{Manifest, ProjectError, RootState};

const DRIVE_REMOVABLE_TYPE: u32 = 2;
const DRIVE_FIXED_TYPE: u32 = 3;

const RESERVED_DOS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Clone, Default)]
pub(crate) enum Probe {
    #[default]
    Windows,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RootIdentity {
    pub device: String,
    pub inode: String,
    pub birth_time: Option<String>,
    pub root_identity: String,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ParsedWindowsIdentity<'a> {
    pub scheme: &'a str,
    pub vol_hex: &'a str,
    pub id_hex: &'a str,
    pub birth_time: Option<&'a str>,
}

pub(super) struct VerifiedRoot {
    handle: OwnedHandle,
    pub identity: RootIdentity,
    canonical_path: String,
}

fn wide_null(value: &OsStr) -> Result<Vec<u16>, ProjectError> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(ProjectError::UnsupportedPath);
    }
    wide.push(0);
    Ok(wide)
}

pub(crate) fn is_reserved_dos_name(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment);
    RESERVED_DOS_NAMES
        .iter()
        .any(|reserved| base.eq_ignore_ascii_case(reserved))
}

fn validate_windows_components(path: &Path) -> Result<(char, Vec<String>), ProjectError> {
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(ProjectError::UnsupportedPath);
    }
    let raw = path.to_str().ok_or(ProjectError::UnsupportedPath)?;
    if raw.starts_with(r"\\") {
        // Reject UNC (\\server\share), device (\\.\), and verbatim (\\?\) paths.
        return Err(ProjectError::UnsupportedPath);
    }

    let mut components = path.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) => (letter as char).to_ascii_uppercase(),
            _ => return Err(ProjectError::UnsupportedPath),
        },
        _ => return Err(ProjectError::UnsupportedPath),
    };
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(ProjectError::UnsupportedPath);
    }

    let mut segments = Vec::new();
    for component in components {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => {
                let text = name.to_str().ok_or(ProjectError::UnsupportedPath)?;
                if text.is_empty()
                    || text.ends_with('.')
                    || text.ends_with(' ')
                    || text.contains(':')
                    || is_reserved_dos_name(text)
                {
                    return Err(ProjectError::UnsupportedPath);
                }
                segments.push(text.to_owned());
            }
            _ => return Err(ProjectError::UnsupportedPath),
        }
    }

    if segments.is_empty() {
        // Drive root (e.g. C:\) cannot be registered.
        return Err(ProjectError::UnsupportedPath);
    }
    Ok((drive, segments))
}

pub(crate) fn verify_local_drive(drive: char) -> Result<(), ProjectError> {
    let root_wide: Vec<u16> = format!("{drive}:\\\0").encode_utf16().collect();
    // SAFETY: `root_wide` is NUL-terminated UTF-16 drive root.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
    if drive_type != DRIVE_FIXED_TYPE && drive_type != DRIVE_REMOVABLE_TYPE {
        return Err(ProjectError::UnsupportedPath);
    }

    let device_name: Vec<u16> = format!("{drive}:\0").encode_utf16().collect();
    let mut target = vec![0u16; 512];
    // SAFETY: `device_name` is NUL-terminated UTF-16 and `target` is valid writable storage.
    let len = unsafe { QueryDosDeviceW(PCWSTR(device_name.as_ptr()), Some(&mut target)) } as usize;
    if len == 0 {
        return Err(ProjectError::UnsupportedPath);
    }
    let first_nul = target[..len].iter().position(|&c| c == 0).unwrap_or(len);
    let mapping = String::from_utf16_lossy(&target[..first_nul]);
    if mapping.starts_with(r"\??\") {
        // Reject SUBST virtual drives mapped onto subdirectories.
        return Err(ProjectError::UnsupportedPath);
    }
    Ok(())
}

fn map_open_error(err: windows::core::Error) -> ProjectError {
    let code = err.code().0 as u32 & 0xFFFF;
    if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
        ProjectError::Root(RootState::Missing)
    } else if code == ERROR_ACCESS_DENIED.0 || code == ERROR_SHARING_VIOLATION.0 {
        ProjectError::Root(RootState::Denied)
    } else if code == ERROR_INVALID_NAME.0 {
        ProjectError::UnsupportedPath
    } else {
        ProjectError::Filesystem
    }
}

fn open_dir_no_reparse(path: &Path) -> Result<OwnedHandle, ProjectError> {
    let wide = wide_null(path.as_os_str())?;
    // SAFETY: `wide` is NUL-terminated UTF-16 and all flags are valid Win32 constants.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(map_open_error)?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let info = file_info(&handle)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
    {
        return Err(ProjectError::Root(RootState::Changed));
    }
    Ok(handle)
}

fn file_info(handle: &OwnedHandle) -> Result<BY_HANDLE_FILE_INFORMATION, ProjectError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` is valid writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }
        .map_err(map_open_error)?;
    Ok(info)
}

fn final_dos_path(handle: &OwnedHandle) -> Result<String, ProjectError> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `handle` is open and `buf` is valid writable UTF-16 storage.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(handle.as_raw_handle()),
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0),
            )
        };
        if len == 0 {
            return Err(ProjectError::Filesystem);
        }
        let len = len as usize;
        if len < buf.len() {
            let full =
                String::from_utf16(&buf[..len]).map_err(|_| ProjectError::UnsupportedPath)?;
            if full.starts_with(r"\\?\UNC\") {
                return Err(ProjectError::UnsupportedPath);
            }
            let stripped = full
                .strip_prefix(r"\\?\")
                .ok_or(ProjectError::UnsupportedPath)?;
            let mut chars = stripped.chars();
            let drive = chars.next().ok_or(ProjectError::UnsupportedPath)?;
            if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
                return Err(ProjectError::UnsupportedPath);
            }
            let normalized = format!("{}:{}", drive.to_ascii_uppercase(), chars.as_str());
            return Ok(normalized);
        }
        buf.resize(len + 1, 0);
    }
}

fn verify_walk_and_open(path: &Path) -> Result<(OwnedHandle, String), ProjectError> {
    let (drive, segments) = validate_windows_components(path)?;
    verify_local_drive(drive)?;

    let mut current = PathBuf::from(format!("{drive}:\\"));
    let mut leaf_handle = None;
    for (idx, segment) in segments.iter().enumerate() {
        current.push(segment);
        let handle = open_dir_no_reparse(&current)?;
        if idx + 1 == segments.len() {
            leaf_handle = Some(handle);
        }
    }

    let handle = leaf_handle.ok_or(ProjectError::UnsupportedPath)?;
    let canonical = final_dos_path(&handle)?;
    // Verify canonical path is still a non-root local drive path and matches expected walk depth
    // without crossing a symlink/junction/SUBST boundary.
    let (canon_drive, canon_segments) = validate_windows_components(Path::new(&canonical))?;
    if canon_drive != drive || canon_segments.len() != segments.len() {
        return Err(ProjectError::Root(RootState::Changed));
    }
    Ok((handle, canonical))
}

pub(super) fn selected_path(path: &Path) -> Result<String, ProjectError> {
    let (_handle, canonical) = verify_walk_and_open(path)?;
    Ok(canonical)
}

pub(super) fn parse_windows_fs_v1(raw: &str) -> Option<ParsedWindowsIdentity<'_>> {
    let (scheme, rest) = if let Some(rest) = raw.strip_prefix("ntfs:v1:vol=") {
        ("ntfs", rest)
    } else {
        let rest = raw.strip_prefix("refs:v1:vol=")?;
        ("refs", rest)
    };
    let (vol_hex, rest) = rest.split_once(":id=")?;
    if vol_hex.len() != 16
        || !vol_hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let (id_hex, btime_str) = rest.split_once(":btime=")?;
    if id_hex.len() != 32
        || !id_hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let birth_time = if btime_str == "none" {
        None
    } else {
        if btime_str.is_empty() || !btime_str.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        btime_str.parse::<u64>().ok()?;
        Some(btime_str)
    };
    Some(ParsedWindowsIdentity {
        scheme,
        vol_hex,
        id_hex,
        birth_time,
    })
}

fn read_filesystem_scheme(handle: &OwnedHandle) -> Result<&'static str, ProjectError> {
    let mut fs_name = [0u16; 64];
    // SAFETY: `handle` is open and `fs_name` is writable UTF-16 storage.
    unsafe {
        GetVolumeInformationByHandleW(
            HANDLE(handle.as_raw_handle()),
            None,
            None,
            None,
            None,
            Some(&mut fs_name),
        )
    }
    .map_err(|_| ProjectError::Root(RootState::Unavailable))?;
    let end = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    let name = String::from_utf16_lossy(&fs_name[..end]);
    if name.eq_ignore_ascii_case("NTFS") {
        Ok("ntfs")
    } else if name.eq_ignore_ascii_case("ReFS") {
        Ok("refs")
    } else {
        Err(ProjectError::Root(RootState::Unavailable))
    }
}

fn read_file_id_info(handle: &OwnedHandle) -> Result<(u64, [u8; 16]), ProjectError> {
    let mut id_info = FILE_ID_INFO::default();
    // SAFETY: `handle` is open and `id_info` is valid writable storage sized for `FileIdInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&mut id_info as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|_| ProjectError::Root(RootState::Unavailable))?;
    Ok((id_info.VolumeSerialNumber, id_info.FileId.Identifier))
}

fn format_hex_16(bytes: &[u8; 16]) -> String {
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

impl VerifiedRoot {
    pub(super) fn into_handle(self) -> OwnedHandle {
        self.handle
    }

    pub(super) fn open_with_probe(path: &str, _probe: &Probe) -> Result<Self, ProjectError> {
        let (handle, canonical) = verify_walk_and_open(Path::new(path))?;
        if !canonical.eq_ignore_ascii_case(path) {
            return Err(ProjectError::Root(RootState::Changed));
        }

        let scheme = read_filesystem_scheme(&handle)?;
        let (vol_serial, file_id_bytes) = read_file_id_info(&handle)?;
        let info = file_info(&handle)?;
        let creation_ticks = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime);
        let birth_time = (creation_ticks != 0).then(|| creation_ticks.to_string());

        let vol_hex = format!("{vol_serial:016x}");
        let id_hex = format_hex_16(&file_id_bytes);
        let btime_token = birth_time.as_deref().unwrap_or("none");
        let root_identity = format!("{scheme}:v1:vol={vol_hex}:id={id_hex}:btime={btime_token}");

        let identity = RootIdentity {
            device: vol_hex,
            inode: id_hex,
            birth_time,
            root_identity,
        };
        Ok(Self {
            handle,
            identity,
            canonical_path: canonical,
        })
    }

    pub(super) fn manifests(&self) -> Option<Vec<Manifest>> {
        let root_path = Path::new(&self.canonical_path);
        let mut found = Vec::new();
        for (manifest, name) in [
            (Manifest::Cargo, "Cargo.toml"),
            (Manifest::Package, "package.json"),
            (Manifest::Pyproject, "pyproject.toml"),
            (Manifest::Go, "go.mod"),
        ] {
            let candidate = root_path.join(name);
            let Ok(wide) = wide_null(candidate.as_os_str()) else {
                return None;
            };
            // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_BACKUP_SEMANTICS` allows opening
            // directories/junctions to inspect attributes instead of failing with ERROR_ACCESS_DENIED,
            // while `FILE_FLAG_OPEN_REPARSE_POINT` prevents following symlinks or junctions.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            };
            match opened {
                Ok(raw) => {
                    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
                    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
                    let Ok(info) = file_info(&handle) else {
                        return None;
                    };
                    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
                        && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
                    {
                        found.push(manifest);
                    }
                }
                Err(err) => {
                    let code = err.code().0 as u32 & 0xFFFF;
                    if code != ERROR_FILE_NOT_FOUND.0 && code != ERROR_PATH_NOT_FOUND.0 {
                        return None;
                    }
                }
            }
        }
        Some(found)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SubdirOpenError {
    Unavailable,
    PermissionDenied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ManifestFileError {
    Missing,
    SymlinkRejected,
    NotRegularFile,
    PermissionDenied,
    Unreadable,
}

fn duplicate_non_inheritable(handle: &OwnedHandle) -> Option<OwnedHandle> {
    let mut dup = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle and `handle` is open.
    unsafe {
        let current = GetCurrentProcess();
        DuplicateHandle(
            current,
            HANDLE(handle.as_raw_handle()),
            current,
            &mut dup,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .ok()?;
        if dup.is_invalid() {
            return None;
        }
        Some(OwnedHandle::from_raw_handle(dup.0))
    }
}

fn map_subdir_open_error(err: &windows::core::Error) -> SubdirOpenError {
    let code = err.code().0 as u32 & 0xFFFF;
    if code == ERROR_ACCESS_DENIED.0 || code == ERROR_SHARING_VIOLATION.0 {
        SubdirOpenError::PermissionDenied
    } else {
        SubdirOpenError::Unavailable
    }
}

fn map_manifest_open_error(err: &windows::core::Error) -> ManifestFileError {
    let code = err.code().0 as u32 & 0xFFFF;
    if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
        ManifestFileError::Missing
    } else if code == ERROR_ACCESS_DENIED.0 || code == ERROR_SHARING_VIOLATION.0 {
        ManifestFileError::PermissionDenied
    } else {
        ManifestFileError::Unreadable
    }
}

pub(crate) fn verify_and_open_subdir_beneath_root(
    root_handle: &OwnedHandle,
    project_canonical_path: &str,
    relative_cwd: &str,
) -> Result<(OwnedHandle, String), SubdirOpenError> {
    let root_info = file_info(root_handle).map_err(|_| SubdirOpenError::Unavailable)?;
    if (root_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        || (root_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return Err(SubdirOpenError::Unavailable);
    }
    let root_final = final_dos_path(root_handle).map_err(|_| SubdirOpenError::Unavailable)?;
    if !root_final.eq_ignore_ascii_case(project_canonical_path) {
        return Err(SubdirOpenError::Unavailable);
    }
    let (root_vol_serial, _) =
        read_file_id_info(root_handle).map_err(|_| SubdirOpenError::Unavailable)?;
    let (root_drive, root_segments) = validate_windows_components(Path::new(&root_final))
        .map_err(|_| SubdirOpenError::Unavailable)?;
    verify_local_drive(root_drive).map_err(|_| SubdirOpenError::Unavailable)?;

    if relative_cwd.is_empty() {
        let dup = duplicate_non_inheritable(root_handle).ok_or(SubdirOpenError::Unavailable)?;
        return Ok((dup, project_canonical_path.to_owned()));
    }

    let mut rel_segments = Vec::new();
    for segment in relative_cwd.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('\\')
            || segment.contains(':')
            || segment.contains('\0')
            || segment.ends_with('.')
            || segment.ends_with(' ')
            || is_reserved_dos_name(segment)
        {
            return Err(SubdirOpenError::Unavailable);
        }
        rel_segments.push(segment);
    }
    if rel_segments.is_empty() {
        return Err(SubdirOpenError::Unavailable);
    }

    let mut current = PathBuf::from(&root_final);
    let mut leaf_handle = None;
    for (idx, segment) in rel_segments.iter().enumerate() {
        current.push(segment);
        let wide = wide_null(current.as_os_str()).map_err(|_| SubdirOpenError::Unavailable)?;
        // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` blocks traversal
        // across symlinks and NTFS junctions.
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|err| map_subdir_open_error(&err))?;
        // SAFETY: `CreateFileW` returned a valid owned kernel handle.
        let step_handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let info = file_info(&step_handle).map_err(|_| SubdirOpenError::Unavailable)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        {
            return Err(SubdirOpenError::Unavailable);
        }
        let (step_vol_serial, _) =
            read_file_id_info(&step_handle).map_err(|_| SubdirOpenError::Unavailable)?;
        if step_vol_serial != root_vol_serial {
            return Err(SubdirOpenError::Unavailable);
        }
        if idx + 1 == rel_segments.len() {
            leaf_handle = Some(step_handle);
        }
    }

    let leaf_handle = leaf_handle.ok_or(SubdirOpenError::Unavailable)?;
    let leaf_final = final_dos_path(&leaf_handle).map_err(|_| SubdirOpenError::Unavailable)?;
    let (leaf_drive, leaf_segments) = validate_windows_components(Path::new(&leaf_final))
        .map_err(|_| SubdirOpenError::Unavailable)?;
    if leaf_drive != root_drive || leaf_segments.len() != root_segments.len() + rel_segments.len() {
        return Err(SubdirOpenError::Unavailable);
    }

    let joined_cwd = format!(
        "{}\\{}",
        project_canonical_path.trim_end_matches('\\'),
        rel_segments.join("\\")
    );
    if !leaf_final.eq_ignore_ascii_case(&joined_cwd) {
        return Err(SubdirOpenError::Unavailable);
    }
    Ok((leaf_handle, joined_cwd))
}

fn validate_single_filename(filename: &str) -> bool {
    !filename.is_empty()
        && filename != "."
        && filename != ".."
        && !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains(':')
        && !filename.contains('\0')
        && !filename.ends_with('.')
        && !filename.ends_with(' ')
        && !is_reserved_dos_name(filename)
}

pub(crate) fn probe_regular_file_beneath_root(
    root_handle: &OwnedHandle,
    filename: &str,
) -> Result<OwnedHandle, ManifestFileError> {
    if !validate_single_filename(filename) {
        return Err(ManifestFileError::Unreadable);
    }
    let root_info = file_info(root_handle).map_err(|_| ManifestFileError::Unreadable)?;
    if (root_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        || (root_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return Err(ManifestFileError::SymlinkRejected);
    }
    let root_final = final_dos_path(root_handle).map_err(|_| ManifestFileError::Unreadable)?;
    let (root_vol_serial, _) =
        read_file_id_info(root_handle).map_err(|_| ManifestFileError::Unreadable)?;

    let candidate = Path::new(&root_final).join(filename);
    let wide = wide_null(candidate.as_os_str()).map_err(|_| ManifestFileError::Unreadable)?;
    // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`
    // opens files, directories, symlinks, and junctions without following reparse points so attributes
    // can be classified accurately.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|err| map_manifest_open_error(&err))?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let probe_handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let info = file_info(&probe_handle).map_err(|_| ManifestFileError::Unreadable)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(ManifestFileError::SymlinkRejected);
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(ManifestFileError::NotRegularFile);
    }
    // SAFETY: `probe_handle` is open; `GetFileType` queries handle class without side effects.
    if unsafe { GetFileType(HANDLE(probe_handle.as_raw_handle())) } != FILE_TYPE_DISK {
        return Err(ManifestFileError::NotRegularFile);
    }
    if info.nNumberOfLinks != 1 {
        return Err(ManifestFileError::SymlinkRejected);
    }
    let (file_vol_serial, _) =
        read_file_id_info(&probe_handle).map_err(|_| ManifestFileError::Unreadable)?;
    if file_vol_serial != root_vol_serial {
        return Err(ManifestFileError::SymlinkRejected);
    }
    let file_final = final_dos_path(&probe_handle).map_err(|_| ManifestFileError::Unreadable)?;
    let expected = format!("{}\\{}", root_final.trim_end_matches('\\'), filename);
    if !file_final.eq_ignore_ascii_case(&expected) {
        return Err(ManifestFileError::SymlinkRejected);
    }
    Ok(probe_handle)
}

pub(crate) fn open_regular_file_for_read_beneath_root(
    root_handle: &OwnedHandle,
    filename: &str,
) -> Result<(OwnedHandle, u64), ManifestFileError> {
    let probe_handle = probe_regular_file_beneath_root(root_handle, filename)?;
    let (probe_vol, probe_id) =
        read_file_id_info(&probe_handle).map_err(|_| ManifestFileError::Unreadable)?;
    let root_final = final_dos_path(root_handle).map_err(|_| ManifestFileError::Unreadable)?;
    let candidate = Path::new(&root_final).join(filename);
    let wide = wide_null(candidate.as_os_str()).map_err(|_| ManifestFileError::Unreadable)?;
    // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` prevents following
    // reparse points on the read handle, and we re-verify `(VolumeSerialNumber, FileId)` below.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|err| map_manifest_open_error(&err))?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let read_handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let info = file_info(&read_handle).map_err(|_| ManifestFileError::Unreadable)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(ManifestFileError::SymlinkRejected);
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(ManifestFileError::NotRegularFile);
    }
    // SAFETY: `read_handle` is open.
    if unsafe { GetFileType(HANDLE(read_handle.as_raw_handle())) } != FILE_TYPE_DISK {
        return Err(ManifestFileError::NotRegularFile);
    }
    if info.nNumberOfLinks != 1 {
        return Err(ManifestFileError::SymlinkRejected);
    }
    let (read_vol, read_id) =
        read_file_id_info(&read_handle).map_err(|_| ManifestFileError::Unreadable)?;
    if read_vol != probe_vol || read_id != probe_id {
        return Err(ManifestFileError::SymlinkRejected);
    }
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    Ok((read_handle, size))
}

pub(crate) fn read_handle_identity_fingerprint(
    handle: &OwnedHandle,
) -> Option<(u64, String, u64, u64, u64)> {
    let info = file_info(handle).ok()?;
    let (vol_serial, file_id_bytes) = read_file_id_info(handle).ok()?;
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    let creation_ticks = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    let last_write_ticks = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
        | u64::from(info.ftLastWriteTime.dwLowDateTime);
    Some((
        vol_serial,
        format_hex_16(&file_id_bytes),
        size,
        creation_ticks,
        last_write_ticks,
    ))
}
