use std::{collections::HashSet, io, os::fd::OwnedFd, path::Path};

use rustix::{
    fs::{FileType, Mode, fstat, open, openat},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};

use crate::services::pidfd::PidFd;

use super::{
    IssueCode,
    processes::{
        PIN_PID_DIR_FLAGS, PROC_DIR_FLAGS, ProcessKey, STAT_FILE_FLAGS, STAT_FILE_LIMIT,
        format_pid_cstr, is_kernel_thread, parse_canonical_pid, parse_proc_stat, read_bounded,
    },
};

const MAX_ANCESTOR_HOPS: usize = 64;

const CRITICAL_SESSION_COMMS: &[&[u8]] = &[
    b"dbus-daemon",
    b"dbus-broker",
    b"dbus-broker-lau",
    b"dbus-broker-laun",
    b"niri",
    b"gnome-shell",
    b"kwin_wayland",
    b"sway",
    b"Hyprland",
    b"Xwayland",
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProcessSignalResult {
    pub outcome: ProcessSignalOutcome,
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

pub(crate) trait SignalHandle: Send + 'static {
    fn has_exited(&self) -> io::Result<bool>;
    fn send_signal(&self, signal: libc::c_int) -> io::Result<()>;
}

impl SignalHandle for PidFd {
    fn has_exited(&self) -> io::Result<bool> {
        PidFd::has_exited(self)
    }

    fn send_signal(&self, signal: libc::c_int) -> io::Result<()> {
        PidFd::send_signal(self, signal)
    }
}

pub(crate) trait SignalBackend {
    type Handle: SignalHandle;

    fn proc_root(&self) -> &Path;
    fn self_pid(&self) -> u32;
    fn effective_uid(&self) -> u32;
    fn open_pidfd(&self, pid: u32) -> io::Result<Self::Handle>;
    fn dir_owner_uid(&self, pid: u32, pid_dir: &OwnedFd) -> rustix::io::Result<u32>;
}

struct LinuxSignalBackend;

impl SignalBackend for LinuxSignalBackend {
    type Handle = PidFd;

    fn proc_root(&self) -> &Path {
        Path::new("/proc")
    }

    fn self_pid(&self) -> u32 {
        std::process::id()
    }

    fn effective_uid(&self) -> u32 {
        geteuid().as_raw()
    }

    fn open_pidfd(&self, pid: u32) -> io::Result<Self::Handle> {
        PidFd::open(pid)
    }

    fn dir_owner_uid(&self, _pid: u32, pid_dir: &OwnedFd) -> rustix::io::Result<u32> {
        Ok(fstat(pid_dir)?.st_uid)
    }
}

#[derive(Debug)]
pub(crate) struct PreparedProcessSignal<H = PidFd> {
    key: ProcessKey,
    action: ProcessSignalAction,
    sanitized_name: String,
    handle: H,
}

#[derive(Debug)]
pub(crate) enum PrepareOutcome<H = PidFd> {
    Ready(PreparedProcessSignal<H>),
    AlreadyExited,
}

/// Parses a strict canonical `"<pid>:<starttime>"` process identity and guards PID 1.
pub(crate) fn parse_process_identity(id: &str) -> Result<ProcessKey, ProcessSignalError> {
    let (pid_str, starttime_str) = id
        .split_once(':')
        .ok_or(ProcessSignalError::InvalidProcessId)?;
    let pid =
        parse_canonical_pid(pid_str.as_bytes()).ok_or(ProcessSignalError::InvalidProcessId)?;
    let start_time_ticks =
        parse_canonical_starttime(starttime_str).ok_or(ProcessSignalError::InvalidProcessId)?;
    if pid == 1 {
        return Err(ProcessSignalError::ProtectedProcess(
            "PID 1 (init/systemd) cannot be signaled.",
        ));
    }
    Ok(ProcessKey {
        pid,
        start_time_ticks,
    })
}

fn parse_canonical_starttime(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    let (&first, rest) = bytes.split_first()?;
    if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    raw.parse::<u64>().ok()
}

impl PreparedProcessSignal<PidFd> {
    pub(crate) fn prepare(
        key: ProcessKey,
        action: ProcessSignalAction,
        owned_service: Option<(String, String)>,
    ) -> Result<PrepareOutcome<PidFd>, ProcessSignalError> {
        Self::prepare_with_backend(key, action, owned_service, &LinuxSignalBackend)
    }
}

impl<H: SignalHandle> PreparedProcessSignal<H> {
    pub(crate) fn prepare_with_backend<B: SignalBackend<Handle = H>>(
        key: ProcessKey,
        action: ProcessSignalAction,
        owned_service: Option<(String, String)>,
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

        let self_pid = backend.self_pid();
        if key.pid == self_pid {
            return Err(ProcessSignalError::ProtectedProcess(
                "DevOS cannot terminate itself.",
            ));
        }

        if let Some((service_name, project_name)) = owned_service {
            return Err(ProcessSignalError::ManagedByServices {
                service_name,
                project_name,
            });
        }

        let handle = match backend.open_pidfd(key.pid) {
            Ok(handle) => handle,
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                return Ok(PrepareOutcome::AlreadyExited);
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES)) => {
                return Err(ProcessSignalError::ForeignOwner);
            }
            Err(_) => {
                return Err(ProcessSignalError::ReadFailed(
                    "Failed to open process handle.",
                ));
            }
        };

        let proc_dir = open(backend.proc_root(), PROC_DIR_FLAGS, Mode::empty())
            .map_err(|_| ProcessSignalError::ReadFailed("Failed to open /proc."))?;
        let mut stat_buf = [0u8; STAT_FILE_LIMIT + 1];
        let (pid_dir, len) = match open_and_read_pid_stat(&proc_dir, key.pid, &mut stat_buf)? {
            PidStatRead::Stat { pid_dir, len } => (pid_dir, len),
            PidStatRead::Gone => return Ok(PrepareOutcome::AlreadyExited),
        };

        let parsed = parse_proc_stat(key.pid, &stat_buf[..len])
            .map_err(|_| ProcessSignalError::ReadFailed("Process stat data is malformed."))?;

        // Compare `starttime` before checking UID so recycled root PIDs report `AlreadyExited`.
        if parsed.start_time_ticks != key.start_time_ticks {
            return Ok(PrepareOutcome::AlreadyExited);
        }
        if parsed.state == 'Z' || parsed.state == 'X' {
            return Ok(PrepareOutcome::AlreadyExited);
        }
        if is_kernel_thread(key.pid, parsed.ppid, parsed.vsize) {
            return Err(ProcessSignalError::ProtectedProcess(
                "Kernel threads cannot be signaled.",
            ));
        }

        let owner_uid = match backend.dir_owner_uid(key.pid, &pid_dir) {
            Ok(uid) => uid,
            Err(Errno::NOENT | Errno::SRCH) => return Ok(PrepareOutcome::AlreadyExited),
            Err(Errno::ACCESS | Errno::PERM) => return Err(ProcessSignalError::ForeignOwner),
            Err(_) => {
                return Err(ProcessSignalError::ReadFailed(
                    "Failed to inspect process owner.",
                ));
            }
        };
        if owner_uid != backend.effective_uid() {
            return Err(ProcessSignalError::ForeignOwner);
        }

        // Verify the open pidfd is still alive after reading `stat`, proving it pins `(pid, starttime)`.
        match handle.has_exited() {
            Ok(true) => return Ok(PrepareOutcome::AlreadyExited),
            Ok(false) => {}
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                return Ok(PrepareOutcome::AlreadyExited);
            }
            Err(_) => {
                return Err(ProcessSignalError::ReadFailed(
                    "Failed to check process exit state.",
                ));
            }
        }

        if parsed.ppid == self_pid {
            return Err(ProcessSignalError::ProtectedProcess(
                "DevOS helper and WebKit subprocesses cannot be terminated directly.",
            ));
        }

        check_self_ancestors(&proc_dir, self_pid, key)?;

        if is_critical_session_process(parsed.raw_comm, parsed.ppid) {
            return Err(ProcessSignalError::ProtectedProcess(
                "Critical desktop session and compositor processes cannot be terminated.",
            ));
        }

        Ok(PrepareOutcome::Ready(PreparedProcessSignal {
            key,
            action,
            sanitized_name: parsed.sanitized_name,
            handle,
        }))
    }

    /// Returns `(title, primary, secondary, confirm_label, is_destructive)` as sanitized plain text.
    pub(crate) fn confirmation(&self) -> (&'static str, String, String, &'static str, bool) {
        let name = &self.sanitized_name;
        let pid = self.key.pid;
        match self.action {
            ProcessSignalAction::Terminate => (
                "End process",
                format!("End process \"{name}\" (PID {pid})?"),
                format!(
                    "DevOS will send SIGTERM to \"{name}\" (PID {pid}). Unsaved work in this process may be lost."
                ),
                "End process",
                false,
            ),
            ProcessSignalAction::Kill => (
                "Force kill process",
                format!("Force kill \"{name}\" (PID {pid})?"),
                format!(
                    "DevOS will send SIGKILL to immediately terminate \"{name}\" (PID {pid}). Unsaved work will be lost."
                ),
                "Force kill",
                true,
            ),
        }
    }

    /// Sends the prepared signal exclusively via the pinned `PidFd` handle.
    pub(crate) fn execute(self) -> Result<ProcessSignalOutcome, ProcessSignalError> {
        match self.handle.has_exited() {
            Ok(true) => return Ok(ProcessSignalOutcome::AlreadyExited),
            Ok(false) => {}
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                return Ok(ProcessSignalOutcome::AlreadyExited);
            }
            Err(_) => {
                return Err(ProcessSignalError::ReadFailed(
                    "Failed to check process exit state.",
                ));
            }
        }
        let signal = match self.action {
            ProcessSignalAction::Terminate => libc::SIGTERM,
            ProcessSignalAction::Kill => libc::SIGKILL,
        };
        match self.handle.send_signal(signal) {
            Ok(()) => Ok(ProcessSignalOutcome::Sent),
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                Ok(ProcessSignalOutcome::AlreadyExited)
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES)) => {
                Err(ProcessSignalError::ForeignOwner)
            }
            Err(_) => Err(ProcessSignalError::ReadFailed(
                "Failed to send signal to process.",
            )),
        }
    }
}

enum PidStatRead {
    Stat { pid_dir: OwnedFd, len: usize },
    Gone,
}

fn open_and_read_pid_stat(
    proc_dir: &OwnedFd,
    pid: u32,
    stat_buf: &mut [u8; STAT_FILE_LIMIT + 1],
) -> Result<PidStatRead, ProcessSignalError> {
    let mut pid_buf = [0u8; 16];
    let pid_cstr = format_pid_cstr(pid, &mut pid_buf);
    let pid_dir = match openat(proc_dir, pid_cstr, PIN_PID_DIR_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::SRCH) => return Ok(PidStatRead::Gone),
        Err(Errno::ACCESS | Errno::PERM) => return Err(ProcessSignalError::ForeignOwner),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return Err(ProcessSignalError::ReadFailed(
                "Process directory is invalid.",
            ));
        }
        Err(_) => {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to inspect process directory.",
            ));
        }
    };
    let stat_fd = match openat(&pid_dir, c"stat", STAT_FILE_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::SRCH) => return Ok(PidStatRead::Gone),
        Err(Errno::ACCESS | Errno::PERM) => return Err(ProcessSignalError::ForeignOwner),
        Err(Errno::LOOP | Errno::NOTDIR | Errno::ISDIR) => {
            return Err(ProcessSignalError::ReadFailed(
                "Process stat file is invalid.",
            ));
        }
        Err(_) => {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to open process stat file.",
            ));
        }
    };
    match fstat(&stat_fd) {
        Ok(meta) if FileType::from_raw_mode(meta.st_mode) == FileType::RegularFile => {}
        Ok(_) => {
            return Err(ProcessSignalError::ReadFailed(
                "Process stat file is not a regular file.",
            ));
        }
        Err(Errno::NOENT | Errno::SRCH) => return Ok(PidStatRead::Gone),
        Err(Errno::ACCESS | Errno::PERM) => return Err(ProcessSignalError::ForeignOwner),
        Err(_) => {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to inspect process stat file.",
            ));
        }
    }
    let len = match read_bounded(&stat_fd, stat_buf) {
        Ok(Some(len)) => len,
        Ok(None) => return Ok(PidStatRead::Gone),
        Err(IssueCode::PermissionDenied) => return Err(ProcessSignalError::ForeignOwner),
        Err(_) => {
            return Err(ProcessSignalError::ReadFailed(
                "Failed to read process stat file.",
            ));
        }
    };
    if len > STAT_FILE_LIMIT {
        return Err(ProcessSignalError::ReadFailed(
            "Process stat file exceeded size limit.",
        ));
    }
    Ok(PidStatRead::Stat { pid_dir, len })
}

fn check_self_ancestors(
    proc_dir: &OwnedFd,
    self_pid: u32,
    target: ProcessKey,
) -> Result<(), ProcessSignalError> {
    let mut visited = HashSet::new();
    visited.insert(self_pid);
    let mut current_pid = self_pid;
    let mut stat_buf = [0u8; STAT_FILE_LIMIT + 1];

    for _hop in 0..=MAX_ANCESTOR_HOPS {
        let len = match open_and_read_pid_stat(proc_dir, current_pid, &mut stat_buf) {
            Ok(PidStatRead::Stat { len, .. }) => len,
            Ok(PidStatRead::Gone) | Err(ProcessSignalError::ForeignOwner) => {
                if current_pid == self_pid {
                    return Err(ProcessSignalError::ReadFailed(
                        "Failed to inspect DevOS process state.",
                    ));
                }
                break;
            }
            Err(err) => return Err(err),
        };
        let parsed = parse_proc_stat(current_pid, &stat_buf[..len])
            .map_err(|_| ProcessSignalError::ReadFailed("Process stat data is malformed."))?;
        if current_pid != self_pid
            && current_pid == target.pid
            && parsed.start_time_ticks == target.start_time_ticks
        {
            return Err(ProcessSignalError::ProtectedProcess(
                "Parent session and terminal processes hosting DevOS cannot be terminated.",
            ));
        }
        let next_pid = parsed.ppid;
        if next_pid <= 1 || !visited.insert(next_pid) {
            break;
        }
        current_pid = next_pid;
    }
    Ok(())
}

fn is_critical_session_process(raw_comm: &[u8], ppid: u32) -> bool {
    (raw_comm == b"systemd" && ppid == 1) || CRITICAL_SESSION_COMMS.contains(&raw_comm)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        io::{BufRead, BufReader},
        os::unix::fs::symlink,
        path::PathBuf,
        process::{Child, Command, Stdio},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use super::*;

    struct ChildGuard(Option<Child>);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    struct StatFixture<'a> {
        pid: u32,
        comm: &'a str,
        state: char,
        ppid: u32,
        starttime: u64,
        vsize: u64,
    }

    impl Default for StatFixture<'_> {
        fn default() -> Self {
            Self {
                pid: 100,
                comm: "worker",
                state: 'S',
                ppid: 1,
                starttime: 500,
                vsize: 4096,
            }
        }
    }

    fn write_stat_entry(root: &Path, dir_pid: u32, s: StatFixture<'_>) {
        let dir = root.join(dir_pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let line = format!(
            "{} ({}) {} {} 1 1 0 -1 4194304 0 0 0 0 10 5 0 0 20 0 1 0 {} {} 10 \
             18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
            s.pid, s.comm, s.state, s.ppid, s.starttime, s.vsize,
        );
        fs::write(dir.join("stat"), line).unwrap();
    }

    fn read_real_starttime(pid: u32) -> u64 {
        let raw = fs::read(format!("/proc/{pid}/stat")).unwrap();
        parse_proc_stat(pid, &raw).unwrap().start_time_ticks
    }

    fn spawn_grandchild_sleeper(
        ignore_sigterm: bool,
    ) -> (ChildGuard, u32, u64, BufReader<std::process::ChildStdout>) {
        let script = if ignore_sigterm {
            r#"trap "" TERM; sleep 30 & child=$!; printf "%s\n" "$child"; wait "$child"; printf "rc=%s\n" "$?""#
        } else {
            r#"sleep 30 & child=$!; printf "%s\n" "$child"; wait "$child"; printf "rc=%s\n" "$?""#
        };
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let grandchild_pid = line.trim().parse::<u32>().unwrap();
        let grandchild_starttime = read_real_starttime(grandchild_pid);
        (
            ChildGuard(Some(child)),
            grandchild_pid,
            grandchild_starttime,
            stdout,
        )
    }

    #[derive(Debug)]
    struct MockHandle {
        exited: Arc<AtomicBool>,
        sent_signals: Arc<Mutex<Vec<libc::c_int>>>,
        has_exited_errno: Option<i32>,
        send_errno: Option<i32>,
    }

    impl SignalHandle for MockHandle {
        fn has_exited(&self) -> io::Result<bool> {
            if let Some(errno) = self.has_exited_errno {
                return Err(io::Error::from_raw_os_error(errno));
            }
            Ok(self.exited.load(Ordering::SeqCst))
        }

        fn send_signal(&self, signal: libc::c_int) -> io::Result<()> {
            if let Some(errno) = self.send_errno {
                return Err(io::Error::from_raw_os_error(errno));
            }
            self.sent_signals.lock().unwrap().push(signal);
            Ok(())
        }
    }

    struct MockBackend {
        proc_root: PathBuf,
        self_pid: u32,
        effective_uid: u32,
        pid_uids: HashMap<u32, u32>,
        open_errno: Option<i32>,
        exited: Arc<AtomicBool>,
        sent_signals: Arc<Mutex<Vec<libc::c_int>>>,
        has_exited_errno: Option<i32>,
        send_errno: Option<i32>,
    }

    impl MockBackend {
        fn new(proc_root: PathBuf) -> Self {
            write_stat_entry(
                &proc_root,
                9000,
                StatFixture {
                    pid: 9000,
                    comm: "devos",
                    ppid: 1,
                    starttime: 100,
                    ..Default::default()
                },
            );
            Self {
                proc_root,
                self_pid: 9000,
                effective_uid: 1000,
                pid_uids: HashMap::new(),
                open_errno: None,
                exited: Arc::new(AtomicBool::new(false)),
                sent_signals: Arc::new(Mutex::new(Vec::new())),
                has_exited_errno: None,
                send_errno: None,
            }
        }
    }

    impl SignalBackend for MockBackend {
        type Handle = MockHandle;

        fn proc_root(&self) -> &Path {
            &self.proc_root
        }

        fn self_pid(&self) -> u32 {
            self.self_pid
        }

        fn effective_uid(&self) -> u32 {
            self.effective_uid
        }

        fn open_pidfd(&self, _pid: u32) -> io::Result<Self::Handle> {
            if let Some(errno) = self.open_errno {
                return Err(io::Error::from_raw_os_error(errno));
            }
            Ok(MockHandle {
                exited: Arc::clone(&self.exited),
                sent_signals: Arc::clone(&self.sent_signals),
                has_exited_errno: self.has_exited_errno,
                send_errno: self.send_errno,
            })
        }

        fn dir_owner_uid(&self, pid: u32, _pid_dir: &OwnedFd) -> rustix::io::Result<u32> {
            Ok(*self.pid_uids.get(&pid).unwrap_or(&self.effective_uid))
        }
    }

    #[test]
    fn real_child_sigterm_exits_and_reports_sent() {
        let (mut shell_guard, pid, starttime, mut stdout) = spawn_grandchild_sleeper(false);
        let key = ProcessKey {
            pid,
            start_time_ticks: starttime,
        };
        let PrepareOutcome::Ready(prepared) =
            PreparedProcessSignal::prepare(key, ProcessSignalAction::Terminate, None).unwrap()
        else {
            panic!("expected live child to be Ready");
        };
        let (title, primary, secondary, confirm_label, is_destructive) = prepared.confirmation();
        assert_eq!(title, "End process");
        assert_eq!(confirm_label, "End process");
        assert!(!is_destructive);
        assert!(primary.contains(&format!("PID {pid}")));
        assert!(secondary.contains("SIGTERM"));

        assert_eq!(prepared.execute().unwrap(), ProcessSignalOutcome::Sent);

        let mut rc_line = String::new();
        stdout.read_line(&mut rc_line).unwrap();
        assert_eq!(rc_line.trim(), "rc=143");
        let status = shell_guard.0.take().unwrap().wait().unwrap();
        assert!(status.success());
    }

    #[test]
    fn real_sigterm_ignoring_child_survives_terminate_then_exits_on_sigkill() {
        let (mut shell_guard, pid, starttime, mut stdout) = spawn_grandchild_sleeper(true);
        let key = ProcessKey {
            pid,
            start_time_ticks: starttime,
        };

        let PrepareOutcome::Ready(prepared_term) =
            PreparedProcessSignal::prepare(key, ProcessSignalAction::Terminate, None).unwrap()
        else {
            panic!("expected live child to be Ready");
        };
        assert_eq!(prepared_term.execute().unwrap(), ProcessSignalOutcome::Sent);

        // Give the scheduler a moment to deliver SIGTERM and verify the process stays alive.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let pidfd = PidFd::open(pid).unwrap();
        assert!(!pidfd.has_exited().unwrap());

        let PrepareOutcome::Ready(prepared_kill) =
            PreparedProcessSignal::prepare(key, ProcessSignalAction::Kill, None).unwrap()
        else {
            panic!("expected SIGTERM-ignoring child to remain Ready");
        };
        let (title, primary, secondary, confirm_label, is_destructive) =
            prepared_kill.confirmation();
        assert_eq!(title, "Force kill process");
        assert_eq!(confirm_label, "Force kill");
        assert!(is_destructive);
        assert!(primary.contains(&format!("PID {pid}")));
        assert!(secondary.contains("SIGKILL"));

        assert_eq!(prepared_kill.execute().unwrap(), ProcessSignalOutcome::Sent);

        let mut rc_line = String::new();
        stdout.read_line(&mut rc_line).unwrap();
        assert_eq!(rc_line.trim(), "rc=137");
        let status = shell_guard.0.take().unwrap().wait().unwrap();
        assert!(status.success());
    }

    #[test]
    fn exited_before_prepare_and_between_prepare_and_execute_return_already_exited() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let pid = child.id();
        let _ = child.wait().unwrap();
        let outcome = PreparedProcessSignal::prepare(
            ProcessKey {
                pid,
                start_time_ticks: 1,
            },
            ProcessSignalAction::Terminate,
            None,
        )
        .unwrap();
        assert!(matches!(outcome, PrepareOutcome::AlreadyExited));

        // Exits between prepare and execute: execute returns AlreadyExited without signaling.
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            4200,
            StatFixture {
                pid: 4200,
                comm: "worker",
                ppid: 1,
                starttime: 700,
                ..Default::default()
            },
        );
        let backend = MockBackend::new(root.path().to_path_buf());
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4200,
                start_time_ticks: 700,
            },
            ProcessSignalAction::Terminate,
            None,
            &backend,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        backend.exited.store(true, Ordering::SeqCst);
        assert_eq!(
            prepared.execute().unwrap(),
            ProcessSignalOutcome::AlreadyExited
        );
        assert!(backend.sent_signals.lock().unwrap().is_empty());

        // ESRCH during PidFd::open or send_signal also returns AlreadyExited.
        let mut esrch_open = MockBackend::new(root.path().to_path_buf());
        esrch_open.open_errno = Some(libc::ESRCH);
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 4200,
                    start_time_ticks: 700,
                },
                ProcessSignalAction::Terminate,
                None,
                &esrch_open,
            )
            .unwrap(),
            PrepareOutcome::AlreadyExited
        ));

        let mut esrch_send = MockBackend::new(root.path().to_path_buf());
        esrch_send.send_errno = Some(libc::ESRCH);
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4200,
                start_time_ticks: 700,
            },
            ProcessSignalAction::Kill,
            None,
            &esrch_send,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        assert_eq!(
            prepared.execute().unwrap(),
            ProcessSignalOutcome::AlreadyExited
        );
    }

    #[test]
    fn pid_reuse_including_uid_zero_replacement_returns_already_exited() {
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            4200,
            StatFixture {
                pid: 4200,
                comm: "root-replacement",
                ppid: 1,
                starttime: 9999,
                ..Default::default()
            },
        );
        let mut backend = MockBackend::new(root.path().to_path_buf());
        backend.pid_uids.insert(4200, 0);

        let outcome = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4200,
                start_time_ticks: 500,
            },
            ProcessSignalAction::Terminate,
            None,
            &backend,
        )
        .unwrap();
        assert!(matches!(outcome, PrepareOutcome::AlreadyExited));
    }

    #[test]
    fn foreign_owner_is_rejected_on_uid_mismatch_or_eperm() {
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            4200,
            StatFixture {
                pid: 4200,
                comm: "other-user",
                ppid: 1,
                starttime: 500,
                ..Default::default()
            },
        );
        let mut backend = MockBackend::new(root.path().to_path_buf());
        backend.pid_uids.insert(4200, 1001);

        let err = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4200,
                start_time_ticks: 500,
            },
            ProcessSignalAction::Terminate,
            None,
            &backend,
        )
        .unwrap_err();
        assert_eq!(err, ProcessSignalError::ForeignOwner);

        let mut eperm_open = MockBackend::new(root.path().to_path_buf());
        eperm_open.open_errno = Some(libc::EPERM);
        assert_eq!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 4200,
                    start_time_ticks: 500,
                },
                ProcessSignalAction::Terminate,
                None,
                &eperm_open,
            )
            .unwrap_err(),
            ProcessSignalError::ForeignOwner
        );

        let mut eperm_send = MockBackend::new(root.path().to_path_buf());
        eperm_send.send_errno = Some(libc::EPERM);
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4200,
                start_time_ticks: 500,
            },
            ProcessSignalAction::Terminate,
            None,
            &eperm_send,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        assert_eq!(
            prepared.execute().unwrap_err(),
            ProcessSignalError::ForeignOwner
        );
    }

    #[test]
    fn pid_one_kernel_threads_and_zombies_are_guarded() {
        assert_eq!(
            parse_process_identity("1:1").unwrap_err(),
            ProcessSignalError::ProtectedProcess("PID 1 (init/systemd) cannot be signaled.")
        );

        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            2,
            StatFixture {
                pid: 2,
                comm: "kthreadd",
                state: 'S',
                ppid: 0,
                starttime: 10,
                vsize: 0,
            },
        );
        write_stat_entry(
            root.path(),
            18,
            StatFixture {
                pid: 18,
                comm: "kworker/0:1",
                state: 'I',
                ppid: 2,
                starttime: 20,
                vsize: 0,
            },
        );
        write_stat_entry(
            root.path(),
            4300,
            StatFixture {
                pid: 4300,
                comm: "defunct",
                state: 'Z',
                ppid: 1,
                starttime: 55,
                vsize: 0,
            },
        );
        let mut backend = MockBackend::new(root.path().to_path_buf());
        backend.pid_uids.insert(2, 0);
        backend.pid_uids.insert(18, 0);

        for (pid, starttime) in [(2, 10), (18, 20)] {
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid,
                        start_time_ticks: starttime,
                    },
                    ProcessSignalAction::Terminate,
                    None,
                    &backend,
                )
                .unwrap_err(),
                ProcessSignalError::ProtectedProcess("Kernel threads cannot be signaled.")
            );
        }

        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 4300,
                    start_time_ticks: 55,
                },
                ProcessSignalAction::Terminate,
                None,
                &backend,
            )
            .unwrap(),
            PrepareOutcome::AlreadyExited
        ));
    }

    #[test]
    fn self_direct_child_and_multi_hop_ancestors_are_protected() {
        // Real self_pid.
        let self_pid = std::process::id();
        let self_starttime = read_real_starttime(self_pid);
        assert_eq!(
            PreparedProcessSignal::prepare(
                ProcessKey {
                    pid: self_pid,
                    start_time_ticks: self_starttime,
                },
                ProcessSignalAction::Terminate,
                None,
            )
            .unwrap_err(),
            ProcessSignalError::ProtectedProcess("DevOS cannot terminate itself.")
        );

        // Real direct child (`ppid == self_pid`).
        let mut direct_child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let child_pid = direct_child.id();
        let child_starttime = read_real_starttime(child_pid);
        let child_err = PreparedProcessSignal::prepare(
            ProcessKey {
                pid: child_pid,
                start_time_ticks: child_starttime,
            },
            ProcessSignalAction::Terminate,
            None,
        )
        .unwrap_err();
        let _ = direct_child.kill();
        let _ = direct_child.wait();
        assert_eq!(
            child_err,
            ProcessSignalError::ProtectedProcess(
                "DevOS helper and WebKit subprocesses cannot be terminated directly."
            )
        );

        // Multi-hop ancestor (`self_pid 9000 -> 8000 -> 7000 -> 1`).
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            9000,
            StatFixture {
                pid: 9000,
                comm: "devos",
                ppid: 8000,
                starttime: 100,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            8000,
            StatFixture {
                pid: 8000,
                comm: "bash",
                ppid: 7000,
                starttime: 90,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            7000,
            StatFixture {
                pid: 7000,
                comm: "kitty",
                ppid: 1,
                starttime: 80,
                ..Default::default()
            },
        );
        let mut backend = MockBackend::new(root.path().to_path_buf());
        // Keep our multi-hop chain (avoid MockBackend::new overwriting 9000 -> ppid 1).
        write_stat_entry(
            root.path(),
            9000,
            StatFixture {
                pid: 9000,
                comm: "devos",
                ppid: 8000,
                starttime: 100,
                ..Default::default()
            },
        );
        backend.self_pid = 9000;
        assert_eq!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 7000,
                    start_time_ticks: 80,
                },
                ProcessSignalAction::Terminate,
                None,
                &backend,
            )
            .unwrap_err(),
            ProcessSignalError::ProtectedProcess(
                "Parent session and terminal processes hosting DevOS cannot be terminated."
            )
        );

        // Cycle in ancestor chain (`9000 -> 8001 -> 8002 -> 8001`) must terminate safely.
        write_stat_entry(
            root.path(),
            9000,
            StatFixture {
                pid: 9000,
                comm: "devos",
                ppid: 8001,
                starttime: 100,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            8001,
            StatFixture {
                pid: 8001,
                comm: "loop-a",
                ppid: 8002,
                starttime: 91,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            8002,
            StatFixture {
                pid: 8002,
                comm: "loop-b",
                ppid: 8001,
                starttime: 92,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            8003,
            StatFixture {
                pid: 8003,
                comm: "unrelated",
                ppid: 1,
                starttime: 93,
                ..Default::default()
            },
        );
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 8003,
                    start_time_ticks: 93,
                },
                ProcessSignalAction::Terminate,
                None,
                &backend,
            )
            .unwrap(),
            PrepareOutcome::Ready(_)
        ));
    }

    #[test]
    fn compositor_user_systemd_and_managed_services_are_protected() {
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            3100,
            StatFixture {
                pid: 3100,
                comm: "niri",
                ppid: 1,
                starttime: 120,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            3101,
            StatFixture {
                pid: 3101,
                comm: "systemd",
                ppid: 1,
                starttime: 121,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            3102,
            StatFixture {
                pid: 3102,
                comm: "dbus-broker-laun",
                ppid: 3101,
                starttime: 122,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            3103,
            StatFixture {
                pid: 3103,
                comm: "systemd",
                ppid: 500,
                starttime: 123,
                ..Default::default()
            },
        );
        write_stat_entry(
            root.path(),
            3104,
            StatFixture {
                pid: 3104,
                comm: "node",
                ppid: 1,
                starttime: 124,
                ..Default::default()
            },
        );
        let backend = MockBackend::new(root.path().to_path_buf());

        for (pid, starttime) in [(3100, 120), (3101, 121), (3102, 122)] {
            assert_eq!(
                PreparedProcessSignal::prepare_with_backend(
                    ProcessKey {
                        pid,
                        start_time_ticks: starttime,
                    },
                    ProcessSignalAction::Terminate,
                    None,
                    &backend,
                )
                .unwrap_err(),
                ProcessSignalError::ProtectedProcess(
                    "Critical desktop session and compositor processes cannot be terminated."
                )
            );
        }

        // `systemd` whose parent is not PID 1 is not the session manager.
        assert!(matches!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 3103,
                    start_time_ticks: 123,
                },
                ProcessSignalAction::Terminate,
                None,
                &backend,
            )
            .unwrap(),
            PrepareOutcome::Ready(_)
        ));

        // Active ServiceSupervisor run takes precedence with ManagedByServices.
        assert_eq!(
            PreparedProcessSignal::prepare_with_backend(
                ProcessKey {
                    pid: 3104,
                    start_time_ticks: 124,
                },
                ProcessSignalAction::Terminate,
                Some(("API".into(), "DevOS".into())),
                &backend,
            )
            .unwrap_err(),
            ProcessSignalError::ManagedByServices {
                service_name: "API".into(),
                project_name: "DevOS".into(),
            }
        );
    }

    #[test]
    fn symlinked_proc_stat_is_rejected_by_nofollow() {
        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            4400,
            StatFixture {
                pid: 4400,
                comm: "legit",
                ppid: 1,
                starttime: 500,
                ..Default::default()
            },
        );
        let evil_dir = root.path().join("4401");
        fs::create_dir_all(&evil_dir).unwrap();
        symlink(root.path().join("4400/stat"), evil_dir.join("stat")).unwrap();

        let backend = MockBackend::new(root.path().to_path_buf());
        let err = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4401,
                start_time_ticks: 500,
            },
            ProcessSignalAction::Terminate,
            None,
            &backend,
        )
        .unwrap_err();
        assert!(matches!(err, ProcessSignalError::ReadFailed(_)));
    }

    #[test]
    fn invalid_process_identities_and_confirmation_sanitization() {
        for bad in [
            "",
            "123",
            "0:1",
            "012:1",
            "12:0",
            "12:01",
            "1:0",
            "-1:1",
            "+12:1",
            "12:+1",
            " 12:1",
            "12:1 ",
            "12:1:2",
            "abc:1",
            "12:abc",
            "2147483648:1",
        ] {
            assert_eq!(
                parse_process_identity(bad).unwrap_err(),
                ProcessSignalError::InvalidProcessId,
                "expected InvalidProcessId for {bad:?}"
            );
        }
        assert_eq!(
            parse_process_identity("4200:987654").unwrap(),
            ProcessKey {
                pid: 4200,
                start_time_ticks: 987654,
            }
        );

        let root = tempfile::tempdir().unwrap();
        write_stat_entry(
            root.path(),
            4500,
            StatFixture {
                pid: 4500,
                comm: "app\x07\n\u{202e}evil\u{2066}",
                ppid: 1,
                starttime: 888,
                ..Default::default()
            },
        );
        let backend = MockBackend::new(root.path().to_path_buf());
        let PrepareOutcome::Ready(prepared) = PreparedProcessSignal::prepare_with_backend(
            ProcessKey {
                pid: 4500,
                start_time_ticks: 888,
            },
            ProcessSignalAction::Kill,
            None,
            &backend,
        )
        .unwrap() else {
            panic!("expected Ready");
        };
        let (title, primary, secondary, confirm_label, is_destructive) = prepared.confirmation();
        assert_eq!(title, "Force kill process");
        assert_eq!(confirm_label, "Force kill");
        assert!(is_destructive);
        for text in [&primary, &secondary] {
            assert!(!text.contains('\x07'));
            assert!(!text.contains('\n'));
            assert!(!text.contains('\u{202e}'));
            assert!(!text.contains('\u{2066}'));
            assert!(text.contains("app\\u{202e}evil\\u{2066}"));
            assert!(text.contains("4500"));
        }
    }
}
