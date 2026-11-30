use super::*;

const STAGED_FILE: &str = "contents";

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct BackupRecord {
    id: String,
    target: String,
    original_path: String,
    backup_path: String,
    checksum: String,
    size_bytes: i64,
}

pub(crate) async fn lookup_backup(
    pool: &SqlitePool,
    id: Uuid,
) -> Result<BackupRecord, DotfileError> {
    sqlx::query_as("SELECT id, target, original_path, backup_path, checksum, size_bytes FROM config_backups WHERE id = ?")
        .bind(id.to_string()).fetch_optional(pool).await.map_err(|_| DotfileError::Storage)?
        .ok_or(DotfileError::BackupMissing)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestorePreview {
    revision: String,
    current: Option<DotfilePreview>,
    backup: DotfilePreview,
    already_matches: bool,
}

#[derive(Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum RestoreResult {
    Cancelled,
    Unchanged,
    Restored {
        sha256: String,
        safety_backup: Option<ConfigBackup>,
    },
    Unverified {
        recovery_path: Option<String>,
        safety_backup: Option<ConfigBackup>,
    },
}

pub(crate) struct PreparedRestore {
    root: PathBuf,
    data: PathBuf,
    record: BackupRecord,
    target: DotfileTarget,
    parent_identity: (u64, u64),
    current: Option<SourceSnapshot>,
    contents: Vec<u8>,
}

impl PreparedRestore {
    pub(crate) fn inspect(
        root: PathBuf,
        data: PathBuf,
        record: BackupRecord,
    ) -> Result<Self, DotfileError> {
        let target = match record.target.as_str() {
            "niri" => DotfileTarget::Niri,
            "foot" => DotfileTarget::Foot,
            _ => return Err(DotfileError::BackupInvalid),
        };
        let location = ConfigLocation::open(&root, target, OFlags::PATH)?;
        if location.path.to_str() != Some(record.original_path.as_str()) {
            return Err(DotfileError::UnsafePath);
        }
        let parent_identity = descriptor_identity(&location.parent)?;
        let current = optional_snapshot(&location)?;
        let contents = read_backup(&data, &record)?;
        Ok(Self {
            root,
            data,
            record,
            target,
            parent_identity,
            current,
            contents,
        })
    }

    fn revision(&self) -> String {
        let current = self
            .current
            .as_ref()
            .map(|source| (&source.identity, &source.checksum));
        checksum(
            format!(
                "devos-restore-v1:{:?}:{:?}:{:?}:{:?}",
                self.record.id, self.record.checksum, self.parent_identity, current
            )
            .as_bytes(),
        )
    }

    pub(crate) fn matches_revision(&self, expected: &str) -> bool {
        self.revision() == expected
    }

    pub(crate) fn already_matches(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|source| source.checksum == self.record.checksum)
    }

    pub(crate) fn preview(self) -> RestorePreview {
        RestorePreview {
            revision: self.revision(),
            already_matches: self.already_matches(),
            backup: preview_bytes(
                self.target,
                self.display_path(),
                self.record.checksum,
                &self.contents,
            ),
            current: self.current.map(SourceSnapshot::preview),
        }
    }

    pub(crate) fn display_path(&self) -> String {
        display_text(&self.record.original_path)
    }

    pub(crate) fn target_exists(&self) -> bool {
        self.current.is_some()
    }

    pub(crate) fn recheck(self, expected: &str) -> Result<Self, DotfileError> {
        let prepared = Self::inspect(self.root, self.data, self.record)?;
        if !prepared.matches_revision(expected) {
            return Err(DotfileError::Changed);
        }
        Ok(prepared)
    }

    pub(crate) async fn restore(
        self,
        pool: &SqlitePool,
        writes: &Arc<DotfileWriteGate>,
    ) -> Result<RestoreResult, DotfileError> {
        if self.already_matches() {
            return Ok(RestoreResult::Unchanged);
        }
        let safety_backup = match &self.current {
            Some(source) => {
                Some(create_backup(pool, self.data.clone(), source.clone(), writes).await?)
            }
            None => None,
        };
        let writes = writes.clone();
        tauri::async_runtime::spawn_blocking(move || self.publish(safety_backup, &writes))
            .await
            .map_err(|_| DotfileError::Storage)?
    }

    fn publish(
        self,
        safety_backup: Option<ConfigBackup>,
        writes: &DotfileWriteGate,
    ) -> Result<RestoreResult, DotfileError> {
        writes.check_publication()?;
        let location = ConfigLocation::open(&self.root, self.target, OFlags::RDONLY)?;
        self.check_location(&location)?;
        let access = self.current.as_ref().map(|source| &source.identity.access);
        let (mut stage, staged_identity) =
            StagedRestore::prepare(&location.parent, &self.contents, access)?;
        // Reopen from the configured root to detect a replaced parent before publishing.
        let live = ConfigLocation::open(&self.root, self.target, OFlags::PATH)?;
        self.check_location(&live)?;
        let flags = if self.current.is_some() {
            fs::RenameFlags::EXCHANGE
        } else {
            fs::RenameFlags::NOREPLACE
        };
        writes.check_publication()?;
        fs::renameat_with(
            &stage.directory,
            STAGED_FILE,
            &location.parent,
            location.filename,
            flags,
        )
        .map_err(|error| match error {
            Errno::EXIST | Errno::NOENT => DotfileError::Changed,
            _ => error.into(),
        })?;

        // With EXCHANGE, preserve the displaced inode until both sides of the exchange are verified.
        stage.preserve = self.current.is_some();
        let displaced_matches = self.current.as_ref().is_none_or(|before| {
            read_regular(&stage.directory, STAGED_FILE).is_ok_and(|(identity, bytes)| {
                // The exchange itself updates ctime. Identity, permissions, mtime and bytes must match.
                (
                    identity.device,
                    identity.inode,
                    &identity.access,
                    identity.modified,
                ) == (
                    before.identity.device,
                    before.identity.inode,
                    &before.identity.access,
                    before.identity.modified,
                ) && bytes == before.bytes
            })
        });
        let installed_matches = ConfigLocation::open(&self.root, self.target, OFlags::PATH)
            .and_then(|live| {
                if descriptor_identity(&live.parent)? != self.parent_identity {
                    return Err(DotfileError::Changed);
                }
                live.snapshot()
            })
            .is_ok_and(|installed| {
                installed.checksum == self.record.checksum
                    && installed.identity.device == staged_identity.device
                    && installed.identity.inode == staged_identity.inode
                    && installed.identity.access == staged_identity.access
            });
        let durable = fs::fsync(&stage.directory).is_ok() && fs::fsync(&location.parent).is_ok();
        if !displaced_matches || !installed_matches || !durable {
            let recovery_path = if stage.preserve {
                std::fs::read_link(format!("/proc/self/fd/{}", stage.directory.as_raw_fd()))
                    .ok()
                    .map(|directory| display_text(&directory.join(STAGED_FILE).to_string_lossy()))
            } else {
                None
            };
            return Ok(RestoreResult::Unverified {
                recovery_path,
                safety_backup,
            });
        }
        stage.preserve = false;
        Ok(RestoreResult::Restored {
            sha256: self.record.checksum,
            safety_backup,
        })
    }

    fn check_location(&self, location: &ConfigLocation) -> Result<(), DotfileError> {
        if descriptor_identity(&location.parent)? != self.parent_identity {
            return Err(DotfileError::Changed);
        }
        let live = optional_snapshot(location)?;
        match (&self.current, &live) {
            (None, None) => Ok(()),
            (Some(before), Some(now))
                if before.identity == now.identity && before.checksum == now.checksum =>
            {
                Ok(())
            }
            _ => Err(DotfileError::Changed),
        }
    }
}

fn optional_snapshot(location: &ConfigLocation) -> Result<Option<SourceSnapshot>, DotfileError> {
    match location.snapshot() {
        Ok(source) => Ok(Some(source)),
        Err(DotfileError::Missing) => Ok(None),
        Err(error) => Err(error),
    }
}

fn descriptor_identity(fd: &OwnedFd) -> Result<(u64, u64), DotfileError> {
    let stat = fs::fstat(fd)?;
    Ok((stat.st_dev, stat.st_ino))
}

fn read_backup(data: &Path, record: &BackupRecord) -> Result<Vec<u8>, DotfileError> {
    let filename = format!("{}.backup", record.id);
    if Uuid::parse_str(&record.id).is_err()
        || record.backup_path != format!("{BACKUP_DIRECTORY}/{filename}")
    {
        return Err(DotfileError::BackupInvalid);
    }
    let storage = absolute_directory(&data.join("storage"), OFlags::PATH)?;
    verify_directory(&storage, true)?;
    let directory = fs::openat2(
        &storage,
        BACKUP_DIRECTORY,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        CONFINED,
    )?;
    verify_directory(&directory, true)?;
    let (identity, bytes) = read_regular(&directory, &filename).map_err(|error| match error {
        DotfileError::Missing => DotfileError::BackupMissing,
        DotfileError::PermissionDenied => DotfileError::PermissionDenied,
        _ => DotfileError::BackupInvalid,
    })?;
    if identity.access.mode != 0o600
        || identity.size != record.size_bytes
        || checksum(&bytes) != record.checksum
    {
        return Err(DotfileError::BackupInvalid);
    }
    validate_text(&bytes).map_err(|_| DotfileError::BackupInvalid)?;
    Ok(bytes)
}

struct StagedRestore<'a> {
    parent: &'a OwnedFd,
    directory: OwnedFd,
    name: String,
    preserve: bool,
}

impl<'a> StagedRestore<'a> {
    fn prepare(
        parent: &'a OwnedFd,
        contents: &[u8],
        access: Option<&FileAccess>,
    ) -> Result<(Self, SourceIdentity), DotfileError> {
        let name = format!(".devos-restore-{}", Uuid::new_v4());
        fs::mkdirat(parent, name.as_str(), Mode::RWXU)?;
        let directory = match fs::openat2(
            parent,
            name.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            CONFINED,
        ) {
            Ok(directory) => directory,
            Err(error) => {
                let _ = fs::unlinkat(parent, name.as_str(), fs::AtFlags::REMOVEDIR);
                return Err(error.into());
            }
        };
        let stage = Self {
            parent,
            directory,
            name,
            preserve: false,
        };
        fs::fchmod(&stage.directory, Mode::RWXU)?;
        verify_directory(&stage.directory, true)?;
        let mut file = File::from(fs::openat(
            &stage.directory,
            STAGED_FILE,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        file.write_all(contents)?;
        let stat = fs::fstat(&file)?;
        let private = FileAccess {
            gid: stat.st_gid,
            mode: 0o600,
            acl: None,
        };
        let expected = access.unwrap_or(&private);
        expected.apply(&file, &stat)?;
        file.sync_all()?;
        let identity = SourceIdentity::read(&file, fs::fstat(&file)?)?;
        if &identity.access != expected {
            return Err(DotfileError::AccessPolicy);
        }
        fs::fsync(&stage.directory)?;
        fs::fsync(parent)?;
        Ok((stage, identity))
    }
}

impl FileAccess {
    fn apply(&self, file: &File, stat: &fs::Stat) -> Result<(), DotfileError> {
        // Special permission bits are outside the configuration-file restore policy.
        if self.mode & !0o777 != 0 {
            return Err(DotfileError::AccessPolicy);
        }
        if self.gid != stat.st_gid {
            fs::fchown(file, None, Some(rustix::process::Gid::from_raw(self.gid)))
                .map_err(|_| DotfileError::AccessPolicy)?;
        }
        if let Some(acl) = &self.acl {
            fs::fsetxattr(file, ACCESS_ACL, acl, fs::XattrFlags::empty())
                .map_err(|_| DotfileError::AccessPolicy)?;
        } else {
            match fs::fremovexattr(file, ACCESS_ACL) {
                Ok(()) | Err(Errno::NODATA | Errno::OPNOTSUPP) => (),
                Err(_) => return Err(DotfileError::AccessPolicy),
            }
        }
        fs::fchmod(file, Mode::from_bits_truncate(self.mode))
            .map_err(|_| DotfileError::AccessPolicy)
    }
}

impl Drop for StagedRestore<'_> {
    fn drop(&mut self) {
        if !self.preserve {
            let _ = fs::unlinkat(&self.directory, STAGED_FILE, fs::AtFlags::empty());
            let _ = fs::unlinkat(self.parent, self.name.as_str(), fs::AtFlags::REMOVEDIR);
            let _ = fs::fsync(self.parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::settings::SettingsRepository;
    use std::{
        fs as disk,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    fn named_user_acl(named_mode: u16) -> Vec<u8> {
        let mut acl = 2_u32.to_le_bytes().to_vec();
        for (tag, mode, id) in [
            (1_u16, 6_u16, u32::MAX),            // Owning user
            (2, named_mode, geteuid().as_raw()), // Named user (mapped in user namespaces)
            (4, 0, u32::MAX),                    // Owning group
            (16, 4, u32::MAX),                   // Group class mask
            (32, 0, u32::MAX),                   // Others
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(mode.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        acl
    }

    fn write_private_file(path: &Path, bytes: &[u8]) {
        disk::write(path, bytes).unwrap();
        disk::set_permissions(path, disk::Permissions::from_mode(0o600)).unwrap();
    }

    async fn setup() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        SettingsRepository,
        ConfigBackup,
    ) {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("config");
        disk::create_dir_all(root.join("niri")).unwrap();
        disk::set_permissions(&root, disk::Permissions::from_mode(0o755)).unwrap();
        disk::set_permissions(root.join("niri"), disk::Permissions::from_mode(0o755)).unwrap();
        write_private_file(&root.join("niri/config.kdl"), b"// archived\r\n");
        let data = fixture.path().join("data");
        let store = SettingsRepository::open(&data).await.unwrap();
        let backup = create_backup(
            store.pool(),
            data.clone(),
            read_source(&root, DotfileTarget::Niri).unwrap(),
            &Arc::default(),
        )
        .await
        .unwrap();
        (fixture, root, data, store, backup)
    }

    async fn record(store: &SettingsRepository, backup: &ConfigBackup) -> BackupRecord {
        lookup_backup(store.pool(), Uuid::parse_str(&backup.id).unwrap())
            .await
            .unwrap()
    }

    #[test]
    fn restore_existing_file_checks_bytes_preserves_mode_and_saves_original() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, backup) = setup().await;
            let live = root.join("niri/config.kdl");
            disk::write(&live, b"// newer\n").unwrap();
            disk::set_permissions(&live, disk::Permissions::from_mode(0o640)).unwrap();
            let prepared =
                PreparedRestore::inspect(root, data.clone(), record(&store, &backup).await)
                    .unwrap();
            let RestoreResult::Restored {
                sha256,
                safety_backup: Some(safety),
            } = prepared
                .restore(store.pool(), &Arc::default())
                .await
                .unwrap()
            else {
                panic!("expected verified restore with safety backup");
            };
            assert_eq!(sha256, backup.sha256);
            assert_eq!(disk::read(&live).unwrap(), b"// archived\r\n");
            assert_eq!(
                disk::metadata(&live).unwrap().permissions().mode() & 0o777,
                0o640
            );
            assert_eq!(
                disk::read(data.join(format!("storage/config-backups/{}.backup", safety.id)))
                    .unwrap(),
                b"// newer\n"
            );
            assert_eq!(list_backups(store.pool()).await.unwrap().len(), 2);
            assert_eq!(disk::read_dir(live.parent().unwrap()).unwrap().count(), 1);
        });
    }

    #[test]
    fn restore_preserves_existing_group_and_acl_instead_of_inheriting_parent_acl() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, backup) = setup().await;
            let live = root.join("niri/config.kdl");
            let parent = File::open(live.parent().unwrap()).unwrap();
            let inherited_acl = named_user_acl(4);
            fs::fsetxattr(
                &parent,
                "system.posix_acl_default",
                &inherited_acl,
                fs::XattrFlags::empty(),
            )
            .unwrap();
            let live_acl = named_user_acl(0);
            let entry = record(&store, &backup).await;
            for acl in [Some(&live_acl), None] {
                disk::write(&live, b"// newer\n").unwrap();
                let target = File::open(&live).unwrap();
                if let Some(acl) = acl {
                    fs::fsetxattr(&target, ACCESS_ACL, acl, fs::XattrFlags::empty()).unwrap();
                } else {
                    fs::fremovexattr(&target, ACCESS_ACL).unwrap();
                }
                fs::fchmod(&target, Mode::RUSR | Mode::WUSR | Mode::RGRP).unwrap();
                let before = disk::metadata(&live).unwrap();
                let prepared =
                    PreparedRestore::inspect(root.clone(), data.clone(), entry.clone()).unwrap();
                assert!(matches!(
                    prepared
                        .restore(store.pool(), &Arc::default())
                        .await
                        .unwrap(),
                    RestoreResult::Restored { .. }
                ));
                let installed = File::open(&live).unwrap();
                let policy = FileAccess::read(&installed, &fs::fstat(&installed).unwrap()).unwrap();
                assert_eq!(policy.gid, before.gid());
                assert_eq!(policy.mode, 0o640);
                assert_eq!(policy.acl.as_ref(), acl);
                assert_eq!(disk::read(&live).unwrap(), b"// archived\r\n");
            }
        });
    }

    #[test]
    fn staged_restore_reproduces_the_requested_group_or_refuses_to_publish() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fs::open(
            fixture.path(),
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .unwrap();
        let access = FileAccess {
            gid: fs::fstat(&parent).unwrap().st_gid ^ (1 << 20),
            mode: 0o640,
            acl: None,
        };
        match StagedRestore::prepare(&parent, b"// fixture", Some(&access)) {
            Ok((_stage, identity)) => assert_eq!(identity.access, access),
            Err(error) => assert_eq!(error, DotfileError::AccessPolicy),
        }
        assert_eq!(disk::read_dir(fixture.path()).unwrap().count(), 0);
    }

    #[test]
    fn restore_comparison_masks_credentials_in_current_and_archived_kdl() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, _) = setup().await;
            let live = root.join("niri/config.kdl");
            let archived = b"environment { API_KEY \"archived-value\"; }\n";
            disk::write(&live, archived).unwrap();
            let backup = create_backup(
                store.pool(),
                data.clone(),
                read_source(&root, DotfileTarget::Niri).unwrap(),
                &Arc::default(),
            )
            .await
            .unwrap();
            disk::write(&live, b"environment { API_KEY \"current-value\"; }\n").unwrap();
            let entry = record(&store, &backup).await;
            assert_eq!(
                disk::read(data.join("storage").join(&entry.backup_path)).unwrap(),
                archived
            );
            let preview = PreparedRestore::inspect(root, data, entry)
                .unwrap()
                .preview();
            for comparison in [preview.current.unwrap(), preview.backup] {
                assert!(comparison.redacted);
                assert!(comparison.content.contains("API_KEY \"[REDACTED]\""));
                assert!(!comparison.content.contains("-value"));
            }
        });
    }

    #[test]
    fn missing_file_is_recreated_and_a_newly_appearing_file_is_preserved() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, backup) = setup().await;
            let live = root.join("niri/config.kdl");
            disk::remove_file(&live).unwrap();
            let prepared =
                PreparedRestore::inspect(root.clone(), data.clone(), record(&store, &backup).await)
                    .unwrap();
            write_private_file(&live, b"// appeared\n");
            assert!(matches!(
                prepared.restore(store.pool(), &Arc::default()).await,
                Err(DotfileError::Changed)
            ));
            assert_eq!(disk::read(&live).unwrap(), b"// appeared\n");
            disk::remove_file(&live).unwrap();
            let prepared =
                PreparedRestore::inspect(root, data, record(&store, &backup).await).unwrap();
            assert!(matches!(
                prepared
                    .restore(store.pool(), &Arc::default())
                    .await
                    .unwrap(),
                RestoreResult::Restored {
                    safety_backup: None,
                    ..
                }
            ));
            assert_eq!(disk::read(&live).unwrap(), b"// archived\r\n");
            assert_eq!(
                disk::metadata(&live).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(list_backups(store.pool()).await.unwrap().len(), 1);
        });
    }

    #[test]
    fn shutdown_prevents_a_pending_restore_from_publishing() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, backup) = setup().await;
            let live = root.join("niri/config.kdl");
            disk::remove_file(&live).unwrap();
            let prepared =
                PreparedRestore::inspect(root, data, record(&store, &backup).await).unwrap();
            let writes = Arc::new(DotfileWriteGate::default());
            writes.prepare_to_close().await;
            assert!(matches!(
                prepared.restore(store.pool(), &writes).await,
                Err(DotfileError::Closing)
            ));
            assert!(!live.exists());
            assert_eq!(list_backups(store.pool()).await.unwrap().len(), 1);
        });
    }

    #[test]
    fn restore_rejects_corrupted_backup_and_origin_outside_config_root() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, backup) = setup().await;
            let mut entry = record(&store, &backup).await;
            entry.original_path = "/tmp/other/niri/config.kdl".into();
            assert!(matches!(
                PreparedRestore::inspect(root.clone(), data.clone(), entry),
                Err(DotfileError::UnsafePath)
            ));
            let entry = record(&store, &backup).await;
            disk::write(
                data.join("storage").join(&entry.backup_path),
                b"// modified\r\n",
            )
            .unwrap();
            assert!(matches!(
                PreparedRestore::inspect(root.clone(), data, entry),
                Err(DotfileError::BackupInvalid)
            ));
            assert_eq!(
                disk::read(root.join("niri/config.kdl")).unwrap(),
                b"// archived\r\n"
            );
        });
    }

    #[test]
    fn restore_preview_binds_target_inode_and_identical_files_are_unchanged() {
        tauri::async_runtime::block_on(async {
            let (_fixture, root, data, store, backup) = setup().await;
            let entry = record(&store, &backup).await;
            let prepared =
                PreparedRestore::inspect(root.clone(), data.clone(), entry.clone()).unwrap();
            let expected = prepared.revision();
            let live = root.join("niri/config.kdl");
            write_private_file(&live.with_extension("replacement"), b"// archived\r\n");
            disk::rename(live.with_extension("replacement"), &live).unwrap();
            assert!(matches!(
                prepared.recheck(&expected),
                Err(DotfileError::Changed)
            ));
            let prepared = PreparedRestore::inspect(root, data, entry).unwrap();
            assert!(matches!(
                prepared
                    .restore(store.pool(), &Arc::default())
                    .await
                    .unwrap(),
                RestoreResult::Unchanged
            ));
            assert_eq!(list_backups(store.pool()).await.unwrap().len(), 1);
        });
    }
}
