#[cfg(target_os = "linux")]
use gtk::{gio::prelude::Cast, prelude::WidgetExt};
use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, Webview, ipc::Request};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use super::workspace::on_main_window;
use super::{
    ErrorCode, IpcError, startup_error, storage_state,
    workspace::{ProjectDialogs, ProjectRequest, dialog_busy, project_error, validate},
};
use crate::{
    editor::{AppCatalog, EditorApp, open_folder},
    repositories::projects::{ProjectEditorTarget, ProjectRepository},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct EditorRequest {
    project_id: Uuid,
    app_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EditorApps {
    apps: Vec<EditorApp>,
    saved_app_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum OpenResult {
    Requested,
    ChooseApp,
    PreferenceNotSaved,
}

enum OpenChoice {
    Once(String),
    Remember(String),
    Saved,
}

#[tauri::command]
pub(super) async fn list_editor_apps<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<EditorApps, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let state = storage_state(&webview)?;
    let projects = state.inner().as_ref().map_err(startup_error)?.projects();
    let target = projects
        .editor_target(input.project_id)
        .await
        .map_err(project_error)?;
    tauri::async_runtime::spawn_blocking(move || {
        let catalog = AppCatalog::installed();
        let saved_app_id = target.app_id.filter(|id| catalog.resolve(id).is_some());
        EditorApps {
            apps: catalog.into_entries(),
            saved_app_id,
        }
    })
    .await
    .map_err(|_| {
        IpcError::new(
            ErrorCode::Internal,
            "DevOS could not list installed apps.",
            true,
        )
    })
}

#[tauri::command]
pub(super) async fn open_editor_once<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<OpenResult, IpcError> {
    let input = validate::<EditorRequest, _>(&webview, request)?;
    open_in_session(
        &webview,
        &dialogs,
        input.project_id,
        OpenChoice::Once(input.app_id),
    )
    .await
}

#[tauri::command]
pub(super) async fn open_editor_and_remember<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<OpenResult, IpcError> {
    let input = validate::<EditorRequest, _>(&webview, request)?;
    open_in_session(
        &webview,
        &dialogs,
        input.project_id,
        OpenChoice::Remember(input.app_id),
    )
    .await
}

#[tauri::command]
pub(super) async fn open_saved_editor<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<OpenResult, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    open_in_session(&webview, &dialogs, input.project_id, OpenChoice::Saved).await
}

async fn open_in_session<R: Runtime>(
    webview: &Webview<R>,
    dialogs: &ProjectDialogs,
    project_id: Uuid,
    choice: OpenChoice,
) -> Result<OpenResult, IpcError> {
    let _action = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(webview)?;
    let projects = state.inner().as_ref().map_err(startup_error)?.projects();
    open_project(projects, project_id, choice, async |target, app_id| {
        #[cfg(target_os = "linux")]
        {
            on_main_window(webview, move |window| {
                let catalog = AppCatalog::installed();
                let Some(app) = catalog.resolve(&app_id) else {
                    return Ok(false);
                };
                let (path, _root) = target.verify_root().map_err(project_error)?;
                let context = window.display().app_launch_context().ok_or_else(|| {
                    IpcError::new(
                        ErrorCode::EditorLaunchFailed,
                        "DevOS could not start a desktop launch request.",
                        true,
                    )
                })?;
                open_folder(app, path, Some(context.upcast_ref())).map_err(|_| {
                    IpcError::new(
                        ErrorCode::EditorLaunchFailed,
                        "The desktop could not open the project with this app.",
                        true,
                    )
                })?;
                Ok(true)
            })
            .await
        }
        #[cfg(windows)]
        {
            let _ = webview;
            tauri::async_runtime::spawn_blocking(move || {
                let catalog = AppCatalog::installed();
                let Some(app) = catalog.resolve(&app_id) else {
                    return Ok(false);
                };
                let (path, _root) = target.verify_root().map_err(project_error)?;
                open_folder(app, path).map_err(|_| {
                    IpcError::new(
                        ErrorCode::EditorLaunchFailed,
                        "DevOS could not launch this application for the project folder.",
                        true,
                    )
                })?;
                Ok(true)
            })
            .await
            .map_err(|_| {
                IpcError::new(
                    ErrorCode::EditorLaunchFailed,
                    "DevOS could not launch this application for the project folder.",
                    true,
                )
            })?
        }
    })
    .await
}

async fn open_project(
    projects: ProjectRepository<'_>,
    project_id: Uuid,
    choice: OpenChoice,
    handoff: impl AsyncFnOnce(ProjectEditorTarget, String) -> Result<bool, IpcError>,
) -> Result<OpenResult, IpcError> {
    let target = projects
        .editor_target(project_id)
        .await
        .map_err(project_error)?;
    let (app_id, remember, saved) = match choice {
        OpenChoice::Once(id) => (id, false, false),
        OpenChoice::Remember(id) => (id, true, false),
        OpenChoice::Saved => {
            let Some(id) = target.app_id.clone() else {
                return Ok(OpenResult::ChooseApp);
            };
            (id, false, true)
        }
    };
    if !handoff(target, app_id.clone()).await? {
        return if saved {
            Ok(OpenResult::ChooseApp)
        } else {
            Err(IpcError::new(
                ErrorCode::EditorAppUnavailable,
                "This app is no longer available. Choose another app.",
                true,
            ))
        };
    }
    if remember && projects.save_editor_app(project_id, &app_id).await.is_err() {
        return Ok(OpenResult::PreferenceNotSaved);
    }
    Ok(OpenResult::Requested)
}

#[cfg(test)]
#[path = "editor/tests.rs"]
mod tests;
