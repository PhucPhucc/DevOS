mod denylist;
pub mod env;
pub mod manifest;
pub mod validation;
#[cfg(windows)]
mod win_trust;

#[cfg(all(test, target_os = "linux"))]
mod tests;
#[cfg(all(test, windows))]
mod tests_windows;

use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(windows)]
use std::os::windows::io::OwnedHandle;

#[cfg(target_os = "linux")]
use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
use serde::Serialize;
use sqlx::SqlitePool;
use uuid::Uuid;

use self::{
    env::{EnvPreviewDto, ExecutionEnv},
    manifest::{
        ManifestReadStatus, ProjectScriptsDto, bounded_display, read_script_entry,
        suggest_scripts_with_env,
    },
    validation::{
        ApprovalDigestInput, ManifestSource, ResolvedExecutable, compute_approval_digest,
        display_path_text, display_text, resolve_executable_spec, validate_args,
        validate_executable_input, validate_health_url, validate_manifest_binding, validate_name,
        validate_relative_cwd, verify_cwd_beneath_root,
    },
};
use crate::repositories::projects::{
    Probe, ProjectError, ProjectRepository, RootState, StoredProject,
};
#[cfg(windows)]
use crate::repositories::projects::{
    SubdirOpenError, read_handle_identity_fingerprint, verify_and_open_subdir_beneath_root,
};

fn join_verified_cwd(project_canonical_path: &str, relative_cwd: &str) -> String {
    if relative_cwd.is_empty() {
        return project_canonical_path.to_owned();
    }
    #[cfg(target_os = "linux")]
    {
        format!("{project_canonical_path}/{relative_cwd}")
    }
    #[cfg(windows)]
    {
        format!(
            "{}\\{}",
            project_canonical_path.trim_end_matches('\\'),
            relative_cwd.replace('/', "\\")
        )
    }
}

const MAX_CONVERTED_SCRIPT_LABEL: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalStatus {
    Approved,
    ScriptChanged,
    ScriptRemoved,
    ScriptUnreadable,
    ProjectUnavailable,
    CwdUnavailable,
    ExecutableUnavailable,
    NeedsReview,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptDriftDto {
    pub approved_script: String,
    pub current_script: String,
    pub preview_identical: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceDefinitionDto {
    pub id: String,
    pub project_id: String,
    pub project_name: String,
    pub name: String,
    pub executable: String,
    pub resolved_executable: Option<String>,
    pub args: Vec<String>,
    pub relative_cwd: String,
    pub verified_cwd: String,
    pub health_url: Option<String>,
    pub manifest_source: Option<ManifestSource>,
    pub manifest_script_name: Option<String>,
    pub approved_script_preview: Option<String>,
    pub approval_status: ApprovalStatus,
    pub approved_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub script_drift: Option<ScriptDriftDto>,
    pub env_preview: EnvPreviewDto,
}

#[derive(Clone, Debug)]
pub struct ServiceDefinitionInput {
    pub project_id: Uuid,
    pub name: String,
    pub executable: String,
    pub args: Vec<String>,
    pub relative_cwd: String,
    pub health_url: Option<String>,
    pub manifest_source: Option<ManifestSource>,
    pub manifest_script_name: Option<String>,
    pub converted_from_script: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ServiceUpdateInput {
    pub service_id: Uuid,
    pub name: String,
    pub executable: String,
    pub args: Vec<String>,
    pub relative_cwd: String,
    pub health_url: Option<String>,
    pub manifest_source: Option<ManifestSource>,
    pub manifest_script_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewedServiceSnapshot {
    pub service_id: Option<String>,
    pub project_id: String,
    pub project_name: String,
    pub name: String,
    pub executable: String,
    pub resolved_executable: String,
    pub resolved_entrypoint: Option<String>,
    pub args: Vec<String>,
    pub relative_cwd: String,
    pub verified_cwd: String,
    pub health_url: Option<String>,
    pub manifest_source: Option<ManifestSource>,
    pub manifest_script_name: Option<String>,
    pub script_has_pre_hook: bool,
    pub script_has_post_hook: bool,
    pub script_sha256: Option<String>,
    pub script_preview: Option<String>,
    pub script_full_display: Option<String>,
    pub previous_script_sha256: Option<String>,
    pub previous_script_preview: Option<String>,
    pub tracking_change_note: Option<String>,
    pub env_preview: EnvPreviewDto,
    pub approval_digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteServiceTarget {
    pub id: String,
    pub name: String,
    pub project_name: String,
    pub project_path: String,
}

impl DeleteServiceTarget {
    pub fn confirmation_description(&self) -> String {
        format!(
            "Delete saved service \"{}\" in project \"{}\" ({})?\n\nIts saved definition and recorded run history will be permanently deleted. Project files on disk will not be changed.",
            display_text(&self.name),
            display_text(&self.project_name),
            display_path_text(&self.project_path),
        )
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ServiceMutationResult {
    #[serde(rename_all = "camelCase")]
    Saved {
        definition: Box<ServiceDefinitionDto>,
        approval_granted: bool,
    },
    Cancelled,
    ChangedDuringReview,
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ServiceDeleteResult {
    Deleted,
    Cancelled,
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{0}")]
    InvalidInput(&'static str),
    #[error("service definition was not found")]
    NotFound,
    #[error("a service with this name already exists in the selected project")]
    NameConflict,
    #[error("executable could not be found or is not executable")]
    ExecutableNotFound,
    #[error("working folder could not be verified beneath the registered project")]
    CwdUnavailable,
    #[error("permission was denied while checking the working folder")]
    CwdPermissionDenied,
    #[error(
        "health check URL must be an HTTP or HTTPS URL targeting localhost, 127.0.0.1, or [::1] without userinfo"
    )]
    InvalidHealthUrl,
    #[error("requested package.json script is missing or unreadable")]
    ManifestScriptUnavailable(ManifestReadStatus),
    #[error("service definition is not approved for execution")]
    NotApproved,
    #[error(transparent)]
    Project(#[from] ProjectError),
    #[error("service task did not complete")]
    Task,
    #[error("service database operation failed")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug)]
pub struct LaunchSpec {
    pub service_id: String,
    pub project_id: String,
    pub service_name: String,
    pub project_name: String,
    pub resolved_executable: String,
    pub resolved_entrypoint: Option<String>,
    pub args: Vec<String>,
    #[cfg(target_os = "linux")]
    pub cwd_fd: OwnedFd,
    #[cfg(windows)]
    pub cwd_handle: OwnedHandle,
    pub(crate) verified_cwd: String,
    approval_digest: String,
    pub env_pairs: Vec<(OsString, OsString)>,
    pub health_url: Option<String>,
}

impl LaunchSpec {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn launch_args(&self) -> Vec<String> {
        match &self.resolved_entrypoint {
            Some(script) => std::iter::once(script.clone())
                .chain(self.args.iter().cloned())
                .collect(),
            None => self.args.clone(),
        }
    }
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct AutomationReview {
    pub(crate) target: String,
    pub(crate) executable: String,
    pub(crate) cwd: String,
    pub(crate) argument_count: usize,
    pub(crate) fingerprint: String,
}

#[derive(Clone, sqlx::FromRow)]
struct StoredServiceRow {
    id: String,
    project_id: String,
    project_canonical_path: String,
    project_device: String,
    project_inode: String,
    project_birth_time: Option<String>,
    project_root_identity: Option<String>,
    name: String,
    executable: String,
    args_json: String,
    relative_cwd: String,
    health_url: Option<String>,
    manifest_source: Option<String>,
    manifest_script_name: Option<String>,
    approved_script_sha256: Option<String>,
    approved_script_preview: Option<String>,
    approval_digest: String,
    approved_at: String,
    created_at: String,
    updated_at: String,
}

pub fn ensure_approvable_snapshot(snapshot: &ReviewedServiceSnapshot) -> Result<(), ServiceError> {
    if snapshot.manifest_source.is_some()
        && (snapshot.manifest_script_name.is_none() || snapshot.script_full_display.is_none())
    {
        return Err(ServiceError::ManifestScriptUnavailable(
            ManifestReadStatus::Unreadable,
        ));
    }
    Ok(())
}

async fn run_approval_gate<F>(
    snapshot: &ReviewedServiceSnapshot,
    approve: F,
) -> Result<bool, ServiceError>
where
    F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
{
    ensure_approvable_snapshot(snapshot)?;
    approve(snapshot).await
}

pub struct ServiceRepository<'a> {
    pool: &'a SqlitePool,
    probe: Probe,
}

impl<'a> ServiceRepository<'a> {
    pub(crate) fn new(pool: &'a SqlitePool) -> Self {
        Self {
            pool,
            probe: Probe::default(),
        }
    }

    pub(crate) fn with_probe(pool: &'a SqlitePool, probe: Probe) -> Self {
        Self { pool, probe }
    }

    pub async fn suggest_project_scripts(
        &self,
        project_id: Uuid,
    ) -> Result<ProjectScriptsDto, ServiceError> {
        let exec_env = ExecutionEnv::from_process_async().await?;
        self.suggest_project_scripts_with_env(project_id, exec_env)
            .await
    }

    pub async fn suggest_project_scripts_with_env(
        &self,
        project_id: Uuid,
        exec_env: ExecutionEnv,
    ) -> Result<ProjectScriptsDto, ServiceError> {
        let project = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(project_id)
            .await?;
        let project_id_str = project.id().to_owned();
        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let root = project.verified_root_with_probe(&probe)?;
            Ok::<_, ProjectError>(suggest_scripts_with_env(
                &project_id_str,
                root,
                exec_env.path_os.as_deref(),
            ))
        })
        .await
        .map_err(|_| ServiceError::Task)?
        .map_err(ServiceError::from)
    }

    pub async fn list(&self) -> Result<Vec<ServiceDefinitionDto>, ServiceError> {
        let exec_env = ExecutionEnv::from_process_async().await?;
        self.list_with_env(exec_env).await
    }

    pub async fn list_with_env(
        &self,
        exec_env: ExecutionEnv,
    ) -> Result<Vec<ServiceDefinitionDto>, ServiceError> {
        let rows: Vec<StoredServiceRow> = sqlx::query_as(
            "SELECT
                s.id,
                s.project_id,
                p.canonical_path AS project_canonical_path,
                p.device AS project_device,
                p.inode AS project_inode,
                p.birth_time AS project_birth_time,
                p.root_identity AS project_root_identity,
                s.name,
                s.executable,
                s.args_json,
                s.relative_cwd,
                s.health_url,
                s.manifest_source,
                s.manifest_script_name,
                s.approved_script_sha256,
                s.approved_script_preview,
                s.approval_digest,
                s.approved_at,
                s.created_at,
                s.updated_at
             FROM service_definitions s
             INNER JOIN projects p ON p.id = s.project_id
             ORDER BY p.canonical_path, s.name, s.id",
        )
        .fetch_all(self.pool)
        .await?;

        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let env_preview = exec_env.preview();
            rows.into_iter()
                .map(|row| evaluate_stored_row(row, &exec_env, &env_preview, &probe))
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(|_| ServiceError::Task)?
    }

    pub async fn create_with_approval<F>(
        &self,
        input: ServiceDefinitionInput,
        approve: F,
    ) -> Result<ServiceMutationResult, ServiceError>
    where
        F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
    {
        let exec_env = ExecutionEnv::from_process_async().await?;
        self.create_with_env_and_approval(input, exec_env, approve)
            .await
    }

    pub async fn create_with_env_and_approval<F>(
        &self,
        input: ServiceDefinitionInput,
        exec_env: ExecutionEnv,
        approve: F,
    ) -> Result<ServiceMutationResult, ServiceError>
    where
        F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
    {
        let validated = validate_create_input(input)?;
        self.ensure_name_available(validated.project_id, &validated.name, None)
            .await?;

        let project = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(validated.project_id)
            .await?;
        let reviewed = build_snapshot_async(
            project,
            None,
            validated.clone(),
            SnapshotPreviousScript {
                sha256: None,
                preview: None,
            },
            validated.tracking_change_note.clone(),
            exec_env.clone(),
            self.probe.clone(),
        )
        .await?;

        if !run_approval_gate(&reviewed, approve).await? {
            return Ok(ServiceMutationResult::Cancelled);
        }

        let Some(fresh_project) = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(validated.project_id)
            .await
            .ok()
        else {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        };
        let Ok(fresh) = build_snapshot_async(
            fresh_project,
            None,
            validated,
            SnapshotPreviousScript {
                sha256: None,
                preview: None,
            },
            reviewed.tracking_change_note.clone(),
            exec_env,
            self.probe.clone(),
        )
        .await
        else {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        };
        if ensure_approvable_snapshot(&fresh).is_err()
            || fresh.approval_digest != reviewed.approval_digest
        {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        }

        let service_id = Uuid::new_v4().to_string();
        let args_json = serde_json::to_string(&fresh.args)
            .map_err(|_| ServiceError::InvalidInput("Invalid arguments."))?;
        let mut tx = self.pool.begin().await?;
        let insert = sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd, health_url,
                manifest_source, manifest_script_name, approved_script_sha256,
                approved_script_preview, approval_digest, approved_at, created_at, updated_at
             ) VALUES (
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             )",
        )
        .bind(&service_id)
        .bind(&fresh.project_id)
        .bind(&fresh.name)
        .bind(&fresh.executable)
        .bind(&args_json)
        .bind(&fresh.relative_cwd)
        .bind(&fresh.health_url)
        .bind(fresh.manifest_source.map(ManifestSource::as_str))
        .bind(&fresh.manifest_script_name)
        .bind(&fresh.script_sha256)
        .bind(&fresh.script_preview)
        .bind(&fresh.approval_digest)
        .execute(&mut *tx)
        .await;

        if let Err(error) = insert {
            return Err(map_write_error(error));
        }

        let saved = self
            .fetch_one_evaluated_tx(
                &mut tx,
                &service_id,
                fresh.env_preview.clone(),
                ResolvedExecutable {
                    program: fresh.resolved_executable.clone(),
                    entrypoint_script: fresh.resolved_entrypoint.clone(),
                }
                .display_string(),
            )
            .await?;
        tx.commit().await?;
        Ok(ServiceMutationResult::Saved {
            definition: Box::new(saved),
            approval_granted: true,
        })
    }

    pub async fn update_with_approval<F>(
        &self,
        input: ServiceUpdateInput,
        approve: F,
    ) -> Result<ServiceMutationResult, ServiceError>
    where
        F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
    {
        let exec_env = ExecutionEnv::from_process_async().await?;
        self.update_with_env_and_approval(input, exec_env, approve)
            .await
    }

    pub async fn update_with_env_and_approval<F>(
        &self,
        input: ServiceUpdateInput,
        exec_env: ExecutionEnv,
        approve: F,
    ) -> Result<ServiceMutationResult, ServiceError>
    where
        F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
    {
        let existing = self.fetch_stored_row(&input.service_id.to_string()).await?;
        let existing_args = parse_stored_args(&existing.args_json)?;
        let existing_manifest = parse_manifest_source(existing.manifest_source.as_deref())?;
        let project_id = Uuid::parse_str(&existing.project_id)
            .map_err(|_| ServiceError::InvalidInput("Invalid stored project ID."))?;

        let validated = validate_create_input(ServiceDefinitionInput {
            project_id,
            name: input.name,
            executable: input.executable,
            args: input.args,
            relative_cwd: input.relative_cwd,
            health_url: input.health_url,
            manifest_source: input.manifest_source,
            manifest_script_name: input.manifest_script_name,
            converted_from_script: None,
        })?;

        self.ensure_name_available(project_id, &validated.name, Some(&existing.id))
            .await?;

        let execution_unchanged = validated.executable == existing.executable
            && validated.args == existing_args
            && validated.relative_cwd == existing.relative_cwd
            && validated.health_url == existing.health_url
            && validated.manifest_binding.as_ref().map(|(s, _)| *s) == existing_manifest
            && validated.manifest_binding.as_ref().map(|(_, n)| n.as_str())
                == existing.manifest_script_name.as_deref();

        if execution_unchanged {
            let mut tx = self.pool.begin().await?;
            let result = sqlx::query(
                "UPDATE service_definitions
                 SET name = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = ?",
            )
            .bind(&validated.name)
            .bind(&existing.id)
            .execute(&mut *tx)
            .await
            .map_err(map_write_error)?;
            if result.rows_affected() == 0 {
                return Err(ServiceError::NotFound);
            }
            let updated_row = self.fetch_stored_row_tx(&mut tx, &existing.id).await?;
            tx.commit().await?;
            let probe = self.probe.clone();
            let definition = tauri::async_runtime::spawn_blocking(move || {
                let env_preview = exec_env.preview();
                evaluate_stored_row(updated_row, &exec_env, &env_preview, &probe)
            })
            .await
            .map_err(|_| ServiceError::Task)??;
            return Ok(ServiceMutationResult::Saved {
                definition: Box::new(definition),
                approval_granted: false,
            });
        }

        let tracking_change_note = match (
            existing_manifest,
            existing.manifest_script_name.as_deref(),
            validated.manifest_binding.as_ref(),
        ) {
            (Some(ManifestSource::PackageJson), Some(old_script), None) => Some(format!(
                "Converts tracked package.json script \"{}\" to a manual command. Script drift tracking will stop.",
                display_text(old_script)
            )),
            (Some(ManifestSource::PackageJson), Some(old_script), Some((_, new_script)))
                if old_script != new_script =>
            {
                Some(format!(
                    "Changes package.json script tracking from \"{}\" to \"{}\".",
                    display_text(old_script),
                    display_text(new_script)
                ))
            }
            _ => None,
        };

        let project = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(project_id)
            .await?;
        let reviewed = build_snapshot_async(
            project,
            Some(existing.id.clone()),
            validated.clone(),
            SnapshotPreviousScript {
                sha256: existing.approved_script_sha256.clone(),
                preview: existing.approved_script_preview.clone(),
            },
            tracking_change_note.clone(),
            exec_env.clone(),
            self.probe.clone(),
        )
        .await?;

        if !run_approval_gate(&reviewed, approve).await? {
            return Ok(ServiceMutationResult::Cancelled);
        }

        let Some(fresh_project) = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(project_id)
            .await
            .ok()
        else {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        };
        let Ok(fresh) = build_snapshot_async(
            fresh_project,
            Some(existing.id.clone()),
            validated,
            SnapshotPreviousScript {
                sha256: existing.approved_script_sha256.clone(),
                preview: existing.approved_script_preview.clone(),
            },
            tracking_change_note,
            exec_env,
            self.probe.clone(),
        )
        .await
        else {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        };
        if ensure_approvable_snapshot(&fresh).is_err()
            || fresh.approval_digest != reviewed.approval_digest
        {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        }

        let args_json = serde_json::to_string(&fresh.args)
            .map_err(|_| ServiceError::InvalidInput("Invalid arguments."))?;
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE service_definitions
             SET name = ?,
                 executable = ?,
                 args_json = ?,
                 relative_cwd = ?,
                 health_url = ?,
                 manifest_source = ?,
                 manifest_script_name = ?,
                 approved_script_sha256 = ?,
                 approved_script_preview = ?,
                 approval_digest = ?,
                 approved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ?",
        )
        .bind(&fresh.name)
        .bind(&fresh.executable)
        .bind(&args_json)
        .bind(&fresh.relative_cwd)
        .bind(&fresh.health_url)
        .bind(fresh.manifest_source.map(ManifestSource::as_str))
        .bind(&fresh.manifest_script_name)
        .bind(&fresh.script_sha256)
        .bind(&fresh.script_preview)
        .bind(&fresh.approval_digest)
        .bind(&existing.id)
        .execute(&mut *tx)
        .await
        .map_err(map_write_error)?;
        if result.rows_affected() == 0 {
            return Err(ServiceError::NotFound);
        }

        let saved = self
            .fetch_one_evaluated_tx(
                &mut tx,
                &existing.id,
                fresh.env_preview.clone(),
                ResolvedExecutable {
                    program: fresh.resolved_executable.clone(),
                    entrypoint_script: fresh.resolved_entrypoint.clone(),
                }
                .display_string(),
            )
            .await?;
        tx.commit().await?;
        Ok(ServiceMutationResult::Saved {
            definition: Box::new(saved),
            approval_granted: true,
        })
    }

    pub async fn approve_with_approval<F>(
        &self,
        service_id: Uuid,
        approve: F,
    ) -> Result<ServiceMutationResult, ServiceError>
    where
        F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
    {
        let exec_env = ExecutionEnv::from_process_async().await?;
        self.approve_with_env_and_approval(service_id, exec_env, approve)
            .await
    }

    pub async fn approve_with_env_and_approval<F>(
        &self,
        service_id: Uuid,
        exec_env: ExecutionEnv,
        approve: F,
    ) -> Result<ServiceMutationResult, ServiceError>
    where
        F: AsyncFnOnce(&ReviewedServiceSnapshot) -> Result<bool, ServiceError>,
    {
        let existing = self.fetch_stored_row(&service_id.to_string()).await?;
        let existing_args = parse_stored_args(&existing.args_json)?;
        let existing_manifest = parse_manifest_source(existing.manifest_source.as_deref())?;
        let project_id = Uuid::parse_str(&existing.project_id)
            .map_err(|_| ServiceError::InvalidInput("Invalid stored project ID."))?;

        let validated = validate_create_input(ServiceDefinitionInput {
            project_id,
            name: existing.name.clone(),
            executable: existing.executable.clone(),
            args: existing_args,
            relative_cwd: existing.relative_cwd.clone(),
            health_url: existing.health_url.clone(),
            manifest_source: existing_manifest,
            manifest_script_name: existing.manifest_script_name.clone(),
            converted_from_script: None,
        })?;

        let project = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(project_id)
            .await?;
        let reviewed = build_snapshot_async(
            project,
            Some(existing.id.clone()),
            validated.clone(),
            SnapshotPreviousScript {
                sha256: existing.approved_script_sha256.clone(),
                preview: existing.approved_script_preview.clone(),
            },
            None,
            exec_env.clone(),
            self.probe.clone(),
        )
        .await?;

        if !run_approval_gate(&reviewed, approve).await? {
            return Ok(ServiceMutationResult::Cancelled);
        }

        let Some(fresh_project) = ProjectRepository::with_probe(self.pool, self.probe.clone())
            .stored_project(project_id)
            .await
            .ok()
        else {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        };
        let Ok(fresh) = build_snapshot_async(
            fresh_project,
            Some(existing.id.clone()),
            validated,
            SnapshotPreviousScript {
                sha256: existing.approved_script_sha256.clone(),
                preview: existing.approved_script_preview.clone(),
            },
            None,
            exec_env,
            self.probe.clone(),
        )
        .await
        else {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        };
        if ensure_approvable_snapshot(&fresh).is_err()
            || fresh.approval_digest != reviewed.approval_digest
        {
            return Ok(ServiceMutationResult::ChangedDuringReview);
        }

        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE service_definitions
             SET approved_script_sha256 = ?,
                 approved_script_preview = ?,
                 approval_digest = ?,
                 approved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ?",
        )
        .bind(&fresh.script_sha256)
        .bind(&fresh.script_preview)
        .bind(&fresh.approval_digest)
        .bind(&existing.id)
        .execute(&mut *tx)
        .await
        .map_err(map_write_error)?;
        if result.rows_affected() == 0 {
            return Err(ServiceError::NotFound);
        }

        let saved = self
            .fetch_one_evaluated_tx(
                &mut tx,
                &existing.id,
                fresh.env_preview.clone(),
                ResolvedExecutable {
                    program: fresh.resolved_executable.clone(),
                    entrypoint_script: fresh.resolved_entrypoint.clone(),
                }
                .display_string(),
            )
            .await?;
        tx.commit().await?;
        Ok(ServiceMutationResult::Saved {
            definition: Box::new(saved),
            approval_granted: true,
        })
    }

    pub async fn delete_target(
        &self,
        service_id: Uuid,
    ) -> Result<DeleteServiceTarget, ServiceError> {
        let row = self.fetch_stored_row(&service_id.to_string()).await?;
        Ok(DeleteServiceTarget {
            id: row.id,
            name: row.name,
            project_name: project_display_name(&row.project_canonical_path),
            project_path: row.project_canonical_path,
        })
    }

    pub async fn delete(&self, service_id: Uuid) -> Result<(), ServiceError> {
        let result = sqlx::query("DELETE FROM service_definitions WHERE id = ?")
            .bind(service_id.to_string())
            .execute(self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(ServiceError::NotFound);
        }
        Ok(())
    }

    pub async fn service_ids_for_project(
        &self,
        project_id: Uuid,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM service_definitions WHERE project_id = ? ORDER BY id",
        )
        .bind(project_id.to_string())
        .fetch_all(self.pool)
        .await?;
        ids.into_iter()
            .map(|id| {
                Uuid::parse_str(&id)
                    .map_err(|_| ServiceError::InvalidInput("Invalid stored service ID."))
            })
            .collect()
    }

    pub async fn project_id_for_service(&self, service_id: Uuid) -> Result<Uuid, ServiceError> {
        let project_id: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM service_definitions WHERE id = ?")
                .bind(service_id.to_string())
                .fetch_optional(self.pool)
                .await?;
        let Some(project_id) = project_id else {
            return Err(ServiceError::NotFound);
        };
        Uuid::parse_str(&project_id)
            .map_err(|_| ServiceError::InvalidInput("Invalid stored project ID."))
    }

    pub async fn prepare_launch(
        &self,
        service_id: Uuid,
        exec_env: &ExecutionEnv,
    ) -> Result<LaunchSpec, ServiceError> {
        let row = self.fetch_stored_row(&service_id.to_string()).await?;
        let exec_env = exec_env.clone();
        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || {
            prepare_launch_blocking(row, &exec_env, &probe)
        })
        .await
        .map_err(|_| ServiceError::Task)?
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) async fn prepare_automation_launch(
        &self,
        id: Uuid,
        env: &ExecutionEnv,
    ) -> Result<(LaunchSpec, AutomationReview), ServiceError> {
        let row = self.fetch_stored_row(&id.to_string()).await?;
        let env = env.clone();
        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || {
            use sha2::{Digest, Sha256};

            let spec = prepare_launch_blocking(row, &env, &probe)?;
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::MetadataExt;

                let executable = std::path::Path::new(&spec.resolved_executable);
                if matches!(
                    executable.file_name().and_then(|name| name.to_str()),
                    Some(
                        "sh" | "bash"
                            | "dash"
                            | "ash"
                            | "zsh"
                            | "fish"
                            | "ksh"
                            | "mksh"
                            | "csh"
                            | "tcsh"
                            | "busybox"
                            | "nu"
                    )
                ) {
                    return Err(ServiceError::InvalidInput(
                        "Profiles cannot directly launch a shell.",
                    ));
                }
                let metadata =
                    std::fs::metadata(executable).map_err(|_| ServiceError::ExecutableNotFound)?;
                let cwd_stat =
                    rustix::fs::fstat(&spec.cwd_fd).map_err(|_| ServiceError::CwdUnavailable)?;
                let target = format!(
                    "{} / {}",
                    display_text(&spec.project_name),
                    display_text(&spec.service_name)
                );
                let fingerprint = Sha256::digest(
                    serde_json::json!([
                        spec.approval_digest,
                        target,
                        cwd_stat.st_dev,
                        cwd_stat.st_ino,
                        metadata.dev(),
                        metadata.ino(),
                        metadata.len(),
                        metadata.mode(),
                        metadata.uid(),
                        metadata.gid(),
                        metadata.mtime(),
                        metadata.mtime_nsec(),
                        metadata.ctime(),
                        metadata.ctime_nsec(),
                    ])
                    .to_string(),
                );
                let review = AutomationReview {
                    target,
                    executable: display_text(&spec.resolved_executable),
                    cwd: display_text(&spec.verified_cwd),
                    argument_count: spec.args.len(),
                    fingerprint: format!("{fingerprint:x}"),
                };
                Ok((spec, review))
            }
            #[cfg(windows)]
            {
                let executable = std::path::Path::new(&spec.resolved_executable);
                if executable
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(validation::is_denied_windows_shell_stem)
                {
                    return Err(ServiceError::InvalidInput(
                        "Profiles cannot directly launch a shell.",
                    ));
                }
                let (exe_handle, _) =
                    win_trust::open_trusted_windows_regular_file(executable, true)
                        .ok_or(ServiceError::ExecutableNotFound)?;
                let exe_fp = read_handle_identity_fingerprint(&exe_handle)
                    .ok_or(ServiceError::ExecutableNotFound)?;
                let entrypoint_fp = match spec.resolved_entrypoint.as_deref() {
                    Some(script) => {
                        let (ep_handle, _) = win_trust::open_trusted_windows_regular_file(
                            std::path::Path::new(script),
                            true,
                        )
                        .ok_or(ServiceError::ExecutableNotFound)?;
                        Some(
                            read_handle_identity_fingerprint(&ep_handle)
                                .ok_or(ServiceError::ExecutableNotFound)?,
                        )
                    }
                    None => None,
                };
                let cwd_fp = read_handle_identity_fingerprint(&spec.cwd_handle)
                    .ok_or(ServiceError::CwdUnavailable)?;
                let target = format!(
                    "{} / {}",
                    display_text(&spec.project_name),
                    display_text(&spec.service_name)
                );
                let fingerprint = Sha256::digest(
                    serde_json::json!([
                        spec.approval_digest,
                        target,
                        cwd_fp,
                        exe_fp,
                        entrypoint_fp,
                    ])
                    .to_string(),
                );
                let display_exec = ResolvedExecutable {
                    program: spec.resolved_executable.clone(),
                    entrypoint_script: spec.resolved_entrypoint.clone(),
                }
                .display_string();
                let review = AutomationReview {
                    target,
                    executable: display_path_text(&display_exec),
                    cwd: display_path_text(&spec.verified_cwd),
                    argument_count: spec.args.len(),
                    fingerprint: format!("{fingerprint:x}"),
                };
                Ok((spec, review))
            }
        })
        .await
        .map_err(|_| ServiceError::Task)?
    }

    async fn ensure_name_available(
        &self,
        project_id: Uuid,
        name: &str,
        exclude_service_id: Option<&str>,
    ) -> Result<(), ServiceError> {
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM service_definitions WHERE project_id = ? AND name = ?",
        )
        .bind(project_id.to_string())
        .bind(name)
        .fetch_optional(self.pool)
        .await?;
        if let Some(id) = existing
            && exclude_service_id != Some(id.as_str())
        {
            return Err(ServiceError::NameConflict);
        }
        Ok(())
    }

    async fn fetch_stored_row(&self, service_id: &str) -> Result<StoredServiceRow, ServiceError> {
        sqlx::query_as(
            "SELECT
                s.id,
                s.project_id,
                p.canonical_path AS project_canonical_path,
                p.device AS project_device,
                p.inode AS project_inode,
                p.birth_time AS project_birth_time,
                p.root_identity AS project_root_identity,
                s.name,
                s.executable,
                s.args_json,
                s.relative_cwd,
                s.health_url,
                s.manifest_source,
                s.manifest_script_name,
                s.approved_script_sha256,
                s.approved_script_preview,
                s.approval_digest,
                s.approved_at,
                s.created_at,
                s.updated_at
             FROM service_definitions s
             INNER JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?",
        )
        .bind(service_id)
        .fetch_optional(self.pool)
        .await?
        .ok_or(ServiceError::NotFound)
    }

    async fn fetch_stored_row_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        service_id: &str,
    ) -> Result<StoredServiceRow, ServiceError> {
        sqlx::query_as(
            "SELECT
                s.id,
                s.project_id,
                p.canonical_path AS project_canonical_path,
                p.device AS project_device,
                p.inode AS project_inode,
                p.birth_time AS project_birth_time,
                p.root_identity AS project_root_identity,
                s.name,
                s.executable,
                s.args_json,
                s.relative_cwd,
                s.health_url,
                s.manifest_source,
                s.manifest_script_name,
                s.approved_script_sha256,
                s.approved_script_preview,
                s.approval_digest,
                s.approved_at,
                s.created_at,
                s.updated_at
             FROM service_definitions s
             INNER JOIN projects p ON p.id = s.project_id
             WHERE s.id = ?",
        )
        .bind(service_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(ServiceError::NotFound)
    }

    async fn fetch_one_evaluated_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        service_id: &str,
        env_preview: EnvPreviewDto,
        resolved_executable: String,
    ) -> Result<ServiceDefinitionDto, ServiceError> {
        let row = self.fetch_stored_row_tx(tx, service_id).await?;
        let args = parse_stored_args(&row.args_json)?;
        let manifest_source = parse_manifest_source(row.manifest_source.as_deref())?;
        let verified_cwd = join_verified_cwd(&row.project_canonical_path, &row.relative_cwd);
        Ok(ServiceDefinitionDto {
            id: row.id,
            project_id: row.project_id,
            project_name: project_display_name(&row.project_canonical_path),
            name: row.name,
            executable: row.executable,
            resolved_executable: Some(resolved_executable),
            args,
            relative_cwd: row.relative_cwd,
            verified_cwd,
            health_url: row.health_url,
            manifest_source,
            manifest_script_name: row.manifest_script_name,
            approved_script_preview: row.approved_script_preview,
            approval_status: ApprovalStatus::Approved,
            approved_at: row.approved_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
            script_drift: None,
            env_preview,
        })
    }
}

#[derive(Clone)]
struct ValidatedInput {
    project_id: Uuid,
    name: String,
    executable: String,
    args: Vec<String>,
    relative_cwd: String,
    health_url: Option<String>,
    manifest_binding: Option<(ManifestSource, String)>,
    tracking_change_note: Option<String>,
}

fn validate_create_input(input: ServiceDefinitionInput) -> Result<ValidatedInput, ServiceError> {
    let name = validate_name(&input.name)?;
    let executable = validate_executable_input(&input.executable)?;
    let args = validate_args(&input.args)?;
    let relative_cwd = validate_relative_cwd(&input.relative_cwd)?;
    let health_url = validate_health_url(input.health_url.as_deref())?;
    let manifest_binding = validate_manifest_binding(
        input.manifest_source,
        input.manifest_script_name.as_deref(),
        &executable,
        &args,
        &relative_cwd,
    )?;

    let tracking_change_note = if manifest_binding.is_none() {
        input.converted_from_script.as_deref().and_then(|script| {
            let trimmed = script.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(format!(
                    "Converted from package.json script \"{}\" to a manual command. Script drift tracking is disabled.",
                    bounded_display(trimmed, MAX_CONVERTED_SCRIPT_LABEL)
                ))
            }
        })
    } else {
        None
    };

    Ok(ValidatedInput {
        project_id: input.project_id,
        name,
        executable,
        args,
        relative_cwd,
        health_url,
        manifest_binding,
        tracking_change_note,
    })
}

struct SnapshotPreviousScript {
    sha256: Option<String>,
    preview: Option<String>,
}

async fn build_snapshot_async(
    project: StoredProject,
    service_id: Option<String>,
    validated: ValidatedInput,
    previous_script: SnapshotPreviousScript,
    tracking_change_note: Option<String>,
    exec_env: ExecutionEnv,
    probe: Probe,
) -> Result<ReviewedServiceSnapshot, ServiceError> {
    tauri::async_runtime::spawn_blocking(move || {
        build_snapshot_blocking(
            &project,
            service_id,
            &validated,
            previous_script,
            tracking_change_note,
            &exec_env,
            &probe,
        )
    })
    .await
    .map_err(|_| ServiceError::Task)?
}

fn build_snapshot_blocking(
    project: &StoredProject,
    service_id: Option<String>,
    validated: &ValidatedInput,
    previous_script: SnapshotPreviousScript,
    tracking_change_note: Option<String>,
    exec_env: &ExecutionEnv,
    probe: &Probe,
) -> Result<ReviewedServiceSnapshot, ServiceError> {
    let root_fd = project.verified_root_with_probe(probe)?;
    let verified_cwd =
        verify_cwd_beneath_root(&root_fd, project.canonical_path(), &validated.relative_cwd)?;
    let resolved = resolve_executable_spec(&validated.executable, exec_env.path_os.as_deref())?;

    let (
        manifest_source,
        manifest_script_name,
        script_has_pre_hook,
        script_has_post_hook,
        script_sha256,
        script_preview,
        script_full_display,
    ) = match &validated.manifest_binding {
        None => (None, None, false, false, None, None, None),
        Some((source, script_name)) => {
            let entry = read_script_entry(&root_fd, script_name)
                .map_err(ServiceError::ManifestScriptUnavailable)?
                .ok_or(ServiceError::ManifestScriptUnavailable(
                    ManifestReadStatus::Available,
                ))?;
            (
                Some(*source),
                Some(script_name.clone()),
                entry.has_pre_hook,
                entry.has_post_hook,
                Some(entry.sha256_hex),
                Some(entry.preview),
                Some(entry.escaped_full),
            )
        }
    };

    let approval_digest = compute_approval_digest(&ApprovalDigestInput {
        project_id: project.id(),
        project_device: project.device(),
        project_inode: project.inode(),
        project_birth_time: project.birth_time(),
        project_root_identity: project.root_identity(),
        executable: &validated.executable,
        resolved_executable: &resolved.program,
        resolved_entrypoint: resolved.entrypoint_script.as_deref(),
        args: &validated.args,
        relative_cwd: &validated.relative_cwd,
        verified_cwd: &verified_cwd,
        health_url: validated.health_url.as_deref(),
        manifest_source,
        manifest_script_name: manifest_script_name.as_deref(),
        script_sha256: script_sha256.as_deref(),
    });

    Ok(ReviewedServiceSnapshot {
        service_id,
        project_id: project.id().to_owned(),
        project_name: project_display_name(project.canonical_path()),
        name: validated.name.clone(),
        executable: validated.executable.clone(),
        resolved_executable: resolved.program,
        resolved_entrypoint: resolved.entrypoint_script,
        args: validated.args.clone(),
        relative_cwd: validated.relative_cwd.clone(),
        verified_cwd,
        health_url: validated.health_url.clone(),
        manifest_source,
        manifest_script_name,
        script_has_pre_hook,
        script_has_post_hook,
        script_sha256,
        script_preview,
        script_full_display,
        previous_script_sha256: previous_script.sha256,
        previous_script_preview: previous_script.preview,
        tracking_change_note,
        env_preview: exec_env.preview(),
        approval_digest,
    })
}

fn stored_row_inputs_valid(row: &StoredServiceRow, args: &[String]) -> bool {
    validate_executable_input(&row.executable).is_ok_and(|normalized| normalized == row.executable)
        && validate_args(args).is_ok()
        && validate_relative_cwd(&row.relative_cwd)
            .is_ok_and(|normalized| normalized == row.relative_cwd)
        && validate_health_url(row.health_url.as_deref()).is_ok()
}

fn evaluate_stored_row(
    row: StoredServiceRow,
    exec_env: &ExecutionEnv,
    env_preview: &EnvPreviewDto,
    probe: &Probe,
) -> Result<ServiceDefinitionDto, ServiceError> {
    let args = parse_stored_args(&row.args_json)?;
    let manifest_source = parse_manifest_source(row.manifest_source.as_deref())?;
    let inputs_valid = stored_row_inputs_valid(&row, &args);
    let verified_cwd = if row.relative_cwd.is_empty() || !inputs_valid {
        row.project_canonical_path.clone()
    } else {
        join_verified_cwd(&row.project_canonical_path, &row.relative_cwd)
    };

    let project = StoredProject::from_parts(
        row.project_id.clone(),
        row.project_canonical_path.clone(),
        row.project_device.clone(),
        row.project_inode.clone(),
        row.project_birth_time.clone(),
        row.project_root_identity.clone(),
    );

    let mut resolved_executable = None;
    let mut script_drift = None;

    let approval_status = match project.verified_root_with_probe(probe) {
        Err(ProjectError::Root(
            RootState::Missing | RootState::Changed | RootState::Denied | RootState::Unavailable,
        ))
        | Err(_) => ApprovalStatus::ProjectUnavailable,
        Ok(root_fd) => {
            if !inputs_valid {
                ApprovalStatus::NeedsReview
            } else if verify_cwd_beneath_root(
                &root_fd,
                &row.project_canonical_path,
                &row.relative_cwd,
            )
            .is_err()
            {
                ApprovalStatus::CwdUnavailable
            } else {
                match resolve_executable_spec(&row.executable, exec_env.path_os.as_deref()) {
                    Err(_) => ApprovalStatus::ExecutableUnavailable,
                    Ok(resolved) => {
                        resolved_executable = Some(resolved.display_string());
                        match (
                            manifest_source,
                            row.manifest_script_name.as_deref(),
                            row.approved_script_sha256.as_deref(),
                        ) {
                            (Some(source), Some(script_name), Some(approved_sha)) => {
                                if validate_manifest_binding(
                                    Some(source),
                                    Some(script_name),
                                    &row.executable,
                                    &args,
                                    &row.relative_cwd,
                                )
                                .is_err()
                                {
                                    ApprovalStatus::NeedsReview
                                } else {
                                    match read_script_entry(&root_fd, script_name) {
                                        Err(_) => ApprovalStatus::ScriptUnreadable,
                                        Ok(None) => ApprovalStatus::ScriptRemoved,
                                        Ok(Some(current)) => {
                                            if current.sha256_hex != approved_sha {
                                                let approved_preview = row
                                                    .approved_script_preview
                                                    .clone()
                                                    .unwrap_or_default();
                                                let preview_identical =
                                                    approved_preview == current.preview;
                                                script_drift = Some(ScriptDriftDto {
                                                    approved_script: approved_preview,
                                                    current_script: current.preview,
                                                    preview_identical,
                                                });
                                                ApprovalStatus::ScriptChanged
                                            } else {
                                                let digest =
                                                    compute_approval_digest(&ApprovalDigestInput {
                                                        project_id: &row.project_id,
                                                        project_device: &row.project_device,
                                                        project_inode: &row.project_inode,
                                                        project_birth_time: row
                                                            .project_birth_time
                                                            .as_deref(),
                                                        project_root_identity: row
                                                            .project_root_identity
                                                            .as_deref(),
                                                        executable: &row.executable,
                                                        resolved_executable: &resolved.program,
                                                        resolved_entrypoint: resolved
                                                            .entrypoint_script
                                                            .as_deref(),
                                                        args: &args,
                                                        relative_cwd: &row.relative_cwd,
                                                        verified_cwd: &verified_cwd,
                                                        health_url: row.health_url.as_deref(),
                                                        manifest_source: Some(source),
                                                        manifest_script_name: Some(script_name),
                                                        script_sha256: Some(&current.sha256_hex),
                                                    });
                                                if digest == row.approval_digest {
                                                    ApprovalStatus::Approved
                                                } else {
                                                    ApprovalStatus::NeedsReview
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            (None, None, None) => {
                                let digest = compute_approval_digest(&ApprovalDigestInput {
                                    project_id: &row.project_id,
                                    project_device: &row.project_device,
                                    project_inode: &row.project_inode,
                                    project_birth_time: row.project_birth_time.as_deref(),
                                    project_root_identity: row.project_root_identity.as_deref(),
                                    executable: &row.executable,
                                    resolved_executable: &resolved.program,
                                    resolved_entrypoint: resolved.entrypoint_script.as_deref(),
                                    args: &args,
                                    relative_cwd: &row.relative_cwd,
                                    verified_cwd: &verified_cwd,
                                    health_url: row.health_url.as_deref(),
                                    manifest_source: None,
                                    manifest_script_name: None,
                                    script_sha256: None,
                                });
                                if digest == row.approval_digest {
                                    ApprovalStatus::Approved
                                } else {
                                    ApprovalStatus::NeedsReview
                                }
                            }
                            _ => ApprovalStatus::NeedsReview,
                        }
                    }
                }
            }
        }
    };

    Ok(ServiceDefinitionDto {
        id: row.id,
        project_id: row.project_id,
        project_name: project_display_name(&row.project_canonical_path),
        name: row.name,
        executable: row.executable,
        resolved_executable,
        args,
        relative_cwd: row.relative_cwd,
        verified_cwd,
        health_url: row.health_url,
        manifest_source,
        manifest_script_name: row.manifest_script_name,
        approved_script_preview: row.approved_script_preview,
        approval_status,
        approved_at: row.approved_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
        script_drift,
        env_preview: env_preview.clone(),
    })
}

fn prepare_launch_blocking(
    row: StoredServiceRow,
    exec_env: &ExecutionEnv,
    probe: &Probe,
) -> Result<LaunchSpec, ServiceError> {
    let args = parse_stored_args(&row.args_json)?;
    let manifest_source = parse_manifest_source(row.manifest_source.as_deref())?;
    if !stored_row_inputs_valid(&row, &args) {
        return Err(ServiceError::NotApproved);
    }
    #[cfg(target_os = "linux")]
    let verified_cwd = join_verified_cwd(&row.project_canonical_path, &row.relative_cwd);

    let project = StoredProject::from_parts(
        row.project_id.clone(),
        row.project_canonical_path.clone(),
        row.project_device.clone(),
        row.project_inode.clone(),
        row.project_birth_time.clone(),
        row.project_root_identity.clone(),
    );

    let root_fd = project.verified_root_with_probe(probe)?;
    #[cfg(target_os = "linux")]
    let cwd_fd = if row.relative_cwd.is_empty() {
        root_fd
            .try_clone()
            .map_err(|_| ServiceError::CwdUnavailable)?
    } else {
        openat2(
            &root_fd,
            &row.relative_cwd,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH
                | ResolveFlags::NO_SYMLINKS
                | ResolveFlags::NO_MAGICLINKS
                | ResolveFlags::NO_XDEV,
        )
        .map_err(|error| match error {
            rustix::io::Errno::ACCESS | rustix::io::Errno::PERM => {
                ServiceError::CwdPermissionDenied
            }
            _ => ServiceError::CwdUnavailable,
        })?
    };
    #[cfg(windows)]
    let (cwd_handle, verified_cwd) = verify_and_open_subdir_beneath_root(
        &root_fd,
        &row.project_canonical_path,
        &row.relative_cwd,
    )
    .map_err(|error| match error {
        SubdirOpenError::PermissionDenied => ServiceError::CwdPermissionDenied,
        SubdirOpenError::Unavailable => ServiceError::CwdUnavailable,
    })?;

    let resolved = resolve_executable_spec(&row.executable, exec_env.path_os.as_deref())?;

    let script_sha256 = match (
        manifest_source,
        row.manifest_script_name.as_deref(),
        row.approved_script_sha256.as_deref(),
    ) {
        (Some(source), Some(script_name), Some(approved_sha)) => {
            if validate_manifest_binding(
                Some(source),
                Some(script_name),
                &row.executable,
                &args,
                &row.relative_cwd,
            )
            .is_err()
            {
                return Err(ServiceError::NotApproved);
            }
            let Ok(Some(current)) = read_script_entry(&root_fd, script_name) else {
                return Err(ServiceError::NotApproved);
            };
            if current.sha256_hex != approved_sha {
                return Err(ServiceError::NotApproved);
            }
            Some(current.sha256_hex)
        }
        (None, None, None) => None,
        _ => return Err(ServiceError::NotApproved),
    };

    let digest = compute_approval_digest(&ApprovalDigestInput {
        project_id: &row.project_id,
        project_device: &row.project_device,
        project_inode: &row.project_inode,
        project_birth_time: row.project_birth_time.as_deref(),
        project_root_identity: row.project_root_identity.as_deref(),
        executable: &row.executable,
        resolved_executable: &resolved.program,
        resolved_entrypoint: resolved.entrypoint_script.as_deref(),
        args: &args,
        relative_cwd: &row.relative_cwd,
        verified_cwd: &verified_cwd,
        health_url: row.health_url.as_deref(),
        manifest_source,
        manifest_script_name: row.manifest_script_name.as_deref(),
        script_sha256: script_sha256.as_deref(),
    });
    if digest != row.approval_digest {
        return Err(ServiceError::NotApproved);
    }

    Ok(LaunchSpec {
        service_id: row.id,
        project_id: row.project_id,
        service_name: row.name,
        project_name: project_display_name(&row.project_canonical_path),
        resolved_executable: resolved.program,
        resolved_entrypoint: resolved.entrypoint_script,
        args,
        #[cfg(target_os = "linux")]
        cwd_fd,
        #[cfg(windows)]
        cwd_handle,
        verified_cwd,
        approval_digest: digest,
        env_pairs: exec_env.filtered_env_pairs(),
        health_url: row.health_url,
    })
}

fn parse_stored_args(args_json: &str) -> Result<Vec<String>, ServiceError> {
    serde_json::from_str(args_json)
        .map_err(|_| ServiceError::InvalidInput("Stored service arguments are invalid."))
}

fn parse_manifest_source(raw: Option<&str>) -> Result<Option<ManifestSource>, ServiceError> {
    match raw {
        None => Ok(None),
        Some("package.json") => Ok(Some(ManifestSource::PackageJson)),
        Some(_) => Err(ServiceError::InvalidInput(
            "Stored manifest source is invalid.",
        )),
    }
}

pub(super) fn project_display_name(canonical_path: &str) -> String {
    std::path::Path::new(canonical_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(canonical_path)
        .to_owned()
}

fn map_write_error(error: sqlx::Error) -> ServiceError {
    if let sqlx::Error::Database(ref db_error) = error
        && db_error.is_unique_violation()
    {
        return ServiceError::NameConflict;
    }
    ServiceError::Database(error)
}
