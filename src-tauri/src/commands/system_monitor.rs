use std::{sync::Arc, time::Duration};

#[cfg(target_os = "linux")]
use gtk::{ButtonsType, MessageDialog, MessageType, ResponseType, prelude::*};
use serde::Deserialize;
use tauri::{
    Manager, Runtime, State, Webview,
    async_runtime::{channel, spawn_blocking},
    ipc::Request,
};

use crate::{
    metrics::{
        Metrics, PrepareOutcome, PreparedProcessSignal, ProcessSignalAction, ProcessSignalError,
        ProcessSignalOutcome, ProcessSignalResult, parse_process_identity,
        session::{MonitorSample, SystemMonitorSession},
    },
    repositories::{services::validation::display_text, settings::MonitoringMode},
    services::ServiceSupervisor,
};

use super::{
    ErrorCode, IpcError, operation_error, startup_error, storage_state, validate_request,
    workspace::ProjectDialogs,
};
use crate::webview::is_window_effectively_visible;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionRequest {
    active: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GpuSelection {
    gpu_selected: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProcessesSelection {
    processes_selected: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MonitoringRequest {
    Session(SessionRequest),
    Gpu(GpuSelection),
    Processes(ProcessesSelection),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadRequest {
    refresh: bool,
    after_sequence: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SignalProcessRequest {
    process_id: String,
    action: ProcessSignalAction,
}

#[tauri::command]
pub(super) async fn set_system_monitoring<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<(), IpcError> {
    let monitoring = validate_request(
        &webview,
        request,
        "This window cannot control system monitoring.",
        "The monitoring session request is invalid.",
    )?;
    let metrics = webview.state::<Metrics>();
    let active = match monitoring {
        MonitoringRequest::Session(SessionRequest { active }) => active,
        MonitoringRequest::Gpu(GpuSelection { gpu_selected }) => {
            if gpu_selected && !is_window_effectively_visible(&webview.window()) {
                return Err(paused());
            }
            metrics.select_gpu(gpu_selected);
            return Ok(());
        }
        MonitoringRequest::Processes(ProcessesSelection { processes_selected }) => {
            if processes_selected && !is_window_effectively_visible(&webview.window()) {
                return Err(paused());
            }
            metrics.select_processes(processes_selected);
            return Ok(());
        }
    };
    let session = webview.state::<Arc<SystemMonitorSession>>();
    if !active {
        session.stop(&metrics);
        return Ok(());
    }
    if !is_window_effectively_visible(&webview.window()) {
        return Err(paused());
    }
    let revision = session.reserve_configuration();
    let storage = storage_state(&webview)?;
    let settings = storage
        .inner()
        .as_ref()
        .map_err(startup_error)?
        .get()
        .await
        .map_err(|err| operation_error(&err))?;
    if settings.monitoring_mode != MonitoringMode::Continuous {
        return Err(IpcError::new(
            ErrorCode::PermissionDenied,
            "Continuous monitoring must be enabled in Settings.",
            false,
        ));
    }
    let interval = Duration::from_millis(u16::from(settings.monitoring_interval_ms).into());
    if !session.configure(&metrics, revision, interval) {
        return Err(paused());
    }
    Ok(())
}

#[tauri::command]
pub(super) async fn read_system_monitor<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Vec<MonitorSample>, IpcError> {
    let ReadRequest {
        refresh,
        after_sequence,
    } = validate_request(
        &webview,
        request,
        "This window cannot read continuous system monitoring.",
        "The monitoring read request is invalid.",
    )?;
    if refresh && !is_window_effectively_visible(&webview.window()) {
        return Err(paused());
    }
    webview
        .state::<Arc<SystemMonitorSession>>()
        .read(refresh, after_sequence)
        .await
        .ok_or_else(paused)
}

#[tauri::command]
pub(super) async fn signal_system_process<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ProcessSignalResult, IpcError> {
    let input: SignalProcessRequest = validate_request(
        &webview,
        request,
        "This window cannot control system processes.",
        "The process signal request is invalid.",
    )?;
    if !is_window_effectively_visible(&webview.window()) {
        return Err(signal_window_error());
    }
    let metrics = webview
        .try_state::<Metrics>()
        .ok_or_else(signal_window_error)?;
    let _action = metrics
        .try_acquire_process_action()
        .ok_or_else(|| signal_error(ProcessSignalError::ActionInProgress))?;
    let dialog = dialogs.try_lock_modal().map_err(|_| {
        IpcError::new(
            ErrorCode::Unavailable,
            "Wait for the current dialog to finish.",
            true,
        )
    })?;
    let key = parse_process_identity(&input.process_id).map_err(signal_error)?;
    let owned_runs = match webview.try_state::<ServiceSupervisor>() {
        Some(supervisor) => supervisor.active_owned_runs().await,
        None => Vec::new(),
    };
    let action = input.action;
    let prepared = spawn_blocking(move || PreparedProcessSignal::prepare(key, action, &owned_runs))
        .await
        .map_err(|_| {
            signal_error(ProcessSignalError::ReadFailed(
                "DevOS could not inspect the target process.",
            ))
        })?
        .map_err(signal_error)?;
    let prepared = match prepared {
        PrepareOutcome::AlreadyExited => {
            metrics.invalidate_after_process_signal().await;
            if let Some(session) = webview.try_state::<Arc<SystemMonitorSession>>() {
                session.invalidate_coalesce();
            }
            return Ok(ProcessSignalResult {
                outcome: ProcessSignalOutcome::AlreadyExited,
                message: None,
            });
        }
        PrepareOutcome::Ready(prepared) => prepared,
    };

    let (title, primary, secondary, confirm_label, is_warning) = prepared.confirmation();
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    #[cfg(target_os = "linux")]
    {
        let message_type = if is_warning {
            MessageType::Warning
        } else {
            MessageType::Question
        };
        webview
            .run_on_main_thread(move || {
                let result = window
                    .gtk_window()
                    .map_err(|_| signal_window_error())
                    .map(|parent| {
                        let dialog = MessageDialog::builder()
                            .transient_for(&parent)
                            .modal(true)
                            .message_type(message_type)
                            .buttons(ButtonsType::None)
                            .use_markup(false)
                            .title(title)
                            .text(primary)
                            .secondary_text(secondary)
                            .build();
                        dialog.set_secondary_use_markup(false);
                        dialog.add_button("Cancel", ResponseType::Cancel);
                        dialog.add_button(confirm_label, ResponseType::Accept);
                        dialog.set_default_response(ResponseType::Cancel);
                        let confirmed = dialog.run() == ResponseType::Accept;
                        dialog.close();
                        confirmed
                    });
                let _ = sender.try_send(result);
            })
            .map_err(|_| signal_window_error())?;
    }
    #[cfg(windows)]
    {
        webview
            .run_on_main_thread(move || {
                let result = window
                    .hwnd()
                    .map_err(|_| signal_window_error())
                    .and_then(|hwnd| {
                        crate::windows_dialogs::confirm_dialog(
                            windows::Win32::Foundation::HWND(hwnd.0),
                            title,
                            &primary,
                            &secondary,
                            confirm_label,
                            is_warning,
                        )
                        .map_err(|_| signal_window_error())
                    });
                let _ = sender.try_send(result);
            })
            .map_err(|_| signal_window_error())?;
    }
    let confirmed = receiver.recv().await.ok_or_else(signal_window_error)??;
    drop(dialog);
    if !confirmed {
        return Ok(ProcessSignalResult {
            outcome: ProcessSignalOutcome::Cancelled,
            message: None,
        });
    }

    #[cfg(target_os = "linux")]
    let result = {
        let outcome = spawn_blocking(move || prepared.execute())
            .await
            .map_err(|_| {
                signal_error(ProcessSignalError::ReadFailed(
                    "DevOS could not complete the process action.",
                ))
            })?
            .map_err(signal_error)?;
        ProcessSignalResult {
            outcome,
            message: None,
        }
    };
    #[cfg(windows)]
    let result = spawn_blocking(move || prepared.execute())
        .await
        .map_err(|_| {
            signal_error(ProcessSignalError::ReadFailed(
                "DevOS could not complete the process action.",
            ))
        })?
        .map_err(signal_error)?;

    if matches!(
        result.outcome,
        ProcessSignalOutcome::Sent | ProcessSignalOutcome::AlreadyExited
    ) {
        metrics.invalidate_after_process_signal().await;
        if let Some(session) = webview.try_state::<Arc<SystemMonitorSession>>() {
            session.invalidate_coalesce();
        }
    }
    Ok(result)
}

fn signal_window_error() -> IpcError {
    #[cfg(windows)]
    let message = "The native Windows window is unavailable.";
    #[cfg(not(windows))]
    let message = "The native Linux window is unavailable.";
    IpcError::new(ErrorCode::Unavailable, message, true)
}

fn signal_error(error: ProcessSignalError) -> IpcError {
    match error {
        ProcessSignalError::InvalidProcessId => IpcError::new(
            ErrorCode::InvalidInput,
            "Select a valid running process.",
            false,
        ),
        ProcessSignalError::ForeignOwner => IpcError::new(
            ErrorCode::PermissionDenied,
            "Only processes owned by your user account can be signaled.",
            false,
        ),
        ProcessSignalError::ProtectedProcess(reason) => {
            IpcError::new(ErrorCode::PermissionDenied, reason, false)
        }
        ProcessSignalError::ManagedByServices {
            service_name,
            project_name,
        } => IpcError::owned(
            ErrorCode::ServiceRunning,
            format!(
                "Process belongs to managed service \"{}\" in project \"{}\". Stop it from Services instead.",
                display_text(&service_name),
                display_text(&project_name),
            ),
            false,
        ),
        ProcessSignalError::ActionInProgress => IpcError::new(
            ErrorCode::Unavailable,
            "A process action is already in progress.",
            true,
        ),
        ProcessSignalError::ReadFailed(reason) => {
            IpcError::new(ErrorCode::Unavailable, reason, false)
        }
    }
}

fn paused() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Continuous monitoring paused.",
        true,
    )
}
