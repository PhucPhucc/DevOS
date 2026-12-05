mod http_framing;
pub(crate) mod logs;
#[cfg(windows)]
mod named_pipe_http;
mod sanitize;
#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
mod unix_http;

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};

use crate::{
    repositories::projects::Project,
    services::logs::{LogQueryCursor, redact_log_line},
};

pub(crate) use self::logs::ContainerLogsDto;

#[cfg(windows)]
use self::named_pipe_http::{
    VerifiedSocket, get_json_bytes, open_get_stream, post_empty, resolve_docker_socket,
};
#[cfg(target_os = "linux")]
use self::unix_http::{
    VerifiedSocket, get_json_bytes, open_get_stream, post_empty, resolve_docker_socket,
};
use self::{
    http_framing::{
        HttpBodyReader, MAX_ACTION_ERROR_BYTES, MAX_LIST_BODY_BYTES, MAX_VERSION_OR_DETAIL_BYTES,
        ProbeError, SocketScope, action_deadline, default_deadline,
    },
    logs::ContainerLogManager,
    sanitize::{
        build_env_preview, clamp_safe_u64, extract_compose_metadata, format_unix_rfc3339,
        sanitize_command_string, sanitize_command_tokens, sanitize_display_text,
        sanitize_docker_timestamp, sanitize_optional_display, validate_container_id,
    },
};

const COALESCE_FOR: Duration = Duration::from_secs(1);
const GATE_WAIT: Duration = Duration::from_millis(150);
const ACTION_GATE_WAIT: Duration = Duration::from_millis(500);
const MAX_CONTAINERS: usize = 512;
const MAX_IMAGES: usize = 512;
const MAX_NETWORKS: usize = 256;
const MAX_VOLUMES: usize = 256;
const MIN_DOCKER_API: (u32, u32) = (1, 41);
const TARGET_DOCKER_API: (u32, u32) = (1, 47);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) trait DockerSource: Send + Sync {
    fn resolve_socket(&self) -> Result<VerifiedSocket, ProbeError>;
    fn get_json<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        max_body_bytes: usize,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<u8>, ProbeError>>;
    fn post_action<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        max_body_bytes: usize,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<(u16, Vec<u8>), ProbeError>>;
    fn open_log_stream<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<(u16, HttpBodyReader), ProbeError>>;
}

struct DefaultDockerSource;

impl DockerSource for DefaultDockerSource {
    fn resolve_socket(&self) -> Result<VerifiedSocket, ProbeError> {
        resolve_docker_socket()
    }

    fn get_json<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        max_body_bytes: usize,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Vec<u8>, ProbeError>> {
        Box::pin(get_json_bytes(
            socket,
            request_path,
            max_body_bytes,
            deadline,
        ))
    }

    fn post_action<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        max_body_bytes: usize,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<(u16, Vec<u8>), ProbeError>> {
        Box::pin(post_empty(socket, request_path, max_body_bytes, deadline))
    }

    fn open_log_stream<'a>(
        &'a self,
        socket: &'a VerifiedSocket,
        request_path: &'a str,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<(u16, HttpBodyReader), ProbeError>> {
        Box::pin(open_get_stream(socket, request_path, deadline))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AdapterStatus {
    Disabled,
    Available,
    SocketMissing,
    PermissionDenied,
    DaemonUnavailable,
    UnsupportedApi,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerState {
    Running,
    Paused,
    Restarting,
    Exited,
    Created,
    Dead,
    Removing,
    Unknown,
}

impl ContainerState {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "restarting" => Self::Restarting,
            "exited" => Self::Exited,
            "created" => Self::Created,
            "dead" => Self::Dead,
            "removing" => Self::Removing,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerHealthStatus {
    Healthy,
    Unhealthy,
    Starting,
    None,
}

impl ContainerHealthStatus {
    fn from_status_text(status: &str) -> Self {
        let lower = status.to_ascii_lowercase();
        if lower.contains("(unhealthy)") {
            Self::Unhealthy
        } else if lower.contains("(healthy)") {
            Self::Healthy
        } else if lower.contains("(health: starting)") {
            Self::Starting
        } else {
            Self::None
        }
    }

    fn from_api_status(status: Option<&str>) -> Self {
        match status
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("healthy") => Self::Healthy,
            Some("unhealthy") => Self::Unhealthy,
            Some("starting") => Self::Starting,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PortProtocol {
    Tcp,
    Udp,
    Sctp,
    Other,
}

impl PortProtocol {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tcp" => Self::Tcp,
            "udp" => Self::Udp,
            "sctp" => Self::Sctp,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PortBindScope {
    Loopback,
    Wildcard,
    Specific,
    Internal,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerPortBinding {
    pub container_port: u16,
    pub protocol: PortProtocol,
    pub host_ip: Option<String>,
    pub host_port: Option<u16>,
    pub scope: PortBindScope,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeMetadata {
    pub project: String,
    pub service: Option<String>,
    pub container_number: Option<u32>,
    pub one_off: bool,
    pub project_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerSummary {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub image: String,
    pub command_preview: String,
    pub state: ContainerState,
    pub status_text: String,
    pub health: ContainerHealthStatus,
    pub created_at: Option<String>,
    pub ports: Vec<ContainerPortBinding>,
    pub compose: Option<ComposeMetadata>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSummary {
    pub id: String,
    pub short_id: String,
    pub repository: String,
    pub tag: String,
    pub size_bytes: u64,
    pub containers_count: Option<u64>,
    pub created_at: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSummary {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    pub attachable: bool,
    pub compose_project: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeSummary {
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub created_at: Option<String>,
    pub compose_project: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerIssueSource {
    Engine,
    Containers,
    Images,
    Networks,
    Volumes,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ContainerIssueCode {
    LimitReached,
    ReadFailed,
    MalformedData,
    Timeout,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerIssue {
    pub source: ContainerIssueSource,
    pub code: ContainerIssueCode,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerInventorySnapshot {
    pub sampled_at: String,
    pub adapter_status: AdapterStatus,
    pub socket_scope: Option<SocketScope>,
    pub engine_version: Option<String>,
    pub api_version: Option<String>,
    pub containers: Vec<ContainerSummary>,
    pub images: Vec<ImageSummary>,
    pub networks: Vec<NetworkSummary>,
    pub volumes: Vec<VolumeSummary>,
    pub issues: Vec<ContainerIssue>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerNetworkAttachment {
    pub network_name: String,
    pub ipv4_address: Option<String>,
    pub ipv6_address: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerMountKind {
    Bind,
    Volume,
    Tmpfs,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerMountSummary {
    pub kind: ContainerMountKind,
    pub volume_name: Option<String>,
    pub destination: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerEnvPreview {
    pub visible_names: Vec<String>,
    pub redacted_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerDetail {
    pub sampled_at: String,
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub state: ContainerState,
    pub status_text: String,
    pub health: ContainerHealthStatus,
    pub exit_code: Option<i64>,
    pub error_message: Option<String>,
    pub created_at: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub command: Vec<String>,
    pub working_dir: Option<String>,
    pub restart_policy: Option<String>,
    pub restart_max_retries: Option<u32>,
    pub network_mode: Option<String>,
    pub ports: Vec<ContainerPortBinding>,
    pub networks: Vec<ContainerNetworkAttachment>,
    pub mounts: Vec<ContainerMountSummary>,
    pub env_preview: ContainerEnvPreview,
    pub compose: Option<ComposeMetadata>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContainerDetailError {
    InvalidId,
    PermissionDenied,
    Timeout,
    NotFound,
    Unavailable(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContainerLogError {
    InvalidId,
    InvalidCursor(&'static str),
    PermissionDenied,
    NotFound,
    Unavailable(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
}

impl ContainerAction {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }

    pub fn title_label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ContainerActionResult {
    Completed { detail: Box<ContainerDetail> },
    AlreadyInState { detail: Box<ContainerDetail> },
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedContainerAction {
    pub full_id: String,
    pub short_id: String,
    pub name: String,
    pub image: String,
    pub raw_image_id: Option<String>,
    pub raw_created: Option<String>,
    pub state: ContainerState,
    pub compose: Option<ComposeMetadata>,
    pub action: ContainerAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrepareActionOutcome {
    AlreadyInState(Box<ContainerDetail>),
    NeedsConfirmation(Box<PreparedContainerAction>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContainerActionError {
    InvalidId,
    PermissionDenied,
    Timeout,
    NotFound,
    ActionInProgress,
    IdentityChanged,
    InvalidState(String),
    Failed(String),
    Unavailable(String),
}

struct InFlightActionGuard<'a> {
    set: &'a StdMutex<HashSet<String>>,
    full_id: String,
}

impl Drop for InFlightActionGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.full_id);
    }
}

struct CachedInventory {
    at: Instant,
    projects_fingerprint: Vec<(String, String, bool)>,
    snapshot: ContainerInventorySnapshot,
}

pub(crate) struct Containers {
    gate: Arc<Semaphore>,
    action_gate: Arc<Semaphore>,
    in_flight_actions: StdMutex<HashSet<String>>,
    source: Arc<dyn DockerSource>,
    cache: Mutex<Option<CachedInventory>>,
    logs: ContainerLogManager,
}

impl Default for Containers {
    fn default() -> Self {
        Self::with_source(Arc::new(DefaultDockerSource))
    }
}

impl Containers {
    pub(crate) fn with_source(source: Arc<dyn DockerSource>) -> Self {
        Self::with_source_and_lease(source, logs::CONTAINER_LOG_OBSERVER_LEASE)
    }

    pub(crate) fn with_source_and_lease(
        source: Arc<dyn DockerSource>,
        lease_duration: Duration,
    ) -> Self {
        Self {
            gate: Arc::new(Semaphore::new(1)),
            action_gate: Arc::new(Semaphore::new(2)),
            in_flight_actions: StdMutex::new(HashSet::new()),
            source,
            cache: Mutex::new(None),
            logs: ContainerLogManager::new(lease_duration),
        }
    }

    pub fn disabled_snapshot() -> ContainerInventorySnapshot {
        ContainerInventorySnapshot {
            sampled_at: now_rfc3339(),
            adapter_status: AdapterStatus::Disabled,
            socket_scope: None,
            engine_version: None,
            api_version: None,
            containers: Vec::new(),
            images: Vec::new(),
            networks: Vec::new(),
            volumes: Vec::new(),
            issues: Vec::new(),
        }
    }

    pub async fn clear_cache(&self) {
        *self.cache.lock().await = None;
        self.logs.clear_all().await;
    }

    pub async fn inventory(&self, projects: &[Project]) -> ContainerInventorySnapshot {
        let fingerprint = projects_fingerprint(projects);
        {
            let guard = self.cache.lock().await;
            if let Some(cached) = guard.as_ref()
                && cached.at.elapsed() < COALESCE_FOR
                && cached.projects_fingerprint == fingerprint
            {
                return cached.snapshot.clone();
            }
        }

        let Ok(_permit) = tokio::time::timeout(GATE_WAIT, self.gate.clone().acquire_owned()).await
        else {
            return ContainerInventorySnapshot {
                sampled_at: now_rfc3339(),
                adapter_status: AdapterStatus::DaemonUnavailable,
                socket_scope: None,
                engine_version: None,
                api_version: None,
                containers: Vec::new(),
                images: Vec::new(),
                networks: Vec::new(),
                volumes: Vec::new(),
                issues: vec![ContainerIssue {
                    source: ContainerIssueSource::Engine,
                    code: ContainerIssueCode::Timeout,
                    message: "Another Docker socket probe is still completing.".to_owned(),
                }],
            };
        };

        {
            let guard = self.cache.lock().await;
            if let Some(cached) = guard.as_ref()
                && cached.at.elapsed() < COALESCE_FOR
                && cached.projects_fingerprint == fingerprint
            {
                return cached.snapshot.clone();
            }
        }

        let snapshot = self.collect_inventory(projects).await;
        if snapshot.adapter_status == AdapterStatus::Available {
            *self.cache.lock().await = Some(CachedInventory {
                at: Instant::now(),
                projects_fingerprint: fingerprint,
                snapshot: snapshot.clone(),
            });
        } else {
            *self.cache.lock().await = None;
        }
        snapshot
    }

    pub async fn inspect_container(
        &self,
        raw_id: &str,
        projects: &[Project],
    ) -> Result<ContainerDetail, ContainerDetailError> {
        let Some(container_id) = validate_container_id(raw_id) else {
            return Err(ContainerDetailError::InvalidId);
        };

        let Ok(_permit) = tokio::time::timeout(GATE_WAIT, self.gate.clone().acquire_owned()).await
        else {
            return Err(ContainerDetailError::Timeout);
        };

        let socket = self.source.resolve_socket().map_err(map_detail_error)?;
        let deadline = default_deadline();
        let version_bytes = self
            .source
            .get_json(&socket, "/version", MAX_VERSION_OR_DETAIL_BYTES, deadline)
            .await
            .map_err(map_detail_error)?;
        let negotiated = parse_and_negotiate_version(&version_bytes)
            .map_err(ContainerDetailError::Unavailable)?;

        let path = format!("/{}/containers/{container_id}/json", negotiated.api_prefix);
        let detail_bytes = self
            .source
            .get_json(&socket, &path, MAX_VERSION_OR_DETAIL_BYTES, deadline)
            .await
            .map_err(map_detail_error)?;

        parse_container_detail(&detail_bytes, projects).ok_or_else(|| {
            ContainerDetailError::Unavailable(
                "Docker returned malformed container inspect data.".to_owned(),
            )
        })
    }

    pub async fn prepare_action(
        &self,
        raw_id: &str,
        action: ContainerAction,
        projects: &[Project],
    ) -> Result<PrepareActionOutcome, ContainerActionError> {
        let Some(container_id) = validate_container_id(raw_id) else {
            return Err(ContainerActionError::InvalidId);
        };

        {
            let guard = self
                .in_flight_actions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard
                .iter()
                .any(|active_id| active_id.starts_with(&container_id))
            {
                return Err(ContainerActionError::ActionInProgress);
            }
        }

        let socket = self
            .source
            .resolve_socket()
            .map_err(map_action_probe_error)?;
        let deadline = default_deadline();
        let version_bytes = self
            .source
            .get_json(&socket, "/version", MAX_VERSION_OR_DETAIL_BYTES, deadline)
            .await
            .map_err(map_action_probe_error)?;
        let negotiated = parse_and_negotiate_version(&version_bytes)
            .map_err(ContainerActionError::Unavailable)?;

        let path = format!("/{}/containers/{container_id}/json", negotiated.api_prefix);
        let detail_bytes = self
            .source
            .get_json(&socket, &path, MAX_VERSION_OR_DETAIL_BYTES, deadline)
            .await
            .map_err(map_action_probe_error)?;
        let (detail, raw_image_id, raw_created) =
            parse_container_inspect_parts(&detail_bytes, projects).ok_or_else(|| {
                ContainerActionError::Unavailable(
                    "Docker returned malformed container inspect data.".to_owned(),
                )
            })?;

        if let Some(outcome) = evaluate_action_eligibility(&detail, action)? {
            return Ok(outcome);
        }

        Ok(PrepareActionOutcome::NeedsConfirmation(Box::new(
            PreparedContainerAction {
                full_id: detail.id,
                short_id: detail.short_id,
                name: detail.name,
                image: detail.image,
                raw_image_id,
                raw_created,
                state: detail.state,
                compose: detail.compose,
                action,
            },
        )))
    }

    pub async fn commit_action(
        &self,
        prepared: &PreparedContainerAction,
        projects: &[Project],
    ) -> Result<ContainerActionResult, ContainerActionError> {
        {
            let mut guard = self
                .in_flight_actions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !guard.insert(prepared.full_id.clone()) {
                return Err(ContainerActionError::ActionInProgress);
            }
        }
        let _in_flight = InFlightActionGuard {
            set: &self.in_flight_actions,
            full_id: prepared.full_id.clone(),
        };

        let Ok(_permit) =
            tokio::time::timeout(ACTION_GATE_WAIT, self.action_gate.clone().acquire_owned()).await
        else {
            return Err(ContainerActionError::Timeout);
        };

        let socket = self
            .source
            .resolve_socket()
            .map_err(map_action_probe_error)?;
        let inspect_deadline = default_deadline();
        let version_bytes = self
            .source
            .get_json(
                &socket,
                "/version",
                MAX_VERSION_OR_DETAIL_BYTES,
                inspect_deadline,
            )
            .await
            .map_err(map_action_probe_error)?;
        let negotiated = parse_and_negotiate_version(&version_bytes)
            .map_err(ContainerActionError::Unavailable)?;

        let inspect_path = format!(
            "/{}/containers/{}/json",
            negotiated.api_prefix, prepared.full_id
        );
        let pre_bytes = self
            .source
            .get_json(
                &socket,
                &inspect_path,
                MAX_VERSION_OR_DETAIL_BYTES,
                inspect_deadline,
            )
            .await
            .map_err(map_action_probe_error)?;
        let (pre_detail, pre_raw_image_id, pre_raw_created) =
            parse_container_inspect_parts(&pre_bytes, projects).ok_or_else(|| {
                ContainerActionError::Unavailable(
                    "Docker returned malformed container inspect data.".to_owned(),
                )
            })?;

        if pre_detail.id != prepared.full_id
            || pre_raw_image_id != prepared.raw_image_id
            || pre_raw_created != prepared.raw_created
        {
            return Err(ContainerActionError::IdentityChanged);
        }

        if let Some(PrepareActionOutcome::AlreadyInState(detail)) =
            evaluate_action_eligibility(&pre_detail, prepared.action)?
        {
            return Ok(ContainerActionResult::AlreadyInState { detail });
        }

        let action_path = match prepared.action {
            ContainerAction::Start => {
                format!(
                    "/{}/containers/{}/start",
                    negotiated.api_prefix, prepared.full_id
                )
            }
            ContainerAction::Stop => format!(
                "/{}/containers/{}/stop?t=10",
                negotiated.api_prefix, prepared.full_id
            ),
            ContainerAction::Restart => format!(
                "/{}/containers/{}/restart?t=10",
                negotiated.api_prefix, prepared.full_id
            ),
        };

        let (status, body) = self
            .source
            .post_action(
                &socket,
                &action_path,
                MAX_ACTION_ERROR_BYTES,
                action_deadline(),
            )
            .await
            .map_err(map_action_probe_error)?;

        *self.cache.lock().await = None;

        match status {
            200 | 204 => {
                if matches!(
                    prepared.action,
                    ContainerAction::Start | ContainerAction::Restart
                ) {
                    self.logs.invalidate_container(&prepared.full_id).await;
                }
                let post_bytes = self
                    .source
                    .get_json(
                        &socket,
                        &inspect_path,
                        MAX_VERSION_OR_DETAIL_BYTES,
                        default_deadline(),
                    )
                    .await
                    .map_err(map_action_probe_error)?;
                let detail = parse_container_detail(&post_bytes, projects).ok_or_else(|| {
                    ContainerActionError::Unavailable(
                        "Docker returned malformed container inspect data.".to_owned(),
                    )
                })?;
                Ok(ContainerActionResult::Completed {
                    detail: Box::new(detail),
                })
            }
            304 => {
                let post_bytes = self
                    .source
                    .get_json(
                        &socket,
                        &inspect_path,
                        MAX_VERSION_OR_DETAIL_BYTES,
                        default_deadline(),
                    )
                    .await
                    .map_err(map_action_probe_error)?;
                let detail = parse_container_detail(&post_bytes, projects).ok_or_else(|| {
                    ContainerActionError::Unavailable(
                        "Docker returned malformed container inspect data.".to_owned(),
                    )
                })?;
                Ok(ContainerActionResult::AlreadyInState {
                    detail: Box::new(detail),
                })
            }
            other => Err(ContainerActionError::Failed(extract_docker_error_message(
                &body,
                other,
                prepared.action,
            ))),
        }
    }

    pub async fn get_container_logs(
        &self,
        raw_id: &str,
        session_id: Option<&str>,
        after_sequence: Option<u64>,
        before_sequence: Option<u64>,
        limit: Option<u16>,
    ) -> Result<ContainerLogsDto, ContainerLogError> {
        let Some(container_id) = validate_container_id(raw_id) else {
            return Err(ContainerLogError::InvalidId);
        };

        if let Some(sid) = session_id
            && (sid.is_empty() || sid.len() > 64 || !sid.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(ContainerLogError::InvalidCursor(
                "The container log session ID is invalid.",
            ));
        }

        let cursor = LogQueryCursor::validate(after_sequence, before_sequence, limit)
            .map_err(ContainerLogError::InvalidCursor)?;

        if let Some(session) = self.logs.existing_session_if_valid(&container_id).await {
            return Ok(self.logs.query_session(&session, session_id, cursor).await);
        }

        let socket = self.source.resolve_socket().map_err(map_log_probe_error)?;
        let deadline = default_deadline();
        let version_bytes = self
            .source
            .get_json(&socket, "/version", MAX_VERSION_OR_DETAIL_BYTES, deadline)
            .await
            .map_err(map_log_probe_error)?;
        let negotiated =
            parse_and_negotiate_version(&version_bytes).map_err(ContainerLogError::Unavailable)?;

        let inspect_path = format!("/{}/containers/{container_id}/json", negotiated.api_prefix);
        let detail_bytes = self
            .source
            .get_json(
                &socket,
                &inspect_path,
                MAX_VERSION_OR_DETAIL_BYTES,
                deadline,
            )
            .await
            .map_err(map_log_probe_error)?;

        let raw_inspect: DockerContainerInspect =
            serde_json::from_slice(&detail_bytes).map_err(|_| {
                ContainerLogError::Unavailable(
                    "Docker returned malformed container inspect data.".to_owned(),
                )
            })?;
        let full_id = validate_container_id(&raw_inspect.id).ok_or_else(|| {
            ContainerLogError::Unavailable(
                "Docker returned malformed container inspect data.".to_owned(),
            )
        })?;

        if full_id != container_id
            && let Some(session) = self.logs.existing_session_if_valid(&full_id).await
        {
            return Ok(self.logs.query_session(&session, session_id, cursor).await);
        }

        let state = raw_inspect
            .state
            .as_ref()
            .and_then(|s| s.status.as_deref())
            .map(ContainerState::parse)
            .unwrap_or(ContainerState::Unknown);
        let follow = matches!(
            state,
            ContainerState::Running | ContainerState::Paused | ContainerState::Restarting
        );
        let tty = raw_inspect
            .config
            .as_ref()
            .and_then(|c| c.tty)
            .unwrap_or(false);

        let logs_path = format!(
            "/{}/containers/{full_id}/logs?stdout=1&stderr=1&timestamps=0&tail={}&follow={}",
            negotiated.api_prefix,
            logs::INITIAL_LOG_TAIL_LINES,
            if follow { "1" } else { "0" }
        );
        let (status, mut reader) = self
            .source
            .open_log_stream(&socket, &logs_path, default_deadline())
            .await
            .map_err(map_log_probe_error)?;

        if status != 200 {
            let body = reader
                .read_all_bounded(MAX_ACTION_ERROR_BYTES)
                .await
                .unwrap_or_default();
            let detail = extract_sanitized_docker_error_text(&body)
                .map(|msg| format!("Docker could not stream container logs: {msg}"))
                .unwrap_or_else(|| {
                    format!("Docker Engine rejected the container log request (HTTP {status}).")
                });
            return Err(ContainerLogError::Unavailable(detail));
        }

        let session = self.logs.install_and_spawn(full_id, reader, tty).await;
        Ok(self.logs.query_session(&session, session_id, cursor).await)
    }

    #[cfg(test)]
    pub(crate) fn log_manager(&self) -> &ContainerLogManager {
        &self.logs
    }

    async fn collect_inventory(&self, projects: &[Project]) -> ContainerInventorySnapshot {
        let sampled_at = now_rfc3339();
        let socket = match self.source.resolve_socket() {
            Ok(socket) => socket,
            Err(error) => return snapshot_from_probe_error(sampled_at, None, error),
        };

        let deadline = default_deadline();
        let version_bytes = match self
            .source
            .get_json(&socket, "/version", MAX_VERSION_OR_DETAIL_BYTES, deadline)
            .await
        {
            Ok(bytes) => bytes,
            Err(error) => {
                let scope = (!matches!(error, ProbeError::SocketMissing)).then_some(socket.scope);
                return snapshot_from_probe_error(sampled_at, scope, error);
            }
        };

        let negotiated = match parse_and_negotiate_version(&version_bytes) {
            Ok(version) => version,
            Err(message) => {
                return ContainerInventorySnapshot {
                    sampled_at,
                    adapter_status: AdapterStatus::UnsupportedApi,
                    socket_scope: Some(socket.scope),
                    engine_version: None,
                    api_version: None,
                    containers: Vec::new(),
                    images: Vec::new(),
                    networks: Vec::new(),
                    volumes: Vec::new(),
                    issues: vec![ContainerIssue {
                        source: ContainerIssueSource::Engine,
                        code: ContainerIssueCode::ReadFailed,
                        message,
                    }],
                };
            }
        };

        let mut issues = Vec::new();

        let containers = match self
            .source
            .get_json(
                &socket,
                &format!("/{}/containers/json?all=1", negotiated.api_prefix),
                MAX_LIST_BODY_BYTES,
                deadline,
            )
            .await
        {
            Ok(bytes) => match parse_containers_list(&bytes, projects, &mut issues) {
                Some(items) => items,
                None => {
                    issues.push(ContainerIssue {
                        source: ContainerIssueSource::Containers,
                        code: ContainerIssueCode::MalformedData,
                        message: "Docker returned unrecognized container list JSON.".to_owned(),
                    });
                    Vec::new()
                }
            },
            Err(ProbeError::Timeout) => {
                return snapshot_from_probe_error(
                    sampled_at,
                    Some(socket.scope),
                    ProbeError::Timeout,
                );
            }
            Err(error) => {
                issues.push(issue_from_sub_error(
                    ContainerIssueSource::Containers,
                    "containers",
                    error,
                ));
                Vec::new()
            }
        };

        let images = match self
            .source
            .get_json(
                &socket,
                &format!("/{}/images/json", negotiated.api_prefix),
                MAX_LIST_BODY_BYTES,
                deadline,
            )
            .await
        {
            Ok(bytes) => match parse_images_list(&bytes, &mut issues) {
                Some(items) => items,
                None => {
                    issues.push(ContainerIssue {
                        source: ContainerIssueSource::Images,
                        code: ContainerIssueCode::MalformedData,
                        message: "Docker returned unrecognized image list JSON.".to_owned(),
                    });
                    Vec::new()
                }
            },
            Err(error) => {
                issues.push(issue_from_sub_error(
                    ContainerIssueSource::Images,
                    "images",
                    error,
                ));
                Vec::new()
            }
        };

        let networks = match self
            .source
            .get_json(
                &socket,
                &format!("/{}/networks", negotiated.api_prefix),
                MAX_LIST_BODY_BYTES,
                deadline,
            )
            .await
        {
            Ok(bytes) => match parse_networks_list(&bytes, &mut issues) {
                Some(items) => items,
                None => {
                    issues.push(ContainerIssue {
                        source: ContainerIssueSource::Networks,
                        code: ContainerIssueCode::MalformedData,
                        message: "Docker returned unrecognized network list JSON.".to_owned(),
                    });
                    Vec::new()
                }
            },
            Err(error) => {
                issues.push(issue_from_sub_error(
                    ContainerIssueSource::Networks,
                    "networks",
                    error,
                ));
                Vec::new()
            }
        };

        let volumes = match self
            .source
            .get_json(
                &socket,
                &format!("/{}/volumes", negotiated.api_prefix),
                MAX_LIST_BODY_BYTES,
                deadline,
            )
            .await
        {
            Ok(bytes) => match parse_volumes_list(&bytes, &mut issues) {
                Some(items) => items,
                None => {
                    issues.push(ContainerIssue {
                        source: ContainerIssueSource::Volumes,
                        code: ContainerIssueCode::MalformedData,
                        message: "Docker returned unrecognized volume list JSON.".to_owned(),
                    });
                    Vec::new()
                }
            },
            Err(error) => {
                issues.push(issue_from_sub_error(
                    ContainerIssueSource::Volumes,
                    "volumes",
                    error,
                ));
                Vec::new()
            }
        };

        ContainerInventorySnapshot {
            sampled_at,
            adapter_status: AdapterStatus::Available,
            socket_scope: Some(socket.scope),
            engine_version: negotiated.engine_version,
            api_version: Some(negotiated.api_version_str),
            containers,
            images,
            networks,
            volumes,
            issues,
        }
    }
}

fn projects_fingerprint(projects: &[Project]) -> Vec<(String, String, bool)> {
    use crate::repositories::projects::RootState;
    projects
        .iter()
        .map(|project| {
            (
                project.id().to_owned(),
                project.canonical_path().to_owned(),
                project.root_state() == RootState::Available,
            )
        })
        .collect()
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn snapshot_from_probe_error(
    sampled_at: String,
    socket_scope: Option<SocketScope>,
    error: ProbeError,
) -> ContainerInventorySnapshot {
    let (adapter_status, issue) = match error {
        ProbeError::SocketMissing => {
            #[cfg(windows)]
            let missing_issue = Some(ContainerIssue {
                source: ContainerIssueSource::Engine,
                code: ContainerIssueCode::ReadFailed,
                message: r"DevOS checked \\.\pipe\docker_engine and \\.\pipe\docker_engine_linux. Start Docker Desktop or Docker Engine on Windows to inspect containers.".to_owned(),
            });
            #[cfg(not(windows))]
            let missing_issue = None;
            (AdapterStatus::SocketMissing, missing_issue)
        }
        ProbeError::PermissionDenied => (AdapterStatus::PermissionDenied, None),
        ProbeError::DaemonUnavailable => (AdapterStatus::DaemonUnavailable, None),
        ProbeError::Timeout => (
            AdapterStatus::DaemonUnavailable,
            Some(ContainerIssue {
                source: ContainerIssueSource::Engine,
                code: ContainerIssueCode::Timeout,
                #[cfg(windows)]
                message: r"Docker Desktop named pipe (\\.\pipe\docker_engine) timed out."
                    .to_owned(),
                #[cfg(not(windows))]
                message: "Docker Engine socket timed out.".to_owned(),
            }),
        ),
        ProbeError::UnsupportedSocket(message) => (
            AdapterStatus::UnsupportedApi,
            Some(ContainerIssue {
                source: ContainerIssueSource::Engine,
                code: ContainerIssueCode::ReadFailed,
                message,
            }),
        ),
        ProbeError::ProtocolError(message) => (
            AdapterStatus::DaemonUnavailable,
            Some(ContainerIssue {
                source: ContainerIssueSource::Engine,
                code: ContainerIssueCode::MalformedData,
                message,
            }),
        ),
        ProbeError::HttpStatus(code) => (
            AdapterStatus::UnsupportedApi,
            Some(ContainerIssue {
                source: ContainerIssueSource::Engine,
                code: ContainerIssueCode::ReadFailed,
                message: format!("Docker Engine returned HTTP {code} for /version."),
            }),
        ),
        ProbeError::NotFound => (
            AdapterStatus::UnsupportedApi,
            Some(ContainerIssue {
                source: ContainerIssueSource::Engine,
                code: ContainerIssueCode::ReadFailed,
                message: "Docker Engine /version endpoint was not found.".to_owned(),
            }),
        ),
    };

    ContainerInventorySnapshot {
        sampled_at,
        adapter_status,
        socket_scope,
        engine_version: None,
        api_version: None,
        containers: Vec::new(),
        images: Vec::new(),
        networks: Vec::new(),
        volumes: Vec::new(),
        issues: issue.into_iter().collect(),
    }
}

fn issue_from_sub_error(
    source: ContainerIssueSource,
    label: &str,
    error: ProbeError,
) -> ContainerIssue {
    match error {
        ProbeError::Timeout => ContainerIssue {
            source,
            code: ContainerIssueCode::Timeout,
            message: format!("Timed out reading Docker {label}."),
        },
        ProbeError::ProtocolError(message) => ContainerIssue {
            source,
            code: ContainerIssueCode::MalformedData,
            message,
        },
        _ => ContainerIssue {
            source,
            code: ContainerIssueCode::ReadFailed,
            message: format!("Could not read Docker {label}."),
        },
    }
}

fn map_detail_error(error: ProbeError) -> ContainerDetailError {
    match error {
        ProbeError::PermissionDenied => ContainerDetailError::PermissionDenied,
        ProbeError::Timeout => ContainerDetailError::Timeout,
        ProbeError::NotFound => ContainerDetailError::NotFound,
        ProbeError::SocketMissing => ContainerDetailError::Unavailable(
            #[cfg(windows)]
            r"Docker Desktop named pipe (\\.\pipe\docker_engine) was not found.".to_owned(),
            #[cfg(not(windows))]
            "Docker Engine socket was not found.".to_owned(),
        ),
        ProbeError::DaemonUnavailable => {
            ContainerDetailError::Unavailable("Docker Engine daemon is not responding.".to_owned())
        }
        ProbeError::UnsupportedSocket(msg) | ProbeError::ProtocolError(msg) => {
            ContainerDetailError::Unavailable(msg)
        }
        ProbeError::HttpStatus(code) => {
            ContainerDetailError::Unavailable(format!("Docker Engine returned HTTP {code}."))
        }
    }
}

fn map_action_probe_error(error: ProbeError) -> ContainerActionError {
    match error {
        ProbeError::PermissionDenied => ContainerActionError::PermissionDenied,
        ProbeError::Timeout => ContainerActionError::Timeout,
        ProbeError::NotFound => ContainerActionError::NotFound,
        ProbeError::SocketMissing => ContainerActionError::Unavailable(
            #[cfg(windows)]
            r"Docker Desktop named pipe (\\.\pipe\docker_engine) was not found.".to_owned(),
            #[cfg(not(windows))]
            "Docker Engine socket was not found.".to_owned(),
        ),
        ProbeError::DaemonUnavailable => {
            ContainerActionError::Unavailable("Docker Engine daemon is not responding.".to_owned())
        }
        ProbeError::UnsupportedSocket(msg) | ProbeError::ProtocolError(msg) => {
            ContainerActionError::Unavailable(msg)
        }
        ProbeError::HttpStatus(code) => {
            ContainerActionError::Unavailable(format!("Docker Engine returned HTTP {code}."))
        }
    }
}

fn evaluate_action_eligibility(
    detail: &ContainerDetail,
    action: ContainerAction,
) -> Result<Option<PrepareActionOutcome>, ContainerActionError> {
    if matches!(
        detail.state,
        ContainerState::Removing | ContainerState::Dead
    ) {
        return Err(ContainerActionError::InvalidState(
            "This container cannot run lifecycle actions in its current state.".to_owned(),
        ));
    }
    if action == ContainerAction::Start && detail.state == ContainerState::Running {
        return Ok(Some(PrepareActionOutcome::AlreadyInState(Box::new(
            detail.clone(),
        ))));
    }
    if action == ContainerAction::Stop
        && matches!(
            detail.state,
            ContainerState::Exited | ContainerState::Created
        )
    {
        return Ok(Some(PrepareActionOutcome::AlreadyInState(Box::new(
            detail.clone(),
        ))));
    }
    Ok(None)
}

#[derive(Deserialize)]
struct DockerErrorPayload {
    message: Option<String>,
}

fn contains_host_path(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("/home/")
        || lower.contains("/run/")
        || lower.contains("/var/")
        || lower.contains("/mnt/")
        || lower.contains("/host_mnt/")
        || lower.contains("/users/")
        || lower.contains(r"\users\")
        || lower.contains(r"\\")
    {
        return true;
    }
    let bytes = lower.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i].is_ascii_alphabetic()
            && i + 2 < bytes.len()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || (bytes[i + 2] == b'/' && bytes.get(i + 3) != Some(&b'/')))
        {
            let prev_ok = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
            if prev_ok {
                return true;
            }
        }
    }
    false
}

fn extract_sanitized_docker_error_text(body: &[u8]) -> Option<String> {
    let payload = serde_json::from_slice::<DockerErrorPayload>(body).ok()?;
    let trimmed = payload.message?.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }
    let (redacted, _) = redact_log_line(&trimmed, &mut false);
    if contains_host_path(&redacted) {
        return None;
    }
    let sanitized = sanitize_display_text(&redacted, 180);
    if sanitized.contains("/home/") || sanitized.contains("/run/") || sanitized.contains("/var/") {
        return None;
    }
    Some(sanitized)
}

fn map_log_probe_error(error: ProbeError) -> ContainerLogError {
    match error {
        ProbeError::PermissionDenied => ContainerLogError::PermissionDenied,
        ProbeError::Timeout => ContainerLogError::Unavailable(
            "Docker Engine timed out while opening the container log stream.".to_owned(),
        ),
        ProbeError::NotFound => ContainerLogError::NotFound,
        ProbeError::SocketMissing => ContainerLogError::Unavailable(
            #[cfg(windows)]
            r"Docker Desktop named pipe (\\.\pipe\docker_engine) was not found.".to_owned(),
            #[cfg(not(windows))]
            "Docker Engine socket was not found.".to_owned(),
        ),
        ProbeError::DaemonUnavailable => {
            ContainerLogError::Unavailable("Docker Engine daemon is not responding.".to_owned())
        }
        ProbeError::UnsupportedSocket(msg) | ProbeError::ProtocolError(msg) => {
            ContainerLogError::Unavailable(msg)
        }
        ProbeError::HttpStatus(code) => {
            ContainerLogError::Unavailable(format!("Docker Engine returned HTTP {code}."))
        }
    }
}

fn extract_docker_error_message(body: &[u8], status: u16, action: ContainerAction) -> String {
    if let Some(sanitized) = extract_sanitized_docker_error_text(body) {
        return format!("Docker could not {} container: {sanitized}", action.verb());
    }
    format!(
        "Docker Engine rejected the container {} request (HTTP {status}).",
        action.verb()
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerVersionPayload {
    version: Option<String>,
    api_version: Option<String>,
    #[serde(rename = "MinAPIVersion")]
    min_api_version: Option<String>,
    platform: Option<DockerPlatform>,
    components: Option<Vec<DockerComponent>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerPlatform {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerComponent {
    name: Option<String>,
}

struct NegotiatedVersion {
    engine_version: Option<String>,
    api_prefix: String,
    api_version_str: String,
}

fn parse_major_minor(raw: &str) -> Option<(u32, u32)> {
    let (maj, min) = raw.trim().split_once('.')?;
    Some((maj.parse().ok()?, min.parse().ok()?))
}

fn parse_and_negotiate_version(bytes: &[u8]) -> Result<NegotiatedVersion, String> {
    let payload: DockerVersionPayload = serde_json::from_slice(bytes)
        .map_err(|_| "Docker /version returned invalid JSON.".to_owned())?;

    let is_podman = payload
        .platform
        .as_ref()
        .and_then(|p| p.name.as_deref())
        .is_some_and(|name| name.to_ascii_lowercase().contains("podman"))
        || payload
            .version
            .as_deref()
            .is_some_and(|ver| ver.to_ascii_lowercase().contains("podman"))
        || payload
            .components
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c.name.as_deref())
            .any(|name| name.to_ascii_lowercase().contains("podman"));

    if is_podman {
        return Err("Podman socket detected. Podman support is planned for Phase 7.".to_owned());
    }

    let api_raw = payload
        .api_version
        .as_deref()
        .ok_or_else(|| "Docker /version omitted ApiVersion.".to_owned())?;
    let api = parse_major_minor(api_raw)
        .ok_or_else(|| "Docker /version returned an invalid ApiVersion.".to_owned())?;

    if api < MIN_DOCKER_API {
        return Err(format!(
            "Docker Engine API {} is older than the minimum supported 1.41.",
            sanitize_display_text(api_raw, 32)
        ));
    }

    let min_api = payload
        .min_api_version
        .as_deref()
        .and_then(parse_major_minor);

    let negotiated = if let Some(min_ver) = min_api
        && min_ver > TARGET_DOCKER_API
    {
        if min_ver.0 == 1 && min_ver <= api {
            min_ver
        } else {
            return Err("Docker Engine minimum API version is not supported.".to_owned());
        }
    } else {
        api.min(TARGET_DOCKER_API)
    };

    let api_version_str = format!("{}.{}", negotiated.0, negotiated.1);
    Ok(NegotiatedVersion {
        engine_version: sanitize_optional_display(payload.version.as_deref(), 64),
        api_prefix: format!("v{api_version_str}"),
        api_version_str,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerContainerListItem {
    id: String,
    #[serde(default)]
    names: Option<Vec<String>>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    ports: Option<Vec<DockerPortItem>>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerPortItem {
    #[serde(rename = "IP")]
    ip: Option<String>,
    private_port: u16,
    public_port: Option<u16>,
    #[serde(rename = "Type")]
    protocol: Option<String>,
}

fn short_hex_id(id: &str) -> String {
    let trimmed = id.trim();
    let stripped = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    sanitize_display_text(&stripped.chars().take(12).collect::<String>(), 12)
}

fn normalize_container_name(names: Option<&[String]>, short_id: &str) -> String {
    names
        .and_then(|list| list.first())
        .map(|name| name.trim().trim_start_matches('/'))
        .filter(|name| !name.is_empty())
        .map(|name| sanitize_display_text(name, 128))
        .unwrap_or_else(|| short_id.to_owned())
}

fn classify_port_scope(host_ip: Option<&str>, host_port: Option<u16>) -> PortBindScope {
    let Some(_) = host_port else {
        return PortBindScope::Internal;
    };
    let Some(ip) = host_ip.map(str::trim) else {
        return PortBindScope::Wildcard;
    };
    match ip {
        "" | "0.0.0.0" | "::" | "[::]" => PortBindScope::Wildcard,
        "127.0.0.1" | "::1" | "[::1]" => PortBindScope::Loopback,
        _ => PortBindScope::Specific,
    }
}

fn normalize_list_ports(raw_ports: Option<Vec<DockerPortItem>>) -> Vec<ContainerPortBinding> {
    let mut set = BTreeSet::new();
    for item in raw_ports.unwrap_or_default() {
        let host_ip = sanitize_optional_display(item.ip.as_deref(), 64);
        let scope = classify_port_scope(host_ip.as_deref(), item.public_port);
        set.insert(ContainerPortBinding {
            container_port: item.private_port,
            protocol: PortProtocol::parse(item.protocol.as_deref().unwrap_or("")),
            host_ip,
            host_port: item.public_port,
            scope,
        });
    }
    set.into_iter().collect()
}

fn parse_containers_list(
    bytes: &[u8],
    projects: &[Project],
    issues: &mut Vec<ContainerIssue>,
) -> Option<Vec<ContainerSummary>> {
    let raw: Vec<DockerContainerListItem> = serde_json::from_slice(bytes).ok()?;
    let truncated = raw.len() > MAX_CONTAINERS;
    if truncated {
        issues.push(ContainerIssue {
            source: ContainerIssueSource::Containers,
            code: ContainerIssueCode::LimitReached,
            message: format!("Showing the first {MAX_CONTAINERS} containers."),
        });
    }

    let mut items: Vec<ContainerSummary> = raw
        .into_iter()
        .take(MAX_CONTAINERS)
        .filter_map(|item| {
            let id = validate_container_id(&item.id)?;
            let short_id = short_hex_id(&id);
            let name = normalize_container_name(item.names.as_deref(), &short_id);
            let image = sanitize_optional_display(item.image.as_deref(), 200)
                .unwrap_or_else(|| "<unknown>".to_owned());
            let command_preview = item
                .command
                .as_deref()
                .map(sanitize_command_string)
                .unwrap_or_default();
            let status_text = sanitize_optional_display(item.status.as_deref(), 128)
                .unwrap_or_else(|| "Unknown".to_owned());
            let health = ContainerHealthStatus::from_status_text(&status_text);
            let state = ContainerState::parse(item.state.as_deref().unwrap_or(""));
            let created_at = item.created.and_then(format_unix_rfc3339);
            let ports = normalize_list_ports(item.ports);
            let compose = item
                .labels
                .as_ref()
                .and_then(|labels| extract_compose_metadata(labels, projects));

            Some(ContainerSummary {
                id,
                short_id,
                name,
                image,
                command_preview,
                state,
                status_text,
                health,
                created_at,
                ports,
                compose,
            })
        })
        .collect();

    items.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Some(items)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerImageListItem {
    id: String,
    #[serde(default)]
    repo_tags: Option<Vec<String>>,
    #[serde(default)]
    repo_digests: Option<Vec<String>>,
    #[serde(default)]
    size: Option<i64>,
    #[serde(default)]
    containers: Option<i64>,
    #[serde(default)]
    created: Option<i64>,
}

fn split_repo_tag(
    repo_tags: Option<&[String]>,
    repo_digests: Option<&[String]>,
) -> (String, String) {
    if let Some(tags) = repo_tags {
        for raw in tags {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == "<none>:<none>" {
                continue;
            }
            let slash_pos = trimmed.rfind('/');
            if let Some(colon_pos) = trimmed.rfind(':')
                && slash_pos.is_none_or(|slash| colon_pos > slash)
            {
                return (
                    sanitize_display_text(&trimmed[..colon_pos], 160),
                    sanitize_display_text(&trimmed[colon_pos + 1..], 64),
                );
            }
            return (sanitize_display_text(trimmed, 160), "latest".to_owned());
        }
    }
    if let Some(digests) = repo_digests
        && let Some(first) = digests.first()
        && let Some((repo, _)) = first.trim().split_once('@')
        && !repo.is_empty()
    {
        return (sanitize_display_text(repo, 160), "<none>".to_owned());
    }
    ("<none>".to_owned(), "<none>".to_owned())
}

fn parse_images_list(bytes: &[u8], issues: &mut Vec<ContainerIssue>) -> Option<Vec<ImageSummary>> {
    let raw: Vec<DockerImageListItem> = serde_json::from_slice(bytes).ok()?;
    if raw.len() > MAX_IMAGES {
        issues.push(ContainerIssue {
            source: ContainerIssueSource::Images,
            code: ContainerIssueCode::LimitReached,
            message: format!("Showing the first {MAX_IMAGES} images."),
        });
    }

    let mut items: Vec<ImageSummary> = raw
        .into_iter()
        .take(MAX_IMAGES)
        .map(|item| {
            let id = sanitize_display_text(item.id.trim(), 128);
            let short_id = short_hex_id(&id);
            let (repository, tag) =
                split_repo_tag(item.repo_tags.as_deref(), item.repo_digests.as_deref());
            let size_bytes = item
                .size
                .and_then(|s| u64::try_from(s).ok())
                .map(clamp_safe_u64)
                .unwrap_or(0);
            let containers_count = item
                .containers
                .and_then(|count| u64::try_from(count).ok())
                .map(clamp_safe_u64);
            let created_at = item.created.and_then(format_unix_rfc3339);

            ImageSummary {
                id,
                short_id,
                repository,
                tag,
                size_bytes,
                containers_count,
                created_at,
            }
        })
        .collect();

    items.sort_by(|a, b| {
        a.repository
            .cmp(&b.repository)
            .then_with(|| a.tag.cmp(&b.tag))
            .then_with(|| a.short_id.cmp(&b.short_id))
    });
    Some(items)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerNetworkListItem {
    id: String,
    name: String,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    internal: Option<bool>,
    #[serde(default)]
    attachable: Option<bool>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
}

fn parse_networks_list(
    bytes: &[u8],
    issues: &mut Vec<ContainerIssue>,
) -> Option<Vec<NetworkSummary>> {
    let raw: Vec<DockerNetworkListItem> = serde_json::from_slice(bytes).ok()?;
    if raw.len() > MAX_NETWORKS {
        issues.push(ContainerIssue {
            source: ContainerIssueSource::Networks,
            code: ContainerIssueCode::LimitReached,
            message: format!("Showing the first {MAX_NETWORKS} networks."),
        });
    }

    let mut items: Vec<NetworkSummary> = raw
        .into_iter()
        .take(MAX_NETWORKS)
        .map(|item| {
            let id = sanitize_display_text(item.id.trim(), 128);
            let short_id = short_hex_id(&id);
            let compose_project = item
                .labels
                .as_ref()
                .and_then(|labels| labels.get("com.docker.compose.project"))
                .and_then(|val| sanitize_optional_display(Some(val), 128));

            NetworkSummary {
                id,
                short_id,
                name: sanitize_display_text(item.name.trim(), 128),
                driver: sanitize_optional_display(item.driver.as_deref(), 64)
                    .unwrap_or_else(|| "unknown".to_owned()),
                scope: sanitize_optional_display(item.scope.as_deref(), 64)
                    .unwrap_or_else(|| "local".to_owned()),
                internal: item.internal.unwrap_or(false),
                attachable: item.attachable.unwrap_or(false),
                compose_project,
            }
        })
        .collect();

    items.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Some(items)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerVolumesResponse {
    #[serde(default)]
    volumes: Option<Vec<DockerVolumeItem>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerVolumeItem {
    name: String,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
}

fn parse_volumes_list(
    bytes: &[u8],
    issues: &mut Vec<ContainerIssue>,
) -> Option<Vec<VolumeSummary>> {
    let raw: DockerVolumesResponse = serde_json::from_slice(bytes).ok()?;
    let volumes = raw.volumes.unwrap_or_default();
    if volumes.len() > MAX_VOLUMES {
        issues.push(ContainerIssue {
            source: ContainerIssueSource::Volumes,
            code: ContainerIssueCode::LimitReached,
            message: format!("Showing the first {MAX_VOLUMES} volumes."),
        });
    }

    let mut items: Vec<VolumeSummary> = volumes
        .into_iter()
        .take(MAX_VOLUMES)
        .map(|item| {
            let compose_project = item
                .labels
                .as_ref()
                .and_then(|labels| labels.get("com.docker.compose.project"))
                .and_then(|val| sanitize_optional_display(Some(val), 128));

            VolumeSummary {
                name: sanitize_display_text(item.name.trim(), 160),
                driver: sanitize_optional_display(item.driver.as_deref(), 64)
                    .unwrap_or_else(|| "local".to_owned()),
                scope: sanitize_optional_display(item.scope.as_deref(), 64)
                    .unwrap_or_else(|| "local".to_owned()),
                created_at: sanitize_docker_timestamp(item.created_at.as_deref()),
                compose_project,
            }
        })
        .collect();

    items.sort_by(|a, b| a.name.cmp(&b.name));
    Some(items)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerContainerInspect {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    state: Option<DockerInspectState>,
    #[serde(default)]
    host_config: Option<DockerInspectHostConfig>,
    #[serde(default)]
    mounts: Option<Vec<DockerInspectMount>>,
    #[serde(default)]
    config: Option<DockerInspectConfig>,
    #[serde(default)]
    network_settings: Option<DockerInspectNetworkSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectState {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    exit_code: Option<i64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    finished_at: Option<String>,
    #[serde(default)]
    health: Option<DockerInspectHealth>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectHealth {
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectHostConfig {
    #[serde(default)]
    network_mode: Option<String>,
    #[serde(default)]
    restart_policy: Option<DockerRestartPolicy>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerRestartPolicy {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    maximum_retry_count: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectMount {
    #[serde(rename = "Type")]
    kind: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    destination: Option<String>,
    #[serde(rename = "RW")]
    #[serde(default)]
    rw: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectConfig {
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    tty: Option<bool>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    entrypoint: Option<Vec<String>>,
    #[serde(default)]
    cmd: Option<Vec<String>>,
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectNetworkSettings {
    #[serde(default)]
    ports: Option<BTreeMap<String, Option<Vec<DockerInspectPortBinding>>>>,
    #[serde(default)]
    networks: Option<BTreeMap<String, DockerInspectEndpoint>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectPortBinding {
    #[serde(default)]
    host_ip: Option<String>,
    #[serde(default)]
    host_port: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerInspectEndpoint {
    #[serde(rename = "IPAddress")]
    #[serde(default)]
    ip_address: Option<String>,
    #[serde(rename = "GlobalIPv6Address")]
    #[serde(default)]
    global_ipv6_address: Option<String>,
}

fn parse_container_detail(bytes: &[u8], projects: &[Project]) -> Option<ContainerDetail> {
    parse_container_inspect_parts(bytes, projects).map(|(detail, _, _)| detail)
}

fn parse_container_inspect_parts(
    bytes: &[u8],
    projects: &[Project],
) -> Option<(ContainerDetail, Option<String>, Option<String>)> {
    let raw: DockerContainerInspect = serde_json::from_slice(bytes).ok()?;
    let raw_image_id = raw.image.clone();
    let raw_created = raw.created.clone();
    let id = validate_container_id(&raw.id)?;
    let short_id = short_hex_id(&id);
    let name = raw
        .name
        .as_deref()
        .map(|s| s.trim().trim_start_matches('/'))
        .filter(|s| !s.is_empty())
        .map(|s| sanitize_display_text(s, 128))
        .unwrap_or_else(|| short_id.clone());

    let config = raw.config.as_ref();
    let image = config
        .and_then(|c| sanitize_optional_display(c.image.as_deref(), 200))
        .unwrap_or_else(|| "<unknown>".to_owned());
    let image_id = sanitize_optional_display(raw.image.as_deref(), 128)
        .map(|id| short_hex_id(&id))
        .unwrap_or_else(|| "unknown".to_owned());

    let state_obj = raw.state.as_ref();
    let status_text = state_obj
        .and_then(|s| sanitize_optional_display(s.status.as_deref(), 64))
        .unwrap_or_else(|| "unknown".to_owned());
    let state = ContainerState::parse(&status_text);
    let health = ContainerHealthStatus::from_api_status(
        state_obj
            .and_then(|s| s.health.as_ref())
            .and_then(|h| h.status.as_deref()),
    );

    let mut raw_tokens = Vec::new();
    if let Some(entrypoint) = config.and_then(|c| c.entrypoint.as_deref()) {
        raw_tokens.extend_from_slice(entrypoint);
    }
    if let Some(cmd) = config.and_then(|c| c.cmd.as_deref()) {
        raw_tokens.extend_from_slice(cmd);
    }
    let command = sanitize_command_tokens(&raw_tokens);

    let working_dir = config.and_then(|c| sanitize_optional_display(c.working_dir.as_deref(), 256));
    let env_preview = build_env_preview(config.and_then(|c| c.env.as_deref()).unwrap_or_default());
    let compose = config
        .and_then(|c| c.labels.as_ref())
        .and_then(|labels| extract_compose_metadata(labels, projects));

    let host_config = raw.host_config.as_ref();
    let network_mode =
        host_config.and_then(|hc| sanitize_optional_display(hc.network_mode.as_deref(), 64));
    let restart_policy = host_config
        .and_then(|hc| hc.restart_policy.as_ref())
        .and_then(|rp| sanitize_optional_display(rp.name.as_deref(), 32));
    let restart_max_retries = host_config
        .and_then(|hc| hc.restart_policy.as_ref())
        .and_then(|rp| rp.maximum_retry_count);

    let mut ports_set = BTreeSet::new();
    if let Some(raw_ports) = raw
        .network_settings
        .as_ref()
        .and_then(|ns| ns.ports.as_ref())
    {
        for (port_proto, bindings) in raw_ports {
            let (port_str, proto_str) = port_proto
                .split_once('/')
                .unwrap_or((port_proto.as_str(), "tcp"));
            let Ok(container_port) = port_str.trim().parse::<u16>() else {
                continue;
            };
            let protocol = PortProtocol::parse(proto_str);
            match bindings {
                Some(list) if !list.is_empty() => {
                    for binding in list {
                        let host_ip = sanitize_optional_display(binding.host_ip.as_deref(), 64);
                        let host_port = binding
                            .host_port
                            .as_deref()
                            .and_then(|p| p.trim().parse::<u16>().ok());
                        let scope = classify_port_scope(host_ip.as_deref(), host_port);
                        ports_set.insert(ContainerPortBinding {
                            container_port,
                            protocol,
                            host_ip,
                            host_port,
                            scope,
                        });
                    }
                }
                _ => {
                    ports_set.insert(ContainerPortBinding {
                        container_port,
                        protocol,
                        host_ip: None,
                        host_port: None,
                        scope: PortBindScope::Internal,
                    });
                }
            }
        }
    }

    let networks = raw
        .network_settings
        .as_ref()
        .and_then(|ns| ns.networks.as_ref())
        .map(|map| {
            map.iter()
                .map(|(network_name, endpoint)| ContainerNetworkAttachment {
                    network_name: sanitize_display_text(network_name, 128),
                    ipv4_address: sanitize_optional_display(endpoint.ip_address.as_deref(), 64),
                    ipv6_address: sanitize_optional_display(
                        endpoint.global_ipv6_address.as_deref(),
                        64,
                    ),
                })
                .collect()
        })
        .unwrap_or_default();

    let mounts = raw
        .mounts
        .unwrap_or_default()
        .into_iter()
        .take(64)
        .filter_map(|mount| {
            let destination = sanitize_optional_display(mount.destination.as_deref(), 256)?;
            let kind = match mount
                .kind
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("bind") => ContainerMountKind::Bind,
                Some("volume") => ContainerMountKind::Volume,
                Some("tmpfs") => ContainerMountKind::Tmpfs,
                _ => ContainerMountKind::Other,
            };
            let volume_name = if kind == ContainerMountKind::Volume {
                sanitize_optional_display(mount.name.as_deref(), 160)
            } else {
                None
            };
            Some(ContainerMountSummary {
                kind,
                volume_name,
                destination,
                read_only: !mount.rw.unwrap_or(true),
            })
        })
        .collect();

    Some((
        ContainerDetail {
            sampled_at: now_rfc3339(),
            id,
            short_id,
            name,
            image,
            image_id,
            state,
            status_text,
            health,
            exit_code: state_obj.and_then(|s| s.exit_code),
            error_message: state_obj
                .and_then(|s| sanitize_optional_display(s.error.as_deref(), 256)),
            created_at: sanitize_docker_timestamp(raw.created.as_deref()),
            started_at: sanitize_docker_timestamp(state_obj.and_then(|s| s.started_at.as_deref())),
            finished_at: sanitize_docker_timestamp(
                state_obj.and_then(|s| s.finished_at.as_deref()),
            ),
            command,
            working_dir,
            restart_policy,
            restart_max_retries,
            network_mode,
            ports: ports_set.into_iter().collect(),
            networks,
            mounts,
            env_preview,
            compose,
        },
        raw_image_id,
        raw_created,
    ))
}
