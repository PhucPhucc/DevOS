mod storage_path;

#[cfg(test)]
mod tests;

use std::{path::Path, time::Duration};

use super::{projects::ProjectRepository, services::ServiceRepository};
use serde::{Deserialize, Serialize};
use sqlx::{
    SqlitePool,
    migrate::{MigrateError, Migrator},
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};

const MOTION_PREFERENCE_KEY: &str = "motionPreference";
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);
static MIGRATIONS: Migrator = sqlx::migrate!();

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MotionPreference {
    #[default]
    System,
    Reduced,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub motion_preference: MotionPreference,
    pub updated_at: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("could not resolve the app-local data directory")]
    ResolvePath(#[source] tauri::Error),
    #[error("could not prepare the settings database path")]
    StoragePath(#[from] std::io::Error),
    #[error("the filesystem task did not complete")]
    FilesystemTask(#[source] tauri::Error),
    #[error("the settings database operation failed")]
    Database(#[from] sqlx::Error),
    #[error("the settings schema migration failed")]
    Migration(#[from] MigrateError),
    #[error("invalid settings value")]
    InvalidValue(#[from] serde_json::Error),
}

pub struct SettingsRepository {
    pool: SqlitePool,
}

impl SettingsRepository {
    #[cfg(test)]
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn projects(&self) -> ProjectRepository<'_> {
        ProjectRepository::new(&self.pool)
    }

    pub fn services(&self) -> ServiceRepository<'_> {
        ServiceRepository::new(&self.pool)
    }

    pub async fn open(app_data_dir: &Path) -> Result<Self, SettingsError> {
        Self::open_with_migrator(app_data_dir, &MIGRATIONS).await
    }

    async fn open_with_migrator(
        app_data_dir: &Path,
        migrator: &Migrator,
    ) -> Result<Self, SettingsError> {
        let app_data_dir = app_data_dir.to_owned();
        let database = tauri::async_runtime::spawn_blocking(move || {
            storage_path::prepare_database(&app_data_dir)
        })
        .await
        .map_err(SettingsError::FilesystemTask)??;

        let options = SqliteConnectOptions::new()
            .filename(database)
            .create_if_missing(false)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await?;

        if let Err(error) = migrator.run(&pool).await {
            pool.close().await;
            return Err(error.into());
        }

        Ok(Self { pool })
    }

    pub async fn get(&self) -> Result<Settings, SettingsError> {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT value_json, updated_at FROM settings WHERE key = ?")
                .bind(MOTION_PREFERENCE_KEY)
                .fetch_optional(&self.pool)
                .await?;

        match row {
            Some((value, updated_at)) => Ok(Settings {
                motion_preference: serde_json::from_str(&value)?,
                updated_at: Some(updated_at),
            }),
            None => Ok(Settings::default()),
        }
    }

    pub async fn set_motion_preference(
        &self,
        motion_preference: MotionPreference,
    ) -> Result<Settings, SettingsError> {
        let value = serde_json::to_string(&motion_preference)?;
        let mut transaction = self.pool.begin().await?;
        let updated_at: String = sqlx::query_scalar(
            "INSERT INTO settings (key, value_json, updated_at)
             VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at
             RETURNING updated_at",
        )
        .bind(MOTION_PREFERENCE_KEY)
        .bind(value)
        .fetch_one(&mut *transaction)
        .await?;
        transaction.commit().await?;

        Ok(Settings {
            motion_preference,
            updated_at: Some(updated_at),
        })
    }
}
