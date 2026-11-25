use std::{
    fmt::Write as _,
    mem::MaybeUninit,
    os::fd::{AsRawFd, OwnedFd},
    path::{Component, Path, PathBuf},
};

use rustix::{
    fs::{self, AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, StatxFlags},
    io::Errno,
};

use super::{Manifest, ProjectError, RootState};

const BTRFS_IOCTL_MAGIC: u32 = 0x94;
const BTRFS_FSID_SIZE: usize = 16;
const BTRFS_UUID_SIZE: usize = 16;
const BTRFS_VOL_NAME_MAX: usize = 255;

const fn linux_ior<T>(magic: u32, nr: u32) -> libc::Ioctl {
    ((2u32 << 30) | ((std::mem::size_of::<T>() as u32) << 16) | (magic << 8) | nr) as libc::Ioctl
}

#[repr(C)]
struct BtrfsIoctlFsInfoArgs {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; BTRFS_FSID_SIZE],
    nodesize: u32,
    sectorsize: u32,
    clone_alignment: u32,
    csum_type: u16,
    csum_size: u16,
    flags: u64,
    generation: u64,
    metadata_uuid: [u8; BTRFS_FSID_SIZE],
    reserved: [u8; 944],
}

#[repr(C)]
struct BtrfsIoctlTimespec {
    sec: u64,
    nsec: u32,
}

#[repr(C)]
struct BtrfsIoctlGetSubvolInfoArgs {
    treeid: u64,
    name: [u8; BTRFS_VOL_NAME_MAX + 1],
    parent_id: u64,
    dirid: u64,
    generation: u64,
    flags: u64,
    uuid: [u8; BTRFS_UUID_SIZE],
    parent_uuid: [u8; BTRFS_UUID_SIZE],
    received_uuid: [u8; BTRFS_UUID_SIZE],
    ctransid: u64,
    otransid: u64,
    stransid: u64,
    rtransid: u64,
    ctime: BtrfsIoctlTimespec,
    otime: BtrfsIoctlTimespec,
    stime: BtrfsIoctlTimespec,
    rtime: BtrfsIoctlTimespec,
    reserved: [u64; 8],
}

const _: () = assert!(std::mem::size_of::<BtrfsIoctlFsInfoArgs>() == 1024);
const _: () = assert!(std::mem::size_of::<BtrfsIoctlGetSubvolInfoArgs>() == 504);

const BTRFS_IOC_FS_INFO: libc::Ioctl = linux_ior::<BtrfsIoctlFsInfoArgs>(BTRFS_IOCTL_MAGIC, 31);
const BTRFS_IOC_GET_SUBVOL_INFO: libc::Ioctl =
    linux_ior::<BtrfsIoctlGetSubvolInfoArgs>(BTRFS_IOCTL_MAGIC, 60);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FilesystemProbe {
    Btrfs { fsid: [u8; 16], subvol_id: u64 },
    BtrfsUnavailable,
    NonBtrfs,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DirStat {
    pub device: String,
    pub inode: String,
    pub birth_time: Option<String>,
}

#[cfg(test)]
pub(crate) trait RootProbe: Send + Sync {
    fn stat_dir(&self, path: &str, fd: &OwnedFd) -> Result<DirStat, ProjectError>;
    fn probe_filesystem(&self, path: &str, fd: &OwnedFd) -> Result<FilesystemProbe, ProjectError>;
}

#[derive(Clone, Default)]
pub(crate) enum Probe {
    #[default]
    Linux,
    #[cfg(test)]
    Custom(std::sync::Arc<dyn RootProbe>),
}

impl Probe {
    fn stat_dir(&self, _path: &str, fd: &OwnedFd) -> Result<DirStat, ProjectError> {
        match self {
            Self::Linux => linux_stat_dir(fd),
            #[cfg(test)]
            Self::Custom(probe) => probe.stat_dir(_path, fd),
        }
    }

    fn probe_filesystem(&self, _path: &str, fd: &OwnedFd) -> Result<FilesystemProbe, ProjectError> {
        match self {
            Self::Linux => linux_probe_filesystem(fd),
            #[cfg(test)]
            Self::Custom(probe) => probe.probe_filesystem(_path, fd),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RootIdentity {
    pub device: String,
    pub inode: String,
    pub birth_time: Option<String>,
    pub root_identity: String,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ParsedBtrfsIdentity<'a> {
    pub fsid_hex: &'a str,
    pub subvol: u64,
    pub inode: &'a str,
    pub birth_time: Option<&'a str>,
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

pub(super) fn format_btrfs_v1(
    fsid: &[u8; 16],
    subvol_id: u64,
    inode: &str,
    birth_time: Option<&str>,
) -> String {
    let mut fsid_hex = String::with_capacity(32);
    for byte in fsid {
        let _ = write!(fsid_hex, "{byte:02x}");
    }
    let btime = birth_time.unwrap_or("none");
    format!("btrfs:v1:fsid={fsid_hex}:subvol={subvol_id}:ino={inode}:btime={btime}")
}

pub(super) fn format_posix_v1(device: &str, inode: &str, birth_time: Option<&str>) -> String {
    let btime = birth_time.unwrap_or("none");
    format!("posix:v1:dev={device}:ino={inode}:btime={btime}")
}

pub(super) fn parse_btrfs_v1(raw: &str) -> Option<ParsedBtrfsIdentity<'_>> {
    let rest = raw.strip_prefix("btrfs:v1:fsid=")?;
    let (fsid_hex, rest) = rest.split_once(":subvol=")?;
    if fsid_hex.len() != 32
        || !fsid_hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let (subvol_str, rest) = rest.split_once(":ino=")?;
    if subvol_str.is_empty() || !subvol_str.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let subvol = subvol_str.parse::<u64>().ok()?;
    let (inode, btime_str) = rest.split_once(":btime=")?;
    if inode.is_empty() || !inode.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let birth_time = if btime_str == "none" {
        None
    } else {
        let (sec, nsec) = btime_str.split_once(':')?;
        let sec_digits = sec.strip_prefix('-').unwrap_or(sec);
        if sec_digits.is_empty()
            || nsec.len() != 9
            || !sec_digits.bytes().all(|byte| byte.is_ascii_digit())
            || !nsec.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        Some(btime_str)
    };
    Some(ParsedBtrfsIdentity {
        fsid_hex,
        subvol,
        inode,
        birth_time,
    })
}

pub(crate) fn linux_stat_dir(fd: &OwnedFd) -> Result<DirStat, ProjectError> {
    let stat = fs::fstat(fd).map_err(|_| ProjectError::Filesystem)?;
    let birth_time = match fs::statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME) {
        Ok(info) if info.stx_mask & StatxFlags::BTIME.bits() != 0 => Some(format!(
            "{}:{:09}",
            info.stx_btime.tv_sec, info.stx_btime.tv_nsec
        )),
        Ok(_) | Err(Errno::NOSYS | Errno::OPNOTSUPP) => None,
        Err(_) => return Err(ProjectError::Filesystem),
    };
    Ok(DirStat {
        device: stat.st_dev.to_string(),
        inode: stat.st_ino.to_string(),
        birth_time,
    })
}

pub(crate) fn linux_btrfs_fsid(fd: &OwnedFd) -> Option<[u8; 16]> {
    let mut fs_info = MaybeUninit::<BtrfsIoctlFsInfoArgs>::zeroed();
    // SAFETY: `fd` is a valid open directory descriptor and `fs_info` is zeroed writable storage sized for `BTRFS_IOC_FS_INFO`.
    let fs_rc = unsafe { libc::ioctl(fd.as_raw_fd(), BTRFS_IOC_FS_INFO, fs_info.as_mut_ptr()) };
    if fs_rc != 0 {
        return None;
    }
    // SAFETY: `BTRFS_IOC_FS_INFO` succeeded and initialized `fs_info`.
    Some(unsafe { fs_info.assume_init().fsid })
}

pub(crate) fn linux_probe_filesystem(fd: &OwnedFd) -> Result<FilesystemProbe, ProjectError> {
    let mut statfs_buf = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `fd` is a valid open directory descriptor and `statfs_buf` is zeroed writable storage.
    let rc = unsafe { libc::fstatfs(fd.as_raw_fd(), statfs_buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(ProjectError::Filesystem);
    }
    // SAFETY: `libc::fstatfs` succeeded and initialized `statfs_buf`.
    let statfs_buf = unsafe { statfs_buf.assume_init() };
    let is_btrfs = statfs_buf.f_type == i64::from(libc::BTRFS_SUPER_MAGIC as u32);
    if !is_btrfs {
        return Ok(FilesystemProbe::NonBtrfs);
    }

    let Some(fsid) = linux_btrfs_fsid(fd) else {
        return Ok(FilesystemProbe::BtrfsUnavailable);
    };

    let mut subvol_info = MaybeUninit::<BtrfsIoctlGetSubvolInfoArgs>::zeroed();
    // SAFETY: `fd` is an open directory fd on Btrfs and `subvol_info` is zeroed writable storage sized for `BTRFS_IOC_GET_SUBVOL_INFO`.
    let subvol_rc = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            BTRFS_IOC_GET_SUBVOL_INFO,
            subvol_info.as_mut_ptr(),
        )
    };
    if subvol_rc != 0 {
        return Ok(FilesystemProbe::BtrfsUnavailable);
    }
    // SAFETY: `BTRFS_IOC_GET_SUBVOL_INFO` succeeded and initialized `subvol_info`.
    let subvol_info = unsafe { subvol_info.assume_init() };

    Ok(FilesystemProbe::Btrfs {
        fsid,
        subvol_id: subvol_info.treeid,
    })
}

impl VerifiedRoot {
    pub(super) fn into_fd(self) -> OwnedFd {
        self.fd
    }

    pub(super) fn open_with_probe(path: &str, probe: &Probe) -> Result<Self, ProjectError> {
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

        let stat = probe.stat_dir(path, &fd)?;
        let root_identity = match probe.probe_filesystem(path, &fd)? {
            FilesystemProbe::Btrfs { fsid, subvol_id } => {
                format_btrfs_v1(&fsid, subvol_id, &stat.inode, stat.birth_time.as_deref())
            }
            FilesystemProbe::BtrfsUnavailable => {
                return Err(ProjectError::Root(RootState::Unavailable));
            }
            FilesystemProbe::NonBtrfs => {
                format_posix_v1(&stat.device, &stat.inode, stat.birth_time.as_deref())
            }
        };

        let identity = RootIdentity {
            device: stat.device,
            inode: stat.inode,
            birth_time: stat.birth_time,
            root_identity,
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
