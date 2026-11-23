use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
};

use rustix::{
    fd::AsFd,
    fs::{Mode, OFlags, ResolveFlags, fstat, openat, openat2, readlinkat_raw},
    io::Errno,
};

use crate::repositories::projects::{ProjectError, RootState, StoredProject};

use super::IssueCode;

const CWD_BYTES: usize = 4_096;
const DIRECTORY_PATH: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

pub(super) fn resolve(
    process: impl AsFd,
    projects: &Result<Vec<StoredProject>, IssueCode>,
) -> Result<String, IssueCode> {
    let projects = projects.as_deref().map_err(|code| *code)?;
    let mut bytes = [0; CWD_BYTES];
    let length = readlinkat_raw(&process, "cwd", &mut bytes[..]).map_err(process_cwd_error)?;
    if length == CWD_BYTES {
        return Err(IssueCode::LimitReached);
    }
    match_project(&process, &bytes[..length], projects)
}

pub(super) fn match_project(
    process: impl AsFd,
    target: &[u8],
    projects: &[StoredProject],
) -> Result<String, IssueCode> {
    let cwd = Path::new(OsStr::from_bytes(target));
    if !cwd.is_absolute()
        || cwd
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(IssueCode::CwdUnavailable);
    }

    // A live process can retain a deleted working directory. Prefer a real
    // registered path even if its literal name ends with this suffix.
    let candidate = deepest_project(cwd, projects).or_else(|| {
        let deleted = target.strip_suffix(b" (deleted)")?;
        deepest_project(Path::new(OsStr::from_bytes(deleted)), projects)
    });
    let Some(project) = candidate else {
        return Err(IssueCode::OutsideRegisteredProjects);
    };
    let root = project.verified_root().map_err(|error| match error {
        ProjectError::Root(RootState::Denied) => IssueCode::PermissionDenied,
        _ => IssueCode::ProjectRootUnavailable,
    })?;

    let relative = cwd
        .strip_prefix(project.path())
        .map_err(|_| IssueCode::CwdUnavailable)?;
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    // Open only the pinned process's cwd and the corresponding path beneath
    // the verified project. Comparing identities rejects races and namespace aliases.
    let observed =
        openat(process, "cwd", DIRECTORY_PATH, Mode::empty()).map_err(process_cwd_error)?;
    let contained = openat2(
        root,
        relative,
        DIRECTORY_PATH,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|error| match error {
        Errno::ACCESS | Errno::PERM => IssueCode::PermissionDenied,
        _ => IssueCode::CwdUnavailable,
    })?;
    let observed = fstat(observed).map_err(process_cwd_error)?;
    let contained = fstat(contained).map_err(|_| IssueCode::CwdUnavailable)?;
    if (observed.st_dev, observed.st_ino) != (contained.st_dev, contained.st_ino) {
        return Err(IssueCode::CwdUnavailable);
    }
    Ok(project.id().to_owned())
}

fn deepest_project<'a>(cwd: &Path, projects: &'a [StoredProject]) -> Option<&'a StoredProject> {
    projects
        .iter()
        .filter(|project| cwd.starts_with(project.path()))
        .max_by_key(|project| project.path().as_os_str().len())
}

fn process_cwd_error(error: Errno) -> IssueCode {
    match error {
        Errno::NOENT | Errno::SRCH => IssueCode::ProcessExited,
        Errno::ACCESS | Errno::PERM => IssueCode::PermissionDenied,
        _ => IssueCode::CwdUnavailable,
    }
}
