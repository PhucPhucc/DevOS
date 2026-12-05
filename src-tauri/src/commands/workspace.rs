use std::path::PathBuf;

#[cfg(target_os = "linux")]
use gtk::{
    ButtonsType, FileChooserAction, FileChooserDialog, MessageDialog, MessageType, ResponseType,
    prelude::*,
};
use serde::{Deserialize, Serialize};
use tauri::{Manager, Runtime, State, Webview, async_runtime::channel, ipc::Request};
use uuid::Uuid;

use super::{
    ErrorCode, IpcError, SettingsError, operation_error, services::supervisor_error, startup_error,
    storage_state,
};
use crate::{
    git_status::{self, GitStatus, Unavailable},
    repositories::{
        projects::{Project, ProjectError, RootState},
        services::validation::display_path_text,
    },
    services::ServiceSupervisor,
};

pub(crate) use crate::webview::ProjectDialogs;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ProjectRequest {
    pub(super) project_id: Uuid,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum RegisterResult {
    Registered { project: Project },
    AlreadyRegistered { project: Project },
    Cancelled,
}

#[derive(Serialize)]
pub(super) struct ProjectList {
    projects: Vec<Project>,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum RemoveResult {
    Removed,
    Cancelled,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum ReverifyResult {
    Reverified { project: Project },
    Cancelled,
}

#[tauri::command]
pub(super) async fn register_project<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<RegisterResult, IpcError> {
    validate::<EmptyRequest, _>(&webview, request)?;
    let _dialog = dialogs.try_lock_modal().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();

    let picked = {
        #[cfg(target_os = "linux")]
        {
            on_main_window(&webview, |parent| {
                let chooser = FileChooserDialog::with_buttons(
                    Some("Register project"),
                    Some(parent),
                    FileChooserAction::SelectFolder,
                    &[
                        ("Cancel", ResponseType::Cancel),
                        ("Register", ResponseType::Accept),
                    ],
                );
                chooser.set_modal(true);
                chooser.set_local_only(true);
                let result = if chooser.run() == ResponseType::Accept {
                    chooser.filename().map(Some).ok_or_else(unsupported_path)
                } else {
                    Ok(None::<PathBuf>)
                };
                chooser.close();
                result
            })
            .await?
        }
        #[cfg(windows)]
        {
            on_main_window(&webview, |owner| {
                crate::windows_dialogs::pick_folder(owner, "Register project", "Register", None)
                    .map_err(|_| window_unavailable())
            })
            .await?
        }
    };
    let Some(path) = picked else {
        return Ok(RegisterResult::Cancelled);
    };

    let (inserted, project) = repository.register(path).await.map_err(project_error)?;
    Ok(if inserted {
        RegisterResult::Registered { project }
    } else {
        RegisterResult::AlreadyRegistered { project }
    })
}

#[tauri::command]
pub(super) async fn list_projects<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<ProjectList, IpcError> {
    validate::<EmptyRequest, _>(&webview, request)?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();
    let projects = repository.list().await.map_err(project_error)?;
    Ok(ProjectList { projects })
}

#[tauri::command]
pub(super) async fn reverify_project<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<ReverifyResult, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let _dialog = dialogs.try_lock_modal().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(super::services::supervisor_unavailable)?;
    let _project_guard = supervisor
        .acquire_project_mutation_guard(input.project_id)
        .await
        .map_err(supervisor_error)?;
    reverify_with_picker(repository, input.project_id, async |initial_path| {
        #[cfg(target_os = "linux")]
        {
            on_main_window(&webview, move |parent| {
                let chooser = FileChooserDialog::with_buttons(
                    Some("Reverify project folder"),
                    Some(parent),
                    FileChooserAction::SelectFolder,
                    &[
                        ("Cancel", ResponseType::Cancel),
                        ("Reverify", ResponseType::Accept),
                    ],
                );
                chooser.set_modal(true);
                chooser.set_local_only(true);
                chooser.set_default_response(ResponseType::Cancel);
                if !chooser.set_filename(&initial_path)
                    && let Some(parent_dir) = std::path::Path::new(&initial_path).parent()
                {
                    let _ = chooser.set_current_folder(parent_dir);
                }
                let result = if chooser.run() == ResponseType::Accept {
                    chooser.filename().map(Some).ok_or_else(unsupported_path)
                } else {
                    Ok(None::<PathBuf>)
                };
                chooser.close();
                result
            })
            .await
        }
        #[cfg(windows)]
        {
            on_main_window(&webview, move |owner| {
                crate::windows_dialogs::pick_folder(
                    owner,
                    "Reverify project folder",
                    "Reverify",
                    Some(&initial_path),
                )
                .map_err(|_| window_unavailable())
            })
            .await
        }
    })
    .await
}

async fn reverify_with_picker(
    repository: crate::repositories::projects::ProjectRepository<'_>,
    project_id: Uuid,
    pick_folder: impl AsyncFnOnce(String) -> Result<Option<PathBuf>, IpcError>,
) -> Result<ReverifyResult, IpcError> {
    let snapshot = repository
        .prepare_reverify(project_id)
        .await
        .map_err(reverify_error)?;
    let Some(chosen) = pick_folder(snapshot.canonical_path.clone()).await? else {
        return Ok(ReverifyResult::Cancelled);
    };
    let project = repository
        .commit_reverify(snapshot, chosen)
        .await
        .map_err(reverify_error)?;
    Ok(ReverifyResult::Reverified { project })
}

#[tauri::command]
pub(super) async fn get_git_status<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<GitStatus, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let _action = dialogs
        .try_lock_git_status()
        .map_err(|_| git_status_busy())?;
    let state = storage_state(&webview)?;
    let repository = state.inner().as_ref().map_err(startup_error)?.projects();
    match repository.open_registered_root(input.project_id).await {
        Ok(root) => Ok(git_status::sample(root).await),
        Err(ProjectError::Root(RootState::Denied)) => {
            Ok(GitStatus::unavailable(Unavailable::AccessDenied))
        }
        Err(error) => Err(project_error(error)),
    }
}

#[tauri::command]
pub(super) async fn remove_project<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
    dialogs: State<'_, ProjectDialogs>,
) -> Result<RemoveResult, IpcError> {
    let input = validate::<ProjectRequest, _>(&webview, request)?;
    let _dialog = dialogs.try_lock_modal().map_err(|_| dialog_busy())?;
    let state = storage_state(&webview)?;
    let supervisor = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(super::services::supervisor_unavailable)?;
    let _project_guard = supervisor
        .acquire_project_mutation_guard(input.project_id)
        .await
        .map_err(supervisor_error)?;
    let storage = state.inner().as_ref().map_err(startup_error)?;
    let repository = storage.projects();
    let services_repo = storage.services();
    super::profiles::ensure_target_unused(storage.pool(), input.project_id, true).await?;

    let target = repository
        .registered_path(input.project_id)
        .await
        .map_err(project_error)?;
    let service_ids = services_repo
        .service_ids_for_project(input.project_id)
        .await
        .map_err(|_| {
            IpcError::new(
                ErrorCode::Internal,
                "Could not inspect project services.",
                false,
            )
        })?;
    let _lifecycle_guards = supervisor
        .acquire_project_removal_guards(&service_ids)
        .await
        .map_err(supervisor_error)?;
    let service_count = repository
        .service_count(input.project_id)
        .await
        .map_err(project_error)?;
    let services_note = match service_count {
        0 => "No saved service definitions are attached to this project.".to_owned(),
        1 => "1 saved service definition and its run history will also be removed.".to_owned(),
        count => {
            format!("{count} saved service definitions and their run history will also be removed.")
        }
    };
    let description = format!(
        "Remove this folder from the Workspace registry? Its files will stay on disk.\n\n{services_note}\n\n{}",
        display_path(&target)
    );
    let confirmed = {
        #[cfg(target_os = "linux")]
        {
            on_main_window(&webview, move |parent| {
                let dialog = MessageDialog::builder()
                    .transient_for(parent)
                    .modal(true)
                    .message_type(MessageType::Warning)
                    .buttons(ButtonsType::None)
                    .title("Remove project")
                    .text("Remove project?")
                    .secondary_text(description)
                    .build();
                dialog.add_button("Cancel", ResponseType::Cancel);
                dialog.add_button("Remove", ResponseType::Accept);
                dialog.set_default_response(ResponseType::Cancel);
                let confirmed = dialog.run() == ResponseType::Accept;
                dialog.close();
                Ok(confirmed)
            })
            .await?
        }
        #[cfg(windows)]
        {
            on_main_window(&webview, move |owner| {
                crate::windows_dialogs::confirm_warning(
                    owner,
                    "Remove project",
                    "Remove project?",
                    &description,
                    "Remove",
                )
                .map_err(|_| window_unavailable())
            })
            .await?
        }
    };

    if !confirmed {
        return Ok(RemoveResult::Cancelled);
    }
    repository
        .remove_checked(input.project_id, service_count)
        .await
        .map_err(|err| match err {
            ProjectError::Database(ref db) if super::profiles::is_target_constraint(db) => {
                super::profiles::target_in_use()
            }
            err => project_error(err),
        })?;
    supervisor.purge_project_state(input.project_id, &service_ids);
    Ok(RemoveResult::Removed)
}

pub(super) fn validate<T: serde::de::DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    super::validate_request(
        webview,
        request,
        "This window cannot access the workspace.",
        "The workspace request is invalid.",
    )
}

#[cfg(target_os = "linux")]
pub(super) async fn on_main_window<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    run: impl FnOnce(&gtk::ApplicationWindow) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .gtk_window()
                .map_err(|_| window_unavailable())
                .and_then(|parent| run(&parent));
            let _ = sender.try_send(result);
        })
        .map_err(|_| window_unavailable())?;
    receiver.recv().await.ok_or_else(window_unavailable)?
}

#[cfg(windows)]
pub(super) async fn on_main_window<T: Send + 'static, R: Runtime>(
    webview: &Webview<R>,
    run: impl FnOnce(windows::Win32::Foundation::HWND) -> Result<T, IpcError> + Send + 'static,
) -> Result<T, IpcError> {
    let (sender, mut receiver) = channel(1);
    let window = webview.window();
    webview
        .run_on_main_thread(move || {
            let result = window
                .hwnd()
                .map_err(|_| window_unavailable())
                .and_then(|hwnd| run(windows::Win32::Foundation::HWND(hwnd.0)));
            let _ = sender.try_send(result);
        })
        .map_err(|_| window_unavailable())?;
    receiver.recv().await.ok_or_else(window_unavailable)?
}

fn display_path(path: &str) -> String {
    display_path_text(path)
}

pub(super) fn dialog_busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Wait for the current Workspace action and try again.",
        true,
    )
}

fn git_status_busy() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Wait for the current Git status check and try again.",
        true,
    )
}

fn window_unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "The native Workspace window is unavailable.",
        false,
    )
}

fn unsupported_path() -> IpcError {
    IpcError::new(
        ErrorCode::UnsupportedPath,
        "Choose a local project folder whose path is valid UTF-8. The filesystem root cannot be registered.",
        false,
    )
}

pub(super) fn project_error(error: ProjectError) -> IpcError {
    match error {
        ProjectError::NotFound => IpcError::new(
            ErrorCode::ProjectNotFound,
            "This project is no longer registered.",
            false,
        ),
        ProjectError::UnsupportedPath => unsupported_path(),
        ProjectError::Root(RootState::Missing) => IpcError::new(
            ErrorCode::ProjectRootMissing,
            "This project folder is missing.",
            false,
        ),
        ProjectError::Root(RootState::Changed) => IpcError::new(
            ErrorCode::ProjectRootChanged,
            "The folder changed or its path uses a symbolic link. Remove any existing entry and select the original folder directly.",
            false,
        ),
        ProjectError::Root(RootState::Denied) => IpcError::new(
            ErrorCode::PermissionDenied,
            "DevOS cannot access this folder. Check its directory permissions.",
            false,
        ),
        ProjectError::Root(RootState::Unavailable) => IpcError::new(
            ErrorCode::Unavailable,
            "DevOS could not verify this project folder's filesystem identity.",
            false,
        ),
        ProjectError::ReverifyWrongFolder { expected_path } => IpcError::owned(
            ErrorCode::ProjectRootChanged,
            format!(
                "The selected folder does not match this project's registered path. Select this exact folder again: {}",
                display_path(&expected_path)
            ),
            true,
        ),
        ProjectError::ReverifyConflict => IpcError::new(
            ErrorCode::Unavailable,
            "This project record changed while reverification was in progress. Refresh Workspace to view the latest status.",
            true,
        ),
        ProjectError::RemoveConflict => IpcError::new(
            ErrorCode::Unavailable,
            "Project services changed while removal confirmation was open. Refresh and try again.",
            true,
        ),
        ProjectError::ReverifyIneligible => IpcError::new(
            ErrorCode::InvalidInput,
            "This project does not require legacy Btrfs folder reverification.",
            false,
        ),
        ProjectError::Filesystem => IpcError::new(
            ErrorCode::Unavailable,
            "DevOS could not verify the project folder.",
            false,
        ),
        ProjectError::Task | ProjectError::Root(RootState::Available) => {
            IpcError::new(ErrorCode::Internal, "The workspace request failed.", false)
        }
        ProjectError::Database(error) => operation_error(&SettingsError::Database(error)),
    }
}

fn reverify_error(error: ProjectError) -> IpcError {
    match error {
        ProjectError::ReverifyWrongFolder { expected_path } => IpcError::owned(
            ErrorCode::ProjectRootChanged,
            format!(
                "The selected folder does not match this project's registered path. Select this exact folder again: {}",
                display_path(&expected_path)
            ),
            true,
        ),
        ProjectError::Root(RootState::Changed) => IpcError::new(
            ErrorCode::ProjectRootChanged,
            "The folder at the registered path was replaced or uses a symbolic link (its inode or creation time no longer matches). Restore the original folder before reverifying.",
            false,
        ),
        ProjectError::ReverifyConflict => IpcError::new(
            ErrorCode::Unavailable,
            "This project record changed while reverification was in progress. Refresh Workspace to view the latest status.",
            true,
        ),
        ProjectError::RemoveConflict => IpcError::new(
            ErrorCode::Unavailable,
            "Project services changed while removal confirmation was open. Refresh and try again.",
            true,
        ),
        ProjectError::ReverifyIneligible => IpcError::new(
            ErrorCode::InvalidInput,
            "This project does not require legacy Btrfs folder reverification.",
            false,
        ),
        ProjectError::NotFound => IpcError::new(
            ErrorCode::ProjectNotFound,
            "This project is no longer registered.",
            false,
        ),
        other => project_error(other),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::{
        fs,
        os::fd::OwnedFd,
        sync::{Arc, Mutex},
    };

    #[cfg(target_os = "linux")]
    use tauri::async_runtime::block_on;
    #[cfg(target_os = "linux")]
    use tempfile::tempdir;
    #[cfg(target_os = "linux")]
    use uuid::Uuid;

    use super::{ErrorCode, display_path};
    #[cfg(target_os = "linux")]
    use super::{ReverifyResult, reverify_error, reverify_with_picker};
    use crate::repositories::projects::ProjectError;
    #[cfg(target_os = "linux")]
    use crate::repositories::{
        projects::{DirStat, FilesystemProbe, Probe, ProjectRepository, RootProbe, linux_stat_dir},
        settings::SettingsRepository,
    };

    #[cfg(target_os = "linux")]
    struct BtrfsReverifyTestProbe {
        device: Arc<Mutex<String>>,
    }

    #[cfg(target_os = "linux")]
    impl RootProbe for BtrfsReverifyTestProbe {
        fn stat_dir(&self, _path: &str, fd: &OwnedFd) -> Result<DirStat, ProjectError> {
            let mut stat = linux_stat_dir(fd)?;
            stat.device = self.device.lock().unwrap().clone();
            Ok(stat)
        }

        fn probe_filesystem(
            &self,
            _path: &str,
            _fd: &OwnedFd,
        ) -> Result<FilesystemProbe, ProjectError> {
            Ok(FilesystemProbe::Btrfs {
                fsid: [0x22; 16],
                subvol_id: 256,
            })
        }
    }

    #[test]
    fn confirmation_path_escapes_controls_bidi_and_literal_backslashes() {
        assert_eq!(
            display_path("/tmp/%s<&>\\name\n\u{202e}"),
            r"/tmp/%s<&>\\name\u{a}\u{202e}"
        );
        assert_eq!(
            display_path(r"C:\Users\dev\my-project"),
            r"C:\Users\dev\my-project"
        );
        assert_eq!(
            display_path("C:\\Users\\dev\\spoof\\u{202e}\n\u{202e}"),
            r"C:\Users\dev\spoof\u{5c}u{202e}\u{a}\u{202e}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reverify_picker_cancellation_and_guidance_avoid_delete_reregister_advice() {
        block_on(async {
            let fixture = tempdir().unwrap();
            let project_dir = fixture.path().join("proj");
            let other_dir = fixture.path().join("other");
            fs::create_dir(&project_dir).unwrap();
            fs::create_dir(&other_dir).unwrap();

            let device = Arc::new(Mutex::new("46".to_owned()));
            let probe = Probe::Custom(Arc::new(BtrfsReverifyTestProbe {
                device: Arc::clone(&device),
            }));
            let store = SettingsRepository::open(&fixture.path().join("app-data"))
                .await
                .unwrap();
            let projects = ProjectRepository::with_probe(store.pool(), probe);
            let (_, registered) = projects.register(project_dir.clone()).await.unwrap();
            let id = serde_json::from_value::<Uuid>(
                serde_json::to_value(&registered).unwrap()["id"].clone(),
            )
            .unwrap();
            sqlx::query("UPDATE projects SET root_identity = NULL WHERE id = ?")
                .bind(id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
            *device.lock().unwrap() = "55".to_owned();

            let outcome = reverify_with_picker(
                ProjectRepository::with_probe(
                    store.pool(),
                    Probe::Custom(Arc::new(BtrfsReverifyTestProbe {
                        device: Arc::clone(&device),
                    })),
                ),
                id,
                async |initial_path| {
                    assert_eq!(initial_path, project_dir.to_str().unwrap());
                    Ok(None)
                },
            )
            .await
            .unwrap();
            assert!(matches!(outcome, ReverifyResult::Cancelled));

            let stored = projects.stored_project(id).await.unwrap();
            assert_eq!(stored.device(), "46");
            assert!(stored.root_identity().is_none());

            // Wrong folder error names exact registered path, is retryable, and never suggests remove/delete.
            let wrong_err = reverify_with_picker(
                ProjectRepository::with_probe(
                    store.pool(),
                    Probe::Custom(Arc::new(BtrfsReverifyTestProbe {
                        device: Arc::clone(&device),
                    })),
                ),
                id,
                async |_| Ok(Some(other_dir.clone())),
            )
            .await
            .err()
            .unwrap();
            assert!(matches!(wrong_err.code, ErrorCode::ProjectRootChanged));
            assert!(wrong_err.retryable);
            assert!(wrong_err.message.contains(project_dir.to_str().unwrap()));
            assert!(!wrong_err.message.to_lowercase().contains("remove"));
            assert!(!wrong_err.message.to_lowercase().contains("delete"));

            // Replaced folder and conflict errors have clear guidance with no remove/delete text.
            let replaced_err = reverify_error(ProjectError::Root(super::RootState::Changed));
            assert!(matches!(replaced_err.code, ErrorCode::ProjectRootChanged));
            assert!(!replaced_err.retryable);
            assert!(!replaced_err.message.to_lowercase().contains("remove"));
            assert!(!replaced_err.message.to_lowercase().contains("delete"));

            let conflict_err = reverify_error(ProjectError::ReverifyConflict);
            assert!(matches!(conflict_err.code, ErrorCode::Unavailable));
            assert!(conflict_err.retryable);

            let ineligible_err = reverify_error(ProjectError::ReverifyIneligible);
            assert!(matches!(ineligible_err.code, ErrorCode::InvalidInput));
            assert!(!ineligible_err.retryable);
        });
    }

    #[test]
    fn git_status_lock_is_independent_from_modal_dialog_lock_and_remove_conflict_is_retryable() {
        let dialogs = super::ProjectDialogs::default();
        let git_guard = dialogs
            .try_lock_git_status()
            .expect("git status lock available");
        assert!(dialogs.try_lock_git_status().is_err());
        let modal_guard = dialogs
            .try_lock_modal()
            .expect("modal lock must remain available while git status runs");
        assert!(dialogs.0.try_lock().is_err());
        drop(modal_guard);
        let editor_style_guard = dialogs
            .0
            .try_lock()
            .expect("tuple field .0 modal lock must remain available while git status runs");
        drop(editor_style_guard);
        drop(git_guard);
        assert!(dialogs.try_lock_git_status().is_ok());

        let remove_conflict = super::project_error(ProjectError::RemoveConflict);
        assert!(matches!(remove_conflict.code, ErrorCode::Unavailable));
        assert!(remove_conflict.retryable);
    }
}
