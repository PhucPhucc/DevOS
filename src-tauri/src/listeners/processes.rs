use std::{
    collections::{HashMap, HashSet},
    ffi::CStr,
    fs::File,
    io::Read,
    mem::MaybeUninit,
    path::Path,
    time::Instant,
};

use rustix::{
    fd::AsFd,
    fs::{Dir, Mode, OFlags, RawDir, fstat, open, openat, readlinkat_raw},
    io::Errno,
    process::geteuid,
};
use serde::Serialize;

use super::{
    Issue, IssueCode, IssueTally,
    tables::{Listener, Source, decimal, open_error},
    utc_now,
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const PIN_DIRECTORY: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const COMM_BYTES: u64 = 64;

pub(super) const PID_LIMIT: usize = 4_096;
pub(super) const FD_LIMIT: usize = 65_536;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProcessSnapshot {
    pub(super) sampled_at: String,
    pub(super) processes: Vec<ProcessAttribution>,
    pub(super) issues: Vec<Issue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProcessAttribution {
    pub(super) id: String,
    pub(super) pid: Option<u32>,
    pub(super) process_name: Option<String>,
    pub(super) issue: Option<IssueCode>,
}

enum Match {
    Single {
        pid: u32,
        name: Result<String, IssueCode>,
    },
    Multiple,
}

struct Scan<'a> {
    interested: HashSet<u64>,
    matches: HashMap<u64, Match>,
    vanished: HashSet<u64>,
    issues: IssueTally,
    descriptors: usize,
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
}

pub(super) fn read(
    root: &Path,
    listeners: &[Listener],
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<ProcessSnapshot, time::error::Format> {
    let mut scan = Scan {
        interested: listeners.iter().filter_map(|row| row.inode).collect(),
        matches: HashMap::new(),
        vanished: HashSet::new(),
        issues: IssueTally::default(),
        descriptors: 0,
        deadline,
        cancelled,
    };
    let abort = if scan.interested.is_empty() {
        None
    } else {
        scan.walk(root).err()
    };
    if let Some(code) = abort {
        scan.issues.add(code);
    }
    let processes = listeners
        .iter()
        .map(|row| {
            let (pid, process_name, issue) =
                match row.inode.and_then(|inode| scan.matches.get(&inode)) {
                    Some(Match::Single {
                        pid,
                        name: Ok(name),
                    }) => (Some(*pid), Some(name.clone()), None),
                    Some(Match::Single {
                        pid,
                        name: Err(code),
                    }) => (Some(*pid), None, Some(*code)),
                    Some(Match::Multiple) => (None, None, Some(IssueCode::MultipleProcesses)),
                    None => {
                        let issue = row.socket_identity_issue.or(abort).unwrap_or_else(|| {
                            if row
                                .inode
                                .is_some_and(|inode| scan.vanished.contains(&inode))
                            {
                                IssueCode::ProcessExited
                            } else {
                                IssueCode::ProcessNotVisible
                            }
                        });
                        (None, None, Some(issue))
                    }
                };
            ProcessAttribution {
                id: row.id.clone(),
                pid,
                process_name,
                issue,
            }
        })
        .collect();
    Ok(ProcessSnapshot {
        sampled_at: utc_now()?,
        processes,
        issues: scan.issues.into_issues(Source::Processes).collect(),
    })
}

impl Scan<'_> {
    fn check_budget(&self) -> Result<(), IssueCode> {
        if (self.cancelled)() {
            Err(IssueCode::Paused)
        } else if Instant::now() >= self.deadline {
            Err(IssueCode::Timeout)
        } else {
            Ok(())
        }
    }

    fn walk(&mut self, root: &Path) -> Result<(), IssueCode> {
        self.check_budget()?;
        let directory = open(root, DIRECTORY, Mode::empty()).map_err(open_error)?;
        let entries = Dir::read_from(&directory).map_err(open_error)?;
        let uid = geteuid().as_raw();
        let mut pids = 0;
        for entry in entries {
            self.check_budget()?;
            let entry = entry.map_err(open_error)?;
            let Some(pid) = decimal::<u32>(entry.file_name().to_bytes()) else {
                continue;
            };
            pids += 1;
            if pids > PID_LIMIT {
                return Err(IssueCode::LimitReached);
            }
            // A pinned /proc/<pid> handle cannot refer to a replacement PID
            // after this process exits. Check ownership on that same handle.
            let process = match openat(&directory, entry.file_name(), PIN_DIRECTORY, Mode::empty())
            {
                Ok(process) => process,
                Err(error) => {
                    self.issues.add(process_error(error));
                    continue;
                }
            };
            match fstat(&process) {
                Ok(metadata) if metadata.st_uid == uid => self.visit(pid, &process)?,
                Ok(_) => {}
                Err(error) => self.issues.add(process_error(error)),
            }
        }
        Ok(())
    }

    fn visit(&mut self, pid: u32, process: impl AsFd) -> Result<(), IssueCode> {
        let directory = match openat(&process, "fd", DIRECTORY | OFlags::NOFOLLOW, Mode::empty()) {
            Ok(directory) => directory,
            Err(error) => {
                self.issues.add(process_error(error));
                return Ok(());
            }
        };

        let mut buffer = [MaybeUninit::uninit(); 8_192];
        let mut fds = RawDir::new(&directory, &mut buffer);
        let mut name = None;
        while let Some(entry) = fds.next() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.issues.add(process_error(error));
                    break;
                }
            };
            let fd = entry.file_name();
            if decimal::<u32>(fd.to_bytes()).is_none() {
                continue;
            }
            if self.descriptors == FD_LIMIT {
                return Err(IssueCode::LimitReached);
            }
            self.descriptors += 1;
            if self.descriptors.is_multiple_of(64) {
                self.check_budget()?;
            }
            let inode = match socket_inode(&directory, fd) {
                Ok(Some(inode)) if self.interested.contains(&inode) => inode,
                Ok(_) => continue,
                Err(error) => {
                    self.issues.add(process_error(error));
                    continue;
                }
            };
            let name = name.get_or_insert_with(|| read_comm(&process));
            // Recheck the exact descriptor after reading comm. A vanished or
            // replaced descriptor cannot attest to the process of this socket.
            match socket_inode(&directory, fd) {
                Ok(Some(still_open)) if still_open == inode => {
                    self.record(inode, pid, name);
                }
                Ok(_) => {
                    self.vanished.insert(inode);
                    self.issues.add(IssueCode::ProcessExited);
                }
                Err(error) => {
                    self.vanished.insert(inode);
                    self.issues.add(process_error(error));
                }
            }
        }
        self.check_budget()
    }

    fn record(&mut self, inode: u64, pid: u32, name: &Result<String, IssueCode>) {
        use std::collections::hash_map::Entry;
        match self.matches.entry(inode) {
            Entry::Vacant(entry) => {
                entry.insert(Match::Single {
                    pid,
                    name: name.clone(),
                });
            }
            Entry::Occupied(mut entry) if matches!(entry.get(), Match::Single { pid: other, .. } if *other != pid) =>
            {
                entry.insert(Match::Multiple);
            }
            Entry::Occupied(_) => {}
        }
    }
}

fn socket_inode(directory: impl AsFd, fd: &CStr) -> Result<Option<u64>, Errno> {
    let mut bytes = [0; 64];
    let length = readlinkat_raw(directory, fd, &mut bytes[..])?;
    Ok(bytes[..length]
        .strip_prefix(b"socket:[")
        .and_then(|suffix| suffix.strip_suffix(b"]"))
        .and_then(decimal))
}

fn read_comm(process: impl AsFd) -> Result<String, IssueCode> {
    let file = openat(
        process,
        "comm",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(process_error)?;
    let mut bytes = Vec::new();
    File::from(file)
        .take(COMM_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(IssueCode::from_io)?;
    if bytes.len() as u64 > COMM_BYTES {
        return Err(IssueCode::LimitReached);
    }
    let name = String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect::<String>();
    if name.trim().is_empty() {
        return Err(IssueCode::MalformedData);
    }
    Ok(name)
}

fn process_error(error: Errno) -> IssueCode {
    if matches!(error, Errno::NOENT | Errno::SRCH) {
        IssueCode::ProcessExited
    } else {
        open_error(error)
    }
}
