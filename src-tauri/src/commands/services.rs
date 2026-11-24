use gtk::{
    Align, Box as GtkBox, ButtonsType, Dialog, Label, MessageDialog, MessageType, Orientation,
    PolicyType, ResponseType, ScrolledWindow, TextView, WrapMode, pango::WrapMode as PangoWrapMode,
    prelude::*,
};
use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, Webview, ipc::Request};
use uuid::Uuid;

use super::{
    EmptyRequest, ErrorCode, IpcError, SettingsError, operation_error, startup_error,
    storage_state,
    workspace::{ProjectDialogs, dialog_busy, on_main_window, project_error, validate},
};
use crate::repositories::services::{
    ReviewedServiceSnapshot, ServiceDefinitionDto, ServiceDefinitionInput, ServiceDeleteResult,
    ServiceError, ServiceMutationResult, ServiceUpdateInput, ensure_approvable_snapshot,
    manifest::{ManifestReadStatus, ProjectScriptsDto},
    validation::{ManifestSource, display_text},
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
    validate::<EmptyRequest, _>(&webview, request)?;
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
    let input = validate::<ProjectIdRequest, _>(&webview, request)?;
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
    let input = validate::<CreateServiceRequest, _>(&webview, request)?;
    let _dialog = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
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
                let snapshot = snapshot.clone();
                on_main_window(&webview, move |parent| {
                    Ok(show_approval_dialog(
                        parent,
                        "Approve service definition",
                        &snapshot,
                    ))
                })
                .await
                .map_err(|_| ServiceError::Task)?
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
    let input = validate::<UpdateServiceRequest, _>(&webview, request)?;
    let _dialog = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();

    repository
        .update_with_approval(
            ServiceUpdateInput {
                service_id: input.service_id,
                name: input.name,
                executable: input.executable,
                args: input.args,
                relative_cwd: input.relative_cwd,
                health_url: input.health_url,
                manifest_source: input.manifest_source,
                manifest_script_name: input.manifest_script_name,
            },
            async |snapshot| {
                let snapshot = snapshot.clone();
                on_main_window(&webview, move |parent| {
                    Ok(show_approval_dialog(
                        parent,
                        "Approve updated service definition",
                        &snapshot,
                    ))
                })
                .await
                .map_err(|_| ServiceError::Task)?
            },
        )
        .await
        .map_err(service_error)
}

#[tauri::command]
pub(super) async fn approve_service_definition<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ServiceMutationResult, IpcError> {
    let input = validate::<ServiceIdRequest, _>(&webview, request)?;
    let _dialog = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();

    repository
        .approve_with_approval(input.service_id, async |snapshot| {
            let snapshot = snapshot.clone();
            on_main_window(&webview, move |parent| {
                Ok(show_approval_dialog(
                    parent,
                    "Re-approve service definition",
                    &snapshot,
                ))
            })
            .await
            .map_err(|_| ServiceError::Task)?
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
    let input = validate::<ServiceIdRequest, _>(&webview, request)?;
    let _dialog = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.services();

    let target = repository
        .delete_target(input.service_id)
        .await
        .map_err(service_error)?;
    let description = target.confirmation_description();
    let confirmed = on_main_window(&webview, move |parent| {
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
    .await?;

    if !confirmed {
        return Ok(ServiceDeleteResult::Cancelled);
    }
    repository
        .delete(input.service_id)
        .await
        .map_err(service_error)?;
    Ok(ServiceDeleteResult::Deleted)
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

    let metadata = format!(
        "Resolved executable:\n  {}\n\nConfigured executable:\n  {}\n\nArguments (argv):\n{}\n\nVerified working folder (cwd):\n  {}\n\nLoopback health URL:\n  {}\n\nEnvironment variable names passed ({} passed, {} filtered; values never shown, .env files not read):\n  {}",
        display_text(&snapshot.resolved_executable),
        display_text(&snapshot.executable),
        args_lines,
        display_text(&snapshot.verified_cwd),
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
            (
                    Some(format!(
                        "Manifest script ({} · scripts.{}) — complete current script:",
                        source.as_str(),
                        display_text(script_name)
                    )),
                    previous_preview,
                    Some(full_script.to_owned()),
                    Some(
                        "Note: The approval hash covers the package.json script string only, not imported files or dependencies."
                            .to_owned(),
                    ),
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
        ServiceError::Project(project_err) => project_error(project_err),
        ServiceError::Task => IpcError::new(
            ErrorCode::Internal,
            "The service request did not complete.",
            false,
        ),
        ServiceError::Database(db_err) => operation_error(&SettingsError::Database(db_err)),
    }
}

#[cfg(test)]
mod tests {
    use super::format_approval_dialog_content;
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
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            verified_cwd: "/tmp/app".into(),
            health_url: None,
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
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
            args: vec!["run".into(), "dev".into()],
            relative_cwd: String::new(),
            verified_cwd: "/tmp/app".into(),
            health_url: None,
            manifest_source: Some(ManifestSource::PackageJson),
            manifest_script_name: Some("dev".into()),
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
}
