use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fs::File,
    io::{self, Read},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::ffi::OsStringExt,
    },
    path::{Component, Path, PathBuf},
};

use rustix::{
    fs::{self, FileType, Mode, OFlags},
    io::Errno,
};
use serde::Serialize;

use crate::repositories::projects::linux_btrfs_fsid;

use super::{
    DataIssue, IssueCode, Source, Status,
    procfs::{MAX_SAFE_INTEGER, source_error},
};

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW);

const PATH_STEP_FLAGS: OFlags = OFlags::PATH.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

const MOUNTINFO_LIMIT: usize = 256 * 1_024;
const MAX_SYMLINK_HOPS: usize = 40;

const NFS_SUPER_MAGIC: u32 = 0x0000_6969;
const SMB_SUPER_MAGIC: u32 = 0x0000_517b;
const SMB2_MAGIC_NUMBER: u32 = 0xfe53_4d42;
const CIFS_MAGIC_NUMBER: u32 = 0xff53_4d42;
const FUSE_SUPER_MAGIC: u32 = 0x6573_5546;
const FUSE_CTL_SUPER_MAGIC: u32 = 0x6573_5543;
const AUTOFS_SUPER_MAGIC: u32 = 0x0000_0187;
const CEPH_SUPER_MAGIC: u32 = 0x00c3_6400;
const V9FS_MAGIC: u32 = 0x0102_1997;
const AFS_SUPER_MAGIC: u32 = 0x5346_414f;
const NCP_SUPER_MAGIC: u32 = 0x0000_564c;
const CODA_SUPER_MAGIC: u32 = 0x7375_7245;
const LUSTRE_SUPER_MAGIC: u32 = 0x0bd0_0bd0;

const BTRFS_MAGIC: u32 = 0x9123_683e;
const EXT4_MAGIC: u32 = 0x0000_ef53;
const XFS_MAGIC: u32 = 0x5846_5342;
const TMPFS_MAGIC: u32 = 0x0102_1994;
const F2FS_MAGIC: u32 = 0xf2f5_2010;
const OVERLAYFS_MAGIC: u32 = 0x794c_7630;
const ZFS_MAGIC: u32 = 0x2fc1_2fc1;
const VFAT_MAGIC: u32 = 0x0000_4d44;
const EXFAT_MAGIC: u32 = 0x2011_bab0;
const NTFS_MAGIC: u32 = 0x5346_544e;
const SQUASHFS_MAGIC: u32 = 0x7371_7368;
const RAMFS_MAGIC: u32 = 0x8584_58f6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum StorageMountId {
    Root,
    Home,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StorageMount {
    pub(super) id: StorageMountId,
    pub(super) label: String,
    pub(super) mount_point: String,
    pub(super) filesystem: String,
    pub(super) shared_home: bool,
    pub(super) total_bytes: u64,
    pub(super) used_bytes: u64,
    pub(super) available_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Storage {
    pub(super) status: Status,
    pub(super) mounts: Vec<StorageMount>,
    pub(super) issue: Option<DataIssue>,
}

impl Storage {
    pub(super) fn unavailable(code: IssueCode) -> Self {
        Self {
            status: Status::Unavailable,
            mounts: Vec::new(),
            issue: Some(DataIssue::new(Source::Storage, code)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PoolIdentity {
    Btrfs([u8; 16]),
    Device(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProbedTarget {
    pub(super) pool: PoolIdentity,
    pub(super) filesystem: String,
    pub(super) total_bytes: u64,
    pub(super) used_bytes: u64,
    pub(super) available_bytes: u64,
}

pub(super) trait StorageProbe: Send + Sync {
    fn home_dir(&self) -> Option<PathBuf>;
    fn probe_mount(&self, path: &Path) -> Result<ProbedTarget, IssueCode>;

    fn read_storage(&self) -> Storage {
        read_storage_with(self.home_dir(), |path| self.probe_mount(path))
    }
}

pub(super) struct LinuxStorageProbe {
    proc_root: PathBuf,
    fs_root: PathBuf,
}

impl LinuxStorageProbe {
    pub(super) fn new(proc_root: PathBuf) -> Self {
        Self {
            proc_root,
            fs_root: PathBuf::from("/"),
        }
    }

    #[cfg(test)]
    pub(super) fn with_roots(proc_root: PathBuf, fs_root: PathBuf) -> Self {
        Self { proc_root, fs_root }
    }

    fn probe_mount_with_table(
        &self,
        path: &Path,
        mount_table: &MountTable,
    ) -> Result<ProbedTarget, IssueCode> {
        let (dir_fd, stat) = open_verified_dir(&self.fs_root, path, mount_table)?;

        let mut statfs_buf = MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: `dir_fd` is a valid open directory descriptor (`O_PATH`) and `statfs_buf` is zeroed writable storage.
        let rc = unsafe { libc::fstatfs(dir_fd.as_raw_fd(), statfs_buf.as_mut_ptr()) };
        if rc != 0 {
            return Err(source_error(io::Error::last_os_error()));
        }
        // SAFETY: `libc::fstatfs` succeeded and initialized `statfs_buf`.
        let statfs_buf = unsafe { statfs_buf.assume_init() };

        let magic = statfs_buf.f_type as u32;
        if is_unsupported_remote_or_virtual_fs(magic) {
            return Err(IssueCode::UnsupportedFs);
        }

        let unit = if statfs_buf.f_frsize > 0 {
            statfs_buf.f_frsize as u64
        } else if statfs_buf.f_bsize > 0 {
            statfs_buf.f_bsize as u64
        } else {
            return Err(IssueCode::MalformedData);
        };

        if statfs_buf.f_blocks == 0 {
            return Err(IssueCode::MalformedData);
        }

        let total_blocks = statfs_buf.f_blocks;
        let free_blocks = statfs_buf.f_bfree.min(total_blocks);
        let avail_blocks = statfs_buf.f_bavail.min(total_blocks);

        let total_bytes = total_blocks
            .checked_mul(unit)
            .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
            .ok_or(IssueCode::MalformedData)?;
        let free_bytes = free_blocks
            .checked_mul(unit)
            .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
            .ok_or(IssueCode::MalformedData)?;
        let available_bytes = avail_blocks
            .checked_mul(unit)
            .filter(|&bytes| bytes <= MAX_SAFE_INTEGER)
            .ok_or(IssueCode::MalformedData)?;
        let used_bytes = total_bytes.saturating_sub(free_bytes);

        let pool = if magic == BTRFS_MAGIC {
            match fs::openat(&dir_fd, ".", DIR_FLAGS, Mode::empty())
                .ok()
                .and_then(|rd_fd| linux_btrfs_fsid(&rd_fd))
            {
                Some(fsid) => PoolIdentity::Btrfs(fsid),
                None => PoolIdentity::Device(stat.st_dev),
            }
        } else {
            PoolIdentity::Device(stat.st_dev)
        };

        Ok(ProbedTarget {
            pool,
            filesystem: filesystem_name(magic).to_owned(),
            total_bytes,
            used_bytes,
            available_bytes,
        })
    }
}

impl StorageProbe for LinuxStorageProbe {
    fn home_dir(&self) -> Option<PathBuf> {
        let raw = std::env::var_os("HOME")?;
        if raw.is_empty() || raw.as_encoded_bytes().contains(&0) {
            return None;
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() || path == Path::new("/") {
            return None;
        }
        Some(path)
    }

    fn probe_mount(&self, path: &Path) -> Result<ProbedTarget, IssueCode> {
        let mount_table = read_mount_table(&self.proc_root)?;
        self.probe_mount_with_table(path, &mount_table)
    }

    fn read_storage(&self) -> Storage {
        let mount_table = match read_mount_table(&self.proc_root) {
            Ok(table) => table,
            Err(code) => return Storage::unavailable(code),
        };
        read_storage_with(self.home_dir(), |path| {
            self.probe_mount_with_table(path, &mount_table)
        })
    }
}

#[cfg(test)]
pub(super) struct MissingStorageProbe;

#[cfg(test)]
impl StorageProbe for MissingStorageProbe {
    fn home_dir(&self) -> Option<PathBuf> {
        None
    }

    fn probe_mount(&self, _path: &Path) -> Result<ProbedTarget, IssueCode> {
        Err(IssueCode::SourceMissing)
    }
}

fn read_storage_with(
    home_dir: Option<PathBuf>,
    mut probe_mount: impl FnMut(&Path) -> Result<ProbedTarget, IssueCode>,
) -> Storage {
    let root = match probe_mount(Path::new("/")) {
        Ok(target) => target,
        Err(code) => return Storage::unavailable(code),
    };

    let Some(home_path) = home_dir else {
        return Storage {
            status: Status::Ready,
            mounts: vec![mount_from_target(
                StorageMountId::Root,
                "Root",
                "/",
                false,
                root,
            )],
            issue: None,
        };
    };

    match probe_mount(&home_path) {
        Ok(home) if home.pool == root.pool => Storage {
            status: Status::Ready,
            mounts: vec![mount_from_target(
                StorageMountId::Root,
                "Root & Home",
                "/",
                true,
                root,
            )],
            issue: None,
        },
        Ok(home) => Storage {
            status: Status::Ready,
            mounts: vec![
                mount_from_target(StorageMountId::Root, "Root", "/", false, root),
                mount_from_target(StorageMountId::Home, "Home", "/home", false, home),
            ],
            issue: None,
        },
        Err(code) => Storage {
            status: Status::Ready,
            mounts: vec![mount_from_target(
                StorageMountId::Root,
                "Root",
                "/",
                false,
                root,
            )],
            issue: Some(DataIssue::new(Source::Storage, code)),
        },
    }
}

struct MountTable {
    effective_mounts: HashMap<PathBuf, String>,
}

impl MountTable {
    fn parse(bytes: &[u8]) -> Result<Self, IssueCode> {
        let mut effective_mounts = HashMap::new();
        for raw_line in bytes.split(|&b| b == b'\n') {
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if line.is_empty() {
                continue;
            }
            let mut tokens = line.split(|&b| b == b' ').filter(|tok| !tok.is_empty());
            // Fields 0..=3: mount_id, parent_id, major:minor, root.
            for _ in 0..4 {
                if tokens.next().is_none() {
                    return Err(IssueCode::MalformedData);
                }
            }
            let mount_point_raw = tokens.next().ok_or(IssueCode::MalformedData)?;
            let _mount_opts = tokens.next().ok_or(IssueCode::MalformedData)?;

            let mut found_separator = false;
            for tok in &mut tokens {
                if tok == b"-" {
                    found_separator = true;
                    break;
                }
            }
            if !found_separator {
                return Err(IssueCode::MalformedData);
            }

            let fstype_raw = tokens.next().ok_or(IssueCode::MalformedData)?;
            let mp_bytes = unescape_mountinfo_bytes(mount_point_raw)?;
            let mount_point = normalize_mount_point(&PathBuf::from(OsString::from_vec(mp_bytes)))?;
            let fstype_bytes = unescape_mountinfo_bytes(fstype_raw)?;
            let fstype = String::from_utf8(fstype_bytes).map_err(|_| IssueCode::MalformedData)?;

            // Later mounts at the exact same canonical mountpoint overmount earlier ones.
            effective_mounts.insert(mount_point, fstype);
        }

        if !effective_mounts.contains_key(Path::new("/")) {
            return Err(IssueCode::MalformedData);
        }

        Ok(Self { effective_mounts })
    }

    fn check_supported(&self, canonical_path: &Path) -> Result<(), IssueCode> {
        let mut prefix = PathBuf::from("/");
        self.check_prefix(&prefix)?;
        for component in canonical_path.components() {
            if let Component::Normal(part) = component {
                prefix.push(part);
                self.check_prefix(&prefix)?;
            }
        }
        Ok(())
    }

    fn check_prefix(&self, prefix: &Path) -> Result<(), IssueCode> {
        if let Some(fstype) = self.effective_mounts.get(prefix)
            && is_unsupported_fstype(fstype)
        {
            return Err(IssueCode::UnsupportedFs);
        }
        Ok(())
    }
}

fn read_mount_table(proc_root: &Path) -> Result<MountTable, IssueCode> {
    let path = proc_root.join("self/mountinfo");
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(source_error)?
        .take((MOUNTINFO_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(source_error)?;
    if bytes.len() > MOUNTINFO_LIMIT {
        return Err(IssueCode::LimitReached);
    }
    MountTable::parse(&bytes)
}

fn unescape_mountinfo_bytes(raw: &[u8]) -> Result<Vec<u8>, IssueCode> {
    if raw.is_empty() {
        return Err(IssueCode::MalformedData);
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut idx = 0;
    while idx < raw.len() {
        let byte = raw[idx];
        if byte == 0 {
            return Err(IssueCode::MalformedData);
        }
        if byte == b'\\' {
            if idx + 3 >= raw.len() {
                return Err(IssueCode::MalformedData);
            }
            let (d0, d1, d2) = (raw[idx + 1], raw[idx + 2], raw[idx + 3]);
            if !(b'0'..=b'3').contains(&d0)
                || !(b'0'..=b'7').contains(&d1)
                || !(b'0'..=b'7').contains(&d2)
            {
                return Err(IssueCode::MalformedData);
            }
            let decoded = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
            if decoded == 0 {
                return Err(IssueCode::MalformedData);
            }
            out.push(decoded);
            idx += 4;
        } else {
            out.push(byte);
            idx += 1;
        }
    }
    Ok(out)
}

fn normalize_mount_point(path: &Path) -> Result<PathBuf, IssueCode> {
    if !path.is_absolute() {
        return Err(IssueCode::MalformedData);
    }
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir | Component::Prefix(_) => return Err(IssueCode::MalformedData),
        }
    }
    Ok(out)
}

enum StepOp {
    ResetRoot,
    Parent,
    Normal(OsString),
}

fn path_to_ops(path: &Path) -> Result<Vec<StepOp>, IssueCode> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(IssueCode::SourceMissing);
    }
    let mut ops = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => ops.push(StepOp::ResetRoot),
            Component::CurDir => {}
            Component::ParentDir => ops.push(StepOp::Parent),
            Component::Normal(name) => ops.push(StepOp::Normal(name.to_os_string())),
            Component::Prefix(_) => return Err(IssueCode::MalformedData),
        }
    }
    Ok(ops)
}

fn open_verified_dir(
    fs_root: &Path,
    target: &Path,
    mount_table: &MountTable,
) -> Result<(OwnedFd, fs::Stat), IssueCode> {
    if !target.is_absolute() || target.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(IssueCode::SourceMissing);
    }

    mount_table.check_supported(Path::new("/"))?;
    let root_fd = fs::open(fs_root, PATH_STEP_FLAGS | OFlags::DIRECTORY, Mode::empty())
        .map_err(open_errno)?;

    let mut stack: Vec<(OsString, OwnedFd)> = Vec::new();
    let mut queue: VecDeque<StepOp> = path_to_ops(target)?.into();
    let mut symlink_hops = 0usize;

    while let Some(op) = queue.pop_front() {
        match op {
            StepOp::ResetRoot => {
                stack.clear();
                mount_table.check_supported(Path::new("/"))?;
            }
            StepOp::Parent => {
                stack.pop();
            }
            StepOp::Normal(name) => {
                let mut next_path = PathBuf::from("/");
                for (part, _) in &stack {
                    next_path.push(part);
                }
                next_path.push(&name);
                mount_table.check_supported(&next_path)?;

                let top_fd = stack.last().map(|(_, fd)| fd).unwrap_or(&root_fd);
                let step_fd = fs::openat(top_fd, &name, PATH_STEP_FLAGS, Mode::empty())
                    .map_err(open_errno)?;
                let stat = fs::fstat(&step_fd).map_err(open_errno)?;
                match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Symlink => {
                        symlink_hops += 1;
                        if symlink_hops > MAX_SYMLINK_HOPS {
                            return Err(IssueCode::ReadFailed);
                        }
                        let raw_target =
                            fs::readlinkat(top_fd, &name, Vec::new()).map_err(open_errno)?;
                        let link_path = PathBuf::from(OsString::from_vec(raw_target.into_bytes()));
                        let link_ops = path_to_ops(&link_path)?;
                        for link_op in link_ops.into_iter().rev() {
                            queue.push_front(link_op);
                        }
                    }
                    FileType::Directory => {
                        stack.push((name, step_fd));
                    }
                    _ => return Err(IssueCode::SourceMissing),
                }
            }
        }
    }

    let final_fd = stack.pop().map(|(_, fd)| fd).unwrap_or(root_fd);
    let final_stat = fs::fstat(&final_fd).map_err(open_errno)?;
    if FileType::from_raw_mode(final_stat.st_mode) != FileType::Directory {
        return Err(IssueCode::SourceMissing);
    }
    Ok((final_fd, final_stat))
}

fn mount_from_target(
    id: StorageMountId,
    label: &str,
    mount_point: &str,
    shared_home: bool,
    target: ProbedTarget,
) -> StorageMount {
    StorageMount {
        id,
        label: label.to_owned(),
        mount_point: mount_point.to_owned(),
        filesystem: target.filesystem,
        shared_home,
        total_bytes: target.total_bytes,
        used_bytes: target.used_bytes,
        available_bytes: target.available_bytes,
    }
}

fn is_unsupported_fstype(fstype: &str) -> bool {
    let lower = fstype.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "nfs"
            | "nfs4"
            | "cifs"
            | "smb"
            | "smb2"
            | "smb3"
            | "smbfs"
            | "fuse"
            | "fuseblk"
            | "fusectl"
            | "autofs"
            | "ceph"
            | "9p"
            | "afs"
            | "ncpfs"
            | "coda"
            | "glusterfs"
            | "lustre"
            | "sshfs"
            | "rclone"
    ) || lower.starts_with("fuse.")
        || lower.starts_with("fuseblk.")
}

fn is_unsupported_remote_or_virtual_fs(magic: u32) -> bool {
    matches!(
        magic,
        NFS_SUPER_MAGIC
            | SMB_SUPER_MAGIC
            | SMB2_MAGIC_NUMBER
            | CIFS_MAGIC_NUMBER
            | FUSE_SUPER_MAGIC
            | FUSE_CTL_SUPER_MAGIC
            | AUTOFS_SUPER_MAGIC
            | CEPH_SUPER_MAGIC
            | V9FS_MAGIC
            | AFS_SUPER_MAGIC
            | NCP_SUPER_MAGIC
            | CODA_SUPER_MAGIC
            | LUSTRE_SUPER_MAGIC
    )
}

fn filesystem_name(magic: u32) -> &'static str {
    match magic {
        BTRFS_MAGIC => "btrfs",
        EXT4_MAGIC => "ext4",
        XFS_MAGIC => "xfs",
        TMPFS_MAGIC => "tmpfs",
        F2FS_MAGIC => "f2fs",
        OVERLAYFS_MAGIC => "overlay",
        ZFS_MAGIC => "zfs",
        VFAT_MAGIC => "vfat",
        EXFAT_MAGIC => "exfat",
        NTFS_MAGIC => "ntfs",
        SQUASHFS_MAGIC => "squashfs",
        RAMFS_MAGIC => "ramfs",
        _ => "other",
    }
}

fn open_errno(error: Errno) -> IssueCode {
    match error {
        Errno::NOENT | Errno::NOTDIR => IssueCode::SourceMissing,
        Errno::ACCESS | Errno::PERM => IssueCode::PermissionDenied,
        _ => IssueCode::ReadFailed,
    }
}
