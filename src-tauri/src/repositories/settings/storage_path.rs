#[cfg(target_os = "linux")]
mod imp {
    use std::{
        fs,
        io::{self, ErrorKind},
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
    };

    use rustix::{
        fs::{Mode, OFlags, open},
        process::geteuid,
    };

    pub(crate) fn prepare_database(app_data_dir: &Path) -> io::Result<PathBuf> {
        let storage_dir = ensure_storage_dir(app_data_dir)?;

        for sidecar in [
            "settings.sqlite3-journal",
            "settings.sqlite3-wal",
            "settings.sqlite3-shm",
        ] {
            let path = storage_dir.join(sidecar);
            match fs::symlink_metadata(&path) {
                Ok(metadata) => validate_file(&metadata)?,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        let database = storage_dir.join("settings.sqlite3");
        match open(
            &database,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(file) => drop(file),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        validate_file(&fs::symlink_metadata(&database)?)?;

        Ok(database)
    }

    pub fn ensure_storage_dir(app_data_dir: &Path) -> io::Result<PathBuf> {
        let parent = app_data_dir
            .parent()
            .filter(|_| app_data_dir.is_absolute())
            .ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidInput, "invalid app-local data path")
            })?;
        fs::create_dir_all(parent)?;
        ensure_directory(app_data_dir, false)?;

        let storage_dir = app_data_dir.join("storage");
        ensure_directory(&storage_dir, true)?;
        Ok(storage_dir)
    }

    fn ensure_directory(path: &Path, private: bool) -> io::Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }

        let metadata = fs::symlink_metadata(path)?;
        let mode = metadata.permissions().mode() & 0o777;
        if !metadata.is_dir()
            || metadata.uid() != geteuid().as_raw()
            || mode & 0o700 != 0o700
            || mode & 0o022 != 0
            || (private && mode != 0o700)
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unsafe permissions or type for an app storage directory",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_file(metadata: &fs::Metadata) -> io::Result<()> {
        if !metadata.is_file()
            || metadata.uid() != geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.permissions().mode() & 0o777 != 0o600
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unsafe permissions or type for a settings database file",
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        ffi::OsStr,
        fs,
        io::{self, ErrorKind},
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
                ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
                ERROR_INSUFFICIENT_BUFFER, ERROR_PATH_NOT_FOUND, GENERIC_ALL, GENERIC_READ,
                GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
            },
            Security::{
                ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
                AclSizeInformation,
                Authorization::{
                    EXPLICIT_ACCESS_W, GetSecurityInfo, SE_FILE_OBJECT, SET_ACCESS,
                    SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
                    TRUSTEE_W,
                },
                CONTAINER_INHERIT_ACE, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid,
                GetAce, GetAclInformation, GetSecurityDescriptorControl, GetTokenInformation,
                NO_INHERITANCE, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION,
                PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser,
                WinBuiltinAdministratorsSid, WinLocalSystemSid,
            },
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ALL_ACCESS,
                FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
                FILE_GENERIC_WRITE, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
                GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle,
                GetFinalPathNameByHandleW, OPEN_EXISTING, READ_CONTROL, VOLUME_NAME_DOS, WRITE_DAC,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
        core::PCWSTR,
    };

    const ACCESS_ALLOWED_ACE_TYPE_BYTE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE_BYTE: u8 = 1;
    const REQUIRED_RW_MASK: u32 = FILE_READ_DATA.0 | FILE_WRITE_DATA.0;

    fn wide_null(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = OsStr::new(path).encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "path contains embedded NUL",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    fn validate_local_disk_path(path: &Path) -> io::Result<()> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid app-local data path",
            ));
        }
        let mut components = path.components();
        match components.next() {
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => {}
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "app-local data path must use a local drive",
                ));
            }
        }
        if !matches!(components.next(), Some(Component::RootDir)) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid app-local data path",
            ));
        }
        for component in components {
            if !matches!(component, Component::Normal(_) | Component::CurDir) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "unsafe component in app-local data path",
                ));
            }
        }
        Ok(())
    }

    struct AllowedSids {
        user_buf: Vec<u8>,
        system_buf: Vec<u8>,
        admins_buf: Vec<u8>,
    }

    impl AllowedSids {
        fn current() -> io::Result<Self> {
            let user_buf = current_user_sid_bytes()?;
            let system_buf = well_known_sid_bytes(WinLocalSystemSid)?;
            let admins_buf = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;
            Ok(Self {
                user_buf,
                system_buf,
                admins_buf,
            })
        }

        fn user_psid(&self) -> PSID {
            PSID(self.user_buf.as_ptr() as *mut _)
        }

        fn system_psid(&self) -> PSID {
            PSID(self.system_buf.as_ptr() as *mut _)
        }

        fn admins_psid(&self) -> PSID {
            PSID(self.admins_buf.as_ptr() as *mut _)
        }

        fn is_allowed(&self, sid: PSID) -> bool {
            // SAFETY: All SID buffers hold valid self-contained Windows SIDs for the lifetime of `self`.
            unsafe {
                EqualSid(sid, self.user_psid()).is_ok()
                    || EqualSid(sid, self.system_psid()).is_ok()
                    || EqualSid(sid, self.admins_psid()).is_ok()
            }
        }

        fn is_current_user(&self, sid: PSID) -> bool {
            // SAFETY: `self.user_psid()` is a valid SID from `TokenUser`.
            unsafe { EqualSid(sid, self.user_psid()).is_ok() }
        }
    }

    fn current_user_sid_bytes() -> io::Result<Vec<u8>> {
        // SAFETY: Queries the current process token's User SID with properly sized output buffers.
        unsafe {
            let mut raw_token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).map_err(|_| {
                io::Error::new(ErrorKind::PermissionDenied, "cannot open process token")
            })?;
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
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "cannot determine token user size",
                ));
            }
            let mut buf = vec![0u8; needed as usize];
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
            .map_err(|_| io::Error::new(ErrorKind::PermissionDenied, "cannot read token user"))?;

            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            let sid = token_user.User.Sid;
            if sid.0.is_null() {
                return Err(io::Error::new(ErrorKind::PermissionDenied, "null user SID"));
            }
            let sid_len = windows::Win32::Security::GetLengthSid(sid) as usize;
            let slice = std::slice::from_raw_parts(sid.0 as *const u8, sid_len);
            Ok(slice.to_vec())
        }
    }

    fn well_known_sid_bytes(
        kind: windows::Win32::Security::WELL_KNOWN_SID_TYPE,
    ) -> io::Result<Vec<u8>> {
        let mut size = 68u32;
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` is writable storage of length `size` for `CreateWellKnownSid`.
        unsafe {
            if let Err(err) =
                CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size)
            {
                if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                    buf.resize(size as usize, 0);
                    CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size)
                        .map_err(|_| {
                            io::Error::new(
                                ErrorKind::PermissionDenied,
                                "cannot build well-known SID",
                            )
                        })?;
                } else {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "cannot build well-known SID",
                    ));
                }
            }
        }
        buf.truncate(size as usize);
        Ok(buf)
    }

    fn open_no_reparse(path: &Path, access: u32, directory: bool) -> io::Result<OwnedHandle> {
        let wide = wide_null(path)?;
        let flags = if directory {
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
        // SAFETY: `wide` is NUL-terminated UTF-16 and all parameters are valid Win32 constants.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
        }
        .map_err(|err| map_win_error(&err))?;
        // SAFETY: `CreateFileW` returned a valid owned kernel handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    fn map_win_error(err: &windows::core::Error) -> io::Error {
        let code = err.code().0 as u32 & 0xFFFF;
        if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
            io::Error::from(ErrorKind::NotFound)
        } else if code == ERROR_ALREADY_EXISTS.0 || code == ERROR_FILE_EXISTS.0 {
            io::Error::from(ErrorKind::AlreadyExists)
        } else if code == 5 {
            io::Error::from(ErrorKind::PermissionDenied)
        } else {
            io::Error::from_raw_os_error(code as i32)
        }
    }

    fn handle_info(handle: &OwnedHandle) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `handle` is open and `info` is valid writable storage.
        unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }
            .map_err(|err| map_win_error(&err))?;
        Ok(info)
    }

    fn final_dos_path(handle: &OwnedHandle) -> io::Result<String> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `handle` is open and `buf` is writable UTF-16 storage.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    HANDLE(handle.as_raw_handle()),
                    &mut buf,
                    GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0),
                )
            };
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            let len = len as usize;
            if len < buf.len() {
                return String::from_utf16(&buf[..len]).map_err(|_| {
                    io::Error::new(ErrorKind::InvalidData, "non-UTF-16 final path from Windows")
                });
            }
            buf.resize(len + 1, 0);
        }
    }

    fn apply_owner_only_dacl(
        handle: &OwnedHandle,
        sids: &AllowedSids,
        inherit_children: bool,
    ) -> io::Result<()> {
        let inheritance = if inherit_children {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            NO_INHERITANCE
        };
        let make_entry = |sid: PSID| EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: Default::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: windows::core::PWSTR(sid.0.cast()),
            },
        };
        let entries = [
            make_entry(sids.user_psid()),
            make_entry(sids.system_psid()),
            make_entry(sids.admins_psid()),
        ];

        let mut new_dacl: *mut ACL = ptr::null_mut();
        // SAFETY: `entries` points to live SIDs in `sids`; `new_dacl` is freed via `LocalFree`.
        let status = unsafe { SetEntriesInAclW(Some(&entries), None, &mut new_dacl) };
        if status.0 != 0 || new_dacl.is_null() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "could not construct owner-only DACL",
            ));
        }

        // SAFETY: `handle` is open with `WRITE_DAC`, `new_dacl` is valid, and `LocalFree` always runs.
        let set_status = unsafe {
            SetSecurityInfo(
                HANDLE(handle.as_raw_handle()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_dacl),
                None,
            )
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(new_dacl.cast())));
        }
        if set_status.0 != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "could not apply owner-only DACL",
            ));
        }
        Ok(())
    }

    pub(crate) fn verify_owner_only_dacl(
        handle: &OwnedHandle,
        require_protected: bool,
    ) -> io::Result<()> {
        let sids = AllowedSids::current()?;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `handle` is open with `READ_CONTROL`; `sd` is always freed via `LocalFree`.
        let status = unsafe {
            GetSecurityInfo(
                HANDLE(handle.as_raw_handle()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                Some(&mut sd),
            )
        };
        if status.0 != 0 || sd.0.is_null() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "cannot inspect security descriptor",
            ));
        }

        let check = (|| -> io::Result<()> {
            if dacl.is_null() {
                // A NULL DACL grants Everyone full access on Windows.
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "null DACL grants unrestricted access",
                ));
            }
            if require_protected {
                let mut control = 0u16;
                let mut revision = 0u32;
                // SAFETY: `sd` is a valid security descriptor returned by `GetSecurityInfo`.
                unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }.map_err(
                    |_| {
                        io::Error::new(
                            ErrorKind::PermissionDenied,
                            "cannot inspect security descriptor control",
                        )
                    },
                )?;
                if (control & SE_DACL_PROTECTED.0) == 0 {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "storage DACL is not protected against inheritance",
                    ));
                }
            }

            let mut acl_info = ACL_SIZE_INFORMATION::default();
            // SAFETY: `dacl` is non-null and owned by `sd`.
            unsafe {
                GetAclInformation(
                    dacl,
                    (&mut acl_info as *mut ACL_SIZE_INFORMATION).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            }
            .map_err(|_| io::Error::new(ErrorKind::PermissionDenied, "cannot inspect DACL size"))?;

            let mut user_rw_allowed = false;
            for index in 0..acl_info.AceCount {
                let mut ace_ptr = ptr::null_mut();
                // SAFETY: `index < acl_info.AceCount`.
                unsafe { GetAce(dacl, index, &mut ace_ptr) }.map_err(|_| {
                    io::Error::new(ErrorKind::PermissionDenied, "cannot inspect DACL ACE")
                })?;
                // SAFETY: Every ACE starts with `ACE_HEADER`.
                let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
                match header.AceType {
                    ACCESS_ALLOWED_ACE_TYPE_BYTE => {
                        // SAFETY: `ACCESS_ALLOWED_ACE` layout matches `ACCESS_ALLOWED_ACE_TYPE`.
                        let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
                        let ace_sid = PSID(ptr::addr_of!(ace.SidStart) as *mut _);
                        if !sids.is_allowed(ace_sid) {
                            return Err(io::Error::new(
                                ErrorKind::PermissionDenied,
                                "unsafe principal in storage DACL",
                            ));
                        }
                        const INHERIT_ONLY_ACE_BYTE: u8 = 0x08;
                        if (header.AceFlags & INHERIT_ONLY_ACE_BYTE) == 0
                            && sids.is_current_user(ace_sid)
                        {
                            let mask = ace.Mask;
                            let grants_rw = (mask & REQUIRED_RW_MASK) == REQUIRED_RW_MASK
                                || (mask & GENERIC_ALL.0) != 0
                                || (mask & FILE_ALL_ACCESS.0) == FILE_ALL_ACCESS.0
                                || ((mask & (GENERIC_READ.0 | GENERIC_WRITE.0))
                                    == (GENERIC_READ.0 | GENERIC_WRITE.0))
                                || ((mask & (FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0))
                                    == (FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0));
                            if grants_rw {
                                user_rw_allowed = true;
                            }
                        }
                    }
                    ACCESS_DENIED_ACE_TYPE_BYTE => {
                        // SAFETY: `ACCESS_DENIED_ACE` layout matches `ACCESS_DENIED_ACE_TYPE`.
                        let ace = unsafe { &*(ace_ptr as *const ACCESS_DENIED_ACE) };
                        let ace_sid = PSID(ptr::addr_of!(ace.SidStart) as *mut _);
                        const INHERIT_ONLY_ACE_BYTE: u8 = 0x08;
                        let denies_rw = (ace.Mask
                            & (REQUIRED_RW_MASK
                                | GENERIC_ALL.0
                                | GENERIC_READ.0
                                | GENERIC_WRITE.0))
                            != 0;
                        if (header.AceFlags & INHERIT_ONLY_ACE_BYTE) == 0
                            && sids.is_current_user(ace_sid)
                            && denies_rw
                        {
                            return Err(io::Error::new(
                                ErrorKind::PermissionDenied,
                                "current user access is denied in storage DACL",
                            ));
                        }
                    }
                    _ => {
                        return Err(io::Error::new(
                            ErrorKind::PermissionDenied,
                            "unsupported ACE type in storage DACL",
                        ));
                    }
                }
            }

            if !user_rw_allowed {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "current user lacks read/write access in storage DACL",
                ));
            }
            Ok(())
        })();

        // SAFETY: `sd` was allocated by `GetSecurityInfo` and must be freed with `LocalFree`.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        check
    }

    pub(crate) fn validate_private_file_handle(
        handle: &OwnedHandle,
        require_protected: bool,
    ) -> io::Result<()> {
        let info = handle_info(handle)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
            || info.nNumberOfLinks != 1
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unsafe permissions or type for a settings database file",
            ));
        }
        verify_owner_only_dacl(handle, require_protected)
    }

    pub(crate) fn prepare_database(app_data_dir: &Path) -> io::Result<PathBuf> {
        let storage_dir = ensure_storage_dir(app_data_dir)?;

        for sidecar in [
            "settings.sqlite3-journal",
            "settings.sqlite3-wal",
            "settings.sqlite3-shm",
        ] {
            let path = storage_dir.join(sidecar);
            match open_no_reparse(&path, FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0, false) {
                Ok(handle) => validate_private_file_handle(&handle, false)?,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        let database = storage_dir.join("settings.sqlite3");
        let wide = wide_null(&database)?;
        // SAFETY: `wide` is NUL-terminated UTF-16; `CREATE_NEW` atomically avoids clobbering existing files.
        let created = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0 | WRITE_DAC.0 | FILE_WRITE_DATA.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        };
        match created {
            Ok(raw_handle) => {
                // SAFETY: `CreateFileW` returned a newly created owned handle.
                let handle = unsafe { OwnedHandle::from_raw_handle(raw_handle.0) };
                let sids = AllowedSids::current()?;
                apply_owner_only_dacl(&handle, &sids, false)?;
                validate_private_file_handle(&handle, true)?;
            }
            Err(err) if map_win_error(&err).kind() == ErrorKind::AlreadyExists => {
                let handle =
                    open_no_reparse(&database, FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0, false)?;
                validate_private_file_handle(&handle, true)?;
            }
            Err(err) => return Err(map_win_error(&err)),
        }

        Ok(database)
    }

    pub fn ensure_storage_dir(app_data_dir: &Path) -> io::Result<PathBuf> {
        validate_local_disk_path(app_data_dir)?;
        let parent = app_data_dir.parent().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "invalid app-local data path")
        })?;
        fs::create_dir_all(parent)?;

        let app_final = ensure_directory(app_data_dir, false)?;
        let storage_dir = app_data_dir.join("storage");
        let storage_final = ensure_directory(&storage_dir, true)?;

        let expected_prefix = format!("{}\\", app_final.trim_end_matches('\\'));
        if !storage_final
            .to_ascii_lowercase()
            .starts_with(&expected_prefix.to_ascii_lowercase())
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "storage directory resolved outside app-local data path",
            ));
        }

        Ok(storage_dir)
    }

    fn ensure_directory(path: &Path, private: bool) -> io::Result<String> {
        let created_now = match fs::create_dir(path) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error),
        };

        let access = if private && created_now {
            FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0 | WRITE_DAC.0
        } else {
            FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0
        };
        let handle = open_no_reparse(path, access, true)?;
        let info = handle_info(&handle)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unsafe permissions or type for an app storage directory",
            ));
        }
        let final_path = final_dos_path(&handle)?;
        if !final_path.starts_with(r"\\?\") || final_path.starts_with(r"\\?\UNC\") {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "app storage directory is not on a local volume",
            ));
        }

        if private {
            if created_now {
                let sids = AllowedSids::current()?;
                apply_owner_only_dacl(&handle, &sids, true)?;
            }
            verify_owner_only_dacl(&handle, true)?;
        }

        Ok(final_path)
    }

    pub(crate) fn apply_owner_only_dacl_to_handle(handle: &OwnedHandle) -> io::Result<()> {
        let sids = AllowedSids::current()?;
        apply_owner_only_dacl(handle, &sids, false)
    }
}

pub use imp::ensure_storage_dir;
pub(super) use imp::prepare_database;
#[cfg(target_os = "linux")]
pub(crate) use imp::validate_file;
#[cfg(all(test, windows))]
pub(crate) use imp::verify_owner_only_dacl;
#[cfg(windows)]
pub(crate) use imp::{apply_owner_only_dacl_to_handle, validate_private_file_handle};
