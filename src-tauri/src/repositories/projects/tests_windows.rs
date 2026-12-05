use std::{fs, path::PathBuf, process::Command};

use tauri::async_runtime::block_on;
use tempfile::tempdir;
use uuid::Uuid;

use super::{
    Manifest, ProjectError, RootState,
    root::{parse_windows_fs_v1, selected_path},
};
use crate::repositories::settings::SettingsRepository;

#[test]
fn register_persists_ntfs_identity_dedups_case_and_detects_manifests() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("MyProject");
        fs::create_dir(&project_dir).unwrap();
        fs::write(project_dir.join("Cargo.toml"), "[package]\nname='a'\n").unwrap();
        fs::write(project_dir.join("package.json"), "{}").unwrap();
        // A directory named `go.mod` must NOT be reported as a manifest file.
        fs::create_dir(project_dir.join("go.mod")).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (inserted, project) = store
            .projects()
            .register(project_dir.clone())
            .await
            .unwrap();
        assert!(inserted);
        assert_eq!(project.root_state(), RootState::Available);
        let id = Uuid::parse_str(project.id()).unwrap();

        let stored = store.projects().stored_project(id).await.unwrap();
        let identity = stored
            .root_identity()
            .expect("Windows root_identity stored");
        assert!(
            identity.starts_with("ntfs:v1:vol=") || identity.starts_with("refs:v1:vol="),
            "unexpected identity: {identity}"
        );
        assert!(parse_windows_fs_v1(identity).is_some());

        // Case-variant path must canonicalize and deduplicate to the same registered row.
        let lower_variant = PathBuf::from(project_dir.to_string_lossy().to_ascii_lowercase());
        let (inserted_again, duplicate) = store.projects().register(lower_variant).await.unwrap();
        assert!(!inserted_again);
        assert_eq!(duplicate.id(), project.id());

        // Reopen DB (simulated app restart) and verify persistence + manifests.
        store.pool().close().await;
        let reopened = SettingsRepository::open(&app_data).await.unwrap();
        let listed = reopened.projects().list().await.unwrap();
        assert_eq!(listed.len(), 1);
        let listed_json = serde_json::to_value(&listed[0]).unwrap();
        assert_eq!(listed_json["id"], project.id());
        assert_eq!(listed_json["rootState"], "available");
        assert_eq!(listed_json["canReverify"], false);
        assert_eq!(
            listed_json["manifests"],
            serde_json::json!([Manifest::Cargo, Manifest::Package])
        );
        reopened.pool().close().await;
    });
}

#[test]
fn rejects_ntfs_junction_at_leaf_and_ancestor_and_ignores_junction_manifest() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let real_target = fixture.path().join("real-target");
        let nested_child = real_target.join("nested");
        fs::create_dir_all(&nested_child).unwrap();

        let junction = fixture.path().join("linked-root");
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                real_target.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J should succeed");

        let store = SettingsRepository::open(&app_data).await.unwrap();

        // Leaf junction must fail closed with RootState::Changed.
        let leaf_err = store
            .projects()
            .register(junction.clone())
            .await
            .unwrap_err();
        assert!(matches!(leaf_err, ProjectError::Root(RootState::Changed)));

        // Ancestor junction (`linked-root\nested`) must also fail closed.
        let ancestor_err = store
            .projects()
            .register(junction.join("nested"))
            .await
            .unwrap_err();
        assert!(matches!(
            ancestor_err,
            ProjectError::Root(RootState::Changed)
        ));

        // A junction named `pyproject.toml` inside a real project must be ignored.
        let junction_manifest = real_target.join("pyproject.toml");
        let manifest_status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction_manifest.to_str().unwrap(),
                nested_child.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(manifest_status.success());

        let (inserted, registered) = store.projects().register(real_target).await.unwrap();
        assert!(inserted);
        let value = serde_json::to_value(&registered).unwrap();
        assert_eq!(value["manifests"], serde_json::json!([]));
    });
}

#[test]
fn detects_missing_replaced_and_corrupt_identity_root_states() {
    block_on(async {
        let fixture = tempdir().unwrap();
        let app_data = fixture.path().join("app-data");
        let project_dir = fixture.path().join("watched");
        fs::create_dir(&project_dir).unwrap();

        let store = SettingsRepository::open(&app_data).await.unwrap();
        let (_, project) = store
            .projects()
            .register(project_dir.clone())
            .await
            .unwrap();
        let id = Uuid::parse_str(project.id()).unwrap();

        // Remove folder -> Missing.
        fs::remove_dir(&project_dir).unwrap();
        let listed = store.projects().list().await.unwrap();
        assert_eq!(listed[0].root_state(), RootState::Missing);
        assert!(matches!(
            store.projects().open_registered_root(id).await,
            Err(ProjectError::Root(RootState::Missing))
        ));

        // Recreate folder at same path -> new NTFS file ID -> Changed (not eligible for legacy Btrfs reverify).
        fs::create_dir(&project_dir).unwrap();
        let listed = store.projects().list().await.unwrap();
        assert_eq!(listed[0].root_state(), RootState::Changed);
        assert_eq!(
            serde_json::to_value(&listed[0]).unwrap()["canReverify"],
            false
        );
        assert!(matches!(
            store.projects().open_registered_root(id).await,
            Err(ProjectError::Root(RootState::Changed))
        ));
        assert!(matches!(
            store.projects().prepare_reverify(id).await,
            Err(ProjectError::ReverifyIneligible)
        ));

        // Corrupt stored root_identity -> Unavailable.
        sqlx::query("UPDATE projects SET root_identity = 'ntfs:v1:vol=INVALID' WHERE id = ?")
            .bind(id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let listed = store.projects().list().await.unwrap();
        assert_eq!(listed[0].root_state(), RootState::Unavailable);
    });
}

#[test]
fn rejects_unsupported_windows_paths_and_reserved_dos_names() {
    for bad in [
        r"C:\",
        r"c:\",
        r"relative\path",
        r"\\server\share\repo",
        r"\\.\C:\repo",
        r"\\?\C:\repo",
        r"C:\work\..\escape",
        r"C:\work\trailing-dot.",
        r"C:\work\trailing-space ",
        r"C:\work\CON",
        r"C:\work\nul.txt",
        r"C:\work\COM1",
        r"C:\work\lpt9.json",
        r"C:\work\stream:alt",
        "C:\\work\\nul\0byte",
    ] {
        assert!(
            matches!(
                selected_path(std::path::Path::new(bad)),
                Err(ProjectError::UnsupportedPath)
            ),
            "expected UnsupportedPath for {bad:?}"
        );
    }
}

#[test]
fn parse_windows_fs_v1_validates_strict_format() {
    let valid_ntfs =
        "ntfs:v1:vol=0123456789abcdef:id=00112233445566778899aabbccddeeff:btime=133700000000000000";
    let parsed = parse_windows_fs_v1(valid_ntfs).unwrap();
    assert_eq!(parsed.scheme, "ntfs");
    assert_eq!(parsed.vol_hex, "0123456789abcdef");
    assert_eq!(parsed.id_hex, "00112233445566778899aabbccddeeff");
    assert_eq!(parsed.birth_time, Some("133700000000000000"));

    let valid_refs_none =
        "refs:v1:vol=fedcba9876543210:id=ffeeddccbbaa99887766554433221100:btime=none";
    let parsed_refs = parse_windows_fs_v1(valid_refs_none).unwrap();
    assert_eq!(parsed_refs.scheme, "refs");
    assert_eq!(parsed_refs.birth_time, None);

    for bad in [
        "btrfs:v1:fsid=00000000000000000000000000000000:subvol=256:ino=1:btime=none",
        "ntfs:v1:vol=0123456789ABCDEF:id=00112233445566778899aabbccddeeff:btime=none",
        "ntfs:v1:vol=01234567:id=00112233445566778899aabbccddeeff:btime=none",
        "ntfs:v1:vol=0123456789abcdef:id=001122:btime=none",
        "ntfs:v1:vol=0123456789abcdef:id=00112233445566778899aabbccddeeff:btime=-1",
        "ntfs:v1:vol=0123456789abcdef:id=00112233445566778899aabbccddeeff:btime=",
        "ntfs:v1:vol=0123456789abcdef:id=00112233445566778899aabbccddeeff:btime=123:extra",
    ] {
        assert!(parse_windows_fs_v1(bad).is_none(), "should reject {bad:?}");
    }
}
