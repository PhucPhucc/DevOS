use devos::{
    commands,
    repositories::settings::{SettingsError, SettingsRepository},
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
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    let (_, project) = block_on(repository.projects().register(folder.clone())).unwrap();
    let project = serde_json::to_value(project).unwrap();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    let listing = invoke(&main, "list_projects", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(listing, json!({"projects": [project]}));
    assert_eq!(
        listing["projects"][0]["canonicalPath"],
        folder.to_str().unwrap()
    );
    assert_eq!(listing["projects"][0]["rootState"], "available");
    assert_eq!(listing["projects"][0]["manifests"], json!(["package.json"]));

    for (command, request) in [
        ("register_project", json!({"canonicalPath": folder})),
        ("list_projects", json!({"canonicalPath": folder})),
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
