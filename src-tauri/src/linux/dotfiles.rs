use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rustix::{
    fs::{self, CWD, FileType, Mode, OFlags, ResolveFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use uuid::Uuid;

use crate::{
    repositories::services::validation::{display_text, has_forbidden_control_or_bidi},
    services::logs::{redact_log_line, sanitize_log_line},
};

use super::sampled_at;

mod niri_preview;
pub(crate) mod restore;

const MAX_BYTES: usize = 128 * 1024;
const HISTORY_LIMIT: i64 = 50;
const BACKUP_DIRECTORY: &str = "config-backups";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const CONFINED: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

pub(crate) struct DotfileWriteGate {
    slot: Arc<Semaphore>,
    closing: AtomicBool,
}

impl Default for DotfileWriteGate {
    fn default() -> Self {
        Self {
            slot: Arc::new(Semaphore::new(1)),
            closing: AtomicBool::new(false),
        }
    }
}

impl DotfileWriteGate {
    pub(crate) fn try_admit(&self) -> Option<OwnedSemaphorePermit> {
        let permit = self.slot.clone().try_acquire_owned().ok()?;
        self.check_publication().ok()?;
        Some(permit)
    }

    pub(crate) async fn prepare_to_close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        // Give already-started publication and its verification a bounded chance to finish.
        let _ = timeout(SHUTDOWN_GRACE, self.slot.acquire()).await;
    }

    pub(crate) fn reopen(&self) {
        self.closing.store(false, Ordering::SeqCst);
    }

    fn check_publication(&self) -> Result<(), DotfileError> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(DotfileError::Closing);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DotfileTarget {
    Niri,
    Foot,
}

impl DotfileTarget {
    fn relative_path(self) -> &'static str {
        match self {
            Self::Niri => "niri/config.kdl",
            Self::Foot => "foot/foot.ini",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Niri => "niri",
            Self::Foot => "foot",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DotfileError {
    Unavailable,
    Missing,
    PermissionDenied,
    UnsafePath,
    TooLarge,
    InvalidText,
    Changed,
    Storage,
    BackupMissing,
    BackupInvalid,
    AccessPolicy,
    Closing,
}

impl From<Errno> for DotfileError {
    fn from(error: Errno) -> Self {
        match error {
            Errno::NOENT => Self::Missing,
            Errno::ACCESS | Errno::PERM => Self::PermissionDenied,
            Errno::LOOP | Errno::XDEV | Errno::NOTDIR => Self::UnsafePath,
            _ => Self::Unavailable,
        }
    }
}

impl From<io::Error> for DotfileError {
    fn from(error: io::Error) -> Self {
        error
            .raw_os_error()
            .map(Errno::from_raw_os_error)
            .map(Self::from)
            .unwrap_or(Self::Unavailable)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DotfilePreview {
    path: String,
    sha256: String,
    size_bytes: usize,
    content: String,
    redacted: bool,
    truncated: bool,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigBackup {
    id: String,
    target: String,
    original_path: String,
    sha256: String,
    size_bytes: i64,
    created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceIdentity {
    device: u64,
    inode: u64,
    modified: (i64, u64),
    changed: (i64, u64),
    size: i64,
    access: FileAccess,
}

const ACCESS_ACL: &str = "system.posix_acl_access";

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileAccess {
    gid: u32,
    mode: u32,
    acl: Option<Vec<u8>>,
}

impl FileAccess {
    fn read(file: &File, stat: &fs::Stat) -> Result<Self, DotfileError> {
        // Linux caps extended attributes at 64 KiB.
        let mut bytes = vec![0; 64 * 1024];
        let acl = match fs::fgetxattr(file, ACCESS_ACL, bytes.as_mut_slice()) {
            Ok(size) => {
                bytes.truncate(size);
                Some(bytes)
            }
            Err(Errno::NODATA | Errno::OPNOTSUPP) => None,
            Err(_) => return Err(DotfileError::AccessPolicy),
        };
        Ok(Self {
            gid: stat.st_gid,
            mode: stat.st_mode & 0o7777,
            acl,
        })
    }
}

impl SourceIdentity {
    fn validate(stat: &fs::Stat) -> Result<(), DotfileError> {
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
            return Err(DotfileError::UnsafePath);
        }
        if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o022 != 0 {
            return Err(DotfileError::PermissionDenied);
        }
        if stat.st_size < 0 || stat.st_size as u64 > MAX_BYTES as u64 {
            return Err(DotfileError::TooLarge);
        }
        Ok(())
    }

    fn read(input: &File, stat: fs::Stat) -> Result<Self, DotfileError> {
        Self::validate(&stat)?;
        Ok(Self {
            device: stat.st_dev,
            inode: stat.st_ino,
            modified: (stat.st_mtime, stat.st_mtime_nsec),
            changed: (stat.st_ctime, stat.st_ctime_nsec),
            size: stat.st_size,
            access: FileAccess::read(input, &stat)?,
        })
    }

    fn matches_stat(&self, stat: fs::Stat) -> bool {
        Self::validate(&stat).is_ok()
            && (stat.st_dev, stat.st_ino) == (self.device, self.inode)
            && (stat.st_mtime, stat.st_mtime_nsec) == self.modified
            && (stat.st_ctime, stat.st_ctime_nsec) == self.changed
            && stat.st_size == self.size
            && stat.st_gid == self.access.gid
            && stat.st_mode & 0o7777 == self.access.mode
    }
}

#[derive(Clone)]
pub(crate) struct SourceSnapshot {
    target: DotfileTarget,
    path: PathBuf,
    identity: SourceIdentity,
    bytes: Vec<u8>,
    checksum: String,
}

pub(crate) fn config_root() -> Result<PathBuf, DotfileError> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
        .ok_or(DotfileError::Unavailable)
}

fn absolute_directory(path: &Path, flags: OFlags) -> Result<OwnedFd, DotfileError> {
    if !path.is_absolute()
        || path == Path::new("/")
        || path.components().any(|comp| comp == Component::ParentDir)
        || path.to_str().is_none_or(has_forbidden_control_or_bidi)
    {
        return Err(DotfileError::UnsafePath);
    }
    Ok(fs::openat2(
        CWD,
        path,
        flags | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?)
}

fn verify_directory(fd: &OwnedFd, private: bool) -> Result<(), DotfileError> {
    let stat = fs::fstat(fd)?;
    if stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o022 != 0
        || (private && stat.st_mode & 0o777 != 0o700)
    {
        return Err(DotfileError::PermissionDenied);
    }
    Ok(())
}

pub(crate) fn read_source(
    root: &Path,
    target: DotfileTarget,
) -> Result<SourceSnapshot, DotfileError> {
    ConfigLocation::open(root, target, OFlags::PATH)?.snapshot()
}

struct ConfigLocation {
    directory: OwnedFd,
    parent: OwnedFd,
    filename: &'static str,
    path: PathBuf,
    target: DotfileTarget,
}

impl ConfigLocation {
    fn open(root: &Path, target: DotfileTarget, mode: OFlags) -> Result<Self, DotfileError> {
        let directory = absolute_directory(root, OFlags::PATH)?;
        verify_directory(&directory, false)?;
        let relative = target.relative_path();
        let (parent, filename) = relative
            .split_once('/')
            .expect("each target has a directory");
        let parent = fs::openat2(
            &directory,
            parent,
            mode | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            CONFINED,
        )?;
        verify_directory(&parent, false)?;
        Ok(Self {
            directory,
            parent,
            filename,
            path: root.join(relative),
            target,
        })
    }

    fn snapshot(&self) -> Result<SourceSnapshot, DotfileError> {
        let (identity, bytes) = read_regular(&self.parent, self.filename)?;
        let live = fs::openat2(
            &self.directory,
            self.target.relative_path(),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            CONFINED,
        )?;
        if !identity.matches_stat(fs::fstat(live)?) {
            return Err(DotfileError::Changed);
        }
        validate_text(&bytes)?;
        let checksum = checksum(&bytes);
        Ok(SourceSnapshot {
            target: self.target,
            path: self.path.clone(),
            identity,
            bytes,
            checksum,
        })
    }
}

fn read_regular(
    directory: &OwnedFd,
    name: &str,
) -> Result<(SourceIdentity, Vec<u8>), DotfileError> {
    let source = fs::openat2(
        directory,
        name,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        CONFINED,
    )?;
    let stat = fs::fstat(&source)?;
    SourceIdentity::validate(&stat)?;
    // Reopen the pinned regular inode rather than resolving the source path a second time for I/O.
    let input = File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
    let identity = SourceIdentity::read(&input, stat)?;
    let mut bytes = Vec::new();
    input.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(DotfileError::TooLarge);
    }
    if !identity.matches_stat(fs::fstat(&source)?) || bytes.len() as i64 != identity.size {
        return Err(DotfileError::Changed);
    }
    Ok((identity, bytes))
}

fn validate_text(bytes: &[u8]) -> Result<(), DotfileError> {
    let text = std::str::from_utf8(bytes).map_err(|_| DotfileError::InvalidText)?;
    if text
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r'))
    {
        return Err(DotfileError::InvalidText);
    }
    Ok(())
}

fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn preview_bytes(
    target: DotfileTarget,
    path: String,
    sha256: String,
    bytes: &[u8],
) -> DotfilePreview {
    let text = std::str::from_utf8(bytes).expect("source bytes were verified UTF-8");
    let (text, mut redacted) = match target {
        DotfileTarget::Niri => niri_preview::mask_credentials(text),
        DotfileTarget::Foot => (text.into(), false),
    };
    let mut content = String::new();
    let mut in_pem = false;
    for line in text.split_inclusive('\n') {
        let ending = if line.ends_with('\n') { "\n" } else { "" };
        let (line, changed) = redact_log_line(
            &sanitize_log_line(line.trim_end_matches(['\r', '\n'])),
            &mut in_pem,
        );
        content.push_str(&line);
        content.push_str(ending);
        redacted |= changed;
    }
    let truncated = content.len() > MAX_BYTES;
    content.truncate(content.floor_char_boundary(MAX_BYTES.min(content.len())));
    DotfilePreview {
        path,
        sha256,
        size_bytes: bytes.len(),
        content,
        redacted,
        truncated,
    }
}

impl SourceSnapshot {
    pub(crate) fn preview(self) -> DotfilePreview {
        preview_bytes(self.target, self.display_path(), self.checksum, &self.bytes)
    }

    pub(crate) fn display_path(&self) -> String {
        display_text(self.path.to_str().expect("validated UTF-8 path"))
    }

    pub(crate) fn matches_checksum(&self, expected: &str) -> bool {
        self.checksum == expected
    }

    pub(crate) fn recheck(&self, root: &Path) -> Result<Self, DotfileError> {
        let current = read_source(root, self.target)?;
        if current.identity != self.identity
            || current.path != self.path
            || current.checksum != self.checksum
        {
            return Err(DotfileError::Changed);
        }
        Ok(current)
    }
}

pub(crate) async fn list_backups(pool: &SqlitePool) -> Result<Vec<ConfigBackup>, DotfileError> {
    let mut rows = sqlx::query_as::<_, ConfigBackup>(
        "SELECT id, target, original_path, checksum AS sha256, size_bytes, created_at
        FROM config_backups ORDER BY created_at DESC, id DESC LIMIT ?",
    )
    .bind(HISTORY_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(|_| DotfileError::Storage)?;
    for row in &mut rows {
        row.original_path = display_text(&row.original_path);
    }
    Ok(rows)
}

pub(crate) async fn create_backup(
    pool: &SqlitePool,
    data_dir: PathBuf,
    source: SourceSnapshot,
    writes: &Arc<DotfileWriteGate>,
) -> Result<ConfigBackup, DotfileError> {
    let mut backup = ConfigBackup {
        id: Uuid::new_v4().to_string(),
        target: source.target.key().to_owned(),
        original_path: source
            .path
            .to_str()
            .expect("validated UTF-8 path")
            .to_owned(),
        sha256: source.checksum,
        size_bytes: source.bytes.len() as i64,
        created_at: sampled_at(),
    };
    let filename = format!("{}.backup", backup.id);
    let relative = format!("{BACKUP_DIRECTORY}/{filename}");
    let write_dir = data_dir.clone();
    let write_name = filename.clone();
    let write_bytes = source.bytes;
    let writes = writes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        write_backup(&write_dir, &write_name, &write_bytes, &writes)
    })
    .await
    .map_err(|_| DotfileError::Storage)??;

    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(_) => {
            cleanup_unindexed_backup(data_dir, filename).await;
            return Err(DotfileError::Storage);
        }
    };
    if sqlx::query("INSERT INTO config_backups (id, target, original_path, backup_path, checksum, size_bytes, created_at)
        VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(&backup.id).bind(&backup.target).bind(&backup.original_path).bind(relative)
        .bind(&backup.sha256).bind(backup.size_bytes).bind(&backup.created_at)
        .execute(&mut *tx)
        .await
        .is_err()
    {
        let _ = tx.rollback().await;
        cleanup_unindexed_backup(data_dir, filename).await;
        return Err(DotfileError::Storage);
    }
    // Keep the durable bytes if SQLite cannot confirm the commit. Only committed rows are listed.
    tx.commit().await.map_err(|_| DotfileError::Storage)?;
    backup.original_path = display_text(&backup.original_path);
    Ok(backup)
}

async fn cleanup_unindexed_backup(data: PathBuf, filename: String) {
    let _ = tauri::async_runtime::spawn_blocking(move || -> Result<(), DotfileError> {
        let storage = absolute_directory(&data.join("storage"), OFlags::RDONLY)?;
        verify_directory(&storage, true)?;
        let directory = fs::openat2(
            &storage,
            BACKUP_DIRECTORY,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            CONFINED,
        )?;
        verify_directory(&directory, true)?;
        let _ = fs::unlinkat(&directory, filename.as_str(), fs::AtFlags::empty());
        let _ = fs::fsync(&directory);
        Ok(())
    })
    .await;
}

fn write_backup(
    data: &Path,
    filename: &str,
    bytes: &[u8],
    writes: &DotfileWriteGate,
) -> Result<(), DotfileError> {
    writes.check_publication()?;
    let storage = absolute_directory(&data.join("storage"), OFlags::RDONLY)?;
    verify_directory(&storage, true)?;
    let created = match fs::mkdirat(&storage, BACKUP_DIRECTORY, Mode::RWXU) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error.into()),
    };
    let directory = fs::openat2(
        &storage,
        BACKUP_DIRECTORY,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        CONFINED,
    )?;
    if created {
        fs::fchmod(&directory, Mode::RWXU).map_err(|_| DotfileError::Storage)?;
    }
    verify_directory(&directory, true)?;
    fs::fsync(&storage).map_err(|_| DotfileError::Storage)?;
    let staging = format!("{filename}.part");
    let mut backup = File::from(
        fs::openat(
            &directory,
            staging.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| DotfileError::Storage)?,
    );
    let published = (|| -> Result<(), DotfileError> {
        fs::fchmod(&backup, Mode::RUSR | Mode::WUSR).map_err(|_| DotfileError::Storage)?;
        backup.write_all(bytes).map_err(|_| DotfileError::Storage)?;
        backup.sync_all().map_err(|_| DotfileError::Storage)?;
        writes.check_publication()?;
        fs::renameat_with(
            &directory,
            staging.as_str(),
            &directory,
            filename,
            fs::RenameFlags::NOREPLACE,
        )
        .map_err(|_| DotfileError::Storage)
    })();
    if published.is_err() {
        let _ = fs::unlinkat(&directory, staging.as_str(), fs::AtFlags::empty());
    }
    published?;
    fs::fsync(&directory).map_err(|_| DotfileError::Storage)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::settings::SettingsRepository;
    use std::{
        fs as std_fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn write_private_file(path: &Path, bytes: &[u8]) {
        std_fs::write(path, bytes).unwrap();
        std_fs::set_permissions(path, std_fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn fixture(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        std_fs::create_dir_all(config.join("niri")).unwrap();
        std_fs::set_permissions(&config, std_fs::Permissions::from_mode(0o755)).unwrap();
        std_fs::set_permissions(config.join("niri"), std_fs::Permissions::from_mode(0o755))
            .unwrap();
        write_private_file(&config.join("niri/config.kdl"), bytes);
        (root, config)
    }

    #[test]
    fn preview_redacts_detected_secrets_and_binds_original_bytes() {
        let bytes = b"// API_KEY=fixture-secret-2345\r\n// fixture\n";
        let (_fixture, config) = fixture(bytes);
        let preview = read_source(&config, DotfileTarget::Niri).unwrap().preview();
        assert!(preview.redacted);
        assert!(!preview.content.contains("fixture-secret-2345"));
        assert!(preview.content.contains("// fixture\n"));
        assert_eq!(preview.sha256, format!("{:x}", Sha256::digest(bytes)));
        assert_eq!(preview.size_bytes, bytes.len());
    }

    #[test]
    fn niri_preview_masks_kdl_values_before_sanitizing_without_editing_the_file() {
        let bytes = br##"environment {
    API_KEY /* comment */ "one-value"; QT_QPA_PLATFORM "wayland"
    "CLIENT_SECR\u{45}T" r#"second
value"#
    /- ACCESS_TOKEN "third-value"
    DB_PASSWORD /- "fourth-value" "fifth-value"
}
"##;
        let (_fixture, config) = fixture(bytes);
        let preview = read_source(&config, DotfileTarget::Niri).unwrap().preview();
        assert!(preview.redacted);
        for value in [
            "one-value",
            "second",
            "third-value",
            "fourth-value",
            "fifth-value",
        ] {
            assert!(!preview.content.contains(value));
        }
        assert_eq!(preview.content.matches("[REDACTED]").count(), 5);
        assert!(preview.content.contains(r#"QT_QPA_PLATFORM "wayland""#));
        assert!(preview.content.contains("/* comment */"));
        assert_eq!(preview.sha256, checksum(bytes));
        assert_eq!(std_fs::read(config.join("niri/config.kdl")).unwrap(), bytes);
    }

    #[test]
    fn niri_preview_withholds_unparseable_config_text() {
        let bytes = b"environment { API_KEY \"not-for-the-renderer";
        let (_fixture, config) = fixture(bytes);
        let preview = read_source(&config, DotfileTarget::Niri).unwrap().preview();
        assert!(preview.redacted);
        assert!(!preview.content.contains("not-for-the-renderer"));
        assert_eq!(preview.sha256, checksum(bytes));
    }

    #[test]
    fn refuses_changed_identity_and_contents() {
        let (_fixture, config) = fixture(b"// first");
        let source = read_source(&config, DotfileTarget::Niri).unwrap();
        let live = config.join("niri/config.kdl");
        let replacement = config.join("replacement");
        write_private_file(&replacement, b"// first");
        std_fs::rename(&replacement, &live).unwrap();
        assert!(matches!(
            source.recheck(&config),
            Err(DotfileError::Changed)
        ));
        let source = read_source(&config, DotfileTarget::Niri).unwrap();
        std_fs::write(&live, b"// changed").unwrap();
        assert!(matches!(
            source.recheck(&config),
            Err(DotfileError::Changed)
        ));
    }

    #[test]
    fn rejects_symlinks_hardlinks_non_regular_files_unsafe_modes_and_invalid_text() {
        let (fixture, config) = fixture(b"hello");
        let live = config.join("niri/config.kdl");
        let other = fixture.path().join("other");
        std_fs::hard_link(&live, &other).unwrap();
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::UnsafePath)
        ));
        std_fs::remove_file(&live).unwrap();
        symlink(&other, &live).unwrap();
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::UnsafePath)
        ));
        std_fs::remove_file(&live).unwrap();
        std_fs::create_dir(&live).unwrap();
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::UnsafePath)
        ));
        std_fs::remove_dir(&live).unwrap();
        write_private_file(&live, &[0xff]);
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::InvalidText)
        ));
        write_private_file(&live, &vec![b'a'; MAX_BYTES + 1]);
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::TooLarge)
        ));
        write_private_file(&live, b"hello");
        std_fs::set_permissions(&live, std_fs::Permissions::from_mode(0o660)).unwrap();
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::PermissionDenied)
        ));
        std_fs::set_permissions(&live, std_fs::Permissions::from_mode(0o600)).unwrap();
        std_fs::set_permissions(config.join("niri"), std_fs::Permissions::from_mode(0o777))
            .unwrap();
        assert!(matches!(
            read_source(&config, DotfileTarget::Niri),
            Err(DotfileError::PermissionDenied)
        ));
        std_fs::set_permissions(config.join("niri"), std_fs::Permissions::from_mode(0o755))
            .unwrap();
        let symlinked = fixture.path().join("link");
        symlink(&config, &symlinked).unwrap();
        assert!(matches!(
            read_source(&symlinked, DotfileTarget::Niri),
            Err(DotfileError::UnsafePath)
        ));
    }

    #[test]
    fn backup_survives_reopen_with_original_content_and_owner_permissions() {
        tauri::async_runtime::block_on(async {
            let bytes = b"// source\r\n\t// second\n";
            let (fixture, config) = fixture(bytes);
            let data = fixture.path().join("data");
            let store = SettingsRepository::open(&data).await.unwrap();
            let source = read_source(&config, DotfileTarget::Niri).unwrap();
            let backup = create_backup(store.pool(), data.clone(), source, &Arc::default())
                .await
                .unwrap();
            store.pool().close().await;
            let store = SettingsRepository::open(&data).await.unwrap();
            let history = list_backups(store.pool()).await.unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].id, backup.id);
            let dest = data.join("storage/config-backups");
            assert_eq!(
                std_fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let file = dest.join(format!("{}.backup", backup.id));
            assert_eq!(
                std_fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(std_fs::read(file).unwrap(), bytes);
            assert_eq!(std_fs::read(config.join("niri/config.kdl")).unwrap(), bytes);
            assert_eq!(history[0].sha256, format!("{:x}", Sha256::digest(bytes)));
        });
    }

    #[test]
    fn unsafe_destination_rolls_back_history_and_leaves_external_directory_empty() {
        tauri::async_runtime::block_on(async {
            let (fixture, config) = fixture(b"// fixture");
            let data = fixture.path().join("data");
            let store = SettingsRepository::open(&data).await.unwrap();
            let external = fixture.path().join("outside");
            std_fs::create_dir(&external).unwrap();
            symlink(&external, data.join("storage/config-backups")).unwrap();
            let source = read_source(&config, DotfileTarget::Niri).unwrap();
            assert!(matches!(
                create_backup(store.pool(), data, source, &Arc::default()).await,
                Err(DotfileError::UnsafePath)
            ));
            assert!(list_backups(store.pool()).await.unwrap().is_empty());
            assert!(std_fs::read_dir(external).unwrap().next().is_none());
        });
    }
}
