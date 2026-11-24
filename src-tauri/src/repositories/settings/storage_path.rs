use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};

pub(super) fn prepare_database(app_data_dir: &Path) -> io::Result<PathBuf> {
    let storage_dir = ensure_storage_dir(app_data_dir)?;

    for sidecar in [
        "settings.sqlite3-journal",
        "settings.sqlite3-wal",
        "settings.sqlite3-shm",
    ] {
        let path = storage_dir.join(sidecar);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => validate_file(&metadata)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    let database = storage_dir.join("settings.sqlite3");
    match open(
        &database,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(file) => drop(file),
        Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    validate_file(&fs::symlink_metadata(&database)?)?;

    Ok(database)
}

pub(crate) fn ensure_storage_dir(app_data_dir: &Path) -> io::Result<PathBuf> {
    let parent = app_data_dir
        .parent()
        .filter(|_| app_data_dir.is_absolute())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid app-local data path"))?;
    fs::create_dir_all(parent)?;
    ensure_directory(app_data_dir, false)?;

    let storage_dir = app_data_dir.join("storage");
    ensure_directory(&storage_dir, true)?;
    Ok(storage_dir)
}

fn ensure_directory(path: &Path, private: bool) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }

    let metadata = fs::symlink_metadata(path)?;
    let mode = metadata.permissions().mode() & 0o777;
    if !metadata.is_dir()
        || metadata.uid() != geteuid().as_raw()
        || mode & 0o700 != 0o700
        || mode & 0o022 != 0
        || (private && mode != 0o700)
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unsafe permissions or type for an app storage directory",
        ));
    }
    Ok(())
}

pub(crate) fn validate_file(metadata: &fs::Metadata) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.nlink() != 1
        || metadata.permissions().mode() & 0o777 != 0o600
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unsafe permissions or type for a settings database file",
        ));
    }
    Ok(())
}
