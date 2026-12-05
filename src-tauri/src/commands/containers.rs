#[cfg(target_os = "linux")]
use gtk::{ButtonsType, MessageDialog, MessageType, ResponseType, prelude::*};
use serde::Deserialize;
use tauri::{Manager, Runtime, State, Webview, async_runtime::channel, ipc::Request};

use super::{
    ErrorCode, IpcError, operation_error, startup_error, storage_state, validate_request,
    workspace::ProjectDialogs,
};
use crate::{
    containers::{
        ContainerAction, ContainerActionError, ContainerActionResult, ContainerDetail,
        ContainerDetailError, ContainerInventorySnapshot, ContainerLogError, ContainerLogsDto,
        Containers, PrepareActionOutcome, PreparedContainerAction,
    },
    webview::is_window_effectively_visible,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ContainerDetailsRequest {
    container_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ContainerActionRequest {
    container_id: String,
    action: ContainerAction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ContainerLogsRequest {
    container_id: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    after_sequence: Option<u64>,
    #[serde(default)]
    before_sequence: Option<u64>,
    #[serde(default)]
    limit: Option<u16>,
}

#[tauri::command]
pub(super) async fn list_containers<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ContainerInventorySnapshot, IpcError> {
    validate_request::<EmptyRequest, _>(
        &webview,
        request,
        "This window cannot access container inventory.",
        "The container inventory request is invalid.",
    )?;

    if !is_window_effectively_visible(&webview.window()) {
        return Err(IpcError::new(
            ErrorCode::Unavailable,
            "Container monitoring paused.",
            true,
        ));
    }

    let containers = webview.try_state::<Containers>().ok_or_else(|| {
        IpcError::new(
            ErrorCode::DockerUnavailable,
            "Container monitoring is unavailable.",
            false,
        )
    })?;

    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?;
    let settings = repository
        .get()
        .await
        .map_err(|error| operation_error(&error))?;

    if !settings.docker_enabled {
        containers.clear_cache().await;
        return Ok(Containers::disabled_snapshot());
    }

    let projects = repository.projects().list().await.unwrap_or_default();
    Ok(containers.inventory(&projects).await)
}

#[tauri::command]
pub(super) async fn get_container_details<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ContainerDetail, IpcError> {
    let input = validate_request::<ContainerDetailsRequest, _>(
        &webview,
        request,
        "This window cannot access container details.",
        "The container detail request is invalid.",
    )?;

    let containers = webview.try_state::<Containers>().ok_or_else(|| {
        IpcError::new(
            ErrorCode::DockerUnavailable,
            "Container monitoring is unavailable.",
            false,
        )
    })?;

    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?;
    let settings = repository
        .get()
        .await
        .map_err(|error| operation_error(&error))?;

    if !settings.docker_enabled {
        return Err(IpcError::new(
            ErrorCode::DockerDisabled,
            "Docker integration is disabled in Settings.",
            false,
        ));
    }

    let projects = repository.projects().list().await.unwrap_or_default();
    containers
        .inspect_container(&input.container_id, &projects)
        .await
        .map_err(map_detail_error)
}

#[tauri::command]
pub(super) async fn container_action<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ContainerActionResult, IpcError> {
    let input = validate_request::<ContainerActionRequest, _>(
        &webview,
        request,
        "This window cannot control containers.",
        "The container action request is invalid.",
    )?;

    let dialog = dialogs
        .try_lock_modal()
        .map_err(|_| container_dialog_busy())?;

    let containers = webview.try_state::<Containers>().ok_or_else(|| {
        IpcError::new(
            ErrorCode::DockerUnavailable,
            "Container management is unavailable.",
            false,
        )
    })?;

    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?;
    let settings = repository
        .get()
        .await
        .map_err(|error| operation_error(&error))?;

    if !settings.docker_enabled {
        return Err(IpcError::new(
            ErrorCode::DockerDisabled,
            "Docker integration is disabled in Settings.",
            false,
        ));
    }

    let projects = repository.projects().list().await.unwrap_or_default();
    let prepared = match containers
        .prepare_action(&input.container_id, input.action, &projects)
        .await
        .map_err(map_action_error)?
    {
        PrepareActionOutcome::AlreadyInState(detail) => {
            return Ok(ContainerActionResult::AlreadyInState { detail });
        }
        PrepareActionOutcome::NeedsConfirmation(prepared) => prepared,
    };

    let dialog_copy = format_action_confirmation(&prepared);
    let confirmed = {
        #[cfg(target_os = "linux")]
        {
            let message_type = if dialog_copy.is_warning {
                MessageType::Warning
            } else {
                MessageType::Question
            };
            on_containers_main_window(&webview, move |parent| {
                let dialog = MessageDialog::builder()
                    .transient_for(parent)
                    .modal(true)
                    .message_type(message_type)
                    .buttons(ButtonsType::None)
                    .use_markup(false)
                    .title(dialog_copy.title)
                    .text(dialog_copy.primary)
                    .secondary_text(dialog_copy.secondary)
                    .build();
                dialog.set_secondary_use_markup(false);
                dialog.add_button("Cancel", ResponseType::Cancel);
                dialog.add_button(dialog_copy.confirm_label, ResponseType::Accept);
                dialog.set_default_response(ResponseType::Cancel);
                let accepted = dialog.run() == ResponseType::Accept;
                dialog.close();
                Ok(accepted)
            })
            .await?
        }
        #[cfg(windows)]
        {
            on_containers_main_window(&webview, move |owner| {
                crate::windows_dialogs::confirm_dialog(
                    owner,
                    dialog_copy.title,
                    &dialog_copy.primary,
                    &dialog_copy.secondary,
                    dialog_copy.confirm_label,
                    dialog_copy.is_warning,
                )
                .map_err(|_| containers_window_unavailable())
            })
            .await?
        }
    };
    drop(dialog);

    if !confirmed {
        return Ok(ContainerActionResult::Cancelled);
    }

    containers
        .commit_action(&prepared, &projects)
        .await
        .map_err(map_action_error)
}

#[tauri::command]
pub(super) async fn get_container_logs<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ContainerLogsDto, IpcError> {
    let input = validate_request::<ContainerLogsRequest, _>(
        &webview,
        request,
        "This window cannot access container logs.",
        "The container logs request is invalid.",
    )?;

    let containers = webview.try_state::<Containers>().ok_or_else(|| {
        IpcError::new(
            ErrorCode::DockerUnavailable,
            "Container monitoring is unavailable.",
            false,
        )
    })?;

    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?;
    let settings = repository
        .get()
        .await
        .map_err(|error| operation_error(&error))?;

    if !settings.docker_enabled {
        containers.clear_cache().await;
        return Err(IpcError::new(
            ErrorCode::DockerDisabled,
            "Docker integration is disabled in Settings.",
            false,
        ));
    }

    containers
        .get_container_logs(
            &input.container_id,
            input.session_id.as_deref(),
            input.after_sequence,
            input.before_sequence,
            input.limit,
        )
        .await
        .map_err(map_log_error)
}

struct ActionConfirmationCopy {
    is_warning: bool,
    title: &'static str,
    primary: String,
    secondary: String,
    confirm_label: &'static str,
}

fn format_action_confirmation(prepared: &PreparedContainerAction) -> ActionConfirmationCopy {
    let compose_line = prepared
        .compose
        .as_ref()
        .map(|c| {
            format!(
                "\nCompose: {}{}",
                c.project,
                c.service
                    .as_deref()
                    .map(|s| format!(" / {s}"))
                    .unwrap_or_default()
            )
        })
        .unwrap_or_default();

    let effect = match prepared.action {
        ContainerAction::Start => "Docker Engine will start this container.",
        ContainerAction::Stop => {
            #[cfg(windows)]
            {
                "Docker Engine will request a graceful stop and wait up to 10 seconds before forcing stop. Unsaved in-memory state may be lost."
            }
            #[cfg(not(windows))]
            {
                "Docker Engine will send SIGTERM and wait up to 10 seconds before forcing stop. Unsaved in-memory state may be lost."
            }
        }
        ContainerAction::Restart => {
            "Docker Engine will stop and restart this container, briefly interrupting active connections."
        }
    };

    ActionConfirmationCopy {
        is_warning: !matches!(prepared.action, ContainerAction::Start),
        title: match prepared.action {
            ContainerAction::Start => "Start container",
            ContainerAction::Stop => "Stop container",
            ContainerAction::Restart => "Restart container",
        },
        primary: format!(
            "{} container \"{}\"?",
            prepared.action.title_label(),
            prepared.name
        ),
        secondary: format!(
            "Container ID: {}\nImage: {}{}\n\n{}",
            prepared.short_id, prepared.image, compose_line, effect
        ),
        confirm_label: prepared.action.title_label(),
    }
}

#[cfg(target_os = "linux")]
async fn on_containers_main_window<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    run: impl FnOnce(&gtk::ApplicationWindow) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .gtk_window()
                .map_err(|_| containers_window_unavailable())
                .and_then(|parent| run(&parent));
            let _ = sender.try_send(result);
        })
        .map_err(|_| containers_window_unavailable())?;
    receiver
        .recv()
        .await
        .ok_or_else(containers_window_unavailable)?
}

#[cfg(windows)]
async fn on_containers_main_window<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    run: impl FnOnce(windows::Win32::Foundation::HWND) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .hwnd()
                .map_err(|_| containers_window_unavailable())
                .and_then(|hwnd| run(windows::Win32::Foundation::HWND(hwnd.0)));
            let _ = sender.try_send(result);
        })
        .map_err(|_| containers_window_unavailable())?;
    receiver
        .recv()
        .await
        .ok_or_else(containers_window_unavailable)?
}

fn container_dialog_busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Wait for the current dialog action to finish and try again.",
        true,
    )
}

fn containers_window_unavailable() -> IpcError {
    #[cfg(windows)]
    let message = "The native Windows window is unavailable.";
    #[cfg(not(windows))]
    let message = "The native Containers window is unavailable.";
    IpcError::new(ErrorCode::Unavailable, message, false)
}

fn docker_permission_denied() -> IpcError {
    #[cfg(windows)]
    let message = r"DevOS does not have permission to access the Docker Desktop named pipe (\\.\pipe\docker_engine).";
    #[cfg(not(windows))]
    let message = "DevOS does not have permission to access the Docker socket.";
    IpcError::new(ErrorCode::PermissionDenied, message, false)
}

fn map_detail_error(error: ContainerDetailError) -> IpcError {
    match error {
        ContainerDetailError::InvalidId => IpcError::new(
            ErrorCode::InvalidInput,
            "The container ID is invalid.",
            false,
        ),
        ContainerDetailError::PermissionDenied => docker_permission_denied(),
        ContainerDetailError::Timeout => IpcError::new(
            ErrorCode::Timeout,
            "Docker Engine timed out while inspecting the container.",
            true,
        ),
        ContainerDetailError::NotFound => IpcError::new(
            ErrorCode::ContainerNotFound,
            "The requested container was not found.",
            false,
        ),
        ContainerDetailError::Unavailable(message) => {
            IpcError::owned(ErrorCode::DockerUnavailable, message, true)
        }
    }
}

fn map_action_error(error: ContainerActionError) -> IpcError {
    match error {
        ContainerActionError::InvalidId => IpcError::new(
            ErrorCode::InvalidInput,
            "The container ID is invalid.",
            false,
        ),
        ContainerActionError::PermissionDenied => docker_permission_denied(),
        ContainerActionError::Timeout => IpcError::new(
            ErrorCode::Timeout,
            "Docker Engine timed out while running the container action.",
            true,
        ),
        ContainerActionError::NotFound => IpcError::new(
            ErrorCode::ContainerNotFound,
            "The requested container was not found.",
            false,
        ),
        ContainerActionError::ActionInProgress => IpcError::new(
            ErrorCode::Unavailable,
            "A lifecycle action is already running for this container.",
            true,
        ),
        ContainerActionError::IdentityChanged => IpcError::new(
            ErrorCode::ContainerActionFailed,
            "The container was replaced before confirmation completed. Refresh and try again.",
            true,
        ),
        ContainerActionError::InvalidState(message) | ContainerActionError::Failed(message) => {
            IpcError::owned(ErrorCode::ContainerActionFailed, message, false)
        }
        ContainerActionError::Unavailable(message) => {
            IpcError::owned(ErrorCode::DockerUnavailable, message, true)
        }
    }
}

fn map_log_error(error: ContainerLogError) -> IpcError {
    match error {
        ContainerLogError::InvalidId => IpcError::new(
            ErrorCode::InvalidInput,
            "The container ID is invalid.",
            false,
        ),
        ContainerLogError::InvalidCursor(message) => {
            IpcError::owned(ErrorCode::InvalidInput, message.to_owned(), false)
        }
        ContainerLogError::PermissionDenied => docker_permission_denied(),
        ContainerLogError::NotFound => IpcError::new(
            ErrorCode::ContainerNotFound,
            "The requested container was not found.",
            false,
        ),
        ContainerLogError::Unavailable(message) => {
            IpcError::owned(ErrorCode::DockerUnavailable, message, true)
        }
    }
}
