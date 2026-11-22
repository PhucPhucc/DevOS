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
        ("get_settings", json!({})),
        ("update_settings", json!({"motionPreference": "reduced"})),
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
