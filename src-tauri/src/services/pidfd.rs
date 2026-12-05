use std::{
    collections::{HashMap, HashSet},
    ffi::CStr,
    fs::File,
    io::{self, Read},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    time::{Duration, Instant},
};

use rustix::{
    fs::{Dir, Mode, OFlags, fstat, open, openat},
    io::Errno,
    process::geteuid,
};

const PIDFD_SIGNAL_PROCESS_GROUP: libc::c_uint = 1 << 2;
const PROC_DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const PIN_DIRECTORY: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const MAX_STAT_BYTES: u64 = 4_096;
const MAX_PROC_PIDS: usize = 65_536;
pub const MAX_OBSERVED_GROUP_PIDS: usize = 4_096;

#[derive(Debug)]
pub struct PidFd(OwnedFd);

impl PidFd {
    pub fn verify_kernel_support() -> io::Result<()> {
        // SAFETY: `getpid` returns the current process PID. Opening its pidfd and invoking
        // `pidfd_send_signal` with `PIDFD_SIGNAL_PROCESS_GROUP` verifies kernel support;
        // `ESRCH` occurs if the current PID is not a group leader yet, which still proves the
        // syscall and flag are supported by the kernel.
        let pid = unsafe { libc::getpid() };
        let pidfd = Self::open(pid as u32)?;
        match pidfd.send_signal_process_group(0) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn open(pid: u32) -> io::Result<Self> {
        let pid_t = libc::pid_t::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
        // SAFETY: `pidfd_open` takes a valid `pid_t` and flags=0, returning a new CLOEXEC fd or -1.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid_t, 0 as libc::c_uint) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created valid file descriptor owned by this wrapper.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(raw as RawFd) }))
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn has_exited(&self) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` for the caller-owned `pidfd` with timeout 0.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pfd.revents & libc::POLLIN != 0)
    }

    pub fn wait_exited(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut pfd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let timeout_ms = if remaining.is_zero() {
                0
            } else {
                i32::try_from(remaining.as_millis().clamp(1, i32::MAX as u128)).unwrap_or(i32::MAX)
            };
            // SAFETY: `pfd` points to one valid `pollfd` for the caller-owned `pidfd`.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                return pfd.revents & libc::POLLIN != 0;
            }
            if rc == 0 {
                return false;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
    }

    pub fn send_signal(&self, signal: libc::c_int) -> io::Result<()> {
        self.send_signal_with_flags(signal, 0 as libc::c_uint)
    }

    pub fn send_signal_process_group(&self, signal: libc::c_int) -> io::Result<()> {
        self.send_signal_with_flags(signal, PIDFD_SIGNAL_PROCESS_GROUP)
    }

    fn send_signal_with_flags(&self, signal: libc::c_int, flags: libc::c_uint) -> io::Result<()> {
        // SAFETY: `self.0` is an open pidfd; `flags = 0` signals that single process,
        // whereas `PIDFD_SIGNAL_PROCESS_GROUP` targets its pinned process group even if
        // the leader itself has already exited and been reaped.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                flags,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl AsFd for PidFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcStat {
    pub pid: u32,
    pub state: char,
    pub ppid: u32,
    pub pgrp: u32,
    pub starttime: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupLiveness {
    VerifiedEmpty,
    HasLiveMembers,
    Uncertain,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupInspection {
    pub liveness: GroupLiveness,
    pub live_member: Option<(u32, u64)>,
    pub escaped_descendants: Vec<u32>,
    pub dead_group_members: usize,
}

pub fn insert_observed_group_pid(known_group_pids: &mut HashSet<(u32, u64)>, entry: (u32, u64)) {
    if known_group_pids.contains(&entry) {
        return;
    }
    if known_group_pids.len() < MAX_OBSERVED_GROUP_PIDS {
        known_group_pids.insert(entry);
    }
}

enum StatRead {
    Parsed(ProcStat),
    GoneOrOtherUser,
    Uncertain,
}

pub fn read_leader_stat(proc_root: &Path, pid: u32) -> io::Result<Option<ProcStat>> {
    let proc_dir = open(proc_root, PROC_DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
    let pid_name = std::ffi::CString::new(pid.to_string())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    let euid = geteuid().as_raw();
    match read_pid_stat(&proc_dir, &pid_name, pid, euid)? {
        StatRead::Parsed(stat) => Ok(Some(stat)),
        StatRead::GoneOrOtherUser | StatRead::Uncertain => Ok(None),
    }
}

pub fn read_exact_with_timeout(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    timeout: Duration,
) -> io::Result<()> {
    read_exact_with_deadline(fd, buf, Instant::now() + timeout)
}

pub fn read_exact_with_deadline(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    let raw_fd = fd.as_raw_fd();
    let mut offset = 0usize;
    while offset < buf.len() {
        let _ = poll_fd_until_deadline(fd, libc::POLLIN, deadline)?;
        // SAFETY: `fd` is borrowed open for this call and `buf[offset..]` is valid writable memory.
        let n = unsafe {
            libc::read(
                raw_fd,
                buf[offset..].as_mut_ptr().cast(),
                buf.len() - offset,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "pipe closed before full frame",
            ));
        }
        offset += n as usize;
    }
    Ok(())
}

pub fn write_all_with_deadline(
    fd: BorrowedFd<'_>,
    buf: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let raw_fd = fd.as_raw_fd();
    // SAFETY: `fd` is a valid borrowed pipe write end. Setting `O_NONBLOCK` on this write
    // file description ensures writes larger than `PIPE_BUF` never block past `deadline`.
    let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut offset = 0usize;
    while offset < buf.len() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "pipe handshake timed out",
            ));
        }
        // SAFETY: `fd` is borrowed open for this call and `buf[offset..]` is valid readable memory.
        let n = unsafe { libc::write(raw_fd, buf[offset..].as_ptr().cast(), buf.len() - offset) };
        if n > 0 {
            offset += n as usize;
            continue;
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "pipe write returned zero bytes",
            ));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock {
            let revents = poll_fd_until_deadline(fd, libc::POLLOUT, deadline)?;
            if (revents & libc::POLLERR) != 0 && (revents & libc::POLLOUT) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "pipe reader closed",
                ));
            }
            continue;
        }
        return Err(err);
    }
    Ok(())
}

fn poll_fd_until_deadline(
    fd: BorrowedFd<'_>,
    events: libc::c_short,
    deadline: Instant,
) -> io::Result<libc::c_short> {
    let raw_fd = fd.as_raw_fd();
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "pipe handshake timed out",
            ));
        }
        let remaining_ms = (deadline - now)
            .as_millis()
            .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` for borrowed open `fd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "pipe handshake timed out",
            ));
        }
        return Ok(pfd.revents);
    }
}

pub fn check_process_group_liveness(
    pidfd: &PidFd,
    proc_root: &Path,
    leader_pid: u32,
    leader_starttime: u64,
    known_group_pids: &mut HashSet<(u32, u64)>,
) -> GroupInspection {
    match pidfd.send_signal_process_group(0) {
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
            // Confirm `pidfd` also agrees the leader exited; if the leader appears still alive,
            // treat contradictory kernel observations as uncertain.
            if !pidfd.has_exited().unwrap_or(false) {
                return GroupInspection {
                    liveness: GroupLiveness::Uncertain,
                    live_member: None,
                    escaped_descendants: Vec::new(),
                    dead_group_members: 0,
                };
            }
            // The kernel reports zero tasks left on the pinned `PIDTYPE_PGID` list.
            // Best-effort `/proc` scan still captures any already-escaped descendants.
            let escaped_descendants = scan_proc_group_with_limit(
                proc_root,
                leader_pid,
                leader_starttime,
                known_group_pids,
                MAX_PROC_PIDS,
            )
            .map(|inspection| inspection.escaped_descendants)
            .unwrap_or_default();
            GroupInspection {
                liveness: GroupLiveness::VerifiedEmpty,
                live_member: None,
                escaped_descendants,
                dead_group_members: 0,
            }
        }
        Err(_) => GroupInspection {
            liveness: GroupLiveness::Uncertain,
            live_member: None,
            escaped_descendants: Vec::new(),
            dead_group_members: 0,
        },
        Ok(()) => {
            let Ok(mut inspection) = scan_proc_group_with_limit(
                proc_root,
                leader_pid,
                leader_starttime,
                known_group_pids,
                MAX_PROC_PIDS,
            ) else {
                return GroupInspection {
                    liveness: GroupLiveness::Uncertain,
                    live_member: None,
                    escaped_descendants: Vec::new(),
                    dead_group_members: 0,
                };
            };
            // While `pidfd.send_signal_process_group(0)` succeeds (`Ok(())`), the kernel still
            // reports at least one member in the pinned group. A `/proc` scan with zero live
            // members—even if it observes a zombie sibling—only proves that sibling exited, so
            // liveness remains `Uncertain` until kernel `ESRCH` confirms the group is empty.
            if inspection.liveness != GroupLiveness::HasLiveMembers {
                inspection.liveness = GroupLiveness::Uncertain;
                inspection.live_member = None;
            }
            inspection
        }
    }
}

pub fn group_has_live_members(
    proc_root: &Path,
    leader_pid: u32,
    leader_starttime: u64,
) -> io::Result<GroupLiveness> {
    let mut known = HashSet::from([(leader_pid, leader_starttime)]);
    Ok(scan_proc_group(proc_root, leader_pid, leader_starttime, &mut known)?.liveness)
}

pub fn detect_escaped_descendants(
    proc_root: &Path,
    leader_pid: u32,
    leader_starttime: u64,
    known_group_pids: &mut HashSet<(u32, u64)>,
) -> io::Result<Vec<u32>> {
    Ok(
        scan_proc_group(proc_root, leader_pid, leader_starttime, known_group_pids)?
            .escaped_descendants,
    )
}

pub fn scan_proc_group(
    proc_root: &Path,
    leader_pid: u32,
    leader_starttime: u64,
    known_group_pids: &mut HashSet<(u32, u64)>,
) -> io::Result<GroupInspection> {
    scan_proc_group_with_limit(
        proc_root,
        leader_pid,
        leader_starttime,
        known_group_pids,
        MAX_PROC_PIDS,
    )
}

pub(crate) fn scan_proc_group_with_limit(
    proc_root: &Path,
    leader_pid: u32,
    leader_starttime: u64,
    known_group_pids: &mut HashSet<(u32, u64)>,
    max_pids: usize,
) -> io::Result<GroupInspection> {
    let proc_dir = open(proc_root, PROC_DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
    let entries = Dir::read_from(&proc_dir).map_err(io::Error::from)?;
    let euid = geteuid().as_raw();

    let mut seen_starttimes: HashMap<u32, u64> = HashMap::new();
    let mut live_candidates = Vec::new();
    let mut dead_group_members = 0usize;
    let mut scanned = 0usize;
    let mut incomplete = false;

    for entry in entries {
        let Ok(entry) = entry else {
            incomplete = true;
            break;
        };
        let name_bytes = entry.file_name().to_bytes();
        let Some(pid) = parse_decimal_u32(name_bytes) else {
            continue;
        };
        scanned += 1;
        if scanned > max_pids {
            incomplete = true;
            break;
        }
        match read_pid_stat(&proc_dir, entry.file_name(), pid, euid) {
            Ok(StatRead::Parsed(stat)) => {
                // Record `starttime` before the `leader_starttime` filter so the per-run subreaper
                // shim (which spawns slightly before `leader_pid`) is always identity-verified.
                seen_starttimes.insert(stat.pid, stat.starttime);
                if stat.starttime < leader_starttime {
                    continue;
                }
                if matches!(stat.state, 'Z' | 'X' | 'x') {
                    if stat.pgrp == leader_pid {
                        dead_group_members += 1;
                        insert_observed_group_pid(known_group_pids, (stat.pid, stat.starttime));
                    }
                    continue;
                }
                live_candidates.push(stat);
            }
            Ok(StatRead::GoneOrOtherUser) => {}
            Ok(StatRead::Uncertain) | Err(_) => {
                incomplete = true;
            }
        }
    }

    let mut live_member: Option<(u32, u64)> = None;
    for stat in &live_candidates {
        if stat.pgrp == leader_pid {
            if live_member.is_none()
                || live_member.is_some_and(|(p, _)| p == leader_pid && stat.pid != leader_pid)
            {
                live_member = Some((stat.pid, stat.starttime));
            }
            insert_observed_group_pid(known_group_pids, (stat.pid, stat.starttime));
        }
    }

    let mut escaped_set = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for stat in &live_candidates {
            if stat.pgrp == leader_pid || escaped_set.contains(&stat.pid) {
                continue;
            }
            let parent_is_escaped = escaped_set.contains(&stat.ppid);
            let parent_matches_known = if let Some(&parent_st) = seen_starttimes.get(&stat.ppid) {
                known_group_pids.contains(&(stat.ppid, parent_st))
            } else if known_group_pids.iter().any(|&(kpid, _)| kpid == stat.ppid) {
                has_verified_known_parent(
                    &proc_dir,
                    stat.pid,
                    euid,
                    &mut seen_starttimes,
                    known_group_pids,
                )
            } else {
                false
            };
            if parent_is_escaped || parent_matches_known {
                escaped_set.insert(stat.pid);
                changed = true;
            }
        }
    }

    let mut escaped_descendants: Vec<u32> = escaped_set.into_iter().collect();
    escaped_descendants.sort_unstable();

    let liveness = if live_member.is_some() {
        GroupLiveness::HasLiveMembers
    } else if incomplete {
        GroupLiveness::Uncertain
    } else {
        GroupLiveness::VerifiedEmpty
    };

    Ok(GroupInspection {
        liveness,
        live_member,
        escaped_descendants,
        dead_group_members,
    })
}

fn has_verified_known_parent(
    proc_dir: impl AsFd,
    child_pid: u32,
    euid: u32,
    seen_starttimes: &mut HashMap<u32, u64>,
    known_group_pids: &HashSet<(u32, u64)>,
) -> bool {
    let Ok(child_name) = std::ffi::CString::new(child_pid.to_string()) else {
        return false;
    };
    let Ok(StatRead::Parsed(refreshed_child)) =
        read_pid_stat(&proc_dir, &child_name, child_pid, euid)
    else {
        return false;
    };
    let ppid = refreshed_child.ppid;
    let parent_st = if let Some(&st) = seen_starttimes.get(&ppid) {
        st
    } else {
        let Ok(parent_name) = std::ffi::CString::new(ppid.to_string()) else {
            return false;
        };
        let Ok(StatRead::Parsed(parent_stat)) = read_pid_stat(&proc_dir, &parent_name, ppid, euid)
        else {
            return false;
        };
        seen_starttimes.insert(ppid, parent_stat.starttime);
        parent_stat.starttime
    };
    known_group_pids.contains(&(ppid, parent_st))
}

pub fn poll_pidfd_until_exit_or_cancel(pidfd: BorrowedFd<'_>, cancel_fd: BorrowedFd<'_>) -> bool {
    let mut fds = [
        libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: cancel_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        fds[0].revents = 0;
        fds[1].revents = 0;
        // SAFETY: `fds` points to 2 valid `pollfd` entries with borrowed open descriptors.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if fds[1].revents != 0 {
            return false;
        }
        if fds[0].revents != 0 {
            return true;
        }
    }
}

fn read_pid_stat(
    proc_dir: impl AsFd,
    pid_name: &CStr,
    pid: u32,
    euid: u32,
) -> io::Result<StatRead> {
    let process = match openat(&proc_dir, pid_name, PIN_DIRECTORY, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::SRCH) => return Ok(StatRead::GoneOrOtherUser),
        Err(Errno::ACCESS | Errno::PERM) => return Ok(StatRead::Uncertain),
        Err(error) => return Err(error.into()),
    };
    let meta = match fstat(&process) {
        Ok(meta) => meta,
        Err(Errno::NOENT | Errno::SRCH) => return Ok(StatRead::GoneOrOtherUser),
        Err(Errno::ACCESS | Errno::PERM) => return Ok(StatRead::Uncertain),
        Err(error) => return Err(error.into()),
    };
    if meta.st_uid != euid {
        return Ok(StatRead::GoneOrOtherUser);
    }
    let stat_fd = match openat(
        &process,
        "stat",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::SRCH) => return Ok(StatRead::GoneOrOtherUser),
        Err(Errno::ACCESS | Errno::PERM) => return Ok(StatRead::Uncertain),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::with_capacity(512);
    if File::from(stat_fd)
        .take(MAX_STAT_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_STAT_BYTES
    {
        return Ok(StatRead::Uncertain);
    }
    Ok(match parse_proc_stat(pid, &bytes) {
        Some(stat) => StatRead::Parsed(stat),
        None => StatRead::Uncertain,
    })
}

pub(crate) fn parse_proc_stat(expected_pid: u32, bytes: &[u8]) -> Option<ProcStat> {
    let lparen = bytes.iter().position(|&b| b == b'(')?;
    let pid_bytes = bytes[..lparen].trim_ascii();
    if parse_decimal_u32(pid_bytes) != Some(expected_pid) {
        return None;
    }
    let rparen = bytes.windows(2).rposition(|w| w == b") ")?;
    if rparen <= lparen {
        return None;
    }
    // Parse only the numeric/ASCII fields after `(comm) `; `(comm)` may contain arbitrary bytes.
    let after = std::str::from_utf8(&bytes[rparen + 2..]).ok()?;
    let mut fields = after.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    // Skip fields 6..=21 (16 tokens) to reach field 22 (`starttime`).
    let starttime = fields.nth(16)?.parse::<u64>().ok()?;
    Some(ProcStat {
        pid: expected_pid,
        state,
        ppid,
        pgrp,
        starttime,
    })
}

fn parse_decimal_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()
}
