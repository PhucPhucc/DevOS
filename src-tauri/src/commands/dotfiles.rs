#[cfg(target_os = "linux")]
use std::{sync::Arc, time::Duration};

#[cfg(target_os = "linux")]
use gtk::{ButtonsType, MessageDialog, MessageType, ResponseType, prelude::*};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use tauri::Manager;
use tauri::{Runtime, Webview, ipc::Request};
#[cfg(target_os = "linux")]
use tokio::{sync::Semaphore, time::timeout};
use uuid::Uuid;

#[cfg(windows)]
use crate::linux::dotfiles::{
    self, ConfigBackup, DotfileError, DotfilePreview, DotfileTarget,
    restore::{RestorePreview, RestoreResult},
};
#[cfg(target_os = "linux")]
use crate::{
    linux::dotfiles::{
        self, ConfigBackup, DotfileError, DotfilePreview, DotfileTarget, DotfileWriteGate,
    },
    services::ServiceSupervisor,
};
#[cfg(target_os = "linux")]
use dotfiles::restore::{PreparedRestore, RestorePreview, RestoreResult, lookup_backup};

#[cfg(target_os = "linux")]
use super::workspace::{ProjectDialogs, on_main_window};
use super::{EmptyRequest, ErrorCode, IpcError, startup_error, storage_state, validate_request};

#[cfg_attr(windows, derive(Default))]
pub(super) struct DotfileOperations {
    #[cfg(target_os = "linux")]
    read: Arc<Semaphore>,
}

#[cfg(target_os = "linux")]
impl Default for DotfileOperations {
    fn default() -> Self {
        Self {
            read: Arc::new(Semaphore::new(1)),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRequest {
    target: DotfileTarget,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BackupRequest {
    target: DotfileTarget,
    expected_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RestorePreviewRequest {
    backup_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RestoreRequest {
    backup_id: Uuid,
    expected_revision: String,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum BackupResult {
    Created { backup: ConfigBackup },
    Cancelled,
}

#[tauri::command]
pub(super) async fn preview_config_change<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<DotfilePreview, IpcError> {
    let PreviewRequest { target } = validate(&webview, request)?;
    #[cfg(target_os = "linux")]
    {
        read_source(&webview, move || {
            Ok(dotfiles::read_source(&dotfiles::config_root()?, target)?.preview())
        })
        .await
    }
    #[cfg(windows)]
    {
        let _ = target;
        Err(windows_dotfiles_unavailable())
    }
}

#[tauri::command]
pub(super) async fn list_config_backups<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Vec<ConfigBackup>, IpcError> {
    validate::<EmptyRequest, _>(&webview, request)?;
    let storage = storage_state(&webview)?;
    let repository = storage.inner().as_ref().map_err(startup_error)?;
    dotfiles::list_backups(repository.pool())
        .await
        .map_err(dotfile_error)
}

#[tauri::command]
pub(super) async fn create_config_backup<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<BackupResult, IpcError> {
    let BackupRequest {
        target,
        expected_sha256,
    } = validate(&webview, request)?;
    if !valid_digest(&expected_sha256) {
        return Err(IpcError::new(
            ErrorCode::InvalidInput,
            "Preview the dotfile before creating a backup.",
            false,
        ));
    }
    #[cfg(windows)]
    {
        let _ = target;
        Err(windows_dotfiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        let supervisor = webview
            .try_state::<ServiceSupervisor>()
            .ok_or_else(profile_error)?;
        supervisor
            .ensure_profile_owner()
            .map_err(|_| profile_error())?;
        let storage = storage_state(&webview)?;
        let repository = storage.inner().as_ref().map_err(startup_error)?;
        let writes = webview.state::<Arc<DotfileWriteGate>>().inner().clone();
        let permit = writes.try_admit().ok_or_else(busy)?;
        let (root, prepared) = read_source(&webview, move || {
            let root = dotfiles::config_root()?;
            let source = dotfiles::read_source(&root, target)?;
            if !source.matches_checksum(&expected_sha256) {
                return Err(DotfileError::Changed);
            }
            Ok((root, source))
        })
        .await?;
        let path = prepared.display_path();
        let confirmed = confirm(
            &webview,
            "Confirm dotfile backup",
            "Create a backup of this file?",
            "Create backup",
            format!("{path}\n\nDevOS will keep a private copy of the original file."),
            MessageType::Question,
        )
        .await?;
        if !confirmed {
            return Ok(BackupResult::Cancelled);
        }

        let source = read_source(&webview, move || prepared.recheck(&root)).await?;
        supervisor
            .ensure_profile_owner()
            .map_err(|_| profile_error())?;
        let data = data_dir(&webview)?;
        let pool = repository.pool().clone();
        // Keep the write slot for the worker's lifetime, even if the IPC caller goes away.
        let backup = tauri::async_runtime::spawn(async move {
            let _permit = permit;
            dotfiles::create_backup(&pool, data, source, &writes).await
        })
        .await
        .map_err(|_| dotfile_error(DotfileError::Storage))?
        .map_err(dotfile_error)?;
        Ok(BackupResult::Created { backup })
    }
}

#[tauri::command]
pub(super) async fn preview_config_restore<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<RestorePreview, IpcError> {
    let RestorePreviewRequest { backup_id } = validate(&webview, request)?;
    #[cfg(windows)]
    {
        let _ = backup_id;
        Err(windows_dotfiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        let storage = storage_state(&webview)?;
        let repository = storage.inner().as_ref().map_err(startup_error)?;
        let record = lookup_backup(repository.pool(), backup_id)
            .await
            .map_err(dotfile_error)?;
        let data = data_dir(&webview)?;
        read_source(&webview, move || {
            Ok(PreparedRestore::inspect(dotfiles::config_root()?, data, record)?.preview())
        })
        .await
    }
}

#[tauri::command]
pub(super) async fn restore_config_backup<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<RestoreResult, IpcError> {
    let RestoreRequest {
        backup_id,
        expected_revision,
    } = validate(&webview, request)?;
    if !valid_digest(&expected_revision) {
        return Err(IpcError::new(
            ErrorCode::InvalidInput,
            "Preview the restore before continuing.",
            false,
        ));
    }
    #[cfg(windows)]
    {
        let _ = backup_id;
        Err(windows_dotfiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        let supervisor = webview
            .try_state::<ServiceSupervisor>()
            .ok_or_else(profile_error)?;
        supervisor
            .ensure_profile_owner()
            .map_err(|_| profile_error())?;
        let storage = storage_state(&webview)?;
        let repository = storage.inner().as_ref().map_err(startup_error)?;
        let writes = webview.state::<Arc<DotfileWriteGate>>().inner().clone();
        let permit = writes.try_admit().ok_or_else(busy)?;
        let record = lookup_backup(repository.pool(), backup_id)
            .await
            .map_err(dotfile_error)?;
        let data = data_dir(&webview)?;
        let checked_revision = expected_revision.clone();
        let prepared = read_source(&webview, move || {
            let prepared = PreparedRestore::inspect(dotfiles::config_root()?, data, record)?;
            if !prepared.matches_revision(&checked_revision) {
                return Err(DotfileError::Changed);
            }
            Ok(prepared)
        })
        .await?;
        if prepared.already_matches() {
            return Ok(RestoreResult::Unchanged);
        }
        let path = prepared.display_path();
        let effect = if prepared.target_exists() {
            "DevOS will back up the current file, then replace it with the selected backup."
        } else {
            "DevOS will recreate the missing file from the selected backup."
        };
        if !confirm(
            &webview,
            "Confirm dotfile restore",
            "Restore this configuration file?",
            "Restore",
            format!("{path}\n\n{effect}"),
            MessageType::Warning,
        )
        .await?
        {
            return Ok(RestoreResult::Cancelled);
        }
        let prepared = read_source(&webview, move || prepared.recheck(&expected_revision)).await?;
        supervisor
            .ensure_profile_owner()
            .map_err(|_| profile_error())?;
        let pool = repository.pool().clone();
        tauri::async_runtime::spawn(async move {
            let _permit = permit;
            prepared.restore(&pool, &writes).await
        })
        .await
        .map_err(|_| dotfile_error(DotfileError::Storage))?
        .map_err(dotfile_error)
    }
}

#[cfg(windows)]
fn windows_dotfiles_unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Linux dotfile management is only available on Linux.",
        false,
    )
}

#[cfg(target_os = "linux")]
fn data_dir<R: Runtime>(webview: &Webview<R>) -> Result<std::path::PathBuf, IpcError> {
    webview
        .app_handle()
        .path()
        .app_local_data_dir()
        .map_err(|_| dotfile_error(DotfileError::Storage))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(target_os = "linux")]
async fn confirm<R: Runtime>(
    webview: &Webview<R>,
    title: &'static str,
    question: &'static str,
    label: &'static str,
    detail: String,
    tone: MessageType,
) -> Result<bool, IpcError> {
    let dialogs = webview.state::<ProjectDialogs>();
    let _modal = dialogs.try_lock_modal().map_err(|_| busy())?;
    on_main_window(webview, move |parent| {
        let dialog = MessageDialog::builder()
            .modal(true)
            .transient_for(parent)
            .message_type(tone)
            .title(title)
            .buttons(ButtonsType::None)
            .use_markup(false)
            .text(question)
            .secondary_text(detail)
            .build();
        dialog.set_secondary_use_markup(false);
        dialog.add_button("Cancel", ResponseType::Cancel);
        dialog.add_button(label, ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        let accepted = dialog.run() == ResponseType::Accept;
        dialog.close();
        Ok(accepted)
    })
    .await
}

#[cfg(target_os = "linux")]
async fn read_source<R: Runtime, T: Send + 'static>(
    webview: &Webview<R>,
    read: impl FnOnce() -> Result<T, DotfileError> + Send + 'static,
) -> Result<T, IpcError> {
    let ops = webview.state::<Arc<DotfileOperations>>().inner().clone();
    let permit = Arc::clone(&ops.read)
        .try_acquire_owned()
        .map_err(|_| busy())?;
    let task = tauri::async_runtime::spawn_blocking(move || {
        let _permit = permit;
        read().map_err(dotfile_error)
    });
    timeout(Duration::from_secs(2), task)
        .await
        .map_err(|_| {
            IpcError::new(
                ErrorCode::Timeout,
                "Reading the dotfile took too long.",
                true,
            )
        })?
        .map_err(|_| dotfile_error(DotfileError::Unavailable))?
}

fn validate<T: serde::de::DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    let input = validate_request(
        webview,
        request,
        "This window cannot access dotfiles.",
        "The dotfile request is invalid.",
    )?;
    if !matches!(webview.window().is_visible(), Ok(true)) {
        return Err(IpcError::new(
            ErrorCode::Unavailable,
            "Dotfile access is paused while the window is hidden.",
            true,
        ));
    }
    Ok(input)
}

#[cfg(target_os = "linux")]
fn busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Wait for the current operation to finish.",
        true,
    )
}

#[cfg(target_os = "linux")]
fn profile_error() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Only the DevOS instance that owns this profile can back up or restore dotfiles.",
        true,
    )
}

#[cfg(target_os = "linux")]
fn dotfile_error(error: DotfileError) -> IpcError {
    let (code, message, retryable) = match error {
        DotfileError::Missing => (
            ErrorCode::Unavailable,
            "The configuration file was not found.",
            true,
        ),
        DotfileError::PermissionDenied => (
            ErrorCode::PermissionDenied,
            "DevOS could not verify safe ownership or access. Ensure the configuration path and app storage are owned by your user and not writable by group or others.",
            false,
        ),
        DotfileError::UnsafePath => (
            ErrorCode::UnsupportedPath,
            "This dotfile path or file type is unsupported.",
            false,
        ),
        DotfileError::TooLarge => (
            ErrorCode::Unavailable,
            "The configuration file exceeds 128 KiB.",
            false,
        ),
        DotfileError::InvalidText => (
            ErrorCode::Unavailable,
            "The configuration file is not supported UTF-8 text.",
            false,
        ),
        DotfileError::Changed => (
            ErrorCode::Unavailable,
            "The configuration file changed. Refresh the preview before continuing.",
            true,
        ),
        DotfileError::BackupMissing => (
            ErrorCode::Unavailable,
            "The selected backup was not found.",
            true,
        ),
        DotfileError::BackupInvalid => (
            ErrorCode::Unavailable,
            "DevOS could not verify the selected backup.",
            false,
        ),
        DotfileError::AccessPolicy => (
            ErrorCode::PermissionDenied,
            "DevOS could not verify or preserve the file's access permissions.",
            false,
        ),
        DotfileError::Closing => (
            ErrorCode::Unavailable,
            "DevOS is closing. The dotfile change was cancelled before publication.",
            true,
        ),
        DotfileError::Storage => (
            ErrorCode::Unavailable,
            "DevOS could not complete the backup storage operation.",
            true,
        ),
        DotfileError::Unavailable => (
            ErrorCode::Unavailable,
            "DevOS could not read the configuration file.",
            true,
        ),
    };
    IpcError::new(code, message, retryable)
}

#[cfg(windows)]
fn dotfile_error(error: DotfileError) -> IpcError {
    match error {
        DotfileError::Storage => IpcError::new(
            ErrorCode::Unavailable,
            "DevOS could not complete the backup storage operation.",
            true,
        ),
    }
}
