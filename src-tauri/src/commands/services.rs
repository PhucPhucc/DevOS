#[cfg(target_os = "linux")]
use gtk::{
    Align, Box as GtkBox, ButtonsType, Dialog, Label, MessageDialog, MessageType, Orientation,
    PolicyType, ResponseType, ScrolledWindow, TextView, WrapMode, pango::WrapMode as PangoWrapMode,
    prelude::*,
};
use serde::{Deserialize, Serialize};
use tauri::async_runtime::channel;
use tauri::{Manager, Runtime, State, Webview, ipc::Request};
use uuid::Uuid;

use super::{
    EmptyRequest, ErrorCode, IpcError, SettingsError, operation_error, startup_error,
    storage_state,
    workspace::{ProjectDialogs, project_error},
};
use crate::{
    repositories::services::{
        ReviewedServiceSnapshot, ServiceDefinitionDto, ServiceDefinitionInput, ServiceDeleteResult,
        ServiceError, ServiceMutationResult, ServiceUpdateInput, ensure_approvable_snapshot,
        manifest::{ManifestReadStatus, ProjectScriptsDto},
        validation::{ManifestSource, display_path_text, display_text},
    },
    services::{
        ForceStopResult, LogQueryCursor, LogUnavailableReason, ServiceRunDto, ServiceRunList,
        ServiceRunLogsDto, ServiceSupervisor, SupervisorError,
    },
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ProjectIdRequest {
    project_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ServiceIdRequest {
    service_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RunIdRequest {
    run_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetServiceRunLogsRequest {
    run_id: Uuid,
    after_sequence: Option<u64>,
    before_sequence: Option<u64>,
    limit: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateServiceRequest {
    project_id: Uuid,
    name: String,
    executable: String,
    args: Vec<String>,
    relative_cwd: String,
    health_url: Option<String>,
    manifest_source: Option<ManifestSource>,
    manifest_script_name: Option<String>,
    converted_from_script: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateServiceRequest {
    service_id: Uuid,
    name: String,
    executable: String,
    args: Vec<String>,
    relative_cwd: String,
    health_url: Option<String>,
    manifest_source: Option<ManifestSource>,
    manifest_script_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServiceDefinitionList {
    services: Vec<ServiceDefinitionDto>,
}

#[tauri::command]
pub(super) async fn list_service_definitions<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ServiceDefinitionList, IpcError> {
    validate_services_request::<EmptyRequest, _>(&webview, request)?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();
    let services = repository.list().await.map_err(service_error)?;
    Ok(ServiceDefinitionList { services })
}

#[tauri::command]
pub(super) async fn suggest_project_scripts<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ProjectScriptsDto, IpcError> {
    let input = validate_services_request::<ProjectIdRequest, _>(&webview, request)?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();
    repository
        .suggest_project_scripts(input.project_id)
        .await
        .map_err(service_error)
}

#[tauri::command]
pub(super) async fn create_service_definition<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ServiceMutationResult, IpcError> {
    let input = validate_services_request::<CreateServiceRequest, _>(&webview, request)?;
    let _dialog = dialogs
        .try_lock_modal()
        .map_err(|_| service_dialog_busy())?;
    let state = storage_state(&webview)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    let _project_guard = supervisor
        .acquire_project_mutation_guard(input.project_id)
        .await
        .map_err(supervisor_error)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();

    repository
        .create_with_approval(
            ServiceDefinitionInput {
                project_id: input.project_id,
                name: input.name,
                executable: input.executable,
                args: input.args,
                relative_cwd: input.relative_cwd,
                health_url: input.health_url,
                manifest_source: input.manifest_source,
                manifest_script_name: input.manifest_script_name,
                converted_from_script: input.converted_from_script,
            },
            async |snapshot| {
                confirm_service_approval_dialog(&webview, "Approve service definition", snapshot)
                    .await
            },
        )
        .await
        .map_err(service_error)
}

#[tauri::command]
pub(super) async fn update_service_definition<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ServiceMutationResult, IpcError> {
    let input = validate_services_request::<UpdateServiceRequest, _>(&webview, request)?;
    let _dialog = dialogs
        .try_lock_modal()
        .map_err(|_| service_dialog_busy())?;
    let state = storage_state(&webview)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    let _lifecycle_guard = supervisor
        .acquire_service_mutation_guard(input.service_id)
        .await
        .map_err(supervisor_error)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();
    let update_input = ServiceUpdateInput {
        service_id: input.service_id,
        name: input.name,
        executable: input.executable,
        args: input.args,
        relative_cwd: input.relative_cwd,
        health_url: input.health_url,
        manifest_source: input.manifest_source,
        manifest_script_name: input.manifest_script_name,
    };

    repository
        .update_with_approval(update_input, async |snapshot| {
            confirm_service_approval_dialog(
                &webview,
                "Approve updated service definition",
                snapshot,
            )
            .await
        })
        .await
        .map_err(service_error)
}

#[tauri::command]
pub(super) async fn approve_service_definition<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ServiceMutationResult, IpcError> {
    let input = validate_services_request::<ServiceIdRequest, _>(&webview, request)?;
    let _dialog = dialogs
        .try_lock_modal()
        .map_err(|_| service_dialog_busy())?;
    let state = storage_state(&webview)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    let _lifecycle_guard = supervisor
        .acquire_service_mutation_guard(input.service_id)
        .await
        .map_err(supervisor_error)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();

    repository
        .approve_with_approval(input.service_id, async |snapshot| {
            confirm_service_approval_dialog(&webview, "Re-approve service definition", snapshot)
                .await
        })
        .await
        .map_err(service_error)
}

#[tauri::command]
pub(super) async fn delete_service_definition<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ServiceDeleteResult, IpcError> {
    let input = validate_services_request::<ServiceIdRequest, _>(&webview, request)?;
    let _dialog = dialogs
        .try_lock_modal()
        .map_err(|_| service_dialog_busy())?;
    let state = storage_state(&webview)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    let _lifecycle_guard = supervisor
        .acquire_service_mutation_guard(input.service_id)
        .await
        .map_err(supervisor_error)?;
    let storage = state.inner().as_ref().map_err(startup_error)?;
    let repository = storage.services();
    super::profiles::ensure_target_unused(storage.pool(), input.service_id, false).await?;

    let target = repository
        .delete_target(input.service_id)
        .await
        .map_err(service_error)?;
    let description = target.confirmation_description();
    let confirmed = {
        #[cfg(target_os = "linux")]
        {
            on_services_main_window(&webview, move |parent| {
                let dialog = MessageDialog::builder()
                    .transient_for(parent)
                    .modal(true)
                    .message_type(MessageType::Warning)
                    .buttons(ButtonsType::None)
                    .title("Delete service")
                    .text("Delete service definition?")
                    .secondary_text(description)
                    .build();
                dialog.add_button("Cancel", ResponseType::Cancel);
                dialog.add_button("Delete", ResponseType::Accept);
                dialog.set_default_response(ResponseType::Cancel);
                let confirmed = dialog.run() == ResponseType::Accept;
                dialog.close();
                Ok(confirmed)
            })
            .await?
        }
        #[cfg(windows)]
        {
            on_services_main_window(&webview, move |owner| {
                crate::windows_dialogs::confirm_warning(
                    owner,
                    "Delete service",
                    "Delete service definition?",
                    &description,
                    "Delete",
                )
                .map_err(|_| services_window_unavailable())
            })
            .await?
        }
    };

    if !confirmed {
        return Ok(ServiceDeleteResult::Cancelled);
    }
    repository
        .delete(input.service_id)
        .await
        .map_err(|err| match err {
            ServiceError::Database(ref db) if super::profiles::is_target_constraint(db) => {
                super::profiles::target_in_use()
            }
            err => service_error(err),
        })?;
    supervisor.purge_service_logs(input.service_id);
    Ok(ServiceDeleteResult::Deleted)
}

#[tauri::command]
pub(super) async fn start_service<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ServiceRunDto, IpcError> {
    let input = validate_services_request::<ServiceIdRequest, _>(&webview, request)?;
    let _storage = storage_state(&webview)?
        .inner()
        .as_ref()
        .map_err(startup_error)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    supervisor
        .start_service(input.service_id)
        .await
        .map_err(supervisor_error)
}

#[tauri::command]
pub(super) async fn stop_service<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ServiceRunDto, IpcError> {
    let input = validate_services_request::<RunIdRequest, _>(&webview, request)?;
    let _storage = storage_state(&webview)?
        .inner()
        .as_ref()
        .map_err(startup_error)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    supervisor
        .stop_service(input.run_id)
        .await
        .map_err(supervisor_error)
}

#[tauri::command]
pub(super) async fn force_stop_service<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ForceStopResult, IpcError> {
    let input = validate_services_request::<RunIdRequest, _>(&webview, request)?;
    let _dialog = dialogs
        .try_lock_modal()
        .map_err(|_| service_dialog_busy())?;
    let _storage = storage_state(&webview)?
        .inner()
        .as_ref()
        .map_err(startup_error)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    let target = supervisor
        .prepare_force_stop(input.run_id)
        .await
        .map_err(supervisor_error)?;
    #[cfg(target_os = "linux")]
    let description = format!(
        "Force stop service \"{}\" in project \"{}\"?\n\nRun ID: {}\n\nDevOS will send SIGKILL to the service process group. Unsaved work in child processes may be lost.",
        display_text(&target.service_name),
        display_text(&target.project_name),
        display_text(&target.run_id),
    );
    #[cfg(windows)]
    let description = format!(
        "Force stop service \"{}\" in project \"{}\"?\n\nRun ID: {}\n\nDevOS will terminate the service Job Object and all child processes immediately. Unsaved work in child processes may be lost.",
        display_text(&target.service_name),
        display_text(&target.project_name),
        display_text(&target.run_id),
    );
    let confirm_result = {
        #[cfg(target_os = "linux")]
        {
            on_services_main_window(&webview, move |parent| {
                let dialog = MessageDialog::builder()
                    .transient_for(parent)
                    .modal(true)
                    .message_type(MessageType::Warning)
                    .buttons(ButtonsType::None)
                    .title("Force stop service")
                    .text("Force stop running service?")
                    .secondary_text(description)
                    .build();
                dialog.add_button("Cancel", ResponseType::Cancel);
                dialog.add_button("Force stop", ResponseType::Accept);
                dialog.set_default_response(ResponseType::Cancel);
                let confirmed = dialog.run() == ResponseType::Accept;
                dialog.close();
                Ok(confirmed)
            })
            .await
        }
        #[cfg(windows)]
        {
            on_services_main_window(&webview, move |owner| {
                crate::windows_dialogs::confirm_warning(
                    owner,
                    "Force stop service",
                    "Force stop running service?",
                    &description,
                    "Force stop",
                )
                .map_err(|_| services_window_unavailable())
            })
            .await
        }
    };
    let confirmed = match confirm_result {
        Ok(confirmed) => confirmed,
        Err(err) => {
            supervisor.cancel_force_stop(&target);
            return Err(err);
        }
    };

    if !confirmed {
        supervisor.cancel_force_stop(&target);
        return Ok(ForceStopResult::Cancelled);
    }
    supervisor
        .commit_force_stop(&target)
        .await
        .map_err(supervisor_error)
}

#[tauri::command]
pub(super) async fn list_service_runs<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ServiceRunList, IpcError> {
    validate_services_request::<EmptyRequest, _>(&webview, request)?;
    let _storage = storage_state(&webview)?
        .inner()
        .as_ref()
        .map_err(startup_error)?;
    let Some(supervisor) = webview.try_state::<ServiceSupervisor>() else {
        return Ok(ServiceRunList {
            runs: Vec::new(),
            supervisor_available: false,
            supervisor_issue: Some("Service supervisor is starting.".to_owned()),
        });
    };
    supervisor.list_runs().await.map_err(supervisor_error)
}

#[tauri::command]
pub(super) async fn get_service_run_logs<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ServiceRunLogsDto, IpcError> {
    let input = validate_services_request::<GetServiceRunLogsRequest, _>(&webview, request)?;
    let cursor = LogQueryCursor::validate(input.after_sequence, input.before_sequence, input.limit)
        .map_err(|message| IpcError::new(ErrorCode::InvalidInput, message, false))?;
    let storage = storage_state(&webview)?
        .inner()
        .as_ref()
        .map_err(startup_error)?;
    let Some(supervisor) = webview.try_state::<ServiceSupervisor>() else {
        let run_id_str = input.run_id.to_string();
        let stored_service_id: Option<String> =
            sqlx::query_scalar("SELECT service_id FROM service_runs WHERE id = ?")
                .bind(&run_id_str)
                .fetch_optional(storage.pool())
                .await
                .map_err(|db_err| operation_error(&SettingsError::Database(db_err)))?;
        let Some(service_id) = stored_service_id else {
            return Err(IpcError::new(
                ErrorCode::ServiceRunNotFound,
                "This service run was not found.",
                false,
            ));
        };
        return Ok(ServiceRunLogsDto::unavailable(
            service_id,
            run_id_str,
            LogUnavailableReason::SupervisorUnavailable,
        ));
    };
    supervisor
        .get_run_logs(input.run_id, cursor)
        .await
        .map_err(supervisor_error)
}

pub(crate) struct ApprovalDialogContent {
    pub(crate) summary: String,
    pub(crate) tracking_change_note: Option<String>,
    pub(crate) metadata: String,
    pub(crate) script_heading: Option<String>,
    pub(crate) previous_script_preview: Option<String>,
    pub(crate) current_script_full: Option<String>,
    pub(crate) script_note: Option<String>,
}

pub(crate) fn format_approval_dialog_content(
    snapshot: &ReviewedServiceSnapshot,
) -> Result<ApprovalDialogContent, ServiceError> {
    ensure_approvable_snapshot(snapshot)?;

    let summary = format!(
        "Review the exact execution settings for \"{}\" in project \"{}\". DevOS will only allow starting this exact approved definition.",
        display_text(&snapshot.name),
        display_text(&snapshot.project_name),
    );

    let args_lines = if snapshot.args.is_empty() {
        "(none)".to_owned()
    } else {
        snapshot
            .args
            .iter()
            .enumerate()
            .map(|(idx, arg)| format!("  [{idx}] {}", display_text(arg)))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let env_list = if snapshot.env_preview.passed_names.is_empty() {
        "(none)".to_owned()
    } else {
        snapshot.env_preview.passed_names.join(", ")
    };

    let entrypoint_block = snapshot
        .resolved_entrypoint
        .as_deref()
        .map(|entrypoint| {
            format!(
                "\n\nVerified runner entrypoint (shell-free):\n  {}",
                display_path_text(entrypoint)
            )
        })
        .unwrap_or_default();

    let metadata = format!(
        "Resolved executable:\n  {}{}\n\nConfigured executable:\n  {}\n\nArguments (argv):\n{}\n\nVerified working folder (cwd):\n  {}\n\nLoopback health URL:\n  {}\n\nLive filtered session environment preview ({} passed, {} filtered at launch; previewed from the current session, values never shown, .env files not read):\n  {}",
        display_path_text(&snapshot.resolved_executable),
        entrypoint_block,
        display_path_text(&snapshot.executable),
        args_lines,
        display_path_text(&snapshot.verified_cwd),
        snapshot
            .health_url
            .as_deref()
            .map(display_text)
            .unwrap_or_else(|| "Not configured".to_owned()),
        snapshot.env_preview.passed_names.len(),
        snapshot.env_preview.filtered_count,
        env_list,
    );

    let (script_heading, previous_script_preview, current_script_full, script_note) = match (
        snapshot.manifest_source,
        snapshot.manifest_script_name.as_deref(),
        snapshot.script_full_display.as_deref(),
    ) {
        (Some(source), Some(script_name), Some(full_script)) => {
            let escaped_name = display_text(script_name);
            let hash_changed = snapshot.previous_script_sha256.is_some()
                && snapshot.previous_script_sha256 != snapshot.script_sha256;
            let previous_preview = if hash_changed {
                snapshot.previous_script_preview.as_deref().map(|preview| {
                    format!(
                        "Previously approved script preview (stored 1,024-character preview):\n  {preview}"
                    )
                })
            } else {
                None
            };
            let heading = if snapshot.script_has_pre_hook || snapshot.script_has_post_hook {
                let mut chain = Vec::with_capacity(3);
                if snapshot.script_has_pre_hook {
                    chain.push(format!("scripts.pre{escaped_name}"));
                }
                chain.push(format!("scripts.{escaped_name}"));
                if snapshot.script_has_post_hook {
                    chain.push(format!("scripts.post{escaped_name}"));
                }
                format!(
                    "Manifest scripts ({} · {}) — complete current scripts:",
                    source.as_str(),
                    chain.join(" → ")
                )
            } else {
                format!(
                    "Manifest script ({} · scripts.{escaped_name}) — complete current script:",
                    source.as_str(),
                )
            };
            (
                Some(heading),
                previous_preview,
                Some(full_script.to_owned()),
                Some(format!(
                    "Note: The approval hash covers scripts.{escaped_name} and any pre{escaped_name}/post{escaped_name} lifecycle hooks in {}, not imported files or dependencies.",
                    source.as_str()
                )),
            )
        }
        _ => (None, None, None, None),
    };

    Ok(ApprovalDialogContent {
        summary,
        tracking_change_note: snapshot.tracking_change_note.clone(),
        metadata,
        script_heading,
        previous_script_preview,
        current_script_full,
        script_note,
    })
}

#[cfg(windows)]
pub(crate) fn format_windows_approval_dialog_parts(
    snapshot: &ReviewedServiceSnapshot,
) -> Result<(String, String, Option<String>), ServiceError> {
    let content = format_approval_dialog_content(snapshot)?;
    let main_body = [content.tracking_change_note, Some(content.metadata)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n");
    let expanded_script = match (content.script_heading, content.current_script_full) {
        (Some(heading), Some(full_script)) => {
            let parts = [
                content.previous_script_preview,
                Some(heading),
                Some(full_script),
                content.script_note,
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            Some(parts.join("\n\n"))
        }
        _ => None,
    };
    Ok((content.summary, main_body, expanded_script))
}

async fn confirm_service_approval_dialog<R: Runtime>(
    webview: &Webview<R>,
    title: &'static str,
    snapshot: &ReviewedServiceSnapshot,
) -> Result<bool, ServiceError> {
    #[cfg(target_os = "linux")]
    {
        let snapshot = snapshot.clone();
        on_services_main_window(webview, move |parent| {
            Ok(show_approval_dialog(parent, title, &snapshot))
        })
        .await
        .map_err(|_| ServiceError::Task)?
    }
    #[cfg(windows)]
    {
        let (instruction, main_body, expanded_script) =
            format_windows_approval_dialog_parts(snapshot)?;
        on_services_main_window(webview, move |owner| {
            crate::windows_dialogs::confirm_service_approval(
                owner,
                title,
                &instruction,
                &main_body,
                expanded_script.as_deref(),
            )
            .map_err(|_| services_window_unavailable())
        })
        .await
        .map_err(|_| ServiceError::Task)
    }
}

#[cfg(target_os = "linux")]
fn show_approval_dialog(
    parent: &gtk::ApplicationWindow,
    title: &str,
    snapshot: &ReviewedServiceSnapshot,
) -> Result<bool, ServiceError> {
    let content = format_approval_dialog_content(snapshot)?;
    let dialog = Dialog::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .default_width(600)
        .default_height(540)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Approve & save", ResponseType::Accept);
    dialog.set_default_response(ResponseType::Cancel);

    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .build();

    let container = GtkBox::new(Orientation::Vertical, 8);
    container.set_margin_top(12);
    container.set_margin_bottom(12);
    container.set_margin_start(14);
    container.set_margin_end(14);

    let summary = Label::new(Some(&content.summary));
    summary.set_use_markup(false);
    summary.set_line_wrap(true);
    summary.set_line_wrap_mode(PangoWrapMode::WordChar);
    summary.set_xalign(0.0);
    summary.set_halign(Align::Start);
    container.pack_start(&summary, false, false, 0);

    if let Some(note) = &content.tracking_change_note {
        let notice = Label::new(Some(note));
        notice.set_use_markup(false);
        notice.set_line_wrap(true);
        notice.set_line_wrap_mode(PangoWrapMode::WordChar);
        notice.set_xalign(0.0);
        notice.set_halign(Align::Start);
        notice.set_selectable(true);
        container.pack_start(&notice, false, false, 0);
    }

    let details_label = Label::new(Some(&content.metadata));
    details_label.set_use_markup(false);
    details_label.set_line_wrap(true);
    details_label.set_line_wrap_mode(PangoWrapMode::WordChar);
    details_label.set_xalign(0.0);
    details_label.set_halign(Align::Start);
    details_label.set_selectable(true);
    container.pack_start(&details_label, false, false, 0);

    if let (Some(heading), Some(full_script)) =
        (&content.script_heading, &content.current_script_full)
    {
        let heading_label = Label::new(Some(heading));
        heading_label.set_use_markup(false);
        heading_label.set_line_wrap(true);
        heading_label.set_line_wrap_mode(PangoWrapMode::WordChar);
        heading_label.set_xalign(0.0);
        heading_label.set_halign(Align::Start);
        container.pack_start(&heading_label, false, false, 0);

        if let Some(prev) = &content.previous_script_preview {
            let prev_label = Label::new(Some(prev));
            prev_label.set_use_markup(false);
            prev_label.set_line_wrap(true);
            prev_label.set_line_wrap_mode(PangoWrapMode::WordChar);
            prev_label.set_xalign(0.0);
            prev_label.set_halign(Align::Start);
            prev_label.set_selectable(true);
            container.pack_start(&prev_label, false, false, 0);
        }

        let script_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Automatic)
            .vscrollbar_policy(PolicyType::Automatic)
            .min_content_height(110)
            .max_content_height(220)
            .hexpand(true)
            .build();
        let script_view = TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(WrapMode::WordChar)
            .build();
        if let Some(buffer) = script_view.buffer() {
            buffer.set_text(full_script);
        }
        script_scroller.add(&script_view);
        container.pack_start(&script_scroller, false, false, 0);

        if let Some(note) = &content.script_note {
            let note_label = Label::new(Some(note));
            note_label.set_use_markup(false);
            note_label.set_line_wrap(true);
            note_label.set_line_wrap_mode(PangoWrapMode::WordChar);
            note_label.set_xalign(0.0);
            note_label.set_halign(Align::Start);
            container.pack_start(&note_label, false, false, 0);
        }
    }

    scroller.add(&container);
    dialog.content_area().pack_start(&scroller, true, true, 0);
    dialog.show_all();

    let accepted = dialog.run() == ResponseType::Accept;
    dialog.close();
    Ok(accepted)
}

fn service_error(error: ServiceError) -> IpcError {
    match error {
        ServiceError::InvalidInput(message) => {
            IpcError::new(ErrorCode::InvalidInput, message, false)
        }
        ServiceError::NotFound => IpcError::new(
            ErrorCode::ServiceNotFound,
            "This service definition no longer exists.",
            false,
        ),
        ServiceError::NameConflict => IpcError::new(
            ErrorCode::ServiceNameConflict,
            "A service with this name already exists in the selected project.",
            false,
        ),
        ServiceError::ExecutableNotFound => IpcError::new(
            ErrorCode::ExecutableNotFound,
            "The executable could not be found or is not an executable file.",
            false,
        ),
        ServiceError::CwdUnavailable => IpcError::new(
            ErrorCode::CwdUnavailable,
            "The working folder could not be verified beneath the registered project root.",
            false,
        ),
        ServiceError::CwdPermissionDenied => IpcError::new(
            ErrorCode::PermissionDenied,
            "DevOS does not have permission to access that working folder.",
            false,
        ),
        ServiceError::InvalidHealthUrl => IpcError::new(
            ErrorCode::InvalidHealthUrl,
            "Health URL must use http or https with localhost, 127.0.0.1, or [::1] and no userinfo.",
            false,
        ),
        ServiceError::ManifestScriptUnavailable(status) => match status {
            ManifestReadStatus::PermissionDenied => IpcError::new(
                ErrorCode::PermissionDenied,
                "DevOS does not have permission to read package.json.",
                false,
            ),
            ManifestReadStatus::SymlinkRejected => IpcError::new(
                ErrorCode::ManifestUnavailable,
                "DevOS rejected package.json because it uses a symbolic link.",
                false,
            ),
            ManifestReadStatus::NotRegularFile => IpcError::new(
                ErrorCode::ManifestUnavailable,
                "DevOS rejected package.json because it is not a regular file.",
                false,
            ),
            ManifestReadStatus::TooLarge => IpcError::new(
                ErrorCode::ManifestUnavailable,
                "package.json exceeds the 256 KiB read limit.",
                false,
            ),
            ManifestReadStatus::Malformed => IpcError::new(
                ErrorCode::ManifestUnavailable,
                "package.json could not be parsed as a valid manifest.",
                false,
            ),
            ManifestReadStatus::Missing
            | ManifestReadStatus::Available
            | ManifestReadStatus::Unreadable => IpcError::new(
                ErrorCode::ManifestUnavailable,
                "The selected script could not be read from package.json.",
                false,
            ),
        },
        ServiceError::NotApproved => IpcError::new(
            ErrorCode::ServiceNotApproved,
            "This service definition must be approved again before starting.",
            false,
        ),
        ServiceError::Project(crate::repositories::projects::ProjectError::Task) => IpcError::new(
            ErrorCode::Internal,
            "The service request did not complete.",
            false,
        ),
        ServiceError::Project(project_err) => project_error(project_err),
        ServiceError::Task => IpcError::new(
            ErrorCode::Internal,
            "The service request did not complete.",
            false,
        ),
        ServiceError::Database(db_err) => operation_error(&SettingsError::Database(db_err)),
    }
}

fn validate_services_request<T: serde::de::DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    super::validate_request(
        webview,
        request,
        "This window cannot access services.",
        "The service request is invalid.",
    )
}

#[cfg(target_os = "linux")]
async fn on_services_main_window<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    run: impl FnOnce(&gtk::ApplicationWindow) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .gtk_window()
                .map_err(|_| services_window_unavailable())
                .and_then(|parent| run(&parent));
            let _ = sender.try_send(result);
        })
        .map_err(|_| services_window_unavailable())?;
    receiver
        .recv()
        .await
        .ok_or_else(services_window_unavailable)?
}

#[cfg(windows)]
async fn on_services_main_window<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    run: impl FnOnce(windows::Win32::Foundation::HWND) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .hwnd()
                .map_err(|_| services_window_unavailable())
                .and_then(|hwnd| run(windows::Win32::Foundation::HWND(hwnd.0)));
            let _ = sender.try_send(result);
        })
        .map_err(|_| services_window_unavailable())?;
    receiver
        .recv()
        .await
        .ok_or_else(services_window_unavailable)?
}

fn service_dialog_busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Wait for the current Services action and try again.",
        true,
    )
}

fn services_window_unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "The native Services window is unavailable.",
        false,
    )
}

pub(super) fn supervisor_unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "The service supervisor is unavailable for this profile.",
        true,
    )
}

pub(super) fn supervisor_error(error: SupervisorError) -> IpcError {
    match error {
        SupervisorError::Unavailable => IpcError::new(
            ErrorCode::Unavailable,
            "Another DevOS instance owns this profile.",
            false,
        ),
        SupervisorError::ShuttingDown => IpcError::new(
            ErrorCode::Unavailable,
            "DevOS is closing; service start is unavailable.",
            false,
        ),
        SupervisorError::ServiceAlreadyRunning => IpcError::new(
            ErrorCode::ServiceAlreadyRunning,
            "This service already has an active run.",
            false,
        ),
        SupervisorError::ServiceNotRunning => IpcError::new(
            ErrorCode::ServiceNotRunning,
            "This service run is no longer active.",
            false,
        ),
        SupervisorError::RunNotFound => IpcError::new(
            ErrorCode::ServiceRunNotFound,
            "This service run was not found.",
            false,
        ),
        SupervisorError::ServiceRunning => IpcError::new(
            ErrorCode::ServiceRunning,
            "Stop the running service before editing or deleting it.",
            false,
        ),
        SupervisorError::SpawnFailed => IpcError::new(
            ErrorCode::ServiceSpawnFailed,
            "DevOS could not start the service process.",
            false,
        ),
        SupervisorError::AutomationUnconfirmed(_) => IpcError::new(
            ErrorCode::Unavailable,
            "The service launch could not be verified.",
            false,
        ),
        SupervisorError::AutomationTimeout => IpcError::new(
            ErrorCode::Timeout,
            "Checking the service launch took too long.",
            true,
        ),
        SupervisorError::AutomationChanged => IpcError::new(
            ErrorCode::ProfileChanged,
            "The reviewed service launch changed.",
            false,
        ),
        SupervisorError::StopFailed => IpcError::new(
            ErrorCode::ServiceStopFailed,
            "DevOS could not signal the service process group.",
            false,
        ),
        SupervisorError::ForceStopNotReady => IpcError::new(
            ErrorCode::ForceStopNotReady,
            "Force stop is only available after graceful stop times out.",
            false,
        ),
        SupervisorError::Service(err) => service_error(err),
        SupervisorError::Database(db_err) => operation_error(&SettingsError::Database(db_err)),
    }
}

#[cfg(test)]
mod tests {
    use super::format_approval_dialog_content;
    #[cfg(windows)]
    use super::format_windows_approval_dialog_parts;
    use crate::repositories::services::{
        ReviewedServiceSnapshot,
        env::EnvPreviewDto,
        manifest::{MAX_SCRIPT_PREVIEW_CHARS, bounded_display, hash_script_text},
        validation::ManifestSource,
    };

    #[test]
    fn approval_dialog_shows_complete_current_script_even_when_preview_matches() {
        let prefix = format!("echo {}", "a".repeat(MAX_SCRIPT_PREVIEW_CHARS + 50));
        let v1 = format!("{prefix} --old");
        let v2 = format!("{prefix} --new-tail-visible");
        let preview_v1 = bounded_display(&v1, MAX_SCRIPT_PREVIEW_CHARS);
        let preview_v2 = bounded_display(&v2, MAX_SCRIPT_PREVIEW_CHARS);
        assert_eq!(preview_v1, preview_v2);

        let snapshot = ReviewedServiceSnapshot {
            service_id: Some("s1".into()),
            project_id: "p1".into(),
            project_name: "app".into(),
            name: "Dev".into(),
            executable: "bun".into(),
            resolved_executable: "/usr/bin/bun".into(),
            resolved_entrypoint: None,
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            verified_cwd: "/tmp/app".into(),
            health_url: None,
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
            script_has_pre_hook: false,
            script_has_post_hook: false,
            script_sha256: Some(hash_script_text(&v2)),
            script_preview: Some(preview_v2),
            script_full_display: Some(v2.clone()),
            previous_script_sha256: Some(hash_script_text(&v1)),
            previous_script_preview: Some(preview_v1),
            tracking_change_note: None,
            env_preview: EnvPreviewDto {
                passed_names: vec!["HOME".into(), "PATH".into()],
                filtered_count: 1,
            },
            approval_digest: "digest".into(),
        };

        let content = format_approval_dialog_content(&snapshot).unwrap();
        assert!(
            content
                .metadata
                .contains("Live filtered session environment preview (2 passed, 1 filtered at launch; previewed from the current session")
        );
        assert!(
            content
                .previous_script_preview
                .as_deref()
                .unwrap()
                .contains("1,024-character preview")
        );
        assert_eq!(content.current_script_full.as_deref(), Some(v2.as_str()));
        assert!(
            content
                .current_script_full
                .as_deref()
                .unwrap()
                .ends_with("--new-tail-visible")
        );
    }

    #[test]
    fn approval_dialog_rejects_tracked_snapshot_without_complete_script_text() {
        let snapshot = ReviewedServiceSnapshot {
            service_id: Some("s1".into()),
            project_id: "p1".into(),
            project_name: "app".into(),
            name: "Dev".into(),
            executable: "bun".into(),
            resolved_executable: "/usr/bin/bun".into(),
            resolved_entrypoint: None,
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            verified_cwd: "/tmp/app".into(),
            health_url: None,
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
            script_has_pre_hook: false,
            script_has_post_hook: false,
            script_sha256: Some(hash_script_text("vite --port 5173")),
            script_preview: Some("vite --port 5173".into()),
            script_full_display: None,
            previous_script_sha256: None,
            previous_script_preview: None,
            tracking_change_note: None,
            env_preview: EnvPreviewDto {
                passed_names: vec!["PATH".into()],
                filtered_count: 0,
            },
            approval_digest: "digest".into(),
        };

        assert!(matches!(
            format_approval_dialog_content(&snapshot),
            Err(
                crate::repositories::services::ServiceError::ManifestScriptUnavailable(
                    crate::repositories::services::manifest::ManifestReadStatus::Unreadable
                )
            )
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn repro_f02_approval_dialog_and_digest_bind_pre_main_and_post_hooks() {
        use std::{ffi::OsString, fs, os::unix::fs::PermissionsExt};
        use tauri::async_runtime::block_on;
        use tempfile::tempdir;
        use uuid::Uuid;

        use crate::repositories::{
            services::{
                ApprovalStatus, ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv,
                validation::ManifestSource,
            },
            settings::SettingsRepository,
        };

        block_on(async {
            let fixture = tempdir().unwrap();
            let bin_dir = fixture.path().join("bin");
            fs::create_dir(&bin_dir).unwrap();
            let bun_bin = bin_dir.join("bun");
            fs::write(&bun_bin, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&bun_bin, fs::Permissions::from_mode(0o755)).unwrap();

            let exec_env = ExecutionEnv {
                path_os: Some(bin_dir.as_os_str().to_owned()),
                vars: vec![
                    (OsString::from("PATH"), bin_dir.as_os_str().to_owned()),
                    (OsString::from("HOME"), OsString::from("/home/dev")),
                ],
            };

            let project_dir = fixture.path().join("app-hooks");
            fs::create_dir(&project_dir).unwrap();
            let pkg_path = project_dir.join("package.json");
            fs::write(
                &pkg_path,
                r#"{"scripts":{"predev":"echo pre-hook --setup a\\b","dev":"vite --port 5173","postdev":"echo post-hook --cleanup"}}"#,
            )
            .unwrap();

            let store = SettingsRepository::open(&fixture.path().join("app-data"))
                .await
                .unwrap();
            let (_, proj) = store
                .projects()
                .register(project_dir.clone())
                .await
                .unwrap();
            let project_id: Uuid =
                serde_json::from_value(serde_json::to_value(proj).unwrap()["id"].clone()).unwrap();
            let services = store.services();

            let mut captured_heading = String::new();
            let mut captured_note = String::new();
            let mut captured_dialog_script = String::new();
            let mut captured_preview = String::new();
            let mut initial_sha = String::new();
            let mut initial_digest = String::new();

            let saved = services
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "DevWithHooks".into(),
                        executable: "bun".into(),
                        args: vec!["run".into(), "dev".into()],
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: Some(ManifestSource::PackageJson),
                        manifest_script_name: Some("dev".into()),
                        converted_from_script: None,
                    },
                    exec_env.clone(),
                    async |snapshot| {
                        let content = format_approval_dialog_content(snapshot).unwrap();
                        captured_heading = content.script_heading.unwrap_or_default();
                        captured_note = content.script_note.unwrap_or_default();
                        captured_dialog_script = content.current_script_full.unwrap_or_default();
                        captured_preview = snapshot.script_preview.clone().unwrap_or_default();
                        initial_sha = snapshot.script_sha256.clone().unwrap_or_default();
                        initial_digest = snapshot.approval_digest.clone();
                        Ok(true)
                    },
                )
                .await
                .unwrap();
            let ServiceMutationResult::Saved { definition, .. } = saved else {
                panic!("expected Saved");
            };
            let service_id = Uuid::parse_str(&definition.id).unwrap();

            assert_eq!(
                captured_heading,
                "Manifest scripts (package.json · scripts.predev → scripts.dev → scripts.postdev) — complete current scripts:"
            );
            assert!(captured_note.contains("predev/postdev lifecycle hooks"));
            assert!(
                captured_dialog_script.contains("echo pre-hook --setup a\\\\b")
                    && !captured_dialog_script.contains("a\\\\\\\\b")
                    && captured_dialog_script.contains("vite --port 5173")
                    && captured_dialog_script.contains("echo post-hook --cleanup"),
                "GTK approval dialog must show full predev, dev, and postdev script text without double-escaping; got: {captured_dialog_script:?}"
            );
            assert!(
                captured_preview.contains("scripts.predev: echo pre-hook --setup a\\\\b")
                    && !captured_preview.contains("a\\\\\\\\b"),
                "preview must escape backslashes once (no double-escaping); got: {captured_preview:?}"
            );

            // Modifying predev invalidates approval.
            fs::write(
                &pkg_path,
                r#"{"scripts":{"predev":"echo pre-hook --tampered","dev":"vite --port 5173","postdev":"echo post-hook --cleanup"}}"#,
            )
            .unwrap();
            assert_eq!(
                services.list_with_env(exec_env.clone()).await.unwrap()[0].approval_status,
                ApprovalStatus::ScriptChanged
            );

            // Modifying postdev invalidates approval.
            fs::write(
                &pkg_path,
                r#"{"scripts":{"predev":"echo pre-hook --setup a\\b","dev":"vite --port 5173","postdev":"echo post-hook --tampered"}}"#,
            )
            .unwrap();
            assert_eq!(
                services.list_with_env(exec_env.clone()).await.unwrap()[0].approval_status,
                ApprovalStatus::ScriptChanged
            );

            // Removing postdev invalidates approval.
            fs::write(
                &pkg_path,
                r#"{"scripts":{"predev":"echo pre-hook --setup a\\b","dev":"vite --port 5173"}}"#,
            )
            .unwrap();
            assert_eq!(
                services.list_with_env(exec_env.clone()).await.unwrap()[0].approval_status,
                ApprovalStatus::ScriptChanged
            );

            // Setting predev to empty string "" vs removing predev entirely must produce distinct hashes and invalidate approval.
            fs::write(
                &pkg_path,
                r#"{"scripts":{"predev":"","dev":"vite --port 5173","postdev":"echo post-hook --cleanup"}}"#,
            )
            .unwrap();
            let mut empty_pre_sha = String::new();
            services
                .approve_with_env_and_approval(service_id, exec_env.clone(), async |snapshot| {
                    empty_pre_sha = snapshot.script_sha256.clone().unwrap_or_default();
                    assert_ne!(empty_pre_sha, initial_sha);
                    assert_ne!(snapshot.approval_digest, initial_digest);
                    Ok(true)
                })
                .await
                .unwrap();

            fs::write(
                &pkg_path,
                r#"{"scripts":{"dev":"vite --port 5173","postdev":"echo post-hook --cleanup"}}"#,
            )
            .unwrap();
            assert_eq!(
                services.list_with_env(exec_env.clone()).await.unwrap()[0].approval_status,
                ApprovalStatus::ScriptChanged,
                "removing empty-string predev (Some(\"\") -> None) must invalidate approval"
            );
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_approval_dialog_formats_shell_free_runner_entrypoint_and_full_hooks() {
        let snapshot = ReviewedServiceSnapshot {
            service_id: Some("s1".into()),
            project_id: "p1".into(),
            project_name: "win-app".into(),
            name: "Dev".into(),
            executable: "npm".into(),
            resolved_executable: r"C:\Program Files\nodejs\node.exe".into(),
            resolved_entrypoint: Some(
                r"C:\Program Files\nodejs\node_modules\npm\bin\npm-cli.js".into(),
            ),
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            verified_cwd: r"C:\Work\win-app".into(),
            health_url: Some("http://127.0.0.1:5173/health".into()),
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
            script_has_pre_hook: true,
            script_has_post_hook: true,
            script_sha256: Some(hash_script_text("vite")),
            script_preview: Some("vite".into()),
            script_full_display: Some(
                "[scripts.predev]\necho pre\n\n[scripts.dev]\nvite\n\n[scripts.postdev]\necho post"
                    .into(),
            ),
            previous_script_sha256: None,
            previous_script_preview: None,
            tracking_change_note: None,
            env_preview: EnvPreviewDto {
                passed_names: vec!["PATH".into(), "SystemRoot".into()],
                filtered_count: 2,
            },
            approval_digest: "digest".into(),
        };

        let (instruction, main_body, expanded) =
            format_windows_approval_dialog_parts(&snapshot).unwrap();
        assert!(instruction.contains("win-app"));
        assert!(main_body.contains(r"C:\Program Files\nodejs\node.exe"));
        assert!(main_body.contains("Verified runner entrypoint (shell-free):"));
        assert!(main_body.contains(r"C:\Program Files\nodejs\node_modules\npm\bin\npm-cli.js"));
        assert!(main_body.contains(r"C:\Work\win-app"));
        let script_block = expanded.expect("tracked script must populate expanded info");
        assert!(script_block.contains("scripts.predev → scripts.dev → scripts.postdev"));
        assert!(script_block.contains("[scripts.postdev]\necho post"));

        let mut missing_full = snapshot;
        missing_full.script_full_display = None;
        assert!(matches!(
            format_windows_approval_dialog_parts(&missing_full),
            Err(
                crate::repositories::services::ServiceError::ManifestScriptUnavailable(
                    crate::repositories::services::manifest::ManifestReadStatus::Unreadable
                )
            )
        ));
    }
}
