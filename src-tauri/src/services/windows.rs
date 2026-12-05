use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    sync::{Arc, Mutex as StdMutex},
};

use serde::Serialize;
use sqlx::SqlitePool;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{
            ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_LOCK_VIOLATION, GENERIC_READ,
            GENERIC_WRITE, HANDLE,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
            LockFileEx, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
        },
        System::IO::OVERLAPPED,
    },
    core::PCWSTR,
};

use crate::repositories::settings::storage_path::{
    apply_owner_only_dacl_to_handle, ensure_storage_dir, validate_private_file_handle,
};

pub const MAX_RUN_LOG_BYTES: usize = 1_048_576;
pub const DEFAULT_LOG_QUERY_LIMIT: u16 = 500;
pub const MAX_LOG_QUERY_LIMIT: u16 = 1_000;
const RECENT_RUNS_LIMIT: i64 = 50;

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
pub enum ServiceHealthStatus {
    Unhealthy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HealthFailureReason {
    ConnectionFailed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHealthDto {
    pub status: ServiceHealthStatus,
    pub checked_at: Option<String>,
    pub last_healthy_at: Option<String>,
    pub http_status: Option<u16>,
    pub latency_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub failure_reason: Option<HealthFailureReason>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogBufferStatus {
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogUnavailableReason {
    SupervisorUnavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceLogEntryDto {
    pub sequence: u64,
    pub timestamp: String,
    pub stream: LogStream,
    pub text: String,
    pub truncated: bool,
    pub redacted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRunLogsDto {
    pub service_id: String,
    pub run_id: String,
    pub status: LogBufferStatus,
    pub unavailable_reason: Option<LogUnavailableReason>,
    pub entries: Vec<ServiceLogEntryDto>,
    pub first_retained_sequence: Option<u64>,
    pub last_sequence: u64,
    pub has_more_before: bool,
    pub gap_before_cursor: bool,
    pub retained_bytes: usize,
    pub max_bytes: usize,
    pub dropped_lines: u64,
    pub dropped_bytes: u64,
    pub truncated_lines: u64,
    pub redacted_count: u64,
}

impl ServiceRunLogsDto {
    pub fn unavailable(service_id: String, run_id: String, reason: LogUnavailableReason) -> Self {
        Self {
            service_id,
            run_id,
            status: LogBufferStatus::Unavailable,
            unavailable_reason: Some(reason),
            entries: Vec::new(),
            first_retained_sequence: None,
            last_sequence: 0,
            has_more_before: false,
            gap_before_cursor: false,
            retained_bytes: 0,
            max_bytes: MAX_RUN_LOG_BYTES,
            dropped_lines: 0,
            dropped_bytes: 0,
            truncated_lines: 0,
            redacted_count: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogQueryCursor {
    pub after_sequence: Option<u64>,
    pub before_sequence: Option<u64>,
    pub limit: usize,
}

impl LogQueryCursor {
    pub fn validate(
        after_sequence: Option<u64>,
        before_sequence: Option<u64>,
        limit: Option<u16>,
    ) -> Result<Self, &'static str> {
        if after_sequence.is_some() && before_sequence.is_some() {
            return Err("Specify at most one of afterSequence or beforeSequence.");
        }
        let clamped_limit = limit
            .unwrap_or(DEFAULT_LOG_QUERY_LIMIT)
            .clamp(1, MAX_LOG_QUERY_LIMIT) as usize;
        Ok(Self {
            after_sequence,
            before_sequence,
            limit: clamped_limit,
        })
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

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ForceStopResult {
    Cancelled,
}

#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("service supervisor is unavailable")]
    Unavailable,
    #[error("service run was not found")]
    RunNotFound,
    #[error("supervisor database operation failed")]
    Database(#[from] sqlx::Error),
}

pub struct ServiceLifecycleGuard {
    _guard: OwnedMutexGuard<()>,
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

struct SupervisorInner {
    pool: SqlitePool,
    profile_owner: bool,
    issue: String,
    project_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    service_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

#[derive(Clone)]
pub struct ServiceSupervisor {
    inner: Arc<SupervisorInner>,
    _profile_lock: Option<Arc<OwnedHandle>>,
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
        let (profile_owner, issue, lock_handle) = match lock.0 {
            LockOutcome::Acquired(handle) => (
                true,
                "Owned service supervision is not yet available in the Windows preview.".to_owned(),
                Some(Arc::new(handle)),
            ),
            LockOutcome::HeldByOther => (
                false,
                "Another DevOS instance already owns this profile.".to_owned(),
                None,
            ),
            LockOutcome::Failed => (
                false,
                "DevOS could not acquire the profile lock for this data directory.".to_owned(),
                None,
            ),
        };

        if profile_owner {
            let now = utc_now_rfc3339();
            let _ = sqlx::query(
                "UPDATE service_runs
                 SET state = 'unknown',
                     ended_at = COALESCE(ended_at, ?),
                     outcome_reason = COALESCE(outcome_reason, 'app_restarted')
                 WHERE state IN ('starting', 'running', 'stopping')",
            )
            .bind(&now)
            .execute(&pool)
            .await;
        }

        Self {
            inner: Arc::new(SupervisorInner {
                pool,
                profile_owner,
                issue,
                project_locks: StdMutex::new(HashMap::new()),
                service_locks: StdMutex::new(HashMap::new()),
            }),
            _profile_lock: lock_handle,
        }
    }

    pub fn ensure_profile_owner(&self) -> Result<(), SupervisorError> {
        if self.inner.profile_owner {
            Ok(())
        } else {
            Err(SupervisorError::Unavailable)
        }
    }

    pub async fn acquire_project_mutation_guard(
        &self,
        project_id: Uuid,
    ) -> Result<ServiceLifecycleGuard, SupervisorError> {
        let key = project_id.to_string();
        let mutex = {
            let mut locks = self.inner.project_locks.lock().unwrap();
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let guard = mutex.lock_owned().await;
        Ok(ServiceLifecycleGuard { _guard: guard })
    }

    pub async fn acquire_project_removal_guards(
        &self,
        service_ids: &[Uuid],
    ) -> Result<Vec<ServiceLifecycleGuard>, SupervisorError> {
        let mut sorted: Vec<String> = service_ids.iter().map(Uuid::to_string).collect();
        sorted.sort();
        sorted.dedup();
        let mutexes: Vec<Arc<AsyncMutex<()>>> = {
            let mut locks = self.inner.service_locks.lock().unwrap();
            sorted
                .into_iter()
                .map(|id| {
                    locks
                        .entry(id)
                        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                        .clone()
                })
                .collect()
        };
        let mut guards = Vec::with_capacity(mutexes.len());
        for mutex in mutexes {
            guards.push(ServiceLifecycleGuard {
                _guard: mutex.lock_owned().await,
            });
        }
        Ok(guards)
    }

    pub fn purge_project_state(&self, project_id: Uuid, service_ids: &[Uuid]) {
        self.inner
            .project_locks
            .lock()
            .unwrap()
            .remove(&project_id.to_string());
        let mut service_locks = self.inner.service_locks.lock().unwrap();
        for id in service_ids {
            service_locks.remove(&id.to_string());
        }
    }

    pub async fn begin_close_check(&self) -> usize {
        0
    }

    pub fn reopen_start_admission(&self) {}

    pub async fn active_owned_runs(&self) -> Vec<ActiveOwnedServiceRun> {
        Vec::new()
    }

    pub async fn list_runs(&self) -> Result<ServiceRunList, SupervisorError> {
        let rows: Vec<StoredRunRow> = sqlx::query_as(
            "SELECT id, service_id, state, started_at, ended_at, exit_code, signal, outcome_reason
             FROM service_runs
             ORDER BY started_at DESC, id DESC
             LIMIT ?",
        )
        .bind(RECENT_RUNS_LIMIT)
        .fetch_all(&self.inner.pool)
        .await?;

        let runs = rows
            .into_iter()
            .map(|row| ServiceRunDto {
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
            })
            .collect();

        Ok(ServiceRunList {
            runs,
            supervisor_available: false,
            supervisor_issue: Some(self.inner.issue.clone()),
        })
    }

    pub async fn get_run_logs(
        &self,
        run_id: Uuid,
        _cursor: LogQueryCursor,
    ) -> Result<ServiceRunLogsDto, SupervisorError> {
        let run_id_str = run_id.to_string();
        let service_id: Option<String> =
            sqlx::query_scalar("SELECT service_id FROM service_runs WHERE id = ?")
                .bind(&run_id_str)
                .fetch_optional(&self.inner.pool)
                .await?;
        let Some(service_id) = service_id else {
            return Err(SupervisorError::RunNotFound);
        };
        Ok(ServiceRunLogsDto::unavailable(
            service_id,
            run_id_str,
            LogUnavailableReason::SupervisorUnavailable,
        ))
    }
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
