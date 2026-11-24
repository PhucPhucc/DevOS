use devos::{
    commands,
    repositories::settings::{SettingsError, SettingsRepository},
    services::ServiceSupervisor,
    webview,
};
use serde_json::{Value, json};
use tauri::{
    App, Manager, WebviewWindow, WebviewWindowBuilder,
    async_runtime::block_on,
    ipc::{CallbackFn, InvokeBody},
    test::{INVOKE_KEY, MockRuntime, get_ipc_response, mock_builder},
    utils::config::AppDirectoriesOverride,
    webview::InvokeRequest,
};

const APP_ORIGIN: &str = "tauri://localhost/";

fn app(temporary: &tempfile::TempDir) -> App<MockRuntime> {
    let mut context = tauri::generate_context!();
    context.config_mut().app.app_directories_override = Some(AppDirectoriesOverride::Root(
        temporary.path().join("webview-data"),
    ));
    let app = commands::register(mock_builder()).build(context).unwrap();
    webview::build_main_window(&app).unwrap();
    app
}

fn invoke(
    window: &WebviewWindow<MockRuntime>,
    cmd: &str,
    url: &str,
    body: Value,
) -> Result<Value, Value> {
    get_ipc_response(
        window,
        InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.into(),
        },
    )
    .map(|response| response.deserialize().unwrap())
}

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/ipc/settings.json")).unwrap()
}

#[test]
fn main_webview_reads_and_commits_settings() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();
    let fixture = fixtures();

    assert_eq!(
        invoke(&main, "get_capabilities", APP_ORIGIN, json!({})).unwrap(),
        fixture["available"]
    );
    assert_eq!(
        invoke(&main, "get_settings", APP_ORIGIN, json!({})).unwrap(),
        fixture["defaults"]
    );
    let saved = invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"motionPreference": "reduced"}),
    )
    .unwrap();
    assert_eq!(saved["motionPreference"], "reduced");
    assert!(saved["updatedAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        invoke(&main, "get_settings", APP_ORIGIN, json!({})).unwrap(),
        saved
    );
}

#[test]
fn invalid_enum_and_extra_fields_leave_defaults_unchanged() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();
    let fixture = fixtures();

    for input in [
        json!({"motionPreference": "invalid"}),
        json!({"motionPreference": "reduced", "extra": true}),
        json!({}),
        json!([]),
    ] {
        assert_eq!(
            invoke(&main, "update_settings", APP_ORIGIN, input).unwrap_err(),
            fixture["invalidInput"]
        );
    }
    for cmd in ["get_settings", "get_capabilities"] {
        assert_eq!(
            invoke(&main, cmd, APP_ORIGIN, json!({"extra": true})).unwrap_err(),
            fixture["invalidInput"]
        );
    }
    assert_eq!(
        invoke(&main, "get_settings", APP_ORIGIN, json!({})).unwrap(),
        fixture["defaults"]
    );
}

#[test]
fn scoped_manifest_blocks_other_webviews_and_remote_origins() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    let ungranted = WebviewWindowBuilder::new(&app, "ungranted", Default::default())
        .build()
        .unwrap();

    for (cmd, body) in [
        ("get_capabilities", json!({})),
        ("get_system_snapshot", json!({})),
        ("list_listeners", json!({})),
        ("get_listener_counts", json!({})),
        ("get_listener_processes", json!({})),
        ("get_settings", json!({})),
        ("update_settings", json!({"motionPreference": "reduced"})),
        ("register_project", json!({})),
        ("list_projects", json!({})),
        ("reverify_project", json!({"projectId": uuid::Uuid::nil()})),
        ("remove_project", json!({"projectId": uuid::Uuid::nil()})),
        ("get_git_status", json!({"projectId": uuid::Uuid::nil()})),
        ("list_editor_apps", json!({"projectId": uuid::Uuid::nil()})),
        ("open_saved_editor", json!({"projectId": uuid::Uuid::nil()})),
        (
            "open_editor_once",
            json!({"projectId": uuid::Uuid::nil(), "appId": "fixture.desktop"}),
        ),
        (
            "open_editor_and_remember",
            json!({"projectId": uuid::Uuid::nil(), "appId": "fixture.desktop"}),
        ),
        ("list_service_definitions", json!({})),
        (
            "suggest_project_scripts",
            json!({"projectId": uuid::Uuid::nil()}),
        ),
        (
            "create_service_definition",
            json!({
                "projectId": uuid::Uuid::nil(),
                "name": "Dev",
                "executable": "bun",
                "args": ["run", "dev"],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null
            }),
        ),
        (
            "update_service_definition",
            json!({
                "serviceId": uuid::Uuid::nil(),
                "name": "Dev",
                "executable": "bun",
                "args": ["run", "dev"],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null
            }),
        ),
        (
            "approve_service_definition",
            json!({"serviceId": uuid::Uuid::nil()}),
        ),
        (
            "delete_service_definition",
            json!({"serviceId": uuid::Uuid::nil()}),
        ),
        ("start_service", json!({"serviceId": uuid::Uuid::nil()})),
        ("stop_service", json!({"runId": uuid::Uuid::nil()})),
        ("force_stop_service", json!({"runId": uuid::Uuid::nil()})),
        ("list_service_runs", json!({})),
        ("get_service_run_logs", json!({"runId": uuid::Uuid::nil()})),
    ] {
        for (view, url) in [
            (&ungranted, APP_ORIGIN),
            (&main, "https://example.invalid/"),
        ] {
            let reason = invoke(view, cmd, url, body.clone()).unwrap_err();
            let denial = reason
                .as_str()
                .expect("Tauri should block the invoke before the handler");
            assert!(denial.contains("not allowed"), "{denial}");
        }
    }
    assert!(invoke(&main, "plugin:event|listen", APP_ORIGIN, json!({})).is_err());
    assert!(invoke(&main, "plugin:dialog|open", APP_ORIGIN, json!({})).is_err());
}

#[test]
fn listener_commands_reject_unexpected_fields_and_counts_are_a_distinct_response() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    for command in [
        "list_listeners",
        "get_listener_counts",
        "get_listener_processes",
    ] {
        for body in [
            json!({"path": "/proc"}),
            json!({"command": "ss"}),
            json!({"includeOwners": true}),
            json!([]),
        ] {
            assert_eq!(
                invoke(&main, command, APP_ORIGIN, body).unwrap_err()["code"],
                "INVALID_INPUT"
            );
        }
    }

    let inventory = invoke(&main, "list_listeners", APP_ORIGIN, json!({})).unwrap();
    let counts = invoke(&main, "get_listener_counts", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(inventory["tables"], counts["tables"]);
    assert_eq!(inventory["sampledAt"], counts["sampledAt"]);
    assert!(inventory["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert!(inventory["listeners"].is_array());
    assert!(counts.get("listeners").is_none());
    assert!(counts.get("processes").is_none());
    assert_eq!(
        invoke(&main, "get_listener_processes", APP_ORIGIN, json!({})).unwrap_err()["code"],
        "UNAVAILABLE"
    );
}

#[test]
fn snapshot_ipc_returns_typed_metrics_and_rejects_unexpected_fields() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    for body in [
        json!({"path": "/other"}),
        json!({"command": "echo"}),
        json!([]),
    ] {
        assert_eq!(
            invoke(&main, "get_system_snapshot", APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT"
        );
    }

    let snapshot = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    assert!(snapshot["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert!(snapshot["cpu"]["usagePercent"].is_null());
    match snapshot["cpu"]["status"].as_str().unwrap() {
        "initializing" => assert!(snapshot["cpu"]["issue"].is_null()),
        "unavailable" => assert_eq!(snapshot["cpu"]["issue"]["source"], "cpu"),
        other => panic!("unexpected first CPU state {other}"),
    }
    match snapshot["memory"]["status"].as_str().unwrap() {
        "ready" => assert_eq!(
            snapshot["memory"]["totalBytes"].as_u64().unwrap(),
            snapshot["memory"]["usedBytes"].as_u64().unwrap()
                + snapshot["memory"]["availableBytes"].as_u64().unwrap(),
        ),
        "unavailable" => assert_eq!(snapshot["memory"]["issue"]["source"], "memory"),
        other => panic!("unexpected memory state {other}"),
    }
}

#[test]
fn workspace_requests_reject_caller_paths_and_report_native_rows() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let folder = temporary.path().join("fixture %s & project");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("package.json"), "fixture").unwrap();
    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let (_, project) = block_on(repository.projects().register(folder.clone())).unwrap();
    let project = serde_json::to_value(project).unwrap();
    let supervisor = block_on(ServiceSupervisor::open(
        &app_data,
        repository.pool().clone(),
    ));
    assert!(app.manage(supervisor));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    let listing = invoke(&main, "list_projects", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(listing, json!({"projects": [project]}));
    assert_eq!(
        listing["projects"][0]["canonicalPath"],
        folder.to_str().unwrap()
    );
    assert_eq!(listing["projects"][0]["rootState"], "available");
    assert_eq!(listing["projects"][0]["canReverify"], false);
    assert_eq!(listing["projects"][0]["manifests"], json!(["package.json"]));

    for (command, request) in [
        ("register_project", json!({"canonicalPath": folder})),
        ("list_projects", json!({"canonicalPath": folder})),
        (
            "reverify_project",
            json!({"projectId": project["id"], "path": folder}),
        ),
        ("reverify_project", json!({"projectId": 0})),
        (
            "get_git_status",
            json!({"projectId": project["id"], "path": folder}),
        ),
        ("remove_project", json!({"projectId": 0})),
        (
            "remove_project",
            json!({"projectId": uuid::Uuid::nil(), "confirmed": true}),
        ),
    ] {
        let result = invoke(&main, command, APP_ORIGIN, request).unwrap_err();
        assert_eq!(result["code"], "INVALID_INPUT");
    }
    let absent_reverify = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(absent_reverify["code"], "PROJECT_NOT_FOUND");
    let absent = invoke(
        &main,
        "remove_project",
        APP_ORIGIN,
        json!({"projectId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(absent["code"], "PROJECT_NOT_FOUND");
    let absent_git = invoke(
        &main,
        "get_git_status",
        APP_ORIGIN,
        json!({"projectId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(absent_git["code"], "PROJECT_NOT_FOUND");
    for command in [
        "list_editor_apps",
        "open_saved_editor",
        "open_editor_once",
        "open_editor_and_remember",
    ] {
        for field in ["path", "argv", "command", "executable"] {
            let mut request = json!({"projectId": project["id"]});
            if matches!(command, "open_editor_once" | "open_editor_and_remember") {
                request["appId"] = json!("fixture.desktop");
            }
            request[field] = json!("unexpected field");
            let rejected = invoke(&main, command, APP_ORIGIN, request).unwrap_err();
            assert_eq!(
                rejected["code"], "INVALID_INPUT",
                "{command} accepted {field}"
            );
        }
    }
    assert!(
        invoke(
            &main,
            "launch_editor",
            APP_ORIGIN,
            json!({"projectId": project["id"]})
        )
        .is_err()
    );
    let absent_editor = invoke(
        &main,
        "open_saved_editor",
        APP_ORIGIN,
        json!({"projectId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(absent_editor["code"], "PROJECT_NOT_FOUND");
    assert_eq!(
        invoke(&main, "list_projects", APP_ORIGIN, json!({})).unwrap(),
        listing
    );
}

#[test]
fn capability_reports_pending_and_denied_storage_with_safe_errors() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    let fixture = fixtures();
    assert_eq!(
        invoke(&main, "get_capabilities", APP_ORIGIN, json!({})).unwrap(),
        fixture["initializing"]
    );
    let pending = invoke(&main, "get_settings", APP_ORIGIN, json!({})).unwrap_err();
    assert_eq!(pending["code"], "UNAVAILABLE");
    assert_eq!(pending["retryable"], true);

    let source = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "private path fixture");
    assert!(
        app.manage(Err::<SettingsRepository, _>(SettingsError::StoragePath(
            source
        )))
    );
    assert_eq!(
        invoke(&main, "get_capabilities", APP_ORIGIN, json!({})).unwrap(),
        fixture["denied"]
    );
    let denied = invoke(&main, "get_settings", APP_ORIGIN, json!({})).unwrap_err();
    assert_eq!(denied["code"], "PERMISSION_DENIED");
    assert_eq!(denied["retryable"], false);
    assert!(!denied.to_string().contains("private path fixture"));
}

#[test]
fn service_commands_validate_payloads_reject_extra_fields_and_report_missing_targets() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let folder = temporary.path().join("service-proj");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(
        folder.join("package.json"),
        r#"{"scripts":{"dev":"vite --port 5173"}}"#,
    )
    .unwrap();
    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let (_, project) = block_on(repository.projects().register(folder)).unwrap();
    let project_id = serde_json::to_value(project).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let supervisor = block_on(ServiceSupervisor::open(
        &app_data,
        repository.pool().clone(),
    ));
    assert!(app.manage(supervisor));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    let empty = invoke(&main, "list_service_definitions", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(empty, json!({"services": []}));

    let scripts = invoke(
        &main,
        "suggest_project_scripts",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap();
    assert_eq!(scripts["status"], "available");
    assert_eq!(scripts["runner"], "bun");
    assert_eq!(scripts["suggestions"][0]["scriptName"], "dev");

    // Reject unknown fields across all 6 service commands.
    for (cmd, body) in [
        ("list_service_definitions", json!({"extra": true})),
        (
            "suggest_project_scripts",
            json!({"projectId": project_id, "extra": true}),
        ),
        (
            "create_service_definition",
            json!({
                "projectId": project_id,
                "name": "Dev",
                "executable": "bun",
                "args": [],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null,
                "approved": true
            }),
        ),
        (
            "update_service_definition",
            json!({
                "serviceId": uuid::Uuid::nil(),
                "name": "Dev",
                "executable": "bun",
                "args": [],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "approved": true
            }),
        ),
        (
            "approve_service_definition",
            json!({"serviceId": uuid::Uuid::nil(), "extra": 1}),
        ),
        (
            "delete_service_definition",
            json!({"serviceId": uuid::Uuid::nil(), "confirmed": true}),
        ),
    ] {
        assert_eq!(
            invoke(&main, cmd, APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT",
            "{cmd} accepted invalid/extra field"
        );
    }

    // Reject non-loopback health URL without opening a dialog.
    let bad_url = invoke(
        &main,
        "create_service_definition",
        APP_ORIGIN,
        json!({
            "projectId": project_id,
            "name": "Dev",
            "executable": "/bin/sh",
            "args": [],
            "relativeCwd": "",
            "healthUrl": "http://example.com/health",
            "manifestSource": null,
            "manifestScriptName": null,
            "convertedFromScript": null
        }),
    )
    .unwrap_err();
    assert_eq!(bad_url["code"], "INVALID_HEALTH_URL");

    // Missing project or service returns typed not-found codes.
    let missing_scripts = invoke(
        &main,
        "suggest_project_scripts",
        APP_ORIGIN,
        json!({"projectId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(missing_scripts["code"], "PROJECT_NOT_FOUND");

    let missing_delete = invoke(
        &main,
        "delete_service_definition",
        APP_ORIGIN,
        json!({"serviceId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(missing_delete["code"], "SERVICE_NOT_FOUND");

    let missing_approve = invoke(
        &main,
        "approve_service_definition",
        APP_ORIGIN,
        json!({"serviceId": uuid::Uuid::nil()}),
    )
    .unwrap_err();
    assert_eq!(missing_approve["code"], "SERVICE_NOT_FOUND");

    // Direct IPC cannot bind a tracked package.json service to a subdirectory cwd.
    let sub_dir = temporary.path().join("service-proj/apps/sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("package.json"),
        r#"{"scripts":{"dev":"next dev -p 3000"}}"#,
    )
    .unwrap();
    let subdir_tracked = invoke(
        &main,
        "create_service_definition",
        APP_ORIGIN,
        json!({
            "projectId": project_id,
            "name": "SubTracked",
            "executable": "bun",
            "args": ["run", "dev"],
            "relativeCwd": "apps/sub",
            "healthUrl": null,
            "manifestSource": "package.json",
            "manifestScriptName": "dev",
            "convertedFromScript": null
        }),
    )
    .unwrap_err();
    assert_eq!(subdir_tracked["code"], "INVALID_INPUT");
}

#[test]
fn reverify_ipc_rejects_ineligible_and_replaced_records_before_gtk() {
    use sqlx::Connection;

    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let folder = temporary.path().join("reverify-proj");
    std::fs::create_dir(&folder).unwrap();
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    let (_, project) = block_on(repository.projects().register(folder.clone())).unwrap();
    let project_id = serde_json::to_value(project).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    // Available project is rejected before opening GTK picker.
    let available_reverify = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap_err();
    assert_eq!(available_reverify["code"], "INVALID_INPUT");

    // Replaced folder on an established row is still ineligible.
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir(&folder).unwrap();
    let replaced_established = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap_err();
    assert_eq!(replaced_established["code"], "INVALID_INPUT");

    // Established POSIX and established Btrfs rows with changed device ID in DB remain ineligible.
    let db_path = temporary.path().join("app-data/storage/settings.sqlite3");
    let mut conn = block_on(sqlx::SqliteConnection::connect(db_path.to_str().unwrap())).unwrap();
    block_on(
        sqlx::query(
            "UPDATE projects
             SET device = '999999', root_identity = 'posix:v1:dev=999999:ino=1:btime=none'
             WHERE id = ?",
        )
        .bind(&project_id)
        .execute(&mut conn),
    )
    .unwrap();
    let posix_reverify = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap_err();
    assert_eq!(posix_reverify["code"], "INVALID_INPUT");

    block_on(
        sqlx::query(
            "UPDATE projects
             SET device = '999999',
                 root_identity = 'btrfs:v1:fsid=00000000000000000000000000000000:subvol=256:ino=1:btime=none'
             WHERE id = ?",
        )
        .bind(&project_id)
        .execute(&mut conn),
    )
    .unwrap();
    let btrfs_reverify = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap_err();
    assert_eq!(btrfs_reverify["code"], "INVALID_INPUT");

    // Legacy row whose folder was replaced is rejected with PROJECT_ROOT_CHANGED before GTK opens.
    block_on(
        sqlx::query("UPDATE projects SET root_identity = NULL WHERE id = ?")
            .bind(&project_id)
            .execute(&mut conn),
    )
    .unwrap();
    let replaced_legacy = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap_err();
    assert_eq!(replaced_legacy["code"], "PROJECT_ROOT_CHANGED");
    assert!(
        !replaced_legacy["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("remove")
    );
    block_on(conn.close()).unwrap();
}

#[test]
fn lifecycle_ipc_validates_payloads_capabilities_and_supervisor_errors() {
    let temporary = tempfile::tempdir().unwrap();
    let mock_app = app(&temporary);
    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let supervisor = block_on(ServiceSupervisor::open(
        &app_data,
        repository.pool().clone(),
    ));
    assert!(mock_app.manage(supervisor));
    assert!(mock_app.manage(Ok::<_, SettingsError>(repository)));
    let main = mock_app.get_webview_window("main").unwrap();

    // Reject extra or malformed fields across all 4 lifecycle commands.
    for (cmd, body) in [
        ("list_service_runs", json!({"extra": true})),
        (
            "start_service",
            json!({"serviceId": uuid::Uuid::nil(), "extra": 1}),
        ),
        ("start_service", json!({"serviceId": "not-a-uuid"})),
        (
            "stop_service",
            json!({"runId": uuid::Uuid::nil(), "force": true}),
        ),
        (
            "force_stop_service",
            json!({"runId": uuid::Uuid::nil(), "confirmed": true}),
        ),
        (
            "get_service_run_logs",
            json!({"runId": uuid::Uuid::nil(), "extra": true}),
        ),
        ("get_service_run_logs", json!({"runId": "not-a-uuid"})),
        (
            "get_service_run_logs",
            json!({"runId": uuid::Uuid::nil(), "afterSequence": 1, "beforeSequence": 5}),
        ),
    ] {
        assert_eq!(
            invoke(&main, cmd, APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT",
            "{cmd} accepted invalid payload"
        );
    }

    let initial = invoke(&main, "list_service_runs", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(
        initial,
        json!({
            "runs": [],
            "supervisorAvailable": true,
            "supervisorIssue": null
        })
    );

    assert_eq!(
        invoke(
            &main,
            "start_service",
            APP_ORIGIN,
            json!({"serviceId": uuid::Uuid::nil()})
        )
        .unwrap_err()["code"],
        "SERVICE_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "stop_service",
            APP_ORIGIN,
            json!({"runId": uuid::Uuid::nil()})
        )
        .unwrap_err()["code"],
        "SERVICE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "force_stop_service",
            APP_ORIGIN,
            json!({"runId": uuid::Uuid::nil()})
        )
        .unwrap_err()["code"],
        "SERVICE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "get_service_run_logs",
            APP_ORIGIN,
            json!({"runId": uuid::Uuid::nil()})
        )
        .unwrap_err()["code"],
        "SERVICE_RUN_NOT_FOUND"
    );

    // Second instance sharing the same profile cannot mutate services or remove projects.
    let second_temp = tempfile::tempdir().unwrap();
    let second_app = app(&second_temp);
    let second_repo = block_on(SettingsRepository::open(&app_data)).unwrap();
    let second_sup = block_on(ServiceSupervisor::open(
        &app_data,
        second_repo.pool().clone(),
    ));
    assert!(!second_sup.is_available());
    assert!(second_app.manage(second_sup));
    assert!(second_app.manage(Ok::<_, SettingsError>(second_repo)));
    let second_main = second_app.get_webview_window("main").unwrap();
    for (cmd, body) in [
        (
            "create_service_definition",
            json!({
                "projectId": uuid::Uuid::nil(),
                "name": "Blocked",
                "executable": "/bin/sh",
                "args": [],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null
            }),
        ),
        (
            "delete_service_definition",
            json!({"serviceId": uuid::Uuid::nil()}),
        ),
        ("remove_project", json!({"projectId": uuid::Uuid::nil()})),
    ] {
        assert_eq!(
            invoke(&second_main, cmd, APP_ORIGIN, body).unwrap_err()["code"],
            "UNAVAILABLE",
            "second instance allowed {cmd}"
        );
    }
}
