use std::{
    ffi::{OsString, c_void},
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::ExitCode,
    thread,
};

use windows::Win32::{
    Foundation::{ERROR_IO_PENDING, FILETIME, HANDLE, WAIT_TIMEOUT},
    Security::{EqualSid, GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, ReadFile},
    System::{
        Console::{
            AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
            SetConsoleCtrlHandler,
        },
        IO::{GetOverlappedResult, OVERLAPPED},
        Threading::{
            CreateEventW, GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResetEvent,
            WaitForSingleObject,
        },
    },
};

pub const SHIM_ARGUMENT: &str = "--devos-service-shim";
pub const SHIM_CTRL_C_FLAG: &str = "--ctrl-c";
pub const SHIM_DRAIN_PIPES_FLAG: &str = "--drain-pipes";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowsShimRequest {
    CtrlC {
        leader_pid: u32,
        leader_creation_ticks: u64,
    },
    DrainPipes {
        stdout_handle: usize,
        stderr_handle: usize,
    },
}

pub fn is_shim_request<I: IntoIterator<Item = OsString>>(args: I) -> bool {
    args.into_iter()
        .nth(1)
        .is_some_and(|arg| arg == SHIM_ARGUMENT)
}

fn parse_canonical_u32(raw: &str) -> Option<u32> {
    let bytes = raw.as_bytes();
    let (&first, rest) = bytes.split_first()?;
    if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn parse_canonical_u64(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    let (&first, rest) = bytes.split_first()?;
    if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_canonical_usize(raw: &str) -> Option<usize> {
    let bytes = raw.as_bytes();
    let (&first, rest) = bytes.split_first()?;
    if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    raw.parse::<usize>().ok()
}

pub fn parse_shim_request<I: IntoIterator<Item = OsString>>(args: I) -> Option<WindowsShimRequest> {
    let collected: Vec<OsString> = args.into_iter().collect();
    if collected.len() != 5 || collected.get(1)?.to_str()? != SHIM_ARGUMENT {
        return None;
    }
    let mode = collected.get(2)?.to_str()?;
    let arg1 = collected.get(3)?.to_str()?;
    let arg2 = collected.get(4)?.to_str()?;
    match mode {
        SHIM_CTRL_C_FLAG => {
            let leader_pid = parse_canonical_u32(arg1)?;
            let leader_creation_ticks = parse_canonical_u64(arg2)?;
            if leader_pid == 4 {
                return None;
            }
            Some(WindowsShimRequest::CtrlC {
                leader_pid,
                leader_creation_ticks,
            })
        }
        SHIM_DRAIN_PIPES_FLAG => {
            let stdout_handle = parse_canonical_usize(arg1)?;
            let stderr_handle = parse_canonical_usize(arg2)?;
            if stdout_handle == stderr_handle {
                return None;
            }
            Some(WindowsShimRequest::DrainPipes {
                stdout_handle,
                stderr_handle,
            })
        }
        _ => None,
    }
}

pub fn run_shim(request: WindowsShimRequest) -> ExitCode {
    match request {
        WindowsShimRequest::CtrlC {
            leader_pid,
            leader_creation_ticks,
        } => run_ctrl_c(leader_pid, leader_creation_ticks),
        WindowsShimRequest::DrainPipes {
            stdout_handle,
            stderr_handle,
        } => run_drain_pipes(stdout_handle, stderr_handle),
    }
}

fn process_token_user_sid(process_handle: HANDLE) -> Option<Vec<u8>> {
    // SAFETY: Standard Win32 token query against an open process handle.
    unsafe {
        let mut raw_token = HANDLE::default();
        OpenProcessToken(process_handle, TOKEN_QUERY, &mut raw_token).ok()?;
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
        let len = GetLengthSid(sid) as usize;
        Some(std::slice::from_raw_parts(sid.0 as *const u8, len).to_vec())
    }
}

fn sids_equal(left: &[u8], right: &[u8]) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    // SAFETY: Both slices hold complete self-contained SIDs copied from `GetTokenInformation`.
    unsafe {
        EqualSid(
            windows::Win32::Security::PSID(left.as_ptr() as *mut _),
            windows::Win32::Security::PSID(right.as_ptr() as *mut _),
        )
        .is_ok()
    }
}

fn read_creation_ticks(handle: &OwnedHandle) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION`.
    unsafe {
        GetProcessTimes(
            HANDLE(handle.as_raw_handle()),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .ok()?;
    }
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn verify_target_alive_and_matching(handle: &OwnedHandle, expected_creation_ticks: u64) -> bool {
    // SAFETY: `handle` is open with `PROCESS_SYNCHRONIZE`.
    if unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), 0) } != WAIT_TIMEOUT {
        return false;
    }
    read_creation_ticks(handle) == Some(expected_creation_ticks)
}

fn run_ctrl_c(leader_pid: u32, leader_creation_ticks: u64) -> ExitCode {
    if leader_pid == 0
        || leader_pid == 4
        || leader_pid == std::process::id()
        || leader_creation_ticks == 0
    {
        return ExitCode::FAILURE;
    }

    // SAFETY: Requests only limited query + synchronize access (never `PROCESS_VM_READ`).
    let raw = match unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            leader_pid,
        )
    } {
        Ok(h) if !h.is_invalid() => h,
        _ => return ExitCode::FAILURE,
    };
    // SAFETY: `raw` is a validated owned process handle.
    let target = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    if !verify_target_alive_and_matching(&target, leader_creation_ticks) {
        return ExitCode::FAILURE;
    }

    // SAFETY: `GetCurrentProcess` returns a pseudo-handle.
    let Some(my_sid) = process_token_user_sid(unsafe { GetCurrentProcess() }) else {
        return ExitCode::FAILURE;
    };
    let Some(target_sid) = process_token_user_sid(HANDLE(target.as_raw_handle())) else {
        return ExitCode::FAILURE;
    };
    if !sids_equal(&my_sid, &target_sid) {
        return ExitCode::FAILURE;
    }

    // SAFETY: Detach from any inherited console and attach specifically to the verified leader PID.
    unsafe {
        let _ = FreeConsole();
        if AttachConsole(leader_pid).is_err() {
            return ExitCode::FAILURE;
        }
    }

    // Re-verify process identity and liveness AFTER attaching to its console.
    if !verify_target_alive_and_matching(&target, leader_creation_ticks) {
        // SAFETY: Always detach from the target console on abort.
        unsafe {
            let _ = FreeConsole();
        }
        return ExitCode::FAILURE;
    }

    // SAFETY: Ignore CTRL_C in this short-lived helper so `GenerateConsoleCtrlEvent` delivers
    // CTRL_C_EVENT only to the attached service console group and exits cleanly.
    let sent = unsafe {
        let _ = SetConsoleCtrlHandler(None, true);
        let result = GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0);
        let _ = FreeConsole();
        result.is_ok()
    };

    if sent {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn drain_overlapped_pipe_handle(pipe: OwnedHandle) {
    // SAFETY: Creates a private unnamed manual-reset event owned by this drain thread.
    let Ok(raw_event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        return;
    };
    if raw_event.is_invalid() {
        return;
    }
    // SAFETY: `raw_event` is a newly created owned kernel event handle.
    let event = unsafe { OwnedHandle::from_raw_handle(raw_event.0) };
    let mut buf = [0u8; 8_192];

    loop {
        // SAFETY: `event` is a valid manual-reset event handle.
        if unsafe { ResetEvent(HANDLE(event.as_raw_handle())) }.is_err() {
            break;
        }
        let mut overlapped = OVERLAPPED {
            // Setting bit 0 suppresses IOCP notification queueing on pipes previously registered
            // with DevOS's Tokio IOCP while still signaling `event` for `GetOverlappedResult`.
            hEvent: HANDLE(((event.as_raw_handle() as usize) | 1) as *mut c_void),
            ..Default::default()
        };
        let mut read_bytes = 0u32;
        // SAFETY: `pipe` was validated as `FILE_TYPE_PIPE` and `buf`/`overlapped` outlive the I/O wait.
        let read_res = unsafe {
            ReadFile(
                HANDLE(pipe.as_raw_handle()),
                Some(&mut buf),
                Some(&mut read_bytes),
                Some(&mut overlapped),
            )
        };
        match read_res {
            Ok(()) => {
                if read_bytes == 0 {
                    break;
                }
            }
            Err(err) if (err.code().0 as u32 & 0xFFFF) == ERROR_IO_PENDING.0 => {
                let mut transferred = 0u32;
                // SAFETY: Blocks until the pending overlapped `ReadFile` completes or pipe breaks.
                match unsafe {
                    GetOverlappedResult(
                        HANDLE(pipe.as_raw_handle()),
                        &overlapped,
                        &mut transferred,
                        true,
                    )
                } {
                    Ok(()) if transferred > 0 => {}
                    _ => break,
                }
            }
            Err(_) => break,
        }
    }
}

fn validate_inherited_pipe(raw_value: usize) -> Option<OwnedHandle> {
    if raw_value == 0 {
        return None;
    }
    let handle = HANDLE(raw_value as *mut c_void);
    if handle.is_invalid() {
        return None;
    }
    // SAFETY: `GetFileType` validates the handle is an open pipe before taking ownership.
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return None;
    }
    // SAFETY: Handle was inherited specifically for `--drain-pipes` and verified as `FILE_TYPE_PIPE`.
    Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn run_drain_pipes(stdout_raw: usize, stderr_raw: usize) -> ExitCode {
    let Some(stdout_pipe) = validate_inherited_pipe(stdout_raw) else {
        return ExitCode::FAILURE;
    };
    let Some(stderr_pipe) = validate_inherited_pipe(stderr_raw) else {
        return ExitCode::FAILURE;
    };

    let t_out = thread::spawn(move || drain_overlapped_pipe_handle(stdout_pipe));
    let t_err = thread::spawn(move || drain_overlapped_pipe_handle(stderr_pipe));
    let _ = t_out.join();
    let _ = t_err.join();
    let _ = size_of::<OVERLAPPED>();
    ExitCode::SUCCESS
}
