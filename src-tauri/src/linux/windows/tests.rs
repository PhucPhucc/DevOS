use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND},
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_READ, KEY_WRITE, REG_DWORD,
                REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
                RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
            },
            Services::{
                SERVICE_CONTINUE_PENDING, SERVICE_PAUSE_PENDING, SERVICE_PAUSED, SERVICE_RUNNING,
                SERVICE_START_PENDING, SERVICE_STOP_PENDING, SERVICE_STOPPED,
            },
        },
    },
    core::{Error as WinError, PCWSTR},
};

use super::{
    InventoryIssue,
    os::{
        DistributionReading, HostPlatform, WindowsFeatureState, WslStatus, has_wsl_distro_subkey,
        normalize_windows_product_name, read_dword_feature_flag, read_os_info,
    },
    packages::{PackageReading, WindowsPackageSource, list_packages, read_uninstall_hive},
    registry::{map_win32_code, map_win32_error, open_key, wide_null},
    units::{
        UnitScope, format_hosting_kind, format_service_state, format_startup_mode, list_units,
        read_startup_states, strip_user_service_luid_suffix,
    },
};

struct TempHkcuKey {
    subkey_path: String,
    handle: HKEY,
}

impl TempHkcuKey {
    fn create(prefix: &str) -> Self {
        let subkey_path = format!(
            r"Software\DevOS_Phase14_{prefix}_{}",
            Uuid::new_v4().simple()
        );
        let handle = create_subkey(HKEY_CURRENT_USER, &subkey_path);
        Self {
            subkey_path,
            handle,
        }
    }

    fn subkey(&self, name: &str) -> OwnedTestKey {
        OwnedTestKey(create_subkey(self.handle, name))
    }
}

impl Drop for TempHkcuKey {
    fn drop(&mut self) {
        // SAFETY: Closing and deleting our isolated temporary test key under `HKCU\Software`.
        unsafe {
            let _ = RegCloseKey(self.handle);
            if let Some(wide) = wide_null(&self.subkey_path) {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()));
            }
        }
    }
}

struct OwnedTestKey(HKEY);

impl Drop for OwnedTestKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created via `RegCreateKeyExW`.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn create_subkey(root: HKEY, subkey: &str) -> HKEY {
    let wide = wide_null(subkey).expect("valid subkey name");
    let mut handle = HKEY::default();
    // SAFETY: Creating an isolated temporary test key in HKCU.
    let err = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(wide.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS | KEY_WRITE,
            None,
            &mut handle,
            None,
        )
    };
    assert_eq!(err.0, 0, "RegCreateKeyExW failed for {subkey}: {err:?}");
    handle
}

fn set_string(key: HKEY, name: &str, value: &str, kind: REG_VALUE_TYPE) {
    let name_wide = wide_null(name).expect("valid value name");
    let value_wide = wide_null(value).expect("valid string value");
    let bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(value_wide.as_ptr().cast::<u8>(), value_wide.len() * 2)
    };
    // SAFETY: Writing NUL-terminated UTF-16 test value into temporary HKCU key.
    let err = unsafe { RegSetValueExW(key, PCWSTR(name_wide.as_ptr()), None, kind, Some(bytes)) };
    assert_eq!(err.0, 0, "RegSetValueExW failed for {name}: {err:?}");
}

fn set_dword(key: HKEY, name: &str, value: u32) {
    let name_wide = wide_null(name).expect("valid value name");
    let bytes = value.to_le_bytes();
    // SAFETY: Writing 4-byte REG_DWORD test value into temporary HKCU key.
    let err = unsafe {
        RegSetValueExW(
            key,
            PCWSTR(name_wide.as_ptr()),
            None,
            REG_DWORD,
            Some(&bytes),
        )
    };
    assert_eq!(err.0, 0, "RegSetValueExW failed for {name}: {err:?}");
}

#[test]
fn normalizes_windows_11_product_name_for_build_22000_and_above() {
    assert_eq!(
        normalize_windows_product_name("Windows 10 Pro", Some(22_000)),
        "Windows 11 Pro"
    );
    assert_eq!(
        normalize_windows_product_name("Windows 10 Home Single Language", Some(26_300)),
        "Windows 11 Home Single Language"
    );
    assert_eq!(
        normalize_windows_product_name("Windows 10", Some(26_100)),
        "Windows 11"
    );
    assert_eq!(
        normalize_windows_product_name("Microsoft Windows 10 Enterprise", Some(22_631)),
        "Microsoft Windows 11 Enterprise"
    );
    assert_eq!(
        normalize_windows_product_name("Windows 10 Pro", Some(19_045)),
        "Windows 10 Pro"
    );
    assert_eq!(
        normalize_windows_product_name("Windows 10 Pro", None),
        "Windows 10 Pro"
    );
    assert_eq!(
        normalize_windows_product_name("Windows 11 Pro", Some(26_300)),
        "Windows 11 Pro"
    );
    assert_eq!(
        normalize_windows_product_name("Windows Server 2025", Some(26_100)),
        "Windows Server 2025"
    );
}

#[test]
fn maps_win32_access_denied_and_missing_errors_truthfully() {
    assert_eq!(
        map_win32_code(ERROR_ACCESS_DENIED),
        InventoryIssue::PermissionDenied
    );
    assert_eq!(
        map_win32_code(ERROR_FILE_NOT_FOUND),
        InventoryIssue::SourceMissing
    );
    assert_eq!(
        map_win32_code(ERROR_PATH_NOT_FOUND),
        InventoryIssue::SourceMissing
    );
    assert_eq!(
        map_win32_error(&WinError::from(ERROR_ACCESS_DENIED)),
        InventoryIssue::PermissionDenied
    );
    assert_eq!(
        map_win32_error(&WinError::from(ERROR_FILE_NOT_FOUND)),
        InventoryIssue::SourceMissing
    );
}

#[test]
fn strips_per_user_service_luid_suffix_only_for_hex_luids() {
    assert_eq!(
        strip_user_service_luid_suffix("cbdhsvc_4ab12"),
        Some("cbdhsvc")
    );
    assert_eq!(
        strip_user_service_luid_suffix("OneSyncSvc_1A2B3C4D"),
        Some("OneSyncSvc")
    );
    assert_eq!(
        strip_user_service_luid_suffix("CDPUserSvc_0f9e"),
        Some("CDPUserSvc")
    );
    assert_eq!(strip_user_service_luid_suffix("edgeupdate_service"), None);
    assert_eq!(strip_user_service_luid_suffix("Spooler"), None);
    assert_eq!(strip_user_service_luid_suffix("_4ab12"), None);
    assert_eq!(strip_user_service_luid_suffix("svc_"), None);
    assert_eq!(
        strip_user_service_luid_suffix("svc_0123456789abcdef0"),
        None
    );
}

#[test]
fn formats_scm_hosting_kinds_states_and_startup_modes() {
    // User service flags including `SERVICE_USERSERVICE_INSTANCE` (`0x80`).
    assert_eq!(format_hosting_kind(0x0000_0050), "user-own");
    assert_eq!(format_hosting_kind(0x0000_00D0), "user-own");
    assert_eq!(format_hosting_kind(0x0000_0060), "user-shared");
    assert_eq!(format_hosting_kind(0x0000_00E0), "user-shared");
    // System service flags including `SERVICE_INTERACTIVE_PROCESS` (`0x100`).
    assert_eq!(format_hosting_kind(0x0000_0010), "own-process");
    assert_eq!(format_hosting_kind(0x0000_0110), "own-process");
    assert_eq!(format_hosting_kind(0x0000_0020), "shared-process");
    assert_eq!(format_hosting_kind(0x0000_0120), "shared-process");

    assert_eq!(format_service_state(SERVICE_RUNNING), "running");
    assert_eq!(format_service_state(SERVICE_STOPPED), "stopped");
    assert_eq!(format_service_state(SERVICE_START_PENDING), "starting");
    assert_eq!(format_service_state(SERVICE_STOP_PENDING), "stopping");
    assert_eq!(format_service_state(SERVICE_PAUSED), "paused");
    assert_eq!(format_service_state(SERVICE_PAUSE_PENDING), "pausing");
    assert_eq!(format_service_state(SERVICE_CONTINUE_PENDING), "continuing");

    assert_eq!(format_startup_mode(2, true), Some("automatic (delayed)"));
    assert_eq!(format_startup_mode(2, false), Some("automatic"));
    assert_eq!(format_startup_mode(3, false), Some("manual"));
    assert_eq!(format_startup_mode(4, false), Some("disabled"));
    assert_eq!(format_startup_mode(99, false), None);
}

#[test]
fn reads_uninstall_registry_fixture_filtering_system_components_escaping_bidi_noexpand_and_capping()
{
    let root = TempHkcuKey::create("Uninstall");

    // 1. Valid app with bidi/control escape and REG_EXPAND_SZ literal `%USERNAME%`.
    let app1 = root.subkey("AppOne");
    set_string(app1.0, "DisplayName", "Alpha\u{202e}App", REG_SZ);
    set_string(app1.0, "DisplayVersion", "1.2.3", REG_SZ);
    set_string(app1.0, "Publisher", "%USERNAME% Corp", REG_EXPAND_SZ);
    set_string(app1.0, "UninstallString", r"C:\evil\unins000.exe", REG_SZ);

    // 2. Duplicate of AppOne -> should deduplicate.
    let app1_dup = root.subkey("AppOneDup");
    set_string(app1_dup.0, "DisplayName", "Alpha\u{202e}App", REG_SZ);
    set_string(app1_dup.0, "DisplayVersion", "1.2.3", REG_SZ);
    set_string(app1_dup.0, "Publisher", "%USERNAME% Corp", REG_EXPAND_SZ);

    // 3. SystemComponent == 1 -> must be filtered out.
    let sys_comp = root.subkey("HiddenSystemComp");
    set_string(sys_comp.0, "DisplayName", "Hidden Runtime", REG_SZ);
    set_dword(sys_comp.0, "SystemComponent", 1);

    // 4. Whitespace-only DisplayName -> must be filtered out.
    let blank = root.subkey("BlankName");
    set_string(blank.0, "DisplayName", "   \t  ", REG_SZ);

    // 5. Missing DisplayName -> must be filtered out.
    let nameless = root.subkey("MissingName");
    set_string(nameless.0, "DisplayVersion", "9.9.9", REG_SZ);

    // 6. Oversized DisplayName (> 256 chars) -> truncated to <= 256 chars.
    let long_app = root.subkey("LongName");
    set_string(long_app.0, "DisplayName", &"Z".repeat(400), REG_SZ);

    let PackageReading::Ready { packages } = read_uninstall_hive(
        HKEY_CURRENT_USER,
        &root.subkey_path,
        KEY_READ,
        Some("x86_64"),
        false,
        100,
    ) else {
        panic!("expected ready reading from HKCU fixture");
    };

    assert_eq!(packages.len(), 2);
    assert_eq!(packages[0].name, "Alpha\\u{202e}App");
    assert_eq!(packages[0].version.as_deref(), Some("1.2.3"));
    // Literal `%USERNAME%` preserved — never expanded!
    assert_eq!(packages[0].branch.as_deref(), Some("%USERNAME% Corp"));
    assert_eq!(packages[0].architecture.as_deref(), Some("x86_64"));

    assert_eq!(packages[1].name.len(), 256);
    assert!(packages[1].name.chars().all(|c| c == 'Z'));

    // Exceeding row cap returns LimitReached.
    let capped = read_uninstall_hive(
        HKEY_CURRENT_USER,
        &root.subkey_path,
        KEY_READ,
        Some("x86_64"),
        false,
        1,
    );
    assert!(matches!(
        capped,
        PackageReading::Unavailable {
            issue: InventoryIssue::LimitReached
        }
    ));

    // Missing root key with `missing_is_empty = true` yields empty Ready list.
    let missing_ok = read_uninstall_hive(
        HKEY_CURRENT_USER,
        &format!(
            r"Software\DevOS_Phase14_Missing_{}",
            Uuid::new_v4().simple()
        ),
        KEY_READ,
        None,
        true,
        100,
    );
    assert!(matches!(missing_ok, PackageReading::Ready { packages } if packages.is_empty()));
}

#[test]
fn reads_startup_states_with_user_template_fallback_override_and_missing_root_issue() {
    let root = TempHkcuKey::create("Services");

    let delayed = root.subkey("DelayedSvc");
    set_dword(delayed.0, "Start", 2);
    set_dword(delayed.0, "DelayedAutoStart", 1);

    let auto = root.subkey("AutoSvc");
    set_dword(auto.0, "Start", 2);

    let template = root.subkey("OneSyncSvc");
    set_dword(template.0, "Start", 3);

    // Instance subkey exists without a `Start` value -> must fall back to template `OneSyncSvc`.
    let _instance_no_start = root.subkey("OneSyncSvc_4ab12");

    // Another per-user service whose instance explicitly overrides template to `disabled`.
    let tpl2 = root.subkey("ClipSvc");
    set_dword(tpl2.0, "Start", 2);
    let inst2 = root.subkey("ClipSvc_dead1");
    set_dword(inst2.0, "Start", 4);

    let names = vec![
        "DelayedSvc".to_owned(),
        "AutoSvc".to_owned(),
        "OneSyncSvc_4ab12".to_owned(),
        "OneSyncSvc_99ff".to_owned(),
        "ClipSvc_dead1".to_owned(),
    ];

    let opened = open_key(HKEY_CURRENT_USER, &root.subkey_path, KEY_READ);
    let (states, issue) = read_startup_states(opened, &names);
    assert_eq!(issue, None);
    assert_eq!(
        states.get("DelayedSvc").map(String::as_str),
        Some("automatic (delayed)")
    );
    assert_eq!(states.get("AutoSvc").map(String::as_str), Some("automatic"));
    assert_eq!(
        states.get("OneSyncSvc_4ab12").map(String::as_str),
        Some("manual")
    );
    assert_eq!(
        states.get("OneSyncSvc_99ff").map(String::as_str),
        Some("manual")
    );
    assert_eq!(
        states.get("ClipSvc_dead1").map(String::as_str),
        Some("disabled")
    );

    // When parent Services root fails to open (e.g. ERROR_ACCESS_DENIED), return empty states + issue.
    let (denied_states, denied_issue) = read_startup_states(Err(ERROR_ACCESS_DENIED), &names);
    assert!(denied_states.is_empty());
    assert_eq!(denied_issue, Some(InventoryIssue::PermissionDenied));
}

#[test]
fn reads_feature_flags_and_wsl_distro_subkeys_from_registry_fixture() {
    let root = TempHkcuKey::create("Env");
    set_dword(root.handle, "EnabledFlag", 1);
    set_dword(root.handle, "DisabledFlag", 0);
    set_dword(root.handle, "WeirdFlag", 7);

    assert_eq!(
        read_dword_feature_flag(HKEY_CURRENT_USER, &root.subkey_path, "EnabledFlag"),
        WindowsFeatureState::Enabled
    );
    assert_eq!(
        read_dword_feature_flag(HKEY_CURRENT_USER, &root.subkey_path, "DisabledFlag"),
        WindowsFeatureState::Disabled
    );
    assert_eq!(
        read_dword_feature_flag(HKEY_CURRENT_USER, &root.subkey_path, "MissingFlag"),
        WindowsFeatureState::Disabled
    );
    assert_eq!(
        read_dword_feature_flag(HKEY_CURRENT_USER, &root.subkey_path, "WeirdFlag"),
        WindowsFeatureState::Unknown
    );
    assert_eq!(
        read_dword_feature_flag(
            HKEY_CURRENT_USER,
            &format!(r"Software\DevOS_Phase14_NoKey_{}", Uuid::new_v4().simple()),
            "AnyFlag"
        ),
        WindowsFeatureState::Disabled
    );

    // Lxss fixture: empty -> false; AppxInstallerCache only -> false; distro GUID -> true.
    let lxss = TempHkcuKey::create("Lxss");
    assert!(!has_wsl_distro_subkey(lxss.handle));
    let _cache = lxss.subkey("AppxInstallerCache");
    assert!(!has_wsl_distro_subkey(lxss.handle));
    let distro = lxss.subkey("{11111111-2222-3333-4444-555555555555}");
    set_string(distro.0, "DistributionName", "Fedora", REG_SZ);
    assert!(has_wsl_distro_subkey(lxss.handle));
}

#[test]
fn reads_live_windows_os_info_packages_and_scm_services_without_pii() {
    let os_info = read_os_info();
    assert_eq!(os_info.platform, HostPlatform::Windows);
    assert!(os_info.sampled_at.ends_with('Z'));
    assert!(
        matches!(
            &os_info.distribution,
            DistributionReading::Ready { name, .. } if name.contains("Windows")
        ),
        "unexpected host distribution: {:?}",
        os_info.distribution
    );
    assert!(
        os_info
            .kernel_release
            .as_deref()
            .is_some_and(|v| v.starts_with("10.0.")),
        "unexpected kernel_release: {:?}",
        os_info.kernel_release
    );
    assert_eq!(os_info.architecture.as_deref(), Some("x86_64"));
    let env = os_info
        .windows_environment
        .expect("windows_environment populated");
    assert!(matches!(
        env.wsl_status,
        WslStatus::Configured | WslStatus::Installed | WslStatus::NotInstalled
    ));

    let serialized = serde_json::to_string(&os_info).unwrap();
    for forbidden in [
        "RegisteredOwner",
        "RegisteredOrganization",
        "ProductId",
        "DigitalProductId",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "unexpected PII field {forbidden}"
        );
    }

    let inventory = tauri::async_runtime::block_on(list_packages());
    let sources = inventory
        .windows_sources
        .as_ref()
        .expect("windows_sources populated");
    assert_eq!(sources.len(), 3);
    assert_eq!(sources[0].source, WindowsPackageSource::WinUser);
    assert_eq!(sources[1].source, WindowsPackageSource::WinSystem64);
    assert_eq!(sources[2].source, WindowsPackageSource::WinSystem32);
    assert!(
        matches!(&sources[1].reading, PackageReading::Ready { packages } if !packages.is_empty()),
        "expected non-empty WinSystem64 packages on Windows 11 host: {:?}",
        sources[1].reading
    );

    let user_inv = list_units(UnitScope::User).expect("list_units(User) on standard user host");
    assert!(user_inv.sampled_at.ends_with('Z'));
    assert_eq!(user_inv.runtime_issue, None);
    for unit in &user_inv.units {
        let rt = unit.runtime.as_ref().expect("runtime populated");
        assert!(
            matches!(rt.load_state.as_str(), "user-own" | "user-shared"),
            "unexpected user hosting kind {} on {}",
            rt.load_state,
            unit.name
        );
    }

    let sys_inv = list_units(UnitScope::System).expect("list_units(System) on standard user host");
    assert!(sys_inv.sampled_at.ends_with('Z'));
    assert_eq!(sys_inv.runtime_issue, None);
    assert_eq!(sys_inv.unit_files_issue, None);
    assert!(
        !sys_inv.units.is_empty(),
        "expected non-empty system SCM services on Windows 11 host"
    );
    for unit in &sys_inv.units {
        let rt = unit.runtime.as_ref().expect("runtime populated");
        assert!(
            matches!(rt.load_state.as_str(), "own-process" | "shared-process"),
            "unexpected system hosting kind {} on {}",
            rt.load_state,
            unit.name
        );
    }
}
