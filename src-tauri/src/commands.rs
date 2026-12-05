mod profiles;
pub(crate) use profiles::ProfileRunner;
mod containers;
mod dotfiles;
mod linux;
mod listeners;
mod services;
mod system_monitor;
mod workspace;

use std::{borrow::Cow, io::ErrorKind};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tauri::{
    Manager, Runtime, State, Webview,
    ipc::{InvokeBody, JavaScriptChannelId, Request},
};

use crate::{
    containers::Containers,
    linux::niri_visibility::NiriVisibility,
    metrics::{Metrics, SampleError, SystemSnapshot, session::SystemMonitorSession},
    repositories::settings::{
        MonitoringInterval, MonitoringMode, MotionPreference, Settings, SettingsError,
        SettingsPatch, SettingsRepository,
    },
    webview::{MAIN_WEBVIEW, is_window_effectively_visible},
};

type Storage = Result<SettingsRepository, SettingsError>;

const SQLITE_PERM: u32 = 3;
const SQLITE_BUSY: u32 = 5;
const SQLITE_LOCKED: u32 = 6;
const SQLITE_READONLY: u32 = 8;
const SQLITE_AUTH: u32 = 23;
const SQLITE_PRIMARY_CODE_MASK: u32 = 0xff;

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ErrorCode {
    InvalidInput,
    PermissionDenied,
    Timeout,
    Unavailable,
    Internal,
    ProjectNotFound,
    ProjectRootMissing,
    ProjectRootChanged,
    UnsupportedPath,
    EditorAppUnavailable,
    EditorLaunchFailed,
    ServiceNotFound,
    ServiceNameConflict,
    ExecutableNotFound,
    CwdUnavailable,
    InvalidHealthUrl,
    ManifestUnavailable,
    ServiceNotApproved,
    ServiceAlreadyRunning,
    ServiceNotRunning,
    ServiceRunNotFound,
    ServiceRunning,
    ServiceSpawnFailed,
    ServiceStopFailed,
    ForceStopNotReady,
    DockerDisabled,
    DockerUnavailable,
    ContainerNotFound,
    ContainerActionFailed,
    ProfileNotFound,
    ProfileNameConflict,
    ProfileChanged,
    ProfileNotRunnable,
    ProfileBusy,
    ProfileRunNotFound,
    ProfileTargetInUse,
}

#[derive(Debug, Serialize)]
struct IpcError {
    code: ErrorCode,
    message: Cow<'static, str>,
    retryable: bool,
}

impl IpcError {
    fn new(code: ErrorCode, message: &'static str, retryable: bool) -> Self {
        Self {
            code,
            message: Cow::Borrowed(message),
            retryable,
        }
    }

    fn owned(code: ErrorCode, message: String, retryable: bool) -> Self {
        Self {
            code,
            message: Cow::Owned(message),
            retryable,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum StorageStatus {
    Available,
    Denied,
    Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum StorageReason {
    Initializing,
    PermissionDenied,
    StorageUnavailable,
}

#[derive(Serialize)]
struct CapabilityDto {
    id: &'static str,
    status: StorageStatus,
    reason: Option<StorageReason>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsDto {
    motion_preference: MotionPreference,
    docker_enabled: bool,
    monitoring_mode: MonitoringMode,
    monitoring_interval_ms: MonitoringInterval,
    updated_at: Option<String>,
}

impl From<Settings> for SettingsDto {
    fn from(settings: Settings) -> Self {
        Self {
            motion_preference: settings.motion_preference,
            docker_enabled: settings.docker_enabled,
            monitoring_mode: settings.monitoring_mode,
            monitoring_interval_ms: settings.monitoring_interval_ms,
            updated_at: settings.updated_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct VisibilityRequest {
    on_change: JavaScriptChannelId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateRequest {
    motion_preference: Option<MotionPreference>,
    docker_enabled: Option<bool>,
    monitoring_mode: Option<MonitoringMode>,
    monitoring_interval_ms: Option<MonitoringInterval>,
}

pub fn register<R: Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder
        .manage(std::sync::Arc::new(ProfileRunner::new()))
        .manage(workspace::ProjectDialogs::default())
        .manage(Metrics::default())
        .manage(std::sync::Arc::new(SystemMonitorSession::default()))
        .manage(std::sync::Arc::new(NiriVisibility::default()))
        .manage(crate::listeners::Listeners::default())
        .manage(Containers::default())
        .manage(std::sync::Arc::new(linux::LinuxReads::default()))
        .manage(std::sync::Arc::new(dotfiles::DotfileOperations::default()))
        .manage(std::sync::Arc::new(
            crate::linux::dotfiles::DotfileWriteGate::default(),
        ))
        .invoke_handler(tauri::generate_handler![
            get_capabilities,
            get_settings,
            update_settings,
            workspace::register_project,
            workspace::list_projects,
            workspace::reverify_project,
            workspace::remove_project,
            workspace::get_git_status,
            editor::list_editor_apps,
            editor::open_editor_once,
            editor::open_editor_and_remember,
            editor::open_saved_editor,
            get_system_snapshot,
            system_monitor::set_system_monitoring,
            system_monitor::read_system_monitor,
            system_monitor::signal_system_process,
            watch_window_visibility,
            listeners::list_listeners,
            listeners::get_listener_counts,
            listeners::get_listener_processes,
            services::list_service_definitions,
            services::suggest_project_scripts,
            services::create_service_definition,
            services::update_service_definition,
            services::approve_service_definition,
            services::delete_service_definition,
            services::start_service,
            services::stop_service,
            services::force_stop_service,
            services::list_service_runs,
            services::get_service_run_logs,
            containers::list_containers,
            containers::get_container_details,
            containers::container_action,
            containers::get_container_logs,
            linux::get_os_info,
            linux::list_packages,
            linux::list_units,
            linux::user_unit_action,
            dotfiles::preview_config_change,
            dotfiles::list_config_backups,
            dotfiles::create_config_backup,
            dotfiles::preview_config_restore,
            dotfiles::restore_config_backup,
            profiles::list_profiles,
            profiles::create_profile,
            profiles::update_profile,
            profiles::delete_profile,
            profiles::preview_profile,
            profiles::run_profile,
            profiles::get_profile_run,
            profiles::cancel_profile,
        ])
}

#[tauri::command]
fn watch_window_visibility<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<(), IpcError> {
    let VisibilityRequest { on_change } = validate_request(
        &webview,
        request,
        "This window cannot subscribe to desktop visibility.",
        "The desktop visibility request is invalid.",
    )?;
    let visibility = webview
        .state::<std::sync::Arc<NiriVisibility>>()
        .inner()
        .clone();
    let app_id = webview.config().identifier.clone();
    if visibility.subscribe(on_change.channel_on(webview)) {
        tauri::async_runtime::spawn(async move { visibility.watch(&app_id).await });
    }
    Ok(())
}

#[tauri::command]
async fn get_system_snapshot<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<SystemSnapshot, IpcError> {
    validate_request::<EmptyRequest, _>(
        &webview,
        request,
        "This window cannot access system metrics.",
        "The system metrics request is invalid.",
    )?;
    let metrics = webview.try_state::<Metrics>().ok_or_else(|| {
        IpcError::new(
            ErrorCode::Unavailable,
            "System monitoring is unavailable.",
            false,
        )
    })?;
    if !is_window_effectively_visible(&webview.window()) {
        return Err(IpcError::new(
            ErrorCode::Unavailable,
            "System monitoring paused.",
            true,
        ));
    }
    metrics.snapshot().await.map_err(|error| match error {
        SampleError::Timeout => {
            IpcError::new(ErrorCode::Timeout, "The system sample took too long.", true)
        }
        SampleError::Internal => IpcError::new(
            ErrorCode::Internal,
            "DevOS could not complete the system sample.",
            false,
        ),
        SampleError::Paused => {
            IpcError::new(ErrorCode::Unavailable, "System monitoring paused.", true)
        }
    })
}

#[tauri::command]
fn get_capabilities<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<[CapabilityDto; 1], IpcError> {
    validate_settings_request::<EmptyRequest, _>(&webview, request)?;
    let state = webview.try_state::<Storage>();
    let (status, reason) = match state.as_deref() {
        None => (
            StorageStatus::Unavailable,
            Some(StorageReason::Initializing),
        ),
        Some(Ok(_)) => (StorageStatus::Available, None),
        Some(Err(error)) if permission_denied(error) => {
            (StorageStatus::Denied, Some(StorageReason::PermissionDenied))
        }
        Some(Err(_)) => (
            StorageStatus::Unavailable,
            Some(StorageReason::StorageUnavailable),
        ),
    };
    Ok([CapabilityDto {
        id: "settingsStorage",
        status,
        reason,
    }])
}

#[tauri::command]
async fn get_settings<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<SettingsDto, IpcError> {
    validate_settings_request::<EmptyRequest, _>(&webview, request)?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?;
    repository
        .get()
        .await
        .map(SettingsDto::from)
        .map_err(|error| operation_error(&error))
}

#[tauri::command]
async fn update_settings<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<SettingsDto, IpcError> {
    let patch = validate_settings_request::<UpdateRequest, _>(&webview, request)?;
    if patch.motion_preference.is_none()
        && patch.docker_enabled.is_none()
        && patch.monitoring_mode.is_none()
        && patch.monitoring_interval_ms.is_none()
    {
        return Err(IpcError::new(
            ErrorCode::InvalidInput,
            "The settings request is invalid.",
            false,
        ));
    }
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?;
    let updated = repository
        .update(SettingsPatch {
            motion_preference: patch.motion_preference,
            docker_enabled: patch.docker_enabled,
            monitoring_mode: patch.monitoring_mode,
            monitoring_interval_ms: patch.monitoring_interval_ms,
        })
        .await
        .map_err(|error| operation_error(&error))?;
    if patch.monitoring_mode.is_some() && updated.monitoring_mode == MonitoringMode::Adaptive {
        webview
            .state::<std::sync::Arc<SystemMonitorSession>>()
            .stop(&webview.state::<Metrics>());
    }
    if !updated.docker_enabled
        && let Some(containers) = webview.try_state::<Containers>()
    {
        containers.clear_cache().await;
    }
    Ok(SettingsDto::from(updated))
}

fn validate_settings_request<T: DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    validate_request(
        webview,
        request,
        "This window cannot access settings.",
        "The settings request is invalid.",
    )
}

fn validate_request<T: DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
    denied_message: &'static str,
    invalid_message: &'static str,
) -> Result<T, IpcError> {
    if webview.label() != MAIN_WEBVIEW {
        return Err(IpcError::new(
            ErrorCode::PermissionDenied,
            denied_message,
            false,
        ));
    }

    if let InvokeBody::Json(value) = request.body()
        && value.is_object()
        && let Ok(input) = T::deserialize(value)
    {
        return Ok(input);
    }

    Err(IpcError::new(
        ErrorCode::InvalidInput,
        invalid_message,
        false,
    ))
}

fn storage_state<R: Runtime>(webview: &Webview<R>) -> Result<State<'_, Storage>, IpcError> {
    webview.try_state().ok_or_else(|| {
        IpcError::new(
            ErrorCode::Unavailable,
            "Settings storage is starting.",
            true,
        )
    })
}

fn startup_error(error: &SettingsError) -> IpcError {
    if permission_denied(error) {
        return permission_error();
    }
    IpcError::new(
        ErrorCode::Unavailable,
        "Settings storage could not open. Restart DevOS to try again.",
        false,
    )
}

fn operation_error(error: &SettingsError) -> IpcError {
    if permission_denied(error) {
        return permission_error();
    }
    if matches!(error, SettingsError::Database(sqlx::Error::PoolTimedOut))
        || matches!(
            sqlite_primary_code(error),
            Some(SQLITE_BUSY | SQLITE_LOCKED)
        )
    {
        return IpcError::new(
            ErrorCode::Timeout,
            "Settings storage is busy. Try again.",
            true,
        );
    }
    IpcError::new(ErrorCode::Internal, "The settings operation failed.", false)
}

fn permission_error() -> IpcError {
    IpcError::new(
        ErrorCode::PermissionDenied,
        "DevOS cannot access its settings storage. Check the permissions on your app data directory.",
        false,
    )
}

fn permission_denied(error: &SettingsError) -> bool {
    matches!(error, SettingsError::StoragePath(source) if source.kind() == ErrorKind::PermissionDenied)
        || matches!(
            sqlite_primary_code(error),
            Some(SQLITE_PERM | SQLITE_READONLY | SQLITE_AUTH)
        )
}

fn sqlite_primary_code(error: &SettingsError) -> Option<u32> {
    let SettingsError::Database(sqlx::Error::Database(error)) = error else {
        return None;
    };
    error
        .code()?
        .parse::<u32>()
        .ok()
        .map(|code| code & SQLITE_PRIMARY_CODE_MASK)
}
mod editor;
