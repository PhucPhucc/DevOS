#[cfg(windows)]
use devos::repositories::services::{ServiceUpdateInput, validation::ManifestSource};
use devos::{
    commands,
    repositories::{
        services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
        settings::{SettingsError, SettingsRepository},
    },
    services::{ServiceRunState, ServiceSupervisor},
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

#[cfg(target_os = "linux")]
const APP_ORIGIN: &str = "tauri://localhost/";
#[cfg(windows)]
const APP_ORIGIN: &str = "http://tauri.localhost/";

fn app(temporary: &tempfile::TempDir) -> App<MockRuntime> {
    let mut context = tauri::generate_context!();
    context.config_mut().app.app_directories_override = Some(AppDirectoriesOverride::Root(
        temporary.path().join("webview-data"),
    ));
    let app = commands::register(mock_builder()).build(context).unwrap();
    webview::build_main_window(&app, true).unwrap();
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
    assert_eq!(saved["dockerEnabled"], false);
    assert!(saved["updatedAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        invoke(&main, "get_settings", APP_ORIGIN, json!({})).unwrap(),
        saved
    );

    let docker_saved = invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"dockerEnabled": true}),
    )
    .unwrap();
    assert_eq!(docker_saved["motionPreference"], "reduced");
    assert_eq!(docker_saved["dockerEnabled"], true);

    let monitoring_saved = invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"monitoringMode": "continuous", "monitoringIntervalMs": 1000}),
    )
    .unwrap();
    assert_eq!(monitoring_saved["monitoringMode"], "continuous");
    assert_eq!(monitoring_saved["monitoringIntervalMs"], 1000);
    assert_eq!(monitoring_saved["dockerEnabled"], true);
    let restarted_storage =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    assert_eq!(
        u16::from(
            block_on(restarted_storage.get())
                .unwrap()
                .monitoring_interval_ms
        ),
        1000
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
        json!({"monitoringMode": "background"}),
        json!({"monitoringMode": "continuous", "monitoringIntervalMs": 500}),
        json!({"monitoringIntervalMs": "1000"}),
        json!({"monitoringIntervalMs": 1000.5}),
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
fn continuous_monitoring_requires_opt_in_and_strict_requests() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    for (cmd, payload, expected) in [
        (
            "set_system_monitoring",
            json!({"active": true}),
            "PERMISSION_DENIED",
        ),
        (
            "set_system_monitoring",
            json!({"active": false, "interval": 250}),
            "INVALID_INPUT",
        ),
        (
            "set_system_monitoring",
            json!({"gpuSelected": true, "command": "nvidia-smi"}),
            "INVALID_INPUT",
        ),
        (
            "set_system_monitoring",
            json!({"gpuSelected": "card0"}),
            "INVALID_INPUT",
        ),
        (
            "set_system_monitoring",
            json!({"processesSelected": true, "command": "ps"}),
            "INVALID_INPUT",
        ),
        (
            "set_system_monitoring",
            json!({"processesSelected": true, "pid": 1, "signal": "SIGTERM"}),
            "INVALID_INPUT",
        ),
        (
            "set_system_monitoring",
            json!({"processesSelected": "all"}),
            "INVALID_INPUT",
        ),
        (
            "set_system_monitoring",
            json!({"active": false, "processesSelected": false}),
            "INVALID_INPUT",
        ),
        (
            "read_system_monitor",
            json!({"refresh": true, "sequence": 1}),
            "INVALID_INPUT",
        ),
        (
            "read_system_monitor",
            json!({"refresh": false}),
            "UNAVAILABLE",
        ),
    ] {
        let error = invoke(&main, cmd, APP_ORIGIN, payload).unwrap_err();
        assert_eq!(error["code"], expected);
    }
    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"active": false})
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"gpuSelected": false})
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"processesSelected": false})
        )
        .unwrap(),
        Value::Null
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
        ("set_system_monitoring", json!({"active": true})),
        ("set_system_monitoring", json!({"gpuSelected": true})),
        ("set_system_monitoring", json!({"processesSelected": true})),
        ("read_system_monitor", json!({"refresh": false})),
        (
            "signal_system_process",
            json!({"processId": "2:1", "action": "terminate"}),
        ),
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
        ("list_containers", json!({})),
        (
            "get_container_details",
            json!({"containerId": "abcdef012345"}),
        ),
        (
            "container_action",
            json!({"containerId": "abcdef012345", "action": "start"}),
        ),
        ("get_container_logs", json!({"containerId": "abcdef012345"})),
        ("get_os_info", json!({})),
        (
            "watch_window_visibility",
            json!({"onChange": "__CHANNEL__:1"}),
        ),
        ("list_packages", json!({})),
        ("list_units", json!({"scope": "user"})),
        (
            "user_unit_action",
            json!({"unitName": "demo.service", "action": "start"}),
        ),
        ("preview_config_change", json!({"target": "niri"})),
        ("list_config_backups", json!({})),
        (
            "create_config_backup",
            json!({"target": "niri", "expectedSha256": "a".repeat(64)}),
        ),
        (
            "preview_config_restore",
            json!({"backupId": uuid::Uuid::nil()}),
        ),
        (
            "restore_config_backup",
            json!({"backupId": uuid::Uuid::nil(), "expectedRevision": "a".repeat(64)}),
        ),
        ("list_profiles", json!({})),
        ("create_profile", json!({"name": "Fixture", "steps": []})),
        (
            "update_profile",
            json!({"profileId": uuid::Uuid::new_v4(), "expectedRevision": 1, "name": "Fixture", "steps": []}),
        ),
        (
            "delete_profile",
            json!({"profileId": uuid::Uuid::new_v4(), "expectedRevision": 1}),
        ),
        (
            "preview_profile",
            json!({"profileId": uuid::Uuid::new_v4()}),
        ),
        (
            "run_profile",
            json!({"profileId": uuid::Uuid::new_v4(), "expectedRevision": 1, "previewToken": "b".repeat(64)}),
        ),
        ("get_profile_run", json!({"runId": uuid::Uuid::new_v4()})),
        ("cancel_profile", json!({"runId": uuid::Uuid::new_v4()})),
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
fn linux_inventory_requires_an_empty_json_object() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    for command in ["get_os_info", "list_packages"] {
        for body in [
            json!({"path": "/tmp"}),
            json!({"command": "rpm"}),
            json!([]),
            json!(null),
        ] {
            assert_eq!(
                invoke(&main, command, APP_ORIGIN, body).unwrap_err()["code"],
                "INVALID_INPUT"
            );
        }
    }
}

#[test]
fn dotfile_commands_reject_paths_unlisted_targets_and_invalid_checksums() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    for (command, body) in [
        ("preview_config_change", json!({"target": "bash"})),
        (
            "preview_config_change",
            json!({"target": "niri", "path": "/tmp/config"}),
        ),
        ("list_config_backups", json!({"target": "foot"})),
        (
            "create_config_backup",
            json!({"target": "foot", "expectedSha256": "invalid"}),
        ),
        (
            "create_config_backup",
            json!({"target": "foot", "expectedSha256": "a".repeat(64), "backupPath": "/tmp/out"}),
        ),
        ("preview_config_restore", json!({"backupId": "../backup"})),
        (
            "restore_config_backup",
            json!({"backupId": uuid::Uuid::nil(), "expectedRevision": "bad"}),
        ),
        (
            "restore_config_backup",
            json!({"backupId": uuid::Uuid::nil(), "expectedRevision": "a".repeat(64), "path": "/tmp/out"}),
        ),
    ] {
        assert_eq!(
            invoke(&main, command, APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT"
        );
    }
}

#[test]
fn systemd_inventory_requires_exactly_one_supported_scope() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    for body in [
        json!({}),
        json!({"scope": "remote"}),
        json!({"scope": "User"}),
        json!({"scope": null}),
        json!({"scope": "user", "address": "unix:path=/tmp/socket"}),
        json!({"scope": "system", "method": "ListUnits"}),
        json!([]),
    ] {
        assert_eq!(
            invoke(&main, "list_units", APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT"
        );
    }
}

#[test]
fn systemd_user_actions_reject_scope_overrides_non_services_and_unsupported_actions() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    for body in [
        json!({"unitName": "demo.service", "action": "start", "scope": "system"}),
        json!({"unitName": "demo.service", "action": "start", "mode": "replace"}),
        json!({"unitName": "demo.service", "action": "enable"}),
        json!({"unitName": "demo.timer", "action": "stop"}),
        json!({"unitName": "../demo.service", "action": "restart"}),
        json!({"unitName": "demo@.service", "action": "start"}),
    ] {
        assert_eq!(
            invoke(&main, "user_unit_action", APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT"
        );
    }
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
    match snapshot["swap"]["status"].as_str().unwrap() {
        "ready" => assert_eq!(
            snapshot["swap"]["totalBytes"].as_u64().unwrap(),
            snapshot["swap"]["usedBytes"].as_u64().unwrap()
                + snapshot["swap"]["availableBytes"].as_u64().unwrap(),
        ),
        "notConfigured" => {
            assert_eq!(snapshot["swap"]["totalBytes"], 0);
            assert_eq!(snapshot["swap"]["availableBytes"], 0);
            assert_eq!(snapshot["swap"]["usedBytes"], 0);
            assert!(snapshot["swap"]["issue"].is_null());
        }
        "unavailable" => assert_eq!(snapshot["swap"]["issue"]["source"], "swap"),
        other => panic!("unexpected swap state {other}"),
    }
    match snapshot["loadAverage"]["status"].as_str().unwrap() {
        "ready" => {
            assert!(snapshot["loadAverage"]["one"].as_f64().unwrap() >= 0.0);
            assert!(snapshot["loadAverage"]["five"].as_f64().unwrap() >= 0.0);
            assert!(snapshot["loadAverage"]["fifteen"].as_f64().unwrap() >= 0.0);
            assert!(snapshot["loadAverage"]["logicalCores"].as_u64().unwrap() >= 1);
            assert!(snapshot["loadAverage"]["issue"].is_null());
        }
        "unavailable" => assert_eq!(snapshot["loadAverage"]["issue"]["source"], "loadAverage"),
        other => panic!("unexpected loadAverage state {other}"),
    }
    match snapshot["storage"]["status"].as_str().unwrap() {
        "ready" => {
            let mounts = snapshot["storage"]["mounts"].as_array().unwrap();
            assert!(!mounts.is_empty());
            assert_eq!(mounts[0]["id"], "root");
            #[cfg(target_os = "linux")]
            {
                assert_eq!(mounts[0]["mountPoint"], "/");
                for mount in mounts {
                    let mp = mount["mountPoint"].as_str().unwrap();
                    assert!(matches!(mp, "/" | "/home"), "unexpected mountPoint {mp}");
                }
            }
            #[cfg(windows)]
            {
                for mount in mounts {
                    let mp = mount["mountPoint"].as_str().unwrap();
                    assert!(!mp.is_empty(), "empty Windows mountPoint");
                    assert!(
                        !mp.starts_with(r"\\?\") && !mp.chars().any(char::is_control),
                        "unexpected Windows mountPoint {mp}"
                    );
                }
            }
        }
        "unavailable" => assert_eq!(snapshot["storage"]["issue"]["source"], "storage"),
        other => panic!("unexpected storage state {other}"),
    }
    match snapshot["diskIo"]["status"].as_str().unwrap() {
        "initializing" => {
            assert!(snapshot["diskIo"]["readBytesPerSec"].is_null());
            assert!(snapshot["diskIo"]["writeBytesPerSec"].is_null());
            assert!(snapshot["diskIo"]["deviceCount"].as_u64().unwrap() >= 1);
            assert!(snapshot["diskIo"]["issue"].is_null());
        }
        "unavailable" => assert_eq!(snapshot["diskIo"]["issue"]["source"], "diskIo"),
        other => panic!("unexpected first diskIo state {other}"),
    }
    match snapshot["network"]["status"].as_str().unwrap() {
        "initializing" => {
            assert!(snapshot["network"]["rxBytesPerSec"].is_null());
            assert!(snapshot["network"]["txBytesPerSec"].is_null());
            assert!(snapshot["network"]["totalRxBytes"].is_u64());
            assert!(snapshot["network"]["totalTxBytes"].is_u64());
            assert!(snapshot["network"]["interfaceCount"].is_u64());
            assert!(snapshot["network"]["issue"].is_null());
        }
        "unavailable" => assert_eq!(snapshot["network"]["issue"]["source"], "network"),
        other => panic!("unexpected first network state {other}"),
    }
    match snapshot["thermals"]["status"].as_str().unwrap() {
        "ready" => {
            let sensors = snapshot["thermals"]["sensors"].as_array().unwrap();
            assert!(!sensors.is_empty());
            for sensor in sensors {
                assert!(sensor["celsius"].as_f64().unwrap() > 0.0);
            }
            assert!(snapshot["thermals"]["issue"].is_null());
        }
        "unavailable" => assert_eq!(snapshot["thermals"]["issue"]["source"], "thermals"),
        other => panic!("unexpected thermals state {other}"),
    }
    assert_eq!(snapshot.as_object().unwrap().len(), 9);
}

#[cfg(target_os = "linux")]
fn assert_process_snapshot_schema(processes: &Value) {
    assert!(processes["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(processes["status"], "ready");
    assert!(processes["truncated"].is_boolean());
    let entries = processes["processes"].as_array().unwrap();
    assert!(!entries.is_empty());
    for entry in entries {
        let obj = entry.as_object().unwrap();
        assert_eq!(obj.len(), 7);
        for key in [
            "id",
            "pid",
            "name",
            "cpuStatus",
            "cpuPercent",
            "cpuIssue",
            "memoryBytes",
        ] {
            assert!(obj.contains_key(key), "missing ProcessEntry key {key}");
        }
        for forbidden in [
            "cmdline", "environ", "args", "env", "uid", "gid", "exe", "cwd", "path",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "unexpected ProcessEntry key {forbidden}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn process_monitoring_ipc_enforces_strict_schema_and_continuous_deselection() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"monitoringMode": "continuous", "monitoringIntervalMs": 1000}),
    )
    .unwrap();

    // Note: Tauri's MockRuntime hardcodes `is_visible() -> Ok(true)` and makes `hide()`/`show()`
    // no-ops, so hidden-window `UNAVAILABLE` rejection for `processesSelected: true` is verified
    // live under GTK/Wayland; `processesSelected: false` always succeeds.
    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"processesSelected": false}),
        )
        .unwrap(),
        Value::Null
    );

    // Visible main window returns exact 7-key ProcessEntry rows in both one-shot and Continuous IPC.
    main.show().unwrap();
    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"processesSelected": true}),
        )
        .unwrap(),
        Value::Null
    );

    let one_shot = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(one_shot.as_object().unwrap().len(), 10);
    assert_process_snapshot_schema(&one_shot["processes"]);

    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"active": true}),
        )
        .unwrap(),
        Value::Null
    );
    let samples = invoke(
        &main,
        "read_system_monitor",
        APP_ORIGIN,
        json!({"refresh": true}),
    )
    .unwrap();
    let samples_arr = samples.as_array().unwrap();
    assert!(!samples_arr.is_empty());
    let latest = samples_arr.last().unwrap();
    let latest_snap = &latest["snapshot"];
    assert_eq!(latest_snap.as_object().unwrap().len(), 10);
    assert_process_snapshot_schema(&latest_snap["processes"]);
    let last_seq = latest["sequence"].as_u64().unwrap();

    // Deselecting omits `processes` again (`len() == 9`) in both one-shot and Continuous reads.
    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"processesSelected": false}),
        )
        .unwrap(),
        Value::Null
    );
    let after_deselect = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(after_deselect.as_object().unwrap().len(), 9);
    assert!(after_deselect.get("processes").is_none());

    std::thread::sleep(std::time::Duration::from_millis(1100));
    let next_samples = invoke(
        &main,
        "read_system_monitor",
        APP_ORIGIN,
        json!({"refresh": true, "afterSequence": last_seq}),
    )
    .unwrap();
    let next_arr = next_samples.as_array().unwrap();
    assert!(!next_arr.is_empty());
    let next_snap = &next_arr.last().unwrap()["snapshot"];
    assert_eq!(next_snap.as_object().unwrap().len(), 9);
    assert!(next_snap.get("processes").is_none());

    assert_eq!(
        invoke(
            &main,
            "set_system_monitoring",
            APP_ORIGIN,
            json!({"active": false}),
        )
        .unwrap(),
        Value::Null
    );
}

#[cfg(target_os = "linux")]
fn read_proc_starttime(pid: u32) -> u64 {
    let raw = std::fs::read(format!("/proc/{pid}/stat")).unwrap();
    let rparen = raw.windows(2).rposition(|w| w == b") ").unwrap();
    let after = std::str::from_utf8(&raw[rparen + 2..]).unwrap();
    after
        .split_ascii_whitespace()
        .nth(19)
        .unwrap()
        .parse::<u64>()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn read_proc_state_and_starttime(pid: u32) -> Option<(String, u64)> {
    let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let rparen = raw.windows(2).rposition(|w| w == b") ")?;
    let after = std::str::from_utf8(&raw[rparen + 2..]).ok()?;
    let mut fields = after.split_ascii_whitespace();
    let state = fields.next()?.to_owned();
    let starttime = fields.nth(18)?.parse::<u64>().ok()?;
    Some((state, starttime))
}

#[cfg(target_os = "linux")]
#[test]
fn signal_system_process_ipc_validates_payloads_guards_and_owned_services() {
    use std::{
        ffi::OsString,
        io::{BufRead, BufReader},
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let app_data = temporary.path().join("app-data");
    let project_dir = temporary.path().join("SignalGuardProj");
    std::fs::create_dir(&project_dir).unwrap();
    let svc_bin = temporary.path().join("guard-worker.sh");
    let child_marker = temporary.path().join("child-pid.txt");
    std::fs::write(
        &svc_bin,
        "#!/bin/sh\nsleep 30 &\nchild=$!\nprintf '%s' \"$child\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"\nprintf '%s' \"$$\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\nwait \"$child\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&svc_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let (_, project) = block_on(repository.projects().register(project_dir)).unwrap();
    let project_id: uuid::Uuid =
        serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap();

    let exec_env = ExecutionEnv {
        path_os: Some(OsString::from("/usr/bin:/bin")),
        vars: vec![
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("HOME"), OsString::from("/tmp")),
        ],
    };
    let pid_marker = temporary.path().join("leader-pid.txt");
    let ServiceMutationResult::Saved { definition, .. } =
        block_on(repository.services().create_with_env_and_approval(
            ServiceDefinitionInput {
                project_id,
                name: "GuardWorker".into(),
                executable: svc_bin.to_str().unwrap().to_owned(),
                args: vec![
                    pid_marker.to_str().unwrap().to_owned(),
                    child_marker.to_str().unwrap().to_owned(),
                ],
                relative_cwd: String::new(),
                health_url: None,
                manifest_source: None,
                manifest_script_name: None,
                converted_from_script: None,
            },
            exec_env.clone(),
            async |_| Ok(true),
        ))
        .unwrap()
    else {
        panic!("expected Saved service definition");
    };
    let service_id = uuid::Uuid::parse_str(&definition.id).unwrap();

    let supervisor = block_on(ServiceSupervisor::open_with_shim_executable(
        &app_data,
        repository.pool().clone(),
        std::path::PathBuf::from(env!("CARGO_BIN_EXE_devos")),
    ));
    assert!(supervisor.is_available());
    let run = block_on(supervisor.start_service_with_env(service_id, exec_env)).unwrap();
    assert_eq!(run.state, ServiceRunState::Running);
    let run_id = run.run_id.clone();
    let run_uuid = uuid::Uuid::parse_str(&run_id).unwrap();

    let marker_deadline = Instant::now() + Duration::from_secs(5);
    while !pid_marker.exists() || !child_marker.exists() {
        assert!(
            Instant::now() < marker_deadline,
            "service leader never wrote PID markers"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let leader_pid = std::fs::read_to_string(&pid_marker)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let leader_starttime = read_proc_starttime(leader_pid);
    let child_pid = std::fs::read_to_string(&child_marker)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let child_starttime = read_proc_starttime(child_pid);

    assert!(app.manage(supervisor));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    // 1. Malformed or extra-field payloads are rejected with INVALID_INPUT.
    for body in [
        json!({}),
        json!({"processId": "2:1"}),
        json!({"action": "terminate"}),
        json!({"processId": "2:1", "action": "stop"}),
        json!({"processId": "2:1", "action": "terminate", "extra": true}),
        json!({"processId": "02:1", "action": "terminate"}),
        json!({"processId": "2:01", "action": "terminate"}),
        json!({"processId": "2:0", "action": "terminate"}),
        json!({"processId": "1:0", "action": "terminate"}),
        json!({"processId": "not-a-pid", "action": "terminate"}),
        json!(null),
        json!([]),
    ] {
        assert_eq!(
            invoke(&main, "signal_system_process", APP_ORIGIN, body.clone()).unwrap_err()["code"],
            "INVALID_INPUT",
            "expected INVALID_INPUT for {body}"
        );
    }

    // 2. PID 1 and current process (self) are rejected with PERMISSION_DENIED.
    let self_pid = std::process::id();
    let self_starttime = read_proc_starttime(self_pid);
    for id in ["1:1".to_owned(), format!("{self_pid}:{self_starttime}")] {
        for action in ["terminate", "kill"] {
            assert_eq!(
                invoke(
                    &main,
                    "signal_system_process",
                    APP_ORIGIN,
                    json!({"processId": id, "action": action}),
                )
                .unwrap_err()["code"],
                "PERMISSION_DENIED"
            );
        }
    }

    // 3. Exited process and mismatched starttime report alreadyExited without opening GTK dialogs.
    let mut exited = Command::new("/bin/sh")
        .arg("-c")
        .arg("exit 0")
        .spawn()
        .unwrap();
    let exited_pid = exited.id();
    let _ = exited.wait().unwrap();
    assert_eq!(
        invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({"processId": format!("{exited_pid}:1"), "action": "terminate"}),
        )
        .unwrap(),
        json!({"outcome": "alreadyExited"})
    );

    let mut shell = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"sleep 30 & child=$!; printf "%s\n" "$child"; wait "$child""#)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(shell.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let live_pid = line.trim().parse::<u32>().unwrap();
    let live_starttime = read_proc_starttime(live_pid);
    assert_eq!(
        invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({
                "processId": format!("{live_pid}:{}", live_starttime + 1),
                "action": "kill"
            }),
        )
        .unwrap(),
        json!({"outcome": "alreadyExited"})
    );
    devos::services::pidfd::PidFd::open(live_pid)
        .unwrap()
        .send_signal(libc::SIGKILL)
        .unwrap();
    let _ = shell.kill();
    let _ = shell.wait();

    // 4. Active ServiceSupervisor leader and child processes return SERVICE_RUNNING naming service & project and stay alive.
    for (target_pid, target_starttime) in
        [(leader_pid, leader_starttime), (child_pid, child_starttime)]
    {
        for action in ["terminate", "kill"] {
            let err = invoke(
                &main,
                "signal_system_process",
                APP_ORIGIN,
                json!({
                    "processId": format!("{target_pid}:{target_starttime}"),
                    "action": action
                }),
            )
            .unwrap_err();
            assert_eq!(err["code"], "SERVICE_RUNNING");
            let message = err["message"].as_str().unwrap();
            assert!(
                message.contains("GuardWorker"),
                "missing service name: {message}"
            );
            assert!(
                message.contains("SignalGuardProj"),
                "missing project name: {message}"
            );
        }
    }

    let (child_state, observed_child_starttime) =
        read_proc_state_and_starttime(child_pid).expect("owned service child should remain alive");
    assert_eq!(observed_child_starttime, child_starttime);
    assert!(!matches!(child_state.as_str(), "Z" | "X"));

    let (proc_state, proc_starttime) = read_proc_state_and_starttime(leader_pid)
        .expect("owned service leader should remain alive");
    assert_eq!(proc_starttime, leader_starttime);
    assert!(!matches!(proc_state.as_str(), "Z" | "X"));

    let runs_after = invoke(&main, "list_service_runs", APP_ORIGIN, json!({})).unwrap();
    let active_run = runs_after["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["runId"] == run_id)
        .expect("owned service run should remain listed");
    assert_eq!(active_run["state"], "running");

    // Cleanly stop the service run before finishing and wait for terminal state.
    let _ = invoke(
        &main,
        "stop_service",
        APP_ORIGIN,
        json!({"runId": run_uuid}),
    )
    .unwrap();
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let runs = invoke(&main, "list_service_runs", APP_ORIGIN, json!({})).unwrap();
        let still_active = runs["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["runId"] == run_id)
            .is_some_and(|entry| {
                matches!(
                    entry["state"].as_str(),
                    Some("starting" | "running" | "stopping")
                )
            });
        if !still_active || Instant::now() >= stop_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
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

#[cfg(target_os = "linux")]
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
        let err = invoke(&main, cmd, APP_ORIGIN, body).unwrap_err();
        assert_eq!(
            err["code"], "INVALID_INPUT",
            "{cmd} accepted invalid/extra field"
        );
        assert_eq!(err["message"], "The service request is invalid.");
    }

    // Reject non-loopback or port-0 health URL without opening a dialog.
    for invalid_url in ["http://example.com/health", "http://127.0.0.1:0/health"] {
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
                "healthUrl": invalid_url,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null
            }),
        )
        .unwrap_err();
        assert_eq!(bad_url["code"], "INVALID_HEALTH_URL", "{invalid_url}");
    }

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

#[cfg(target_os = "linux")]
#[test]
fn reverify_ipc_rejects_ineligible_and_replaced_records_before_gtk() {
    use sqlx::Connection;

    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let folder = temporary.path().join("reverify-proj");
    std::fs::create_dir(&folder).unwrap();
    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let (_, project) = block_on(repository.projects().register(folder.clone())).unwrap();
    let project_id = serde_json::to_value(project).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pool = repository.pool().clone();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    // Before ServiceSupervisor is registered, reverify_project reports retryable UNAVAILABLE.
    let pending_sup = invoke(
        &main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    )
    .unwrap_err();
    assert_eq!(pending_sup["code"], "UNAVAILABLE");
    assert_eq!(pending_sup["retryable"], true);

    let supervisor = block_on(ServiceSupervisor::open(&app_data, pool));
    assert!(app.manage(supervisor));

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

#[cfg(target_os = "linux")]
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
        let err = invoke(&main, cmd, APP_ORIGIN, body).unwrap_err();
        assert_eq!(
            err["code"], "INVALID_INPUT",
            "{cmd} accepted invalid payload"
        );
        assert!(
            !err["message"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .contains("workspace"),
            "{cmd} leaked workspace error message: {err}"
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
            "update_service_definition",
            json!({
                "serviceId": uuid::Uuid::nil(),
                "name": "Blocked",
                "executable": "/bin/sh",
                "args": [],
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
        ("reverify_project", json!({"projectId": uuid::Uuid::nil()})),
        ("remove_project", json!({"projectId": uuid::Uuid::nil()})),
    ] {
        assert_eq!(
            invoke(&second_main, cmd, APP_ORIGIN, body).unwrap_err()["code"],
            "UNAVAILABLE",
            "second instance allowed {cmd}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn repro_f05_mutations_enforce_profile_ownership_active_run_checks_and_locks() {
    use std::{
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use devos::repositories::services::{ServiceDefinitionInput, ServiceMutationResult};

    let temporary = tempfile::tempdir().unwrap();
    let owner_app = app(&temporary);
    let project_dir = temporary.path().join("f05-proj");
    std::fs::create_dir(&project_dir).unwrap();
    let sleep_bin = temporary.path().join("hold-service.sh");
    std::fs::write(&sleep_bin, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&sleep_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let (_, project) = block_on(repository.projects().register(project_dir)).unwrap();
    let project_id = serde_json::to_value(project).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let project_uuid = uuid::Uuid::parse_str(&project_id).unwrap();

    let ServiceMutationResult::Saved { definition, .. } =
        block_on(repository.services().create_with_approval(
            ServiceDefinitionInput {
                project_id: project_uuid,
                name: "Web".into(),
                executable: sleep_bin.to_str().unwrap().to_owned(),
                args: Vec::new(),
                relative_cwd: String::new(),
                health_url: None,
                manifest_source: None,
                manifest_script_name: None,
                converted_from_script: None,
            },
            async |_| Ok(true),
        ))
        .unwrap()
    else {
        panic!("expected saved service definition");
    };
    let service_id = definition.id;
    let service_uuid = uuid::Uuid::parse_str(&service_id).unwrap();

    let supervisor = block_on(ServiceSupervisor::open_with_shim_executable(
        &app_data,
        repository.pool().clone(),
        PathBuf::from(env!("CARGO_BIN_EXE_devos")),
    ));
    assert!(supervisor.is_available());
    let supervisor_handle = supervisor.clone();
    assert!(owner_app.manage(supervisor));
    assert!(owner_app.manage(Ok::<_, SettingsError>(repository)));
    let main = owner_app.get_webview_window("main").unwrap();

    // 1. Start the service so an active run exists.
    let started = invoke(
        &main,
        "start_service",
        APP_ORIGIN,
        json!({"serviceId": service_id}),
    )
    .unwrap();
    let run_id = started["runId"].as_str().unwrap().to_owned();

    // While running: both name-only update_service_definition and approve_service_definition
    // must be rejected with SERVICE_RUNNING before inspecting or mutating the definition.
    let rename_while_running = invoke(
        &main,
        "update_service_definition",
        APP_ORIGIN,
        json!({
            "serviceId": service_id,
            "name": "RenamedWhileRunning",
            "executable": sleep_bin.to_str().unwrap(),
            "args": [],
            "relativeCwd": "",
            "healthUrl": null,
            "manifestSource": null,
            "manifestScriptName": null
        }),
    );
    // Temporarily drop +x on sleep_bin so an unguarded approve_service_definition fails at
    // ensure_approvable_snapshot (EXECUTABLE_NOT_FOUND) before MockRuntime::run_on_main_thread.
    std::fs::set_permissions(&sleep_bin, std::fs::Permissions::from_mode(0o644)).unwrap();
    let approve_while_running = invoke(
        &main,
        "approve_service_definition",
        APP_ORIGIN,
        json!({"serviceId": service_id}),
    );
    std::fs::set_permissions(&sleep_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let remove_project_while_running = invoke(
        &main,
        "remove_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    );

    // Always stop the active run before asserting so no child process is left behind on test failure.
    let stopped = invoke(&main, "stop_service", APP_ORIGIN, json!({"runId": run_id})).unwrap();
    assert!(matches!(
        stopped["state"].as_str(),
        Some("stopping" | "exited")
    ));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while supervisor_handle.has_active_runs() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!supervisor_handle.has_active_runs());

    // 2. Non-owner second instance sharing app_data must reject reverify_project,
    // update_service_definition, and approve_service_definition with UNAVAILABLE.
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
    let second_reverify = invoke(
        &second_main,
        "reverify_project",
        APP_ORIGIN,
        json!({"projectId": project_id}),
    );

    // 3. Per-service and per-project lock serialization on the owner instance.
    let svc_guard =
        block_on(supervisor_handle.acquire_service_mutation_guard(service_uuid)).unwrap();
    let rename_finished_early = AtomicBool::new(false);
    let rename_after_unlock = std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let res = invoke(
                &main,
                "update_service_definition",
                APP_ORIGIN,
                json!({
                    "serviceId": service_id,
                    "name": "WebRenamed",
                    "executable": sleep_bin.to_str().unwrap(),
                    "args": [],
                    "relativeCwd": "",
                    "healthUrl": null,
                    "manifestSource": null,
                    "manifestScriptName": null
                }),
            );
            rename_finished_early.store(true, Ordering::SeqCst);
            res
        });
        std::thread::sleep(Duration::from_millis(80));
        let finished_while_locked = rename_finished_early.load(Ordering::SeqCst);
        drop(svc_guard);
        (finished_while_locked, handle.join().unwrap())
    });

    let proj_guard =
        block_on(supervisor_handle.acquire_project_mutation_guard(project_uuid)).unwrap();
    let reverify_finished_early = AtomicBool::new(false);
    let reverify_after_unlock = std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let res = invoke(
                &main,
                "reverify_project",
                APP_ORIGIN,
                json!({"projectId": project_id}),
            );
            reverify_finished_early.store(true, Ordering::SeqCst);
            res
        });
        std::thread::sleep(Duration::from_millis(80));
        let finished_while_locked = reverify_finished_early.load(Ordering::SeqCst);
        drop(proj_guard);
        (finished_while_locked, handle.join().unwrap())
    });

    let rename_code = rename_while_running
        .as_ref()
        .err()
        .and_then(|e| e["code"].as_str());
    let approve_code = approve_while_running
        .as_ref()
        .err()
        .and_then(|e| e["code"].as_str());
    let remove_project_code = remove_project_while_running
        .as_ref()
        .err()
        .and_then(|e| e["code"].as_str());
    let second_reverify_code = second_reverify
        .as_ref()
        .err()
        .and_then(|e| e["code"].as_str());

    assert_eq!(
        (
            rename_code,
            approve_code,
            remove_project_code,
            second_reverify_code,
            rename_after_unlock.0,
            reverify_after_unlock.0,
        ),
        (
            Some("SERVICE_RUNNING"),
            Some("SERVICE_RUNNING"),
            Some("SERVICE_RUNNING"),
            Some("UNAVAILABLE"),
            false,
            false,
        ),
        "rename_while_running={rename_while_running:?}, approve_while_running={approve_while_running:?}, remove_project_while_running={remove_project_while_running:?}, second_reverify={second_reverify:?}"
    );
    assert_eq!(
        invoke(&main, "list_projects", APP_ORIGIN, json!({})).unwrap()["projects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(rename_after_unlock.1.unwrap()["outcome"], "saved");
    assert_eq!(
        reverify_after_unlock.1.unwrap_err()["code"],
        "INVALID_INPUT"
    );
}

#[test]
fn containers_ipc_defaults_disabled_and_validates_requests() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let repository =
        block_on(SettingsRepository::open(&temporary.path().join("app-data"))).unwrap();
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();

    // Extra fields rejected
    assert_eq!(
        invoke(&main, "list_containers", APP_ORIGIN, json!({"extra": true})).unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "get_container_details",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345", "extra": true})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );

    // Disabled by default -> adapterStatus == "disabled" without touching socket
    let disabled_snap = invoke(&main, "list_containers", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(disabled_snap["adapterStatus"], "disabled");
    assert_eq!(disabled_snap["containers"], json!([]));
    assert_eq!(disabled_snap["images"], json!([]));
    assert_eq!(disabled_snap["networks"], json!([]));
    assert_eq!(disabled_snap["volumes"], json!([]));

    let detail_disabled = invoke(
        &main,
        "get_container_details",
        APP_ORIGIN,
        json!({"containerId": "abcdef012345"}),
    )
    .unwrap_err();
    assert_eq!(detail_disabled["code"], "DOCKER_DISABLED");

    // Once enabled, invalid container IDs are rejected before probing socket
    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"dockerEnabled": true}),
    )
    .unwrap();
    let invalid_id = invoke(
        &main,
        "get_container_details",
        APP_ORIGIN,
        json!({"containerId": "../version"}),
    )
    .unwrap_err();
    assert_eq!(invalid_id["code"], "INVALID_INPUT");

    // container_action validation: extra fields, invalid action, disabled check, invalid ID
    assert_eq!(
        invoke(
            &main,
            "container_action",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345", "action": "prune"})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "container_action",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345", "action": "start", "extra": true})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "container_action",
            APP_ORIGIN,
            json!({"containerId": "../version", "action": "start"})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );

    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"dockerEnabled": false}),
    )
    .unwrap();
    assert_eq!(
        invoke(
            &main,
            "container_action",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345", "action": "start"})
        )
        .unwrap_err()["code"],
        "DOCKER_DISABLED"
    );

    // get_container_logs validation: extra fields, invalid ID, conflicting cursors, disabled gate
    assert_eq!(
        invoke(
            &main,
            "get_container_logs",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345", "extra": true})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "get_container_logs",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345"})
        )
        .unwrap_err()["code"],
        "DOCKER_DISABLED"
    );
    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"dockerEnabled": true}),
    )
    .unwrap();
    assert_eq!(
        invoke(
            &main,
            "get_container_logs",
            APP_ORIGIN,
            json!({"containerId": "../version"})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "get_container_logs",
            APP_ORIGIN,
            json!({"containerId": "abcdef012345", "afterSequence": 1, "beforeSequence": 2})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
}

#[test]
fn profile_ipc_rejects_nested_shell_and_extra_fields_and_checks_ownership() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();
    let id = uuid::Uuid::new_v4();
    for (command, body) in [
        ("list_profiles", json!({"profileId": id})),
        (
            "create_profile",
            json!({"name": "Bad", "steps": [{"kind": "shell", "command": "fixture"}]}),
        ),
        (
            "create_profile",
            json!({"name": "Bad", "steps": [{"kind": "startOwnedService", "serviceId": id, "argv": []}]}),
        ),
        (
            "create_profile",
            json!({"name": "Bad", "steps": [{"kind": "stopUserUnit", "unitName": "demo.service", "scope": "system"}]}),
        ),
        (
            "preview_profile",
            json!({"profileId": id.simple().to_string()}),
        ),
        (
            "run_profile",
            json!({"profileId": id, "expectedRevision": 0, "previewToken": "b".repeat(64)}),
        ),
        ("get_profile_run", json!({"runId": id, "step": 0})),
        ("cancel_profile", json!({"runId": "invalid"})),
    ] {
        assert_eq!(
            invoke(&main, command, APP_ORIGIN, body).unwrap_err()["code"],
            "INVALID_INPUT",
            "{command}"
        );
    }

    main.show().unwrap();
    assert_eq!(
        invoke(
            &main,
            "create_profile",
            APP_ORIGIN,
            json!({"name":"Fixture","steps":[]})
        )
        .unwrap_err()["code"],
        "UNAVAILABLE"
    );
    let app_data = temporary.path().join("profile-store");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let supervisor = block_on(ServiceSupervisor::open(
        &app_data,
        repository.pool().clone(),
    ));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    assert!(app.manage(supervisor));

    let saved = invoke(
        &main,
        "create_profile",
        APP_ORIGIN,
        json!({"name":"Fixture","steps":[]}),
    )
    .unwrap();
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["steps"], json!([]));
    let list = invoke(&main, "list_profiles", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(list["profiles"][0]["id"], saved["id"]);
    assert!(list["latestRun"].is_null());
    assert_eq!(list["userUnitsSupported"], cfg!(target_os = "linux"));
    let preview = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": saved["id"]}),
    )
    .unwrap();
    assert!(preview["previewToken"].is_null());
    assert_eq!(
        invoke(
            &main,
            "run_profile",
            APP_ORIGIN,
            json!({
                "profileId": saved["id"], "expectedRevision": 1, "previewToken":"b".repeat(64)
            })
        )
        .unwrap_err()["code"],
        "PROFILE_NOT_RUNNABLE"
    );
    assert_eq!(
        invoke(&main, "get_profile_run", APP_ORIGIN, json!({"runId": id})).unwrap_err()["code"],
        "PROFILE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(&main, "cancel_profile", APP_ORIGIN, json!({"runId": id})).unwrap_err()["code"],
        "PROFILE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "update_profile",
            APP_ORIGIN,
            json!({
                "profileId": saved["id"], "expectedRevision": 2, "name":"Stale", "steps":[]
            })
        )
        .unwrap_err()["code"],
        "PROFILE_CHANGED"
    );
}

#[cfg(windows)]
#[test]
fn windows_preview_ipc_reports_truthful_unavailable_and_validates_all_domains() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let supervisor = block_on(ServiceSupervisor::open(
        &app_data,
        repository.pool().clone(),
    ));
    assert!(app.manage(supervisor));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();
    main.show().unwrap();

    // Containers enabled -> real Windows named-pipe probe (`\\.\pipe\docker_engine`)
    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"dockerEnabled": true}),
    )
    .unwrap();
    let containers = invoke(&main, "list_containers", APP_ORIGIN, json!({})).unwrap();
    let adapter_status = containers["adapterStatus"].as_str().unwrap();
    assert!(
        matches!(
            adapter_status,
            "socketMissing"
                | "available"
                | "daemonUnavailable"
                | "permissionDenied"
                | "unsupportedApi"
        ),
        "unexpected Windows adapterStatus: {adapter_status}"
    );
    if adapter_status == "socketMissing" {
        assert!(containers["socketScope"].is_null());
        assert!(
            containers["issues"][0]["message"]
                .as_str()
                .unwrap_or_default()
                .contains(r"\\.\pipe\docker_engine"),
            "expected Windows named pipe message: {}",
            containers["issues"]
        );
    } else if adapter_status == "available" {
        assert_eq!(containers["socketScope"], "namedPipe");
    }
    for (cmd, payload) in [
        (
            "get_container_details",
            json!({"containerId": "abcdef012345"}),
        ),
        (
            "container_action",
            json!({"containerId": "abcdef012345", "action": "start"}),
        ),
        ("get_container_logs", json!({"containerId": "abcdef012345"})),
    ] {
        let code = invoke(&main, cmd, APP_ORIGIN, payload).unwrap_err()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            matches!(
                code.as_str(),
                "DOCKER_UNAVAILABLE" | "PERMISSION_DENIED" | "CONTAINER_NOT_FOUND"
            ),
            "unexpected error code for {cmd}: {code}"
        );
    }
    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"dockerEnabled": false}),
    )
    .unwrap();
    let disabled_again = invoke(&main, "list_containers", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(disabled_again["adapterStatus"], "disabled");

    // Phase 14: Windows Host Control Center (`get_os_info`, `list_packages`, read-only SCM `list_units`, portable `list_config_backups`)
    let os_info = invoke(&main, "get_os_info", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(os_info["platform"], "windows");
    assert!(os_info["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(os_info["distribution"]["status"], "ready");
    assert!(
        os_info["distribution"]["name"]
            .as_str()
            .unwrap()
            .contains("Windows"),
        "unexpected Windows product name: {os_info}"
    );
    assert!(
        os_info["kernelRelease"]
            .as_str()
            .unwrap()
            .starts_with("10.0.")
    );
    assert_eq!(os_info["architecture"], "x86_64");
    let win_env = &os_info["windowsEnvironment"];
    assert!(matches!(
        win_env["developerMode"].as_str(),
        Some("enabled" | "disabled" | "unknown")
    ));
    assert!(matches!(
        win_env["longPaths"].as_str(),
        Some("enabled" | "disabled" | "unknown")
    ));
    assert!(matches!(
        win_env["wslStatus"].as_str(),
        Some("configured" | "installed" | "notInstalled")
    ));

    let packages = invoke(&main, "list_packages", APP_ORIGIN, json!({})).unwrap();
    assert!(packages["native"].is_null());
    assert_eq!(packages["flatpakUser"]["status"], "unavailable");
    assert_eq!(packages["flatpakSystem"]["status"], "unavailable");
    let win_sources = packages["windowsSources"]
        .as_array()
        .expect("windowsSources array");
    assert_eq!(win_sources.len(), 3);
    assert_eq!(win_sources[0]["source"], "winUser");
    assert_eq!(win_sources[1]["source"], "winSystem64");
    assert_eq!(win_sources[2]["source"], "winSystem32");
    assert_eq!(win_sources[1]["reading"]["status"], "ready");

    let user_units = invoke(&main, "list_units", APP_ORIGIN, json!({"scope": "user"})).unwrap();
    assert!(user_units["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert!(user_units["units"].is_array());
    for unit in user_units["units"].as_array().unwrap() {
        let load = unit["runtime"]["loadState"].as_str().unwrap();
        assert!(
            matches!(load, "user-own" | "user-shared"),
            "unexpected user SCM loadState {load} on {unit}"
        );
    }

    let system_units = invoke(&main, "list_units", APP_ORIGIN, json!({"scope": "system"})).unwrap();
    assert!(system_units["sampledAt"].as_str().unwrap().ends_with('Z'));
    let sys_list = system_units["units"].as_array().unwrap();
    assert!(
        !sys_list.is_empty(),
        "expected non-empty Windows system SCM services"
    );
    for unit in sys_list {
        let load = unit["runtime"]["loadState"].as_str().unwrap();
        assert!(
            matches!(load, "own-process" | "shared-process"),
            "unexpected system SCM loadState {load} on {unit}"
        );
    }

    let unit_action_err = invoke(
        &main,
        "user_unit_action",
        APP_ORIGIN,
        json!({"unitName": "demo.service", "action": "restart"}),
    )
    .unwrap_err();
    assert_eq!(unit_action_err["code"], "UNAVAILABLE");
    assert_eq!(
        unit_action_err["message"],
        "Windows SCM services are read-only in DevOS. Manage project processes in Services."
    );
    assert_eq!(unit_action_err["retryable"], false);

    for (cmd, payload) in [
        ("preview_config_change", json!({"target": "niri"})),
        (
            "create_config_backup",
            json!({"target": "niri", "expectedSha256": "a".repeat(64)}),
        ),
        (
            "preview_config_restore",
            json!({"backupId": uuid::Uuid::nil()}),
        ),
        (
            "restore_config_backup",
            json!({"backupId": uuid::Uuid::nil(), "expectedRevision": "a".repeat(64)}),
        ),
    ] {
        let err = invoke(&main, cmd, APP_ORIGIN, payload).unwrap_err();
        assert_eq!(err["code"], "UNAVAILABLE", "{cmd}");
        assert_eq!(err["retryable"], false, "{cmd}");
    }
    assert_eq!(
        invoke(&main, "list_config_backups", APP_ORIGIN, json!({})).unwrap(),
        json!([])
    );

    // Portable SQLite DB carrying Linux config_backups metadata remains safely readable on Windows.
    let portable_backup_id = uuid::Uuid::new_v4().to_string();
    let portable_backup_path = format!("config-backups/{portable_backup_id}.backup");
    let portable_sha = "f".repeat(64);
    let storage_state = app.state::<Result<SettingsRepository, SettingsError>>();
    let repo_pool = storage_state.inner().as_ref().unwrap().pool().clone();
    block_on(async {
        sqlx::query(
            "INSERT INTO config_backups (id, target, original_path, backup_path, checksum, size_bytes, created_at)
             VALUES (?, 'niri', '/home/dev/.config/niri/config.kdl', ?, ?, 256, '2026-12-06T00:00:00Z')",
        )
        .bind(&portable_backup_id)
        .bind(&portable_backup_path)
        .bind(&portable_sha)
        .execute(&repo_pool)
        .await
        .unwrap();
    });
    let portable_backups = invoke(&main, "list_config_backups", APP_ORIGIN, json!({})).unwrap();
    let backup_rows = portable_backups.as_array().unwrap();
    assert_eq!(backup_rows.len(), 1);
    assert_eq!(backup_rows[0]["id"], portable_backup_id);
    assert_eq!(backup_rows[0]["target"], "niri");
    assert_eq!(
        backup_rows[0]["originalPath"],
        "/home/dev/.config/niri/config.kdl"
    );
    assert_eq!(backup_rows[0]["sha256"], portable_sha);
    assert_eq!(backup_rows[0]["sizeBytes"], 256);
    block_on(async {
        sqlx::query("DELETE FROM config_backups WHERE id = ?")
            .bind(&portable_backup_id)
            .execute(&repo_pool)
            .await
            .unwrap();
    });

    // System process signaling: validates format, PID 1/4 guards, and nonexistent targets cleanly.
    assert_eq!(
        invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({"processId": "bad", "action": "terminate"})
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({"processId": "1:100", "action": "terminate"})
        )
        .unwrap_err()["code"],
        "PERMISSION_DENIED"
    );
    assert_eq!(
        invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({"processId": "4:100", "action": "terminate"})
        )
        .unwrap_err()["code"],
        "PERMISSION_DENIED"
    );
    let exited_res = invoke(
        &main,
        "signal_system_process",
        APP_ORIGIN,
        json!({"processId": "42424242:100", "action": "terminate"}),
    )
    .unwrap();
    assert_eq!(exited_res, json!({"outcome": "alreadyExited"}));

    // Phase 12: Windows Owned Services supervisor & definition IPC are active.
    let defs = invoke(&main, "list_service_definitions", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(defs["services"], json!([]));
    let runs = invoke(&main, "list_service_runs", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(runs["supervisorAvailable"], true);
    assert_eq!(runs["supervisorIssue"], json!(null));
    assert_eq!(runs["runs"], json!([]));
    let id = uuid::Uuid::new_v4();
    assert_eq!(
        invoke(
            &main,
            "create_service_definition",
            APP_ORIGIN,
            json!({
                "projectId": id,
                "name": "API",
                "executable": "bun",
                "args": ["run", "dev"],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null
            })
        )
        .unwrap_err()["code"],
        "PROJECT_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "create_service_definition",
            APP_ORIGIN,
            json!({
                "projectId": id,
                "name": "   ",
                "executable": "bun",
                "args": [],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null
            })
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(
            &main,
            "create_service_definition",
            APP_ORIGIN,
            json!({
                "projectId": id,
                "name": "BadShell",
                "executable": "cmd.exe",
                "args": ["/c", "echo hi"],
                "relativeCwd": "",
                "healthUrl": null,
                "manifestSource": null,
                "manifestScriptName": null,
                "convertedFromScript": null
            })
        )
        .unwrap_err()["code"],
        "INVALID_INPUT"
    );
    assert_eq!(
        invoke(&main, "start_service", APP_ORIGIN, json!({"serviceId": id})).unwrap_err()["code"],
        "SERVICE_NOT_FOUND"
    );
    assert_eq!(
        invoke(&main, "stop_service", APP_ORIGIN, json!({"runId": id})).unwrap_err()["code"],
        "SERVICE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "force_stop_service",
            APP_ORIGIN,
            json!({"runId": id})
        )
        .unwrap_err()["code"],
        "SERVICE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "get_service_run_logs",
            APP_ORIGIN,
            json!({"runId": id})
        )
        .unwrap_err()["code"],
        "SERVICE_RUN_NOT_FOUND"
    );
    assert_eq!(
        invoke(
            &main,
            "suggest_project_scripts",
            APP_ORIGIN,
            json!({"projectId": id})
        )
        .unwrap_err()["code"],
        "PROJECT_NOT_FOUND"
    );
}

#[cfg(windows)]
#[test]
fn windows_gpu_and_processes_demand_gating_and_schema() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();

    // Neither GPU nor Processes selected -> omitted from snapshot (9 keys).
    let base = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    assert!(base.get("gpu").is_none());
    assert!(base.get("processes").is_none());
    assert_eq!(base["loadAverage"]["status"], "unavailable");
    assert_eq!(base["thermals"]["status"], "unavailable");

    // Select GPU -> snapshot includes typed `gpu` payload without Linux `i915` hints.
    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"gpuSelected": true}),
    )
    .unwrap();
    let with_gpu = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    let gpu = with_gpu.get("gpu").expect("gpu snapshot present");
    assert!(gpu["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert!(gpu["devices"].is_array());
    assert!(gpu["truncated"].is_boolean());
    for device in gpu["devices"].as_array().unwrap() {
        assert!(device["id"].as_str().unwrap().starts_with("luid:"));
        assert_ne!(device["driver"].as_str(), Some("i915"));
        assert!(device.get("intelCounterAccess").is_none());
    }

    // Select Processes -> snapshot includes live 7-key Windows ProcessEntry inventory.
    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"processesSelected": true}),
    )
    .unwrap();
    let with_both = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    let procs = with_both
        .get("processes")
        .expect("processes snapshot present");
    assert!(procs["sampledAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(procs["status"], "ready");
    assert!(procs["truncated"].is_boolean());
    assert!(
        procs["issue"].is_null(),
        "expected healthy Windows host to report Live (issue: null), got {}",
        procs["issue"]
    );
    let entries = procs["processes"].as_array().unwrap();
    assert!(!entries.is_empty());
    let self_pid = std::process::id();
    let mut saw_self = false;
    for entry in entries {
        let obj = entry.as_object().unwrap();
        assert_eq!(obj.len(), 7);
        for key in [
            "id",
            "pid",
            "name",
            "cpuStatus",
            "cpuPercent",
            "cpuIssue",
            "memoryBytes",
        ] {
            assert!(obj.contains_key(key), "missing ProcessEntry key {key}");
        }
        for forbidden in [
            "cmdline", "environ", "args", "env", "uid", "gid", "sid", "exe", "cwd", "path",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "unexpected ProcessEntry key {forbidden}"
            );
        }
        let pid = entry["pid"].as_u64().unwrap();
        assert_ne!(pid, 0);
        assert_ne!(pid, 4);
        if pid == u64::from(self_pid) {
            saw_self = true;
        }
    }
    assert!(
        saw_self,
        "current process should appear in Windows process list"
    );

    // Deselect both -> both omitted again.
    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"gpuSelected": false}),
    )
    .unwrap();
    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"processesSelected": false}),
    )
    .unwrap();
    let cleared = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    assert!(cleared.get("gpu").is_none());
    assert!(cleared.get("processes").is_none());
}

#[cfg(windows)]
#[test]
fn windows_signal_system_process_ipc_validates_payloads_guards_and_native_window_fail_closed() {
    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let app_data = temporary.path().join("app-data");
    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let supervisor = block_on(ServiceSupervisor::open(
        &app_data,
        repository.pool().clone(),
    ));
    assert!(app.manage(supervisor));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));
    let main = app.get_webview_window("main").unwrap();
    main.show().unwrap();

    // 1. Malformed or extra-field payloads are rejected with INVALID_INPUT.
    for body in [
        json!({}),
        json!({"processId": "2:1"}),
        json!({"action": "terminate"}),
        json!({"processId": "2:1", "action": "stop"}),
        json!({"processId": "2:1", "action": "terminate", "extra": true}),
        json!({"processId": "02:1", "action": "terminate"}),
        json!({"processId": "2:01", "action": "terminate"}),
        json!({"processId": "2:0", "action": "terminate"}),
        json!({"processId": "1:0", "action": "terminate"}),
        json!({"processId": "not-a-pid", "action": "terminate"}),
        json!(null),
        json!([]),
    ] {
        assert_eq!(
            invoke(&main, "signal_system_process", APP_ORIGIN, body.clone()).unwrap_err()["code"],
            "INVALID_INPUT",
            "accepted malformed payload {body}"
        );
    }

    // 2. PID 1, PID 4, and self PID are rejected with PERMISSION_DENIED before dialogs.
    let self_pid = std::process::id();
    for (id, expected_substr) in [
        ("1:100".to_owned(), "PID 1"),
        ("4:100".to_owned(), "PID 4"),
        (format!("{self_pid}:100"), "cannot terminate itself"),
    ] {
        let err = invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({"processId": id, "action": "terminate"}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "PERMISSION_DENIED");
        assert!(
            err["message"].as_str().unwrap().contains(expected_substr),
            "unexpected error for {id}: {err}"
        );
    }

    // 3. Stale or nonexistent process returns alreadyExited without a message field.
    let stale = invoke(
        &main,
        "signal_system_process",
        APP_ORIGIN,
        json!({"processId": "42424242:123456", "action": "kill"}),
    )
    .unwrap();
    assert_eq!(stale, json!({"outcome": "alreadyExited"}));
    assert!(stale.get("message").is_none());

    // 4. Obtain a real live process from `get_system_snapshot` and verify protected or MockRuntime handling.
    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"processesSelected": true}),
    )
    .unwrap();
    let snap = invoke(&main, "get_system_snapshot", APP_ORIGIN, json!({})).unwrap();
    let entries = snap["processes"]["processes"].as_array().unwrap();
    if let Some(explorer) = entries.iter().find(|p| {
        p["name"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("explorer.exe")
    }) {
        let err = invoke(
            &main,
            "signal_system_process",
            APP_ORIGIN,
            json!({"processId": explorer["id"], "action": "terminate"}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "PERMISSION_DENIED");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("Critical desktop session")
        );
    }

    // 5. Continuous monitoring observes `processes` when selected and omits it when deselected.
    invoke(
        &main,
        "update_settings",
        APP_ORIGIN,
        json!({"monitoringMode": "continuous", "monitoringIntervalMs": 1000}),
    )
    .unwrap();
    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"active": true}),
    )
    .unwrap();
    let samples = invoke(
        &main,
        "read_system_monitor",
        APP_ORIGIN,
        json!({"refresh": true}),
    )
    .unwrap();
    let latest_snap = &samples.as_array().unwrap().last().unwrap()["snapshot"];
    assert_eq!(latest_snap["processes"]["status"], "ready");
    let last_seq = samples.as_array().unwrap().last().unwrap()["sequence"]
        .as_u64()
        .unwrap();

    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"processesSelected": false}),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    let next_samples = invoke(
        &main,
        "read_system_monitor",
        APP_ORIGIN,
        json!({"refresh": true, "afterSequence": last_seq}),
    )
    .unwrap();
    let next_snap = &next_samples.as_array().unwrap().last().unwrap()["snapshot"];
    assert!(next_snap.get("processes").is_none());

    invoke(
        &main,
        "set_system_monitoring",
        APP_ORIGIN,
        json!({"active": false}),
    )
    .unwrap();
}

#[cfg(windows)]
#[test]
fn windows_live_listeners_observe_local_tcp_and_udp_binds_with_owner_scope_and_process_name() {
    use std::net::{TcpListener, UdpSocket};

    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_port = tcp.local_addr().unwrap().port();
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_port = udp.local_addr().unwrap().port();

    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let main = app.get_webview_window("main").unwrap();

    let inventory = invoke(&main, "list_listeners", APP_ORIGIN, json!({})).unwrap();
    let counts = invoke(&main, "get_listener_counts", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(inventory["tables"], counts["tables"]);
    assert_eq!(inventory["sampledAt"], counts["sampledAt"]);

    let tables = inventory["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 4);
    let tcp4_status = tables[0]["status"].as_str().unwrap();
    if tcp4_status != "unavailable" {
        let listeners = inventory["listeners"].as_array().unwrap();
        let tcp_row = listeners
            .iter()
            .find(|row| {
                row["protocol"] == "tcp"
                    && row["addressFamily"] == "ipv4"
                    && row["localAddress"] == "127.0.0.1"
                    && row["localPort"] == tcp_port
            })
            .expect("expected live TCPv4 listener row");
        assert_eq!(tcp_row["ownerScope"], "mine");
        assert_eq!(tcp_row["isWildcard"], false);
        assert!(tcp_row["inode"].is_null());
        assert!(tcp_row["ownerUid"].is_null());

        let udp_row = listeners
            .iter()
            .find(|row| {
                row["protocol"] == "udp"
                    && row["addressFamily"] == "ipv4"
                    && row["localAddress"] == "127.0.0.1"
                    && row["localPort"] == udp_port
            })
            .expect("expected live UDPv4 listener row");
        assert_eq!(udp_row["ownerScope"], "mine");

        // `get_listener_processes` remains paused when the window is not focused on `#/services`.
        assert_eq!(
            invoke(&main, "get_listener_processes", APP_ORIGIN, json!({})).unwrap_err()["code"],
            "UNAVAILABLE"
        );
    }

    drop((tcp, udp));
}

#[cfg(windows)]
#[test]
fn windows_profiles_ipc_lifecycle_preview_tokens_reference_guards_and_fail_closed() {
    use std::{
        fs,
        process::Command,
        time::{Duration, Instant},
    };

    let temporary = tempfile::tempdir().unwrap();
    let app = app(&temporary);
    let app_data = temporary.path().join("app-data");
    let project_dir = temporary.path().join("project");
    let bin_dir = temporary.path().join("bin");
    fs::create_dir(&project_dir).unwrap();
    fs::create_dir(&bin_dir).unwrap();

    // Compile a minimal shell-free `.exe` helper that stays alive while its stop-file exists.
    let src = bin_dir.join("wait_marker.rs");
    let exe = bin_dir.join("wait_marker.exe");
    fs::write(
        &src,
        r#"
use std::{env, path::Path, thread, time::{Duration, Instant}};
fn main() {
    let args: Vec<String> = env::args().collect();
    let Some(stop_file) = args.get(1) else { return; };
    let deadline = Instant::now() + Duration::from_secs(15);
    while Path::new(stop_file).exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
}
"#,
    )
    .unwrap();
    let compiled = Command::new("rustc")
        .arg("--edition=2021")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("compile minimal Windows profile IPC helper");
    assert!(
        compiled.status.success(),
        "rustc failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compiled.stdout),
        String::from_utf8_lossy(&compiled.stderr)
    );

    let stop_file = temporary.path().join("keep-alive.flag");
    fs::write(&stop_file, "run").unwrap();

    let repository = block_on(SettingsRepository::open(&app_data)).unwrap();
    let pool = repository.pool().clone();
    let (_, project) = block_on(repository.projects().register(project_dir.clone())).unwrap();
    let project_id: uuid::Uuid =
        serde_json::from_value(serde_json::to_value(&project).unwrap()["id"].clone()).unwrap();
    let exec_env = block_on(ExecutionEnv::from_process_async()).unwrap();

    let ServiceMutationResult::Saved { definition, .. } =
        block_on(repository.services().create_with_env_and_approval(
            ServiceDefinitionInput {
                project_id,
                name: "API".into(),
                executable: exe.to_str().unwrap().to_owned(),
                args: vec![stop_file.to_str().unwrap().to_owned(), "--mode=dev".into()],
                relative_cwd: String::new(),
                health_url: None,
                manifest_source: None,
                manifest_script_name: None,
                converted_from_script: None,
            },
            exec_env.clone(),
            async |_| Ok(true),
        ))
        .unwrap()
    else {
        panic!("expected saved Owned Service");
    };
    let service_id = uuid::Uuid::parse_str(&definition.id).unwrap();

    let supervisor = block_on(ServiceSupervisor::open(&app_data, pool.clone()));
    assert!(app.manage(supervisor.clone()));
    assert!(app.manage(Ok::<_, SettingsError>(repository)));

    let main = app.get_webview_window("main").unwrap();
    main.show().unwrap();

    // 1. list_profiles exposes userUnitsSupported == false and the Owned Service choice.
    let list = invoke(&main, "list_profiles", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(list["userUnitsSupported"], false);
    let owned_choices = list["ownedServices"].as_array().unwrap();
    assert_eq!(owned_choices.len(), 1);
    assert_eq!(owned_choices[0]["id"], service_id.to_string());
    assert!(
        owned_choices[0]["label"]
            .as_str()
            .unwrap()
            .starts_with("API — ")
    );

    // 2. create_profile with StartOwnedService -> preview_profile returns ready + 64-hex token.
    let created = invoke(
        &main,
        "create_profile",
        APP_ORIGIN,
        json!({
            "name": "Dev Stack",
            "steps": [{"kind": "startOwnedService", "serviceId": service_id}]
        }),
    )
    .unwrap();
    let profile_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["revision"], 1);

    let ready_preview = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": profile_id}),
    )
    .unwrap();
    let token_1 = ready_preview["previewToken"]
        .as_str()
        .expect("ready previewToken")
        .to_owned();
    assert_eq!(token_1.len(), 64);
    assert!(
        token_1
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(ready_preview["steps"][0]["state"], "ready");
    assert!(ready_preview["steps"][0]["executable"].as_str().is_some());
    assert!(ready_preview["steps"][0]["cwd"].as_str().is_some());
    assert_eq!(ready_preview["steps"][0]["argumentCount"], 2);

    // 3. Running Owned Service blocks preview with SERVICE_ALREADY_RUNNING and makes previewToken null.
    let started = invoke(
        &main,
        "start_service",
        APP_ORIGIN,
        json!({"serviceId": service_id}),
    )
    .unwrap();
    let started_run_id = started["runId"].as_str().unwrap().to_owned();
    let blocked_running = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": profile_id}),
    )
    .unwrap();
    assert!(blocked_running["previewToken"].is_null());
    assert_eq!(blocked_running["steps"][0]["state"], "blocked");
    assert_eq!(
        blocked_running["steps"][0]["code"],
        "SERVICE_ALREADY_RUNNING"
    );
    assert_eq!(
        invoke(
            &main,
            "run_profile",
            APP_ORIGIN,
            json!({
                "profileId": profile_id,
                "expectedRevision": 1,
                "previewToken": token_1
            })
        )
        .unwrap_err()["code"],
        "PROFILE_NOT_RUNNABLE"
    );

    // Let helper exit cleanly and wait for Job Object IOCP to finalize the run.
    fs::remove_file(&stop_file).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let runs = block_on(supervisor.list_runs()).unwrap();
        if let Some(run) = runs.runs.iter().find(|r| r.run_id == started_run_id)
            && matches!(
                run.state,
                ServiceRunState::Exited | ServiceRunState::Failed | ServiceRunState::Unknown
            )
        {
            break;
        }
        assert!(Instant::now() < deadline, "service run did not settle");
        std::thread::sleep(Duration::from_millis(25));
    }

    // 4. Updating & re-approving the service mints a different previewToken -> stale token returns PROFILE_CHANGED.
    let storage_state = app.state::<Result<SettingsRepository, SettingsError>>();
    let repo_ref = storage_state.inner().as_ref().unwrap();
    let ServiceMutationResult::Saved { .. } =
        block_on(repo_ref.services().update_with_env_and_approval(
            ServiceUpdateInput {
                service_id,
                name: "API".into(),
                executable: exe.to_str().unwrap().to_owned(),
                args: vec![stop_file.to_str().unwrap().to_owned(), "--mode=prod".into()],
                relative_cwd: String::new(),
                health_url: None,
                manifest_source: None,
                manifest_script_name: None,
            },
            exec_env,
            async |_| Ok(true),
        ))
        .unwrap()
    else {
        panic!("expected updated Owned Service");
    };
    let updated_preview = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": profile_id}),
    )
    .unwrap();
    let token_2 = updated_preview["previewToken"]
        .as_str()
        .expect("fresh previewToken after service update")
        .to_owned();
    assert_ne!(token_1, token_2);
    assert_eq!(
        invoke(
            &main,
            "run_profile",
            APP_ORIGIN,
            json!({
                "profileId": profile_id,
                "expectedRevision": 1,
                "previewToken": token_1
            })
        )
        .unwrap_err()["code"],
        "PROFILE_CHANGED"
    );

    // Moving the executable makes preview block with EXECUTABLE_NOT_FOUND & previewToken null.
    let exe_moved = bin_dir.join("wait_marker_moved.exe");
    fs::rename(&exe, &exe_moved).unwrap();
    let missing_bin_preview = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": profile_id}),
    )
    .unwrap();
    assert!(missing_bin_preview["previewToken"].is_null());
    assert_eq!(missing_bin_preview["steps"][0]["state"], "blocked");
    assert_eq!(
        missing_bin_preview["steps"][0]["code"],
        "EXECUTABLE_NOT_FOUND"
    );
    fs::rename(&exe_moved, &exe).unwrap();

    // Modifying a tracked package.json script without re-approval blocks preview with SERVICE_NOT_APPROVED & previewToken null.
    let pkg_json = project_dir.join("package.json");
    fs::write(&pkg_json, r#"{"name":"demo","scripts":{"dev":"echo v1"}}"#).unwrap();
    let script_exec_env = block_on(ExecutionEnv::from_process_async()).unwrap();
    let ServiceMutationResult::Saved {
        definition: script_def,
        ..
    } = block_on(repo_ref.services().create_with_env_and_approval(
        ServiceDefinitionInput {
            project_id,
            name: "Web Script".into(),
            executable: "bun".into(),
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            health_url: None,
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
            converted_from_script: None,
        },
        script_exec_env,
        async |_| Ok(true),
    ))
    .unwrap()
    else {
        panic!("expected saved tracked package.json service");
    };
    let script_service_id = uuid::Uuid::parse_str(&script_def.id).unwrap();
    let script_profile = invoke(
        &main,
        "create_profile",
        APP_ORIGIN,
        json!({
            "name": "Tracked Script",
            "steps": [{"kind": "startOwnedService", "serviceId": script_service_id}]
        }),
    )
    .unwrap();
    let script_profile_id = script_profile["id"].as_str().unwrap().to_owned();
    let script_ready = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": script_profile_id}),
    )
    .unwrap();
    assert_eq!(script_ready["steps"][0]["state"], "ready");
    assert!(script_ready["previewToken"].as_str().is_some());

    fs::write(&pkg_json, r#"{"name":"demo","scripts":{"dev":"echo v2"}}"#).unwrap();
    let script_drifted = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": script_profile_id}),
    )
    .unwrap();
    assert!(script_drifted["previewToken"].is_null());
    assert_eq!(script_drifted["steps"][0]["state"], "blocked");
    assert_eq!(script_drifted["steps"][0]["code"], "SERVICE_NOT_APPROVED");
    invoke(
        &main,
        "update_profile",
        APP_ORIGIN,
        json!({
            "profileId": script_profile_id,
            "expectedRevision": 1,
            "name": "Tracked Script",
            "steps": []
        }),
    )
    .unwrap();
    block_on(repo_ref.services().delete(script_service_id)).unwrap();
    block_on(async {
        sqlx::query("DELETE FROM profiles WHERE id = ?")
            .bind(&script_profile_id)
            .execute(&pool)
            .await
            .unwrap();
    });

    // 5. Fail-closed on MockRuntime window (HWND(isize::MIN)) for run_profile & delete_profile.
    let fresh_preview = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": profile_id}),
    )
    .unwrap();
    let token_3 = fresh_preview["previewToken"].as_str().unwrap().to_owned();
    assert_eq!(
        invoke(
            &main,
            "run_profile",
            APP_ORIGIN,
            json!({
                "profileId": profile_id,
                "expectedRevision": 1,
                "previewToken": token_3
            })
        )
        .unwrap_err()["code"],
        "UNAVAILABLE"
    );
    assert_eq!(
        invoke(
            &main,
            "delete_profile",
            APP_ORIGIN,
            json!({"profileId": profile_id, "expectedRevision": 1})
        )
        .unwrap_err()["code"],
        "UNAVAILABLE"
    );
    // Neither failed confirmation left the profile deleted or stuck in confirming/busy state.
    let list_after_fail_closed = invoke(&main, "list_profiles", APP_ORIGIN, json!({})).unwrap();
    assert_eq!(
        list_after_fail_closed["profiles"].as_array().unwrap().len(),
        1
    );
    assert!(list_after_fail_closed["latestRun"].is_null());

    // 6. Reference protection: PROFILE_TARGET_IN_USE blocks delete_service_definition and remove_project.
    assert_eq!(
        invoke(
            &main,
            "delete_service_definition",
            APP_ORIGIN,
            json!({"serviceId": service_id})
        )
        .unwrap_err()["code"],
        "PROFILE_TARGET_IN_USE"
    );
    assert_eq!(
        invoke(
            &main,
            "remove_project",
            APP_ORIGIN,
            json!({"projectId": project_id})
        )
        .unwrap_err()["code"],
        "PROFILE_TARGET_IN_USE"
    );

    // 7. systemd --user handling on Windows: invalid syntax -> INVALID_INPUT; valid syntax -> UNAVAILABLE.
    for bad_steps in [
        json!([{"kind": "startUserUnit", "unitName": "not-a-service"}]),
        json!([{"kind": "stopUserUnit", "unitName": "demo@.service"}]),
        json!([
            {"kind": "startUserUnit", "unitName": "demo.service"},
            {"kind": "restartUserUnit", "unitName": "demo.service"}
        ]),
    ] {
        assert_eq!(
            invoke(
                &main,
                "create_profile",
                APP_ORIGIN,
                json!({"name": "Bad Unit", "steps": bad_steps})
            )
            .unwrap_err()["code"],
            "INVALID_INPUT"
        );
        assert_eq!(
            invoke(
                &main,
                "update_profile",
                APP_ORIGIN,
                json!({
                    "profileId": profile_id,
                    "expectedRevision": 1,
                    "name": "Dev Stack",
                    "steps": bad_steps
                })
            )
            .unwrap_err()["code"],
            "INVALID_INPUT"
        );
    }

    for kind in ["startUserUnit", "stopUserUnit", "restartUserUnit"] {
        let create_err = invoke(
            &main,
            "create_profile",
            APP_ORIGIN,
            json!({"name": "Linux Unit", "steps": [{"kind": kind, "unitName": "demo.service"}]}),
        )
        .unwrap_err();
        assert_eq!(create_err["code"], "UNAVAILABLE");
        assert_eq!(
            create_err["message"],
            "systemd user service steps are only available on Linux."
        );
        assert_eq!(create_err["retryable"], false);

        let update_err = invoke(
            &main,
            "update_profile",
            APP_ORIGIN,
            json!({
                "profileId": profile_id,
                "expectedRevision": 1,
                "name": "Dev Stack",
                "steps": [{"kind": kind, "unitName": "demo.service"}]
            }),
        )
        .unwrap_err();
        assert_eq!(update_err["code"], "UNAVAILABLE");
        assert_eq!(
            update_err["message"],
            "systemd user service steps are only available on Linux."
        );
        assert_eq!(update_err["retryable"], false);
    }

    // Portable SQLite DB with legacy Linux startUserUnit row reads and previews safely as Blocked: UNAVAILABLE.
    let portable_id = uuid::Uuid::new_v4().to_string();
    let portable_step_id = uuid::Uuid::new_v4().to_string();
    block_on(async {
        sqlx::query(
            "INSERT INTO profiles (id, name, revision, created_at, updated_at)
             VALUES (?, 'Portable Linux', 1, '2026-12-06T00:00:00.000Z', '2026-12-06T00:00:00.000Z')",
        )
        .bind(&portable_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO profile_steps (id, profile_id, position, action_kind, service_id, unit_name)
             VALUES (?, ?, 0, 'startUserUnit', NULL, 'demo.service')",
        )
        .bind(&portable_step_id)
        .bind(&portable_id)
        .execute(&pool)
        .await
        .unwrap();
    });
    let portable_preview = invoke(
        &main,
        "preview_profile",
        APP_ORIGIN,
        json!({"profileId": portable_id}),
    )
    .unwrap();
    assert!(portable_preview["previewToken"].is_null());
    assert_eq!(portable_preview["steps"][0]["target"], "demo.service");
    assert_eq!(portable_preview["steps"][0]["state"], "blocked");
    assert_eq!(portable_preview["steps"][0]["code"], "UNAVAILABLE");
    assert_eq!(
        invoke(
            &main,
            "run_profile",
            APP_ORIGIN,
            json!({
                "profileId": portable_id,
                "expectedRevision": 1,
                "previewToken": "a".repeat(64)
            })
        )
        .unwrap_err()["code"],
        "PROFILE_NOT_RUNNABLE"
    );
    // User can migrate the portable profile on Windows by removing/replacing the Linux step.
    let migrated = invoke(
        &main,
        "update_profile",
        APP_ORIGIN,
        json!({
            "profileId": portable_id,
            "expectedRevision": 1,
            "name": "Portable Linux",
            "steps": []
        }),
    )
    .unwrap();
    assert_eq!(migrated["revision"], 2);
    assert_eq!(migrated["steps"], json!([]));

    // 8. Removing the Owned Service reference from the profile lifts PROFILE_TARGET_IN_USE.
    let cleared = invoke(
        &main,
        "update_profile",
        APP_ORIGIN,
        json!({
            "profileId": profile_id,
            "expectedRevision": 1,
            "name": "Dev Stack",
            "steps": []
        }),
    )
    .unwrap();
    assert_eq!(cleared["revision"], 2);
    // Advances past ensure_target_unused and hits MockRuntime native dialog fail-closed (UNAVAILABLE, not PROFILE_TARGET_IN_USE).
    assert_eq!(
        invoke(
            &main,
            "delete_service_definition",
            APP_ORIGIN,
            json!({"serviceId": service_id})
        )
        .unwrap_err()["code"],
        "UNAVAILABLE"
    );
    assert_eq!(
        invoke(
            &main,
            "remove_project",
            APP_ORIGIN,
            json!({"projectId": project_id})
        )
        .unwrap_err()["code"],
        "UNAVAILABLE"
    );
    // Underlying SQLite delete now succeeds with foreign-key RESTRICT satisfied.
    block_on(repo_ref.services().delete(service_id)).unwrap();
    block_on(repo_ref.projects().remove(project_id)).unwrap();
}
