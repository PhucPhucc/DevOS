use std::{
    ffi::OsString,
    fs,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::Command as StdCommand,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tempfile::tempdir;
use tokio::net::TcpListener;
use uuid::Uuid;
use windows::Win32::{
    Foundation::{HANDLE, HLOCAL, LocalFree, WAIT_TIMEOUT},
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        TerminateProcess, WaitForSingleObject,
    },
    UI::Shell::CommandLineToArgvW,
};

use crate::{
    metrics::{
        PreparedProcessSignal, ProcessSignalAction, ProcessSignalError, parse_process_identity,
    },
    repositories::{
        services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
        settings::SettingsRepository,
    },
};

use super::{
    ForceStopResult, LogBufferStatus, LogQueryCursor, LogStream, LogUnavailableReason,
    ServiceHealthStatus, ServiceRunState, ServiceSupervisor, SupervisorError,
    build_unicode_environment_block, build_windows_command_line, health,
    query_live_process_creation_ticks, shim,
};

const TEST_HELPER_SOURCE: &str = r#"
use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::{self, Write};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FILETIME {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OVERLAPPED {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut c_void,
}

impl Default for OVERLAPPED {
    fn default() -> Self {
        Self {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: std::ptr::null_mut(),
        }
    }
}

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const FILE_TYPE_PIPE: u32 = 0x0003;
const ERROR_IO_PENDING: u32 = 997;

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(desired_access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn GetProcessTimes(
        handle: *mut c_void,
        creation: *mut FILETIME,
        exit: *mut FILETIME,
        kernel: *mut FILETIME,
        user: *mut FILETIME,
    ) -> i32;
    fn FreeConsole() -> i32;
    fn AttachConsole(pid: u32) -> i32;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
    fn GenerateConsoleCtrlEvent(event: u32, group_id: u32) -> i32;
    fn GetFileType(handle: *mut c_void) -> u32;
    fn CreateEventW(
        sa: *mut c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn ResetEvent(handle: *mut c_void) -> i32;
    fn ReadFile(
        handle: *mut c_void,
        buffer: *mut u8,
        bytes_to_read: u32,
        bytes_read: *mut u32,
        overlapped: *mut OVERLAPPED,
    ) -> i32;
    fn GetOverlappedResult(
        handle: *mut c_void,
        overlapped: *const OVERLAPPED,
        transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn GetLastError() -> u32;
    fn ExitProcess(code: u32) -> !;
}

unsafe extern "system" fn ignore_ctrl_c(ctrl_type: u32) -> i32 {
    if ctrl_type == 0 {
        1
    } else {
        0
    }
}

unsafe extern "system" fn exit_zero_on_ctrl_c(ctrl_type: u32) -> i32 {
    if ctrl_type == 0 {
        ExitProcess(0);
    }
    0
}

fn read_ticks(handle: *mut c_void) -> Option<u64> {
    let mut c = FILETIME::default();
    let mut e = FILETIME::default();
    let mut k = FILETIME::default();
    let mut u = FILETIME::default();
    if unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    Some(((c.dw_high_date_time as u64) << 32) | (c.dw_low_date_time as u64))
}

fn run_ctrl_c(pid: u32, ticks: u64) -> ExitCode {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return ExitCode::FAILURE;
    }
    let ok_before = unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT && read_ticks(h) == Some(ticks);
    if !ok_before {
        unsafe { CloseHandle(h) };
        return ExitCode::FAILURE;
    }
    unsafe {
        FreeConsole();
        if AttachConsole(pid) == 0 {
            CloseHandle(h);
            return ExitCode::FAILURE;
        }
    }
    let ok_after = unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT && read_ticks(h) == Some(ticks);
    if !ok_after {
        unsafe {
            FreeConsole();
            CloseHandle(h);
        }
        return ExitCode::FAILURE;
    }
    let sent = unsafe {
        SetConsoleCtrlHandler(None, 1);
        let res = GenerateConsoleCtrlEvent(0, 0);
        FreeConsole();
        CloseHandle(h);
        res != 0
    };
    if sent {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn drain_pipe(raw: usize) {
    let h = raw as *mut c_void;
    if h.is_null() || unsafe { GetFileType(h) } != FILE_TYPE_PIPE {
        return;
    }
    let ev = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
    if ev.is_null() {
        unsafe { CloseHandle(h) };
        return;
    }
    let mut buf = [0u8; 8192];
    loop {
        if unsafe { ResetEvent(ev) } == 0 {
            break;
        }
        let mut ov = OVERLAPPED {
            h_event: ((ev as usize) | 1) as *mut c_void,
            ..Default::default()
        };
        let mut read_n = 0u32;
        let ok = unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut read_n, &mut ov) };
        if ok != 0 {
            if read_n == 0 {
                break;
            }
        } else {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                let mut xfer = 0u32;
                if unsafe { GetOverlappedResult(h, &ov, &mut xfer, 1) } == 0 || xfer == 0 {
                    break;
                }
            } else {
                break;
            }
        }
    }
    unsafe {
        CloseHandle(ev);
        CloseHandle(h);
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if args.len() == 5 && args[1] == "--devos-service-shim" {
        match args[2].as_str() {
            "--ctrl-c" => {
                let Ok(pid) = args[3].parse::<u32>() else {
                    return ExitCode::FAILURE;
                };
                let Ok(ticks) = args[4].parse::<u64>() else {
                    return ExitCode::FAILURE;
                };
                return run_ctrl_c(pid, ticks);
            }
            "--drain-pipes" => {
                let Ok(h1) = args[3].parse::<usize>() else {
                    return ExitCode::FAILURE;
                };
                let Ok(h2) = args[4].parse::<usize>() else {
                    return ExitCode::FAILURE;
                };
                let t1 = thread::spawn(move || drain_pipe(h1));
                let t2 = thread::spawn(move || drain_pipe(h2));
                let _ = t1.join();
                let _ = t2.join();
                return ExitCode::SUCCESS;
            }
            _ => return ExitCode::FAILURE,
        }
    }

    match args.get(1).map(String::as_str) {
        Some("probe-handle") => {
            let raw = args.get(2).and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
            let ftype = unsafe { GetFileType(raw as *mut c_void) };
            println!("HANDLE_TYPE={ftype}");
            let _ = io::stdout().flush();
            ExitCode::SUCCESS
        }
        Some("log-burst") => {
            println!("\x1b[31mANSI_CLEAN\x1b[0m \u{202E}BIDI_SAFE");
            println!("GITHUB_TOKEN=ghp_1234567890abcdefghijklmnopqrstuv");
            println!("{}", "X".repeat(5_000));
            eprintln!("STDERR_MARKER_42");
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            thread::sleep(Duration::from_millis(25));
            ExitCode::SUCCESS
        }
        Some("graceful-ctrl-c") => {
            if let Some(ready) = args.get(2) {
                let _ = fs::write(ready, format!("{}", std::process::id()));
            }
            println!("GRACEFUL_READY");
            let _ = io::stdout().flush();
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end {
                thread::sleep(Duration::from_millis(25));
            }
            ExitCode::SUCCESS
        }
        Some("graceful-trap-zero") => {
            unsafe {
                SetConsoleCtrlHandler(Some(exit_zero_on_ctrl_c), 1);
            }
            if let Some(ready) = args.get(2) {
                let _ = fs::write(ready, format!("{}", std::process::id()));
            }
            println!("TRAP_ZERO_READY");
            let _ = io::stdout().flush();
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end {
                thread::sleep(Duration::from_millis(25));
            }
            ExitCode::SUCCESS
        }
        Some("stubborn-tree") => {
            unsafe {
                SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1);
            }
            let exe = env::current_exe().unwrap();
            let mut child = Command::new(exe)
                .arg("stubborn-child")
                .spawn()
                .unwrap();
            let child_pid = child.id();
            if let Some(ready) = args.get(2) {
                let _ = fs::write(ready, format!("{} {}", std::process::id(), child_pid));
            }
            let end = Instant::now() + Duration::from_secs(45);
            while Instant::now() < end {
                thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            ExitCode::SUCCESS
        }
        Some("stubborn-child") => {
            unsafe {
                SetConsoleCtrlHandler(Some(ignore_ctrl_c), 1);
            }
            thread::sleep(Duration::from_secs(45));
            ExitCode::SUCCESS
        }
        Some("detach-spam") => {
            let ready = args.get(2).cloned().unwrap();
            let go = args.get(3).cloned().unwrap();
            let done = args.get(4).cloned().unwrap();
            let exe = env::current_exe().unwrap();
            let mut child = Command::new(exe)
                .arg("stubborn-child")
                .spawn()
                .unwrap();
            let child_pid = child.id();
            let _ = fs::write(&ready, format!("{} {}", std::process::id(), child_pid));
            let wait_end = Instant::now() + Duration::from_secs(15);
            while !std::path::Path::new(&go).exists() && Instant::now() < wait_end {
                thread::sleep(Duration::from_millis(20));
            }
            let chunk = "D".repeat(8_191) + "\n";
            let mut out = io::stdout();
            let mut err = io::stderr();
            let mut ok = true;
            for _ in 0..48 {
                if out.write_all(chunk.as_bytes()).is_err() {
                    ok = false;
                    break;
                }
            }
            let _ = out.flush();
            for _ in 0..12 {
                if err.write_all(chunk.as_bytes()).is_err() {
                    ok = false;
                    break;
                }
            }
            let _ = err.flush();
            let _ = fs::write(&done, if ok { "SPAM_OK" } else { "SPAM_ERR" });
            thread::sleep(Duration::from_secs(30));
            let _ = child.kill();
            let _ = child.wait();
            ExitCode::SUCCESS
        }
        Some("sleep-ready") => {
            if let Some(ready) = args.get(2) {
                let _ = fs::write(ready, format!("{}", std::process::id()));
            }
            println!("SLEEP_READY");
            let _ = io::stdout().flush();
            thread::sleep(Duration::from_secs(30));
            ExitCode::SUCCESS
        }
        _ => ExitCode::FAILURE,
    }
}
"#;

pub(crate) fn compiled_test_helper_exe() -> &'static Path {
    static HELPER_EXE: OnceLock<PathBuf> = OnceLock::new();
    HELPER_EXE
        .get_or_init(|| {
            let dir =
                std::env::temp_dir().join(format!("devos-win-svc-helper-{}", std::process::id()));
            fs::create_dir_all(&dir).expect("create helper build dir");
            let src = dir.join("helper.rs");
            let exe = dir.join("helper.exe");
            fs::write(&src, TEST_HELPER_SOURCE).expect("write helper source");
            let output = StdCommand::new("rustc")
                .arg("--edition=2021")
                .arg(&src)
                .arg("-o")
                .arg(&exe)
                .output()
                .expect("invoke rustc to compile Windows supervisor test helper");
            assert!(
                output.status.success(),
                "rustc failed compiling test helper:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            exe
        })
        .as_path()
}

fn test_exec_env_for_helper(helper_exe: &Path) -> ExecutionEnv {
    let dir = helper_exe.parent().unwrap().as_os_str().to_owned();
    let mut vars = vec![(OsString::from("PATH"), dir.clone())];
    if let Some(sysroot) = std::env::var_os("SYSTEMROOT") {
        vars.push((OsString::from("SYSTEMROOT"), sysroot));
    }
    ExecutionEnv {
        path_os: Some(dir),
        vars,
    }
}

async fn register_helper_service(
    store: &SettingsRepository,
    project_id: Uuid,
    name: &str,
    helper_exe: &Path,
    args: Vec<String>,
    health_url: Option<String>,
    exec_env: &ExecutionEnv,
) -> Uuid {
    let ServiceMutationResult::Saved { definition, .. } = store
        .services()
        .create_with_env_and_approval(
            ServiceDefinitionInput {
                project_id,
                name: name.to_owned(),
                executable: helper_exe.to_str().unwrap().to_owned(),
                args,
                relative_cwd: String::new(),
                health_url,
                manifest_source: None,
                manifest_script_name: None,
                converted_from_script: None,
            },
            exec_env.clone(),
            async |_| Ok(true),
        )
        .await
        .expect("create test service")
    else {
        panic!("expected Saved service definition");
    };
    Uuid::parse_str(&definition.id).unwrap()
}

fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        return false;
    };
    if raw.is_invalid() {
        return false;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), 0) == WAIT_TIMEOUT }
}

fn force_kill_pid_if_alive(pid: u32, expected_ticks: Option<u64>) {
    let Ok(raw) = (unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            false,
            pid,
        )
    }) else {
        return;
    };
    if raw.is_invalid() {
        return;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    if let Some(ticks) = expected_ticks
        && super::read_process_creation_ticks(&handle) != Some(ticks)
    {
        return;
    }
    unsafe {
        let _ = TerminateProcess(HANDLE(handle.as_raw_handle()), 1);
        let _ = WaitForSingleObject(HANDLE(handle.as_raw_handle()), 2_000);
    }
}

struct ProcessCleanupGuard(Vec<(u32, Option<u64>)>);

impl Drop for ProcessCleanupGuard {
    fn drop(&mut self) {
        for &(pid, ticks) in &self.0 {
            force_kill_pid_if_alive(pid, ticks);
        }
    }
}

async fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(content) = fs::read_to_string(path)
            && !content.trim().is_empty()
        {
            return content;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for marker file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_run_inactive(supervisor: &ServiceSupervisor, run_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let list = supervisor.list_runs().await.unwrap();
        if let Some(run) = list.runs.iter().find(|r| r.run_id == run_id)
            && !run.state.is_active()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for run {run_id} to reach terminal state"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn windows_command_line_roundtrips_through_command_line_to_argv_w() {
    let program = r"C:\Program Files\DevOS Test\node.exe";
    let args: Vec<String> = vec![
        String::new(),
        "simple".into(),
        "with spaces".into(),
        "tab\there".into(),
        r#"quote"inside"#.into(),
        r#"backslashes\\\"before"#.into(),
        r"trailing\backslash\".into(),
        r"C:\Users\Dev User\project\".into(),
        "utf8-tiếng-việt-🚀".into(),
    ];
    let wide = build_windows_command_line(program, &args).unwrap();
    let mut argc = 0i32;
    // SAFETY: `wide` is NUL-terminated UTF-16; returned pointer is freed via `LocalFree`.
    let argv_ptr = unsafe { CommandLineToArgvW(windows::core::PCWSTR(wide.as_ptr()), &mut argc) };
    assert!(!argv_ptr.is_null());
    let mut parsed = Vec::new();
    // SAFETY: `CommandLineToArgvW` returned `argc` valid wide string pointers.
    unsafe {
        let slice = std::slice::from_raw_parts(argv_ptr, argc as usize);
        for &ptr in slice {
            parsed.push(ptr.to_string().unwrap());
        }
        let _ = LocalFree(Some(HLOCAL(argv_ptr.cast())));
    }
    let mut expected = vec![program.to_owned()];
    expected.extend(args);
    assert_eq!(parsed, expected);

    assert!(build_windows_command_line("", &[]).is_err());
    assert!(build_windows_command_line("bad\"exe", &[]).is_err());
    assert!(build_windows_command_line(program, &["bad\0arg".into()]).is_err());
}

#[test]
fn unicode_environment_block_sorts_case_insensitively_and_strips_invalid_keys() {
    let block = build_unicode_environment_block(&[
        (OsString::from("zeta"), OsString::from("1")),
        (OsString::from("Alpha"), OsString::from("2")),
        (OsString::from("=C:"), OsString::from(r"C:\bad")),
        (OsString::from("alpha"), OsString::from("override")),
        (OsString::from(""), OsString::from("empty")),
    ])
    .unwrap();
    assert!(block.ends_with(&[0, 0]));
    let entries: Vec<String> = block[..block.len() - 1]
        .split(|&ch| ch == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    assert_eq!(entries, vec!["alpha=override", "zeta=1"]);
}

#[test]
fn shim_request_parser_accepts_only_strict_canonical_arguments() {
    let ok_ctrl_c = shim::parse_shim_request([
        OsString::from("devos.exe"),
        OsString::from("--devos-service-shim"),
        OsString::from("--ctrl-c"),
        OsString::from("4242"),
        OsString::from("133000000000000000"),
    ]);
    assert_eq!(
        ok_ctrl_c,
        Some(shim::WindowsShimRequest::CtrlC {
            leader_pid: 4242,
            leader_creation_ticks: 133000000000000000,
        })
    );

    let ok_drain = shim::parse_shim_request([
        OsString::from("devos.exe"),
        OsString::from("--devos-service-shim"),
        OsString::from("--drain-pipes"),
        OsString::from("120"),
        OsString::from("124"),
    ]);
    assert_eq!(
        ok_drain,
        Some(shim::WindowsShimRequest::DrainPipes {
            stdout_handle: 120,
            stderr_handle: 124,
        })
    );

    for bad in [
        vec!["devos.exe", "--devos-service-shim"],
        vec!["devos.exe", "--devos-service-shim", "--ctrl-c", "0", "123"],
        vec!["devos.exe", "--devos-service-shim", "--ctrl-c", "4", "123"],
        vec![
            "devos.exe",
            "--devos-service-shim",
            "--ctrl-c",
            "012",
            "123",
        ],
        vec!["devos.exe", "--devos-service-shim", "--ctrl-c", "12", "0"],
        vec![
            "devos.exe",
            "--devos-service-shim",
            "--drain-pipes",
            "120",
            "120",
        ],
        vec!["devos.exe", "--devos-service-shim", "--unknown", "12", "34"],
        vec![
            "devos.exe",
            "--devos-service-shim",
            "--ctrl-c",
            "12",
            "34",
            "extra",
        ],
    ] {
        assert_eq!(
            shim::parse_shim_request(bad.into_iter().map(OsString::from)),
            None
        );
    }
}

#[test]
fn windows_supervisor_isolates_handles_captures_redacted_logs_and_reconciles_on_restart() {
    tauri::async_runtime::block_on(async {
        let helper = compiled_test_helper_exe();
        let exec_env = test_exec_env_for_helper(helper);
        let dir = tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let project_dir = dir.path().join("project");
        fs::create_dir(&project_dir).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, proj) = store.projects().register(project_dir).await.unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            helper.to_path_buf(),
        )
        .await;
        assert!(supervisor.is_available());

        // Secondary instance on same app_data cannot steal the exclusive profile lock.
        let secondary = ServiceSupervisor::open(&app_data, store.pool().clone()).await;
        assert!(!secondary.is_available());
        assert!(
            secondary
                .issue()
                .unwrap_or_default()
                .contains("Another DevOS")
        );
        drop(secondary);

        // 1. Handle-leak isolation: child probes the parent's `supervisor.lock` raw handle value.
        let lock_handle_val = supervisor
            .profile_lock_raw_handle_for_test()
            .expect("profile lock handle must exist");
        let probe_service = register_helper_service(
            &store,
            project_id,
            "Handle Probe",
            helper,
            vec!["probe-handle".into(), lock_handle_val.to_string()],
            None,
            &exec_env,
        )
        .await;
        let probe_run = supervisor
            .start_service_with_env(probe_service, exec_env.clone())
            .await
            .unwrap();
        wait_for_run_inactive(&supervisor, &probe_run.run_id, Duration::from_secs(5)).await;
        let probe_logs = supervisor
            .get_run_logs(
                Uuid::parse_str(&probe_run.run_id).unwrap(),
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(probe_logs.status, LogBufferStatus::Available);
        assert!(
            probe_logs
                .entries
                .iter()
                .any(|e| e.text.contains("HANDLE_TYPE=0")),
            "supervisor.lock handle must NOT be inherited by child; got {:?}",
            probe_logs.entries
        );

        // 2. Bounded in-memory logs: ANSI/bidi stripped, secret redacted, >4KiB truncated, stderr captured.
        let log_service = register_helper_service(
            &store,
            project_id,
            "Log Burst",
            helper,
            vec!["log-burst".into()],
            None,
            &exec_env,
        )
        .await;
        let log_run = supervisor
            .start_service_with_env(log_service, exec_env.clone())
            .await
            .unwrap();
        wait_for_run_inactive(&supervisor, &log_run.run_id, Duration::from_secs(5)).await;
        let logs_dto = supervisor
            .get_run_logs(
                Uuid::parse_str(&log_run.run_id).unwrap(),
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logs_dto.status, LogBufferStatus::Available);
        let all_text: String = logs_dto
            .entries
            .iter()
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains("ANSI_CLEAN"),
            "expected clean ANSI line: {all_text}"
        );
        assert!(!all_text.contains('\x1b'), "ANSI escape must be stripped");
        assert!(
            !all_text.contains('\u{202E}'),
            "bidi override must be stripped"
        );
        assert!(
            !all_text.contains("ghp_1234567890abcdefghijklmnopqrstuv"),
            "GitHub token must be redacted: {all_text}"
        );
        assert!(
            logs_dto.entries.iter().any(|e| e.truncated),
            "5000-byte line must be flagged truncated"
        );
        assert!(
            logs_dto
                .entries
                .iter()
                .any(|e| e.stream == LogStream::Stderr && e.text.contains("STDERR_MARKER_42")),
            "stderr line must be captured"
        );

        // 3. Reopening supervisor reconciles leftover active rows as `app_restarted` and reports PreviousSession logs.
        let stale_run_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'running', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(&stale_run_id)
        .bind(log_service.to_string())
        .execute(store.pool())
        .await
        .unwrap();

        drop(supervisor);
        let reopened = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            helper.to_path_buf(),
        )
        .await;
        assert!(reopened.is_available());
        let list = reopened.list_runs().await.unwrap();
        let reconciled = list
            .runs
            .iter()
            .find(|r| r.run_id == stale_run_id)
            .expect("stale run must exist");
        assert_eq!(reconciled.state, ServiceRunState::Unknown);
        assert_eq!(reconciled.outcome_reason.as_deref(), Some("app_restarted"));

        let prev_logs = reopened
            .get_run_logs(
                Uuid::parse_str(&log_run.run_id).unwrap(),
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prev_logs.status, LogBufferStatus::Unavailable);
        assert_eq!(
            prev_logs.unavailable_reason,
            Some(LogUnavailableReason::PreviousSession)
        );
    });
}

#[test]
fn windows_supervisor_graceful_ctrl_c_force_stop_job_tree_and_phase10_guard() {
    tauri::async_runtime::block_on(async {
        let helper = compiled_test_helper_exe();
        let exec_env = test_exec_env_for_helper(helper);
        let dir = tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let project_dir = dir.path().join("project");
        fs::create_dir(&project_dir).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, proj) = store.projects().register(project_dir).await.unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(350),
            helper.to_path_buf(),
        )
        .await;

        // 1. Default CTRL_C graceful stop (`STATUS_CONTROL_C_EXIT` -> Exited + CTRL_C + stopped).
        let ready_ctrl_c = dir.path().join("ready-ctrl-c.txt");
        let ctrl_c_svc = register_helper_service(
            &store,
            project_id,
            "Graceful Default",
            helper,
            vec![
                "graceful-ctrl-c".into(),
                ready_ctrl_c.to_str().unwrap().to_owned(),
            ],
            None,
            &exec_env,
        )
        .await;
        let run = supervisor
            .start_service_with_env(ctrl_c_svc, exec_env.clone())
            .await
            .unwrap();
        let _ = wait_for_file(&ready_ctrl_c, Duration::from_secs(5)).await;
        let _ = supervisor
            .stop_service(Uuid::parse_str(&run.run_id).unwrap())
            .await
            .unwrap();
        wait_for_run_inactive(&supervisor, &run.run_id, Duration::from_secs(5)).await;
        let runs = supervisor.list_runs().await.unwrap().runs;
        let finished = runs.iter().find(|r| r.run_id == run.run_id).unwrap();
        assert_eq!(finished.state, ServiceRunState::Exited);
        assert_eq!(finished.outcome_reason.as_deref(), Some("stopped"));
        assert_eq!(finished.signal.as_deref(), Some("CTRL_C"));

        // 2. Custom CTRL_C handler exiting with 0 (`Exited`, `exit_code = Some(0)`, `outcome_reason = "stopped"`).
        let ready_zero = dir.path().join("ready-zero.txt");
        let zero_svc = register_helper_service(
            &store,
            project_id,
            "Graceful Trap Zero",
            helper,
            vec![
                "graceful-trap-zero".into(),
                ready_zero.to_str().unwrap().to_owned(),
            ],
            None,
            &exec_env,
        )
        .await;
        let zero_run = supervisor
            .start_service_with_env(zero_svc, exec_env.clone())
            .await
            .unwrap();
        let _ = wait_for_file(&ready_zero, Duration::from_secs(5)).await;
        let _ = supervisor
            .stop_service(Uuid::parse_str(&zero_run.run_id).unwrap())
            .await
            .unwrap();
        wait_for_run_inactive(&supervisor, &zero_run.run_id, Duration::from_secs(5)).await;
        let runs = supervisor.list_runs().await.unwrap().runs;
        let finished_zero = runs.iter().find(|r| r.run_id == zero_run.run_id).unwrap();
        assert_eq!(finished_zero.state, ServiceRunState::Exited);
        assert_eq!(finished_zero.exit_code, Some(0));
        assert_eq!(finished_zero.outcome_reason.as_deref(), Some("stopped"));

        // 3. Stubborn service + grandchild: Phase 10 guard blocks both PIDs, grace timeout unlocks force-stop,
        //    and `commit_force_stop` terminates BOTH leader and grandchild via `TerminateJobObject`.
        let ready_tree = dir.path().join("ready-tree.txt");
        let stubborn_svc = register_helper_service(
            &store,
            project_id,
            "Stubborn Tree",
            helper,
            vec![
                "stubborn-tree".into(),
                ready_tree.to_str().unwrap().to_owned(),
            ],
            None,
            &exec_env,
        )
        .await;
        let stubborn_run = supervisor
            .start_service_with_env(stubborn_svc, exec_env.clone())
            .await
            .unwrap();
        let pids_text = wait_for_file(&ready_tree, Duration::from_secs(5)).await;
        let mut parts = pids_text.split_whitespace();
        let leader_pid: u32 = parts.next().unwrap().parse().unwrap();
        let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
        let leader_ticks = query_live_process_creation_ticks(leader_pid).unwrap();
        let grandchild_ticks = query_live_process_creation_ticks(grandchild_pid).unwrap();
        let _cleanup = ProcessCleanupGuard(vec![
            (leader_pid, Some(leader_ticks)),
            (grandchild_pid, Some(grandchild_ticks)),
        ]);

        let owned = supervisor.active_owned_runs().await;
        assert_eq!(owned.len(), 1);
        assert!(owned[0].known_pids.contains(&(leader_pid, leader_ticks)));
        assert!(
            owned[0]
                .known_pids
                .contains(&(grandchild_pid, grandchild_ticks)),
            "Job Object PID list must include grandchild PID"
        );

        // Phase 10 `signal_system_process` guard must reject signaling both leader and grandchild.
        for (pid, ticks) in [
            (leader_pid, leader_ticks),
            (grandchild_pid, grandchild_ticks),
        ] {
            let key = parse_process_identity(&format!("{pid}:{ticks}")).unwrap();
            let err =
                match PreparedProcessSignal::prepare(key, ProcessSignalAction::Terminate, &owned) {
                    Err(err) => err,
                    Ok(_) => panic!("Phase 10 signal guard must block owned service PID {pid}"),
                };
            assert!(
                matches!(
                    err,
                    ProcessSignalError::ManagedByServices {
                        ref service_name,
                        ..
                    } if service_name == "Stubborn Tree"
                ),
                "expected ManagedByServices for PID {pid}, got {err:?}"
            );
        }

        let run_uuid = Uuid::parse_str(&stubborn_run.run_id).unwrap();
        let stopping = supervisor.stop_service(run_uuid).await.unwrap();
        assert_eq!(stopping.state, ServiceRunState::Stopping);
        assert!(!stopping.force_stop_available);
        assert!(matches!(
            supervisor.prepare_force_stop(run_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));

        tokio::time::sleep(Duration::from_millis(450)).await;
        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        assert_eq!(target.service_name, "Stubborn Tree");

        let forced = supervisor.commit_force_stop(&target).await.unwrap();
        let ForceStopResult::Forced { run: forced_run } = forced else {
            panic!("expected ForceStopResult::Forced, got {forced:?}");
        };
        assert_eq!(forced_run.state, ServiceRunState::Failed);
        assert_eq!(forced_run.signal.as_deref(), Some("JOB_TERMINATE"));
        assert_eq!(forced_run.outcome_reason.as_deref(), Some("force_stopped"));

        // Verify BOTH leader and grandchild are dead.
        let wait_dead = Instant::now() + Duration::from_secs(3);
        while (is_pid_alive(leader_pid) || is_pid_alive(grandchild_pid))
            && Instant::now() < wait_dead
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !is_pid_alive(leader_pid),
            "leader must be terminated by Job"
        );
        assert!(
            !is_pid_alive(grandchild_pid),
            "grandchild must be terminated by Job"
        );
    });
}

#[test]
fn windows_supervisor_leave_running_on_exit_detaches_job_and_drains_large_stdio() {
    tauri::async_runtime::block_on(async {
        let helper = compiled_test_helper_exe();
        let exec_env = test_exec_env_for_helper(helper);
        let dir = tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let project_dir = dir.path().join("project");
        fs::create_dir(&project_dir).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, proj) = store.projects().register(project_dir).await.unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            helper.to_path_buf(),
        )
        .await;

        let ready_file = dir.path().join("detach-ready.txt");
        let go_file = dir.path().join("detach-go.txt");
        let done_file = dir.path().join("detach-done.txt");
        let detach_svc = register_helper_service(
            &store,
            project_id,
            "Detach Spam",
            helper,
            vec![
                "detach-spam".into(),
                ready_file.to_str().unwrap().to_owned(),
                go_file.to_str().unwrap().to_owned(),
                done_file.to_str().unwrap().to_owned(),
            ],
            None,
            &exec_env,
        )
        .await;
        let run = supervisor
            .start_service_with_env(detach_svc, exec_env.clone())
            .await
            .unwrap();
        let pids_text = wait_for_file(&ready_file, Duration::from_secs(5)).await;
        let mut parts = pids_text.split_whitespace();
        let leader_pid: u32 = parts.next().unwrap().parse().unwrap();
        let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
        let leader_ticks = query_live_process_creation_ticks(leader_pid).unwrap();
        let grandchild_ticks = query_live_process_creation_ticks(grandchild_pid).unwrap();
        let _cleanup = ProcessCleanupGuard(vec![
            (leader_pid, Some(leader_ticks)),
            (grandchild_pid, Some(grandchild_ticks)),
        ]);

        supervisor.leave_running_on_exit().await.unwrap();
        assert_eq!(supervisor.active_run_count(), 0);

        let logs_after = supervisor
            .get_run_logs(
                Uuid::parse_str(&run.run_id).unwrap(),
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logs_after.status, LogBufferStatus::Unavailable);
        assert_eq!(
            logs_after.unavailable_reason,
            Some(LogUnavailableReason::LeftRunning)
        );

        let (db_state, db_reason): (String, Option<String>) =
            sqlx::query_as("SELECT state, outcome_reason FROM service_runs WHERE id = ?")
                .bind(&run.run_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(db_state, "unknown");
        assert_eq!(db_reason.as_deref(), Some("left_running_on_exit"));

        // Drop supervisor completely (closing DevOS's Job and pipe handles).
        drop(supervisor);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            is_pid_alive(leader_pid),
            "leader must survive leave_running_on_exit"
        );
        assert!(
            is_pid_alive(grandchild_pid),
            "grandchild must survive leave_running_on_exit"
        );

        // Signal detached process to spam >384 KiB stdout + >96 KiB stderr; `--drain-pipes` must
        // drain it cleanly without blocking or raising EPIPE.
        fs::write(&go_file, "GO").unwrap();
        let spam_result = wait_for_file(&done_file, Duration::from_secs(8)).await;
        assert_eq!(spam_result.trim(), "SPAM_OK");
    });
}

#[test]
fn windows_supervisor_health_lifecycle_and_automation_review_tamper_detection() {
    tauri::async_runtime::block_on(async {
        let helper = compiled_test_helper_exe();
        let exec_env = test_exec_env_for_helper(helper);
        let dir = tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        let project_dir = dir.path().join("project");
        fs::create_dir(&project_dir).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, proj) = store.projects().register(project_dir).await.unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            helper.to_path_buf(),
        )
        .await;
        supervisor.set_health_schedule_for_test(health::HealthProbeSchedule {
            initial_delay: Duration::from_millis(20),
            boot_interval: Duration::from_millis(50),
            steady_interval: Duration::from_millis(50),
            boot_refused_retries: 2,
        });

        // Start a real loopback HTTP health server returning 200 OK.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let ready_file = dir.path().join("health-ready.txt");
        let health_svc = register_helper_service(
            &store,
            project_id,
            "Health Checked",
            helper,
            vec![
                "sleep-ready".into(),
                ready_file.to_str().unwrap().to_owned(),
            ],
            Some(format!("http://127.0.0.1:{port}/healthz")),
            &exec_env,
        )
        .await;

        let run = supervisor
            .start_service_with_env(health_svc, exec_env.clone())
            .await
            .unwrap();
        let _ = wait_for_file(&ready_file, Duration::from_secs(5)).await;

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_healthy = false;
        while Instant::now() < deadline {
            let list = supervisor.list_runs().await.unwrap();
            if let Some(item) = list.runs.iter().find(|r| r.run_id == run.run_id)
                && let Some(ref h) = item.health
                && h.status == ServiceHealthStatus::Healthy
            {
                assert_eq!(h.http_status, Some(200));
                saw_healthy = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(saw_healthy, "service health must transition to Healthy");
        assert!(hits.load(Ordering::SeqCst) >= 1);

        // Stop immediately clears `health` to `None`.
        let stopped = supervisor
            .stop_service(Uuid::parse_str(&run.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.health, None);
        wait_for_run_inactive(&supervisor, &run.run_id, Duration::from_secs(5)).await;
        server_task.abort();

        // Automation preflight & tamper detection:
        let review = supervisor
            .review_automation_start(health_svc, &exec_env)
            .await
            .unwrap();
        let auto_run = supervisor
            .start_with_review(health_svc, exec_env.clone(), Some(&review))
            .await
            .unwrap();
        supervisor
            .stop_service(Uuid::parse_str(&auto_run.run_id).unwrap())
            .await
            .unwrap();
        wait_for_run_inactive(&supervisor, &auto_run.run_id, Duration::from_secs(5)).await;

        let mut tampered_review = review.clone();
        tampered_review.fingerprint = "sha256:tampered".into();
        let err = supervisor
            .start_with_review(health_svc, exec_env, Some(&tampered_review))
            .await
            .unwrap_err();
        assert!(matches!(err, SupervisorError::AutomationChanged));
    });
}
