#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux_main::main()
}

#[cfg(target_os = "linux")]
mod linux_main {
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::fd::{AsRawFd, FromRawFd, RawFd},
        process::ExitCode,
        time::{Duration, Instant},
    };

    use intel_gpu_perf::probe::{MAX_FRAME, Probe, READY, SAMPLE, executable_group, in_group};

    const CAPABILITY_VERSION: u32 = 0x20080522;
    const CAP_PERFMON: u32 = 38;
    const IDLE_LIMIT: Duration = Duration::from_secs(16);
    const OUTPUT_LIMIT: Duration = Duration::from_secs(1);

    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    const EMPTY_CAPS: [CapData; 2] = [CapData {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    const PERF_ONLY: [CapData; 2] = [
        EMPTY_CAPS[0],
        CapData {
            effective: 1 << (CAP_PERFMON - 32),
            permitted: 1 << (CAP_PERFMON - 32),
            inheritable: 0,
        },
    ];

    fn fds_open(fds: &[RawFd]) -> bool {
        fds.iter()
            // SAFETY: `fcntl(fd, F_GETFD)` queries descriptor openness without mutating state.
            .all(|&fd| fd >= 0 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
    }

    fn stdio_descriptors_open() -> bool {
        fds_open(&[libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO])
    }

    pub(super) fn main() -> ExitCode {
        if !stdio_descriptors_open() {
            return ExitCode::FAILURE;
        }
        match run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Intel GPU probe: {error}");
                ExitCode::FAILURE
            }
        }
    }

    fn run() -> io::Result<()> {
        if std::env::args_os().len() != 1 || unsafe { libc::getuid() == 0 || libc::geteuid() == 0 }
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "requires a regular account and takes no arguments",
            ));
        }
        // Claim and validate stdio pipes before `Probe::open()` can reuse closed descriptors.
        let mut input = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
        let mut output = unsafe { File::from_raw_fd(libc::STDOUT_FILENO) };
        match_pipe(&input, false).map_err(|error| context("verify stdin pipe", error))?;
        match_pipe(&output, true).map_err(|error| context("verify stdout pipe", error))?;

        set_prctl(libc::PR_SET_DUMPABLE, 0)
            .map_err(|error| context("disable process dumps", error))?;
        let initial =
            capabilities().map_err(|error| context("inspect initial capabilities", error))?;
        if !perf_only(initial) {
            let blocked = if initial == [CapData::default(); 2] {
                "the kernel did not grant the helper's file capability"
            } else {
                "requires only CAP_PERFMON in the effective and permitted sets"
            };
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, blocked));
        }
        // Desktop sessions can carry unrelated inheritable bits, such as CAP_WAKE_ALARM.
        // Clear them before opening any counter. Extra effective or permitted bits were rejected above.
        set_capabilities(&PERF_ONLY)
            .map_err(|error| context("clear inherited capabilities", error))?;
        let executable = std::fs::metadata("/proc/self/exe")
            .map_err(|error| context("inspect the helper executable", error))?;
        let group = executable_group(&executable).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a root-owned group executable with mode 0750",
            )
        })?;
        if !in_group(group).map_err(|error| context("inspect the account groups", error))? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the account is outside the helper group",
            ));
        }
        // Only the two private pipes and stderr may survive from the caller.
        sys_result(unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) })
            .map_err(|error| context("close inherited descriptors", error))?;

        let mut probe = Probe::open()
            .map_err(|issue| io::Error::other(format!("open Intel GPU counters: {issue:?}")))?;
        drop_capabilities().map_err(|error| context("drop and verify capabilities", error))?;

        write_response(&mut output, &READY)
            .map_err(|error| context("write readiness frame", error))?;
        loop {
            if !request_sample(&mut input)? {
                return Ok(());
            }
            let samples = probe.sample().map_err(|_| io::ErrorKind::NotFound)?;
            let payload = serde_json::to_vec(&samples)?;
            if payload.len() > MAX_FRAME {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut frame = Vec::with_capacity(4 + payload.len());
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&payload);
            write_response(&mut output, &frame)?;
        }
    }

    fn context(stage: &str, error: io::Error) -> io::Error {
        io::Error::new(error.kind(), format!("{stage}: {error}"))
    }

    fn capabilities() -> io::Result<[CapData; 2]> {
        let mut header = CapHeader {
            version: CAPABILITY_VERSION,
            pid: 0,
        };
        let mut data = [CapData::default(); 2];
        sys_result(unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) })?;
        Ok(data)
    }

    fn perf_only(mut data: [CapData; 2]) -> bool {
        for part in &mut data {
            part.inheritable = 0;
        }
        data == PERF_ONLY
    }

    fn set_capabilities(data: &[CapData; 2]) -> io::Result<()> {
        let header = CapHeader {
            version: CAPABILITY_VERSION,
            pid: 0,
        };
        sys_result(unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) })?;
        if capabilities()? != *data {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    fn drop_capabilities() -> io::Result<()> {
        set_capabilities(&EMPTY_CAPS)?;
        set_prctl(libc::PR_SET_NO_NEW_PRIVS, 1)?;
        if unsafe {
            libc::prctl(
                libc::PR_GET_DUMPABLE,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        } != 0
            || unsafe {
                libc::prctl(
                    libc::PR_GET_NO_NEW_PRIVS,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                )
            } != 1
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    fn set_prctl(option: libc::c_int, value: libc::c_ulong) -> io::Result<()> {
        sys_result(
            unsafe {
                libc::prctl(
                    option,
                    value,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                )
            }
            .into(),
        )
    }

    fn sys_result(result: libc::c_long) -> io::Result<()> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn match_pipe(file: &File, nonblocking: bool) -> io::Result<()> {
        use std::os::unix::fs::FileTypeExt;
        if !file.metadata()?.file_type().is_fifo() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if nonblocking {
            let fd = file.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            sys_result(flags.into())?;
            sys_result(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) }.into())?;
        }
        Ok(())
    }

    fn wait_for(fd: RawFd, events: libc::c_short, deadline: Instant) -> io::Result<()> {
        let mut poll = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match unsafe { libc::poll(&mut poll, 1, remaining.as_millis().max(1) as libc::c_int) } {
                0 => continue,
                ..=-1 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                _ if poll.revents & (events | libc::POLLHUP) != 0 => return Ok(()),
                _ => return Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
    }

    fn request_sample(input: &mut File) -> io::Result<bool> {
        wait_for(input.as_raw_fd(), libc::POLLIN, Instant::now() + IDLE_LIMIT)?;
        decode_request(input)
    }

    fn decode_request(mut input: impl Read) -> io::Result<bool> {
        let mut token = [0];
        match input.read(&mut token)? {
            0 => Ok(false),
            _ if token == [SAMPLE] => Ok(true),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn write_response(output: &mut File, mut bytes: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + OUTPUT_LIMIT;
        while !bytes.is_empty() {
            wait_for(output.as_raw_fd(), libc::POLLOUT, deadline)?;
            match output.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => bytes = &bytes[written..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn unexpected_capabilities_and_requests_are_rejected() {
            assert!(!perf_only([CapData::default(); 2]));
            let mask = 1 << (CAP_PERFMON - 32);
            let perf = CapData {
                permitted: mask,
                effective: mask,
                inheritable: 0,
            };
            assert!(perf_only([CapData::default(), perf]));
            assert!(!perf_only([
                CapData {
                    effective: 1,
                    ..CapData::default()
                },
                perf
            ]));
            assert!(perf_only([
                CapData::default(),
                CapData {
                    inheritable: 1 << (35 - 32),
                    ..perf
                }
            ]));
            assert!(!decode_request([].as_slice()).unwrap());
            assert!(decode_request([SAMPLE].as_slice()).unwrap());
            assert!(decode_request(b"run".as_slice()).is_err());
        }

        #[test]
        fn closed_and_non_pipe_stdio_descriptors_are_rejected() {
            let valid_file = tempfile::tempfile().unwrap();
            let valid_fd = valid_file.as_raw_fd();
            assert!(fds_open(&[valid_fd]));
            drop(valid_file);
            assert!(!fds_open(&[valid_fd]));
            assert!(!fds_open(&[-1]));

            let non_fifo = tempfile::tempfile().unwrap();
            assert_eq!(
                match_pipe(&non_fifo, false).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
