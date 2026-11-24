use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};

use sqlx::{Connection, SqliteConnection};
use tauri::async_runtime::block_on;
use tempfile::{TempDir, tempdir};

use super::*;

const INITIAL_MIGRATION: &str = include_str!("../../../migrations/0001_create_settings.sql");

fn isolated_app_data(fixture: &TempDir) -> PathBuf {
    fixture
        .path()
        .join("xdg-data/io.github.phucphucc.devos.dev")
}

async fn fixture_migrator(directory: &Path, next: &str) -> Migrator {
    fs::write(
        directory.join("0001_create_settings.sql"),
        INITIAL_MIGRATION,
    )
    .unwrap();
    fs::write(directory.join("0002_test_upgrade.sql"), next).unwrap();
    Migrator::new(directory).await.unwrap()
}

async fn open_phase_zero(app_data: &Path, migrations: &Path) -> SettingsRepository {
    let phase_zero = migrations.join("phase-zero");
    fs::create_dir(&phase_zero).unwrap();
    fs::write(
        phase_zero.join("0001_create_settings.sql"),
        INITIAL_MIGRATION,
    )
    .unwrap();
    let migrator = Migrator::new(phase_zero).await.unwrap();
    SettingsRepository::open_with_migrator(app_data, &migrator)
        .await
        .unwrap()
}

async fn insert_legacy_project(
    pool: &sqlx::SqlitePool,
    id: uuid::Uuid,
    folder: &Path,
    editor_app_id: Option<&str>,
) {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

    let stat = rustix::fs::stat(folder).unwrap();
    let birth_time = match statx(CWD, folder, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::BTIME) {
        Ok(info) if info.stx_mask & StatxFlags::BTIME.bits() != 0 => Some(format!(
            "{}:{:09}",
            info.stx_btime.tv_sec, info.stx_btime.tv_nsec
        )),
        _ => None,
    };
    if let Some(app_id) = editor_app_id {
        sqlx::query(
            "INSERT INTO projects (id, canonical_path, device, inode, birth_time, created_at, editor_app_id)
             VALUES (?, ?, ?, ?, ?, '2026-11-24T00:00:00.000Z', ?)",
        )
        .bind(id.to_string())
        .bind(folder.to_str().unwrap())
        .bind(stat.st_dev.to_string())
        .bind(stat.st_ino.to_string())
        .bind(birth_time)
        .bind(app_id)
        .execute(pool)
        .await
        .unwrap();
    } else {
        sqlx::query(
            "INSERT INTO projects (id, canonical_path, device, inode, birth_time, created_at)
             VALUES (?, ?, ?, ?, ?, '2026-11-24T00:00:00.000Z')",
        )
        .bind(id.to_string())
        .bind(folder.to_str().unwrap())
        .bind(stat.st_dev.to_string())
        .bind(stat.st_ino.to_string())
        .bind(birth_time)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[test]
fn fresh_store_migrates_without_writing_a_default_row() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let store = SettingsRepository::open(&app_data).await.unwrap();

        assert_eq!(store.get().await.unwrap(), Settings::default());
        let settings_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM settings")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(settings_count, 0);

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
        assert_eq!(busy_timeout, BUSY_TIMEOUT.as_millis() as i64);

        let storage = app_data.join("storage");
        assert_eq!(
            fs::metadata(&storage).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let mode = fs::metadata(storage.join("settings.sqlite3"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        store.pool.close().await;
    });
}

#[test]
fn committed_preference_survives_reopen_and_can_be_updated() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let saved = store
            .set_motion_preference(MotionPreference::Reduced)
            .await
            .unwrap();
        let timestamp = saved.updated_at.as_deref().unwrap();
        assert_eq!(timestamp.len(), 24);
        assert!(timestamp.contains('T') && timestamp.ends_with('Z'));
        store.pool.close().await;

        let reopened = SettingsRepository::open(&app_data).await.unwrap();
        assert_eq!(reopened.get().await.unwrap(), saved);
        let updated = reopened
            .set_motion_preference(MotionPreference::System)
            .await
            .unwrap();
        assert_eq!(reopened.get().await.unwrap(), updated);
        assert_eq!(updated.motion_preference, MotionPreference::System);
        reopened.pool.close().await;
    });
}

#[test]
fn versioned_upgrade_preserves_preference() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let store = open_phase_zero(&app_data, fixture.path()).await;
        let saved = store
            .set_motion_preference(MotionPreference::Reduced)
            .await
            .unwrap();
        store.pool.close().await;

        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(version, 6);
        assert_eq!(upgraded.get().await.unwrap(), saved);
        assert!(upgraded.projects().list().await.unwrap().is_empty());
        assert!(upgraded.services().list().await.unwrap().is_empty());
        upgraded.pool.close().await;
    });
}

#[test]
fn project_editor_migration_preserves_registry_and_legacy_profiles() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let migrations = fixture.path().join("checkpoint-three");
        fs::create_dir(&migrations).unwrap();
        fs::write(
            migrations.join("0001_create_settings.sql"),
            INITIAL_MIGRATION,
        )
        .unwrap();
        fs::write(
            migrations.join("0002_create_projects.sql"),
            include_str!("../../../migrations/0002_create_projects.sql"),
        )
        .unwrap();
        fs::write(
            migrations.join("0003_create_editor_profiles.sql"),
            include_str!("../../../migrations/0003_create_editor_profiles.sql"),
        )
        .unwrap();
        let migrator = Migrator::new(migrations).await.unwrap();
        let app_data = isolated_app_data(&fixture);
        let old = SettingsRepository::open_with_migrator(&app_data, &migrator)
            .await
            .unwrap();
        let folder = fixture.path().join("project");
        fs::create_dir(&folder).unwrap();
        let id = uuid::Uuid::new_v4();
        insert_legacy_project(&old.pool, id, &folder, None).await;
        sqlx::query(
            "INSERT INTO editor_profiles VALUES ('Fixture', '/usr/bin/true', '[]', 'legacy-identity')",
        )
        .execute(&old.pool)
        .await
        .unwrap();
        old.pool.close().await;

        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        assert_eq!(upgraded.projects().list().await.unwrap().len(), 1);
        let target = upgraded.projects().editor_target(id).await.unwrap();
        assert!(target.app_id.is_none());
        assert!(target.verify_root().is_ok());
        let legacy: (String, String) =
            sqlx::query_as("SELECT executable, executable_identity FROM editor_profiles")
                .fetch_one(&upgraded.pool)
                .await
                .unwrap();
        assert_eq!(legacy, ("/usr/bin/true".into(), "legacy-identity".into()));
    });
}

#[test]
fn v4_to_v5_upgrade_preserves_projects_and_adds_service_tables() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let migrations = fixture.path().join("v4-migrations");
        fs::create_dir(&migrations).unwrap();
        for (name, sql) in [
            ("0001_create_settings.sql", INITIAL_MIGRATION),
            (
                "0002_create_projects.sql",
                include_str!("../../../migrations/0002_create_projects.sql"),
            ),
            (
                "0003_create_editor_profiles.sql",
                include_str!("../../../migrations/0003_create_editor_profiles.sql"),
            ),
            (
                "0004_add_project_editor_app_id.sql",
                include_str!("../../../migrations/0004_add_project_editor_app_id.sql"),
            ),
        ] {
            fs::write(migrations.join(name), sql).unwrap();
        }
        let migrator = Migrator::new(migrations).await.unwrap();
        let app_data = isolated_app_data(&fixture);
        let old = SettingsRepository::open_with_migrator(&app_data, &migrator)
            .await
            .unwrap();
        let saved_pref = old
            .set_motion_preference(MotionPreference::Reduced)
            .await
            .unwrap();
        let folder = fixture.path().join("project");
        fs::create_dir(&folder).unwrap();
        let project_id = uuid::Uuid::new_v4();
        insert_legacy_project(&old.pool, project_id, &folder, None).await;
        old.projects()
            .save_editor_app(project_id, "code.desktop")
            .await
            .unwrap();
        old.pool.close().await;

        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(version, 6);
        assert_eq!(upgraded.get().await.unwrap(), saved_pref);
        assert_eq!(upgraded.projects().list().await.unwrap().len(), 1);
        assert_eq!(
            upgraded
                .projects()
                .editor_target(project_id)
                .await
                .unwrap()
                .app_id
                .as_deref(),
            Some("code.desktop")
        );
        assert!(upgraded.services().list().await.unwrap().is_empty());
        upgraded.pool.close().await;
    });
}

#[test]
fn v5_to_v6_upgrade_preserves_projects_services_runs_and_legacy_null_root_identity() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let migrations = fixture.path().join("v5-migrations");
        fs::create_dir(&migrations).unwrap();
        for (name, sql) in [
            ("0001_create_settings.sql", INITIAL_MIGRATION),
            (
                "0002_create_projects.sql",
                include_str!("../../../migrations/0002_create_projects.sql"),
            ),
            (
                "0003_create_editor_profiles.sql",
                include_str!("../../../migrations/0003_create_editor_profiles.sql"),
            ),
            (
                "0004_add_project_editor_app_id.sql",
                include_str!("../../../migrations/0004_add_project_editor_app_id.sql"),
            ),
            (
                "0005_create_services.sql",
                include_str!("../../../migrations/0005_create_services.sql"),
            ),
        ] {
            fs::write(migrations.join(name), sql).unwrap();
        }
        let migrator = Migrator::new(migrations).await.unwrap();
        let app_data = isolated_app_data(&fixture);
        let old = SettingsRepository::open_with_migrator(&app_data, &migrator)
            .await
            .unwrap();

        let folder = fixture.path().join("legacy-v5-project");
        fs::create_dir(&folder).unwrap();
        let project_id = uuid::Uuid::new_v4();
        insert_legacy_project(&old.pool, project_id, &folder, Some("code.desktop")).await;

        let service_id = uuid::Uuid::new_v4();
        let run_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                approval_digest, approved_at, created_at, updated_at
             ) VALUES (?, ?, 'Dev', '/bin/sh', '[]', '', 'legacy-digest', 't', 't', 't')",
        )
        .bind(service_id.to_string())
        .bind(project_id.to_string())
        .execute(&old.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'exited', '2026-11-24T00:00:00.000Z')",
        )
        .bind(run_id.to_string())
        .bind(service_id.to_string())
        .execute(&old.pool)
        .await
        .unwrap();
        old.pool.close().await;

        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(version, 6);

        let root_identity: Option<String> =
            sqlx::query_scalar("SELECT root_identity FROM projects WHERE id = ?")
                .bind(project_id.to_string())
                .fetch_one(&upgraded.pool)
                .await
                .unwrap();
        assert!(root_identity.is_none());
        assert_eq!(
            upgraded
                .projects()
                .editor_target(project_id)
                .await
                .unwrap()
                .app_id
                .as_deref(),
            Some("code.desktop")
        );
        let svc_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM service_definitions WHERE id = ?")
                .bind(service_id.to_string())
                .fetch_one(&upgraded.pool)
                .await
                .unwrap();
        let run_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM service_runs WHERE id = ?")
            .bind(run_id.to_string())
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(svc_count, 1);
        assert_eq!(run_count, 1);
        upgraded.pool.close().await;
    });
}

#[test]
fn failing_migration_rolls_back_and_keeps_preference() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let store = open_phase_zero(&app_data, fixture.path()).await;
        let saved = store
            .set_motion_preference(MotionPreference::Reduced)
            .await
            .unwrap();
        store.pool.close().await;

        let migrator = fixture_migrator(
            fixture.path(),
            "UPDATE settings SET value_json = '\"system\"';
             CREATE TABLE rollback_probe (id INTEGER);
             INSERT INTO missing_table VALUES (1);",
        )
        .await;
        let result = SettingsRepository::open_with_migrator(&app_data, &migrator).await;
        assert!(matches!(result, Err(SettingsError::Migration(_))));

        let reopened = SettingsRepository::open(&app_data).await.unwrap();
        assert_eq!(reopened.get().await.unwrap(), saved);
        let escaped_changes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE name = 'rollback_probe'")
                .fetch_one(&reopened.pool)
                .await
                .unwrap();
        assert_eq!(escaped_changes, 0);
        reopened.pool.close().await;
    });
}

#[test]
fn denied_storage_directory_leaves_no_database() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let storage = app_data.join("storage");
        fs::create_dir_all(&storage).unwrap();
        fs::set_permissions(&storage, fs::Permissions::from_mode(0o500)).unwrap();
        let result = SettingsRepository::open(&app_data).await;
        fs::set_permissions(&storage, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            matches!(result, Err(SettingsError::StoragePath(error)) if error.kind() == ErrorKind::PermissionDenied)
        );
        assert_eq!(fs::read_dir(storage).unwrap().count(), 0);
    });
}

#[test]
fn symlinked_database_and_sidecar_are_refused_without_touching_target() {
    block_on(async {
        for name in ["settings.sqlite3", "settings.sqlite3-journal"] {
            let fixture = tempdir().unwrap();
            let app_data = isolated_app_data(&fixture);
            let storage = app_data.join("storage");
            fs::create_dir_all(&storage).unwrap();
            fs::set_permissions(&app_data, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&storage, fs::Permissions::from_mode(0o700)).unwrap();

            let target = fixture.path().join("outside-storage");
            fs::write(&target, "unaltered").unwrap();
            symlink(&target, storage.join(name)).unwrap();

            let result = SettingsRepository::open(&app_data).await;
            assert!(
                matches!(result, Err(SettingsError::StoragePath(error)) if error.kind() == ErrorKind::PermissionDenied)
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), "unaltered");
        }
    });
}

#[test]
fn saturated_pool_returns_a_timeout() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let store = SettingsRepository::open(&isolated_app_data(&fixture))
            .await
            .unwrap();
        let occupied = store.pool.acquire().await.unwrap();

        let result = store.get().await;
        assert!(matches!(
            result,
            Err(SettingsError::Database(sqlx::Error::PoolTimedOut))
        ));
        drop(occupied);
        store.pool.close().await;
    });
}

#[test]
fn locked_database_returns_busy_without_overwriting_preference() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let store = SettingsRepository::open(&app_data).await.unwrap();
        let saved = store
            .set_motion_preference(MotionPreference::Reduced)
            .await
            .unwrap();
        let options =
            SqliteConnectOptions::new().filename(app_data.join("storage/settings.sqlite3"));
        let mut writer = SqliteConnection::connect_with(&options).await.unwrap();
        let lock = writer.begin_with("BEGIN IMMEDIATE").await.unwrap();

        let result = store.set_motion_preference(MotionPreference::System).await;
        assert!(
            matches!(result, Err(SettingsError::Database(sqlx::Error::Database(error))) if error.code().as_deref() == Some("5"))
        );
        lock.rollback().await.unwrap();
        assert_eq!(store.get().await.unwrap(), saved);

        writer.close().await.unwrap();
        store.pool.close().await;
    });
}
