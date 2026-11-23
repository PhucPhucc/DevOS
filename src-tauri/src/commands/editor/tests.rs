use std::fs;

use serde_json::json;
use tauri::async_runtime::block_on;
use tempfile::tempdir;

use super::*;
use crate::repositories::settings::SettingsRepository;

async fn register(projects: &ProjectRepository<'_>, path: &std::path::Path) -> Uuid {
    fs::create_dir(path).unwrap();
    let (_, project) = projects.register(path.to_owned()).await.unwrap();
    serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone()).unwrap()
}

#[test]
fn open_once_keeps_the_saved_choice_and_always_updates_only_the_selected_project() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let data = fixture.path().join("data");
        let store = SettingsRepository::open(&data).await.unwrap();
        let projects = store.projects();
        let first = register(&projects, &fixture.path().join("first")).await;
        let second = register(&projects, &fixture.path().join("second")).await;

        let outcome = open_project(
            store.projects(),
            first,
            OpenChoice::Remember("default.desktop".into()),
            async |target, app_id| {
                assert!(target.verify_root().is_ok());
                assert_eq!(app_id, "default.desktop");
                Ok(true)
            },
        )
        .await;
        assert!(matches!(outcome, Ok(OpenResult::Requested)));

        let outcome = open_project(
            store.projects(),
            first,
            OpenChoice::Once("another.desktop".into()),
            async |_, app_id| {
                assert_eq!(app_id, "another.desktop");
                Ok(true)
            },
        )
        .await;
        assert!(matches!(outcome, Ok(OpenResult::Requested)));
        drop(store);

        let reopened = SettingsRepository::open(&data).await.unwrap();
        let projects = reopened.projects();
        assert_eq!(
            projects
                .editor_target(first)
                .await
                .unwrap()
                .app_id
                .as_deref(),
            Some("default.desktop")
        );
        assert!(
            projects
                .editor_target(second)
                .await
                .unwrap()
                .app_id
                .is_none()
        );
    });
}

#[test]
fn unavailable_preferences_fall_back_and_a_failed_handoff_does_not_overwrite_them() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let store = SettingsRepository::open(&fixture.path().join("data"))
            .await
            .unwrap();
        let project = register(&store.projects(), &fixture.path().join("project")).await;
        let missing = open_project(
            store.projects(),
            project,
            OpenChoice::Saved,
            async |_, _| panic!("no saved ID should make no handoff"),
        )
        .await;
        assert!(matches!(missing, Ok(OpenResult::ChooseApp)));
        store
            .projects()
            .save_editor_app(project, "missing.desktop")
            .await
            .unwrap();
        let stale = open_project(
            store.projects(),
            project,
            OpenChoice::Saved,
            async |_, id| {
                assert_eq!(id, "missing.desktop");
                Ok(false)
            },
        )
        .await;
        assert!(matches!(stale, Ok(OpenResult::ChooseApp)));
        let forged = open_project(
            store.projects(),
            project,
            OpenChoice::Remember("forged.desktop".into()),
            async |_, _| Ok(false),
        )
        .await;
        assert_eq!(
            serde_json::to_value(forged.unwrap_err()).unwrap()["code"],
            "EDITOR_APP_UNAVAILABLE"
        );
        let rejected = open_project(
            store.projects(),
            project,
            OpenChoice::Remember("rejecting.desktop".into()),
            async |_, _| {
                Err(IpcError::new(
                    ErrorCode::EditorLaunchFailed,
                    "fixture",
                    false,
                ))
            },
        )
        .await;
        assert_eq!(
            serde_json::to_value(rejected.unwrap_err()).unwrap()["code"],
            "EDITOR_LAUNCH_FAILED"
        );
        assert_eq!(
            store
                .projects()
                .editor_target(project)
                .await
                .unwrap()
                .app_id
                .as_deref(),
            Some("missing.desktop")
        );
    });
}

#[test]
fn a_replaced_root_is_refused_at_handoff() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let store = SettingsRepository::open(&fixture.path().join("data"))
            .await
            .unwrap();
        let root = fixture.path().join("project");
        let project = register(&store.projects(), &root).await;
        let refused = open_project(
            store.projects(),
            project,
            OpenChoice::Once("fixture.desktop".into()),
            async |target, _| {
                fs::rename(&root, root.with_extension("old")).unwrap();
                fs::create_dir(&root).unwrap();
                target.verify_root().map_err(project_error)?;
                panic!("replaced root should make no handoff")
            },
        )
        .await;
        assert_eq!(
            serde_json::to_value(refused.unwrap_err()).unwrap()["code"],
            json!("PROJECT_ROOT_CHANGED")
        );
    });
}
