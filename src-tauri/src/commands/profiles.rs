mod runner;

use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use gtk::{Dialog, ResponseType, ScrolledWindow, TextView, prelude::*};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tauri::{Manager, Runtime, Webview, ipc::Request};
#[cfg(target_os = "linux")]
use tokio::{
    sync::Semaphore,
    task::JoinSet,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use crate::repositories::profiles::Step;
use crate::repositories::profiles::{self, Action, Id, Profile, RepoError, Summary};
#[cfg(target_os = "linux")]
use crate::{
    linux::{PreparedUnitAction, UnitAction, UnitActionResult},
    repositories::services::{AutomationReview, env::ExecutionEnv, validation::display_text},
    services::{ServiceSupervisor, SupervisorError},
};

use super::{EmptyRequest, ErrorCode, IpcError, startup_error, storage_state, validate_request};
#[cfg(target_os = "linux")]
use super::{
    linux::{LinuxReads, action_error},
    services::{supervisor_error, supervisor_unavailable},
    workspace::{ProjectDialogs, on_main_window},
};

pub(crate) use runner::ProfileRunner;
#[cfg(target_os = "linux")]
use runner::{Outcome, Queued, Reason, now};
use runner::{Run, RunSummary};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProfileRequest {
    profile_id: Id,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunRequest {
    run_id: Id,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeleteRequest {
    profile_id: Id,
    expected_revision: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunProfileRequest {
    profile_id: Id,
    expected_revision: i64,
    preview_token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    name: String,
    steps: Vec<Action>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    profile_id: Id,
    expected_revision: i64,
    name: String,
    steps: Vec<Action>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct List {
    profiles: Vec<Summary>,
    owned_services: Vec<profiles::OwnedChoice>,
    latest_run: Option<RunSummary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Preview {
    profile: Profile,
    sampled_at: String,
    steps: Vec<PreviewStep>,
    preview_token: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewStep {
    id: String,
    position: i64,
    target: String,
    executable: Option<String>,
    cwd: Option<String>,
    argument_count: Option<usize>,
    #[serde(flatten)]
    readiness: Readiness,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
enum Readiness {
    Ready,
    Blocked { code: ErrorCode },
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum StartResult {
    Cancelled,
    Accepted { run_id: Id },
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(super) enum DeleteResult {
    Cancelled,
    Deleted,
}

#[tauri::command]
pub(super) async fn list_profiles<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<List, IpcError> {
    validate::<EmptyRequest, _>(&webview, request)?;
    let pool = pool(&webview)?;
    Ok(List {
        profiles: profiles::list(&pool).await.map_err(repo_error)?,
        owned_services: profiles::owned_choices(&pool).await.map_err(repo_error)?,
        latest_run: runner(&webview).latest(),
    })
}

#[tauri::command]
pub(super) async fn create_profile<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Profile, IpcError> {
    let input: CreateRequest = validate(&webview, request)?;
    #[cfg(target_os = "linux")]
    {
        save(&webview, None, input.name, input.steps).await
    }
    #[cfg(windows)]
    {
        validate_windows_profile_input(&input.name, &input.steps)?;
        Err(windows_profiles_unavailable())
    }
}

#[tauri::command]
pub(super) async fn update_profile<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Profile, IpcError> {
    let input: UpdateRequest = validate(&webview, request)?;
    check_revision(input.expected_revision)?;
    #[cfg(target_os = "linux")]
    {
        save(
            &webview,
            Some((input.profile_id, input.expected_revision)),
            input.name,
            input.steps,
        )
        .await
    }
    #[cfg(windows)]
    {
        let _ = input.profile_id;
        validate_windows_profile_input(&input.name, &input.steps)?;
        Err(windows_profiles_unavailable())
    }
}

#[cfg(target_os = "linux")]
async fn save<R: Runtime>(
    webview: &Webview<R>,
    previous: Option<(Id, i64)>,
    name: String,
    steps: Vec<Action>,
) -> Result<Profile, IpcError> {
    owner(webview)?;
    let runner = runner(webview);
    let _edit = runner.edits.try_lock().map_err(|_| busy())?;
    if !runner.edit_allowed(previous.map(|(id, _)| id)) {
        return Err(busy());
    }
    profiles::save(&pool(webview)?, previous, name, steps)
        .await
        .map_err(repo_error)
}

#[tauri::command]
pub(super) async fn delete_profile<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<DeleteResult, IpcError> {
    let input: DeleteRequest = validate(&webview, request)?;
    check_revision(input.expected_revision)?;
    #[cfg(windows)]
    {
        let _ = input.profile_id;
        Err(windows_profiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        owner(&webview)?;
        let runner = runner(&webview);
        let _edit = runner.edits.try_lock().map_err(|_| busy())?;
        if !runner.edit_allowed(Some(input.profile_id)) {
            return Err(busy());
        }
        let pool = pool(&webview)?;
        let profile = profiles::read(&pool, input.profile_id)
            .await
            .map_err(repo_error)?;
        if profile.summary.revision != input.expected_revision {
            return Err(changed());
        }
        let dialogs = webview.state::<ProjectDialogs>();
        let modal = dialogs.try_lock_modal_owned().map_err(|_| busy())?;
        let description = format!(
            "Delete {} and its {} saved steps?",
            display_text(&profile.summary.name),
            profile.summary.step_count
        );
        if !confirm(&webview, modal, "Delete profile", "Delete", description).await? {
            return Ok(DeleteResult::Cancelled);
        }
        owner(&webview)?;
        profiles::delete(&pool, input.profile_id, input.expected_revision)
            .await
            .map_err(repo_error)?;
        Ok(DeleteResult::Deleted)
    }
}

#[tauri::command]
pub(super) async fn preview_profile<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Preview, IpcError> {
    let input: ProfileRequest = validate(&webview, request)?;
    #[cfg(windows)]
    {
        let _ = input.profile_id;
        Err(windows_profiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        let runner = runner(&webview);
        let _permit = runner.previews.try_acquire().map_err(|_| busy())?;
        let profile = profiles::read(&pool(&webview)?, input.profile_id)
            .await
            .map_err(repo_error)?;
        let supervisor = webview
            .try_state::<ServiceSupervisor>()
            .map(|state| state.inner().clone());
        let reviewed = inspect(&profile, supervisor).await;
        Ok(preview(profile, &reviewed, runner.session))
    }
}

#[tauri::command]
pub(super) async fn run_profile<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<StartResult, IpcError> {
    let input: RunProfileRequest = validate(&webview, request)?;
    check_revision(input.expected_revision)?;
    if input.preview_token.len() != 64
        || !input
            .preview_token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        let _ = input.profile_id;
        Err(windows_profiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        let supervisor = owner(&webview)?;
        let runner = runner(&webview);
        let reservation = {
            let _edit = runner.edits.try_lock().map_err(|_| busy())?;
            runner.reserve(input.profile_id).ok_or_else(busy)?
        };
        let pool = pool(&webview)?;
        let profile = profiles::read(&pool, input.profile_id)
            .await
            .map_err(repo_error)?;
        if profile.summary.revision != input.expected_revision {
            return Err(changed());
        }
        let mut reviewed = {
            let _permit = runner.previews.try_acquire().map_err(|_| busy())?;
            inspect(&profile, Some(supervisor.clone())).await
        };
        let preview = preview(profile.clone(), &reviewed, runner.session);
        let token = preview.preview_token.as_ref().ok_or_else(|| {
            IpcError::new(
                ErrorCode::ProfileNotRunnable,
                "Review the profile and resolve any blocked steps.",
                false,
            )
        })?;
        if &input.preview_token != token {
            return Err(changed());
        }

        let dialogs = webview.state::<ProjectDialogs>();
        let modal = dialogs.try_lock_modal_owned().map_err(|_| busy())?;
        if !confirm(
            &webview,
            modal,
            "Confirm profile run",
            "Run profile",
            run_description(&preview),
        )
        .await?
        {
            return Ok(StartResult::Cancelled);
        }

        let current = profiles::read(&pool, input.profile_id)
            .await
            .map_err(repo_error)?;
        if current != profile {
            return Err(changed());
        }
        owner(&webview)?;
        let mut prepared: Vec<_> = reviewed
            .iter_mut()
            .map(|item| item.as_mut().expect("checked preview"))
            .collect();
        {
            let _permit = runner.previews.try_acquire().map_err(|_| busy())?;
            revalidate(&mut prepared, &supervisor).await?;
        }

        let gate = webview.state::<Arc<LinuxReads>>().unit_action.clone();
        let targets = preview.steps.into_iter().map(|step| step.target).collect();
        let steps = reviewed
            .into_iter()
            .map(|item| item.expect("checked preview"))
            .collect();
        let run_id = reservation.accept(profile, targets).ok_or_else(busy)?;
        tauri::async_runtime::spawn(async move {
            runner
                .drive(run_id, steps, |step| {
                    let supervisor = supervisor.clone();
                    let gate = gate.clone();
                    async move { dispatch(step, &supervisor, &gate).await }
                })
                .await;
        });
        Ok(StartResult::Accepted { run_id })
    }
}

#[tauri::command]
pub(super) async fn get_profile_run<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Run, IpcError> {
    let input: RunRequest = validate(&webview, request)?;
    runner(&webview)
        .snapshot(input.run_id)
        .ok_or_else(run_missing)
}

#[tauri::command]
pub(super) async fn cancel_profile<R: Runtime>(
    webview: Webview<R>,
    request: Request<'_>,
) -> Result<Run, IpcError> {
    let input: RunRequest = validate(&webview, request)?;
    #[cfg(windows)]
    {
        let _ = input.run_id;
        Err(windows_profiles_unavailable())
    }
    #[cfg(target_os = "linux")]
    {
        owner(&webview)?;
        runner(&webview)
            .cancel(input.run_id)
            .ok_or_else(run_missing)
    }
}

#[cfg(windows)]
fn validate_windows_profile_input(name: &str, steps: &[Action]) -> Result<(), IpcError> {
    use std::collections::HashSet;

    use crate::{
        linux::valid_service_name,
        repositories::services::validation::has_forbidden_control_or_bidi,
    };

    if name.is_empty()
        || name.len() > 120
        || name != name.trim()
        || has_forbidden_control_or_bidi(name)
        || steps.len() > 12
    {
        return Err(invalid());
    }
    let mut services = HashSet::new();
    let mut units = HashSet::new();
    for action in steps {
        match action {
            Action::StartOwnedService { service_id } => {
                if !services.insert(service_id.0) {
                    return Err(invalid());
                }
            }
            Action::StartUserUnit { unit_name }
            | Action::StopUserUnit { unit_name }
            | Action::RestartUserUnit { unit_name } => {
                if !valid_service_name(unit_name) || !units.insert(unit_name.as_str()) {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn windows_profiles_unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::Unavailable,
        "Automation profiles are not yet available in the Windows preview.",
        false,
    )
}

#[cfg(target_os = "linux")]
enum Prepared {
    Owned { id: Id, review: AutomationReview },
    Unit { action: Box<PreparedUnitAction> },
}

#[cfg(target_os = "linux")]
async fn inspect(
    profile: &Profile,
    supervisor: Option<ServiceSupervisor>,
) -> Vec<Result<Prepared, ErrorCode>> {
    if supervisor
        .as_ref()
        .is_none_or(|supervisor| supervisor.ensure_profile_owner().is_err())
    {
        return profile
            .steps
            .iter()
            .map(|_| Err(ErrorCode::Unavailable))
            .collect();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut results: Vec<_> = profile
        .steps
        .iter()
        .map(|_| Err(ErrorCode::Timeout))
        .collect();
    let env = if profile
        .steps
        .iter()
        .any(|step| matches!(step.action, Action::StartOwnedService { .. }))
        && supervisor.is_some()
    {
        match timeout_at(deadline, ExecutionEnv::from_process_async()).await {
            Ok(Ok(env)) => Ok(Arc::new(env)),
            Ok(Err(_)) => Err(ErrorCode::Unavailable),
            Err(_) => Err(ErrorCode::Timeout),
        }
    } else {
        Err(ErrorCode::Unavailable)
    };
    for batch in profile.steps.chunks(4) {
        let mut tasks = JoinSet::new();
        for step in batch {
            let supervisor = supervisor.clone();
            let env = env.clone();
            let action = step.action.clone();
            let index = step.position as usize;
            tasks.spawn(async move {
                (
                    index,
                    prepare(
                        action,
                        supervisor.as_ref(),
                        env.as_deref().map_err(|err| *err),
                    )
                    .await,
                )
            });
        }
        while let Ok(Some(item)) = timeout_at(deadline, tasks.join_next()).await {
            if let Ok((index, outcome)) = item {
                results[index] = outcome;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    results
}

#[cfg(target_os = "linux")]
async fn prepare(
    action: Action,
    supervisor: Option<&ServiceSupervisor>,
    env: Result<&ExecutionEnv, ErrorCode>,
) -> Result<Prepared, ErrorCode> {
    let (name, operation) = match action {
        Action::StartOwnedService { service_id } => {
            let supervisor = supervisor.ok_or(ErrorCode::Unavailable)?;
            let review = supervisor
                .review_automation_start(service_id.0, env?)
                .await
                .map_err(|err| supervisor_error(err).code)?;
            return Ok(Prepared::Owned {
                id: service_id,
                review,
            });
        }
        Action::StartUserUnit { unit_name } => (unit_name, UnitAction::Start),
        Action::StopUserUnit { unit_name } => (unit_name, UnitAction::Stop),
        Action::RestartUserUnit { unit_name } => (unit_name, UnitAction::Restart),
    };
    PreparedUnitAction::prepare(name, operation)
        .await
        .map(|action| Prepared::Unit {
            action: Box::new(action),
        })
        .map_err(|err| action_error(err).code)
}

#[cfg(target_os = "linux")]
async fn revalidate(
    steps: &mut [&mut Prepared],
    supervisor: &ServiceSupervisor,
) -> Result<(), IpcError> {
    let verified = tokio::time::timeout(Duration::from_secs(10), async {
        let env = if steps
            .iter()
            .any(|step| matches!(step, Prepared::Owned { .. }))
        {
            Some(
                ExecutionEnv::from_process_async()
                    .await
                    .map_err(|err| supervisor_error(err.into()))?,
            )
        } else {
            None
        };
        for step in steps {
            match *step {
                Prepared::Owned { id, review } => {
                    let after = supervisor
                        .review_automation_start(id.0, env.as_ref().expect("owned environment"))
                        .await
                        .map_err(supervisor_error)?;
                    if after != *review {
                        return Err(changed());
                    }
                }
                Prepared::Unit { action } => {
                    action.revalidate().await.map_err(profile_unit_error)?
                }
            }
        }
        Ok(())
    })
    .await;
    verified.map_err(|_| {
        IpcError::new(
            ErrorCode::Timeout,
            "Rechecking the profile took too long.",
            true,
        )
    })?
}

#[cfg(target_os = "linux")]
async fn dispatch(step: Prepared, supervisor: &ServiceSupervisor, gate: &Semaphore) -> Outcome {
    match step {
        Prepared::Owned { id, review } => {
            match supervisor.start_automation_service(id.0, &review).await {
                Ok(run) => Outcome::Success(Some(run.run_id)),
                Err(SupervisorError::AutomationUnconfirmed(run_id)) => Outcome::Unconfirmed {
                    reason: Reason::LaunchUnconfirmed,
                    service_run_id: Some(run_id),
                    queued: None,
                },
                Err(err) => Outcome::Failure(Reason::Error(supervisor_error(err).code)),
            }
        }
        Prepared::Unit { action } => {
            let Ok(_gate) = gate.try_acquire() else {
                return Outcome::Failure(Reason::Error(ErrorCode::Unavailable));
            };
            match action.execute().await {
                Ok(UnitActionResult::Completed) => Outcome::Success(None),
                Ok(UnitActionResult::Unconfirmed { queued }) => Outcome::Unconfirmed {
                    reason: Reason::JobUnconfirmed,
                    service_run_id: None,
                    queued: Some(if queued { Queued::Yes } else { Queued::Unknown }),
                },
                Ok(_) => Outcome::Failure(Reason::JobFailed),
                Err(err) => Outcome::Failure(Reason::Error(profile_unit_error(err).code)),
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn preview(profile: Profile, review: &[Result<Prepared, ErrorCode>], session: Uuid) -> Preview {
    let preview_token = if !review.is_empty() && review.iter().all(Result::is_ok) {
        let stamps: Vec<_> = review
            .iter()
            .filter_map(|item| match item.as_ref().ok()? {
                Prepared::Owned { review, .. } => Some(review.fingerprint.clone()),
                Prepared::Unit { action } => Some(action.review_fingerprint()),
            })
            .collect();
        let payload = serde_json::json!(["devos-profile-v1", session, profile, stamps]);
        Some(format!("{:x}", Sha256::digest(payload.to_string())))
    } else {
        None
    };
    let steps = profile
        .steps
        .iter()
        .zip(review)
        .map(|(step, item)| {
            let (target, executable, cwd, argument_count, readiness) = match item {
                Ok(Prepared::Owned { review, .. }) => (
                    review.target.clone(),
                    Some(review.executable.clone()),
                    Some(review.cwd.clone()),
                    Some(review.argument_count),
                    Readiness::Ready,
                ),
                Ok(Prepared::Unit { .. }) => (target(step), None, None, None, Readiness::Ready),
                Err(code) => (
                    target(step),
                    None,
                    None,
                    None,
                    Readiness::Blocked { code: *code },
                ),
            };
            PreviewStep {
                id: step.id.clone(),
                position: step.position,
                target,
                executable,
                cwd,
                argument_count,
                readiness,
            }
        })
        .collect();
    Preview {
        profile,
        sampled_at: now(),
        steps,
        preview_token,
    }
}

#[cfg(target_os = "linux")]
fn target(step: &Step) -> String {
    match &step.action {
        Action::StartOwnedService { service_id } => service_id.0.to_string(),
        Action::StartUserUnit { unit_name }
        | Action::StopUserUnit { unit_name }
        | Action::RestartUserUnit { unit_name } => unit_name.clone(),
    }
}

#[cfg(target_os = "linux")]
fn run_description(preview: &Preview) -> String {
    let mut text = format!("Run {}?\n\n", display_text(&preview.profile.summary.name));
    for (step, entry) in preview.profile.steps.iter().zip(&preview.steps) {
        let label = match step.action {
            Action::StartOwnedService { .. } => "Start DevOS service",
            Action::StartUserUnit { .. } => "Start systemd User service",
            Action::StopUserUnit { .. } => "Stop systemd User service",
            Action::RestartUserUnit { .. } => "Restart systemd User service",
        };
        text.push_str(&format!(
            "{}. {label} {}\n",
            step.position + 1,
            entry.target
        ));
        if let (Some(executable), Some(cwd), Some(count)) =
            (&entry.executable, &entry.cwd, entry.argument_count)
        {
            text.push_str(&format!("   Executable: {executable}\n   Working directory: {cwd}\n   Arguments: {count} (from the existing service approval)\n"));
        }
    }
    text.push_str("\nSystemd may act on dependent units. A failed or unconfirmed step stops the sequence. Cancelling skips remaining steps while the current step settles. Earlier changes remain applied.");
    text
}

#[cfg(target_os = "linux")]
async fn confirm<R: Runtime>(
    webview: &Webview<R>,
    modal: tokio::sync::OwnedMutexGuard<()>,
    title: &'static str,
    action: &'static str,
    details: String,
) -> Result<bool, IpcError> {
    on_main_window(webview, move |parent| {
        let _modal = modal;
        let dialog = Dialog::builder()
            .transient_for(parent)
            .modal(true)
            .title(title)
            .default_width(560)
            .default_height(330)
            .build();
        let field = TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        if let Some(buffer) = field.buffer() {
            buffer.set_text(&details);
        }
        let scroller = ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .build();
        scroller.add(&field);
        dialog.content_area().add(&scroller);
        dialog.add_button("Cancel", ResponseType::Cancel);
        dialog.add_button(action, ResponseType::Accept);
        dialog.set_default_response(ResponseType::Cancel);
        dialog.show_all();
        let accepted = dialog.run() == ResponseType::Accept;
        dialog.close();
        Ok(accepted)
    })
    .await
}

fn validate<T: DeserializeOwned, R: Runtime>(
    webview: &Webview<R>,
    request: Request<'_>,
) -> Result<T, IpcError> {
    let input = validate_request(
        webview,
        request,
        "This window cannot access profiles.",
        "The profile request is invalid.",
    )?;
    if !matches!(webview.window().is_visible(), Ok(true)) {
        return Err(IpcError::new(
            ErrorCode::Unavailable,
            "Profile access is paused while the window is hidden.",
            true,
        ));
    }
    Ok(input)
}

fn pool<R: Runtime>(webview: &Webview<R>) -> Result<SqlitePool, IpcError> {
    Ok(storage_state(webview)?
        .inner()
        .as_ref()
        .map_err(startup_error)?
        .pool()
        .clone())
}

fn runner<R: Runtime>(webview: &Webview<R>) -> Arc<ProfileRunner> {
    webview.state::<Arc<ProfileRunner>>().inner().clone()
}

#[cfg(target_os = "linux")]
fn owner<R: Runtime>(webview: &Webview<R>) -> Result<ServiceSupervisor, IpcError> {
    let state = webview
        .try_state::<ServiceSupervisor>()
        .ok_or_else(supervisor_unavailable)?;
    state.ensure_profile_owner().map_err(supervisor_error)?;
    Ok(state.inner().clone())
}

fn check_revision(revision: i64) -> Result<(), IpcError> {
    if (1..=9_007_199_254_740_991).contains(&revision) {
        Ok(())
    } else {
        Err(invalid())
    }
}

#[cfg(target_os = "linux")]
fn busy() -> IpcError {
    IpcError::new(
        ErrorCode::ProfileBusy,
        "Wait for the current profile operation.",
        true,
    )
}
fn changed() -> IpcError {
    IpcError::new(
        ErrorCode::ProfileChanged,
        "The profile or one of its targets changed. Refresh the preview.",
        true,
    )
}
fn run_missing() -> IpcError {
    IpcError::new(
        ErrorCode::ProfileRunNotFound,
        "This profile run is no longer available in this session.",
        false,
    )
}
fn invalid() -> IpcError {
    IpcError::new(
        ErrorCode::InvalidInput,
        "The profile name, revision or steps are invalid.",
        false,
    )
}

fn repo_error(error: RepoError) -> IpcError {
    match error {
        RepoError::Invalid => invalid(),
        RepoError::Missing => IpcError::new(
            ErrorCode::ProfileNotFound,
            "The profile was not found.",
            false,
        ),
        RepoError::Changed => changed(),
        RepoError::NameConflict => IpcError::new(
            ErrorCode::ProfileNameConflict,
            "A profile with this name already exists.",
            false,
        ),
        RepoError::TargetMissing => IpcError::new(
            ErrorCode::ServiceNotFound,
            "An owned service in the profile was not found.",
            false,
        ),
        RepoError::Limit => IpcError::new(
            ErrorCode::Unavailable,
            "The profile limit (100) has been reached.",
            false,
        ),
        RepoError::Storage => IpcError::new(
            ErrorCode::Unavailable,
            "DevOS could not access profile storage.",
            true,
        ),
    }
}

pub(super) async fn ensure_target_unused(
    pool: &SqlitePool,
    id: Uuid,
    project: bool,
) -> Result<(), IpcError> {
    if profiles::references_target(pool, id, project)
        .await
        .map_err(|err| repo_error(err.into()))?
    {
        return Err(target_in_use());
    }
    Ok(())
}

pub(super) fn target_in_use() -> IpcError {
    IpcError::new(
        ErrorCode::ProfileTargetInUse,
        "Remove references to this service from Profiles first.",
        false,
    )
}

#[cfg(target_os = "linux")]
fn profile_unit_error(error: crate::linux::UnitActionError) -> IpcError {
    match error {
        crate::linux::UnitActionError::Changed => changed(),
        other => action_error(other),
    }
}

pub(super) fn is_target_constraint(error: &sqlx::Error) -> bool {
    // SQLite reports RESTRICT as a trigger constraint with the same foreign-key diagnostic.
    error.as_database_error().is_some_and(|error| {
        error.is_foreign_key_violation() || error.message() == "FOREIGN KEY constraint failed"
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::linux::{InventoryIssue, UnitActionError};

    #[test]
    fn profile_unit_error_maps_changed_to_profile_changed_and_preserves_others() {
        let drift = profile_unit_error(UnitActionError::Changed);
        assert!(matches!(drift.code, ErrorCode::ProfileChanged));
        assert!(drift.retryable);

        assert!(matches!(
            profile_unit_error(UnitActionError::InvalidName).code,
            ErrorCode::InvalidInput
        ));
        assert!(matches!(
            profile_unit_error(UnitActionError::Ineligible).code,
            ErrorCode::Unavailable
        ));
        assert!(matches!(
            profile_unit_error(UnitActionError::Busy).code,
            ErrorCode::Unavailable
        ));
        assert!(matches!(
            profile_unit_error(UnitActionError::Read(InventoryIssue::PermissionDenied)).code,
            ErrorCode::PermissionDenied
        ));
    }
}
