use std::{
    ffi::OsString,
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{PermissionsExt, symlink},
    },
    sync::Arc,
};

use tauri::async_runtime::{block_on, spawn};

use super::*;
use crate::repositories::settings::SettingsRepository;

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
