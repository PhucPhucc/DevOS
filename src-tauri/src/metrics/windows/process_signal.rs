use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::OnceLock,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, FILETIME, HANDLE,
            HWND, LPARAM, STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
        },
        Security::{
            CopySid, EqualSid, GetLengthSid, GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER,
            TokenSessionId, TokenUser,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
                OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
            PostMessageW, WM_CLOSE,
        },
    },
    core::BOOL,
};

use crate::{repositories::services::validation::display_text, services::ActiveOwnedServiceRun};

use super::{
    filetime_to_u64,
    processes::{
        ProcessKey, decode_utf16_z, is_nt_kernel_pseudo_process, query_process_image_basename,
        sanitize_process_name_bounded,
    },
};

const MAX_ANCESTOR_HOPS: usize = 64;
const MAX_SNAPSHOT_ENTRIES: usize = 65_536;
const MAX_TARGET_WINDOWS: usize = 1_024;
const POST_SIGNAL_EXIT_WAIT: Duration = Duration::from_millis(60);

const INTERNAL_DEVOS_HELPER_EXES: &[&str] = &[
    "msedgewebview2.exe",
    "devos.exe",
    "nvidia-smi.exe",
    "conhost.exe",
];

const CRITICAL_SESSION_EXES: &[&str] = &[
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "lsaiso.exe",
    "winlogon.exe",
    "dwm.exe",
    "fontdrvhost.exe",
    "sihost.exe",
    "taskhostw.exe",
    "explorer.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "textinputhost.exe",
    "ctfmon.exe",
    "svchost.exe",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProcessSignalAction {
    Terminate,
    Kill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProcessSignalOutcome {
    Sent,
    Cancelled,
    AlreadyExited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProcessSignalResult {
    pub outcome: ProcessSignalOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProcessSignalError {
    InvalidProcessId,
    ForeignOwner,
    ProtectedProcess(&'static str),
    ManagedByServices {
        service_name: String,
        project_name: String,
    },
    ActionInProgress,
    ReadFailed(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignalStrategy {
    GracefulCloseWindow,
    ImmediateTerminateNoWindow,
    ForceKill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowCloseOutcome {
    Posted,
    NoWindows,
    AlreadyExited,
    PostFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminateOutcome {
    Terminated,
    AlreadyExited,
}

pub(crate) trait SignalActionHandle: Send + 'static {
    fn has_exited(&self) -> Result<bool, ProcessSignalError>;
    fn has_visible_top_level_windows(&self, pid: u32) -> Result<Option<bool>, ProcessSignalError>;
    fn post_close_windows(&self, pid: u32) -> Result<WindowCloseOutcome, ProcessSignalError>;
    fn terminate_process(&self) -> Result<TerminateOutcome, ProcessSignalError>;
    fn wait_exited(&self, timeout: Duration) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetTokenInfo {
    pub(crate) user_sid: Vec<u8>,
    pub(crate) session_id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetQueryInfo {
    pub(crate) creation_ticks: u64,
    pub(crate) exited: bool,
    pub(crate) image_basename: Option<String>,
    pub(crate) token: Result<TargetTokenInfo, ProcessSignalError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SnapshotNode {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) exe_name: String,
}

pub(crate) enum OpenActionOutcome<H> {
    Ready(H),
    AlreadyExited,
}

pub(crate) trait WindowsSignalBackend {
    type Handle: SignalActionHandle;

    fn self_pid(&self) -> u32;
    fn current_user_sid(&self) -> Result<Vec<u8>, ProcessSignalError>;
    fn current_session_id(&self) -> Result<u32, ProcessSignalError>;
    fn sids_equal(&self, left: &[u8], right: &[u8]) -> bool;
    fn inspect_target(&self, pid: u32) -> Result<Option<TargetQueryInfo>, ProcessSignalError>;
    fn snapshot_processes(&self) -> Result<HashMap<u32, SnapshotNode>, ProcessSignalError>;
    fn process_creation_ticks(&self, pid: u32) -> Option<u64>;
    fn open_action_handle(
        &self,
        key: ProcessKey,
    ) -> Result<OpenActionOutcome<Self::Handle>, ProcessSignalError>;
}

pub(crate) struct Win32ActionHandle {
    handle: OwnedHandle,
}

impl SignalActionHandle for Win32ActionHandle {
    fn has_exited(&self) -> Result<bool, ProcessSignalError> {
        // SAFETY: `self.handle` is opened with `PROCESS_SYNCHRONIZE`.
        let wait = unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), 0) };
        if wait == WAIT_OBJECT_0 {
            Ok(true)
        } else if wait == WAIT_TIMEOUT {
            Ok(false)
        } else {
            Err(ProcessSignalError::ReadFailed(
                "Failed to check process exit state.",
            ))
        }
    }

    fn has_visible_top_level_windows(&self, pid: u32) -> Result<Option<bool>, ProcessSignalError> {
        if self.has_exited()? {
            return Ok(None);
        }
        let windows = collect_visible_top_level_windows(pid);
        if self.has_exited()? {
            return Ok(None);
        }
        Ok(Some(!windows.is_empty()))
    }

    fn post_close_windows(&self, pid: u32) -> Result<WindowCloseOutcome, ProcessSignalError> {
        if self.has_exited()? {
            return Ok(WindowCloseOutcome::AlreadyExited);
        }
        let windows = collect_visible_top_level_windows(pid);
        if self.has_exited()? {
            return Ok(WindowCloseOutcome::AlreadyExited);
        }
        if windows.is_empty() {
            return Ok(WindowCloseOutcome::NoWindows);
        }
        let mut posted = 0usize;
        for raw_hwnd in windows {
            if self.has_exited()? {
                return Ok(WindowCloseOutcome::AlreadyExited);
            }
            let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
            let mut owner_pid: u32 = 0;
            // SAFETY: Re-verifies window ownership while `self.handle` pins `pid` alive.
            let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
            if tid == 0 || owner_pid != pid || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                continue;
            }
            // SAFETY: Asynchronous `PostMessageW(WM_CLOSE)` never blocks on a hung target window.
            if unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok() {
                posted += 1;
            }
        }
        if posted > 0 {
            Ok(WindowCloseOutcome::Posted)
        } else if self.has_exited()? {
            Ok(WindowCloseOutcome::AlreadyExited)
        } else {
            Ok(WindowCloseOutcome::PostFailed)
        }
    }

    fn terminate_process(&self) -> Result<TerminateOutcome, ProcessSignalError> {
        // SAFETY: `self.handle` pins the verified process instance with `PROCESS_TERMINATE`.
        match unsafe { TerminateProcess(HANDLE(self.handle.as_raw_handle()), 1) } {
            Ok(()) => Ok(TerminateOutcome::Terminated),
            Err(err) if win32_code(&err) == ERROR_ACCESS_DENIED.0 => {
                // On Windows NT, `STATUS_PROCESS_IS_TERMINATING` maps to `ERROR_ACCESS_DENIED`
                // if the process entered kernel rundown between the liveness check and terminate.
                if self.wait_exited(POST_SIGNAL_EXIT_WAIT) || self.has_exited()? {
                    Ok(TerminateOutcome::AlreadyExited)
                } else {
                    Err(ProcessSignalError::ForeignOwner)
                }
            }
            Err(_) => Err(ProcessSignalError::ReadFailed(
                "Failed to terminate process.",
            )),
        }
    }

    fn wait_exited(&self, timeout: Duration) -> bool {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: `self.handle` has `PROCESS_SYNCHRONIZE` and waits at most `ms` milliseconds.
        let wait = unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), ms) };
        wait == WAIT_OBJECT_0
    }
}

struct Win32SignalBackend;

impl WindowsSignalBackend for Win32SignalBackend {
    type Handle = Win32ActionHandle;

    fn self_pid(&self) -> u32 {
        std::process::id()
    }

    fn current_user_sid(&self) -> Result<Vec<u8>, ProcessSignalError> {
        current_user_sid()
            .map(|sid| sid.to_vec())
            .ok_or(ProcessSignalError::ReadFailed(
                "Failed to inspect current user identity.",
            ))
    }

    fn current_session_id(&self) -> Result<u32, ProcessSignalError> {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
        let proc_handle = unsafe { GetCurrentProcess() };
        let token = open_token_query(proc_handle).map_err(|_| {
            ProcessSignalError::ReadFailed("Failed to inspect current session identity.")
        })?;
        read_token_session_id(HANDLE(token.as_raw_handle())).ok_or(ProcessSignalError::ReadFailed(
            "Failed to inspect current session identity.",
        ))
    }

    fn sids_equal(&self, left: &[u8], right: &[u8]) -> bool {
        win32_sids_equal(left, right)
    }

    fn inspect_target(&self, pid: u32) -> Result<Option<TargetQueryInfo>, ProcessSignalError> {
        // SAFETY: Requests `PROCESS_QUERY_LIMITED_INFORMATION` only (never `PROCESS_VM_READ`).
        let raw = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => handle,
            Err(err) => {
                let code = win32_code(&err);
                return if code == ERROR_INVALID_PARAMETER.0 {
                    Ok(None)
                } else if code == ERROR_ACCESS_DENIED.0 {
                    Err(ProcessSignalError::ForeignOwner)
                } else {
                    Err(ProcessSignalError::ReadFailed(
                        "Failed to open process handle.",
                    ))
                };
            }
        };
        if raw.is_invalid() {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to open process handle.",
            ));
        }
        // SAFETY: `raw` is a validated owned process handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let Some((creation_ticks, exited)) = read_times_and_exited(&handle)? else {
            return Ok(None);
        };
        if exited {
            return Ok(Some(TargetQueryInfo {
                creation_ticks,
                exited: true,
                image_basename: None,
                token: Err(ProcessSignalError::ReadFailed("Process already exited.")),
            }));
        }
        let image_basename = query_process_image_basename(&handle);
        let token = match open_token_query(HANDLE(handle.as_raw_handle())) {
            Ok(tok) => {
                let tok_h = HANDLE(tok.as_raw_handle());
                match (read_token_user_sid(tok_h), read_token_session_id(tok_h)) {
                    (Some(user_sid), Some(session_id)) => Ok(TargetTokenInfo {
                        user_sid,
                        session_id,
                    }),
                    _ => Err(ProcessSignalError::ReadFailed(
                        "Failed to inspect process security token.",
                    )),
                }
            }
            Err(err) => Err(err),
        };
        Ok(Some(TargetQueryInfo {
            creation_ticks,
            exited: false,
            image_basename,
            token,
        }))
    }

    fn snapshot_processes(&self) -> Result<HashMap<u32, SnapshotNode>, ProcessSignalError> {
        // SAFETY: `CreateToolhelp32Snapshot` takes a point-in-time process table snapshot.
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|_| {
            ProcessSignalError::ReadFailed("Failed to inspect running process tree.")
        })?;
        if raw.is_invalid() {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to inspect running process tree.",
            ));
        }
        // SAFETY: `raw` was validated non-null and not `INVALID_HANDLE_VALUE`.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut nodes = HashMap::new();
        let mut first = true;
        let mut count = 0usize;
        loop {
            if count >= MAX_SNAPSHOT_ENTRIES {
                return Err(ProcessSignalError::ReadFailed(
                    "Process table exceeded safety bound during verification.",
                ));
            }
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let res = if first {
                first = false;
                // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized.
                unsafe { Process32FirstW(HANDLE(snapshot.as_raw_handle()), &mut entry) }
            } else {
                // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized.
                unsafe { Process32NextW(HANDLE(snapshot.as_raw_handle()), &mut entry) }
            };
            match res {
                Ok(()) => {
                    count += 1;
                    let pid = entry.th32ProcessID;
                    nodes.insert(
                        pid,
                        SnapshotNode {
                            pid,
                            ppid: entry.th32ParentProcessID,
                            exe_name: decode_utf16_z(&entry.szExeFile),
                        },
                    );
                }
                Err(err) if win32_code(&err) == ERROR_NO_MORE_FILES.0 => break,
                Err(_) => {
                    return Err(ProcessSignalError::ReadFailed(
                        "Failed to inspect running process tree.",
                    ));
                }
            }
        }
        Ok(nodes)
    }

    fn process_creation_ticks(&self, pid: u32) -> Option<u64> {
        if pid == 0 || pid == 4 {
            return None;
        }
        // SAFETY: Requests `PROCESS_QUERY_LIMITED_INFORMATION` only (never `PROCESS_VM_READ`).
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        if raw.is_invalid() {
            return None;
        }
        // SAFETY: `raw` is a validated owned process handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let (creation_ticks, exited) = read_times_and_exited(&handle).ok()??;
        (!exited && creation_ticks > 0).then_some(creation_ticks)
    }

    fn open_action_handle(
        &self,
        key: ProcessKey,
    ) -> Result<OpenActionOutcome<Self::Handle>, ProcessSignalError> {
        let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        // SAFETY: Pins the target process via a kernel handle without `PROCESS_VM_READ`.
        let raw = match unsafe { OpenProcess(access, false, key.pid) } {
            Ok(handle) => handle,
            Err(err) => {
                let code = win32_code(&err);
                return if code == ERROR_INVALID_PARAMETER.0 {
                    Ok(OpenActionOutcome::AlreadyExited)
                } else if code == ERROR_ACCESS_DENIED.0 {
                    // Check whether the process exited between inspect and open_action_handle.
                    if self.process_creation_ticks(key.pid) != Some(key.start_time_ticks) {
                        Ok(OpenActionOutcome::AlreadyExited)
                    } else {
                        Err(ProcessSignalError::ForeignOwner)
                    }
                } else {
                    Err(ProcessSignalError::ReadFailed(
                        "Failed to open process handle.",
                    ))
                };
            }
        };
        if raw.is_invalid() {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to open process handle.",
            ));
        }
        // SAFETY: `raw` is a validated owned process handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let Some((creation_ticks, exited)) = read_times_and_exited(&handle)? else {
            return Ok(OpenActionOutcome::AlreadyExited);
        };
        if exited || creation_ticks != key.start_time_ticks {
            return Ok(OpenActionOutcome::AlreadyExited);
        }
        let action_handle = Win32ActionHandle { handle };
        if action_handle.has_exited()? {
            return Ok(OpenActionOutcome::AlreadyExited);
        }
        Ok(OpenActionOutcome::Ready(action_handle))
    }
}

pub(crate) struct PreparedProcessSignal<H = Win32ActionHandle> {
    key: ProcessKey,
    strategy: SignalStrategy,
    sanitized_name: String,
    handle: H,
}

pub(crate) enum PrepareOutcome<H = Win32ActionHandle> {
    Ready(PreparedProcessSignal<H>),
    AlreadyExited,
}

/// Parses a strict canonical `"<pid>:<starttime>"` process identity and guards PID 1 and PID 4.
pub(crate) fn parse_process_identity(id: &str) -> Result<ProcessKey, ProcessSignalError> {
    let (pid_str, starttime_str) = id
        .split_once(':')
        .ok_or(ProcessSignalError::InvalidProcessId)?;
    let pid = parse_canonical_u32(pid_str).ok_or(ProcessSignalError::InvalidProcessId)?;
    let start_time_ticks =
        parse_canonical_u64(starttime_str).ok_or(ProcessSignalError::InvalidProcessId)?;
    if pid == 1 {
        return Err(ProcessSignalError::ProtectedProcess(
            "PID 1 (init/systemd) cannot be signaled.",
        ));
    }
    if pid == 4 {
        return Err(ProcessSignalError::ProtectedProcess(
            "System kernel process (PID 4) cannot be signaled.",
        ));
    }
    Ok(ProcessKey {
        pid,
        start_time_ticks,
    })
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

impl PreparedProcessSignal<Win32ActionHandle> {
    pub(crate) fn prepare(
        key: ProcessKey,
        action: ProcessSignalAction,
        owned_runs: &[ActiveOwnedServiceRun],
    ) -> Result<PrepareOutcome<Win32ActionHandle>, ProcessSignalError> {
        Self::prepare_with_backend(key, action, owned_runs, &Win32SignalBackend)
    }
}

impl<H: SignalActionHandle> PreparedProcessSignal<H> {
    #[cfg(test)]
    pub(crate) fn strategy(&self) -> SignalStrategy {
        self.strategy
    }

    pub(crate) fn prepare_with_backend<B: WindowsSignalBackend<Handle = H>>(
        key: ProcessKey,
        action: ProcessSignalAction,
        owned_runs: &[ActiveOwnedServiceRun],
        backend: &B,
    ) -> Result<PrepareOutcome<H>, ProcessSignalError> {
        if key.pid == 0 || key.start_time_ticks == 0 {
            return Err(ProcessSignalError::InvalidProcessId);
        }
        if key.pid == 1 {
            return Err(ProcessSignalError::ProtectedProcess(
                "PID 1 (init/systemd) cannot be signaled.",
            ));
        }
        if key.pid == 4 {
            return Err(ProcessSignalError::ProtectedProcess(
                "System kernel process (PID 4) cannot be signaled.",
            ));
        }

        let self_pid = backend.self_pid();
        if key.pid == self_pid {
            return Err(ProcessSignalError::ProtectedProcess(
                "DevOS cannot terminate itself.",
            ));
        }

        if let Some((service_name, project_name)) = match_owned_service(key, owned_runs) {
            return Err(ProcessSignalError::ManagedByServices {
                service_name,
                project_name,
            });
        }

        let Some(target) = backend.inspect_target(key.pid)? else {
            return Ok(PrepareOutcome::AlreadyExited);
        };

        // Compare `(creation_ticks, exited)` BEFORE checking SID/session so exited or
        // recycled system PIDs return `AlreadyExited` cleanly.
        if target.exited || target.creation_ticks != key.start_time_ticks {
            return Ok(PrepareOutcome::AlreadyExited);
        }

        let token = target.token?;
        let my_sid = backend.current_user_sid()?;
        if !backend.sids_equal(&token.user_sid, &my_sid) {
            return Err(ProcessSignalError::ForeignOwner);
        }

        let my_session_id = backend.current_session_id()?;
        if token.session_id == 0 || token.session_id != my_session_id {
            return Err(ProcessSignalError::ProtectedProcess(
                "Only processes in the current desktop session can be signaled.",
            ));
        }

        let snapshot = backend.snapshot_processes()?;
        let Some(target_node) = snapshot.get(&key.pid) else {
            if backend.process_creation_ticks(key.pid) != Some(key.start_time_ticks) {
                return Ok(PrepareOutcome::AlreadyExited);
            }
            return Err(ProcessSignalError::ReadFailed(
                "Failed to inspect running process tree.",
            ));
        };

        if is_nt_kernel_pseudo_process(key.pid, target_node.ppid, &target_node.exe_name)
            || target
                .image_basename
                .as_deref()
                .is_some_and(|name| is_nt_kernel_pseudo_process(key.pid, target_node.ppid, name))
        {
            return Err(ProcessSignalError::ProtectedProcess(
                "System kernel processes cannot be signaled.",
            ));
        }

        let is_critical = is_critical_session_exe(&target_node.exe_name)
            || target
                .image_basename
                .as_deref()
                .is_some_and(is_critical_session_exe);
        if is_critical {
            return Err(ProcessSignalError::ProtectedProcess(
                "Critical desktop session and compositor processes cannot be terminated.",
            ));
        }

        let self_creation_ticks =
            backend
                .process_creation_ticks(self_pid)
                .ok_or(ProcessSignalError::ReadFailed(
                    "Failed to inspect DevOS process state.",
                ))?;
        let self_node = snapshot
            .get(&self_pid)
            .ok_or(ProcessSignalError::ReadFailed(
                "Failed to inspect DevOS process state.",
            ))?;

        check_target_lineage(
            backend,
            &snapshot,
            self_pid,
            self_creation_ticks,
            key,
            target_node,
            owned_runs,
        )?;

        check_self_ancestors(backend, &snapshot, self_node, self_creation_ticks, key)?;

        let sanitized_name = target
            .image_basename
            .as_deref()
            .and_then(sanitize_process_name_bounded)
            .or_else(|| sanitize_process_name_bounded(&target_node.exe_name))
            .ok_or(ProcessSignalError::ReadFailed(
                "Process name could not be inspected safely.",
            ))?;

        let action_handle = match backend.open_action_handle(key)? {
            OpenActionOutcome::Ready(handle) => handle,
            OpenActionOutcome::AlreadyExited => return Ok(PrepareOutcome::AlreadyExited),
        };

        let strategy = match action {
            ProcessSignalAction::Kill => SignalStrategy::ForceKill,
            ProcessSignalAction::Terminate => {
                match action_handle.has_visible_top_level_windows(key.pid)? {
                    None => return Ok(PrepareOutcome::AlreadyExited),
                    Some(true) => SignalStrategy::GracefulCloseWindow,
                    Some(false) => SignalStrategy::ImmediateTerminateNoWindow,
                }
            }
        };

        Ok(PrepareOutcome::Ready(PreparedProcessSignal {
            key,
            strategy,
            sanitized_name,
            handle: action_handle,
        }))
    }

    /// Returns `(title, instruction, content, confirm_label, is_warning)` as sanitized plain text.
    pub(crate) fn confirmation(&self) -> (&'static str, String, String, &'static str, bool) {
        let name = display_text(&self.sanitized_name);
        let pid = self.key.pid;
        match self.strategy {
            SignalStrategy::GracefulCloseWindow => (
                "End process",
                format!("End process \"{name}\" (PID {pid})?"),
                format!(
                    "DevOS will send a close request (WM_CLOSE) to \"{name}\" (PID {pid}). Unsaved work in this application may be lost."
                ),
                "End process",
                false,
            ),
            SignalStrategy::ImmediateTerminateNoWindow => (
                "End process",
                format!("End process \"{name}\" (PID {pid})?"),
                format!(
                    "\"{name}\" (PID {pid}) has no open window to receive a close request, so Windows will terminate it immediately. Unsaved state in this process will be lost."
                ),
                "End process",
                true,
            ),
            SignalStrategy::ForceKill => (
                "Force kill process",
                format!("Force kill \"{name}\" (PID {pid})?"),
                format!(
                    "DevOS will immediately terminate \"{name}\" (PID {pid}). Unsaved work will be lost."
                ),
                "Force kill",
                true,
            ),
        }
    }

    /// Executes the confirmed action exclusively against the pinned kernel process handle.
    pub(crate) fn execute(self) -> Result<ProcessSignalResult, ProcessSignalError> {
        if self.handle.has_exited()? {
            return Ok(ProcessSignalResult {
                outcome: ProcessSignalOutcome::AlreadyExited,
                message: None,
            });
        }
        let name = display_text(&self.sanitized_name);
        let pid = self.key.pid;

        match self.strategy {
            SignalStrategy::GracefulCloseWindow => match self.handle.post_close_windows(pid)? {
                WindowCloseOutcome::Posted => {
                    let _ = self.handle.wait_exited(POST_SIGNAL_EXIT_WAIT);
                    Ok(ProcessSignalResult {
                        outcome: ProcessSignalOutcome::Sent,
                        message: Some(format!(
                            "Sent close request (WM_CLOSE) to {name} (PID {pid})."
                        )),
                    })
                }
                WindowCloseOutcome::AlreadyExited => Ok(ProcessSignalResult {
                    outcome: ProcessSignalOutcome::AlreadyExited,
                    message: None,
                }),
                WindowCloseOutcome::NoWindows => Err(ProcessSignalError::ReadFailed(
                    "The process no longer has an open window to close. Use Force kill if it is still running.",
                )),
                WindowCloseOutcome::PostFailed => Err(ProcessSignalError::ReadFailed(
                    "Could not send close request (WM_CLOSE) to the process window. Use Force kill if needed.",
                )),
            },
            SignalStrategy::ImmediateTerminateNoWindow | SignalStrategy::ForceKill => {
                match self.handle.terminate_process()? {
                    TerminateOutcome::Terminated => {
                        let _ = self.handle.wait_exited(POST_SIGNAL_EXIT_WAIT);
                        Ok(ProcessSignalResult {
                            outcome: ProcessSignalOutcome::Sent,
                            message: Some(format!("Terminated {name} (PID {pid}).")),
                        })
                    }
                    TerminateOutcome::AlreadyExited => Ok(ProcessSignalResult {
                        outcome: ProcessSignalOutcome::AlreadyExited,
                        message: None,
                    }),
                }
            }
        }
    }
}

fn match_owned_service(
    key: ProcessKey,
    owned_runs: &[ActiveOwnedServiceRun],
) -> Option<(String, String)> {
    for run in owned_runs {
        let is_leader =
            run.leader_pid == Some(key.pid) && run.leader_starttime == Some(key.start_time_ticks);
        if is_leader || run.known_pids.contains(&(key.pid, key.start_time_ticks)) {
            return Some((run.service_name.clone(), run.project_name.clone()));
        }
    }
    None
}

fn exe_basename(raw: &str) -> &str {
    raw.rsplit(['\\', '/']).next().unwrap_or(raw).trim()
}

pub(crate) fn is_internal_devos_helper_exe(raw: &str) -> bool {
    let base = exe_basename(raw);
    INTERNAL_DEVOS_HELPER_EXES
        .iter()
        .any(|candidate| base.eq_ignore_ascii_case(candidate))
}

pub(crate) fn is_critical_session_exe(raw: &str) -> bool {
    let base = exe_basename(raw);
    CRITICAL_SESSION_EXES
        .iter()
        .any(|candidate| base.eq_ignore_ascii_case(candidate))
}

fn check_target_lineage<B: WindowsSignalBackend>(
    backend: &B,
    snapshot: &HashMap<u32, SnapshotNode>,
    self_pid: u32,
    self_creation_ticks: u64,
    key: ProcessKey,
    target_node: &SnapshotNode,
    owned_runs: &[ActiveOwnedServiceRun],
) -> Result<(), ProcessSignalError> {
    if target_node.ppid == self_pid && self_creation_ticks <= key.start_time_ticks {
        return Err(ProcessSignalError::ProtectedProcess(
            "DevOS helper and WebView2 subprocesses cannot be terminated directly.",
        ));
    }

    let mut visited = HashSet::new();
    visited.insert(key.pid);
    let mut current_pid = target_node.ppid;
    let mut child_creation_ticks = key.start_time_ticks;

    for _hop in 0..MAX_ANCESTOR_HOPS {
        if current_pid == 0 || current_pid == 4 || !visited.insert(current_pid) {
            break;
        }
        let Some(anc_node) = snapshot.get(&current_pid) else {
            break;
        };
        let Some(anc_creation) = backend.process_creation_ticks(current_pid) else {
            break;
        };
        if anc_creation > child_creation_ticks {
            // Parent PID was recycled after the child process started.
            break;
        }
        if let Some((service_name, project_name)) = match_owned_service(
            ProcessKey {
                pid: current_pid,
                start_time_ticks: anc_creation,
            },
            owned_runs,
        ) {
            return Err(ProcessSignalError::ManagedByServices {
                service_name,
                project_name,
            });
        }
        if anc_node.ppid == self_pid {
            if self_creation_ticks <= anc_creation
                && is_internal_devos_helper_exe(&anc_node.exe_name)
            {
                return Err(ProcessSignalError::ProtectedProcess(
                    "DevOS helper and WebView2 subprocesses cannot be terminated directly.",
                ));
            }
            break;
        }
        child_creation_ticks = anc_creation;
        current_pid = anc_node.ppid;
    }

    Ok(())
}

fn check_self_ancestors<B: WindowsSignalBackend>(
    backend: &B,
    snapshot: &HashMap<u32, SnapshotNode>,
    self_node: &SnapshotNode,
    self_creation_ticks: u64,
    target: ProcessKey,
) -> Result<(), ProcessSignalError> {
    let mut visited = HashSet::new();
    visited.insert(self_node.pid);
    let mut current_pid = self_node.ppid;
    let mut child_creation_ticks = self_creation_ticks;

    for _hop in 0..MAX_ANCESTOR_HOPS {
        if current_pid == 0 || current_pid == 4 || !visited.insert(current_pid) {
            break;
        }
        let Some(anc_node) = snapshot.get(&current_pid) else {
            break;
        };
        let Some(anc_creation) = backend.process_creation_ticks(current_pid) else {
            break;
        };
        if anc_creation > child_creation_ticks {
            // Ancestor PID was recycled after its child started.
            break;
        }
        if current_pid == target.pid && anc_creation == target.start_time_ticks {
            return Err(ProcessSignalError::ProtectedProcess(
                "Parent session and terminal processes hosting DevOS cannot be terminated.",
            ));
        }
        child_creation_ticks = anc_creation;
        current_pid = anc_node.ppid;
    }

    Ok(())
}

fn win32_code(err: &windows::core::Error) -> u32 {
    err.code().0 as u32 & 0xFFFF
}

fn read_times_and_exited(handle: &OwnedHandle) -> Result<Option<(u64, bool)>, ProcessSignalError> {
    let h = HANDLE(handle.as_raw_handle());
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `h` has `PROCESS_QUERY_LIMITED_INFORMATION` and all pointers are valid.
    if let Err(err) =
        unsafe { GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user) }
    {
        let code = win32_code(&err);
        return if code == ERROR_INVALID_PARAMETER.0 {
            Ok(None)
        } else if code == ERROR_ACCESS_DENIED.0 {
            Err(ProcessSignalError::ForeignOwner)
        } else {
            Err(ProcessSignalError::ReadFailed(
                "Failed to inspect process times.",
            ))
        };
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `h` has `PROCESS_QUERY_LIMITED_INFORMATION` and `exit_code` is writable.
    if let Err(err) = unsafe { GetExitCodeProcess(h, &mut exit_code) } {
        let code = win32_code(&err);
        return if code == ERROR_INVALID_PARAMETER.0 {
            Ok(None)
        } else if code == ERROR_ACCESS_DENIED.0 {
            Err(ProcessSignalError::ForeignOwner)
        } else {
            Err(ProcessSignalError::ReadFailed(
                "Failed to inspect process exit state.",
            ))
        };
    }
    let creation_ticks = filetime_to_u64(creation);
    let exited = filetime_to_u64(exit) != 0 || exit_code != STILL_ACTIVE.0 as u32;
    Ok(Some((creation_ticks, exited)))
}

fn open_token_query(process: HANDLE) -> Result<OwnedHandle, ProcessSignalError> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `process` is a valid process handle and `raw_token` receives the token handle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw_token) }.map_err(|err| {
        if win32_code(&err) == ERROR_ACCESS_DENIED.0 {
            ProcessSignalError::ForeignOwner
        } else {
            ProcessSignalError::ReadFailed("Failed to inspect process security token.")
        }
    })?;
    if raw_token.is_invalid() {
        return Err(ProcessSignalError::ReadFailed(
            "Failed to inspect process security token.",
        ));
    }
    // SAFETY: `OpenProcessToken` succeeded with a valid non-null handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw_token.0) })
}

fn current_user_sid() -> Option<&'static [u8]> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    SID.get_or_init(|| {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
        let proc_handle = unsafe { GetCurrentProcess() };
        let token = open_token_query(proc_handle).ok()?;
        read_token_user_sid(HANDLE(token.as_raw_handle()))
    })
    .as_deref()
}

fn read_token_user_sid(token: HANDLE) -> Option<Vec<u8>> {
    let mut needed: u32 = 0;
    // SAFETY: First call queries required byte length for `TokenUser`.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 || needed as usize > 16 * 1_024 {
        return None;
    }
    let words = (needed as usize).div_ceil(size_of::<u64>());
    let mut buf = vec![0u64; words];
    let byte_len = (words * size_of::<u64>()) as u32;
    // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes for `TOKEN_USER`.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            byte_len,
            &mut needed,
        )
    }
    .ok()?;
    // SAFETY: `GetTokenInformation(TokenUser)` initializes `TOKEN_USER` at buffer start.
    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid_ptr = token_user.User.Sid;
    if sid_ptr.0.is_null() {
        return None;
    }
    // SAFETY: `sid_ptr` points inside `buf` and is a valid SID returned by `GetTokenInformation`.
    let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
    if sid_len == 0 || sid_len > 1_024 {
        return None;
    }
    let mut sid_bytes = vec![0u8; sid_len];
    // SAFETY: `sid_bytes` has length `sid_len` returned by `GetLengthSid`.
    unsafe { CopySid(sid_len as u32, PSID(sid_bytes.as_mut_ptr().cast()), sid_ptr) }.ok()?;
    Some(sid_bytes)
}

fn read_token_session_id(token: HANDLE) -> Option<u32> {
    let mut session_id: u32 = 0;
    let mut returned: u32 = 0;
    // SAFETY: `session_id` is a valid mutable `u32` for `TokenSessionId` (`DWORD`).
    unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&raw mut session_id).cast()),
            size_of::<u32>() as u32,
            &mut returned,
        )
    }
    .ok()?;
    (returned as usize == size_of::<u32>()).then_some(session_id)
}

fn win32_sids_equal(left: &[u8], right: &[u8]) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    // SAFETY: Both slices hold copied valid SIDs from `CopySid`.
    unsafe {
        EqualSid(
            PSID(left.as_ptr().cast_mut().cast()),
            PSID(right.as_ptr().cast_mut().cast()),
        )
    }
    .is_ok()
}

struct EnumWindowsState {
    target_pid: u32,
    windows: Vec<isize>,
}

fn is_ignored_system_window_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    // SAFETY: `buf` is a writable UTF-16 buffer of length 64.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 {
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
    class_name.eq_ignore_ascii_case("IME") || class_name.eq_ignore_ascii_case("MSCTFIME UI")
}

unsafe extern "system" fn collect_pid_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 {
        return BOOL(0);
    }
    // SAFETY: `lparam` points to stack-owned `EnumWindowsState` valid during `EnumWindows`.
    let state = unsafe { &mut *(lparam.0 as *mut EnumWindowsState) };
    if state.windows.len() >= MAX_TARGET_WINDOWS {
        return BOOL(0);
    }
    let mut owner_pid: u32 = 0;
    // SAFETY: Read-only window owner PID lookup.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
    if tid == 0 || owner_pid != state.target_pid {
        return BOOL(1);
    }
    // SAFETY: Read-only window validity and visibility checks.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    if is_ignored_system_window_class(hwnd) {
        return BOOL(1);
    }
    state.windows.push(hwnd.0 as isize);
    BOOL(1)
}

fn collect_visible_top_level_windows(pid: u32) -> Vec<isize> {
    let mut state = EnumWindowsState {
        target_pid: pid,
        windows: Vec::new(),
    };
    let ptr = (&raw mut state) as isize;
    // SAFETY: `state` remains alive on the stack for the entire synchronous `EnumWindows` call.
    let _ = unsafe { EnumWindows(Some(collect_pid_windows_cb), LPARAM(ptr)) };
    state.windows
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    use super::*;

    struct MockActionHandle {
        exited: bool,
        has_windows: Option<bool>,
        close_outcome: WindowCloseOutcome,
        terminate_outcome: Result<TerminateOutcome, ProcessSignalError>,
        close_calls: Arc<AtomicUsize>,
        terminate_calls: Arc<AtomicUsize>,
    }

    impl MockActionHandle {
        fn alive(has_windows: bool) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let close_calls = Arc::new(AtomicUsize::new(0));
            let terminate_calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    exited: false,
                    has_windows: Some(has_windows),
                    close_outcome: WindowCloseOutcome::Posted,
                    terminate_outcome: Ok(TerminateOutcome::Terminated),
                    close_calls: Arc::clone(&close_calls),
                    terminate_calls: Arc::clone(&terminate_calls),
                },
                close_calls,
                terminate_calls,
            )
        }
    }

    impl SignalActionHandle for MockActionHandle {
        fn has_exited(&self) -> Result<bool, ProcessSignalError> {
            Ok(self.exited)
        }

        fn has_visible_top_level_windows(
            &self,
            _pid: u32,
        ) -> Result<Option<bool>, ProcessSignalError> {
            Ok(self.has_windows)
        }

        fn post_close_windows(&self, _pid: u32) -> Result<WindowCloseOutcome, ProcessSignalError> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.close_outcome)
        }

        fn terminate_process(&self) -> Result<TerminateOutcome, ProcessSignalError> {
            self.terminate_calls.fetch_add(1, Ordering::SeqCst);
            self.terminate_outcome.clone()
        }

        fn wait_exited(&self, _timeout: Duration) -> bool {
            false
        }
    }

    struct MockBackend {
        self_pid: u32,
        my_sid: Vec<u8>,
        my_session_id: u32,
        targets: HashMap<u32, Result<Option<TargetQueryInfo>, ProcessSignalError>>,
        snapshot: HashMap<u32, SnapshotNode>,
        creations: HashMap<u32, u64>,
        action_factory: Box<
            dyn Fn(ProcessKey) -> Result<OpenActionOutcome<MockActionHandle>, ProcessSignalError>,
        >,
    }

    impl MockBackend {
        fn base() -> Self {
            let mut snapshot = HashMap::new();
            let mut creations = HashMap::new();
            // Ancestor chain: WindowsTerminal.exe (200) -> pwsh.exe (300) -> devos.exe (500)
            snapshot.insert(
                200,
                SnapshotNode {
                    pid: 200,
                    ppid: 4,
                    exe_name: "WindowsTerminal.exe".into(),
                },
            );
            snapshot.insert(
                300,
                SnapshotNode {
                    pid: 300,
                    ppid: 200,
                    exe_name: "pwsh.exe".into(),
                },
            );
            snapshot.insert(
                500,
                SnapshotNode {
                    pid: 500,
                    ppid: 300,
                    exe_name: "devos.exe".into(),
                },
            );
            // Independent user app: worker.exe (900) under explorer.exe (100)
            snapshot.insert(
                100,
                SnapshotNode {
                    pid: 100,
                    ppid: 4,
                    exe_name: "explorer.exe".into(),
                },
            );
            snapshot.insert(
                900,
                SnapshotNode {
                    pid: 900,
                    ppid: 100,
                    exe_name: "worker.exe".into(),
                },
            );
            creations.insert(100, 100);
            creations.insert(200, 200);
            creations.insert(300, 300);
            creations.insert(500, 500);
            creations.insert(900, 900);

            let mut targets = HashMap::new();
            targets.insert(
                900,
                Ok(Some(TargetQueryInfo {
                    creation_ticks: 900,
                    exited: false,
                    image_basename: Some("worker.exe".into()),
                    token: Ok(TargetTokenInfo {
                        user_sid: vec![1, 2, 3, 4],
                        session_id: 1,
                    }),
                })),
            );

            Self {
                self_pid: 500,
                my_sid: vec![1, 2, 3, 4],
                my_session_id: 1,
                targets,
                snapshot,
                creations,
                action_factory: Box::new(|_| {
                    Ok(OpenActionOutcome::Ready(MockActionHandle::alive(false).0))
                }),
            }
        }

        fn insert_same_user_target(&mut self, pid: u32, ppid: u32, creation: u64, exe: &str) {
            self.snapshot.insert(
                pid,
                SnapshotNode {
                    pid,
                    ppid,
                    exe_name: exe.to_owned(),
                },
            );
            self.creations.insert(pid, creation);
            self.targets.insert(
                pid,
                Ok(Some(TargetQueryInfo {
                    creation_ticks: creation,
                    exited: false,
                    image_basename: Some(exe.to_owned()),
                    token: Ok(TargetTokenInfo {
                        user_sid: self.my_sid.clone(),
                        session_id: self.my_session_id,
                    }),
                })),
            );
        }
    }

    impl WindowsSignalBackend for MockBackend {
        type Handle = MockActionHandle;

        fn self_pid(&self) -> u32 {
            self.self_pid
        }

        fn current_user_sid(&self) -> Result<Vec<u8>, ProcessSignalError> {
            Ok(self.my_sid.clone())
        }

        fn current_session_id(&self) -> Result<u32, ProcessSignalError> {
            Ok(self.my_session_id)
        }

        fn sids_equal(&self, left: &[u8], right: &[u8]) -> bool {
            left == right
        }

        fn inspect_target(&self, pid: u32) -> Result<Option<TargetQueryInfo>, ProcessSignalError> {
            match self.targets.get(&pid) {
                Some(res) => res.clone(),
                None => Ok(None),
            }
        }

        fn snapshot_processes(&self) -> Result<HashMap<u32, SnapshotNode>, ProcessSignalError> {
            Ok(self.snapshot.clone())
        }

        fn process_creation_ticks(&self, pid: u32) -> Option<u64> {
            self.creations.get(&pid).copied()
        }

        fn open_action_handle(
            &self,
            key: ProcessKey,
        ) -> Result<OpenActionOutcome<Self::Handle>, ProcessSignalError> {
            (self.action_factory)(key)
        }
    }

    #[test]
    fn parse_process_identity_guards_format_pid1_and_pid4() {
        for bad in [
            "", "bad", "0:1", "1:0", "02:1", "2:01", "2:1:3", "-2:1", "+2:1",
        ] {
            assert_eq!(
                parse_process_identity(bad),
                Err(ProcessSignalError::InvalidProcessId),
                "accepted malformed id {bad}"
            );
        }
        assert_eq!(
            parse_process_identity("1:100"),
            Err(ProcessSignalError::ProtectedProcess(
                "PID 1 (init/systemd) cannot be signaled.",
            ))
        );
        assert_eq!(
            parse_process_identity("4:100"),
            Err(ProcessSignalError::ProtectedProcess(
                "System kernel process (PID 4) cannot be signaled.",
            ))
        );
        assert_eq!(
            parse_process_identity("4242:133700000000000000"),
            Ok(ProcessKey {
                pid: 4242,
                start_time_ticks: 133700000000000000,
            })
        );
    }

    #[test]
    fn mock_signal_enforces_identity_before_sid_session_lineage_ancestors_critical_and_owned_services()
     {
        let mut backend = MockBackend::base();

        // Self PID blocked.
        assert_eq!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 500,
                    start_time_ticks: 500,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            )
            .err(),
            Some(ProcessSignalError::ProtectedProcess(
                "DevOS cannot terminate itself.",
            ))
        );

        // Recycled PID owned by SYSTEM (different creation_ticks + foreign SID) returns AlreadyExited BEFORE ForeignOwner.
        backend.targets.insert(
            777,
            Ok(Some(TargetQueryInfo {
                creation_ticks: 9_999,
                exited: false,
                image_basename: Some("svchost.exe".into()),
                token: Err(ProcessSignalError::ForeignOwner),
            })),
        );
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 777,
                    start_time_ticks: 1_111,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            ),
            Ok(PrepareOutcome::AlreadyExited)
        ));

        // Live process with different SID returns ForeignOwner.
        backend.targets.insert(
            778,
            Ok(Some(TargetQueryInfo {
                creation_ticks: 778,
                exited: false,
                image_basename: Some("other-user.exe".into()),
                token: Ok(TargetTokenInfo {
                    user_sid: vec![9, 9, 9, 9],
                    session_id: 1,
                }),
            })),
        );
        assert_eq!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 778,
                    start_time_ticks: 778,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            )
            .err(),
            Some(ProcessSignalError::ForeignOwner)
        );

        // Session 0 and foreign desktop session (2 != 1) refused even with matching user SID.
        for bad_session in [0u32, 2u32] {
            backend.targets.insert(
                779,
                Ok(Some(TargetQueryInfo {
                    creation_ticks: 779,
                    exited: false,
                    image_basename: Some("svc.exe".into()),
                    token: Ok(TargetTokenInfo {
                        user_sid: backend.my_sid.clone(),
                        session_id: bad_session,
                    }),
                })),
            );
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid: 779,
                        start_time_ticks: 779,
                    },
                    ProcessSignalAction::Terminate,
                    &[],
                    &backend,
                )
                .err(),
                Some(ProcessSignalError::ProtectedProcess(
                    "Only processes in the current desktop session can be signaled.",
                ))
            );
        }

        // All 17 critical session/shell/compositor processes refused.
        for (idx, exe) in CRITICAL_SESSION_EXES.iter().enumerate() {
            let pid = 1_100 + idx as u32;
            backend.insert_same_user_target(pid, 100, u64::from(pid), exe);
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid,
                        start_time_ticks: u64::from(pid),
                    },
                    ProcessSignalAction::Kill,
                    &[],
                    &backend,
                )
                .err(),
                Some(ProcessSignalError::ProtectedProcess(
                    "Critical desktop session and compositor processes cannot be terminated.",
                )),
                "critical process {exe} was not blocked"
            );
        }

        // Direct child of self_pid and multi-hop descendants of internal DevOS helpers refused.
        backend.insert_same_user_target(601, 500, 601, "direct-child.exe");
        assert_eq!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 601,
                    start_time_ticks: 601,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            )
            .err(),
            Some(ProcessSignalError::ProtectedProcess(
                "DevOS helper and WebView2 subprocesses cannot be terminated directly.",
            ))
        );

        for (idx, helper) in INTERNAL_DEVOS_HELPER_EXES.iter().enumerate() {
            let helper_pid = 610 + (idx as u32) * 2;
            let grandchild_pid = helper_pid + 1;
            backend.insert_same_user_target(helper_pid, 500, u64::from(helper_pid), helper);
            backend.insert_same_user_target(
                grandchild_pid,
                helper_pid,
                u64::from(grandchild_pid),
                "renderer.exe",
            );
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid: grandchild_pid,
                        start_time_ticks: u64::from(grandchild_pid),
                    },
                    ProcessSignalAction::Kill,
                    &[],
                    &backend,
                )
                .err(),
                Some(ProcessSignalError::ProtectedProcess(
                    "DevOS helper and WebView2 subprocesses cannot be terminated directly.",
                )),
                "grandchild of helper {helper} was not blocked"
            );
        }

        // Grandchild under a non-helper process (e.g. launched editor) IS signalable.
        backend.insert_same_user_target(650, 500, 650, "Code.exe");
        backend.insert_same_user_target(651, 650, 651, "node.exe");
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 651,
                    start_time_ticks: 651,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            ),
            Ok(PrepareOutcome::Ready(_))
        ));

        // Ancestors hosting DevOS (`pwsh.exe` 300 and `WindowsTerminal.exe` 200) refused.
        for anc_pid in [300u32, 200u32] {
            backend.targets.insert(
                anc_pid,
                Ok(Some(TargetQueryInfo {
                    creation_ticks: u64::from(anc_pid),
                    exited: false,
                    image_basename: Some(backend.snapshot[&anc_pid].exe_name.clone()),
                    token: Ok(TargetTokenInfo {
                        user_sid: backend.my_sid.clone(),
                        session_id: 1,
                    }),
                })),
            );
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid: anc_pid,
                        start_time_ticks: u64::from(anc_pid),
                    },
                    ProcessSignalAction::Terminate,
                    &[],
                    &backend,
                )
                .err(),
                Some(ProcessSignalError::ProtectedProcess(
                    "Parent session and terminal processes hosting DevOS cannot be terminated.",
                ))
            );
        }

        // ActiveOwnedServiceRun matched both directly and along parent lineage.
        backend.insert_same_user_target(800, 100, 800, "bun.exe");
        backend.insert_same_user_target(801, 800, 801, "vite.exe");
        let owned = vec![ActiveOwnedServiceRun {
            service_name: "API".into(),
            project_name: "Web".into(),
            leader_pid: Some(800),
            leader_starttime: Some(800),
            known_pids: HashSet::new(),
        }];
        for pid in [800u32, 801u32] {
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid,
                        start_time_ticks: u64::from(pid),
                    },
                    ProcessSignalAction::Terminate,
                    &owned,
                    &backend,
                )
                .err(),
                Some(ProcessSignalError::ManagedByServices {
                    service_name: "API".into(),
                    project_name: "Web".into(),
                })
            );
        }

        // Recycled parent PID (`parent_creation > child_creation`) breaks lineage walk cleanly,
        // and cyclic parent links terminate safely within MAX_ANCESTOR_HOPS.
        backend.insert_same_user_target(850, 851, 850, "cycle-a.exe");
        backend.insert_same_user_target(851, 850, 850, "cycle-b.exe");
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 850,
                    start_time_ticks: 850,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            ),
            Ok(PrepareOutcome::Ready(_))
        ));

        // If `ppid == self_pid` ONLY because `self_pid` was recycled AFTER target started
        // (`self_creation > target_creation`), target is NOT a child of DevOS.
        backend.insert_same_user_target(860, 500, 400, "older-than-devos.exe");
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 860,
                    start_time_ticks: 400,
                },
                ProcessSignalAction::Terminate,
                &[],
                &backend,
            ),
            Ok(PrepareOutcome::Ready(_))
        ));
    }

    #[test]
    fn mock_signal_window_strategies_confirmation_no_escalation_and_rundown_race() {
        // 1. Windowed Terminate => TD_INFORMATION_ICON (`is_warning = false`), WM_CLOSE only.
        let mut backend = MockBackend::base();
        let (handle, close_calls, terminate_calls) = MockActionHandle::alive(true);
        let slot = std::sync::Mutex::new(Some(handle));
        backend.action_factory = Box::new(move |_| {
            Ok(OpenActionOutcome::Ready(
                slot.lock().unwrap().take().unwrap(),
            ))
        });
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 900,
                start_time_ticks: 900,
            },
            ProcessSignalAction::Terminate,
            &[],
            &backend,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        assert_eq!(prepared.strategy(), SignalStrategy::GracefulCloseWindow);
        let (title, _, content, confirm_label, is_warning) = prepared.confirmation();
        assert_eq!(title, "End process");
        assert_eq!(confirm_label, "End process");
        assert!(!is_warning);
        assert!(content.contains("WM_CLOSE"));
        let res = prepared.execute().unwrap();
        assert_eq!(res.outcome, ProcessSignalOutcome::Sent);
        assert_eq!(
            res.message.as_deref(),
            Some("Sent close request (WM_CLOSE) to worker.exe (PID 900).")
        );
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
        assert_eq!(terminate_calls.load(Ordering::SeqCst), 0);

        // 2. Windowed Terminate whose windows vanish before execute => ReadFailed, NEVER escalates to TerminateProcess.
        let mut backend = MockBackend::base();
        let (mut handle, close_calls, terminate_calls) = MockActionHandle::alive(true);
        handle.close_outcome = WindowCloseOutcome::NoWindows;
        let slot = std::sync::Mutex::new(Some(handle));
        backend.action_factory = Box::new(move |_| {
            Ok(OpenActionOutcome::Ready(
                slot.lock().unwrap().take().unwrap(),
            ))
        });
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 900,
                start_time_ticks: 900,
            },
            ProcessSignalAction::Terminate,
            &[],
            &backend,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        let err = prepared.execute().unwrap_err();
        assert!(matches!(err, ProcessSignalError::ReadFailed(msg) if msg.contains("Force kill")));
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
        assert_eq!(terminate_calls.load(Ordering::SeqCst), 0);

        // 3. Windowless Terminate => TD_WARNING_ICON (`is_warning = true`), calls TerminateProcess.
        let mut backend = MockBackend::base();
        let (handle, close_calls, terminate_calls) = MockActionHandle::alive(false);
        let slot = std::sync::Mutex::new(Some(handle));
        backend.action_factory = Box::new(move |_| {
            Ok(OpenActionOutcome::Ready(
                slot.lock().unwrap().take().unwrap(),
            ))
        });
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 900,
                start_time_ticks: 900,
            },
            ProcessSignalAction::Terminate,
            &[],
            &backend,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        assert_eq!(
            prepared.strategy(),
            SignalStrategy::ImmediateTerminateNoWindow
        );
        let (_, _, content, _, is_warning) = prepared.confirmation();
        assert!(is_warning);
        assert!(content.contains("no open window"));
        let res = prepared.execute().unwrap();
        assert_eq!(res.outcome, ProcessSignalOutcome::Sent);
        assert_eq!(
            res.message.as_deref(),
            Some("Terminated worker.exe (PID 900).")
        );
        assert_eq!(close_calls.load(Ordering::SeqCst), 0);
        assert_eq!(terminate_calls.load(Ordering::SeqCst), 1);

        // 4. Force kill with STATUS_PROCESS_IS_TERMINATING rundown race => AlreadyExited (message: None).
        let mut backend = MockBackend::base();
        let (mut handle, _, _) = MockActionHandle::alive(true);
        handle.terminate_outcome = Ok(TerminateOutcome::AlreadyExited);
        let slot = std::sync::Mutex::new(Some(handle));
        backend.action_factory = Box::new(move |_| {
            Ok(OpenActionOutcome::Ready(
                slot.lock().unwrap().take().unwrap(),
            ))
        });
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 900,
                start_time_ticks: 900,
            },
            ProcessSignalAction::Kill,
            &[],
            &backend,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        assert_eq!(prepared.strategy(), SignalStrategy::ForceKill);
        assert!(prepared.confirmation().4);
        assert_eq!(
            prepared.execute().unwrap(),
            ProcessSignalResult {
                outcome: ProcessSignalOutcome::AlreadyExited,
                message: None,
            }
        );
    }

    struct PidCleanupGuard {
        handle: OwnedHandle,
    }

    impl PidCleanupGuard {
        fn open(pid: u32) -> Self {
            let access =
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
            // SAFETY: Test-only guard pins spawned fixture PID for guaranteed teardown.
            let raw = unsafe { OpenProcess(access, false, pid) }
                .expect("test fixture process should be openable");
            // SAFETY: `OpenProcess` succeeded.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
            Self { handle }
        }

        fn creation_ticks(&self) -> u64 {
            let (ticks, exited) = read_times_and_exited(&self.handle).unwrap().unwrap();
            assert!(!exited, "fixture process exited prematurely");
            ticks
        }

        fn wait_exit_code(&self, timeout_ms: u32) -> Option<u32> {
            // SAFETY: `self.handle` has `PROCESS_SYNCHRONIZE`.
            let wait =
                unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), timeout_ms) };
            if wait != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0u32;
            // SAFETY: `self.handle` has `PROCESS_QUERY_LIMITED_INFORMATION`.
            unsafe { GetExitCodeProcess(HANDLE(self.handle.as_raw_handle()), &mut code) }.ok()?;
            Some(code)
        }
    }

    impl Drop for PidCleanupGuard {
        fn drop(&mut self) {
            // SAFETY: Ensures no fixture subprocess leaks even on assertion panic.
            let _ = unsafe { TerminateProcess(HANDLE(self.handle.as_raw_handle()), 9) };
            let _ = unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), 2_000) };
        }
    }

    fn compile_rust_exe(dir: &Path, src_name: &str, exe_name: &str, code: &str) -> PathBuf {
        let src = dir.join(src_name);
        let exe = dir.join(exe_name);
        fs::write(&src, code).unwrap();
        let out = Command::new("rustc")
            .arg("--edition=2024")
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .output()
            .expect("rustc must be available to compile Windows test fixture");
        assert!(
            out.status.success(),
            "rustc failed for {exe_name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        exe
    }

    fn wait_for_file(path: &Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for fixture marker {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn spawn_via_launcher(
        launcher: &Path,
        pid_file: &Path,
        target: &Path,
        mode: &str,
        ready: &Path,
    ) -> u32 {
        use std::os::windows::process::CommandExt;

        let status = Command::new(launcher)
            .arg(pid_file)
            .arg(target)
            .arg(mode)
            .arg(ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .status()
            .expect("fixture launcher should run");
        assert!(status.success(), "launcher exited with {status}");
        wait_for_file(pid_file, Duration::from_secs(5));
        let pid: u32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .expect("launcher should write spawned child PID");
        wait_for_file(ready, Duration::from_secs(5));
        pid
    }

    #[test]
    fn live_windows_subprocess_fixtures_verify_headless_wm_close_ignore_force_kill_and_helper_guards()
     {
        use std::os::windows::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let launcher_exe = compile_rust_exe(
            dir.path(),
            "fixture_launcher.rs",
            "fixture_launcher.exe",
            r#"
use std::{
    env, fs,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let stay_alive = args.first().map(String::as_str) == Some("--stay-alive");
    let offset = usize::from(stay_alive);
    let pid_file = &args[offset];
    let child = Command::new(&args[offset + 1])
        .args(&args[offset + 2..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn target fixture");
    let tmp = format!("{pid_file}.tmp");
    fs::write(&tmp, child.id().to_string()).unwrap();
    fs::rename(&tmp, pid_file).unwrap();
    if stay_alive {
        thread::sleep(Duration::from_secs(30));
    }
}
"#,
        );

        let target_exe = compile_rust_exe(
            dir.path(),
            "fixture_target.rs",
            "fixture_target.exe",
            r#"
use std::{
    env, fs, ptr,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

type Hwnd = *mut core::ffi::c_void;
type Hinstance = *mut core::ffi::c_void;
type Lresult = isize;
type Wparam = usize;
type Lparam = isize;
type WndProc = unsafe extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult;

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WS_POPUP: u32 = 0x8000_0000;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const SW_SHOWNOACTIVATE: i32 = 4;

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: WndProc,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: Hinstance,
    h_icon: *mut core::ffi::c_void,
    h_cursor: *mut core::ffi::c_void,
    hbr_background: *mut core::ffi::c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    w_param: Wparam,
    l_param: Lparam,
    time: u32,
    pt: Point,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Hinstance;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(wc: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut core::ffi::c_void,
        instance: Hinstance,
        param: *mut core::ffi::c_void,
    ) -> Hwnd;
    fn ShowWindow(hwnd: Hwnd, cmd_show: i32) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn PostQuitMessage(exit_code: i32);
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: Wparam, l_param: Lparam) -> Lresult;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> Lresult;
}

static IGNORE_CLOSE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn wnd_proc(hwnd: Hwnd, msg: u32, w: Wparam, l: Lparam) -> Lresult {
    match msg {
        WM_CLOSE => {
            if IGNORE_CLOSE.load(Ordering::SeqCst) {
                return 0;
            }
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("headless");
    let ready = &args[1];

    if mode == "headless" {
        fs::write(ready, "ready").unwrap();
        thread::sleep(Duration::from_secs(30));
        return;
    }

    IGNORE_CLOSE.store(mode == "window-ignore", Ordering::SeqCst);
    let class_name = wide("DevOsPhase10FixtureWindow");
    let title = wide("DevOS Fixture");
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let wc = WndClassW {
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: ptr::null_mut(),
            h_cursor: ptr::null_mut(),
            hbr_background: ptr::null_mut(),
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
        };
        assert_ne!(RegisterClassW(&wc), 0, "RegisterClassW failed");
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            -32000,
            -32000,
            1,
            1,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        fs::write(ready, "ready").unwrap();

        let mut msg = Msg {
            hwnd: ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point { x: 0, y: 0 },
        };
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
"#,
        );

        // 1. Direct child of self_pid is refused before opening any confirmation dialog.
        let direct_ready = dir.path().join("direct.ready");
        let mut direct_child = Command::new(&target_exe)
            .arg("headless")
            .arg(&direct_ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        let direct_guard = PidCleanupGuard::open(direct_child.id());
        wait_for_file(&direct_ready, Duration::from_secs(5));
        let direct_key = ProcessKey {
            pid: direct_child.id(),
            start_time_ticks: direct_guard.creation_ticks(),
        };
        assert_eq!(
            PreparedProcessSignal::prepare(direct_key, ProcessSignalAction::Terminate, &[]).err(),
            Some(ProcessSignalError::ProtectedProcess(
                "DevOS helper and WebView2 subprocesses cannot be terminated directly.",
            ))
        );
        drop(direct_guard);
        let _ = direct_child.wait();

        // 2. Multi-hop grandchild under an internal helper (`msedgewebview2.exe`) is refused.
        let helper_exe = dir.path().join("msedgewebview2.exe");
        fs::copy(&launcher_exe, &helper_exe).unwrap();
        let grandchild_pid_file = dir.path().join("grandchild.pid");
        let grandchild_ready = dir.path().join("grandchild.ready");
        let mut helper_child = Command::new(&helper_exe)
            .arg("--stay-alive")
            .arg(&grandchild_pid_file)
            .arg(&target_exe)
            .arg("headless")
            .arg(&grandchild_ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        let helper_guard = PidCleanupGuard::open(helper_child.id());
        wait_for_file(&grandchild_pid_file, Duration::from_secs(5));
        let grandchild_pid: u32 = fs::read_to_string(&grandchild_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let grandchild_guard = PidCleanupGuard::open(grandchild_pid);
        wait_for_file(&grandchild_ready, Duration::from_secs(5));
        let grandchild_key = ProcessKey {
            pid: grandchild_pid,
            start_time_ticks: grandchild_guard.creation_ticks(),
        };
        assert_eq!(
            PreparedProcessSignal::prepare(grandchild_key, ProcessSignalAction::Kill, &[]).err(),
            Some(ProcessSignalError::ProtectedProcess(
                "DevOS helper and WebView2 subprocesses cannot be terminated directly.",
            ))
        );
        drop(grandchild_guard);
        drop(helper_guard);
        let _ = helper_child.wait();

        // 3. Scenario A: headless background `.exe` => ImmediateTerminateNoWindow (warning icon) -> TerminateProcess.
        let headless_pid_file = dir.path().join("headless.pid");
        let headless_ready = dir.path().join("headless.ready");
        let headless_pid = spawn_via_launcher(
            &launcher_exe,
            &headless_pid_file,
            &target_exe,
            "headless",
            &headless_ready,
        );
        let headless_guard = PidCleanupGuard::open(headless_pid);
        let headless_ticks = headless_guard.creation_ticks();

        // Wrong creation_ticks triggers AlreadyExited without touching live process.
        assert!(matches!(
            PreparedProcessSignal::prepare(
                ProcessKey {
                    pid: headless_pid,
                    start_time_ticks: headless_ticks + 1,
                },
                ProcessSignalAction::Terminate,
                &[],
            ),
            Ok(PrepareOutcome::AlreadyExited)
        ));

        let PrepareOutcome::Ready(prepared_headless) = PreparedProcessSignal::prepare(
            ProcessKey {
                pid: headless_pid,
                start_time_ticks: headless_ticks,
            },
            ProcessSignalAction::Terminate,
            &[],
        )
        .unwrap() else {
            panic!("expected Ready for headless fixture");
        };
        assert_eq!(
            prepared_headless.strategy(),
            SignalStrategy::ImmediateTerminateNoWindow
        );
        assert!(prepared_headless.confirmation().4);
        let headless_res = prepared_headless.execute().unwrap();
        assert_eq!(headless_res.outcome, ProcessSignalOutcome::Sent);
        assert_eq!(
            headless_res.message.as_deref(),
            Some(format!("Terminated fixture_target.exe (PID {headless_pid}).").as_str())
        );
        assert_eq!(headless_guard.wait_exit_code(3_000), Some(1));
        drop(headless_guard);

        // 4. Scenario B: windowed `.exe` honoring WM_CLOSE => GracefulCloseWindow (info icon) -> clean exit code 0.
        let close_pid_file = dir.path().join("close.pid");
        let close_ready = dir.path().join("close.ready");
        let close_pid = spawn_via_launcher(
            &launcher_exe,
            &close_pid_file,
            &target_exe,
            "window-close",
            &close_ready,
        );
        let close_guard = PidCleanupGuard::open(close_pid);
        let close_ticks = close_guard.creation_ticks();
        let PrepareOutcome::Ready(prepared_close) = PreparedProcessSignal::prepare(
            ProcessKey {
                pid: close_pid,
                start_time_ticks: close_ticks,
            },
            ProcessSignalAction::Terminate,
            &[],
        )
        .unwrap() else {
            panic!("expected Ready for window-close fixture");
        };
        assert_eq!(
            prepared_close.strategy(),
            SignalStrategy::GracefulCloseWindow
        );
        assert!(!prepared_close.confirmation().4);
        let close_res = prepared_close.execute().unwrap();
        assert_eq!(close_res.outcome, ProcessSignalOutcome::Sent);
        assert_eq!(
            close_res.message.as_deref(),
            Some(
                format!("Sent close request (WM_CLOSE) to fixture_target.exe (PID {close_pid}).")
                    .as_str()
            )
        );
        // Exit code 0 proves the process exited gracefully via WM_CLOSE (not TerminateProcess(..., 1)).
        assert_eq!(close_guard.wait_exit_code(3_000), Some(0));
        drop(close_guard);

        // 5. Scenario C: windowed `.exe` ignoring WM_CLOSE survives Terminate, then exits via Force kill.
        let ignore_pid_file = dir.path().join("ignore.pid");
        let ignore_ready = dir.path().join("ignore.ready");
        let ignore_pid = spawn_via_launcher(
            &launcher_exe,
            &ignore_pid_file,
            &target_exe,
            "window-ignore",
            &ignore_ready,
        );
        let ignore_guard = PidCleanupGuard::open(ignore_pid);
        let ignore_ticks = ignore_guard.creation_ticks();
        let ignore_key = ProcessKey {
            pid: ignore_pid,
            start_time_ticks: ignore_ticks,
        };
        let PrepareOutcome::Ready(prepared_ignore_term) =
            PreparedProcessSignal::prepare(ignore_key, ProcessSignalAction::Terminate, &[])
                .unwrap()
        else {
            panic!("expected Ready for window-ignore terminate");
        };
        assert_eq!(
            prepared_ignore_term.strategy(),
            SignalStrategy::GracefulCloseWindow
        );
        let ignore_term_res = prepared_ignore_term.execute().unwrap();
        assert_eq!(ignore_term_res.outcome, ProcessSignalOutcome::Sent);
        assert!(
            ignore_term_res
                .message
                .as_deref()
                .unwrap()
                .starts_with("Sent close request (WM_CLOSE)")
        );
        // Process ignored WM_CLOSE and remains running.
        assert_eq!(ignore_guard.wait_exit_code(250), None);

        // Force kill immediately terminates it via pinned OwnedHandle.
        let PrepareOutcome::Ready(prepared_ignore_kill) =
            PreparedProcessSignal::prepare(ignore_key, ProcessSignalAction::Kill, &[]).unwrap()
        else {
            panic!("expected Ready for window-ignore force kill");
        };
        assert_eq!(prepared_ignore_kill.strategy(), SignalStrategy::ForceKill);
        assert!(prepared_ignore_kill.confirmation().4);
        let ignore_kill_res = prepared_ignore_kill.execute().unwrap();
        assert_eq!(ignore_kill_res.outcome, ProcessSignalOutcome::Sent);
        assert_eq!(
            ignore_kill_res.message.as_deref(),
            Some(format!("Terminated fixture_target.exe (PID {ignore_pid}).").as_str())
        );
        assert_eq!(ignore_guard.wait_exit_code(3_000), Some(1));
        drop(ignore_guard);
    }
}
