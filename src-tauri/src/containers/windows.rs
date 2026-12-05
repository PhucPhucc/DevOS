use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AdapterStatus {
    Disabled,
    DaemonUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SocketScope {
    System,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerIssueSource {
    Engine,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ContainerIssueCode {
    ReadFailed,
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
    pub containers: Vec<serde_json::Value>,
    pub images: Vec<serde_json::Value>,
    pub networks: Vec<serde_json::Value>,
    pub volumes: Vec<serde_json::Value>,
    pub issues: Vec<ContainerIssue>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerDetail {
    pub id: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ContainerActionResult {
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerLogsDto {
    pub container_id: String,
}

pub fn validate_container_id(raw: &str) -> Option<String> {
    if !(12..=64).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(raw.to_ascii_lowercase())
}

#[derive(Default)]
pub(crate) struct Containers {
    _private: (),
}

impl Containers {
    pub(crate) fn disabled_snapshot() -> ContainerInventorySnapshot {
        ContainerInventorySnapshot {
            sampled_at: utc_now(),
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

    pub(crate) fn windows_unavailable_snapshot() -> ContainerInventorySnapshot {
        ContainerInventorySnapshot {
            sampled_at: utc_now(),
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
                code: ContainerIssueCode::ReadFailed,
                message: "Docker container inspection is not yet available in the Windows preview."
                    .to_owned(),
            }],
        }
    }

    pub(crate) async fn clear_cache(&self) {}
}

fn utc_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}
