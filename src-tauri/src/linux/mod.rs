pub(crate) mod dotfiles;
pub(crate) mod niri_visibility;
mod os;
mod packages;
mod unit_action;
mod units;

pub(crate) use os::{OsInfo, read_os_info};
pub(crate) use packages::{PackageInventory, list_packages};
pub(crate) use unit_action::{
    PreparedUnitAction, UnitAction, UnitActionError, UnitActionResult, valid_service_name,
};
pub(crate) use units::{UnitInventory, UnitScope, list_units};

use serde::Serialize;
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

impl From<std::io::Error> for InventoryIssue {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::NotFound => Self::SourceMissing,
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            _ => Self::ReadFailed,
        }
    }
}

fn sampled_at() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("the current UTC timestamp fits RFC 3339")
}

fn label(value: &str) -> String {
    display_text(&value.chars().take(256).collect::<String>())
}
