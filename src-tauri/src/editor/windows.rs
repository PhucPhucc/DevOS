use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Foundation::{
            ERROR_NO_MORE_ITEMS, HANDLE, HLOCAL, LocalFree, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_NORMALIZED,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            GETFINALPATHNAMEBYHANDLE_FLAGS, GetDriveTypeW, GetFileInformationByHandle,
            GetFinalPathNameByHandleW, OPEN_EXISTING, QueryDosDeviceW, VOLUME_NAME_DOS,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
                CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, STGM_READ,
            },
            Environment::ExpandEnvironmentStringsW,
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_EXPAND_SZ,
                RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::CREATE_NEW_PROCESS_GROUP,
        },
        UI::Shell::{CommandLineToArgvW, IShellLinkW, ShellLink},
    },
    core::{Interface, PCWSTR, PWSTR},
};

const DRIVE_FIXED_TYPE: u32 = 3;
const MAX_START_MENU_DEPTH: usize = 3;
const MAX_START_MENU_LINKS: usize = 512;
const MAX_TOOLBOX_ENTRIES: usize = 128;

const DENIED_FILENAMES: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "rundll32.exe",
    "regsvr32.exe",
    "conhost.exe",
    "wt.exe",
    "openconsole.exe",
    "bash.exe",
    "sh.exe",
    "wsl.exe",
    "msiexec.exe",
    "control.exe",
    "mmc.exe",
    "regedit.exe",
    "taskmgr.exe",
    "dllhost.exe",
    "svchost.exe",
    "devos.exe",
];

const DENIED_STEM_PREFIXES: &[&str] = &[
    "unins",
    "uninstall",
    "setup",
    "update",
    "squirrel",
    "crashpad",
    "elevate",
    "installer",
];

const KNOWN_EDITORS: &[(&str, &str)] = &[
    ("antigravity.exe", "Antigravity"),
    ("clion64.exe", "CLion"),
    ("code - insiders.exe", "Visual Studio Code - Insiders"),
    ("code.exe", "Visual Studio Code"),
    ("cursor.exe", "Cursor"),
    ("datagrip64.exe", "DataGrip"),
    ("devenv.exe", "Visual Studio"),
    ("fleet.exe", "JetBrains Fleet"),
    ("goland64.exe", "GoLand"),
    ("idea64.exe", "IntelliJ IDEA"),
    ("neovide.exe", "Neovide"),
    ("notepad++.exe", "Notepad++"),
    ("phpstorm64.exe", "PhpStorm"),
    ("pycharm64.exe", "PyCharm"),
    ("rider64.exe", "Rider"),
    ("rubymine64.exe", "RubyMine"),
    ("rustrover64.exe", "RustRover"),
    ("sublime_text.exe", "Sublime Text"),
    ("vscodium.exe", "VSCodium"),
    ("webstorm64.exe", "WebStorm"),
    ("windsurf.exe", "Windsurf"),
    ("zed.exe", "Zed"),
];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AppGroup {
    Editors,
    FolderHandlers,
    AllApplications,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct EditorApp {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) group: AppGroup,
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedApp {
    canonical_exe: PathBuf,
    #[cfg(test)]
    allow_temp_dirs: bool,
}

pub(crate) struct AppCatalog(Vec<(EditorApp, ResolvedApp)>);

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened via `RegOpenKeyExW` and is closed exactly once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

struct StaComGuard {
    should_uninitialize: bool,
}

impl StaComGuard {
    fn init() -> Option<Self> {
        // SAFETY: Standard per-thread STA COM initialization for read-only `.lnk` inspection.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr == S_OK || hr == S_FALSE {
            Some(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self {
                should_uninitialize: false,
            })
        } else {
            None
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.should_uninitialize {
            // SAFETY: Paired with a successful `CoInitializeEx` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct CandidateRecord {
    name: String,
    group: AppGroup,
    canonical_exe: PathBuf,
    explicit_known_name: bool,
}

impl AppCatalog {
    pub(crate) fn installed() -> Self {
        let disallowed_roots = disallowed_discovery_roots();
        let mut records: HashMap<String, CandidateRecord> = HashMap::new();

        // 1. Known per-user & system editor paths (existence check only; never execute).
        for (path, label) in known_editor_candidates() {
            add_candidate(
                &mut records,
                &path,
                Some(label),
                AppGroup::Editors,
                &disallowed_roots,
                false,
            );
        }

        // 2. Registry: Directory\shell\*\command (HKCU & HKLM).
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            scan_directory_shell(root, &mut records, &disallowed_roots);
        }

        // 3. Registry: App Paths\*.exe (HKCU & HKLM).
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            scan_app_paths(root, &mut records, &disallowed_roots);
        }

        // 4. Start Menu .lnk shortcuts (bounded walk, read-only IPersistFile::Load + GetPath).
        scan_start_menu(&mut records, &disallowed_roots);

        // 5. Built-in Windows File Explorer under FolderHandlers.
        if let Some(win_dir) = windows_root_dir() {
            let explorer = win_dir.join("explorer.exe");
            add_candidate(
                &mut records,
                &explorer,
                Some("File Explorer".to_owned()),
                AppGroup::FolderHandlers,
                &disallowed_roots,
                false,
            );
        }

        build_catalog(records, false)
    }

    #[cfg(test)]
    fn from_test_candidates(items: Vec<(PathBuf, Option<String>, AppGroup)>) -> Self {
        let mut records = HashMap::new();
        for (path, label, group) in items {
            add_candidate(&mut records, &path, label, group, &[], true);
        }
        build_catalog(records, true)
    }

    pub(crate) fn resolve(&self, id: &str) -> Option<&ResolvedApp> {
        self.0
            .iter()
            .find_map(|(entry, app)| (entry.id == id).then_some(app))
    }

    pub(crate) fn into_entries(self) -> Vec<EditorApp> {
        self.0.into_iter().map(|(entry, _)| entry).collect()
    }
}

fn build_catalog(records: HashMap<String, CandidateRecord>, allow_temp_dirs: bool) -> AppCatalog {
    #[cfg(not(test))]
    let _ = allow_temp_dirs;

    let mut entries: Vec<(EditorApp, ResolvedApp)> = records
        .into_iter()
        .map(|(canonical_lower, record)| {
            let id = stable_windows_app_id(&canonical_lower, &record.canonical_exe);
            let entry = EditorApp {
                id,
                name: record.name,
                group: record.group,
            };
            let resolved = ResolvedApp {
                canonical_exe: record.canonical_exe,
                #[cfg(test)]
                allow_temp_dirs,
            };
            (entry, resolved)
        })
        .collect();
    entries.sort_by_cached_key(|(entry, _)| {
        (entry.group, entry.name.to_lowercase(), entry.id.clone())
    });
    AppCatalog(entries)
}

fn stable_windows_app_id(canonical_lower: &str, canonical_exe: &Path) -> String {
    let raw_stem = canonical_exe
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("app");
    let mut stem = String::new();
    for ch in raw_stem.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_' | '.') {
            stem.push(lower);
        } else if !stem.ends_with('-') {
            stem.push('-');
        }
    }
    let stem = stem.trim_matches('-');
    let stem = if stem.is_empty() { "app" } else { stem };

    let digest = Sha256::digest(canonical_lower.as_bytes());
    let mut hash_prefix = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hash_prefix, "{byte:02x}");
    }
    format!("windows:{stem}:{hash_prefix}")
}

fn known_editor_name(filename_lower: &str) -> Option<&'static str> {
    KNOWN_EDITORS
        .iter()
        .find_map(|(exe, label)| (*exe == filename_lower).then_some(*label))
}

fn is_denied_exe_filename(filename_lower: &str) -> bool {
    if DENIED_FILENAMES.contains(&filename_lower) {
        return true;
    }
    let stem = filename_lower
        .strip_suffix(".exe")
        .unwrap_or(filename_lower);
    DENIED_STEM_PREFIXES
        .iter()
        .any(|prefix| stem.starts_with(prefix))
}

fn wide_null(value: &OsStr) -> Option<Vec<u16>> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return None;
    }
    wide.push(0);
    Some(wide)
}

fn expand_env_strings(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let Some(wide) = wide_null(OsStr::new(raw)) else {
        return raw.to_owned();
    };
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `wide` is NUL-terminated UTF-16 and `buf` is valid writable storage.
        let needed = unsafe { ExpandEnvironmentStringsW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
        if needed == 0 {
            return raw.to_owned();
        }
        let needed = needed as usize;
        if needed <= buf.len() {
            let end = buf[..needed].iter().position(|&c| c == 0).unwrap_or(needed);
            return String::from_utf16_lossy(&buf[..end]);
        }
        buf.resize(needed + 1, 0);
    }
}

fn verify_fixed_local_drive(drive: char) -> bool {
    let root_wide: Vec<u16> = format!("{drive}:\\\0").encode_utf16().collect();
    // SAFETY: `root_wide` is NUL-terminated UTF-16 drive root.
    if unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) } != DRIVE_FIXED_TYPE {
        return false;
    }
    let device_name: Vec<u16> = format!("{drive}:\0").encode_utf16().collect();
    let mut target = vec![0u16; 512];
    // SAFETY: `device_name` is NUL-terminated UTF-16 and `target` is valid writable storage.
    let len = unsafe { QueryDosDeviceW(PCWSTR(device_name.as_ptr()), Some(&mut target)) } as usize;
    if len == 0 {
        return false;
    }
    let first_nul = target[..len].iter().position(|&c| c == 0).unwrap_or(len);
    let mapping = String::from_utf16_lossy(&target[..first_nul]);
    !mapping.starts_with(r"\??\")
}

fn final_dos_path(handle: &OwnedHandle) -> Option<String> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `handle` is open and `buf` is valid writable UTF-16 storage.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(handle.as_raw_handle()),
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0),
            )
        };
        if len == 0 {
            return None;
        }
        let len = len as usize;
        if len < buf.len() {
            let full = String::from_utf16(&buf[..len]).ok()?;
            if full.starts_with(r"\\?\UNC\") {
                return None;
            }
            let stripped = full.strip_prefix(r"\\?\")?;
            let mut chars = stripped.chars();
            let drive = chars.next()?;
            if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
                return None;
            }
            return Some(format!("{}:{}", drive.to_ascii_uppercase(), chars.as_str()));
        }
        buf.resize(len + 1, 0);
    }
}

fn canonicalize_dir_lower(path: &Path) -> Option<String> {
    let wide = wide_null(path.as_os_str())?;
    // SAFETY: Opening existing directory with read-attributes only to normalize its final DOS path.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .ok()?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let dos = final_dos_path(&handle)?;
    Some(dos.trim_end_matches('\\').to_ascii_lowercase())
}

fn disallowed_discovery_roots() -> Vec<String> {
    let mut roots = Vec::new();
    for var in ["TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(var)
            && let Some(canon) = canonicalize_dir_lower(Path::new(&value))
        {
            roots.push(canon);
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let downloads = PathBuf::from(profile).join("Downloads");
        if let Some(canon) = canonicalize_dir_lower(&downloads) {
            roots.push(canon);
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

fn is_under_root(candidate_lower: &str, root_lower: &str) -> bool {
    candidate_lower == root_lower
        || (candidate_lower.starts_with(root_lower)
            && candidate_lower.as_bytes().get(root_lower.len()) == Some(&b'\\'))
}

fn canonicalize_verified_exe(
    candidate: &Path,
    disallowed_roots: &[String],
    allow_temp_dirs: bool,
) -> Option<PathBuf> {
    let raw_str = candidate.to_str()?;
    if raw_str.is_empty() || raw_str.starts_with(r"\\") || raw_str.contains('\0') {
        return None;
    }

    let wide = wide_null(candidate.as_os_str())?;
    // SAFETY: Read-attributes open of candidate path; resolved target is strictly checked below.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .ok()?;
    // SAFETY: `CreateFileW` returned a valid owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` is valid writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }.ok()?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return None;
    }

    let canonical = final_dos_path(&handle)?;
    let drive = canonical.chars().next()?;
    if !verify_fixed_local_drive(drive) {
        return None;
    }

    let canonical_path = PathBuf::from(&canonical);
    let filename = canonical_path.file_name()?.to_str()?;
    let filename_lower = filename.to_ascii_lowercase();
    if !filename_lower.ends_with(".exe") || is_denied_exe_filename(&filename_lower) {
        return None;
    }

    if !allow_temp_dirs {
        let canonical_lower = canonical.to_ascii_lowercase();
        if disallowed_roots
            .iter()
            .any(|root| is_under_root(&canonical_lower, root))
        {
            return None;
        }
    }

    Some(canonical_path)
}

fn clean_display_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|&ch| ch != '&' && !ch.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.chars().take(120).collect())
    }
}

fn add_candidate(
    records: &mut HashMap<String, CandidateRecord>,
    candidate_path: &Path,
    suggested_name: Option<String>,
    suggested_group: AppGroup,
    disallowed_roots: &[String],
    allow_temp_dirs: bool,
) {
    let Some(canonical_exe) =
        canonicalize_verified_exe(candidate_path, disallowed_roots, allow_temp_dirs)
    else {
        return;
    };
    let canonical_lower = canonical_exe.to_string_lossy().to_ascii_lowercase();
    let filename_lower = canonical_exe
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let known = known_editor_name(&filename_lower);
    let (group, explicit_known_name) = if filename_lower == "explorer.exe" {
        (AppGroup::FolderHandlers, true)
    } else if known.is_some() {
        (AppGroup::Editors, true)
    } else {
        (suggested_group, false)
    };

    let name = if filename_lower == "explorer.exe" {
        "File Explorer".to_owned()
    } else if let Some(known_label) = known {
        known_label.to_owned()
    } else if let Some(cleaned) = suggested_name.as_deref().and_then(clean_display_label) {
        cleaned
    } else {
        canonical_exe
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("Application")
            .to_owned()
    };

    match records.get_mut(&canonical_lower) {
        Some(existing) => {
            if group < existing.group {
                existing.group = group;
            }
            if explicit_known_name && !existing.explicit_known_name {
                existing.name = name;
                existing.explicit_known_name = true;
            }
        }
        None => {
            records.insert(
                canonical_lower,
                CandidateRecord {
                    name,
                    group,
                    canonical_exe,
                    explicit_known_name,
                },
            );
        }
    }
}

fn reg_open_read(root: HKEY, subkey: &str) -> Option<RegKey> {
    let wide = wide_null(OsStr::new(subkey))?;
    let mut handle = HKEY::default();
    // SAFETY: Opening an existing registry key with read-only access.
    let err = unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), None, KEY_READ, &mut handle) };
    if err.0 == 0 {
        Some(RegKey(handle))
    } else {
        None
    }
}

fn reg_get_string(key: HKEY, subkey: Option<&str>, value_name: Option<&str>) -> Option<String> {
    let subkey_wide = match subkey {
        Some(text) => Some(wide_null(OsStr::new(text))?),
        None => None,
    };
    let value_wide = match value_name {
        Some(text) => Some(wide_null(OsStr::new(text))?),
        None => None,
    };
    let subkey_ptr = subkey_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));
    let value_ptr = value_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));

    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut bytes = 0u32;
    // SAFETY: Querying required byte length for a string registry value.
    let err = unsafe {
        RegGetValueW(
            key,
            subkey_ptr,
            value_ptr,
            flags,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if err.0 != 0 || bytes == 0 || bytes > 32_768 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let mut out_bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` is at least `out_bytes` bytes long and properly aligned for UTF-16.
    let err = unsafe {
        RegGetValueW(
            key,
            subkey_ptr,
            value_ptr,
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut out_bytes),
        )
    };
    if err.0 != 0 {
        return None;
    }
    let units = (out_bytes as usize) / 2;
    let slice = &buf[..units.min(buf.len())];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    Some(String::from_utf16_lossy(&slice[..end]))
}

fn reg_enum_subkeys(key: HKEY, limit: usize) -> Vec<String> {
    let mut names = Vec::new();
    let mut buf = vec![0u16; 260];
    for index in 0..limit {
        let mut len = buf.len() as u32;
        // SAFETY: Enumerating subkey names from an open read-only registry handle.
        let err = unsafe {
            RegEnumKeyExW(
                key,
                index as u32,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err.0 == 0 && len > 0 {
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
    }
    names
}

fn extract_argv0(command_line: &str) -> Option<PathBuf> {
    let expanded = expand_env_strings(command_line);
    let trimmed = expanded.trim();
    if trimmed.is_empty() {
        return None;
    }
    let wide = wide_null(OsStr::new(trimmed))?;
    let mut argc = 0i32;
    // SAFETY: `wide` is non-empty NUL-terminated UTF-16; returned buffer is freed with `LocalFree`.
    let argv = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut argc) };
    if argv.is_null() {
        return None;
    }
    let first = if argc > 0 {
        // SAFETY: `argv` points to `argc` valid NUL-terminated UTF-16 pointers.
        unsafe { (*argv).to_string().ok() }
    } else {
        None
    };
    // SAFETY: `argv` was allocated by `CommandLineToArgvW` and must be freed via `LocalFree`.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(argv.cast())));
    }
    first.filter(|item| !item.is_empty()).map(PathBuf::from)
}

fn scan_directory_shell(
    root: HKEY,
    records: &mut HashMap<String, CandidateRecord>,
    disallowed_roots: &[String],
) {
    let Some(shell_key) = reg_open_read(root, r"Software\Classes\Directory\shell") else {
        return;
    };
    for verb in reg_enum_subkeys(shell_key.0, 256) {
        let Some(verb_key) = reg_open_read(shell_key.0, &verb) else {
            continue;
        };
        let Some(command) = reg_get_string(verb_key.0, Some("command"), None) else {
            continue;
        };
        let Some(exe_path) = extract_argv0(&command) else {
            continue;
        };
        let label = reg_get_string(verb_key.0, None, Some("MUIVerb"))
            .and_then(|value| clean_display_label(&value))
            .or_else(|| {
                reg_get_string(verb_key.0, None, None).and_then(|value| clean_display_label(&value))
            })
            .or_else(|| clean_display_label(&verb));
        add_candidate(
            records,
            &exe_path,
            label,
            AppGroup::FolderHandlers,
            disallowed_roots,
            false,
        );
    }
}

fn scan_app_paths(
    root: HKEY,
    records: &mut HashMap<String, CandidateRecord>,
    disallowed_roots: &[String],
) {
    let Some(app_paths) =
        reg_open_read(root, r"Software\Microsoft\Windows\CurrentVersion\App Paths")
    else {
        return;
    };
    for subkey in reg_enum_subkeys(app_paths.0, 512) {
        if !subkey.to_ascii_lowercase().ends_with(".exe") {
            continue;
        }
        let Some(raw) = reg_get_string(app_paths.0, Some(&subkey), None) else {
            continue;
        };
        let Some(exe_path) = extract_argv0(&raw) else {
            continue;
        };
        add_candidate(
            records,
            &exe_path,
            None,
            AppGroup::AllApplications,
            disallowed_roots,
            false,
        );
    }
}

fn resolve_lnk_target_readonly(lnk_path: &Path) -> Option<PathBuf> {
    let wide_lnk = wide_null(lnk_path.as_os_str())?;
    // SAFETY: STA COM is initialized by caller; `IPersistFile::Load` + `GetPath` read `.lnk`
    // metadata directly without invoking `IShellLinkW::Resolve` (no network/MSI side effects).
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide_lnk.as_ptr()), STGM_READ).ok()?;
        let mut target = [0u16; 1024];
        link.GetPath(&mut target, ptr::null_mut(), 0).ok()?;
        let end = target.iter().position(|&c| c == 0).unwrap_or(target.len());
        if end == 0 {
            return None;
        }
        let raw = OsString::from_wide(&target[..end]);
        let expanded = expand_env_strings(&raw.to_string_lossy());
        (!expanded.is_empty()).then(|| PathBuf::from(expanded))
    }
}

fn scan_start_menu(records: &mut HashMap<String, CandidateRecord>, disallowed_roots: &[String]) {
    let Some(_com) = StaComGuard::init() else {
        return;
    };

    let mut roots = Vec::new();
    if let Some(app_data) = std::env::var_os("APPDATA") {
        roots.push(
            PathBuf::from(app_data)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(program_data) = std::env::var_os("PROGRAMDATA") {
        roots.push(
            PathBuf::from(program_data)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }

    let mut stack: Vec<(PathBuf, usize)> = roots.into_iter().map(|dir| (dir, 0)).collect();
    let mut visited_links = 0usize;

    while let Some((dir, depth)) = stack.pop() {
        if visited_links >= MAX_START_MENU_LINKS {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if visited_links >= MAX_START_MENU_LINKS {
                break;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            {
                use std::os::windows::fs::MetadataExt;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    continue;
                }
            }
            if meta.is_dir() {
                if depth < MAX_START_MENU_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let is_lnk = path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
            if !is_lnk {
                continue;
            }
            visited_links += 1;
            let Some(target) = resolve_lnk_target_readonly(&path) else {
                continue;
            };
            let label = path
                .file_stem()
                .and_then(OsStr::to_str)
                .and_then(clean_display_label);
            add_candidate(
                records,
                &target,
                label,
                AppGroup::AllApplications,
                disallowed_roots,
                false,
            );
        }
    }
}

fn known_editor_candidates() -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);

    if let Some(ref local) = local_app_data {
        let programs = local.join("Programs");
        for (rel, label) in [
            (r"Microsoft VS Code\Code.exe", "Visual Studio Code"),
            (
                r"Microsoft VS Code Insiders\Code - Insiders.exe",
                "Visual Studio Code - Insiders",
            ),
            (r"VSCodium\VSCodium.exe", "VSCodium"),
            (r"cursor\Cursor.exe", "Cursor"),
            (r"Windsurf\Windsurf.exe", "Windsurf"),
            (r"Zed\Zed.exe", "Zed"),
            (r"Antigravity\Antigravity.exe", "Antigravity"),
            (r"Neovide\neovide.exe", "Neovide"),
        ] {
            out.push((programs.join(rel), label.to_owned()));
        }

        // Bounded scan of JetBrains Toolbox installations (`apps\<tool>\ch-*\*\bin\*.exe`).
        let toolbox_apps = local.join("JetBrains").join("Toolbox").join("apps");
        let mut scanned = 0usize;
        if let Ok(tools) = fs::read_dir(&toolbox_apps) {
            for tool in tools.flatten() {
                if scanned >= MAX_TOOLBOX_ENTRIES {
                    break;
                }
                let Ok(channels) = fs::read_dir(tool.path()) else {
                    continue;
                };
                for channel in channels.flatten() {
                    let Ok(versions) = fs::read_dir(channel.path()) else {
                        continue;
                    };
                    for version in versions.flatten() {
                        let bin_dir = version.path().join("bin");
                        let Ok(bins) = fs::read_dir(&bin_dir) else {
                            continue;
                        };
                        for bin in bins.flatten() {
                            if scanned >= MAX_TOOLBOX_ENTRIES {
                                break;
                            }
                            scanned += 1;
                            let path = bin.path();
                            let name_lower = bin.file_name().to_string_lossy().to_ascii_lowercase();
                            if let Some(label) = known_editor_name(&name_lower) {
                                out.push((path, label.to_owned()));
                            }
                        }
                    }
                }
            }
        }
    }

    for base in [program_files, program_files_x86].into_iter().flatten() {
        for (rel, label) in [
            (r"Microsoft VS Code\Code.exe", "Visual Studio Code"),
            (
                r"Microsoft VS Code Insiders\Code - Insiders.exe",
                "Visual Studio Code - Insiders",
            ),
            (r"VSCodium\VSCodium.exe", "VSCodium"),
            (r"Cursor\Cursor.exe", "Cursor"),
            (r"Windsurf\Windsurf.exe", "Windsurf"),
            (r"Zed\Zed.exe", "Zed"),
            (r"Sublime Text\sublime_text.exe", "Sublime Text"),
            (r"Sublime Text 3\sublime_text.exe", "Sublime Text"),
            (r"Notepad++\notepad++.exe", "Notepad++"),
            (r"Neovide\neovide.exe", "Neovide"),
        ] {
            out.push((base.join(rel), label.to_owned()));
        }
    }

    out
}

fn windows_root_dir() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let path = PathBuf::from(root);
        if path.is_absolute() {
            return Some(path);
        }
    }
    neutral_system_dir().and_then(|sys32| sys32.parent().map(Path::to_path_buf))
}

fn neutral_system_dir() -> Option<PathBuf> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is valid writable UTF-16 storage.
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            let text = String::from_utf16(&buf[..len]).ok()?;
            return Some(PathBuf::from(text));
        }
        buf.resize(len + 1, 0);
    }
}

fn build_launch_command(exe: &Path, folder: &Path, neutral_cwd: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .arg(folder)
        .current_dir(neutral_cwd)
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("NODE_OPTIONS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP.0);
    command
}

pub(crate) fn open_folder(app: &ResolvedApp, path: &Path) -> io::Result<()> {
    let Some(path_str) = path.to_str() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project folder path is not valid UTF-8",
        ));
    };
    let bytes = path_str.as_bytes();
    let is_local_dos_dir =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    if !path.is_absolute()
        || !is_local_dos_dir
        || path_str.starts_with(r"\\")
        || path_str.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project folder path is unsupported",
        ));
    }

    #[cfg(test)]
    let (disallowed, allow_temp) = if app.allow_temp_dirs {
        (Vec::new(), true)
    } else {
        (disallowed_discovery_roots(), false)
    };
    #[cfg(not(test))]
    let (disallowed, allow_temp) = (disallowed_discovery_roots(), false);

    // Re-verify the executable directly on disk right before launching.
    let verified_exe = canonicalize_verified_exe(&app.canonical_exe, &disallowed, allow_temp)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "selected editor executable is no longer valid",
            )
        })?;

    let neutral_cwd = neutral_system_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "could not resolve neutral system directory",
        )
    })?;

    // Shell-free direct process launch with one verified folder argument.
    let _child = build_launch_command(&verified_exe, path, &neutral_cwd).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tempfile::tempdir;

    use super::*;

    fn compile_fixture_exe(dir: &Path, filename: &str) -> PathBuf {
        let src = dir.join("fixture_editor.rs");
        let exe = dir.join(filename);
        fs::write(
            &src,
            r#"
use std::{env, fs};

fn main() {
    let exe = env::current_exe().unwrap();
    let tmp = exe.with_extension("tmp");
    let log = exe.with_extension("log");
    let args: Vec<String> = env::args().skip(1).collect();
    let cwd = env::current_dir().unwrap().to_string_lossy().into_owned();
    let electron = env::var_os("ELECTRON_RUN_AS_NODE").is_some();
    let node_opts = env::var_os("NODE_OPTIONS").is_some();
    let body = format!(
        "ARGC={}\nARG1={}\nCWD={}\nELECTRON={}\nNODE_OPTS={}\n",
        args.len(),
        args.first().map(String::as_str).unwrap_or(""),
        cwd,
        electron,
        node_opts
    );
    fs::write(&tmp, body).unwrap();
    fs::rename(&tmp, &log).unwrap();
}
"#,
        )
        .unwrap();
        let output = Command::new("rustc")
            .arg("--edition=2024")
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .output()
            .expect("rustc must be available to compile fixture executable");
        assert!(
            output.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        exe
    }

    #[test]
    fn installed_catalog_discovers_file_explorer_and_excludes_shells() {
        let catalog = AppCatalog::installed();
        let entries = catalog.into_entries();
        assert!(
            entries.iter().any(|entry| entry.name == "File Explorer"
                && entry.group == AppGroup::FolderHandlers
                && entry.id.starts_with("windows:explorer:")),
            "expected File Explorer in installed Windows catalog: {entries:?}"
        );
        for entry in &entries {
            assert!(
                !entry.id.starts_with("windows:cmd:")
                    && !entry.id.starts_with("windows:powershell:")
                    && !entry.id.starts_with("windows:pwsh:")
                    && !entry.id.starts_with("windows:rundll32:"),
                "shell/host leaked into catalog: {entry:?}"
            );
        }
    }

    #[test]
    fn rejects_scripts_shells_uninstallers_unc_and_temp_in_production_mode() {
        let dir = tempdir().unwrap();
        let cmd_script = dir.path().join("fake-editor.cmd");
        let bat_script = dir.path().join("fake-editor.bat");
        let ps1_script = dir.path().join("fake-editor.ps1");
        let uninstaller = dir.path().join("unins000.exe");
        let normal_exe = dir.path().join("custom-editor.exe");
        for path in [
            &cmd_script,
            &bat_script,
            &ps1_script,
            &uninstaller,
            &normal_exe,
        ] {
            fs::write(path, b"MZ").unwrap();
        }

        // Production mode rejects everything under %TEMP% and scripts/uninstallers/shells/UNC.
        let prod_disallowed = disallowed_discovery_roots();
        assert!(canonicalize_verified_exe(&cmd_script, &prod_disallowed, false).is_none());
        assert!(canonicalize_verified_exe(&bat_script, &prod_disallowed, false).is_none());
        assert!(canonicalize_verified_exe(&ps1_script, &prod_disallowed, false).is_none());
        assert!(canonicalize_verified_exe(&uninstaller, &prod_disallowed, false).is_none());
        assert!(canonicalize_verified_exe(&normal_exe, &prod_disallowed, false).is_none());
        assert!(
            canonicalize_verified_exe(
                Path::new(r"\\server\share\Code.exe"),
                &prod_disallowed,
                false
            )
            .is_none()
        );
        assert!(
            canonicalize_verified_exe(
                Path::new(r"C:\Windows\System32\cmd.exe"),
                &prod_disallowed,
                false
            )
            .is_none()
        );
        assert!(
            canonicalize_verified_exe(
                Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
                &prod_disallowed,
                false
            )
            .is_none()
        );
        assert!(
            canonicalize_verified_exe(
                Path::new(r"C:\Windows\System32\rundll32.exe"),
                &prod_disallowed,
                false
            )
            .is_none()
        );

        // Even with allow_temp_dirs = true, scripts and uninstallers are still rejected.
        assert!(canonicalize_verified_exe(&cmd_script, &[], true).is_none());
        assert!(canonicalize_verified_exe(&uninstaller, &[], true).is_none());
        assert!(canonicalize_verified_exe(&normal_exe, &[], true).is_some());
    }

    #[test]
    fn deduplicates_case_insensitively_and_generates_stable_ids() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("Code.exe");
        fs::write(&exe, b"MZ").unwrap();
        let upper_variant = PathBuf::from(exe.to_string_lossy().to_uppercase());

        let catalog = AppCatalog::from_test_candidates(vec![
            (
                exe.clone(),
                Some("Open with &Code".into()),
                AppGroup::FolderHandlers,
            ),
            (
                upper_variant,
                Some("Code".into()),
                AppGroup::AllApplications,
            ),
        ]);
        let entries = catalog.into_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Visual Studio Code");
        assert_eq!(entries[0].group, AppGroup::Editors);
        assert!(entries[0].id.starts_with("windows:code:"));
        assert_eq!(entries[0].id.len(), "windows:code:".len() + 16);

        let second = AppCatalog::from_test_candidates(vec![(exe, None, AppGroup::Editors)]);
        assert_eq!(second.into_entries()[0].id, entries[0].id);
    }

    #[test]
    fn shell_free_launch_passes_tricky_folder_intact_uses_neutral_cwd_and_scrubs_env() {
        let dir = tempdir().unwrap();
        let fixture_exe = compile_fixture_exe(dir.path(), "my-editor.exe");
        let project_dir = dir.path().join("Proj -tools & calc --help");
        fs::create_dir(&project_dir).unwrap();

        let catalog = AppCatalog::from_test_candidates(vec![(
            fixture_exe.clone(),
            Some("Fixture Editor".into()),
            AppGroup::Editors,
        )]);
        let id = catalog.into_entries()[0].id.clone();

        // Rebuild catalog so we can resolve and launch.
        let catalog = AppCatalog::from_test_candidates(vec![(
            fixture_exe.clone(),
            Some("Fixture Editor".into()),
            AppGroup::Editors,
        )]);
        let app = catalog.resolve(&id).expect("fixture app must resolve");

        // Verify env scrubbing on the constructed Command directly.
        let neutral = neutral_system_dir().unwrap();
        let cmd = build_launch_command(&fixture_exe, &project_dir, &neutral);
        let removed: Vec<_> = cmd
            .get_envs()
            .filter_map(|(k, v)| v.is_none().then_some(k.to_string_lossy().into_owned()))
            .collect();
        assert!(removed.contains(&"ELECTRON_RUN_AS_NODE".to_owned()));
        assert!(removed.contains(&"NODE_OPTIONS".to_owned()));

        open_folder(app, &project_dir).expect("shell-free launch must succeed");

        let log_path = fixture_exe.with_extension("log");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !log_path.exists() {
            assert!(
                Instant::now() < deadline,
                "fixture editor never wrote log at {}",
                log_path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let content = fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("ARGC=1\n"), "unexpected argv: {content}");
        assert!(
            content.contains(&format!("ARG1={}\n", project_dir.display())),
            "project folder mangled or split: {content}"
        );
        assert!(
            content.to_ascii_lowercase().contains(&format!(
                "cwd={}\n",
                neutral.to_string_lossy().to_ascii_lowercase()
            )),
            "CWD was not neutral System32: {content}"
        );
        assert!(content.contains("ELECTRON=false\n"), "{content}");
        assert!(content.contains("NODE_OPTS=false\n"), "{content}");
    }
}
