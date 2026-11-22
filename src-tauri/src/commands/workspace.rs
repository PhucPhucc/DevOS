use std::path::PathBuf;

use gtk::{
    ButtonsType, FileChooserAction, FileChooserDialog, MessageDialog, MessageType, ResponseType,
    prelude::*,
};
use serde::{Deserialize, Serialize};
use tauri::{
    Runtime, State, Webview,
    async_runtime::{Mutex, channel},
    ipc::Request,
};
use uuid::Uuid;

use super::{ErrorCode, IpcError, SettingsError, operation_error, startup_error, storage_state};
use crate::{
    git_status::{self, GitStatus, Unavailable},
    repositories::projects::{Project, ProjectError, RootState},
};

#[derive(Default)]
pub(super) struct ProjectDialogs(pub(super) Mutex<()>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ProjectRequest {
    pub(super) project_id: Uuid,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum RegisterResult {
    Registered { project: Project },
    AlreadyRegistered { project: Project },
    Cancelled,
}

#[derive(Serialize)]
pub(super) struct ProjectList {
    projects: Vec<Project>,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum RemoveResult {
    Removed,
    Cancelled,
}

#[tauri::command]
pub(super) async fn register_project<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<RegisterResult, IpcError> {
    validate::<EmptyRequest, _>(&webview, request)?;
    let _dialog = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();

    let Some(path) = native_dialog(&webview, |parent| {
        let chooser = FileChooserDialog::with_buttons(
            Some("Register project"),
            Some(parent),
            FileChooserAction::SelectFolder,
            &[
                ("Cancel", ResponseType::Cancel),
                ("Register", ResponseType::Accept),
            ],
        );
        chooser.set_modal(true);
        chooser.set_local_only(true);
        let result = if chooser.run() == ResponseType::Accept {
            chooser.filename().map(Some).ok_or_else(unsupported_path)
        } else {
            Ok(None::<PathBuf>)
        };
        chooser.close();
        result
    })
    .await?
    else {
        return Ok(RegisterResult::Cancelled);
    };

    let (inserted, project) = repository.register(path).await.map_err(project_error)?;
    Ok(if inserted {
        RegisterResult::Registered { project }
    } else {
        RegisterResult::AlreadyRegistered { project }
    })
}

#[tauri::command]
pub(super) async fn list_projects<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ProjectList, IpcError> {
    validate::<EmptyRequest, _>(&webview, request)?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();
    let projects = repository.list().await.map_err(project_error)?;
    Ok(ProjectList { projects })
}

#[tauri::command]
pub(super) async fn get_git_status<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<GitStatus, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let _action = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();
    match repository.open_registered_root(input.project_id).await {
        Ok(root) => Ok(git_status::sample(root).await),
        Err(ProjectError::Root(RootState::Denied)) => {
            Ok(GitStatus::unavailable(Unavailable::AccessDenied))
        }
        Err(error) => Err(project_error(error)),
    }
}

#[tauri::command]
pub(super) async fn remove_project<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<RemoveResult, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let _dialog = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();

    let target = repository
        .registered_path(input.project_id)
        .await
        .map_err(project_error)?;
    let description = format!(
        "Remove this folder from the Workspace registry? Its files will stay on disk.\n\n{}",
        display_path(&target)
    );
    let confirmed = native_dialog(&webview, move |parent| {
        let dialog = MessageDialog::builder()
            .transient_for(parent)
            .modal(true)
            .message_type(MessageType::Warning)
            .buttons(ButtonsType::None)
            .title("Remove project")
            .text("Remove project?")
            .secondary_text(description)
            .build();
        dialog.add_button("Cancel", ResponseType::Cancel);
        dialog.add_button("Remove", ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        let confirmed = dialog.run() == ResponseType::Accept;
        dialog.close();
        Ok(confirmed)
    })
    .await?;

    if !confirmed {
        return Ok(RemoveResult::Cancelled);
    }
    repository
        .remove(input.project_id)
        .await
        .map_err(project_error)?;
    Ok(RemoveResult::Removed)
}

pub(super) fn validate<T: serde::de::DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    super::validate_request(
        webview,
        request,
        "This window cannot access the workspace.",
        "The workspace request is invalid.",
    )
}

pub(super) async fn native_dialog<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    show: impl FnOnce(&gtk::ApplicationWindow) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .gtk_window()
                .map_err(|_| dialog_unavailable())
                .and_then(|parent| show(&parent));
            let _ = sender.try_send(result);
        })
        .map_err(|_| dialog_unavailable())?;
    receiver.recv().await.ok_or_else(dialog_unavailable)?
}

pub(super) fn display_path(path: &str) -> String {
    let mut display = String::new();
    for character in path.chars() {
        match character {
            '\\' => display.push_str("\\\\"),
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => {
                display.extend(character.escape_unicode());
            }
            _ if character.is_control() => display.extend(character.escape_unicode()),
            _ => display.push(character),
        }
    }
    display
}

pub(super) fn dialog_busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Wait for the current Workspace action and try again.",
        true,
    )
}

fn dialog_unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "DevOS could not open the native dialog.",
        false,
    )
}

fn unsupported_path() -> IpcError {
    IpcError::new(
        ErrorCode::UnsupportedPath,
        "Choose a local project folder whose path is valid UTF-8. The filesystem root cannot be registered.",
        false,
    )
}

pub(super) fn project_error(error: ProjectError) -> IpcError {
    match error {
        ProjectError::NotFound => IpcError::new(
            ErrorCode::ProjectNotFound,
            "This project is no longer registered.",
            false,
        ),
        ProjectError::UnsupportedPath => unsupported_path(),
        ProjectError::Root(RootState::Missing) => IpcError::new(
            ErrorCode::ProjectRootMissing,
            "This project folder is missing.",
            false,
        ),
        ProjectError::Root(RootState::Changed) => IpcError::new(
            ErrorCode::ProjectRootChanged,
            "The folder changed or its path uses a symbolic link. Remove any existing entry and select the original folder directly.",
            false,
        ),
        ProjectError::Root(RootState::Denied) => IpcError::new(
            ErrorCode::PermissionDenied,
            "DevOS cannot access this folder. Check its directory permissions.",
            false,
        ),
        ProjectError::Filesystem => IpcError::new(
            ErrorCode::Unavailable,
            "DevOS could not verify the project folder.",
            false,
        ),
        ProjectError::Task | ProjectError::Root(RootState::Available) => {
            IpcError::new(ErrorCode::Internal, "The workspace request failed.", false)
        }
        ProjectError::Database(error) => operation_error(&SettingsError::Database(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::display_path;

    #[test]
    fn confirmation_path_escapes_controls_bidi_and_literal_backslashes() {
        assert_eq!(
            display_path("/tmp/%s<&>\\name\n\u{202e}"),
            r"/tmp/%s<&>\\name\u{a}\u{202e}"
        );
    }
}
