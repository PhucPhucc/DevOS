use serde::Deserialize;
use tauri::{Manager, Runtime, Webview, ipc::Request};

use super::{ErrorCode, IpcError, operation_error, startup_error, storage_state, validate_request};
use crate::containers::{
    ContainerDetail, ContainerDetailError, ContainerInventorySnapshot, Containers,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ContainerDetailsRequest {
    container_id: String,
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

    if !matches!(webview.window().is_visible(), Ok(true)) {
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

fn map_detail_error(error: ContainerDetailError) -> IpcError {
    match error {
        ContainerDetailError::InvalidId => IpcError::new(
            ErrorCode::InvalidInput,
            "The container ID is invalid.",
            false,
        ),
        ContainerDetailError::PermissionDenied => IpcError::new(
            ErrorCode::PermissionDenied,
            "DevOS does not have permission to access the Docker socket.",
            false,
        ),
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
