fn main() {
    println!("cargo:rerun-if-changed=migrations");
    let manifest = tauri_build::AppManifest::new().commands(&[
        "get_capabilities",
        "get_settings",
        "update_settings",
        "register_project",
        "list_projects",
        "remove_project",
        "get_git_status",
        "launch_editor",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("failed to build the DevOS Tauri manifest");
}
