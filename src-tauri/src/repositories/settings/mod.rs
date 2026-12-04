pub mod storage_path;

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
const DOCKER_ENABLED_KEY: &str = "dockerEnabled";
const MONITORING_MODE_KEY: &str = "monitoringMode";
const MONITORING_INTERVAL_KEY: &str = "monitoringIntervalMs";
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

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MonitoringMode {
    #[default]
    Adaptive,
    Continuous,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct MonitoringInterval(u16);

impl Default for MonitoringInterval {
    fn default() -> Self {
        Self(2_000)
    }
}

impl TryFrom<u16> for MonitoringInterval {
    type Error = &'static str;

    fn try_from(ms: u16) -> Result<Self, Self::Error> {
        match ms {
            1_000 | 2_000 | 5_000 | 10_000 => Ok(Self(ms)),
            _ => Err("unsupported monitoring interval"),
        }
    }
}

impl From<MonitoringInterval> for u16 {
    fn from(interval: MonitoringInterval) -> Self {
        interval.0
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub motion_preference: MotionPreference,
    pub docker_enabled: bool,
    pub monitoring_mode: MonitoringMode,
    pub monitoring_interval_ms: MonitoringInterval,
    pub updated_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SettingsPatch {
    pub motion_preference: Option<MotionPreference>,
    pub docker_enabled: Option<bool>,
    pub monitoring_mode: Option<MonitoringMode>,
    pub monitoring_interval_ms: Option<MonitoringInterval>,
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

impl SettingsError {
    /// Returns a path-free, secret-free diagnostic summary suitable for stderr startup logs.
    pub fn startup_diagnostic(&self) -> String {
        match self {
            Self::ResolvePath(_) => "ResolvePath".to_owned(),
            Self::StoragePath(error) => format!("StoragePath({:?})", error.kind()),
            Self::FilesystemTask(_) => "FilesystemTask".to_owned(),
            Self::Database(sqlx::Error::PoolTimedOut) => "Database(pool_timed_out)".to_owned(),
            Self::Database(sqlx::Error::Database(error)) => format!(
                "Database(sqlite_code={})",
                error.code().as_deref().unwrap_or("unknown")
            ),
            Self::Database(sqlx::Error::Io(error)) => format!("Database(io={:?})", error.kind()),
            Self::Database(_) => "Database(other)".to_owned(),
            Self::Migration(MigrateError::VersionMissing(version)) => {
                format!("Migration(version_missing={version})")
            }
            Self::Migration(MigrateError::VersionMismatch(version)) => {
                format!("Migration(version_mismatch={version})")
            }
            Self::Migration(MigrateError::Dirty(version)) => {
                format!("Migration(dirty={version})")
            }
            Self::Migration(MigrateError::Execute(_)) => "Migration(execute)".to_owned(),
            Self::Migration(_) => "Migration(other)".to_owned(),
            Self::InvalidValue(_) => "InvalidValue".to_owned(),
        }
    }
}

pub struct SettingsRepository {
    pool: SqlitePool,
}

impl SettingsRepository {
    pub fn pool(&self) -> &SqlitePool {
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

    pub async fn open_secondary(app_data_dir: &Path) -> Result<Self, SettingsError> {
        let pool = Self::connect_pool(app_data_dir).await?;
        let expected_version = MIGRATIONS.migrations.last().map_or(0, |m| m.version);

        for attempt in 0..40 {
            let check: Result<(i64, i64), sqlx::Error> = sqlx::query_as(
                "SELECT COALESCE(MAX(version), 0),
                        COALESCE(SUM(CASE WHEN success = 0 THEN 1 ELSE 0 END), 0)
                 FROM _sqlx_migrations",
            )
            .fetch_one(&pool)
            .await;

            match check {
                Ok((_, dirty)) if dirty > 0 => {
                    pool.close().await;
                    return Err(SettingsError::StoragePath(std::io::Error::other(
                        "settings schema has an incomplete migration",
                    )));
                }
                Ok((version, _)) if version >= expected_version => {
                    return Ok(Self { pool });
                }
                Ok(_) if attempt + 1 < 40 => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(sqlx::Error::Database(ref db_err))
                    if db_err.message().contains("no such table") && attempt + 1 < 40 =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok(_) => {
                    pool.close().await;
                    return Err(SettingsError::StoragePath(std::io::Error::other(
                        "settings schema is not migrated yet",
                    )));
                }
                Err(error) => {
                    pool.close().await;
                    return Err(SettingsError::Database(error));
                }
            }
        }

        pool.close().await;
        Err(SettingsError::StoragePath(std::io::Error::other(
            "settings schema is not migrated yet",
        )))
    }

    async fn connect_pool(app_data_dir: &Path) -> Result<SqlitePool, SettingsError> {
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

        Ok(pool)
    }

    async fn open_with_migrator(
        app_data_dir: &Path,
        migrator: &Migrator,
    ) -> Result<Self, SettingsError> {
        let pool = Self::connect_pool(app_data_dir).await?;

        if let Err(error) = migrator.run(&pool).await {
            pool.close().await;
            return Err(error.into());
        }

        Ok(Self { pool })
    }

    pub async fn get(&self) -> Result<Settings, SettingsError> {
        Self::read_settings(&self.pool).await
    }

    pub async fn update(&self, patch: SettingsPatch) -> Result<Settings, SettingsError> {
        let mut transaction = self.pool.begin().await?;
        for (key, value) in [
            (
                MOTION_PREFERENCE_KEY,
                patch
                    .motion_preference
                    .map(|value| serde_json::to_string(&value)),
            ),
            (
                DOCKER_ENABLED_KEY,
                patch
                    .docker_enabled
                    .map(|value| serde_json::to_string(&value)),
            ),
            (
                MONITORING_MODE_KEY,
                patch
                    .monitoring_mode
                    .map(|value| serde_json::to_string(&value)),
            ),
            (
                MONITORING_INTERVAL_KEY,
                patch
                    .monitoring_interval_ms
                    .map(|value| serde_json::to_string(&value)),
            ),
        ] {
            let Some(value) = value.transpose()? else {
                continue;
            };
            sqlx::query(
                "INSERT INTO settings (key, value_json, updated_at)
                 VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                 ON CONFLICT(key) DO UPDATE SET
                     value_json = excluded.value_json,
                     updated_at = excluded.updated_at",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *transaction)
            .await?;
        }

        let settings = Self::read_settings(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(settings)
    }

    pub async fn set_motion_preference(
        &self,
        motion_preference: MotionPreference,
    ) -> Result<Settings, SettingsError> {
        self.update(SettingsPatch {
            motion_preference: Some(motion_preference),
            ..SettingsPatch::default()
        })
        .await
    }

    async fn read_settings<'e, E>(executor: E) -> Result<Settings, SettingsError>
    where
        E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
    {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT key, value_json, updated_at FROM settings WHERE key IN (?, ?, ?, ?)",
        )
        .bind(MOTION_PREFERENCE_KEY)
        .bind(DOCKER_ENABLED_KEY)
        .bind(MONITORING_MODE_KEY)
        .bind(MONITORING_INTERVAL_KEY)
        .fetch_all(executor)
        .await?;

        let mut settings = Settings::default();
        for (key, value, updated_at) in rows {
            match key.as_str() {
                MOTION_PREFERENCE_KEY => {
                    settings.motion_preference = serde_json::from_str(&value)?;
                }
                DOCKER_ENABLED_KEY => {
                    settings.docker_enabled = serde_json::from_str(&value)?;
                }
                MONITORING_MODE_KEY => settings.monitoring_mode = serde_json::from_str(&value)?,
                MONITORING_INTERVAL_KEY => {
                    settings.monitoring_interval_ms = serde_json::from_str(&value)?
                }
                _ => continue,
            }
            if settings
                .updated_at
                .as_ref()
                .is_none_or(|current| updated_at > *current)
            {
                settings.updated_at = Some(updated_at);
            }
        }
        Ok(settings)
    }
}
