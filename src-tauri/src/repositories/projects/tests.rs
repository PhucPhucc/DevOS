use std::{
    ffi::OsString,
    fs,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStringExt,
            fs::{PermissionsExt, symlink},
        },
    },
    sync::{Arc, Mutex},
};

use tauri::async_runtime::{block_on, spawn};

use super::*;
use crate::repositories::settings::SettingsRepository;

#[derive(Clone)]
struct FakeProbeState {
    device_override: Option<String>,
    fs_probe: FilesystemProbe,
}

struct FakeRootProbe {
    state: Arc<Mutex<FakeProbeState>>,
}

impl FakeRootProbe {
    fn new(device: &str, fs_probe: FilesystemProbe) -> (Self, Arc<Mutex<FakeProbeState>>) {
        let state = Arc::new(Mutex::new(FakeProbeState {
            device_override: Some(device.to_owned()),
            fs_probe,
        }));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl RootProbe for FakeRootProbe {
    fn stat_dir(&self, _path: &str, fd: &OwnedFd) -> Result<DirStat, ProjectError> {
        let mut stat = linux_stat_dir(fd)?;
        if let Some(device) = &self.state.lock().unwrap().device_override {
            stat.device = device.clone();
        }
        Ok(stat)
    }

    fn probe_filesystem(
        &self,
        _path: &str,
        _fd: &OwnedFd,
    ) -> Result<FilesystemProbe, ProjectError> {
        Ok(self.state.lock().unwrap().fs_probe.clone())
    }
}

#[test]
fn concurrent_registration_deduplicates_and_removal_preserves_files_after_reopen() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project = fixture.path().join("-tools & source");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("Cargo.toml"), "fixture").unwrap();
        fs::write(fixture.path().join("package.json"), "outside").unwrap();
        symlink(
            fixture.path().join("package.json"),
            project.join("package.json"),
        )
        .unwrap();
        fs::create_dir(project.join("go.mod")).unwrap();

        let storage = Arc::new(SettingsRepository::open(&app_data).await.unwrap());
        let register = |path| {
            let storage = Arc::clone(&storage);
            spawn(async move { storage.projects().register(path).await.unwrap() })
        };
        let first = register(project.clone());
        let second = register(project.join("."));
        let (first_inserted, first) = first.await.unwrap();
        let (second_inserted, second) = second.await.unwrap();
        assert_ne!(first_inserted, second_inserted);
        assert_eq!(first.id, second.id);
        assert_eq!(first.name, "-tools & source");
        assert_eq!(first.root_state, RootState::Available);
        assert_eq!(first.manifests, Some(vec![Manifest::Cargo]));

        drop(storage);
        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = storage.projects();
        let listed = repository.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, first.id);
        assert_eq!(listed[0].created_at, first.created_at);

        let id = Uuid::parse_str(&first.id).unwrap();
        assert_eq!(
            repository.registered_path(id).await.unwrap(),
            project.to_str().unwrap()
        );
        repository.remove(id).await.unwrap();
        assert!(repository.list().await.unwrap().is_empty());
        assert!(matches!(
            repository.remove(id).await,
            Err(ProjectError::NotFound)
        ));
        assert_eq!(
            fs::read_to_string(project.join("Cargo.toml")).unwrap(),
            "fixture"
        );
    });
}

#[test]
fn missing_symlinked_and_replaced_roots_never_inherit_the_grant() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let original = fixture.path().join("project");
        let moved = fixture.path().join("moved");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("package.json"), "original").unwrap();

        let storage = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let repository = storage.projects();
        let (_, saved) = repository.register(original.clone()).await.unwrap();

        fs::rename(&original, &moved).unwrap();
        let missing = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(missing.root_state, RootState::Missing);
        assert_eq!(missing.manifests, None);

        symlink(&moved, &original).unwrap();
        let symlinked = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(symlinked.root_state, RootState::Changed);
        assert_eq!(symlinked.manifests, None);
        assert!(matches!(
            repository.register(original.join("child")).await,
            Err(ProjectError::Root(RootState::Changed))
        ));

        fs::remove_file(&original).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("go.mod"), "replacement").unwrap();
        let changed = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(changed.root_state, RootState::Changed);
        assert_eq!(changed.manifests, None);
        let saved_id = Uuid::parse_str(&saved.id).unwrap();
        assert!(matches!(
            repository.open_registered_root(saved_id).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        assert!(matches!(
            repository.register(original).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        assert_eq!(repository.list().await.unwrap()[0].id, saved.id);
        repository
            .remove(Uuid::parse_str(&saved.id).unwrap())
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(moved.join("package.json")).unwrap(),
            "original"
        );
    });
}

#[test]
fn unsupported_and_denied_paths_do_not_grant_access() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let storage = SettingsRepository::open(&fixture.path().join("app-data"))
            .await
            .unwrap();
        let repository = storage.projects();
        let non_utf8 = fixture.path().join(OsString::from_vec(vec![0xff]));
        fs::create_dir(&non_utf8).unwrap();
        for path in [
            non_utf8,
            PathBuf::from("/"),
            PathBuf::from("relative"),
            fixture.path().join("../unsafe"),
        ] {
            assert!(matches!(
                repository.register(path).await,
                Err(ProjectError::UnsupportedPath)
            ));
        }

        let private = fixture.path().join("private");
        fs::create_dir(&private).unwrap();
        repository.register(private.clone()).await.unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = repository.list().await.unwrap().pop().unwrap();
        let denied_register = repository.register(private.clone()).await;
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(denied.root_state, RootState::Denied);
        assert_eq!(denied.manifests, None);
        assert!(matches!(
            denied_register,
            Err(ProjectError::Root(RootState::Denied))
        ));
    });
}

#[test]
fn btrfs_identity_survives_device_change_and_rejects_mismatched_fsid_subvol_or_unavailable_metadata()
 {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("btrfs-proj");
        fs::create_dir(&project_dir).unwrap();
        fs::write(project_dir.join("Cargo.toml"), "fixture").unwrap();

        let fsid_a = [0x12u8; 16];
        let fsid_b = [0x34u8; 16];
        let (fake_probe, state) = FakeRootProbe::new(
            "46",
            FilesystemProbe::Btrfs {
                fsid: fsid_a,
                subvol_id: 256,
            },
        );
        let probe = Probe::Custom(Arc::new(fake_probe));
        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = ProjectRepository::with_probe(storage.pool(), probe.clone());

        let (inserted, registered) = repository.register(project_dir.clone()).await.unwrap();
        assert!(inserted);
        assert_eq!(registered.root_state, RootState::Available);
        let project_id = Uuid::parse_str(&registered.id).unwrap();

        let stored_before = repository.stored_project(project_id).await.unwrap();
        assert_eq!(stored_before.device(), "46");
        assert!(
            stored_before
                .root_identity()
                .unwrap()
                .starts_with("btrfs:v1:fsid=12121212121212121212121212121212:subvol=256:")
        );

        // Simulated reboot: st_dev changes 46 -> 55 while fsid + subvol + inode + btime stay identical.
        state.lock().unwrap().device_override = Some("55".to_owned());
        let listed = repository.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].root_state, RootState::Available);
        assert_eq!(listed[0].manifests, Some(vec![Manifest::Cargo]));
        assert!(repository.open_registered_root(project_id).await.is_ok());

        let (re_inserted, re_registered) = repository.register(project_dir.clone()).await.unwrap();
        assert!(!re_inserted);
        assert_eq!(re_registered.id, registered.id);
        assert_eq!(re_registered.root_state, RootState::Available);

        // Read/list/open NEVER silently rewrite device or root_identity.
        let stored_after_reboot = repository.stored_project(project_id).await.unwrap();
        assert_eq!(stored_after_reboot.device(), "46");
        assert_eq!(
            stored_after_reboot.root_identity(),
            stored_before.root_identity()
        );

        // Different subvol with identical inode + btime is rejected as Changed.
        // Established Btrfs rows are also ineligible for legacy reverify.
        state.lock().unwrap().fs_probe = FilesystemProbe::Btrfs {
            fsid: fsid_a,
            subvol_id: 257,
        };
        let subvol_changed = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(subvol_changed.root_state, RootState::Changed);
        assert!(!subvol_changed.can_reverify);
        assert!(matches!(
            repository.open_registered_root(project_id).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        assert!(matches!(
            repository.reverify(project_id, project_dir.clone()).await,
            Err(ProjectError::ReverifyIneligible)
        ));

        // Different fsid with identical inode + btime is rejected as Changed.
        state.lock().unwrap().fs_probe = FilesystemProbe::Btrfs {
            fsid: fsid_b,
            subvol_id: 256,
        };
        assert_eq!(
            repository.list().await.unwrap()[0].root_state,
            RootState::Changed
        );
        assert!(matches!(
            repository.open_registered_root(project_id).await,
            Err(ProjectError::Root(RootState::Changed))
        ));

        // Non-Btrfs replacement with identical inode + btime is rejected as Changed.
        state.lock().unwrap().fs_probe = FilesystemProbe::NonBtrfs;
        assert_eq!(
            repository.list().await.unwrap()[0].root_state,
            RootState::Changed
        );

        // Unavailable Btrfs metadata reports RootState::Unavailable and never falls back to inode+btime.
        state.lock().unwrap().fs_probe = FilesystemProbe::BtrfsUnavailable;
        let unavailable = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(unavailable.root_state, RootState::Unavailable);
        assert_eq!(unavailable.manifests, None);
        assert!(matches!(
            repository.open_registered_root(project_id).await,
            Err(ProjectError::Root(RootState::Unavailable))
        ));

        let unavail_dir = fixture.path().join("btrfs-unavail");
        fs::create_dir(&unavail_dir).unwrap();
        assert!(matches!(
            repository.register(unavail_dir).await,
            Err(ProjectError::Root(RootState::Unavailable))
        ));
    });
}

#[test]
fn legacy_reverify_handles_cancel_wrong_folder_replacement_and_in_place_recovery() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("legacy-proj");
        let other_dir = fixture.path().join("other-proj");
        fs::create_dir(&project_dir).unwrap();
        fs::create_dir(&other_dir).unwrap();
        fs::write(project_dir.join("package.json"), "{}").unwrap();

        let fsid = [0xab; 16];
        let (fake_probe, state) = FakeRootProbe::new(
            "46",
            FilesystemProbe::Btrfs {
                fsid,
                subvol_id: 256,
            },
        );
        let probe = Probe::Custom(Arc::new(fake_probe));
        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = ProjectRepository::with_probe(storage.pool(), probe.clone());

        let (_, registered) = repository.register(project_dir.clone()).await.unwrap();
        let project_id = Uuid::parse_str(&registered.id).unwrap();
        repository
            .save_editor_app(project_id, "code.desktop")
            .await
            .unwrap();

        // Simulate legacy v5 row (root_identity IS NULL, device = "46").
        sqlx::query("UPDATE projects SET root_identity = NULL WHERE id = ?")
            .bind(project_id.to_string())
            .execute(storage.pool())
            .await
            .unwrap();

        // Device ID changes on reboot (46 -> 55).
        state.lock().unwrap().device_override = Some("55".to_owned());

        // Legacy row reports Changed + can_reverify: true and NEVER silently updates device or root_identity.
        let legacy_listed = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(legacy_listed.root_state, RootState::Changed);
        assert!(legacy_listed.can_reverify);
        assert!(matches!(
            repository.open_registered_root(project_id).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        let unchanged = repository.stored_project(project_id).await.unwrap();
        assert_eq!(unchanged.device(), "46");
        assert!(unchanged.root_identity().is_none());

        // Wrong folder selection is rejected with ReverifyWrongFolder without touching SQLite.
        assert!(matches!(
            repository.reverify(project_id, other_dir.clone()).await,
            Err(ProjectError::ReverifyWrongFolder { ref expected_path })
                if expected_path == project_dir.to_str().unwrap()
        ));
        let still_unchanged = repository.stored_project(project_id).await.unwrap();
        assert_eq!(still_unchanged.device(), "46");
        assert!(still_unchanged.root_identity().is_none());

        // Replacing the folder with a different directory or symlink sets can_reverify: false and is rejected without touching SQLite.
        let moved = fixture.path().join("moved-proj");
        fs::rename(&project_dir, &moved).unwrap();
        symlink(&moved, &project_dir).unwrap();
        let symlink_listed = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(symlink_listed.root_state, RootState::Changed);
        assert!(!symlink_listed.can_reverify);
        assert!(matches!(
            repository.reverify(project_id, project_dir.clone()).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        fs::remove_file(&project_dir).unwrap();
        fs::create_dir(&project_dir).unwrap();
        let replaced_listed = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(replaced_listed.root_state, RootState::Changed);
        assert!(!replaced_listed.can_reverify);
        assert!(matches!(
            repository.reverify(project_id, project_dir.clone()).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        let still_unchanged = repository.stored_project(project_id).await.unwrap();
        assert_eq!(still_unchanged.device(), "46");
        assert!(still_unchanged.root_identity().is_none());

        // Restore original folder in place and reverify.
        fs::remove_dir(&project_dir).unwrap();
        fs::rename(&moved, &project_dir).unwrap();
        let eligible_again = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(eligible_again.root_state, RootState::Changed);
        assert!(eligible_again.can_reverify);
        let reverified = repository
            .reverify(project_id, project_dir.clone())
            .await
            .unwrap();
        assert_eq!(reverified.id, registered.id);
        assert_eq!(reverified.created_at, registered.created_at);
        assert_eq!(reverified.root_state, RootState::Available);
        assert!(!reverified.can_reverify);
        assert_eq!(reverified.manifests, Some(vec![Manifest::Package]));
        assert!(!repository.list().await.unwrap()[0].can_reverify);

        // Already-reverified row is ineligible for a second reverify.
        assert!(matches!(
            repository.prepare_reverify(project_id).await,
            Err(ProjectError::ReverifyIneligible)
        ));

        // Preserves editor_app_id and updates device + root_identity in place.
        let updated = repository.stored_project(project_id).await.unwrap();
        assert_eq!(updated.device(), "55");
        assert!(
            updated
                .root_identity()
                .unwrap()
                .starts_with("btrfs:v1:fsid=abababababababababababababababab:subvol=256:")
        );
        assert_eq!(
            repository
                .editor_target(project_id)
                .await
                .unwrap()
                .app_id
                .as_deref(),
            Some("code.desktop")
        );

        // Subsequent reboot (st_dev 55 -> 60) stays Available automatically.
        state.lock().unwrap().device_override = Some("60".to_owned());
        let after_reboot = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(after_reboot.root_state, RootState::Available);
        assert!(!after_reboot.can_reverify);
        assert!(repository.open_registered_root(project_id).await.is_ok());
    });
}

#[test]
fn established_posix_identity_remains_unchanged_and_ineligible_for_reverify() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("posix-proj");
        fs::create_dir(&project_dir).unwrap();

        let (fake_probe, state) = FakeRootProbe::new("46", FilesystemProbe::NonBtrfs);
        let probe = Probe::Custom(Arc::new(fake_probe));
        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = ProjectRepository::with_probe(storage.pool(), probe);

        let (_, registered) = repository.register(project_dir.clone()).await.unwrap();
        assert!(!registered.can_reverify);
        let project_id = Uuid::parse_str(&registered.id).unwrap();
        let stored_before = repository.stored_project(project_id).await.unwrap();
        assert!(
            stored_before
                .root_identity()
                .unwrap()
                .starts_with("posix:v1:dev=46:")
        );

        assert!(matches!(
            repository.prepare_reverify(project_id).await,
            Err(ProjectError::ReverifyIneligible)
        ));

        // On non-Btrfs, st_dev change reports Changed with can_reverify: false and never mutates DB.
        state.lock().unwrap().device_override = Some("55".to_owned());
        let listed = repository.list().await.unwrap().pop().unwrap();
        assert_eq!(listed.root_state, RootState::Changed);
        assert!(!listed.can_reverify);
        assert!(matches!(
            repository.prepare_reverify(project_id).await,
            Err(ProjectError::ReverifyIneligible)
        ));
        let stored_after = repository.stored_project(project_id).await.unwrap();
        assert_eq!(stored_after.device(), "46");
        assert_eq!(stored_after.root_identity(), stored_before.root_identity());
    });
}

#[test]
fn concurrent_reverify_conflict_across_two_connections_never_overwrites_newer_data() {
    block_on(async {
        use sqlx::{Connection, SqliteConnection};

        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("concurrent-proj");
        fs::create_dir(&project_dir).unwrap();

        let (fake_probe, state) = FakeRootProbe::new(
            "46",
            FilesystemProbe::Btrfs {
                fsid: [0x77; 16],
                subvol_id: 256,
            },
        );
        let probe = Probe::Custom(Arc::new(fake_probe));
        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = ProjectRepository::with_probe(storage.pool(), probe);

        let (_, registered) = repository.register(project_dir.clone()).await.unwrap();
        let project_id = Uuid::parse_str(&registered.id).unwrap();
        sqlx::query("UPDATE projects SET root_identity = NULL WHERE id = ?")
            .bind(project_id.to_string())
            .execute(storage.pool())
            .await
            .unwrap();
        state.lock().unwrap().device_override = Some("55".to_owned());

        let snapshot = repository.prepare_reverify(project_id).await.unwrap();

        // Second SQLite connection updates the row before commit_reverify runs.
        let db_path = app_data.join("storage/settings.sqlite3");
        let mut conn2 = SqliteConnection::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE projects SET device = '99', root_identity = 'btrfs:v1:newer' WHERE id = ?",
        )
        .bind(project_id.to_string())
        .execute(&mut conn2)
        .await
        .unwrap();
        conn2.close().await.unwrap();

        let conflict = repository.commit_reverify(snapshot, project_dir).await;
        assert!(matches!(conflict, Err(ProjectError::ReverifyConflict)));

        let stored = repository.stored_project(project_id).await.unwrap();
        assert_eq!(stored.device(), "99");
        assert_eq!(stored.root_identity(), Some("btrfs:v1:newer"));
    });
}

#[test]
fn reverify_rejects_fsid_or_subvol_change_while_picker_is_open() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("toctou-proj");
        fs::create_dir(&project_dir).unwrap();

        let fsid_a = [0x11; 16];
        let fsid_b = [0x22; 16];
        let (fake_probe, state) = FakeRootProbe::new(
            "46",
            FilesystemProbe::Btrfs {
                fsid: fsid_a,
                subvol_id: 256,
            },
        );
        let probe = Probe::Custom(Arc::new(fake_probe));
        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = ProjectRepository::with_probe(storage.pool(), probe);

        let (_, registered) = repository.register(project_dir.clone()).await.unwrap();
        let project_id = Uuid::parse_str(&registered.id).unwrap();
        sqlx::query("UPDATE projects SET root_identity = NULL WHERE id = ?")
            .bind(project_id.to_string())
            .execute(storage.pool())
            .await
            .unwrap();
        state.lock().unwrap().device_override = Some("55".to_owned());

        // 1. Subvol changes while picker is open (same inode, btime, st_dev, and fsid).
        let snapshot = repository.prepare_reverify(project_id).await.unwrap();
        state.lock().unwrap().fs_probe = FilesystemProbe::Btrfs {
            fsid: fsid_a,
            subvol_id: 257,
        };
        assert!(matches!(
            repository
                .commit_reverify(snapshot, project_dir.clone())
                .await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        let stored_after_subvol = repository.stored_project(project_id).await.unwrap();
        assert_eq!(stored_after_subvol.device(), "46");
        assert!(stored_after_subvol.root_identity().is_none());

        // 2. Fsid changes while picker is open (same inode, btime, st_dev, and subvol).
        state.lock().unwrap().fs_probe = FilesystemProbe::Btrfs {
            fsid: fsid_a,
            subvol_id: 256,
        };
        let snapshot = repository.prepare_reverify(project_id).await.unwrap();
        state.lock().unwrap().fs_probe = FilesystemProbe::Btrfs {
            fsid: fsid_b,
            subvol_id: 256,
        };
        assert!(matches!(
            repository.commit_reverify(snapshot, project_dir).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        let stored_after_fsid = repository.stored_project(project_id).await.unwrap();
        assert_eq!(stored_after_fsid.device(), "46");
        assert!(stored_after_fsid.root_identity().is_none());
    });
}

#[test]
fn linux_probe_reads_real_btrfs_identity_when_running_on_btrfs() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let root = VerifiedRoot::open_with_probe(manifest_dir, &Probe::Linux).unwrap();
    let fd = root.into_fd();
    let mut statfs_buf = MaybeUninit::<libc::statfs>::zeroed();
    let rc = unsafe { libc::fstatfs(fd.as_raw_fd(), statfs_buf.as_mut_ptr()) };
    assert_eq!(rc, 0);
    let statfs_buf = unsafe { statfs_buf.assume_init() };
    let is_btrfs = statfs_buf.f_type == i64::from(libc::BTRFS_SUPER_MAGIC as u32);
    let reopened = VerifiedRoot::open_with_probe(manifest_dir, &Probe::Linux).unwrap();
    if is_btrfs {
        assert!(
            reopened
                .identity
                .root_identity
                .starts_with("btrfs:v1:fsid=")
        );
    } else {
        assert!(reopened.identity.root_identity.starts_with("posix:v1:dev="));
    }
}

#[test]
fn remove_checked_rejects_service_count_mismatch_and_active_runs_before_cascading() {
    block_on(async {
        let fixture = tempfile::tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("checked-remove-proj");
        fs::create_dir(&project_dir).unwrap();

        let storage = SettingsRepository::open(&app_data).await.unwrap();
        let repository = storage.projects();
        let (_, registered) = repository.register(project_dir).await.unwrap();
        let project_id = Uuid::parse_str(&registered.id).unwrap();

        let service_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO service_definitions (
                id, project_id, name, executable, args_json, relative_cwd,
                approval_digest, approved_at, created_at, updated_at
             ) VALUES (?, ?, 'Web', '/bin/sh', '[]', '', 'digest', 't', 't', 't')",
        )
        .bind(&service_id)
        .bind(project_id.to_string())
        .execute(storage.pool())
        .await
        .unwrap();

        assert_eq!(repository.service_count(project_id).await.unwrap(), 1);

        // 1. Stale service count (concurrent service creation or deletion while confirmation dialog was open).
        assert!(matches!(
            repository.remove_checked(project_id, 0).await,
            Err(ProjectError::RemoveConflict)
        ));
        assert!(matches!(
            repository.remove_checked(project_id, 2).await,
            Err(ProjectError::RemoveConflict)
        ));
        assert_eq!(repository.list().await.unwrap().len(), 1);
        assert_eq!(repository.service_count(project_id).await.unwrap(), 1);

        // 2. Active run in starting/running/stopping blocks remove_checked with RemoveConflict.
        let run_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'starting', '2026-11-25T00:00:00.000Z')",
        )
        .bind(&run_id)
        .bind(&service_id)
        .execute(storage.pool())
        .await
        .unwrap();

        for active_state in ["starting", "running", "stopping"] {
            sqlx::query("UPDATE service_runs SET state = ? WHERE id = ?")
                .bind(active_state)
                .bind(&run_id)
                .execute(storage.pool())
                .await
                .unwrap();
            assert!(
                matches!(
                    repository.remove_checked(project_id, 1).await,
                    Err(ProjectError::RemoveConflict)
                ),
                "remove_checked must reject active state {active_state}"
            );
            assert_eq!(repository.list().await.unwrap().len(), 1);
        }

        // 3. Terminal runs (exited, failed, unknown) allow remove_checked and cascade cleanly.
        sqlx::query("UPDATE service_runs SET state = 'exited' WHERE id = ?")
            .bind(&run_id)
            .execute(storage.pool())
            .await
            .unwrap();
        for terminal_state in ["failed", "unknown"] {
            sqlx::query(
                "INSERT INTO service_runs (id, service_id, state, started_at)
                 VALUES (?, ?, ?, '2026-11-25T00:01:00.000Z')",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&service_id)
            .bind(terminal_state)
            .execute(storage.pool())
            .await
            .unwrap();
        }

        repository.remove_checked(project_id, 1).await.unwrap();
        assert!(repository.list().await.unwrap().is_empty());
        let remaining_services: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM service_definitions")
                .fetch_one(storage.pool())
                .await
                .unwrap();
        let remaining_runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM service_runs")
            .fetch_one(storage.pool())
            .await
            .unwrap();
        assert_eq!(remaining_services, 0);
        assert_eq!(remaining_runs, 0);

        assert!(matches!(
            repository.remove_checked(project_id, 0).await,
            Err(ProjectError::NotFound)
        ));
    });
}
