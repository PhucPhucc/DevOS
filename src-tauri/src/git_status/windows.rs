use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    ptr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, GENERIC_WRITE, HANDLE,
            HANDLE_FLAG_INHERIT, HANDLE_FLAGS, INVALID_HANDLE_VALUE, SetHandleInformation,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            AdjustTokenPrivileges, CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, LUA_TOKEN,
            SECURITY_ATTRIBUTES, TOKEN_ADJUST_PRIVILEGES, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
            TOKEN_QUERY,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_INFO,
            FILE_NAME_NORMALIZED, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
            GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetFinalPathNameByHandleW, OPEN_EXISTING,
            VOLUME_NAME_DOS,
        },
        System::{
            Console::{GetStdHandle, STD_INPUT_HANDLE},
            Diagnostics::Debug::{
                SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
            },
            Environment::SetCurrentDirectoryW,
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
                JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_UILIMIT_DESKTOP,
                JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
                JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
                JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
                JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_BASIC_UI_RESTRICTIONS,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
                JobObjectExtendedLimitInformation, SetInformationJobObject,
            },
            Pipes::CreatePipe,
            SystemInformation::GetSystemDirectoryW,
            SystemServices::{
                PROCESS_MITIGATION_DYNAMIC_CODE_POLICY,
                PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY,
                PROCESS_MITIGATION_FONT_DISABLE_POLICY, PROCESS_MITIGATION_IMAGE_LOAD_POLICY,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
                CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList,
                EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ProcessDynamicCodePolicy,
                ProcessExtensionPointDisablePolicy, ProcessFontDisablePolicy,
                ProcessImageLoadPolicy, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
                SetProcessMitigationPolicy, TerminateProcess, UpdateProcThreadAttribute,
                WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR, w},
};

use super::{
    DEADLINE, GitStatus, MEMORY_LIMIT, OUTPUT_LIMIT, Status, Unavailable, WORKER_ARGUMENT,
};

struct ProcThreadAttrList {
    _storage: Vec<usize>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcThreadAttrList {
    fn new(attribute_count: u32) -> Result<Self, Unavailable> {
        let mut size = 0usize;
        // First query returns ERROR_INSUFFICIENT_BUFFER and sets `size`.
        // SAFETY: Querying required byte size with `None` buffer is the documented Win32 pattern.
        let _ =
            unsafe { InitializeProcThreadAttributeList(None, attribute_count, None, &mut size) };
        if size == 0 {
            return Err(Unavailable::EngineUnavailable);
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        // SAFETY: `storage` is pointer-aligned and at least `size` bytes long.
        unsafe { InitializeProcThreadAttributeList(Some(ptr), attribute_count, None, &mut size) }
            .map_err(|_| Unavailable::EngineUnavailable)?;
        Ok(Self {
            _storage: storage,
            ptr,
        })
    }
}

impl Drop for ProcThreadAttrList {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList`.
        unsafe { DeleteProcThreadAttributeList(self.ptr) };
    }
}

struct KillJobOnDrop(Arc<Mutex<Option<OwnedHandle>>>);

impl Drop for KillJobOnDrop {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            let _ = slot.take();
        }
    }
}

pub(super) async fn sample(root: OwnedHandle) -> GitStatus {
    let Ok(exe) = std::env::current_exe() else {
        return GitStatus::unavailable(Unavailable::EngineUnavailable);
    };
    match supervise_windows(
        exe,
        vec![OsString::from(WORKER_ARGUMENT)],
        Some(root),
        &[],
        DEADLINE,
    )
    .await
    {
        Ok(status) => GitStatus::sampled(status),
        Err(reason) => GitStatus::unavailable(reason),
    }
}

fn quote_windows_arg(arg: &OsStr, out: &mut Vec<u16>) -> Result<(), Unavailable> {
    let units: Vec<u16> = arg.encode_wide().collect();
    if units.contains(&0) {
        return Err(Unavailable::EngineUnavailable);
    }
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for unit in units {
        if unit == b'\\' as u16 {
            backslashes += 1;
        } else if unit == b'"' as u16 {
            for _ in 0..(backslashes * 2 + 1) {
                out.push(b'\\' as u16);
            }
            out.push(b'"' as u16);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(b'\\' as u16);
            }
            backslashes = 0;
            out.push(unit);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push(b'\\' as u16);
    }
    out.push(b'"' as u16);
    Ok(())
}

fn build_command_line(exe: &Path, args: &[OsString]) -> Result<Vec<u16>, Unavailable> {
    let mut line = Vec::new();
    quote_windows_arg(exe.as_os_str(), &mut line)?;
    for arg in args {
        line.push(b' ' as u16);
        quote_windows_arg(arg, &mut line)?;
    }
    line.push(0);
    Ok(line)
}

fn build_unicode_env_block(extra_env: &[(&str, &str)]) -> Result<Vec<u16>, Unavailable> {
    if extra_env.is_empty() {
        return Ok(vec![0u16, 0u16]);
    }
    let mut block = Vec::new();
    for (key, value) in extra_env {
        if key.contains('\0') || key.contains('=') || value.contains('\0') {
            return Err(Unavailable::EngineUnavailable);
        }
        block.extend(key.encode_utf16());
        block.push(b'=' as u16);
        block.extend(value.encode_utf16());
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn wide_path(path: &Path) -> Result<Vec<u16>, Unavailable> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(Unavailable::EngineUnavailable);
    }
    wide.push(0);
    Ok(wide)
}

fn neutral_system_dir() -> Option<Vec<u16>> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is valid writable UTF-16 storage.
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            buf.truncate(len);
            buf.push(0);
            return Some(buf);
        }
        buf.resize(len + 1, 0);
    }
}

fn inheritable_security_attributes() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: true.into(),
    }
}

fn open_inheritable_nul(access: u32) -> Result<OwnedHandle, Unavailable> {
    let sa = inheritable_security_attributes();
    // SAFETY: Standard Win32 open of the NUL device with inheritable security attributes.
    let raw = unsafe {
        CreateFileW(
            w!("\\\\.\\NUL"),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&sa),
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|_| Unavailable::EngineUnavailable)?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

fn duplicate_inheritable(handle: &OwnedHandle) -> Result<OwnedHandle, Unavailable> {
    let mut dup = HANDLE::default();
    // SAFETY: Current process pseudo-handle and `handle` are valid.
    unsafe {
        let current = GetCurrentProcess();
        DuplicateHandle(
            current,
            HANDLE(handle.as_raw_handle()),
            current,
            &mut dup,
            0,
            true,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .map_err(|_| Unavailable::EngineUnavailable)?;
    // SAFETY: `DuplicateHandle` returned a new owned kernel handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(dup.0) })
}

fn create_stdout_pipe() -> Result<(OwnedHandle, OwnedHandle), Unavailable> {
    let sa = inheritable_security_attributes();
    let mut read_raw = HANDLE::default();
    let mut write_raw = HANDLE::default();
    // SAFETY: Standard Win32 pipe creation with inheritable write end.
    unsafe { CreatePipe(&mut read_raw, &mut write_raw, Some(&sa), 0) }
        .map_err(|_| Unavailable::EngineUnavailable)?;
    // SAFETY: Both pipe handles are newly created owned kernel handles.
    let read_handle = unsafe { OwnedHandle::from_raw_handle(read_raw.0) };
    let write_handle = unsafe { OwnedHandle::from_raw_handle(write_raw.0) };
    // Ensure parent read end is NEVER inherited by any child process.
    // SAFETY: `read_handle` is a valid kernel handle.
    unsafe { SetHandleInformation(read_raw, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
        .map_err(|_| Unavailable::EngineUnavailable)?;
    Ok((read_handle, write_handle))
}

fn create_confined_job() -> Result<OwnedHandle, Unavailable> {
    // SAFETY: Creating an anonymous Job Object with default security attributes.
    let raw = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(|_| Unavailable::EngineUnavailable)?;
    // SAFETY: `CreateJobObjectW` returned a valid owned kernel handle.
    let job = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let mut extended = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    extended.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    extended.BasicLimitInformation.ActiveProcessLimit = 1;
    extended.ProcessMemoryLimit = MEMORY_LIMIT as usize;
    // SAFETY: `job` is a valid Job Object and `extended` matches `JobObjectExtendedLimitInformation`.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&extended as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|_| Unavailable::EngineUnavailable)?;

    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_EXITWINDOWS,
    };
    // SAFETY: `job` is a valid Job Object and `ui` matches `JobObjectBasicUIRestrictions`.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectBasicUIRestrictions,
            (&ui as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
            size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
        )
    }
    .map_err(|_| Unavailable::EngineUnavailable)?;

    Ok(job)
}

fn create_restricted_worker_token() -> Option<OwnedHandle> {
    let mut current_token = HANDLE::default();
    // SAFETY: Querying current process token to derive a restricted LUA token.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY,
            &mut current_token,
        )
    }
    .ok()?;
    // SAFETY: `OpenProcessToken` returned an owned token handle.
    let current_token = unsafe { OwnedHandle::from_raw_handle(current_token.0) };

    let mut restricted = HANDLE::default();
    // SAFETY: `current_token` is valid; `DISABLE_MAX_PRIVILEGE | LUA_TOKEN` strips privileges and admin SIDs.
    unsafe {
        CreateRestrictedToken(
            HANDLE(current_token.as_raw_handle()),
            DISABLE_MAX_PRIVILEGE | LUA_TOKEN,
            None,
            None,
            None,
            &mut restricted,
        )
    }
    .ok()?;
    // SAFETY: `CreateRestrictedToken` returned an owned token handle.
    Some(unsafe { OwnedHandle::from_raw_handle(restricted.0) })
}

struct SpawnedWorker {
    job: OwnedHandle,
    process: OwnedHandle,
    stdout_read: File,
}

fn spawn_confined_worker(
    exe: &Path,
    args: &[OsString],
    stdin_handle: Option<OwnedHandle>,
    extra_env: &[(&str, &str)],
) -> Result<SpawnedWorker, Unavailable> {
    let app_wide = wide_path(exe)?;
    let cmd_template = build_command_line(exe, args)?;
    let env_block = build_unicode_env_block(extra_env)?;
    let cwd_wide = neutral_system_dir();
    let cwd_ptr = cwd_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));

    let child_stdin = match stdin_handle {
        Some(handle) => duplicate_inheritable(&handle)?,
        None => open_inheritable_nul(GENERIC_READ.0)?,
    };
    let (stdout_read, stdout_write) = create_stdout_pipe()?;
    let stderr_nul = open_inheritable_nul(GENERIC_WRITE.0)?;
    let job = create_confined_job()?;

    let handle_list = [
        HANDLE(child_stdin.as_raw_handle()),
        HANDLE(stdout_write.as_raw_handle()),
        HANDLE(stderr_nul.as_raw_handle()),
    ];
    let attr_list = ProcThreadAttrList::new(1)?;
    // SAFETY: `handle_list` remains alive on the stack until after `CreateProcess*` returns.
    unsafe {
        UpdateProcThreadAttribute(
            attr_list.ptr,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(handle_list.as_ptr().cast()),
            size_of_val(&handle_list),
            None,
            None,
        )
    }
    .map_err(|_| Unavailable::EngineUnavailable)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handle_list[0];
    startup.StartupInfo.hStdOutput = handle_list[1];
    startup.StartupInfo.hStdError = handle_list[2];
    startup.lpAttributeList = attr_list.ptr;

    let creation_flags = CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT;

    let mut proc_info = PROCESS_INFORMATION::default();
    let spawned = if let Some(restricted_token) = create_restricted_worker_token() {
        let mut cmd_buf = cmd_template.clone();
        // SAFETY: All wide buffers, `startup`, and `handle_list` remain valid for the duration of the call.
        let restricted_attempt = unsafe {
            CreateProcessAsUserW(
                Some(HANDLE(restricted_token.as_raw_handle())),
                PCWSTR(app_wide.as_ptr()),
                Some(PWSTR(cmd_buf.as_mut_ptr())),
                None,
                None,
                true,
                creation_flags,
                Some(env_block.as_ptr().cast()),
                cwd_ptr,
                &startup.StartupInfo,
                &mut proc_info,
            )
        };
        if restricted_attempt.is_ok() {
            Ok(())
        } else {
            let mut fallback_cmd = cmd_template;
            // SAFETY: Fallback uses standard user token when restricted token launch is blocked by policy;
            // the worker still runs inside the confined Job Object and strips privileges itself.
            unsafe {
                CreateProcessW(
                    PCWSTR(app_wide.as_ptr()),
                    Some(PWSTR(fallback_cmd.as_mut_ptr())),
                    None,
                    None,
                    true,
                    creation_flags,
                    Some(env_block.as_ptr().cast()),
                    cwd_ptr,
                    &startup.StartupInfo,
                    &mut proc_info,
                )
            }
        }
    } else {
        let mut cmd_buf = cmd_template;
        // SAFETY: All wide buffers, `startup`, and `handle_list` remain valid for the duration of the call.
        unsafe {
            CreateProcessW(
                PCWSTR(app_wide.as_ptr()),
                Some(PWSTR(cmd_buf.as_mut_ptr())),
                None,
                None,
                true,
                creation_flags,
                Some(env_block.as_ptr().cast()),
                cwd_ptr,
                &startup.StartupInfo,
                &mut proc_info,
            )
        }
    };

    spawned.map_err(|_| Unavailable::EngineUnavailable)?;

    // SAFETY: `CreateProcess*` succeeded and initialized valid process and thread handles.
    let process = unsafe { OwnedHandle::from_raw_handle(proc_info.hProcess.0) };
    let thread = unsafe { OwnedHandle::from_raw_handle(proc_info.hThread.0) };

    // Assign to Job Object BEFORE resuming the main thread so the worker never executes unconfined.
    // SAFETY: `job` and `process` are valid owned kernel handles.
    if unsafe {
        AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(process.as_raw_handle()))
    }
    .is_err()
    {
        // SAFETY: Fail-closed termination of a suspended process that could not be confined.
        let _ = unsafe { TerminateProcess(HANDLE(process.as_raw_handle()), 1) };
        return Err(Unavailable::EngineUnavailable);
    }

    // SAFETY: `thread` is the suspended primary thread of the newly assigned worker.
    if unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) } == u32::MAX {
        // SAFETY: Fail-closed termination if resuming the worker fails.
        let _ = unsafe { TerminateProcess(HANDLE(process.as_raw_handle()), 1) };
        return Err(Unavailable::EngineUnavailable);
    }

    // Parent copies of child stdio handles (`child_stdin`, `stdout_write`, `stderr_nul`) and `thread`
    // are dropped here so EOF is observed on `stdout_read` as soon as the worker exits.
    Ok(SpawnedWorker {
        job,
        process,
        stdout_read: File::from(stdout_read),
    })
}

async fn supervise_windows(
    exe: PathBuf,
    args: Vec<OsString>,
    stdin_handle: Option<OwnedHandle>,
    extra_env: &[(&str, &str)],
    deadline: Duration,
) -> Result<Status, Unavailable> {
    let SpawnedWorker {
        job,
        process,
        stdout_read,
    } = spawn_confined_worker(&exe, &args, stdin_handle, extra_env)?;

    let job_slot = Arc::new(Mutex::new(Some(job)));
    let _kill_guard = KillJobOnDrop(Arc::clone(&job_slot));
    let deadline_instant = Instant::now() + deadline;

    let reader = tokio::task::spawn_blocking(move || -> Result<Status, Unavailable> {
        let mut data = Vec::new();
        stdout_read
            .take(OUTPUT_LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|_| Unavailable::ReadFailed)?;
        if data.len() as u64 > OUTPUT_LIMIT {
            return Err(Unavailable::OutputLimit);
        }

        let remaining_ms = deadline_instant
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u32::MAX as u128) as u32;
        // SAFETY: `process` is a valid owned process handle.
        let wait = unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), remaining_ms) };
        if wait == WAIT_TIMEOUT {
            return Err(Unavailable::TimedOut);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(Unavailable::ReadFailed);
        }

        let mut exit_code = 0u32;
        // SAFETY: `process` has exited and `exit_code` is valid writable storage.
        unsafe { GetExitCodeProcess(HANDLE(process.as_raw_handle()), &mut exit_code) }
            .map_err(|_| Unavailable::ReadFailed)?;
        if exit_code != 0 {
            return Err(Unavailable::ReadFailed);
        }

        serde_json::from_slice::<Status>(&data).map_err(|_| Unavailable::ReadFailed)
    });

    match tokio::time::timeout(deadline, reader).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(Unavailable::ReadFailed),
        Err(_) => {
            if let Ok(mut slot) = job_slot.lock() {
                let _ = slot.take();
            }
            Err(Unavailable::TimedOut)
        }
    }
}

fn apply_worker_mitigations() {
    // Suppress Windows crash/error dialogs inside the headless background worker.
    // SAFETY: Process-wide error mode flags for a dedicated headless worker.
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }

    // Best-effort process exploit mitigations (Windows 10/11).
    let mut dyn_code = PROCESS_MITIGATION_DYNAMIC_CODE_POLICY::default();
    dyn_code.Anonymous.Flags = 1; // ProhibitDynamicCode
    // SAFETY: `dyn_code` matches `ProcessDynamicCodePolicy`.
    let _ = unsafe {
        SetProcessMitigationPolicy(
            ProcessDynamicCodePolicy,
            (&dyn_code as *const PROCESS_MITIGATION_DYNAMIC_CODE_POLICY).cast(),
            size_of::<PROCESS_MITIGATION_DYNAMIC_CODE_POLICY>(),
        )
    };

    let mut ext_points = PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY::default();
    ext_points.Anonymous.Flags = 1; // DisableExtensionPoints
    // SAFETY: `ext_points` matches `ProcessExtensionPointDisablePolicy`.
    let _ = unsafe {
        SetProcessMitigationPolicy(
            ProcessExtensionPointDisablePolicy,
            (&ext_points as *const PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY).cast(),
            size_of::<PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY>(),
        )
    };

    let mut fonts = PROCESS_MITIGATION_FONT_DISABLE_POLICY::default();
    fonts.Anonymous.Flags = 1; // DisableNonSystemFonts
    // SAFETY: `fonts` matches `ProcessFontDisablePolicy`.
    let _ = unsafe {
        SetProcessMitigationPolicy(
            ProcessFontDisablePolicy,
            (&fonts as *const PROCESS_MITIGATION_FONT_DISABLE_POLICY).cast(),
            size_of::<PROCESS_MITIGATION_FONT_DISABLE_POLICY>(),
        )
    };

    let mut image_load = PROCESS_MITIGATION_IMAGE_LOAD_POLICY::default();
    image_load.Anonymous.Flags = 0x3; // NoRemoteImages | NoLowMandatoryLabelImages
    // SAFETY: `image_load` matches `ProcessImageLoadPolicy`.
    let _ = unsafe {
        SetProcessMitigationPolicy(
            ProcessImageLoadPolicy,
            (&image_load as *const PROCESS_MITIGATION_IMAGE_LOAD_POLICY).cast(),
            size_of::<PROCESS_MITIGATION_IMAGE_LOAD_POLICY>(),
        )
    };
}

fn disable_all_token_privileges() {
    let mut token = HANDLE::default();
    // SAFETY: Querying and adjusting the current worker process token.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .is_ok()
    {
        // SAFETY: `OpenProcessToken` returned an owned token handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        // SAFETY: `disableallprivileges = true` disables every remaining privilege on the worker token.
        let _ = unsafe {
            AdjustTokenPrivileges(HANDLE(token.as_raw_handle()), true, None, 0, None, None)
        };
    }
}

fn handle_final_dos_path(handle: HANDLE) -> Result<String, Unavailable> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `handle` is open and `buf` is valid writable UTF-16 storage.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0),
            )
        };
        if len == 0 {
            return Err(Unavailable::EngineUnavailable);
        }
        let len = len as usize;
        if len < buf.len() {
            let full =
                String::from_utf16(&buf[..len]).map_err(|_| Unavailable::UnsupportedRepository)?;
            if full.starts_with(r"\\?\UNC\") {
                return Err(Unavailable::UnsupportedRepository);
            }
            let stripped = full
                .strip_prefix(r"\\?\")
                .ok_or(Unavailable::UnsupportedRepository)?;
            return Ok(stripped.to_owned());
        }
        buf.resize(len + 1, 0);
    }
}

fn enter_verified_stdin_directory() -> Result<(), Unavailable> {
    // SAFETY: Standard Win32 query for the inherited `stdin` handle (not owned by us).
    let stdin =
        unsafe { GetStdHandle(STD_INPUT_HANDLE) }.map_err(|_| Unavailable::EngineUnavailable)?;
    if stdin.is_invalid() || stdin == INVALID_HANDLE_VALUE || stdin.0.is_null() {
        return Err(Unavailable::EngineUnavailable);
    }

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `stdin` is validated non-null and `info` is writable storage.
    unsafe { GetFileInformationByHandle(stdin, &mut info) }
        .map_err(|_| Unavailable::EngineUnavailable)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return Err(Unavailable::UnsupportedRepository);
    }

    let mut expected = FILE_ID_INFO::default();
    // SAFETY: `stdin` is a valid directory handle and `expected` matches `FileIdInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            stdin,
            FileIdInfo,
            (&mut expected as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|_| Unavailable::UnsupportedRepository)?;

    let dos_path = handle_final_dos_path(stdin)?;
    let mut wide_dir: Vec<u16> = dos_path.encode_utf16().collect();
    if wide_dir.contains(&0) {
        return Err(Unavailable::UnsupportedRepository);
    }
    wide_dir.push(0);

    // SAFETY: `wide_dir` is NUL-terminated UTF-16 resolved directly from the inherited root handle.
    if !unsafe { SetCurrentDirectoryW(PCWSTR(wide_dir.as_ptr())) }.as_bool() {
        return Err(Unavailable::AccessDenied);
    }

    // Re-verify `"."` matches the exact `(VolumeSerialNumber, FileId)` of `stdin` to eliminate TOCTOU.
    let actual_id = super::repository::read_windows_dir_id(Path::new("."))?;
    if actual_id != (expected.VolumeSerialNumber, expected.FileId.Identifier) {
        return Err(Unavailable::UnsupportedRepository);
    }
    Ok(())
}

pub(super) fn run_worker() -> ExitCode {
    apply_worker_mitigations();
    disable_all_token_privileges();

    let status = enter_verified_stdin_directory()
        .and_then(|()| super::repository::sample())
        .unwrap_or_else(|reason| Status::Unavailable { reason });

    let result = serde_json::to_writer(io::stdout().lock(), &status)
        .and_then(|()| io::stdout().flush().map_err(serde_json::Error::io));
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELPER_MODE_ENV: &str = "DEVOS_TEST_WIN_GIT_WORKER_MODE";

    fn spawn_self_helper(mode: &str, deadline: Duration) -> Result<Status, Unavailable> {
        let exe = std::env::current_exe().unwrap();
        let args = vec![
            OsString::from("--exact"),
            OsString::from("git_status::windows::tests::worker_confinement_supervisor_behaviors"),
            OsString::from("--nocapture"),
        ];
        tauri::async_runtime::block_on(supervise_windows(
            exe,
            args,
            None,
            &[(HELPER_MODE_ENV, mode)],
            deadline,
        ))
    }

    #[test]
    fn worker_confinement_supervisor_behaviors() {
        if let Ok(mode) = std::env::var(HELPER_MODE_ENV) {
            match mode.as_str() {
                "flood" => {
                    let chunk = vec![b'x'; 8192];
                    let _ = io::stdout().write_all(&chunk);
                    let _ = io::stdout().flush();
                }
                "sleep" => {
                    std::thread::sleep(Duration::from_secs(30));
                }
                "spawn_child" => {
                    // Inside the Job Object with ActiveProcessLimit = 1, spawning ANY child process
                    // must fail with ERROR_ACCESS_DENIED / ERROR_NOT_ENOUGH_QUOTA.
                    let spawned = std::process::Command::new("C:\\Windows\\System32\\cmd.exe")
                        .args(["/C", "exit", "0"])
                        .status();
                    assert!(
                        spawned.is_err(),
                        "Job Object ActiveProcessLimit=1 must block child process creation"
                    );
                    println!("DEVOS_CHILD_BLOCKED_OK");
                }
                "stdin_root_roundtrip" => {
                    apply_worker_mitigations();
                    disable_all_token_privileges();
                    enter_verified_stdin_directory().unwrap();
                    let sampled = super::super::repository::sample();
                    assert!(
                        matches!(sampled, Err(Unavailable::NotRepository)),
                        "expected NotRepository inside empty root handle, got {sampled:?}"
                    );
                    println!("DEVOS_STDIN_ROOT_OK");
                }
                other => panic!("unexpected test helper mode: {other}"),
            }
            return;
        }

        // 1. Output flood > 4096 bytes must fail with OutputLimit without buffering the full stream.
        assert!(matches!(
            spawn_self_helper("flood", DEADLINE),
            Err(Unavailable::OutputLimit)
        ));

        // 2. Exceeding deadline must return TimedOut and kill the worker via KILL_ON_JOB_CLOSE.
        assert!(matches!(
            spawn_self_helper("sleep", Duration::from_millis(120)),
            Err(Unavailable::TimedOut)
        ));

        // 3. Job Object ActiveProcessLimit=1 must prevent child process spawning inside worker.
        let exe = std::env::current_exe().unwrap();
        let args = vec![
            OsString::from("--exact"),
            OsString::from("git_status::windows::tests::worker_confinement_supervisor_behaviors"),
            OsString::from("--nocapture"),
        ];
        let mut spawned =
            spawn_confined_worker(&exe, &args, None, &[(HELPER_MODE_ENV, "spawn_child")]).unwrap();
        let mut out = String::new();
        spawned.stdout_read.read_to_string(&mut out).unwrap();
        let wait = unsafe { WaitForSingleObject(HANDLE(spawned.process.as_raw_handle()), 5_000) };
        assert_eq!(wait, WAIT_OBJECT_0);
        let mut code = 1u32;
        unsafe { GetExitCodeProcess(HANDLE(spawned.process.as_raw_handle()), &mut code) }.unwrap();
        assert_eq!(code, 0, "worker child-block check failed: {out}");
        assert!(
            out.contains("DEVOS_CHILD_BLOCKED_OK"),
            "missing marker: {out}"
        );
        drop(spawned.job);

        // 4. Full parent-to-child handle passing + restricted token + Job Object + worker confinement.
        let temp_dir = tempfile::tempdir().unwrap();
        let mut wide: Vec<u16> = temp_dir.path().as_os_str().encode_wide().collect();
        wide.push(0);
        let raw_dir = unsafe {
            use windows::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
                FILE_SHARE_DELETE,
            };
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
        .unwrap();
        let root_handle = unsafe { OwnedHandle::from_raw_handle(raw_dir.0) };
        let mut roundtrip = spawn_confined_worker(
            &exe,
            &args,
            Some(root_handle),
            &[(HELPER_MODE_ENV, "stdin_root_roundtrip")],
        )
        .unwrap();
        let mut rt_out = String::new();
        roundtrip.stdout_read.read_to_string(&mut rt_out).unwrap();
        let rt_wait =
            unsafe { WaitForSingleObject(HANDLE(roundtrip.process.as_raw_handle()), 5_000) };
        assert_eq!(rt_wait, WAIT_OBJECT_0);
        let mut rt_code = 1u32;
        unsafe { GetExitCodeProcess(HANDLE(roundtrip.process.as_raw_handle()), &mut rt_code) }
            .unwrap();
        assert_eq!(rt_code, 0, "stdin root roundtrip failed: {rt_out}");
        assert!(
            rt_out.contains("DEVOS_STDIN_ROOT_OK"),
            "missing marker: {rt_out}"
        );
        drop(roundtrip.job);

        // 5. Missing worker executable must fail cleanly with EngineUnavailable.
        let missing = tauri::async_runtime::block_on(supervise_windows(
            PathBuf::from(r"C:\devos-nonexistent-missing-worker.exe"),
            vec![OsString::from(WORKER_ARGUMENT)],
            None,
            &[],
            DEADLINE,
        ));
        assert!(matches!(missing, Err(Unavailable::EngineUnavailable)));
    }
}
