use std::path::Path;

use gtk::{
    ButtonsType, Dialog, FileChooserAction, FileChooserDialog, MessageDialog, ResponseType,
    prelude::*,
};
use serde::Serialize;
use tauri::{Runtime, State, Webview, ipc::Request};

use super::{
    ErrorCode, IpcError, SettingsError, operation_error, startup_error, storage_state,
    workspace::{
        ProjectDialogs, ProjectRequest, dialog_busy, display_path, native_dialog, project_error,
        validate,
    },
};
use crate::{
    editor::{self, EditorError, VerifiedEditor},
    repositories::editors::EditorProfile,
};

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum LaunchResult {
    Spawned,
    Cancelled,
}

enum Selection {
    Existing(usize),
    New {
        name: String,
        path: std::path::PathBuf,
        options: String,
    },
}

#[tauri::command]
pub(super) async fn launch_editor<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<LaunchResult, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let _action = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let storage = state.inner().as_ref().map_err(startup_error)?;
    let projects = storage.projects();
    let editors = storage.editors();

    let project_path = projects
        .registered_path(input.project_id)
        .await
        .map_err(project_error)?;
    let profiles = editors.list().await.map_err(database_error)?;
    let labels: Vec<_> = profiles
        .iter()
        .map(|p| {
            format!(
                "{} ({})",
                display_path(&p.name),
                display_path(&p.executable)
            )
        })
        .collect();
    let Some(selection) =
        native_dialog(&webview, move |parent| Ok(select_profile(parent, &labels))).await?
    else {
        return Ok(LaunchResult::Cancelled);
    };

    let (profile, save) = tauri::async_runtime::spawn_blocking(move || match selection {
        Selection::Existing(index) => {
            let profile = profiles
                .into_iter()
                .nth(index)
                .ok_or(EditorError::Invalid)?;
            VerifiedEditor::open(&profile.executable)?
                .require_identity(&profile.executable_identity)?;
            Ok((profile, false))
        }
        Selection::New {
            name,
            path,
            options,
        } => {
            let name = name.trim();
            if name.is_empty() || name.len() > 120 || name.chars().any(char::is_control) {
                return Err(EditorError::Invalid);
            }
            let executable = editor::canonical_editor(&path)?;
            let verified = VerifiedEditor::open(&executable)?;
            let args_template = editor::args_template(&options)?;
            Ok((
                EditorProfile {
                    name: name.to_owned(),
                    executable,
                    args_template,
                    executable_identity: verified.identity,
                },
                true,
            ))
        }
    })
    .await
    .map_err(|_| editor_error(EditorError::Launch))?
    .map_err(editor_error)?;

    let argv = editor::resolve_args(&profile.args_template).map_err(editor_error)?;
    let args = argv
        .iter()
        .map(|arg| format!("{:?}", display_path(arg)))
        .collect::<Vec<_>>()
        .join(", ");
    let action = if save {
        "Save profile and open editor"
    } else {
        "Open editor"
    };
    let preview = format!(
        "Editor: {}\nWorking directory: {}\nArguments: [{}]",
        display_path(&profile.executable),
        display_path(&project_path),
        args,
    );
    let approved = native_dialog(&webview, move |parent| {
        let dialog = MessageDialog::builder()
            .transient_for(parent)
            .modal(true)
            .buttons(ButtonsType::None)
            .title("Open editor")
            .text(action)
            .secondary_text(preview)
            .build();
        dialog.add_button("Cancel", ResponseType::Cancel);
        dialog.add_button(action, ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        let accepted = dialog.run() == ResponseType::Accept;
        dialog.close();
        Ok(accepted)
    })
    .await?;
    if !approved {
        return Ok(LaunchResult::Cancelled);
    }

    if save {
        editors.save(&profile).await.map_err(database_error)?;
    }
    let root = projects
        .open_registered_root(input.project_id)
        .await
        .map_err(project_error)?;
    tauri::async_runtime::spawn_blocking(move || {
        let verified = VerifiedEditor::open(&profile.executable)?
            .require_identity(&profile.executable_identity)?;
        let child = verified.spawn(&profile.executable, &profile.args_template, root)?;
        // Tokio arranges to reap dropped children. No launch state, output, or PID is kept.
        drop(child);
        Ok::<_, EditorError>(())
    })
    .await
    .map_err(|_| editor_error(EditorError::Launch))?
    .map_err(editor_error)?;

    Ok(LaunchResult::Spawned)
}

fn select_profile(parent: &gtk::ApplicationWindow, labels: &[String]) -> Option<Selection> {
    if !labels.is_empty() {
        let dialog = profile_dialog(parent, "Choose editor", "Continue");
        let choices = gtk::ComboBoxText::new();
        for label in labels {
            choices.append_text(label);
        }
        choices.append_text("Choose a new executable…");
        choices.set_active(Some(0));
        dialog.content_area().add(&choices);
        dialog.show_all();
        let choice = (dialog.run() == ResponseType::Accept)
            .then(|| choices.active())
            .flatten();
        dialog.close();
        let index = choice? as usize;
        if index < labels.len() {
            return Some(Selection::Existing(index));
        }
    }

    let chooser = FileChooserDialog::with_buttons(
        Some("Choose editor executable"),
        Some(parent),
        FileChooserAction::Open,
        &[
            ("Cancel", ResponseType::Cancel),
            ("Choose", ResponseType::Accept),
        ],
    );
    chooser.set_modal(true);
    chooser.set_local_only(true);
    let path = (chooser.run() == ResponseType::Accept)
        .then(|| chooser.filename())
        .flatten();
    chooser.close();
    let path = path?;

    let dialog = profile_dialog(parent, "New editor profile", "Continue");
    let name = gtk::Entry::new();
    if let Some(basename) = Path::new(&path).file_name().and_then(|name| name.to_str()) {
        name.set_text(basename);
    }
    let name_label = gtk::Label::new(Some("Profile name"));
    name_label.set_mnemonic_widget(Some(&name));
    let options = gtk::TextView::new();
    options.set_size_request(420, 120);
    let options_label = gtk::Label::new(Some("Optional arguments, one per line"));
    options_label.set_mnemonic_widget(Some(&options));

    let layout = dialog.content_area();
    layout.set_spacing(6);
    layout.add(&name_label);
    layout.add(&name);
    layout.add(&options_label);
    layout.add(&options);
    dialog.show_all();
    let selected = if dialog.run() == ResponseType::Accept {
        let buffer = options.buffer()?;
        let options = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)?
            .to_string();
        Some(Selection::New {
            name: name.text().to_string(),
            path,
            options,
        })
    } else {
        None
    };
    dialog.close();
    selected
}

fn profile_dialog(parent: &gtk::ApplicationWindow, title: &str, action: &str) -> Dialog {
    let dialog = Dialog::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button(action, ResponseType::Accept);
    dialog
}

fn database_error(error: sqlx::Error) -> IpcError {
    operation_error(&SettingsError::Database(error))
}

fn editor_error(error: EditorError) -> IpcError {
    let (code, message) = match error {
        EditorError::Missing => (
            ErrorCode::EditorNotFound,
            "The approved editor executable is missing. Choose its current location to approve it again.",
        ),
        EditorError::Invalid => (
            ErrorCode::EditorInvalid,
            "Choose a regular executable and enter a profile name. Use up to 16 literal optional arguments.",
        ),
        EditorError::Denied => (
            ErrorCode::PermissionDenied,
            "DevOS cannot execute this editor. Check its permissions and choose a regular, non-privileged executable.",
        ),
        EditorError::Changed => (
            ErrorCode::EditorChanged,
            "The approved executable changed. Choose the executable again to approve its current identity.",
        ),
        EditorError::Launch => (
            ErrorCode::EditorLaunchFailed,
            "DevOS could not start the selected editor.",
        ),
    };
    IpcError::new(code, message, false)
}
