#[path = "health.rs"]
pub mod health;
#[path = "lease.rs"]
pub mod lease;
#[path = "logs.rs"]
pub mod logs;
#[path = "shim_windows.rs"]
pub mod shim;

pub use self::{
    health::{HealthFailureReason, ServiceHealthDto, ServiceHealthStatus},
    logs::{
        LogBufferStatus, LogQueryCursor, LogStream, LogUnavailableReason, MAX_RUN_LOG_BYTES,
        ServiceLogEntryDto, ServiceRunLogsDto,
    },
};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString, c_void},
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Stdio,
    ptr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use sqlx::SqlitePool;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    process::Command as TokioCommand,
    sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, watch},
};
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS,
            ERROR_LOCK_VIOLATION, ERROR_MORE_DATA, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE,
            HLOCAL, HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree, STILL_ACTIVE, WAIT_TIMEOUT,
            WPARAM,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_NONE, FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK,
            LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
        },
        System::{
            IO::{
                CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
                PostQueuedCompletionStatus,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
                JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectAssociateCompletionPortInformation, JobObjectBasicProcessIdList,
                JobObjectExtendedLimitInformation, QueryInformationJobObject,
                SetInformationJobObject, TerminateJobObject,
            },
            SystemServices::{JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, JOB_OBJECT_MSG_NEW_PROCESS},
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
                DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, INFINITE,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
                OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResumeThread,
                STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
                WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetWindowThreadProcessId, IsWindow, IsWindowVisible, PostMessageW,
            WM_CLOSE,
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

use crate::repositories::{
    projects::Probe,
    services::{AutomationReview, ServiceError, ServiceRepository, env::ExecutionEnv},
    settings::storage_path::{
        apply_owner_only_dacl_to_handle, ensure_storage_dir, validate_private_file_handle,
    },
};

const DEFAULT_STOP_GRACE_TIMEOUT: Duration = Duration::from_secs(5);
const FORCE_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const CTRL_C_HELPER_TIMEOUT: Duration = Duration::from_millis(1_500);
const FAST_STOP_OBSERVE_WINDOW: Duration = Duration::from_millis(150);
const RECENT_RUNS_LIMIT: i64 = 50;
const TERMINAL_WRITE_RETRIES: usize = 3;
const TERMINAL_WRITE_RETRY_DELAY: Duration = Duration::from_millis(25);
const MAX_JOB_PIDS: usize = 4_096;
const MAX_TARGET_WINDOWS: usize = 1_024;
const PIPE_BUFFER_BYTES: u32 = 65_536;
const STATUS_CONTROL_C_EXIT_U32: u32 = 0xC000_013A;
const COMPLETION_KEY_JOB: usize = 1;
const COMPLETION_KEY_DETACH_CANCEL: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOwnedServiceRun {
    pub service_name: String,
    pub project_name: String,
    pub leader_pid: Option<u32>,
    pub leader_starttime: Option<u64>,
    pub known_pids: HashSet<(u32, u64)>,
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

enum LockOutcome {
    Acquired(OwnedHandle),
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

#[derive(Clone)]
struct ActiveRunEntry {
    service_id: String,
    record: Arc<AsyncMutex<RunRecord>>,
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
    pending_stop: bool,
    graceful_stop_sent: bool,
    stop_signal_failed: bool,
    force_stopped: bool,
    leader_pid: Option<u32>,
    leader_creation_ticks: Option<u64>,
    leader_process_handle: Option<Arc<OwnedHandle>>,
    job_handle: Option<Arc<OwnedHandle>>,
    iocp_handle: Option<Arc<OwnedHandle>>,
    observed_job_pids: Arc<StdMutex<HashSet<(u32, u64)>>>,
    stdout_backup: Option<OwnedHandle>,
    stderr_backup: Option<OwnedHandle>,
    cancel_log_readers_tx: Option<watch::Sender<bool>>,
    health: Option<Arc<StdMutex<health::RunHealthState>>>,
    cancel_health_probe_tx: Option<watch::Sender<bool>>,
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

impl RunRecord {
    fn cancel_health_probe(&mut self) {
        if let Some(cancel) = self.cancel_health_probe_tx.take() {
            let _ = cancel.send(true);
        }
        self.health = None;
    }

    fn is_force_stop_ready(&self, now: tokio::time::Instant) -> bool {
        self.state == ServiceRunState::Stopping
            && !self.force_stopped
            && self
                .graceful_stop_deadline
                .is_some_and(|deadline| now >= deadline)
    }

    fn is_stop_retry_available(&self) -> bool {
        self.state == ServiceRunState::Stopping
            && self.stop_signal_failed
            && !self.graceful_stop_sent
            && !self.force_stopped
            && self.graceful_stop_deadline.is_none()
            && self.job_handle.is_some()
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
            escaped_descendants_warning: false,
            health,
        }
    }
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
    active_run_count: AtomicUsize,
    shutdown_state: StdMutex<ShutdownState>,
    shutdown_notify: Arc<Notify>,
    shim_executable: StdMutex<PathBuf>,
}

#[derive(Clone)]
pub struct ServiceSupervisor {
    inner: Arc<SupervisorInner>,
    _profile_lock: Option<Arc<OwnedHandle>>,
}

fn default_shim_executable() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("devos.exe"))
}

impl ServiceSupervisor {
    pub async fn acquire_profile_lock(app_data_dir: &Path) -> ProfileLock {
        let dir = app_data_dir.to_owned();
        let outcome = tauri::async_runtime::spawn_blocking(move || acquire_profile_lock(&dir))
            .await
            .unwrap_or(LockOutcome::Failed);
        ProfileLock(outcome)
    }

    pub async fn open(app_data_dir: &Path, pool: SqlitePool) -> Self {
        let lock = Self::acquire_profile_lock(app_data_dir).await;
        Self::open_with_profile_lock(lock, pool).await
    }

    pub async fn open_with_profile_lock(lock: ProfileLock, pool: SqlitePool) -> Self {
        Self::open_with_lock_and_options(
            lock,
            pool,
            DEFAULT_STOP_GRACE_TIMEOUT,
            Probe::Windows,
            default_shim_executable(),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn open_for_test(
        app_data_dir: &Path,
        pool: SqlitePool,
        stop_grace_timeout: Duration,
        shim_executable: PathBuf,
    ) -> Self {
        let lock = Self::acquire_profile_lock(app_data_dir).await;
        Self::open_with_lock_and_options(
            lock,
            pool,
            stop_grace_timeout,
            Probe::Windows,
            shim_executable,
        )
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
            LockOutcome::Acquired(handle) => {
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
                    Ok(_) => (true, None, Some(Arc::new(handle))),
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

        Self {
            inner: Arc::new(SupervisorInner {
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
                active_run_count: AtomicUsize::new(0),
                shutdown_state: StdMutex::new(ShutdownState::default()),
                shutdown_notify: Arc::new(Notify::new()),
                shim_executable: StdMutex::new(shim_executable),
            }),
            _profile_lock: profile_lock,
        }
    }

    pub fn is_available(&self) -> bool {
        self.inner.available
    }

    pub fn issue(&self) -> Option<&str> {
        self.inner.issue.as_deref()
    }

    pub fn ensure_profile_owner(&self) -> Result<(), SupervisorError> {
        if self.inner.available {
            Ok(())
        } else {
            Err(SupervisorError::Unavailable)
        }
    }

    pub fn active_run_count(&self) -> usize {
        self.inner.active_run_count.load(Ordering::SeqCst)
    }

    fn project_lock(&self, project_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.inner.project_locks.lock().unwrap();
        locks
            .entry(project_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn service_lock(&self, service_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.inner.service_locks.lock().unwrap();
        locks
            .entry(service_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn has_active_run_for_service(&self, service_id: &str) -> bool {
        let runs = self.inner.runs.lock().await;
        runs.values().any(|entry| entry.service_id == service_id)
    }

    pub async fn acquire_project_mutation_guard(
        &self,
        project_id: Uuid,
    ) -> Result<ServiceLifecycleGuard, SupervisorError> {
        self.ensure_profile_owner()?;
        let guard = self
            .project_lock(&project_id.to_string())
            .lock_owned()
            .await;
        Ok(ServiceLifecycleGuard { _guard: guard })
    }

    pub async fn acquire_service_mutation_guard(
        &self,
        service_id: Uuid,
    ) -> Result<ServiceLifecycleGuard, SupervisorError> {
        self.ensure_profile_owner()?;
        let service_id_str = service_id.to_string();
        let guard = self.service_lock(&service_id_str).lock_owned().await;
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
            let guard = self.service_lock(&service_id_str).lock_owned().await;
            if self.has_active_run_for_service(&service_id_str).await {
                return Err(SupervisorError::ServiceRunning);
            }
            guards.push(ServiceLifecycleGuard { _guard: guard });
        }
        Ok(guards)
    }

    pub fn purge_service_logs(&self, service_id: Uuid) {
        let sid = service_id.to_string();
        self.inner.logs.purge_service(&sid);
        self.inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .retain(|_, dto| dto.service_id != sid);
        self.inner.service_locks.lock().unwrap().remove(&sid);
    }

    pub fn purge_project_state(&self, project_id: Uuid, service_ids: &[Uuid]) {
        self.inner
            .project_locks
            .lock()
            .unwrap()
            .remove(&project_id.to_string());
        let id_set: HashSet<String> = service_ids.iter().map(Uuid::to_string).collect();
        self.inner.logs.purge_services(&id_set);
        self.inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .retain(|_, dto| !id_set.contains(&dto.service_id));
        let mut service_locks = self.inner.service_locks.lock().unwrap();
        for sid in &id_set {
            service_locks.remove(sid);
        }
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
        let launch_args = spec.launch_args();
        let cmdline_wide = build_windows_command_line(&spec.resolved_executable, &launch_args)?;
        let env_block = build_unicode_environment_block(&spec.env_pairs)?;
        let program_wide = wide_null_str(&spec.resolved_executable)?;
        let cwd_wide = wide_null_str(&spec.verified_cwd)?;

        let (stdout_server, stdout_write, stdout_backup) = create_log_pipe_pair("out").await?;
        let (stderr_server, stderr_write, stderr_backup) = create_log_pipe_pair("err").await?;
        let stdin_nul = open_inheritable_nul_read()?;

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
        let observed_job_pids = Arc::new(StdMutex::new(HashSet::new()));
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
            pending_stop: false,
            graceful_stop_sent: false,
            stop_signal_failed: false,
            force_stopped: false,
            leader_pid: None,
            leader_creation_ticks: None,
            leader_process_handle: None,
            job_handle: None,
            iocp_handle: None,
            observed_job_pids: Arc::clone(&observed_job_pids),
            stdout_backup: Some(stdout_backup),
            stderr_backup: Some(stderr_backup),
            cancel_log_readers_tx: Some(cancel_log_readers_tx.clone()),
            health: health_state.clone(),
            cancel_health_probe_tx: cancel_health_probe_tx.clone(),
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

        let spawn_result = tauri::async_runtime::spawn_blocking(move || {
            let _cwd_pin = spec.cwd_handle;
            spawn_suspended_in_job_and_resume(
                &program_wide,
                cmdline_wide,
                &env_block,
                &cwd_wide,
                stdin_nul,
                stdout_write,
                stderr_write,
            )
        })
        .await
        .map_err(|_| SupervisorError::SpawnFailed)
        .and_then(|res| res);

        let spawned = match spawn_result {
            Ok(spawned) => spawned,
            Err(err) => {
                self.finalize_spawn_failure(&run_id, &run_record).await;
                return Err(err);
            }
        };

        observed_job_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((spawned.leader_pid, spawned.leader_creation_ticks));

        let job_arc = Arc::new(spawned.job_handle);
        let iocp_arc = Arc::new(spawned.iocp_handle);
        let proc_arc = Arc::new(spawned.leader_process_handle);

        let stdout_reader_handle = tokio::spawn(logs::read_stream_loop(
            stdout_server,
            LogStream::Stdout,
            Arc::clone(&log_buffer),
            cancel_log_readers_rx.clone(),
        ));
        let stderr_reader_handle = tokio::spawn(logs::read_stream_loop(
            stderr_server,
            LogStream::Stderr,
            Arc::clone(&log_buffer),
            cancel_log_readers_rx,
        ));

        if let (Some(health_url), Some(h_state), Some(h_cancel_rx)) = (
            spec.health_url.clone(),
            health_state.clone(),
            cancel_health_probe_rx,
        ) {
            let lease = Arc::clone(&self.inner.observer_lease);
            let prober = self.inner.health_prober.lock().unwrap().clone();
            let schedule = *self.inner.health_schedule.lock().unwrap();
            tokio::spawn(health::run_health_probe_loop(
                health_url,
                h_state,
                lease,
                prober,
                schedule,
                h_cancel_rx,
            ));
        }

        let db_running_ok = sqlx::query(
            "UPDATE service_runs SET state = 'running' WHERE id = ? AND state = 'starting'",
        )
        .bind(&run_id)
        .execute(&self.inner.pool)
        .await
        .is_ok();

        let (dto, pending_stop) = {
            let mut rec = run_record.lock().await;
            rec.leader_pid = Some(spawned.leader_pid);
            rec.leader_creation_ticks = Some(spawned.leader_creation_ticks);
            rec.leader_process_handle = Some(Arc::clone(&proc_arc));
            rec.job_handle = Some(Arc::clone(&job_arc));
            rec.iocp_handle = Some(Arc::clone(&iocp_arc));
            if rec.state == ServiceRunState::Starting {
                rec.state = ServiceRunState::Running;
            }
            (rec.to_dto(), rec.pending_stop)
        };

        let monitor_inner = Arc::clone(&self.inner);
        let monitor_record = Arc::clone(&run_record);
        let monitor_run_id = run_id.clone();
        tokio::spawn(async move {
            monitor_job_lifecycle(
                monitor_inner,
                monitor_run_id,
                monitor_record,
                job_arc,
                iocp_arc,
                proc_arc,
                observed_job_pids,
                cancel_log_readers_tx,
                cancel_health_probe_tx,
                stdout_reader_handle,
                stderr_reader_handle,
            )
            .await;
        });

        if !db_running_ok || pending_stop {
            if let Ok(run_uuid) = Uuid::parse_str(&run_id) {
                let _ = self.stop_service(run_uuid).await;
            }
            if !db_running_ok {
                return if expected.is_some() {
                    Err(SupervisorError::AutomationUnconfirmed(run_id))
                } else {
                    Err(SupervisorError::SpawnFailed)
                };
            }
        }

        Ok(dto)
    }

    async fn finalize_spawn_failure(&self, run_id: &str, run_record: &Arc<AsyncMutex<RunRecord>>) {
        let ended_at = utc_now_rfc3339();
        let (dto, done_tx) = {
            let mut rec = run_record.lock().await;
            rec.cancel_health_probe();
            if let Some(tx) = rec.cancel_log_readers_tx.take() {
                let _ = tx.send(true);
            }
            rec.stdout_backup.take();
            rec.stderr_backup.take();
            let mut dto = rec.to_dto();
            dto.state = ServiceRunState::Failed;
            dto.ended_at = Some(ended_at);
            dto.outcome_reason = Some("spawn_failed".to_owned());
            dto.force_stop_available = false;
            dto.stop_retry_available = false;
            dto.health = None;
            (dto, rec.done_tx.clone())
        };
        if !persist_terminal_run(&self.inner.pool, &dto).await {
            self.inner
                .unflushed_terminal_runs
                .lock()
                .unwrap()
                .insert(run_id.to_owned(), dto.clone());
        }
        self.inner.logs.mark_terminal(run_id);
        {
            let mut runs = self.inner.runs.lock().await;
            if runs.remove(run_id).is_some() {
                self.inner.active_run_count.fetch_sub(1, Ordering::SeqCst);
            }
        }
        {
            let mut rec = run_record.lock().await;
            rec.state = dto.state;
            rec.ended_at = dto.ended_at;
            rec.outcome_reason = dto.outcome_reason;
        }
        let _ = done_tx.send(true);
    }

    pub async fn stop_service(&self, run_id: Uuid) -> Result<ServiceRunDto, SupervisorError> {
        self.ensure_profile_owner()?;
        let run_id_str = run_id.to_string();
        let record = {
            let runs = self.inner.runs.lock().await;
            runs.get(&run_id_str).map(|e| Arc::clone(&e.record))
        };
        let Some(record) = record else {
            return self.error_for_inactive_run(&run_id_str).await;
        };

        let (job_handle, leader_pid, leader_ticks, mut done_rx) = {
            let mut rec = record.lock().await;
            if !rec.state.is_active() {
                return Err(SupervisorError::ServiceNotRunning);
            }
            rec.cancel_health_probe();
            if rec.state == ServiceRunState::Starting {
                rec.pending_stop = true;
                return Ok(rec.to_dto());
            }
            rec.state = ServiceRunState::Stopping;
            rec.graceful_stop_sent = true;
            rec.stop_signal_failed = false;
            if rec.graceful_stop_deadline.is_none() {
                rec.graceful_stop_deadline =
                    Some(tokio::time::Instant::now() + self.inner.stop_grace_timeout);
            }
            (
                rec.job_handle.clone(),
                rec.leader_pid,
                rec.leader_creation_ticks,
                rec.done_rx.clone(),
            )
        };

        let _ = sqlx::query(
            "UPDATE service_runs SET state = 'stopping' WHERE id = ? AND state IN ('starting', 'running')",
        )
        .bind(&run_id_str)
        .execute(&self.inner.pool)
        .await;

        if let Some(job) = job_handle {
            let job_clone = Arc::clone(&job);
            let _ = tauri::async_runtime::spawn_blocking(move || {
                post_wm_close_to_job_windows(&job_clone);
            })
            .await;
        }

        if let (Some(pid), Some(ticks)) = (leader_pid, leader_ticks) {
            let shim_exe = self.inner.shim_executable.lock().unwrap().clone();
            let _ = send_ctrl_c_via_shim(&shim_exe, pid, ticks).await;
        }

        let observe_window = FAST_STOP_OBSERVE_WINDOW.min(self.inner.stop_grace_timeout);
        if !*done_rx.borrow() {
            let _ = tokio::time::timeout(observe_window, done_rx.changed()).await;
        }

        let rec = record.lock().await;
        Ok(rec.to_dto())
    }

    pub async fn prepare_force_stop(
        &self,
        run_id: Uuid,
    ) -> Result<ForceStopTarget, SupervisorError> {
        self.ensure_profile_owner()?;
        let run_id_str = run_id.to_string();
        let record = {
            let runs = self.inner.runs.lock().await;
            runs.get(&run_id_str).map(|e| Arc::clone(&e.record))
        };
        let Some(record) = record else {
            return self.error_for_inactive_run(&run_id_str).await;
        };
        let rec = record.lock().await;
        if !rec.state.is_active() {
            return Err(SupervisorError::ServiceNotRunning);
        }
        if !rec.is_force_stop_ready(tokio::time::Instant::now()) {
            return Err(SupervisorError::ForceStopNotReady);
        }
        Ok(ForceStopTarget {
            run_id: rec.run_id.clone(),
            service_id: rec.service_id.clone(),
            service_name: rec.service_name.clone(),
            project_name: rec.project_name.clone(),
        })
    }

    pub fn cancel_force_stop(&self, _target: &ForceStopTarget) {}

    pub async fn commit_force_stop(
        &self,
        target: &ForceStopTarget,
    ) -> Result<ForceStopResult, SupervisorError> {
        self.ensure_profile_owner()?;
        let record = {
            let runs = self.inner.runs.lock().await;
            runs.get(&target.run_id).map(|e| Arc::clone(&e.record))
        };
        let Some(record) = record else {
            if let Some(run) = self.fetch_stored_or_unflushed_run(&target.run_id).await? {
                return Ok(ForceStopResult::AlreadyExited { run });
            }
            return Err(SupervisorError::RunNotFound);
        };

        let (job_handle, mut done_rx) = {
            let mut rec = record.lock().await;
            if !rec.state.is_active() {
                return Ok(ForceStopResult::AlreadyExited { run: rec.to_dto() });
            }
            let Some(job) = rec.job_handle.clone() else {
                return Err(SupervisorError::StopFailed);
            };
            rec.cancel_health_probe();
            rec.force_stopped = true;
            (job, rec.done_rx.clone())
        };

        let terminate_res = tauri::async_runtime::spawn_blocking(move || {
            // SAFETY: `job_handle` is a valid owned Job Object handle owned by DevOS.
            unsafe { TerminateJobObject(HANDLE(job_handle.as_raw_handle()), 1) }
        })
        .await
        .map_err(|_| SupervisorError::StopFailed)?;

        if terminate_res.is_err() {
            let rec = record.lock().await;
            if !rec.state.is_active() {
                return Ok(ForceStopResult::AlreadyExited { run: rec.to_dto() });
            }
            return Err(SupervisorError::StopFailed);
        }

        if !*done_rx.borrow() {
            let _ = tokio::time::timeout(FORCE_STOP_WAIT_TIMEOUT, done_rx.changed()).await;
        }

        let mut rec = record.lock().await;
        if !rec.state.is_active() {
            return Ok(ForceStopResult::Forced { run: rec.to_dto() });
        }
        rec.outcome_reason = Some("job_terminate_sent_cleanup_pending".to_owned());
        Ok(ForceStopResult::SignalSent { run: rec.to_dto() })
    }

    pub async fn stop_all_on_shutdown(&self) -> bool {
        let active_ids: Vec<Uuid> = {
            let runs = self.inner.runs.lock().await;
            runs.keys()
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect()
        };
        if active_ids.is_empty() {
            return true;
        }

        let mut waiters = Vec::new();
        for run_id in active_ids {
            let _ = self.stop_service(run_id).await;
            let runs = self.inner.runs.lock().await;
            if let Some(entry) = runs.get(&run_id.to_string()) {
                let rx = entry.record.lock().await.done_rx.clone();
                waiters.push(rx);
            }
        }

        let deadline = tokio::time::Instant::now() + self.inner.stop_grace_timeout;
        for mut rx in waiters {
            if *rx.borrow() {
                continue;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(remaining, rx.changed()).await;
        }

        self.active_run_count() == 0
    }

    pub async fn leave_running_on_exit(&self) -> Result<(), SupervisorError> {
        let entries: Vec<(String, Arc<AsyncMutex<RunRecord>>)> = {
            let runs = self.inner.runs.lock().await;
            runs.iter()
                .map(|(id, entry)| (id.clone(), Arc::clone(&entry.record)))
                .collect()
        };
        if entries.is_empty() {
            return Ok(());
        }

        let shim_exe = self.inner.shim_executable.lock().unwrap().clone();
        let mut spawned_drains: Vec<OwnedHandle> = Vec::with_capacity(entries.len());

        // Step 1: Spawn `--drain-pipes` helpers FIRST so we fail closed before touching SQLite
        // or clearing `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
        for (_, record) in &entries {
            let rec = record.lock().await;
            let Some(ref out_backup) = rec.stdout_backup else {
                continue;
            };
            let Some(ref err_backup) = rec.stderr_backup else {
                continue;
            };
            let dup_out = duplicate_inheritable(out_backup);
            let dup_err = duplicate_inheritable(err_backup);
            let (Some(dup_out), Some(dup_err)) = (dup_out, dup_err) else {
                terminate_handles(&spawned_drains);
                return Err(SupervisorError::StopFailed);
            };
            let shim_clone = shim_exe.clone();
            let drain_res = tauri::async_runtime::spawn_blocking(move || {
                spawn_drain_pipes_helper(&shim_clone, dup_out, dup_err)
            })
            .await
            .map_err(|_| SupervisorError::StopFailed)
            .and_then(|r| r);
            match drain_res {
                Ok(proc_handle) => spawned_drains.push(proc_handle),
                Err(err) => {
                    terminate_handles(&spawned_drains);
                    return Err(err);
                }
            }
        }

        // Step 2: Transactionally record `state = 'unknown', outcome_reason = 'left_running_on_exit'`
        // in SQLite BEFORE clearing `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
        let mut tx = match self.inner.pool.begin().await {
            Ok(tx) => tx,
            Err(err) => {
                terminate_handles(&spawned_drains);
                return Err(SupervisorError::Database(err));
            }
        };
        for (run_id, _) in &entries {
            if let Err(err) = sqlx::query(
                "UPDATE service_runs
                 SET state = 'unknown',
                     ended_at = COALESCE(ended_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                     outcome_reason = 'left_running_on_exit'
                 WHERE id = ?",
            )
            .bind(run_id)
            .execute(&mut *tx)
            .await
            {
                let _ = tx.rollback().await;
                terminate_handles(&spawned_drains);
                return Err(SupervisorError::Database(err));
            }
        }
        if let Err(err) = tx.commit().await {
            terminate_handles(&spawned_drains);
            return Err(SupervisorError::Database(err));
        }

        // Step 3: Clear `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, cancel in-process monitors/log
        // readers/health probes, release Job handles, and purge all in-memory logs.
        let mut detached_ids = Vec::with_capacity(entries.len());
        for (run_id, record) in entries {
            let mut rec = record.lock().await;
            rec.cancel_health_probe();
            if let Some(job) = rec.job_handle.take() {
                clear_kill_on_job_close(&job);
            }
            if let Some(tx) = rec.cancel_log_readers_tx.take() {
                let _ = tx.send(true);
            }
            if let Some(iocp) = rec.iocp_handle.take() {
                // SAFETY: Signals the monitor thread to exit cleanly without overwriting SQLite.
                unsafe {
                    let _ = PostQueuedCompletionStatus(
                        HANDLE(iocp.as_raw_handle()),
                        0,
                        COMPLETION_KEY_DETACH_CANCEL,
                        None,
                    );
                }
            }
            rec.stdout_backup.take();
            rec.stderr_backup.take();
            rec.leader_process_handle.take();
            rec.state = ServiceRunState::Unknown;
            rec.outcome_reason = Some("left_running_on_exit".to_owned());
            let _ = rec.done_tx.send(true);
            detached_ids.push(run_id);
        }

        {
            let mut runs = self.inner.runs.lock().await;
            for run_id in &detached_ids {
                if runs.remove(run_id).is_some() {
                    self.inner.active_run_count.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        self.inner.logs.clear_all();
        // Drain helper process handles are dropped without terminating the helpers.
        drop(spawned_drains);
        Ok(())
    }

    pub async fn active_owned_runs(&self) -> Vec<ActiveOwnedServiceRun> {
        let entries: Vec<Arc<AsyncMutex<RunRecord>>> = {
            let runs = self.inner.runs.lock().await;
            runs.values()
                .map(|entry| Arc::clone(&entry.record))
                .collect()
        };
        let mut out = Vec::with_capacity(entries.len());
        for record in entries {
            let (service_name, project_name, leader_pid, leader_ticks, job_handle, observed_arc) = {
                let rec = record.lock().await;
                if !rec.state.is_active() {
                    continue;
                }
                (
                    rec.service_name.clone(),
                    rec.project_name.clone(),
                    rec.leader_pid,
                    rec.leader_creation_ticks,
                    rec.job_handle.clone(),
                    Arc::clone(&rec.observed_job_pids),
                )
            };

            let mut known_pids = observed_arc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let (Some(pid), Some(ticks)) = (leader_pid, leader_ticks) {
                known_pids.insert((pid, ticks));
            }
            if let Some(job) = job_handle {
                let observed_update = Arc::clone(&observed_arc);
                if let Ok(live_pairs) = tauri::async_runtime::spawn_blocking(move || {
                    let mut pairs = Vec::new();
                    for pid in query_job_pids(&job) {
                        if let Some(ticks) = query_live_process_creation_ticks(pid) {
                            pairs.push((pid, ticks));
                        }
                    }
                    pairs
                })
                .await
                {
                    let mut obs = observed_update.lock().unwrap_or_else(|e| e.into_inner());
                    for pair in live_pairs {
                        obs.insert(pair);
                        known_pids.insert(pair);
                    }
                }
            }

            out.push(ActiveOwnedServiceRun {
                service_name,
                project_name,
                leader_pid,
                leader_starttime: leader_ticks,
                known_pids,
            });
        }
        out
    }

    pub async fn list_runs(&self) -> Result<ServiceRunList, SupervisorError> {
        self.inner.observer_lease.refresh();

        let rows: Vec<StoredRunRow> = sqlx::query_as(
            "SELECT id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason
             FROM service_runs
             ORDER BY started_at DESC, id DESC
             LIMIT ?",
        )
        .bind(RECENT_RUNS_LIMIT)
        .fetch_all(&self.inner.pool)
        .await?;

        let active_dtos: HashMap<String, ServiceRunDto> = {
            let entries: Vec<(String, Arc<AsyncMutex<RunRecord>>)> = {
                let runs = self.inner.runs.lock().await;
                runs.iter()
                    .map(|(id, entry)| (id.clone(), Arc::clone(&entry.record)))
                    .collect()
            };
            let mut map = HashMap::with_capacity(entries.len());
            for (id, record) in entries {
                let dto = record.lock().await.to_dto();
                map.insert(id, dto);
            }
            map
        };
        let unflushed = self.inner.unflushed_terminal_runs.lock().unwrap().clone();

        let mut runs = Vec::with_capacity(rows.len());
        let mut seen = HashSet::with_capacity(rows.len());
        for row in rows {
            seen.insert(row.id.clone());
            if let Some(active) = active_dtos.get(&row.id) {
                runs.push(active.clone());
            } else if let Some(cached) = unflushed.get(&row.id) {
                runs.push(cached.clone());
            } else {
                runs.push(ServiceRunDto {
                    run_id: row.id,
                    service_id: row.service_id,
                    state: ServiceRunState::from_db(&row.state),
                    started_at: row.started_at,
                    ended_at: row.ended_at,
                    exit_code: row.exit_code.and_then(|v| i32::try_from(v).ok()),
                    signal: row.signal,
                    outcome_reason: row.outcome_reason,
                    force_stop_available: false,
                    stop_retry_available: false,
                    escaped_descendants_warning: false,
                    health: None,
                });
            }
        }
        for (id, active) in active_dtos {
            if !seen.contains(&id) {
                runs.insert(0, active);
            }
        }

        Ok(ServiceRunList {
            runs,
            supervisor_available: self.inner.available,
            supervisor_issue: self.inner.issue.clone(),
        })
    }

    pub async fn get_run_logs(
        &self,
        run_id: Uuid,
        cursor: LogQueryCursor,
    ) -> Result<ServiceRunLogsDto, SupervisorError> {
        let run_id_str = run_id.to_string();
        if let Some(buffer) = self.inner.logs.get_buffer(&run_id_str) {
            let guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(guard.query(cursor));
        }

        let stored: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT service_id, outcome_reason FROM service_runs WHERE id = ?")
                .bind(&run_id_str)
                .fetch_optional(&self.inner.pool)
                .await?;
        let (service_id, outcome_reason) = match stored {
            Some(pair) => pair,
            None => {
                if let Some(cached) = self
                    .inner
                    .unflushed_terminal_runs
                    .lock()
                    .unwrap()
                    .get(&run_id_str)
                    .cloned()
                {
                    (cached.service_id, cached.outcome_reason)
                } else {
                    return Err(SupervisorError::RunNotFound);
                }
            }
        };

        let reason = if !self.inner.available {
            LogUnavailableReason::SupervisorUnavailable
        } else if self.inner.logs.was_evicted(&run_id_str) {
            LogUnavailableReason::Evicted
        } else if outcome_reason.as_deref() == Some("left_running_on_exit") {
            LogUnavailableReason::LeftRunning
        } else {
            LogUnavailableReason::PreviousSession
        };

        Ok(ServiceRunLogsDto::unavailable(
            service_id, run_id_str, reason,
        ))
    }

    async fn fetch_stored_or_unflushed_run(
        &self,
        run_id_str: &str,
    ) -> Result<Option<ServiceRunDto>, SupervisorError> {
        if let Some(cached) = self
            .inner
            .unflushed_terminal_runs
            .lock()
            .unwrap()
            .get(run_id_str)
            .cloned()
        {
            return Ok(Some(cached));
        }
        let row: Option<StoredRunRow> = sqlx::query_as(
            "SELECT id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason
             FROM service_runs
             WHERE id = ?",
        )
        .bind(run_id_str)
        .fetch_optional(&self.inner.pool)
        .await?;
        Ok(row.map(|row| ServiceRunDto {
            run_id: row.id,
            service_id: row.service_id,
            state: ServiceRunState::from_db(&row.state),
            started_at: row.started_at,
            ended_at: row.ended_at,
            exit_code: row.exit_code.and_then(|v| i32::try_from(v).ok()),
            signal: row.signal,
            outcome_reason: row.outcome_reason,
            force_stop_available: false,
            stop_retry_available: false,
            escaped_descendants_warning: false,
            health: None,
        }))
    }

    async fn error_for_inactive_run<T>(&self, run_id_str: &str) -> Result<T, SupervisorError> {
        if self
            .fetch_stored_or_unflushed_run(run_id_str)
            .await?
            .is_some()
        {
            Err(SupervisorError::ServiceNotRunning)
        } else {
            Err(SupervisorError::RunNotFound)
        }
    }

    #[cfg(test)]
    pub(crate) fn set_health_schedule_for_test(&self, schedule: health::HealthProbeSchedule) {
        *self.inner.health_schedule.lock().unwrap() = schedule;
    }

    #[cfg(test)]
    pub(crate) fn profile_lock_raw_handle_for_test(&self) -> Option<usize> {
        self._profile_lock
            .as_ref()
            .map(|h| h.as_raw_handle() as usize)
    }
}

enum MonitorExit {
    AllProcessesExited,
    DetachedOnExit,
}

#[allow(clippy::too_many_arguments)]
async fn monitor_job_lifecycle(
    inner: Arc<SupervisorInner>,
    run_id: String,
    run_record: Arc<AsyncMutex<RunRecord>>,
    _job_handle: Arc<OwnedHandle>,
    iocp_handle: Arc<OwnedHandle>,
    leader_process_handle: Arc<OwnedHandle>,
    observed_job_pids: Arc<StdMutex<HashSet<(u32, u64)>>>,
    cancel_log_readers_tx: watch::Sender<bool>,
    cancel_health_probe_tx: Option<watch::Sender<bool>>,
    mut stdout_reader_handle: tokio::task::JoinHandle<()>,
    mut stderr_reader_handle: tokio::task::JoinHandle<()>,
) {
    let iocp_for_wait = Arc::clone(&iocp_handle);
    let observed_for_wait = Arc::clone(&observed_job_pids);
    let monitor_exit = tauri::async_runtime::spawn_blocking(move || {
        wait_iocp_job_zero(&iocp_for_wait, &observed_for_wait)
    })
    .await
    .unwrap_or(MonitorExit::AllProcessesExited);

    if let Some(cancel) = cancel_health_probe_tx {
        let _ = cancel.send(true);
    }

    match monitor_exit {
        MonitorExit::DetachedOnExit => {
            let _ = cancel_log_readers_tx.send(true);
            let _ = stdout_reader_handle.await;
            let _ = stderr_reader_handle.await;
        }
        MonitorExit::AllProcessesExited => {
            // Allow buffered pipe bytes up to LOG_POST_EXIT_DRAIN_TIMEOUT (150ms) to flush naturally
            // before forcing cancellation and joining log readers.
            let drained = tokio::time::timeout(logs::LOG_POST_EXIT_DRAIN_TIMEOUT, async {
                let _ = (&mut stdout_reader_handle).await;
                let _ = (&mut stderr_reader_handle).await;
            })
            .await
            .is_ok();
            if !drained {
                let _ = cancel_log_readers_tx.send(true);
                let _ = stdout_reader_handle.await;
                let _ = stderr_reader_handle.await;
            }

            let raw_exit_code = read_leader_exit_code(&leader_process_handle);
            let ended_at = utc_now_rfc3339();

            let (dto, done_tx) = {
                let mut rec = run_record.lock().await;
                rec.cancel_health_probe();
                rec.stdout_backup.take();
                rec.stderr_backup.take();
                rec.job_handle.take();
                rec.iocp_handle.take();
                rec.leader_process_handle.take();

                let (state, exit_code, signal, outcome_reason) = classify_windows_run_exit(
                    raw_exit_code,
                    rec.graceful_stop_sent || rec.pending_stop,
                    rec.force_stopped,
                );
                let mut dto = rec.to_dto();
                dto.state = state;
                dto.ended_at = Some(ended_at);
                dto.exit_code = exit_code;
                dto.signal = signal;
                dto.outcome_reason = Some(outcome_reason.to_owned());
                dto.force_stop_available = false;
                dto.stop_retry_available = false;
                dto.health = None;
                (dto, rec.done_tx.clone())
            };

            if !persist_terminal_run(&inner.pool, &dto).await {
                inner
                    .unflushed_terminal_runs
                    .lock()
                    .unwrap()
                    .insert(run_id.clone(), dto.clone());
            }
            inner.logs.mark_terminal(&run_id);
            {
                let mut runs = inner.runs.lock().await;
                if runs.remove(&run_id).is_some() {
                    inner.active_run_count.fetch_sub(1, Ordering::SeqCst);
                }
            }
            {
                let mut rec = run_record.lock().await;
                rec.ended_at = dto.ended_at;
                rec.state = dto.state;
                rec.exit_code = dto.exit_code;
                rec.signal = dto.signal;
                rec.outcome_reason = dto.outcome_reason;
            }
            let _ = done_tx.send(true);
        }
    }
}

fn classify_windows_run_exit(
    raw_exit_code: Option<u32>,
    graceful_stop_requested: bool,
    force_stopped: bool,
) -> (ServiceRunState, Option<i32>, Option<String>, &'static str) {
    if force_stopped {
        return (
            ServiceRunState::Failed,
            None,
            Some("JOB_TERMINATE".to_owned()),
            "force_stopped",
        );
    }
    match raw_exit_code {
        Some(0) => (
            ServiceRunState::Exited,
            Some(0),
            None,
            if graceful_stop_requested {
                "stopped"
            } else {
                "exited"
            },
        ),
        Some(STATUS_CONTROL_C_EXIT_U32) => {
            if graceful_stop_requested {
                (
                    ServiceRunState::Exited,
                    None,
                    Some("CTRL_C".to_owned()),
                    "stopped",
                )
            } else {
                (
                    ServiceRunState::Failed,
                    None,
                    Some("CTRL_C".to_owned()),
                    "unexpected_signal",
                )
            }
        }
        Some(other) => (
            ServiceRunState::Failed,
            Some(other as i32),
            None,
            "non_zero_exit",
        ),
        None => (
            ServiceRunState::Unknown,
            None,
            None,
            "exit_status_unavailable",
        ),
    }
}

async fn persist_terminal_run(pool: &SqlitePool, dto: &ServiceRunDto) -> bool {
    for attempt in 0..TERMINAL_WRITE_RETRIES {
        let res = sqlx::query(
            "UPDATE service_runs
             SET state = ?,
                 ended_at = COALESCE(ended_at, ?),
                 exit_code = ?,
                 signal = ?,
                 outcome_reason = ?
             WHERE id = ?",
        )
        .bind(dto.state.as_str())
        .bind(&dto.ended_at)
        .bind(dto.exit_code.map(i64::from))
        .bind(&dto.signal)
        .bind(&dto.outcome_reason)
        .bind(&dto.run_id)
        .execute(pool)
        .await;
        if res.is_ok() {
            return true;
        }
        if attempt + 1 < TERMINAL_WRITE_RETRIES {
            tokio::time::sleep(TERMINAL_WRITE_RETRY_DELAY).await;
        }
    }
    false
}

fn wait_iocp_job_zero(
    iocp: &OwnedHandle,
    observed_pids: &StdMutex<HashSet<(u32, u64)>>,
) -> MonitorExit {
    loop {
        let mut msg_id = 0u32;
        let mut completion_key = 0usize;
        let mut overlapped: *mut OVERLAPPED = ptr::null_mut();
        // SAFETY: 0%-CPU blocking wait on owned IOCP handle associated with the run's Job Object.
        let ok = unsafe {
            GetQueuedCompletionStatus(
                HANDLE(iocp.as_raw_handle()),
                &mut msg_id,
                &mut completion_key,
                &mut overlapped,
                INFINITE,
            )
        };
        if ok.is_err() {
            return MonitorExit::AllProcessesExited;
        }
        if completion_key == COMPLETION_KEY_DETACH_CANCEL {
            return MonitorExit::DetachedOnExit;
        }
        if completion_key == COMPLETION_KEY_JOB {
            if msg_id == JOB_OBJECT_MSG_NEW_PROCESS {
                let new_pid = overlapped as usize as u32;
                if new_pid > 0
                    && let Some(ticks) = query_live_process_creation_ticks(new_pid)
                {
                    observed_pids
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((new_pid, ticks));
                }
            } else if msg_id == JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO {
                return MonitorExit::AllProcessesExited;
            }
        }
    }
}

struct SpawnedJobProcess {
    job_handle: OwnedHandle,
    iocp_handle: OwnedHandle,
    leader_process_handle: OwnedHandle,
    leader_pid: u32,
    leader_creation_ticks: u64,
}

struct ProcThreadAttrList {
    _backing: Vec<u64>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcThreadAttrList {
    fn new_with_handle_list(handles: &mut [HANDLE]) -> Result<Self, SupervisorError> {
        let mut bytes_needed = 0usize;
        // SAFETY: First call queries required buffer size for 1 attribute (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut bytes_needed) };
        if bytes_needed == 0 {
            return Err(SupervisorError::SpawnFailed);
        }
        let u64_len = bytes_needed.div_ceil(size_of::<u64>());
        let mut backing = vec![0u64; u64_len];
        let attr_ptr = LPPROC_THREAD_ATTRIBUTE_LIST(backing.as_mut_ptr().cast());
        // SAFETY: `backing` is properly aligned and at least `bytes_needed` bytes long.
        unsafe {
            InitializeProcThreadAttributeList(Some(attr_ptr), 1, None, &mut bytes_needed)
                .map_err(|_| SupervisorError::SpawnFailed)?;
        }
        let guard = Self {
            _backing: backing,
            ptr: attr_ptr,
        };
        // SAFETY: `handles` remains valid until after `CreateProcessW` finishes; `attr_ptr` is initialized.
        unsafe {
            UpdateProcThreadAttribute(
                guard.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                std::mem::size_of_val(handles),
                None,
                None,
            )
            .map_err(|_| SupervisorError::SpawnFailed)?;
        }
        Ok(guard)
    }
}

impl Drop for ProcThreadAttrList {
    fn drop(&mut self) {
        // SAFETY: Balances `InitializeProcThreadAttributeList`.
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

fn spawn_suspended_in_job_and_resume(
    program_wide: &[u16],
    mut cmdline_wide: Vec<u16>,
    env_block_wide: &[u16],
    cwd_wide: &[u16],
    stdin_nul: OwnedHandle,
    stdout_write: OwnedHandle,
    stderr_write: OwnedHandle,
) -> Result<SpawnedJobProcess, SupervisorError> {
    // 1. Create dedicated non-inheritable Job Object with KILL_ON_JOB_CLOSE and NO breakaway flags.
    // SAFETY: Standard Win32 anonymous Job Object creation.
    let raw_job =
        unsafe { CreateJobObjectW(None, None) }.map_err(|_| SupervisorError::SpawnFailed)?;
    if raw_job.is_invalid() {
        return Err(SupervisorError::SpawnFailed);
    }
    // SAFETY: `raw_job` is a newly created owned Job Object handle.
    let job_handle = unsafe { OwnedHandle::from_raw_handle(raw_job.0) };

    let mut ext_limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    ext_limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: Configures `KILL_ON_JOB_CLOSE` (no `BREAKAWAY_OK`) on the newly created Job.
    unsafe {
        SetInformationJobObject(
            HANDLE(job_handle.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&ext_limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|_| SupervisorError::SpawnFailed)?;

    // 2. Create non-inheritable IOCP and associate it with the Job Object for 0%-CPU lifecycle events.
    // SAFETY: Creates a fresh IOCP with concurrency 1.
    let raw_iocp = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 1) }
        .map_err(|_| SupervisorError::SpawnFailed)?;
    if raw_iocp.is_invalid() {
        return Err(SupervisorError::SpawnFailed);
    }
    // SAFETY: `raw_iocp` is a newly created owned IOCP handle.
    let iocp_handle = unsafe { OwnedHandle::from_raw_handle(raw_iocp.0) };

    let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: COMPLETION_KEY_JOB as *mut c_void,
        CompletionPort: HANDLE(iocp_handle.as_raw_handle()),
    };
    // SAFETY: Associates `iocp_handle` with `job_handle` before any process is assigned.
    unsafe {
        SetInformationJobObject(
            HANDLE(job_handle.as_raw_handle()),
            JobObjectAssociateCompletionPortInformation,
            (&assoc as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
            size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
        )
    }
    .map_err(|_| SupervisorError::SpawnFailed)?;

    // 3. Restrict handle inheritance STRICTLY to `[stdin_nul, stdout_write, stderr_write]`.
    let mut handle_list = [
        HANDLE(stdin_nul.as_raw_handle()),
        HANDLE(stdout_write.as_raw_handle()),
        HANDLE(stderr_write.as_raw_handle()),
    ];
    let attr_list = ProcThreadAttrList::new_with_handle_list(&mut handle_list)?;

    let mut startup_ex = STARTUPINFOEXW::default();
    startup_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup_ex.StartupInfo.hStdInput = handle_list[0];
    startup_ex.StartupInfo.hStdOutput = handle_list[1];
    startup_ex.StartupInfo.hStdError = handle_list[2];
    startup_ex.lpAttributeList = attr_list.ptr;

    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: All UTF-16 buffers, `handle_list`, `attr_list`, and `startup_ex` stay alive for
    // `CreateProcessW`. `CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT |
    // CREATE_UNICODE_ENVIRONMENT` spawns the verified binary suspended without any shell.
    unsafe {
        CreateProcessW(
            PCWSTR(program_wide.as_ptr()),
            Some(PWSTR(cmdline_wide.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT,
            Some(env_block_wide.as_ptr().cast()),
            PCWSTR(cwd_wide.as_ptr()),
            &startup_ex.StartupInfo,
            &mut pi,
        )
    }
    .map_err(|_| SupervisorError::SpawnFailed)?;

    // Wrap process & thread handles immediately and release child stdio handles in parent.
    // SAFETY: `CreateProcessW` succeeded and returned owned process and primary thread handles.
    let leader_process_handle = unsafe { OwnedHandle::from_raw_handle(pi.hProcess.0) };
    let leader_thread_handle = unsafe { OwnedHandle::from_raw_handle(pi.hThread.0) };
    drop(attr_list);
    drop(stdin_nul);
    drop(stdout_write);
    drop(stderr_write);

    let Some(leader_creation_ticks) = read_process_creation_ticks(&leader_process_handle) else {
        // SAFETY: Kill suspended process on unexpected metadata failure.
        unsafe {
            let _ = TerminateProcess(HANDLE(leader_process_handle.as_raw_handle()), 1);
        }
        return Err(SupervisorError::SpawnFailed);
    };

    // 4. Assign the suspended process to the Job Object BEFORE `ResumeThread`.
    // SAFETY: Both handles are valid owned handles; process is suspended.
    if unsafe {
        AssignProcessToJobObject(
            HANDLE(job_handle.as_raw_handle()),
            HANDLE(leader_process_handle.as_raw_handle()),
        )
    }
    .is_err()
    {
        // SAFETY: Kill suspended process if Job assignment fails so no orphan can start.
        unsafe {
            let _ = TerminateProcess(HANDLE(leader_process_handle.as_raw_handle()), 1);
        }
        return Err(SupervisorError::SpawnFailed);
    }

    // 5. Resume the process now that Job containment is active.
    // SAFETY: `leader_thread_handle` is the suspended primary thread of the newly assigned process.
    let prev_suspend = unsafe { ResumeThread(HANDLE(leader_thread_handle.as_raw_handle())) };
    if prev_suspend == u32::MAX {
        // SAFETY: Terminate Job if thread resume fails.
        unsafe {
            let _ = TerminateJobObject(HANDLE(job_handle.as_raw_handle()), 1);
        }
        return Err(SupervisorError::SpawnFailed);
    }
    drop(leader_thread_handle);

    Ok(SpawnedJobProcess {
        job_handle,
        iocp_handle,
        leader_process_handle,
        leader_pid: pi.dwProcessId,
        leader_creation_ticks,
    })
}

fn spawn_drain_pipes_helper(
    shim_exe: &Path,
    dup_out: OwnedHandle,
    dup_err: OwnedHandle,
) -> Result<OwnedHandle, SupervisorError> {
    let stdin_nul = open_inheritable_nul_read()?;
    let program = shim_exe.to_str().ok_or(SupervisorError::StopFailed)?;
    let program_wide = wide_null_str(program)?;
    let args = vec![
        shim::SHIM_ARGUMENT.to_owned(),
        shim::SHIM_DRAIN_PIPES_FLAG.to_owned(),
        (dup_out.as_raw_handle() as usize).to_string(),
        (dup_err.as_raw_handle() as usize).to_string(),
    ];
    let mut cmdline_wide = build_windows_command_line(program, &args)?;

    let mut handle_list = [
        HANDLE(stdin_nul.as_raw_handle()),
        HANDLE(dup_out.as_raw_handle()),
        HANDLE(dup_err.as_raw_handle()),
    ];
    let attr_list = ProcThreadAttrList::new_with_handle_list(&mut handle_list)?;

    let mut startup_ex = STARTUPINFOEXW::default();
    startup_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup_ex.StartupInfo.hStdInput = handle_list[0];
    startup_ex.StartupInfo.hStdOutput = HANDLE::default();
    startup_ex.StartupInfo.hStdError = HANDLE::default();
    startup_ex.lpAttributeList = attr_list.ptr;

    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: Spawns `devos.exe --devos-service-shim --drain-pipes <h1> <h2>` detached from
    // DevOS's console, inheriting ONLY `[stdin_nul, dup_out, dup_err]`.
    unsafe {
        CreateProcessW(
            PCWSTR(program_wide.as_ptr()),
            Some(PWSTR(cmdline_wide.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
            None,
            PCWSTR::null(),
            &startup_ex.StartupInfo,
            &mut pi,
        )
    }
    .map_err(|_| SupervisorError::StopFailed)?;

    // SAFETY: `CreateProcessW` returned owned process & thread handles.
    let proc_handle = unsafe { OwnedHandle::from_raw_handle(pi.hProcess.0) };
    let thread_handle = unsafe { OwnedHandle::from_raw_handle(pi.hThread.0) };
    drop(thread_handle);
    drop(attr_list);
    drop(stdin_nul);
    drop(dup_out);
    drop(dup_err);
    Ok(proc_handle)
}

fn terminate_handles(handles: &[OwnedHandle]) {
    for handle in handles {
        // SAFETY: Rolls back newly spawned drain helpers on error before detachment.
        unsafe {
            let _ = TerminateProcess(HANDLE(handle.as_raw_handle()), 1);
        }
    }
}

fn clear_kill_on_job_close(job: &OwnedHandle) {
    let mut zero_limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    zero_limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT(0);
    // SAFETY: Clears `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` after SQLite `left_running_on_exit`
    // commit and `--drain-pipes` spawn so detached service processes survive DevOS exit.
    unsafe {
        let _ = SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&zero_limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
    }
}

fn current_user_sid_string() -> Result<String, SupervisorError> {
    // SAFETY: Queries current process `TokenUser` SID and formats as SDDL string.
    unsafe {
        let mut raw_token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token)
            .map_err(|_| SupervisorError::SpawnFailed)?;
        let token = OwnedHandle::from_raw_handle(raw_token.0);
        let mut needed = 0u32;
        let _ = GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            None,
            0,
            &mut needed,
        );
        if needed == 0 {
            return Err(SupervisorError::SpawnFailed);
        }
        let mut buf = vec![0u8; needed as usize];
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .map_err(|_| SupervisorError::SpawnFailed)?;
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_pwstr = PWSTR::null();
        ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr)
            .map_err(|_| SupervisorError::SpawnFailed)?;
        let sid_str = sid_pwstr
            .to_string()
            .map_err(|_| SupervisorError::SpawnFailed);
        let _ = LocalFree(Some(HLOCAL(sid_pwstr.0.cast())));
        sid_str
    }
}

struct SecurityDescriptorGuard(PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptorGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: Releases SDDL security descriptor allocated via `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
}

async fn create_log_pipe_pair(
    tag: &str,
) -> Result<(NamedPipeServer, OwnedHandle, OwnedHandle), SupervisorError> {
    let (server, client_write) = {
        let user_sid = current_user_sid_string()?;
        let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})");
        let sddl_wide = wide_null_str(&sddl)?;
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Builds a Protected Owner-Only security descriptor for the local named pipe.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|_| SupervisorError::SpawnFailed)?;
        let _sd_guard = SecurityDescriptorGuard(sd);

        let mut sa_server = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL(0),
        };

        let pipe_name = format!(
            r"\\.\pipe\LOCAL\devos-svc-log-{}-{}-{}",
            std::process::id(),
            tag,
            Uuid::new_v4()
        );
        // SAFETY: `sa_server` points to a valid security descriptor for the duration of pipe creation.
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .access_inbound(true)
                .access_outbound(false)
                .reject_remote_clients(true)
                .in_buffer_size(PIPE_BUFFER_BYTES)
                .out_buffer_size(PIPE_BUFFER_BYTES)
                .create_with_security_attributes_raw(
                    &pipe_name,
                    (&mut sa_server as *mut SECURITY_ATTRIBUTES).cast(),
                )
        }
        .map_err(|_| SupervisorError::SpawnFailed)?;

        let pipe_wide = wide_null_str(&pipe_name)?;
        let sa_client = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: BOOL(1),
        };
        // SAFETY: Opens synchronous (non-overlapped) write handle to our newly created local pipe
        // for strict inheritance via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
        let raw_write = unsafe {
            CreateFileW(
                PCWSTR(pipe_wide.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                Some(&sa_client),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|_| SupervisorError::SpawnFailed)?;
        if raw_write.is_invalid() {
            return Err(SupervisorError::SpawnFailed);
        }
        // SAFETY: `raw_write` is a validated owned handle.
        let client_write = unsafe { OwnedHandle::from_raw_handle(raw_write.0) };
        (server, client_write)
    };

    // Client is already connected; `connect().await` resolves immediately (`ERROR_PIPE_CONNECTED`).
    server
        .connect()
        .await
        .map_err(|_| SupervisorError::SpawnFailed)?;

    // Duplicate server handle as non-inheritable backup for potential `--drain-pipes` handoff.
    let mut backup_raw = HANDLE::default();
    // SAFETY: Duplicates our open pipe server handle without inheritance.
    unsafe {
        let cur = GetCurrentProcess();
        DuplicateHandle(
            cur,
            HANDLE(server.as_raw_handle()),
            cur,
            &mut backup_raw,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .map_err(|_| SupervisorError::SpawnFailed)?;
    if backup_raw.is_invalid() {
        return Err(SupervisorError::SpawnFailed);
    }
    // SAFETY: `backup_raw` is a newly duplicated owned handle.
    let backup_read = unsafe { OwnedHandle::from_raw_handle(backup_raw.0) };

    Ok((server, client_write, backup_read))
}

fn open_inheritable_nul_read() -> Result<OwnedHandle, SupervisorError> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: BOOL(1),
    };
    // SAFETY: Opens standard Windows `NUL` device read handle for child stdin.
    let raw = unsafe {
        CreateFileW(
            w!("NUL"),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&sa),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|_| SupervisorError::SpawnFailed)?;
    if raw.is_invalid() {
        return Err(SupervisorError::SpawnFailed);
    }
    // SAFETY: `raw` is a validated owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

fn duplicate_inheritable(handle: &OwnedHandle) -> Option<OwnedHandle> {
    let mut dup = HANDLE::default();
    // SAFETY: Duplicates `handle` with `bInheritHandle = true` for restricted `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
    unsafe {
        let cur = GetCurrentProcess();
        DuplicateHandle(
            cur,
            HANDLE(handle.as_raw_handle()),
            cur,
            &mut dup,
            0,
            true,
            DUPLICATE_SAME_ACCESS,
        )
        .ok()?;
        if dup.is_invalid() {
            return None;
        }
        Some(OwnedHandle::from_raw_handle(dup.0))
    }
}

fn query_job_pids(job: &OwnedHandle) -> Vec<u32> {
    let mut capacity = 64usize;
    loop {
        let header_size = size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        let extra = capacity.saturating_sub(1) * size_of::<usize>();
        let total_bytes = header_size + extra;
        let mut buf = vec![0usize; total_bytes.div_ceil(size_of::<usize>())];
        let mut returned = 0u32;
        // SAFETY: `buf` is `usize`-aligned and sized for `JOBOBJECT_BASIC_PROCESS_ID_LIST` + `capacity` PIDs.
        let res = unsafe {
            QueryInformationJobObject(
                Some(HANDLE(job.as_raw_handle())),
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<usize>()) as u32,
                Some(&mut returned),
            )
        };
        match res {
            Ok(()) => {
                // SAFETY: `buf` starts with an initialized `JOBOBJECT_BASIC_PROCESS_ID_LIST`.
                let list = unsafe { &*(buf.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST) };
                let count = (list.NumberOfProcessIdsInList as usize).min(capacity);
                // SAFETY: `ProcessIdList` has `count` initialized `usize` entries within `buf`.
                let pids =
                    unsafe { std::slice::from_raw_parts(list.ProcessIdList.as_ptr(), count) };
                return pids.iter().filter_map(|&p| u32::try_from(p).ok()).collect();
            }
            Err(err)
                if (err.code().0 as u32 & 0xFFFF) == ERROR_MORE_DATA.0
                    && capacity < MAX_JOB_PIDS =>
            {
                capacity = (capacity * 2).min(MAX_JOB_PIDS);
            }
            Err(_) => return Vec::new(),
        }
    }
}

fn post_wm_close_to_job_windows(job: &OwnedHandle) -> usize {
    let pids: HashSet<u32> = query_job_pids(job).into_iter().collect();
    if pids.is_empty() {
        return 0;
    }

    struct EnumState<'a> {
        pids: &'a HashSet<u32>,
        targets: Vec<(isize, u32)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `EnumState` for the synchronous duration of `EnumWindows`.
        let state = unsafe { &mut *(lparam.0 as *mut EnumState<'_>) };
        if state.targets.len() >= MAX_TARGET_WINDOWS {
            return BOOL(0);
        }
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut owner_pid = 0u32;
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
        if tid != 0 && state.pids.contains(&owner_pid) {
            state.targets.push((hwnd.0 as isize, owner_pid));
        }
        BOOL(1)
    }

    let mut state = EnumState {
        pids: &pids,
        targets: Vec::new(),
    };
    // SAFETY: `enum_proc` mutates `state` only during synchronous `EnumWindows`.
    let _ = unsafe {
        EnumWindows(
            Some(enum_proc),
            LPARAM((&mut state as *mut EnumState<'_>) as isize),
        )
    };

    let mut posted = 0usize;
    for (raw_hwnd, expected_pid) in state.targets {
        let hwnd = HWND(raw_hwnd as *mut c_void);
        let mut owner_pid = 0u32;
        // SAFETY: Re-verifies window ownership before asynchronous `PostMessageW(WM_CLOSE)`.
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
        if tid == 0 || owner_pid != expected_pid || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            continue;
        }
        if unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok() {
            posted += 1;
        }
    }
    posted
}

async fn send_ctrl_c_via_shim(shim_exe: &Path, leader_pid: u32, leader_ticks: u64) -> bool {
    let mut cmd = TokioCommand::new(shim_exe);
    cmd.arg(shim::SHIM_ARGUMENT)
        .arg(shim::SHIM_CTRL_C_FLAG)
        .arg(leader_pid.to_string())
        .arg(leader_ticks.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .kill_on_drop(true);
    match tokio::time::timeout(CTRL_C_HELPER_TIMEOUT, cmd.status()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

fn read_process_creation_ticks(handle: &OwnedHandle) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is open with query access.
    unsafe {
        GetProcessTimes(
            HANDLE(handle.as_raw_handle()),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .ok()?;
    }
    let ticks = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    (ticks > 0).then_some(ticks)
}

fn query_live_process_creation_ticks(pid: u32) -> Option<u64> {
    if pid == 0 || pid == 4 {
        return None;
    }
    // SAFETY: Requests only limited query + synchronize access (never `PROCESS_VM_READ`).
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    }
    .ok()?;
    if raw.is_invalid() {
        return None;
    }
    // SAFETY: `raw` is a validated owned process handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    // SAFETY: Non-blocking liveness check.
    if unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), 0) } != WAIT_TIMEOUT {
        return None;
    }
    read_process_creation_ticks(&handle)
}

fn read_leader_exit_code(handle: &OwnedHandle) -> Option<u32> {
    let mut code = 0u32;
    // SAFETY: `handle` is our owned leader process handle.
    unsafe { GetExitCodeProcess(HANDLE(handle.as_raw_handle()), &mut code) }.ok()?;
    (code != STILL_ACTIVE.0 as u32).then_some(code)
}

pub(crate) fn build_windows_command_line(
    program: &str,
    args: &[String],
) -> Result<Vec<u16>, SupervisorError> {
    if program.is_empty() || program.contains('\0') || program.contains('"') {
        return Err(SupervisorError::SpawnFailed);
    }
    let mut line = String::with_capacity(program.len() + 2);
    line.push('"');
    line.push_str(program);
    line.push('"');

    for arg in args {
        if arg.contains('\0') {
            return Err(SupervisorError::SpawnFailed);
        }
        line.push(' ');
        append_windows_quoted_arg(&mut line, arg);
    }

    let mut wide: Vec<u16> = line.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

fn append_windows_quoted_arg(out: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"'));
    if !needs_quotes {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
}

pub(crate) fn build_unicode_environment_block(
    env_pairs: &[(OsString, OsString)],
) -> Result<Vec<u16>, SupervisorError> {
    let mut sorted: BTreeMap<String, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
    for (key, val) in env_pairs {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        if key_str.is_empty() || key_str.contains('=') || key_str.contains('\0') {
            continue;
        }
        let key_w: Vec<u16> = key.encode_wide().collect();
        let val_w: Vec<u16> = val.encode_wide().collect();
        if key_w.contains(&0) || val_w.contains(&0) {
            continue;
        }
        sorted.insert(key_str.to_ascii_uppercase(), (key_w, val_w));
    }
    let mut block = Vec::new();
    for (key_w, val_w) in sorted.into_values() {
        block.extend_from_slice(&key_w);
        block.push(b'=' as u16);
        block.extend_from_slice(&val_w);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn wide_null_str(value: &str) -> Result<Vec<u16>, SupervisorError> {
    if value.contains('\0') {
        return Err(SupervisorError::SpawnFailed);
    }
    let mut wide: Vec<u16> = value.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

fn acquire_profile_lock(app_data_dir: &Path) -> LockOutcome {
    let Ok(storage_dir) = ensure_storage_dir(app_data_dir) else {
        return LockOutcome::Failed;
    };
    let lock_path = storage_dir.join("supervisor.lock");
    let mut wide: Vec<u16> = OsStr::new(&lock_path).encode_wide().collect();
    if wide.contains(&0) {
        return LockOutcome::Failed;
    }
    wide.push(0);

    // SAFETY: `wide` is NUL-terminated UTF-16; `CREATE_NEW` avoids overwriting existing lock files.
    let created = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0 | READ_CONTROL.0 | WRITE_DAC.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };

    let handle = match created {
        Ok(raw) => {
            // SAFETY: `CreateFileW` returned a valid owned kernel handle.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
            if apply_owner_only_dacl_to_handle(&handle).is_err()
                || validate_private_file_handle(&handle, true).is_err()
            {
                return LockOutcome::Failed;
            }
            handle
        }
        Err(err)
            if matches!(
                err.code().0 as u32 & 0xFFFF,
                code if code == ERROR_ALREADY_EXISTS.0 || code == ERROR_FILE_EXISTS.0
            ) =>
        {
            // SAFETY: `wide` is NUL-terminated UTF-16; `OPEN_EXISTING` opens without following reparse points.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0 | READ_CONTROL.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            };
            let Ok(raw) = opened else {
                return LockOutcome::Failed;
            };
            // SAFETY: `CreateFileW` returned a valid owned kernel handle.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
            if validate_private_file_handle(&handle, true).is_err() {
                return LockOutcome::Failed;
            }
            handle
        }
        Err(_) => return LockOutcome::Failed,
    };

    let mut overlapped = OVERLAPPED::default();
    // SAFETY: `handle` is open and `overlapped` is valid for a non-blocking exclusive byte lock.
    match unsafe {
        LockFileEx(
            HANDLE(handle.as_raw_handle()),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            Some(0),
            1,
            0,
            &mut overlapped,
        )
    } {
        Ok(()) => LockOutcome::Acquired(handle),
        Err(err) if (err.code().0 as u32 & 0xFFFF) == ERROR_LOCK_VIOLATION.0 => {
            LockOutcome::HeldByOther
        }
        Err(_) => LockOutcome::Failed,
    }
}

fn utc_now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

#[cfg(test)]
pub(crate) mod tests_windows;
