use std::{
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::Path,
    process::Stdio,
};

use rustix::{
    fs::{self, Access, AtFlags, FileType, Mode, OFlags, ResolveFlags},
    io::{Errno, FdFlags, fcntl_setfd},
    process::{fchdir, setsid},
};

const MAX_OPTIONS: usize = 16;
const PROJECT_PLACEHOLDER: &str = "{projectPath}";
const GUI_ENV: &[&str] = &[
    "HOME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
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
    #[error("editor identity changed")]
    Changed,
    #[error("editor could not start")]
    Launch,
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
        if stat.st_mode & (libc::S_ISUID | libc::S_ISGID | libc::S_IWGRP | libc::S_IWOTH) != 0 {
            return Err(EditorError::Denied);
        }
        let pinned_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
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
        executable: &str,
        template: &[String],
        cwd: OwnedFd,
    ) -> Result<tokio::process::Child, EditorError> {
        let argv = std::iter::once(executable)
            .chain(resolve_args(template)?)
            .map(|arg| CString::new(arg).map_err(|_| EditorError::Invalid))
            .collect::<Result<Vec<_>, _>>()?;
        let mut env = vec![c"PATH=/usr/bin:/bin".to_owned()];
        for name in GUI_ENV {
            if let Some(value) = std::env::var_os(name) {
                let mut entry = format!("{name}=").into_bytes();
                entry.extend_from_slice(value.as_bytes());
                env.push(CString::new(entry).map_err(|_| EditorError::Invalid)?);
            }
        }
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
                if libc::prctl(
                    libc::PR_SET_NO_NEW_PRIVS,
                    1 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) == -1
                {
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
            .map_err(|error| {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    EditorError::Denied
                } else {
                    EditorError::Launch
                }
            })
    }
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
