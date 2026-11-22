mod root;

use std::{
    os::fd::OwnedFd,
    path::{Path, PathBuf},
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
    manifests: Option<Vec<Manifest>>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("project was not found")]
    NotFound,
    #[error("selected folder path is unsupported")]
    UnsupportedPath,
    #[error("project directory is {0:?}")]
    Root(RootState),
    #[error("directory could not be verified")]
    Filesystem,
    #[error("directory task did not complete")]
    Task,
    #[error("project database operation failed")]
    Database(#[from] sqlx::Error),
}

#[derive(sqlx::FromRow)]
struct StoredProject {
    id: String,
    canonical_path: String,
    created_at: String,
    device: String,
    inode: String,
    birth_time: Option<String>,
}

impl StoredProject {
    fn inspect(self) -> Result<Project, ProjectError> {
        let (state, manifests) = match VerifiedRoot::open(&self.canonical_path) {
            Ok(root) if self.matches(&root.identity) => (RootState::Available, root.manifests()),
            Ok(_) => (RootState::Changed, None),
            Err(ProjectError::Root(state)) => (state, None),
            Err(error) => return Err(error),
        };
        Ok(self.project(state, manifests))
    }

    fn matches(&self, identity: &RootIdentity) -> bool {
        self.device == identity.device
            && self.inode == identity.inode
            && self.birth_time == identity.birth_time
    }

    fn project(self, root_state: RootState, manifests: Option<Vec<Manifest>>) -> Project {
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
            manifests,
        }
    }
}

pub struct ProjectRepository<'a> {
    pool: &'a SqlitePool,
}

impl<'a> ProjectRepository<'a> {
    pub(super) fn new(pool: &'a SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn register(&self, path: PathBuf) -> Result<(bool, Project), ProjectError> {
        let (path, root, manifests) = tauri::async_runtime::spawn_blocking(move || {
            let path = selected_path(&path)?;
            let root = VerifiedRoot::open(&path)?;
            let manifests = root.manifests();
            Ok::<_, ProjectError>((path, root, manifests))
        })
        .await
        .map_err(|_| ProjectError::Task)??;

        let mut transaction = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO projects (id, canonical_path, device, inode, birth_time, created_at)
             VALUES (?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(canonical_path) DO NOTHING",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&path)
        .bind(&root.identity.device)
        .bind(&root.identity.inode)
        .bind(&root.identity.birth_time)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            == 1;

        let row: StoredProject = sqlx::query_as("SELECT * FROM projects WHERE canonical_path = ?")
            .bind(&path)
            .fetch_one(&mut *transaction)
            .await?;
        if !row.matches(&root.identity) {
            return Err(ProjectError::Root(RootState::Changed));
        }
        transaction.commit().await?;
        Ok((inserted, row.project(RootState::Available, manifests)))
    }

    pub async fn list(&self) -> Result<Vec<Project>, ProjectError> {
        let rows: Vec<StoredProject> =
            sqlx::query_as("SELECT * FROM projects ORDER BY created_at, id")
                .fetch_all(self.pool)
                .await?;
        tauri::async_runtime::spawn_blocking(move || {
            rows.into_iter().map(StoredProject::inspect).collect()
        })
        .await
        .map_err(|_| ProjectError::Task)?
    }

    pub async fn registered_path(&self, id: Uuid) -> Result<String, ProjectError> {
        sqlx::query_scalar("SELECT canonical_path FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool)
            .await?
            .ok_or(ProjectError::NotFound)
    }

    pub(crate) async fn open_registered_root(&self, id: Uuid) -> Result<OwnedFd, ProjectError> {
        let row: StoredProject = sqlx::query_as("SELECT * FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool)
            .await?
            .ok_or(ProjectError::NotFound)?;
        tauri::async_runtime::spawn_blocking(move || {
            let root = VerifiedRoot::open(&row.canonical_path)?;
            if !row.matches(&root.identity) {
                return Err(ProjectError::Root(RootState::Changed));
            }
            Ok(root.into_fd())
        })
        .await
        .map_err(|_| ProjectError::Task)?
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
}

#[cfg(test)]
mod tests;
