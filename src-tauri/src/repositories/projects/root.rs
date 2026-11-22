use std::{
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
};

use rustix::{
    fs::{self, AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, StatxFlags},
    io::Errno,
};

use super::{Manifest, ProjectError, RootState};

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RootIdentity {
    pub device: String,
    pub inode: String,
    pub birth_time: Option<String>,
}

pub(super) struct VerifiedRoot {
    fd: OwnedFd,
    pub identity: RootIdentity,
}

pub(super) fn selected_path(path: &Path) -> Result<String, ProjectError> {
    let mut normalized = PathBuf::from("/");
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(ProjectError::UnsupportedPath);
    }
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => normalized.push(name),
            _ => return Err(ProjectError::UnsupportedPath),
        }
    }
    if normalized == Path::new("/") {
        return Err(ProjectError::UnsupportedPath);
    }
    normalized
        .into_os_string()
        .into_string()
        .map_err(|_| ProjectError::UnsupportedPath)
}

impl VerifiedRoot {
    pub(super) fn into_fd(self) -> OwnedFd {
        self.fd
    }

    pub(super) fn open(path: &str) -> Result<Self, ProjectError> {
        let relative = Path::new(path)
            .strip_prefix("/")
            .map_err(|_| ProjectError::UnsupportedPath)?;
        let base = fs::openat(
            CWD,
            "/",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| ProjectError::Filesystem)?;
        let fd = fs::openat2(
            base,
            relative,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|error| match error {
            Errno::NOENT | Errno::STALE => ProjectError::Root(RootState::Missing),
            Errno::LOOP | Errno::NOTDIR | Errno::XDEV => ProjectError::Root(RootState::Changed),
            Errno::ACCESS | Errno::PERM => ProjectError::Root(RootState::Denied),
            _ => ProjectError::Filesystem,
        })?;
        let stat = fs::fstat(&fd).map_err(|_| ProjectError::Filesystem)?;
        let birth_time = match fs::statx(&fd, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME) {
            Ok(info) if info.stx_mask & StatxFlags::BTIME.bits() != 0 => Some(format!(
                "{}:{:09}",
                info.stx_btime.tv_sec, info.stx_btime.tv_nsec
            )),
            Ok(_) | Err(Errno::NOSYS | Errno::OPNOTSUPP) => None,
            Err(_) => return Err(ProjectError::Filesystem),
        };
        let identity = RootIdentity {
            device: stat.st_dev.to_string(),
            inode: stat.st_ino.to_string(),
            birth_time,
        };
        Ok(Self { fd, identity })
    }

    pub(super) fn manifests(&self) -> Option<Vec<Manifest>> {
        let mut found = Vec::new();
        for (manifest, name) in [
            (Manifest::Cargo, "Cargo.toml"),
            (Manifest::Package, "package.json"),
            (Manifest::Pyproject, "pyproject.toml"),
            (Manifest::Go, "go.mod"),
        ] {
            match fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                    found.push(manifest);
                }
                Ok(_) | Err(Errno::NOENT) => {}
                Err(_) => return None,
            }
        }
        Some(found)
    }
}
