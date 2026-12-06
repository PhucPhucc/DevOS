use std::time::Duration;

#[cfg(target_os = "linux")]
use gtk::{ButtonsType, MessageDialog, MessageType, ResponseType, prelude::*};
use serde::{Deserialize, de::DeserializeOwned};
#[cfg(target_os = "linux")]
use tauri::async_runtime::channel;
use tauri::{Manager, Runtime, State, Webview, ipc::Request};
use tokio::{sync::Semaphore, time::timeout};

#[cfg(target_os = "linux")]
use crate::linux::{
    InventoryIssue, OsInfo, PackageInventory, PreparedUnitAction, UnitAction, UnitActionError,
    UnitActionResult, UnitInventory, UnitScope, list_packages as read_packages,
    list_units as read_units, read_os_info, valid_service_name,
};
#[cfg(windows)]
use crate::linux::{
    InventoryIssue, OsInfo, PackageInventory, UnitAction, UnitActionResult, UnitInventory,
    UnitScope, list_packages as read_packages, list_units as read_units, read_os_info,
    valid_service_name,
};

use super::{EmptyRequest, ErrorCode, IpcError, validate_request, workspace::ProjectDialogs};

pub(super) struct LinuxReads {
    os: std::sync::Arc<Semaphore>,
    packages: Semaphore,
    user_units: std::sync::Arc<Semaphore>,
    system_units: std::sync::Arc<Semaphore>,
    #[cfg(target_os = "linux")]
    pub(super) unit_action: std::sync::Arc<Semaphore>,
}

impl Default for LinuxReads {
    fn default() -> Self {
        Self {
            os: std::sync::Arc::new(Semaphore::new(1)),
            packages: Semaphore::new(1),
            user_units: std::sync::Arc::new(Semaphore::new(1)),
            system_units: std::sync::Arc::new(Semaphore::new(1)),
            #[cfg(target_os = "linux")]
            unit_action: std::sync::Arc::new(Semaphore::new(1)),
        }
    }
}

#[tauri::command]
pub(super) async fn get_os_info<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<OsInfo, IpcError> {
    validate_read::<EmptyRequest, _>(&webview, request)?;
    let reads = webview
        .state::<std::sync::Arc<LinuxReads>>()
        .inner()
        .clone();
    let permit = std::sync::Arc::clone(&reads.os)
        .try_acquire_owned()
        .map_err(|_| busy())?;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        Ok(read_os_info())
    });
    timeout(Duration::from_secs(1), task)
        .await
        .map_err(|_| {
            IpcError::new(
                ErrorCode::Timeout,
                "Reading OS information took too long.",
                true,
            )
        })?
        .map_err(|_| {
            IpcError::new(
                ErrorCode::Internal,
                "DevOS could not read OS information.",
                false,
            )
        })?
}

#[tauri::command]
pub(super) async fn list_packages<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<PackageInventory, IpcError> {
    validate_read::<EmptyRequest, _>(&webview, request)?;
    let reads = webview.state::<std::sync::Arc<LinuxReads>>();
    let _permit = reads.packages.try_acquire().map_err(|_| busy())?;
    Ok(read_packages().await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitRequest {
    scope: UnitScope,
}

#[tauri::command]
pub(super) async fn list_units<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<UnitInventory, IpcError> {
    let UnitRequest { scope } = validate_read(&webview, request)?;
    #[cfg(target_os = "linux")]
    {
        let reads = webview.state::<std::sync::Arc<LinuxReads>>();
        let gate = match scope {
            UnitScope::User => &reads.user_units,
            UnitScope::System => &reads.system_units,
        };
        let _permit = gate.try_acquire().map_err(|_| busy())?;
        read_units(scope).await.map_err(unit_error)
    }
    #[cfg(windows)]
    {
        let reads = webview
            .state::<std::sync::Arc<LinuxReads>>()
            .inner()
            .clone();
        let gate = match scope {
            UnitScope::User => &reads.user_units,
            UnitScope::System => &reads.system_units,
        };
        let permit = std::sync::Arc::clone(gate)
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read_units(scope)
        });
        timeout(Duration::from_secs(3), task)
            .await
            .map_err(|_| unit_error(InventoryIssue::TimedOut))?
            .map_err(|_| unit_error(InventoryIssue::ReadFailed))?
            .map_err(unit_error)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UnitActionRequest {
    unit_name: String,
    action: UnitAction,
}

#[tauri::command]
pub(super) async fn user_unit_action<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<UnitActionResult, IpcError> {
    let input: UnitActionRequest = validate_request(
        &webview,
        request,
        "This window cannot control user services.",
        "The user service action request is invalid.",
    )?;
    if !valid_service_name(&input.unit_name) {
        return Err(IpcError::new(
            ErrorCode::InvalidInput,
            "Select an exact systemd user service name.",
            false,
        ));
    }
    if !matches!(webview.window().is_visible(), Ok(true)) {
        return Err(action_window_error());
    }
    #[cfg(windows)]
    {
        let _ = (&dialogs, input.action);
        Err(IpcError::new(
            ErrorCode::Unavailable,
            "Windows SCM services are read-only in DevOS. Manage project processes in Services.",
            false,
        ))
    }
    #[cfg(target_os = "linux")]
    {
        let reads = webview.state::<std::sync::Arc<LinuxReads>>();
        let _action = reads.unit_action.try_acquire().map_err(|_| {
            IpcError::new(
                ErrorCode::Unavailable,
                "A user service action is already in progress.",
                true,
            )
        })?;
        let dialog = dialogs.try_lock_modal().map_err(|_| {
            IpcError::new(
                ErrorCode::Unavailable,
                "Wait for the current dialog to finish.",
                true,
            )
        })?;
        let prepared = PreparedUnitAction::prepare(input.unit_name, input.action)
            .await
            .map_err(action_error)?;
        let (primary, secondary) = prepared.confirmation();
        let confirm_label = input.action.label();
        let (sender, mut receiver) = channel(1);
        let window = webview.window();
        webview
            .run_on_main_thread(move || {
                let result = window
                    .gtk_window()
                    .map_err(|_| action_window_error())
                    .map(|parent| {
                        let dialog = MessageDialog::builder()
                            .transient_for(&parent)
                            .modal(true)
                            .message_type(MessageType::Question)
                            .buttons(ButtonsType::None)
                            .use_markup(false)
                            .title("Confirm user service action")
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
            .map_err(|_| action_window_error())?;
        let confirmed = receiver.recv().await.ok_or_else(action_window_error)??;
        drop(dialog);
        if !confirmed {
            return Ok(UnitActionResult::Cancelled);
        }
        prepared.execute().await.map_err(action_error)
    }
}

fn action_window_error() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "The native Linux window is unavailable.",
        true,
    )
}

#[cfg(target_os = "linux")]
pub(super) fn action_error(error: UnitActionError) -> IpcError {
    let (code, message, retryable) = match error {
        UnitActionError::InvalidName => (
            ErrorCode::InvalidInput,
            "Select an exact systemd user service name.",
            false,
        ),
        UnitActionError::Ineligible => (
            ErrorCode::Unavailable,
            "This action is unavailable for the current user service. Refresh the list and check its state.",
            false,
        ),
        UnitActionError::Changed => (
            ErrorCode::Unavailable,
            "The user service changed during confirmation. Refresh the list and review it again.",
            false,
        ),
        UnitActionError::Busy => (
            ErrorCode::Unavailable,
            "systemd already has a pending job for this user service.",
            true,
        ),
        UnitActionError::Rejected => (
            ErrorCode::Unavailable,
            "systemd rejected the user service action.",
            false,
        ),
        UnitActionError::Read(InventoryIssue::PermissionDenied) => (
            ErrorCode::PermissionDenied,
            "Permission to manage this user service was denied.",
            false,
        ),
        UnitActionError::Read(issue) => return unit_error(issue),
    };
    IpcError::new(code, message, retryable)
}

#[cfg(target_os = "linux")]
fn unit_error(issue: InventoryIssue) -> IpcError {
    let (code, message) = match issue {
        InventoryIssue::SourceMissing => (
            ErrorCode::Unavailable,
            "The systemd manager for this scope is unavailable.",
        ),
        InventoryIssue::PermissionDenied => (
            ErrorCode::PermissionDenied,
            "Permission to read units for this scope was denied.",
        ),
        InventoryIssue::TimedOut => (ErrorCode::Timeout, "Reading systemd units took too long."),
        InventoryIssue::ReadFailed => (
            ErrorCode::Unavailable,
            "DevOS could not read systemd units.",
        ),
        InventoryIssue::MalformedData => (
            ErrorCode::Unavailable,
            "systemd returned unreadable unit data.",
        ),
        InventoryIssue::LimitReached => (
            ErrorCode::Unavailable,
            "systemd exceeded the unit inventory limit.",
        ),
    };
    IpcError::new(code, message, true)
}

#[cfg(windows)]
fn unit_error(issue: InventoryIssue) -> IpcError {
    let (code, message) = match issue {
        InventoryIssue::SourceMissing => (
            ErrorCode::Unavailable,
            "The Windows Service Control Manager is unavailable.",
        ),
        InventoryIssue::PermissionDenied => (
            ErrorCode::PermissionDenied,
            "Permission to read Windows services for this scope was denied.",
        ),
        InventoryIssue::TimedOut => (
            ErrorCode::Timeout,
            "Reading Windows services took too long.",
        ),
        InventoryIssue::ReadFailed => (
            ErrorCode::Unavailable,
            "DevOS could not read Windows services.",
        ),
        InventoryIssue::MalformedData => (
            ErrorCode::Unavailable,
            "Windows returned unreadable service data.",
        ),
        InventoryIssue::LimitReached => (
            ErrorCode::Unavailable,
            "Windows services exceeded the inventory limit.",
        ),
    };
    IpcError::new(code, message, true)
}

fn validate_read<T: DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    let payload = validate_request::<T, _>(
        webview,
        request,
        "This window cannot read Linux inventory.",
        "The Linux inventory request is invalid.",
    )?;
    if !matches!(webview.window().is_visible(), Ok(true)) {
        return Err(IpcError::new(
            ErrorCode::Unavailable,
            "Linux inventory is paused while the window is hidden.",
            true,
        ));
    }
    Ok(payload)
}

fn busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "A Linux inventory read is already in progress.",
        true,
    )
}
