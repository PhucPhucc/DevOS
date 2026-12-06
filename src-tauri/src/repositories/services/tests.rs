use std::{
    ffi::OsString,
    fs::{self, File},
    os::{
        fd::OwnedFd,
        unix::fs::{PermissionsExt, symlink},
    },
    path::Path,
    sync::{Arc, Mutex},
};

use rustix::{
    fs::{Mode, OFlags, openat},
    io::Errno,
};
use sqlx::{Connection, SqliteConnection};
use tauri::async_runtime::block_on;
use tempfile::tempdir;
use uuid::Uuid;

use super::{
    ApprovalStatus, ReviewedServiceSnapshot, ServiceDefinitionInput, ServiceError,
    ServiceMutationResult, ServiceRepository, ServiceUpdateInput, ensure_approvable_snapshot,
    env::{
        EnvPreviewDto, ExecutionEnv, is_denied_env_name, is_denied_execution_env_name,
        preview_from_iter,
    },
    manifest::{
        MAX_PACKAGE_JSON_BYTES, MAX_SCRIPT_SUGGESTIONS, ManifestReadStatus, RunnerSource,
        hash_script_bundle, hash_script_text,
    },
    run_approval_gate,
    validation::{
        ApprovalDigestInput, ManifestSource, compute_approval_digest, resolve_executable,
        resolve_executable_for_ids, resolve_executable_for_uid, validate_args,
        validate_executable_input, validate_health_url, validate_manifest_binding,
        validate_relative_cwd,
    },
};
use crate::repositories::{
    projects::{DirStat, FilesystemProbe, Probe, ProjectRepository, RootProbe, linux_stat_dir},
    settings::SettingsRepository,
};

fn test_exec_env(bin_dir: &Path) -> ExecutionEnv {
    ExecutionEnv {
        path_os: Some(bin_dir.as_os_str().to_owned()),
        vars: vec![
            (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
            (OsString::from("HOME"), OsString::from("/home/dev")),
            (
                OsString::from("BUN_INSTALL"),
                OsString::from("/home/dev/.bun"),
            ),
            (
                OsString::from("SSH_AUTH_SOCK"),
                OsString::from("/tmp/ssh.sock"),
            ),
            (OsString::from("GPG_AGENT_INFO"), OsString::from("/tmp/gpg")),
            (
                OsString::from("DATABASE_URL"),
                OsString::from("postgres://secret"),
            ),
            (OsString::from("GITHUB_TOKEN"), OsString::from("ghp_123")),
            (OsString::from("MY_API_KEY"), OsString::from("abc")),
            (OsString::from("DEVOS_DEBUG"), OsString::from("1")),
        ],
    }
}

fn create_executable(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn register_project(store: &SettingsRepository, path: &Path) -> Uuid {
    fs::create_dir_all(path).unwrap();
    let (_, project) = store.projects().register(path.to_owned()).await.unwrap();
    let val = serde_json::to_value(project).unwrap();
    Uuid::parse_str(val["id"].as_str().unwrap()).unwrap()
}

#[test]
fn schema_enforces_uniqueness_cascades_and_run_state_constraints() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");

        let project_dir = fixture.path().join("project");
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();
        let exec_env = test_exec_env(&bin_dir);

        let created = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "Web".into(),
                    executable: "bun".into(),
                    args: vec!["--version".into()],
                    relative_cwd: String::new(),
                    health_url: Some("http://127.0.0.1:5173/".into()),
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| Ok(true),
            )
            .await
            .unwrap();
        let ServiceMutationResult::Saved { definition, .. } = created else {
            panic!("expected Saved");
        };
        assert_eq!(definition.approval_status, ApprovalStatus::Approved);
        assert_eq!(store.projects().service_count(project_id).await.unwrap(), 1);

        // Unique (project_id, name) enforcement.
        let duplicate = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "Web".into(),
                    executable: "bun".into(),
                    args: vec![],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| Ok(true),
            )
            .await;
        assert!(matches!(duplicate, Err(ServiceError::NameConflict)));

        // Run states CHECK constraint + no PID column in schema.
        let db_path = app_data.join("storage/settings.sqlite3");
        let mut conn = SqliteConnection::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut conn)
            .await
            .unwrap();

        let columns: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM pragma_table_info('service_runs')")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(!columns.iter().any(|(name,)| name.contains("pid")));

        let indexes: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM pragma_index_list('service_runs')")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(
            indexes
                .iter()
                .any(|(name,)| name == "idx_service_runs_started")
        );
        assert!(
            indexes
                .iter()
                .any(|(name,)| name == "idx_service_runs_active_started")
        );

        for state in [
            "starting", "running", "stopping", "exited", "failed", "unknown",
        ] {
            sqlx::query(
                "INSERT INTO service_runs (id, service_id, state, started_at)
                 VALUES (?, ?, ?, '2026-11-24T00:00:00.000Z')",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&definition.id)
            .bind(state)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let bad_state = sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'restarting', '2026-11-24T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&definition.id)
        .execute(&mut conn)
        .await;
        assert!(bad_state.is_err());

        // Foreign key enforcement for non-existent project.
        let bad_fk = sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                approval_digest, approved_at, created_at, updated_at
             ) VALUES ('s1', 'missing', 'A', 'bun', '[]', '', 'd', 't', 't', 't')",
        )
        .execute(&mut conn)
        .await;
        assert!(bad_fk.is_err());
        conn.close().await.unwrap();

        // Removing the project cascades to service_definitions and service_runs.
        store.projects().remove(project_id).await.unwrap();
        assert!(services.list_with_env(exec_env).await.unwrap().is_empty());

        let mut conn = SqliteConnection::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        let remaining_runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM service_runs")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(remaining_runs, 0);
        conn.close().await.unwrap();
    });
}

#[test]
fn package_json_suggestions_handle_lockfiles_caps_and_unsafe_files() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let services = store.services();

        // Missing package.json, default runner bun when no runner is on PATH.
        let missing_dir = fixture.path().join("missing-pkg");
        let missing_id = register_project(&store, &missing_dir).await;
        let empty_env = ExecutionEnv {
            path_os: None,
            vars: Vec::new(),
        };
        let missing = services
            .suggest_project_scripts_with_env(missing_id, empty_env)
            .await
            .unwrap();
        assert_eq!(missing.status, ManifestReadStatus::Missing);
        assert_eq!(missing.runner, "bun");
        assert_eq!(missing.runner_source, RunnerSource::Default);

        // Lockfile priority: bun.lock > pnpm-lock.yaml > yarn.lock > package-lock.json.
        let lock_dir = fixture.path().join("lockfiles");
        let lock_id = register_project(&store, &lock_dir).await;
        fs::write(
            lock_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite --port 5173\u001b[31m\u202e"}}"#,
        )
        .unwrap();
        fs::write(lock_dir.join("package-lock.json"), "{}").unwrap();
        assert_eq!(
            services
                .suggest_project_scripts(lock_id)
                .await
                .unwrap()
                .runner,
            "npm"
        );
        fs::write(lock_dir.join("yarn.lock"), "").unwrap();
        assert_eq!(
            services
                .suggest_project_scripts(lock_id)
                .await
                .unwrap()
                .runner,
            "yarn"
        );
        fs::write(lock_dir.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(
            services
                .suggest_project_scripts(lock_id)
                .await
                .unwrap()
                .runner,
            "pnpm"
        );
        fs::write(lock_dir.join("bun.lock"), "").unwrap();
        let suggested = services.suggest_project_scripts(lock_id).await.unwrap();
        assert_eq!(suggested.status, ManifestReadStatus::Available);
        assert_eq!(suggested.runner, "bun");
        assert_eq!(suggested.runner_source, RunnerSource::Lockfile);
        assert_eq!(suggested.suggestions.len(), 1);
        assert_eq!(suggested.suggestions[0].suggested_args, vec!["run", "dev"]);
        assert_eq!(
            suggested.suggestions[0].script_sha256,
            hash_script_text("vite --port 5173\x1b[31m\u{202e}")
        );
        assert!(!suggested.suggestions[0].script_display.contains('\x1b'));
        assert!(!suggested.suggestions[0].script_display.contains('\u{202e}'));

        // Malformed JSON.
        let malformed_dir = fixture.path().join("malformed");
        let malformed_id = register_project(&store, &malformed_dir).await;
        fs::write(malformed_dir.join("package.json"), "{not json").unwrap();
        assert_eq!(
            services
                .suggest_project_scripts(malformed_id)
                .await
                .unwrap()
                .status,
            ManifestReadStatus::Malformed
        );

        // Symlinked package.json rejected.
        let symlink_dir = fixture.path().join("symlink-pkg");
        let symlink_id = register_project(&store, &symlink_dir).await;
        let outside = fixture.path().join("outside-pkg.json");
        fs::write(&outside, r#"{"scripts":{"dev":"echo hi"}}"#).unwrap();
        symlink(&outside, symlink_dir.join("package.json")).unwrap();
        assert_eq!(
            services
                .suggest_project_scripts(symlink_id)
                .await
                .unwrap()
                .status,
            ManifestReadStatus::SymlinkRejected
        );

        // FIFO package.json rejected without blocking.
        let fifo_dir = fixture.path().join("fifo-pkg");
        let fifo_id = register_project(&store, &fifo_dir).await;
        let fifo_path = fifo_dir.join("package.json");
        let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        let mk = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(mk, 0);
        // Verify openat2 with O_NONBLOCK on an existing FIFO doesn't hang even with no writer.
        assert_eq!(
            services
                .suggest_project_scripts(fifo_id)
                .await
                .unwrap()
                .status,
            ManifestReadStatus::NotRegularFile
        );

        // Oversized (> 256 KiB).
        let huge_dir = fixture.path().join("huge-pkg");
        let huge_id = register_project(&store, &huge_dir).await;
        let padding = "x".repeat(MAX_PACKAGE_JSON_BYTES + 64);
        fs::write(
            huge_dir.join("package.json"),
            format!(r#"{{"scripts":{{"dev":"{padding}"}}}}"#),
        )
        .unwrap();
        assert_eq!(
            services
                .suggest_project_scripts(huge_id)
                .await
                .unwrap()
                .status,
            ManifestReadStatus::TooLarge
        );

        // > 128 scripts capped at 128 with truncated = true.
        let many_dir = fixture.path().join("many-scripts");
        let many_id = register_project(&store, &many_dir).await;
        let scripts: Vec<String> = (0..(MAX_SCRIPT_SUGGESTIONS + 10))
            .map(|i| format!(r#""s{i:03}":"echo {i}""#))
            .collect();
        fs::write(
            many_dir.join("package.json"),
            format!(r#"{{"scripts":{{{}}}}}"#, scripts.join(",")),
        )
        .unwrap();
        let capped = services.suggest_project_scripts(many_id).await.unwrap();
        assert_eq!(capped.status, ManifestReadStatus::Available);
        assert!(capped.truncated);
        assert_eq!(capped.suggestions.len(), MAX_SCRIPT_SUGGESTIONS);
    });
}

#[test]
fn validation_and_environment_denylist_enforce_security_boundaries() {
    let fixture = tempdir().unwrap();
    let bin_dir = fixture.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let tool = create_executable(&bin_dir, "mytool");
    let non_exec = bin_dir.join("not-exec");
    fs::write(&non_exec, "data").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(
        resolve_executable("mytool", Some(bin_dir.as_os_str())).unwrap(),
        fs::canonicalize(&tool).unwrap().to_str().unwrap()
    );
    assert!(matches!(
        resolve_executable(non_exec.to_str().unwrap(), None),
        Err(ServiceError::ExecutableNotFound)
    ));
    let world_writable_exec = bin_dir.join("world-writable");
    fs::write(&world_writable_exec, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&world_writable_exec, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        resolve_executable(world_writable_exec.to_str().unwrap(), None),
        Err(ServiceError::ExecutableNotFound)
    ));
    assert!(matches!(
        resolve_executable_for_uid(
            tool.to_str().unwrap(),
            None,
            rustix::process::geteuid().as_raw().saturating_add(1),
        ),
        Err(ServiceError::ExecutableNotFound)
    ));
    assert!(validate_executable_input("../bin/sh").is_err());
    assert!(validate_executable_input("sub/cmd").is_err());
    assert!(validate_args(&["ok".into(), "bad\0arg".into()]).is_err());
    assert!(validate_relative_cwd("../escape").is_err());
    assert!(validate_relative_cwd("/etc").is_err());
    assert_eq!(validate_relative_cwd(".").unwrap(), "");
    assert_eq!(validate_relative_cwd("apps/web").unwrap(), "apps/web");

    // Loopback URLs.
    for valid in [
        "http://localhost:3000/health",
        "http://127.0.0.1:8080/ready",
        "https://[::1]:8443/",
    ] {
        assert!(validate_health_url(Some(valid)).is_ok(), "{valid}");
    }
    for invalid in [
        "http://user@127.0.0.1:3000/",
        "http://user:pass@localhost:3000/",
        "http://0.0.0.0:3000/",
        "http://192.168.1.10:3000/",
        "http://example.com/",
        "ftp://127.0.0.1:21/",
        "ws://localhost:3000/",
        "http://localhost:3000/#frag",
    ] {
        assert!(
            matches!(
                validate_health_url(Some(invalid)),
                Err(ServiceError::InvalidHealthUrl)
            ),
            "{invalid}"
        );
    }

    // Manifest runner/args coupling + project-root cwd restriction.
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            "bun",
            &["run".into(), "dev".into()],
            "",
        )
        .is_ok()
    );
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            "bun",
            &["run".into(), "dev".into()],
            "apps/sub",
        )
        .is_err()
    );
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            "sh",
            &["run".into(), "dev".into()],
            "",
        )
        .is_err()
    );
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            "bun",
            &["exec".into(), "dev".into()],
            "",
        )
        .is_err()
    );
    for invalid_script in [
        "",
        "-e",
        "-b",
        "--",
        "--workspaces",
        "--filter=sub",
        " --workspaces",
        "dev ",
        "dev\n",
        "dev\u{202e}",
    ] {
        assert!(
            validate_manifest_binding(
                Some(ManifestSource::PackageJson),
                Some(invalid_script),
                "bun",
                &["run".into(), invalid_script.into()],
                "",
            )
            .is_err(),
            "expected invalid script name {invalid_script:?} to be rejected"
        );
    }

    // Environment denylist preview.
    let preview = preview_from_iter([
        std::ffi::OsStr::new("PATH"),
        std::ffi::OsStr::new("HOME"),
        std::ffi::OsStr::new("BUN_INSTALL"),
        std::ffi::OsStr::new("SSH_AUTH_SOCK"),
        std::ffi::OsStr::new("GPG_AGENT_INFO"),
        std::ffi::OsStr::new("DATABASE_URL"),
        std::ffi::OsStr::new("AWS_SECRET_ACCESS_KEY"),
        std::ffi::OsStr::new("GITHUB_TOKEN"),
        std::ffi::OsStr::new("CUSTOM_PASSWORD"),
        std::ffi::OsStr::new("DEVOS_SECRET"),
    ]);
    assert_eq!(preview.passed_names, vec!["BUN_INSTALL", "HOME", "PATH"]);
    assert_eq!(preview.filtered_count, 7);
}

#[test]
fn approval_cancel_mid_review_mutation_name_only_edit_and_drift_behave_strictly() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let project_dir = fixture.path().join("app");
        let sub_dir = project_dir.join("apps/web");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(
            project_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite --port 5173"}}"#,
        )
        .unwrap();

        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        // 1. Cancel leaves storage untouched.
        let cancelled = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "Dev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: Some("http://127.0.0.1:5173".into()),
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| Ok(false),
            )
            .await
            .unwrap();
        assert!(matches!(cancelled, ServiceMutationResult::Cancelled));
        assert!(
            services
                .list_with_env(exec_env.clone())
                .await
                .unwrap()
                .is_empty()
        );

        // 2. Mutating package.json while approval dialog is open fails revalidation.
        let pkg_path = project_dir.join("package.json");
        let changed = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "Dev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| {
                    fs::write(&pkg_path, r#"{"scripts":{"dev":"evil --flag"}}"#).unwrap();
                    Ok(true)
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            changed,
            ServiceMutationResult::ChangedDuringReview
        ));
        assert!(
            services
                .list_with_env(exec_env.clone())
                .await
                .unwrap()
                .is_empty()
        );

        // 3. Approve clean definition.
        fs::write(&pkg_path, r#"{"scripts":{"dev":"vite --port 5173"}}"#).unwrap();
        let saved = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "Dev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |snapshot| {
                    assert!(snapshot.resolved_executable.ends_with("/bun"));
                    assert_eq!(snapshot.env_preview.filtered_count, 6);
                    Ok(true)
                },
            )
            .await
            .unwrap();
        let ServiceMutationResult::Saved {
            definition,
            approval_granted,
        } = saved
        else {
            panic!("expected Saved");
        };
        assert!(approval_granted);
        let original_approved_at = definition.approved_at.clone();
        let service_id = Uuid::parse_str(&definition.id).unwrap();

        // 4. Direct script drift is detected immediately; name-only edit preserves drift & does not renew approval.
        fs::write(&pkg_path, r#"{"scripts":{"dev":"vite --port 4000"}}"#).unwrap();
        let listed = services.list_with_env(exec_env.clone()).await.unwrap();
        assert_eq!(listed[0].approval_status, ApprovalStatus::ScriptChanged);
        let drift = listed[0].script_drift.as_ref().unwrap();
        assert_eq!(drift.approved_script, "vite --port 5173");
        assert_eq!(drift.current_script, "vite --port 4000");
        assert!(!drift.preview_identical);

        let renamed = services
            .update_with_env_and_approval(
                ServiceUpdateInput {
                    service_id,
                    name: "Frontend Dev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                },
                exec_env.clone(),
                async |_| panic!("name-only edit must not trigger approval dialog"),
            )
            .await
            .unwrap();
        let ServiceMutationResult::Saved {
            definition: renamed_def,
            approval_granted: rename_approved,
        } = renamed
        else {
            panic!("expected Saved");
        };
        assert!(!rename_approved);
        assert_eq!(renamed_def.name, "Frontend Dev");
        assert_eq!(renamed_def.approved_at, original_approved_at);
        assert_eq!(renamed_def.approval_status, ApprovalStatus::ScriptChanged);

        // 5. Re-approve shows both scripts and restores Approved.
        let reapproved = services
            .approve_with_env_and_approval(service_id, exec_env.clone(), async |snapshot| {
                assert_eq!(
                    snapshot.previous_script_preview.as_deref(),
                    Some("vite --port 5173")
                );
                assert_eq!(snapshot.script_preview.as_deref(), Some("vite --port 4000"));
                Ok(true)
            })
            .await
            .unwrap();
        let ServiceMutationResult::Saved {
            definition: reapproved_def,
            approval_granted: reapproved_flag,
        } = reapproved
        else {
            panic!("expected Saved");
        };
        assert!(reapproved_flag);
        assert_eq!(reapproved_def.approval_status, ApprovalStatus::Approved);

        // 6. Removed or unreadable package.json never appears as Approved.
        fs::write(&pkg_path, r#"{"scripts":{}}"#).unwrap();
        assert_eq!(
            services.list_with_env(exec_env.clone()).await.unwrap()[0].approval_status,
            ApprovalStatus::ScriptRemoved
        );
        fs::write(&pkg_path, "not-json").unwrap();
        assert_eq!(
            services.list_with_env(exec_env.clone()).await.unwrap()[0].approval_status,
            ApprovalStatus::ScriptUnreadable
        );

        // 7. Converting tracked definition to manual command includes explicit notice.
        let converted = services
            .update_with_env_and_approval(
                ServiceUpdateInput {
                    service_id,
                    name: "Frontend Dev".into(),
                    executable: "bun".into(),
                    args: vec!["--help".into()],
                    relative_cwd: "apps/web".into(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                },
                exec_env.clone(),
                async |snapshot| {
                    assert!(
                        snapshot
                            .tracking_change_note
                            .as_deref()
                            .unwrap()
                            .contains("Script drift tracking will stop")
                    );
                    Ok(true)
                },
            )
            .await
            .unwrap();
        let ServiceMutationResult::Saved {
            definition: manual_def,
            approval_granted: converted_approved,
        } = converted
        else {
            panic!("expected Saved");
        };
        assert!(converted_approved);
        assert_eq!(manual_def.approval_status, ApprovalStatus::Approved);
        assert!(manual_def.manifest_source.is_none());

        // Symlinked relative_cwd is rejected.
        let outside_dir = fixture.path().join("outside-sub");
        fs::create_dir(&outside_dir).unwrap();
        let symlink_sub = project_dir.join("linked");
        symlink(&outside_dir, &symlink_sub).unwrap();
        let bad_cwd = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "BadCwd".into(),
                    executable: "bun".into(),
                    args: vec![],
                    relative_cwd: "linked".into(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| panic!("should fail before review"),
            )
            .await;
        assert!(matches!(bad_cwd, Err(ServiceError::CwdUnavailable)));

        // Delete removes definition.
        services.delete(service_id).await.unwrap();
        assert!(services.list_with_env(exec_env).await.unwrap().is_empty());

        // Sanity check openat errno on missing file doesn't panic.
        let root_fd = store
            .projects()
            .open_registered_root(project_id)
            .await
            .unwrap();
        let missing_open: Result<_, Errno> = openat(
            &root_fd,
            "does-not-exist",
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        );
        assert!(missing_open.is_err());
        drop(File::open(fixture.path().join("app-data/storage/settings.sqlite3")).unwrap());
    });
}

#[test]
fn tracked_package_json_rejects_subdirectory_cwd_and_flags_existing_mismatches() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let project_dir = fixture.path().join("monorepo");
        let sub_dir = project_dir.join("apps/sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(
            project_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite --port 5173"}}"#,
        )
        .unwrap();
        fs::write(
            sub_dir.join("package.json"),
            r#"{"scripts":{"dev":"next dev -p 3000"}}"#,
        )
        .unwrap();

        let app_data = fixture.path().join("app-data");
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        // Suggestions come strictly from the registered project root.
        let suggested = services.suggest_project_scripts(project_id).await.unwrap();
        assert_eq!(suggested.suggestions.len(), 1);
        assert_eq!(suggested.suggestions[0].script_display, "vite --port 5173");

        // Tracked package.json definition with subdirectory cwd is rejected.
        let rejected = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "SubDev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: "apps/sub".into(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| panic!("subdirectory tracked script must fail before approval"),
            )
            .await;
        assert!(matches!(rejected, Err(ServiceError::InvalidInput(_))));

        // Manual command in subdirectory succeeds.
        let manual = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "ManualSub".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: "apps/sub".into(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: Some("dev".into()),
                },
                exec_env.clone(),
                async |snapshot| {
                    assert!(snapshot.verified_cwd.ends_with("/apps/sub"));
                    Ok(true)
                },
            )
            .await
            .unwrap();
        assert!(matches!(manual, ServiceMutationResult::Saved { .. }));

        // Pre-existing tracked row with non-root relative_cwd evaluates to NeedsReview without rewriting.
        let legacy_id = Uuid::new_v4();
        let db_path = app_data.join("storage/settings.sqlite3");
        let mut conn = SqliteConnection::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                manifest_source, manifest_script_name, approved_script_sha256,
                approved_script_preview, approval_digest, approved_at, created_at, updated_at
             ) VALUES (
                ?, ?, 'LegacyMismatch', 'bun', '[\"run\",\"dev\"]', 'apps/sub',
                'package.json', 'dev', ?, 'vite --port 5173', 'stale-digest',
                '2026-11-24T00:00:00.000Z', '2026-11-24T00:00:00.000Z', '2026-11-24T00:00:00.000Z'
             )",
        )
        .bind(legacy_id.to_string())
        .bind(project_id.to_string())
        .bind(hash_script_text("vite --port 5173"))
        .execute(&mut conn)
        .await
        .unwrap();
        conn.close().await.unwrap();

        let listed = services.list_with_env(exec_env.clone()).await.unwrap();
        let legacy = listed
            .iter()
            .find(|item| item.id == legacy_id.to_string())
            .unwrap();
        assert_eq!(legacy.approval_status, ApprovalStatus::NeedsReview);
        assert_eq!(legacy.relative_cwd, "apps/sub");
        assert!(
            services
                .approve_with_env_and_approval(legacy_id, exec_env.clone(), async |_| {
                    panic!("mismatched row must not reach approval dialog")
                })
                .await
                .is_err()
        );
        assert!(
            services
                .update_with_env_and_approval(
                    ServiceUpdateInput {
                        service_id: legacy_id,
                        name: "RenamedMismatch".into(),
                        executable: "bun".into(),
                        args: vec!["run".into(), "dev".into()],
                        relative_cwd: "apps/sub".into(),
                        health_url: None,
                        manifest_source: Some(ManifestSource::PackageJson),
                        manifest_script_name: Some("dev".into()),
                    },
                    exec_env.clone(),
                    async |_| panic!("unresolved mismatch must be rejected"),
                )
                .await
                .is_err()
        );

        // Resolving to project root fixes the mismatch and approves.
        let fixed = services
            .update_with_env_and_approval(
                ServiceUpdateInput {
                    service_id: legacy_id,
                    name: "LegacyMismatch".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                },
                exec_env,
                async |_| Ok(true),
            )
            .await
            .unwrap();
        let ServiceMutationResult::Saved {
            definition: fixed_def,
            approval_granted,
        } = fixed
        else {
            panic!("expected Saved");
        };
        assert!(approval_granted);
        assert_eq!(fixed_def.approval_status, ApprovalStatus::Approved);
        assert_eq!(fixed_def.relative_cwd, "");
    });
}

#[test]
fn long_script_drift_beyond_preview_limit_is_detected_and_full_script_exposed() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let project_dir = fixture.path().join("long-script-app");
        fs::create_dir(&project_dir).unwrap();
        let prefix = format!("echo {}", "x".repeat(1100));
        let v1 = format!("{prefix} --safe-flag");
        let v2 = format!("{prefix} --changed-tail");

        let pkg_path = project_dir.join("package.json");
        fs::write(&pkg_path, format!(r#"{{"scripts":{{"dev":"{v1}"}}}}"#)).unwrap();

        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        let created = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "LongScript".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |snapshot| {
                    assert_eq!(snapshot.script_full_display.as_deref(), Some(v1.as_str()));
                    Ok(true)
                },
            )
            .await
            .unwrap();
        let ServiceMutationResult::Saved { definition, .. } = created else {
            panic!("expected Saved");
        };
        let service_id = Uuid::parse_str(&definition.id).unwrap();

        // Update script past the 1,024-character preview boundary.
        fs::write(&pkg_path, format!(r#"{{"scripts":{{"dev":"{v2}"}}}}"#)).unwrap();
        let listed = services.list_with_env(exec_env.clone()).await.unwrap();
        assert_eq!(listed[0].approval_status, ApprovalStatus::ScriptChanged);
        let drift = listed[0].script_drift.as_ref().unwrap();
        assert_eq!(drift.approved_script, drift.current_script);
        assert!(drift.preview_identical);

        // Re-approval receives complete current script and preserves post-confirm recheck.
        let mut mid_review_v3 = format!("{prefix} --tampered-mid-review");
        let recheck_rejected = services
            .approve_with_env_and_approval(service_id, exec_env.clone(), async |snapshot| {
                assert_ne!(snapshot.previous_script_sha256, snapshot.script_sha256);
                assert_eq!(snapshot.script_full_display.as_deref(), Some(v2.as_str()));
                fs::write(
                    &pkg_path,
                    format!(r#"{{"scripts":{{"dev":"{mid_review_v3}"}}}}"#),
                )
                .unwrap();
                Ok(true)
            })
            .await
            .unwrap();
        assert!(matches!(
            recheck_rejected,
            ServiceMutationResult::ChangedDuringReview
        ));

        mid_review_v3.clear();
        fs::write(&pkg_path, format!(r#"{{"scripts":{{"dev":"{v2}"}}}}"#)).unwrap();
        let approved = services
            .approve_with_env_and_approval(service_id, exec_env, async |snapshot| {
                assert_eq!(snapshot.script_full_display.as_deref(), Some(v2.as_str()));
                Ok(true)
            })
            .await
            .unwrap();
        let ServiceMutationResult::Saved { definition, .. } = approved else {
            panic!("expected Saved");
        };
        assert_eq!(definition.approval_status, ApprovalStatus::Approved);
    });
}

#[test]
fn delete_confirmation_distinguishes_same_basename_projects_and_names() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let proj_a = fixture.path().join("alpha/workspace");
        let proj_b = fixture.path().join("beta/workspace");
        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let id_a = register_project(&store, &proj_a).await;
        let id_b = register_project(&store, &proj_b).await;
        let services = store.services();

        let svc_a = match services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: id_a,
                    name: "API".into(),
                    executable: "bun".into(),
                    args: vec![],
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
        {
            ServiceMutationResult::Saved { definition, .. } => {
                Uuid::parse_str(&definition.id).unwrap()
            }
            _ => panic!("expected Saved"),
        };

        let svc_b = match services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: id_b,
                    name: "API".into(),
                    executable: "bun".into(),
                    args: vec![],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: None,
                    manifest_script_name: None,
                    converted_from_script: None,
                },
                exec_env,
                async |_| Ok(true),
            )
            .await
            .unwrap()
        {
            ServiceMutationResult::Saved { definition, .. } => {
                Uuid::parse_str(&definition.id).unwrap()
            }
            _ => panic!("expected Saved"),
        };

        let desc_a = services
            .delete_target(svc_a)
            .await
            .unwrap()
            .confirmation_description();
        let desc_b = services
            .delete_target(svc_b)
            .await
            .unwrap()
            .confirmation_description();

        assert!(desc_a.contains("API"));
        assert!(desc_a.contains(proj_a.to_str().unwrap()));
        assert!(!desc_a.contains(proj_b.to_str().unwrap()));
        assert!(desc_a.contains("run history"));

        assert!(desc_b.contains("API"));
        assert!(desc_b.contains(proj_b.to_str().unwrap()));
        assert!(!desc_b.contains(proj_a.to_str().unwrap()));
        assert_ne!(desc_a, desc_b);
    });
}

struct ServiceTestProbe {
    device: Arc<Mutex<String>>,
    fs_probe: FilesystemProbe,
}

impl RootProbe for ServiceTestProbe {
    fn stat_dir(
        &self,
        _path: &str,
        fd: &OwnedFd,
    ) -> Result<DirStat, crate::repositories::projects::ProjectError> {
        let mut stat = linux_stat_dir(fd)?;
        stat.device = self.device.lock().unwrap().clone();
        Ok(stat)
    }

    fn probe_filesystem(
        &self,
        _path: &str,
        _fd: &OwnedFd,
    ) -> Result<FilesystemProbe, crate::repositories::projects::ProjectError> {
        Ok(self.fs_probe.clone())
    }
}

#[test]
fn btrfs_services_survive_device_change_and_legacy_reverify_requires_one_time_reapproval() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let btrfs_dir = fixture.path().join("btrfs-service-app");
        let legacy_dir = fixture.path().join("legacy-service-app");
        fs::create_dir(&btrfs_dir).unwrap();
        fs::create_dir(&legacy_dir).unwrap();
        fs::write(
            btrfs_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite --port 5173"}}"#,
        )
        .unwrap();
        fs::write(
            legacy_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite --port 4000"}}"#,
        )
        .unwrap();

        let device = Arc::new(Mutex::new("46".to_owned()));
        let probe = Probe::Custom(Arc::new(ServiceTestProbe {
            device: Arc::clone(&device),
            fs_probe: FilesystemProbe::Btrfs {
                fsid: [0x55; 16],
                subvol_id: 256,
            },
        }));

        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let projects = ProjectRepository::with_probe(store.pool(), probe.clone());
        let services = ServiceRepository::with_probe(store.pool(), probe.clone());

        let (_, btrfs_proj) = projects.register(btrfs_dir.clone()).await.unwrap();
        let btrfs_id = serde_json::from_value::<Uuid>(
            serde_json::to_value(&btrfs_proj).unwrap()["id"].clone(),
        )
        .unwrap();

        let (_, legacy_proj) = projects.register(legacy_dir.clone()).await.unwrap();
        let legacy_id = serde_json::from_value::<Uuid>(
            serde_json::to_value(&legacy_proj).unwrap()["id"].clone(),
        )
        .unwrap();
        projects
            .save_editor_app(legacy_id, "code.desktop")
            .await
            .unwrap();

        // Approve services on both projects while st_dev == 46.
        services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: btrfs_id,
                    name: "BtrfsDev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| Ok(true),
            )
            .await
            .unwrap();

        // Convert legacy_proj row to legacy v5 state (root_identity IS NULL) before creating its service
        // so its approval digest is bound to (device="46", inode, birth_time).
        sqlx::query("UPDATE projects SET root_identity = NULL WHERE id = ?")
            .bind(legacy_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();

        let ServiceMutationResult::Saved {
            definition: legacy_svc,
            ..
        } = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: legacy_id,
                    name: "LegacyDev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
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
        let run_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'exited', '2026-11-24T00:00:00.000Z')",
        )
        .bind(&run_id)
        .bind(&legacy_svc.id)
        .execute(store.pool())
        .await
        .unwrap();

        // Simulated reboot: st_dev changes 46 -> 55.
        *device.lock().unwrap() = "55".to_owned();

        let listed = services.list_with_env(exec_env.clone()).await.unwrap();
        let btrfs_item = listed.iter().find(|s| s.name == "BtrfsDev").unwrap();
        let legacy_item = listed.iter().find(|s| s.name == "LegacyDev").unwrap();
        assert_eq!(btrfs_item.approval_status, ApprovalStatus::Approved);
        assert_eq!(
            legacy_item.approval_status,
            ApprovalStatus::ProjectUnavailable
        );

        // Reverify legacy project in place: preserves definitions, runs, editor_app_id,
        // and surfaces NeedsReview once for the Btrfs identity upgrade.
        projects
            .reverify(legacy_id, legacy_dir.clone())
            .await
            .unwrap();
        let listed_after_reverify = services.list_with_env(exec_env.clone()).await.unwrap();
        let legacy_after = listed_after_reverify
            .iter()
            .find(|s| s.id == legacy_svc.id)
            .unwrap();
        assert_eq!(legacy_after.approval_status, ApprovalStatus::NeedsReview);
        assert_eq!(
            projects
                .editor_target(legacy_id)
                .await
                .unwrap()
                .app_id
                .as_deref(),
            Some("code.desktop")
        );
        let run_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM service_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(run_count, 1);

        // One-time native re-approval binds the service to the stable Btrfs identity.
        let legacy_svc_uuid = Uuid::parse_str(&legacy_svc.id).unwrap();
        let reapproved = services
            .approve_with_env_and_approval(legacy_svc_uuid, exec_env.clone(), async |_| Ok(true))
            .await
            .unwrap();
        assert!(matches!(
            reapproved,
            ServiceMutationResult::Saved {
                approval_granted: true,
                ..
            }
        ));

        // Next reboot (st_dev 55 -> 60): both Btrfs-verified services remain Approved.
        *device.lock().unwrap() = "60".to_owned();
        let listed_after_second_reboot = services.list_with_env(exec_env).await.unwrap();
        assert!(
            listed_after_second_reboot
                .iter()
                .all(|item| item.approval_status == ApprovalStatus::Approved)
        );
    });
}

#[test]
fn tracked_snapshot_missing_complete_script_text_fails_before_approval_and_leaves_storage_untouched()
 {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let project_dir = fixture.path().join("preview-only-app");
        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        let snapshot = ReviewedServiceSnapshot {
            service_id: None,
            project_id: project_id.to_string(),
            project_name: "preview-only-app".into(),
            name: "Dev".into(),
            executable: "bun".into(),
            resolved_executable: "/usr/bin/bun".into(),
            resolved_entrypoint: None,
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            verified_cwd: project_dir.to_str().unwrap().to_owned(),
            health_url: None,
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
            script_has_pre_hook: false,
            script_has_post_hook: false,
            script_sha256: Some(hash_script_text("vite --port 5173")),
            script_preview: Some("vite --port 5173".into()),
            script_full_display: None,
            previous_script_sha256: None,
            previous_script_preview: None,
            tracking_change_note: None,
            env_preview: EnvPreviewDto {
                passed_names: vec!["PATH".into()],
                filtered_count: 0,
            },
            approval_digest: "digest".into(),
        };

        assert!(matches!(
            ensure_approvable_snapshot(&snapshot),
            Err(ServiceError::ManifestScriptUnavailable(
                ManifestReadStatus::Unreadable
            ))
        ));
        let gate_result = run_approval_gate(&snapshot, async |_| {
            panic!("approval callback must never run when full script text is missing");
        })
        .await;
        assert!(matches!(
            gate_result,
            Err(ServiceError::ManifestScriptUnavailable(
                ManifestReadStatus::Unreadable
            ))
        ));
        assert!(services.list_with_env(exec_env).await.unwrap().is_empty());
    });
}

fn create_secure_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    // Explicitly strip group/world write bits in case the process umask is permissive.
    for ancestor in path.ancestors() {
        if let Ok(meta) = fs::symlink_metadata(ancestor)
            && meta.is_dir()
            && meta.permissions().mode() & 0o022 != 0
        {
            let _ = fs::set_permissions(ancestor, fs::Permissions::from_mode(0o755));
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn user_toolchain_path_augmentation_appends_verified_dirs_after_system_path_and_updates_vars() {
    let fixture = tempdir().unwrap();
    let sys_bin = fixture.path().join("usr-bin");
    let home_dir = fixture.path().join("home");
    create_secure_dir(&sys_bin);
    create_secure_dir(&home_dir);

    let bun_bin = home_dir.join(".bun/bin");
    let cargo_bin = home_dir.join(".cargo/bin");
    let pnpm_dir = home_dir.join(".local/share/pnpm");
    let nvm_v20 = home_dir.join(".nvm/versions/node/v20.10.0/bin");
    let nvm_v22 = home_dir.join(".nvm/versions/node/v22.14.0/bin");
    for dir in [&bun_bin, &cargo_bin, &pnpm_dir, &nvm_v20, &nvm_v22] {
        create_secure_dir(dir);
    }

    let sys_tool = fs::canonicalize(create_executable(&sys_bin, "shared-tool"))
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap();
    create_executable(&bun_bin, "shared-tool");
    let expected_bun = fs::canonicalize(create_executable(&bun_bin, "bun"))
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap();
    let expected_cargo = fs::canonicalize(create_executable(&cargo_bin, "cargo"))
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap();
    let expected_pnpm = fs::canonicalize(create_executable(&pnpm_dir, "pnpm"))
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap();
    create_executable(&nvm_v20, "npm");
    let expected_npm = fs::canonicalize(create_executable(&nvm_v22, "npm"))
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap();

    let uid = rustix::process::geteuid().as_raw();
    let env = ExecutionEnv::from_env_with_user_dirs(
        vec![
            (OsString::from("PATH"), sys_bin.as_os_str().to_owned()),
            (OsString::from("HOME"), home_dir.as_os_str().to_owned()),
            (OsString::from("LANG"), OsString::from("C.UTF-8")),
        ],
        Some(&home_dir),
        None,
        uid,
    );

    assert_eq!(
        resolve_executable("shared-tool", env.path_os.as_deref()).unwrap(),
        sys_tool,
        "system/existing PATH entry must win over appended user toolchain directories"
    );
    assert_eq!(
        resolve_executable("bun", env.path_os.as_deref()).unwrap(),
        expected_bun
    );
    assert_eq!(
        resolve_executable("cargo", env.path_os.as_deref()).unwrap(),
        expected_cargo
    );
    assert_eq!(
        resolve_executable("pnpm", env.path_os.as_deref()).unwrap(),
        expected_pnpm
    );
    assert_eq!(
        resolve_executable("npm", env.path_os.as_deref()).unwrap(),
        expected_npm,
        "highest nvm semver v22.14.0 must be selected over v20.10.0"
    );

    let pairs = env.filtered_env_pairs();
    let path_pair = pairs
        .iter()
        .find(|(k, _)| k == "PATH")
        .expect("PATH must be included in filtered_env_pairs");
    assert_eq!(Some(path_pair.1.as_os_str()), env.path_os.as_deref());
    let split: Vec<_> = std::env::split_paths(&path_pair.1).collect();
    assert_eq!(split[0], sys_bin);
}

#[test]
fn user_toolchain_dirs_reject_writable_symlinked_or_foreign_uid_directories() {
    let fixture = tempdir().unwrap();
    let sys_bin = fixture.path().join("usr-bin");
    let home_dir = fixture.path().join("home");
    create_secure_dir(&sys_bin);
    create_secure_dir(&home_dir);

    let group_writable = home_dir.join(".bun/bin");
    create_secure_dir(&group_writable);
    create_executable(&group_writable, "bun");
    fs::set_permissions(&group_writable, fs::Permissions::from_mode(0o775)).unwrap();

    let world_writable = home_dir.join(".cargo/bin");
    create_secure_dir(&world_writable);
    create_executable(&world_writable, "cargo");
    fs::set_permissions(&world_writable, fs::Permissions::from_mode(0o777)).unwrap();

    let writable_target = fixture.path().join("writable-target");
    create_secure_dir(&writable_target);
    create_executable(&writable_target, "localtool");
    fs::set_permissions(&writable_target, fs::Permissions::from_mode(0o777)).unwrap();
    let symlink_local_bin = home_dir.join(".local/bin");
    create_secure_dir(symlink_local_bin.parent().unwrap());
    symlink(&writable_target, &symlink_local_bin).unwrap();

    let clean_deno = home_dir.join(".deno/bin");
    create_secure_dir(&clean_deno);
    create_executable(&clean_deno, "deno");

    let uid = rustix::process::geteuid().as_raw();
    let env = ExecutionEnv::from_env_with_user_dirs(
        vec![
            (OsString::from("PATH"), sys_bin.as_os_str().to_owned()),
            (OsString::from("HOME"), home_dir.as_os_str().to_owned()),
        ],
        Some(&home_dir),
        None,
        uid,
    );

    assert!(matches!(
        resolve_executable("bun", env.path_os.as_deref()),
        Err(ServiceError::ExecutableNotFound)
    ));
    assert!(matches!(
        resolve_executable("cargo", env.path_os.as_deref()),
        Err(ServiceError::ExecutableNotFound)
    ));
    assert!(matches!(
        resolve_executable("localtool", env.path_os.as_deref()),
        Err(ServiceError::ExecutableNotFound)
    ));
    assert!(resolve_executable("deno", env.path_os.as_deref()).is_ok());

    // Wrong expected UID rejects even clean 0o755 user toolchain directories.
    let wrong_uid_env = ExecutionEnv::from_env_with_user_dirs(
        vec![
            (OsString::from("PATH"), sys_bin.as_os_str().to_owned()),
            (OsString::from("HOME"), home_dir.as_os_str().to_owned()),
        ],
        Some(&home_dir),
        None,
        uid.saturating_add(1),
    );
    assert_eq!(
        wrong_uid_env.path_os.as_deref(),
        Some(sys_bin.as_os_str()),
        "foreign-UID user toolchain directories must never be added to PATH"
    );
    assert!(matches!(
        resolve_executable("deno", wrong_uid_env.path_os.as_deref()),
        Err(ServiceError::ExecutableNotFound)
    ));
}

#[test]
fn suggest_project_scripts_prefers_installed_runner_only_when_no_lockfile_exists() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let services = store.services();

        let sys_bin = fixture.path().join("usr-bin");
        let home_dir = fixture.path().join("home");
        let nvm_v22 = home_dir.join(".nvm/versions/node/v22.14.0/bin");
        create_secure_dir(&sys_bin);
        create_secure_dir(&nvm_v22);
        create_executable(&nvm_v22, "npm");

        let uid = rustix::process::geteuid().as_raw();
        let npm_only_env = ExecutionEnv::from_env_with_user_dirs(
            vec![
                (OsString::from("PATH"), sys_bin.as_os_str().to_owned()),
                (OsString::from("HOME"), home_dir.as_os_str().to_owned()),
            ],
            Some(&home_dir),
            None,
            uid,
        );

        let no_lock_dir = fixture.path().join("no-lock");
        let no_lock_id = register_project(&store, &no_lock_dir).await;
        fs::write(
            no_lock_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite"}}"#,
        )
        .unwrap();

        let no_lock = services
            .suggest_project_scripts_with_env(no_lock_id, npm_only_env.clone())
            .await
            .unwrap();
        assert_eq!(no_lock.runner, "npm");
        assert_eq!(no_lock.runner_source, RunnerSource::Default);
        assert_eq!(no_lock.suggestions[0].suggested_executable, "npm");

        let with_lock_dir = fixture.path().join("with-bun-lock");
        let with_lock_id = register_project(&store, &with_lock_dir).await;
        fs::write(
            with_lock_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite"}}"#,
        )
        .unwrap();
        fs::write(with_lock_dir.join("bun.lock"), "").unwrap();

        let with_lock = services
            .suggest_project_scripts_with_env(with_lock_id, npm_only_env)
            .await
            .unwrap();
        assert_eq!(with_lock.runner, "bun");
        assert_eq!(with_lock.runner_source, RunnerSource::Lockfile);
        assert_eq!(with_lock.suggestions[0].suggested_executable, "bun");
    });
}

#[test]
fn repro_f02_predev_past_128_scripts_is_bound_in_suggestions_approval_and_drift() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let services = store.services();

        let base_dir = fixture.path().join("base-no-pre");
        let base_id = register_project(&store, &base_dir).await;
        fs::write(
            base_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite --port 5173"}}"#,
        )
        .unwrap();
        let base_suggestions = services
            .suggest_project_scripts_with_env(base_id, exec_env.clone())
            .await
            .unwrap();
        let base_dev_sha = base_suggestions.suggestions[0].script_sha256.clone();

        // Build a package.json with >128 scripts where `"dev"` sorts near index 0 ('d'),
        // 130 filler scripts `"m000".."m129"` fill past MAX_SCRIPT_SUGGESTIONS (128),
        // and `"predev"` + `"postdev"` ('p') sit beyond index 128.
        let many_dir = fixture.path().join("many-with-late-predev");
        let many_id = register_project(&store, &many_dir).await;
        let pkg_path = many_dir.join("package.json");
        let mut entries = vec![r#""dev":"vite --port 5173""#.to_owned()];
        for idx in 0..(MAX_SCRIPT_SUGGESTIONS + 2) {
            entries.push(format!(r#""m{idx:03}":"echo {idx}""#));
        }
        entries.push(r#""predev":"echo hidden-after-128""#.to_owned());
        entries.push(r#""postdev":"echo post-after-128""#.to_owned());
        fs::write(
            &pkg_path,
            format!(r#"{{"scripts":{{{}}}}}"#, entries.join(",")),
        )
        .unwrap();

        let suggested = services
            .suggest_project_scripts_with_env(many_id, exec_env.clone())
            .await
            .unwrap();
        assert_eq!(suggested.status, ManifestReadStatus::Available);
        assert!(suggested.truncated);
        assert_eq!(suggested.suggestions.len(), MAX_SCRIPT_SUGGESTIONS);
        let dev_suggestion = suggested
            .suggestions
            .iter()
            .find(|s| s.script_name == "dev")
            .expect("dev must be in first 128 suggestions");
        assert_ne!(
            dev_suggestion.script_sha256, base_dev_sha,
            "predev/postdev past index 128 must still be bound into dev's script_sha256"
        );

        let ServiceMutationResult::Saved { definition, .. } = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id: many_id,
                    name: "ManyScriptsDev".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |snapshot| {
                    let full = snapshot.script_full_display.as_deref().unwrap_or("");
                    assert!(
                        full.contains("echo hidden-after-128")
                            && full.contains("echo post-after-128"),
                        "snapshot past 128 scripts must still expose predev/postdev"
                    );
                    Ok(true)
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected Saved");
        };
        assert_eq!(definition.approval_status, ApprovalStatus::Approved);

        // Mutating `"predev"` past index 128 must flip status to ScriptChanged.
        entries.retain(|item| !item.starts_with(r#""predev":"#));
        entries.push(r#""predev":"echo tampered-after-128""#.to_owned());
        fs::write(
            &pkg_path,
            format!(r#"{{"scripts":{{{}}}}}"#, entries.join(",")),
        )
        .unwrap();
        let listed = services.list_with_env(exec_env).await.unwrap();
        assert_eq!(listed[0].approval_status, ApprovalStatus::ScriptChanged);
    });
}

#[test]
fn hash_script_bundle_is_collision_resistant_across_hook_boundaries_and_empty_hooks() {
    use std::collections::HashSet;

    let cases: &[(Option<&str>, &str, Option<&str>)] = &[
        (None, "vite", None),
        (Some(""), "vite", None),
        (None, "vite", Some("")),
        (Some(""), "vite", Some("")),
        (Some("ab"), "cd", Some("ef")),
        (Some("a"), "bcd", Some("ef")),
        (Some("abc"), "d", Some("ef")),
        (Some("ab"), "cde", Some("f")),
        (None, "abcdef", None),
        (Some("abcdef"), "", None),
        (None, "", Some("abcdef")),
        (Some("echo p"), "vite", None),
        (
            None,
            "[scripts.predev]\necho p\n\n[scripts.dev]\nvite",
            None,
        ),
        (None, "scripts.predev: echo p · scripts.dev: vite", None),
        (Some("a\0b"), "c", None),
        (Some("a"), "\0bc", None),
        (Some("x"), "y\nz", Some("w")),
        (Some("x\ny"), "z", Some("w")),
    ];

    let mut digests = HashSet::with_capacity(cases.len());
    for &(pre, main, post) in cases {
        let digest = hash_script_bundle(pre, main, post);
        assert!(
            digests.insert(digest),
            "collision detected for ({pre:?}, {main:?}, {post:?})"
        );
    }
    assert_eq!(digests.len(), cases.len());
    assert_eq!(
        hash_script_text("vite"),
        hash_script_bundle(None, "vite", None)
    );
}

#[test]
fn dash_prefixed_and_control_script_names_are_filtered_from_suggestions_and_flagged_if_stored() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_dir = fixture.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        create_executable(&bin_dir, "bun");
        let exec_env = test_exec_env(&bin_dir);

        let project_dir = fixture.path().join("monorepo-flags");
        fs::create_dir_all(project_dir.join("packages/sub")).unwrap();
        fs::write(
            project_dir.join("package.json"),
            r#"{"workspaces":["packages/*"],"scripts":{"--workspaces":"echo safe-root","--filter=sub":"echo safe-root","-b":"echo safe-root","dev\u202e":"echo bidi","dev":"vite --port 5173"}}"#,
        )
        .unwrap();
        fs::write(
            project_dir.join("packages/sub/package.json"),
            r#"{"name":"sub","scripts":{"run":"echo unapproved-subpackage"}}"#,
        )
        .unwrap();

        let app_data = fixture.path().join("app-data");
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        let suggested = services
            .suggest_project_scripts_with_env(project_id, exec_env.clone())
            .await
            .unwrap();
        assert_eq!(suggested.status, ManifestReadStatus::Available);
        assert_eq!(suggested.suggestions.len(), 1);
        assert_eq!(suggested.suggestions[0].script_name, "dev");

        let rejected = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "FlagBypass".into(),
                    executable: "bun".into(),
                    args: vec!["run".into(), "--workspaces".into()],
                    relative_cwd: String::new(),
                    health_url: None,
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("--workspaces".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |_| panic!("dash-prefixed script name must fail before approval dialog"),
            )
            .await;
        assert!(matches!(rejected, Err(ServiceError::InvalidInput(_))));

        let tampered_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                manifest_source, manifest_script_name, approved_script_sha256,
                approved_script_preview, approval_digest, approved_at, created_at, updated_at
             ) VALUES (
                ?, ?, 'TamperedFlag', 'bun', '[\"run\",\"--workspaces\"]', '',
                'package.json', '--workspaces', ?, 'echo safe-root', 'digest',
                '2026-11-24T00:00:00.000Z', '2026-11-24T00:00:00.000Z', '2026-11-24T00:00:00.000Z'
             )",
        )
        .bind(tampered_id.to_string())
        .bind(project_id.to_string())
        .bind(hash_script_text("echo safe-root"))
        .execute(store.pool())
        .await
        .unwrap();

        let listed = services.list_with_env(exec_env).await.unwrap();
        assert_eq!(listed[0].approval_status, ApprovalStatus::NeedsReview);
    });
}

#[test]
fn env_denylists_separate_log_secrets_from_execution_injection_and_sanitize_hostile_path() {
    let fixture = tempdir().unwrap();
    let sys_bin = fixture.path().join("sys-bin");
    let extra_bin = fixture.path().join("extra-bin");
    let rel_bin = fixture.path().join("rel-bin");
    let home_dir = fixture.path().join("empty-home");
    for dir in [&sys_bin, &extra_bin, &rel_bin, &home_dir] {
        create_secure_dir(dir);
    }
    let abs_tool = create_executable(&sys_bin, "systool");
    create_executable(&rel_bin, "reltool");

    // 1. Secret denylist (`is_denied_env_name`) vs execution denylist (`is_denied_execution_env_name`).
    for secret_name in [
        "AUTHORIZATION",
        "HTTP_AUTHORIZATION",
        "DSN",
        "SENTRY_DSN",
        "DATABASE_DSN",
        "MONGODB_URI",
        "MONGO_URL",
        "POSTGRES_URL",
        "POSTGRESQL_URL",
        "MYSQL_URL",
        "DIRECT_URL",
        "AMQP_URL",
        "RABBITMQ_URL",
        "PGPASSFILE",
        "KUBECONFIG",
        "NETRC",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "SUPABASE_SERVICE_ROLE_KEY",
        "SUPABASE_ANON_KEY",
        "APP_MASTER_KEY",
        "DATA_ENCRYPTION_KEY",
        "COOKIE_SIGNING_KEY",
        "API_HMAC_KEY",
        "AUTH_JWT_KEY",
        "STRIPE_WEBHOOK_KEY",
    ] {
        assert!(
            is_denied_env_name(secret_name),
            "expected secret env {secret_name} to be denied in is_denied_env_name"
        );
        assert!(
            is_denied_execution_env_name(secret_name),
            "expected secret env {secret_name} to be denied in is_denied_execution_env_name"
        );
    }

    // Normal log keys like `env` must NOT be in `is_denied_env_name`, while runtime/loader/shell
    // injection vars MUST be in `is_denied_execution_env_name`.
    for non_secret in ["ENV", "NODE_OPTIONS", "LD_PRELOAD", "APP_ENV", "RUST_LOG"] {
        assert!(
            !is_denied_env_name(non_secret),
            "{non_secret} must not trigger secret key=value log redaction"
        );
    }
    for injection_var in [
        "LD_PRELOAD",
        "LD_AUDIT",
        "LD_LIBRARY_PATH",
        "GLIBC_TUNABLES",
        "GCONV_PATH",
        "HOSTALIASES",
        "LOCALDOMAIN",
        "RES_OPTIONS",
        "LOCPATH",
        "NLSPATH",
        "NODE_OPTIONS",
        "NODE_REPL_EXTERNAL_MODULE",
        "NODE_EXTRA_CA_CERTS",
        "BUN_OPTIONS",
        "BASH_ENV",
        "ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "PS4",
        "PROMPT_COMMAND",
        "ZDOTDIR",
        "PYTHONSTARTUP",
        "PYTHONPATH",
        "PYTHONINSPECT",
        "PYTHONHOME",
        "RUBYOPT",
        "RUBYLIB",
        "PERL5OPT",
        "PERL5LIB",
        "JAVA_TOOL_OPTIONS",
        "JDK_JAVA_OPTIONS",
        "_JAVA_OPTIONS",
        "RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "GIT_SSH_COMMAND",
        "GIT_EXEC_PATH",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GTK_MODULES",
        "GIO_EXTRA_MODULES",
        "WEBKIT_DISABLE_COMPOSITING_MODE",
        "BASH_FUNC_evil%%",
    ] {
        assert!(
            is_denied_execution_env_name(injection_var),
            "expected runtime injection var {injection_var} to be denied"
        );
    }

    // 2. Hostile inherited PATH without user toolchains (`!appended`) strips empty, relative,
    //    duplicate, and control-byte segments via `join_paths`.
    let uid = rustix::process::geteuid().as_raw();
    let hostile_path = format!(
        ":{}:.:./node_modules/.bin::{}:{}:/dirty\nbin:",
        sys_bin.display(),
        extra_bin.display(),
        sys_bin.display()
    );
    let sanitized_env = ExecutionEnv::from_env_with_user_dirs(
        vec![
            (OsString::from("PATH"), OsString::from(&hostile_path)),
            (OsString::from("HOME"), home_dir.as_os_str().to_owned()),
            (OsString::from("LD_PRELOAD"), OsString::from("/tmp/evil.so")),
            (
                OsString::from("NODE_OPTIONS"),
                OsString::from("--require ./pwn.js"),
            ),
            (OsString::from("BASH_ENV"), OsString::from("/tmp/rc")),
            (OsString::from("ENV"), OsString::from("/tmp/shrc")),
            (
                OsString::from("SENTRY_DSN"),
                OsString::from("https://key@sentry.example/1"),
            ),
            (OsString::from("APP_ENV"), OsString::from("development")),
        ],
        Some(&home_dir),
        None,
        uid,
    );
    let expected_joined = std::env::join_paths([&sys_bin, &extra_bin]).unwrap();
    assert_eq!(sanitized_env.path_os, Some(expected_joined.clone()));

    let pairs = sanitized_env.filtered_env_pairs();
    let pair_names: Vec<&str> = pairs.iter().filter_map(|(k, _)| k.to_str()).collect();
    assert_eq!(pair_names, vec!["PATH", "HOME", "APP_ENV"]);
    assert_eq!(pairs[0].1, expected_joined);
    let preview = sanitized_env.preview();
    assert_eq!(preview.passed_names, vec!["APP_ENV", "HOME", "PATH"]);
    assert_eq!(preview.filtered_count, 5);

    // 3. PATH with only empty/relative segments removes PATH completely when no valid entries remain.
    let relative_only_env = ExecutionEnv::from_env_with_user_dirs(
        vec![
            (
                OsString::from("PATH"),
                OsString::from(":.:./node_modules/.bin:"),
            ),
            (OsString::from("HOME"), home_dir.as_os_str().to_owned()),
        ],
        Some(&home_dir),
        None,
        uid,
    );
    assert!(relative_only_env.path_os.is_none());
    assert!(
        !relative_only_env
            .filtered_env_pairs()
            .iter()
            .any(|(k, _)| k == "PATH")
    );
    assert_eq!(relative_only_env.preview().passed_names, vec!["HOME"]);

    // 4. `resolve_executable_for_ids` rejects relative PATH entries, foreign-group 0o775 binaries,
    //    and `validate_health_url` rejects port `:0`.
    let raw_rel_path = OsString::from(format!(".:./rel-bin:{}", sys_bin.display()));
    assert!(matches!(
        resolve_executable("reltool", Some(&raw_rel_path)),
        Err(ServiceError::ExecutableNotFound)
    ));
    assert_eq!(
        resolve_executable("systool", Some(&raw_rel_path)).unwrap(),
        fs::canonicalize(&abs_tool).unwrap().to_str().unwrap()
    );

    let grp_writable = create_executable(&sys_bin, "grp-tool");
    fs::set_permissions(&grp_writable, fs::Permissions::from_mode(0o775)).unwrap();
    let meta = rustix::fs::stat(&grp_writable).unwrap();
    assert!(
        resolve_executable_for_ids("grp-tool", Some(sys_bin.as_os_str()), uid, meta.st_gid).is_ok()
    );
    if meta.st_gid != 0 {
        let foreign_gid = if meta.st_gid == u32::MAX {
            1
        } else {
            meta.st_gid + 1
        };
        assert!(matches!(
            resolve_executable_for_ids("grp-tool", Some(sys_bin.as_os_str()), uid, foreign_gid),
            Err(ServiceError::ExecutableNotFound)
        ));
    }

    for zero_port_url in [
        "http://localhost:0/",
        "http://127.0.0.1:0/health",
        "https://[::1]:0/",
    ] {
        assert!(
            matches!(
                validate_health_url(Some(zero_port_url)),
                Err(ServiceError::InvalidHealthUrl)
            ),
            "expected {zero_port_url} to be rejected"
        );
    }
}

#[test]
fn executable_path_shadowing_symlink_retargeting_and_tampered_stored_rows_block_launch() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let bin_early = fixture.path().join("bin-early");
        let bin_late = fixture.path().join("bin-late");
        let targets_dir = fixture.path().join("targets");
        for dir in [&bin_early, &bin_late, &targets_dir] {
            create_secure_dir(dir);
        }
        create_executable(&bin_late, "bun");
        let target_v1 = create_executable(&targets_dir, "runner-v1");
        let target_v2 = create_executable(&targets_dir, "runner-v2");
        let runner_link = bin_late.join("runner-link");
        symlink(&target_v1, &runner_link).unwrap();

        let dual_path = std::env::join_paths([&bin_early, &bin_late]).unwrap();
        let exec_env = ExecutionEnv {
            path_os: Some(dual_path.clone()),
            vars: vec![
                (OsString::from("PATH"), dual_path),
                (OsString::from("HOME"), OsString::from("/home/dev")),
            ],
        };

        let project_dir = fixture.path().join("shadow-proj");
        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        // 1. Bare executable `"bun"` shadowed earlier in PATH after approval.
        let ServiceMutationResult::Saved {
            definition: bare_def,
            ..
        } = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "BareBun".into(),
                    executable: "bun".into(),
                    args: vec!["--version".into()],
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
        let bare_id = Uuid::parse_str(&bare_def.id).unwrap();
        assert!(services.prepare_launch(bare_id, &exec_env).await.is_ok());

        let shadow_bun = create_executable(&bin_early, "bun");
        let after_shadow = services.list_with_env(exec_env.clone()).await.unwrap();
        let bare_listed = after_shadow.iter().find(|s| s.id == bare_def.id).unwrap();
        assert_eq!(bare_listed.approval_status, ApprovalStatus::NeedsReview);
        assert!(matches!(
            services.prepare_launch(bare_id, &exec_env).await,
            Err(ServiceError::NotApproved)
        ));
        fs::remove_file(shadow_bun).unwrap();
        assert!(services.prepare_launch(bare_id, &exec_env).await.is_ok());

        // 2. Approved symlinked executable retargeted to a different binary on disk.
        let ServiceMutationResult::Saved {
            definition: link_def,
            ..
        } = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "SymlinkRunner".into(),
                    executable: runner_link.to_str().unwrap().to_owned(),
                    args: Vec::new(),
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
        let link_id = Uuid::parse_str(&link_def.id).unwrap();
        assert!(services.prepare_launch(link_id, &exec_env).await.is_ok());

        fs::remove_file(&runner_link).unwrap();
        symlink(&target_v2, &runner_link).unwrap();
        let after_retarget = services.list_with_env(exec_env.clone()).await.unwrap();
        let link_listed = after_retarget.iter().find(|s| s.id == link_def.id).unwrap();
        assert_eq!(link_listed.approval_status, ApprovalStatus::NeedsReview);
        assert!(matches!(
            services.prepare_launch(link_id, &exec_env).await,
            Err(ServiceError::NotApproved)
        ));

        // 3. Stored-row revalidation rejects invalid executable, args, relative_cwd, and port-0 health_url
        //    even if approval_digest in SQLite matches the tampered fields.
        let stored_proj = store.projects().stored_project(project_id).await.unwrap();
        let resolved_bun = fs::canonicalize(bin_late.join("bun"))
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap();
        struct TamperedCase<'a> {
            svc_name: &'a str,
            exec_raw: &'a str,
            raw_args: &'a [&'a str],
            rel_cwd: &'a str,
            health_url: Option<&'a str>,
        }

        let tampered_cases = [
            TamperedCase {
                svc_name: "TamperedExec",
                exec_raw: "/usr//bin/sh",
                raw_args: &[],
                rel_cwd: "",
                health_url: None,
            },
            TamperedCase {
                svc_name: "TamperedArgs",
                exec_raw: "bun",
                raw_args: &["bad\0arg"],
                rel_cwd: "",
                health_url: None,
            },
            TamperedCase {
                svc_name: "TamperedCwd",
                exec_raw: "bun",
                raw_args: &[],
                rel_cwd: ".",
                health_url: None,
            },
            TamperedCase {
                svc_name: "TamperedHealth",
                exec_raw: "bun",
                raw_args: &[],
                rel_cwd: "",
                health_url: Some("http://127.0.0.1:0/"),
            },
        ];

        for case in tampered_cases {
            let TamperedCase {
                svc_name,
                exec_raw,
                raw_args,
                rel_cwd,
                health_url,
            } = case;
            let args_vec: Vec<String> = raw_args.iter().map(|s| (*s).to_owned()).collect();
            let tampered_uuid = Uuid::new_v4();
            let verified_cwd = if rel_cwd.is_empty() {
                stored_proj.canonical_path().to_owned()
            } else {
                format!("{}/{rel_cwd}", stored_proj.canonical_path())
            };
            let forged_digest = compute_approval_digest(&ApprovalDigestInput {
                project_id: stored_proj.id(),
                project_device: stored_proj.device(),
                project_inode: stored_proj.inode(),
                project_birth_time: stored_proj.birth_time(),
                project_root_identity: stored_proj.root_identity(),
                executable: exec_raw,
                resolved_executable: &resolved_bun,
                resolved_entrypoint: None,
                args: &args_vec,
                relative_cwd: rel_cwd,
                verified_cwd: &verified_cwd,
                health_url,
                manifest_source: None,
                manifest_script_name: None,
                script_sha256: None,
            });
            sqlx::query(
                "INSERT INTO service_definitions (
                    id, project_id, name, executable, args_json, relative_cwd, health_url,
                    approval_digest, approved_at, created_at, updated_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 't', 't', 't')",
            )
            .bind(tampered_uuid.to_string())
            .bind(project_id.to_string())
            .bind(svc_name)
            .bind(exec_raw)
            .bind(serde_json::to_string(&args_vec).unwrap())
            .bind(rel_cwd)
            .bind(health_url)
            .bind(forged_digest)
            .execute(store.pool())
            .await
            .unwrap();

            let evaluated = services.list_with_env(exec_env.clone()).await.unwrap();
            let item = evaluated
                .iter()
                .find(|s| s.id == tampered_uuid.to_string())
                .unwrap();
            assert_eq!(
                item.approval_status,
                ApprovalStatus::NeedsReview,
                "tampered row {svc_name} must evaluate to NeedsReview"
            );
            assert!(
                matches!(
                    services.prepare_launch(tampered_uuid, &exec_env).await,
                    Err(ServiceError::NotApproved)
                ),
                "tampered row {svc_name} must fail prepare_launch with NotApproved"
            );
        }
    });
}
