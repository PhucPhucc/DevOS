use std::{sync::Arc, time::Duration};

use serde::Deserialize;
use tauri::{Manager, Runtime, Webview, ipc::Request};

use crate::{
    metrics::{
        Metrics,
        session::{MonitorSample, SystemMonitorSession},
    },
    repositories::settings::MonitoringMode,
};

use super::{ErrorCode, IpcError, operation_error, startup_error, storage_state, validate_request};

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
            if gpu_selected && !matches!(webview.window().is_visible(), Ok(true)) {
                return Err(paused());
            }
            metrics.select_gpu(gpu_selected);
            return Ok(());
        }
        MonitoringRequest::Processes(ProcessesSelection { processes_selected }) => {
            if processes_selected && !matches!(webview.window().is_visible(), Ok(true)) {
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
    if !matches!(webview.window().is_visible(), Ok(true)) {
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
    if refresh && !matches!(webview.window().is_visible(), Ok(true)) {
        return Err(paused());
    }
    webview
        .state::<Arc<SystemMonitorSession>>()
        .read(refresh, after_sequence)
        .await
        .ok_or_else(paused)
}

fn paused() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Continuous monitoring paused.",
        true,
    )
}
