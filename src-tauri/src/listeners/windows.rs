use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    mem::{offset_of, size_of},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tauri::async_runtime::{self, Mutex};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, FILETIME,
            HANDLE, NO_ERROR, STILL_ACTIVE,
        },
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID,
            MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
            MIB_UDP6ROW_OWNER_PID, MIB_UDP6TABLE_OWNER_PID, MIB_UDPROW_OWNER_PID,
            MIB_UDPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER, UDP_TABLE_OWNER_PID,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
        Security::{
            CopySid, EqualSid, GetLengthSid, GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_ID_INFO, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GETFINALPATHNAMEBYHANDLE_FLAGS,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
            OPEN_EXISTING, VOLUME_NAME_DOS,
        },
        System::Threading::{
            GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
            PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::repositories::{
    projects::{ProjectError, RootState, StoredProject},
    settings::SettingsRepository,
};

const TABLE_CACHE_AGE: Duration = Duration::from_millis(750);
const TABLE_BUDGET: Duration = Duration::from_millis(200);
const SCAN_BUDGET: Duration = Duration::from_millis(250);
const IPC_DEADLINE: Duration = Duration::from_millis(650);
const PROJECT_LIMIT: i64 = 4_096;
const TABLE_BYTES: usize = 4 * 1_024 * 1_024;
const ROW_LIMIT: usize = 1_024;
const MAX_TABLE_RETRIES: usize = 4;
const MAX_IMAGE_PATH_CHARS: usize = 4_096;
const MAX_PROCESS_NAME_CHARS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
enum Source {
    Tcp4,
    Tcp6,
    Udp4,
    Udp6,
    Processes,
}

impl Source {
    fn tag(self) -> &'static str {
        match self {
            Self::Tcp4 => "tcp4",
            Self::Tcp6 => "tcp6",
            Self::Udp4 => "udp4",
            Self::Udp6 => "udp6",
            Self::Processes => "processes",
        }
    }

    fn protocol(self) -> Protocol {
        match self {
            Self::Tcp4 | Self::Tcp6 => Protocol::Tcp,
            Self::Udp4 | Self::Udp6 => Protocol::Udp,
            Self::Processes => unreachable!("processes have no protocol"),
        }
    }

    fn address_family(self) -> AddressFamily {
        match self {
            Self::Tcp4 | Self::Udp4 => AddressFamily::Ipv4,
            Self::Tcp6 | Self::Udp6 => AddressFamily::Ipv6,
            Self::Processes => unreachable!("processes have no address family"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Coverage {
    Complete,
    Partial,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum IssueCode {
    SourceMissing,
    PermissionDenied,
    ReadFailed,
    MalformedData,
    LimitReached,
    Timeout,
    Paused,
    SocketIdentityUnavailable,
    ProcessNotVisible,
    ProcessExited,
    #[allow(dead_code)]
    MultipleProcesses,
    OutsideRegisteredProjects,
    RegistryUnavailable,
    ProjectRootUnavailable,
    CwdUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Issue {
    source: Source,
    code: IssueCode,
    affected_count: u32,
}

#[derive(Default)]
struct IssueTally(BTreeMap<IssueCode, u32>);

impl IssueTally {
    fn add(&mut self, code: IssueCode) {
        *self.0.entry(code).or_default() += 1;
    }

    fn into_issues(self, source: Source) -> impl Iterator<Item = Issue> {
        self.0.into_iter().map(move |(code, affected_count)| Issue {
            source,
            code,
            affected_count,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    source: Source,
    status: Coverage,
    observed_count: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum AddressFamily {
    Ipv4,
    Ipv6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum OwnerScope {
    Mine,
    Other,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Listener {
    id: String,
    inode: Option<String>,
    protocol: Protocol,
    address_family: AddressFamily,
    local_address: IpAddr,
    local_port: u16,
    is_wildcard: bool,
    owner_uid: Option<u32>,
    owner_scope: OwnerScope,
    owner_issue: Option<IssueCode>,
    socket_identity_issue: Option<IssueCode>,
    #[serde(skip)]
    owning_pid: u32,
    #[serde(skip)]
    start_ticks: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListenerSnapshot {
    sampled_at: String,
    tables: [Table; 4],
    listeners: Vec<Listener>,
    issues: Vec<Issue>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ListenerCounts {
    sampled_at: String,
    tables: [Table; 4],
    issues: Vec<Issue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessAttribution {
    id: String,
    pid: Option<u32>,
    process_name: Option<String>,
    issue: Option<IssueCode>,
    project_id: Option<String>,
    project_match_reason: Option<IssueCode>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProcessSnapshot {
    sampled_at: String,
    processes: Vec<ProcessAttribution>,
    issues: Vec<Issue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    Internal,
    Timeout,
    Paused,
    Busy,
}

impl ListenerSnapshot {
    fn counts(&self) -> ListenerCounts {
        ListenerCounts {
            sampled_at: self.sampled_at.clone(),
            tables: self.tables.clone(),
            issues: self.issues.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RawSocketRow {
    local_address: IpAddr,
    local_port: u16,
    owning_pid: u32,
    tcp_listening: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OwnerInfo {
    scope: OwnerScope,
    owner_issue: Option<IssueCode>,
    start_ticks: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbedProcess {
    pid: u32,
    name: String,
    image_path: Option<PathBuf>,
}

trait SocketTableSource: Send + Sync {
    fn read_table(&self, source: Source) -> Result<Vec<RawSocketRow>, IssueCode>;
}

trait ProcessProbe: Send + Sync {
    fn classify_owner(&self, pid: u32) -> OwnerInfo;
    fn inspect_process(
        &self,
        pid: u32,
        expected_start_ticks: Option<u64>,
    ) -> Result<ProbedProcess, IssueCode>;
    fn match_project(
        &self,
        image_path: &Path,
        projects: &[StoredProject],
    ) -> Result<String, IssueCode>;
}

#[derive(Default)]
struct Win32SocketTableSource;

impl SocketTableSource for Win32SocketTableSource {
    fn read_table(&self, source: Source) -> Result<Vec<RawSocketRow>, IssueCode> {
        match source {
            Source::Tcp4 => read_tcp4_table(),
            Source::Tcp6 => read_tcp6_table(),
            Source::Udp4 => read_udp4_table(),
            Source::Udp6 => read_udp6_table(),
            Source::Processes => Err(IssueCode::SourceMissing),
        }
    }
}

#[derive(Default)]
struct Win32ProcessProbe;

impl ProcessProbe for Win32ProcessProbe {
    fn classify_owner(&self, pid: u32) -> OwnerInfo {
        classify_windows_owner(pid)
    }

    fn inspect_process(
        &self,
        pid: u32,
        expected_start_ticks: Option<u64>,
    ) -> Result<ProbedProcess, IssueCode> {
        inspect_windows_process(pid, expected_start_ticks)
    }

    fn match_project(
        &self,
        image_path: &Path,
        projects: &[StoredProject],
    ) -> Result<String, IssueCode> {
        match_exe_project(image_path, projects)
    }
}

struct CachedTables {
    completed_at: Instant,
    snapshot: Arc<ListenerSnapshot>,
}

struct CachedCounts {
    completed_at: Instant,
    counts: ListenerCounts,
}

#[derive(Clone)]
pub(crate) struct Listeners {
    tables: Arc<Mutex<Option<CachedTables>>>,
    counts_cache: Arc<Mutex<Option<CachedCounts>>>,
    process_scan: Arc<Mutex<()>>,
    generation: Arc<AtomicU64>,
    socket_source: Arc<dyn SocketTableSource>,
    process_probe: Arc<dyn ProcessProbe>,
}

impl Default for Listeners {
    fn default() -> Self {
        Self {
            tables: Arc::new(Mutex::new(None)),
            counts_cache: Arc::new(Mutex::new(None)),
            process_scan: Arc::new(Mutex::new(())),
            generation: Arc::new(AtomicU64::new(0)),
            socket_source: Arc::new(Win32SocketTableSource),
            process_probe: Arc::new(Win32ProcessProbe),
        }
    }
}

impl Listeners {
    pub(crate) fn mark_inactive(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) async fn counts(&self) -> Result<ListenerCounts, ReadError> {
        let requested_at = Instant::now();
        let deadline = tokio::time::Instant::from_std(requested_at + IPC_DEADLINE);

        // Reuse a fresh full snapshot if one was just captured so consecutive
        // `list_listeners` + `get_listener_counts` calls observe consistent timestamps & counts.
        {
            let tables_guard = tokio::time::timeout_at(deadline, self.tables.lock())
                .await
                .map_err(|_| ReadError::Timeout)?;
            if let Some(cached) = tables_guard.as_ref()
                && requested_at.saturating_duration_since(cached.completed_at) < TABLE_CACHE_AGE
            {
                return Ok(cached.snapshot.counts());
            }
        }

        let mut cache =
            tokio::time::timeout_at(deadline, Arc::clone(&self.counts_cache).lock_owned())
                .await
                .map_err(|_| ReadError::Timeout)?;
        if let Some(cached) = cache.as_ref()
            && requested_at.saturating_duration_since(cached.completed_at) < TABLE_CACHE_AGE
        {
            return Ok(cached.counts.clone());
        }

        let socket_source = Arc::clone(&self.socket_source);
        let process_probe = Arc::clone(&self.process_probe);
        let work = async_runtime::spawn_blocking(move || {
            if Instant::now() >= deadline.into_std() {
                return Err(ReadError::Timeout);
            }
            // Fast Overview path: zero OpenProcess/OpenProcessToken handles.
            let snapshot = read_tables(
                socket_source.as_ref(),
                process_probe.as_ref(),
                false,
                Instant::now() + TABLE_BUDGET,
            )
            .map_err(|_| ReadError::Internal)?;
            let counts = snapshot.counts();
            *cache = Some(CachedCounts {
                completed_at: Instant::now(),
                counts: counts.clone(),
            });
            Ok(counts)
        });
        tokio::time::timeout_at(deadline, work)
            .await
            .map_err(|_| ReadError::Timeout)?
            .map_err(|_| ReadError::Internal)?
    }

    pub(crate) async fn snapshot(&self) -> Result<Arc<ListenerSnapshot>, ReadError> {
        let requested_at = Instant::now();
        let deadline = tokio::time::Instant::from_std(requested_at + IPC_DEADLINE);
        let mut cache = tokio::time::timeout_at(deadline, Arc::clone(&self.tables).lock_owned())
            .await
            .map_err(|_| ReadError::Timeout)?;
        if let Some(cached) = cache.as_ref()
            && requested_at.saturating_duration_since(cached.completed_at) < TABLE_CACHE_AGE
        {
            return Ok(Arc::clone(&cached.snapshot));
        }

        let socket_source = Arc::clone(&self.socket_source);
        let process_probe = Arc::clone(&self.process_probe);
        let work = async_runtime::spawn_blocking(move || {
            if Instant::now() >= deadline.into_std() {
                return Err(ReadError::Timeout);
            }
            let snapshot = read_tables(
                socket_source.as_ref(),
                process_probe.as_ref(),
                true,
                Instant::now() + TABLE_BUDGET,
            )
            .map(Arc::new)
            .map_err(|_| ReadError::Internal)?;
            *cache = Some(CachedTables {
                completed_at: Instant::now(),
                snapshot: Arc::clone(&snapshot),
            });
            Ok(snapshot)
        });
        let snapshot = tokio::time::timeout_at(deadline, work)
            .await
            .map_err(|_| ReadError::Timeout)?
            .map_err(|_| ReadError::Internal)??;
        if let Ok(mut counts_guard) = self.counts_cache.try_lock() {
            *counts_guard = Some(CachedCounts {
                completed_at: Instant::now(),
                counts: snapshot.counts(),
            });
        }
        Ok(snapshot)
    }

    pub(crate) async fn processes(
        &self,
        storage: Option<&SettingsRepository>,
    ) -> Result<ProcessSnapshot, ReadError> {
        let guard = Arc::clone(&self.process_scan)
            .try_lock_owned()
            .map_err(|_| ReadError::Busy)?;
        let generation = Arc::clone(&self.generation);
        let start_generation = generation.load(Ordering::Relaxed);
        let deadline = Instant::now() + IPC_DEADLINE;
        let snapshot = self.snapshot().await?;
        let projects = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            load_projects(storage),
        )
        .await
        .map_err(|_| ReadError::Timeout)?;
        let probe = Arc::clone(&self.process_probe);
        let work = async_runtime::spawn_blocking(move || {
            let _guard = guard;
            let cancelled = || generation.load(Ordering::Relaxed) != start_generation;
            if cancelled() {
                return Err(ReadError::Paused);
            }
            if Instant::now() >= deadline {
                return Err(ReadError::Timeout);
            }
            let scan = read_processes(
                probe.as_ref(),
                &snapshot.listeners,
                &projects,
                (Instant::now() + SCAN_BUDGET).min(deadline),
                &cancelled,
            )
            .map_err(|_| ReadError::Internal)?;
            if cancelled() {
                return Err(ReadError::Paused);
            }
            Ok(scan)
        });
        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), work)
            .await
            .map_err(|_| ReadError::Timeout)?
            .map_err(|_| ReadError::Internal)?
    }
}

async fn load_projects(
    storage: Option<&SettingsRepository>,
) -> Result<Vec<StoredProject>, IssueCode> {
    let repository = storage.ok_or(IssueCode::RegistryUnavailable)?.projects();
    let projects = tokio::time::timeout(
        Duration::from_millis(100),
        repository.attribution_projects(PROJECT_LIMIT + 1),
    )
    .await
    .map_err(|_| IssueCode::Timeout)?
    .map_err(|_| IssueCode::RegistryUnavailable)?;
    if projects.len() as i64 > PROJECT_LIMIT {
        return Err(IssueCode::LimitReached);
    }
    Ok(projects)
}

fn read_tables(
    socket_source: &dyn SocketTableSource,
    process_probe: &dyn ProcessProbe,
    include_owners: bool,
    deadline: Instant,
) -> Result<ListenerSnapshot, time::error::Format> {
    let mut listeners = Vec::new();
    let mut issues = Vec::new();
    let mut owner_cache: HashMap<u32, OwnerInfo> = HashMap::new();
    let sources = [Source::Tcp4, Source::Tcp6, Source::Udp4, Source::Udp6];

    let tables = sources.map(|source| {
        let mut tally = IssueTally::default();
        let before = listeners.len();
        let result = if Instant::now() >= deadline {
            Err(IssueCode::Timeout)
        } else {
            socket_source.read_table(source)
        };
        let status = match result {
            Ok(raw_rows) => {
                let mut dup_counts: HashMap<(IpAddr, u16, u32), u32> = HashMap::new();
                let mut kept = 0usize;
                for row in raw_rows {
                    if Instant::now() >= deadline {
                        tally.add(IssueCode::Timeout);
                        break;
                    }
                    if matches!(source, Source::Tcp4 | Source::Tcp6) && !row.tcp_listening {
                        continue;
                    }
                    if row.local_port == 0 {
                        if matches!(source, Source::Tcp4 | Source::Tcp6) {
                            tally.add(IssueCode::MalformedData);
                        }
                        continue;
                    }
                    if kept >= ROW_LIMIT {
                        tally.add(IssueCode::LimitReached);
                        break;
                    }
                    kept += 1;
                    if !include_owners {
                        continue;
                    }
                    let (owner_scope, owner_issue, socket_identity_issue, start_ticks) =
                        if row.owning_pid == 0 {
                            tally.add(IssueCode::SocketIdentityUnavailable);
                            (
                                OwnerScope::Unknown,
                                Some(IssueCode::SocketIdentityUnavailable),
                                Some(IssueCode::SocketIdentityUnavailable),
                                None,
                            )
                        } else {
                            let info = *owner_cache
                                .entry(row.owning_pid)
                                .or_insert_with(|| process_probe.classify_owner(row.owning_pid));
                            if let Some(code) = info.owner_issue {
                                tally.add(code);
                            }
                            (info.scope, info.owner_issue, None, info.start_ticks)
                        };
                    let dup_idx = dup_counts
                        .entry((row.local_address, row.local_port, row.owning_pid))
                        .and_modify(|count| *count += 1)
                        .or_insert(0);
                    let id = format!(
                        "{}:{}:{}:{}:{}",
                        source.tag(),
                        row.local_address,
                        row.local_port,
                        row.owning_pid,
                        *dup_idx
                    );
                    listeners.push(Listener {
                        id,
                        inode: None,
                        protocol: source.protocol(),
                        address_family: source.address_family(),
                        local_address: row.local_address,
                        local_port: row.local_port,
                        is_wildcard: row.local_address.is_unspecified(),
                        owner_uid: None,
                        owner_scope,
                        owner_issue,
                        socket_identity_issue,
                        owning_pid: row.owning_pid,
                        start_ticks,
                    });
                }
                let observed = if include_owners {
                    listeners.len() - before
                } else {
                    kept
                };
                issues.extend(tally.into_issues(source));
                let status = if issues.iter().any(|issue| issue.source == source) {
                    Coverage::Partial
                } else {
                    Coverage::Complete
                };
                return Table {
                    source,
                    status,
                    observed_count: Some(observed),
                };
            }
            Err(code) => {
                tally.add(code);
                Coverage::Unavailable
            }
        };
        issues.extend(tally.into_issues(source));
        Table {
            source,
            status,
            observed_count: None,
        }
    });

    listeners.sort_by(|left, right| {
        left.local_port
            .cmp(&right.local_port)
            .then_with(|| left.protocol.cmp(&right.protocol))
            .then_with(|| left.id.cmp(&right.id))
    });

    Ok(ListenerSnapshot {
        sampled_at: utc_now()?,
        tables,
        listeners,
        issues,
    })
}

fn read_processes(
    probe: &dyn ProcessProbe,
    listeners: &[Listener],
    projects: &Result<Vec<StoredProject>, IssueCode>,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<ProcessSnapshot, time::error::Format> {
    let mut scan_issues = IssueTally::default();
    let mut abort = None;
    let mut inspected: HashMap<(u32, Option<u64>), Result<ProbedProcess, IssueCode>> =
        HashMap::new();
    let mut matched_projects: HashMap<PathBuf, Result<String, IssueCode>> = HashMap::new();

    for row in listeners {
        if cancelled() {
            abort = Some(IssueCode::Paused);
            break;
        }
        if Instant::now() >= deadline {
            abort = Some(IssueCode::Timeout);
            break;
        }
        if row.owning_pid == 0 {
            continue;
        }
        let key = (row.owning_pid, row.start_ticks);
        let entry = inspected
            .entry(key)
            .or_insert_with(|| probe.inspect_process(row.owning_pid, row.start_ticks));
        if row.owner_scope == OwnerScope::Mine
            && let Ok(proc_info) = entry
            && let Some(image_path) = &proc_info.image_path
            && !matched_projects.contains_key(image_path)
        {
            let outcome = match projects {
                Ok(list) => probe.match_project(image_path, list),
                Err(code) => Err(*code),
            };
            matched_projects.insert(image_path.clone(), outcome);
        }
    }

    if let Some(code) = abort {
        scan_issues.add(code);
    }

    let processes = listeners
        .iter()
        .map(|row| {
            if row.owning_pid == 0 {
                let issue = row
                    .socket_identity_issue
                    .unwrap_or(IssueCode::SocketIdentityUnavailable);
                return ProcessAttribution {
                    id: row.id.clone(),
                    pid: None,
                    process_name: None,
                    issue: Some(issue),
                    project_id: None,
                    project_match_reason: if row.owner_scope == OwnerScope::Mine {
                        Some(issue)
                    } else {
                        None
                    },
                };
            }
            let key = (row.owning_pid, row.start_ticks);
            match inspected.get(&key) {
                Some(Ok(proc_info)) => {
                    let (project_id, project_match_reason) = if row.owner_scope == OwnerScope::Mine
                    {
                        match proc_info
                            .image_path
                            .as_ref()
                            .and_then(|path| matched_projects.get(path))
                        {
                            Some(Ok(id)) => (Some(id.clone()), None),
                            Some(Err(reason)) => (None, Some(*reason)),
                            None => (None, Some(IssueCode::CwdUnavailable)),
                        }
                    } else {
                        (None, None)
                    };
                    ProcessAttribution {
                        id: row.id.clone(),
                        pid: Some(proc_info.pid),
                        process_name: Some(proc_info.name.clone()),
                        issue: None,
                        project_id,
                        project_match_reason,
                    }
                }
                Some(Err(err)) => ProcessAttribution {
                    id: row.id.clone(),
                    pid: None,
                    process_name: None,
                    issue: Some(*err),
                    project_id: None,
                    project_match_reason: if row.owner_scope == OwnerScope::Mine {
                        Some(*err)
                    } else {
                        None
                    },
                },
                None => {
                    let issue = abort.unwrap_or(IssueCode::ProcessNotVisible);
                    ProcessAttribution {
                        id: row.id.clone(),
                        pid: None,
                        process_name: None,
                        issue: Some(issue),
                        project_id: None,
                        project_match_reason: if row.owner_scope == OwnerScope::Mine {
                            Some(issue)
                        } else {
                            None
                        },
                    }
                }
            }
        })
        .collect();

    Ok(ProcessSnapshot {
        sampled_at: utc_now()?,
        processes,
        issues: scan_issues.into_issues(Source::Processes).collect(),
    })
}

fn decode_network_port(raw_port: u32) -> u16 {
    u16::from_be((raw_port & 0xFFFF) as u16)
}

fn parse_mib_table<Row: Copy>(bytes: &[u8], table_offset: usize) -> Result<Vec<Row>, IssueCode> {
    if bytes.len() < size_of::<u32>() {
        return Err(IssueCode::MalformedData);
    }
    let num_entries = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize;
    let row_bytes = num_entries
        .checked_mul(size_of::<Row>())
        .ok_or(IssueCode::MalformedData)?;
    let needed = table_offset
        .checked_add(row_bytes)
        .ok_or(IssueCode::MalformedData)?;
    if bytes.len() < needed {
        return Err(IssueCode::MalformedData);
    }
    let mut out = Vec::with_capacity(num_entries.min(ROW_LIMIT + 1));
    let mut offset = table_offset;
    for _ in 0..num_entries {
        // SAFETY: `offset + size_of::<Row>() <= bytes.len()` is verified before the loop.
        let row = unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<Row>()) };
        out.push(row);
        offset += size_of::<Row>();
    }
    Ok(out)
}

fn fetch_ip_helper_table(
    mut call: impl FnMut(Option<*mut core::ffi::c_void>, *mut u32) -> u32,
) -> Result<Vec<u8>, IssueCode> {
    let mut size: u32 = 0;
    let first = call(None, &mut size);
    if first == ERROR_ACCESS_DENIED.0 {
        return Err(IssueCode::PermissionDenied);
    }
    if first != ERROR_INSUFFICIENT_BUFFER.0 && first != NO_ERROR.0 {
        return Err(IssueCode::ReadFailed);
    }
    if size == 0 {
        return Ok(vec![0u8; size_of::<u32>()]);
    }
    for _ in 0..MAX_TABLE_RETRIES {
        let needed = size as usize;
        if needed > TABLE_BYTES {
            return Err(IssueCode::LimitReached);
        }
        let words = needed.div_ceil(size_of::<u64>());
        let mut aligned = vec![0u64; words];
        let mut capacity = (words * size_of::<u64>()) as u32;
        let status = call(Some(aligned.as_mut_ptr().cast()), &mut capacity);
        if status == NO_ERROR.0 {
            let valid_len = (capacity as usize).min(aligned.len() * size_of::<u64>());
            // SAFETY: `aligned` is initialized `Vec<u64>`, reinterpreting as `&[u8]` is valid.
            let slice =
                unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), valid_len) };
            return Ok(slice.to_vec());
        }
        if status == ERROR_INSUFFICIENT_BUFFER.0 {
            size = capacity;
            continue;
        }
        if status == ERROR_ACCESS_DENIED.0 {
            return Err(IssueCode::PermissionDenied);
        }
        return Err(IssueCode::ReadFailed);
    }
    Err(IssueCode::ReadFailed)
}

fn read_tcp4_table() -> Result<Vec<RawSocketRow>, IssueCode> {
    let bytes = fetch_ip_helper_table(|buf, size| {
        // SAFETY: Buffer pointer and byte size are valid for `GetExtendedTcpTable`.
        unsafe {
            GetExtendedTcpTable(
                buf,
                size,
                false,
                u32::from(AF_INET.0),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        }
    })?;
    let rows: Vec<MIB_TCPROW_OWNER_PID> =
        parse_mib_table(&bytes, offset_of!(MIB_TCPTABLE_OWNER_PID, table))?;
    Ok(rows
        .into_iter()
        .map(|row| RawSocketRow {
            local_address: IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())),
            local_port: decode_network_port(row.dwLocalPort),
            owning_pid: row.dwOwningPid,
            tcp_listening: row.dwState == MIB_TCP_STATE_LISTEN.0 as u32,
        })
        .collect())
}

fn read_tcp6_table() -> Result<Vec<RawSocketRow>, IssueCode> {
    let bytes = fetch_ip_helper_table(|buf, size| {
        // SAFETY: Buffer pointer and byte size are valid for `GetExtendedTcpTable`.
        unsafe {
            GetExtendedTcpTable(
                buf,
                size,
                false,
                u32::from(AF_INET6.0),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        }
    })?;
    let rows: Vec<MIB_TCP6ROW_OWNER_PID> =
        parse_mib_table(&bytes, offset_of!(MIB_TCP6TABLE_OWNER_PID, table))?;
    Ok(rows
        .into_iter()
        .map(|row| RawSocketRow {
            local_address: IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr)),
            local_port: decode_network_port(row.dwLocalPort),
            owning_pid: row.dwOwningPid,
            tcp_listening: row.dwState == MIB_TCP_STATE_LISTEN.0 as u32,
        })
        .collect())
}

fn read_udp4_table() -> Result<Vec<RawSocketRow>, IssueCode> {
    let bytes = fetch_ip_helper_table(|buf, size| {
        // SAFETY: Buffer pointer and byte size are valid for `GetExtendedUdpTable`.
        unsafe {
            GetExtendedUdpTable(
                buf,
                size,
                false,
                u32::from(AF_INET.0),
                UDP_TABLE_OWNER_PID,
                0,
            )
        }
    })?;
    let rows: Vec<MIB_UDPROW_OWNER_PID> =
        parse_mib_table(&bytes, offset_of!(MIB_UDPTABLE_OWNER_PID, table))?;
    Ok(rows
        .into_iter()
        .map(|row| RawSocketRow {
            local_address: IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())),
            local_port: decode_network_port(row.dwLocalPort),
            owning_pid: row.dwOwningPid,
            tcp_listening: false,
        })
        .collect())
}

fn read_udp6_table() -> Result<Vec<RawSocketRow>, IssueCode> {
    let bytes = fetch_ip_helper_table(|buf, size| {
        // SAFETY: Buffer pointer and byte size are valid for `GetExtendedUdpTable`.
        unsafe {
            GetExtendedUdpTable(
                buf,
                size,
                false,
                u32::from(AF_INET6.0),
                UDP_TABLE_OWNER_PID,
                0,
            )
        }
    })?;
    let rows: Vec<MIB_UDP6ROW_OWNER_PID> =
        parse_mib_table(&bytes, offset_of!(MIB_UDP6TABLE_OWNER_PID, table))?;
    Ok(rows
        .into_iter()
        .map(|row| RawSocketRow {
            local_address: IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr)),
            local_port: decode_network_port(row.dwLocalPort),
            owning_pid: row.dwOwningPid,
            tcp_listening: false,
        })
        .collect())
}

fn current_user_sid() -> Option<&'static [u8]> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    SID.get_or_init(|| {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
        let proc_handle = unsafe { GetCurrentProcess() };
        read_token_user_sid(proc_handle)
    })
    .as_deref()
}

fn read_token_user_sid(process: HANDLE) -> Option<Vec<u8>> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `process` is a valid process handle and `raw_token` receives the token handle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw_token) }.ok()?;
    // SAFETY: `OpenProcessToken` succeeded and returned an owned kernel handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token.0) };

    let mut needed: u32 = 0;
    // SAFETY: First call queries required byte length for `TokenUser`.
    let _ = unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            None,
            0,
            &mut needed,
        )
    };
    if needed == 0 || needed as usize > 16 * 1_024 {
        return None;
    }
    let words = (needed as usize).div_ceil(size_of::<u64>());
    let mut buf = vec![0u64; words];
    let byte_len = (words * size_of::<u64>()) as u32;
    // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes for `TOKEN_USER`.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            byte_len,
            &mut needed,
        )
    }
    .ok()?;

    // SAFETY: `GetTokenInformation(TokenUser)` initializes `TOKEN_USER` at the buffer start.
    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid_ptr = token_user.User.Sid;
    if sid_ptr.0.is_null() {
        return None;
    }
    // SAFETY: `sid_ptr` points inside `buf` and is a valid SID returned by `GetTokenInformation`.
    let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
    if sid_len == 0 || sid_len > 1_024 {
        return None;
    }
    let mut sid_bytes = vec![0u8; sid_len];
    // SAFETY: `sid_bytes` has length `sid_len` returned by `GetLengthSid`.
    unsafe { CopySid(sid_len as u32, PSID(sid_bytes.as_mut_ptr().cast()), sid_ptr) }.ok()?;
    Some(sid_bytes)
}

fn sids_equal(left: &[u8], right: &[u8]) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    // SAFETY: Both slices hold copied valid SIDs from `CopySid`.
    unsafe {
        EqualSid(
            PSID(left.as_ptr().cast_mut().cast()),
            PSID(right.as_ptr().cast_mut().cast()),
        )
    }
    .is_ok()
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_process_creation_time(handle: &OwnedHandle) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION` and all pointers are valid.
    unsafe {
        GetProcessTimes(
            HANDLE(handle.as_raw_handle()),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .ok()?;
    Some(filetime_to_u64(creation))
}

fn classify_windows_owner(pid: u32) -> OwnerInfo {
    if pid == 4 {
        return OwnerInfo {
            scope: OwnerScope::Other,
            owner_issue: None,
            start_ticks: None,
        };
    }
    // SAFETY: Requests `PROCESS_QUERY_LIMITED_INFORMATION` only (never `PROCESS_VM_READ`).
    let raw = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(err) => {
            let code = err.code().0 as u32 & 0xFFFF;
            if code == ERROR_ACCESS_DENIED.0 {
                // Foreign/system processes deny limited open; classify as `Other` without
                // marking the table partial so healthy Windows hosts show `Listeners live`.
                return OwnerInfo {
                    scope: OwnerScope::Other,
                    owner_issue: None,
                    start_ticks: None,
                };
            }
            if code == ERROR_INVALID_PARAMETER.0 {
                return OwnerInfo {
                    scope: OwnerScope::Unknown,
                    owner_issue: None,
                    start_ticks: None,
                };
            }
            return OwnerInfo {
                scope: OwnerScope::Unknown,
                owner_issue: None,
                start_ticks: None,
            };
        }
    };
    // SAFETY: `OpenProcess` succeeded and returned an owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let start_ticks = read_process_creation_time(&handle);
    let Some(my_sid) = current_user_sid() else {
        return OwnerInfo {
            scope: OwnerScope::Unknown,
            owner_issue: None,
            start_ticks,
        };
    };
    let Some(proc_sid) = read_token_user_sid(HANDLE(handle.as_raw_handle())) else {
        return OwnerInfo {
            scope: OwnerScope::Other,
            owner_issue: None,
            start_ticks,
        };
    };
    let scope = if sids_equal(&proc_sid, my_sid) {
        OwnerScope::Mine
    } else {
        OwnerScope::Other
    };
    OwnerInfo {
        scope,
        owner_issue: None,
        start_ticks,
    }
}

fn inspect_windows_process(
    pid: u32,
    expected_start_ticks: Option<u64>,
) -> Result<ProbedProcess, IssueCode> {
    if pid == 4 {
        return Err(IssueCode::ProcessNotVisible);
    }
    // SAFETY: Requests `PROCESS_QUERY_LIMITED_INFORMATION` only (never `PROCESS_VM_READ`).
    let raw =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(|err| {
            let code = err.code().0 as u32 & 0xFFFF;
            if code == ERROR_ACCESS_DENIED.0 {
                IssueCode::ProcessNotVisible
            } else if code == ERROR_INVALID_PARAMETER.0 {
                IssueCode::ProcessExited
            } else {
                IssueCode::ProcessNotVisible
            }
        })?;
    // SAFETY: `OpenProcess` succeeded and returned an owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is open and `exit_code` is writable.
    if unsafe { GetExitCodeProcess(HANDLE(handle.as_raw_handle()), &mut exit_code) }.is_ok()
        && exit_code != STILL_ACTIVE.0 as u32
    {
        return Err(IssueCode::ProcessExited);
    }

    if let Some(expected) = expected_start_ticks {
        let current = read_process_creation_time(&handle).ok_or(IssueCode::ProcessExited)?;
        if current != expected {
            return Err(IssueCode::ProcessExited);
        }
    }

    let image_path = query_process_image_path(&handle)?;
    let name = sanitize_process_basename(&image_path)?;
    Ok(ProbedProcess {
        pid,
        name,
        image_path: Some(image_path),
    })
}

fn query_process_image_path(handle: &OwnedHandle) -> Result<PathBuf, IssueCode> {
    let mut cap = 512usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut size = cap as u32;
        // SAFETY: `handle` is open and `buf` has length `size` UTF-16 code units.
        match unsafe {
            QueryFullProcessImageNameW(
                HANDLE(handle.as_raw_handle()),
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
        } {
            Ok(()) => {
                let len = (size as usize).min(buf.len());
                let text = String::from_utf16(&buf[..len]).map_err(|_| IssueCode::MalformedData)?;
                if text.is_empty() {
                    return Err(IssueCode::ProcessNotVisible);
                }
                return Ok(PathBuf::from(text));
            }
            Err(err) => {
                let code = err.code().0 as u32 & 0xFFFF;
                if code == ERROR_INSUFFICIENT_BUFFER.0 {
                    let next = cap.saturating_mul(2);
                    if next > MAX_IMAGE_PATH_CHARS {
                        return Err(IssueCode::LimitReached);
                    }
                    cap = next;
                    continue;
                }
                if code == ERROR_ACCESS_DENIED.0 {
                    return Err(IssueCode::ProcessNotVisible);
                }
                return Err(IssueCode::ReadFailed);
            }
        }
    }
}

fn sanitize_process_basename(path: &Path) -> Result<String, IssueCode> {
    let raw = path.to_string_lossy();
    let basename = raw.rsplit(['\\', '/']).next().unwrap_or(raw.as_ref());
    let mut out = String::with_capacity(basename.len().min(MAX_PROCESS_NAME_CHARS));
    for ch in basename.chars() {
        match ch {
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => {
                for escaped in ch.escape_unicode() {
                    if out.chars().count() >= MAX_PROCESS_NAME_CHARS {
                        break;
                    }
                    out.push(escaped);
                }
            }
            _ if ch.is_control() => {}
            _ => {
                if out.chars().count() >= MAX_PROCESS_NAME_CHARS {
                    break;
                }
                out.push(ch);
            }
        }
    }
    let clean = out.trim().to_owned();
    if clean.is_empty() {
        return Err(IssueCode::MalformedData);
    }
    Ok(clean)
}

fn wide_null(value: &OsStr) -> Result<Vec<u16>, IssueCode> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(IssueCode::CwdUnavailable);
    }
    wide.push(0);
    Ok(wide)
}

fn open_metadata_handle(path: &Path, no_reparse: bool) -> Result<OwnedHandle, IssueCode> {
    let wide = wide_null(path.as_os_str())?;
    let flags = if no_reparse {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    } else {
        FILE_FLAG_BACKUP_SEMANTICS
    };
    // SAFETY: `wide` is NUL-terminated UTF-16; requests attribute-only handle without reading data.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }
    .map_err(|err| {
        let code = err.code().0 as u32 & 0xFFFF;
        if code == ERROR_ACCESS_DENIED.0 {
            IssueCode::PermissionDenied
        } else {
            IssueCode::CwdUnavailable
        }
    })?;
    // SAFETY: `CreateFileW` succeeded and returned an owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

fn read_handle_attributes(handle: &OwnedHandle) -> Result<u32, IssueCode> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` is valid writable storage.
    unsafe { GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info) }
        .map_err(|_| IssueCode::CwdUnavailable)?;
    Ok(info.dwFileAttributes)
}

fn read_handle_file_id(handle: &OwnedHandle) -> Result<(u64, [u8; 16]), IssueCode> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `handle` is open and `info` matches `size_of::<FILE_ID_INFO>()`.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|_| IssueCode::CwdUnavailable)?;
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn final_dos_path(handle: &OwnedHandle) -> Result<String, IssueCode> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `handle` is open and `buf` is valid writable UTF-16 storage.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(handle.as_raw_handle()),
                &mut buf,
                GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0),
            )
        } as usize;
        if len == 0 {
            return Err(IssueCode::CwdUnavailable);
        }
        if len < buf.len() {
            let full = String::from_utf16(&buf[..len]).map_err(|_| IssueCode::CwdUnavailable)?;
            if full.len() >= 8 && full[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
                return Err(IssueCode::OutsideRegisteredProjects);
            }
            let stripped = full
                .strip_prefix(r"\\?\")
                .ok_or(IssueCode::OutsideRegisteredProjects)?;
            let mut chars = stripped.chars();
            let drive = chars.next().ok_or(IssueCode::OutsideRegisteredProjects)?;
            if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
                return Err(IssueCode::OutsideRegisteredProjects);
            }
            return Ok(format!("{}:{}", drive.to_ascii_uppercase(), chars.as_str()));
        }
        if len > MAX_IMAGE_PATH_CHARS {
            return Err(IssueCode::LimitReached);
        }
        buf.resize(len + 1, 0);
    }
}

fn split_relative_under_project<'a>(
    project_canonical: &str,
    target_canonical: &'a str,
) -> Option<&'a str> {
    let root = project_canonical.trim_end_matches('\\');
    if root.is_empty() || target_canonical.len() <= root.len() {
        return None;
    }
    let (prefix, rest) = target_canonical.split_at_checked(root.len())?;
    if !prefix.eq_ignore_ascii_case(root) {
        return None;
    }
    rest.strip_prefix('\\')
}

fn deepest_matching_project<'a>(
    exe_canonical: &str,
    projects: &'a [StoredProject],
) -> Option<(&'a StoredProject, Vec<String>, String)> {
    let mut best: Option<(&'a StoredProject, usize, Vec<String>, String)> = None;
    for project in projects {
        let Some(relative) = split_relative_under_project(project.canonical_path(), exe_canonical)
        else {
            continue;
        };
        let mut parts: Vec<String> = Vec::new();
        let mut invalid = false;
        for component in Path::new(relative).components() {
            match component {
                Component::Normal(part) => {
                    if let Some(text) = part.to_str()
                        && !text.is_empty()
                    {
                        parts.push(text.to_owned());
                    } else {
                        invalid = true;
                        break;
                    }
                }
                Component::CurDir => {}
                _ => {
                    invalid = true;
                    break;
                }
            }
        }
        if invalid || parts.is_empty() {
            continue;
        }
        let leaf = parts.pop().unwrap();
        let root_len = project.canonical_path().len();
        if best.as_ref().is_none_or(|(_, len, _, _)| root_len > *len) {
            best = Some((project, root_len, parts, leaf));
        }
    }
    best.map(|(project, _, dirs, leaf)| (project, dirs, leaf))
}

fn match_exe_project(image_path: &Path, projects: &[StoredProject]) -> Result<String, IssueCode> {
    let observed_handle = open_metadata_handle(image_path, false)?;
    let observed_id = read_handle_file_id(&observed_handle)?;
    let canonical_exe = final_dos_path(&observed_handle)?;

    let Some((project, rel_dirs, leaf_name)) = deepest_matching_project(&canonical_exe, projects)
    else {
        return Err(IssueCode::OutsideRegisteredProjects);
    };

    // Re-verify the registered project root's NTFS/ReFS identity before trusting containment.
    let _verified_root = project.verified_root().map_err(|err| match err {
        ProjectError::Root(RootState::Denied) => IssueCode::PermissionDenied,
        _ => IssueCode::ProjectRootUnavailable,
    })?;

    // Walk every intermediate directory without following reparse points (junctions/symlinks).
    let mut walked = PathBuf::from(project.canonical_path());
    for dir in &rel_dirs {
        walked.push(dir);
        let dir_handle = open_metadata_handle(&walked, true)?;
        let attrs = read_handle_attributes(&dir_handle)?;
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
            || (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        {
            return Err(IssueCode::CwdUnavailable);
        }
    }

    walked.push(&leaf_name);
    let contained_handle = open_metadata_handle(&walked, true)?;
    let leaf_attrs = read_handle_attributes(&contained_handle)?;
    if (leaf_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        || (leaf_attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
    {
        return Err(IssueCode::CwdUnavailable);
    }
    let contained_id = read_handle_file_id(&contained_handle)?;
    if contained_id != observed_id {
        return Err(IssueCode::CwdUnavailable);
    }

    Ok(project.id().to_owned())
}

fn utc_now() -> Result<String, time::error::Format> {
    OffsetDateTime::now_utc().format(&Rfc3339)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct MockSocketSource {
        tables: HashMap<Source, Result<Vec<RawSocketRow>, IssueCode>>,
    }

    impl SocketTableSource for MockSocketSource {
        fn read_table(&self, source: Source) -> Result<Vec<RawSocketRow>, IssueCode> {
            self.tables
                .get(&source)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        }
    }

    struct MockProcessProbe {
        owners: HashMap<u32, OwnerInfo>,
        procs: HashMap<(u32, Option<u64>), Result<ProbedProcess, IssueCode>>,
        project_matches: HashMap<PathBuf, Result<String, IssueCode>>,
        owner_calls: AtomicUsize,
    }

    impl ProcessProbe for MockProcessProbe {
        fn classify_owner(&self, pid: u32) -> OwnerInfo {
            self.owner_calls.fetch_add(1, Ordering::SeqCst);
            self.owners.get(&pid).copied().unwrap_or(OwnerInfo {
                scope: OwnerScope::Unknown,
                owner_issue: None,
                start_ticks: None,
            })
        }

        fn inspect_process(
            &self,
            pid: u32,
            expected_start_ticks: Option<u64>,
        ) -> Result<ProbedProcess, IssueCode> {
            self.procs
                .get(&(pid, expected_start_ticks))
                .cloned()
                .unwrap_or(Err(IssueCode::ProcessExited))
        }

        fn match_project(
            &self,
            image_path: &Path,
            _projects: &[StoredProject],
        ) -> Result<String, IssueCode> {
            self.project_matches
                .get(image_path)
                .cloned()
                .unwrap_or(Err(IssueCode::OutsideRegisteredProjects))
        }
    }

    #[test]
    fn port_decoding_handles_network_byte_order_and_upper_garbage_bits() {
        // Port 8080 = 0x1F90 -> network byte order 0x901F
        assert_eq!(decode_network_port(0xABCD_901F), 8080);
        // Port 443 = 0x01BB -> network byte order 0xBB01
        assert_eq!(decode_network_port(0x0000_BB01), 443);
        assert_eq!(decode_network_port(0xFFFF_0000), 0);
    }

    #[test]
    fn table_reader_filters_non_listening_tcp_skips_unbound_udp_and_enforces_row_limit() {
        let mut udp4_rows = vec![RawSocketRow {
            local_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            local_port: 0, // unbound UDP socket must skip cleanly without issue
            owning_pid: 100,
            tcp_listening: false,
        }];
        for port in 1..=(ROW_LIMIT as u16 + 5) {
            udp4_rows.push(RawSocketRow {
                local_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                local_port: port,
                owning_pid: 100,
                tcp_listening: false,
            });
        }

        let source = MockSocketSource {
            tables: HashMap::from([
                (
                    Source::Tcp4,
                    Ok(vec![
                        RawSocketRow {
                            local_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                            local_port: 3000,
                            owning_pid: 100,
                            tcp_listening: true,
                        },
                        RawSocketRow {
                            local_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                            local_port: 3001,
                            owning_pid: 100,
                            tcp_listening: false, // non-LISTEN must be ignored
                        },
                        RawSocketRow {
                            local_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                            local_port: 0, // TCP port 0 is malformed
                            owning_pid: 100,
                            tcp_listening: true,
                        },
                    ]),
                ),
                (
                    Source::Tcp6,
                    Ok(vec![RawSocketRow {
                        local_address: IpAddr::V6(Ipv6Addr::LOCALHOST),
                        local_port: 5173,
                        owning_pid: 200,
                        tcp_listening: true,
                    }]),
                ),
                (Source::Udp4, Ok(udp4_rows)),
                (Source::Udp6, Err(IssueCode::PermissionDenied)),
            ]),
        };

        let probe = MockProcessProbe {
            owners: HashMap::from([
                (
                    100,
                    OwnerInfo {
                        scope: OwnerScope::Mine,
                        owner_issue: None,
                        start_ticks: Some(111),
                    },
                ),
                (
                    200,
                    OwnerInfo {
                        scope: OwnerScope::Other,
                        owner_issue: None,
                        start_ticks: None,
                    },
                ),
            ]),
            procs: HashMap::new(),
            project_matches: HashMap::new(),
            owner_calls: AtomicUsize::new(0),
        };

        // Zero-handle counts path never calls classify_owner.
        let fast = read_tables(&source, &probe, false, Instant::now() + TABLE_BUDGET).unwrap();
        assert_eq!(probe.owner_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fast.tables[0].status, Coverage::Partial);
        assert_eq!(fast.tables[0].observed_count, Some(1));
        assert_eq!(fast.tables[1].status, Coverage::Complete);
        assert_eq!(fast.tables[1].observed_count, Some(1));
        assert_eq!(fast.tables[2].status, Coverage::Partial);
        assert_eq!(fast.tables[2].observed_count, Some(ROW_LIMIT));
        assert_eq!(fast.tables[3].status, Coverage::Unavailable);
        assert_eq!(fast.tables[3].observed_count, None);
        assert!(fast.listeners.is_empty());

        // Full snapshot deduplicates PID owner probes (only PID 100 and PID 200 probed once each).
        let full = read_tables(&source, &probe, true, Instant::now() + TABLE_BUDGET).unwrap();
        assert_eq!(probe.owner_calls.load(Ordering::SeqCst), 2);
        let tcp4 = full
            .listeners
            .iter()
            .find(|row| row.protocol == Protocol::Tcp && row.local_port == 3000)
            .unwrap();
        assert!(!tcp4.is_wildcard);
        assert_eq!(tcp4.owner_scope, OwnerScope::Mine);
        assert!(tcp4.inode.is_none());
        assert!(tcp4.owner_uid.is_none());

        let tcp6 = full
            .listeners
            .iter()
            .find(|row| row.protocol == Protocol::Tcp && row.local_port == 5173)
            .unwrap();
        assert_eq!(tcp6.address_family, AddressFamily::Ipv6);
        assert_eq!(tcp6.owner_scope, OwnerScope::Other);
        assert!(tcp6.owner_issue.is_none());
    }

    #[test]
    fn processes_attribution_handles_pid_reuse_foreign_denied_and_project_matching() {
        let exe_path = PathBuf::from(r"C:\Work\demo\bin\server.exe");
        let probe = MockProcessProbe {
            owners: HashMap::new(),
            procs: HashMap::from([
                (
                    (100, Some(500)),
                    Ok(ProbedProcess {
                        pid: 100,
                        name: "server.exe".into(),
                        image_path: Some(exe_path.clone()),
                    }),
                ),
                ((101, Some(600)), Err(IssueCode::ProcessExited)),
                ((4, None), Err(IssueCode::ProcessNotVisible)),
            ]),
            project_matches: HashMap::from([(exe_path, Ok("proj-1".into()))]),
            owner_calls: AtomicUsize::new(0),
        };

        let listeners = vec![
            Listener {
                id: "tcp4:127.0.0.1:8080:100:0".into(),
                inode: None,
                protocol: Protocol::Tcp,
                address_family: AddressFamily::Ipv4,
                local_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                local_port: 8080,
                is_wildcard: false,
                owner_uid: None,
                owner_scope: OwnerScope::Mine,
                owner_issue: None,
                socket_identity_issue: None,
                owning_pid: 100,
                start_ticks: Some(500),
            },
            Listener {
                id: "tcp4:127.0.0.1:8081:101:0".into(),
                inode: None,
                protocol: Protocol::Tcp,
                address_family: AddressFamily::Ipv4,
                local_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                local_port: 8081,
                is_wildcard: false,
                owner_uid: None,
                owner_scope: OwnerScope::Mine,
                owner_issue: None,
                socket_identity_issue: None,
                owning_pid: 101,
                start_ticks: Some(600),
            },
            Listener {
                id: "tcp4:0.0.0.0:445:4:0".into(),
                inode: None,
                protocol: Protocol::Tcp,
                address_family: AddressFamily::Ipv4,
                local_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                local_port: 445,
                is_wildcard: true,
                owner_uid: None,
                owner_scope: OwnerScope::Other,
                owner_issue: None,
                socket_identity_issue: None,
                owning_pid: 4,
                start_ticks: None,
            },
        ];

        let projects: Result<Vec<StoredProject>, IssueCode> = Ok(Vec::new());
        let snap = read_processes(
            &probe,
            &listeners,
            &projects,
            Instant::now() + SCAN_BUDGET,
            &|| false,
        )
        .unwrap();
        assert!(snap.issues.is_empty());
        assert_eq!(snap.processes.len(), 3);

        assert_eq!(snap.processes[0].pid, Some(100));
        assert_eq!(
            snap.processes[0].process_name.as_deref(),
            Some("server.exe")
        );
        assert_eq!(snap.processes[0].project_id.as_deref(), Some("proj-1"));
        assert!(snap.processes[0].issue.is_none());

        assert_eq!(snap.processes[1].pid, None);
        assert_eq!(snap.processes[1].issue, Some(IssueCode::ProcessExited));
        assert_eq!(
            snap.processes[1].project_match_reason,
            Some(IssueCode::ProcessExited)
        );

        assert_eq!(snap.processes[2].pid, None);
        assert_eq!(snap.processes[2].issue, Some(IssueCode::ProcessNotVisible));
        assert_eq!(snap.processes[2].project_match_reason, None);
    }

    #[test]
    fn basename_sanitization_and_case_insensitive_component_prefix_matching() {
        assert_eq!(
            sanitize_process_basename(Path::new(r"C:\Program Files\App\dev\u202e\srv\x07.exe"))
                .unwrap(),
            "srv"
                .chars()
                .take(0)
                .chain("x07.exe".chars())
                .collect::<String>()
        );
        assert_eq!(
            sanitize_process_basename(Path::new("C:\\Work\\srv\u{202e}\x07.exe")).unwrap(),
            "srv\\u{202e}.exe"
        );

        let outer = StoredProject::from_parts(
            "outer".into(),
            r"C:\Work\Repo".into(),
            "vol".into(),
            "1".into(),
            None,
            None,
        );
        let inner = StoredProject::from_parts(
            "inner".into(),
            r"C:\Work\Repo\Apps\Api".into(),
            "vol".into(),
            "2".into(),
            None,
            None,
        );
        let sibling = StoredProject::from_parts(
            "sibling".into(),
            r"C:\Work\Repo2".into(),
            "vol".into(),
            "3".into(),
            None,
            None,
        );
        let list = [outer, inner, sibling];

        // Case-insensitive match picks deepest nested project.
        let (matched, dirs, leaf) =
            deepest_matching_project(r"c:\work\repo\apps\api\target\debug\api.exe", &list).unwrap();
        assert_eq!(matched.id(), "inner");
        assert_eq!(dirs, vec!["target".to_owned(), "debug".to_owned()]);
        assert_eq!(leaf, "api.exe");

        // Component boundary prevents C:\Work\Repo matching C:\Work\RepoOther\bin.exe.
        assert!(deepest_matching_project(r"C:\Work\RepoOther\bin.exe", &list).is_none());
    }

    #[test]
    fn counts_reuses_fresh_snapshot_cache_and_otherwise_uses_zero_handle_path() {
        tauri::async_runtime::block_on(async {
            let source = Arc::new(MockSocketSource {
                tables: HashMap::from([(
                    Source::Tcp4,
                    Ok(vec![RawSocketRow {
                        local_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        local_port: 9000,
                        owning_pid: 42,
                        tcp_listening: true,
                    }]),
                )]),
            });
            let probe = Arc::new(MockProcessProbe {
                owners: HashMap::from([(
                    42,
                    OwnerInfo {
                        scope: OwnerScope::Mine,
                        owner_issue: None,
                        start_ticks: Some(777),
                    },
                )]),
                procs: HashMap::new(),
                project_matches: HashMap::new(),
                owner_calls: AtomicUsize::new(0),
            });
            let listeners = Listeners {
                socket_source: source,
                process_probe: probe.clone(),
                ..Listeners::default()
            };

            // Calling counts() first runs zero-handle fast path.
            let c1 = listeners.counts().await.unwrap();
            assert_eq!(probe.owner_calls.load(Ordering::SeqCst), 0);
            assert_eq!(c1.tables[0].observed_count, Some(1));

            // Calling snapshot() probes owners once; subsequent counts() reuses that snapshot.
            let snap = listeners.snapshot().await.unwrap();
            assert_eq!(probe.owner_calls.load(Ordering::SeqCst), 1);
            let c2 = listeners.counts().await.unwrap();
            assert_eq!(probe.owner_calls.load(Ordering::SeqCst), 1);
            assert_eq!(c2.sampled_at, snap.sampled_at);
            assert_eq!(c2.tables, snap.tables);
        });
    }

    #[test]
    fn ntfs_project_attribution_matches_contained_exe_and_rejects_outside_and_junctions() {
        tauri::async_runtime::block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let app_data = temp.path().join("app-data");
            let project_dir = temp.path().join("my-project");
            let bin_dir = project_dir.join("bin");
            let outside_dir = temp.path().join("outside");
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::create_dir_all(&outside_dir).unwrap();
            let inside_exe = bin_dir.join("worker.exe");
            let outside_exe = outside_dir.join("external.exe");
            std::fs::write(&inside_exe, b"MZ-dummy").unwrap();
            std::fs::write(&outside_exe, b"MZ-dummy").unwrap();

            let store = SettingsRepository::open(&app_data).await.unwrap();
            let (_, project) = store
                .projects()
                .register(project_dir.clone())
                .await
                .unwrap();
            let stored = store.projects().attribution_projects(16).await.unwrap();
            assert_eq!(stored.len(), 1);

            let matched = match_exe_project(&inside_exe, &stored).unwrap();
            assert_eq!(matched, stored[0].id());
            assert_eq!(
                serde_json::to_value(&project).unwrap()["id"].as_str(),
                Some(matched.as_str())
            );

            assert_eq!(
                match_exe_project(&outside_exe, &stored),
                Err(IssueCode::OutsideRegisteredProjects)
            );

            // NTFS junction inside project pointing to outside_dir must never attribute to project.
            let junction = project_dir.join("linked");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    junction.to_str().unwrap(),
                    outside_dir.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J should succeed");
            let escaped = junction.join("external.exe");
            assert!(match_exe_project(&escaped, &stored).is_err());
        });
    }

    #[test]
    fn live_windows_listeners_and_processes_attribute_current_process_loopback_sockets() {
        use std::net::{TcpListener, UdpSocket};

        tauri::async_runtime::block_on(async {
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let tcp_port = tcp.local_addr().unwrap().port();
            let udp = UdpSocket::bind("[::1]:0").unwrap();
            let udp_port = udp.local_addr().unwrap().port();

            let listeners = Listeners::default();
            let snap = listeners.snapshot().await.unwrap();
            if snap.tables[0].status == Coverage::Unavailable {
                return;
            }
            let tcp_row = snap
                .listeners
                .iter()
                .find(|row| {
                    row.protocol == Protocol::Tcp
                        && row.address_family == AddressFamily::Ipv4
                        && row.local_address == IpAddr::V4(Ipv4Addr::LOCALHOST)
                        && row.local_port == tcp_port
                })
                .expect("expected live TCPv4 loopback listener");
            assert_eq!(tcp_row.owner_scope, OwnerScope::Mine);
            assert!(!tcp_row.is_wildcard);

            let udp_row = snap
                .listeners
                .iter()
                .find(|row| {
                    row.protocol == Protocol::Udp
                        && row.address_family == AddressFamily::Ipv6
                        && row.local_address == IpAddr::V6(Ipv6Addr::LOCALHOST)
                        && row.local_port == udp_port
                })
                .expect("expected live UDPv6 loopback listener");
            assert_eq!(udp_row.owner_scope, OwnerScope::Mine);

            let temp = tempfile::tempdir().unwrap();
            let store = SettingsRepository::open(&temp.path().join("app-data"))
                .await
                .unwrap();
            let proc_snap = listeners.processes(Some(&store)).await.unwrap();
            assert!(proc_snap.issues.is_empty());
            let proc_row = proc_snap
                .processes
                .iter()
                .find(|p| p.id == tcp_row.id)
                .expect("expected process attribution row");
            assert_eq!(proc_row.pid, Some(std::process::id()));
            let name = proc_row.process_name.as_deref().unwrap();
            assert!(!name.is_empty());
            assert!(!name.contains('\\') && !name.contains('/'));
            assert!(proc_row.issue.is_none());
            assert_eq!(
                proc_row.project_match_reason,
                Some(IssueCode::OutsideRegisteredProjects)
            );
            drop((tcp, udp));
        });
    }
}
