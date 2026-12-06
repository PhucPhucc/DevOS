use std::{ffi::OsString, fs, path::Path, process::Command};

use tauri::async_runtime::block_on;
use tempfile::tempdir;
use uuid::Uuid;

use super::{
    ApprovalStatus, ServiceDefinitionInput, ServiceError, ServiceMutationResult,
    ServiceUpdateInput,
    env::{ExecutionEnv, is_denied_execution_env_name},
    manifest::{
        MAX_PACKAGE_JSON_BYTES, ManifestReadStatus, RunnerSource, infer_runner,
        read_package_json_scripts, suggest_scripts_with_env,
    },
    validation::{
        ApprovalDigestInput, ManifestSource, compute_approval_digest, resolve_executable_spec,
        validate_executable_input, validate_manifest_binding, validate_relative_cwd,
        verify_cwd_beneath_root,
    },
};
use crate::repositories::settings::SettingsRepository;

async fn register_project(store: &SettingsRepository, dir: &Path) -> Uuid {
    let (_, project) = store.projects().register(dir.to_path_buf()).await.unwrap();
    Uuid::parse_str(project.id()).unwrap()
}

fn create_ntfs_junction(link_path: &Path, target_path: &Path) {
    // Test fixture helper only (NTFS directory junctions require no Administrator privileges).
    let status = Command::new("cmd.exe")
        .args([
            "/C",
            "mklink",
            "/J",
            link_path.to_str().unwrap(),
            target_path.to_str().unwrap(),
        ])
        .status()
        .expect("mklink /J failed to launch in test fixture");
    assert!(status.success(), "mklink /J must succeed in test fixture");
}

#[test]
fn windows_executable_validation_rejects_shells_and_script_shims() {
    for forbidden in [
        "cmd",
        "cmd.exe",
        "CMD.EXE",
        "powershell",
        "powershell.exe",
        "pwsh",
        "pwsh.exe",
        "wscript",
        "wscript.exe",
        "cscript",
        "mshta",
        "rundll32",
        "regsvr32",
        "bash",
        "sh",
        "wsl",
        "npm.cmd",
        "pnpm.CMD",
        "yarn.ps1",
        "run.bat",
        "script.vbs",
        "index.js",
        "app.hta",
        "tool.com",
        r"C:\Windows\System32\cmd.exe",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Tools\npm.cmd",
        r"C:\Tools\noext",
        r"\\server\share\tool.exe",
        r"\\?\C:\Tools\tool.exe",
        r"C:\Tools\..\tool.exe",
        r"C:\Tools\CON.exe",
        r"C:\Tools\tool.exe:ads",
        "/usr/bin/bun",
        "bin/bun",
        r"sub\bun.exe",
    ] {
        assert!(
            validate_executable_input(forbidden).is_err(),
            "expected validate_executable_input to reject {forbidden:?}"
        );
    }

    assert_eq!(validate_executable_input("bun").unwrap(), "bun");
    assert_eq!(validate_executable_input("npm").unwrap(), "npm");
    assert_eq!(validate_executable_input("node.exe").unwrap(), "node.exe");
    assert_eq!(
        validate_executable_input(r"c:\Tools\my-server.exe").unwrap(),
        r"C:\Tools\my-server.exe"
    );

    // Tracked package.json manifest binding accepts bare runner and .exe forms on Windows.
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            "bun",
            &["run".into(), "dev".into()],
            ""
        )
        .is_ok()
    );
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            r"C:\Users\dev\.bun\bin\bun.exe",
            &["run".into(), "dev".into()],
            ""
        )
        .is_ok()
    );
    assert!(
        validate_manifest_binding(
            Some(ManifestSource::PackageJson),
            Some("dev"),
            "node.exe",
            &["run".into(), "dev".into()],
            ""
        )
        .is_err()
    );
}

#[test]
fn windows_env_filters_runtime_injection_vars_and_augments_verified_toolchains() {
    for denied in [
        "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
        "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
        "ELECTRON_RUN_AS_NODE",
        "COR_ENABLE_PROFILING",
        "COR_PROFILER",
        "COR_PROFILER_PATH",
        "CORECLR_ENABLE_PROFILING",
        "CORECLR_PROFILER",
        "CORECLR_PROFILER_PATH",
        "DOTNET_STARTUP_HOOKS",
        "__COMPAT_LAYER",
        "NODE_OPTIONS",
        "AWS_SECRET_ACCESS_KEY",
        "GITHUB_TOKEN",
    ] {
        assert!(
            is_denied_execution_env_name(denied),
            "expected env var {denied} to be denied"
        );
    }

    let fixture = tempdir().unwrap();
    let existing_bin = fixture.path().join("existing-bin");
    let profile = fixture.path().join("profile");
    let local_app = fixture.path().join("local-app");
    let roaming_app = fixture.path().join("roaming-app");
    let prog_files = fixture.path().join("program-files");

    let bun_bin = profile.join(r".bun\bin");
    let cargo_bin = profile.join(r".cargo\bin");
    let pnpm_dir = local_app.join("pnpm");
    let npm_dir = roaming_app.join("npm");
    let nodejs_dir = prog_files.join("nodejs");
    for d in [
        &existing_bin,
        &bun_bin,
        &cargo_bin,
        &pnpm_dir,
        &npm_dir,
        &nodejs_dir,
    ] {
        fs::create_dir_all(d).unwrap();
    }

    let raw_path = format!(
        ";relative\\bin;\\\\server\\share\\bin;{};{};",
        existing_bin.display(),
        existing_bin.display().to_string().to_ascii_uppercase()
    );
    let exec_env = ExecutionEnv::from_env_with_windows_dirs(
        vec![
            (OsString::from("Path"), OsString::from(raw_path)),
            (OsString::from("SystemRoot"), OsString::from(r"C:\Windows")),
            (
                OsString::from("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"),
                OsString::from("--remote-debugging-port=9222"),
            ),
            (OsString::from("ELECTRON_RUN_AS_NODE"), OsString::from("1")),
            (
                OsString::from("DOTNET_STARTUP_HOOKS"),
                OsString::from(r"C:\evil.dll"),
            ),
            (
                OsString::from("__COMPAT_LAYER"),
                OsString::from("RunAsInvoker"),
            ),
            (
                OsString::from("AWS_SECRET_ACCESS_KEY"),
                OsString::from("supersecret"),
            ),
        ],
        Some(&profile),
        Some(&local_app),
        Some(&roaming_app),
        Some(&prog_files),
    );

    let preview = exec_env.preview();
    assert!(
        preview
            .passed_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case("PATH"))
    );
    assert!(preview.passed_names.iter().any(|n| n == "SystemRoot"));
    assert_eq!(preview.filtered_count, 5);
    assert!(!preview.passed_names.iter().any(|n| n.contains("WEBVIEW2")));
    assert!(!preview.passed_names.iter().any(|n| n.contains("DOTNET")));

    let pairs = exec_env.filtered_env_pairs();
    assert!(
        !pairs
            .iter()
            .any(|(k, _)| k.to_string_lossy().contains("SECRET"))
    );
    assert!(
        !pairs
            .iter()
            .any(|(k, _)| k.to_string_lossy() == "__COMPAT_LAYER")
    );

    let resolved_dirs: Vec<String> = std::env::split_paths(exec_env.path_os.as_deref().unwrap())
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .collect();
    assert_eq!(
        resolved_dirs[0],
        existing_bin.to_string_lossy().to_ascii_lowercase(),
        "existing PATH entry must stay ahead of appended toolchains"
    );
    assert!(
        !resolved_dirs
            .iter()
            .any(|d| d.contains("relative") || d.starts_with(r"\\"))
    );
    assert!(resolved_dirs.iter().any(|d| d.ends_with(r"\.bun\bin")));
    assert!(resolved_dirs.iter().any(|d| d.ends_with(r"\.cargo\bin")));
    assert!(resolved_dirs.iter().any(|d| d.ends_with(r"\pnpm")));
    assert!(resolved_dirs.iter().any(|d| d.ends_with(r"\npm")));
    assert!(resolved_dirs.iter().any(|d| d.ends_with(r"\nodejs")));
}

#[test]
fn windows_shell_free_runner_resolution_and_dual_path_digest_binding() {
    let fixture = tempdir().unwrap();
    let nodejs_dir = fixture.path().join("nodejs");
    let npm_bin = nodejs_dir.join(r"node_modules\npm\bin");
    let corepack_dist = nodejs_dir.join(r"node_modules\corepack\dist");
    let yarn_bin = fixture.path().join(r"roaming-npm\node_modules\yarn\bin");
    fs::create_dir_all(&npm_bin).unwrap();
    fs::create_dir_all(&corepack_dist).unwrap();
    fs::create_dir_all(&yarn_bin).unwrap();

    // Non-empty stub PE placeholder & JS entrypoints owned by current user.
    let node_exe = nodejs_dir.join("node.exe");
    fs::write(&node_exe, b"MZ-non-empty-stub").unwrap();
    // 0-byte exe stub must be rejected.
    let zero_exe = nodejs_dir.join("zero.exe");
    fs::write(&zero_exe, b"").unwrap();
    // Only .cmd shim exists for npm, alongside static npm-cli.js.
    fs::write(nodejs_dir.join("npm.cmd"), b"@echo off\r\n").unwrap();
    let npm_cli_js = npm_bin.join("npm-cli.js");
    fs::write(&npm_cli_js, b"console.log('npm');\n").unwrap();
    let corepack_pnpm_js = corepack_dist.join("pnpm.js");
    fs::write(&corepack_pnpm_js, b"console.log('pnpm');\n").unwrap();
    let yarn_js = yarn_bin.join("yarn.js");
    fs::write(&yarn_js, b"console.log('yarn');\n").unwrap();

    let roaming_npm = fixture.path().join("roaming-npm");
    let path_env = std::env::join_paths([&nodejs_dir, &roaming_npm]).unwrap();

    assert!(resolve_executable_spec("zero", Some(&path_env)).is_err());

    let resolved_npm = resolve_executable_spec("npm", Some(&path_env)).unwrap();
    assert!(
        resolved_npm
            .program
            .to_ascii_lowercase()
            .ends_with(r"\node.exe")
    );
    assert!(
        resolved_npm
            .entrypoint_script
            .as_deref()
            .unwrap()
            .to_ascii_lowercase()
            .ends_with(r"\node_modules\npm\bin\npm-cli.js")
    );
    assert_eq!(
        resolved_npm.launch_args(&["run".into(), "dev".into()]),
        vec![
            resolved_npm.entrypoint_script.clone().unwrap(),
            "run".into(),
            "dev".into()
        ]
    );

    let resolved_pnpm = resolve_executable_spec("pnpm", Some(&path_env)).unwrap();
    assert!(
        resolved_pnpm
            .entrypoint_script
            .as_deref()
            .unwrap()
            .to_ascii_lowercase()
            .ends_with(r"\node_modules\corepack\dist\pnpm.js")
    );

    let resolved_yarn = resolve_executable_spec("yarn", Some(&path_env)).unwrap();
    assert!(
        resolved_yarn
            .entrypoint_script
            .as_deref()
            .unwrap()
            .to_ascii_lowercase()
            .ends_with(r"\node_modules\yarn\bin\yarn.js")
    );

    // If a real pnpm.exe exists, it wins over the JS entrypoint fallback.
    let pnpm_exe = nodejs_dir.join("pnpm.exe");
    fs::write(&pnpm_exe, b"MZ-real-pnpm").unwrap();
    let resolved_pnpm_exe = resolve_executable_spec("pnpm", Some(&path_env)).unwrap();
    assert!(
        resolved_pnpm_exe
            .program
            .to_ascii_lowercase()
            .ends_with(r"\pnpm.exe")
    );
    assert!(resolved_pnpm_exe.entrypoint_script.is_none());

    // Approval digest binds ntfs:v1:, refs:v1:, AND both program + entrypoint paths.
    let ntfs_id = "ntfs:v1:vol=0123456789abcdef:id=00112233445566778899aabbccddeeff:btime=100";
    let refs_id = "refs:v1:vol=0123456789abcdef:id=00112233445566778899aabbccddeeff:btime=100";
    let digest_a = compute_approval_digest(&ApprovalDigestInput {
        project_id: "p1",
        project_device: "0123456789abcdef",
        project_inode: "00112233445566778899aabbccddeeff",
        project_birth_time: Some("100"),
        project_root_identity: Some(ntfs_id),
        executable: "npm",
        resolved_executable: &resolved_npm.program,
        resolved_entrypoint: resolved_npm.entrypoint_script.as_deref(),
        args: &["run".into(), "dev".into()],
        relative_cwd: "",
        verified_cwd: r"C:\Work\app",
        health_url: None,
        manifest_source: Some(ManifestSource::PackageJson),
        manifest_script_name: Some("dev"),
        script_sha256: Some("abc"),
    });
    let digest_b = compute_approval_digest(&ApprovalDigestInput {
        project_id: "p1",
        project_device: "0123456789abcdef",
        project_inode: "00112233445566778899aabbccddeeff",
        project_birth_time: Some("100"),
        project_root_identity: Some(ntfs_id),
        executable: "npm",
        resolved_executable: &resolved_npm.program,
        resolved_entrypoint: Some(r"C:\Other\npm-cli.js"),
        args: &["run".into(), "dev".into()],
        relative_cwd: "",
        verified_cwd: r"C:\Work\app",
        health_url: None,
        manifest_source: Some(ManifestSource::PackageJson),
        manifest_script_name: Some("dev"),
        script_sha256: Some("abc"),
    });
    let digest_refs = compute_approval_digest(&ApprovalDigestInput {
        project_id: "p1",
        project_device: "0123456789abcdef",
        project_inode: "00112233445566778899aabbccddeeff",
        project_birth_time: Some("100"),
        project_root_identity: Some(refs_id),
        executable: "npm",
        resolved_executable: &resolved_npm.program,
        resolved_entrypoint: resolved_npm.entrypoint_script.as_deref(),
        args: &["run".into(), "dev".into()],
        relative_cwd: "",
        verified_cwd: r"C:\Work\app",
        health_url: None,
        manifest_source: Some(ManifestSource::PackageJson),
        manifest_script_name: Some("dev"),
        script_sha256: Some("abc"),
    });
    assert_ne!(digest_a, digest_b);
    assert_ne!(digest_a, digest_refs);
}

#[test]
fn windows_safe_manifest_and_cwd_reject_junctions_hardlinks_dirs_and_oversized_files() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();

        let outside = fixture.path().join("outside");
        fs::create_dir(&outside).unwrap();

        // 1. Valid project with subdirectory & lockfile + package.json
        let project_dir = fixture.path().join("valid-proj");
        fs::create_dir_all(project_dir.join("apps\\web")).unwrap();
        fs::write(
            project_dir.join("pnpm-lock.yaml"),
            b"lockfileVersion: '9.0'\n",
        )
        .unwrap();
        fs::write(
            project_dir.join("package.json"),
            r#"{"scripts":{"predev":"echo pre","dev":"vite --port 5173","postdev":"echo post"}}"#,
        )
        .unwrap();
        let junction_sub = project_dir.join("escape-junction");
        create_ntfs_junction(&junction_sub, &outside);

        let project_id = register_project(&store, &project_dir).await;
        let stored = store.projects().stored_project(project_id).await.unwrap();
        let root_handle = stored.verified_root().unwrap();

        assert_eq!(infer_runner(&root_handle), ("pnpm", RunnerSource::Lockfile));
        let verified_sub =
            verify_cwd_beneath_root(&root_handle, stored.canonical_path(), "apps/web").unwrap();
        assert!(verified_sub.ends_with(r"\apps\web"));

        // NTFS junction subdirectory must be rejected.
        assert!(matches!(
            verify_cwd_beneath_root(&root_handle, stored.canonical_path(), "escape-junction"),
            Err(ServiceError::CwdUnavailable)
        ));

        // Relative CWD validation rejects Windows reserved names & ADS.
        assert!(validate_relative_cwd("apps/CON").is_err());
        assert!(validate_relative_cwd("apps:stream").is_err());

        // 2. Hardlinked package.json (nNumberOfLinks == 2) -> SymlinkRejected
        let hl_proj = fixture.path().join("hardlink-proj");
        fs::create_dir(&hl_proj).unwrap();
        let outside_pkg = outside.join("pkg.json");
        fs::write(&outside_pkg, r#"{"scripts":{"dev":"echo hi"}}"#).unwrap();
        fs::hard_link(&outside_pkg, hl_proj.join("package.json")).unwrap();
        let hl_id = register_project(&store, &hl_proj).await;
        let hl_root = store
            .projects()
            .stored_project(hl_id)
            .await
            .unwrap()
            .verified_root()
            .unwrap();
        assert_eq!(
            read_package_json_scripts(&hl_root),
            super::manifest::PackageJsonRead::Failure(ManifestReadStatus::SymlinkRejected)
        );

        // 3. Directory named package.json -> NotRegularFile
        let dir_proj = fixture.path().join("dir-pkg-proj");
        fs::create_dir_all(dir_proj.join("package.json")).unwrap();
        let dir_id = register_project(&store, &dir_proj).await;
        let dir_root = store
            .projects()
            .stored_project(dir_id)
            .await
            .unwrap()
            .verified_root()
            .unwrap();
        assert_eq!(
            read_package_json_scripts(&dir_root),
            super::manifest::PackageJsonRead::Failure(ManifestReadStatus::NotRegularFile)
        );

        // 4. Junction named package.json -> SymlinkRejected
        let junc_proj = fixture.path().join("junc-pkg-proj");
        fs::create_dir(&junc_proj).unwrap();
        create_ntfs_junction(&junc_proj.join("package.json"), &outside);
        let junc_id = register_project(&store, &junc_proj).await;
        let junc_root = store
            .projects()
            .stored_project(junc_id)
            .await
            .unwrap()
            .verified_root()
            .unwrap();
        assert_eq!(
            read_package_json_scripts(&junc_root),
            super::manifest::PackageJsonRead::Failure(ManifestReadStatus::SymlinkRejected)
        );

        // 5. Oversized package.json (> 256 KiB) -> TooLarge
        let big_proj = fixture.path().join("big-pkg-proj");
        fs::create_dir(&big_proj).unwrap();
        let big_payload = format!(
            "{{\"scripts\":{{\"dev\":\"{}\"}}}}",
            "a".repeat(MAX_PACKAGE_JSON_BYTES + 64)
        );
        fs::write(big_proj.join("package.json"), big_payload).unwrap();
        let big_id = register_project(&store, &big_proj).await;
        let big_root = store
            .projects()
            .stored_project(big_id)
            .await
            .unwrap()
            .verified_root()
            .unwrap();
        let suggested = suggest_scripts_with_env(&big_id.to_string(), &big_root, None);
        assert_eq!(suggested.status, ManifestReadStatus::TooLarge);
    });
}

#[test]
fn windows_service_definition_lifecycle_drift_and_reapproval() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let nodejs_dir = fixture.path().join("nodejs");
        let npm_bin = nodejs_dir.join(r"node_modules\npm\bin");
        fs::create_dir_all(&npm_bin).unwrap();
        fs::write(nodejs_dir.join("node.exe"), b"MZ-node-stub").unwrap();
        fs::write(npm_bin.join("npm-cli.js"), b"console.log('npm');").unwrap();

        let exec_env = ExecutionEnv {
            path_os: Some(nodejs_dir.as_os_str().to_owned()),
            vars: vec![(OsString::from("PATH"), nodejs_dir.as_os_str().to_owned())],
        };

        let project_dir = fixture.path().join("svc-app");
        fs::create_dir(&project_dir).unwrap();
        let pkg_path = project_dir.join("package.json");
        fs::write(
            &pkg_path,
            r#"{"scripts":{"predev":"echo pre","dev":"vite --port 5173"}}"#,
        )
        .unwrap();

        let store = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let project_id = register_project(&store, &project_dir).await;
        let services = store.services();

        let created = services
            .create_with_env_and_approval(
                ServiceDefinitionInput {
                    project_id,
                    name: "Frontend".into(),
                    executable: "npm".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: Some("http://127.0.0.1:5173/health".into()),
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                    converted_from_script: None,
                },
                exec_env.clone(),
                async |snapshot| {
                    assert!(snapshot.resolved_executable.ends_with("node.exe"));
                    assert!(
                        snapshot
                            .resolved_entrypoint
                            .as_deref()
                            .unwrap()
                            .ends_with("npm-cli.js")
                    );
                    assert!(snapshot.script_has_pre_hook);
                    Ok(true)
                },
            )
            .await
            .unwrap();

        let ServiceMutationResult::Saved { definition, .. } = created else {
            panic!("expected Saved");
        };
        let service_id = Uuid::parse_str(&definition.id).unwrap();
        assert_eq!(definition.approval_status, ApprovalStatus::Approved);
        assert!(
            definition
                .resolved_executable
                .as_deref()
                .unwrap()
                .contains(" -> ")
        );

        let listed = services.list_with_env(exec_env.clone()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].approval_status, ApprovalStatus::Approved);

        let (spec, review) = services
            .prepare_automation_launch(service_id, &exec_env)
            .await
            .unwrap();
        assert_eq!(spec.launch_args().len(), 3);
        assert!(!review.fingerprint.is_empty());

        // Name-only edit preserves approval without invoking dialog.
        let renamed = services
            .update_with_env_and_approval(
                ServiceUpdateInput {
                    service_id,
                    name: "Web Frontend".into(),
                    executable: "npm".into(),
                    args: vec!["run".into(), "dev".into()],
                    relative_cwd: String::new(),
                    health_url: Some("http://127.0.0.1:5173/health".into()),
                    manifest_source: Some(ManifestSource::PackageJson),
                    manifest_script_name: Some("dev".into()),
                },
                exec_env.clone(),
                async |_| panic!("name-only update must not prompt for approval"),
            )
            .await
            .unwrap();
        assert!(matches!(
            renamed,
            ServiceMutationResult::Saved {
                approval_granted: false,
                ..
            }
        ));

        // Drift in predev hook invalidates approval.
        fs::write(
            &pkg_path,
            r#"{"scripts":{"predev":"echo tampered","dev":"vite --port 5173"}}"#,
        )
        .unwrap();
        let after_drift = services.list_with_env(exec_env.clone()).await.unwrap();
        assert_eq!(
            after_drift[0].approval_status,
            ApprovalStatus::ScriptChanged
        );
        assert!(matches!(
            services.prepare_launch(service_id, &exec_env).await,
            Err(ServiceError::NotApproved)
        ));

        // Re-approve restores Approved state.
        let reapproved = services
            .approve_with_env_and_approval(service_id, exec_env.clone(), async |_| Ok(true))
            .await
            .unwrap();
        assert!(matches!(
            reapproved,
            ServiceMutationResult::Saved {
                approval_granted: true,
                ..
            }
        ));
        assert!(services.prepare_launch(service_id, &exec_env).await.is_ok());

        services.delete(service_id).await.unwrap();
        assert!(services.list_with_env(exec_env).await.unwrap().is_empty());
    });
}
