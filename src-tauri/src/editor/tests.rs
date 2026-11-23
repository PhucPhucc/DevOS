use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};
use tempfile::{TempDir, tempdir};

use super::*;

fn executable(contents: &str) -> (TempDir, String) {
    let root = tempdir().unwrap();
    let selected = root.path().join("fixture editor Ť");
    fs::write(&selected, contents).unwrap();
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o700)).unwrap();
    (root, canonical_editor(&selected).unwrap())
}

fn prepared(executable: &str, args: &[String], cwd: OwnedFd) -> PreparedLaunch {
    let mut details = LaunchDetails {
        executable: Some(executable.to_owned()),
        argv: Some(launch_argv(executable, args).unwrap()),
        cwd: String::new(),
        environment_names: None,
    };
    let launch = PreparedLaunch::new(&mut details, cwd).unwrap();
    assert!(
        details
            .environment_names
            .unwrap()
            .iter()
            .any(|name| name == "PATH")
    );
    launch
}

#[test]
fn observation_distinguishes_a_running_child_from_exit_and_signal() {
    tauri::async_runtime::block_on(async {
        let folder = tempdir().unwrap();
        let args = args_template("").unwrap();
        for (script, expected) in [
            ("#!/bin/sh\nexit 0\n", (Some(0), None)),
            ("#!/bin/sh\nexit 7\n", (Some(7), None)),
            (
                "#!/bin/sh\nkill -TERM \"$$\"\n",
                (None, Some(libc::SIGTERM)),
            ),
        ] {
            let (_editor, executable) = executable(script);
            let cwd = fs::File::open(folder.path()).unwrap().into();
            let child = VerifiedEditor::open(&executable)
                .unwrap()
                .spawn(prepared(&executable, &args, cwd))
                .unwrap();
            let expected_pid = child.id().unwrap();
            let outcome = observe_launch(child, Duration::from_secs(2)).await.unwrap();
            assert!(
                matches!(outcome, ObservedLaunch::Exited { pid, code, signal }
                if pid == expected_pid && (code, signal) == expected)
            );
        }

        let (_editor, executable) = executable("#!/bin/sh\nexec /usr/bin/sleep 1\n");
        let cwd = fs::File::open(folder.path()).unwrap().into();
        let child = VerifiedEditor::open(&executable)
            .unwrap()
            .spawn(prepared(&executable, &args, cwd))
            .unwrap();
        let expected_pid = child.id().unwrap();
        let outcome = observe_launch(child, Duration::from_millis(25))
            .await
            .unwrap();
        assert!(matches!(outcome, ObservedLaunch::Spawned { pid } if pid == expected_pid));
    });
}

#[test]
fn checks_missing_nonexecutable_and_replaced_editor() {
    let (_root, selected) = executable("#!/bin/sh\nexit 0\n");
    let approval = VerifiedEditor::open(&selected).unwrap().identity;
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        VerifiedEditor::open(&selected),
        Err(EditorError::Denied)
    ));
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o700)).unwrap();
    let changed = VerifiedEditor::open(&selected)
        .unwrap()
        .require_identity(&approval);
    assert!(matches!(changed, Err(EditorError::Changed)));
    fs::remove_file(&selected).unwrap();
    assert!(matches!(
        VerifiedEditor::open(&selected),
        Err(EditorError::Missing)
    ));
}

#[test]
fn template_has_one_terminator_and_a_whole_project_operand() {
    let args = args_template("--new-window\na b\n").unwrap();
    assert_eq!(args, ["--new-window", "a b", "--", "{projectPath}"]);
    assert_eq!(
        resolve_args(&args).unwrap(),
        ["--new-window", "a b", "--", "."]
    );
    for source in ["--", "--key={projectPath}", "x\0y"] {
        assert!(args_template(source).is_err());
    }
    assert!(resolve_args(&["{projectPath}".to_owned()]).is_err());
}

#[test]
fn detached_launch_preserves_literal_arguments_and_the_pinned_cwd() {
    tauri::async_runtime::block_on(async {
        let (_editor, executable) =
            executable("#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\" > received\n");
        let root = tempdir().unwrap();
        for name in ["--help", "khoảng trống 猫 $(touch mark)"] {
            let folder = root.path().join(name);
            fs::create_dir(&folder).unwrap();
            let cwd = fs::File::open(&folder).unwrap().into();
            let literal = "spaces 猫 ; $(touch mark)";
            let args = args_template(literal).unwrap();
            let mut child = VerifiedEditor::open(&executable)
                .unwrap()
                .spawn(prepared(&executable, &args, cwd))
                .unwrap();
            assert!(child.wait().await.unwrap().success());
            assert_eq!(
                fs::read_to_string(folder.join("received")).unwrap(),
                format!("{}\n{literal}\n--\n.\n", folder.display())
            );
            assert!(!folder.join("mark").exists());
        }
    });
}

#[test]
fn executable_format_failure_has_no_shell_fallback() {
    tauri::async_runtime::block_on(async {
        let (_editor, executable) = executable("touch SHOULD_NOT_RUN\n");
        let root = tempdir().unwrap();
        let cwd = fs::File::open(root.path()).unwrap().into();
        let result = VerifiedEditor::open(&executable).unwrap().spawn(prepared(
            &executable,
            &args_template("").unwrap(),
            cwd,
        ));
        assert!(matches!(
            result,
            Err(EditorError::Exec(Some(libc::ENOEXEC)))
        ));
        assert!(!root.path().join("SHOULD_NOT_RUN").exists());
    });
}

#[test]
fn editor_child_preserves_the_parent_privilege_flag() {
    tauri::async_runtime::block_on(async {
        let (_editor, executable) = executable(
            "#!/bin/sh\nwhile read -r key value; do\n  if [ \"$key\" = NoNewPrivs: ]; then printf '%s' \"$value\" > flag; break; fi\ndone < /proc/self/status\n",
        );
        let root = tempdir().unwrap();
        let cwd = fs::File::open(root.path()).unwrap().into();
        let status = fs::read_to_string("/proc/thread-self/status").unwrap();
        let parent = status
            .lines()
            .find_map(|line| line.strip_prefix("NoNewPrivs:"))
            .unwrap()
            .trim();
        let mut child = VerifiedEditor::open(&executable)
            .unwrap()
            .spawn(prepared(&executable, &args_template("").unwrap(), cwd))
            .unwrap();
        assert!(child.wait().await.unwrap().success());
        let observed = fs::read_to_string(root.path().join("flag")).unwrap();
        assert_eq!(observed, parent);
        eprintln!("editor parent NoNewPrivs={parent}, child NoNewPrivs={observed}");
    });
}

#[test]
fn privileged_modes_and_capability_attributes_are_rejected() {
    let (_root, path) = executable("#!/bin/sh\nexit 0\n");
    for mode in [0o4700, 0o2700] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(matches!(
            VerifiedEditor::open(&path),
            Err(EditorError::SetId)
        ));
    }
    assert!(matches!(
        check_file_capabilities(Ok(20)),
        Err(EditorError::FileCapabilities)
    ));
    assert!(matches!(
        check_file_capabilities(Err(Errno::ACCESS)),
        Err(EditorError::CapabilityCheck)
    ));
    assert!(check_file_capabilities(Err(Errno::NODATA)).is_ok());
    assert!(check_file_capabilities(Err(Errno::OPNOTSUPP)).is_ok());
}

#[test]
fn session_path_retains_only_existing_absolute_directories_outside_the_project() {
    let root = tempdir().unwrap();
    let project = root.path().join("project");
    let project_bin = project.join("bin");
    let alias = root.path().join("alias");
    let first = root.path().join("first");
    let second = root.path().join("second");
    let missing = root.path().join("missing");
    let file = root.path().join("file");
    for dir in [&project_bin, &first, &second] {
        fs::create_dir_all(dir).unwrap();
    }
    symlink(&project_bin, &alias).unwrap();
    fs::write(&file, "").unwrap();
    let path = std::env::join_paths([
        first.as_path(),
        Path::new("relative"),
        Path::new(""),
        &missing,
        &project,
        &project_bin,
        &alias,
        &file,
        &second,
    ])
    .unwrap();
    assert_eq!(
        filtered_path(Some(&path), &project),
        std::env::join_paths([first, second]).unwrap()
    );
    assert_eq!(
        filtered_path(Some(OsStr::new("::.:bin")), &project),
        "/usr/bin:/bin"
    );
    assert_eq!(filtered_path(None, &project), "/usr/bin:/bin");
}

#[test]
fn editor_environment_drops_agent_credentials_and_injection_variables() {
    let values = [
        ("XDG_DATA_DIRS", "/usr/share"),
        ("XDG_CONFIG_HOME", "/home/example/.config"),
        ("XDG_CURRENT_DESKTOP", "niri"),
        ("XDG_SESSION_TYPE", "wayland"),
        ("SSH_AUTH_SOCK", "/tmp/agent"),
        ("API_TOKEN", "placeholder"),
        ("AWS_SECRET_ACCESS_KEY", "placeholder"),
        ("LD_PRELOAD", "placeholder"),
        ("PYTHONPATH", "placeholder"),
    ];
    let environment = editor_environment(Path::new("/project"), |key| {
        values
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).into())
    })
    .unwrap();
    let keys: Vec<_> = environment
        .iter()
        .map(|value| value.to_str().unwrap().split_once('=').unwrap().0)
        .collect();
    assert_eq!(
        keys,
        [
            "PATH",
            "XDG_DATA_DIRS",
            "XDG_CONFIG_HOME",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_TYPE"
        ]
    );
}
