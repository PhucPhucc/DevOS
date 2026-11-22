use std::{
    ffi::OsString,
    fs::{self, File},
    os::unix::{
        ffi::OsStringExt,
        fs::{PermissionsExt, symlink},
    },
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::Value;
use tempfile::{TempDir, tempdir};

fn git_output(root: &Path, args: &[&str]) -> Output {
    Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=DevOS Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap()
}

fn git(root: &Path, args: &[&str]) {
    let result = git_output(root, args);
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn fixture() -> TempDir {
    let root = tempdir().unwrap();
    git(root.path(), &["init", "-q", "--initial-branch=main"]);
    root
}

fn commit(root: &Path, filename: &str, content: &str) {
    fs::write(root.join(filename), content).unwrap();
    git(root, &["add", "--", filename]);
    git(root, &["commit", "-qm", "fixture"]);
}

fn sample(root: &Path) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_devos"))
        .env_clear()
        .env("PATH", "")
        .arg("--devos-git-status-worker")
        .stdin(Stdio::from(File::open(root).unwrap()))
        .output()
        .unwrap();
    assert!(result.status.success(), "worker failed");
    assert!(result.stderr.is_empty());
    assert!(result.stdout.len() <= 4096);
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn unborn_clean_dirty_and_detached_repositories_work_with_no_git_in_path() {
    let fixture = fixture();
    let root = fixture.path();
    let unborn = sample(root);
    assert_eq!(unborn["state"], "available", "{unborn}");
    assert_eq!(unborn["branch"], "main");
    assert_eq!(unborn["unborn"], true);
    assert_eq!(unborn["ahead"], Value::Null);
    assert_eq!(unborn["behind"], Value::Null);
    assert_eq!(unborn["staged"], 0);
    fs::write(root.join("first"), "staged before first commit").unwrap();
    git(root, &["add", "first"]);
    assert_eq!(sample(root)["staged"], 1);

    commit(root, "tracked", "base\n");
    let clean = sample(root);
    assert_eq!(clean["state"], "available", "{clean}");
    for count in ["staged", "unstaged", "untracked", "conflicted"] {
        assert_eq!(clean[count], 0, "{clean}");
    }
    git(root, &["add", "tracked"]);
    let index = fs::read(root.join(".git/index")).unwrap();
    fs::write(root.join("tracked"), "staged change\n").unwrap();
    git(root, &["add", "tracked"]);
    fs::write(root.join("tracked"), "another worktree change\n").unwrap();
    let malicious = OsString::from_vec(b"-o\n<untrusted>\xff".to_vec());
    fs::write(root.join(malicious), "untracked").unwrap();
    let changed_index = fs::read(root.join(".git/index")).unwrap();
    assert_ne!(index, changed_index);
    let dirty = sample(root);
    assert_eq!(dirty["state"], "available", "{dirty}");
    assert_eq!(dirty["staged"], 1);
    assert_eq!(dirty["unstaged"], 1);
    assert_eq!(dirty["untracked"], 1);
    assert_eq!(dirty["conflicted"], 0);
    assert!(!dirty.to_string().contains("untrusted"));
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), changed_index);
    assert!(!root.join(".git/index.lock").exists());

    git(root, &["checkout", "--detach", "-q", "HEAD"]);
    let detached = sample(root);
    assert_eq!(detached["detached"], true, "{detached}");
    assert_eq!(detached["branch"], Value::Null);
    assert_eq!(detached["unborn"], false);
}

#[test]
fn repository_helpers_and_include_files_do_not_participate() {
    let fixture = fixture();
    let root = fixture.path();
    commit(root, "tracked", "base\n");
    commit(root, ".gitattributes", "tracked filter=marker\n");
    let helper = root.join(".git/marker-helper");
    fs::write(&helper, "#!/bin/sh\nprintf called > .git/helper-ran\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join(".env"), "invalid Git config fixture\n").unwrap();
    git(root, &["config", "core.fsmonitor", ".git/marker-helper"]);
    git(root, &["config", "core.hooksPath", ".git/marker-helper"]);
    git(
        root,
        &["config", "filter.marker.clean", ".git/marker-helper"],
    );
    git(root, &["config", "filter.marker.required", "true"]);
    git(root, &["config", "diff.external", ".git/marker-helper"]);
    git(
        root,
        &["config", "credential.helper", "!.git/marker-helper"],
    );
    git(root, &["config", "include.path", "../.env"]);
    fs::write(root.join("tracked"), "different bytes\n").unwrap();

    let status = sample(root);
    assert_eq!(status["state"], "available", "{status}");
    assert_eq!(status["unstaged"], 1);
    assert!(!root.join(".git/helper-ran").exists());
}

#[test]
fn unavailable_status_distinguishes_nonrepos_denial_and_redirected_metadata() {
    let empty = tempdir().unwrap();
    let status = sample(empty.path());
    assert_eq!(status["state"], "unavailable");
    assert_eq!(status["reason"], "notRepository");
    assert!(status.get("staged").is_none());

    let fixture = fixture();
    let git_dir = fixture.path().join(".git");
    fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = sample(fixture.path());
    fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(denied["reason"], "accessDenied", "{denied}");

    symlink(&git_dir, empty.path().join(".git")).unwrap();
    assert_eq!(sample(empty.path())["reason"], "unsupportedRepository");
}

#[test]
fn outside_alternate_object_store_is_unavailable() {
    let root = fixture();
    let outside = fixture();
    commit(outside.path(), "outside", "fixture\n");
    let git_dir = root.path().join(".git");
    fs::create_dir(git_dir.join("objects/info")).ok();
    fs::write(
        git_dir.join("objects/info/alternates"),
        format!("{}\n", outside.path().join(".git/objects").display()),
    )
    .unwrap();
    let status = sample(root.path());
    assert_eq!(status["reason"], "externalObjectStore");
    assert!(status.get("staged").is_none());
}

#[test]
fn linked_worktree_is_unavailable() {
    let root = fixture();
    let outside = tempdir().unwrap();
    let linked = outside.path().join("linked");
    commit(root.path(), "seed", "fixture\n");
    git(
        root.path(),
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    let status = sample(&linked);
    assert_eq!(status["reason"], "gitFile");
    assert!(status.get("staged").is_none());
}

#[test]
fn a_gitfile_pointing_outside_the_root_is_unavailable() {
    let root = tempdir().unwrap();
    let outside = fixture();
    fs::write(
        root.path().join(".git"),
        format!("gitdir: {}\n", outside.path().join(".git").display()),
    )
    .unwrap();
    let status = sample(root.path());
    assert_eq!(status["reason"], "gitFile");
    assert!(status.get("staged").is_none());
}

#[test]
fn superproject_and_submodule_roots_report_unavailable() {
    let parent = fixture();
    let remote = fixture();
    commit(remote.path(), "file", "fixture\n");
    git(
        parent.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            remote.path().to_str().unwrap(),
            "module",
        ],
    );
    let status = sample(parent.path());
    assert_eq!(status["reason"], "submodulesUnsupported");
    assert!(status.get("staged").is_none());
    assert_eq!(sample(&parent.path().join("module"))["reason"], "gitFile");
}

#[test]
fn tracked_env_files_are_excluded_before_worktree_status() {
    let fixture = fixture();
    let root = fixture.path();
    fs::create_dir(root.join("nested")).unwrap();
    commit(root, "nested/.env.local", "fixture\n");
    commit(root, "ordinary", "tracked fixture\n");
    let secret = root.join("nested/.env.local");
    fs::write(&secret, "different and longer fixture\n").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(root.join("ordinary"), "different tracked fixture\n").unwrap();
    fs::write(root.join("visible"), "untracked").unwrap();
    let status = sample(root);
    assert_eq!(status["state"], "available", "{status}");
    assert_eq!(status["excludedPaths"], 1);
    assert_eq!(status["unstaged"], 1);
    assert_eq!(status["untracked"], 1);
}

#[test]
fn many_untracked_paths_produce_only_a_count() {
    let fixture = fixture();
    for number in 0..700 {
        fs::write(
            fixture
                .path()
                .join(format!("untracked-{number:04}-filename")),
            "",
        )
        .unwrap();
    }
    let status = sample(fixture.path());
    assert_eq!(status["untracked"], 700, "{status}");
    assert!(!status.to_string().contains("-filename"));
}

#[test]
fn computes_divergence_from_local_tracking_ref_without_fetching() {
    let fixture = fixture();
    let root = fixture.path();
    commit(root, "base", "base\n");
    git(root, &["checkout", "-qb", "upstream"]);
    commit(root, "remote", "remote\n");
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(root, &["checkout", "-q", "main"]);
    commit(root, "local", "local\n");
    git(
        root,
        &[
            "config",
            "remote.origin.url",
            "https://example.invalid/repository",
        ],
    );
    git(
        root,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    git(root, &["config", "branch.main.remote", "origin"]);
    git(root, &["config", "branch.main.merge", "refs/heads/main"]);
    let status = sample(root);
    assert_eq!(status["ahead"], 1, "{status}");
    assert_eq!(status["behind"], 1, "{status}");
}

#[test]
fn a_conflict_counts_once_and_does_not_inflate_other_counts() {
    let fixture = fixture();
    let root = fixture.path();
    commit(root, "tracked", "base\n");
    git(root, &["checkout", "-qb", "other"]);
    commit(root, "tracked", "theirs\n");
    git(root, &["checkout", "-q", "main"]);
    commit(root, "tracked", "ours\n");
    assert_eq!(git_output(root, &["merge", "other"]).status.code(), Some(1));

    let status = sample(root);
    assert_eq!(status["conflicted"], 1, "{status}");
    assert_eq!(status["staged"], 0);
    assert_eq!(status["unstaged"], 0);
}
