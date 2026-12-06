#[path = "windows/os.rs"]
mod os;
#[path = "windows/packages.rs"]
mod packages;
#[path = "windows/registry.rs"]
mod registry;
#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;
#[path = "windows/units.rs"]
mod units;

pub(crate) use os::{OsInfo, read_os_info};
pub(crate) use packages::{PackageInventory, list_packages};
pub(crate) use units::{UnitInventory, UnitScope, list_units};

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::repositories::services::validation::display_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InventoryIssue {
    SourceMissing,
    PermissionDenied,
    TimedOut,
    ReadFailed,
    MalformedData,
    LimitReached,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UnitAction {
    Start,
    Stop,
    Restart,
}

#[allow(dead_code)]
#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(crate) enum UnitActionResult {
    Cancelled,
}

pub(crate) fn valid_service_name(name: &str) -> bool {
    name.len() <= 255
        && name.strip_suffix(".service").is_some_and(|stem| {
            !stem.is_empty()
                && !stem.ends_with('@')
                && stem.bytes().filter(|&b| b == b'@').count() <= 1
                && stem.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b':' | b'_' | b'.' | b'-' | b'@' | b'\\')
                })
        })
}

fn sampled_at() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("the current UTC timestamp fits RFC 3339")
}

fn label(value: &str) -> String {
    display_text(&value.chars().take(256).collect::<String>())
}

fn non_empty_label(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sanitized = label(trimmed);
    (!sanitized.is_empty()).then_some(sanitized)
}

pub(crate) mod niri_visibility {
    use std::sync::Mutex;

    use tauri::ipc::Channel;

    #[derive(Default)]
    pub(crate) struct NiriVisibility(Mutex<Delivery>);

    #[derive(Default)]
    struct Delivery {
        started: bool,
        hidden: bool,
        listener: Option<Channel<bool>>,
    }

    impl NiriVisibility {
        pub(crate) fn subscribe(&self, listener: Channel<bool>) -> bool {
            let mut delivery = self.0.lock().unwrap();
            let _ = listener.send(delivery.hidden);
            delivery.listener = Some(listener);
            !std::mem::replace(&mut delivery.started, true)
        }

        pub(crate) fn publish(&self, hidden: bool) {
            let mut delivery = self.0.lock().unwrap();
            if std::mem::replace(&mut delivery.hidden, hidden) != hidden
                && let Some(listener) = &delivery.listener
                && listener.send(hidden).is_err()
            {
                delivery.listener = None;
            }
        }

        pub(crate) async fn watch(&self, _app_id: &str) {}
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn publish_updates_hidden_state_idempotently() {
            let vis = NiriVisibility::default();
            assert!(!vis.0.lock().unwrap().hidden);
            vis.publish(true);
            assert!(vis.0.lock().unwrap().hidden);
            vis.publish(true);
            assert!(vis.0.lock().unwrap().hidden);
            vis.publish(false);
            assert!(!vis.0.lock().unwrap().hidden);
        }
    }
}

pub(crate) mod dotfiles {
    use serde::{Deserialize, Serialize};
    use sqlx::SqlitePool;

    const HISTORY_LIMIT: i64 = 50;

    #[derive(Default)]
    pub(crate) struct DotfileWriteGate {
        _private: (),
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum DotfileTarget {
        Niri,
        Foot,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum DotfileError {
        Storage,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct DotfilePreview {
        path: String,
    }

    #[derive(Serialize, sqlx::FromRow)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct ConfigBackup {
        id: String,
        target: String,
        original_path: String,
        sha256: String,
        size_bytes: i64,
        created_at: String,
    }

    pub(crate) async fn list_backups(pool: &SqlitePool) -> Result<Vec<ConfigBackup>, DotfileError> {
        sqlx::query_as(
            "SELECT id, target, original_path, checksum AS sha256, size_bytes, created_at
             FROM config_backups
             ORDER BY created_at DESC, id DESC
             LIMIT ?",
        )
        .bind(HISTORY_LIMIT)
        .fetch_all(pool)
        .await
        .map_err(|_| DotfileError::Storage)
    }

    pub(crate) mod restore {
        use serde::Serialize;

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        pub(crate) struct RestorePreview {
            revision: String,
        }

        #[allow(dead_code)]
        #[derive(Serialize)]
        #[serde(tag = "outcome", rename_all = "camelCase")]
        pub(crate) enum RestoreResult {
            Cancelled,
        }
    }
}
