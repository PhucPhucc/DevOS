use std::{
    ffi::OsString,
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};
#[cfg(target_os = "linux")]
use std::{
    fs::File,
    os::unix::{
        ffi::OsStringExt,
        fs::{PermissionsExt, symlink},
    },
};

use serde_json::Value;
use tempfile::{TempDir, tempdir};

#[cfg(target_os = "linux")]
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

#[cfg(windows)]
fn git_output(root: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_TERMINAL_PROMPT", "0")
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

#[cfg(target_os = "linux")]
fn open_root_stdin(root: &Path) -> Stdio {
    Stdio::from(File::open(root).unwrap())
}

#[cfg(windows)]
fn open_root_stdin(root: &Path) -> Stdio {
    use std::os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    };
    use windows::{
        Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        core::PCWSTR,
    };

    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    wide.push(0);
    // Open with exact same minimal rights (`FILE_READ_ATTRIBUTES`) as `root_windows::open_dir_no_reparse`.
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .unwrap();
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    Stdio::from(handle)
}

fn sample(root: &Path) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_devos"))
        .env_clear()
        .env("PATH", "")
        .arg("--devos-git-status-worker")
        .stdin(open_root_stdin(root))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "worker failed (exit {:?}): stderr={}",
        result.status.code(),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stderr.is_empty());
    assert!(result.stdout.len() <= 4096);
    serde_json::from_slice(&result.stdout).unwrap()
}

#[cfg(windows)]
struct DenyDaclGuard {
    path: std::path::PathBuf,
}

#[cfg(windows)]
impl DenyDaclGuard {
    fn deny_read_for_current_user(path: &Path) -> Self {
        use std::{
            os::windows::{
                ffi::OsStrExt,
                io::{AsRawHandle, FromRawHandle, OwnedHandle},
            },
            ptr,
        };
        use windows::{
            Win32::{
                Foundation::{HANDLE, HLOCAL, LocalFree},
                Security::{
                    ACL,
                    Authorization::{
                        DENY_ACCESS, EXPLICIT_ACCESS_W, SE_FILE_OBJECT, SetEntriesInAclW,
                        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
                    },
                    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, GetTokenInformation,
                    OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY,
                    TOKEN_USER, TokenUser,
                },
                Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ},
                System::Threading::{GetCurrentProcess, OpenProcessToken},
            },
            core::PCWSTR,
        };

        let mut token = HANDLE::default();
        // SAFETY: Querying current process token to obtain current user SID.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.unwrap();
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };

        let mut needed = 0u32;
        let _ = unsafe {
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenUser,
                None,
                0,
                &mut needed,
            )
        };
        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .unwrap();
        let user_sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };

        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0,
            grfAccessMode: DENY_ACCESS,
            grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: Default::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: windows::core::PWSTR(user_sid.0.cast()),
            },
        };
        let mut new_dacl: *mut ACL = ptr::null_mut();
        let err = unsafe { SetEntriesInAclW(Some(&[ea]), None, &mut new_dacl) };
        assert_eq!(err.0, 0, "SetEntriesInAclW failed: {err:?}");

        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let set_err = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_dacl),
                None,
            )
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(new_dacl.cast())));
        }
        assert_eq!(set_err.0, 0, "SetNamedSecurityInfoW failed: {set_err:?}");

        Self {
            path: path.to_path_buf(),
        }
    }
}

#[cfg(windows)]
impl Drop for DenyDaclGuard {
    fn drop(&mut self) {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Security::{
                Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW},
                DACL_SECURITY_INFORMATION, UNPROTECTED_DACL_SECURITY_INFORMATION,
            },
            core::PCWSTR,
        };
        let mut wide: Vec<u16> = self.path.as_os_str().encode_wide().collect();
        wide.push(0);
        // Restore inherited parent DACL so TempDir cleanup succeeds cleanly.
        let _ = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
            )
        };
    }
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
    #[cfg(target_os = "linux")]
    let malicious = OsString::from_vec(b"-o\n<untrusted>\xff".to_vec());
    #[cfg(windows)]
    let malicious = OsString::from("-o untrusted --flag");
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
    #[cfg(target_os = "linux")]
    let helper_rel = ".git/marker-helper";
    #[cfg(windows)]
    let helper_rel = ".git/marker-helper.cmd";
    let helper = root.join(helper_rel);
    #[cfg(target_os = "linux")]
    {
        fs::write(&helper, "#!/bin/sh\nprintf called > .git/helper-ran\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    {
        fs::write(&helper, "@echo called > .git\\helper-ran\r\n").unwrap();
    }
    fs::write(root.join(".env"), "invalid Git config fixture\n").unwrap();
    git(root, &["config", "core.fsmonitor", helper_rel]);
    git(root, &["config", "core.hooksPath", helper_rel]);
    git(root, &["config", "filter.marker.clean", helper_rel]);
    git(root, &["config", "filter.marker.required", "true"]);
    git(root, &["config", "diff.external", helper_rel]);
    git(
        root,
        &["config", "credential.helper", &format!("!{helper_rel}")],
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
    #[cfg(target_os = "linux")]
    {
        fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = sample(fixture.path());
        fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(denied["reason"], "accessDenied", "{denied}");

        symlink(&git_dir, empty.path().join(".git")).unwrap();
        assert_eq!(sample(empty.path())["reason"], "unsupportedRepository");
    }
    #[cfg(windows)]
    {
        {
            let _deny = DenyDaclGuard::deny_read_for_current_user(&git_dir);
            let denied = sample(fixture.path());
            assert_eq!(denied["reason"], "accessDenied", "{denied}");
        }

        let junction = empty.path().join(".git");
        let mklink = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                git_dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            mklink.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&mklink.stderr)
        );
        assert_eq!(sample(empty.path())["reason"], "unsupportedRepository");
    }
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
    #[cfg(target_os = "linux")]
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
    #[cfg(windows)]
    let _exclusive_lock = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&secret)
            .unwrap()
    };
    fs::write(root.join("ordinary"), "different tracked fixture\n").unwrap();
    fs::write(root.join("visible"), "untracked").unwrap();
    let status = sample(root);
    assert_eq!(status["state"], "available", "{status}");
    assert_eq!(status["excludedPaths"], 1);
    assert_eq!(status["unstaged"], 1);
    assert_eq!(status["untracked"], 1);
}

#[cfg(windows)]
#[test]
fn windows_excludes_case_variant_env_files_and_rejects_reparse_git_subdirs() {
    let fixture = fixture();
    let root = fixture.path();
    fs::create_dir(root.join("nested")).unwrap();
    commit(root, "nested/.ENV.prod", "secret\n");
    commit(root, "ordinary", "base\n");
    let secret = root.join("nested/.ENV.prod");
    fs::write(&secret, "changed longer secret\n").unwrap();
    let _exclusive_lock = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&secret)
            .unwrap()
    };
    let status = sample(root);
    assert_eq!(status["state"], "available", "{status}");
    assert_eq!(status["excludedPaths"], 1);
    assert_eq!(status["unstaged"], 0);

    // Replace `.git/refs` with an NTFS junction pointing outside -> unsupportedRepository.
    let outside = tempdir().unwrap();
    let refs = root.join(".git").join("refs");
    fs::remove_dir_all(&refs).unwrap();
    let mklink = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            refs.to_str().unwrap(),
            outside.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        mklink.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&mklink.stderr)
    );
    assert_eq!(sample(root)["reason"], "unsupportedRepository");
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
