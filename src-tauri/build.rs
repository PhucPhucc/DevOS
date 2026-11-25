fn main() {
    println!("cargo:rerun-if-changed=migrations");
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
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("failed to build the DevOS Tauri manifest");
}
