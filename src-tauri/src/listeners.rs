mod processes;
mod projects;
mod tables;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tauri::async_runtime::{self, Mutex};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::repositories::{projects::StoredProject, settings::SettingsRepository};

pub(crate) use self::{
    processes::ProcessSnapshot,
    tables::{ListenerCounts, ListenerSnapshot},
};
use tables::Source;

const TABLE_CACHE_AGE: Duration = Duration::from_millis(750);
const TABLE_BUDGET: Duration = Duration::from_millis(200);
const SCAN_BUDGET: Duration = Duration::from_millis(250);
const IPC_DEADLINE: Duration = Duration::from_millis(650);
const PROJECT_LIMIT: i64 = 4_096;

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
    MultipleProcesses,
    OutsideRegisteredProjects,
    RegistryUnavailable,
    ProjectRootUnavailable,
    CwdUnavailable,
}

impl IssueCode {
    fn from_io(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::SourceMissing,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            _ => Self::ReadFailed,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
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

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn into_issues(self, source: Source) -> impl Iterator<Item = Issue> {
        self.0.into_iter().map(move |(code, affected_count)| Issue {
            source,
            code,
            affected_count,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ReadError {
    Internal,
    Timeout,
    Paused,
    Busy,
}

#[derive(Clone, Default)]
pub(crate) struct Listeners {
    tables: Arc<Mutex<Option<CachedTables>>>,
    process_scan: Arc<Mutex<()>>,
    generation: Arc<AtomicU64>,
}

struct CachedTables {
    completed_at: Instant,
    snapshot: Arc<ListenerSnapshot>,
}

impl Listeners {
    pub(crate) fn mark_inactive(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) async fn counts(&self) -> Result<ListenerCounts, ReadError> {
        Ok(self.snapshot().await?.counts())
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
        let work = async_runtime::spawn_blocking(move || {
            if Instant::now() >= deadline.into_std() {
                return Err(ReadError::Timeout);
            }
            let snapshot = tables::read(Path::new("/proc"), Instant::now() + TABLE_BUDGET)
                .map(Arc::new)
                .map_err(|_| ReadError::Internal)?;
            *cache = Some(CachedTables {
                completed_at: Instant::now(),
                snapshot: Arc::clone(&snapshot),
            });
            Ok(snapshot)
        });
        tokio::time::timeout_at(deadline, work)
            .await
            .map_err(|_| ReadError::Timeout)?
            .map_err(|_| ReadError::Internal)?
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
        let work = async_runtime::spawn_blocking(move || {
            let _guard = guard;
            let cancelled = || generation.load(Ordering::Relaxed) != start_generation;
            if cancelled() {
                return Err(ReadError::Paused);
            }
            if Instant::now() >= deadline {
                return Err(ReadError::Timeout);
            }
            let scan = processes::read(
                Path::new("/proc"),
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

fn utc_now() -> Result<String, time::error::Format> {
    OffsetDateTime::now_utc().format(&Rfc3339)
}
