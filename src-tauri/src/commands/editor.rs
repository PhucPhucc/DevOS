use std::{path::Path, time::Duration};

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
    editor::{self, EditorError, LaunchDetails, ObservedLaunch, PreparedLaunch, VerifiedEditor},
    repositories::editors::EditorProfile,
};

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum LaunchResult {
    Spawned {
        pid: u32,
        details: LaunchDetails,
    },
    Exited {
        pid: u32,
        code: Option<i32>,
        signal: Option<i32>,
        details: LaunchDetails,
    },
    Failed {
        stage: LaunchStage,
        error: IpcError,
        errno: Option<i32>,
        details: LaunchDetails,
    },
    Cancelled,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum LaunchStage {
    RefusedBeforeExec,
    ExecFailed,
    ObservationFailed,
}

impl LaunchResult {
    fn refused(error: IpcError, details: LaunchDetails) -> Self {
        Self::Failed {
            stage: LaunchStage::RefusedBeforeExec,
            error,
            errno: None,
            details,
        }
    }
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
    let action_lock = dialogs.0.try_lock().map_err(|_| dialog_busy())?;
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
        native_dialog(&webview, move |parent| select_profile(parent, &labels)).await?
    else {
        return Ok(LaunchResult::Cancelled);
    };

    let (details, profile) = tauri::async_runtime::spawn_blocking(move || {
        let mut details = LaunchDetails {
            cwd: project_path,
            executable: None,
            argv: None,
            environment_names: None,
        };
        let profile = prepare_profile(selection, profiles, &mut details);
        (details, profile)
    })
    .await
    .map_err(|_| editor_error(EditorError::Launch))?;
    let (profile, save) = match profile {
        Ok(profile) => profile,
        Err(error) => return Ok(LaunchResult::refused(editor_error(error), details)),
    };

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
        display_path(&details.cwd),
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

    if save && let Err(error) = editors.save(&profile).await {
        return Ok(LaunchResult::refused(database_error(error), details));
    }
    let root = match projects.open_registered_root(input.project_id).await {
        Ok(root) => root,
        Err(error) => return Ok(LaunchResult::refused(project_error(error), details)),
    };
    let (details, spawn) = tauri::async_runtime::spawn_blocking(move || {
        let mut details = details;
        let spawn = (|| {
            let launch = PreparedLaunch::new(&mut details, root)?;
            let verified = VerifiedEditor::open(&profile.executable)?
                .require_identity(&profile.executable_identity)?;
            verified.spawn(launch)
        })();
        (details, spawn)
    })
    .await
    .map_err(|_| editor_error(EditorError::Launch))?;
    drop(action_lock);

    let child = match spawn {
        Ok(child) => child,
        Err(EditorError::Exec(errno)) => {
            return Ok(LaunchResult::Failed {
                stage: LaunchStage::ExecFailed,
                error: editor_error(EditorError::Exec(errno)),
                errno,
                details,
            });
        }
        Err(error) => return Ok(LaunchResult::refused(editor_error(error), details)),
    };

    Ok(
        match editor::observe_launch(child, Duration::from_secs(2)).await {
            Ok(ObservedLaunch::Spawned { pid }) => LaunchResult::Spawned { pid, details },
            Ok(ObservedLaunch::Exited { pid, code, signal }) => LaunchResult::Exited {
                pid,
                code,
                signal,
                details,
            },
            Err(error) => LaunchResult::Failed {
                stage: LaunchStage::ObservationFailed,
                error: IpcError::new(
                    ErrorCode::EditorObservationFailed,
                    "The editor process started, but DevOS could not observe its exit status.",
                    false,
                ),
                errno: error.raw_os_error(),
                details,
            },
        },
    )
}

fn prepare_profile(
    selection: Selection,
    profiles: Vec<EditorProfile>,
    details: &mut LaunchDetails,
) -> Result<(EditorProfile, bool), EditorError> {
    let (mut profile, save) = match selection {
        Selection::Existing(index) => (
            profiles
                .into_iter()
                .nth(index)
                .ok_or(EditorError::Invalid)?,
            false,
        ),
        Selection::New {
            name,
            path,
            options,
        } => {
            let executable = editor::canonical_editor(&path)?;
            details.executable = Some(executable.clone());
            let name = name.trim();
            if name.is_empty() || name.len() > 120 || name.chars().any(char::is_control) {
                return Err(EditorError::Invalid);
            }
            (
                EditorProfile {
                    name: name.to_owned(),
                    executable,
                    args_template: editor::args_template(&options)?,
                    executable_identity: String::new(),
                },
                true,
            )
        }
    };
    details.executable = Some(profile.executable.clone());
    details.argv = Some(editor::launch_argv(
        &profile.executable,
        &profile.args_template,
    )?);
    let verified = VerifiedEditor::open(&profile.executable)?;
    if save {
        profile.executable_identity = verified.identity;
    } else {
        verified.require_identity(&profile.executable_identity)?;
    }
    Ok((profile, save))
}

fn select_profile(
    parent: &gtk::ApplicationWindow,
    labels: &[String],
) -> Result<Option<Selection>, IpcError> {
    let invalid = || editor_error(EditorError::Invalid);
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
        let accepted = dialog.run() == ResponseType::Accept;
        let choice = choices.active();
        dialog.close();
        if !accepted {
            return Ok(None);
        }
        let index = choice.ok_or_else(invalid)? as usize;
        if index < labels.len() {
            return Ok(Some(Selection::Existing(index)));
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
    let accepted = chooser.run() == ResponseType::Accept;
    let path = chooser.filename();
    chooser.close();
    if !accepted {
        return Ok(None);
    }
    let path = path.ok_or_else(invalid)?;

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
    let selection = if dialog.run() == ResponseType::Accept {
        options
            .buffer()
            .and_then(|buffer| buffer.text(&buffer.start_iter(), &buffer.end_iter(), true))
            .map(|options| {
                Some(Selection::New {
                    name: name.text().to_string(),
                    path,
                    options: options.to_string(),
                })
            })
            .ok_or_else(invalid)
    } else {
        Ok(None)
    };
    dialog.close();
    selection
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
        EditorError::Writable => (
            ErrorCode::EditorWritable,
            "The selected executable is group- or world-writable.",
        ),
        EditorError::SetId => (
            ErrorCode::EditorSetId,
            "The selected executable has setuid or setgid bits.",
        ),
        EditorError::FileCapabilities => (
            ErrorCode::EditorFileCapabilities,
            "The selected executable has Linux file capabilities.",
        ),
        EditorError::CapabilityCheck => (
            ErrorCode::EditorCapabilityCheckFailed,
            "DevOS could not verify the selected executable's file capabilities.",
        ),
        EditorError::Changed => (
            ErrorCode::EditorChanged,
            "The approved executable changed. Choose the executable again to approve its current identity.",
        ),
        EditorError::Launch | EditorError::Exec(_) => (
            ErrorCode::EditorLaunchFailed,
            "DevOS could not start the selected editor.",
        ),
    };
    IpcError::new(code, message, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn writable_selection_returns_typed_refusal_with_known_details() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("group-writable");
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
        let mut details = LaunchDetails {
            cwd: root.path().to_str().unwrap().to_owned(),
            executable: None,
            argv: None,
            environment_names: None,
        };
        let selection = Selection::New {
            name: "Fixture".into(),
            path: path.clone(),
            options: String::new(),
        };
        let Err(error) = prepare_profile(selection, Vec::new(), &mut details) else {
            panic!("a group-writable editor must be refused");
        };
        let wire =
            serde_json::to_value(LaunchResult::refused(editor_error(error), details)).unwrap();
        assert_eq!(wire["outcome"], "failed");
        assert_eq!(wire["stage"], "refusedBeforeExec");
        assert_eq!(wire["error"]["code"], "EDITOR_WRITABLE");
        assert_eq!(wire["details"]["executable"], path.to_str().unwrap());
        assert_eq!(
            wire["details"]["argv"],
            serde_json::json!([path, "--", "."])
        );
        assert!(wire["details"]["environmentNames"].is_null());
    }
}
