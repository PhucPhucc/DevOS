use std::{
    ffi::OsStr,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};

use windows::{
    Win32::{
        Foundation::{
            ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
        },
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
            CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
            GetLengthSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, TOKEN_QUERY, TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE, WinAuthenticatedUserSid,
            WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinLocalSystemSid, WinWorldSid,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_TYPE_DISK, FILE_WRITE_DATA, GETFINALPATHNAMEBYHANDLE_FLAGS,
            GetFileInformationByHandle, GetFileType, GetFinalPathNameByHandleW, OPEN_EXISTING,
            READ_CONTROL, VOLUME_NAME_DOS, WRITE_DAC, WRITE_OWNER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
    core::{PCWSTR, w},
};

use crate::repositories::projects::verify_local_drive;

const ACCESS_ALLOWED_ACE_TYPE_BYTE: u8 = 0;
const INHERIT_ONLY_ACE_BYTE: u8 = 0x08;
const DELETE_ACCESS_MASK: u32 = 0x0001_0000;
const BROAD_WRITE_MASK: u32 = FILE_WRITE_DATA.0
    | FILE_APPEND_DATA.0
    | WRITE_DAC.0
    | WRITE_OWNER.0
    | GENERIC_WRITE.0
    | GENERIC_ALL.0
    | DELETE_ACCESS_MASK;

struct TrustSids {
    user: Vec<u8>,
    system: Vec<u8>,
    admins: Vec<u8>,
    trusted_installer: Option<Vec<u8>>,
    world: Vec<u8>,
    builtin_users: Vec<u8>,
    authenticated_users: Vec<u8>,
}

impl TrustSids {
    fn current() -> Option<Self> {
        Some(Self {
            user: current_user_sid_bytes()?,
            system: well_known_sid_bytes(WinLocalSystemSid)?,
            admins: well_known_sid_bytes(WinBuiltinAdministratorsSid)?,
            trusted_installer: string_sid_bytes(w!(
                "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
            )),
            world: well_known_sid_bytes(WinWorldSid)?,
            builtin_users: well_known_sid_bytes(WinBuiltinUsersSid)?,
            authenticated_users: well_known_sid_bytes(WinAuthenticatedUserSid)?,
        })
    }

    fn psid(buf: &[u8]) -> PSID {
        PSID(buf.as_ptr() as *mut _)
    }

    fn is_trusted_owner(&self, owner: PSID) -> bool {
        if owner.0.is_null() {
            return false;
        }
        // SAFETY: All SID buffers hold valid self-contained Windows SIDs for the lifetime of `self`.
        unsafe {
            EqualSid(owner, Self::psid(&self.user)).is_ok()
                || EqualSid(owner, Self::psid(&self.system)).is_ok()
                || EqualSid(owner, Self::psid(&self.admins)).is_ok()
                || self
                    .trusted_installer
                    .as_deref()
                    .is_some_and(|ti| EqualSid(owner, Self::psid(ti)).is_ok())
        }
    }

    fn is_broad_non_admin_principal(&self, sid: PSID) -> bool {
        if sid.0.is_null() {
            return false;
        }
        // SAFETY: All SID buffers hold valid self-contained Windows SIDs.
        unsafe {
            EqualSid(sid, Self::psid(&self.world)).is_ok()
                || EqualSid(sid, Self::psid(&self.builtin_users)).is_ok()
                || EqualSid(sid, Self::psid(&self.authenticated_users)).is_ok()
        }
    }
}

fn current_user_sid_bytes() -> Option<Vec<u8>> {
    // SAFETY: Standard Win32 process token query against current process pseudo-handle.
    unsafe {
        let mut raw_token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).ok()?;
        let token = OwnedHandle::from_raw_handle(raw_token.0);
        let mut needed = 0u32;
        let _ = GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            None,
            0,
            &mut needed,
        );
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .ok()?;
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let sid = token_user.User.Sid;
        if sid.0.is_null() {
            return None;
        }
        let sid_len = GetLengthSid(sid) as usize;
        Some(std::slice::from_raw_parts(sid.0 as *const u8, sid_len).to_vec())
    }
}

fn well_known_sid_bytes(kind: WELL_KNOWN_SID_TYPE) -> Option<Vec<u8>> {
    let mut size = 68u32;
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` is valid writable storage of length `size`.
    unsafe {
        if let Err(err) =
            CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size)
        {
            if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                buf.resize(size as usize, 0);
                CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size)
                    .ok()?;
            } else {
                return None;
            }
        }
    }
    buf.truncate(size as usize);
    Some(buf)
}

fn string_sid_bytes(sid_str: PCWSTR) -> Option<Vec<u8>> {
    let mut sid = PSID::default();
    // SAFETY: `sid_str` is a valid NUL-terminated UTF-16 SID string; `sid` is always freed via `LocalFree`.
    unsafe {
        ConvertStringSidToSidW(sid_str, &mut sid).ok()?;
        if sid.0.is_null() {
            return None;
        }
        let sid_len = GetLengthSid(sid) as usize;
        let out = std::slice::from_raw_parts(sid.0 as *const u8, sid_len).to_vec();
        let _ = LocalFree(Some(HLOCAL(sid.0)));
        Some(out)
    }
}

fn wide_null(value: &OsStr) -> Option<Vec<u16>> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    Some(wide)
}

pub(super) fn local_disk_drive(path: &Path) -> Option<char> {
    if !path.is_absolute() {
        return None;
    }
    let raw = path.to_str()?;
    if raw.starts_with(r"\\") {
        return None;
    }
    let mut components = path.components();
    let drive = match components.next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) => (letter as char).to_ascii_uppercase(),
            _ => return None,
        },
        _ => return None,
    };
    if !matches!(components.next(), Some(Component::RootDir)) {
        return None;
    }
    verify_local_drive(drive).ok()?;
    Some(drive)
}

pub(super) fn final_local_dos_path(handle: &OwnedHandle) -> Option<String> {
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
            return None;
        }
        let len = len as usize;
        if len < buf.len() {
            let full = String::from_utf16(&buf[..len]).ok()?;
            if full.starts_with(r"\\?\UNC\") {
                return None;
            }
            let stripped = full.strip_prefix(r"\\?\")?;
            let mut chars = stripped.chars();
            let drive = chars.next()?;
            if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
                return None;
            }
            let upper = drive.to_ascii_uppercase();
            verify_local_drive(upper).ok()?;
            return Some(format!("{upper}:{}", chars.as_str()));
        }
        buf.resize(len + 1, 0);
    }
}

pub(super) fn verify_handle_trusted_owner_and_dacl(handle: &OwnedHandle) -> bool {
    let Some(sids) = TrustSids::current() else {
        return false;
    };
    let mut owner_psid = PSID::default();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `handle` is open with `READ_CONTROL`; `sd` is always freed via `LocalFree`.
    let status = unsafe {
        GetSecurityInfo(
            HANDLE(handle.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner_psid),
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    };
    if status.0 != 0 || sd.0.is_null() {
        return false;
    }

    let ok = (|| -> bool {
        if !sids.is_trusted_owner(owner_psid) {
            return false;
        }
        if dacl.is_null() {
            // A NULL DACL grants Everyone unrestricted access.
            return false;
        }
        let mut acl_info = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` is non-null and owned by `sd`.
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut acl_info as *mut ACL_SIZE_INFORMATION).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        }
        .is_err()
        {
            return false;
        }
        for index in 0..acl_info.AceCount {
            let mut ace_ptr = ptr::null_mut();
            // SAFETY: `index < acl_info.AceCount`.
            if unsafe { GetAce(dacl, index, &mut ace_ptr) }.is_err() {
                return false;
            }
            // SAFETY: Every ACE starts with `ACE_HEADER`.
            let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
            if header.AceType == ACCESS_ALLOWED_ACE_TYPE_BYTE
                && (header.AceFlags & INHERIT_ONLY_ACE_BYTE) == 0
            {
                // SAFETY: `ACCESS_ALLOWED_ACE` layout matches `ACCESS_ALLOWED_ACE_TYPE`.
                let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
                let ace_sid = PSID(ptr::addr_of!(ace.SidStart) as *mut _);
                if sids.is_broad_non_admin_principal(ace_sid) && (ace.Mask & BROAD_WRITE_MASK) != 0
                {
                    return false;
                }
            }
        }
        true
    })();

    // SAFETY: `sd` was allocated by `GetSecurityInfo` and must be freed via `LocalFree`.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    ok
}

pub(super) fn validate_trusted_windows_dir(candidate: &Path) -> Option<PathBuf> {
    local_disk_drive(candidate)?;
    let wide = wide_null(candidate.as_os_str())?;
    // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` prevents following
    // symlinks or NTFS junctions.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .ok()?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` is valid writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }.ok()?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return None;
    }
    if !verify_handle_trusted_owner_and_dacl(&handle) {
        return None;
    }
    let canonical = final_local_dos_path(&handle)?;
    Some(PathBuf::from(canonical))
}

pub(super) fn open_trusted_windows_regular_file(
    candidate: &Path,
    require_non_empty: bool,
) -> Option<(OwnedHandle, String)> {
    local_disk_drive(candidate)?;
    let wide = wide_null(candidate.as_os_str())?;
    // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` rejects symlinks
    // and WindowsApps `IO_REPARSE_TAG_APPEXECLINK` stubs.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .ok()?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` is valid writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }.ok()?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return None;
    }
    // SAFETY: `handle` is open.
    if unsafe { GetFileType(HANDLE(handle.as_raw_handle())) } != FILE_TYPE_DISK {
        return None;
    }
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if require_non_empty && size == 0 {
        return None;
    }
    if !verify_handle_trusted_owner_and_dacl(&handle) {
        return None;
    }
    let canonical = final_local_dos_path(&handle)?;
    Some((handle, canonical))
}
