#[cfg(target_os = "linux")]
use std::ffi::CStr;
use std::{
    collections::{BTreeSet, HashSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};
#[cfg(target_os = "linux")]
use std::{fs, os::unix::ffi::OsStrExt};

#[cfg(target_os = "linux")]
use rustix::fs::FileType;
use serde::Serialize;

pub use super::denylist::is_denied_env_name;

#[cfg(target_os = "linux")]
const MAX_NVM_NODE_ENTRIES: usize = 64;

const EXECUTION_EXACT_DENYLIST: &[&str] = &[
    "BASHOPTS",
    "BASH_ENV",
    "BUN_OPTIONS",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CORECLR_ENABLE_PROFILING",
    "COR_ENABLE_PROFILING",
    "DOTNET_STARTUP_HOOKS",
    "ELECTRON_RUN_AS_NODE",
    "ENV",
    "GCONV_PATH",
    "GIO_EXTRA_MODULES",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_EXEC_PATH",
    "GIT_SSH_COMMAND",
    "GLIBC_TUNABLES",
    "GTK_MODULES",
    "HOSTALIASES",
    "JAVA_TOOL_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "LOCALDOMAIN",
    "LOCPATH",
    "NLSPATH",
    "NODE_EXTRA_CA_CERTS",
    "NODE_OPTIONS",
    "NODE_REPL_EXTERNAL_MODULE",
    "PERL5LIB",
    "PERL5OPT",
    "PROMPT_COMMAND",
    "PS4",
    "PYTHONHOME",
    "PYTHONINSPECT",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "RES_OPTIONS",
    "RUBYLIB",
    "RUBYOPT",
    "RUSTC_WRAPPER",
    "SHELLOPTS",
    "ZDOTDIR",
    "_JAVA_OPTIONS",
    "__COMPAT_LAYER",
];

const EXECUTION_PREFIX_DENYLIST: &[&str] = &[
    "BASH_FUNC_",
    "CORECLR_PROFILER",
    "COR_PROFILER",
    "LD_",
    "WEBKIT_",
    "WEBVIEW2_",
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvPreviewDto {
    pub passed_names: Vec<String>,
    pub filtered_count: usize,
}

#[derive(Clone, Debug)]
pub struct ExecutionEnv {
    pub path_os: Option<OsString>,
    pub vars: Vec<(OsString, OsString)>,
}

impl ExecutionEnv {
    #[cfg(target_os = "linux")]
    pub fn from_process() -> Self {
        Self::from_env_with_user_dirs(
            std::env::vars_os().collect(),
            None,
            None,
            rustix::process::geteuid().as_raw(),
        )
    }

    #[cfg(windows)]
    pub fn from_process() -> Self {
        // Strip Windows CRT per-drive hidden pseudo-variables (`=C:`, `=ExitCode`, etc.)
        // before env preview/filtering so they are neither passed nor reported as malformed.
        let vars: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(key, _)| !key.to_str().is_some_and(|name| name.starts_with('=')))
            .collect();
        Self::from_env_with_windows_dirs(vars, None, None, None, None)
    }

    pub async fn from_process_async() -> Result<Self, super::ServiceError> {
        tauri::async_runtime::spawn_blocking(Self::from_process)
            .await
            .map_err(|_| super::ServiceError::Task)
    }

    #[cfg(target_os = "linux")]
    pub fn from_env_with_user_dirs(
        mut vars: Vec<(OsString, OsString)>,
        home_override: Option<&Path>,
        xdg_data_override: Option<&Path>,
        expected_uid: u32,
    ) -> Self {
        let existing_path = vars
            .iter()
            .rfind(|(key, _)| key == OsStr::new("PATH"))
            .map(|(_, value)| value.clone());

        let home_dir = match home_override {
            Some(path) => {
                (!path.as_os_str().is_empty() && path.is_absolute()).then(|| path.to_path_buf())
            }
            None => find_absolute_env_path(&vars, "HOME").or_else(|| passwd_home_dir(expected_uid)),
        };

        let xdg_data_home = match xdg_data_override {
            Some(path) if !path.as_os_str().is_empty() && path.is_absolute() => {
                Some(path.to_path_buf())
            }
            Some(_) => home_dir.as_ref().map(|home| home.join(".local/share")),
            None => find_absolute_env_path(&vars, "XDG_DATA_HOME")
                .or_else(|| home_dir.as_ref().map(|home| home.join(".local/share"))),
        };

        let path_os = augment_path_with_user_toolchains(
            existing_path,
            home_dir.as_deref(),
            xdg_data_home.as_deref(),
            expected_uid,
        );

        match path_os {
            Some(ref resolved_path) => {
                let mut updated = false;
                vars.retain_mut(|(key, value)| {
                    if key == OsStr::new("PATH") {
                        if updated {
                            return false;
                        }
                        *value = resolved_path.clone();
                        updated = true;
                    }
                    true
                });
                if !updated {
                    vars.push((OsString::from("PATH"), resolved_path.clone()));
                }
            }
            None => {
                vars.retain(|(key, _)| key != OsStr::new("PATH"));
            }
        }

        Self { path_os, vars }
    }

    #[cfg(windows)]
    pub fn from_env_with_windows_dirs(
        mut vars: Vec<(OsString, OsString)>,
        profile_override: Option<&Path>,
        local_app_data_override: Option<&Path>,
        roaming_app_data_override: Option<&Path>,
        program_files_override: Option<&Path>,
    ) -> Self {
        let existing_path = vars
            .iter()
            .rfind(|(key, _)| is_windows_path_key(key))
            .map(|(_, value)| value.clone());

        let user_profile = match profile_override {
            Some(path) => valid_windows_base_dir(path),
            None => find_windows_env_path(&vars, "USERPROFILE")
                .or_else(|| known_folder_path(&windows::Win32::UI::Shell::FOLDERID_Profile)),
        };
        let local_app_data = match local_app_data_override {
            Some(path) => valid_windows_base_dir(path),
            None => find_windows_env_path(&vars, "LOCALAPPDATA")
                .or_else(|| known_folder_path(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)),
        };
        let roaming_app_data = match roaming_app_data_override {
            Some(path) => valid_windows_base_dir(path),
            None => find_windows_env_path(&vars, "APPDATA")
                .or_else(|| known_folder_path(&windows::Win32::UI::Shell::FOLDERID_RoamingAppData)),
        };
        let program_files = match program_files_override {
            Some(path) => valid_windows_base_dir(path),
            None => find_windows_env_path(&vars, "ProgramFiles")
                .or_else(|| valid_windows_base_dir(Path::new(r"C:\Program Files"))),
        };

        let path_os = augment_windows_path_with_toolchains(
            existing_path,
            user_profile.as_deref(),
            local_app_data.as_deref(),
            roaming_app_data.as_deref(),
            program_files.as_deref(),
        );

        match path_os {
            Some(ref resolved_path) => {
                let mut updated = false;
                vars.retain_mut(|(key, value)| {
                    if is_windows_path_key(key) {
                        if updated {
                            return false;
                        }
                        *value = resolved_path.clone();
                        updated = true;
                    }
                    true
                });
                if !updated {
                    vars.push((OsString::from("PATH"), resolved_path.clone()));
                }
            }
            None => {
                vars.retain(|(key, _)| !is_windows_path_key(key));
            }
        }

        Self { path_os, vars }
    }

    pub fn preview(&self) -> EnvPreviewDto {
        let mut passed = BTreeSet::new();
        let mut filtered_names = BTreeSet::new();
        let mut non_utf8_or_malformed = 0usize;

        #[cfg(windows)]
        let mut seen_passed_ci = HashSet::new();

        for (raw_key, raw_val) in &self.vars {
            let Some(name) = raw_key.to_str() else {
                non_utf8_or_malformed += 1;
                continue;
            };
            if !is_valid_env_name(name) || raw_val.as_encoded_bytes().contains(&0) {
                non_utf8_or_malformed += 1;
                continue;
            }
            if is_denied_execution_env_name(name) {
                #[cfg(windows)]
                filtered_names.insert(name.to_ascii_uppercase());
                #[cfg(target_os = "linux")]
                filtered_names.insert(name.to_owned());
            } else {
                #[cfg(windows)]
                {
                    let upper = name.to_ascii_uppercase();
                    if seen_passed_ci.insert(upper) {
                        passed.insert(name.to_owned());
                    }
                }
                #[cfg(target_os = "linux")]
                passed.insert(name.to_owned());
            }
        }
        #[cfg(target_os = "linux")]
        for denied in &filtered_names {
            passed.remove(denied);
        }
        #[cfg(windows)]
        passed.retain(|name| !filtered_names.contains(&name.to_ascii_uppercase()));

        EnvPreviewDto {
            passed_names: passed.into_iter().collect(),
            filtered_count: filtered_names.len() + non_utf8_or_malformed,
        }
    }

    pub fn filtered_env_pairs(&self) -> Vec<(OsString, OsString)> {
        #[cfg(target_os = "linux")]
        {
            self.vars
                .iter()
                .filter_map(|(raw_key, raw_val)| {
                    let name = raw_key.to_str()?;
                    if !is_valid_env_name(name) || is_denied_execution_env_name(name) {
                        return None;
                    }
                    if raw_val.as_encoded_bytes().contains(&0) {
                        return None;
                    }
                    Some((raw_key.clone(), raw_val.clone()))
                })
                .collect()
        }
        #[cfg(windows)]
        {
            let mut by_upper: std::collections::BTreeMap<String, (OsString, OsString)> =
                std::collections::BTreeMap::new();
            for (raw_key, raw_val) in &self.vars {
                let Some(name) = raw_key.to_str() else {
                    continue;
                };
                if !is_valid_env_name(name) || is_denied_execution_env_name(name) {
                    continue;
                }
                if raw_val.as_encoded_bytes().contains(&0) {
                    continue;
                }
                by_upper.insert(
                    name.to_ascii_uppercase(),
                    (raw_key.clone(), raw_val.clone()),
                );
            }
            by_upper.into_values().collect()
        }
    }
}

pub fn preview_from_iter<'a, I>(keys: I) -> EnvPreviewDto
where
    I: IntoIterator<Item = &'a OsStr>,
{
    let mut passed = BTreeSet::new();
    let mut filtered_names = BTreeSet::new();
    let mut non_utf8_or_malformed = 0usize;

    for raw_key in keys {
        let Some(name) = raw_key.to_str() else {
            non_utf8_or_malformed += 1;
            continue;
        };
        if !is_valid_env_name(name) {
            non_utf8_or_malformed += 1;
            continue;
        }
        if is_denied_execution_env_name(name) {
            filtered_names.insert(name.to_owned());
        } else {
            passed.insert(name.to_owned());
        }
    }

    EnvPreviewDto {
        passed_names: passed.into_iter().collect(),
        filtered_count: filtered_names.len() + non_utf8_or_malformed,
    }
}

fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('=')
        && !name.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
                )
        })
}

fn is_runtime_injection_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    EXECUTION_EXACT_DENYLIST.contains(&upper.as_str())
        || EXECUTION_PREFIX_DENYLIST
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

pub fn is_denied_execution_env_name(name: &str) -> bool {
    is_denied_env_name(name) || is_runtime_injection_env_name(name)
}

#[cfg(target_os = "linux")]
fn find_absolute_env_path(vars: &[(OsString, OsString)], name: &str) -> Option<PathBuf> {
    vars.iter()
        .rfind(|(key, _)| key == OsStr::new(name))
        .and_then(|(_, val)| {
            if val.is_empty() {
                return None;
            }
            let path = Path::new(val);
            path.is_absolute().then(|| path.to_path_buf())
        })
}

#[cfg(target_os = "linux")]
fn passwd_home_dir(uid: u32) -> Option<PathBuf> {
    // SAFETY: `sysconf(_SC_GETPW_R_SIZE_MAX)` returns buffer upper bound or -1.
    let buf_len = match unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) } {
        n if n > 0 => (n as usize).clamp(1024, 64 * 1024),
        _ => 16 * 1024,
    };
    let mut buf = vec![0u8; buf_len];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `getpwuid_r` writes into caller-owned `pwd` and `buf`, storing pointer in `result`.
    let rc = unsafe {
        libc::getpwuid_r(
            uid as libc::uid_t,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    // SAFETY: `result` is non-null and points into initialized `pwd` backed by `buf`.
    let pw_dir = unsafe { CStr::from_ptr((*result).pw_dir) };
    let path = PathBuf::from(OsStr::from_bytes(pw_dir.to_bytes()));
    (!path.as_os_str().is_empty() && path.is_absolute()).then_some(path)
}

#[cfg(target_os = "linux")]
pub(super) fn has_clean_path_bytes(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    if bytes
        .iter()
        .any(|&b| b == b':' || b == 0 || b < 0x20 || b == 0x7f)
    {
        return false;
    }
    if let Ok(text) = std::str::from_utf8(bytes)
        && text.chars().any(|ch| ch.is_control())
    {
        return false;
    }
    std::env::join_paths([path]).is_ok()
}

#[cfg(windows)]
pub(super) fn has_clean_path_bytes(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    if text.is_empty()
        || text.contains(';')
        || text.contains('"')
        || text.contains('\0')
        || super::validation::has_forbidden_control_or_bidi(text)
    {
        return false;
    }
    if super::win_trust::local_disk_drive(path).is_none() {
        return false;
    }
    std::env::join_paths([path]).is_ok()
}

#[cfg(target_os = "linux")]
fn validate_user_toolchain_dir(candidate: &Path, expected_uid: u32) -> Option<PathBuf> {
    if !candidate.is_absolute() || !has_clean_path_bytes(candidate) {
        return None;
    }
    let lmeta = rustix::fs::lstat(candidate).ok()?;
    if lmeta.st_uid != expected_uid {
        return None;
    }
    let canonical = fs::canonicalize(candidate).ok()?;
    if !canonical.is_absolute() || !has_clean_path_bytes(&canonical) {
        return None;
    }
    let cmeta = rustix::fs::stat(&canonical).ok()?;
    if FileType::from_raw_mode(cmeta.st_mode) != FileType::Directory {
        return None;
    }
    if cmeta.st_uid != expected_uid || (cmeta.st_mode & 0o022) != 0 {
        return None;
    }
    Some(canonical)
}

#[cfg(target_os = "linux")]
fn parse_nvm_node_semver(name: &OsStr) -> Option<(u64, u64, u64)> {
    let text = name.to_str()?.strip_prefix('v')?;
    let mut parts = text.split('.');
    let major_str = parts.next()?;
    let minor_str = parts.next()?;
    let patch_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let is_ascii_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !is_ascii_digits(major_str) || !is_ascii_digits(minor_str) || !is_ascii_digits(patch_str) {
        return None;
    }
    Some((
        major_str.parse().ok()?,
        minor_str.parse().ok()?,
        patch_str.parse().ok()?,
    ))
}

#[cfg(target_os = "linux")]
fn highest_nvm_version_bin(home_dir: &Path, expected_uid: u32) -> Option<PathBuf> {
    let versions_dir = home_dir.join(".nvm/versions/node");
    let canonical_versions = validate_user_toolchain_dir(&versions_dir, expected_uid)?;
    let entries = fs::read_dir(&canonical_versions).ok()?;
    let mut best: Option<((u64, u64, u64), PathBuf)> = None;
    for entry in entries.take(MAX_NVM_NODE_ENTRIES).flatten() {
        let Some(semver) = parse_nvm_node_semver(&entry.file_name()) else {
            continue;
        };
        if validate_user_toolchain_dir(&entry.path(), expected_uid).is_none() {
            continue;
        }
        let bin_dir = entry.path().join("bin");
        if validate_user_toolchain_dir(&bin_dir, expected_uid).is_none() {
            continue;
        }
        if best.as_ref().is_none_or(|(best_ver, _)| semver > *best_ver) {
            best = Some((semver, bin_dir));
        }
    }
    best.map(|(_, path)| path)
}

#[cfg(target_os = "linux")]
fn candidate_toolchain_dirs(
    home_dir: Option<&Path>,
    xdg_data_home: Option<&Path>,
    expected_uid: u32,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let default_xdg = home_dir.map(|home| home.join(".local/share"));

    if let Some(home) = home_dir {
        candidates.push(home.join(".local/bin"));
        candidates.push(home.join(".bun/bin"));
        candidates.push(home.join(".cargo/bin"));
    }

    if let Some(xdg) = xdg_data_home {
        candidates.push(xdg.join("pnpm"));
    }
    if let Some(ref default_share) = default_xdg
        && xdg_data_home != Some(default_share.as_path())
    {
        candidates.push(default_share.join("pnpm"));
    }

    if let Some(xdg) = xdg_data_home {
        candidates.push(xdg.join("mise/shims"));
    }
    if let Some(ref default_share) = default_xdg
        && xdg_data_home != Some(default_share.as_path())
    {
        candidates.push(default_share.join("mise/shims"));
    }

    if let Some(home) = home_dir {
        candidates.push(home.join(".volta/bin"));
        candidates.push(home.join(".asdf/shims"));
        candidates.push(home.join(".fnm/current/bin"));
    }
    if let Some(xdg) = xdg_data_home {
        candidates.push(xdg.join("fnm/aliases/default/bin"));
    }
    if let Some(home) = home_dir {
        candidates.push(home.join(".nvm/current/bin"));
        if let Some(nvm_bin) = highest_nvm_version_bin(home, expected_uid) {
            candidates.push(nvm_bin);
        }
        candidates.push(home.join(".deno/bin"));
        candidates.push(home.join("go/bin"));
    }

    candidates
}

#[cfg(target_os = "linux")]
fn augment_path_with_user_toolchains(
    existing_path: Option<OsString>,
    home_dir: Option<&Path>,
    xdg_data_home: Option<&Path>,
    expected_uid: u32,
) -> Option<OsString> {
    let mut seen_raw: HashSet<PathBuf> = HashSet::new();
    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();
    let mut final_dirs: Vec<PathBuf> = Vec::new();
    let mut sanitized = false;

    if let Some(ref current) = existing_path {
        if current.is_empty() {
            sanitized = true;
        } else {
            for dir in std::env::split_paths(current) {
                if dir.as_os_str().is_empty() || !dir.is_absolute() || !has_clean_path_bytes(&dir) {
                    sanitized = true;
                    continue;
                }
                if !seen_raw.insert(dir.clone()) {
                    sanitized = true;
                    continue;
                }
                if let Ok(canonical) = fs::canonicalize(&dir) {
                    seen_canonical.insert(canonical);
                }
                final_dirs.push(dir);
            }
        }
    }

    let mut appended = false;
    for candidate in candidate_toolchain_dirs(home_dir, xdg_data_home, expected_uid) {
        let Some(canonical) = validate_user_toolchain_dir(&candidate, expected_uid) else {
            continue;
        };
        if seen_raw.contains(&candidate)
            || seen_raw.contains(&canonical)
            || seen_canonical.contains(&canonical)
        {
            continue;
        }
        seen_raw.insert(candidate);
        seen_canonical.insert(canonical.clone());
        final_dirs.push(canonical);
        appended = true;
    }

    if final_dirs.is_empty() {
        return None;
    }
    if !appended && !sanitized {
        return existing_path;
    }
    std::env::join_paths(final_dirs).ok()
}

#[cfg(windows)]
fn is_windows_path_key(key: &OsStr) -> bool {
    key.to_str()
        .is_some_and(|name| name.eq_ignore_ascii_case("PATH"))
}

#[cfg(windows)]
fn valid_windows_base_dir(path: &Path) -> Option<PathBuf> {
    has_clean_path_bytes(path).then(|| path.to_path_buf())
}

#[cfg(windows)]
fn find_windows_env_path(vars: &[(OsString, OsString)], name: &str) -> Option<PathBuf> {
    vars.iter()
        .rfind(|(key, _)| key.to_str().is_some_and(|k| k.eq_ignore_ascii_case(name)))
        .and_then(|(_, val)| valid_windows_base_dir(Path::new(val)))
}

#[cfg(windows)]
fn known_folder_path(folder_id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };
    // SAFETY: `SHGetKnownFolderPath` allocates a wide string freed via `CoTaskMemFree`.
    unsafe {
        let raw = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let converted = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0.cast()));
        converted.and_then(|s| valid_windows_base_dir(Path::new(&s)))
    }
}

#[cfg(windows)]
fn normalize_windows_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

#[cfg(windows)]
fn candidate_windows_toolchain_dirs(
    user_profile: Option<&Path>,
    local_app_data: Option<&Path>,
    roaming_app_data: Option<&Path>,
    program_files: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(profile) = user_profile {
        candidates.push(profile.join(r".bun\bin"));
        candidates.push(profile.join(r".cargo\bin"));
    }
    if let Some(local) = local_app_data {
        candidates.push(local.join("pnpm"));
        candidates.push(local.join(r"Volta\bin"));
        candidates.push(local.join(r"mise\shims"));
    }
    if let Some(roaming) = roaming_app_data {
        candidates.push(roaming.join("npm"));
        candidates.push(roaming.join(r"fnm\aliases\default"));
    }
    if let Some(profile) = user_profile {
        candidates.push(profile.join(r".deno\bin"));
        candidates.push(profile.join(r"go\bin"));
    }
    if let Some(pf) = program_files {
        candidates.push(pf.join("nodejs"));
    }
    candidates
}

#[cfg(windows)]
fn augment_windows_path_with_toolchains(
    existing_path: Option<OsString>,
    user_profile: Option<&Path>,
    local_app_data: Option<&Path>,
    roaming_app_data: Option<&Path>,
    program_files: Option<&Path>,
) -> Option<OsString> {
    let mut seen_ci: HashSet<String> = HashSet::new();
    let mut final_dirs: Vec<PathBuf> = Vec::new();
    let mut sanitized = false;

    if let Some(ref current) = existing_path {
        if current.is_empty() {
            sanitized = true;
        } else {
            for dir in std::env::split_paths(current) {
                if dir.as_os_str().is_empty() || !has_clean_path_bytes(&dir) {
                    sanitized = true;
                    continue;
                }
                let raw_key = normalize_windows_path_key(&dir);
                if !seen_ci.insert(raw_key) {
                    sanitized = true;
                    continue;
                }
                if let Some(canonical) = super::win_trust::validate_trusted_windows_dir(&dir) {
                    seen_ci.insert(normalize_windows_path_key(&canonical));
                }
                final_dirs.push(dir);
            }
        }
    }

    let mut appended = false;
    for candidate in candidate_windows_toolchain_dirs(
        user_profile,
        local_app_data,
        roaming_app_data,
        program_files,
    ) {
        if !has_clean_path_bytes(&candidate) {
            continue;
        }
        let Some(canonical) = super::win_trust::validate_trusted_windows_dir(&candidate) else {
            continue;
        };
        if !has_clean_path_bytes(&canonical) {
            continue;
        }
        let cand_key = normalize_windows_path_key(&candidate);
        let canon_key = normalize_windows_path_key(&canonical);
        if seen_ci.contains(&cand_key) || seen_ci.contains(&canon_key) {
            continue;
        }
        seen_ci.insert(cand_key);
        seen_ci.insert(canon_key);
        final_dirs.push(canonical);
        appended = true;
    }

    if final_dirs.is_empty() {
        return None;
    }
    if !appended && !sanitized {
        return existing_path;
    }
    std::env::join_paths(final_dirs).ok()
}
