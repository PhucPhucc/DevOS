const WINDOWS_APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}" />
    </application>
  </compatibility>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=migrations");
    #[cfg(windows)]
    {
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-tests=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
    let manifest = tauri_build::AppManifest::new().commands(&[
        "get_capabilities",
        "get_settings",
        "update_settings",
        "register_project",
        "list_projects",
        "reverify_project",
        "remove_project",
        "get_git_status",
        "list_editor_apps",
        "open_editor_once",
        "open_editor_and_remember",
        "open_saved_editor",
        "get_system_snapshot",
        "set_system_monitoring",
        "read_system_monitor",
        "signal_system_process",
        "watch_window_visibility",
        "list_listeners",
        "get_listener_counts",
        "get_listener_processes",
        "list_service_definitions",
        "suggest_project_scripts",
        "create_service_definition",
        "update_service_definition",
        "approve_service_definition",
        "delete_service_definition",
        "start_service",
        "stop_service",
        "force_stop_service",
        "list_service_runs",
        "get_service_run_logs",
        "list_containers",
        "get_container_details",
        "container_action",
        "get_container_logs",
        "get_os_info",
        "list_packages",
        "list_units",
        "user_unit_action",
        "preview_config_change",
        "list_config_backups",
        "create_config_backup",
        "preview_config_restore",
        "restore_config_backup",
        "list_profiles",
        "create_profile",
        "update_profile",
        "delete_profile",
        "preview_profile",
        "run_profile",
        "get_profile_run",
        "cancel_profile",
    ]);
    let attributes = tauri_build::Attributes::new()
        .app_manifest(manifest)
        .windows_attributes(
            tauri_build::WindowsAttributes::new().app_manifest(WINDOWS_APP_MANIFEST),
        );
    tauri_build::try_build(attributes).expect("failed to build the DevOS Tauri manifest");
}
