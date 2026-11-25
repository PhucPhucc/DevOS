use std::{
    ffi::OsString,
    fs::{self, File},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use devos::{
    repositories::{
        services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
        settings::SettingsRepository,
    },
    services::{LogBufferStatus, LogQueryCursor, ServiceRunState, ServiceSupervisor},
};
use serde_json::Value;
use tauri::async_runtime::block_on;
use tempfile::tempdir;
use uuid::Uuid;

const SERVICE_FIXTURE_SRC: &str = r#"
use std::{env, fs, io::Write, process::ExitCode, thread, time::Duration};

unsafe extern "C" {
    fn fork() -> i32;
    fn setsid() -> i32;
    fn getppid() -> i32;
    fn _exit(status: i32) -> !;
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");
    match mode {
        "exit-42" => ExitCode::from(42),
        "leader-short-group-child-long" => {
            let info_file = &args[2];
            let shim_pid = unsafe { getppid() };
            let leader_pid = std::process::id();
            let child = unsafe { fork() };
            assert!(child >= 0);
            if child == 0 {
                thread::sleep(Duration::from_millis(550));
                unsafe { _exit(0); }
            }
            let tmp = format!("{info_file}.tmp");
            fs::write(&tmp, format!("{leader_pid} {shim_pid} {child}")).unwrap();
            fs::rename(&tmp, info_file).unwrap();
            thread::sleep(Duration::from_millis(160));
            ExitCode::from(7)
        }
        _ => {
            // "hold-until-trigger": args[2] = info_file, args[3] = trigger_file
            let info_file = &args[2];
            let trigger_file = &args[3];
            let shim_pid = unsafe { getppid() };
            let leader_pid = std::process::id();
            let escaped = unsafe { fork() };
            assert!(escaped >= 0);
            if escaped == 0 {
                unsafe { setsid(); }
                while !std::path::Path::new(trigger_file).exists() {
                    thread::sleep(Duration::from_millis(20));
                }
                thread::sleep(Duration::from_millis(120));
                unsafe { _exit(0); }
            }
            let tmp_info = format!("{info_file}.tmp");
            fs::write(&tmp_info, format!("{leader_pid} {shim_pid} {escaped}")).unwrap();
            fs::rename(&tmp_info, info_file).unwrap();

            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            out.write_all(b"pre-quit-stdout-ready\n").unwrap();
            out.flush().unwrap();
            err.write_all(b"pre-quit-stderr-ready\n").unwrap();
            err.flush().unwrap();

            while !std::path::Path::new(trigger_file).exists() {
                thread::sleep(Duration::from_millis(20));
            }
            // Write > 256 KiB to BOTH stdout and stderr AFTER DevOS owner exited (with SIGPIPE=SIG_DFL!).
            // Without the shim's POLLERR non-blocking drain on fds 10/11, this would immediately die
            // with SIGPIPE or deadlock at the 64 KiB Linux pipe capacity!
            let line = vec![b'P'; 4_095];
            for _ in 0..72 {
                if out.write_all(&line).is_err() || out.write_all(b"\n").is_err() {
                    return ExitCode::from(81);
                }
                if err.write_all(&line).is_err() || err.write_all(b"\n").is_err() {
                    return ExitCode::from(82);
                }
            }
            let _ = out.flush();
            let _ = err.flush();
            if let Some(post_quit_marker) = args.get(4) {
                fs::write(post_quit_marker, "wrote-over-256kib-post-quit").unwrap();
            }
            ExitCode::SUCCESS
        }
    }
}
"#;

/// Simulates the user session manager (`systemd --user`) ABOVE DevOS so orphaned processes
/// whose parent exited (e.g. after Leave running & quit or when a test `SIGKILL`s the shim)
/// are reaped even inside containerized test sandboxes where PID 1 is `cargo`.
const SESSION_MANAGER_SRC: &str = r#"
use std::{env, fs, process::{Command, ExitCode}};

unsafe extern "C" {
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}

fn main() -> ExitCode {
    unsafe { assert_eq!(prctl(36, 1, 0, 0, 0), 0); }
    let args: Vec<String> = env::args().collect();
    let owner_done_file = &args[1];
    let reaped_log_file = &args[2];
    let mut cmd = Command::new(&args[3]);
    cmd.args(&args[4..]);
    let owner_pid = cmd.spawn().unwrap().id() as i32;

    let mut reaped_lines = String::new();
    let mut owner_ok = false;
    loop {
        let mut raw_status: i32 = 0;
        let pid = unsafe { waitpid(-1, &mut raw_status, 0) };
        if pid < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(4) {
                continue;
            }
            break;
        }
        if pid == 0 {
            continue;
        }
        let termsig = raw_status & 0x7f;
        let exit_code = if termsig == 0 { (raw_status >> 8) & 0xff } else { -termsig };
        reaped_lines.push_str(&format!("{pid}:{exit_code}\n"));
        if pid == owner_pid {
            owner_ok = termsig == 0 && exit_code == 0;
            fs::write(owner_done_file, if owner_ok { "ok" } else { "err" }).unwrap();
        }
    }
    fs::write(reaped_log_file, reaped_lines).unwrap();
    if owner_ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
"#;

fn compile_rust_bin(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src = dir.join(format!("{name}.rs"));
    let bin = dir.join(name);
    fs::write(&src, source).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let status = Command::new(rustc)
        .arg("-O")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap();
    assert!(status.success(), "failed to compile {name}");
    bin
}

fn pid_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn pid_is_live_non_zombie(pid: u32) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rparen) = bytes.windows(2).rposition(|w| w == b") ") else {
        return false;
    };
    let Ok(after) = std::str::from_utf8(&bytes[rparen + 2..]) else {
        return false;
    };
    let Some(state) = after.split_ascii_whitespace().next() else {
        return false;
    };
    !matches!(state, "Z" | "X" | "x")
}

#[test]
#[ignore = "invoked as a child subprocess by leave_running_and_quit_subprocess_releases_lock_and_shim_reaps_cleanly"]
fn subprocess_leave_running_owner_helper() {
    // Verify DevOS owner process itself does NOT have PR_SET_CHILD_SUBREAPER set!
    let mut subreaper: libc::c_int = -1;
    assert_eq!(
        unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut subreaper, 0, 0, 0) },
        0
    );
    assert_eq!(subreaper, 0);

    let app_data = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_APP_DATA").unwrap());
    let project_dir = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_PROJECT").unwrap());
    let bin_dir = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_BIN_DIR").unwrap());
    let fixture_bin = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_FIXTURE_BIN").unwrap());
    let info_file = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_INFO_FILE").unwrap());
    let trigger_file = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_TRIGGER_FILE").unwrap());
    let post_quit_file = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_POST_QUIT_FILE").unwrap());

    block_on(async {
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, project) = store
            .projects()
            .register(project_dir.clone())
            .await
            .unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap();

        let exec_env = ExecutionEnv {
            path_os: Some(bin_dir.as_os_str().to_owned()),
            vars: vec![
                (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
                (OsString::from("HOME"), OsString::from("/tmp")),
            ],
        };

        let ServiceMutationResult::Saved { definition, .. } = store
            .services()
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "LeaveRunningSubprocSvc".into(),
                    executable: fixture_bin.to_str().unwrap().to_owned(),
                    args: vec![
                        "hold-until-trigger".into(),
                        info_file.to_str().unwrap().to_owned(),
                        trigger_file.to_str().unwrap().to_owned(),
                        post_quit_file.to_str().unwrap().to_owned(),
                    ],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| Ok(true),
            )
            .await
            .unwrap()
        else {
            panic!("expected Saved");
        };
        let service_id = Uuid::parse_str(&definition.id).unwrap();

        // Use the REAL `devos` binary (`src/main.rs` `--devos-service-shim` entrypoint)!
        let supervisor = ServiceSupervisor::open_with_shim_executable(
            &app_data,
            store.pool().clone(),
            PathBuf::from(env!("CARGO_BIN_EXE_devos")),
        )
        .await;
        assert!(supervisor.is_available());

        // Spawn a direct child in its own process group (`process_group(0)`) exiting 42 alongside
        // the real `devos --devos-git-status-worker` and the real `devos --devos-service-shim`.
        let mut pgrp_child = Command::new(&fixture_bin)
            .arg("exit-42")
            .process_group(0)
            .spawn()
            .unwrap();

        let run = supervisor
            .start_service_with_env(service_id, exec_env)
            .await
            .unwrap();
        assert_eq!(run.state, ServiceRunState::Running);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !info_file.exists() {
            assert!(
                Instant::now() < deadline,
                "service fixture never wrote PIDs"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Verify pre-quit stdout & stderr were captured by DevOS without the shim stealing bytes!
        let run_uuid = Uuid::parse_str(&run.run_id).unwrap();
        let log_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let captured = supervisor
                .get_run_logs(
                    run_uuid,
                    LogQueryCursor::validate(None, None, None).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(captured.status, LogBufferStatus::Available);
            if captured.entries.len() >= 2 {
                let texts: Vec<&str> = captured.entries.iter().map(|e| e.text.as_str()).collect();
                assert!(texts.contains(&"pre-quit-stdout-ready"));
                assert!(texts.contains(&"pre-quit-stderr-ready"));
                break;
            }
            assert!(
                Instant::now() < log_deadline,
                "pre-quit logs did not arrive"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Run the real Git worker (`--devos-git-status-worker`) while the service shim is active.
        let git_worker = Command::new(env!("CARGO_BIN_EXE_devos"))
            .env_clear()
            .env("PATH", "")
            .arg("--devos-git-status-worker")
            .stdin(Stdio::from(File::open(&project_dir).unwrap()))
            .output()
            .unwrap();
        assert!(git_worker.status.success());
        let git_json: Value = serde_json::from_slice(&git_worker.stdout).unwrap();
        assert_eq!(git_json["state"], "available");

        // Verify direct `.process_group(0)` child still delivers exact exit code 42 to its waiter.
        let pgrp_status = pgrp_child.wait().unwrap();
        assert_eq!(pgrp_status.code(), Some(42));

        // Execute Leave running & quit flow and exit the app process cleanly.
        assert_eq!(supervisor.begin_close_check().await, 1);
        supervisor.leave_running_on_exit().await.unwrap();
    });

    std::process::exit(0);
}

#[test]
#[ignore = "invoked as a child subprocess by killing_real_shim_after_exec_retains_pidfd_supervision_and_records_unknown"]
fn subprocess_killed_shim_helper() {
    let mut subreaper: libc::c_int = -1;
    assert_eq!(
        unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut subreaper, 0, 0, 0) },
        0
    );
    assert_eq!(subreaper, 0);

    let app_data = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_APP_DATA").unwrap());
    let project_dir = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_PROJECT").unwrap());
    let bin_dir = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_BIN_DIR").unwrap());
    let fixture_bin = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_FIXTURE_BIN").unwrap());
    let info_file = PathBuf::from(std::env::var_os("DEVOS_SUBPROC_INFO_FILE").unwrap());

    block_on(async {
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, project) = store
            .projects()
            .register(project_dir.clone())
            .await
            .unwrap();
        let project_id: Uuid =
            serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap();

        let exec_env = ExecutionEnv {
            path_os: Some(bin_dir.as_os_str().to_owned()),
            vars: vec![
                (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
                (OsString::from("HOME"), OsString::from("/tmp")),
            ],
        };

        let ServiceMutationResult::Saved { definition, .. } = store
            .services()
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "SigkilledShimSvc".into(),
                    executable: fixture_bin.to_str().unwrap().to_owned(),
                    args: vec![
                        "leader-short-group-child-long".into(),
                        info_file.to_str().unwrap().to_owned(),
                    ],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| Ok(true),
            )
            .await
            .unwrap()
        else {
            panic!("expected Saved");
        };
        let service_id = Uuid::parse_str(&definition.id).unwrap();

        let supervisor = ServiceSupervisor::open_with_shim_executable(
            &app_data,
            store.pool().clone(),
            PathBuf::from(env!("CARGO_BIN_EXE_devos")),
        )
        .await;
        let run = supervisor
            .start_service_with_env(service_id, exec_env)
            .await
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !info_file.exists() {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let nums: Vec<u32> = fs::read_to_string(&info_file)
            .unwrap()
            .split_ascii_whitespace()
            .map(|s| s.parse::<u32>().unwrap())
            .collect();
        let (leader_pid, shim_pid, group_child_pid) = (nums[0], nums[1], nums[2]);

        // Kill the real `devos --devos-service-shim` with SIGKILL while leader + group child run!
        unsafe {
            libc::kill(shim_pid as libc::pid_t, libc::SIGKILL);
        }

        // Wait until leader exits (~160ms) while group child (~550ms) is still running.
        let leader_wait = Instant::now() + Duration::from_secs(2);
        while pid_is_live_non_zombie(leader_pid) {
            assert!(Instant::now() < leader_wait);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(pid_is_live_non_zombie(group_child_pid));

        let mid = supervisor
            .list_runs()
            .await
            .unwrap()
            .runs
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        assert_eq!(mid.state, ServiceRunState::Running);

        // Wait for group child to finish and verify run settles as `Unknown` with no fabricated code/signal.
        let settle_deadline = Instant::now() + Duration::from_secs(3);
        let settled = loop {
            let candidate = supervisor
                .list_runs()
                .await
                .unwrap()
                .runs
                .into_iter()
                .find(|r| r.run_id == run.run_id)
                .unwrap();
            if candidate.state != ServiceRunState::Running {
                break candidate;
            }
            assert!(Instant::now() < settle_deadline);
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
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
fn leave_running_and_quit_subprocess_releases_lock_and_shim_reaps_cleanly() {
    let temp = tempdir().unwrap();
    let app_data = temp.path().join("app-data");
    let project_dir = temp.path().join("project");
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let git_init = Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["init", "-q", "--initial-branch=main"])
        .current_dir(&project_dir)
        .status()
        .unwrap();
    assert!(git_init.success());

    let fixture_bin = compile_rust_bin(&bin_dir, "shim_subprocess_fixture", SERVICE_FIXTURE_SRC);
    let session_mgr_bin =
        compile_rust_bin(&bin_dir, "session_manager_standin", SESSION_MANAGER_SRC);
    let info_file = temp.path().join("running_pids.txt");
    let trigger_file = temp.path().join("exit.trigger");
    let post_quit_file = temp.path().join("post_quit_write.ok");
    let owner_done_file = temp.path().join("owner.done");
    let reaped_log_file = temp.path().join("reaped.log");

    let mut session_child = Command::new(&session_mgr_bin)
        .arg(&owner_done_file)
        .arg(&reaped_log_file)
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "subprocess_leave_running_owner_helper",
            "--nocapture",
        ])
        .env("DEVOS_SUBPROC_APP_DATA", &app_data)
        .env("DEVOS_SUBPROC_PROJECT", &project_dir)
        .env("DEVOS_SUBPROC_BIN_DIR", &bin_dir)
        .env("DEVOS_SUBPROC_FIXTURE_BIN", &fixture_bin)
        .env("DEVOS_SUBPROC_INFO_FILE", &info_file)
        .env("DEVOS_SUBPROC_TRIGGER_FILE", &trigger_file)
        .env("DEVOS_SUBPROC_POST_QUIT_FILE", &post_quit_file)
        .spawn()
        .unwrap();

    // Wait for the DevOS owner subprocess to complete Leave running & quit and exit 0.
    let owner_deadline = Instant::now() + Duration::from_secs(10);
    while !owner_done_file.exists() {
        assert!(
            Instant::now() < owner_deadline,
            "owner subprocess did not exit in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read_to_string(&owner_done_file).unwrap(), "ok");

    let raw_pids = fs::read_to_string(&info_file).unwrap();
    let nums: Vec<u32> = raw_pids
        .split_ascii_whitespace()
        .map(|s| s.parse::<u32>().unwrap())
        .collect();
    assert_eq!(nums.len(), 3);
    let (leader_pid, shim_pid, escaped_pid) = (nums[0], nums[1], nums[2]);

    // 1. After the DevOS owner process exited, the live service, its per-run shim, and its
    //    setsid() descendant must all still be alive and non-zombie.
    assert!(pid_is_live_non_zombie(leader_pid));
    assert!(pid_is_live_non_zombie(shim_pid));
    assert!(pid_is_live_non_zombie(escaped_pid));

    // 2. Verify `/proc/<shim_pid>/fd` holds neither `supervisor.lock` nor SQLite descriptors.
    for entry in fs::read_dir(format!("/proc/{shim_pid}/fd")).unwrap() {
        let entry = entry.unwrap();
        let target = fs::read_link(entry.path())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(
            !target.contains("supervisor.lock") && !target.contains(".sqlite"),
            "live shim retained app descriptor after quit: {target}"
        );
    }

    // 3. A new DevOS supervisor immediately acquires `storage/supervisor.lock` and sees the
    //    `left_running_on_exit` `Unknown` run in storage while the previous service + shim run.
    block_on(async {
        let store2 = SettingsRepository::open(&app_data).await.unwrap();
        let sup2 = ServiceSupervisor::open_with_shim_executable(
            &app_data,
            store2.pool().clone(),
            PathBuf::from(env!("CARGO_BIN_EXE_devos")),
        )
        .await;
        assert!(
            sup2.is_available(),
            "supervisor.lock must be released as soon as the previous app exits"
        );
        let runs = sup2.list_runs().await.unwrap();
        assert_eq!(runs.runs.len(), 1);
        assert_eq!(runs.runs[0].state, ServiceRunState::Unknown);
        assert_eq!(
            runs.runs[0].outcome_reason.as_deref(),
            Some("left_running_on_exit")
        );
        assert_eq!(runs.runs[0].exit_code, None);
        assert_eq!(runs.runs[0].signal, None);
    });

    // 4. Trigger service exit. Its status pipe read end was closed when the owner exited, so the
    //    shim hits `EPIPE` on `status_write`, ignores `SIGPIPE`, reaps both `leader_pid` and
    //    `escaped_pid`, and exits cleanly with exit code 0 (verified by session_manager_standin).
    fs::write(&trigger_file, "stop").unwrap();

    let session_status = session_child.wait().unwrap();
    assert!(session_status.success());
    assert_eq!(
        fs::read_to_string(&post_quit_file).unwrap(),
        "wrote-over-256kib-post-quit"
    );

    assert!(!pid_exists(leader_pid));
    assert!(!pid_exists(escaped_pid));
    assert!(!pid_exists(shim_pid));

    let reaped_log = fs::read_to_string(&reaped_log_file).unwrap();
    assert!(
        reaped_log
            .lines()
            .any(|line| line == format!("{shim_pid}:0")),
        "expected shim {shim_pid} to exit cleanly with code 0 after EPIPE, got:\n{reaped_log}"
    );
    // `leader_pid` and `escaped_pid` must have been reaped by `shim_pid`, NOT leaked to the session manager!
    assert!(!reaped_log.contains(&format!("{leader_pid}:")));
    assert!(!reaped_log.contains(&format!("{escaped_pid}:")));
}

#[test]
fn killing_real_shim_after_exec_retains_pidfd_supervision_and_records_unknown() {
    let temp = tempdir().unwrap();
    let app_data = temp.path().join("app-data");
    let project_dir = temp.path().join("project");
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&project_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let fixture_bin = compile_rust_bin(&bin_dir, "shim_kill_fixture", SERVICE_FIXTURE_SRC);
    let session_mgr_bin = compile_rust_bin(&bin_dir, "session_mgr_kill", SESSION_MANAGER_SRC);
    let info_file = temp.path().join("kill_pids.txt");
    let owner_done_file = temp.path().join("kill_owner.done");
    let reaped_log_file = temp.path().join("kill_reaped.log");

    let status = Command::new(&session_mgr_bin)
        .arg(&owner_done_file)
        .arg(&reaped_log_file)
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "subprocess_killed_shim_helper",
            "--nocapture",
        ])
        .env("DEVOS_SUBPROC_APP_DATA", &app_data)
        .env("DEVOS_SUBPROC_PROJECT", &project_dir)
        .env("DEVOS_SUBPROC_BIN_DIR", &bin_dir)
        .env("DEVOS_SUBPROC_FIXTURE_BIN", &fixture_bin)
        .env("DEVOS_SUBPROC_INFO_FILE", &info_file)
        .status()
        .unwrap();
    assert!(status.success(), "killed shim subprocess helper failed");
}
