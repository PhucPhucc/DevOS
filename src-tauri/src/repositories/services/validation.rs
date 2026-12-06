use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};
#[cfg(target_os = "linux")]
use std::{fs, os::fd::AsFd};
#[cfg(windows)]
use std::{os::windows::io::OwnedHandle, path::Prefix};

#[cfg(target_os = "linux")]
use rustix::{
    fs::{FileType, Mode, OFlags, ResolveFlags, openat2, stat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tauri::Url;

use super::{ServiceError, env::has_clean_path_bytes};
#[cfg(windows)]
use crate::repositories::projects::{SubdirOpenError, verify_and_open_subdir_beneath_root};

#[cfg(windows)]
pub(crate) const WINDOWS_DENIED_SHELL_STEMS: &[&str] = &[
    "cmd",
    "powershell",
    "pwsh",
    "wscript",
    "cscript",
    "mshta",
    "rundll32",
    "regsvr32",
    "msiexec",
    "forfiles",
    "pcalua",
    "bash",
    "sh",
    "wsl",
    "wslconfig",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedExecutable {
    pub program: String,
    pub entrypoint_script: Option<String>,
}

impl ResolvedExecutable {
    pub fn display_string(&self) -> String {
        match &self.entrypoint_script {
            Some(script) => format!("{} -> {}", self.program, script),
            None => self.program.clone(),
        }
    }

    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn launch_args(&self, user_args: &[String]) -> Vec<String> {
        match &self.entrypoint_script {
            Some(script) => std::iter::once(script.clone())
                .chain(user_args.iter().cloned())
                .collect(),
            None => user_args.to_vec(),
        }
    }
}

pub const MAX_SERVICE_NAME_CHARS: usize = 80;
pub const MAX_EXECUTABLE_BYTES: usize = 512;
pub const MAX_ARGS_COUNT: usize = 64;
pub const MAX_ARG_BYTES: usize = 1024;
pub const MAX_RELATIVE_CWD_BYTES: usize = 512;
pub const MAX_HEALTH_URL_BYTES: usize = 512;
pub const MAX_MANIFEST_SCRIPT_NAME_BYTES: usize = 256;
pub const ALLOWED_PACKAGE_RUNNERS: &[&str] = &["bun", "pnpm", "yarn", "npm"];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub enum ManifestSource {
    #[serde(rename = "package.json")]
    PackageJson,
}

impl ManifestSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PackageJson => "package.json",
        }
    }
}

pub fn has_forbidden_control_or_bidi(value: &str) -> bool {
    value.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
            )
    })
}

pub fn display_text(value: &str) -> String {
    let mut display = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => display.push_str("\\\\"),
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => {
                display.extend(character.escape_unicode());
            }
            _ if character.is_control() => display.extend(character.escape_unicode()),
            _ => display.push(character),
        }
    }
    display
}

pub fn display_path_text(value: &str) -> String {
    let bytes = value.as_bytes();
    let is_windows_drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    if !is_windows_drive {
        return display_text(value);
    }

    let mut display = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\\' => {
                let mut lookahead = chars.clone();
                if lookahead.next() == Some('u') && lookahead.next() == Some('{') {
                    display.push_str("\\u{5c}");
                } else {
                    display.push('\\');
                }
            }
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => {
                display.extend(character.escape_unicode());
            }
            _ if character.is_control() => display.extend(character.escape_unicode()),
            _ => display.push(character),
        }
    }
    display
}

pub fn validate_name(raw: &str) -> Result<String, ServiceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_SERVICE_NAME_CHARS
        || has_forbidden_control_or_bidi(trimmed)
    {
        return Err(ServiceError::InvalidInput(
            "Service name must be 1–80 printable characters without control characters.",
        ));
    }
    Ok(trimmed.to_owned())
}

#[cfg(target_os = "linux")]
pub fn validate_executable_input(raw: &str) -> Result<String, ServiceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_EXECUTABLE_BYTES
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || has_forbidden_control_or_bidi(trimmed)
    {
        return Err(ServiceError::InvalidInput(
            "Executable must be a valid command name or absolute path.",
        ));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        let mut normalized = PathBuf::from("/");
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(segment) => normalized.push(segment),
                _ => {
                    return Err(ServiceError::InvalidInput(
                        "Absolute executable path cannot contain relative or parent segments.",
                    ));
                }
            }
        }
        if normalized == Path::new("/") {
            return Err(ServiceError::InvalidInput(
                "Executable path cannot be the filesystem root.",
            ));
        }
        return normalized
            .into_os_string()
            .into_string()
            .map_err(|_| ServiceError::InvalidInput("Executable path must be valid UTF-8."));
    }

    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed.to_owned()),
        _ => Err(ServiceError::InvalidInput(
            "Executable must be a single command name or an absolute path.",
        )),
    }
}

#[cfg(windows)]
fn is_reserved_dos_name(segment: &str) -> bool {
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let base = segment.split('.').next().unwrap_or(segment);
    RESERVED.iter().any(|r| base.eq_ignore_ascii_case(r))
}

#[cfg(windows)]
pub(crate) fn is_denied_windows_shell_stem(stem: &str) -> bool {
    WINDOWS_DENIED_SHELL_STEMS
        .iter()
        .any(|denied| stem.eq_ignore_ascii_case(denied))
}

#[cfg(windows)]
fn validate_windows_executable_filename(
    file_name: &str,
    require_exe_ext: bool,
) -> Result<(), ServiceError> {
    if file_name.is_empty()
        || file_name.ends_with('.')
        || file_name.ends_with(' ')
        || file_name.contains(':')
        || is_reserved_dos_name(file_name)
    {
        return Err(ServiceError::InvalidInput(
            "Executable must be a valid command name or absolute Windows .exe path.",
        ));
    }

    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((stem, ext)) => (stem, Some(ext)),
        None => (file_name, None),
    };
    if stem.is_empty() {
        return Err(ServiceError::InvalidInput(
            "Executable must be a valid command name or absolute Windows .exe path.",
        ));
    }
    if is_denied_windows_shell_stem(stem) {
        return Err(ServiceError::InvalidInput(
            "Shells and script hosts cannot be configured as a service executable.",
        ));
    }
    match ext {
        Some(ext) if ext.eq_ignore_ascii_case("exe") => Ok(()),
        Some(_) => Err(ServiceError::InvalidInput(
            "Batch scripts, PowerShell scripts, and non-.exe shims cannot be configured as a service executable.",
        )),
        None if require_exe_ext => Err(ServiceError::InvalidInput(
            "Absolute executable paths on Windows must target a .exe binary.",
        )),
        None => Ok(()),
    }
}

#[cfg(windows)]
pub fn validate_executable_input(raw: &str) -> Result<String, ServiceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_EXECUTABLE_BYTES
        || trimmed.contains('\0')
        || trimmed.contains('/')
        || has_forbidden_control_or_bidi(trimmed)
    {
        return Err(ServiceError::InvalidInput(
            "Executable must be a valid command name or absolute Windows .exe path.",
        ));
    }
    if trimmed.starts_with(r"\\") {
        return Err(ServiceError::InvalidInput(
            "UNC, device, and verbatim paths cannot be configured as a service executable.",
        ));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        let mut components = path.components();
        let drive = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(letter) => (letter as char).to_ascii_uppercase(),
                _ => {
                    return Err(ServiceError::InvalidInput(
                        "Executable path must use a local drive letter.",
                    ));
                }
            },
            _ => {
                return Err(ServiceError::InvalidInput(
                    "Executable path must use a local drive letter.",
                ));
            }
        };
        if !matches!(components.next(), Some(Component::RootDir)) {
            return Err(ServiceError::InvalidInput(
                "Executable path must be an absolute local path.",
            ));
        }
        let mut segments = Vec::new();
        for component in components {
            match component {
                Component::Normal(seg) => {
                    let text = seg.to_str().ok_or(ServiceError::InvalidInput(
                        "Executable path must be valid UTF-8.",
                    ))?;
                    if text.is_empty()
                        || text.ends_with('.')
                        || text.ends_with(' ')
                        || text.contains(':')
                        || is_reserved_dos_name(text)
                    {
                        return Err(ServiceError::InvalidInput(
                            "Executable path contains an invalid Windows path segment.",
                        ));
                    }
                    segments.push(text.to_owned());
                }
                _ => {
                    return Err(ServiceError::InvalidInput(
                        "Absolute executable path cannot contain relative or parent segments.",
                    ));
                }
            }
        }
        let Some(file_name) = segments.last() else {
            return Err(ServiceError::InvalidInput(
                "Executable path cannot be a drive root.",
            ));
        };
        validate_windows_executable_filename(file_name, true)?;
        return Ok(format!("{drive}:\\{}", segments.join("\\")));
    }

    if trimmed.contains('\\') || trimmed.contains(':') {
        return Err(ServiceError::InvalidInput(
            "Executable must be a single command name or an absolute Windows .exe path.",
        ));
    }

    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => {
            validate_windows_executable_filename(trimmed, false)?;
            Ok(trimmed.to_owned())
        }
        _ => Err(ServiceError::InvalidInput(
            "Executable must be a single command name or an absolute Windows .exe path.",
        )),
    }
}

#[cfg(target_os = "linux")]
pub fn resolve_executable_spec(
    executable: &str,
    path_env: Option<&OsStr>,
) -> Result<ResolvedExecutable, ServiceError> {
    let program = resolve_executable(executable, path_env)?;
    Ok(ResolvedExecutable {
        program,
        entrypoint_script: None,
    })
}

#[cfg(target_os = "linux")]
pub fn resolve_executable(
    executable: &str,
    path_env: Option<&OsStr>,
) -> Result<String, ServiceError> {
    // SAFETY: `libc::getegid()` has no preconditions and returns the calling process's effective GID.
    let effective_gid = unsafe { libc::getegid() };
    resolve_executable_for_ids(
        executable,
        path_env,
        rustix::process::geteuid().as_raw(),
        effective_gid,
    )
}

#[cfg(target_os = "linux")]
pub fn resolve_executable_for_uid(
    executable: &str,
    path_env: Option<&OsStr>,
    expected_uid: u32,
) -> Result<String, ServiceError> {
    // SAFETY: `libc::getegid()` has no preconditions and returns the calling process's effective GID.
    let effective_gid = unsafe { libc::getegid() };
    resolve_executable_for_ids(executable, path_env, expected_uid, effective_gid)
}

#[cfg(target_os = "linux")]
pub fn resolve_executable_for_ids(
    executable: &str,
    path_env: Option<&OsStr>,
    effective_uid: u32,
    effective_gid: u32,
) -> Result<String, ServiceError> {
    let path = Path::new(executable);
    if path.is_absolute() {
        return check_executable_file(path, effective_uid, effective_gid)
            .ok_or(ServiceError::ExecutableNotFound);
    }

    let Some(path_env) = path_env else {
        return Err(ServiceError::ExecutableNotFound);
    };
    for directory in std::env::split_paths(path_env) {
        if directory.as_os_str().is_empty()
            || !directory.is_absolute()
            || !has_clean_path_bytes(&directory)
        {
            continue;
        }
        let candidate = directory.join(executable);
        if let Some(resolved) = check_executable_file(&candidate, effective_uid, effective_gid) {
            return Ok(resolved);
        }
    }
    Err(ServiceError::ExecutableNotFound)
}

#[cfg(target_os = "linux")]
fn check_executable_file(
    candidate: &Path,
    effective_uid: u32,
    effective_gid: u32,
) -> Option<String> {
    let canonical = fs::canonicalize(candidate).ok()?;
    let metadata = stat(&canonical).ok()?;
    if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile {
        return None;
    }
    if (metadata.st_mode & 0o111) == 0 {
        return None;
    }
    // Reject world-writable binaries, group-writable binaries in a foreign non-root group,
    // and binaries owned by a foreign non-root UID.
    if (metadata.st_mode & 0o002) != 0 {
        return None;
    }
    if (metadata.st_mode & 0o020) != 0 && metadata.st_gid != 0 && metadata.st_gid != effective_gid {
        return None;
    }
    if metadata.st_uid != 0 && metadata.st_uid != effective_uid {
        return None;
    }
    canonical.into_os_string().into_string().ok()
}

#[cfg(windows)]
pub fn resolve_executable(
    executable: &str,
    path_env: Option<&OsStr>,
) -> Result<String, ServiceError> {
    resolve_executable_spec(executable, path_env).map(|spec| spec.display_string())
}

#[cfg(windows)]
pub fn resolve_executable_spec(
    executable: &str,
    path_env: Option<&OsStr>,
) -> Result<ResolvedExecutable, ServiceError> {
    let normalized = validate_executable_input(executable)?;
    let path = Path::new(&normalized);
    if path.is_absolute() {
        let program = check_windows_pe_binary(path).ok_or(ServiceError::ExecutableNotFound)?;
        return Ok(ResolvedExecutable {
            program,
            entrypoint_script: None,
        });
    }

    let Some(path_env) = path_env else {
        return Err(ServiceError::ExecutableNotFound);
    };
    let clean_dirs: Vec<PathBuf> = std::env::split_paths(path_env)
        .filter(|dir| !dir.as_os_str().is_empty() && has_clean_path_bytes(dir))
        .collect();

    let has_exe_ext =
        normalized.len() > 4 && normalized[normalized.len() - 4..].eq_ignore_ascii_case(".exe");
    let exe_name = if has_exe_ext {
        normalized.clone()
    } else {
        format!("{normalized}.exe")
    };

    if let Some(program) = resolve_windows_exe_in_dirs(&exe_name, &clean_dirs) {
        return Ok(ResolvedExecutable {
            program,
            entrypoint_script: None,
        });
    }

    // Shell-free static runner fallback for npm/pnpm/yarn when only .cmd/.ps1 shims exist:
    // resolve a verified `node.exe` and a verified canonical JS CLI entrypoint directly.
    let runner_stem = if has_exe_ext {
        &normalized[..normalized.len() - 4]
    } else {
        normalized.as_str()
    };
    let runner_kind = if runner_stem.eq_ignore_ascii_case("npm") {
        Some("npm")
    } else if runner_stem.eq_ignore_ascii_case("pnpm") {
        Some("pnpm")
    } else if runner_stem.eq_ignore_ascii_case("yarn") {
        Some("yarn")
    } else {
        None
    };

    if let Some(runner) = runner_kind
        && let Some(node_exe) = resolve_windows_exe_in_dirs("node.exe", &clean_dirs)
        && let Some(entrypoint) =
            resolve_windows_js_runner_entrypoint(runner, &node_exe, &clean_dirs)
    {
        return Ok(ResolvedExecutable {
            program: node_exe,
            entrypoint_script: Some(entrypoint),
        });
    }

    Err(ServiceError::ExecutableNotFound)
}

#[cfg(windows)]
fn resolve_windows_exe_in_dirs(exe_name: &str, dirs: &[PathBuf]) -> Option<String> {
    for directory in dirs {
        let candidate = directory.join(exe_name);
        if let Some(resolved) = check_windows_pe_binary(&candidate) {
            return Some(resolved);
        }
    }
    None
}

#[cfg(windows)]
fn check_windows_pe_binary(candidate: &Path) -> Option<String> {
    let ext = candidate.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("exe") {
        return None;
    }
    let (_handle, canonical) =
        super::win_trust::open_trusted_windows_regular_file(candidate, true)?;
    let lower = canonical.to_ascii_lowercase();
    if lower.contains(r"\microsoft\windowsapps\")
        || lower.ends_with(r"\appinstallerpythonredirector.exe")
    {
        return None;
    }
    let canon_path = Path::new(&canonical);
    let file_name = canon_path.file_name()?.to_str()?;
    validate_windows_executable_filename(file_name, true).ok()?;
    Some(canonical)
}

#[cfg(windows)]
fn check_windows_js_entrypoint(candidate: &Path) -> Option<String> {
    let ext = candidate.extension()?.to_str()?;
    if !(ext.eq_ignore_ascii_case("js")
        || ext.eq_ignore_ascii_case("cjs")
        || ext.eq_ignore_ascii_case("mjs"))
    {
        return None;
    }
    let parent = candidate.parent()?;
    super::win_trust::validate_trusted_windows_dir(parent)?;
    let (_handle, canonical) =
        super::win_trust::open_trusted_windows_regular_file(candidate, true)?;
    Some(canonical)
}

#[cfg(windows)]
fn resolve_windows_js_runner_entrypoint(
    runner: &str,
    node_exe: &str,
    dirs: &[PathBuf],
) -> Option<String> {
    let node_dir = Path::new(node_exe).parent().map(Path::to_path_buf);
    let mut search_bases: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    if let Some(ref nd) = node_dir
        && !search_bases.iter().any(|existing| {
            existing
                .to_string_lossy()
                .eq_ignore_ascii_case(&nd.to_string_lossy())
        })
    {
        search_bases.push(nd.as_path());
    }

    let relative_candidates: &[&str] = match runner {
        "npm" => &[
            r"node_modules\npm\bin\npm-cli.js",
            r"node_modules\corepack\dist\npm.js",
        ],
        "pnpm" => &[
            r"node_modules\pnpm\bin\pnpm.cjs",
            r".tools\pnpm\bin\pnpm.cjs",
            r"node_modules\corepack\dist\pnpm.js",
        ],
        "yarn" => &[
            r"node_modules\yarn\bin\yarn.js",
            r"node_modules\corepack\dist\yarn.js",
        ],
        _ => return None,
    };

    for rel in relative_candidates {
        for base in &search_bases {
            let candidate = base.join(rel);
            if let Some(canonical) = check_windows_js_entrypoint(&candidate) {
                return Some(canonical);
            }
        }
    }
    None
}

pub fn validate_args(args: &[String]) -> Result<Vec<String>, ServiceError> {
    if args.len() > MAX_ARGS_COUNT {
        return Err(ServiceError::InvalidInput(
            "Service arguments exceed the 64-item limit.",
        ));
    }
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if arg.len() > MAX_ARG_BYTES || arg.contains('\0') {
            return Err(ServiceError::InvalidInput(
                "Each argument must be at most 1024 bytes without NUL characters.",
            ));
        }
        out.push(arg.clone());
    }
    Ok(out)
}

pub fn validate_relative_cwd(raw: &str) -> Result<String, ServiceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    if trimmed.len() > MAX_RELATIVE_CWD_BYTES
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || has_forbidden_control_or_bidi(trimmed)
    {
        return Err(ServiceError::InvalidInput(
            "Working folder must be a relative path beneath the project root.",
        ));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ServiceError::InvalidInput(
            "Working folder must be relative to the registered project root.",
        ));
    }

    let mut normalized = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => {
                let text = segment.to_str().ok_or(ServiceError::InvalidInput(
                    "Working folder must be valid UTF-8.",
                ))?;
                #[cfg(windows)]
                if text.ends_with('.')
                    || text.ends_with(' ')
                    || text.contains(':')
                    || is_reserved_dos_name(text)
                {
                    return Err(ServiceError::InvalidInput(
                        "Working folder contains an invalid Windows folder name.",
                    ));
                }
                normalized.push(text);
            }
            _ => {
                return Err(ServiceError::InvalidInput(
                    "Working folder cannot contain '.' or '..' segments.",
                ));
            }
        }
    }
    Ok(normalized.join("/"))
}

#[cfg(target_os = "linux")]
pub fn verify_cwd_beneath_root(
    root_fd: impl AsFd,
    project_canonical_path: &str,
    relative_cwd: &str,
) -> Result<String, ServiceError> {
    if relative_cwd.is_empty() {
        return Ok(project_canonical_path.to_owned());
    }
    openat2(
        root_fd,
        relative_cwd,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV,
    )
    .map_err(|error| match error {
        Errno::ACCESS | Errno::PERM => ServiceError::CwdPermissionDenied,
        _ => ServiceError::CwdUnavailable,
    })?;
    Ok(format!("{project_canonical_path}/{relative_cwd}"))
}

#[cfg(windows)]
pub fn verify_cwd_beneath_root(
    root_handle: &OwnedHandle,
    project_canonical_path: &str,
    relative_cwd: &str,
) -> Result<String, ServiceError> {
    let (_handle, verified_cwd) =
        verify_and_open_subdir_beneath_root(root_handle, project_canonical_path, relative_cwd)
            .map_err(|error| match error {
                SubdirOpenError::PermissionDenied => ServiceError::CwdPermissionDenied,
                SubdirOpenError::Unavailable => ServiceError::CwdUnavailable,
            })?;
    Ok(verified_cwd)
}

pub fn validate_health_url(raw: Option<&str>) -> Result<Option<String>, ServiceError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > MAX_HEALTH_URL_BYTES || has_forbidden_control_or_bidi(raw) {
        return Err(ServiceError::InvalidHealthUrl);
    }
    let url = Url::parse(raw).map_err(|_| ServiceError::InvalidHealthUrl)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ServiceError::InvalidHealthUrl);
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(ServiceError::InvalidHealthUrl);
    }
    if !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
        return Err(ServiceError::InvalidHealthUrl);
    }
    if url.port_or_known_default().filter(|&p| p > 0).is_none() {
        return Err(ServiceError::InvalidHealthUrl);
    }
    Ok(Some(url.into()))
}

pub fn is_valid_manifest_script_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_MANIFEST_SCRIPT_NAME_BYTES
        && name.trim() == name
        && !name.starts_with('-')
        && !name.contains('\0')
        && !has_forbidden_control_or_bidi(name)
}

pub fn validate_manifest_binding(
    manifest_source: Option<ManifestSource>,
    manifest_script_name: Option<&str>,
    executable: &str,
    args: &[String],
    relative_cwd: &str,
) -> Result<Option<(ManifestSource, String)>, ServiceError> {
    match (manifest_source, manifest_script_name) {
        (None, None) => Ok(None),
        (Some(ManifestSource::PackageJson), Some(script_name)) => {
            if !relative_cwd.is_empty() {
                return Err(ServiceError::InvalidInput(
                    "Tracked package.json scripts must run in the registered project root. Convert to a manual command to use a subdirectory.",
                ));
            }
            if !is_valid_manifest_script_name(script_name) {
                return Err(ServiceError::InvalidInput(
                    "Manifest script name cannot be empty, start with '-', have leading/trailing whitespace, or contain control characters.",
                ));
            }
            let runner = Path::new(executable)
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(ServiceError::InvalidInput(
                    "Tracked package.json scripts must use bun, pnpm, yarn, or npm.",
                ))?;
            #[cfg(target_os = "linux")]
            let runner_allowed = ALLOWED_PACKAGE_RUNNERS.contains(&runner);
            #[cfg(windows)]
            let runner_allowed = {
                let stem = if runner.len() > 4
                    && runner[runner.len() - 4..].eq_ignore_ascii_case(".exe")
                {
                    &runner[..runner.len() - 4]
                } else {
                    runner
                };
                ALLOWED_PACKAGE_RUNNERS
                    .iter()
                    .any(|allowed| stem.eq_ignore_ascii_case(allowed))
            };
            if !runner_allowed {
                return Err(ServiceError::InvalidInput(
                    "Tracked package.json scripts must use bun, pnpm, yarn, or npm.",
                ));
            }
            if args.len() != 2 || args[0] != "run" || args[1] != script_name {
                return Err(ServiceError::InvalidInput(
                    "Tracked package.json service arguments must be [\"run\", scriptName].",
                ));
            }
            Ok(Some((ManifestSource::PackageJson, script_name.to_owned())))
        }
        _ => Err(ServiceError::InvalidInput(
            "Manifest source and script name must both be provided or both omitted.",
        )),
    }
}

pub struct ApprovalDigestInput<'a> {
    pub project_id: &'a str,
    pub project_device: &'a str,
    pub project_inode: &'a str,
    pub project_birth_time: Option<&'a str>,
    pub project_root_identity: Option<&'a str>,
    pub executable: &'a str,
    pub resolved_executable: &'a str,
    pub resolved_entrypoint: Option<&'a str>,
    pub args: &'a [String],
    pub relative_cwd: &'a str,
    pub verified_cwd: &'a str,
    pub health_url: Option<&'a str>,
    pub manifest_source: Option<ManifestSource>,
    pub manifest_script_name: Option<&'a str>,
    pub script_sha256: Option<&'a str>,
}

pub fn compute_approval_digest(input: &ApprovalDigestInput<'_>) -> String {
    let stable_identity = input.project_root_identity.filter(|identity| {
        identity.starts_with("btrfs:v1:")
            || identity.starts_with("ntfs:v1:")
            || identity.starts_with("refs:v1:")
    });
    let payload = match (stable_identity, input.resolved_entrypoint) {
        (Some(root_identity), None) => json!([
            input.project_id,
            root_identity,
            input.executable,
            input.resolved_executable,
            input.args,
            input.relative_cwd,
            input.verified_cwd,
            input.health_url,
            input.manifest_source.map(ManifestSource::as_str),
            input.manifest_script_name,
            input.script_sha256,
        ]),
        (Some(root_identity), Some(entrypoint)) => json!([
            input.project_id,
            root_identity,
            input.executable,
            input.resolved_executable,
            entrypoint,
            input.args,
            input.relative_cwd,
            input.verified_cwd,
            input.health_url,
            input.manifest_source.map(ManifestSource::as_str),
            input.manifest_script_name,
            input.script_sha256,
        ]),
        (None, None) => json!([
            input.project_id,
            input.project_device,
            input.project_inode,
            input.project_birth_time,
            input.executable,
            input.resolved_executable,
            input.args,
            input.relative_cwd,
            input.verified_cwd,
            input.health_url,
            input.manifest_source.map(ManifestSource::as_str),
            input.manifest_script_name,
            input.script_sha256,
        ]),
        (None, Some(entrypoint)) => json!([
            input.project_id,
            input.project_device,
            input.project_inode,
            input.project_birth_time,
            input.executable,
            input.resolved_executable,
            entrypoint,
            input.args,
            input.relative_cwd,
            input.verified_cwd,
            input.health_url,
            input.manifest_source.map(ManifestSource::as_str),
            input.manifest_script_name,
            input.script_sha256,
        ]),
    };
    let digest = Sha256::digest(payload.to_string().as_bytes());
    format!("{digest:x}")
}
