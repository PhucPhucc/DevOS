pub mod health;
pub mod lease;
pub mod logs;
pub mod pidfd;
pub mod shim;
#[cfg(test)]
mod tests;

pub use self::{
    health::{HealthFailureReason, ServiceHealthDto, ServiceHealthStatus},
    logs::{
        LogBufferStatus, LogQueryCursor, LogStream, LogUnavailableReason, MAX_RUN_LOG_BYTES,
        ServiceLogEntryDto, ServiceRunLogsDto,
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOwnedServiceRun {
    pub service_name: String,
    pub project_name: String,
    pub leader_pid: Option<u32>,
    pub leader_starttime: Option<u64>,
    pub known_pids: HashSet<(u32, u64)>,
}

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Write},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    io::Errno,
};
use serde::Serialize;
use sqlx::SqlitePool;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    process::Command,
    sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, watch},
};
use uuid::Uuid;

use self::{
    pidfd::{
        GroupInspection, GroupLiveness, PidFd, check_process_group_liveness,
        insert_observed_group_pid, poll_pidfd_until_exit_or_cancel, read_exact_with_deadline,
        read_exact_with_timeout, read_leader_stat, scan_proc_group, write_all_with_deadline,
    },
    shim::{
        SHIM_ARGUMENT, SHIM_CWD_FD, SHIM_ENV_FD, SHIM_FIRST_CLOSED_FD, SHIM_GATE_FD, SHIM_PID_FD,
        SHIM_STATUS_FD, SHIM_STDERR_DRAIN_FD, SHIM_STDERR_FD, SHIM_STDOUT_DRAIN_FD, SHIM_STDOUT_FD,
        STATUS_FRAME_LEN, TAG_EXEC_ERR, TAG_EXEC_OK, TAG_LEADER_EXITED, TAG_LEADER_SIGNALED,
        decode_status_frame, encode_env_payload,
    },
};
use crate::repositories::{
    projects::Probe,
    services::{AutomationReview, ServiceError, ServiceRepository, env::ExecutionEnv},
    settings::storage_path::{ensure_storage_dir, validate_file},
};

const DEFAULT_STOP_GRACE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_LEADER_STATUS_TIMEOUT: Duration = Duration::from_secs(2);
const FORCE_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const PENDING_RECONCILIATION_WAIT: Duration = Duration::from_millis(150);
const GROUP_FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(250);
const RECENT_RUNS_LIMIT: i64 = 50;
const TERMINAL_WRITE_RETRIES: usize = 3;
const TERMINAL_WRITE_RETRY_DELAY: Duration = Duration::from_millis(25);
const MAX_ESCAPED_WARNINGS: usize = 256;
const MAX_ELIGIBLE_FORCE_STOP_RUNS: usize = 256;
const MAX_IDLE_LOCKS_BEFORE_PRUNE: usize = 256;

fn utc_now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

struct BoundedRunServiceMap {
    capacity: usize,
    by_run: HashMap<String, String>,
    order: VecDeque<String>,
}

impl BoundedRunServiceMap {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            by_run: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, run_id: String, service_id: String) {
        if let Some(existing) = self.by_run.get_mut(&run_id) {
            *existing = service_id;
            return;
        }
        while self.order.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.by_run.remove(&evicted);
            }
        }
        self.order.push_back(run_id.clone());
        self.by_run.insert(run_id, service_id);
    }

    fn contains_run(&self, run_id: &str) -> bool {
        self.by_run.contains_key(run_id)
    }

    fn contains_pair(&self, run_id: &str, service_id: &str) -> bool {
        self.by_run
            .get(run_id)
            .is_some_and(|stored_service_id| stored_service_id == service_id)
    }

    fn remove_pair(&mut self, run_id: &str, service_id: &str) -> bool {
        if !self.contains_pair(run_id, service_id) {
            return false;
        }
        self.by_run.remove(run_id);
        self.order.retain(|queued| queued != run_id);
        true
    }

    fn purge_services(&mut self, service_ids: &HashSet<String>) {
        self.by_run
            .retain(|_, stored_service_id| !service_ids.contains(stored_service_id));
        self.order.retain(|queued| self.by_run.contains_key(queued));
    }

    fn clear(&mut self) {
        self.by_run.clear();
        self.order.clear();
    }

    fn snapshot_runs(&self) -> HashSet<String> {
        self.by_run.keys().cloned().collect()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_run.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.by_run.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceRunState {
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    Unknown,
}

impl ServiceRunState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    fn from_db(raw: &str) -> Self {
        match raw {
            "starting" => Self::Starting,
            "running" => Self::Running,
            "stopping" => Self::Stopping,
            "exited" => Self::Exited,
            "failed" => Self::Failed,
            _ => Self::Unknown,
        }
    }

    fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRunDto {
    pub run_id: String,
    pub service_id: String,
    pub state: ServiceRunState,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub outcome_reason: Option<String>,
    pub force_stop_available: bool,
    pub stop_retry_available: bool,
    pub escaped_descendants_warning: bool,
    pub health: Option<ServiceHealthDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRunList {
    pub runs: Vec<ServiceRunDto>,
    pub supervisor_available: bool,
    pub supervisor_issue: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ForceStopResult {
    Forced { run: ServiceRunDto },
    SignalSent { run: ServiceRunDto },
    AlreadyExited { run: ServiceRunDto },
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForceStopTarget {
    pub run_id: String,
    pub service_id: String,
    pub service_name: String,
    pub project_name: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("service supervisor is unavailable")]
    Unavailable,
    #[error("DevOS is shutting down; service start is unavailable")]
    ShuttingDown,
    #[error("service is already running")]
    ServiceAlreadyRunning,
    #[error("service run is not active")]
    ServiceNotRunning,
    #[error("service run was not found")]
    RunNotFound,
    #[error("service has an active run")]
    ServiceRunning,
    #[error("service process failed to spawn")]
    SpawnFailed,
    #[error("the service launch could not be verified")]
    AutomationUnconfirmed(String),
    #[error("service launch preflight timed out")]
    AutomationTimeout,
    #[error("the reviewed service launch changed")]
    AutomationChanged,
    #[error("service process failed to stop")]
    StopFailed,
    #[error("force stop is only available after graceful stop times out")]
    ForceStopNotReady,
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error("supervisor database operation failed")]
    Database(#[from] sqlx::Error),
}

pub struct ServiceLifecycleGuard {
    _guard: OwnedMutexGuard<()>,
}

#[derive(Default)]
struct ShutdownState {
    shutting_down: bool,
    in_flight_starts: usize,
}

struct StartAdmissionGuard {
    inner: Arc<SupervisorInner>,
}

impl Drop for StartAdmissionGuard {
    fn drop(&mut self) {
        let notify = {
            let mut state = self.inner.shutdown_state.lock().unwrap();
            state.in_flight_starts = state.in_flight_starts.saturating_sub(1);
            state.in_flight_starts == 0
        };
        if notify {
            self.inner.shutdown_notify.notify_waiters();
        }
    }
}

#[cfg(test)]
pub(crate) struct TestHold {
    entered: Notify,
    entered_flag: std::sync::atomic::AtomicBool,
    release: Notify,
    released_flag: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl TestHold {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            entered_flag: std::sync::atomic::AtomicBool::new(false),
            release: Notify::new(),
            released_flag: std::sync::atomic::AtomicBool::new(false),
        })
    }

    async fn enter_and_wait(&self) {
        self.entered_flag.store(true, Ordering::SeqCst);
        self.entered.notify_waiters();
        while !self.released_flag.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
    }

    pub(crate) async fn wait_until_entered(&self) {
        while !self.entered_flag.load(Ordering::SeqCst) {
            self.entered.notified().await;
        }
    }

    pub(crate) fn release(&self) {
        self.released_flag.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }
}

#[derive(Clone)]
pub struct ServiceSupervisor {
    inner: Arc<SupervisorInner>,
    _profile_lock: Option<Arc<OwnedFd>>,
}

#[derive(Clone)]
struct ActiveRunEntry {
    service_id: String,
    record: Arc<AsyncMutex<RunRecord>>,
}

struct SupervisorInner {
    pool: SqlitePool,
    available: bool,
    issue: Option<String>,
    stop_grace_timeout: Duration,
    probe: Probe,
    project_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    service_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    runs: Arc<AsyncMutex<HashMap<String, ActiveRunEntry>>>,
    logs: logs::LogRetentionStore,
    observer_lease: Arc<health::ObserverLease>,
    health_prober: StdMutex<Arc<dyn health::HealthProber>>,
    health_schedule: StdMutex<health::HealthProbeSchedule>,
    unflushed_terminal_runs: StdMutex<HashMap<String, ServiceRunDto>>,
    escaped_warnings: StdMutex<BoundedRunServiceMap>,
    eligible_force_stop_runs: StdMutex<BoundedRunServiceMap>,
    active_run_count: AtomicUsize,
    shutdown_state: StdMutex<ShutdownState>,
    shutdown_notify: Arc<Notify>,
    shim_executable: StdMutex<PathBuf>,
    handshake_timeout: StdMutex<Duration>,
    #[cfg(test)]
    test_last_shim_pid: AtomicUsize,
    #[cfg(test)]
    test_fail_post_spawn: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    test_liveness_override: StdMutex<Option<GroupLiveness>>,
    #[cfg(test)]
    test_proc_root: StdMutex<Option<PathBuf>>,
    #[cfg(test)]
    test_signal_error: StdMutex<Option<(libc::c_int, i32)>>,
    #[cfg(test)]
    test_prepare_hold: StdMutex<Option<Arc<TestHold>>>,
    #[cfg(test)]
    test_starting_hold: StdMutex<Option<Arc<TestHold>>>,
    #[cfg(test)]
    test_post_exec_db_hold: StdMutex<Option<Arc<TestHold>>>,
    #[cfg(test)]
    test_fail_post_exec_db: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    test_terminal_remove_hold: StdMutex<Option<Arc<TestHold>>>,
    #[cfg(test)]
    test_sigterm_sends: AtomicUsize,
    #[cfg(test)]
    test_sigkill_sends: AtomicUsize,
    #[cfg(test)]
    test_proc_group_scans: AtomicUsize,
}

impl SupervisorInner {
    fn proc_root(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(root) = self.test_proc_root.lock().unwrap().as_ref() {
            return root.clone();
        }
        PathBuf::from("/proc")
    }
}

struct RunRecord {
    run_id: String,
    service_id: String,
    service_name: String,
    project_name: String,
    state: ServiceRunState,
    started_at: String,
    ended_at: Option<String>,
    exit_code: Option<i32>,
    signal: Option<String>,
    outcome_reason: Option<String>,
    graceful_stop_deadline: Option<tokio::time::Instant>,
    escaped_descendants_warning: bool,
    pending_stop: bool,
    sigterm_sent: bool,
    stop_signal_failed: bool,
    force_stopped: bool,
    exited_pending_reconciliation: bool,
    leader_pid: Option<u32>,
    leader_starttime: Option<u64>,
    pidfd: Option<Arc<PidFd>>,
    observed_group_pids: HashSet<(u32, u64)>,
    cancel_monitor_write: Option<OwnedFd>,
    cancel_log_readers_tx: Option<watch::Sender<bool>>,
    health: Option<Arc<StdMutex<health::RunHealthState>>>,
    cancel_health_probe_tx: Option<watch::Sender<bool>>,
    sigterm_tx: watch::Sender<u64>,
    sigterm_rx: watch::Receiver<u64>,
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

impl RunRecord {
    fn notify_sigterm_progress(&self) {
        self.sigterm_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn cancel_health_probe(&mut self) {
        if let Some(cancel) = self.cancel_health_probe_tx.take() {
            let _ = cancel.send(true);
        }
        self.health = None;
    }

    fn is_force_stop_ready(&self, now: tokio::time::Instant) -> bool {
        self.state == ServiceRunState::Stopping
            && !self.force_stopped
            && !self.exited_pending_reconciliation
            && self
                .graceful_stop_deadline
                .is_some_and(|deadline| now >= deadline)
    }

    fn is_stop_retry_available(&self) -> bool {
        self.state == ServiceRunState::Stopping
            && self.stop_signal_failed
            && !self.sigterm_sent
            && !self.force_stopped
            && !self.exited_pending_reconciliation
            && self.graceful_stop_deadline.is_none()
            && self.pidfd.is_some()
    }

    fn to_dto(&self) -> ServiceRunDto {
        let now = tokio::time::Instant::now();
        let health = if matches!(
            self.state,
            ServiceRunState::Starting | ServiceRunState::Running
        ) {
            self.health
                .as_ref()
                .map(|state| state.lock().unwrap_or_else(|e| e.into_inner()).to_dto())
        } else {
            None
        };
        ServiceRunDto {
            run_id: self.run_id.clone(),
            service_id: self.service_id.clone(),
            state: self.state,
            started_at: self.started_at.clone(),
            ended_at: self.ended_at.clone(),
            exit_code: self.exit_code,
            signal: self.signal.clone(),
            outcome_reason: self.outcome_reason.clone(),
            force_stop_available: self.is_force_stop_ready(now),
            stop_retry_available: self.is_stop_retry_available(),
            escaped_descendants_warning: self.escaped_descendants_warning,
            health,
        }
    }
}

#[derive(sqlx::FromRow)]
struct StoredRunRow {
    id: String,
    service_id: String,
    state: String,
    started_at: String,
    ended_at: Option<String>,
    exit_code: Option<i64>,
    signal: Option<String>,
    outcome_reason: Option<String>,
}

enum HandshakeOutcome {
    ExecOk {
        leader_pid: u32,
        pidfd: Arc<PidFd>,
        leader_starttime: u64,
        shim_starttime: Option<u64>,
        status_read: OwnedFd,
    },
    FailedBeforeExec,
    FailedAfterRelease {
        leader_pid: u32,
        pidfd: Arc<PidFd>,
        leader_starttime: u64,
        shim_starttime: Option<u64>,
        status_read: Option<OwnedFd>,
    },
}

struct PostReleaseInit {
    leader_pid: u32,
    leader_starttime: u64,
    shim_pid: u32,
    shim_starttime: Option<u64>,
    cancel_write: OwnedFd,
}

enum LeaderExit {
    Exited(i32),
    Signaled(i32),
    Missing,
}

struct MonitorTarget {
    status_read: Option<OwnedFd>,
    expect_leader_status: bool,
    pidfd: Arc<PidFd>,
    cancel_read: OwnedFd,
    leader_pid: u32,
    leader_starttime: u64,
    cancel_log_readers_tx: watch::Sender<bool>,
    cancel_health_probe_tx: Option<watch::Sender<bool>>,
    stdout_reader_handle: tokio::task::JoinHandle<()>,
    stderr_reader_handle: tokio::task::JoinHandle<()>,
}

enum LockOutcome {
    Acquired(OwnedFd),
    HeldByOther,
    Failed,
}

pub struct ProfileLock(LockOutcome);

impl ProfileLock {
    pub fn is_acquired(&self) -> bool {
        matches!(self.0, LockOutcome::Acquired(_))
    }

    pub fn is_held_by_other(&self) -> bool {
        matches!(self.0, LockOutcome::HeldByOther)
    }
}

enum GracefulStopStart {
    AlreadyTerminal(ServiceRunDto),
    Active {
        deadline: Option<tokio::time::Instant>,
        pending_reconciliation: bool,
        sigterm_rx: watch::Receiver<u64>,
        done_rx: watch::Receiver<bool>,
    },
}

impl ServiceSupervisor {
    pub async fn acquire_profile_lock(app_data_dir: &Path) -> ProfileLock {
        let dir = app_data_dir.to_owned();
        let outcome = tauri::async_runtime::spawn_blocking(move || acquire_profile_lock(&dir))
            .await
            .unwrap_or(LockOutcome::Failed);
        ProfileLock(outcome)
    }

    pub async fn open_with_profile_lock(lock: ProfileLock, pool: SqlitePool) -> Self {
        Self::open_with_lock_and_options(
            lock,
            pool,
            DEFAULT_STOP_GRACE_TIMEOUT,
            Probe::Linux,
            default_shim_executable(),
        )
        .await
    }

    pub async fn open(app_data_dir: &Path, pool: SqlitePool) -> Self {
        Self::open_with_options(
            app_data_dir,
            pool,
            DEFAULT_STOP_GRACE_TIMEOUT,
            Probe::Linux,
            default_shim_executable(),
        )
        .await
    }

    #[doc(hidden)]
    pub async fn open_with_shim_executable(
        app_data_dir: &Path,
        pool: SqlitePool,
        shim_executable: PathBuf,
    ) -> Self {
        Self::open_with_options(
            app_data_dir,
            pool,
            DEFAULT_STOP_GRACE_TIMEOUT,
            Probe::Linux,
            shim_executable,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn open_for_test(
        app_data_dir: &Path,
        pool: SqlitePool,
        stop_grace_timeout: Duration,
        probe: Probe,
    ) -> Self {
        Self::open_with_options(
            app_data_dir,
            pool,
            stop_grace_timeout,
            probe,
            default_shim_executable(),
        )
        .await
    }

    async fn open_with_options(
        app_data_dir: &Path,
        pool: SqlitePool,
        stop_grace_timeout: Duration,
        probe: Probe,
        shim_executable: PathBuf,
    ) -> Self {
        let lock = Self::acquire_profile_lock(app_data_dir).await;
        Self::open_with_lock_and_options(lock, pool, stop_grace_timeout, probe, shim_executable)
            .await
    }

    async fn open_with_lock_and_options(
        lock: ProfileLock,
        pool: SqlitePool,
        stop_grace_timeout: Duration,
        probe: Probe,
        shim_executable: PathBuf,
    ) -> Self {
        let (available, issue, profile_lock) = match lock.0 {
            LockOutcome::Acquired(fd) => {
                match sqlx::query(
                    "UPDATE service_runs
                     SET state = 'unknown',
                         ended_at = COALESCE(ended_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                         outcome_reason = 'app_restarted'
                     WHERE state IN ('starting', 'running', 'stopping')",
                )
                .execute(&pool)
                .await
                {
                    Ok(_) => (true, None, Some(fd)),
                    Err(_) => (
                        false,
                        Some(
                            "DevOS could not reconcile previous service runs in storage."
                                .to_owned(),
                        ),
                        None,
                    ),
                }
            }
            LockOutcome::HeldByOther => (
                false,
                Some("Another DevOS instance owns this profile.".to_owned()),
                None,
            ),
            LockOutcome::Failed => (
                false,
                Some("DevOS could not acquire the service supervisor lock.".to_owned()),
                None,
            ),
        };

        let inner = Arc::new(SupervisorInner {
            pool,
            available,
            issue,
            stop_grace_timeout,
            probe,
            project_locks: StdMutex::new(HashMap::new()),
            service_locks: StdMutex::new(HashMap::new()),
            runs: Arc::new(AsyncMutex::new(HashMap::new())),
            logs: logs::LogRetentionStore::default(),
            observer_lease: Arc::new(health::ObserverLease::default()),
            health_prober: StdMutex::new(Arc::new(health::LoopbackHttpProber::default())),
            health_schedule: StdMutex::new(health::HealthProbeSchedule::default()),
            unflushed_terminal_runs: StdMutex::new(HashMap::new()),
            escaped_warnings: StdMutex::new(BoundedRunServiceMap::with_capacity(
                MAX_ESCAPED_WARNINGS,
            )),
            eligible_force_stop_runs: StdMutex::new(BoundedRunServiceMap::with_capacity(
                MAX_ELIGIBLE_FORCE_STOP_RUNS,
            )),
            active_run_count: AtomicUsize::new(0),
            shutdown_state: StdMutex::new(ShutdownState::default()),
            shutdown_notify: Arc::new(Notify::new()),
            shim_executable: StdMutex::new(shim_executable),
            handshake_timeout: StdMutex::new(DEFAULT_HANDSHAKE_TIMEOUT),
            #[cfg(test)]
            test_last_shim_pid: AtomicUsize::new(0),
            #[cfg(test)]
            test_fail_post_spawn: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_liveness_override: StdMutex::new(None),
            #[cfg(test)]
            test_proc_root: StdMutex::new(None),
            #[cfg(test)]
            test_signal_error: StdMutex::new(None),
            #[cfg(test)]
            test_prepare_hold: StdMutex::new(None),
            #[cfg(test)]
            test_starting_hold: StdMutex::new(None),
            #[cfg(test)]
            test_post_exec_db_hold: StdMutex::new(None),
            #[cfg(test)]
            test_fail_post_exec_db: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_terminal_remove_hold: StdMutex::new(None),
            #[cfg(test)]
            test_sigterm_sends: AtomicUsize::new(0),
            #[cfg(test)]
            test_sigkill_sends: AtomicUsize::new(0),
            #[cfg(test)]
            test_proc_group_scans: AtomicUsize::new(0),
        });

        Self {
            inner,
            _profile_lock: profile_lock.map(Arc::new),
        }
    }

    pub fn is_available(&self) -> bool {
        self.inner.available
    }

    pub fn issue(&self) -> Option<&str> {
        self.inner.issue.as_deref()
    }

    pub fn ensure_profile_owner(&self) -> Result<(), SupervisorError> {
        if !self.inner.available {
            return Err(SupervisorError::Unavailable);
        }
        Ok(())
    }

    pub fn active_run_count(&self) -> usize {
        self.inner.active_run_count.load(Ordering::SeqCst)
    }

    pub fn has_active_runs(&self) -> bool {
        self.active_run_count() > 0
    }

    pub async fn acquire_project_mutation_guard(
        &self,
        project_id: Uuid,
    ) -> Result<ServiceLifecycleGuard, SupervisorError> {
        self.ensure_profile_owner()?;
        let project_lock = self.project_lock(&project_id.to_string());
        let guard = project_lock.lock_owned().await;
        Ok(ServiceLifecycleGuard { _guard: guard })
    }

    pub async fn acquire_service_mutation_guard(
        &self,
        service_id: Uuid,
    ) -> Result<ServiceLifecycleGuard, SupervisorError> {
        self.ensure_profile_owner()?;
        let service_id_str = service_id.to_string();
        let service_lock = self.service_lock(&service_id_str);
        let guard = service_lock.lock_owned().await;
        if self.has_active_run_for_service(&service_id_str).await {
            return Err(SupervisorError::ServiceRunning);
        }
        Ok(ServiceLifecycleGuard { _guard: guard })
    }

    pub async fn acquire_project_removal_guards(
        &self,
        service_ids: &[Uuid],
    ) -> Result<Vec<ServiceLifecycleGuard>, SupervisorError> {
        self.ensure_profile_owner()?;
        let mut sorted: Vec<String> = service_ids.iter().map(Uuid::to_string).collect();
        sorted.sort();
        sorted.dedup();

        let mut guards = Vec::with_capacity(sorted.len());
        for service_id_str in sorted {
            let service_lock = self.service_lock(&service_id_str);
            let guard = service_lock.lock_owned().await;
            if self.has_active_run_for_service(&service_id_str).await {
                return Err(SupervisorError::ServiceRunning);
            }
            guards.push(ServiceLifecycleGuard { _guard: guard });
        }
        Ok(guards)
    }

    #[cfg(test)]
    pub(crate) fn set_fail_post_spawn_for_test(&self, fail: bool) {
        self.inner
            .test_fail_post_spawn
            .store(fail, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_liveness_override_for_test(&self, liveness: Option<GroupLiveness>) {
        *self.inner.test_liveness_override.lock().unwrap() = liveness;
    }

    #[cfg(test)]
    pub(crate) fn set_proc_root_for_test(&self, proc_root: Option<PathBuf>) {
        *self.inner.test_proc_root.lock().unwrap() = proc_root;
    }

    #[cfg(test)]
    pub(crate) fn set_signal_error_for_test(&self, err: Option<(libc::c_int, i32)>) {
        *self.inner.test_signal_error.lock().unwrap() = err;
    }

    #[cfg(test)]
    pub(crate) fn set_prepare_hold_for_test(&self, hold: Option<Arc<TestHold>>) {
        *self.inner.test_prepare_hold.lock().unwrap() = hold;
    }

    #[cfg(test)]
    pub(crate) fn set_starting_hold_for_test(&self, hold: Option<Arc<TestHold>>) {
        *self.inner.test_starting_hold.lock().unwrap() = hold;
    }

    #[cfg(test)]
    pub(crate) fn set_post_exec_db_hold_for_test(&self, hold: Option<Arc<TestHold>>) {
        *self.inner.test_post_exec_db_hold.lock().unwrap() = hold;
    }

    #[cfg(test)]
    pub(crate) fn set_fail_post_exec_db_for_test(&self, fail: bool) {
        self.inner
            .test_fail_post_exec_db
            .store(fail, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_terminal_remove_hold_for_test(&self, hold: Option<Arc<TestHold>>) {
        *self.inner.test_terminal_remove_hold.lock().unwrap() = hold;
    }

    #[cfg(test)]
    pub(crate) fn sigterm_sends_for_test(&self) -> usize {
        self.inner.test_sigterm_sends.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn sigkill_sends_for_test(&self) -> usize {
        self.inner.test_sigkill_sends.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn proc_group_scans_for_test(&self) -> usize {
        self.inner.test_proc_group_scans.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn set_shim_executable_for_test(&self, path: PathBuf) {
        *self.inner.shim_executable.lock().unwrap() = path;
    }

    #[cfg(test)]
    pub(crate) fn set_handshake_timeout_for_test(&self, timeout: Duration) {
        *self.inner.handshake_timeout.lock().unwrap() = timeout;
    }

    #[cfg(test)]
    pub(crate) fn last_shim_pid_for_test(&self) -> u32 {
        self.inner.test_last_shim_pid.load(Ordering::SeqCst) as u32
    }

    #[cfg(test)]
    pub(crate) fn set_health_prober_for_test(&self, prober: Arc<dyn health::HealthProber>) {
        *self.inner.health_prober.lock().unwrap() = prober;
    }

    #[cfg(test)]
    pub(crate) fn set_health_schedule_for_test(&self, schedule: health::HealthProbeSchedule) {
        *self.inner.health_schedule.lock().unwrap() = schedule;
    }

    #[cfg(test)]
    pub(crate) fn set_observer_lease_duration_for_test(&self, duration: Duration) {
        self.inner
            .observer_lease
            .set_lease_duration_for_test(duration);
    }

    pub async fn begin_close_check(&self) -> usize {
        loop {
            let notified = self.inner.shutdown_notify.notified();
            {
                let mut state = self.inner.shutdown_state.lock().unwrap();
                state.shutting_down = true;
                if state.in_flight_starts == 0 {
                    break;
                }
            }
            notified.await;
        }
        self.active_run_count()
    }

    pub fn reopen_start_admission(&self) {
        let mut state = self.inner.shutdown_state.lock().unwrap();
        state.shutting_down = false;
    }

    fn acquire_start_admission(&self) -> Result<StartAdmissionGuard, SupervisorError> {
        self.ensure_profile_owner()?;
        let mut state = self.inner.shutdown_state.lock().unwrap();
        if state.shutting_down {
            return Err(SupervisorError::ShuttingDown);
        }
        state.in_flight_starts += 1;
        Ok(StartAdmissionGuard {
            inner: Arc::clone(&self.inner),
        })
    }

    pub async fn start_service(&self, service_id: Uuid) -> Result<ServiceRunDto, SupervisorError> {
        let exec_env = ExecutionEnv::from_process_async().await?;
        self.start_service_with_env(service_id, exec_env).await
    }

    pub async fn start_service_with_env(
        &self,
        service_id: Uuid,
        exec_env: ExecutionEnv,
    ) -> Result<ServiceRunDto, SupervisorError> {
        self.start_with_review(service_id, exec_env, None).await
    }

    pub(crate) async fn review_automation_start(
        &self,
        service_id: Uuid,
        env: &ExecutionEnv,
    ) -> Result<AutomationReview, SupervisorError> {
        if self
            .has_active_run_for_service(&service_id.to_string())
            .await
        {
            return Err(SupervisorError::ServiceAlreadyRunning);
        }
        let repository = ServiceRepository::with_probe(&self.inner.pool, self.inner.probe.clone());
        let (_, review) = repository
            .prepare_automation_launch(service_id, env)
            .await?;
        Ok(review)
    }

    pub(crate) async fn start_automation_service(
        &self,
        service_id: Uuid,
        review: &AutomationReview,
    ) -> Result<ServiceRunDto, SupervisorError> {
        let env = tokio::time::timeout(Duration::from_secs(3), ExecutionEnv::from_process_async())
            .await
            .map_err(|_| SupervisorError::AutomationTimeout)??;
        self.start_with_review(service_id, env, Some(review)).await
    }

    async fn start_with_review(
        &self,
        service_id: Uuid,
        exec_env: ExecutionEnv,
        expected: Option<&AutomationReview>,
    ) -> Result<ServiceRunDto, SupervisorError> {
        let _admission = self.acquire_start_admission()?;

        #[cfg(test)]
        let prepare_hold = self.inner.test_prepare_hold.lock().unwrap().take();
        #[cfg(test)]
        if let Some(hold) = prepare_hold {
            hold.enter_and_wait().await;
        }

        let service_repo =
            ServiceRepository::with_probe(&self.inner.pool, self.inner.probe.clone());
        let preflight = async {
            let project_id = service_repo.project_id_for_service(service_id).await?;
            let project_guard = self
                .project_lock(&project_id.to_string())
                .lock_owned()
                .await;
            let service_guard = self
                .service_lock(&service_id.to_string())
                .lock_owned()
                .await;
            if self
                .has_active_run_for_service(&service_id.to_string())
                .await
            {
                return Err(SupervisorError::ServiceAlreadyRunning);
            }
            let spec = if let Some(expected) = expected {
                let (spec, current) = service_repo
                    .prepare_automation_launch(service_id, &exec_env)
                    .await?;
                if &current != expected {
                    return Err(SupervisorError::AutomationChanged);
                }
                spec
            } else {
                service_repo.prepare_launch(service_id, &exec_env).await?
            };
            Ok((spec, project_guard, service_guard))
        };
        let (spec, _project_guard, _svc_guard) = if expected.is_some() {
            tokio::time::timeout(Duration::from_secs(5), preflight)
                .await
                .map_err(|_| SupervisorError::AutomationTimeout)??
        } else {
            preflight.await?
        };

        let service_id_str = service_id.to_string();
        if PidFd::verify_kernel_support().is_err() {
            return Err(SupervisorError::SpawnFailed);
        }
        let Ok(env_payload) = encode_env_payload(&spec.env_pairs) else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((cancel_read, cancel_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((pid_read, pid_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((gate_read, gate_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((status_read, status_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((env_read, env_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((stdout_read_fd, stdout_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok((stderr_read_fd, stderr_write)) = cloexec_pipe() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok(stdout_drain) = stdout_read_fd.try_clone() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok(stderr_drain) = stderr_read_fd.try_clone() else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok(stdout_receiver) = tokio::net::unix::pipe::Receiver::from_owned_fd(stdout_read_fd)
        else {
            return Err(SupervisorError::SpawnFailed);
        };
        let Ok(stderr_receiver) = tokio::net::unix::pipe::Receiver::from_owned_fd(stderr_read_fd)
        else {
            return Err(SupervisorError::SpawnFailed);
        };

        let run_id = Uuid::new_v4().to_string();
        let started_at: String = sqlx::query_scalar(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'starting', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             RETURNING started_at",
        )
        .bind(&run_id)
        .bind(&service_id_str)
        .fetch_one(&self.inner.pool)
        .await?;

        self.inner.observer_lease.refresh();
        let log_buffer = self.inner.logs.register_run(&service_id_str, &run_id);
        let (cancel_log_readers_tx, cancel_log_readers_rx) = watch::channel(false);
        let (health_state, cancel_health_probe_tx, cancel_health_probe_rx) =
            if spec.health_url.is_some() {
                let state = Arc::new(StdMutex::new(health::RunHealthState::new_checking()));
                let (tx, rx) = watch::channel(false);
                (Some(state), Some(tx), Some(rx))
            } else {
                (None, None, None)
            };
        let (done_tx, done_rx) = watch::channel(false);
        let (sigterm_tx, sigterm_rx) = watch::channel(0u64);
        let run_record = Arc::new(AsyncMutex::new(RunRecord {
            run_id: run_id.clone(),
            service_id: service_id_str.clone(),
            service_name: spec.service_name.clone(),
            project_name: spec.project_name.clone(),
            state: ServiceRunState::Starting,
            started_at: started_at.clone(),
            ended_at: None,
            exit_code: None,
            signal: None,
            outcome_reason: None,
            graceful_stop_deadline: None,
            escaped_descendants_warning: false,
            pending_stop: false,
            sigterm_sent: false,
            stop_signal_failed: false,
            force_stopped: false,
            exited_pending_reconciliation: false,
            leader_pid: None,
            leader_starttime: None,
            pidfd: None,
            observed_group_pids: HashSet::new(),
            cancel_monitor_write: None,
            cancel_log_readers_tx: Some(cancel_log_readers_tx.clone()),
            health: health_state.clone(),
            cancel_health_probe_tx: cancel_health_probe_tx.clone(),
            sigterm_tx,
            sigterm_rx,
            done_tx,
            done_rx,
        }));

        {
            let mut runs = self.inner.runs.lock().await;
            runs.insert(
                run_id.clone(),
                ActiveRunEntry {
                    service_id: service_id_str.clone(),
                    record: Arc::clone(&run_record),
                },
            );
            self.inner.active_run_count.fetch_add(1, Ordering::SeqCst);
        }

        drop(_project_guard);

        #[cfg(test)]
        let starting_hold = self.inner.test_starting_hold.lock().unwrap().take();
        #[cfg(test)]
        if let Some(hold) = starting_hold {
            hold.enter_and_wait().await;
        }

        let shim_executable = self.inner.shim_executable.lock().unwrap().clone();
        let handshake_timeout = *self.inner.handshake_timeout.lock().unwrap();

        let mut command = Command::new(&shim_executable);
        command.arg(SHIM_ARGUMENT);
        command.arg("--");
        command.arg(&spec.resolved_executable);
        command.args(&spec.args);
        command.env_clear();
        command.current_dir("/");
        command.stdin(Stdio::null());
        command.stdout(Stdio::null());
        command.stderr(Stdio::null());
        command.kill_on_drop(false);
        let cwd_raw_fd = spec.cwd_fd.as_raw_fd();
        let pid_write_raw = pid_write.as_raw_fd();
        let gate_read_raw = gate_read.as_raw_fd();
        let status_write_raw = status_write.as_raw_fd();
        let env_read_raw = env_read.as_raw_fd();
        let stdout_write_raw = stdout_write.as_raw_fd();
        let stderr_write_raw = stderr_write.as_raw_fd();
        let stdout_drain_raw = stdout_drain.as_raw_fd();
        let stderr_drain_raw = stderr_drain.as_raw_fd();
        // SAFETY: `pre_exec` uses only async-signal-safe syscalls between fork and exec.
        // Only descriptors `0..=2` (`/dev/null`) and `3..=11` (`SHIM_PID_FD`..=`SHIM_STDERR_DRAIN_FD`)
        // have `FD_CLOEXEC` cleared; `close_range(12, u32::MAX, CLOSE_RANGE_CLOEXEC)` ensures the
        // kernel closes all app descriptors (including `supervisor.lock` and SQLite) when `execve`
        // enters the per-run shim.
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let min_fd = SHIM_FIRST_CLOSED_FD as libc::c_int;
                let tmp_pid = libc::fcntl(pid_write_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_pid < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_gate = libc::fcntl(gate_read_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_gate < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_status = libc::fcntl(status_write_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_status < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_cwd = libc::fcntl(cwd_raw_fd, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_cwd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_env = libc::fcntl(env_read_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_env < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_stdout = libc::fcntl(stdout_write_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_stdout < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_stderr = libc::fcntl(stderr_write_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_stderr < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_stdout_drain = libc::fcntl(stdout_drain_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_stdout_drain < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_stderr_drain = libc::fcntl(stderr_drain_raw, libc::F_DUPFD_CLOEXEC, min_fd);
                if tmp_stderr_drain < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_pid, SHIM_PID_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_gate, SHIM_GATE_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_status, SHIM_STATUS_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_cwd, SHIM_CWD_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_env, SHIM_ENV_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_stdout, SHIM_STDOUT_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_stderr, SHIM_STDERR_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_stdout_drain, SHIM_STDOUT_DRAIN_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_stderr_drain, SHIM_STDERR_DRAIN_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::close_range(
                    SHIM_FIRST_CLOSED_FD,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC as libc::c_int,
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        #[cfg(test)]
        let fail_post_spawn = self
            .inner
            .test_fail_post_spawn
            .swap(false, Ordering::SeqCst);
        #[cfg(not(test))]
        let fail_post_spawn = false;

        let spawn_result = command.spawn();
        drop(spec.cwd_fd);
        drop(pid_write);
        drop(gate_read);
        drop(status_write);
        drop(env_read);
        drop(stdout_write);
        drop(stderr_write);
        drop(stdout_drain);
        drop(stderr_drain);

        let mut shim_child = match spawn_result {
            Ok(child) => child,
            Err(_) => {
                self.record_spawn_failure(&run_id, &run_record).await;
                return Err(SupervisorError::SpawnFailed);
            }
        };

        let Some(shim_pid) = shim_child.id() else {
            let _ = shim_child.kill().await;
            let _ = shim_child.wait().await;
            self.record_spawn_failure(&run_id, &run_record).await;
            return Err(SupervisorError::SpawnFailed);
        };
        #[cfg(test)]
        self.inner
            .test_last_shim_pid
            .store(shim_pid as usize, Ordering::SeqCst);

        let handshake_outcome = tokio::task::spawn_blocking(move || -> HandshakeOutcome {
            let handshake_deadline = std::time::Instant::now() + handshake_timeout;
            let abort_gate = |fd: OwnedFd| {
                let raw = fd.as_raw_fd();
                // SAFETY: `fd` is a caller-owned pipe write end; setting `O_NONBLOCK` guarantees
                // best-effort `b"0"` abort delivery never blocks if the gate reader stalled.
                unsafe {
                    let flags = libc::fcntl(raw, libc::F_GETFL);
                    if flags >= 0 {
                        let _ = libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                    let byte = b"0";
                    let _ = libc::write(raw, byte.as_ptr().cast(), 1);
                }
            };

            if write_all_with_deadline(env_write.as_fd(), &env_payload, handshake_deadline).is_err()
            {
                drop(env_write);
                abort_gate(gate_write);
                return HandshakeOutcome::FailedBeforeExec;
            }
            drop(env_write);

            let mut handshake_bytes = [0u8; 8];
            if read_exact_with_deadline(pid_read.as_fd(), &mut handshake_bytes, handshake_deadline)
                .is_err()
            {
                abort_gate(gate_write);
                return HandshakeOutcome::FailedBeforeExec;
            }
            drop(pid_read);

            let reported_shim_pid = u32::from_ne_bytes([
                handshake_bytes[0],
                handshake_bytes[1],
                handshake_bytes[2],
                handshake_bytes[3],
            ]);
            let leader_pid = u32::from_ne_bytes([
                handshake_bytes[4],
                handshake_bytes[5],
                handshake_bytes[6],
                handshake_bytes[7],
            ]);
            if fail_post_spawn
                || reported_shim_pid != shim_pid
                || leader_pid == 0
                || leader_pid == shim_pid
            {
                abort_gate(gate_write);
                return HandshakeOutcome::FailedBeforeExec;
            }

            let Ok(pidfd) = PidFd::open(leader_pid) else {
                abort_gate(gate_write);
                return HandshakeOutcome::FailedBeforeExec;
            };
            let pidfd = Arc::new(pidfd);
            let Ok(Some(stat)) = read_leader_stat(Path::new("/proc"), leader_pid) else {
                abort_gate(gate_write);
                return HandshakeOutcome::FailedBeforeExec;
            };
            if stat.ppid != shim_pid
                || stat.pgrp != leader_pid
                || pidfd.send_signal_process_group(0).is_err()
            {
                abort_gate(gate_write);
                return HandshakeOutcome::FailedBeforeExec;
            }
            let shim_starttime = read_leader_stat(Path::new("/proc"), shim_pid)
                .ok()
                .flatten()
                .map(|s| s.starttime);

            let mut gate_file = File::from(gate_write);
            if gate_file.write_all(b"1").is_err() {
                drop(gate_file);
                return HandshakeOutcome::FailedBeforeExec;
            }
            let flush_ok = gate_file.flush().is_ok();
            drop(gate_file);
            if !flush_ok {
                return HandshakeOutcome::FailedAfterRelease {
                    leader_pid,
                    pidfd,
                    leader_starttime: stat.starttime,
                    shim_starttime,
                    status_read: Some(status_read),
                };
            }

            let mut exec_frame = [0u8; STATUS_FRAME_LEN];
            if read_exact_with_deadline(status_read.as_fd(), &mut exec_frame, handshake_deadline)
                .is_err()
            {
                return HandshakeOutcome::FailedAfterRelease {
                    leader_pid,
                    pidfd,
                    leader_starttime: stat.starttime,
                    shim_starttime,
                    status_read: Some(status_read),
                };
            }
            let (tag, value, _) = decode_status_frame(&exec_frame);
            if tag == TAG_EXEC_OK && value == leader_pid as i32 {
                HandshakeOutcome::ExecOk {
                    leader_pid,
                    pidfd,
                    leader_starttime: stat.starttime,
                    shim_starttime,
                    status_read,
                }
            } else if tag == TAG_EXEC_ERR {
                HandshakeOutcome::FailedBeforeExec
            } else {
                HandshakeOutcome::FailedAfterRelease {
                    leader_pid,
                    pidfd,
                    leader_starttime: stat.starttime,
                    shim_starttime,
                    status_read: Some(status_read),
                }
            }
        })
        .await
        .unwrap_or(HandshakeOutcome::FailedBeforeExec);

        let (leader_pid, pidfd, leader_starttime, shim_starttime, status_read) =
            match handshake_outcome {
                HandshakeOutcome::ExecOk {
                    leader_pid,
                    pidfd,
                    leader_starttime,
                    shim_starttime,
                    status_read,
                } => (
                    leader_pid,
                    pidfd,
                    leader_starttime,
                    shim_starttime,
                    status_read,
                ),
                HandshakeOutcome::FailedBeforeExec => {
                    let _ = shim_child.kill().await;
                    let _ = shim_child.wait().await;
                    self.record_spawn_failure(&run_id, &run_record).await;
                    return Err(SupervisorError::SpawnFailed);
                }
                HandshakeOutcome::FailedAfterRelease {
                    leader_pid,
                    pidfd,
                    leader_starttime,
                    shim_starttime,
                    status_read,
                } => {
                    // Keep the per-run subreaper alive so it continues reaping adopted/detached
                    // descendants even when `TAG_EXEC_OK` was lost after releasing the pre-exec gate.
                    tauri::async_runtime::spawn(async move {
                        let _ = shim_child.wait().await;
                    });
                    let stdout_reader_handle = tokio::spawn(logs::read_stream_loop(
                        stdout_receiver,
                        logs::LogStream::Stdout,
                        Arc::clone(&log_buffer),
                        cancel_log_readers_rx.clone(),
                    ));
                    let stderr_reader_handle = tokio::spawn(logs::read_stream_loop(
                        stderr_receiver,
                        logs::LogStream::Stderr,
                        Arc::clone(&log_buffer),
                        cancel_log_readers_rx,
                    ));
                    let mut done_rx = self
                        .apply_post_release_sigkill(
                            &run_id,
                            &run_record,
                            &pidfd,
                            Some(PostReleaseInit {
                                leader_pid,
                                leader_starttime,
                                shim_pid,
                                shim_starttime,
                                cancel_write,
                            }),
                            "stop_signal_failed",
                        )
                        .await;
                    let inner = Arc::clone(&self.inner);
                    tokio::spawn(monitor_run(
                        inner,
                        Arc::clone(&run_record),
                        MonitorTarget {
                            status_read,
                            expect_leader_status: false,
                            pidfd,
                            cancel_read,
                            leader_pid,
                            leader_starttime,
                            cancel_log_readers_tx,
                            cancel_health_probe_tx,
                            stdout_reader_handle,
                            stderr_reader_handle,
                        },
                    ));
                    let _ = tokio::time::timeout(
                        PENDING_RECONCILIATION_WAIT,
                        done_rx.wait_for(|&done| done),
                    )
                    .await;
                    if expected.is_some() {
                        return Err(SupervisorError::AutomationUnconfirmed(run_id));
                    }
                    return Err(SupervisorError::SpawnFailed);
                }
            };

        // Reap the per-run shim independently once all of its direct and adopted children exit,
        // holding zero references to `SupervisorInner` or `supervisor.lock`.
        tauri::async_runtime::spawn(async move {
            let _ = shim_child.wait().await;
        });

        let stdout_reader_handle = tokio::spawn(logs::read_stream_loop(
            stdout_receiver,
            logs::LogStream::Stdout,
            Arc::clone(&log_buffer),
            cancel_log_readers_rx.clone(),
        ));
        let stderr_reader_handle = tokio::spawn(logs::read_stream_loop(
            stderr_receiver,
            logs::LogStream::Stderr,
            Arc::clone(&log_buffer),
            cancel_log_readers_rx,
        ));

        let pending_stop = {
            let mut record = run_record.lock().await;
            record.leader_pid = Some(leader_pid);
            record.leader_starttime = Some(leader_starttime);
            record.pidfd = Some(Arc::clone(&pidfd));
            insert_observed_group_pid(
                &mut record.observed_group_pids,
                (leader_pid, leader_starttime),
            );
            if let Some(shim_st) = shim_starttime {
                insert_observed_group_pid(&mut record.observed_group_pids, (shim_pid, shim_st));
            }
            record.cancel_monitor_write = Some(cancel_write);
            if record.pending_stop {
                record.cancel_health_probe();
            }
            record.pending_stop
        };

        if !pending_stop
            && let (Some(health_url), Some(health_state), Some(cancel_health_probe_rx)) =
                (spec.health_url, health_state, cancel_health_probe_rx)
        {
            let prober = Arc::clone(&self.inner.health_prober.lock().unwrap());
            let schedule = *self.inner.health_schedule.lock().unwrap();
            let lease = Arc::clone(&self.inner.observer_lease);
            tokio::spawn(health::run_health_probe_loop(
                health_url,
                health_state,
                lease,
                prober,
                schedule,
                cancel_health_probe_rx,
            ));
        }

        // Attach `monitor_run` immediately after exec so every error path retains
        // pidfd supervision and verifies full group exit before dropping ownership.
        let inner = Arc::clone(&self.inner);
        tokio::spawn(monitor_run(
            inner,
            Arc::clone(&run_record),
            MonitorTarget {
                status_read: Some(status_read),
                expect_leader_status: true,
                pidfd: Arc::clone(&pidfd),
                cancel_read,
                leader_pid,
                leader_starttime,
                cancel_log_readers_tx,
                cancel_health_probe_tx,
                stdout_reader_handle,
                stderr_reader_handle,
            },
        ));

        #[cfg(test)]
        let post_exec_db_hold = self.inner.test_post_exec_db_hold.lock().unwrap().take();
        #[cfg(test)]
        if let Some(hold) = post_exec_db_hold {
            hold.enter_and_wait().await;
        }

        #[cfg(test)]
        let fail_post_exec_db = self
            .inner
            .test_fail_post_exec_db
            .swap(false, Ordering::SeqCst);
        #[cfg(not(test))]
        let fail_post_exec_db = false;

        let db_transition = if fail_post_exec_db {
            Err(sqlx::Error::PoolTimedOut)
        } else if pending_stop {
            sqlx::query(
                "UPDATE service_runs SET state = 'stopping' WHERE id = ? AND state IN ('starting', 'running')",
            )
            .bind(&run_id)
            .execute(&self.inner.pool)
            .await
        } else {
            sqlx::query(
                "UPDATE service_runs SET state = 'running' WHERE id = ? AND state = 'starting'",
            )
            .bind(&run_id)
            .execute(&self.inner.pool)
            .await
        };

        if let Err(err) = db_transition {
            let mut done_rx = self
                .apply_post_release_sigkill(
                    &run_id,
                    &run_record,
                    &pidfd,
                    None,
                    "post_exec_db_and_signal_failed",
                )
                .await;
            let _ =
                tokio::time::timeout(PENDING_RECONCILIATION_WAIT, done_rx.wait_for(|&done| done))
                    .await;
            if expected.is_some() {
                return Err(SupervisorError::AutomationUnconfirmed(run_id));
            }
            return Err(SupervisorError::Database(err));
        }

        let need_pending_stop_scan = {
            let mut record = run_record.lock().await;
            if record.pending_stop && record.state.is_active() {
                record.state = ServiceRunState::Stopping;
                record.cancel_health_probe();
                true
            } else {
                if record.state == ServiceRunState::Starting {
                    record.state = ServiceRunState::Running;
                }
                false
            }
        };
        if need_pending_stop_scan {
            refresh_escaped_warning_unlocked(&run_record, self.inner.proc_root()).await;
        }
        let dto = {
            let mut record = run_record.lock().await;
            if record.pending_stop && record.state.is_active() {
                record.pending_stop = false;
                let _ = self.apply_sigterm_attempt(&mut record, &pidfd);
            }
            record.to_dto()
        };

        Ok(dto)
    }

    #[cfg(test)]
    pub(crate) async fn insert_starting_run_for_test(&self, service_id: Uuid) -> ServiceRunDto {
        let run_id = Uuid::new_v4().to_string();
        let service_id_str = service_id.to_string();
        let _ = self.inner.logs.register_run(&service_id_str, &run_id);
        let started_at: String = sqlx::query_scalar(
            "INSERT INTO service_runs (id, service_id, state, started_at)
             VALUES (?, ?, 'starting', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             RETURNING started_at",
        )
        .bind(&run_id)
        .bind(&service_id_str)
        .fetch_one(&self.inner.pool)
        .await
        .unwrap();

        let (done_tx, done_rx) = watch::channel(false);
        let (sigterm_tx, sigterm_rx) = watch::channel(0u64);
        let record = Arc::new(AsyncMutex::new(RunRecord {
            run_id: run_id.clone(),
            service_id: service_id_str.clone(),
            service_name: "Test".into(),
            project_name: "Proj".into(),
            state: ServiceRunState::Starting,
            started_at,
            ended_at: None,
            exit_code: None,
            signal: None,
            outcome_reason: None,
            graceful_stop_deadline: None,
            escaped_descendants_warning: false,
            pending_stop: false,
            sigterm_sent: false,
            stop_signal_failed: false,
            force_stopped: false,
            exited_pending_reconciliation: false,
            leader_pid: None,
            leader_starttime: None,
            pidfd: None,
            observed_group_pids: HashSet::new(),
            cancel_monitor_write: None,
            cancel_log_readers_tx: None,
            health: None,
            cancel_health_probe_tx: None,
            sigterm_tx,
            sigterm_rx,
            done_tx,
            done_rx,
        }));
        let dto = record.lock().await.to_dto();
        self.inner.runs.lock().await.insert(
            run_id,
            ActiveRunEntry {
                service_id: service_id_str,
                record,
            },
        );
        self.inner.active_run_count.fetch_add(1, Ordering::SeqCst);
        dto
    }

    pub async fn stop_service(&self, run_id: Uuid) -> Result<ServiceRunDto, SupervisorError> {
        self.ensure_profile_owner()?;
        let run_id_str = run_id.to_string();
        let run_lock = self.lookup_active_or_classify(&run_id_str).await?;

        let (mut deadline, mut pending_reconciliation, mut sigterm_rx, mut done_rx) =
            match self.begin_graceful_stop(&run_lock).await? {
                GracefulStopStart::AlreadyTerminal(dto) => return Ok(dto),
                GracefulStopStart::Active {
                    deadline,
                    pending_reconciliation,
                    sigterm_rx,
                    done_rx,
                } => (deadline, pending_reconciliation, sigterm_rx, done_rx),
            };

        if deadline.is_none() && !pending_reconciliation {
            let wait_limit = tokio::time::Instant::now() + self.inner.stop_grace_timeout;
            loop {
                {
                    let record = run_lock.lock().await;
                    if !record.state.is_active() {
                        return Ok(record.to_dto());
                    }
                    if record.stop_signal_failed {
                        return Err(SupervisorError::StopFailed);
                    }
                    if record.exited_pending_reconciliation {
                        pending_reconciliation = true;
                        break;
                    }
                    if record.graceful_stop_deadline.is_some() {
                        deadline = record.graceful_stop_deadline;
                        break;
                    }
                }
                if tokio::time::timeout_at(wait_limit, sigterm_rx.changed())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }

        if let Some(deadline) = deadline {
            if tokio::time::timeout_at(deadline, done_rx.wait_for(|&done| done))
                .await
                .is_err()
            {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !remaining.is_zero() {
                    tokio::time::sleep(remaining).await;
                }
            }
        } else if pending_reconciliation {
            let _ =
                tokio::time::timeout(PENDING_RECONCILIATION_WAIT, done_rx.wait_for(|&done| done))
                    .await;
        }

        refresh_escaped_warning_unlocked(&run_lock, self.inner.proc_root()).await;
        let record = run_lock.lock().await;
        Ok(record.to_dto())
    }

    pub async fn prepare_force_stop(
        &self,
        run_id: Uuid,
    ) -> Result<ForceStopTarget, SupervisorError> {
        self.ensure_profile_owner()?;
        let run_id_str = run_id.to_string();
        let run_lock = self.lookup_active_or_classify(&run_id_str).await?;
        let record = run_lock.lock().await;
        if !record.state.is_active() {
            return Err(SupervisorError::ServiceNotRunning);
        }
        if !record.is_force_stop_ready(tokio::time::Instant::now()) {
            return Err(SupervisorError::ForceStopNotReady);
        }
        self.inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .insert(run_id_str.clone(), record.service_id.clone());
        Ok(ForceStopTarget {
            run_id: run_id_str,
            service_id: record.service_id.clone(),
            service_name: record.service_name.clone(),
            project_name: record.project_name.clone(),
        })
    }

    pub async fn commit_force_stop(
        &self,
        target: &ForceStopTarget,
    ) -> Result<ForceStopResult, SupervisorError> {
        self.ensure_profile_owner()?;
        if Uuid::parse_str(&target.run_id).is_err() || Uuid::parse_str(&target.service_id).is_err()
        {
            return Err(SupervisorError::RunNotFound);
        }

        let was_prepared = self
            .inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .contains_pair(&target.run_id, &target.service_id);

        let maybe_run_lock = self
            .inner
            .runs
            .lock()
            .await
            .get(&target.run_id)
            .map(|entry| Arc::clone(&entry.record));
        if let Some(run_lock) = maybe_run_lock {
            let (mut done_rx, sigkill_sent) = {
                let mut record = run_lock.lock().await;
                if record.run_id != target.run_id || record.service_id != target.service_id {
                    return Err(SupervisorError::RunNotFound);
                }
                if !record.state.is_active() {
                    if !was_prepared {
                        return Err(SupervisorError::ServiceNotRunning);
                    }
                    self.inner
                        .eligible_force_stop_runs
                        .lock()
                        .unwrap()
                        .remove_pair(&target.run_id, &target.service_id);
                    return match record.state {
                        ServiceRunState::Exited | ServiceRunState::Failed
                            if !record.force_stopped =>
                        {
                            Ok(ForceStopResult::AlreadyExited {
                                run: record.to_dto(),
                            })
                        }
                        _ => Err(SupervisorError::ServiceNotRunning),
                    };
                }
                if !was_prepared || !record.is_force_stop_ready(tokio::time::Instant::now()) {
                    return Err(SupervisorError::ForceStopNotReady);
                }
                let Some(pidfd) = record.pidfd.clone() else {
                    return Err(SupervisorError::ServiceNotRunning);
                };
                match self.send_group_signal(&pidfd, libc::SIGKILL) {
                    Ok(()) => {
                        record.force_stopped = true;
                        record.stop_signal_failed = false;
                        record.outcome_reason = Some("sigkill_sent_cleanup_pending".to_owned());
                        self.inner
                            .eligible_force_stop_runs
                            .lock()
                            .unwrap()
                            .remove_pair(&target.run_id, &target.service_id);
                        (record.done_rx.clone(), true)
                    }
                    Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                        record.exited_pending_reconciliation = true;
                        record.stop_signal_failed = false;
                        record.outcome_reason = Some("exited_pending_reconciliation".to_owned());
                        self.inner
                            .eligible_force_stop_runs
                            .lock()
                            .unwrap()
                            .remove_pair(&target.run_id, &target.service_id);
                        (record.done_rx.clone(), false)
                    }
                    Err(_) => {
                        return Err(SupervisorError::StopFailed);
                    }
                }
            };

            if sigkill_sent {
                let _ = sqlx::query(
                    "UPDATE service_runs
                     SET outcome_reason = ?
                     WHERE id = ? AND state = 'stopping'",
                )
                .bind("sigkill_sent_cleanup_pending")
                .bind(&target.run_id)
                .execute(&self.inner.pool)
                .await;
            }

            let _ =
                tokio::time::timeout(FORCE_STOP_WAIT_TIMEOUT, done_rx.wait_for(|&done| done)).await;
            refresh_escaped_warning_unlocked(&run_lock, self.inner.proc_root()).await;
            let dto = run_lock.lock().await.to_dto();
            return if sigkill_sent {
                if dto.state.is_active() {
                    Ok(ForceStopResult::SignalSent { run: dto })
                } else {
                    Ok(ForceStopResult::Forced { run: dto })
                }
            } else {
                Ok(ForceStopResult::AlreadyExited { run: dto })
            };
        }

        if let Some(unflushed) = self
            .inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .get(&target.run_id)
            .cloned()
        {
            if unflushed.service_id != target.service_id {
                return Err(SupervisorError::RunNotFound);
            }
            if !was_prepared {
                return Err(SupervisorError::ServiceNotRunning);
            }
            self.inner
                .eligible_force_stop_runs
                .lock()
                .unwrap()
                .remove_pair(&target.run_id, &target.service_id);
            return match unflushed.state {
                ServiceRunState::Exited | ServiceRunState::Failed
                    if unflushed.outcome_reason.as_deref() != Some("force_stopped") =>
                {
                    Ok(ForceStopResult::AlreadyExited { run: unflushed })
                }
                _ => Err(SupervisorError::ServiceNotRunning),
            };
        }

        let row: Option<StoredRunRow> = sqlx::query_as(
            "SELECT id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason
             FROM service_runs
             WHERE id = ?",
        )
        .bind(&target.run_id)
        .fetch_optional(&self.inner.pool)
        .await?;

        let Some(row) = row else {
            return Err(SupervisorError::RunNotFound);
        };
        if row.service_id != target.service_id {
            return Err(SupervisorError::RunNotFound);
        }
        if !was_prepared {
            return Err(SupervisorError::ServiceNotRunning);
        }
        self.inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .remove_pair(&target.run_id, &target.service_id);

        let state = ServiceRunState::from_db(&row.state);
        if !matches!(state, ServiceRunState::Exited | ServiceRunState::Failed)
            || row.outcome_reason.as_deref() == Some("force_stopped")
        {
            return Err(SupervisorError::ServiceNotRunning);
        }
        let escaped_descendants_warning = self
            .inner
            .escaped_warnings
            .lock()
            .unwrap()
            .contains_run(&row.id);
        Ok(ForceStopResult::AlreadyExited {
            run: ServiceRunDto {
                run_id: row.id,
                service_id: row.service_id,
                state,
                started_at: row.started_at,
                ended_at: row.ended_at,
                exit_code: row.exit_code.and_then(|code| i32::try_from(code).ok()),
                signal: row.signal,
                outcome_reason: row.outcome_reason,
                force_stop_available: false,
                stop_retry_available: false,
                escaped_descendants_warning,
                health: None,
            },
        })
    }

    pub async fn list_runs(&self) -> Result<ServiceRunList, SupervisorError> {
        if self.inner.available {
            self.inner.observer_lease.refresh();
        }
        self.flush_terminal_runs().await;

        let recent_rows: Vec<StoredRunRow> = sqlx::query_as(
            "SELECT id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason
             FROM service_runs
             ORDER BY started_at DESC, id DESC
             LIMIT ?",
        )
        .bind(RECENT_RUNS_LIMIT)
        .fetch_all(&self.inner.pool)
        .await?;

        let active_rows: Vec<StoredRunRow> = sqlx::query_as(
            "SELECT id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason
             FROM service_runs
             WHERE state IN ('starting', 'running', 'stopping')
             ORDER BY started_at DESC, id DESC",
        )
        .fetch_all(&self.inner.pool)
        .await?;

        let active_snapshots: HashMap<String, ServiceRunDto> = {
            let runs = self.inner.runs.lock().await;
            let locks: Vec<(String, Arc<AsyncMutex<RunRecord>>)> = runs
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(&v.record)))
                .collect();
            drop(runs);
            let mut map = HashMap::with_capacity(locks.len());
            for (run_id, lock) in locks {
                let record = lock.lock().await;
                map.insert(run_id, record.to_dto());
            }
            map
        };

        let unflushed = self.inner.unflushed_terminal_runs.lock().unwrap().clone();
        let escaped_warnings = self.inner.escaped_warnings.lock().unwrap().snapshot_runs();

        let mut by_id: HashMap<String, ServiceRunDto> = HashMap::new();
        for row in recent_rows.into_iter().chain(active_rows) {
            let run_id = row.id.clone();
            if by_id.contains_key(&run_id) {
                continue;
            }
            let dto = if let Some(live) = active_snapshots.get(&run_id) {
                live.clone()
            } else if let Some(terminal) = unflushed.get(&run_id) {
                terminal.clone()
            } else {
                ServiceRunDto {
                    escaped_descendants_warning: escaped_warnings.contains(&run_id),
                    run_id,
                    service_id: row.service_id,
                    state: ServiceRunState::from_db(&row.state),
                    started_at: row.started_at,
                    ended_at: row.ended_at,
                    exit_code: row.exit_code.and_then(|code| i32::try_from(code).ok()),
                    signal: row.signal,
                    outcome_reason: row.outcome_reason,
                    force_stop_available: false,
                    stop_retry_available: false,
                    health: None,
                }
            };
            by_id.insert(dto.run_id.clone(), dto);
        }

        for (run_id, live) in active_snapshots {
            by_id.insert(run_id, live);
        }
        for (run_id, terminal) in unflushed {
            by_id.insert(run_id, terminal);
        }

        let mut runs: Vec<ServiceRunDto> = by_id.into_values().collect();
        runs.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.run_id.cmp(&a.run_id))
        });

        Ok(ServiceRunList {
            runs,
            supervisor_available: self.inner.available,
            supervisor_issue: self.inner.issue.clone(),
        })
    }

    pub async fn stop_all_on_shutdown(&self) -> bool {
        let active_locks: Vec<Arc<AsyncMutex<RunRecord>>> = {
            let runs = self.inner.runs.lock().await;
            runs.values()
                .map(|entry| Arc::clone(&entry.record))
                .collect()
        };
        if active_locks.is_empty() {
            self.flush_terminal_runs().await;
            self.clear_ephemeral_shutdown_state();
            return true;
        }

        let mut waiters = Vec::with_capacity(active_locks.len());
        let mut max_deadline: Option<tokio::time::Instant> = None;
        for run_lock in &active_locks {
            if let Some((deadline, done_rx)) = self.begin_graceful_stop_for_shutdown(run_lock).await
            {
                if let Some(deadline) = deadline {
                    max_deadline = Some(max_deadline.map_or(deadline, |cur| cur.max(deadline)));
                }
                waiters.push(done_rx);
            }
        }

        let wait_all = async {
            for mut done_rx in waiters {
                let _ = done_rx.wait_for(|&done| done).await;
            }
        };
        if tokio::time::timeout(self.inner.stop_grace_timeout, wait_all)
            .await
            .is_err()
            && let Some(deadline) = max_deadline
        {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if !remaining.is_zero() {
                tokio::time::sleep(remaining).await;
            }
        }

        let mut all_finished = true;
        for run_lock in active_locks {
            refresh_escaped_warning_unlocked(&run_lock, self.inner.proc_root()).await;
            let record = run_lock.lock().await;
            if record.state.is_active() {
                all_finished = false;
            }
        }
        if self.has_active_runs() {
            all_finished = false;
        }
        self.flush_terminal_runs().await;
        if all_finished {
            self.clear_ephemeral_shutdown_state();
        }
        all_finished
    }

    pub async fn leave_running_on_exit(&self) -> Result<(), SupervisorError> {
        let mut runs = self.inner.runs.lock().await;
        let run_ids: Vec<String> = runs.keys().cloned().collect();
        if run_ids.is_empty() {
            drop(runs);
            self.flush_terminal_runs().await;
            self.clear_ephemeral_shutdown_state();
            return Ok(());
        }

        let mut tx = self.inner.pool.begin().await?;
        let mut ended_timestamps: HashMap<String, Option<String>> =
            HashMap::with_capacity(run_ids.len());
        for run_id in &run_ids {
            let ended_at: Option<String> = sqlx::query_scalar(
                "UPDATE service_runs
                 SET state = 'unknown',
                     ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                     outcome_reason = 'left_running_on_exit'
                 WHERE id = ? AND state IN ('starting', 'running', 'stopping')
                 RETURNING ended_at",
            )
            .bind(run_id)
            .fetch_optional(&mut *tx)
            .await?;
            ended_timestamps.insert(run_id.clone(), ended_at);
        }
        tx.commit().await?;

        // Only relinquish in-memory ownership and close pidfds after SQLite commits `unknown`.
        let drained: Vec<(String, ActiveRunEntry)> = runs.drain().collect();
        self.inner.active_run_count.store(0, Ordering::SeqCst);
        drop(runs);

        for (run_id, entry) in drained {
            let mut record = entry.record.lock().await;
            if !record.state.is_active() {
                continue;
            }
            if let Some(Some(ended_at)) = ended_timestamps.remove(&run_id) {
                record.state = ServiceRunState::Unknown;
                record.outcome_reason = Some("left_running_on_exit".to_owned());
                record.ended_at = Some(ended_at);
            }
            record.graceful_stop_deadline = None;
            record.cancel_health_probe();
            if let Some(cancel_logs) = record.cancel_log_readers_tx.take() {
                let _ = cancel_logs.send(true);
            }
            record.cancel_monitor_write.take();
            record.notify_sigterm_progress();
            let _ = record.done_tx.send(true);
        }
        self.flush_terminal_runs().await;
        self.clear_ephemeral_shutdown_state();
        Ok(())
    }

    fn clear_ephemeral_shutdown_state(&self) {
        self.inner.unflushed_terminal_runs.lock().unwrap().clear();
        self.inner.eligible_force_stop_runs.lock().unwrap().clear();
        self.inner.escaped_warnings.lock().unwrap().clear();
        self.inner.logs.clear_all();
        self.inner
            .service_locks
            .lock()
            .unwrap()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        self.inner
            .project_locks
            .lock()
            .unwrap()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
    }

    fn purge_services_internal(&self, service_ids: &HashSet<String>) {
        if service_ids.is_empty() {
            return;
        }
        self.inner.logs.purge_services(service_ids);
        self.inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .retain(|_, dto| !service_ids.contains(&dto.service_id));
        self.inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .purge_services(service_ids);
        self.inner
            .escaped_warnings
            .lock()
            .unwrap()
            .purge_services(service_ids);
        let mut service_locks = self.inner.service_locks.lock().unwrap();
        for id in service_ids {
            service_locks.remove(id);
        }
    }

    pub fn purge_service_logs(&self, service_id: Uuid) {
        let ids = HashSet::from([service_id.to_string()]);
        self.purge_services_internal(&ids);
    }

    pub fn purge_project_logs(&self, service_ids: &[Uuid]) {
        let ids: HashSet<String> = service_ids.iter().map(Uuid::to_string).collect();
        self.purge_services_internal(&ids);
    }

    pub fn purge_project_state(&self, project_id: Uuid, service_ids: &[Uuid]) {
        self.purge_project_logs(service_ids);
        self.inner
            .project_locks
            .lock()
            .unwrap()
            .remove(&project_id.to_string());
    }

    pub fn cancel_force_stop(&self, target: &ForceStopTarget) {
        self.inner
            .eligible_force_stop_runs
            .lock()
            .unwrap()
            .remove_pair(&target.run_id, &target.service_id);
    }

    pub async fn get_run_logs(
        &self,
        run_id: Uuid,
        cursor: LogQueryCursor,
    ) -> Result<ServiceRunLogsDto, SupervisorError> {
        let run_id_str = run_id.to_string();
        if self.inner.available
            && let Some(buffer) = self.inner.logs.get_buffer(&run_id_str)
        {
            return Ok(buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .query(cursor));
        }

        if let Some(unflushed) = self
            .inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .get(&run_id_str)
            .cloned()
        {
            let reason = if !self.inner.available {
                LogUnavailableReason::SupervisorUnavailable
            } else if unflushed.outcome_reason.as_deref() == Some("left_running_on_exit") {
                LogUnavailableReason::LeftRunning
            } else if self.inner.logs.was_evicted(&run_id_str) {
                LogUnavailableReason::Evicted
            } else {
                LogUnavailableReason::PreviousSession
            };
            return Ok(ServiceRunLogsDto::unavailable(
                unflushed.service_id,
                run_id_str,
                reason,
            ));
        }

        let stored: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT service_id, outcome_reason FROM service_runs WHERE id = ?")
                .bind(&run_id_str)
                .fetch_optional(&self.inner.pool)
                .await?;

        let Some((service_id, outcome_reason)) = stored else {
            return Err(SupervisorError::RunNotFound);
        };

        let reason = if !self.inner.available {
            LogUnavailableReason::SupervisorUnavailable
        } else if outcome_reason.as_deref() == Some("left_running_on_exit") {
            LogUnavailableReason::LeftRunning
        } else if self.inner.logs.was_evicted(&run_id_str) {
            LogUnavailableReason::Evicted
        } else {
            LogUnavailableReason::PreviousSession
        };

        Ok(ServiceRunLogsDto::unavailable(
            service_id, run_id_str, reason,
        ))
    }

    fn send_group_signal(&self, pidfd: &PidFd, signal: libc::c_int) -> io::Result<()> {
        #[cfg(test)]
        {
            if signal == libc::SIGTERM {
                self.inner.test_sigterm_sends.fetch_add(1, Ordering::SeqCst);
            } else if signal == libc::SIGKILL {
                self.inner.test_sigkill_sends.fetch_add(1, Ordering::SeqCst);
            }
            let mut injected = self.inner.test_signal_error.lock().unwrap();
            if let Some((target_signal, errno)) = *injected
                && target_signal == signal
            {
                *injected = None;
                return Err(io::Error::from_raw_os_error(errno));
            }
        }
        pidfd.send_signal_process_group(signal)
    }

    async fn apply_post_release_sigkill(
        &self,
        run_id: &str,
        run_record: &Arc<AsyncMutex<RunRecord>>,
        pidfd: &Arc<PidFd>,
        after_release_init: Option<PostReleaseInit>,
        failure_outcome_reason: &str,
    ) -> watch::Receiver<bool> {
        enum RollbackDbUpdate {
            StoppingWithReason(String),
            StoppingOnly,
            None,
        }

        let early_done_rx = {
            let mut record = run_record.lock().await;
            if let Some(init) = after_release_init {
                record.leader_pid = Some(init.leader_pid);
                record.leader_starttime = Some(init.leader_starttime);
                record.pidfd = Some(Arc::clone(pidfd));
                insert_observed_group_pid(
                    &mut record.observed_group_pids,
                    (init.leader_pid, init.leader_starttime),
                );
                if let Some(shim_st) = init.shim_starttime {
                    insert_observed_group_pid(
                        &mut record.observed_group_pids,
                        (init.shim_pid, shim_st),
                    );
                }
                record.cancel_monitor_write = Some(init.cancel_write);
            }
            if !record.state.is_active()
                || record.force_stopped
                || record.exited_pending_reconciliation
            {
                Some(record.done_rx.clone())
            } else {
                record.state = ServiceRunState::Stopping;
                record.cancel_health_probe();
                None
            }
        };
        if let Some(done_rx) = early_done_rx {
            return done_rx;
        }

        refresh_escaped_warning_unlocked(run_record, self.inner.proc_root()).await;

        let (db_update, done_rx) = {
            let mut record = run_record.lock().await;
            if !record.state.is_active()
                || record.force_stopped
                || record.exited_pending_reconciliation
            {
                (RollbackDbUpdate::None, record.done_rx.clone())
            } else {
                let sigkill_result = self.send_group_signal(pidfd, libc::SIGKILL);
                let db_update = match sigkill_result {
                    Ok(()) => {
                        record.force_stopped = true;
                        record.pending_stop = false;
                        record.stop_signal_failed = false;
                        record.exited_pending_reconciliation = false;
                        record.graceful_stop_deadline = None;
                        record.outcome_reason = Some("sigkill_sent_cleanup_pending".to_owned());
                        self.inner
                            .eligible_force_stop_runs
                            .lock()
                            .unwrap()
                            .remove_pair(&record.run_id, &record.service_id);
                        record.notify_sigterm_progress();
                        RollbackDbUpdate::StoppingWithReason(
                            "sigkill_sent_cleanup_pending".to_owned(),
                        )
                    }
                    Err(ref sig_err) if sig_err.raw_os_error() == Some(libc::ESRCH) => {
                        record.force_stopped = false;
                        record.pending_stop = false;
                        record.stop_signal_failed = false;
                        record.exited_pending_reconciliation = true;
                        record.graceful_stop_deadline = None;
                        record.outcome_reason = Some("exited_pending_reconciliation".to_owned());
                        self.inner
                            .eligible_force_stop_runs
                            .lock()
                            .unwrap()
                            .remove_pair(&record.run_id, &record.service_id);
                        record.notify_sigterm_progress();
                        RollbackDbUpdate::StoppingWithReason(
                            "exited_pending_reconciliation".to_owned(),
                        )
                    }
                    Err(_) if record.sigterm_sent => {
                        record.stop_signal_failed = false;
                        record.notify_sigterm_progress();
                        RollbackDbUpdate::StoppingOnly
                    }
                    Err(_) => {
                        record.force_stopped = false;
                        record.pending_stop = false;
                        record.stop_signal_failed = true;
                        record.exited_pending_reconciliation = false;
                        record.graceful_stop_deadline = None;
                        record.outcome_reason = Some(failure_outcome_reason.to_owned());
                        record.notify_sigterm_progress();
                        RollbackDbUpdate::StoppingWithReason(failure_outcome_reason.to_owned())
                    }
                };
                (db_update, record.done_rx.clone())
            }
        };

        match db_update {
            RollbackDbUpdate::StoppingWithReason(reason) => {
                let _ = sqlx::query(
                    "UPDATE service_runs
                     SET state = 'stopping', outcome_reason = ?
                     WHERE id = ? AND state IN ('starting', 'running', 'stopping')",
                )
                .bind(reason)
                .bind(run_id)
                .execute(&self.inner.pool)
                .await;
            }
            RollbackDbUpdate::StoppingOnly => {
                let _ = sqlx::query(
                    "UPDATE service_runs
                     SET state = 'stopping'
                     WHERE id = ? AND state IN ('starting', 'running')",
                )
                .bind(run_id)
                .execute(&self.inner.pool)
                .await;
            }
            RollbackDbUpdate::None => {}
        }
        done_rx
    }

    fn apply_sigterm_attempt(
        &self,
        record: &mut RunRecord,
        pidfd: &PidFd,
    ) -> Result<(), SupervisorError> {
        if record.sigterm_sent || record.force_stopped || record.exited_pending_reconciliation {
            return Ok(());
        }
        match self.send_group_signal(pidfd, libc::SIGTERM) {
            Ok(()) => {
                record.sigterm_sent = true;
                record.stop_signal_failed = false;
                record.outcome_reason = Some("stopped".to_owned());
                record.graceful_stop_deadline =
                    Some(tokio::time::Instant::now() + self.inner.stop_grace_timeout);
                record.notify_sigterm_progress();
                Ok(())
            }
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                record.sigterm_sent = false;
                record.stop_signal_failed = false;
                record.exited_pending_reconciliation = true;
                record.graceful_stop_deadline = None;
                record.outcome_reason = Some("exited_pending_reconciliation".to_owned());
                record.notify_sigterm_progress();
                Ok(())
            }
            Err(_) => {
                record.sigterm_sent = false;
                record.stop_signal_failed = true;
                record.graceful_stop_deadline = None;
                if record.outcome_reason.as_deref() != Some("post_exec_db_and_signal_failed") {
                    record.outcome_reason = Some("stop_signal_failed".to_owned());
                }
                record.notify_sigterm_progress();
                Err(SupervisorError::StopFailed)
            }
        }
    }

    async fn begin_graceful_stop(
        &self,
        run_lock: &Arc<AsyncMutex<RunRecord>>,
    ) -> Result<GracefulStopStart, SupervisorError> {
        let (run_id, need_db_stopping, has_pidfd) = {
            let record = run_lock.lock().await;
            if !record.state.is_active() {
                return Err(SupervisorError::ServiceNotRunning);
            }
            (
                record.run_id.clone(),
                record.state != ServiceRunState::Stopping,
                record.pidfd.is_some(),
            )
        };

        if need_db_stopping {
            sqlx::query(
                "UPDATE service_runs SET state = 'stopping' WHERE id = ? AND state IN ('starting', 'running')",
            )
            .bind(&run_id)
            .execute(&self.inner.pool)
            .await?;
        }
        if has_pidfd {
            refresh_escaped_warning_unlocked(run_lock, self.inner.proc_root()).await;
        }

        let mut record = run_lock.lock().await;
        if !record.state.is_active() {
            if matches!(
                record.state,
                ServiceRunState::Exited | ServiceRunState::Failed
            ) {
                return Ok(GracefulStopStart::AlreadyTerminal(record.to_dto()));
            }
            return Err(SupervisorError::ServiceNotRunning);
        }
        record.state = ServiceRunState::Stopping;
        record.cancel_health_probe();
        if let Some(pidfd) = record.pidfd.clone() {
            record.pending_stop = false;
            self.apply_sigterm_attempt(&mut record, &pidfd)?;
        } else {
            record.pending_stop = true;
            record.stop_signal_failed = false;
        }
        Ok(GracefulStopStart::Active {
            deadline: record.graceful_stop_deadline,
            pending_reconciliation: record.exited_pending_reconciliation,
            sigterm_rx: record.sigterm_rx.clone(),
            done_rx: record.done_rx.clone(),
        })
    }

    async fn begin_graceful_stop_for_shutdown(
        &self,
        run_lock: &Arc<AsyncMutex<RunRecord>>,
    ) -> Option<(Option<tokio::time::Instant>, watch::Receiver<bool>)> {
        let (run_id, need_db_stopping, has_pidfd) = {
            let record = run_lock.lock().await;
            if !record.state.is_active() {
                return None;
            }
            (
                record.run_id.clone(),
                record.state != ServiceRunState::Stopping,
                record.pidfd.is_some(),
            )
        };

        if need_db_stopping {
            let _ = sqlx::query(
                "UPDATE service_runs SET state = 'stopping' WHERE id = ? AND state IN ('starting', 'running')",
            )
            .bind(&run_id)
            .execute(&self.inner.pool)
            .await;
        }
        if has_pidfd {
            refresh_escaped_warning_unlocked(run_lock, self.inner.proc_root()).await;
        }

        let mut record = run_lock.lock().await;
        if !record.state.is_active() {
            return None;
        }
        record.state = ServiceRunState::Stopping;
        record.cancel_health_probe();
        if let Some(pidfd) = record.pidfd.clone() {
            record.pending_stop = false;
            let _ = self.apply_sigterm_attempt(&mut record, &pidfd);
        } else {
            record.pending_stop = true;
            record.stop_signal_failed = false;
        }
        Some((record.graceful_stop_deadline, record.done_rx.clone()))
    }

    async fn lookup_active_or_classify(
        &self,
        run_id: &str,
    ) -> Result<Arc<AsyncMutex<RunRecord>>, SupervisorError> {
        if let Some(lock) = self
            .inner
            .runs
            .lock()
            .await
            .get(run_id)
            .map(|entry| Arc::clone(&entry.record))
        {
            return Ok(lock);
        }
        let exists: Option<String> =
            sqlx::query_scalar("SELECT state FROM service_runs WHERE id = ?")
                .bind(run_id)
                .fetch_optional(&self.inner.pool)
                .await?;
        if exists.is_some() {
            Err(SupervisorError::ServiceNotRunning)
        } else {
            Err(SupervisorError::RunNotFound)
        }
    }

    pub async fn active_owned_runs(&self) -> Vec<ActiveOwnedServiceRun> {
        let locks: Vec<Arc<AsyncMutex<RunRecord>>> = {
            let runs = self.inner.runs.lock().await;
            runs.values()
                .map(|entry| Arc::clone(&entry.record))
                .collect()
        };
        let mut active = Vec::new();
        for lock in locks {
            let record = lock.lock().await;
            if !record.state.is_active() {
                continue;
            }
            active.push(ActiveOwnedServiceRun {
                service_name: record.service_name.clone(),
                project_name: record.project_name.clone(),
                leader_pid: record.leader_pid,
                leader_starttime: record.leader_starttime,
                known_pids: record.observed_group_pids.clone(),
            });
        }
        active
    }

    pub async fn find_owned_process(&self, pid: u32, starttime: u64) -> Option<(String, String)> {
        let locks: Vec<Arc<AsyncMutex<RunRecord>>> = {
            let runs = self.inner.runs.lock().await;
            runs.values()
                .map(|entry| Arc::clone(&entry.record))
                .collect()
        };
        for lock in locks {
            let record = lock.lock().await;
            if !record.state.is_active() {
                continue;
            }
            let is_leader =
                record.leader_pid == Some(pid) && record.leader_starttime == Some(starttime);
            if is_leader || record.observed_group_pids.contains(&(pid, starttime)) {
                return Some((record.service_name.clone(), record.project_name.clone()));
            }
        }
        None
    }

    async fn has_active_run_for_service(&self, service_id: &str) -> bool {
        let locks: Vec<Arc<AsyncMutex<RunRecord>>> = {
            let runs = self.inner.runs.lock().await;
            runs.values()
                .filter(|entry| entry.service_id == service_id)
                .map(|entry| Arc::clone(&entry.record))
                .collect()
        };
        for lock in locks {
            let record = lock.lock().await;
            if record.service_id == service_id && record.state.is_active() {
                return true;
            }
        }
        false
    }

    fn project_lock(&self, project_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.inner.project_locks.lock().unwrap();
        if locks.len() >= MAX_IDLE_LOCKS_BEFORE_PRUNE && !locks.contains_key(project_id) {
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        Arc::clone(
            locks
                .entry(project_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn service_lock(&self, service_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.inner.service_locks.lock().unwrap();
        if locks.len() >= MAX_IDLE_LOCKS_BEFORE_PRUNE && !locks.contains_key(service_id) {
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        Arc::clone(
            locks
                .entry(service_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    async fn flush_terminal_runs(&self) {
        let pending: Vec<ServiceRunDto> = self
            .inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for dto in pending {
            let res = sqlx::query_scalar::<_, Option<String>>(
                "UPDATE service_runs
                 SET state = ?,
                     ended_at = COALESCE(ended_at, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                     exit_code = ?,
                     signal = ?,
                     outcome_reason = ?
                 WHERE id = ? AND state IN ('starting', 'running', 'stopping')
                 RETURNING ended_at",
            )
            .bind(dto.state.as_str())
            .bind(&dto.ended_at)
            .bind(dto.exit_code.map(i64::from))
            .bind(&dto.signal)
            .bind(&dto.outcome_reason)
            .bind(&dto.run_id)
            .fetch_optional(&self.inner.pool)
            .await;
            if res.is_ok() {
                self.inner
                    .unflushed_terminal_runs
                    .lock()
                    .unwrap()
                    .remove(&dto.run_id);
            }
        }
    }

    async fn record_spawn_failure(&self, run_id: &str, run_record: &Arc<AsyncMutex<RunRecord>>) {
        let ended_at: Option<String> = sqlx::query_scalar(
            "UPDATE service_runs
             SET state = 'failed',
                 ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 outcome_reason = 'spawn_failed'
             WHERE id = ? AND state IN ('starting', 'running', 'stopping')
             RETURNING ended_at",
        )
        .bind(run_id)
        .fetch_optional(&self.inner.pool)
        .await
        .ok()
        .flatten();

        let persisted = ended_at.is_some();
        let fallback_ended_at = ended_at.unwrap_or_else(utc_now_rfc3339);
        let done_tx = {
            let mut record = run_record.lock().await;
            record.state = ServiceRunState::Failed;
            record.ended_at = Some(fallback_ended_at);
            record.outcome_reason = Some("spawn_failed".to_owned());
            record.graceful_stop_deadline = None;
            record.cancel_health_probe();
            if !persisted {
                self.inner
                    .unflushed_terminal_runs
                    .lock()
                    .unwrap()
                    .insert(run_id.to_owned(), record.to_dto());
            }
            record.notify_sigterm_progress();
            record.done_tx.clone()
        };

        self.inner.logs.mark_terminal(run_id);
        if self.inner.runs.lock().await.remove(run_id).is_some() {
            self.inner.active_run_count.fetch_sub(1, Ordering::SeqCst);
        }
        let _ = done_tx.send(true);
    }
}

async fn drain_and_join_log_readers(
    cancel_log_readers_tx: &watch::Sender<bool>,
    mut stdout_handle: tokio::task::JoinHandle<()>,
    mut stderr_handle: tokio::task::JoinHandle<()>,
) {
    let drained = tokio::time::timeout(logs::LOG_POST_EXIT_DRAIN_TIMEOUT, async {
        let _ = (&mut stdout_handle).await;
        let _ = (&mut stderr_handle).await;
    })
    .await
    .is_ok();

    if !drained {
        let _ = cancel_log_readers_tx.send(true);
        let _ = stdout_handle.await;
        let _ = stderr_handle.await;
    }
}

async fn monitor_run(
    inner: Arc<SupervisorInner>,
    run_record: Arc<AsyncMutex<RunRecord>>,
    target: MonitorTarget,
) {
    let MonitorTarget {
        status_read,
        expect_leader_status,
        pidfd,
        cancel_read,
        leader_pid,
        leader_starttime,
        cancel_log_readers_tx,
        cancel_health_probe_tx,
        stdout_reader_handle,
        stderr_reader_handle,
    } = target;
    let stop_health_probe = || {
        if let Some(ref tx) = cancel_health_probe_tx {
            let _ = tx.send(true);
        }
    };
    let cancel_read = Arc::new(cancel_read);
    let pidfd_for_poll = Arc::clone(&pidfd);
    let cancel_for_poll = Arc::clone(&cancel_read);
    let exited = tokio::task::spawn_blocking(move || {
        poll_pidfd_until_exit_or_cancel(pidfd_for_poll.as_fd(), cancel_for_poll.as_fd())
    })
    .await
    .unwrap_or(false);

    if !exited {
        stop_health_probe();
        let _ = cancel_log_readers_tx.send(true);
        drop(status_read);
        return;
    }

    // Scan `/proc` off-thread as soon as the leader exits so any `setsid()` descendants parented to
    // the leader or per-run shim are captured before exiting without blocking Tokio async workers.
    {
        let record = run_record.lock().await;
        if record.state == ServiceRunState::Unknown {
            stop_health_probe();
            let _ = cancel_log_readers_tx.send(true);
            drop(status_read);
            return;
        }
    }
    refresh_escaped_warning_unlocked(&run_record, inner.proc_root()).await;

    // Retain `held_status_read` until group liveness is verified empty AND bounded post-exit
    // log draining completes so the shim never sees `POLLERR` while outliving group children log.
    let (leader_exit, held_status_read) = match (status_read, expect_leader_status) {
        (Some(status_read), true) => tokio::task::spawn_blocking(move || {
            let mut frame = [0u8; STATUS_FRAME_LEN];
            if read_exact_with_timeout(
                status_read.as_fd(),
                &mut frame,
                DEFAULT_LEADER_STATUS_TIMEOUT,
            )
            .is_err()
            {
                return (LeaderExit::Missing, Some(status_read));
            }
            let exit = match decode_status_frame(&frame) {
                (TAG_LEADER_EXITED, code, _) => LeaderExit::Exited(code),
                (TAG_LEADER_SIGNALED, sig, _) => LeaderExit::Signaled(sig),
                _ => LeaderExit::Missing,
            };
            (exit, Some(status_read))
        })
        .await
        .unwrap_or((LeaderExit::Missing, None)),
        (held, false) => (LeaderExit::Missing, held),
        (None, true) => (LeaderExit::Missing, None),
    };

    loop {
        let mut observed_snapshot = {
            let record = run_record.lock().await;
            if record.state == ServiceRunState::Unknown || record.cancel_monitor_write.is_none() {
                stop_health_probe();
                let _ = cancel_log_readers_tx.send(true);
                drop(held_status_read);
                return;
            }
            record.observed_group_pids.clone()
        };

        #[cfg(test)]
        let override_liveness = *inner.test_liveness_override.lock().unwrap();
        #[cfg(not(test))]
        let override_liveness: Option<GroupLiveness> = None;

        let (inspection, next_observed) = if let Some(liveness) = override_liveness {
            (
                GroupInspection {
                    liveness,
                    live_member: None,
                    escaped_descendants: Vec::new(),
                    dead_group_members: 0,
                },
                observed_snapshot,
            )
        } else {
            #[cfg(test)]
            inner.test_proc_group_scans.fetch_add(1, Ordering::SeqCst);
            let proc_root = inner.proc_root();
            let pidfd_for_scan = Arc::clone(&pidfd);
            match tokio::task::spawn_blocking(move || {
                let inspection = check_process_group_liveness(
                    &pidfd_for_scan,
                    &proc_root,
                    leader_pid,
                    leader_starttime,
                    &mut observed_snapshot,
                );
                (inspection, observed_snapshot)
            })
            .await
            {
                Ok(pair) => pair,
                Err(_) => (
                    GroupInspection {
                        liveness: GroupLiveness::Uncertain,
                        live_member: None,
                        escaped_descendants: Vec::new(),
                        dead_group_members: 0,
                    },
                    HashSet::new(),
                ),
            }
        };

        let (liveness, live_member) = {
            let mut record = run_record.lock().await;
            if record.state == ServiceRunState::Unknown || record.cancel_monitor_write.is_none() {
                stop_health_probe();
                let _ = cancel_log_readers_tx.send(true);
                drop(held_status_read);
                return;
            }
            for entry in next_observed {
                insert_observed_group_pid(&mut record.observed_group_pids, entry);
            }
            if !inspection.escaped_descendants.is_empty() {
                record.escaped_descendants_warning = true;
            }
            if inspection.liveness == GroupLiveness::Uncertain
                && !record.force_stopped
                && !record.exited_pending_reconciliation
                && !record.stop_signal_failed
            {
                record.outcome_reason = Some("liveness_uncertain".to_owned());
            }
            (inspection.liveness, inspection.live_member)
        };
        if liveness == GroupLiveness::VerifiedEmpty {
            break;
        }

        if liveness == GroupLiveness::HasLiveMembers
            && let Some((member_pid, member_starttime)) = live_member
        {
            enum MemberWait {
                Exited,
                Cancelled,
                RescanNow,
                FallbackSleep,
            }
            let proc_root = inner.proc_root();
            let cancel_for_member = Arc::clone(&cancel_read);
            let group_pidfd = Arc::clone(&pidfd);
            let wait_res = tokio::task::spawn_blocking(move || {
                if let Ok(member_pidfd) = PidFd::open(member_pid)
                    && let Ok(Some(stat)) = read_leader_stat(&proc_root, member_pid)
                    && stat.pgrp == leader_pid
                    && stat.starttime == member_starttime
                {
                    return if poll_pidfd_until_exit_or_cancel(
                        member_pidfd.as_fd(),
                        cancel_for_member.as_fd(),
                    ) {
                        MemberWait::Exited
                    } else {
                        MemberWait::Cancelled
                    };
                }
                if group_pidfd
                    .send_signal_process_group(0)
                    .is_err_and(|e| e.raw_os_error() == Some(libc::ESRCH))
                {
                    MemberWait::RescanNow
                } else {
                    MemberWait::FallbackSleep
                }
            })
            .await
            .unwrap_or(MemberWait::FallbackSleep);

            match wait_res {
                MemberWait::Exited | MemberWait::RescanNow => continue,
                MemberWait::Cancelled => {
                    stop_health_probe();
                    let _ = cancel_log_readers_tx.send(true);
                    drop(held_status_read);
                    return;
                }
                MemberWait::FallbackSleep => {}
            }
        }

        tokio::time::sleep(GROUP_FALLBACK_POLL_INTERVAL).await;
    }

    stop_health_probe();
    drain_and_join_log_readers(
        &cancel_log_readers_tx,
        stdout_reader_handle,
        stderr_reader_handle,
    )
    .await;
    drop(held_status_read);

    let (exit_code, raw_signal) = match leader_exit {
        LeaderExit::Exited(code) => (Some(code), None),
        LeaderExit::Signaled(sig) => (None, Some(sig)),
        LeaderExit::Missing => (None, None),
    };
    let signal_name = raw_signal.map(format_signal_name);

    let Some((run_id, final_state, outcome_reason)) = ({
        let record = run_record.lock().await;
        if record.state == ServiceRunState::Unknown {
            None
        } else {
            let was_forced = record.force_stopped;
            let was_gracefully_signaled = record.sigterm_sent;
            let (final_state, reason) = if matches!(leader_exit, LeaderExit::Missing) {
                (ServiceRunState::Unknown, "exit_status_unavailable")
            } else if was_forced {
                (ServiceRunState::Failed, "force_stopped")
            } else if was_gracefully_signaled {
                if exit_code == Some(0) || raw_signal == Some(libc::SIGTERM) {
                    (ServiceRunState::Exited, "stopped")
                } else if signal_name.is_some() {
                    (ServiceRunState::Failed, "unexpected_signal")
                } else {
                    (ServiceRunState::Failed, "non_zero_exit")
                }
            } else if exit_code == Some(0) {
                (ServiceRunState::Exited, "exited")
            } else if signal_name.is_some() {
                (ServiceRunState::Failed, "signaled")
            } else {
                (ServiceRunState::Failed, "non_zero_exit")
            };
            Some((record.run_id.clone(), final_state, reason.to_owned()))
        }
    }) else {
        return;
    };

    let mut persisted_ended_at = None;
    let mut persisted = false;
    for attempt in 0..TERMINAL_WRITE_RETRIES {
        match sqlx::query_scalar(
            "UPDATE service_runs
             SET state = ?,
                 ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 exit_code = ?,
                 signal = ?,
                 outcome_reason = ?
             WHERE id = ? AND state IN ('starting', 'running', 'stopping')
             RETURNING ended_at",
        )
        .bind(final_state.as_str())
        .bind(exit_code.map(i64::from))
        .bind(&signal_name)
        .bind(&outcome_reason)
        .bind(&run_id)
        .fetch_optional(&inner.pool)
        .await
        {
            Ok(ended_at) => {
                persisted_ended_at = ended_at;
                persisted = true;
                break;
            }
            Err(_) if attempt + 1 < TERMINAL_WRITE_RETRIES => {
                tokio::time::sleep(TERMINAL_WRITE_RETRY_DELAY).await;
            }
            Err(_) => break,
        }
    }

    let done_tx = {
        let mut record = run_record.lock().await;
        if record.state == ServiceRunState::Unknown {
            return;
        }
        record.state = final_state;
        record.ended_at = Some(persisted_ended_at.unwrap_or_else(utc_now_rfc3339));
        record.exit_code = exit_code;
        record.signal = signal_name;
        record.outcome_reason = Some(outcome_reason);
        record.graceful_stop_deadline = None;
        record.pidfd = None;
        record.cancel_monitor_write = None;
        record.cancel_log_readers_tx = None;
        record.cancel_health_probe();

        if !persisted {
            inner
                .unflushed_terminal_runs
                .lock()
                .unwrap()
                .insert(record.run_id.clone(), record.to_dto());
        }

        if record.escaped_descendants_warning {
            inner
                .escaped_warnings
                .lock()
                .unwrap()
                .insert(record.run_id.clone(), record.service_id.clone());
        }
        inner.logs.mark_terminal(&record.run_id);
        record.notify_sigterm_progress();
        record.done_tx.clone()
    };

    #[cfg(test)]
    {
        let terminal_hold = inner.test_terminal_remove_hold.lock().unwrap().take();
        if let Some(hold) = terminal_hold {
            hold.enter_and_wait().await;
        }
    }

    if inner.runs.lock().await.remove(&run_id).is_some() {
        inner.active_run_count.fetch_sub(1, Ordering::SeqCst);
    }
    let _ = done_tx.send(true);
}

#[cfg(not(test))]
fn default_shim_executable() -> PathBuf {
    PathBuf::from("/proc/self/exe")
}

#[cfg(test)]
fn default_shim_executable() -> PathBuf {
    use std::sync::OnceLock;
    static SHIM_BIN: OnceLock<PathBuf> = OnceLock::new();
    SHIM_BIN
        .get_or_init(|| {
            let out_dir = std::env::temp_dir().join(format!(
                "devos-test-shim-{}-{}",
                unsafe { libc::getpid() },
                Uuid::new_v4()
            ));
            std::fs::create_dir_all(&out_dir).expect("create test shim dir");
            let wrapper_rs = out_dir.join("main.rs");
            let shim_rs = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/services/shim.rs");
            let source = format!(
                "#[allow(dead_code)]\n#[path = {:?}]\nmod shim;\n\
                 fn main() -> std::process::ExitCode {{\n\
                     if shim::is_shim_request(std::env::args_os()) {{\n\
                         let Some(req) = shim::parse_shim_request(std::env::args_os()) else {{\n\
                             return std::process::ExitCode::FAILURE;\n\
                         }};\n\
                         let closed = unsafe {{ shim::close_extra_fds_from(shim::SHIM_FIRST_CLOSED_FD) }};\n\
                         return unsafe {{ shim::run_shim(req, closed) }};\n\
                     }}\n\
                     std::process::ExitCode::FAILURE\n\
                 }}\n",
                shim_rs
            );
            std::fs::write(&wrapper_rs, source).expect("write test shim main.rs");
            let bin_path = out_dir.join("devos-service-shim");
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let status = std::process::Command::new(rustc)
                .arg("--edition=2024")
                .arg("-O")
                .arg(&wrapper_rs)
                .arg("-o")
                .arg(&bin_path)
                .status()
                .expect("compile test shim binary with rustc");
            assert!(status.success(), "rustc failed compiling test shim binary");
            bin_path
        })
        .clone()
}

async fn refresh_escaped_warning_unlocked(
    run_record: &Arc<AsyncMutex<RunRecord>>,
    proc_root: PathBuf,
) {
    let snapshot = {
        let record = run_record.lock().await;
        if !record.state.is_active() {
            return;
        }
        match (record.leader_pid, record.leader_starttime) {
            (Some(pid), Some(st)) => Some((pid, st, record.observed_group_pids.clone())),
            _ => None,
        }
    };
    let Some((leader_pid, leader_starttime, mut observed)) = snapshot else {
        return;
    };
    let Ok((next_observed, has_escaped)) = tokio::task::spawn_blocking(move || {
        let has_escaped = scan_proc_group(&proc_root, leader_pid, leader_starttime, &mut observed)
            .is_ok_and(|inspection| !inspection.escaped_descendants.is_empty());
        (observed, has_escaped)
    })
    .await
    else {
        return;
    };
    let mut record = run_record.lock().await;
    for entry in next_observed {
        insert_observed_group_pid(&mut record.observed_group_pids, entry);
    }
    if has_escaped {
        record.escaped_descendants_warning = true;
    }
}

fn format_signal_name(signal: i32) -> String {
    match signal {
        libc::SIGHUP => "SIGHUP".to_owned(),
        libc::SIGINT => "SIGINT".to_owned(),
        libc::SIGQUIT => "SIGQUIT".to_owned(),
        libc::SIGKILL => "SIGKILL".to_owned(),
        libc::SIGTERM => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid 2-element `c_int` array; `pipe2` initializes both fds with `O_CLOEXEC`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Both descriptors were just created by `pipe2`.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn acquire_profile_lock(app_data_dir: &Path) -> LockOutcome {
    let Ok(storage_dir) = ensure_storage_dir(app_data_dir) else {
        return LockOutcome::Failed;
    };
    let lock_path = storage_dir.join("supervisor.lock");
    let fd = match open(
        &lock_path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(fd) => fd,
        Err(_) => return LockOutcome::Failed,
    };
    let file = std::fs::File::from(fd);
    let Ok(meta) = file.metadata() else {
        return LockOutcome::Failed;
    };
    if validate_file(&meta).is_err() {
        return LockOutcome::Failed;
    }
    let fd = OwnedFd::from(file);
    match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => LockOutcome::Acquired(fd),
        Err(Errno::WOULDBLOCK) => LockOutcome::HeldByOther,
        Err(_) => LockOutcome::Failed,
    }
}

#[cfg(test)]
mod ownership_tests {
    use std::{ffi::OsString, os::unix::fs::PermissionsExt};

    use super::*;
    use crate::repositories::{
        services::{ServiceDefinitionInput, ServiceMutationResult, env::ExecutionEnv},
        settings::SettingsRepository,
    };
    use tauri::async_runtime::block_on;
    use tempfile::tempdir;

    #[test]
    fn find_owned_process_matches_leader_and_observed_group_pids_only_while_active() {
        block_on(async {
            let tmp = tempdir().unwrap();
            let app_data = tmp.path().join("app-data");
            let project_dir = tmp.path().join("demo-proj");
            std::fs::create_dir(&project_dir).unwrap();
            let svc_bin = tmp.path().join("svc-exec");
            std::fs::write(&svc_bin, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&svc_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

            let repo = SettingsRepository::open(&app_data).await.unwrap();
            let (_, project) = repo.projects().register(project_dir).await.unwrap();
            let project_id: Uuid =
                serde_json::from_value(serde_json::to_value(project).unwrap()["id"].clone())
                    .unwrap();
            let exec_env = ExecutionEnv {
                path_os: Some(OsString::from("/usr/bin:/bin")),
                vars: vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))],
            };
            let ServiceMutationResult::Saved { definition, .. } = repo
                .services()
                .create_with_env_and_approval(
                    ServiceDefinitionInput {
                        project_id,
                        name: "Web".into(),
                        executable: svc_bin.to_str().unwrap().to_owned(),
                        args: vec![],
                        relative_cwd: String::new(),
                        health_url: None,
                        manifest_source: None,
                        manifest_script_name: None,
                        converted_from_script: None,
                    },
                    exec_env,
                    async |_| Ok(true),
                )
                .await
                .unwrap()
            else {
                panic!("expected Saved service definition");
            };
            let service_id = Uuid::parse_str(&definition.id).unwrap();

            let sup = ServiceSupervisor::open_for_test(
                &app_data,
                repo.pool().clone(),
                DEFAULT_STOP_GRACE_TIMEOUT,
                Probe::Linux,
            )
            .await;

            let dto = sup.insert_starting_run_for_test(service_id).await;
            {
                let runs = sup.inner.runs.lock().await;
                let entry = runs.get(&dto.run_id).unwrap();
                let mut record = entry.record.lock().await;
                record.service_name = "Web".into();
                record.project_name = "Demo".into();
                record.leader_pid = Some(4200);
                record.leader_starttime = Some(1001);
                insert_observed_group_pid(&mut record.observed_group_pids, (4201, 1002));
            }

            assert_eq!(
                sup.find_owned_process(4200, 1001).await,
                Some(("Web".into(), "Demo".into()))
            );
            assert_eq!(
                sup.find_owned_process(4201, 1002).await,
                Some(("Web".into(), "Demo".into()))
            );
            // Mismatched starttime must not match recycled PIDs.
            assert_eq!(sup.find_owned_process(4200, 9999).await, None);
            assert_eq!(sup.find_owned_process(4299, 1001).await, None);

            // Terminal run state no longer claims process ownership.
            {
                let runs = sup.inner.runs.lock().await;
                let entry = runs.get(&dto.run_id).unwrap();
                entry.record.lock().await.state = ServiceRunState::Exited;
            }
            assert_eq!(sup.find_owned_process(4200, 1001).await, None);
            assert_eq!(sup.find_owned_process(4201, 1002).await, None);
        });
    }
}
