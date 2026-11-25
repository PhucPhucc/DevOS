use std::{
    ffi::{CString, OsString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    process::ExitCode,
};

pub const SHIM_ARGUMENT: &str = "--devos-service-shim";
pub const SHIM_PID_FD: RawFd = 3;
pub const SHIM_GATE_FD: RawFd = 4;
pub const SHIM_STATUS_FD: RawFd = 5;
pub const SHIM_CWD_FD: RawFd = 6;
pub const SHIM_ENV_FD: RawFd = 7;
pub const SHIM_STDOUT_FD: RawFd = 8;
pub const SHIM_STDERR_FD: RawFd = 9;
pub const SHIM_STDOUT_DRAIN_FD: RawFd = 10;
pub const SHIM_STDERR_DRAIN_FD: RawFd = 11;
pub const SHIM_FIRST_CLOSED_FD: u32 = 12;
pub const MAX_ENV_VARS: usize = 4_096;
pub const MAX_ENV_BYTES: usize = 256 * 1024;

pub const TAG_EXEC_OK: u8 = 1;
pub const TAG_EXEC_ERR: u8 = 2;
pub const TAG_LEADER_EXITED: u8 = 3;
pub const TAG_LEADER_SIGNALED: u8 = 4;
pub const STATUS_FRAME_LEN: usize = 9;
pub const CLOSE_RANGE_CLOEXEC_FLAG: i32 = 1 << 2;
pub const O_CLOEXEC_FLAG: i32 = 0o2000000;
pub const O_NONBLOCK_FLAG: i32 = 0o4000;

pub(crate) const PR_SET_CHILD_SUBREAPER: i32 = 36;
pub(crate) const F_GETFD: i32 = 1;
pub(crate) const F_SETFD: i32 = 2;
pub(crate) const F_GETFL: i32 = 3;
pub(crate) const F_SETFL: i32 = 4;
pub(crate) const FD_CLOEXEC: i32 = 1;
pub(crate) const SIGPIPE_NUM: i32 = 13;
pub(crate) const SIGCHLD_NUM: i32 = 17;
const SIG_DFL_FN: usize = 0;
const SIG_IGN_FN: usize = 1;
pub(crate) const EINTR_ERRNO: i32 = 4;
pub(crate) const EAGAIN_ERRNO: i32 = 11;
pub(crate) const WNOHANG_FLAG: i32 = 1;
pub(crate) const POLLIN_EVENTS: i16 = 0x0001;
pub(crate) const POLLERR_EVENTS: i16 = 0x0008;
pub(crate) const POLLHUP_EVENTS: i16 = 0x0010;
pub(crate) const POLLNVAL_EVENTS: i16 = 0x0020;
pub(crate) const SIG_BLOCK_HOW: i32 = 0;
pub(crate) const SIG_SETMASK_HOW: i32 = 2;
const DRAIN_CHUNKS_PER_TURN: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawPollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawSigSet {
    words: [u64; 16],
}

const _: () = {
    assert!(core::mem::size_of::<RawPollFd>() == 8);
    assert!(core::mem::align_of::<RawPollFd>() == 4);
    assert!(core::mem::size_of::<RawSigSet>() == 128);
    assert!(core::mem::align_of::<RawSigSet>() == 8);
};

unsafe extern "C" {
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn pipe2(pipefd: *mut i32, flags: i32) -> i32;
    fn fork() -> i32;
    fn execve(
        path: *const core::ffi::c_char,
        argv: *const *const core::ffi::c_char,
        envp: *const *const core::ffi::c_char,
    ) -> i32;
    fn fchdir(fd: i32) -> i32;
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn _exit(status: i32) -> !;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn getpid() -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn siginterrupt(sig: i32, flag: i32) -> i32;
    fn sigemptyset(set: *mut RawSigSet) -> i32;
    fn sigaddset(set: *mut RawSigSet, signum: i32) -> i32;
    fn sigdelset(set: *mut RawSigSet, signum: i32) -> i32;
    fn sigprocmask(how: i32, set: *const RawSigSet, oldset: *mut RawSigSet) -> i32;
    fn ppoll(
        fds: *mut RawPollFd,
        nfds: core::ffi::c_ulong,
        timeout_ts: *const core::ffi::c_void,
        sigmask: *const RawSigSet,
    ) -> i32;
    fn read(fd: i32, buf: *mut core::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const core::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn close_range(first: u32, last: u32, flags: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}

extern "C" fn on_sigchld(_sig: i32) {}

pub struct ShimRequest {
    pub executable: OsString,
    pub args: Vec<OsString>,
}

pub fn is_shim_request(mut arguments: impl Iterator<Item = OsString>) -> bool {
    let _ = arguments.next();
    arguments.next().as_deref() == Some(std::ffi::OsStr::new(SHIM_ARGUMENT))
}

pub fn parse_shim_request(mut arguments: impl Iterator<Item = OsString>) -> Option<ShimRequest> {
    let _program = arguments.next()?;
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new(SHIM_ARGUMENT)) {
        return None;
    }
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
        return None;
    }
    let executable = arguments.next()?;
    if executable.is_empty() {
        return None;
    }
    let args: Vec<OsString> = arguments.collect();
    Some(ShimRequest { executable, args })
}

pub fn encode_status_frame(tag: u8, value: i32, aux: i32) -> [u8; STATUS_FRAME_LEN] {
    let mut frame = [0u8; STATUS_FRAME_LEN];
    frame[0] = tag;
    frame[1..5].copy_from_slice(&value.to_ne_bytes());
    frame[5..9].copy_from_slice(&aux.to_ne_bytes());
    frame
}

pub fn decode_status_frame(frame: &[u8; STATUS_FRAME_LEN]) -> (u8, i32, i32) {
    let tag = frame[0];
    let value = i32::from_ne_bytes([frame[1], frame[2], frame[3], frame[4]]);
    let aux = i32::from_ne_bytes([frame[5], frame[6], frame[7], frame[8]]);
    (tag, value, aux)
}

/// Closes all open file descriptors in `[first_fd, u32::MAX]`.
///
/// # Safety
/// Must only be called in a fresh single-threaded worker or shim process before GTK or runtime
/// threads start, where no live Rust object (`OwnedFd`, `File`, etc.) owns any descriptor
/// `>= first_fd`.
pub unsafe fn close_extra_fds_from(first_fd: u32) -> bool {
    // SAFETY: Caller guarantees no Rust object owns descriptors in `[first_fd, u32::MAX]`.
    unsafe { close_range(first_fd, u32::MAX, 0) == 0 }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct EnvPayloadError;

/// Serializes target environment pairs into the bounded binary format read over `SHIM_ENV_FD`.
pub fn encode_env_payload(vars: &[(OsString, OsString)]) -> Result<Vec<u8>, EnvPayloadError> {
    if vars.len() > MAX_ENV_VARS {
        return Err(EnvPayloadError);
    }
    let count = u32::try_from(vars.len()).map_err(|_| EnvPayloadError)?;
    let mut payload = Vec::with_capacity(4 + vars.len().saturating_mul(16));
    payload.extend_from_slice(&count.to_le_bytes());

    for (key, value) in vars {
        let key_bytes = key.as_os_str().as_bytes();
        let val_bytes = value.as_os_str().as_bytes();
        if key_bytes.is_empty()
            || key_bytes.contains(&b'=')
            || key_bytes.contains(&0)
            || val_bytes.contains(&0)
        {
            return Err(EnvPayloadError);
        }
        let key_len = u32::try_from(key_bytes.len()).map_err(|_| EnvPayloadError)?;
        let val_len = u32::try_from(val_bytes.len()).map_err(|_| EnvPayloadError)?;
        let next_len = payload
            .len()
            .checked_add(8)
            .and_then(|n| n.checked_add(key_bytes.len()))
            .and_then(|n| n.checked_add(val_bytes.len()))
            .ok_or(EnvPayloadError)?;
        if next_len > MAX_ENV_BYTES {
            return Err(EnvPayloadError);
        }
        payload.extend_from_slice(&key_len.to_le_bytes());
        payload.extend_from_slice(key_bytes);
        payload.extend_from_slice(&val_len.to_le_bytes());
        payload.extend_from_slice(val_bytes);
    }

    Ok(payload)
}

/// Decodes and validates serialized environment entries from `SHIM_ENV_FD` into `KEY=VALUE` `CString`s.
pub fn decode_env_payload(bytes: &[u8]) -> Result<Vec<CString>, EnvPayloadError> {
    if bytes.len() > MAX_ENV_BYTES || bytes.len() < 4 {
        return Err(EnvPayloadError);
    }
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if count > MAX_ENV_VARS {
        return Err(EnvPayloadError);
    }

    let mut pos = 4usize;
    let mut env_cstrs = Vec::with_capacity(count);
    for _ in 0..count {
        let key_len_end = pos.checked_add(4).ok_or(EnvPayloadError)?;
        let key_len_bytes = bytes.get(pos..key_len_end).ok_or(EnvPayloadError)?;
        let key_len = u32::from_le_bytes([
            key_len_bytes[0],
            key_len_bytes[1],
            key_len_bytes[2],
            key_len_bytes[3],
        ]) as usize;
        pos = key_len_end;

        let key_end = pos.checked_add(key_len).ok_or(EnvPayloadError)?;
        let key_bytes = bytes.get(pos..key_end).ok_or(EnvPayloadError)?;
        if key_bytes.is_empty() || key_bytes.contains(&b'=') || key_bytes.contains(&0) {
            return Err(EnvPayloadError);
        }
        pos = key_end;

        let val_len_end = pos.checked_add(4).ok_or(EnvPayloadError)?;
        let val_len_bytes = bytes.get(pos..val_len_end).ok_or(EnvPayloadError)?;
        let val_len = u32::from_le_bytes([
            val_len_bytes[0],
            val_len_bytes[1],
            val_len_bytes[2],
            val_len_bytes[3],
        ]) as usize;
        pos = val_len_end;

        let val_end = pos.checked_add(val_len).ok_or(EnvPayloadError)?;
        let val_bytes = bytes.get(pos..val_end).ok_or(EnvPayloadError)?;
        if val_bytes.contains(&0) {
            return Err(EnvPayloadError);
        }
        pos = val_end;

        let mut entry = Vec::with_capacity(key_bytes.len() + 1 + val_bytes.len());
        entry.extend_from_slice(key_bytes);
        entry.push(b'=');
        entry.extend_from_slice(val_bytes);
        env_cstrs.push(CString::new(entry).map_err(|_| EnvPayloadError)?);
    }

    if pos != bytes.len() {
        return Err(EnvPayloadError);
    }
    Ok(env_cstrs)
}

fn read_and_decode_env(fd: RawFd) -> Result<Vec<CString>, EnvPayloadError> {
    // SAFETY: `fd` (`SHIM_ENV_FD`) is an open pipe read end passed solely to this shim and must
    // be drained and closed before `fork()`.
    let env_file = unsafe { File::from_raw_fd(fd) };
    let mut bytes = Vec::new();
    let read_res = env_file
        .take((MAX_ENV_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes);
    if read_res.is_err() || bytes.len() > MAX_ENV_BYTES {
        return Err(EnvPayloadError);
    }
    decode_env_payload(&bytes)
}

/// Executes the per-run child-subreaper shim, launches the approved target process, and reaps
/// all direct and adopted descendants.
///
/// # Safety
/// Must only be called in a fresh single-threaded process before GTK or runtime threads start,
/// after closing inherited descriptors `>= SHIM_FIRST_CLOSED_FD`, and with exclusive ownership of
/// descriptors `3..=11` (`SHIM_PID_FD..=SHIM_STDERR_DRAIN_FD`), as this function wraps them in
/// `OwnedFd`/`File` and invokes `fork()`.
pub unsafe fn run_shim(request: ShimRequest, descriptors_closed: bool) -> ExitCode {
    if !descriptors_closed {
        return ExitCode::from(111);
    }

    for stdio_fd in [0, 1, 2] {
        // SAFETY: Verify standard descriptors `0..=2` are open before `pipe2` so `err_fds`
        // cannot allocate `0`, `1`, or `2` and be clobbered by `dup2` before `execve`.
        if unsafe { fcntl(stdio_fd, F_GETFD) } < 0 {
            return ExitCode::from(113);
        }
    }

    // SAFETY: Ignore `SIGPIPE` so if DevOS closes the status pipe early (e.g. Leave running & quit
    // or crash), writing leader exit status yields `EPIPE` instead of terminating the subreaper.
    unsafe {
        signal(SIGPIPE_NUM, SIG_IGN_FN);
    }

    // SAFETY: Mark ONLY this per-run shim process as child subreaper for its subtree.
    if unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return ExitCode::from(112);
    }

    for fd in [
        SHIM_PID_FD,
        SHIM_GATE_FD,
        SHIM_STATUS_FD,
        SHIM_CWD_FD,
        SHIM_ENV_FD,
        SHIM_STDOUT_FD,
        SHIM_STDERR_FD,
        SHIM_STDOUT_DRAIN_FD,
        SHIM_STDERR_DRAIN_FD,
    ] {
        // SAFETY: Set `FD_CLOEXEC` on each shim descriptor as defense-in-depth.
        if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } < 0 {
            return ExitCode::from(113);
        }
    }

    for drain_fd in [SHIM_STDOUT_DRAIN_FD, SHIM_STDERR_DRAIN_FD] {
        // SAFETY: Ensure backup drain read ends are non-blocking so fallback drain never stalls.
        let flags = unsafe { fcntl(drain_fd, F_GETFL) };
        if flags < 0 || unsafe { fcntl(drain_fd, F_SETFL, flags | O_NONBLOCK_FLAG) } < 0 {
            return ExitCode::from(113);
        }
    }

    // SAFETY: Descriptors 3..=11 were explicitly passed to this shim by `ServiceSupervisor`.
    let pid_write = unsafe { OwnedFd::from_raw_fd(SHIM_PID_FD) };
    let gate_read = unsafe { OwnedFd::from_raw_fd(SHIM_GATE_FD) };
    let mut status_file = unsafe { File::from_raw_fd(SHIM_STATUS_FD) };
    let cwd_fd = unsafe { OwnedFd::from_raw_fd(SHIM_CWD_FD) };
    let stdout_write = unsafe { OwnedFd::from_raw_fd(SHIM_STDOUT_FD) };
    let stderr_write = unsafe { OwnedFd::from_raw_fd(SHIM_STDERR_FD) };
    let stdout_drain = unsafe { OwnedFd::from_raw_fd(SHIM_STDOUT_DRAIN_FD) };
    let stderr_drain = unsafe { OwnedFd::from_raw_fd(SHIM_STDERR_DRAIN_FD) };

    let Ok(env_cstrs) = read_and_decode_env(SHIM_ENV_FD) else {
        return ExitCode::from(114);
    };
    let mut envp_ptrs: Vec<*const core::ffi::c_char> =
        env_cstrs.iter().map(|s| s.as_ptr()).collect();
    envp_ptrs.push(core::ptr::null());

    let Ok(prog_cstr) = CString::new(request.executable.as_os_str().as_bytes()) else {
        return ExitCode::from(114);
    };
    let mut arg_cstrs = Vec::with_capacity(1 + request.args.len());
    arg_cstrs.push(prog_cstr.clone());
    for arg in &request.args {
        let Ok(cstr) = CString::new(arg.as_os_str().as_bytes()) else {
            return ExitCode::from(114);
        };
        arg_cstrs.push(cstr);
    }
    let mut argv_ptrs: Vec<*const core::ffi::c_char> =
        arg_cstrs.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(core::ptr::null());

    // Allocate an `O_CLOEXEC` pipe (guaranteed not to collide with 3..=6 or 8..=11) to
    // distinguish successful `execve` (0-byte EOF) from `execve` or pre-exec failure (4-byte errno).
    let mut err_fds = [0i32; 2];
    // SAFETY: `err_fds` is a valid 2-element `i32` array.
    if unsafe { pipe2(err_fds.as_mut_ptr(), O_CLOEXEC_FLAG) } != 0 {
        return ExitCode::from(115);
    }

    // SAFETY: `getpid()` is async-signal-safe and has no preconditions.
    let shim_pid = unsafe { getpid() } as u32;

    // SAFETY: All `CString` / `argv` / `envp` allocations completed before `fork()`. The child
    // branch uses only async-signal-safe functions (`close`, `signal`, `setpgid`, `getpid`,
    // `write`, `read`, `fchdir`, `dup2`, `close_range`, `execve`, `_exit`) and calls `execve`
    // directly so glibc never falls back to `/bin/sh` on `ENOEXEC`.
    let forked = unsafe { fork() };
    if forked < 0 {
        // SAFETY: `err_fds` holds two open pipe descriptors created by `pipe2` above.
        unsafe {
            let _ = close(err_fds[0]);
            let _ = close(err_fds[1]);
        }
        return ExitCode::from(116);
    }

    if forked == 0 {
        unsafe {
            let _ = close(err_fds[0]);
            let err_write = err_fds[1];

            signal(SIGPIPE_NUM, SIG_DFL_FN);
            if setpgid(0, 0) != 0 {
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                close_child_shim_fds();
                write_errno_and_exit(err_write, errno, 126);
            }

            let leader_pid = getpid() as u32;
            let mut handshake = [0u8; 8];
            handshake[..4].copy_from_slice(&shim_pid.to_ne_bytes());
            handshake[4..].copy_from_slice(&leader_pid.to_ne_bytes());

            let mut written = 0usize;
            while written < handshake.len() {
                let n = write(
                    SHIM_PID_FD,
                    handshake[written..].as_ptr().cast(),
                    handshake.len() - written,
                );
                if n < 0 {
                    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                    if errno == EINTR_ERRNO {
                        continue;
                    }
                    close_child_shim_fds();
                    write_errno_and_exit(err_write, errno, 126);
                }
                if n == 0 {
                    close_child_shim_fds();
                    write_errno_and_exit(err_write, 5, 126);
                }
                written += n as usize;
            }
            let _ = close(SHIM_PID_FD);

            let mut gate_byte = [0u8; 1];
            loop {
                let n = read(SHIM_GATE_FD, gate_byte.as_mut_ptr().cast(), 1);
                if n < 0 {
                    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                    if errno == EINTR_ERRNO {
                        continue;
                    }
                    close_child_shim_fds();
                    write_errno_and_exit(err_write, errno, 126);
                }
                let _ = close(SHIM_GATE_FD);
                if n == 0 || gate_byte[0] != b'1' {
                    close_child_shim_fds();
                    write_errno_and_exit(err_write, EINTR_ERRNO, 126);
                }
                break;
            }

            if fchdir(SHIM_CWD_FD) != 0 {
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                close_child_shim_fds();
                write_errno_and_exit(err_write, errno, 126);
            }

            if dup2(SHIM_STDOUT_FD, 1) < 0 {
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                close_child_shim_fds();
                write_errno_and_exit(err_write, errno, 126);
            }
            if dup2(SHIM_STDERR_FD, 2) < 0 {
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                close_child_shim_fds();
                write_errno_and_exit(err_write, errno, 126);
            }

            close_child_shim_fds();
            if close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC_FLAG) != 0 {
                let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
                write_errno_and_exit(err_write, errno, 126);
            }

            execve(prog_cstr.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(1);
            write_errno_and_exit(err_write, errno, 127);
        }
    }

    // SAFETY: Close the child's write end of `err_fds` in the parent shim so EOF signals `execve`.
    unsafe {
        let _ = close(err_fds[1]);
    }
    // SAFETY: `err_fds[0]` is an open pipe read end owned solely by the parent shim.
    let mut err_read = unsafe { File::from_raw_fd(err_fds[0]) };

    // CRITICAL: Drop child pipe write ends `8` (`stdout_write`) and `9` (`stderr_write`)
    // immediately after `fork()` so the subreaper shim NEVER blocks pipe EOF while waiting!
    // Live shim retains strictly `[0, 1, 2 (/dev/null), 5 (SHIM_STATUS_FD), 10, 11]`.
    drop(pid_write);
    drop(gate_read);
    drop(cwd_fd);
    drop(stdout_write);
    drop(stderr_write);

    let mut err_bytes = [0u8; 4];
    let mut read_total = 0usize;
    while read_total < err_bytes.len() {
        match err_read.read(&mut err_bytes[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    drop(err_read);

    let leader_pid = forked;
    if read_total > 0 {
        let errno = if read_total == 4 {
            i32::from_ne_bytes(err_bytes)
        } else {
            1
        };
        let frame = encode_status_frame(TAG_EXEC_ERR, errno, 0);
        let _ = status_file.write_all(&frame);
        let _ = status_file.flush();
        drop(status_file);
        drop(stdout_drain);
        drop(stderr_drain);
        reap_remaining_until_echild(None, None, None, None);
        return ExitCode::FAILURE;
    }

    let exec_ok = encode_status_frame(TAG_EXEC_OK, leader_pid, 0);
    if status_file.write_all(&exec_ok).is_err() || status_file.flush().is_err() {
        // DevOS already closed `status_read`; immediately enter fallback pipe-drain + reap mode.
        drop(status_file);
        reap_remaining_until_echild(
            Some(leader_pid),
            None,
            Some(stdout_drain),
            Some(stderr_drain),
        );
        return ExitCode::SUCCESS;
    }

    reap_remaining_until_echild(
        Some(leader_pid),
        Some(status_file),
        Some(stdout_drain),
        Some(stderr_drain),
    );
    ExitCode::SUCCESS
}

/// Closes fixed shim control/stdio descriptors inside the forked child before `execve` or error exit.
///
/// # Safety
/// Must only be called in the post-`fork()` child process before `execve` or `_exit`, where
/// descriptors `3..=11` belong exclusively to the shim handshake/stdio setup.
unsafe fn close_child_shim_fds() {
    for fd in [
        SHIM_PID_FD,
        SHIM_GATE_FD,
        SHIM_STATUS_FD,
        SHIM_CWD_FD,
        SHIM_STDOUT_FD,
        SHIM_STDERR_FD,
        SHIM_STDOUT_DRAIN_FD,
        SHIM_STDERR_DRAIN_FD,
    ] {
        // SAFETY: Closing an already-closed descriptor in this fixed range returns `EBADF` harmlessly.
        let _ = unsafe { close(fd) };
    }
}

/// Writes a 4-byte `errno` to `err_write` and terminates the post-`fork()` child via `_exit`.
///
/// # Safety
/// Must only be called in the post-`fork()` child with a valid `err_write` pipe descriptor; uses
/// only async-signal-safe `write`, `close`, and `_exit`.
unsafe fn write_errno_and_exit(err_write: RawFd, errno: i32, exit_code: i32) -> ! {
    let bytes = errno.to_ne_bytes();
    // SAFETY: `bytes` is a stack-allocated 4-byte array; `write`, `close`, and `_exit` are async-signal-safe.
    let _ = unsafe { write(err_write, bytes.as_ptr().cast(), bytes.len()) };
    let _ = unsafe { close(err_write) };
    unsafe { _exit(exit_code) }
}

fn reap_remaining_until_echild(
    leader_pid: Option<i32>,
    mut status_file: Option<File>,
    mut stdout_drain: Option<OwnedFd>,
    mut stderr_drain: Option<OwnedFd>,
) {
    let mut block_set = RawSigSet { words: [0; 16] };
    let mut unblocked_mask = RawSigSet { words: [0; 16] };
    // SAFETY: Installed strictly in the shim parent AFTER `fork()` so the target child's signal
    // handlers and mask remain untouched. `SIGCHLD` is blocked in the loop and atomically
    // unblocked inside `ppoll(..., NULL, &unblocked_mask)` so there are 0 extra FDs, 0 signal
    // races, and 0 idle wakeups/sec while waiting.
    unsafe {
        signal(SIGCHLD_NUM, on_sigchld as *const () as usize);
        let _ = siginterrupt(SIGCHLD_NUM, 1);
        let _ = sigemptyset(&mut block_set);
        let _ = sigaddset(&mut block_set, SIGCHLD_NUM);
        let _ = sigemptyset(&mut unblocked_mask);
        let _ = sigprocmask(SIG_BLOCK_HOW, &block_set, &mut unblocked_mask);
        let _ = sigdelset(&mut unblocked_mask, SIGCHLD_NUM);
    }

    let mut leader_reported = false;
    let mut draining = status_file.is_none();
    let mut scratch = [0u8; 4_096];

    loop {
        loop {
            let mut raw_status: i32 = 0;
            // SAFETY: Non-blocking `waitpid(-1, ..., WNOHANG)` reaps any exited direct or adopted child
            // while `SIGCHLD` is blocked.
            let pid = unsafe { waitpid(-1, &mut raw_status, WNOHANG_FLAG) };
            if pid < 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(EINTR_ERRNO) => continue,
                    _ => {
                        // SAFETY: `unblocked_mask` was initialized via `sigprocmask` above.
                        unsafe {
                            let _ = sigprocmask(
                                SIG_SETMASK_HOW,
                                &unblocked_mask,
                                core::ptr::null_mut(),
                            );
                        }
                        return;
                    }
                }
            }
            if pid == 0 {
                break;
            }
            if (raw_status & 0xff) == 0x7f {
                continue;
            }
            if !leader_reported && leader_pid == Some(pid) {
                leader_reported = true;
                if let Some(file) = status_file.as_mut() {
                    let frame = classify_wait_status(raw_status);
                    // Keep `status_file` (`fd 5`) open when the write succeeds so `POLLERR` continues
                    // tracking whether DevOS still holds `status_read` while outliving group children log!
                    if file.write_all(&frame).is_err() || file.flush().is_err() {
                        status_file = None;
                        draining = true;
                    }
                }
            }
        }

        if draining {
            drain_nonblocking_fd(&mut stdout_drain, &mut scratch);
            drain_nonblocking_fd(&mut stderr_drain, &mut scratch);
        }

        if draining && stdout_drain.is_none() && stderr_drain.is_none() {
            // Both streams hit EOF and `status_file` is closed; block in `waitpid` at 0% CPU until `ECHILD`.
            let mut raw_status: i32 = 0;
            // SAFETY: `raw_status` is a valid stack `i32`; blocking `waitpid(-1, ..., 0)` reaps adopted descendants.
            let pid = unsafe { waitpid(-1, &mut raw_status, 0) };
            if pid < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(EINTR_ERRNO) {
                    continue;
                }
                // SAFETY: `unblocked_mask` was initialized via `sigprocmask` at function entry.
                unsafe {
                    let _ = sigprocmask(SIG_SETMASK_HOW, &unblocked_mask, core::ptr::null_mut());
                }
                return;
            }
            if pid > 0 && (raw_status & 0xff) != 0x7f && !leader_reported && leader_pid == Some(pid)
            {
                leader_reported = true;
            }
            continue;
        }

        let mut pollfds = [
            RawPollFd {
                fd: -1,
                events: 0,
                revents: 0,
            },
            RawPollFd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        ];
        let mut nfds = 0usize;

        if !draining {
            if let Some(file) = status_file.as_ref() {
                // While DevOS holds `status_read`, NEVER poll or read `10`/`11` (steals 0 bytes, never delays EOF).
                // POSIX `ppoll` unconditionally reports `POLLERR` on a pipe write end as soon as all readers close.
                pollfds[0] = RawPollFd {
                    fd: file.as_raw_fd(),
                    events: 0,
                    revents: 0,
                };
                nfds = 1;
            } else {
                draining = true;
                continue;
            }
        } else {
            if let Some(fd) = stdout_drain.as_ref() {
                pollfds[nfds] = RawPollFd {
                    fd: fd.as_raw_fd(),
                    events: POLLIN_EVENTS,
                    revents: 0,
                };
                nfds += 1;
            }
            if let Some(fd) = stderr_drain.as_ref() {
                pollfds[nfds] = RawPollFd {
                    fd: fd.as_raw_fd(),
                    events: POLLIN_EVENTS,
                    revents: 0,
                };
                nfds += 1;
            }
        }

        if nfds == 0 {
            continue;
        }

        // SAFETY: `pollfds[..nfds]` contains valid open descriptors owned by this function, and
        // `unblocked_mask` atomically unblocks `SIGCHLD` during the infinite (`NULL`) wait.
        let rc = unsafe {
            ppoll(
                pollfds.as_mut_ptr(),
                nfds as core::ffi::c_ulong,
                core::ptr::null(),
                &unblocked_mask,
            )
        };
        if rc > 0 && !draining && (pollfds[0].revents & (POLLERR_EVENTS | POLLNVAL_EVENTS)) != 0 {
            status_file = None;
            draining = true;
        } else if rc > 0 && draining {
            // Check for hangup on drain descriptors so EOF is observed promptly.
            for pfd in &pollfds[..nfds] {
                if (pfd.revents & (POLLIN_EVENTS | POLLHUP_EVENTS | POLLERR_EVENTS)) != 0 {
                    drain_nonblocking_fd(&mut stdout_drain, &mut scratch);
                    drain_nonblocking_fd(&mut stderr_drain, &mut scratch);
                    break;
                }
            }
        }
    }
}

fn drain_nonblocking_fd(slot: &mut Option<OwnedFd>, scratch: &mut [u8; 4_096]) {
    let Some(fd) = slot.as_ref() else {
        return;
    };
    let raw = fd.as_raw_fd();
    for _ in 0..DRAIN_CHUNKS_PER_TURN {
        // SAFETY: `raw` is a valid non-blocking pipe read end and `scratch` is writable stack memory.
        let n = unsafe { read(raw, scratch.as_mut_ptr().cast(), scratch.len()) };
        if n > 0 {
            continue;
        }
        if n == 0 {
            *slot = None;
            return;
        }
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno == EINTR_ERRNO {
            continue;
        }
        if errno == EAGAIN_ERRNO {
            return;
        }
        *slot = None;
        return;
    }
}

fn classify_wait_status(raw_status: i32) -> [u8; STATUS_FRAME_LEN] {
    let termsig = raw_status & 0x7f;
    if termsig == 0 {
        let exit_code = (raw_status >> 8) & 0xff;
        encode_status_frame(TAG_LEADER_EXITED, exit_code, 0)
    } else {
        encode_status_frame(TAG_LEADER_SIGNALED, termsig, 0)
    }
}
