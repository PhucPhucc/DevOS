use std::{
    ffi::{CString, OsStr, OsString},
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::Stdio,
    time::Duration,
};

use rustix::{
    fs::{self, Access, AtFlags, FileType, Mode, OFlags, ResolveFlags},
    io::{Errno, FdFlags, fcntl_setfd},
    process::{fchdir, setsid},
};
use serde::Serialize;

const MAX_OPTIONS: usize = 16;
const PROJECT_PLACEHOLDER: &str = "{projectPath}";
const GUI_ENV: &[&str] = &[
    "HOME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_DATA_DIRS",
    "XDG_CONFIG_HOME",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "LANG",
];

#[derive(Debug, thiserror::Error)]
pub(crate) enum EditorError {
    #[error("editor path is missing")]
    Missing,
    #[error("editor path or options are invalid")]
    Invalid,
    #[error("editor execution was denied")]
    Denied,
    #[error("the editor executable is group- or world-writable")]
    Writable,
    #[error("the editor executable has set-ID bits")]
    SetId,
    #[error("the editor executable has file capabilities")]
    FileCapabilities,
    #[error("the editor executable's file capabilities could not be checked")]
    CapabilityCheck,
    #[error("editor identity changed")]
    Changed,
    #[error("editor could not start")]
    Launch,
    #[error("the operating system could not start the editor")]
    Exec(Option<i32>),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LaunchDetails {
    pub executable: Option<String>,
    pub argv: Option<Vec<String>>,
    pub cwd: String,
    pub environment_names: Option<Vec<String>>,
}

pub(crate) struct PreparedLaunch {
    argv: Vec<CString>,
    env: Vec<CString>,
    cwd: OwnedFd,
}

impl PreparedLaunch {
    pub(crate) fn new(details: &mut LaunchDetails, cwd: OwnedFd) -> Result<Self, EditorError> {
        let argv = details
            .argv
            .as_ref()
            .ok_or(EditorError::Invalid)?
            .iter()
            .map(|arg| CString::new(arg.as_str()).map_err(|_| EditorError::Invalid))
            .collect::<Result<Vec<_>, _>>()?;
        let project = Path::new(&format!("/proc/self/fd/{}", cwd.as_raw_fd()))
            .canonicalize()
            .map_err(|_| EditorError::Launch)?;
        details.cwd = project.to_str().ok_or(EditorError::Invalid)?.to_owned();
        let env = editor_environment(&project, |name| std::env::var_os(name))?;
        details.environment_names = Some(
            env.iter()
                .filter_map(|entry| {
                    let (name, _) = entry
                        .as_bytes()
                        .split_at(entry.as_bytes().iter().position(|&byte| byte == b'=')?);
                    std::str::from_utf8(name).ok().map(str::to_owned)
                })
                .collect(),
        );
        Ok(Self { argv, env, cwd })
    }
}

pub(crate) struct VerifiedEditor {
    fd: OwnedFd,
    pub identity: String,
}

pub(crate) fn args_template(options: &str) -> Result<Vec<String>, EditorError> {
    let mut args: Vec<String> = options
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if args.len() > MAX_OPTIONS || args.iter().any(|arg| !valid_option(arg)) {
        return Err(EditorError::Invalid);
    }
    args.extend(["--".to_owned(), PROJECT_PLACEHOLDER.to_owned()]);
    Ok(args)
}

fn valid_option(arg: &str) -> bool {
    !arg.is_empty()
        && arg.len() <= 512
        && arg != "--"
        && !arg.contains(PROJECT_PLACEHOLDER)
        && !arg.chars().any(char::is_control)
}

pub(crate) fn resolve_args(template: &[String]) -> Result<Vec<&str>, EditorError> {
    let [options @ .., separator, project] = template else {
        return Err(EditorError::Invalid);
    };
    if options.len() > MAX_OPTIONS
        || options.iter().any(|arg| !valid_option(arg))
        || separator != "--"
        || project != PROJECT_PLACEHOLDER
    {
        return Err(EditorError::Invalid);
    }
    // The verified directory is already the child's cwd. A relative operand
    // after the separator keeps a later replacement of its absolute path out of argv.
    Ok(options
        .iter()
        .map(String::as_str)
        .chain(["--", "."])
        .collect())
}

pub(crate) fn launch_argv(
    executable: &str,
    template: &[String],
) -> Result<Vec<String>, EditorError> {
    Ok(std::iter::once(executable)
        .chain(resolve_args(template)?)
        .map(str::to_owned)
        .collect())
}

pub(crate) enum ObservedLaunch {
    Spawned {
        pid: u32,
    },
    Exited {
        pid: u32,
        code: Option<i32>,
        signal: Option<i32>,
    },
}

pub(crate) async fn observe_launch(
    mut child: tokio::process::Child,
    window: Duration,
) -> io::Result<ObservedLaunch> {
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("missing editor PID"))?;
    match tokio::time::timeout(window, child.wait()).await {
        Ok(result) => {
            let status = result?;
            Ok(ObservedLaunch::Exited {
                pid,
                code: status.code(),
                signal: status.signal(),
            })
        }
        // Dropping a live Tokio child leaves it running and arranges reaping.
        Err(_) => Ok(ObservedLaunch::Spawned { pid }),
    }
}

pub(crate) fn canonical_editor(path: &Path) -> Result<String, EditorError> {
    path.canonicalize()
        .map_err(|error| from_io(&error))?
        .into_os_string()
        .into_string()
        .map_err(|_| EditorError::Invalid)
}

impl VerifiedEditor {
    pub(crate) fn open(path: &str) -> Result<Self, EditorError> {
        if !Path::new(path).is_absolute() {
            return Err(EditorError::Invalid);
        }
        let fd = fs::openat2(
            fs::CWD,
            path,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|error| match error {
            Errno::LOOP => EditorError::Changed,
            _ => from_io(&error.into()),
        })?;
        let stat = fs::fstat(&fd).map_err(|error| from_io(&error.into()))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(EditorError::Invalid);
        }
        if stat.st_mode & (libc::S_ISUID | libc::S_ISGID) != 0 {
            return Err(EditorError::SetId);
        }
        if stat.st_mode & (libc::S_IWGRP | libc::S_IWOTH) != 0 {
            return Err(EditorError::Writable);
        }
        let pinned_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        check_file_capabilities(fs::getxattr_query(
            pinned_path.as_str(),
            c"security.capability",
        ))?;
        fs::accessat(
            fs::CWD,
            pinned_path.as_str(),
            Access::EXEC_OK,
            AtFlags::EACCESS,
        )
        .map_err(|error| from_io(&error.into()))?;
        let identity = format!(
            "{}:{}:{}:{}",
            stat.st_dev, stat.st_ino, stat.st_ctime, stat.st_ctime_nsec
        );
        Ok(Self { fd, identity })
    }

    pub(crate) fn require_identity(self, approved: &str) -> Result<Self, EditorError> {
        if self.identity == approved {
            Ok(self)
        } else {
            Err(EditorError::Changed)
        }
    }

    pub(crate) fn spawn(
        self,
        launch: PreparedLaunch,
    ) -> Result<tokio::process::Child, EditorError> {
        let PreparedLaunch { argv, env, cwd } = launch;
        let mut command = std::process::Command::new("/proc/self/exe");
        command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: The fork child only calls async-signal-safe Linux syscalls and
        // initializes fixed-size stack arrays. Both owned FDs and all C strings are
        // prepared before the fork and stay live until exec or an errno return.
        // The array capacities include a null terminator and execveat only reads them.
        unsafe {
            command.pre_exec(move || {
                setsid()?;
                fchdir(&cwd)?;
                if libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as _) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Linux needs this descriptor to survive exec for selected shebang
                // executables. The directory and all other extra FDs remain CLOEXEC.
                fcntl_setfd(&self.fd, FdFlags::empty())?;
                let argv = pointers::<{ MAX_OPTIONS + 4 }>(&argv);
                let env = pointers::<{ GUI_ENV.len() + 2 }>(&env);
                libc::execveat(
                    self.fd.as_raw_fd(),
                    c"".as_ptr(),
                    argv.as_ptr(),
                    env.as_ptr(),
                    libc::AT_EMPTY_PATH,
                );
                // execveat has no execvp shell fallback for an invalid executable format.
                Err(io::Error::last_os_error())
            });
        }
        tokio::process::Command::from(command)
            .spawn()
            .map_err(|error| EditorError::Exec(error.raw_os_error()))
    }
}

fn check_file_capabilities(result: rustix::io::Result<usize>) -> Result<(), EditorError> {
    match result {
        Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(()),
        Ok(_) => Err(EditorError::FileCapabilities),
        Err(_) => Err(EditorError::CapabilityCheck),
    }
}

fn editor_environment(
    project: &Path,
    read: impl Fn(&str) -> Option<OsString>,
) -> Result<Vec<CString>, EditorError> {
    let path = filtered_path(read("PATH").as_deref(), project);
    std::iter::once(("PATH", path))
        .chain(
            GUI_ENV
                .iter()
                .filter_map(|&name| read(name).map(|value| (name, value))),
        )
        .map(|(name, value)| {
            let mut entry = format!("{name}=").into_bytes();
            entry.extend_from_slice(value.as_bytes());
            CString::new(entry).map_err(|_| EditorError::Invalid)
        })
        .collect()
}

fn filtered_path(path: Option<&OsStr>, project: &Path) -> OsString {
    let entries: Vec<_> = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|entry| entry.is_absolute())
        .filter_map(|entry| entry.canonicalize().ok())
        .filter(|entry| entry.is_dir() && !entry.starts_with(project))
        // An absolute symlink can resolve to a name containing the PATH separator.
        .filter(|entry| !entry.as_os_str().as_bytes().contains(&b':'))
        .collect();
    if entries.is_empty() {
        return OsString::from("/usr/bin:/bin");
    }
    std::env::join_paths(entries).expect("canonical PATH entries contain no separator")
}

fn pointers<const N: usize>(strings: &[CString]) -> [*mut libc::c_char; N] {
    let mut output = [std::ptr::null_mut(); N];
    for (slot, value) in output.iter_mut().zip(strings) {
        *slot = value.as_ptr().cast_mut();
    }
    output
}

fn from_io(error: &io::Error) -> EditorError {
    match error.kind() {
        io::ErrorKind::NotFound => EditorError::Missing,
        io::ErrorKind::PermissionDenied => EditorError::Denied,
        _ => EditorError::Launch,
    }
}

#[cfg(test)]
mod tests;
