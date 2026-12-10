use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    os::unix::{fs::PermissionsExt, process::CommandExt as UnixCommandExt},
    path::{Path, PathBuf},
    process::Command as StdCommand,
    sync::{Arc, OnceLock},
    time::Duration,
};

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tauri::async_runtime::block_on;
use tempfile::tempdir;
use uuid::Uuid;

use super::{
    ForceStopResult, ForceStopTarget, LogBufferStatus, LogQueryCursor, LogStream,
    LogUnavailableReason, MAX_RUN_LOG_BYTES, ServiceRunState, ServiceSupervisor, SupervisorError,
    TestHold,
    pidfd::{
        GroupLiveness, MAX_OBSERVED_GROUP_PIDS, PidFd, check_process_group_liveness,
        group_has_live_members, insert_observed_group_pid, parse_proc_stat,
        poll_pidfd_until_exit_or_cancel, read_exact_with_timeout, read_leader_stat,
        scan_proc_group_with_limit, write_all_with_deadline,
    },
    shim::{
        CLOSE_RANGE_CLOEXEC_FLAG, EAGAIN_ERRNO, EINTR_ERRNO, F_GETFD, F_GETFL, F_SETFD, F_SETFL,
        FD_CLOEXEC, MAX_ENV_BYTES, MAX_ENV_VARS, O_CLOEXEC_FLAG, O_NONBLOCK_FLAG, POLLERR_EVENTS,
        POLLHUP_EVENTS, POLLIN_EVENTS, POLLNVAL_EVENTS, PR_SET_CHILD_SUBREAPER, RawPollFd,
        RawSigSet, SHIM_FIRST_CLOSED_FD, SHIM_STATUS_FD, SHIM_STDERR_DRAIN_FD, SHIM_STDERR_FD,
        SHIM_STDOUT_DRAIN_FD, SHIM_STDOUT_FD, SIG_BLOCK_HOW, SIG_SETMASK_HOW, SIGCHLD_NUM,
        SIGPIPE_NUM, WNOHANG_FLAG, decode_env_payload, encode_env_payload, is_shim_request,
        parse_shim_request,
    },
};
use crate::repositories::{
    projects::{Probe, ProjectError},
    services::{
        ServiceDefinitionInput, ServiceError, ServiceMutationResult, env::ExecutionEnv,
        validation::ManifestSource,
    },
    settings::SettingsRepository,
};

const FIXTURE_SOURCE: &str = r#"
use std::{env, fs, io::Write, process::ExitCode, thread, time::Duration};

unsafe extern "C" {
    fn setsid() -> i32;
    fn getpgrp() -> i32;
    fn fork() -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn _exit(status: i32) -> !;
}

const SIGTERM: i32 = 15;
const SIG_IGN: usize = 1;
const PR_SET_NAME: i32 = 15;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("exit-0");
    match mode {
        "exit-0" => ExitCode::SUCCESS,
        "exit-42" => ExitCode::from(42),
        "write-marker" => {
            let marker = args.get(2).expect("marker arg");
            fs::write(marker, "executed").unwrap();
            ExitCode::SUCCESS
        }
        "pid-sleep" => {
            let marker = args.get(2).expect("marker arg");
            let ms = args.get(3).and_then(|s| s.parse::<u64>().ok()).unwrap_or(5_000);
            fs::write(marker, format!("{}", std::process::id())).unwrap();
            thread::sleep(Duration::from_millis(ms));
            ExitCode::SUCCESS
        }
        "sleep" => {
            let ms = args.get(2).and_then(|s| s.parse::<u64>().ok()).unwrap_or(5_000);
            thread::sleep(Duration::from_millis(ms));
            ExitCode::SUCCESS
        }
        "ignore-sigterm" => {
            unsafe { signal(SIGTERM, SIG_IGN); }
            if let Some(marker) = args.get(2) {
                let _ = fs::write(marker, format!("{}", std::process::id()));
            }
            let ms = env::var("DEVOS_FIXTURE_SLEEP_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| args.get(3).and_then(|s| s.parse::<u64>().ok()))
                .unwrap_or(10_000);
            thread::sleep(Duration::from_millis(ms));
            let code = args.get(4).and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
            ExitCode::from(code)
        }
        "leader-exit-child-stays" => {
            let child_marker = args.get(2).expect("marker arg");
            let pid = unsafe { fork() };
            assert!(pid >= 0);
            if pid == 0 {
                let _ = fs::write(child_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(10_000));
                unsafe { _exit(0); }
            }
            ExitCode::SUCCESS
        }
        "leader-short-group-child-long" => {
            let leader_marker = args.get(2).expect("leader marker");
            let child_marker = args.get(3).expect("child marker");
            let leader_ms = args.get(4).and_then(|s| s.parse::<u64>().ok()).unwrap_or(140);
            let child_ms = args.get(5).and_then(|s| s.parse::<u64>().ok()).unwrap_or(450);
            let _ = fs::write(leader_marker, format!("{}", std::process::id()));
            let pid = unsafe { fork() };
            assert!(pid >= 0);
            if pid == 0 {
                let _ = fs::write(child_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(child_ms));
                unsafe { _exit(0); }
            }
            thread::sleep(Duration::from_millis(leader_ms));
            ExitCode::from(7)
        }
        "leader-exits-live-and-zombie-siblings" => {
            let live_marker = args.get(2).expect("live marker arg");
            if let Some(leader_marker) = args.get(4) {
                let _ = fs::write(leader_marker, format!("{}", std::process::id()));
            }
            let live_pid = unsafe { fork() };
            assert!(live_pid >= 0);
            if live_pid == 0 {
                let _ = fs::write(live_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(10_000));
                unsafe { _exit(0); }
            }
            if let Some(zombie_marker) = args.get(3) {
                let zombie_pid = unsafe { fork() };
                assert!(zombie_pid >= 0);
                if zombie_pid == 0 {
                    let _ = fs::write(zombie_marker, format!("{}", std::process::id()));
                    unsafe { _exit(0); }
                }
            }
            ExitCode::SUCCESS
        }
        "non-utf8-child" => {
            let child_marker = args.get(2).expect("marker arg");
            let pid = unsafe { fork() };
            assert!(pid >= 0);
            if pid == 0 {
                let name = b"bad\xffname\0";
                unsafe { prctl(PR_SET_NAME, name.as_ptr() as usize, 0, 0, 0); }
                let _ = fs::write(child_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(10_000));
                unsafe { _exit(0); }
            }
            ExitCode::SUCCESS
        }
        "setsid-escape" => {
            let child_marker = args.get(2).expect("marker arg");
            let child_ms = args.get(4).and_then(|s| s.parse::<u64>().ok()).unwrap_or(3_000);
            let pid = unsafe { fork() };
            assert!(pid >= 0);
            if pid == 0 {
                unsafe { setsid(); }
                let _ = fs::write(child_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(child_ms));
                unsafe { _exit(0); }
            }
            if args.get(3).map(String::as_str) == Some("keep-leader") {
                thread::sleep(Duration::from_millis(5_000));
            } else if args.get(3).map(String::as_str) == Some("ignore-sigterm-leader") {
                unsafe { signal(SIGTERM, SIG_IGN); }
                thread::sleep(Duration::from_millis(10_000));
            }
            ExitCode::SUCCESS
        }
        "inspect-env" => {
            let out = args.get(2).expect("output arg");
            let cwd = env::current_dir().unwrap();
            let pgrp = unsafe { getpgrp() };
            let pid = std::process::id();
            let mut env_keys: Vec<String> = env::vars().map(|(k, _)| k).collect();
            env_keys.sort();
            let open_fds: Vec<u32> = fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()))
                .filter(|fd| *fd >= 3)
                .collect();
            let mut file = fs::File::create(out).unwrap();
            writeln!(file, "cwd={}", cwd.display()).unwrap();
            writeln!(file, "pid_eq_pgrp={}", pid as i32 == pgrp).unwrap();
            writeln!(file, "env={}", env_keys.join(",")).unwrap();
            writeln!(file, "extra_fds={}", open_fds.len()).unwrap();
            ExitCode::SUCCESS
        }
        "lost-exec-ok-tree" => {
            let leader_marker = args.get(2).expect("leader marker");
            let group_marker = args.get(3).expect("group marker");
            let escaped_marker = args.get(4).expect("escaped marker");
            let leader_ms = args.get(5).and_then(|s| s.parse::<u64>().ok()).unwrap_or(10_000);
            let group_ms = args.get(6).and_then(|s| s.parse::<u64>().ok()).unwrap_or(10_000);
            let escaped_ms = args.get(7).and_then(|s| s.parse::<u64>().ok()).unwrap_or(450);

            let group_pid = unsafe { fork() };
            assert!(group_pid >= 0);
            if group_pid == 0 {
                let _ = fs::write(group_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(group_ms));
                unsafe { _exit(0); }
            }

            let escaped_pid = unsafe { fork() };
            assert!(escaped_pid >= 0);
            if escaped_pid == 0 {
                unsafe { setsid(); }
                let _ = fs::write(escaped_marker, format!("{}", std::process::id()));
                thread::sleep(Duration::from_millis(escaped_ms));
                unsafe { _exit(0); }
            }

            while fs::read_to_string(group_marker).map(|s| s.trim().is_empty()).unwrap_or(true)
                || fs::read_to_string(escaped_marker).map(|s| s.trim().is_empty()).unwrap_or(true)
            {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = fs::write(leader_marker, format!("{}", std::process::id()));
            if leader_ms > 0 {
                thread::sleep(Duration::from_millis(leader_ms));
            }
            ExitCode::SUCCESS
        }
        "emit-rich-logs" => {
            // Split multi-byte UTF-8 🚀 (F0 9F 9A 80), progress \r, ANSI/OSC/bidi, secrets, and group child stderr.
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            out.write_all(&b"rocket="[..]).unwrap();
            out.write_all(&"🚀".as_bytes()[..2]).unwrap();
            out.flush().unwrap();
            thread::sleep(Duration::from_millis(15));
            out.write_all(&"🚀\r\n".as_bytes()[2..]).unwrap();
            out.write_all(b"Step 1/3\rStep 2/3\rStep 3/3\r\n").unwrap();
            out.write_all(
                "\x1b[32mINFO\x1b[0m\t\x1b]8;;https://bad.invalid\x1b\\bidi=\u{202e}clean\n"
                    .as_bytes(),
            )
            .unwrap();
            out.write_all(
                b"conn=postgres://user:pass123@localhost:5432/app Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.secret token=ghp_abcdefghijklmnopqrstuvwx12\n",
            )
            .unwrap();
            out.flush().unwrap();

            let child = unsafe { fork() };
            assert!(child >= 0);
            if child == 0 {
                thread::sleep(Duration::from_millis(120));
                err.write_all(b"group-child-final-stderr --api-key=supersecret\n")
                    .unwrap();
                err.flush().unwrap();
                unsafe { _exit(0); }
            }
            ExitCode::SUCCESS
        }
        "emit-flood-and-long" => {
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            let empties = vec![b'\n'; 8_500];
            out.write_all(&empties).unwrap();
            let mut long_line = vec![b'L'; 65_536];
            long_line.push(b'\n');
            err.write_all(&long_line).unwrap();
            err.flush().unwrap();
            let mut row = vec![b'M'; 2_048];
            row.push(b'\n');
            for idx in 0..620 {
                if idx == 619 {
                    let tail = format!("FINAL-SEQ-{idx}\n");
                    out.write_all(tail.as_bytes()).unwrap();
                } else {
                    out.write_all(&row).unwrap();
                }
            }
            out.flush().unwrap();
            ExitCode::SUCCESS
        }
        "escaped-stdio-writer" => {
            let done_marker = args.get(2).expect("done marker");
            let mut out = std::io::stdout();
            out.write_all(b"leader-before-exit\n").unwrap();
            out.flush().unwrap();

            let pid = unsafe { fork() };
            assert!(pid >= 0);
            if pid == 0 {
                unsafe { setsid(); }
                // Keep inherited stdout/stderr open past the 150ms post-exit drain and write > 128 KiB
                // after DevOS detaches so any missing shim drain would raise SIGPIPE or block!
                let chunk = vec![b'E'; 4_096];
                for _ in 0..40 {
                    thread::sleep(Duration::from_millis(12));
                    if out.write_all(&chunk).is_err() || out.write_all(b"\n").is_err() {
                        unsafe { _exit(91); }
                    }
                    let _ = out.flush();
                }
                fs::write(done_marker, "escaped-wrote-cleanly").unwrap();
                unsafe { _exit(0); }
            }
            ExitCode::SUCCESS
        }
        "emit-panic-then-160kib" => {
            let sentinel = args.get(2).expect("sentinel arg");
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            out.write_all(b"BOOT-BEFORE-PANIC\n").unwrap();
            out.write_all(format!("{sentinel} API_KEY=top_secret_leak_check\n").as_bytes())
                .unwrap();
            out.flush().unwrap();

            // Give DevOS's async reader task time to process the sentinel line while `status_read`
            // is held open; if `read_stream_loop` unwound and dropped `pipe::Receiver`, the 160 KiB
            // writes below (> 2.5x the 64 KiB Linux pipe buffer) would block forever.
            thread::sleep(Duration::from_millis(30));

            let payload = "P".repeat(2_560);
            for idx in 0..64 {
                writeln!(out, "FLOOD-{idx:03}-{payload}").unwrap();
            }
            out.flush().unwrap();

            err.write_all(b"STDERR-STILL-CAPTURED --api-key=stderr_secret_123\n")
                .unwrap();
            err.flush().unwrap();

            out.write_all(b"AFTER-160KIB-COMPLETE\n").unwrap();
            out.flush().unwrap();
            ExitCode::SUCCESS
        }
        _ => ExitCode::from(2),
    }
}
"#;

fn fixture_binary() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let src_path = exe_dir.join("devos_lifecycle_fixture.rs");
        let bin_path = exe_dir.join("devos_lifecycle_fixture");
        fs::write(&src_path, FIXTURE_SOURCE).unwrap();
        let output = StdCommand::new("rustc")
            .arg("-O")
            .arg(&src_path)
            .arg("-o")
            .arg(&bin_path)
            .output()
            .expect("rustc must compile lifecycle fixture");
        assert!(
            output.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
        bin_path
    })
}

fn test_exec_env(bin_dir: &Path) -> ExecutionEnv {
    ExecutionEnv {
        path_os: Some(bin_dir.as_os_str().to_owned()),
        vars: vec![
            (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
            (OsString::from("HOME"), OsString::from("/home/dev")),
            (
                OsString::from("DATABASE_URL"),
                OsString::from("postgres://secret"),
            ),
            (OsString::from("GITHUB_TOKEN"), OsString::from("ghp_123")),
            (OsString::from("DEVOS_SECRET"), OsString::from("shh")),
            (OsString::from("APP_MODE"), OsString::from("dev")),
        ],
    }
}

async fn setup_project_and_service(
    store: &SettingsRepository,
    project_dir: &Path,
    bin_dir: &Path,
    name: &str,
    executable: &str,
    args: Vec<String>,
    relative_cwd: &str,
) -> (Uuid, Uuid) {
    fs::create_dir_all(project_dir).unwrap();
    let (_, project) = store
        .projects()
        .register(project_dir.to_owned())
        .await
        .unwrap();
    let project_id: Uuid =
        serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap();
    let ServiceMutationResult::Saved { definition, .. } = store
        .services()
        .create_with_env_and_approval(
            ServiceDefinitionInput {
                project_id,
                name: name.into(),
                executable: executable.into(),
                args,
                relative_cwd: relative_cwd.into(),
                health_url: None,
                manifest_source: None,
                manifest_script_name: None,
                converted_from_script: None,
            },
            test_exec_env(bin_dir),
            async |_| Ok(true),
        )
        .await
        .unwrap()
    else {
        panic!("expected Saved");
    };
    let service_id = Uuid::parse_str(&definition.id).unwrap();
    (project_id, service_id)
}

async fn wait_for_file(path: &Path) -> String {
    for _ in 0..100 {
        if let Ok(content) = fs::read_to_string(path)
            && !content.trim().is_empty()
        {
            return content;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {}", path.display());
}

async fn wait_for_run_terminal(
    supervisor: &ServiceSupervisor,
    run_id: &str,
) -> super::ServiceRunDto {
    for _ in 0..100 {
        let list = supervisor.list_runs().await.unwrap();
        if let Some(run) = list.runs.into_iter().find(|r| r.run_id == run_id)
            && !matches!(
                run.state,
                ServiceRunState::Starting | ServiceRunState::Running | ServiceRunState::Stopping
            )
        {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("run {run_id} did not reach terminal state");
}

fn pid_alive(pid: u32) -> bool {
    matches!(
        read_leader_stat(Path::new("/proc"), pid),
        Ok(Some(stat)) if !matches!(stat.state, 'Z' | 'X')
    )
}

fn kill_pid_if_alive(pid: u32) {
    // SAFETY: Test cleanup for intentionally escaped/left-running test fixture children.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[test]
fn parses_proc_stat_with_spaces_and_parens_in_comm() {
    let raw = b"4242 (my (weird) dev cmd) S 100 4242 4242 0 -1 4194304 10 0 0 0 0 0 0 0 20 0 1 0 987654 12345 10";
    let parsed = parse_proc_stat(4242, raw).unwrap();
    assert_eq!(parsed.pid, 4242);
    assert_eq!(parsed.state, 'S');
    assert_eq!(parsed.ppid, 100);
    assert_eq!(parsed.pgrp, 4242);
    assert_eq!(parsed.starttime, 987654);
}

#[test]
fn pre_exec_isolates_cwd_pgrp_filtered_env_and_descriptors() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let project_dir = fixture.path().join("proj");
        let sub_dir = project_dir.join("apps/web");
        fs::create_dir_all(&sub_dir).unwrap();
        let out_file = fixture.path().join("env-report.txt");

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let (_, service_id) = setup_project_and_service(
            &store,
            &project_dir,
            &bin_dir,
            "Inspect",
            &bin,
            vec!["inspect-env".into(), out_file.to_str().unwrap().to_owned()],
            "apps/web",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;
        let run = supervisor
            .start_service_with_env(service_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let finished = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert_eq!(finished.state, ServiceRunState::Exited);
        assert_eq!(finished.exit_code, Some(0));

        let report = fs::read_to_string(&out_file).unwrap();
        assert!(report.contains(&format!("cwd={}", sub_dir.display())));
        assert!(report.contains("pid_eq_pgrp=true"));
        assert!(report.contains("env=APP_MODE,HOME,PATH"));
        assert!(!report.contains("DATABASE_URL"));
        assert!(!report.contains("GITHUB_TOKEN"));
        assert!(!report.contains("DEVOS_SECRET"));
        // Note: `read_dir("/proc/self/fd")` itself holds 1 fd >= 3 while iterating.
        assert!(report.contains("extra_fds=0") || report.contains("extra_fds=1"));
    });
}

#[test]
fn immediate_exit_zero_nonzero_and_spawn_failure_record_expected_states() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, zero_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-zero"),
            &bin_dir,
            "ExitZero",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;
        let (_, nonzero_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-nonzero"),
            &bin_dir,
            "Exit42",
            &bin,
            vec!["exit-42".into()],
            "",
        )
        .await;

        let bad_exec = bin_dir.join("broken-shebang");
        fs::write(&bad_exec, "#!/nonexistent/devos/interpreter\n").unwrap();
        fs::set_permissions(&bad_exec, fs::Permissions::from_mode(0o755)).unwrap();
        let (_, bad_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-bad"),
            &bin_dir,
            "BadExec",
            "broken-shebang",
            vec![],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;

        let r0 = supervisor
            .start_service_with_env(zero_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let t0 = wait_for_run_terminal(&supervisor, &r0.run_id).await;
        assert_eq!(t0.state, ServiceRunState::Exited);
        assert_eq!(t0.exit_code, Some(0));
        assert_eq!(t0.outcome_reason.as_deref(), Some("exited"));

        let r42 = supervisor
            .start_service_with_env(nonzero_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let t42 = wait_for_run_terminal(&supervisor, &r42.run_id).await;
        assert_eq!(t42.state, ServiceRunState::Failed);
        assert_eq!(t42.exit_code, Some(42));
        assert_eq!(t42.outcome_reason.as_deref(), Some("non_zero_exit"));

        let spawn_err = supervisor
            .start_service_with_env(bad_id, test_exec_env(&bin_dir))
            .await
            .unwrap_err();
        assert!(matches!(spawn_err, SupervisorError::SpawnFailed));
        let runs = supervisor.list_runs().await.unwrap().runs;
        let failed = runs
            .iter()
            .find(|r| r.service_id == bad_id.to_string())
            .unwrap();
        assert_eq!(failed.state, ServiceRunState::Failed);
        assert_eq!(failed.outcome_reason.as_deref(), Some("spawn_failed"));
    });
}

#[test]
fn pidfd_signals_process_group_after_leader_exits_and_detects_escaped_setsid() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let child_marker = fixture.path().join("group-child.pid");
        let (_, group_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-group"),
            &bin_dir,
            "LeaderExits",
            &bin,
            vec![
                "leader-exit-child-stays".into(),
                child_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(500),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(group_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let child_pid: u32 = wait_for_file(&child_marker).await.trim().parse().unwrap();

        // Give the leader time to exit and get reaped by `child.wait()`.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(pid_alive(child_pid));
        let child_stat = read_leader_stat(Path::new("/proc"), child_pid)
            .unwrap()
            .unwrap();
        assert_eq!(
            group_has_live_members(Path::new("/proc"), child_stat.pgrp, 0).unwrap(),
            GroupLiveness::HasLiveMembers
        );

        // Run MUST still be active (running) because the group child is alive.
        let active = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(active.state, ServiceRunState::Running);

        // Stop signals the process group strictly through the retained pidfd after leader exit.
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let stopped = supervisor.stop_service(run_uuid).await.unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
        assert_eq!(stopped.exit_code, Some(0));
        assert_eq!(stopped.outcome_reason.as_deref(), Some("stopped"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!pid_alive(child_pid));

        // Escaped `setsid()` descendant detection.
        let escaped_marker = fixture.path().join("escaped.pid");
        let (_, escaped_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-escaped"),
            &bin_dir,
            "Escaped",
            &bin,
            vec![
                "setsid-escape".into(),
                escaped_marker.to_str().unwrap().to_owned(),
                "keep-leader".into(),
            ],
            "",
        )
        .await;
        let escaped_run = supervisor
            .start_service_with_env(escaped_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let escaped_pid: u32 = wait_for_file(&escaped_marker).await.trim().parse().unwrap();
        let escaped_uuid = Uuid::parse_str(&escaped_run.run_id).unwrap();
        let stopped_escaped = supervisor.stop_service(escaped_uuid).await.unwrap();
        assert!(stopped_escaped.escaped_descendants_warning);
        let listed = supervisor.list_runs().await.unwrap();
        assert!(
            listed
                .runs
                .iter()
                .find(|r| r.run_id == escaped_run.run_id)
                .unwrap()
                .escaped_descendants_warning
        );
        kill_pid_if_alive(escaped_pid);
    });
}

#[test]
fn duplicate_starts_unapproved_drift_and_lifecycle_guards_reject_unsafe_operations() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let project_dir = fixture.path().join("proj");
        let (project_id, service_id) = setup_project_and_service(
            &store,
            &project_dir,
            &bin_dir,
            "Sleeper",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        // Tracked package.json script drift blocks start with ServiceNotApproved.
        let tracked_dir = fixture.path().join("tracked");
        fs::create_dir(&tracked_dir).unwrap();
        fs::write(
            tracked_dir.join("package.json"),
            r#"{"scripts":{"dev":"echo v1"}}"#,
        )
        .unwrap();
        let bun_path = bin_dir.join("bun");
        fs::copy(fixture_binary(), &bun_path).unwrap();
        fs::set_permissions(&bun_path, fs::Permissions::from_mode(0o755)).unwrap();
        let (_, tracked_proj) = store
            .projects()
            .register(tracked_dir.clone())
            .await
            .unwrap();
        let tracked_proj_id: Uuid =
            serde_json::from_value(serde_json::to_value(tracked_proj).unwrap()["id"].clone())
                .unwrap();
        let ServiceMutationResult::Saved {
            definition: tracked_def,
            ..
        } = store
            .services()
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: tracked_proj_id,
                    name: "Tracked".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                test_exec_env(&bin_dir),
                async |_| Ok(true),
            )
            .await
            .unwrap()
        else {
            panic!("expected Saved");
        };
        let tracked_id = Uuid::parse_str(&tracked_def.id).unwrap();
        fs::write(
            tracked_dir.join("package.json"),
            r#"{"scripts":{"dev":"echo tampered"}}"#,
        )
        .unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;

        let drifted_err = supervisor
            .start_service_with_env(tracked_id, test_exec_env(&bin_dir))
            .await
            .unwrap_err();
        assert!(matches!(
            drifted_err,
            SupervisorError::Service(ServiceError::NotApproved)
        ));

        // Concurrent start serialization: one succeeds, second returns ServiceAlreadyRunning.
        let sup_a = supervisor.clone();
        let sup_b = supervisor.clone();
        let env_a = test_exec_env(&bin_dir);
        let env_b = test_exec_env(&bin_dir);
        let task_a = tauri::async_runtime::spawn(async move {
            sup_a.start_service_with_env(service_id, env_a).await
        });
        let task_b = tauri::async_runtime::spawn(async move {
            sup_b.start_service_with_env(service_id, env_b).await
        });
        let res_a = task_a.await.unwrap();
        let res_b = task_b.await.unwrap();
        let run = match (res_a, res_b) {
            (Ok(run), Err(SupervisorError::ServiceAlreadyRunning))
            | (Err(SupervisorError::ServiceAlreadyRunning), Ok(run)) => run,
            other => panic!("expected one Ok and one ServiceAlreadyRunning, got {other:?}"),
        };

        // Guards reject service edit/delete and project removal while active.
        assert!(matches!(
            supervisor.acquire_service_mutation_guard(service_id).await,
            Err(SupervisorError::ServiceRunning)
        ));
        let svc_ids = store
            .services()
            .service_ids_for_project(project_id)
            .await
            .unwrap();
        assert!(matches!(
            supervisor.acquire_project_removal_guards(&svc_ids).await,
            Err(SupervisorError::ServiceRunning)
        ));

        // Stop during Starting state check (dummy run without pidfd never starts SIGTERM deadline).
        let dummy_starting = supervisor.insert_starting_run_for_test(tracked_id).await;
        let dummy_uuid = Uuid::parse_str(&dummy_starting.run_id).unwrap();
        let stopped_starting = supervisor.stop_service(dummy_uuid).await.unwrap();
        assert_eq!(stopped_starting.state, ServiceRunState::Stopping);
        assert!(!stopped_starting.force_stop_available);
        // Clean up dummy test run entry.
        supervisor.leave_running_on_exit().await.unwrap();

        // Re-verify real sleeper run is stopped cleanly if still running.
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let _ = supervisor.stop_service(run_uuid).await;
    });
}

#[test]
fn graceful_timeout_and_force_stop_handle_cancel_confirm_and_stale_ids() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let ready_marker = fixture.path().join("ignoring.pid");

        let (_, service_id) = setup_project_and_service(
            &store,
            &fixture.path().join("proj"),
            &bin_dir,
            "Stubborn",
            &bin,
            vec![
                "ignore-sigterm".into(),
                ready_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        assert!(matches!(
            supervisor.stop_service(Uuid::new_v4()).await,
            Err(SupervisorError::RunNotFound)
        ));

        let run = supervisor
            .start_service_with_env(service_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let pid: u32 = wait_for_file(&ready_marker).await.trim().parse().unwrap();
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();

        // Force stop before graceful timeout fails with ForceStopNotReady.
        assert!(matches!(
            supervisor.prepare_force_stop(run_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));

        // Graceful stop times out -> state remains Stopping with force_stop_available = true.
        let timed_out = supervisor.stop_service(run_uuid).await.unwrap();
        assert_eq!(timed_out.state, ServiceRunState::Stopping);
        assert!(timed_out.force_stop_available);
        assert!(pid_alive(pid));

        // Prepare succeeds, and simulating cancel leaves process running in Stopping state.
        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        assert_eq!(target.service_name, "Stubborn");
        assert!(pid_alive(pid));

        // Confirming Force stop sends SIGKILL via pidfd and records failure.
        let ForceStopResult::Forced { run: forced } =
            supervisor.commit_force_stop(&target).await.unwrap()
        else {
            panic!("expected ForceStopResult::Forced");
        };
        assert_eq!(forced.state, ServiceRunState::Failed);
        assert_eq!(forced.signal.as_deref(), Some("SIGKILL"));
        assert_eq!(forced.outcome_reason.as_deref(), Some("force_stopped"));
        assert!(!forced.force_stop_available);
        assert!(!pid_alive(pid));

        // Stale run ID now returns ServiceNotRunning.
        assert!(matches!(
            supervisor.stop_service(run_uuid).await,
            Err(SupervisorError::ServiceNotRunning)
        ));
        assert!(matches!(
            supervisor.prepare_force_stop(run_uuid).await,
            Err(SupervisorError::ServiceNotRunning)
        ));
    });
}

#[test]
fn profile_lock_and_crash_recovery_protect_concurrent_instances() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (project_id, service_id) = setup_project_and_service(
            &store,
            &fixture.path().join("proj"),
            &bin_dir,
            "CrashRecovery",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        // Pre-populate stale unfinished runs from a crashed session.
        for state in ["starting", "running", "stopping"] {
            sqlx::query(
                "INSERT INTO service_runs (id, service_id, state, started_at)
                 VALUES (?, ?, ?, '2026-11-24T00:00:00.000Z')",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(service_id.to_string())
            .bind(state)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // First supervisor acquires lock and reconciles crashed runs to `unknown` (`app_restarted`).
        let first = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        assert!(first.is_available());
        let reconciled = first.list_runs().await.unwrap();
        assert_eq!(reconciled.runs.len(), 3);
        assert!(reconciled.runs.iter().all(|r| {
            r.state == ServiceRunState::Unknown
                && r.outcome_reason.as_deref() == Some("app_restarted")
        }));

        // Start an active run in the first instance.
        let active_run = first
            .start_service_with_env(service_id, test_exec_env(&bin_dir))
            .await
            .unwrap();

        // Second instance on the same profile fails to acquire lock, never marks first's run
        // unknown, and rejects mutations/lifecycles with Unavailable.
        let second = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        assert!(!second.is_available());
        assert_eq!(
            second.issue(),
            Some("Another DevOS instance owns this profile.")
        );
        assert!(matches!(
            second
                .start_service_with_env(service_id, test_exec_env(&bin_dir))
                .await,
            Err(SupervisorError::Unavailable)
        ));
        assert!(matches!(
            second
                .stop_service(Uuid::parse_str(&active_run.run_id).unwrap())
                .await,
            Err(SupervisorError::Unavailable)
        ));
        assert!(matches!(
            second.acquire_service_mutation_guard(service_id).await,
            Err(SupervisorError::Unavailable)
        ));
        assert!(matches!(
            second.acquire_project_removal_guards(&[project_id]).await,
            Err(SupervisorError::Unavailable)
        ));

        // First instance's run is still `running` in SQLite.
        let state_in_db: String = sqlx::query_scalar("SELECT state FROM service_runs WHERE id = ?")
            .bind(&active_run.run_id)
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state_in_db, "running");

        let _ = first
            .stop_service(Uuid::parse_str(&active_run.run_id).unwrap())
            .await;
    });
}

#[test]
fn shutdown_stop_all_and_leave_running_behave_truthfully() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, clean_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-clean"),
            &bin_dir,
            "Clean",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;
        let ignore_marker = fixture.path().join("stubborn-shutdown.pid");
        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-stubborn"),
            &bin_dir,
            "StubbornShutdown",
            &bin,
            vec![
                "ignore-sigterm".into(),
                ignore_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        // 1. Stop services & quit succeeds when all services obey SIGTERM.
        let clean_run = supervisor
            .start_service_with_env(clean_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        assert!(supervisor.stop_all_on_shutdown().await);
        let clean_done = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == clean_run.run_id)
            .unwrap();
        assert_eq!(clean_done.state, ServiceRunState::Exited);
        assert_eq!(clean_done.exit_code, None);
        assert_eq!(clean_done.signal.as_deref(), Some("SIGTERM"));
        assert_eq!(clean_done.outcome_reason.as_deref(), Some("stopped"));

        // 2. Stop services & quit returns false and keeps DevOS open when a service times out.
        let stubborn_run = supervisor
            .start_service_with_env(stubborn_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let stubborn_pid: u32 = wait_for_file(&ignore_marker).await.trim().parse().unwrap();
        assert!(!supervisor.stop_all_on_shutdown().await);
        let timed_out = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == stubborn_run.run_id)
            .unwrap();
        assert_eq!(timed_out.state, ServiceRunState::Stopping);
        assert!(timed_out.force_stop_available);

        // 3. Leave running & quit marks active runs `unknown` without signaling them.
        supervisor.leave_running_on_exit().await.unwrap();
        assert!(pid_alive(stubborn_pid));
        let left = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == stubborn_run.run_id)
            .unwrap();
        assert_eq!(left.state, ServiceRunState::Unknown);
        assert_eq!(left.outcome_reason.as_deref(), Some("left_running_on_exit"));
        kill_pid_if_alive(stubborn_pid);
    });
}

#[test]
fn proc_stat_handles_non_utf8_comm_and_incomplete_scans_return_uncertain() {
    let mut raw = b"4242 (bad".to_vec();
    raw.extend_from_slice(
        b"\xff\xfe) S 100 4242 4242 0 -1 4194304 10 0 0 0 0 0 0 0 20 0 1 0 987654 12345 10",
    );
    let parsed = parse_proc_stat(4242, &raw).unwrap();
    assert_eq!(parsed.pid, 4242);
    assert_eq!(parsed.state, 'S');
    assert_eq!(parsed.pgrp, 4242);
    assert_eq!(parsed.starttime, 987654);

    // Synthetic /proc checks: non-UTF-8 comm member -> HasLiveMembers; unparseable or scan limit -> Uncertain.
    let proc_dir = tempdir().unwrap();
    let pid_dir = proc_dir.path().join("500");
    fs::create_dir(&pid_dir).unwrap();
    let mut member_stat = b"500 (bad".to_vec();
    member_stat.extend_from_slice(b"\xffname) S 1 500 500 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 1 1");
    fs::write(pid_dir.join("stat"), &member_stat).unwrap();
    let mut known = HashSet::from([(500u32, 100u64)]);
    let found = scan_proc_group_with_limit(proc_dir.path(), 500, 10, &mut known, 64).unwrap();
    assert_eq!(found.liveness, GroupLiveness::HasLiveMembers);
    assert_eq!(found.live_member, Some((500, 100)));

    // Unparseable stat owned by current user -> Uncertain (not VerifiedEmpty).
    fs::write(pid_dir.join("stat"), b"500 (broken").unwrap();
    let uncertain_stat =
        scan_proc_group_with_limit(proc_dir.path(), 999, 10, &mut known, 64).unwrap();
    assert_eq!(uncertain_stat.liveness, GroupLiveness::Uncertain);

    // Exceeding max_pids without finding group members -> Uncertain.
    fs::write(
        pid_dir.join("stat"),
        b"500 (other) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 1 1",
    )
    .unwrap();
    let second_dir = proc_dir.path().join("501");
    fs::create_dir(&second_dir).unwrap();
    fs::write(
        second_dir.join("stat"),
        b"501 (other2) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 1 1",
    )
    .unwrap();
    let uncertain_limit =
        scan_proc_group_with_limit(proc_dir.path(), 999, 10, &mut known, 1).unwrap();
    assert_eq!(uncertain_limit.liveness, GroupLiveness::Uncertain);
}

#[test]
fn non_utf8_child_comm_and_uncertain_liveness_retain_ownership() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let child_marker = fixture.path().join("nonutf8-child.pid");
        let (_, nonutf8_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-nonutf8"),
            &bin_dir,
            "NonUtf8Child",
            &bin,
            vec![
                "non-utf8-child".into(),
                child_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;
        let (_, uncertain_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-uncertain"),
            &bin_dir,
            "Uncertain",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(1000),
            Probe::Linux,
        )
        .await;

        // Live child with non-UTF-8 `comm` keeps run active after leader exits, then SIGTERM stops it cleanly.
        let run = supervisor
            .start_service_with_env(nonutf8_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let child_pid: u32 = wait_for_file(&child_marker).await.trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(pid_alive(child_pid));
        let listed = supervisor.list_runs().await.unwrap();
        let still_running = listed.runs.iter().find(|r| r.run_id == run.run_id).unwrap();
        assert_eq!(still_running.state, ServiceRunState::Running);

        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let stopped = supervisor.stop_service(run_uuid).await.unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
        assert_eq!(stopped.outcome_reason.as_deref(), Some("stopped"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!pid_alive(child_pid));

        // When group liveness is uncertain, monitor_run keeps ownership and pidfd alive instead of dropping the run.
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let u_run = supervisor
            .start_service_with_env(uncertain_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let u_uuid = Uuid::parse_str(&u_run.run_id).unwrap();
        let u_stopping = supervisor.stop_service(u_uuid).await.unwrap();
        assert_eq!(u_stopping.state, ServiceRunState::Stopping);
        assert!(u_stopping.force_stop_available);
        assert_eq!(
            u_stopping.outcome_reason.as_deref(),
            Some("liveness_uncertain")
        );
        assert!(supervisor.has_active_runs());

        supervisor.set_liveness_override_for_test(None);
        let finished = wait_for_run_terminal(&supervisor, &u_run.run_id).await;
        assert_eq!(finished.state, ServiceRunState::Exited);
        assert!(!supervisor.has_active_runs());
    });
}

#[test]
fn post_spawn_setup_failure_aborts_before_exec_and_cleans_up() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let exec_marker = fixture.path().join("must-not-exist.txt");

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-gate"),
            &bin_dir,
            "AbortedSpawn",
            &bin,
            vec![
                "write-marker".into(),
                exec_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        supervisor.set_fail_post_spawn_for_test(true);
        let err = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap_err();
        assert!(matches!(err, SupervisorError::SpawnFailed));
        assert!(
            !exec_marker.exists(),
            "execve must not run when post-spawn setup fails"
        );
        assert!(!supervisor.has_active_runs());
    });
}

#[test]
fn start_races_with_shutdown_close_check_cancel_stop_all_and_leave_running() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let pid_marker = fixture.path().join("raced-leave.pid");

        let (_, sleep_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-race-sleep"),
            &bin_dir,
            "RaceSleep",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;
        let (_, marker_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-race-marker"),
            &bin_dir,
            "RaceMarker",
            &bin,
            vec![
                "pid-sleep".into(),
                pid_marker.to_str().unwrap().to_owned(),
                "5000".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;

        // 1. In-flight start while active_run_count == 0 pauses in preparation; begin_close_check blocks
        // new starts and waits for the in-flight start to become visible as active.
        let hold = TestHold::new();
        supervisor.set_prepare_hold_for_test(Some(Arc::clone(&hold)));
        let sup_start = supervisor.clone();
        let env_start = test_exec_env(&bin_dir);
        let start_handle = tauri::async_runtime::spawn(async move {
            sup_start.start_service_with_env(sleep_svc, env_start).await
        });
        hold.wait_until_entered().await;
        assert_eq!(supervisor.active_run_count(), 0);

        let sup_close = supervisor.clone();
        let close_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let close_done_flag = Arc::clone(&close_done);
        let close_handle = tauri::async_runtime::spawn(async move {
            let result = sup_close.begin_close_check().await;
            close_done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            result
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!close_done.load(std::sync::atomic::Ordering::SeqCst));

        // New starts during close check are rejected immediately.
        assert!(matches!(
            supervisor
                .start_service_with_env(marker_svc, test_exec_env(&bin_dir))
                .await,
            Err(SupervisorError::ShuttingDown)
        ));

        // Release in-flight start -> begin_close_check observes the active run (`1`).
        hold.release();
        let started_run = start_handle.await.unwrap().unwrap();
        assert_eq!(close_handle.await.unwrap(), 1);
        assert_eq!(supervisor.active_run_count(), 1);

        // 2. Cancel reopens start admission; Stop services & quit stops the raced run cleanly.
        supervisor.reopen_start_admission();
        let raced_leave_run = supervisor
            .start_service_with_env(marker_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let raced_pid: u32 = wait_for_file(&pid_marker).await.trim().parse().unwrap();

        assert!(supervisor.stop_all_on_shutdown().await);
        assert!(!supervisor.has_active_runs());
        assert!(!pid_alive(raced_pid));
        let stopped_first = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == started_run.run_id)
            .unwrap();
        assert_eq!(stopped_first.state, ServiceRunState::Exited);
        assert_eq!(stopped_first.signal.as_deref(), Some("SIGTERM"));
        let _ = raced_leave_run;

        // 3. Reopen and verify close-check -> Leave running & quit marks active run `unknown`.
        let _ = fs::remove_file(&pid_marker);
        supervisor.reopen_start_admission();
        let hold2 = TestHold::new();
        supervisor.set_prepare_hold_for_test(Some(Arc::clone(&hold2)));
        let sup_start2 = supervisor.clone();
        let env_start2 = test_exec_env(&bin_dir);
        let h2 = tauri::async_runtime::spawn(async move {
            sup_start2
                .start_service_with_env(marker_svc, env_start2)
                .await
        });
        hold2.wait_until_entered().await;
        let sup_close2 = supervisor.clone();
        let c2 = tauri::async_runtime::spawn(async move { sup_close2.begin_close_check().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        hold2.release();
        let left_run = h2.await.unwrap().unwrap();
        assert_eq!(c2.await.unwrap(), 1);
        let left_pid: u32 = wait_for_file(&pid_marker).await.trim().parse().unwrap();
        supervisor.leave_running_on_exit().await.unwrap();
        assert!(pid_alive(left_pid));
        let left_dto = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == left_run.run_id)
            .unwrap();
        assert_eq!(left_dto.state, ServiceRunState::Unknown);
        kill_pid_if_alive(left_pid);
    });
}

#[test]
fn project_removal_serializes_creation_and_rejects_second_instance_or_stale_count() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let project_dir = fixture.path().join("proj");
        fs::create_dir(&project_dir).unwrap();
        let (_, project) = store.projects().register(project_dir).await.unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap();

        let first = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        let second = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        assert!(matches!(
            second.acquire_project_mutation_guard(project_id).await,
            Err(SupervisorError::Unavailable)
        ));

        // Project mutation guard serializes removal against creation.
        let project_guard = first
            .acquire_project_mutation_guard(project_id)
            .await
            .unwrap();
        let first_clone = first.clone();
        let waited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waited_flag = std::sync::Arc::clone(&waited);
        let waiter = tauri::async_runtime::spawn(async move {
            let _g = first_clone
                .acquire_project_mutation_guard(project_id)
                .await
                .unwrap();
            waited_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waited.load(std::sync::atomic::Ordering::SeqCst));
        drop(project_guard);
        waiter.await.unwrap();
        assert!(waited.load(std::sync::atomic::Ordering::SeqCst));

        // Stale service count rollback protection inside remove_checked.
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let ServiceMutationResult::Saved { .. } = store
            .services()
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "AddedBeforeCommit".into(),
                    executable: bin,
                    args: vec!["exit-0".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                test_exec_env(&bin_dir),
                async |_| Ok(true),
            )
            .await
            .unwrap()
        else {
            panic!("expected Saved");
        };
        assert!(matches!(
            store.projects().remove_checked(project_id, 0).await,
            Err(ProjectError::RemoveConflict)
        ));
        store
            .projects()
            .remove_checked(project_id, 1)
            .await
            .unwrap();
    });
}

#[test]
fn active_run_remains_visible_past_recent_history_limit() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, active_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-active"),
            &bin_dir,
            "ActiveLong",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;
        let (_, spam_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-spam"),
            &bin_dir,
            "HistorySpam",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;

        let active_run = supervisor
            .start_service_with_env(active_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();

        // Insert 55 newer finished history rows into service_runs.
        for idx in 0..55 {
            sqlx::query(
                "INSERT INTO service_runs (id, service_id, state, started_at, ended_at, exit_code, outcome_reason)
                 VALUES (?, ?, 'exited', ?, ?, 0, 'exited')",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(spam_svc.to_string())
            .bind(format!("2099-01-01T00:00:{idx:02}.000Z"))
            .bind(format!("2099-01-01T00:00:{idx:02}.100Z"))
            .execute(store.pool())
            .await
            .unwrap();
        }

        let runs = supervisor.list_runs().await.unwrap().runs;
        let found = runs.iter().find(|r| r.run_id == active_run.run_id);
        assert!(
            found.is_some(),
            "active run must remain visible beyond 50 history limit"
        );
        assert_eq!(found.unwrap().state, ServiceRunState::Running);

        let stopped = supervisor
            .stop_service(Uuid::parse_str(&active_run.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
    });
}

#[test]
fn sqlite_failures_disable_supervisor_on_startup_and_keep_ownership_on_exit() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-db"),
            &bin_dir,
            "DbFail",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        // 1. Read-only SQLite connection during startup reconciliation disables supervisor.
        sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'running', '2026-11-24T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(svc_id.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        let ro_app_data = fixture.path().join("ro-app-data");
        let ro_pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(app_data.join("storage/settings.sqlite3"))
                    .read_only(true),
            )
            .await
            .unwrap();
        let ro_supervisor = ServiceSupervisor::open_for_test(
            &ro_app_data,
            ro_pool,
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        assert!(!ro_supervisor.is_available());
        assert_eq!(
            ro_supervisor.issue(),
            Some("DevOS could not reconcile previous service runs in storage.")
        );

        // 2. Write failure during leave_running_on_exit keeps active run ownership and pidfd alive.
        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;
        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();

        sqlx::query(
            "CREATE TRIGGER test_fail_leave_running
             BEFORE UPDATE ON service_runs
             WHEN NEW.outcome_reason = 'left_running_on_exit'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated sqlite write failure');
             END;",
        )
        .execute(store.pool())
        .await
        .unwrap();

        let leave_err = supervisor.leave_running_on_exit().await.unwrap_err();
        assert!(matches!(leave_err, SupervisorError::Database(_)));
        assert!(supervisor.has_active_runs());
        let still_active = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(still_active.state, ServiceRunState::Running);

        sqlx::query("DROP TRIGGER test_fail_leave_running")
            .execute(store.pool())
            .await
            .unwrap();

        // Ownership was retained, so DevOS can still stop the run cleanly.
        let stopped = supervisor
            .stop_service(Uuid::parse_str(&run.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
    });
}

#[test]
fn unexpected_signals_force_stop_cleanup_pending_and_controlled_starting_stop_report_truthfully() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let unexp_marker = fixture.path().join("unexp.pid");
        let (_, unexp_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-unexp"),
            &bin_dir,
            "UnexpectedSig",
            &bin,
            vec![
                "pid-sleep".into(),
                unexp_marker.to_str().unwrap().to_owned(),
                "5000".into(),
            ],
            "",
        )
        .await;

        let force_marker = fixture.path().join("force-pending.pid");
        let (_, force_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-force-pending"),
            &bin_dir,
            "ForcePending",
            &bin,
            vec![
                "ignore-sigterm".into(),
                force_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let (_, start_stop_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-starting-stop"),
            &bin_dir,
            "StartingStop",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        // 1. Unexpected external SIGTERM marks Failed (`signaled`), not Exited.
        let unexp_run = supervisor
            .start_service_with_env(unexp_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let unexp_pid: u32 = wait_for_file(&unexp_marker).await.trim().parse().unwrap();
        // SAFETY: sending external SIGTERM to test unexpected termination classification.
        unsafe {
            libc::kill(unexp_pid as libc::pid_t, libc::SIGTERM);
        }
        let unexp_done = wait_for_run_terminal(&supervisor, &unexp_run.run_id).await;
        assert_eq!(unexp_done.state, ServiceRunState::Failed);
        assert_eq!(unexp_done.signal.as_deref(), Some("SIGTERM"));
        assert_eq!(unexp_done.outcome_reason.as_deref(), Some("signaled"));

        // 2. Force stop reports sigkill_sent_cleanup_pending until group cleanup is verified.
        let f_run = supervisor
            .start_service_with_env(force_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&force_marker).await;
        let f_uuid = Uuid::parse_str(&f_run.run_id).unwrap();
        let timed_out = supervisor.stop_service(f_uuid).await.unwrap();
        assert!(timed_out.force_stop_available);
        let f_target = supervisor.prepare_force_stop(f_uuid).await.unwrap();
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let ForceStopResult::SignalSent {
            run: pending_cleanup,
        } = supervisor.commit_force_stop(&f_target).await.unwrap()
        else {
            panic!("expected ForceStopResult::SignalSent");
        };
        assert_eq!(pending_cleanup.state, ServiceRunState::Stopping);
        assert!(!pending_cleanup.force_stop_available);
        assert_eq!(
            pending_cleanup.outcome_reason.as_deref(),
            Some("sigkill_sent_cleanup_pending")
        );
        supervisor.set_liveness_override_for_test(None);
        let forced_done = wait_for_run_terminal(&supervisor, &f_run.run_id).await;
        assert_eq!(forced_done.state, ServiceRunState::Failed);
        assert_eq!(forced_done.outcome_reason.as_deref(), Some("force_stopped"));

        // 3. Stop during a controlled real Starting transition cleanly exits with SIGTERM.
        let hold = TestHold::new();
        supervisor.set_starting_hold_for_test(Some(Arc::clone(&hold)));
        let sup_start = supervisor.clone();
        let env_start = test_exec_env(&bin_dir);
        let start_task = tauri::async_runtime::spawn(async move {
            sup_start
                .start_service_with_env(start_stop_svc, env_start)
                .await
        });
        hold.wait_until_entered().await;
        let runs = supervisor.list_runs().await.unwrap().runs;
        let starting = runs
            .iter()
            .find(|r| {
                r.service_id == start_stop_svc.to_string() && r.state == ServiceRunState::Starting
            })
            .expect("expected active Starting run")
            .clone();
        let sup_stop = supervisor.clone();
        let stop_uuid = Uuid::parse_str(&starting.run_id).unwrap();
        let stop_task =
            tauri::async_runtime::spawn(async move { sup_stop.stop_service(stop_uuid).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        hold.release();

        let _ = start_task.await.unwrap().unwrap();
        let stopped_from_starting = stop_task.await.unwrap().unwrap();
        assert_eq!(stopped_from_starting.state, ServiceRunState::Exited);
        assert_eq!(stopped_from_starting.exit_code, None);
        assert_eq!(stopped_from_starting.signal.as_deref(), Some("SIGTERM"));
        assert_eq!(
            stopped_from_starting.outcome_reason.as_deref(),
            Some("stopped")
        );
    });
}

#[test]
fn pidfd_and_proc_disagreement_is_treated_as_uncertain_and_retains_ownership() {
    block_on(async {
        use std::os::unix::process::CommandExt;

        let fixture = tempdir().unwrap();
        let empty_proc = fixture.path().join("empty-proc");
        fs::create_dir(&empty_proc).unwrap();
        let unrelated_proc = fixture.path().join("unrelated-proc");
        let unrelated_entry = unrelated_proc.join("99999");
        fs::create_dir_all(&unrelated_entry).unwrap();
        fs::write(
            unrelated_entry.join("stat"),
            b"99999 (other) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 100 1 1",
        )
        .unwrap();

        // Direct check: real running fixture with valid pidfd vs synthetic /proc views omitting it.
        let pid_marker = fixture.path().join("direct-live.pid");
        let mut cmd = StdCommand::new(fixture_binary());
        cmd.args(["pid-sleep", pid_marker.to_str().unwrap(), "5000"]);
        // SAFETY: `pre_exec` puts the fixture in its own process group cleanly.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let live_pid = child.id();
        let _ = wait_for_file(&pid_marker).await;
        let pidfd = PidFd::open(live_pid).unwrap();
        let starttime = read_leader_stat(Path::new("/proc"), live_pid)
            .unwrap()
            .unwrap()
            .starttime;
        assert!(pidfd.send_signal_process_group(0).is_ok());

        let mut known = HashSet::from([(live_pid, starttime)]);
        let empty_inspection =
            check_process_group_liveness(&pidfd, &empty_proc, live_pid, starttime, &mut known);
        assert_eq!(empty_inspection.liveness, GroupLiveness::Uncertain);

        let unrelated_inspection =
            check_process_group_liveness(&pidfd, &unrelated_proc, live_pid, starttime, &mut known);
        assert_eq!(unrelated_inspection.liveness, GroupLiveness::Uncertain);

        let _ = pidfd.send_signal_process_group(libc::SIGKILL);
        let _ = child.wait();

        // Supervisor check: leader exits while child stays alive, and synthetic /proc omits child.
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let child_marker = fixture.path().join("omitted-child.pid");
        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-disagree"),
            &bin_dir,
            "DisagreeProc",
            &bin,
            vec![
                "leader-exit-child-stays".into(),
                child_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(250),
            Probe::Linux,
        )
        .await;
        supervisor.set_proc_root_for_test(Some(empty_proc));

        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let child_pid: u32 = wait_for_file(&child_marker).await.trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(pid_alive(child_pid));
        assert!(supervisor.has_active_runs());
        let active = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(active.state, ServiceRunState::Running);
        assert_eq!(active.outcome_reason.as_deref(), Some("liveness_uncertain"));

        supervisor.set_proc_root_for_test(None);
        let stopped = supervisor
            .stop_service(Uuid::parse_str(&run.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
        assert_eq!(stopped.outcome_reason.as_deref(), Some("stopped"));
        assert!(!supervisor.has_active_runs());
        assert!(!pid_alive(child_pid));
    });
}

#[test]
fn post_exec_sqlite_failure_retains_ownership_across_signal_failure_and_outliving_child() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let child_marker = fixture.path().join("post-exec-child.pid");

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-post-exec"),
            &bin_dir,
            "PostExecFail",
            &bin,
            vec![
                "leader-exit-child-stays".into(),
                child_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(1000),
            Probe::Linux,
        )
        .await;

        sqlx::query(
            "CREATE TRIGGER test_fail_post_exec_running
             BEFORE UPDATE ON service_runs
             WHEN NEW.state = 'running'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated post-exec running write failure');
             END;",
        )
        .execute(store.pool())
        .await
        .unwrap();

        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::EPERM)));
        let err = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap_err();
        assert!(matches!(err, SupervisorError::Database(_)));

        sqlx::query("DROP TRIGGER test_fail_post_exec_running")
            .execute(store.pool())
            .await
            .unwrap();

        let child_pid: u32 = wait_for_file(&child_marker).await.trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(pid_alive(child_pid));
        assert!(supervisor.has_active_runs());

        let runs = supervisor.list_runs().await.unwrap().runs;
        let retained = runs
            .iter()
            .find(|r| r.service_id == svc_id.to_string())
            .expect("retained run must stay visible after post-exec failure");
        assert_eq!(retained.state, ServiceRunState::Stopping);
        assert!(retained.stop_retry_available);
        assert!(!retained.force_stop_available);
        assert_eq!(
            retained.outcome_reason.as_deref(),
            Some("post_exec_db_and_signal_failed")
        );

        let stopped = supervisor
            .stop_service(Uuid::parse_str(&retained.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
        assert!(!supervisor.has_active_runs());
        assert!(!pid_alive(child_pid));
    });
}

#[test]
fn graceful_stop_deadline_gates_force_stop_under_uncertain_liveness_queued_starting_and_repeated_stops()
 {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, uncertain_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-deadline-uncertain"),
            &bin_dir,
            "UncertainDeadline",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;
        let ignore_marker = fixture.path().join("deadline-stubborn.pid");
        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-deadline-stubborn"),
            &bin_dir,
            "StubbornDeadline",
            &bin,
            vec![
                "ignore-sigterm".into(),
                ignore_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(350),
            Probe::Linux,
        )
        .await;

        // A. Uncertain liveness must not enable Force stop before the graceful deadline elapses.
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let u_run = supervisor
            .start_service_with_env(uncertain_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let u_uuid = Uuid::parse_str(&u_run.run_id).unwrap();
        let sup_stop = supervisor.clone();
        let stop_handle =
            tauri::async_runtime::spawn(async move { sup_stop.stop_service(u_uuid).await });
        tokio::time::sleep(Duration::from_millis(80)).await;

        let mid = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == u_run.run_id)
            .unwrap();
        assert_eq!(mid.state, ServiceRunState::Stopping);
        assert_eq!(mid.outcome_reason.as_deref(), Some("liveness_uncertain"));
        assert!(!mid.force_stop_available);
        assert!(matches!(
            supervisor.prepare_force_stop(u_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));
        let unready_target = ForceStopTarget {
            run_id: u_run.run_id.clone(),
            service_id: uncertain_svc.to_string(),
            service_name: "UncertainDeadline".into(),
            project_name: "p-deadline-uncertain".into(),
        };
        assert!(matches!(
            supervisor.commit_force_stop(&unready_target).await,
            Err(SupervisorError::ForceStopNotReady)
        ));

        let after_deadline = stop_handle.await.unwrap().unwrap();
        assert_eq!(after_deadline.state, ServiceRunState::Stopping);
        assert!(after_deadline.force_stop_available);
        assert!(supervisor.prepare_force_stop(u_uuid).await.is_ok());
        supervisor.set_liveness_override_for_test(None);
        let _ = wait_for_run_terminal(&supervisor, &u_run.run_id).await;

        // B. Queued Stop during Starting must not begin the deadline before SIGTERM delivery,
        // and repeated Stop requests must not shorten or reset it.
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let hold = TestHold::new();
        supervisor.set_starting_hold_for_test(Some(Arc::clone(&hold)));
        let sup_start = supervisor.clone();
        let env_start = test_exec_env(&bin_dir);
        let start_handle = tauri::async_runtime::spawn(async move {
            sup_start
                .start_service_with_env(uncertain_svc, env_start)
                .await
        });
        hold.wait_until_entered().await;
        let queued = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| {
                r.service_id == uncertain_svc.to_string() && r.state == ServiceRunState::Starting
            })
            .unwrap();
        let s_uuid = Uuid::parse_str(&queued.run_id).unwrap();

        let sup_stop1 = supervisor.clone();
        let stop1_handle =
            tauri::async_runtime::spawn(async move { sup_stop1.stop_service(s_uuid).await });
        // Wait longer than the 350ms grace timeout while still held before SIGTERM delivery.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let pre_sigterm = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == queued.run_id)
            .unwrap();
        assert!(!pre_sigterm.force_stop_available);
        assert!(matches!(
            supervisor.prepare_force_stop(s_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));

        // `stop1_handle` waited in `Starting` past `stop_grace_timeout` before SIGTERM could
        // be delivered, so its return MUST keep `force_stop_available == false`.
        let timed_out_1 = stop1_handle.await.unwrap().unwrap();
        assert_eq!(timed_out_1.state, ServiceRunState::Stopping);
        assert!(!timed_out_1.force_stop_available);

        // Release Starting -> SIGTERM is delivered now; deadline starts at delivery, not 400ms ago.
        hold.release();
        let _ = start_handle.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(matches!(
            supervisor.prepare_force_stop(s_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));

        // Calling stop_service again must wait the full deadline from SIGTERM delivery without
        // shortening or resetting it.
        let sup_stop2 = supervisor.clone();
        let stop2_handle =
            tauri::async_runtime::spawn(async move { sup_stop2.stop_service(s_uuid).await });
        let timed_out_2 = stop2_handle.await.unwrap().unwrap();
        assert!(timed_out_2.force_stop_available);
        supervisor.set_liveness_override_for_test(None);
        let _ = wait_for_run_terminal(&supervisor, &queued.run_id).await;

        // C. Repeated Stop on a running process ignoring SIGTERM enforces the initial 350ms deadline.
        let r_run = supervisor
            .start_service_with_env(stubborn_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&ignore_marker).await;
        let r_uuid = Uuid::parse_str(&r_run.run_id).unwrap();
        let sup_r1 = supervisor.clone();
        let r1_handle =
            tauri::async_runtime::spawn(async move { sup_r1.stop_service(r_uuid).await });
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(matches!(
            supervisor.prepare_force_stop(r_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));
        let sup_r2 = supervisor.clone();
        let r2_handle =
            tauri::async_runtime::spawn(async move { sup_r2.stop_service(r_uuid).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(matches!(
            supervisor.prepare_force_stop(r_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));
        assert!(r1_handle.await.unwrap().unwrap().force_stop_available);
        assert!(r2_handle.await.unwrap().unwrap().force_stop_available);

        let r_target = supervisor.prepare_force_stop(r_uuid).await.unwrap();
        let ForceStopResult::Forced { run: forced } =
            supervisor.commit_force_stop(&r_target).await.unwrap()
        else {
            panic!("expected ForceStopResult::Forced");
        };
        assert_eq!(forced.state, ServiceRunState::Failed);
        assert_eq!(forced.outcome_reason.as_deref(), Some("force_stopped"));
    });
}

#[test]
fn commit_force_stop_records_actual_sigkill_result_on_success_esrch_and_error() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let ignore_marker = fixture.path().join("sigkill-paths.pid");
        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-sigkill-err"),
            &bin_dir,
            "SigkillPaths",
            &bin,
            vec![
                "ignore-sigterm".into(),
                ignore_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;
        let esrch_marker = fixture.path().join("esrch-paths.pid");
        let (_, clean_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-esrch"),
            &bin_dir,
            "EsrchPath",
            &bin,
            vec![
                "ignore-sigterm".into(),
                esrch_marker.to_str().unwrap().to_owned(),
                "250".into(),
                "0".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(180),
            Probe::Linux,
        )
        .await;

        // 0. Cancelled serializes as outcome = "cancelled".
        let cancelled_json = serde_json::to_value(ForceStopResult::Cancelled).unwrap();
        assert_eq!(cancelled_json["outcome"], "cancelled");

        // 1. EPERM on SIGKILL surfaces StopFailed without recording sigkill_sent_cleanup_pending or force_stopped.
        let s_run = supervisor
            .start_service_with_env(stubborn_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&ignore_marker).await;
        let s_uuid = Uuid::parse_str(&s_run.run_id).unwrap();
        let timed_out = supervisor.stop_service(s_uuid).await.unwrap();
        assert!(timed_out.force_stop_available);
        let s_target = supervisor.prepare_force_stop(s_uuid).await.unwrap();

        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::EPERM)));
        let err = supervisor.commit_force_stop(&s_target).await.unwrap_err();
        assert!(matches!(err, SupervisorError::StopFailed));
        let still_stopping = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == s_run.run_id)
            .unwrap();
        assert_eq!(still_stopping.state, ServiceRunState::Stopping);
        assert!(still_stopping.force_stop_available);
        assert_eq!(still_stopping.outcome_reason.as_deref(), Some("stopped"));

        // 2. Real SIGKILL success returns Forced and preserves actual signal in history.
        let s_retry_target = supervisor.prepare_force_stop(s_uuid).await.unwrap();
        let ForceStopResult::Forced { run: forced } =
            supervisor.commit_force_stop(&s_retry_target).await.unwrap()
        else {
            panic!("expected ForceStopResult::Forced");
        };
        assert_eq!(forced.state, ServiceRunState::Failed);
        assert_eq!(forced.signal.as_deref(), Some("SIGKILL"));
        assert_eq!(forced.outcome_reason.as_deref(), Some("force_stopped"));

        // 3a. ESRCH during SIGKILL while cleanup liveness is still uncertain returns AlreadyExited (pending),
        // without attributing the exit to force-stop, and disables force_stop_available.
        let _ = fs::remove_file(&esrch_marker);
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let p_run = supervisor
            .start_service_with_env(clean_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&esrch_marker).await;
        let p_uuid = Uuid::parse_str(&p_run.run_id).unwrap();
        let p_timed_out = supervisor.stop_service(p_uuid).await.unwrap();
        assert!(p_timed_out.force_stop_available);
        let p_target = supervisor.prepare_force_stop(p_uuid).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::ESRCH)));
        let ForceStopResult::AlreadyExited {
            run: pending_already_exited,
        } = supervisor.commit_force_stop(&p_target).await.unwrap()
        else {
            panic!("expected ForceStopResult::AlreadyExited for pending cleanup");
        };
        assert_eq!(pending_already_exited.state, ServiceRunState::Stopping);
        assert!(!pending_already_exited.force_stop_available);
        assert_eq!(
            pending_already_exited.outcome_reason.as_deref(),
            Some("exited_pending_reconciliation")
        );
        supervisor.set_liveness_override_for_test(None);
        let p_settled = wait_for_run_terminal(&supervisor, &p_run.run_id).await;
        assert_eq!(p_settled.state, ServiceRunState::Exited);
        assert_eq!(p_settled.exit_code, Some(0));
        assert_eq!(p_settled.outcome_reason.as_deref(), Some("stopped"));

        // 3b. ESRCH during SIGKILL returns AlreadyExited once group emptiness settles.
        let _ = fs::remove_file(&esrch_marker);
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let e_run = supervisor
            .start_service_with_env(clean_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&esrch_marker).await;
        let e_uuid = Uuid::parse_str(&e_run.run_id).unwrap();
        let e_timed_out = supervisor.stop_service(e_uuid).await.unwrap();
        assert!(e_timed_out.force_stop_available);
        let e_target = supervisor.prepare_force_stop(e_uuid).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::ESRCH)));
        let sup_clear = supervisor.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            sup_clear.set_liveness_override_for_test(None);
        });
        let ForceStopResult::AlreadyExited { run: reconciled } =
            supervisor.commit_force_stop(&e_target).await.unwrap()
        else {
            panic!("expected ForceStopResult::AlreadyExited");
        };
        assert_eq!(reconciled.state, ServiceRunState::Exited);
        assert_eq!(reconciled.exit_code, Some(0));
        assert_eq!(reconciled.outcome_reason.as_deref(), Some("stopped"));
    });
}

#[test]
fn zombie_sibling_in_proc_does_not_drop_ownership_of_live_group_child() {
    block_on(async {
        use std::os::unix::process::CommandExt;

        let fixture = tempdir().unwrap();

        // Direct pidfd + /proc check: reaped leader, live sibling, and a synthetic /proc view
        // containing ONLY a genuine zombie from the same process group must be Uncertain.
        let live_marker = fixture.path().join("zombie-test-live.pid");
        let zombie_marker = fixture.path().join("zombie-test-z.pid");
        let mut cmd = StdCommand::new(fixture_binary());
        cmd.args([
            "leader-exits-live-and-zombie-siblings",
            live_marker.to_str().unwrap(),
            zombie_marker.to_str().unwrap(),
        ]);
        // SAFETY: `pre_exec` puts the fixture in its own process group cleanly.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut leader = cmd.spawn().unwrap();
        let leader_pid = leader.id();
        let live_pid: u32 = wait_for_file(&live_marker).await.trim().parse().unwrap();
        let zombie_pid: u32 = wait_for_file(&zombie_marker).await.trim().parse().unwrap();
        let starttime = read_leader_stat(Path::new("/proc"), leader_pid)
            .unwrap()
            .unwrap()
            .starttime;
        let pidfd = PidFd::open(leader_pid).unwrap();
        let _ = leader.wait();
        assert!(pidfd.send_signal_process_group(0).is_ok());

        let zombie_proc = fixture.path().join("zombie-only-proc");
        let z_entry = zombie_proc.join(zombie_pid.to_string());
        fs::create_dir_all(&z_entry).unwrap();
        fs::write(
            z_entry.join("stat"),
            format!(
                "{zombie_pid} (fixture) Z {leader_pid} {leader_pid} {leader_pid} 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 {} 1 1",
                starttime.saturating_add(1)
            ),
        )
        .unwrap();

        let mut known = HashSet::from([
            (leader_pid, starttime),
            (zombie_pid, starttime.saturating_add(1)),
        ]);
        let inspection =
            check_process_group_liveness(&pidfd, &zombie_proc, leader_pid, starttime, &mut known);
        assert_eq!(inspection.liveness, GroupLiveness::Uncertain);

        let _ = pidfd.send_signal_process_group(libc::SIGKILL);
        kill_pid_if_alive(live_pid);
        kill_pid_if_alive(zombie_pid);

        // Supervisor check 1: synthetic /proc containing only a group zombie retains ownership.
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let sup_live_marker = fixture.path().join("sup-zombie-live.pid");
        let sup_zombie_marker = fixture.path().join("sup-zombie-z.pid");
        let sup_leader_marker = fixture.path().join("sup-zombie-leader.pid");

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-zombie-proc"),
            &bin_dir,
            "ZombieProc",
            &bin,
            vec![
                "leader-exits-live-and-zombie-siblings".into(),
                sup_live_marker.to_str().unwrap().to_owned(),
                sup_zombie_marker.to_str().unwrap().to_owned(),
                sup_leader_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(250),
            Probe::Linux,
        )
        .await;

        let sup_proc = fixture.path().join("sup-zombie-only-proc");
        fs::create_dir(&sup_proc).unwrap();
        supervisor.set_proc_root_for_test(Some(sup_proc.clone()));

        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let leader_run_pid: u32 = wait_for_file(&sup_leader_marker)
            .await
            .trim()
            .parse()
            .unwrap();
        let s_live_pid: u32 = wait_for_file(&sup_live_marker)
            .await
            .trim()
            .parse()
            .unwrap();
        let s_zombie_pid: u32 = wait_for_file(&sup_zombie_marker)
            .await
            .trim()
            .parse()
            .unwrap();
        let z_dir = sup_proc.join(s_zombie_pid.to_string());
        fs::create_dir_all(&z_dir).unwrap();
        fs::write(
            z_dir.join("stat"),
            format!(
                "{s_zombie_pid} (fixture) Z {leader_run_pid} {leader_run_pid} {leader_run_pid} 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 {} 1 1",
                u64::MAX
            ),
        )
        .unwrap();

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(pid_alive(s_live_pid));
        assert!(supervisor.has_active_runs());
        let active = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(active.state, ServiceRunState::Running);
        assert_eq!(active.outcome_reason.as_deref(), Some("liveness_uncertain"));

        // Switching back to real /proc lets subreaper + stop_service reap zombies and stop the live sibling.
        supervisor.set_proc_root_for_test(None);
        let stopped = supervisor
            .stop_service(Uuid::parse_str(&run.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.state, ServiceRunState::Exited);
        assert_eq!(stopped.outcome_reason.as_deref(), Some("stopped"));
        assert!(!supervisor.has_active_runs());
        assert!(!pid_alive(s_live_pid));
    });
}

#[test]
fn failed_stop_signal_exposes_retry_stop_and_delays_deadline_until_sigterm_succeeds() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let ignore_marker = fixture.path().join("retry-stop.pid");

        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-retry-stop"),
            &bin_dir,
            "RetryStopSvc",
            &bin,
            vec![
                "ignore-sigterm".into(),
                ignore_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(stubborn_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&ignore_marker).await;
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();

        supervisor.set_signal_error_for_test(Some((libc::SIGTERM, libc::EPERM)));
        let err = supervisor.stop_service(run_uuid).await.unwrap_err();
        assert!(matches!(err, SupervisorError::StopFailed));

        // Even past the initial graceful timeout duration, Retry Stop stays available and Force stop stays disabled.
        tokio::time::sleep(Duration::from_millis(240)).await;
        let failed_stop = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(failed_stop.state, ServiceRunState::Stopping);
        assert!(failed_stop.stop_retry_available);
        assert!(!failed_stop.force_stop_available);
        assert_eq!(
            failed_stop.outcome_reason.as_deref(),
            Some("stop_signal_failed")
        );

        // Retrying Stop delivers SIGTERM and starts the graceful deadline only now.
        let sup_retry = supervisor.clone();
        let retry_handle =
            tauri::async_runtime::spawn(async move { sup_retry.stop_service(run_uuid).await });
        tokio::time::sleep(Duration::from_millis(60)).await;
        let mid_retry = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(mid_retry.state, ServiceRunState::Stopping);
        assert!(!mid_retry.stop_retry_available);
        assert!(!mid_retry.force_stop_available);

        let timed_out = retry_handle.await.unwrap().unwrap();
        assert_eq!(timed_out.state, ServiceRunState::Stopping);
        assert!(!timed_out.stop_retry_available);
        assert!(timed_out.force_stop_available);
        assert_eq!(timed_out.outcome_reason.as_deref(), Some("stopped"));

        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        let ForceStopResult::Forced { run: forced } =
            supervisor.commit_force_stop(&target).await.unwrap()
        else {
            panic!("expected ForceStopResult::Forced");
        };
        assert_eq!(forced.state, ServiceRunState::Failed);
        assert_eq!(forced.outcome_reason.as_deref(), Some("force_stopped"));
    });
}

#[test]
fn subreaper_reaps_detached_child_after_terminal_run_while_preserving_other_waiters_and_not_signaling_detached()
 {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let escaped_marker = fixture.path().join("escaped-adopted.pid");
        let (_, escape_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-subreaper-escape"),
            &bin_dir,
            "EscapeReap",
            &bin,
            vec![
                "setsid-escape".into(),
                escaped_marker.to_str().unwrap().to_owned(),
                "exit-leader".into(),
                "300".into(),
            ],
            "",
        )
        .await;

        let stubborn_escaped_marker = fixture.path().join("stubborn-escaped-adopted.pid");
        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-subreaper-stubborn"),
            &bin_dir,
            "StubbornEscapeRun",
            &bin,
            vec![
                "setsid-escape".into(),
                stubborn_escaped_marker.to_str().unwrap().to_owned(),
                "ignore-sigterm-leader".into(),
                "1200".into(),
            ],
            "",
        )
        .await;

        let (_, waiter_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-subreaper-waiter"),
            &bin_dir,
            "ManagedServiceLeader",
            &bin,
            vec!["exit-42".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;

        // Verify PR_SET_CHILD_SUBREAPER is NOT enabled on the main app/test process.
        let mut main_is_subreaper: libc::c_int = -1;
        let prctl_rc = unsafe {
            libc::prctl(
                libc::PR_GET_CHILD_SUBREAPER,
                &mut main_is_subreaper,
                0,
                0,
                0,
            )
        };
        assert_eq!(prctl_rc, 0);
        assert_eq!(
            main_is_subreaper, 0,
            "main process must not enable PR_SET_CHILD_SUBREAPER"
        );

        // Spawn direct children with existing waiters—including `.process_group(0)` in its own
        // separate process group—that exit quickly with code 42 and sit unwaited across runs.
        let mut pgrp_std_waiter_child = StdCommand::new(&bin)
            .arg("exit-42")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut std_waiter_child = StdCommand::new(&bin).arg("exit-42").spawn().unwrap();
        let mut tokio_waiter_child = tokio::process::Command::new(&bin)
            .arg("exit-42")
            .process_group(0)
            .spawn()
            .unwrap();

        // 1. Natural leader exit: setsid() child is adopted by its per-run shim (not main process),
        // DevOS finalizes the run immediately once the group is empty, and the shim reaps the
        // detached child after it exits later.
        let escape_run = supervisor
            .start_service_with_env(escape_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let escape_shim_pid = supervisor.last_shim_pid_for_test();
        assert_ne!(escape_shim_pid, 0);
        assert_ne!(escape_shim_pid, std::process::id());
        let escaped_pid: u32 = wait_for_file(&escaped_marker).await.trim().parse().unwrap();
        let terminal_escape = wait_for_run_terminal(&supervisor, &escape_run.run_id).await;
        assert_eq!(terminal_escape.state, ServiceRunState::Exited);
        assert!(terminal_escape.escaped_descendants_warning);

        let adopted_stat = read_leader_stat(Path::new("/proc"), escaped_pid)
            .unwrap()
            .expect("detached child should still be running right after leader exit");
        assert_eq!(adopted_stat.ppid, escape_shim_pid);
        assert_eq!(adopted_stat.pgrp, escaped_pid);
        assert_ne!(adopted_stat.state, 'Z');

        // 2. Force-stopping a service must not signal its live detached setsid() descendant,
        // finalizes the run without waiting for the shim to exit, and reaps that descendant later.
        let s_run = supervisor
            .start_service_with_env(stubborn_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let s_shim_pid = supervisor.last_shim_pid_for_test();
        assert_ne!(s_shim_pid, 0);
        assert_ne!(s_shim_pid, std::process::id());
        let stubborn_escaped_pid: u32 = wait_for_file(&stubborn_escaped_marker)
            .await
            .trim()
            .parse()
            .unwrap();
        let s_uuid = Uuid::parse_str(&s_run.run_id).unwrap();
        let _ = supervisor.stop_service(s_uuid).await.unwrap();
        let s_target = supervisor.prepare_force_stop(s_uuid).await.unwrap();
        let ForceStopResult::Forced { run: forced_s } =
            supervisor.commit_force_stop(&s_target).await.unwrap()
        else {
            panic!("expected ForceStopResult::Forced");
        };
        assert!(forced_s.escaped_descendants_warning);
        let post_force_stat = read_leader_stat(Path::new("/proc"), stubborn_escaped_pid)
            .unwrap()
            .expect("detached setsid() descendant must survive Force stop of its original run");
        assert_eq!(post_force_stat.ppid, s_shim_pid);
        assert_ne!(post_force_stat.state, 'Z');

        // Another managed service leader also preserves its exact exit status (42).
        let w_run = supervisor
            .start_service_with_env(waiter_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let w_done = wait_for_run_terminal(&supervisor, &w_run.run_id).await;
        assert_eq!(w_done.state, ServiceRunState::Failed);
        assert_eq!(w_done.exit_code, Some(42));

        // Wait for BOTH detached setsid() children AND their per-run shims to exit and be reaped
        // cleanly (zero `/proc/<pid>` zombie entries left behind).
        let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        for pid in [
            escaped_pid,
            stubborn_escaped_pid,
            escape_shim_pid,
            s_shim_pid,
        ] {
            loop {
                if read_leader_stat(Path::new("/proc"), pid).unwrap().is_none() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < reap_deadline,
                    "process {pid} remained alive or an unreaped zombie"
                );
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            assert!(!pid_alive(pid));
        }

        // All pre-existing waiters—including `.process_group(0)`—collect exact exit status 42 without ECHILD.
        let pgrp_std_status = pgrp_std_waiter_child
            .wait()
            .expect("process_group(0) std child waiter must not lose exit status");
        assert_eq!(pgrp_std_status.code(), Some(42));
        let std_status = std_waiter_child
            .wait()
            .expect("std child waiter must not lose exit status");
        assert_eq!(std_status.code(), Some(42));
        let tokio_status = tokio_waiter_child
            .wait()
            .await
            .expect("process_group(0) tokio child waiter must not lose exit status");
        assert_eq!(tokio_status.code(), Some(42));
    });
}

#[test]
fn force_stop_while_dialog_open_handles_in_memory_and_history_exits_and_never_signals_replacement()
{
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let mem_marker = fixture.path().join("dialog-mem.pid");
        let (_, mem_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-dialog-mem"),
            &bin_dir,
            "DialogInMemoryExit",
            &bin,
            vec![
                "ignore-sigterm".into(),
                mem_marker.to_str().unwrap().to_owned(),
                "240".into(),
                "42".into(),
            ],
            "",
        )
        .await;

        let hist_marker = fixture.path().join("dialog-hist.pid");
        let (_, hist_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-dialog-hist"),
            &bin_dir,
            "DialogHistoryExit",
            &bin,
            vec![
                "ignore-sigterm".into(),
                hist_marker.to_str().unwrap().to_owned(),
                "240".into(),
                "0".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(140),
            Probe::Linux,
        )
        .await;

        // 1. In-memory terminal transition while GTK Force stop dialog is open.
        let hold = TestHold::new();
        supervisor.set_terminal_remove_hold_for_test(Some(Arc::clone(&hold)));
        let m_run = supervisor
            .start_service_with_env(mem_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&mem_marker).await;
        let m_uuid = Uuid::parse_str(&m_run.run_id).unwrap();
        let m_timed_out = supervisor.stop_service(m_uuid).await.unwrap();
        assert!(m_timed_out.force_stop_available);

        let m_target = supervisor.prepare_force_stop(m_uuid).await.unwrap();
        // Wait until `monitor_run` marks `record` terminal in memory, paused right before map removal.
        hold.wait_until_entered().await;

        let sigkills_before = supervisor.sigkill_sends_for_test();
        let ForceStopResult::AlreadyExited { run: m_result } =
            supervisor.commit_force_stop(&m_target).await.unwrap()
        else {
            panic!("expected AlreadyExited for in-memory terminal run");
        };
        assert_eq!(supervisor.sigkill_sends_for_test(), sigkills_before);
        assert_eq!(m_result.run_id, m_run.run_id);
        assert_eq!(m_result.state, ServiceRunState::Failed);
        assert_eq!(m_result.exit_code, Some(42));
        assert_eq!(m_result.signal, None);
        assert_eq!(m_result.outcome_reason.as_deref(), Some("non_zero_exit"));
        hold.release();
        let _ = wait_for_run_terminal(&supervisor, &m_run.run_id).await;

        // 2. Run moves to history AND a replacement run starts while GTK dialog is open.
        let h1_run = supervisor
            .start_service_with_env(hist_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&hist_marker).await;
        let h1_uuid = Uuid::parse_str(&h1_run.run_id).unwrap();
        let h1_timed_out = supervisor.stop_service(h1_uuid).await.unwrap();
        assert!(h1_timed_out.force_stop_available);
        let h1_target = supervisor.prepare_force_stop(h1_uuid).await.unwrap();

        // H1 finishes naturally while the dialog is open.
        let h1_done = wait_for_run_terminal(&supervisor, &h1_run.run_id).await;
        assert_eq!(h1_done.state, ServiceRunState::Exited);
        assert_eq!(h1_done.exit_code, Some(0));
        assert_eq!(h1_done.outcome_reason.as_deref(), Some("stopped"));

        // Start a replacement run H2 for the exact same service with a long sleep via ExecutionEnv.
        let _ = fs::remove_file(&hist_marker);
        let mut h2_env = test_exec_env(&bin_dir);
        h2_env.vars.push((
            OsString::from("DEVOS_FIXTURE_SLEEP_MS"),
            OsString::from("10000"),
        ));
        let h2_run = supervisor
            .start_service_with_env(hist_svc, h2_env)
            .await
            .unwrap();
        let h2_pid: u32 = wait_for_file(&hist_marker).await.trim().parse().unwrap();
        assert_ne!(h2_run.run_id, h1_run.run_id);

        let sigkills_before_h1 = supervisor.sigkill_sends_for_test();
        let ForceStopResult::AlreadyExited { run: h1_reconciled } =
            supervisor.commit_force_stop(&h1_target).await.unwrap()
        else {
            panic!("expected AlreadyExited for historical run");
        };
        assert_eq!(supervisor.sigkill_sends_for_test(), sigkills_before_h1);
        assert_eq!(h1_reconciled.run_id, h1_run.run_id);
        assert_eq!(h1_reconciled.state, ServiceRunState::Exited);
        assert_eq!(h1_reconciled.exit_code, Some(0));
        assert_eq!(h1_reconciled.outcome_reason.as_deref(), Some("stopped"));
        // Replacement run H2 must remain completely untouched and alive!
        assert!(pid_alive(h2_pid));
        let h2_live = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == h2_run.run_id)
            .unwrap();
        assert_eq!(h2_live.state, ServiceRunState::Running);

        // 3. Invalid, mismatched, and `unknown` runs remain ineligible.
        let invalid_target = ForceStopTarget {
            run_id: "not-a-uuid".into(),
            service_id: hist_svc.to_string(),
            service_name: "DialogHistoryExit".into(),
            project_name: "p-dialog-hist".into(),
        };
        assert!(matches!(
            supervisor.commit_force_stop(&invalid_target).await,
            Err(SupervisorError::RunNotFound)
        ));

        let missing_target = ForceStopTarget {
            run_id: Uuid::new_v4().to_string(),
            service_id: hist_svc.to_string(),
            service_name: "DialogHistoryExit".into(),
            project_name: "p-dialog-hist".into(),
        };
        assert!(matches!(
            supervisor.commit_force_stop(&missing_target).await,
            Err(SupervisorError::RunNotFound)
        ));

        let mismatched_service_target = ForceStopTarget {
            run_id: h2_run.run_id.clone(),
            service_id: mem_svc.to_string(),
            service_name: "DialogHistoryExit".into(),
            project_name: "p-dialog-hist".into(),
        };
        assert!(matches!(
            supervisor
                .commit_force_stop(&mismatched_service_target)
                .await,
            Err(SupervisorError::RunNotFound)
        ));

        // Prepare H2, then transition H2 to `unknown` (`leave_running_on_exit`) -> ineligible!
        let h2_uuid = Uuid::parse_str(&h2_run.run_id).unwrap();
        let _ = supervisor.stop_service(h2_uuid).await.unwrap();
        let h2_target = supervisor.prepare_force_stop(h2_uuid).await.unwrap();
        supervisor.leave_running_on_exit().await.unwrap();
        assert!(matches!(
            supervisor.commit_force_stop(&h2_target).await,
            Err(SupervisorError::ServiceNotRunning)
        ));
        assert!(matches!(
            supervisor.prepare_force_stop(h2_uuid).await,
            Err(SupervisorError::ServiceNotRunning)
        ));
        kill_pid_if_alive(h2_pid);
    });
}

#[test]
fn accepted_sigkill_is_final_during_pending_cleanup_while_delivery_error_remains_retryable() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let marker = fixture.path().join("final-sigkill.pid");
        let (_, svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-final-sigkill"),
            &bin_dir,
            "FinalSigkillSvc",
            &bin,
            vec!["ignore-sigterm".into(), marker.to_str().unwrap().to_owned()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(140),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&marker).await;
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let timed_out = supervisor.stop_service(run_uuid).await.unwrap();
        assert!(timed_out.force_stop_available);

        // Genuine delivery failure keeps Force stop available for retry.
        let t1 = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::EPERM)));
        assert!(matches!(
            supervisor.commit_force_stop(&t1).await,
            Err(SupervisorError::StopFailed)
        ));
        let retry_ready = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert!(retry_ready.force_stop_available);

        // Accepted SIGKILL while cleanup is pending immediately clears `force_stop_available`
        // and blocks any second send.
        let t2 = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let ForceStopResult::SignalSent { run: pending } =
            supervisor.commit_force_stop(&t2).await.unwrap()
        else {
            panic!("expected ForceStopResult::SignalSent");
        };
        assert_eq!(pending.state, ServiceRunState::Stopping);
        assert!(!pending.force_stop_available);
        assert_eq!(
            pending.outcome_reason.as_deref(),
            Some("sigkill_sent_cleanup_pending")
        );

        let sends_after_accept = supervisor.sigkill_sends_for_test();
        assert!(matches!(
            supervisor.prepare_force_stop(run_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));
        assert!(matches!(
            supervisor.commit_force_stop(&t2).await,
            Err(SupervisorError::ForceStopNotReady)
        ));
        assert_eq!(supervisor.sigkill_sends_for_test(), sends_after_accept);

        let still_pending = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert!(!still_pending.force_stop_available);
        assert_eq!(
            still_pending.outcome_reason.as_deref(),
            Some("sigkill_sent_cleanup_pending")
        );

        supervisor.set_liveness_override_for_test(None);
        let settled = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert_eq!(settled.state, ServiceRunState::Failed);
        assert_eq!(settled.signal.as_deref(), Some("SIGKILL"));
        assert_eq!(settled.outcome_reason.as_deref(), Some("force_stopped"));
    });
}

#[test]
fn sigterm_esrch_and_errors_stay_consistent_across_stop_queued_stop_and_shutdown() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, exit0_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-sigterm-exit0"),
            &bin_dir,
            "SigtermEsrchZero",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;
        let (_, exit42_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-sigterm-exit42"),
            &bin_dir,
            "SigtermEsrch42",
            &bin,
            vec!["exit-42".into()],
            "",
        )
        .await;
        let ext_sig_marker = fixture.path().join("ext-sigterm.pid");
        let (_, ext_sig_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-sigterm-ext"),
            &bin_dir,
            "SigtermExternal",
            &bin,
            vec![
                "pid-sleep".into(),
                ext_sig_marker.to_str().unwrap().to_owned(),
                "5000".into(),
            ],
            "",
        )
        .await;
        let stubborn_marker = fixture.path().join("shutdown-sigterm.pid");
        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-sigterm-shutdown"),
            &bin_dir,
            "ShutdownAccounting",
            &bin,
            vec![
                "ignore-sigterm".into(),
                stubborn_marker.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(160),
            Probe::Linux,
        )
        .await;

        // 1. Direct Stop hitting ESRCH starts NO deadline, disables Retry Stop & Force stop while
        // reconciliation is pending, and preserves natural exit status (`exited`, not `stopped`).
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let r0 = supervisor
            .start_service_with_env(exit0_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let r0_uuid = Uuid::parse_str(&r0.run_id).unwrap();
        let r0_stopping = supervisor.stop_service(r0_uuid).await.unwrap();
        assert_eq!(r0_stopping.state, ServiceRunState::Stopping);
        assert_eq!(
            r0_stopping.outcome_reason.as_deref(),
            Some("exited_pending_reconciliation")
        );
        assert!(!r0_stopping.stop_retry_available);
        assert!(!r0_stopping.force_stop_available);

        // Even past the 160ms graceful stop timeout, Force stop and Retry Stop remain unavailable.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let r0_later = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == r0.run_id)
            .unwrap();
        assert!(!r0_later.stop_retry_available);
        assert!(!r0_later.force_stop_available);
        assert!(matches!(
            supervisor.prepare_force_stop(r0_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));

        supervisor.set_liveness_override_for_test(None);
        let r0_done = wait_for_run_terminal(&supervisor, &r0.run_id).await;
        assert_eq!(r0_done.state, ServiceRunState::Exited);
        assert_eq!(r0_done.exit_code, Some(0));
        assert_eq!(r0_done.outcome_reason.as_deref(), Some("exited"));

        // Non-zero exit (`42`) and external `SIGTERM` before DevOS's SIGTERM (`ESRCH`) also keep
        // their true `Failed` status (`non_zero_exit` / `signaled`) rather than `stopped`.
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let r42 = supervisor
            .start_service_with_env(exit42_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = supervisor
            .stop_service(Uuid::parse_str(&r42.run_id).unwrap())
            .await
            .unwrap();
        supervisor.set_liveness_override_for_test(None);
        let r42_done = wait_for_run_terminal(&supervisor, &r42.run_id).await;
        assert_eq!(r42_done.state, ServiceRunState::Failed);
        assert_eq!(r42_done.exit_code, Some(42));
        assert_eq!(r42_done.outcome_reason.as_deref(), Some("non_zero_exit"));

        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let rext = supervisor
            .start_service_with_env(ext_sig_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let ext_pid: u32 = wait_for_file(&ext_sig_marker).await.trim().parse().unwrap();
        // SAFETY: sending external SIGTERM to verify ESRCH on DevOS Stop does not misattribute it.
        unsafe {
            libc::kill(ext_pid as libc::pid_t, libc::SIGTERM);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        supervisor.set_signal_error_for_test(Some((libc::SIGTERM, libc::ESRCH)));
        let _ = supervisor
            .stop_service(Uuid::parse_str(&rext.run_id).unwrap())
            .await
            .unwrap();
        supervisor.set_liveness_override_for_test(None);
        let rext_done = wait_for_run_terminal(&supervisor, &rext.run_id).await;
        assert_eq!(rext_done.state, ServiceRunState::Failed);
        assert_eq!(rext_done.signal.as_deref(), Some("SIGTERM"));
        assert_eq!(rext_done.outcome_reason.as_deref(), Some("signaled"));

        // 2. Queued Stop during Starting handles both ESRCH and EPERM consistently.
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let hold_q = TestHold::new();
        supervisor.set_starting_hold_for_test(Some(Arc::clone(&hold_q)));
        let sup_start_q = supervisor.clone();
        let env_q = test_exec_env(&bin_dir);
        let start_q = tauri::async_runtime::spawn(async move {
            sup_start_q.start_service_with_env(exit0_svc, env_q).await
        });
        hold_q.wait_until_entered().await;
        let q_run = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.service_id == exit0_svc.to_string() && r.state == ServiceRunState::Starting)
            .unwrap();
        let q_uuid = Uuid::parse_str(&q_run.run_id).unwrap();
        let sup_stop_q = supervisor.clone();
        let stop_q =
            tauri::async_runtime::spawn(async move { sup_stop_q.stop_service(q_uuid).await });
        tokio::time::sleep(Duration::from_millis(25)).await;
        supervisor.set_signal_error_for_test(Some((libc::SIGTERM, libc::ESRCH)));
        hold_q.release();

        let q_started = start_q.await.unwrap().unwrap();
        assert_eq!(
            q_started.outcome_reason.as_deref(),
            Some("exited_pending_reconciliation")
        );
        assert!(!q_started.stop_retry_available);
        assert!(!q_started.force_stop_available);
        let q_stopped = stop_q.await.unwrap().unwrap();
        assert!(!q_stopped.stop_retry_available);
        assert!(!q_stopped.force_stop_available);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(matches!(
            supervisor.prepare_force_stop(q_uuid).await,
            Err(SupervisorError::ForceStopNotReady)
        ));
        supervisor.set_liveness_override_for_test(None);
        let q_done = wait_for_run_terminal(&supervisor, &q_run.run_id).await;
        assert_eq!(q_done.state, ServiceRunState::Exited);
        assert_eq!(q_done.outcome_reason.as_deref(), Some("exited"));

        // Queued Stop hitting EPERM surfaces StopFailed and enables Retry Stop.
        let hold_err = TestHold::new();
        supervisor.set_starting_hold_for_test(Some(Arc::clone(&hold_err)));
        let sup_start_err = supervisor.clone();
        let env_err = test_exec_env(&bin_dir);
        let _ = fs::remove_file(&stubborn_marker);
        let start_err = tauri::async_runtime::spawn(async move {
            sup_start_err
                .start_service_with_env(stubborn_svc, env_err)
                .await
        });
        hold_err.wait_until_entered().await;
        let qe_run = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| {
                r.service_id == stubborn_svc.to_string() && r.state == ServiceRunState::Starting
            })
            .unwrap();
        let qe_uuid = Uuid::parse_str(&qe_run.run_id).unwrap();
        let sup_stop_err = supervisor.clone();
        let stop_err =
            tauri::async_runtime::spawn(async move { sup_stop_err.stop_service(qe_uuid).await });
        tokio::time::sleep(Duration::from_millis(25)).await;
        supervisor.set_signal_error_for_test(Some((libc::SIGTERM, libc::EPERM)));
        hold_err.release();

        let qe_started = start_err.await.unwrap().unwrap();
        assert!(qe_started.stop_retry_available);
        assert!(!qe_started.force_stop_available);
        assert_eq!(
            qe_started.outcome_reason.as_deref(),
            Some("stop_signal_failed")
        );
        assert!(matches!(
            stop_err.await.unwrap(),
            Err(SupervisorError::StopFailed)
        ));

        // 3. Shutdown Stop path uses the exact same signal accounting (no raw unrecorded SIGTERM).
        let _ = wait_for_file(&stubborn_marker).await;
        let sigterms_before = supervisor.sigterm_sends_for_test();
        supervisor.set_signal_error_for_test(Some((libc::SIGTERM, libc::EPERM)));
        assert!(!supervisor.stop_all_on_shutdown().await);
        assert_eq!(supervisor.sigterm_sends_for_test(), sigterms_before + 1);
        let after_failed_shutdown = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == qe_run.run_id)
            .unwrap();
        assert!(after_failed_shutdown.stop_retry_available);
        assert!(!after_failed_shutdown.force_stop_available);

        // Retrying shutdown Stop delivers SIGTERM once and starts the deadline cleanly.
        assert!(!supervisor.stop_all_on_shutdown().await);
        assert_eq!(supervisor.sigterm_sends_for_test(), sigterms_before + 2);
        let after_timed_out_shutdown = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == qe_run.run_id)
            .unwrap();
        assert!(!after_timed_out_shutdown.stop_retry_available);
        assert!(after_timed_out_shutdown.force_stop_available);

        let qe_target = supervisor.prepare_force_stop(qe_uuid).await.unwrap();
        let _ = supervisor.commit_force_stop(&qe_target).await.unwrap();
    });
}

#[test]
fn shim_and_target_enforce_strict_fd_isolation_and_exclude_lock_and_sqlite_fds() {
    assert_eq!(
        CLOSE_RANGE_CLOEXEC_FLAG as libc::c_uint,
        libc::CLOSE_RANGE_CLOEXEC
    );
    assert_eq!(O_CLOEXEC_FLAG, libc::O_CLOEXEC);
    assert_eq!(O_NONBLOCK_FLAG, libc::O_NONBLOCK);
    assert_eq!(PR_SET_CHILD_SUBREAPER, libc::PR_SET_CHILD_SUBREAPER);
    assert_eq!(F_GETFD, libc::F_GETFD);
    assert_eq!(F_SETFD, libc::F_SETFD);
    assert_eq!(F_GETFL, libc::F_GETFL);
    assert_eq!(F_SETFL, libc::F_SETFL);
    assert_eq!(FD_CLOEXEC, libc::FD_CLOEXEC);
    assert_eq!(SIGPIPE_NUM, libc::SIGPIPE);
    assert_eq!(SIGCHLD_NUM, libc::SIGCHLD);
    assert_eq!(SIG_BLOCK_HOW, libc::SIG_BLOCK);
    assert_eq!(SIG_SETMASK_HOW, libc::SIG_SETMASK);
    assert_eq!(EINTR_ERRNO, libc::EINTR);
    assert_eq!(EAGAIN_ERRNO, libc::EAGAIN);
    assert_eq!(WNOHANG_FLAG, libc::WNOHANG);
    assert_eq!(POLLIN_EVENTS, libc::POLLIN);
    assert_eq!(POLLERR_EVENTS, libc::POLLERR);
    assert_eq!(POLLHUP_EVENTS, libc::POLLHUP);
    assert_eq!(POLLNVAL_EVENTS, libc::POLLNVAL);
    const {
        assert!(std::mem::size_of::<RawSigSet>() <= std::mem::size_of::<libc::sigset_t>());
        assert!(std::mem::size_of::<RawSigSet>() >= 8);
    };
    assert_eq!(
        std::mem::size_of::<RawSigSet>(),
        std::mem::size_of::<libc::sigset_t>()
    );
    assert_eq!(
        std::mem::align_of::<RawSigSet>(),
        std::mem::align_of::<libc::sigset_t>()
    );
    assert_eq!(
        std::mem::size_of::<RawPollFd>(),
        std::mem::size_of::<libc::pollfd>()
    );
    assert_eq!(
        std::mem::align_of::<RawPollFd>(),
        std::mem::align_of::<libc::pollfd>()
    );
    assert_eq!(
        std::mem::offset_of!(RawPollFd, fd),
        std::mem::offset_of!(libc::pollfd, fd)
    );
    assert_eq!(
        std::mem::offset_of!(RawPollFd, events),
        std::mem::offset_of!(libc::pollfd, events)
    );
    assert_eq!(
        std::mem::offset_of!(RawPollFd, revents),
        std::mem::offset_of!(libc::pollfd, revents)
    );
    assert_eq!(SHIM_STDOUT_FD, 8);
    assert_eq!(SHIM_STDERR_FD, 9);
    assert_eq!(SHIM_STDOUT_DRAIN_FD, 10);
    assert_eq!(SHIM_STDERR_DRAIN_FD, 11);
    assert_eq!(SHIM_FIRST_CLOSED_FD, 12);
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let inspect_out = fixture.path().join("inspect-fds.txt");
        let (_, inspect_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-fd-inspect"),
            &bin_dir,
            "InspectTargetFds",
            &bin,
            vec![
                "inspect-env".into(),
                inspect_out.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let sleep_marker = fixture.path().join("fd-live-leader.pid");
        let (_, sleep_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-fd-sleep"),
            &bin_dir,
            "LiveShimFdCheck",
            &bin,
            vec![
                "pid-sleep".into(),
                sleep_marker.to_str().unwrap().to_owned(),
                "5000".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;

        // 1. Inside `inspect-env`, `fs::read_dir("/proc/self/fd")` opens 1 directory fd for
        //    `read_dir` itself (`extra_fds=1`), proving zero inherited fds >= 3.
        let r_inspect = supervisor
            .start_service_with_env(inspect_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let done_inspect = wait_for_run_terminal(&supervisor, &r_inspect.run_id).await;
        assert_eq!(done_inspect.state, ServiceRunState::Exited);
        let report = fs::read_to_string(&inspect_out).unwrap();
        assert!(
            report.contains("extra_fds=1"),
            "unexpected report: {report}"
        );

        // 2. While a live run is active, inspect `/proc/<shim_pid>/fd` and `/proc/<leader_pid>/fd`.
        let r_sleep = supervisor
            .start_service_with_env(sleep_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let shim_pid = supervisor.last_shim_pid_for_test();
        let leader_pid: u32 = wait_for_file(&sleep_marker).await.trim().parse().unwrap();

        let mut leader_fds: Vec<u32> = fs::read_dir(format!("/proc/{leader_pid}/fd"))
            .unwrap()
            .map(|e| {
                e.unwrap()
                    .file_name()
                    .to_str()
                    .unwrap()
                    .parse::<u32>()
                    .unwrap()
            })
            .collect();
        leader_fds.sort_unstable();
        assert_eq!(
            leader_fds,
            vec![0, 1, 2],
            "approved target must inherit only stdin, stdout, and stderr"
        );
        let leader_stdin = fs::read_link(format!("/proc/{leader_pid}/fd/0")).unwrap();
        let leader_stdout = fs::read_link(format!("/proc/{leader_pid}/fd/1"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let leader_stderr = fs::read_link(format!("/proc/{leader_pid}/fd/2"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(leader_stdin, Path::new("/dev/null"));
        assert!(leader_stdout.starts_with("pipe:["));
        assert!(leader_stderr.starts_with("pipe:["));
        assert_ne!(leader_stdout, leader_stderr);

        let mut shim_fds = Vec::new();
        for entry in fs::read_dir(format!("/proc/{shim_pid}/fd")).unwrap() {
            let entry = entry.unwrap();
            let fd_num: u32 = entry.file_name().to_str().unwrap().parse().unwrap();
            let link = fs::read_link(entry.path())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            assert!(
                !link.contains("supervisor.lock") && !link.contains(".sqlite"),
                "shim leaked app descriptor fd {fd_num} -> {link}"
            );
            shim_fds.push(fd_num);
        }
        shim_fds.sort_unstable();
        assert_eq!(
            shim_fds,
            vec![
                0,
                1,
                2,
                SHIM_STATUS_FD as u32,
                SHIM_STDOUT_DRAIN_FD as u32,
                SHIM_STDERR_DRAIN_FD as u32,
            ],
            "live shim after spawn must hold only stdio (0..=2), status_write (5), and backup drain read ends (10, 11)"
        );
        let shim_environ = fs::read(format!("/proc/{shim_pid}/environ")).unwrap();
        assert!(
            shim_environ.is_empty(),
            "live shim environ must be empty, got {} bytes",
            shim_environ.len()
        );
        let shim_cwd = fs::read_link(format!("/proc/{shim_pid}/cwd")).unwrap();
        assert_eq!(
            shim_cwd,
            Path::new("/"),
            "live shim cwd must stay isolated at /"
        );

        let _ = supervisor
            .stop_service(Uuid::parse_str(&r_sleep.run_id).unwrap())
            .await
            .unwrap();
        let _ = wait_for_run_terminal(&supervisor, &r_sleep.run_id).await;
    });
}

#[test]
fn profile_lock_releases_on_drop_both_idle_and_after_completed_runs_while_blocking_concurrent_owner()
 {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, exit0_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-lock-exit0"),
            &bin_dir,
            "LockExitZero",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;
        let escaped_marker = fixture.path().join("lock-escaped.pid");
        let (_, escape_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-lock-escape"),
            &bin_dir,
            "LockOutlivingShim",
            &bin,
            vec![
                "setsid-escape".into(),
                escaped_marker.to_str().unwrap().to_owned(),
                "exit-leader".into(),
                "350".into(),
            ],
            "",
        )
        .await;

        // 1. Idle supervisor acquires lock, blocks concurrent second supervisor, and releases on drop.
        let sup1 = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;
        assert!(sup1.is_available());

        let concurrent = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;
        assert!(!concurrent.is_available());
        drop(concurrent);

        drop(sup1);

        // 2. Reopen in the same process immediately succeeds; complete runs (including one whose
        // per-run shim is STILL alive reaping a detached setsid() child!) and drop again.
        let sup2 = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;
        assert!(
            sup2.is_available(),
            "dropping idle supervisor must synchronously release supervisor.lock"
        );

        let r1 = sup2
            .start_service_with_env(exit0_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_run_terminal(&sup2, &r1.run_id).await;

        let r2 = sup2
            .start_service_with_env(escape_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let escaped_pid: u32 = wait_for_file(&escaped_marker).await.trim().parse().unwrap();
        let shim_pid = sup2.last_shim_pid_for_test();
        let _ = wait_for_run_terminal(&sup2, &r2.run_id).await;
        assert!(
            pid_alive(escaped_pid) && pid_alive(shim_pid),
            "shim should still be alive reaping setsid() child when supervisor2 drops"
        );

        drop(sup2);

        // 3. Reopen immediately while `shim_pid` and its detached Tokio waiter are still running!
        let sup3 = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;
        assert!(
            sup3.is_available(),
            "neither completed runs nor an outliving shim/waiter may retain supervisor.lock"
        );
        drop(sup3);

        // Wait for the detached child and shim to finish cleanly.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while pid_alive(escaped_pid) || pid_alive(shim_pid) {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
}

fn fake_shim_binary() -> &'static PathBuf {
    const FAKE_SHIM_SRC: &str = r#"
use std::{
    env,
    ffi::CString,
    fs::File,
    io::{Read, Write},
    os::fd::FromRawFd,
    process::ExitCode,
    thread,
    time::Duration,
};

unsafe extern "C" {
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn fork() -> i32;
    fn execve(
        path: *const core::ffi::c_char,
        argv: *const *const core::ffi::c_char,
        envp: *const *const core::ffi::c_char,
    ) -> i32;
    fn fchdir(fd: i32) -> i32;
    fn _exit(status: i32) -> !;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn getpid() -> i32;
    fn read(fd: i32, buf: *mut core::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const core::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn close_range(first: u32, last: u32, flags: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}

fn read_env_from_fd7() -> (String, Option<String>, Vec<CString>) {
    let mut env_file = unsafe { File::from_raw_fd(7) };
    let mut bytes = Vec::new();
    env_file.read_to_end(&mut bytes).unwrap();
    drop(env_file);
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let mut pos = 4usize;
    let mut mode = String::new();
    let mut wait_file = None;
    let mut env_cstrs = Vec::with_capacity(count);
    for _ in 0..count {
        let k_len = u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        pos += 4;
        let k = &bytes[pos..pos + k_len];
        pos += k_len;
        let v_len = u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        pos += 4;
        let v = &bytes[pos..pos + v_len];
        pos += v_len;
        if k == b"APP_SHIM_TEST_MODE" {
            mode = String::from_utf8_lossy(v).into_owned();
        } else if k == b"APP_SHIM_WAIT_FILE" {
            wait_file = Some(String::from_utf8_lossy(v).into_owned());
        }
        let mut entry = Vec::with_capacity(k_len + 1 + v_len);
        entry.extend_from_slice(k);
        entry.push(b'=');
        entry.extend_from_slice(v);
        env_cstrs.push(CString::new(entry).unwrap());
    }
    (mode, wait_file, env_cstrs)
}

fn spawn_with_handshake(env_cstrs: &[CString]) -> i32 {
    unsafe { prctl(36, 1, 0, 0, 0); }
    let args: Vec<String> = env::args().collect();
    // args: [prog, "--devos-service-shim", "--", target, target_args...]
    let target_args = &args[3..];
    let prog = CString::new(target_args[0].as_bytes()).unwrap();
    let c_args: Vec<CString> = target_args
        .iter()
        .map(|s| CString::new(s.as_bytes()).unwrap())
        .collect();
    let mut ptrs: Vec<*const core::ffi::c_char> =
        c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(core::ptr::null());
    let mut env_ptrs: Vec<*const core::ffi::c_char> =
        env_cstrs.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(core::ptr::null());

    let shim_pid = unsafe { getpid() } as u32;
    let pid = unsafe { fork() };
    assert!(pid >= 0);
    if pid == 0 {
        unsafe {
            setpgid(0, 0);
            let leader_pid = getpid() as u32;
            let mut hs = [0u8; 8];
            hs[..4].copy_from_slice(&shim_pid.to_ne_bytes());
            hs[4..].copy_from_slice(&leader_pid.to_ne_bytes());
            let _ = write(3, hs.as_ptr().cast(), 8);
            let _ = close(3);
            let mut g = [0u8; 1];
            let n = read(4, g.as_mut_ptr().cast(), 1);
            let _ = close(4);
            if n != 1 || g[0] != b'1' {
                _exit(126);
            }
            if fchdir(6) != 0 {
                _exit(126);
            }
            let _ = close(6);
            let _ = close(5);
            let _ = close_range(3, u32::MAX, 4);
            execve(prog.as_ptr(), ptrs.as_ptr(), env_ptrs.as_ptr());
            _exit(127);
        }
    }
    unsafe {
        let _ = close(3);
        let _ = close(4);
        let _ = close(6);
        let _ = close(8);
        let _ = close(9);
        let _ = close(10);
        let _ = close(11);
    }
    pid
}

fn reap_loop() {
    loop {
        let mut st: i32 = 0;
        let r = unsafe { waitpid(-1, &mut st, 0) };
        if r < 0 {
            break;
        }
    }
}

fn main() -> ExitCode {
    assert!(
        env::vars_os().next().is_none(),
        "shim startup environ must be empty"
    );
    assert_eq!(
        env::current_dir().unwrap(),
        std::path::Path::new("/"),
        "shim startup cwd must be /"
    );
    if env::args().any(|a| a == "__devos_fake_shim_hold_env_unread") {
        // Keep SHIM_ENV_FD (7) open and unread for 5s to test bounded non-blocking pipe write.
        thread::sleep(Duration::from_secs(5));
        return ExitCode::SUCCESS;
    }
    let (mode, wait_file, env_cstrs) = read_env_from_fd7();
    match mode.as_str() {
        "eof" => ExitCode::from(17),
        "hang" => {
            thread::sleep(Duration::from_secs(10));
            ExitCode::SUCCESS
        }
        "close-status-after-exec" => {
            // Complete valid pre-exec + TAG_EXEC_OK handshake, then immediately drop fd 5
            // (`SHIM_STATUS_FD`) without ever reporting leader exit status.
            let pid = spawn_with_handshake(&env_cstrs);
            let mut status_file = unsafe { File::from_raw_fd(5) };
            let mut frame = [0u8; 9];
            frame[0] = 1; // TAG_EXEC_OK
            frame[1..5].copy_from_slice(&pid.to_ne_bytes());
            let _ = status_file.write_all(&frame);
            let _ = status_file.flush();
            drop(status_file);
            reap_loop();
            ExitCode::SUCCESS
        }
        "lost-exec-ok-after-target-runs" => {
            // Release gate so target executes and spawns its children, then drop fd 5 without
            // writing TAG_EXEC_OK while staying alive as child subreaper to reap descendants cleanly.
            let _pid = spawn_with_handshake(&env_cstrs);
            if let Some(ref wf) = wait_file {
                for _ in 0..400 {
                    if std::path::Path::new(wf).exists() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            let status_file = unsafe { File::from_raw_fd(5) };
            drop(status_file);
            reap_loop();
            ExitCode::SUCCESS
        }
        _ => ExitCode::FAILURE,
    }
}
"#;
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let src_path = exe_dir.join("devos_fake_shim_fixture.rs");
        let bin_path = exe_dir.join("devos_fake_shim_fixture");
        fs::write(&src_path, FAKE_SHIM_SRC).unwrap();
        let output = StdCommand::new("rustc")
            .arg("-O")
            .arg(&src_path)
            .arg("-o")
            .arg(&bin_path)
            .output()
            .expect("rustc must compile fake shim fixture");
        assert!(
            output.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
        bin_path
    })
}

#[test]
fn shim_handshake_failures_before_and_after_target_exec_preserve_ownership_and_unknown_status() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let fake_shim_bin = fake_shim_binary().clone();

        // Non-ELF 0-byte executable file triggers real shim `TAG_EXEC_ERR` (`ENOEXEC`) without `/bin/sh` fallback.
        let bad_target = bin_dir.join("invalid-exec-target");
        fs::write(&bad_target, b"").unwrap();
        fs::set_permissions(&bad_target, fs::Permissions::from_mode(0o755)).unwrap();

        let (_, ok_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-shim-pre"),
            &bin_dir,
            "PreExecShimTest",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;
        let (_, bad_exec_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-shim-exec-err"),
            &bin_dir,
            "TargetExecErrTest",
            bad_target.to_str().unwrap(),
            vec![],
            "",
        )
        .await;

        let leader_marker = fixture.path().join("post-exec-leader.pid");
        let child_marker = fixture.path().join("post-exec-group-child.pid");
        let (_, group_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-shim-post-exec"),
            &bin_dir,
            "PostExecPipeClosed",
            &bin,
            vec![
                "leader-short-group-child-long".into(),
                leader_marker.to_str().unwrap().to_owned(),
                child_marker.to_str().unwrap().to_owned(),
                "160".into(),
                "550".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(150),
            Probe::Linux,
        )
        .await;
        let real_shim = super::default_shim_executable();

        // 1a. Premature shim EOF before barrier release -> SpawnFailed, shim reaped.
        supervisor.set_shim_executable_for_test(fake_shim_bin.clone());
        let mut eof_env = test_exec_env(&bin_dir);
        eof_env
            .vars
            .push((OsString::from("APP_SHIM_TEST_MODE"), OsString::from("eof")));
        assert!(matches!(
            supervisor
                .start_service_with_env(ok_svc, eof_env.clone())
                .await,
            Err(SupervisorError::SpawnFailed)
        ));
        let eof_shim_pid = supervisor.last_shim_pid_for_test();
        assert!(!pid_alive(eof_shim_pid));
        let review = supervisor
            .review_automation_start(ok_svc, &eof_env)
            .await
            .unwrap();
        assert!(matches!(
            supervisor
                .start_with_review(ok_svc, eof_env, Some(&review))
                .await,
            Err(SupervisorError::SpawnFailed)
        ));

        // 1b. Bounded handshake timeout before barrier release -> SpawnFailed promptly, hung shim killed & reaped.
        supervisor.set_handshake_timeout_for_test(Duration::from_millis(120));
        let mut hang_env = test_exec_env(&bin_dir);
        hang_env
            .vars
            .push((OsString::from("APP_SHIM_TEST_MODE"), OsString::from("hang")));
        let t0 = tokio::time::Instant::now();
        assert!(matches!(
            supervisor.start_service_with_env(ok_svc, hang_env).await,
            Err(SupervisorError::SpawnFailed)
        ));
        assert!(t0.elapsed() < Duration::from_secs(2));
        let hang_shim_pid = supervisor.last_shim_pid_for_test();
        assert!(!pid_alive(hang_shim_pid));

        // 1c. Real shim receives barrier release `b'1'`, then target `execv` fails (`TAG_EXEC_ERR`) -> SpawnFailed, shim reaped.
        supervisor.set_shim_executable_for_test(real_shim);
        supervisor.set_handshake_timeout_for_test(Duration::from_secs(5));
        let exec_env = test_exec_env(&bin_dir);
        for automation in [false, true] {
            let review = if automation {
                Some(
                    supervisor
                        .review_automation_start(bad_exec_svc, &exec_env)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };
            assert!(matches!(
                supervisor
                    .start_with_review(bad_exec_svc, exec_env.clone(), review.as_ref())
                    .await,
                Err(SupervisorError::SpawnFailed)
            ));
        }
        let exec_err_shim_pid = supervisor.last_shim_pid_for_test();
        let reap_wait = tokio::time::Instant::now() + Duration::from_secs(1);
        while pid_alive(exec_err_shim_pid) {
            assert!(tokio::time::Instant::now() < reap_wait);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Verify definite failures recorded `spawn_failed` without an exit code or signal.
        let pre_runs: Vec<_> = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .filter(|r| {
                r.service_id == ok_svc.to_string() || r.service_id == bad_exec_svc.to_string()
            })
            .collect();
        assert_eq!(pre_runs.len(), 5);
        for r in &pre_runs {
            assert_eq!(r.state, ServiceRunState::Failed);
            assert_eq!(r.outcome_reason.as_deref(), Some("spawn_failed"));
            assert_eq!(r.exit_code, None);
            assert_eq!(r.signal, None);
        }

        // 2. Post-exec status-pipe loss while target + group child run:
        //    - Shim writes TAG_EXEC_OK, then immediately closes `SHIM_STATUS_FD` without writing leader status.
        //    - Leader exits at ~160ms with code 7, group child stays alive until ~550ms.
        //    - Supervisor MUST retain `pidfd` ownership while the group child is still running,
        //      and once the group is verified empty, record `ServiceRunState::Unknown` with
        //      `exit_code == None`, `signal == None`, `outcome_reason == Some("exit_status_unavailable")`.
        supervisor.set_shim_executable_for_test(fake_shim_bin);
        let mut post_env = test_exec_env(&bin_dir);
        post_env.vars.push((
            OsString::from("APP_SHIM_TEST_MODE"),
            OsString::from("close-status-after-exec"),
        ));
        let post_run = supervisor
            .start_service_with_env(group_svc, post_env)
            .await
            .unwrap();
        let leader_pid: u32 = wait_for_file(&leader_marker).await.trim().parse().unwrap();
        let child_pid: u32 = wait_for_file(&child_marker).await.trim().parse().unwrap();

        let leader_exit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while pid_alive(leader_pid) {
            assert!(tokio::time::Instant::now() < leader_exit_deadline);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            pid_alive(child_pid),
            "group child must still be alive right after leader exit"
        );

        let mid_run = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == post_run.run_id)
            .unwrap();
        assert_eq!(
            mid_run.state,
            ServiceRunState::Running,
            "supervisor must retain pidfd supervision until the process group is verified empty"
        );

        let settled = wait_for_run_terminal(&supervisor, &post_run.run_id).await;
        assert!(!pid_alive(child_pid));
        assert_eq!(settled.state, ServiceRunState::Unknown);
        assert_eq!(settled.exit_code, None);
        assert_eq!(settled.signal, None);
        assert_eq!(
            settled.outcome_reason.as_deref(),
            Some("exit_status_unavailable")
        );
    });
}

#[test]
fn env_payload_encoding_validates_malformed_keys_nuls_and_bounds() {
    assert!(encode_env_payload(&[(OsString::from(""), OsString::from("1"))]).is_err());
    assert!(encode_env_payload(&[(OsString::from("BAD=KEY"), OsString::from("1"))]).is_err());
    assert!(encode_env_payload(&[(OsString::from("BAD\0KEY"), OsString::from("1"))]).is_err());
    assert!(encode_env_payload(&[(OsString::from("GOOD"), OsString::from("bad\0val"))]).is_err());

    let too_many: Vec<(OsString, OsString)> = (0..=MAX_ENV_VARS)
        .map(|i| (OsString::from(format!("K_{i}")), OsString::from("v")))
        .collect();
    assert!(encode_env_payload(&too_many).is_err());

    let oversized_val = "x".repeat(MAX_ENV_BYTES);
    assert!(encode_env_payload(&[(OsString::from("BIG"), OsString::from(oversized_val))]).is_err());

    assert!(decode_env_payload(&[]).is_err());
    assert!(decode_env_payload(&[1, 0, 0]).is_err());

    let valid = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin")),
        (OsString::from("APP_MODE"), OsString::from("dev=1")),
        (OsString::from("EMPTY_VAL"), OsString::from("")),
    ];
    let encoded = encode_env_payload(&valid).unwrap();
    let decoded = decode_env_payload(&encoded).unwrap();
    let rendered: Vec<String> = decoded
        .into_iter()
        .map(|c| c.into_string().unwrap())
        .collect();
    assert_eq!(
        rendered,
        vec!["PATH=/usr/bin", "APP_MODE=dev=1", "EMPTY_VAL="]
    );

    let mut trailing = encoded.clone();
    trailing.push(0);
    assert!(decode_env_payload(&trailing).is_err());
    assert!(decode_env_payload(&encoded[..encoded.len() - 1]).is_err());
}

#[test]
fn shim_isolates_startup_environ_and_cwd_from_poison_vars_while_forwarding_allowed_and_large_envs_to_target()
 {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let project_dir = fixture.path().join("proj-env-iso");
        let sub_dir = project_dir.join("apps/web");
        fs::create_dir_all(&sub_dir).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let inspect_out = fixture.path().join("target-inspect.txt");
        let sleep_marker = fixture.path().join("live-iso-leader.pid");

        let (_, inspect_svc) = setup_project_and_service(
            &store,
            &project_dir,
            &bin_dir,
            "InspectPoisonTarget",
            &bin,
            vec![
                "inspect-env".into(),
                inspect_out.to_str().unwrap().to_owned(),
            ],
            "apps/web",
        )
        .await;

        let (_, live_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("proj-live-iso"),
            &bin_dir,
            "LivePoisonCheck",
            &bin,
            vec![
                "pid-sleep".into(),
                sleep_marker.to_str().unwrap().to_owned(),
                "5000".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(250),
            Probe::Linux,
        )
        .await;

        let large_value = "L".repeat(80 * 1024);
        let mut isolated_env = test_exec_env(&bin_dir);
        isolated_env.vars.extend([
            (
                OsString::from("LD_PRELOAD"),
                OsString::from("/nonexistent/poison_preload.so"),
            ),
            (
                OsString::from("LD_LIBRARY_PATH"),
                OsString::from("/nonexistent/poison_lib_dir"),
            ),
            (
                OsString::from("LD_AUDIT"),
                OsString::from("/nonexistent/poison_audit.so"),
            ),
            (
                OsString::from("GLIBC_TUNABLES"),
                OsString::from("glibc.malloc.check=1"),
            ),
            (
                OsString::from("GCONV_PATH"),
                OsString::from("/nonexistent/poison_gconv"),
            ),
            (
                OsString::from("LOCPATH"),
                OsString::from("/nonexistent/poison_locpath"),
            ),
            (
                OsString::from("NODE_OPTIONS"),
                OsString::from("--require /nonexistent/poison.js"),
            ),
            (
                OsString::from("BASH_ENV"),
                OsString::from("/nonexistent/poison_bash_env"),
            ),
            (
                OsString::from("ENV"),
                OsString::from("/nonexistent/poison_sh_env"),
            ),
            (
                OsString::from("LARGE_ALLOWED_VAR"),
                OsString::from(large_value),
            ),
        ]);

        // 1. Live shim run: verify /proc/<shim_pid>/environ is empty, /proc/<shim_pid>/cwd is /,
        //    and descriptors remain strictly [0, 1, 2, 5, 10, 11] while target gets [0, 1, 2].
        let live_run = supervisor
            .start_service_with_env(live_svc, isolated_env.clone())
            .await
            .unwrap();
        let shim_pid = supervisor.last_shim_pid_for_test();
        let leader_pid: u32 = wait_for_file(&sleep_marker).await.trim().parse().unwrap();

        let shim_environ = fs::read(format!("/proc/{shim_pid}/environ")).unwrap();
        assert!(
            shim_environ.is_empty(),
            "trusted shim startup environ must remain empty even with poison/allowed target vars"
        );
        assert_eq!(
            fs::read_link(format!("/proc/{shim_pid}/cwd")).unwrap(),
            Path::new("/"),
            "trusted shim cwd must remain / instead of project workspace"
        );
        let mut shim_fds: Vec<u32> = fs::read_dir(format!("/proc/{shim_pid}/fd"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_str().unwrap().parse().unwrap())
            .collect();
        shim_fds.sort_unstable();
        assert_eq!(
            shim_fds,
            vec![
                0,
                1,
                2,
                SHIM_STATUS_FD as u32,
                SHIM_STDOUT_DRAIN_FD as u32,
                SHIM_STDERR_DRAIN_FD as u32,
            ]
        );

        let mut leader_fds: Vec<u32> = fs::read_dir(format!("/proc/{leader_pid}/fd"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_str().unwrap().parse().unwrap())
            .collect();
        leader_fds.sort_unstable();
        assert_eq!(leader_fds, vec![0, 1, 2]);

        let _ = supervisor
            .stop_service(Uuid::parse_str(&live_run.run_id).unwrap())
            .await
            .unwrap();
        let _ = wait_for_run_terminal(&supervisor, &live_run.run_id).await;

        // 2. Target run with >64 KiB env pipe payload + poison linker vars: verify pipe transfer
        //    succeeds without deadlock, fchdir(SHIM_CWD_FD) sets subdir cwd, and allowed vars arrive.
        let r_inspect = supervisor
            .start_service_with_env(inspect_svc, isolated_env)
            .await
            .unwrap();
        let done_inspect = wait_for_run_terminal(&supervisor, &r_inspect.run_id).await;
        assert_eq!(done_inspect.state, ServiceRunState::Exited);
        assert_eq!(done_inspect.exit_code, Some(0));

        let report = fs::read_to_string(&inspect_out).unwrap();
        assert!(report.contains(&format!("cwd={}", sub_dir.display())));
        assert!(report.contains("extra_fds=1") || report.contains("extra_fds=0"));
        let env_line = report
            .lines()
            .find_map(|line| line.strip_prefix("env="))
            .expect("inspect-env must emit env= line");
        let passed_vars: HashSet<&str> = env_line.split(',').filter(|s| !s.is_empty()).collect();
        for expected_var in ["APP_MODE", "HOME", "LARGE_ALLOWED_VAR", "PATH"] {
            assert!(
                passed_vars.contains(expected_var),
                "expected allowed variable {expected_var} in target report: {report}"
            );
        }
        for blocked_var in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "GLIBC_TUNABLES",
            "GCONV_PATH",
            "LOCPATH",
            "NODE_OPTIONS",
            "BASH_ENV",
            "ENV",
            "DATABASE_URL",
            "GITHUB_TOKEN",
            "DEVOS_SECRET",
        ] {
            assert!(
                !passed_vars.contains(blocked_var),
                "blocked variable {blocked_var} leaked into target report: {report}"
            );
        }

        // 3. Over-cap env payload fails cleanly with SpawnFailed without spawning shim.
        let mut oversized_env = test_exec_env(&bin_dir);
        oversized_env.vars.push((
            OsString::from("TOO_LARGE"),
            OsString::from("A".repeat(MAX_ENV_BYTES)),
        ));
        assert!(matches!(
            supervisor
                .start_service_with_env(inspect_svc, oversized_env)
                .await,
            Err(SupervisorError::SpawnFailed)
        ));
    });
}

#[test]
fn lost_exec_ok_after_gate_release_preserves_supervision_across_sigkill_esrch_and_eperm_retry() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let fake_shim_bin = fake_shim_binary().clone();
        let mut lost_env = test_exec_env(&bin_dir);
        lost_env.vars.push((
            OsString::from("APP_SHIM_TEST_MODE"),
            OsString::from("lost-exec-ok-after-target-runs"),
        ));

        // Case 1: Normal SIGKILL rollback after target + group child + setsid() child started.
        let l1 = fixture.path().join("lost-ok-leader-1.pid");
        let g1 = fixture.path().join("lost-ok-group-1.pid");
        let e1 = fixture.path().join("lost-ok-escaped-1.pid");
        let (_, svc1) = setup_project_and_service(
            &store,
            &fixture.path().join("p-lost-ok-1"),
            &bin_dir,
            "LostOkSigkill",
            &bin,
            vec![
                "lost-exec-ok-tree".into(),
                l1.to_str().unwrap().to_owned(),
                g1.to_str().unwrap().to_owned(),
                e1.to_str().unwrap().to_owned(),
                "10000".into(),
                "10000".into(),
                "700".into(),
            ],
            "",
        )
        .await;

        // Case 2: ESRCH rollback (process already exited before rollback SIGKILL).
        let l2 = fixture.path().join("lost-ok-leader-2.pid");
        let g2 = fixture.path().join("lost-ok-group-2.pid");
        let e2 = fixture.path().join("lost-ok-escaped-2.pid");
        let (_, svc2) = setup_project_and_service(
            &store,
            &fixture.path().join("p-lost-ok-2"),
            &bin_dir,
            "LostOkEsrch",
            &bin,
            vec![
                "lost-exec-ok-tree".into(),
                l2.to_str().unwrap().to_owned(),
                g2.to_str().unwrap().to_owned(),
                e2.to_str().unwrap().to_owned(),
                "0".into(),
                "0".into(),
                "150".into(),
            ],
            "",
        )
        .await;

        // Case 3: EPERM rollback -> Stopping with stop_retry_available == true, then stop_service retries.
        let l3 = fixture.path().join("lost-ok-leader-3.pid");
        let g3 = fixture.path().join("lost-ok-group-3.pid");
        let e3 = fixture.path().join("lost-ok-escaped-3.pid");
        let (_, svc3) = setup_project_and_service(
            &store,
            &fixture.path().join("p-lost-ok-3"),
            &bin_dir,
            "LostOkEperm",
            &bin,
            vec![
                "lost-exec-ok-tree".into(),
                l3.to_str().unwrap().to_owned(),
                g3.to_str().unwrap().to_owned(),
                e3.to_str().unwrap().to_owned(),
                "10000".into(),
                "10000".into(),
                "150".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        supervisor.set_shim_executable_for_test(fake_shim_bin);

        // Execute Case 1: Profiles receives the owned run ID after normal SIGKILL rollback.
        let mut lost_env_1 = lost_env.clone();
        lost_env_1.vars.push((
            OsString::from("APP_SHIM_WAIT_FILE"),
            l1.as_os_str().to_owned(),
        ));
        let review = supervisor
            .review_automation_start(svc1, &lost_env_1)
            .await
            .unwrap();
        let Err(SupervisorError::AutomationUnconfirmed(run_id)) = supervisor
            .start_with_review(svc1, lost_env_1, Some(&review))
            .await
        else {
            panic!("lost acknowledgement must return an unconfirmed automation launch");
        };
        let shim_pid_1 = supervisor.last_shim_pid_for_test();
        let leader_pid_1: u32 = wait_for_file(&l1).await.trim().parse().unwrap();
        let group_pid_1: u32 = wait_for_file(&g1).await.trim().parse().unwrap();
        let escaped_pid_1: u32 = wait_for_file(&e1).await.trim().parse().unwrap();

        let settled_1 = wait_for_run_terminal(&supervisor, &run_id).await;
        assert_eq!(settled_1.service_id, svc1.to_string());
        assert!(!pid_alive(leader_pid_1));
        assert!(!pid_alive(group_pid_1));
        assert_eq!(settled_1.state, ServiceRunState::Unknown);
        assert_eq!(
            settled_1.outcome_reason.as_deref(),
            Some("exit_status_unavailable")
        );
        assert_eq!(settled_1.exit_code, None);
        assert_eq!(settled_1.signal, None);
        assert!(
            pid_alive(escaped_pid_1) && pid_alive(shim_pid_1),
            "setsid() child must not be signaled by group SIGKILL and surviving shim must stay alive to reap it"
        );
        // Once escaped child finishes, shim reaps it and exits with zero zombies.
        let reap_1 = tokio::time::Instant::now() + Duration::from_secs(3);
        while pid_alive(escaped_pid_1) || pid_alive(shim_pid_1) {
            assert!(tokio::time::Instant::now() < reap_1);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            matches!(
                read_leader_stat(Path::new("/proc"), escaped_pid_1),
                Ok(None)
            ),
            "escaped setsid() child must be cleanly reaped by shim without remaining a zombie"
        );

        // Execute Case 2: ESRCH rollback
        let mut lost_env_2 = lost_env.clone();
        lost_env_2.vars.push((
            OsString::from("APP_SHIM_WAIT_FILE"),
            l2.as_os_str().to_owned(),
        ));
        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::ESRCH)));
        assert!(matches!(
            supervisor.start_service_with_env(svc2, lost_env_2).await,
            Err(SupervisorError::SpawnFailed)
        ));
        let shim_pid_2 = supervisor.last_shim_pid_for_test();
        let escaped_pid_2: u32 = wait_for_file(&e2).await.trim().parse().unwrap();
        let settled_2 = {
            let runs = supervisor.list_runs().await.unwrap().runs;
            let r = runs
                .into_iter()
                .find(|r| r.service_id == svc2.to_string())
                .unwrap();
            wait_for_run_terminal(&supervisor, &r.run_id).await
        };
        assert_eq!(settled_2.state, ServiceRunState::Unknown);
        assert_eq!(
            settled_2.outcome_reason.as_deref(),
            Some("exit_status_unavailable")
        );
        assert_eq!(settled_2.exit_code, None);
        assert_eq!(settled_2.signal, None);
        assert!(!supervisor.has_active_runs());
        let reap_2 = tokio::time::Instant::now() + Duration::from_secs(2);
        while pid_alive(escaped_pid_2) || pid_alive(shim_pid_2) {
            assert!(tokio::time::Instant::now() < reap_2);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Execute Case 3: EPERM rollback -> retained Stopping with stop_retry_available == true -> retry stop_service
        let mut lost_env_3 = lost_env;
        lost_env_3.vars.push((
            OsString::from("APP_SHIM_WAIT_FILE"),
            l3.as_os_str().to_owned(),
        ));
        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::EPERM)));
        assert!(matches!(
            supervisor.start_service_with_env(svc3, lost_env_3).await,
            Err(SupervisorError::SpawnFailed)
        ));
        let shim_pid_3 = supervisor.last_shim_pid_for_test();
        let leader_pid_3: u32 = wait_for_file(&l3).await.trim().parse().unwrap();
        let group_pid_3: u32 = wait_for_file(&g3).await.trim().parse().unwrap();
        assert!(supervisor.has_active_runs());
        assert!(pid_alive(leader_pid_3));
        assert!(pid_alive(group_pid_3));

        let retained = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.service_id == svc3.to_string())
            .unwrap();
        assert_eq!(retained.state, ServiceRunState::Stopping);
        assert!(retained.stop_retry_available);
        assert!(!retained.force_stop_available);
        assert_eq!(
            retained.outcome_reason.as_deref(),
            Some("stop_signal_failed")
        );

        let retried = supervisor
            .stop_service(Uuid::parse_str(&retained.run_id).unwrap())
            .await
            .unwrap();
        let settled_3 = if matches!(
            retried.state,
            ServiceRunState::Starting | ServiceRunState::Running | ServiceRunState::Stopping
        ) {
            wait_for_run_terminal(&supervisor, &retained.run_id).await
        } else {
            retried
        };
        assert_eq!(settled_3.state, ServiceRunState::Unknown);
        assert_eq!(
            settled_3.outcome_reason.as_deref(),
            Some("exit_status_unavailable")
        );
        assert_eq!(settled_3.exit_code, None);
        assert_eq!(settled_3.signal, None);
        assert!(!pid_alive(leader_pid_3));
        assert!(!pid_alive(group_pid_3));
        assert!(!supervisor.has_active_runs());
        let reap_3 = tokio::time::Instant::now() + Duration::from_secs(2);
        while pid_alive(shim_pid_3) {
            assert!(tokio::time::Instant::now() < reap_3);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });
}

#[test]
fn large_env_write_timeout_keeps_gate_closed_reaps_shim_and_releases_close_admission() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let fake_shim_bin = fake_shim_binary().clone();

        let target_marker = fixture.path().join("hold-env-target.marker");
        let (_, unread_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-hold-env"),
            &bin_dir,
            "HoldEnvUnread",
            &bin,
            vec![
                "write-marker".into(),
                target_marker.to_str().unwrap().to_owned(),
                "__devos_fake_shim_hold_env_unread".into(),
            ],
            "",
        )
        .await;

        let inspect_out = fixture.path().join("large-env-ok.txt");
        let (_, ok_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-large-env-ok"),
            &bin_dir,
            "LargeEnvOk",
            &bin,
            vec![
                "inspect-env".into(),
                inspect_out.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        supervisor.set_handshake_timeout_for_test(Duration::from_millis(100));
        supervisor.set_shim_executable_for_test(fake_shim_bin);

        let mut large_env = test_exec_env(&bin_dir);
        for idx in 0..4 {
            large_env.vars.push((
                OsString::from(format!("APP_LARGE_CHUNK_{idx}")),
                OsString::from("B".repeat(32 * 1024)),
            ));
        }

        let t0 = tokio::time::Instant::now();
        let err = supervisor
            .start_service_with_env(unread_svc, large_env.clone())
            .await
            .unwrap_err();
        assert!(matches!(err, SupervisorError::SpawnFailed));
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "bounded non-blocking env pipe write must fail promptly, took {:?}",
            t0.elapsed()
        );
        assert!(
            !target_marker.exists(),
            "target must never execute when env transfer times out"
        );
        let stalled_shim_pid = supervisor.last_shim_pid_for_test();
        assert!(
            !pid_alive(stalled_shim_pid),
            "stalled shim holding fd 7 must be killed and reaped"
        );

        let runs = supervisor.list_runs().await.unwrap().runs;
        let failed = runs
            .into_iter()
            .find(|r| r.service_id == unread_svc.to_string())
            .expect("spawn_failed run must be persisted");
        assert_eq!(failed.state, ServiceRunState::Failed);
        assert_eq!(failed.outcome_reason.as_deref(), Some("spawn_failed"));

        let t_close = tokio::time::Instant::now();
        let active_at_close = supervisor.begin_close_check().await;
        assert_eq!(
            active_at_close, 0,
            "close check must observe zero active runs"
        );
        assert!(
            t_close.elapsed() < Duration::from_millis(200),
            "start admission must be released promptly on env write timeout"
        );
        supervisor.reopen_start_admission();

        // Confirm ~128 KiB+ allowed payload still transfers cleanly to the real shim.
        supervisor.set_shim_executable_for_test(super::default_shim_executable());
        supervisor.set_handshake_timeout_for_test(Duration::from_secs(2));
        let started_ok = supervisor
            .start_service_with_env(ok_svc, large_env)
            .await
            .unwrap();
        let done_ok = wait_for_run_terminal(&supervisor, &started_ok.run_id).await;
        assert_eq!(done_ok.state, ServiceRunState::Exited);
        assert_eq!(done_ok.exit_code, Some(0));
        let report = fs::read_to_string(&inspect_out).unwrap();
        for idx in 0..4 {
            assert!(report.contains(&format!("APP_LARGE_CHUNK_{idx}")));
        }
    });
}

#[test]
fn accepted_stop_followed_by_failed_rollback_sigkill_preserves_sigterm_and_deadline() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let marker = fixture.path().join("stop-before-rollback.pid");

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-stop-rollback"),
            &bin_dir,
            "IgnoreSigtermRollback",
            &bin,
            vec![
                "ignore-sigterm".into(),
                marker.to_str().unwrap().to_owned(),
                "10000".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(550),
            Probe::Linux,
        )
        .await;

        let hold = TestHold::new();
        supervisor.set_post_exec_db_hold_for_test(Some(Arc::clone(&hold)));
        supervisor.set_fail_post_exec_db_for_test(true);
        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::EPERM)));

        let sup_start = supervisor.clone();
        let env = test_exec_env(&bin_dir);
        let start_task =
            tokio::spawn(async move { sup_start.start_service_with_env(svc_id, env).await });

        hold.wait_until_entered().await;
        let run_id_str = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.service_id == svc_id.to_string())
            .unwrap()
            .run_id;
        let run_uuid = Uuid::parse_str(&run_id_str).unwrap();

        let sup_stop = supervisor.clone();
        let stop_task = tokio::spawn(async move { sup_stop.stop_service(run_uuid).await });
        while supervisor.sigterm_sends_for_test() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(supervisor.sigterm_sends_for_test(), 1);

        // Release db_transition while grace timeout (~550ms) is still running; simulated DB failure
        // invokes apply_post_release_sigkill, which fails with armed SIGKILL EPERM.
        hold.release();
        let start_err = start_task.await.unwrap().unwrap_err();
        assert!(matches!(start_err, SupervisorError::Database(_)));

        // Accepted SIGTERM + deadline are preserved; Retry Stop is NOT exposed and repeated Stop
        // does not emit a second SIGTERM.
        let mid_run = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run_id_str)
            .unwrap();
        assert_eq!(mid_run.state, ServiceRunState::Stopping);
        assert!(!mid_run.stop_retry_available);
        assert_eq!(mid_run.outcome_reason.as_deref(), Some("stopped"));

        let stop_again = supervisor.stop_service(run_uuid).await.unwrap();
        assert_eq!(
            supervisor.sigterm_sends_for_test(),
            1,
            "repeated stop_service must not send a duplicate SIGTERM"
        );
        assert!(!stop_again.stop_retry_available);
        assert!(
            stop_again.force_stop_available,
            "original graceful_stop_deadline must stay intact so force_stop becomes available"
        );
        let first_stop = stop_task.await.unwrap().unwrap();
        assert_eq!(first_stop.run_id, run_id_str);

        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        let forced = supervisor.commit_force_stop(&target).await.unwrap();
        let settled = match forced {
            ForceStopResult::Forced { run } => run,
            ForceStopResult::SignalSent { run } => {
                wait_for_run_terminal(&supervisor, &run.run_id).await
            }
            ForceStopResult::AlreadyExited { .. } | ForceStopResult::Cancelled => {
                panic!("unexpected force-stop outcome")
            }
        };
        assert_eq!(settled.state, ServiceRunState::Failed);
        assert_eq!(settled.outcome_reason.as_deref(), Some("force_stopped"));
        assert!(!supervisor.has_active_runs());
    });
}

#[test]
fn rollback_during_accepted_sigkill_cleanup_sends_no_duplicate_sigkill_and_preserves_attribution() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let marker = fixture.path().join("sigkill-before-rollback.pid");

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-sigkill-rollback"),
            &bin_dir,
            "ForceStopBeforeRollback",
            &bin,
            vec![
                "ignore-sigterm".into(),
                marker.to_str().unwrap().to_owned(),
                "10000".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(80),
            Probe::Linux,
        )
        .await;

        let hold = TestHold::new();
        supervisor.set_post_exec_db_hold_for_test(Some(Arc::clone(&hold)));
        supervisor.set_fail_post_exec_db_for_test(true);

        let sup_start = supervisor.clone();
        let env = test_exec_env(&bin_dir);
        let start_task =
            tokio::spawn(async move { sup_start.start_service_with_env(svc_id, env).await });

        hold.wait_until_entered().await;
        let run_id_str = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.service_id == svc_id.to_string())
            .unwrap()
            .run_id;
        let run_uuid = Uuid::parse_str(&run_id_str).unwrap();

        let _ = supervisor.stop_service(run_uuid).await.unwrap();
        supervisor.set_liveness_override_for_test(Some(GroupLiveness::Uncertain));
        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        let forced = supervisor.commit_force_stop(&target).await.unwrap();
        assert!(matches!(forced, ForceStopResult::SignalSent { .. }));
        assert_eq!(supervisor.sigkill_sends_for_test(), 1);

        // Even with EPERM armed for a hypothetical duplicate SIGKILL, rollback must see
        // `force_stopped == true`, send zero additional SIGKILLs, and preserve cleanup state.
        supervisor.set_signal_error_for_test(Some((libc::SIGKILL, libc::EPERM)));
        hold.release();
        let start_err = start_task.await.unwrap().unwrap_err();
        assert!(matches!(start_err, SupervisorError::Database(_)));

        assert_eq!(
            supervisor.sigkill_sends_for_test(),
            1,
            "rollback must not send a duplicate SIGKILL when cleanup is already governed by accepted SIGKILL"
        );
        let mid_run = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run_id_str)
            .unwrap();
        assert_eq!(mid_run.state, ServiceRunState::Stopping);
        assert!(!mid_run.stop_retry_available);
        assert!(!mid_run.force_stop_available);
        assert_eq!(
            mid_run.outcome_reason.as_deref(),
            Some("sigkill_sent_cleanup_pending")
        );

        supervisor.set_liveness_override_for_test(None);
        let settled = wait_for_run_terminal(&supervisor, &run_id_str).await;
        assert_eq!(settled.state, ServiceRunState::Failed);
        assert_eq!(settled.outcome_reason.as_deref(), Some("force_stopped"));
        assert_eq!(settled.signal.as_deref(), Some("SIGKILL"));
        assert!(!supervisor.has_active_runs());
    });
}

#[test]
fn service_logs_capture_stdout_stderr_preserve_utf8_and_redact_secrets_and_ansi() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-logs-rich"),
            &bin_dir,
            "RichLogsSvc",
            &bin,
            vec!["emit-rich-logs".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let done = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert_eq!(done.state, ServiceRunState::Exited);

        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let logs = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(logs.status, LogBufferStatus::Available);
        assert_eq!(logs.unavailable_reason, None);
        assert_eq!(logs.max_bytes, MAX_RUN_LOG_BYTES);
        assert_eq!(logs.entries.len(), 5);
        assert_eq!(logs.redacted_count, 2);

        assert_eq!(logs.entries[0].stream, LogStream::Stdout);
        assert_eq!(logs.entries[0].text, "rocket=🚀");
        assert!(!logs.entries[0].redacted);

        assert_eq!(logs.entries[1].text, "Step 3/3");
        assert_eq!(logs.entries[2].text, "INFO\tbidi=\\u{202e}clean");

        assert!(logs.entries[3].redacted);
        assert!(!logs.entries[3].text.contains("pass123"));
        assert!(!logs.entries[3].text.contains("eyJhbGciOi"));
        assert!(!logs.entries[3].text.contains("ghp_abcdef"));

        // Outliving group child stderr written 120ms after leader exit must be captured intact!
        assert_eq!(logs.entries[4].stream, LogStream::Stderr);
        assert_eq!(
            logs.entries[4].text,
            "group-child-final-stderr --api-key=[REDACTED]"
        );
        assert!(logs.entries[4].redacted);
    });
}

#[test]
fn service_logs_bound_floods_over_1mib_empty_lines_and_64kib_single_lines() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-logs-flood"),
            &bin_dir,
            "FloodLogsSvc",
            &bin,
            vec!["emit-flood-and-long".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let done = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert_eq!(done.state, ServiceRunState::Exited);

        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let logs = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(None, None, Some(200)).unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(logs.status, LogBufferStatus::Available);
        assert!(logs.retained_bytes <= MAX_RUN_LOG_BYTES);
        assert!(logs.dropped_lines > 8_000);
        assert!(logs.dropped_bytes > 0);
        assert_eq!(logs.truncated_lines, 15);
        assert_eq!(logs.entries.len(), 200);
        assert!(logs.has_more_before);
        assert!(!logs.gap_before_cursor);
        assert_eq!(logs.entries.last().unwrap().text, "FINAL-SEQ-619");

        let incremental_gap = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(Some(1), None, Some(50)).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(incremental_gap.entries.len(), 50);
        assert!(incremental_gap.gap_before_cursor);
    });
}

#[test]
fn escaped_setsid_descendant_holding_stdio_pipes_never_blocks_completion_or_hits_sigpipe() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let escaped_done = fixture.path().join("escaped-stdio.done");

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-escaped-stdio"),
            &bin_dir,
            "EscapedStdioSvc",
            &bin,
            vec![
                "escaped-stdio-writer".into(),
                escaped_done.to_str().unwrap().to_owned(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(150),
            Probe::Linux,
        )
        .await;

        let started_wall = std::time::Instant::now();
        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let done = wait_for_run_terminal(&supervisor, &run.run_id).await;
        // Escaped child keeps writing for ~480ms, so `monitor_run` must finish right after the
        // 150ms post-exit drain without waiting for the escaped descendant to close stdout!
        assert!(
            started_wall.elapsed() < Duration::from_millis(450),
            "monitor_run blocked on escaped setsid() stdout writer: {:?}",
            started_wall.elapsed()
        );
        assert_eq!(done.state, ServiceRunState::Exited);
        assert!(done.escaped_descendants_warning);

        // Wait for escaped descendant to finish writing >160 KiB post-detach; shim fallback drain
        // must absorb all writes without SIGPIPE or 64 KiB pipe-full hang!
        let msg = wait_for_file(&escaped_done).await;
        assert_eq!(msg, "escaped-wrote-cleanly");
    });
}

#[test]
fn service_logs_report_evicted_previous_session_left_running_supervisor_unavailable_and_purge() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (proj_a, svc_a) = setup_project_and_service(
            &store,
            &fixture.path().join("p-ret-a"),
            &bin_dir,
            "RetSvcA",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;
        let (_proj_b, svc_b) = setup_project_and_service(
            &store,
            &fixture.path().join("p-ret-b"),
            &bin_dir,
            "RetSvcB",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;

        let mut run_ids = Vec::new();
        for _ in 0..9 {
            let r = supervisor
                .start_service_with_env(svc_a, test_exec_env(&bin_dir))
                .await
                .unwrap();
            let _ = wait_for_run_terminal(&supervisor, &r.run_id).await;
            run_ids.push(Uuid::parse_str(&r.run_id).unwrap());
        }

        let cursor = LogQueryCursor::validate(None, None, None).unwrap();
        let evicted = supervisor.get_run_logs(run_ids[0], cursor).await.unwrap();
        assert_eq!(evicted.status, LogBufferStatus::Unavailable);
        assert_eq!(
            evicted.unavailable_reason,
            Some(LogUnavailableReason::Evicted)
        );
        let retained = supervisor.get_run_logs(run_ids[8], cursor).await.unwrap();
        assert_eq!(retained.status, LogBufferStatus::Available);

        // Secondary supervisor instance cannot claim lock -> returns `SupervisorUnavailable`.
        let second_sup = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;
        assert!(!second_sup.is_available());
        let locked_out = second_sup.get_run_logs(run_ids[8], cursor).await.unwrap();
        assert_eq!(locked_out.status, LogBufferStatus::Unavailable);
        assert_eq!(
            locked_out.unavailable_reason,
            Some(LogUnavailableReason::SupervisorUnavailable)
        );
        drop(second_sup);

        // Purge service A logs (`delete_service_definition` / `remove_project` path).
        let _ = proj_a;
        supervisor.purge_project_logs(&[svc_a]);
        let after_purge = supervisor.get_run_logs(run_ids[8], cursor).await.unwrap();
        assert_eq!(after_purge.status, LogBufferStatus::Unavailable);
        assert_eq!(
            after_purge.unavailable_reason,
            Some(LogUnavailableReason::PreviousSession)
        );

        // Leave running & quit marks active run `left_running_on_exit` -> `LeftRunning`.
        let live = supervisor
            .start_service_with_env(svc_b, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let live_uuid = Uuid::parse_str(&live.run_id).unwrap();
        assert_eq!(supervisor.begin_close_check().await, 1);
        supervisor.leave_running_on_exit().await.unwrap();
        let left_logs = supervisor.get_run_logs(live_uuid, cursor).await.unwrap();
        assert_eq!(left_logs.status, LogBufferStatus::Unavailable);
        assert_eq!(
            left_logs.unavailable_reason,
            Some(LogUnavailableReason::LeftRunning)
        );
    });
}

async fn setup_project_and_service_with_health(
    store: &SettingsRepository,
    project_dir: &Path,
    bin_dir: &Path,
    name: &str,
    executable: &str,
    args: Vec<String>,
    health_url: Option<String>,
) -> (Uuid, Uuid) {
    fs::create_dir_all(project_dir).unwrap();
    let (_, project) = store
        .projects()
        .register(project_dir.to_owned())
        .await
        .unwrap();
    let project_id: Uuid =
        serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap();
    let ServiceMutationResult::Saved { definition, .. } = store
        .services()
        .create_with_env_and_approval(
            ServiceDefinitionInput {
                project_id,
                name: name.into(),
                executable: executable.into(),
                args,
                relative_cwd: String::new(),
                health_url,
                manifest_source: None,
                manifest_script_name: None,
                converted_from_script: None,
            },
            test_exec_env(bin_dir),
            async |_| Ok(true),
        )
        .await
        .unwrap()
    else {
        panic!("expected Saved");
    };
    let service_id = Uuid::parse_str(&definition.id).unwrap();
    (project_id, service_id)
}

#[test]
fn health_prober_tracks_checking_refused_healthy_degraded_and_clears_on_stop_or_exit() {
    use std::sync::atomic::{AtomicU16, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::health::{HealthFailureReason, HealthProbeSchedule, ServiceHealthStatus};

    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        // Reserve a free ephemeral loopback port and drop the listener so initial probes hit ECONNREFUSED.
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);

        let (_, unconfigured_svc) = setup_project_and_service_with_health(
            &store,
            &fixture.path().join("proj-no-health"),
            &bin_dir,
            "NoHealthSvc",
            &bin,
            vec!["sleep".into(), "4000".into()],
            None,
        )
        .await;

        let (_, configured_svc) = setup_project_and_service_with_health(
            &store,
            &fixture.path().join("proj-with-health"),
            &bin_dir,
            "HealthSvc",
            &bin,
            vec!["sleep".into(), "10000".into()],
            Some(format!("http://localhost:{port}/healthz")),
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        supervisor.set_health_schedule_for_test(HealthProbeSchedule {
            initial_delay: Duration::from_millis(60),
            boot_interval: Duration::from_millis(35),
            steady_interval: Duration::from_millis(35),
            boot_refused_retries: 4,
        });

        // 1. Service without healthUrl always emits `health: None`.
        let r_none = supervisor
            .start_service_with_env(unconfigured_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        assert_eq!(r_none.health, None);
        let _ = supervisor
            .stop_service(Uuid::parse_str(&r_none.run_id).unwrap())
            .await
            .unwrap();
        let done_none = wait_for_run_terminal(&supervisor, &r_none.run_id).await;
        assert_eq!(done_none.health, None);

        // 2. Service with healthUrl starts in `Checking`.
        let started = supervisor
            .start_service_with_env(configured_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let initial_health = started
            .health
            .expect("active run with healthUrl must emit Checking");
        assert_eq!(initial_health.status, ServiceHealthStatus::Checking);
        assert_eq!(initial_health.checked_at, None);
        assert_eq!(initial_health.last_healthy_at, None);
        assert_eq!(initial_health.consecutive_failures, 0);

        // 3. Before port binds, transitions to Unhealthy(ConnectionRefused) with lastHealthyAt = None.
        let mut refused_health = None;
        for _ in 0..40 {
            let list = supervisor.list_runs().await.unwrap();
            let run = list
                .runs
                .into_iter()
                .find(|r| r.run_id == started.run_id)
                .unwrap();
            if let Some(h) = run.health
                && h.status == ServiceHealthStatus::Unhealthy
            {
                refused_health = Some(h);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let refused_health = refused_health.expect("expected ConnectionRefused health state");
        assert_eq!(
            refused_health.failure_reason,
            Some(HealthFailureReason::ConnectionRefused)
        );
        assert_eq!(refused_health.last_healthy_at, None);
        assert!(refused_health.consecutive_failures >= 1);

        // 4. Bind real loopback HTTP listener returning 200 OK, then switchable to 503.
        let status_code = Arc::new(AtomicU16::new(200));
        let status_code_srv = Arc::clone(&status_code);
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let code = status_code_srv.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!("HTTP/1.1 {code} Test\r\nConnection: close\r\n\r\n");
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut healthy_dto = None;
        for _ in 0..50 {
            let list = supervisor.list_runs().await.unwrap();
            let run = list
                .runs
                .into_iter()
                .find(|r| r.run_id == started.run_id)
                .unwrap();
            if let Some(h) = run.health
                && h.status == ServiceHealthStatus::Healthy
            {
                healthy_dto = Some(h);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let healthy_dto = healthy_dto.expect("expected Healthy(200) state");
        assert_eq!(healthy_dto.http_status, Some(200));
        assert_eq!(healthy_dto.consecutive_failures, 0);
        assert_eq!(healthy_dto.failure_reason, None);
        assert!(healthy_dto.latency_ms.is_some());
        let recorded_healthy_at = healthy_dto.last_healthy_at.clone().unwrap();

        // 5. Switch server to 503 -> Degraded Unhealthy preserving lastHealthyAt + incrementing consecutiveFailures.
        status_code.store(503, Ordering::SeqCst);
        let mut degraded_dto = None;
        for _ in 0..60 {
            let list = supervisor.list_runs().await.unwrap();
            let run = list
                .runs
                .into_iter()
                .find(|r| r.run_id == started.run_id)
                .unwrap();
            if let Some(h) = run.health
                && h.status == ServiceHealthStatus::Unhealthy
                && h.consecutive_failures >= 2
            {
                degraded_dto = Some(h);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let degraded_dto = degraded_dto.expect("expected Degraded(503) state with >= 2 failures");
        assert_eq!(
            degraded_dto.failure_reason,
            Some(HealthFailureReason::HttpStatus)
        );
        assert_eq!(degraded_dto.http_status, Some(503));
        assert_eq!(
            degraded_dto.last_healthy_at.as_deref(),
            Some(recorded_healthy_at.as_str())
        );

        // 6. Stopping and terminal runs clear `health` to `None` (including reloaded DB history).
        let stopped = supervisor
            .stop_service(Uuid::parse_str(&started.run_id).unwrap())
            .await
            .unwrap();
        assert_eq!(stopped.health, None);
        let terminal = wait_for_run_terminal(&supervisor, &started.run_id).await;
        assert_eq!(terminal.health, None);
        server_task.abort();
        drop(supervisor);

        let reopened = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;
        let historical = reopened
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == started.run_id)
            .unwrap();
        assert_eq!(historical.health, None);
    });
}

#[test]
fn observer_lease_pauses_health_probes_when_unobserved_and_wakes_on_list_runs_and_stops_on_stopping()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::health::{
        HealthProbeSchedule, HealthProber, OBSERVER_LEASE_DURATION, ProbeOutcome,
        ServiceHealthStatus, VerifiedHealthTarget,
    };

    struct CountingProber {
        calls: Arc<AtomicUsize>,
    }

    impl HealthProber for CountingProber {
        fn probe<'a>(
            &'a self,
            _target: &'a VerifiedHealthTarget,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ProbeOutcome> + Send + 'a>>
        {
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                ProbeOutcome::Healthy {
                    http_status: 200,
                    latency_ms: 1,
                }
            })
        }
    }

    assert_eq!(OBSERVER_LEASE_DURATION, Duration::from_secs(8));

    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let marker = fixture.path().join("ignore-term.pid");

        let (_, svc) = setup_project_and_service_with_health(
            &store,
            &fixture.path().join("proj-lease"),
            &bin_dir,
            "LeaseGatedSvc",
            &bin,
            vec![
                "ignore-sigterm".into(),
                marker.to_str().unwrap().to_owned(),
                "10000".into(),
            ],
            Some("http://127.0.0.1:43123/health".into()),
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        supervisor.set_health_prober_for_test(Arc::new(CountingProber {
            calls: Arc::clone(&calls),
        }));
        supervisor.set_observer_lease_duration_for_test(Duration::from_millis(140));
        supervisor.set_health_schedule_for_test(HealthProbeSchedule {
            initial_delay: Duration::from_millis(10),
            boot_interval: Duration::from_millis(30),
            steady_interval: Duration::from_millis(30),
            boot_refused_retries: 2,
        });

        let started = supervisor
            .start_service_with_env(svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let _ = wait_for_file(&marker).await;

        // Wait until at least 2 probes execute under the initial start_service observer lease.
        for _ in 0..30 {
            if calls.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(calls.load(Ordering::SeqCst) >= 2);

        // Let the 140ms observer lease expire without calling `list_runs()`, then verify 0 new probes fire.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let paused_count = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            paused_count,
            "unobserved health prober must park at 0 requests"
        );

        // Calling `list_runs()` refreshes the observer lease and immediately wakes the prober via Notify.
        let list = supervisor.list_runs().await.unwrap();
        let live_dto = list
            .runs
            .into_iter()
            .find(|r| r.run_id == started.run_id)
            .unwrap();
        assert_eq!(
            live_dto.health.map(|h| h.status),
            Some(ServiceHealthStatus::Healthy)
        );
        for _ in 0..30 {
            if calls.load(Ordering::SeqCst) > paused_count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            calls.load(Ordering::SeqCst) > paused_count,
            "list_runs must wake parked health prober"
        );

        // Entering `Stopping` (process ignores SIGTERM for 120ms grace window) immediately clears
        // `health` to `None` and cancels further probes even while the process is still alive in `Stopping`.
        let run_uuid = Uuid::parse_str(&started.run_id).unwrap();
        let stopping_dto = supervisor.stop_service(run_uuid).await.unwrap();
        assert_eq!(stopping_dto.state, ServiceRunState::Stopping);
        assert_eq!(stopping_dto.health, None);
        let count_after_stop = calls.load(Ordering::SeqCst);
        let _ = supervisor.list_runs().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            count_after_stop,
            "cancelled health prober must never probe in Stopping state"
        );

        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();
        let _ = supervisor.commit_force_stop(&target).await.unwrap();
        let terminal = wait_for_run_terminal(&supervisor, &started.run_id).await;
        assert_eq!(terminal.health, None);
    });
}

#[test]
fn service_logs_survive_redaction_panic_without_leaking_secret_or_hanging_160kib_child() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-logs-panic-resilience"),
            &bin_dir,
            "PanicResilienceLogsSvc",
            &bin,
            vec![
                "emit-panic-then-160kib".into(),
                super::logs::TEST_REDACT_PANIC_SENTINEL.into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let done = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_run_terminal(&supervisor, &run.run_id),
        )
        .await
        .expect("child writing >160 KiB after redaction panic must not block on full pipe");
        assert_eq!(done.state, ServiceRunState::Exited);
        assert_eq!(done.exit_code, Some(0));

        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let logs = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(None, None, Some(500)).unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(logs.status, LogBufferStatus::Available);
        assert!(
            logs.entries
                .iter()
                .any(|e| e.text == "BOOT-BEFORE-PANIC" && !e.redacted)
        );
        assert!(
            logs.entries
                .iter()
                .any(|e| e.text == super::logs::PANIC_REDACTED_PLACEHOLDER && e.redacted)
        );
        assert!(logs.entries.iter().all(|e| {
            !e.text.contains("top_secret_leak_check")
                && !e.text.contains("stderr_secret_123")
                && !e.text.contains(super::logs::TEST_REDACT_PANIC_SENTINEL)
        }));
        assert!(logs.entries.iter().any(|e| {
            e.stream == LogStream::Stderr
                && e.text == "STDERR-STILL-CAPTURED --api-key=[REDACTED]"
                && e.redacted
        }));
        assert!(
            logs.entries
                .iter()
                .any(|e| e.stream == LogStream::Stdout && e.text == "AFTER-160KIB-COMPLETE")
        );

        supervisor.purge_service_logs(svc_id);
        let after_purge = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(None, None, Some(50)).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_purge.status, LogBufferStatus::Unavailable);
    });
}

#[test]
fn repro_f02_adding_predev_after_approval_must_block_start_service() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();

        let marker = fixture.path().join("unapproved-runner-executed.txt");
        let bun_path = bin_dir.join("bun");
        fs::write(
            &bun_path,
            format!(
                "#!/bin/sh\nprintf 'ran:%s:%s' \"$1\" \"$2\" > '{}'\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bun_path, fs::Permissions::from_mode(0o755)).unwrap();

        let tracked_dir = fixture.path().join("tracked-f02");
        fs::create_dir(&tracked_dir).unwrap();
        let pkg_path = tracked_dir.join("package.json");
        fs::write(&pkg_path, r#"{"scripts":{"dev":"vite --port 5173"}}"#).unwrap();

        let (_, tracked_proj) = store
            .projects()
            .register(tracked_dir.clone())
            .await
            .unwrap();
        let tracked_proj_id: Uuid =
            serde_json::from_value(serde_json::to_value(tracked_proj).unwrap()["id"].clone())
                .unwrap();

        let ServiceMutationResult::Saved {
            definition: tracked_def,
            ..
        } = store
            .services()
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: tracked_proj_id,
                    name: "TrackedDevF02".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                test_exec_env(&bin_dir),
                async |_| Ok(true),
            )
            .await
            .unwrap()
        else {
            panic!("expected Saved");
        };
        let tracked_id = Uuid::parse_str(&tracked_def.id).unwrap();
        assert_eq!(
            tracked_def.approval_status,
            crate::repositories::services::ApprovalStatus::Approved
        );

        // Inject `"predev"` after approval while keeping `"dev"` byte-for-byte identical.
        fs::write(
            &pkg_path,
            r#"{"scripts":{"predev":"echo injected","dev":"vite --port 5173"}}"#,
        )
        .unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;

        let post_predev_status = store
            .services()
            .list_with_env(test_exec_env(&bin_dir))
            .await
            .unwrap()[0]
            .approval_status;
        let start_after_predev = supervisor
            .start_service_with_env(tracked_id, test_exec_env(&bin_dir))
            .await;
        if let Ok(ref unexpected_run) = start_after_predev {
            let _ = wait_for_run_terminal(&supervisor, &unexpected_run.run_id).await;
        }
        let predev_marker_written = marker.exists();

        assert!(
            post_predev_status == crate::repositories::services::ApprovalStatus::ScriptChanged
                && matches!(
                    start_after_predev,
                    Err(SupervisorError::Service(ServiceError::NotApproved))
                )
                && !predev_marker_written,
            "adding predev after approval must mark ScriptChanged and block start_service with NotApproved; got status={post_predev_status:?}, start_res={start_after_predev:?}, runner_executed={predev_marker_written}"
        );

        // Re-approve with `"predev"`, then inject `"postdev"` while `"predev"` and `"dev"` stay identical.
        store
            .services()
            .approve_with_env_and_approval(tracked_id, test_exec_env(&bin_dir), async |_| Ok(true))
            .await
            .unwrap();
        fs::write(
            &pkg_path,
            r#"{"scripts":{"predev":"echo injected","dev":"vite --port 5173","postdev":"echo post-injected"}}"#,
        )
        .unwrap();

        let post_postdev_status = store
            .services()
            .list_with_env(test_exec_env(&bin_dir))
            .await
            .unwrap()[0]
            .approval_status;
        let start_after_postdev = supervisor
            .start_service_with_env(tracked_id, test_exec_env(&bin_dir))
            .await;
        if let Ok(ref unexpected_run) = start_after_postdev {
            let _ = wait_for_run_terminal(&supervisor, &unexpected_run.run_id).await;
        }
        assert_eq!(
            post_postdev_status,
            crate::repositories::services::ApprovalStatus::ScriptChanged
        );
        assert!(matches!(
            start_after_postdev,
            Err(SupervisorError::Service(ServiceError::NotApproved))
        ));
        assert!(!marker.exists());

        // Re-approve with both predev + postdev, then edit postdev and verify start_service is blocked;
        // then re-approve again, remove postdev, and verify start_service is also blocked.
        store
            .services()
            .approve_with_env_and_approval(tracked_id, test_exec_env(&bin_dir), async |_| Ok(true))
            .await
            .unwrap();
        fs::write(
            &pkg_path,
            r#"{"scripts":{"predev":"echo injected","dev":"vite --port 5173","postdev":"echo post-edited"}}"#,
        )
        .unwrap();
        assert_eq!(
            store
                .services()
                .list_with_env(test_exec_env(&bin_dir))
                .await
                .unwrap()[0]
                .approval_status,
            crate::repositories::services::ApprovalStatus::ScriptChanged
        );
        assert!(matches!(
            supervisor
                .start_service_with_env(tracked_id, test_exec_env(&bin_dir))
                .await,
            Err(SupervisorError::Service(ServiceError::NotApproved))
        ));

        store
            .services()
            .approve_with_env_and_approval(tracked_id, test_exec_env(&bin_dir), async |_| Ok(true))
            .await
            .unwrap();
        fs::write(
            &pkg_path,
            r#"{"scripts":{"predev":"echo injected","dev":"vite --port 5173"}}"#,
        )
        .unwrap();
        assert_eq!(
            store
                .services()
                .list_with_env(test_exec_env(&bin_dir))
                .await
                .unwrap()[0]
                .approval_status,
            crate::repositories::services::ApprovalStatus::ScriptChanged
        );
        assert!(matches!(
            supervisor
                .start_service_with_env(tracked_id, test_exec_env(&bin_dir))
                .await,
            Err(SupervisorError::Service(ServiceError::NotApproved))
        ));
        assert!(!marker.exists());
    });
}

#[test]
fn stored_dash_prefixed_manifest_script_is_blocked_at_start_service_without_spawning_runner() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();

        let marker = fixture.path().join("runner-executed.txt");
        let bun_path = bin_dir.join("bun");
        fs::write(
            &bun_path,
            format!(
                "#!/bin/sh\nprintf 'ran:%s:%s' \"$1\" \"$2\" > '{}'\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bun_path, fs::Permissions::from_mode(0o755)).unwrap();

        let project_dir = fixture.path().join("monorepo-f01");
        fs::create_dir_all(project_dir.join("packages/sub")).unwrap();
        fs::write(
            project_dir.join("package.json"),
            r#"{"workspaces":["packages/*"],"scripts":{"--workspaces":"echo safe-root"}}"#,
        )
        .unwrap();
        fs::write(
            project_dir.join("packages/sub/package.json"),
            r#"{"name":"sub","scripts":{"run":"echo subpkg"}}"#,
        )
        .unwrap();

        let (_, proj) = store
            .projects()
            .register(project_dir.clone())
            .await
            .unwrap();
        let proj_id: Uuid =
            serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();

        let svc_id = Uuid::new_v4();
        let sha = crate::repositories::services::manifest::hash_script_text("echo safe-root");
        sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                manifest_source, manifest_script_name, approved_script_sha256,
                approved_script_preview, approval_digest, approved_at, created_at, updated_at
             ) VALUES (
                ?, ?, 'TamperedWorkspaces', 'bun', '[\"run\",\"--workspaces\"]', '',
                'package.json', '--workspaces', ?, 'echo safe-root', 'forged',
                '2026-11-24T00:00:00.000Z', '2026-11-24T00:00:00.000Z', '2026-11-24T00:00:00.000Z'
             )",
        )
        .bind(svc_id.to_string())
        .bind(proj_id.to_string())
        .bind(sha)
        .execute(store.pool())
        .await
        .unwrap();

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let res = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await;
        assert!(matches!(
            res,
            Err(SupervisorError::Service(ServiceError::NotApproved))
        ));
        assert!(!marker.exists());
    });
}

#[test]
fn repro_f09_close_check_never_prompts_with_zero_active_runs() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, exit_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("p-f09"),
            &bin_dir,
            "QuickExit",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let hold = TestHold::new();
        supervisor.set_terminal_remove_hold_for_test(Some(Arc::clone(&hold)));
        let run = supervisor
            .start_service_with_env(exit_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        hold.wait_until_entered().await;

        // Single atomic count returned by begin_close_check(): if sampled before removal it is 1,
        // so webview.rs never needs a second active_run_count() read that can race down to 0.
        let count_before_remove = supervisor.begin_close_check().await;
        assert_eq!(count_before_remove, 1);
        supervisor.reopen_start_admission();

        hold.release();
        let _ = wait_for_run_terminal(&supervisor, &run.run_id).await;
        while supervisor.has_active_runs() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let count_after_remove = supervisor.begin_close_check().await;
        assert_eq!(count_after_remove, 0);
        supervisor.reopen_start_admission();
    });
}

#[test]
fn repro_f10_terminal_db_failure_ended_at_and_purge_side_maps() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (proj_id, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("p-f10"),
            &bin_dir,
            "UnflushedSvc",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(150),
            Probe::Linux,
        )
        .await;
        let _guard = supervisor
            .acquire_project_mutation_guard(proj_id)
            .await
            .unwrap();
        drop(_guard);
        let _svc_guard = supervisor
            .acquire_service_mutation_guard(svc_id)
            .await
            .unwrap();
        drop(_svc_guard);

        // Force SQLite terminal UPDATE to fail so monitor_run stores the run in unflushed_terminal_runs.
        sqlx::query(
            "CREATE TRIGGER test_fail_f10_terminal
             BEFORE UPDATE ON service_runs
             WHEN NEW.state IN ('exited', 'failed', 'unknown')
             BEGIN
                 SELECT RAISE(ABORT, 'simulated terminal sqlite failure');
             END;",
        )
        .execute(store.pool())
        .await
        .unwrap();

        let started = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let run_uuid = Uuid::parse_str(&started.run_id).unwrap();
        let terminal = wait_for_run_terminal(&supervisor, &started.run_id).await;
        let has_ended_at_on_db_error = terminal
            .ended_at
            .as_deref()
            .is_some_and(|ts| ts.ends_with('Z'));

        // Seed side-maps for this service's run before deleting the service.
        supervisor
            .inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .insert(started.run_id.clone(), svc_id.to_string());
        supervisor
            .inner
            .escaped_warnings
            .lock()
            .unwrap()
            .insert(started.run_id.clone(), svc_id.to_string());

        // Delete the service definition (keep trigger active so flush_terminal_runs cannot mask unflushed_terminal_runs).
        store.services().delete(svc_id).await.unwrap();
        supervisor.purge_service_logs(svc_id);

        let logs_after_delete = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await;
        let listed_after_delete = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .any(|r| r.run_id == started.run_id);
        let eligible_left = !supervisor
            .inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .is_empty();
        let escaped_left = supervisor
            .inner
            .escaped_warnings
            .lock()
            .unwrap()
            .contains_run(&started.run_id);
        let service_lock_left = supervisor
            .inner
            .service_locks
            .lock()
            .unwrap()
            .contains_key(&svc_id.to_string());

        sqlx::query("DROP TRIGGER test_fail_f10_terminal")
            .execute(store.pool())
            .await
            .unwrap();

        // Also verify cancel_force_stop, purge_project_state, and MAX_ESCAPED_WARNINGS cap (256).
        let cancel_target = ForceStopTarget {
            run_id: Uuid::new_v4().to_string(),
            service_id: Uuid::new_v4().to_string(),
            service_name: "CancelSvc".into(),
            project_name: "p-f10".into(),
        };
        supervisor
            .inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .insert(
                cancel_target.run_id.clone(),
                cancel_target.service_id.clone(),
            );
        supervisor.cancel_force_stop(&cancel_target);
        assert!(
            supervisor
                .inner
                .eligible_force_stop_runs
                .lock()
                .unwrap()
                .is_empty()
        );

        supervisor.purge_project_state(proj_id, &[]);
        assert!(
            !supervisor
                .inner
                .project_locks
                .lock()
                .unwrap()
                .contains_key(&proj_id.to_string())
        );

        {
            let mut escaped = supervisor.inner.escaped_warnings.lock().unwrap();
            for idx in 0..300 {
                escaped.insert(format!("run-{idx}"), format!("svc-{idx}"));
            }
            assert_eq!(escaped.len(), super::MAX_ESCAPED_WARNINGS);
            assert!(!escaped.contains_run("run-0"));
            assert!(escaped.contains_run("run-299"));
        }

        assert_eq!(
            (
                has_ended_at_on_db_error,
                matches!(logs_after_delete, Err(SupervisorError::RunNotFound)),
                listed_after_delete,
                eligible_left,
                escaped_left,
                service_lock_left,
            ),
            (true, true, false, false, false, false),
            "terminal.ended_at={:?}, logs_after_delete={logs_after_delete:?}",
            terminal.ended_at
        );
    });
}

#[test]
fn crash_recovery_overwrites_transient_stopping_reasons_with_app_restarted_and_secondary_skips_ddl()
{
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let (_, service_id) = setup_project_and_service(
            &store,
            &fixture.path().join("proj-crash-reasons"),
            &bin_dir,
            "CrashReasonsSvc",
            &bin,
            vec!["exit-0".into()],
            "",
        )
        .await;

        let mut crashed_ids = Vec::new();
        for (state, reason) in [
            ("stopping", Some("sigkill_sent_cleanup_pending")),
            ("stopping", Some("stop_signal_failed")),
            ("stopping", Some("exited_pending_reconciliation")),
            ("stopping", Some("post_exec_db_and_signal_failed")),
            ("running", Some("liveness_uncertain")),
            ("starting", None),
        ] {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO service_runs (id, service_id, state, started_at, outcome_reason)
                 VALUES (?, ?, ?, '2026-11-24T00:00:00.000Z', ?)",
            )
            .bind(&id)
            .bind(service_id.to_string())
            .bind(state)
            .bind(reason)
            .execute(store.pool())
            .await
            .unwrap();
            crashed_ids.push(id);
        }

        let left_running_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at, ended_at, outcome_reason)
             VALUES (?, ?, 'unknown', '2026-11-24T00:00:00.000Z', '2026-11-24T00:01:00.000Z', 'left_running_on_exit')",
        )
        .bind(&left_running_id)
        .bind(service_id.to_string())
        .execute(store.pool())
        .await
        .unwrap();

        let owner_lock = ServiceSupervisor::acquire_profile_lock(&app_data).await;
        assert!(owner_lock.is_acquired());
        assert!(!owner_lock.is_held_by_other());
        let owner =
            ServiceSupervisor::open_with_profile_lock(owner_lock, store.pool().clone()).await;
        assert!(owner.is_available());

        let runs = owner.list_runs().await.unwrap().runs;
        for id in &crashed_ids {
            let row = runs.iter().find(|r| &r.run_id == id).unwrap();
            assert_eq!(row.state, ServiceRunState::Unknown);
            assert_eq!(
                row.outcome_reason.as_deref(),
                Some("app_restarted"),
                "crashed row {id} retained stale transient outcome_reason"
            );
            assert!(row.ended_at.is_some());
        }
        let left_row = runs.iter().find(|r| r.run_id == left_running_id).unwrap();
        assert_eq!(left_row.state, ServiceRunState::Unknown);
        assert_eq!(
            left_row.outcome_reason.as_deref(),
            Some("left_running_on_exit")
        );

        // Secondary instance startup flow: sees HeldByOther, opens secondary pool without DDL, and lists degraded state.
        let secondary_lock = ServiceSupervisor::acquire_profile_lock(&app_data).await;
        assert!(!secondary_lock.is_acquired());
        assert!(secondary_lock.is_held_by_other());
        let secondary_repo = SettingsRepository::open_secondary(&app_data).await.unwrap();
        let secondary_sup = ServiceSupervisor::open_with_profile_lock(
            secondary_lock,
            secondary_repo.pool().clone(),
        )
        .await;
        assert!(!secondary_sup.is_available());
        let secondary_list = secondary_sup.list_runs().await.unwrap();
        assert!(!secondary_list.supervisor_available);
        assert_eq!(
            secondary_list.supervisor_issue.as_deref(),
            Some("Another DevOS instance owns this profile.")
        );
        assert_eq!(secondary_list.runs.len(), runs.len());
    });
}

#[test]
fn stop_all_on_shutdown_returns_true_under_transient_stopping_db_error_and_purges_side_maps() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let (_, clean_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("proj-shutdown-db-err"),
            &bin_dir,
            "CleanShutdownDbErr",
            &bin,
            vec!["sleep".into(), "5000".into()],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(clean_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();

        supervisor
            .inner
            .escaped_warnings
            .lock()
            .unwrap()
            .insert("stale-run".into(), clean_svc.to_string());
        supervisor
            .inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .insert("stale-run".into(), clean_svc.to_string());

        sqlx::query(
            "CREATE TRIGGER test_fail_shutdown_stopping
             BEFORE UPDATE ON service_runs
             WHEN NEW.state = 'stopping'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated transient stopping write error');
             END;",
        )
        .execute(store.pool())
        .await
        .unwrap();

        assert!(
            supervisor.stop_all_on_shutdown().await,
            "stop_all_on_shutdown must return true when SIGTERM stops all services despite transient stopping DB error"
        );
        assert!(!supervisor.has_active_runs());
        assert!(supervisor.inner.escaped_warnings.lock().unwrap().is_empty());
        assert!(
            supervisor
                .inner
                .eligible_force_stop_runs
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            supervisor
                .inner
                .unflushed_terminal_runs
                .lock()
                .unwrap()
                .is_empty()
        );
        let logs_after = supervisor
            .get_run_logs(
                run_uuid,
                LogQueryCursor::validate(None, None, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logs_after.status, LogBufferStatus::Unavailable);

        sqlx::query("DROP TRIGGER test_fail_shutdown_stopping")
            .execute(store.pool())
            .await
            .unwrap();

        let listed = supervisor.list_runs().await.unwrap().runs;
        let finished = listed.iter().find(|r| r.run_id == run.run_id).unwrap();
        assert_eq!(finished.state, ServiceRunState::Exited);
        assert_eq!(finished.signal.as_deref(), Some("SIGTERM"));
        assert_eq!(finished.outcome_reason.as_deref(), Some("stopped"));
    });
}

#[test]
fn commit_force_stop_and_monitor_run_never_overwrite_left_running_on_exit_in_sqlite() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();
        let marker = fixture.path().join("force-vs-leave.pid");

        let (_, stubborn_svc) = setup_project_and_service(
            &store,
            &fixture.path().join("proj-force-vs-leave"),
            &bin_dir,
            "ForceVsLeaveSvc",
            &bin,
            vec![
                "ignore-sigterm".into(),
                marker.to_str().unwrap().to_owned(),
                "10000".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(120),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(stubborn_svc, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let pid: u32 = wait_for_file(&marker).await.trim().parse().unwrap();
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let timed_out = supervisor.stop_service(run_uuid).await.unwrap();
        assert!(timed_out.force_stop_available);
        let target = supervisor.prepare_force_stop(run_uuid).await.unwrap();

        // Simulate the SQLite 1-connection pool race where `leave_running_on_exit` committed
        // `state = 'unknown', outcome_reason = 'left_running_on_exit'` right before `commit_force_stop`
        // and `monitor_run` execute their SQLite `UPDATE`s.
        sqlx::query(
            "UPDATE service_runs
             SET state = 'unknown',
                 ended_at = '2026-11-25T00:00:00.000Z',
                 outcome_reason = 'left_running_on_exit'
             WHERE id = ?",
        )
        .bind(&run.run_id)
        .execute(store.pool())
        .await
        .unwrap();

        let _ = supervisor.commit_force_stop(&target).await.unwrap();
        let _ = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert!(!pid_alive(pid));

        let (db_state, db_reason): (String, Option<String>) =
            sqlx::query_as("SELECT state, outcome_reason FROM service_runs WHERE id = ?")
                .bind(&run.run_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(db_state, "unknown");
        assert_eq!(db_reason.as_deref(), Some("left_running_on_exit"));
    });
}

#[test]
fn post_leader_group_child_waits_via_pidfd_without_proc_spin_and_wraparound_never_flags_escaped() {
    use std::os::fd::AsFd;

    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let bin = fixture_binary().to_str().unwrap().to_owned();

        let leader_marker = fixture.path().join("pidfd-wait-leader.pid");
        let child_marker = fixture.path().join("pidfd-wait-child.pid");
        let (_, svc_id) = setup_project_and_service(
            &store,
            &fixture.path().join("proj-pidfd-wait"),
            &bin_dir,
            "PostLeaderPidfdWaitSvc",
            &bin,
            vec![
                "leader-short-group-child-long".into(),
                leader_marker.to_str().unwrap().to_owned(),
                child_marker.to_str().unwrap().to_owned(),
                "60".into(),
                "700".into(),
            ],
            "",
        )
        .await;

        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(200),
            Probe::Linux,
        )
        .await;

        let run = supervisor
            .start_service_with_env(svc_id, test_exec_env(&bin_dir))
            .await
            .unwrap();
        let leader_pid: u32 = wait_for_file(&leader_marker).await.trim().parse().unwrap();
        let child_pid: u32 = wait_for_file(&child_marker).await.trim().parse().unwrap();

        let wait_leader_exit = tokio::time::Instant::now() + Duration::from_secs(2);
        while pid_alive(leader_pid) {
            assert!(tokio::time::Instant::now() < wait_leader_exit);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(pid_alive(child_pid));

        // Allow initial post-leader `/proc` scan + `PidFd` attach on `child_pid`.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let scans_while_parked = supervisor.proc_group_scans_for_test();
        assert!(scans_while_parked >= 1);

        // Across a 360ms window while `child_pid` remains alive, `monitor_run` must stay parked
        // in `poll_pidfd_until_exit_or_cancel` with ZERO additional `/proc` scans (vs ~7+ at 20 Hz).
        tokio::time::sleep(Duration::from_millis(360)).await;
        assert!(pid_alive(child_pid));
        assert_eq!(
            supervisor.proc_group_scans_for_test(),
            scans_while_parked,
            "monitor_run must sleep on member PidFd at 0% CPU without polling /proc"
        );

        let settled = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert!(!pid_alive(child_pid));
        assert_eq!(settled.state, ServiceRunState::Failed);
        assert_eq!(settled.exit_code, Some(7));
        assert_eq!(settled.outcome_reason.as_deref(), Some("non_zero_exit"));

        // Synthetic `/proc`: PID wraparound on an exited group child's PID must NEVER trigger false
        // `escaped_descendants_warning`, while subreaper-adopted `setsid()` children (`shim_starttime < leader_starttime`) ARE detected.
        let synth_proc = fixture.path().join("synth-wrap-proc");
        fs::create_dir_all(synth_proc.join("600")).unwrap();
        fs::create_dir_all(synth_proc.join("601")).unwrap();
        fs::write(
            synth_proc.join("600/stat"),
            b"600 (recycled) S 1 600 600 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5000 1 1",
        )
        .unwrap();
        fs::write(
            synth_proc.join("601/stat"),
            b"601 (unrelated-child) S 600 600 600 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5001 1 1",
        )
        .unwrap();

        let mut known = HashSet::from([(500u32, 1000u64), (600u32, 1005u64)]);
        let wrapped_scan =
            scan_proc_group_with_limit(&synth_proc, 500, 1000, &mut known, 64).unwrap();
        assert!(
            wrapped_scan.escaped_descendants.is_empty(),
            "recycled PID 600 with mismatched starttime must not flag child 601 as escaped"
        );

        fs::remove_dir_all(synth_proc.join("600")).unwrap();
        let missing_parent_scan =
            scan_proc_group_with_limit(&synth_proc, 500, 1000, &mut known, 64).unwrap();
        assert!(missing_parent_scan.escaped_descendants.is_empty());

        // Subreaper shim 499 (`starttime = 999 < leader_starttime = 1000`) adopting escaped child 601 (`ppid = 499`).
        fs::create_dir_all(synth_proc.join("499")).unwrap();
        fs::write(
            synth_proc.join("499/stat"),
            b"499 (devos) S 1 499 499 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 999 1 1",
        )
        .unwrap();
        fs::write(
            synth_proc.join("601/stat"),
            b"601 (escaped) S 499 601 601 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1010 1 1",
        )
        .unwrap();
        insert_observed_group_pid(&mut known, (499, 999));
        let adopted_scan =
            scan_proc_group_with_limit(&synth_proc, 500, 1000, &mut known, 64).unwrap();
        assert_eq!(adopted_scan.escaped_descendants, vec![601]);

        // Bounded `observed_group_pids` cap (`MAX_OBSERVED_GROUP_PIDS == 4096`).
        for pid in 10_000..(10_000 + MAX_OBSERVED_GROUP_PIDS as u32 + 200) {
            insert_observed_group_pid(&mut known, (pid, 2000));
        }
        assert_eq!(known.len(), MAX_OBSERVED_GROUP_PIDS);
        assert!(known.contains(&(500, 1000)));
        assert!(known.contains(&(499, 999)));

        // Direct `BorrowedFd` helper & `RunHealthState` poison recovery & `is_shim_request` checks.
        let (r_fd, w_fd) = super::cloexec_pipe().unwrap();
        write_all_with_deadline(
            w_fd.as_fd(),
            b"ping",
            std::time::Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let mut ping = [0u8; 4];
        read_exact_with_timeout(r_fd.as_fd(), &mut ping, Duration::from_secs(1)).unwrap();
        assert_eq!(&ping, b"ping");
        let self_pidfd = PidFd::open(std::process::id()).unwrap();
        drop(w_fd);
        assert!(!poll_pidfd_until_exit_or_cancel(
            self_pidfd.as_fd(),
            r_fd.as_fd()
        ));

        let shim_args = |items: &[&str]| {
            items
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert!(is_shim_request(shim_args(&[
            "devos",
            "--devos-service-shim"
        ])));
        assert!(parse_shim_request(shim_args(&["devos", "--devos-service-shim"])).is_none());
        assert!(
            parse_shim_request(shim_args(&["devos", "--devos-service-shim", "--", ""])).is_none()
        );

        let poisoned_health = Arc::new(std::sync::Mutex::new(
            super::health::RunHealthState::new_checking(),
        ));
        let poison_ref = Arc::clone(&poisoned_health);
        let _ = std::panic::catch_unwind(move || {
            let _guard = poison_ref.lock().unwrap();
            panic!("simulate poisoned RunHealthState mutex");
        });
        assert!(poisoned_health.is_poisoned());
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let (sigterm_tx, sigterm_rx) = tokio::sync::watch::channel(0u64);
        let rec = super::RunRecord {
            run_id: Uuid::new_v4().to_string(),
            service_id: svc_id.to_string(),
            service_name: "PoisonCheck".into(),
            project_name: "Proj".into(),
            state: ServiceRunState::Running,
            started_at: "2026-11-25T00:00:00.000Z".into(),
            ended_at: None,
            exit_code: None,
            signal: None,
            outcome_reason: None,
            graceful_stop_deadline: None,
            escaped_descendants_warning: false,
            pending_stop: false,
            sigterm_sent: false,
            stop_signal_failed: false,
            force_stopped: false,
            exited_pending_reconciliation: false,
            leader_pid: None,
            leader_starttime: None,
            pidfd: None,
            observed_group_pids: HashSet::new(),
            cancel_monitor_write: None,
            cancel_log_readers_tx: None,
            health: Some(poisoned_health),
            cancel_health_probe_tx: None,
            sigterm_tx,
            sigterm_rx,
            done_tx,
            done_rx,
        };
        let dto = rec.to_dto();
        assert_eq!(
            dto.health.map(|h| h.status),
            Some(super::ServiceHealthStatus::Checking)
        );
    });
}

#[test]
fn automation_launch_binds_the_reviewed_executable_identity_under_service_admission() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("data");
        let project_dir = fixture.path().join("project");
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let executable = fixture.path().join("approved-fixture");
        fs::copy(fixture_binary(), &executable).unwrap();
        let (_, id) = setup_project_and_service(
            &store,
            &project_dir,
            fixture.path(),
            "Automation Fixture",
            executable.to_str().unwrap(),
            vec!["exit-0".into()],
            "",
        )
        .await;
        let supervisor = ServiceSupervisor::open_for_test(
            &app_data,
            store.pool().clone(),
            Duration::from_millis(300),
            Probe::Linux,
        )
        .await;
        let env = test_exec_env(fixture.path());
        let stale = supervisor.review_automation_start(id, &env).await.unwrap();
        let next = fixture.path().join("replacement");
        fs::copy(fixture_binary(), &next).unwrap();
        fs::rename(&next, &executable).unwrap();
        assert!(matches!(
            supervisor
                .start_with_review(id, env.clone(), Some(&stale))
                .await,
            Err(SupervisorError::AutomationChanged)
        ));
        assert!(supervisor.list_runs().await.unwrap().runs.is_empty());
        let current = supervisor.review_automation_start(id, &env).await.unwrap();
        let run = supervisor
            .start_with_review(id, env, Some(&current))
            .await
            .unwrap();
        let finished = wait_for_run_terminal(&supervisor, &run.run_id).await;
        assert_eq!(finished.exit_code, Some(0));
    });
}
