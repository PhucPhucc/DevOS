#[cfg(target_os = "linux")]
mod package_group;

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux_package::main()
}

#[cfg(target_os = "linux")]
mod linux_package {
    use super::package_group;
    use std::{
        ffi::CString,
        fs::{self, DirBuilder, File, Metadata, OpenOptions},
        io::{self, Read},
        os::{
            fd::AsRawFd,
            unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
        path::Path,
        process::{Command, ExitCode},
    };

    use serde::{Deserialize, Serialize};

    pub(super) const GROUP: &str = "devos-gpu";
    const PAYLOAD: &str = "/usr/lib/devos-intel-gpu/intel-gpu-probe";
    const INSTALL_DIR: &str = "/usr/lib/devos";
    const INSTALL_PATH: &str = "/usr/lib/devos/intel-gpu-probe";
    const STAGE_DIR: &str = "/usr/lib/devos/.intel-gpu-stage";
    const STAGED_PATH: &str = "/usr/lib/devos/.intel-gpu-stage/probe";
    const STATE_DIR: &str = "/var/lib/devos-intel-gpu";
    const STATE_PATH: &str = "/var/lib/devos-intel-gpu/state.json";
    const STATE_TEMP: &str = "/var/lib/devos-intel-gpu/state.next";
    const LOCK_PATH: &str = "/var/lib/devos-intel-gpu/lock";
    const OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    const CAPABILITY: &std::ffi::CStr = c"security.capability";
    // Linux VFS_CAP_REVISION_2, effective flag, CAP_PERFMON in the upper permitted word.
    const PERFMON: [u8; 20] = [1, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0, 0, 0];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Action {
        Prepare,
        Activate,
        Remove,
    }

    #[derive(Debug, Default, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct State {
        gid: u32,
        retired: bool,
        copy: Option<ManagedCopy>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ManagedCopy {
        device: u64,
        inode: u64,
        active: bool,
    }

    impl ManagedCopy {
        fn matches(self, metadata: &Metadata) -> bool {
            self.device == metadata.dev() && self.inode == metadata.ino()
        }
    }

    pub(super) fn main() -> ExitCode {
        match run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("DevOS Intel GPU companion: {error}");
                ExitCode::FAILURE
            }
        }
    }

    fn run() -> io::Result<()> {
        if unsafe { libc::geteuid() } != 0 {
            return Err(invalid(
                "package lifecycle requires the system package administrator",
            ));
        }
        let args = std::env::args_os().collect::<Vec<_>>();
        let action = match args.get(1).and_then(|value| value.to_str()) {
            Some("prepare") if args.len() == 2 => Action::Prepare,
            Some("activate") if args.len() == 2 => Action::Activate,
            Some("remove") if args.len() == 2 => Action::Remove,
            _ => return Err(invalid("expected prepare, activate, or remove")),
        };

        trusted_chain(Path::new("/var/lib"))?;
        trusted_chain(Path::new("/usr/lib"))?;
        ensure_directory(Path::new(STATE_DIR), 0o700)?;
        let _lock = lock()?;
        let mut state = read_state()?;
        if optional_metadata(Path::new(INSTALL_DIR))?.is_some() {
            trusted_chain(Path::new(INSTALL_DIR))?;
        }
        if optional_metadata(Path::new(STAGE_DIR))?.is_some() {
            private_directory(Path::new(STAGE_DIR))?;
        }
        if action == Action::Remove && state.gid != 0 {
            state.retired = true;
            write_state(&state)?;
        }
        deactivate(&mut state)?;
        let was_retired = state.retired;

        match action {
            Action::Prepare | Action::Remove => Ok(()),
            Action::Activate => match activate(&mut state) {
                Ok(()) => Ok(()),
                Err(error) => {
                    state.retired = was_retired;
                    match deactivate(&mut state) {
                        Ok(()) => Err(error),
                        Err(cleanup) => Err(io::Error::other(format!(
                            "{error}; deactivation failed: {cleanup}"
                        ))),
                    }
                }
            },
        }
    }

    fn activate(state: &mut State) -> io::Result<()> {
        trusted_chain(Path::new(PAYLOAD).parent().unwrap())?;
        let mut payload = root_file(Path::new(PAYLOAD))?;
        validate_private_file(&payload)?;
        if file_capability(&payload)?.is_some() {
            return Err(invalid(
                "packaged ELF must be root-only, non-executable and unprivileged",
            ));
        }
        let mut header = [0; 20];
        payload.read_exact(&mut header)?;
        if !elf_x86_64(&header) {
            return Err(invalid("packaged helper is not an x86_64 ELF executable"));
        }
        ensure_directory(Path::new(INSTALL_DIR), 0o755)?;
        ensure_directory(Path::new(STAGE_DIR), 0o700)?;

        if state.gid == 0 {
            let gid = package_group::create()?;
            state.gid = gid;
            write_state(state)?;
        }
        package_group::verify(state.gid, state.retired)?;

        let mut stage = new_file(Path::new(STAGED_PATH))?;
        let metadata = stage.metadata()?;
        let candidate = ManagedCopy {
            device: metadata.dev(),
            inode: metadata.ino(),
            active: false,
        };
        state.copy = Some(candidate);
        write_state(state)?;
        use std::io::Write;
        stage.write_all(&header)?;
        io::copy(&mut payload, &mut stage)?;
        system_call(unsafe { libc::fchown(stage.as_raw_fd(), 0, state.gid) })?;
        stage.set_permissions(fs::Permissions::from_mode(0o750))?;
        system_call(unsafe {
            libc::fsetxattr(
                stage.as_raw_fd(),
                CAPABILITY.as_ptr(),
                PERFMON.as_ptr().cast(),
                PERFMON.len(),
                0,
            )
        })?;
        verify_copy(&stage, candidate, state.gid)?;
        stage.sync_all()?;
        fs::File::open(STAGE_DIR)?.sync_all()?;
        let from = CString::new(STAGED_PATH).unwrap();
        let to = CString::new(INSTALL_PATH).unwrap();
        system_call(unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        })?;
        fs::File::open(INSTALL_DIR)?.sync_all()?;
        fs::File::open(STAGE_DIR)?.sync_all()?;
        verify_copy(&root_file(Path::new(INSTALL_PATH))?, candidate, state.gid)?;
        state.copy = Some(ManagedCopy {
            active: true,
            ..candidate
        });
        state.retired = false;
        write_state(state)
    }

    fn deactivate(state: &mut State) -> io::Result<()> {
        for path in [Path::new(INSTALL_PATH), Path::new(STAGED_PATH)] {
            let Some(metadata) = optional_metadata(path)? else {
                continue;
            };
            if !metadata.is_file() || metadata.uid() != 0 {
                return Err(invalid("an unmanaged helper path is occupied"));
            }
            let owned = state.copy.is_some_and(|copy| copy.matches(&metadata));
            let file = root_file(path)?;
            let opened = file.metadata()?;
            if (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino()) {
                return Err(invalid("helper inode changed during deactivation"));
            }
            // A crash immediately after exclusive creation can leave this inert private file.
            let abandoned_stage = path == Path::new(STAGED_PATH)
                && state.gid != 0
                && state.copy.is_none()
                && metadata.mode() & 0o7777 == 0o600
                && metadata.gid() == 0
                && metadata.nlink() == 1
                && file_capability(&file)?.is_none();
            if !owned && !abandoned_stage {
                return Err(invalid("an unmanaged helper path is occupied"));
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            if file_capability(&file)?.is_some() {
                system_call(unsafe { libc::fremovexattr(file.as_raw_fd(), CAPABILITY.as_ptr()) })?;
            }
            file.sync_all()?;
            fs::remove_file(path)?;
            File::open(path.parent().unwrap())?.sync_all()?;
        }
        if state.copy.take().is_some() {
            write_state(state)?;
        }
        Ok(())
    }

    fn verify_copy(file: &File, candidate: ManagedCopy, gid: u32) -> io::Result<()> {
        let metadata = file.metadata()?;
        if !candidate.matches(&metadata)
            || metadata.uid() != 0
            || metadata.gid() != gid
            || metadata.nlink() != 1
            || metadata.mode() & 0o7777 != 0o750
            || file_capability(file)?.as_deref() != Some(PERFMON.as_slice())
            || file_xattr(file, c"system.posix_acl_access")?.is_some()
        {
            return Err(invalid(
                "the helper inode, permissions or capability failed verification",
            ));
        }
        Ok(())
    }

    fn file_capability(file: &File) -> io::Result<Option<Vec<u8>>> {
        file_xattr(file, CAPABILITY)
    }

    fn file_xattr(file: &File, name: &std::ffi::CStr) -> io::Result<Option<Vec<u8>>> {
        let mut data = [0; 64];
        let length = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                data.as_mut_ptr().cast(),
                data.len(),
            )
        };
        if length >= 0 {
            return Ok(Some(data[..length as usize].to_vec()));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENODATA) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    fn read_state() -> io::Result<State> {
        if optional_metadata(Path::new(STATE_PATH))?.is_none() {
            return Ok(State::default());
        }
        let file = root_file(Path::new(STATE_PATH))?;
        validate_private_file(&file)?;
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        if bytes.len() > 4096 {
            return Err(invalid("oversized lifecycle state"));
        }
        let state: State = serde_json::from_slice(&bytes)?;
        if state.gid == 0 {
            return Err(invalid("invalid recorded companion GID"));
        }
        Ok(state)
    }

    fn write_state(state: &State) -> io::Result<()> {
        if optional_metadata(Path::new(STATE_TEMP))?.is_some() {
            validate_private_file(&root_file(Path::new(STATE_TEMP))?)?;
            fs::remove_file(STATE_TEMP)?;
        }
        let file = new_file(Path::new(STATE_TEMP))?;
        serde_json::to_writer(&file, state)?;
        file.sync_all()?;
        if optional_metadata(Path::new(STATE_PATH))?.is_some() {
            validate_private_file(&root_file(Path::new(STATE_PATH))?)?;
        }
        fs::rename(STATE_TEMP, STATE_PATH)?;
        File::open(STATE_DIR)?.sync_all()
    }

    fn lock() -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OPEN_FLAGS)
            .open(LOCK_PATH)?;
        validate_private_file(&file)?;
        system_call(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })?;
        Ok(file)
    }

    fn trusted_chain(path: &Path) -> io::Result<()> {
        for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let metadata = fs::symlink_metadata(part)?;
            if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return Err(invalid(
                    "companion directories must be root-owned with trusted parents",
                ));
            }
        }
        Ok(())
    }

    fn ensure_directory(path: &Path, mode: u32) -> io::Result<()> {
        if optional_metadata(path)?.is_none() {
            let mut builder = DirBuilder::new();
            builder.mode(mode).create(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        trusted_chain(path)?;
        if mode == 0o700 {
            private_directory(path)?;
        }
        Ok(())
    }

    fn private_directory(path: &Path) -> io::Result<()> {
        trusted_chain(path)?;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.gid() != 0 || metadata.mode() & 0o7777 != 0o700 {
            return Err(invalid(
                "companion state and staging directories require root:root mode 0700",
            ));
        }
        Ok(())
    }

    fn optional_metadata(path: &Path) -> io::Result<Option<Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn root_file(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(OPEN_FLAGS)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(invalid(
                "companion files must be regular files controlled by root",
            ));
        }
        Ok(file)
    }

    fn new_file(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(OPEN_FLAGS)
            .open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        validate_private_file(&file)?;
        Ok(file)
    }

    fn validate_private_file(file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != 0
            || meta.gid() != 0
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o600
            || file_xattr(file, c"system.posix_acl_access")?.is_some()
        {
            return Err(invalid(
                "lifecycle state files require root:root, mode 0600 and one link",
            ));
        }
        Ok(())
    }

    fn elf_x86_64(header: &[u8; 20]) -> bool {
        header[..7] == *b"\x7fELF\x02\x01\x01" && matches!(header[16..20], [2 | 3, 0, 62, 0])
    }

    pub(super) fn tool(path: &str) -> Command {
        let mut command = Command::new(path);
        command
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("LC_ALL", "C");
        command
    }

    fn system_call(code: libc::c_int) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn invalid(message: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn accepts_only_x86_64_executable_elf_payloads() {
            let mut header = [0; 20];
            header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            header[16..20].copy_from_slice(&[3, 0, 62, 0]);
            assert!(elf_x86_64(&header));
            header[18] = 183;
            assert!(!elf_x86_64(&header));
        }
    }
}
