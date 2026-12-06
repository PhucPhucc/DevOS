#[cfg(target_os = "linux")]
mod root;
#[cfg(windows)]
#[path = "root_windows.rs"]
mod root;

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(crate) type VerifiedDirHandle = std::os::fd::OwnedFd;
#[cfg(windows)]
pub(crate) type VerifiedDirHandle = std::os::windows::io::OwnedHandle;

pub(crate) use root::Probe;
#[cfg(target_os = "linux")]
pub(crate) use root::linux_btrfs_fsid;
#[cfg(target_os = "linux")]
use root::parse_btrfs_v1;
#[cfg(windows)]
use root::parse_windows_fs_v1;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use root::{DirStat, FilesystemProbe, RootProbe, linux_stat_dir};
#[cfg(windows)]
pub(crate) use root::{
    ManifestFileError, SubdirOpenError, open_regular_file_for_read_beneath_root,
    probe_regular_file_beneath_root, read_handle_identity_fingerprint,
    verify_and_open_subdir_beneath_root, verify_local_drive,
};
use root::{RootIdentity, VerifiedRoot, selected_path};
use serde::Serialize;
use sqlx::SqlitePool;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RootState {
    Available,
    Missing,
    Changed,
    Denied,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Manifest {
    #[serde(rename = "Cargo.toml")]
    Cargo,
    #[serde(rename = "package.json")]
    Package,
    #[serde(rename = "pyproject.toml")]
    Pyproject,
    #[serde(rename = "go.mod")]
    Go,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    id: String,
    canonical_path: String,
    name: String,
    created_at: String,
    root_state: RootState,
    can_reverify: bool,
    manifests: Option<Vec<Manifest>>,
}

impl Project {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn canonical_path(&self) -> &str {
        &self.canonical_path
    }

    pub fn root_state(&self) -> RootState {
        self.root_state
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReverifySnapshot {
    pub id: String,
    pub canonical_path: String,
    pub device: String,
    pub inode: String,
    pub birth_time: Option<String>,
    pub observed_device: String,
    pub observed_root_identity: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("project was not found")]
    NotFound,
    #[error("selected folder path is unsupported")]
    UnsupportedPath,
    #[error("project directory is {0:?}")]
    Root(RootState),
    #[error("project is not eligible for legacy Btrfs reverification")]
    ReverifyIneligible,
    #[error("selected folder does not match registered project path")]
    ReverifyWrongFolder { expected_path: String },
    #[error("project record changed during reverification")]
    ReverifyConflict,
    #[error("project services changed during removal")]
    RemoveConflict,
    #[error("directory could not be verified")]
    Filesystem,
    #[error("directory task did not complete")]
    Task,
    #[error("project database operation failed")]
    Database(#[from] sqlx::Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IdentityMatch {
    Match,
    Changed,
    Unavailable,
}

#[derive(sqlx::FromRow)]
pub(crate) struct StoredProject {
    id: String,
    canonical_path: String,
    created_at: String,
    device: String,
    inode: String,
    birth_time: Option<String>,
    root_identity: Option<String>,
}

#[cfg_attr(windows, allow(dead_code))]
impl StoredProject {
    pub(crate) fn from_parts(
        id: String,
        canonical_path: String,
        device: String,
        inode: String,
        birth_time: Option<String>,
        root_identity: Option<String>,
    ) -> Self {
        Self {
            id,
            canonical_path,
            created_at: String::new(),
            device,
            inode,
            birth_time,
            root_identity,
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn path(&self) -> &Path {
        Path::new(&self.canonical_path)
    }

    pub(crate) fn canonical_path(&self) -> &str {
        &self.canonical_path
    }

    pub(crate) fn device(&self) -> &str {
        &self.device
    }

    pub(crate) fn inode(&self) -> &str {
        &self.inode
    }

    pub(crate) fn birth_time(&self) -> Option<&str> {
        self.birth_time.as_deref()
    }

    pub(crate) fn root_identity(&self) -> Option<&str> {
        self.root_identity.as_deref()
    }

    fn inspect_with_probe(self, probe: &Probe) -> Result<Project, ProjectError> {
        let (state, manifests, can_reverify) =
            match VerifiedRoot::open_with_probe(&self.canonical_path, probe) {
                Ok(root) => match self.match_identity(&root.identity) {
                    IdentityMatch::Match => (RootState::Available, root.manifests(), false),
                    IdentityMatch::Changed => (
                        RootState::Changed,
                        None,
                        self.is_eligible_for_reverify(&root.identity),
                    ),
                    IdentityMatch::Unavailable => (RootState::Unavailable, None, false),
                },
                Err(ProjectError::Root(state)) => (state, None, false),
                Err(error) => return Err(error),
            };
        Ok(self.project(state, manifests, can_reverify))
    }

    #[cfg(target_os = "linux")]
    fn is_eligible_for_reverify(&self, identity: &RootIdentity) -> bool {
        self.root_identity.is_none()
            && identity.root_identity.starts_with("btrfs:v1:")
            && parse_btrfs_v1(&identity.root_identity).is_some()
            && self.inode == identity.inode
            && self.birth_time == identity.birth_time
            && self.device != identity.device
    }

    #[cfg(windows)]
    fn is_eligible_for_reverify(&self, _identity: &RootIdentity) -> bool {
        false
    }

    fn match_identity(&self, identity: &RootIdentity) -> IdentityMatch {
        match self.root_identity.as_deref() {
            None => {
                if self.device == identity.device
                    && self.inode == identity.inode
                    && self.birth_time == identity.birth_time
                {
                    IdentityMatch::Match
                } else {
                    IdentityMatch::Changed
                }
            }
            #[cfg(target_os = "linux")]
            Some(stored) if stored.starts_with("btrfs:v1:") => {
                let Some(stored_parsed) = parse_btrfs_v1(stored) else {
                    return IdentityMatch::Unavailable;
                };
                if !identity.root_identity.starts_with("btrfs:v1:") {
                    return IdentityMatch::Changed;
                }
                let Some(fresh_parsed) = parse_btrfs_v1(&identity.root_identity) else {
                    return IdentityMatch::Unavailable;
                };
                if stored_parsed == fresh_parsed {
                    IdentityMatch::Match
                } else {
                    IdentityMatch::Changed
                }
            }
            #[cfg(target_os = "linux")]
            Some(stored) if stored.starts_with("posix:v1:") => {
                if stored == identity.root_identity
                    && self.device == identity.device
                    && self.inode == identity.inode
                    && self.birth_time == identity.birth_time
                {
                    IdentityMatch::Match
                } else {
                    IdentityMatch::Changed
                }
            }
            #[cfg(windows)]
            Some(stored) if stored.starts_with("ntfs:v1:") || stored.starts_with("refs:v1:") => {
                let Some(stored_parsed) = parse_windows_fs_v1(stored) else {
                    return IdentityMatch::Unavailable;
                };
                if !(identity.root_identity.starts_with("ntfs:v1:")
                    || identity.root_identity.starts_with("refs:v1:"))
                {
                    return IdentityMatch::Changed;
                }
                let Some(fresh_parsed) = parse_windows_fs_v1(&identity.root_identity) else {
                    return IdentityMatch::Unavailable;
                };
                if stored_parsed == fresh_parsed {
                    IdentityMatch::Match
                } else {
                    IdentityMatch::Changed
                }
            }
            Some(_) => IdentityMatch::Unavailable,
        }
    }

    pub(crate) fn verified_root(&self) -> Result<VerifiedDirHandle, ProjectError> {
        self.verified_root_with_probe(&Probe::default())
    }

    pub(crate) fn verified_root_with_probe(
        &self,
        probe: &Probe,
    ) -> Result<VerifiedDirHandle, ProjectError> {
        let root = VerifiedRoot::open_with_probe(&self.canonical_path, probe)?;
        match self.match_identity(&root.identity) {
            #[cfg(target_os = "linux")]
            IdentityMatch::Match => Ok(root.into_fd()),
            #[cfg(windows)]
            IdentityMatch::Match => Ok(root.into_handle()),
            IdentityMatch::Changed => Err(ProjectError::Root(RootState::Changed)),
            IdentityMatch::Unavailable => Err(ProjectError::Root(RootState::Unavailable)),
        }
    }

    fn project(
        self,
        root_state: RootState,
        manifests: Option<Vec<Manifest>>,
        can_reverify: bool,
    ) -> Project {
        let name = Path::new(&self.canonical_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&self.canonical_path)
            .to_owned();
        Project {
            id: self.id,
            canonical_path: self.canonical_path,
            name,
            created_at: self.created_at,
            root_state,
            can_reverify,
            manifests,
        }
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct ProjectEditorTarget {
    #[sqlx(flatten)]
    project: StoredProject,
    #[sqlx(rename = "editor_app_id")]
    pub(crate) app_id: Option<String>,
}

impl ProjectEditorTarget {
    pub(crate) fn verify_root(&self) -> Result<(&Path, VerifiedDirHandle), ProjectError> {
        Ok((
            Path::new(&self.project.canonical_path),
            self.project.verified_root()?,
        ))
    }
}

pub struct ProjectRepository<'a> {
    pool: &'a SqlitePool,
    probe: Probe,
}

impl<'a> ProjectRepository<'a> {
    pub(super) fn new(pool: &'a SqlitePool) -> Self {
        Self {
            pool,
            probe: Probe::default(),
        }
    }

    pub(crate) fn with_probe(pool: &'a SqlitePool, probe: Probe) -> Self {
        Self { pool, probe }
    }

    pub async fn register(&self, path: PathBuf) -> Result<(bool, Project), ProjectError> {
        let probe = self.probe.clone();
        let (path, root, manifests) = tauri::async_runtime::spawn_blocking(move || {
            let path = selected_path(&path)?;
            let root = VerifiedRoot::open_with_probe(&path, &probe)?;
            let manifests = root.manifests();
            Ok::<_, ProjectError>((path, root, manifests))
        })
        .await
        .map_err(|_| ProjectError::Task)??;

        let mut transaction = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO projects (id, canonical_path, device, inode, birth_time, root_identity, created_at)
             VALUES (?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(canonical_path) DO NOTHING",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&path)
        .bind(&root.identity.device)
        .bind(&root.identity.inode)
        .bind(&root.identity.birth_time)
        .bind(&root.identity.root_identity)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            == 1;

        let row: StoredProject = sqlx::query_as("SELECT * FROM projects WHERE canonical_path = ?")
            .bind(&path)
            .fetch_one(&mut *transaction)
            .await?;
        match row.match_identity(&root.identity) {
            IdentityMatch::Match => {}
            IdentityMatch::Changed => return Err(ProjectError::Root(RootState::Changed)),
            IdentityMatch::Unavailable => return Err(ProjectError::Root(RootState::Unavailable)),
        }
        transaction.commit().await?;
        Ok((
            inserted,
            row.project(RootState::Available, manifests, false),
        ))
    }

    pub(crate) async fn prepare_reverify(
        &self,
        id: Uuid,
    ) -> Result<ReverifySnapshot, ProjectError> {
        let stored = self.stored_project(id).await?;
        if stored.root_identity.is_some() {
            return Err(ProjectError::ReverifyIneligible);
        }
        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let root = VerifiedRoot::open_with_probe(&stored.canonical_path, &probe)?;
            if root.identity.inode != stored.inode || root.identity.birth_time != stored.birth_time
            {
                return Err(ProjectError::Root(RootState::Changed));
            }
            if !stored.is_eligible_for_reverify(&root.identity) {
                return Err(ProjectError::ReverifyIneligible);
            }
            Ok(ReverifySnapshot {
                id: stored.id,
                canonical_path: stored.canonical_path,
                device: stored.device,
                inode: stored.inode,
                birth_time: stored.birth_time,
                observed_device: root.identity.device,
                observed_root_identity: root.identity.root_identity,
            })
        })
        .await
        .map_err(|_| ProjectError::Task)?
    }

    pub(crate) async fn commit_reverify(
        &self,
        snapshot: ReverifySnapshot,
        chosen_path: PathBuf,
    ) -> Result<Project, ProjectError> {
        let probe = self.probe.clone();
        let expected_path = snapshot.canonical_path.clone();
        let expected_device = snapshot.device.clone();
        let expected_inode = snapshot.inode.clone();
        let expected_birth_time = snapshot.birth_time.clone();
        let expected_id = snapshot.id.clone();
        let expected_observed_device = snapshot.observed_device.clone();
        let expected_observed_root_identity = snapshot.observed_root_identity.clone();

        let (fresh_device, fresh_root_identity, manifests) =
            tauri::async_runtime::spawn_blocking(move || {
                let chosen = selected_path(&chosen_path)?;
                if chosen != expected_path {
                    return Err(ProjectError::ReverifyWrongFolder { expected_path });
                }
                let root = VerifiedRoot::open_with_probe(&expected_path, &probe)?;
                if root.identity.inode != expected_inode
                    || root.identity.birth_time != expected_birth_time
                {
                    return Err(ProjectError::Root(RootState::Changed));
                }
                let stored = StoredProject::from_parts(
                    expected_id,
                    expected_path,
                    expected_device,
                    expected_inode,
                    expected_birth_time,
                    None,
                );
                if !stored.is_eligible_for_reverify(&root.identity) {
                    return Err(ProjectError::ReverifyIneligible);
                }
                if root.identity.root_identity != expected_observed_root_identity
                    || root.identity.device != expected_observed_device
                {
                    return Err(ProjectError::Root(RootState::Changed));
                }
                let manifests = root.manifests();
                Ok::<_, ProjectError>((
                    root.identity.device,
                    root.identity.root_identity,
                    manifests,
                ))
            })
            .await
            .map_err(|_| ProjectError::Task)??;

        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE projects
             SET device = ?, root_identity = ?
             WHERE id = ?
               AND canonical_path = ?
               AND device = ?
               AND inode = ?
               AND birth_time IS ?
               AND root_identity IS NULL",
        )
        .bind(&fresh_device)
        .bind(&fresh_root_identity)
        .bind(&snapshot.id)
        .bind(&snapshot.canonical_path)
        .bind(&snapshot.device)
        .bind(&snapshot.inode)
        .bind(&snapshot.birth_time)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
                .bind(&snapshot.id)
                .fetch_one(&mut *transaction)
                .await?;
            transaction.rollback().await?;
            return Err(if exists == 0 {
                ProjectError::NotFound
            } else {
                ProjectError::ReverifyConflict
            });
        }
        let updated: StoredProject = sqlx::query_as("SELECT * FROM projects WHERE id = ?")
            .bind(&snapshot.id)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(ProjectError::NotFound)?;
        transaction.commit().await?;
        Ok(updated.project(RootState::Available, manifests, false))
    }

    #[cfg(test)]
    pub async fn reverify(&self, id: Uuid, chosen_path: PathBuf) -> Result<Project, ProjectError> {
        let snapshot = self.prepare_reverify(id).await?;
        self.commit_reverify(snapshot, chosen_path).await
    }

    pub async fn list(&self) -> Result<Vec<Project>, ProjectError> {
        let rows: Vec<StoredProject> =
            sqlx::query_as("SELECT * FROM projects ORDER BY created_at, id")
                .fetch_all(self.pool)
                .await?;
        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || {
            rows.into_iter()
                .map(|row| row.inspect_with_probe(&probe))
                .collect()
        })
        .await
        .map_err(|_| ProjectError::Task)?
    }

    pub(crate) async fn attribution_projects(
        &self,
        limit: i64,
    ) -> Result<Vec<StoredProject>, ProjectError> {
        Ok(sqlx::query_as("SELECT * FROM projects ORDER BY id LIMIT ?")
            .bind(limit)
            .fetch_all(self.pool)
            .await?)
    }

    pub async fn registered_path(&self, id: Uuid) -> Result<String, ProjectError> {
        sqlx::query_scalar("SELECT canonical_path FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool)
            .await?
            .ok_or(ProjectError::NotFound)
    }

    pub(crate) async fn open_registered_root(
        &self,
        id: Uuid,
    ) -> Result<VerifiedDirHandle, ProjectError> {
        let row = self.stored_project(id).await?;
        let probe = self.probe.clone();
        tauri::async_runtime::spawn_blocking(move || row.verified_root_with_probe(&probe))
            .await
            .map_err(|_| ProjectError::Task)?
    }

    pub(crate) async fn stored_project(&self, id: Uuid) -> Result<StoredProject, ProjectError> {
        sqlx::query_as("SELECT * FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool)
            .await?
            .ok_or(ProjectError::NotFound)
    }

    pub(crate) async fn service_count(&self, id: Uuid) -> Result<i64, ProjectError> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM service_definitions WHERE project_id = ?")
                .bind(id.to_string())
                .fetch_one(self.pool)
                .await?,
        )
    }

    pub(crate) async fn editor_target(
        &self,
        id: Uuid,
    ) -> Result<ProjectEditorTarget, ProjectError> {
        sqlx::query_as("SELECT * FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool)
            .await?
            .ok_or(ProjectError::NotFound)
    }

    pub(crate) async fn save_editor_app(&self, id: Uuid, app_id: &str) -> Result<(), ProjectError> {
        let result = sqlx::query("UPDATE projects SET editor_app_id = ? WHERE id = ?")
            .bind(app_id)
            .bind(id.to_string())
            .execute(self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(ProjectError::NotFound);
        }
        Ok(())
    }

    pub async fn remove(&self, id: Uuid) -> Result<(), ProjectError> {
        let result = sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(id.to_string())
            .execute(self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(ProjectError::NotFound);
        }
        Ok(())
    }

    pub(crate) async fn remove_checked(
        &self,
        id: Uuid,
        expected_service_count: i64,
    ) -> Result<(), ProjectError> {
        let mut transaction = self.pool.begin().await?;
        let current_services: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM service_definitions WHERE project_id = ?")
                .bind(id.to_string())
                .fetch_one(&mut *transaction)
                .await?;
        if current_services != expected_service_count {
            transaction.rollback().await?;
            return Err(ProjectError::RemoveConflict);
        }
        let active_runs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
             FROM service_runs r
             INNER JOIN service_definitions s ON s.id = r.service_id
             WHERE s.project_id = ?
               AND r.state IN ('starting', 'running', 'stopping')",
        )
        .bind(id.to_string())
        .fetch_one(&mut *transaction)
        .await?;
        if active_runs > 0 {
            transaction.rollback().await?;
            return Err(ProjectError::RemoveConflict);
        }
        let result = sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *transaction)
            .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Err(ProjectError::NotFound);
        }
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
#[cfg(all(test, windows))]
mod tests_windows;
