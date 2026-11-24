use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::fd::{AsFd, OwnedFd},
};

use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    env::ExecutionEnv,
    validation::{display_text, resolve_executable},
};

pub const MAX_PACKAGE_JSON_BYTES: usize = 256 * 1024;
pub const MAX_SCRIPT_SUGGESTIONS: usize = 128;
pub const MAX_SCRIPT_PREVIEW_CHARS: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RunnerSource {
    Lockfile,
    Default,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ManifestReadStatus {
    Available,
    Missing,
    Malformed,
    TooLarge,
    SymlinkRejected,
    NotRegularFile,
    PermissionDenied,
    Unreadable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptSuggestionDto {
    pub script_name: String,
    pub script_display_name: String,
    pub script_display: String,
    pub script_sha256: String,
    pub suggested_executable: String,
    pub suggested_args: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectScriptsDto {
    pub project_id: String,
    pub status: ManifestReadStatus,
    pub runner: String,
    pub runner_source: RunnerSource,
    pub truncated: bool,
    pub suggestions: Vec<ScriptSuggestionDto>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptEntry {
    pub raw_script: String,
    pub sha256_hex: String,
    pub escaped_full: String,
    pub preview: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum PackageJsonRead {
    Ok(Vec<(String, String)>),
    Failure(ManifestReadStatus),
}

pub fn infer_runner(root_fd: impl AsFd) -> (&'static str, RunnerSource) {
    for (filename, runner) in [
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
    ] {
        if let Ok(stat) = fs::statat(&root_fd, filename, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        {
            return (runner, RunnerSource::Lockfile);
        }
    }
    ("bun", RunnerSource::Default)
}

pub fn infer_runner_with_env(
    root_fd: impl AsFd,
    path_env: Option<&OsStr>,
) -> (&'static str, RunnerSource) {
    let (runner, source) = infer_runner(root_fd);
    if source == RunnerSource::Lockfile {
        return (runner, RunnerSource::Lockfile);
    }
    for candidate in ["bun", "pnpm", "yarn", "npm"] {
        if resolve_executable(candidate, path_env).is_ok() {
            return (candidate, RunnerSource::Default);
        }
    }
    ("bun", RunnerSource::Default)
}

pub fn read_package_json_scripts(root_fd: impl AsFd) -> PackageJsonRead {
    let fd: OwnedFd = match fs::openat2(
        root_fd,
        "package.json",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::NOTDIR) => {
            return PackageJsonRead::Failure(ManifestReadStatus::Missing);
        }
        Err(Errno::LOOP | Errno::XDEV) => {
            return PackageJsonRead::Failure(ManifestReadStatus::SymlinkRejected);
        }
        Err(Errno::ACCESS | Errno::PERM) => {
            return PackageJsonRead::Failure(ManifestReadStatus::PermissionDenied);
        }
        Err(Errno::NXIO) => {
            return PackageJsonRead::Failure(ManifestReadStatus::NotRegularFile);
        }
        Err(_) => return PackageJsonRead::Failure(ManifestReadStatus::Unreadable),
    };

    let Ok(stat) = fs::fstat(&fd) else {
        return PackageJsonRead::Failure(ManifestReadStatus::Unreadable);
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return PackageJsonRead::Failure(ManifestReadStatus::NotRegularFile);
    }
    if stat.st_size < 0 || stat.st_size as usize > MAX_PACKAGE_JSON_BYTES {
        return PackageJsonRead::Failure(ManifestReadStatus::TooLarge);
    }

    let mut bytes = Vec::with_capacity((stat.st_size as usize).min(MAX_PACKAGE_JSON_BYTES) + 1);
    if File::from(fd)
        .take((MAX_PACKAGE_JSON_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return PackageJsonRead::Failure(ManifestReadStatus::Unreadable);
    }
    if bytes.len() > MAX_PACKAGE_JSON_BYTES {
        return PackageJsonRead::Failure(ManifestReadStatus::TooLarge);
    }

    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return PackageJsonRead::Failure(ManifestReadStatus::Malformed);
    };
    let Some(root_obj) = parsed.as_object() else {
        return PackageJsonRead::Failure(ManifestReadStatus::Malformed);
    };

    let Some(scripts_value) = root_obj.get("scripts") else {
        return PackageJsonRead::Ok(Vec::new());
    };
    if scripts_value.is_null() {
        return PackageJsonRead::Ok(Vec::new());
    }
    let Some(scripts_obj) = scripts_value.as_object() else {
        return PackageJsonRead::Failure(ManifestReadStatus::Malformed);
    };

    let mut entries = Vec::with_capacity(scripts_obj.len());
    for (name, value) in scripts_obj {
        let Some(command) = value.as_str() else {
            return PackageJsonRead::Failure(ManifestReadStatus::Malformed);
        };
        if name.is_empty() || name.contains('\0') {
            return PackageJsonRead::Failure(ManifestReadStatus::Malformed);
        }
        entries.push((name.clone(), command.to_owned()));
    }

    PackageJsonRead::Ok(entries)
}

pub fn suggest_scripts(project_id: &str, root_fd: impl AsFd) -> ProjectScriptsDto {
    let exec_env = ExecutionEnv::from_process();
    suggest_scripts_with_env(project_id, root_fd, exec_env.path_os.as_deref())
}

pub fn suggest_scripts_with_env(
    project_id: &str,
    root_fd: impl AsFd,
    path_env: Option<&OsStr>,
) -> ProjectScriptsDto {
    let (runner, runner_source) = infer_runner_with_env(&root_fd, path_env);
    match read_package_json_scripts(&root_fd) {
        PackageJsonRead::Failure(status) => ProjectScriptsDto {
            project_id: project_id.to_owned(),
            status,
            runner: runner.to_owned(),
            runner_source,
            truncated: false,
            suggestions: Vec::new(),
        },
        PackageJsonRead::Ok(entries) => {
            let truncated = entries.len() > MAX_SCRIPT_SUGGESTIONS;
            let suggestions = entries
                .into_iter()
                .take(MAX_SCRIPT_SUGGESTIONS)
                .map(|(script_name, raw_script)| {
                    let script_sha256 = hash_script_text(&raw_script);
                    let script_display = bounded_display(&raw_script, MAX_SCRIPT_PREVIEW_CHARS);
                    let script_display_name = display_text(&script_name);
                    ScriptSuggestionDto {
                        suggested_executable: runner.to_owned(),
                        suggested_args: vec!["run".to_owned(), script_name.clone()],
                        script_name,
                        script_display_name,
                        script_display,
                        script_sha256,
                    }
                })
                .collect();

            ProjectScriptsDto {
                project_id: project_id.to_owned(),
                status: ManifestReadStatus::Available,
                runner: runner.to_owned(),
                runner_source,
                truncated,
                suggestions,
            }
        }
    }
}

pub fn read_script_entry(
    root_fd: impl AsFd,
    script_name: &str,
) -> Result<Option<ScriptEntry>, ManifestReadStatus> {
    match read_package_json_scripts(root_fd) {
        PackageJsonRead::Failure(status) => Err(status),
        PackageJsonRead::Ok(entries) => {
            let Some((_, raw_script)) = entries.into_iter().find(|(name, _)| name == script_name)
            else {
                return Ok(None);
            };
            let sha256_hex = hash_script_text(&raw_script);
            let escaped_full = display_text(&raw_script);
            let preview = bounded_display(&raw_script, MAX_SCRIPT_PREVIEW_CHARS);
            Ok(Some(ScriptEntry {
                raw_script,
                sha256_hex,
                escaped_full,
                preview,
            }))
        }
    }
}

pub fn hash_script_text(raw_script: &str) -> String {
    let digest = Sha256::digest(raw_script.as_bytes());
    format!("{digest:x}")
}

pub fn bounded_display(raw: &str, max_chars: usize) -> String {
    let escaped = display_text(raw);
    let mut chars = escaped.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}
