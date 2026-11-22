use std::{fs, os::unix::fs::PermissionsExt};
use tempfile::{TempDir, tempdir};

use super::*;

fn executable(contents: &str) -> (TempDir, String) {
    let root = tempdir().unwrap();
    let selected = root.path().join("fixture editor Ť");
    fs::write(&selected, contents).unwrap();
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o700)).unwrap();
    (root, canonical_editor(&selected).unwrap())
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
                .spawn(&executable, &args, cwd)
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
        let result = VerifiedEditor::open(&executable).unwrap().spawn(
            &executable,
            &args_template("").unwrap(),
            cwd,
        );
        assert!(matches!(result, Err(EditorError::Launch)));
        assert!(!root.path().join("SHOULD_NOT_RUN").exists());
    });
}
