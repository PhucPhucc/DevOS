use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::{net::UnixStream, time::timeout};
use zbus::{
    Connection,
    connection::Builder,
    names::OwnedUniqueName,
    zvariant::{DynamicDeserialize, OwnedObjectPath},
};

use super::{InventoryIssue, label, sampled_at};

const SYSTEMD_NAME: &str = "org.freedesktop.systemd1";
pub(super) const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
pub(super) const MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";
const STEP_DEADLINE: Duration = Duration::from_secs(1);
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROWS_PER_READ: usize = 8_192;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UnitScope {
    User,
    System,
}

impl UnitScope {
    pub(super) fn bus_socket(self) -> PathBuf {
        match self {
            Self::System => PathBuf::from("/run/dbus/system_bus_socket"),
            Self::User => {
                // SAFETY: geteuid has no arguments or memory effects.
                let uid = unsafe { libc::geteuid() };
                PathBuf::from(format!("/run/user/{uid}/bus"))
            }
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnitInventory {
    sampled_at: String,
    units: Vec<UnitSummary>,
    runtime_issue: Option<InventoryIssue>,
    unit_files_issue: Option<InventoryIssue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UnitSummary {
    name: String,
    runtime: Option<UnitRuntime>,
    unit_file_state: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UnitRuntime {
    description: String,
    load_state: String,
    active_state: String,
    sub_state: String,
}

// The manager returns the followed unit, D-Bus object paths and job fields too.
type LoadedRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);
type UnitFileRow = (String, String);

pub(crate) async fn list_units(scope: UnitScope) -> Result<UnitInventory, InventoryIssue> {
    read_inventory(&scope.bus_socket()).await
}

async fn read_inventory(socket: &Path) -> Result<UnitInventory, InventoryIssue> {
    let (bus, owner) = connect_manager(socket).await?;

    // A unique destination cannot activate a service and keeps the two reads on the same manager.
    let runtime = read_rows::<LoadedRow>(&bus, &owner, "ListUnits")
        .await
        .and_then(runtime_by_name);
    let unit_files = read_rows::<UnitFileRow>(&bus, &owner, "ListUnitFiles")
        .await
        .and_then(file_states_by_name);
    merge_inventory(runtime, unit_files)
}

pub(super) async fn connect_manager(
    socket: &Path,
) -> Result<(Connection, OwnedUniqueName), InventoryIssue> {
    timeout(STEP_DEADLINE, async {
        let stream = UnixStream::connect(socket).await.map_err(map_io_error)?;
        let bus = Builder::unix_stream(stream)
            .build()
            .await
            .map_err(map_bus_error)?;
        let owner = resolve_manager_owner(&bus).await?;
        Ok((bus, owner))
    })
    .await
    .map_err(|_| InventoryIssue::TimedOut)?
}

pub(super) async fn resolve_manager_owner(
    bus: &Connection,
) -> Result<OwnedUniqueName, InventoryIssue> {
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(SYSTEMD_NAME,),
    )
    .await
    .map_err(map_bus_error)?
    .body()
    .deserialize()
    .map_err(map_bus_error)
}

async fn read_rows<Row>(
    bus: &Connection,
    owner: &OwnedUniqueName,
    method: &'static str,
) -> Result<Vec<Row>, InventoryIssue>
where
    for<'de> Vec<Row>: DynamicDeserialize<'de>,
{
    let reply = timeout(
        STEP_DEADLINE,
        bus.call_method(
            Some(owner.as_str()),
            MANAGER_PATH,
            Some(MANAGER_INTERFACE),
            method,
            &(),
        ),
    )
    .await
    .map_err(|_| InventoryIssue::TimedOut)?
    .map_err(map_bus_error)?;
    let body = reply.body();
    if body.len() > MAX_BODY_BYTES {
        return Err(InventoryIssue::LimitReached);
    }
    let rows: Vec<Row> = body.deserialize().map_err(map_bus_error)?;
    if rows.len() > MAX_ROWS_PER_READ {
        return Err(InventoryIssue::LimitReached);
    }
    Ok(rows)
}

fn runtime_by_name(rows: Vec<LoadedRow>) -> Result<BTreeMap<String, UnitRuntime>, InventoryIssue> {
    let mut runtime = BTreeMap::new();
    for (name, description, load_state, active_state, sub_state, ..) in rows {
        let name = unit_name(name)?;
        runtime.entry(name).or_insert_with(|| UnitRuntime {
            description: label(&description),
            load_state: label(&load_state),
            active_state: label(&active_state),
            sub_state: label(&sub_state),
        });
    }
    Ok(runtime)
}

fn file_states_by_name(rows: Vec<UnitFileRow>) -> Result<BTreeMap<String, String>, InventoryIssue> {
    let mut states = BTreeMap::new();
    for (path, state) in rows {
        let name = path.rsplit('/').next().unwrap_or_default();
        states
            .entry(unit_name(name.to_owned())?)
            .or_insert_with(|| label(&state));
    }
    Ok(states)
}

fn unit_name(name: String) -> Result<String, InventoryIssue> {
    if name.is_empty()
        || name.len() > 255
        || !name.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
    {
        return Err(InventoryIssue::MalformedData);
    }
    Ok(name)
}

fn merge_inventory(
    runtime: Result<BTreeMap<String, UnitRuntime>, InventoryIssue>,
    unit_files: Result<BTreeMap<String, String>, InventoryIssue>,
) -> Result<UnitInventory, InventoryIssue> {
    let runtime_issue = runtime.as_ref().err().copied();
    let unit_files_issue = unit_files.as_ref().err().copied();
    if let (Some(runtime), Some(files)) = (runtime_issue, unit_files_issue) {
        // Prefer a concrete partial-read failure over the manager disappearing between calls.
        return Err(if runtime == InventoryIssue::SourceMissing {
            files
        } else {
            runtime
        });
    }
    let mut states = unit_files.unwrap_or_default();
    let mut units: Vec<_> = runtime
        .unwrap_or_default()
        .into_iter()
        .map(|(name, runtime)| UnitSummary {
            unit_file_state: states.remove(&name),
            name,
            runtime: Some(runtime),
        })
        .collect();
    units.extend(states.into_iter().map(|(name, state)| UnitSummary {
        name,
        runtime: None,
        unit_file_state: Some(state),
    }));
    units.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(UnitInventory {
        sampled_at: sampled_at(),
        units,
        runtime_issue,
        unit_files_issue,
    })
}

fn map_io_error(error: std::io::Error) -> InventoryIssue {
    match error.kind() {
        ErrorKind::ConnectionRefused => InventoryIssue::SourceMissing,
        ErrorKind::TimedOut => InventoryIssue::TimedOut,
        _ => error.into(),
    }
}

pub(super) fn map_bus_error(error: zbus::Error) -> InventoryIssue {
    match error {
        zbus::Error::InputOutput(error) | zbus::Error::Connection(error, _) => match error.kind() {
            ErrorKind::PermissionDenied => InventoryIssue::PermissionDenied,
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => InventoryIssue::SourceMissing,
            ErrorKind::TimedOut => InventoryIssue::TimedOut,
            _ => InventoryIssue::ReadFailed,
        },
        zbus::Error::MethodError(name, ..) => match name.as_str() {
            "org.freedesktop.DBus.Error.AccessDenied"
            | "org.freedesktop.DBus.Error.AuthFailed"
            | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired" => {
                InventoryIssue::PermissionDenied
            }
            "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.ServiceUnknown" => InventoryIssue::SourceMissing,
            "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" => {
                InventoryIssue::TimedOut
            }
            _ => InventoryIssue::ReadFailed,
        },
        zbus::Error::Variant(_) | zbus::Error::InvalidReply => InventoryIssue::MalformedData,
        zbus::Error::ExcessData => InventoryIssue::LimitReached,
        _ => InventoryIssue::ReadFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Message;

    fn loaded(name: &str, description: &str) -> LoadedRow {
        (
            name.into(),
            description.into(),
            "loaded".into(),
            "active".into(),
            "running".into(),
            String::new(),
            OwnedObjectPath::try_from("/some/unit").unwrap(),
            0,
            String::new(),
            OwnedObjectPath::try_from("/").unwrap(),
        )
    }

    #[test]
    fn merges_systemd_wire_rows_without_conflating_running_and_enablement() {
        let fixture = vec![
            loaded("demo.service", "Service\u{202e}"),
            loaded("session.scope", "Login session"),
        ];
        let fixture_msg = Message::method_call("/unit", "ListUnits")
            .unwrap()
            .build(&fixture)
            .unwrap();
        assert_eq!(fixture_msg.body().signature().to_string(), "a(ssssssouso)");
        let runtime = fixture_msg.body().deserialize::<Vec<LoadedRow>>().unwrap();
        let inventory = merge_inventory(
            runtime_by_name(runtime),
            file_states_by_name(vec![
                ("/etc/systemd/user/demo.service".into(), "disabled".into()),
                ("fixture@.service".into(), "static".into()),
                ("escaped\\x2dunit.mount".into(), "generated".into()),
            ]),
        )
        .unwrap();
        assert_eq!(
            (inventory.runtime_issue, inventory.unit_files_issue),
            (None, None)
        );
        let [demo, escaped, template, session] = inventory.units.as_slice() else {
            panic!("expected four sorted units")
        };
        assert_eq!(demo.runtime.as_ref().unwrap().active_state, "active");
        assert_eq!(
            demo.runtime.as_ref().unwrap().description,
            "Service\\u{202e}"
        );
        assert_eq!(demo.unit_file_state.as_deref(), Some("disabled"));
        assert_eq!(escaped.name, "escaped\\x2dunit.mount");
        assert!(template.runtime.is_none());
        assert_eq!(template.unit_file_state.as_deref(), Some("static"));
        assert!(session.unit_file_state.is_none());
    }

    #[test]
    fn snapshots_keep_partial_source_results_and_fail_when_both_reads_fail() {
        let installed = file_states_by_name(vec![("test.timer".into(), "enabled".into())]);
        let inventory = merge_inventory(Err(InventoryIssue::PermissionDenied), installed).unwrap();
        assert_eq!(
            inventory.runtime_issue,
            Some(InventoryIssue::PermissionDenied)
        );
        assert_eq!(inventory.unit_files_issue, None);
        assert_eq!(inventory.units.len(), 1);
        assert!(inventory.units[0].runtime.is_none());

        let runtime = runtime_by_name(vec![loaded("run.scope", "Transient")]);
        let inventory = merge_inventory(runtime, Err(InventoryIssue::TimedOut)).unwrap();
        assert_eq!(inventory.unit_files_issue, Some(InventoryIssue::TimedOut));
        assert!(inventory.units[0].unit_file_state.is_none());

        assert!(
            merge_inventory(Ok(BTreeMap::new()), Ok(BTreeMap::new()))
                .unwrap()
                .units
                .is_empty()
        );
        assert_eq!(
            merge_inventory(
                Err(InventoryIssue::SourceMissing),
                Err(InventoryIssue::TimedOut)
            )
            .unwrap_err(),
            InventoryIssue::TimedOut
        );
        assert!(matches!(
            runtime_by_name(vec![loaded("not/a/unit", "Malformed")]),
            Err(InventoryIssue::MalformedData)
        ));
    }

    #[test]
    fn missing_bus_does_not_fall_back_to_another_address() {
        let root = tempfile::tempdir().unwrap();
        let issue =
            tauri::async_runtime::block_on(read_inventory(&root.path().join("missing-bus")))
                .unwrap_err();
        assert_eq!(issue, InventoryIssue::SourceMissing);
    }
}
