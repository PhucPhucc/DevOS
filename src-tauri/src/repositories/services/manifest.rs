#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, OwnedFd};
#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
use std::{collections::HashMap, ffi::OsStr, fs::File, io::Read};

#[cfg(target_os = "linux")]
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    env::ExecutionEnv,
    validation::{display_text, is_valid_manifest_script_name, resolve_executable},
};
#[cfg(windows)]
use crate::repositories::projects::{
    ManifestFileError, open_regular_file_for_read_beneath_root, probe_regular_file_beneath_root,
};

#[cfg(target_os = "linux")]
pub trait VerifiedProjectDir: AsFd {}
#[cfg(target_os = "linux")]
impl<T: AsFd> VerifiedProjectDir for T {}

#[cfg(windows)]
pub trait VerifiedProjectDir {
    fn as_verified_handle(&self) -> &OwnedHandle;
}

#[cfg(windows)]
impl VerifiedProjectDir for OwnedHandle {
    fn as_verified_handle(&self) -> &OwnedHandle {
        self
    }
}

#[cfg(windows)]
impl VerifiedProjectDir for &OwnedHandle {
    fn as_verified_handle(&self) -> &OwnedHandle {
        self
    }
}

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
    pub has_pre_hook: bool,
    pub has_post_hook: bool,
    pub sha256_hex: String,
    pub escaped_full: String,
    pub preview: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum PackageJsonRead {
    Ok(Vec<(String, String)>),
    Failure(ManifestReadStatus),
}

pub fn infer_runner(root: impl VerifiedProjectDir) -> (&'static str, RunnerSource) {
    for (filename, runner) in [
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
    ] {
        #[cfg(target_os = "linux")]
        let found = fs::statat(&root, filename, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile);
        #[cfg(windows)]
        let found = probe_regular_file_beneath_root(root.as_verified_handle(), filename).is_ok();
        if found {
            return (runner, RunnerSource::Lockfile);
        }
    }
    ("bun", RunnerSource::Default)
}

pub fn infer_runner_with_env(
    root: impl VerifiedProjectDir,
    path_env: Option<&OsStr>,
) -> (&'static str, RunnerSource) {
    let (runner, source) = infer_runner(root);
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

pub fn read_package_json_scripts(root: impl VerifiedProjectDir) -> PackageJsonRead {
    #[cfg(target_os = "linux")]
    let bytes = {
        let fd: OwnedFd = match fs::openat2(
            root,
            "package.json",
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::BENEATH
                | ResolveFlags::NO_SYMLINKS
                | ResolveFlags::NO_MAGICLINKS
                | ResolveFlags::NO_XDEV,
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
        bytes
    };

    #[cfg(windows)]
    let bytes = {
        let (handle, size) = match open_regular_file_for_read_beneath_root(
            root.as_verified_handle(),
            "package.json",
        ) {
            Ok(opened) => opened,
            Err(ManifestFileError::Missing) => {
                return PackageJsonRead::Failure(ManifestReadStatus::Missing);
            }
            Err(ManifestFileError::SymlinkRejected) => {
                return PackageJsonRead::Failure(ManifestReadStatus::SymlinkRejected);
            }
            Err(ManifestFileError::NotRegularFile) => {
                return PackageJsonRead::Failure(ManifestReadStatus::NotRegularFile);
            }
            Err(ManifestFileError::PermissionDenied) => {
                return PackageJsonRead::Failure(ManifestReadStatus::PermissionDenied);
            }
            Err(ManifestFileError::Unreadable) => {
                return PackageJsonRead::Failure(ManifestReadStatus::Unreadable);
            }
        };
        if size > MAX_PACKAGE_JSON_BYTES as u64 {
            return PackageJsonRead::Failure(ManifestReadStatus::TooLarge);
        }
        let mut bytes = Vec::with_capacity((size as usize).min(MAX_PACKAGE_JSON_BYTES) + 1);
        if File::from(handle)
            .take((MAX_PACKAGE_JSON_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
        {
            return PackageJsonRead::Failure(ManifestReadStatus::Unreadable);
        }
        bytes
    };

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

pub fn suggest_scripts(project_id: &str, root: impl VerifiedProjectDir) -> ProjectScriptsDto {
    let exec_env = ExecutionEnv::from_process();
    suggest_scripts_with_env(project_id, root, exec_env.path_os.as_deref())
}

pub fn suggest_scripts_with_env(
    project_id: &str,
    root: impl VerifiedProjectDir,
    path_env: Option<&OsStr>,
) -> ProjectScriptsDto {
    #[cfg(target_os = "linux")]
    let (runner, runner_source) = infer_runner_with_env(&root, path_env);
    #[cfg(windows)]
    let (runner, runner_source) = infer_runner_with_env(root.as_verified_handle(), path_env);
    #[cfg(target_os = "linux")]
    let read_result = read_package_json_scripts(&root);
    #[cfg(windows)]
    let read_result = read_package_json_scripts(root.as_verified_handle());
    match read_result {
        PackageJsonRead::Failure(status) => ProjectScriptsDto {
            project_id: project_id.to_owned(),
            status,
            runner: runner.to_owned(),
            runner_source,
            truncated: false,
            suggestions: Vec::new(),
        },
        PackageJsonRead::Ok(entries) => {
            let runnable_entries: Vec<&(String, String)> = entries
                .iter()
                .filter(|(name, _)| is_valid_manifest_script_name(name))
                .collect();
            let truncated = runnable_entries.len() > MAX_SCRIPT_SUGGESTIONS;
            let script_lookup: HashMap<&str, &str> = entries
                .iter()
                .map(|(name, command)| (name.as_str(), command.as_str()))
                .collect();
            let suggestions = runnable_entries
                .into_iter()
                .take(MAX_SCRIPT_SUGGESTIONS)
                .map(|(script_name, raw_main)| {
                    let pre_key = format!("pre{script_name}");
                    let post_key = format!("post{script_name}");
                    let raw_pre = script_lookup.get(pre_key.as_str()).copied();
                    let raw_post = script_lookup.get(post_key.as_str()).copied();
                    let entry = build_script_entry(script_name, raw_pre, raw_main, raw_post);
                    ScriptSuggestionDto {
                        suggested_executable: runner.to_owned(),
                        suggested_args: vec!["run".to_owned(), script_name.clone()],
                        script_name: script_name.clone(),
                        script_display_name: display_text(script_name),
                        script_display: entry.preview,
                        script_sha256: entry.sha256_hex,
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
    root: impl VerifiedProjectDir,
    script_name: &str,
) -> Result<Option<ScriptEntry>, ManifestReadStatus> {
    if !is_valid_manifest_script_name(script_name) {
        return Ok(None);
    }
    match read_package_json_scripts(root) {
        PackageJsonRead::Failure(status) => Err(status),
        PackageJsonRead::Ok(entries) => {
            let pre_key = format!("pre{script_name}");
            let post_key = format!("post{script_name}");
            let mut raw_pre = None;
            let mut raw_main = None;
            let mut raw_post = None;
            for (name, command) in &entries {
                if name == script_name {
                    raw_main = Some(command.as_str());
                } else if name == &pre_key {
                    raw_pre = Some(command.as_str());
                } else if name == &post_key {
                    raw_post = Some(command.as_str());
                }
            }
            let Some(raw_main) = raw_main else {
                return Ok(None);
            };
            Ok(Some(build_script_entry(
                script_name,
                raw_pre,
                raw_main,
                raw_post,
            )))
        }
    }
}

const SCRIPT_BUNDLE_HASH_DOMAIN: &[u8] = b"devos:package-json-script:v2\0";

pub fn hash_script_bundle(pre: Option<&str>, main: &str, post: Option<&str>) -> String {
    fn update_optional_stage(hasher: &mut Sha256, stage: Option<&str>) {
        match stage {
            None => hasher.update([0x00]),
            Some(text) => {
                hasher.update([0x01]);
                hasher.update((text.len() as u64).to_be_bytes());
                hasher.update(text.as_bytes());
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(SCRIPT_BUNDLE_HASH_DOMAIN);
    update_optional_stage(&mut hasher, pre);
    hasher.update((main.len() as u64).to_be_bytes());
    hasher.update(main.as_bytes());
    update_optional_stage(&mut hasher, post);
    let digest = hasher.finalize();
    format!("{digest:x}")
}

pub fn hash_script_text(raw_script: &str) -> String {
    hash_script_bundle(None, raw_script, None)
}

fn build_script_entry(
    script_name: &str,
    raw_pre: Option<&str>,
    raw_main: &str,
    raw_post: Option<&str>,
) -> ScriptEntry {
    let has_pre_hook = raw_pre.is_some();
    let has_post_hook = raw_post.is_some();
    let sha256_hex = hash_script_bundle(raw_pre, raw_main, raw_post);

    let (escaped_full, preview) = if !has_pre_hook && !has_post_hook {
        let escaped = display_text(raw_main);
        let preview = truncate_escaped_display(&escaped, MAX_SCRIPT_PREVIEW_CHARS);
        (escaped, preview)
    } else {
        let escaped_name = display_text(script_name);
        let escaped_pre = raw_pre.map(display_text);
        let escaped_main = display_text(raw_main);
        let escaped_post = raw_post.map(display_text);

        let mut full_sections = Vec::with_capacity(3);
        let mut preview_parts = Vec::with_capacity(3);
        if let Some(pre) = escaped_pre {
            full_sections.push(format!("[scripts.pre{escaped_name}]\n{pre}"));
            preview_parts.push(format!("scripts.pre{escaped_name}: {pre}"));
        }
        full_sections.push(format!("[scripts.{escaped_name}]\n{escaped_main}"));
        preview_parts.push(format!("scripts.{escaped_name}: {escaped_main}"));
        if let Some(post) = escaped_post {
            full_sections.push(format!("[scripts.post{escaped_name}]\n{post}"));
            preview_parts.push(format!("scripts.post{escaped_name}: {post}"));
        }

        let escaped_full = full_sections.join("\n\n");
        let joined_preview = preview_parts.join(" · ");
        let preview = truncate_escaped_display(&joined_preview, MAX_SCRIPT_PREVIEW_CHARS);
        (escaped_full, preview)
    };

    ScriptEntry {
        raw_script: raw_main.to_owned(),
        has_pre_hook,
        has_post_hook,
        sha256_hex,
        escaped_full,
        preview,
    }
}

fn truncate_escaped_display(escaped: &str, max_chars: usize) -> String {
    let mut chars = escaped.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

pub fn bounded_display(raw: &str, max_chars: usize) -> String {
    let escaped = display_text(raw);
    truncate_escaped_display(&escaped, max_chars)
}
