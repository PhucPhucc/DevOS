#[cfg(target_os = "linux")]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{
    fs,
    io::ErrorKind,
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
        .join("xdg-data")
        .join("io.github.phucphucc.devos.dev")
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

#[cfg(target_os = "linux")]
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

#[cfg(windows)]
async fn insert_legacy_project(
    pool: &sqlx::SqlitePool,
    id: uuid::Uuid,
    folder: &Path,
    editor_app_id: Option<&str>,
) {
    use std::{
        ffi::OsStr,
        fmt::Write as _,
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
    };
    use windows::{
        Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
                GetFileInformationByHandle, GetFileInformationByHandleEx, OPEN_EXISTING,
            },
        },
        core::PCWSTR,
    };

    let mut wide: Vec<u16> = OsStr::new(folder).encode_wide().collect();
    wide.push(0);
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .unwrap();
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut id_info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&mut id_info as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .unwrap();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }.unwrap();
    let vol_hex = format!("{:016x}", id_info.VolumeSerialNumber);
    let mut id_hex = String::with_capacity(32);
    for byte in id_info.FileId.Identifier {
        let _ = write!(id_hex, "{byte:02x}");
    }
    let creation_ticks = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    let birth_time = (creation_ticks != 0).then(|| creation_ticks.to_string());

    if let Some(app_id) = editor_app_id {
        sqlx::query(
            "INSERT INTO projects (id, canonical_path, device, inode, birth_time, created_at, editor_app_id)
             VALUES (?, ?, ?, ?, ?, '2026-11-24T00:00:00.000Z', ?)",
        )
        .bind(id.to_string())
        .bind(folder.to_str().unwrap())
        .bind(vol_hex)
        .bind(id_hex)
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
        .bind(vol_hex)
        .bind(id_hex)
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
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                fs::metadata(&storage).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let mode = fs::metadata(storage.join("settings.sqlite3"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            assert!(storage.is_dir());
            assert!(storage.join("settings.sqlite3").is_file());
        }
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
        assert_eq!(version, 9);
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
        assert_eq!(version, 9);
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
        assert_eq!(version, 9);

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
fn v6_to_v7_upgrade_preserves_active_and_terminal_service_runs_and_uses_indexes() {
    use sqlx::Row;

    block_on(async {
        let fixture = tempdir().unwrap();
        let migrations = fixture.path().join("v6-migrations");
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
            (
                "0006_add_project_root_identity.sql",
                include_str!("../../../migrations/0006_add_project_root_identity.sql"),
            ),
        ] {
            fs::write(migrations.join(name), sql).unwrap();
        }
        let migrator = Migrator::new(migrations).await.unwrap();
        let app_data = isolated_app_data(&fixture);
        let v6_store = SettingsRepository::open_with_migrator(&app_data, &migrator)
            .await
            .unwrap();

        let v6_version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&v6_store.pool)
            .await
            .unwrap();
        assert_eq!(v6_version, 6);

        let folder = fixture.path().join("v6-project");
        fs::create_dir(&folder).unwrap();
        let (_, registered) = v6_store.projects().register(folder).await.unwrap();
        let project_id: uuid::Uuid =
            serde_json::from_value(serde_json::to_value(registered).unwrap()["id"].clone())
                .unwrap();

        let service_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                approval_digest, approved_at, created_at, updated_at
             ) VALUES (?, ?, 'Api', '/bin/sh', '[]', '', 'v6-digest', 't', 't', 't')",
        )
        .bind(service_id.to_string())
        .bind(project_id.to_string())
        .execute(&v6_store.pool)
        .await
        .unwrap();

        let seeded_runs = [
            (
                "00000000-0000-4000-8000-000000000001",
                "exited",
                "2026-11-24T01:00:00.000Z",
                Some("2026-11-24T01:05:00.000Z"),
                Some(0i64),
                None::<&str>,
            ),
            (
                "00000000-0000-4000-8000-000000000002",
                "failed",
                "2026-11-24T02:00:00.000Z",
                Some("2026-11-24T02:01:00.000Z"),
                Some(1i64),
                Some("non_zero_exit"),
            ),
            (
                "00000000-0000-4000-8000-000000000003",
                "starting",
                "2026-11-24T03:00:00.000Z",
                None,
                None,
                None,
            ),
            (
                "00000000-0000-4000-8000-000000000004",
                "running",
                "2026-11-24T04:00:00.000Z",
                None,
                None,
                None,
            ),
            (
                "00000000-0000-4000-8000-000000000005",
                "stopping",
                "2026-11-24T05:00:00.000Z",
                None,
                None,
                None,
            ),
        ];
        for (id, state, started_at, ended_at, exit_code, outcome_reason) in seeded_runs {
            sqlx::query(
                "INSERT INTO service_runs (id, service_id, state, started_at, ended_at, exit_code, outcome_reason)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(service_id.to_string())
            .bind(state)
            .bind(started_at)
            .bind(ended_at)
            .bind(exit_code)
            .bind(outcome_reason)
            .execute(&v6_store.pool)
            .await
            .unwrap();
        }
        v6_store.pool.close().await;

        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(version, 9);

        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT id, state, started_at FROM service_runs ORDER BY started_at DESC, id DESC",
        )
        .fetch_all(&upgraded.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "00000000-0000-4000-8000-000000000005".into(),
                    "stopping".into(),
                    "2026-11-24T05:00:00.000Z".into(),
                ),
                (
                    "00000000-0000-4000-8000-000000000004".into(),
                    "running".into(),
                    "2026-11-24T04:00:00.000Z".into(),
                ),
                (
                    "00000000-0000-4000-8000-000000000003".into(),
                    "starting".into(),
                    "2026-11-24T03:00:00.000Z".into(),
                ),
                (
                    "00000000-0000-4000-8000-000000000002".into(),
                    "failed".into(),
                    "2026-11-24T02:00:00.000Z".into(),
                ),
                (
                    "00000000-0000-4000-8000-000000000001".into(),
                    "exited".into(),
                    "2026-11-24T01:00:00.000Z".into(),
                ),
            ]
        );

        let active_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, state
             FROM service_runs
             WHERE state IN ('starting', 'running', 'stopping')
             ORDER BY started_at DESC, id DESC",
        )
        .fetch_all(&upgraded.pool)
        .await
        .unwrap();
        assert_eq!(active_rows.len(), 3);

        let checksums: Vec<(i64, String)> = sqlx::query_as(
            "SELECT version, hex(checksum) FROM _sqlx_migrations WHERE version <= 7 ORDER BY version",
        )
        .fetch_all(&upgraded.pool)
        .await
        .unwrap();
        assert_eq!(
            checksums,
            vec![
                (
                    1,
                    "80E7DAB259BB7E8BEA4ED89D5698342EBF5D89E6AB9946EEEC879A2A6B2D04AAAE0125AE5621538AD76BBAE7364CC790".into(),
                ),
                (
                    2,
                    "F684E091E194C811DE19A4995D2F4326B3940F6D5B70E98AD2B8546DB1E8BE6923025D445CE9C7597A8F6773DC0C67ED".into(),
                ),
                (
                    3,
                    "EAD1F3C5817F8D8AE230C7C763FE7C74532733EA0FE9F7A3318143DF9ADDA22E75C8325D99EB28E19E3C8768CAEDE75A".into(),
                ),
                (
                    4,
                    "A13CAF8213A011C16202277565172120FFB8CA8AD199A47EB39FA8070D654A589CA38B484F25B66CBE1A43248CF8401E".into(),
                ),
                (
                    5,
                    "2F79FC749882C4684CF7944CFA8F828BC1CC574A761DB7AD77A87ED53FB01842F7F3A3F629095FA9951EFC30FBDE21F1".into(),
                ),
                (
                    6,
                    "A77233E5F064DFF0040DD9E898B5830E250F7B894930A89A6224F5A3AD907C3168AA267830F36614D934F07A12979D18".into(),
                ),
                (
                    7,
                    "0652842F8C09F0FF40DE0F8ECAFB5E24CF38C7FDF3258C78A80E3BF5764DDCB813DCA69AB07DAF5735B82B776DFF904F".into(),
                ),
            ]
        );

        assert_eq!(
            SettingsError::Migration(MigrateError::VersionMismatch(7)).startup_diagnostic(),
            "Migration(version_mismatch=7)"
        );
        let path_bearing_io = std::io::Error::new(
            ErrorKind::PermissionDenied,
            "/secret/home/path/settings.sqlite3",
        );
        let diag = SettingsError::StoragePath(path_bearing_io).startup_diagnostic();
        assert_eq!(diag, "StoragePath(PermissionDenied)");
        assert!(!diag.contains("/secret"));

        let recent_plan: Vec<String> = sqlx::query(
            "EXPLAIN QUERY PLAN
             SELECT id, state FROM service_runs ORDER BY started_at DESC, id DESC LIMIT 20",
        )
        .fetch_all(&upgraded.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get::<String, _>(3))
        .collect();
        assert!(
            recent_plan
                .iter()
                .any(|detail| detail.contains("idx_service_runs_started")),
            "expected idx_service_runs_started in query plan, got {recent_plan:?}"
        );

        let active_plan: Vec<String> = sqlx::query(
            "EXPLAIN QUERY PLAN
             SELECT id, state
             FROM service_runs
             WHERE state IN ('starting', 'running', 'stopping')
             ORDER BY started_at DESC, id DESC",
        )
        .fetch_all(&upgraded.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get::<String, _>(3))
        .collect();
        assert!(
            active_plan
                .iter()
                .any(|detail| detail.contains("idx_service_runs_active_started")),
            "expected partial idx_service_runs_active_started in query plan, got {active_plan:?}"
        );

        upgraded.pool.close().await;

        let reopened = SettingsRepository::open(&app_data).await.unwrap();
        reopened.pool.close().await;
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[test]
fn docker_enabled_persists_independently_and_rejects_corrupt_json() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = isolated_app_data(&fixture);
        let store = SettingsRepository::open(&app_data).await.unwrap();

        let initial = store.get().await.unwrap();
        assert!(!initial.docker_enabled);
        assert_eq!(initial.motion_preference, MotionPreference::System);

        let enabled = store
            .update(SettingsPatch {
                docker_enabled: Some(true),
                ..SettingsPatch::default()
            })
            .await
            .unwrap();
        assert!(enabled.docker_enabled);
        assert_eq!(enabled.motion_preference, MotionPreference::System);
        assert!(enabled.updated_at.is_some());

        let motion_updated = store
            .update(SettingsPatch {
                motion_preference: Some(MotionPreference::Reduced),
                ..SettingsPatch::default()
            })
            .await
            .unwrap();
        assert!(motion_updated.docker_enabled);
        assert_eq!(motion_updated.motion_preference, MotionPreference::Reduced);

        let reopened = SettingsRepository::open(&app_data).await.unwrap();
        assert_eq!(reopened.get().await.unwrap(), motion_updated);

        sqlx::query("UPDATE settings SET value_json = '\"yes\"' WHERE key = ?")
            .bind(DOCKER_ENABLED_KEY)
            .execute(&reopened.pool)
            .await
            .unwrap();
        assert!(matches!(
            reopened.get().await,
            Err(SettingsError::InvalidValue(_))
        ));

        reopened.pool.close().await;
        store.pool.close().await;
    });
}

#[test]
fn v7_to_v8_upgrade_preserves_docker_settings_and_enforces_config_backup_constraints() {
    use sqlx::Row;

    block_on(async {
        let fixture = tempdir().unwrap();
        let migrations = fixture.path().join("v7-migrations");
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
            (
                "0006_add_project_root_identity.sql",
                include_str!("../../../migrations/0006_add_project_root_identity.sql"),
            ),
            (
                "0007_index_service_runs_queries.sql",
                include_str!("../../../migrations/0007_index_service_runs_queries.sql"),
            ),
        ] {
            fs::write(migrations.join(name), sql).unwrap();
        }
        let migrator = Migrator::new(migrations).await.unwrap();
        let app_data = isolated_app_data(&fixture);
        let v7_store = SettingsRepository::open_with_migrator(&app_data, &migrator)
            .await
            .unwrap();

        let saved_settings = v7_store
            .update(SettingsPatch {
                motion_preference: Some(MotionPreference::Reduced),
                docker_enabled: Some(true),
                ..SettingsPatch::default()
            })
            .await
            .unwrap();
        let folder = fixture.path().join("v7-project");
        fs::create_dir(&folder).unwrap();
        v7_store.projects().register(folder).await.unwrap();
        v7_store.pool.close().await;

        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(version, 9);
        assert_eq!(upgraded.get().await.unwrap(), saved_settings);
        assert!(upgraded.get().await.unwrap().docker_enabled);
        assert_eq!(upgraded.projects().list().await.unwrap().len(), 1);

        let v8_checksum: String =
            sqlx::query_scalar("SELECT hex(checksum) FROM _sqlx_migrations WHERE version = 8")
                .fetch_one(&upgraded.pool)
                .await
                .unwrap();
        assert_eq!(
            v8_checksum,
            "7C2D1A1BA07952D0267BE7E0355ECB32A3A63C954E2FAC5ADD8FF062B89CC9642C0E5EFF8DA737174982A2BD13A11DA1"
        );

        let backup_plan: Vec<String> = sqlx::query(
            "EXPLAIN QUERY PLAN
             SELECT id FROM config_backups ORDER BY created_at DESC, id DESC LIMIT 50",
        )
        .fetch_all(&upgraded.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get::<String, _>(3))
        .collect();
        assert!(
            backup_plan
                .iter()
                .any(|detail| detail.contains("idx_config_backups_created")),
            "expected idx_config_backups_created in query plan, got {backup_plan:?}"
        );

        let id = "11111111-2222-4333-8444-555555555555";
        let valid_checksum = "a".repeat(64);
        let valid_path = format!("config-backups/{id}.backup");
        for (target, backup_path, checksum, size_bytes) in [
            ("bash", valid_path.as_str(), valid_checksum.as_str(), 12i64),
            ("niri", "config-backups/other.backup", &valid_checksum, 12),
            ("niri", &valid_path, &"A".repeat(64), 12),
            ("niri", &valid_path, &"a".repeat(63), 12),
            ("niri", &valid_path, &valid_checksum, -1),
            ("niri", &valid_path, &valid_checksum, 131073),
        ] {
            let err = sqlx::query(
                "INSERT INTO config_backups (id, target, original_path, backup_path, checksum, size_bytes, created_at)
                 VALUES (?, ?, '/home/user/.config/niri/config.kdl', ?, ?, ?, '2026-11-29T00:00:00Z')",
            )
            .bind(id)
            .bind(target)
            .bind(backup_path)
            .bind(checksum)
            .bind(size_bytes)
            .execute(&upgraded.pool)
            .await
            .unwrap_err();
            assert!(
                matches!(err, sqlx::Error::Database(_)),
                "expected CHECK failure for ({target}, {backup_path}, {checksum}, {size_bytes})"
            );
        }

        sqlx::query(
            "INSERT INTO config_backups (id, target, original_path, backup_path, checksum, size_bytes, created_at)
             VALUES (?, 'niri', '/home/user/.config/niri/config.kdl', ?, ?, 131072, '2026-11-29T00:00:00Z')",
        )
        .bind(id)
        .bind(&valid_path)
        .bind(&valid_checksum)
        .execute(&upgraded.pool)
        .await
        .unwrap();

        upgraded.pool.close().await;
    });
}

#[test]
fn automation_profiles_upgrade_preserves_all_eight_checksum_rows() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let migrations = fixture.path().join("through-v8");
        fs::create_dir(&migrations).unwrap();
        for file in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")).unwrap()
        {
            let file = file.unwrap();
            let name = file.file_name();
            let version = name
                .to_str()
                .and_then(|name| name.split_once('_'))
                .and_then(|(version, _)| version.parse::<u8>().ok());
            if matches!(version, Some(1..=8)) {
                fs::copy(file.path(), migrations.join(file.file_name())).unwrap();
            }
        }
        let migrator = Migrator::new(migrations).await.unwrap();
        let app_data = isolated_app_data(&fixture);
        let old = SettingsRepository::open_with_migrator(&app_data, &migrator)
            .await
            .unwrap();
        let checksum_sql = "SELECT version, hex(checksum) FROM _sqlx_migrations WHERE version <= 8 ORDER BY version";
        let checksums: Vec<(i64, String)> = sqlx::query_as(checksum_sql)
            .fetch_all(&old.pool)
            .await
            .unwrap();
        assert_eq!(checksums.len(), 8);
        old.pool.close().await;
        let upgraded = SettingsRepository::open(&app_data).await.unwrap();
        let after: Vec<(i64, String)> = sqlx::query_as(checksum_sql)
            .fetch_all(&upgraded.pool)
            .await
            .unwrap();
        assert_eq!(after, checksums);
        let table_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pragma_table_list WHERE name IN ('profiles','profile_steps') AND strict = 1"
        ).fetch_one(&upgraded.pool).await.unwrap();
        assert_eq!(table_count, 2);
        let profile = crate::repositories::profiles::save(
            &upgraded.pool,
            None,
            "Retained draft".into(),
            vec![],
        )
        .await
        .unwrap();
        upgraded.pool.close().await;
        let reopened = SettingsRepository::open(&app_data).await.unwrap();
        assert_eq!(
            crate::repositories::profiles::list(&reopened.pool)
                .await
                .unwrap()[0]
                .id,
            profile.summary.id
        );
    });
}

#[cfg(windows)]
mod windows_tests {
    use std::{
        ffi::OsStr,
        fs,
        io::ErrorKind,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::Path,
        process::Command,
        ptr,
    };

    use tauri::async_runtime::block_on;
    use tempfile::tempdir;
    use windows::{
        Win32::{
            Foundation::{HANDLE, HLOCAL, LocalFree},
            Security::{
                ACL,
                Authorization::{
                    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_FILE_OBJECT,
                    SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
                    TRUSTEE_W,
                },
                CreateWellKnownSid, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
                PSECURITY_DESCRIPTOR, PSID, WinBuiltinUsersSid,
            },
            Storage::FileSystem::{
                CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
            },
        },
        core::{PCWSTR, PWSTR},
    };

    use super::*;
    use crate::services::ServiceSupervisor;

    fn grant_builtin_users_read(path: &Path) {
        let mut wide: Vec<u16> = OsStr::new(path).encode_wide().collect();
        wide.push(0);
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0 | WRITE_DAC.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .unwrap();
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

        let mut old_dacl: *mut ACL = ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let get_status = unsafe {
            GetSecurityInfo(
                HANDLE(handle.as_raw_handle()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut old_dacl),
                None,
                Some(&mut sd),
            )
        };
        assert_eq!(get_status.0, 0);

        let mut sid_size = 68u32;
        let mut sid_buf = vec![0u8; sid_size as usize];
        unsafe {
            CreateWellKnownSid(
                WinBuiltinUsersSid,
                None,
                Some(PSID(sid_buf.as_mut_ptr().cast())),
                &mut sid_size,
            )
        }
        .unwrap();

        let ea = [EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: Default::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: PWSTR(sid_buf.as_mut_ptr().cast()),
            },
        }];

        let mut new_dacl: *mut ACL = ptr::null_mut();
        let build_status = unsafe { SetEntriesInAclW(Some(&ea), Some(old_dacl), &mut new_dacl) };
        assert_eq!(build_status.0, 0);

        let set_status = unsafe {
            SetSecurityInfo(
                HANDLE(handle.as_raw_handle()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_dacl),
                None,
            )
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(new_dacl.cast())));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        assert_eq!(set_status.0, 0);
    }

    #[test]
    fn windows_storage_enforces_protected_owner_only_dacl_and_rejects_broad_users_ace() {
        block_on(async {
            let fixture = tempdir().unwrap();
            let app_data = isolated_app_data(&fixture);
            let store = SettingsRepository::open(&app_data).await.unwrap();
            store
                .set_motion_preference(MotionPreference::Reduced)
                .await
                .unwrap();
            store.pool.close().await;

            let storage = app_data.join("storage");
            let db_path = storage.join("settings.sqlite3");

            // Verify storage directory itself has a protected owner-only DACL.
            let mut dir_wide: Vec<u16> = OsStr::new(&storage).encode_wide().collect();
            dir_wide.push(0);
            let dir_raw = unsafe {
                CreateFileW(
                    PCWSTR(dir_wide.as_ptr()),
                    FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            }
            .unwrap();
            let dir_handle = unsafe { OwnedHandle::from_raw_handle(dir_raw.0) };
            storage_path::verify_owner_only_dacl(&dir_handle, true).unwrap();

            // Adding BUILTIN\Users read ACE to a sidecar must fail closed with PermissionDenied.
            let wal_path = storage.join("settings.sqlite3-wal");
            fs::write(&wal_path, b"").unwrap();
            grant_builtin_users_read(&wal_path);
            let sidecar_err = SettingsRepository::open(&app_data).await;
            assert!(
                matches!(sidecar_err, Err(SettingsError::StoragePath(error)) if error.kind() == ErrorKind::PermissionDenied)
            );
            fs::remove_file(&wal_path).unwrap();

            // Adding BUILTIN\Users read ACE to settings.sqlite3 must fail closed with PermissionDenied.
            grant_builtin_users_read(&db_path);
            let db_err = SettingsRepository::open(&app_data).await;
            assert!(
                matches!(db_err, Err(SettingsError::StoragePath(error)) if error.kind() == ErrorKind::PermissionDenied)
            );
        });
    }

    #[test]
    fn windows_storage_rejects_ntfs_junction_and_hardlink_without_touching_target() {
        block_on(async {
            // 1. NTFS directory junction for storage/ must be rejected without writing to target.
            let junction_fixture = tempdir().unwrap();
            let app_data = isolated_app_data(&junction_fixture);
            fs::create_dir_all(&app_data).unwrap();
            let outside_dir = junction_fixture.path().join("outside-dir");
            fs::create_dir(&outside_dir).unwrap();
            let storage = app_data.join("storage");
            let status = Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    storage.to_str().unwrap(),
                    outside_dir.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(
                status.success(),
                "mklink /J should succeed for standard users"
            );

            let junction_err = SettingsRepository::open(&app_data).await;
            assert!(
                matches!(junction_err, Err(SettingsError::StoragePath(error)) if error.kind() == ErrorKind::PermissionDenied)
            );
            assert!(!outside_dir.join("settings.sqlite3").exists());

            // 2. Hardlinked settings.sqlite3 (nNumberOfLinks > 1) must be rejected without altering target.
            let hardlink_fixture = tempdir().unwrap();
            let app_data = isolated_app_data(&hardlink_fixture);
            let store = SettingsRepository::open(&app_data).await.unwrap();
            store.pool.close().await;
            let db_path = app_data.join("storage").join("settings.sqlite3");
            fs::remove_file(&db_path).unwrap();

            let outside_file = hardlink_fixture.path().join("outside-file");
            fs::write(&outside_file, "unaltered").unwrap();
            fs::hard_link(&outside_file, &db_path).unwrap();

            let hardlink_err = SettingsRepository::open(&app_data).await;
            assert!(
                matches!(hardlink_err, Err(SettingsError::StoragePath(error)) if error.kind() == ErrorKind::PermissionDenied)
            );
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "unaltered");
        });
    }

    #[test]
    fn windows_profile_lock_enforces_single_owner_and_allows_secondary_open() {
        block_on(async {
            let fixture = tempdir().unwrap();
            let app_data = isolated_app_data(&fixture);

            let first_lock = ServiceSupervisor::acquire_profile_lock(&app_data).await;
            assert!(first_lock.is_acquired());
            assert!(!first_lock.is_held_by_other());

            let primary = SettingsRepository::open(&app_data).await.unwrap();
            primary
                .set_motion_preference(MotionPreference::Reduced)
                .await
                .unwrap();

            let second_lock = ServiceSupervisor::acquire_profile_lock(&app_data).await;
            assert!(!second_lock.is_acquired());
            assert!(second_lock.is_held_by_other());

            let secondary = SettingsRepository::open_secondary(&app_data).await.unwrap();
            assert_eq!(
                secondary.get().await.unwrap().motion_preference,
                MotionPreference::Reduced
            );

            secondary.pool.close().await;
            primary.pool.close().await;
            drop(second_lock);
            drop(first_lock);

            let third_lock = ServiceSupervisor::acquire_profile_lock(&app_data).await;
            assert!(third_lock.is_acquired());
        });
    }
}
