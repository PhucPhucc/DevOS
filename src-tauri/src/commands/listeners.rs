use tauri::{Manager, Runtime, State, Webview, ipc::Request};

use crate::{
    listeners::{ListenerCounts, ListenerSnapshot, Listeners, ProcessSnapshot, ReadError},
    webview::is_window_effectively_visible,
};

use super::{EmptyRequest, ErrorCode, IpcError, Storage, validate_request};

#[tauri::command]
pub(super) async fn list_listeners<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ListenerSnapshot, IpcError> {
    let listeners = validate(&webview, request)?;
    listeners
        .snapshot()
        .await
        .map(|snapshot| (*snapshot).clone())
        .map_err(read_error)
}

#[tauri::command]
pub(super) async fn get_listener_counts<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ListenerCounts, IpcError> {
    let listeners = validate(&webview, request)?;
    listeners.counts().await.map_err(read_error)
}

#[tauri::command]
pub(super) async fn get_listener_processes<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ProcessSnapshot, IpcError> {
    let listeners = validate(&webview, request)?;
    let window = webview.window();
    if !webview
        .url()
        .is_ok_and(|url| url.fragment() == Some("/services"))
        || !is_window_effectively_visible(&window)
        || !matches!(window.is_focused(), Ok(true))
    {
        return Err(read_error(ReadError::Paused));
    }
    let storage = webview.try_state::<Storage>();
    let storage = storage
        .as_ref()
        .and_then(|state| state.inner().as_ref().ok());
    listeners.processes(storage).await.map_err(read_error)
}

fn validate<'a, R: Runtime>(
    webview: &'a Webview<R>,
    request: Request<'_>,
) -> Result<State<'a, Listeners>, IpcError> {
    validate_request::<EmptyRequest, _>(
        webview,
        request,
        "This window cannot access listening ports.",
        "The listening ports request is invalid.",
    )?;
    webview.try_state::<Listeners>().ok_or_else(|| {
        IpcError::new(
            ErrorCode::Unavailable,
            "Listening ports are unavailable.",
            false,
        )
    })
}

fn read_error(error: ReadError) -> IpcError {
    match error {
        ReadError::Internal => IpcError::new(
            ErrorCode::Internal,
            "DevOS could not read the listening ports.",
            true,
        ),
        ReadError::Timeout => IpcError::new(
            ErrorCode::Timeout,
            "The listening ports read timed out.",
            true,
        ),
        ReadError::Paused => IpcError::new(
            ErrorCode::Unavailable,
            "Process attribution is paused.",
            true,
        ),
        ReadError::Busy => IpcError::new(
            ErrorCode::Unavailable,
            "Process attribution is already sampling.",
            true,
        ),
    }
}
