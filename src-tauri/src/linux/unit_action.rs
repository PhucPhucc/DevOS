use std::time::Duration;

use futures_lite::{Stream, StreamExt, future::poll_once};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use zbus::{
    Connection, MatchRule, Message, MessageStream,
    message::Type,
    names::OwnedUniqueName,
    zvariant::{DynamicDeserialize, OwnedObjectPath, OwnedValue},
};

use super::{
    InventoryIssue, label,
    units::{
        MANAGER_INTERFACE, MANAGER_PATH, UnitScope, connect_manager, map_bus_error,
        resolve_manager_owner,
    },
};

const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";
const PREFLIGHT_DEADLINE: Duration = Duration::from_secs(2);
const DISPATCH_DEADLINE: Duration = Duration::from_secs(2);
const JOB_DEADLINE: Duration = Duration::from_secs(8);
const MAX_REPLY: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UnitAction {
    Start,
    Stop,
    Restart,
}

impl UnitAction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
        }
    }

    fn method(self) -> &'static str {
        match self {
            Self::Start => "StartUnit",
            Self::Stop => "StopUnit",
            Self::Restart => "RestartUnit",
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(crate) enum UnitActionResult {
    Cancelled,
    Completed,
    Failed { reason: String },
    Unconfirmed { queued: bool },
}

#[derive(Debug)]
pub(crate) enum UnitActionError {
    InvalidName,
    Ineligible,
    Changed,
    Busy,
    Rejected,
    Read(InventoryIssue),
}

impl From<InventoryIssue> for UnitActionError {
    fn from(issue: InventoryIssue) -> Self {
        Self::Read(issue)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct UnitTarget {
    path: OwnedObjectPath,
    id: String,
    load_state: String,
    active_state: String,
    state_changed_at: u64,
    fragment: String,
    drop_ins: Vec<String>,
    needs_reload: bool,
    can_start: bool,
    can_stop: bool,
    job: (u32, OwnedObjectPath),
}

impl UnitTarget {
    fn check(&self, name: &str, action: UnitAction) -> Result<(), UnitActionError> {
        if self.id != name || self.load_state != "loaded" || self.needs_reload {
            return Err(UnitActionError::Ineligible);
        }
        if self.job.0 != 0 {
            return Err(UnitActionError::Busy);
        }
        let allowed = match action {
            UnitAction::Start => {
                self.can_start && matches!(self.active_state.as_str(), "inactive" | "failed")
            }
            UnitAction::Stop => self.can_stop && self.active_state == "active",
            UnitAction::Restart => self.can_start && self.can_stop && self.active_state == "active",
        };
        if allowed {
            Ok(())
        } else {
            Err(UnitActionError::Ineligible)
        }
    }
}

pub(crate) struct PreparedUnitAction {
    bus: Connection,
    owner: OwnedUniqueName,
    name: String,
    action: UnitAction,
    before: UnitTarget,
    reloads: MessageStream,
}

impl PreparedUnitAction {
    pub(crate) async fn prepare(name: String, action: UnitAction) -> Result<Self, UnitActionError> {
        if !valid_service_name(&name) {
            return Err(UnitActionError::InvalidName);
        }
        let (bus, owner) = connect_manager(&UnitScope::User.bus_socket()).await?;
        let (before, reloads) = timeout(PREFLIGHT_DEADLINE, async {
            let reloads = watch_reloads(&bus, &owner).await?;
            let before = read_target(&bus, &owner, &name).await?;
            Ok::<_, InventoryIssue>((before, reloads))
        })
        .await
        .map_err(|_| InventoryIssue::TimedOut)??;
        before.check(&name, action)?;
        Ok(Self {
            bus,
            owner,
            name,
            action,
            before,
            reloads,
        })
    }

    pub(crate) fn confirmation(&self) -> (String, String) {
        (
            format!("{} user service {}?", self.action.label(), self.name),
            format!(
                "The current state is {}. systemd may also act on dependent units.",
                label(&self.before.active_state)
            ),
        )
    }

    pub(crate) fn review_fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(format!("{:?}:{:?}", self.owner, self.before))
        )
    }

    async fn check_current(&mut self) -> Result<(), UnitActionError> {
        if resolve_manager_owner(&self.bus).await? != self.owner {
            return Err(UnitActionError::Changed);
        }
        let after = read_target(&self.bus, &self.owner, &self.name).await?;
        if after != self.before || reload_observed(&mut self.reloads).await {
            return Err(UnitActionError::Changed);
        }
        Ok(())
    }

    pub(crate) async fn revalidate(&mut self) -> Result<(), UnitActionError> {
        timeout(PREFLIGHT_DEADLINE, self.check_current())
            .await
            .map_err(|_| InventoryIssue::TimedOut)?
    }

    pub(crate) async fn execute(mut self) -> Result<UnitActionResult, UnitActionError> {
        let mut jobs = timeout(PREFLIGHT_DEADLINE, async {
            let jobs = watch_jobs(&self.bus, &self.owner, &self.name).await?;
            // The final manager reply orders reload signals on the same connection.
            self.check_current().await?;
            Ok::<_, UnitActionError>(jobs)
        })
        .await
        .map_err(|_| InventoryIssue::TimedOut)??;

        // The manager rejects transactions that would replace an already queued conflicting job.
        let reply = timeout(
            DISPATCH_DEADLINE,
            self.bus.call_method(
                Some(self.owner.as_str()),
                MANAGER_PATH,
                Some(MANAGER_INTERFACE),
                self.action.method(),
                &(&self.name, "fail"),
            ),
        )
        .await;
        let job: OwnedObjectPath = match reply {
            Ok(Ok(message)) => match decode(&message) {
                Ok(path) => path,
                Err(_) => return Ok(UnitActionResult::Unconfirmed { queued: false }),
            },
            Ok(Err(error)) if explicit_rejection(&error) => {
                return Err(
                    if map_bus_error(error) == InventoryIssue::PermissionDenied {
                        UnitActionError::Read(InventoryIssue::PermissionDenied)
                    } else {
                        UnitActionError::Rejected
                    },
                );
            }
            _ => return Ok(UnitActionResult::Unconfirmed { queued: false }),
        };

        let observed = timeout(JOB_DEADLINE, async {
            while let Some(Ok(message)) = jobs.next().await {
                if let Some(result) = job_completion(&message, &job, &self.name) {
                    return result;
                }
            }
            UnitActionResult::Unconfirmed { queued: true }
        })
        .await;
        Ok(observed.unwrap_or(UnitActionResult::Unconfirmed { queued: true }))
    }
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

async fn read_target(
    bus: &Connection,
    owner: &OwnedUniqueName,
    name: &str,
) -> Result<UnitTarget, InventoryIssue> {
    let load = bus
        .call_method(
            Some(owner.as_str()),
            MANAGER_PATH,
            Some(MANAGER_INTERFACE),
            "LoadUnit",
            &(name,),
        )
        .await
        .map_err(map_bus_error)?;
    let path: OwnedObjectPath = decode(&load)?;
    let object = path.as_str();
    Ok(UnitTarget {
        id: property(bus, owner, object, "Id").await?,
        load_state: property(bus, owner, object, "LoadState").await?,
        active_state: property(bus, owner, object, "ActiveState").await?,
        state_changed_at: property(bus, owner, object, "StateChangeTimestampMonotonic").await?,
        fragment: property(bus, owner, object, "FragmentPath").await?,
        drop_ins: property(bus, owner, object, "DropInPaths").await?,
        needs_reload: property(bus, owner, object, "NeedDaemonReload").await?,
        can_start: property(bus, owner, object, "CanStart").await?,
        can_stop: property(bus, owner, object, "CanStop").await?,
        job: property(bus, owner, object, "Job").await?,
        path,
    })
}

async fn property<T: TryFrom<OwnedValue>>(
    bus: &Connection,
    owner: &OwnedUniqueName,
    object: &str,
    key: &str,
) -> Result<T, InventoryIssue> {
    let message = bus
        .call_method(
            Some(owner.as_str()),
            object,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(UNIT_INTERFACE, key),
        )
        .await
        .map_err(map_bus_error)?;
    decode::<OwnedValue>(&message)?
        .try_into()
        .map_err(|_| InventoryIssue::MalformedData)
}

fn decode<T>(message: &Message) -> Result<T, InventoryIssue>
where
    for<'de> T: DynamicDeserialize<'de>,
{
    let body = message.body();
    if body.len() > MAX_REPLY {
        return Err(InventoryIssue::LimitReached);
    }
    body.deserialize().map_err(map_bus_error)
}

async fn watch_jobs(
    bus: &Connection,
    owner: &OwnedUniqueName,
    unit: &str,
) -> Result<MessageStream, InventoryIssue> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(owner.as_str())
        .and_then(|rule| rule.path(MANAGER_PATH))
        .and_then(|rule| rule.interface(MANAGER_INTERFACE))
        .and_then(|rule| rule.member("JobRemoved"))
        .and_then(|rule| rule.arg(2, unit))
        .map_err(map_bus_error)?
        .build();
    MessageStream::for_match_rule(rule, bus, Some(32))
        .await
        .map_err(map_bus_error)
}

async fn watch_reloads(
    bus: &Connection,
    owner: &OwnedUniqueName,
) -> Result<MessageStream, InventoryIssue> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(owner.as_str())
        .and_then(|rule| rule.path(MANAGER_PATH))
        .and_then(|rule| rule.interface(MANAGER_INTERFACE))
        .and_then(|rule| rule.member("Reloading"))
        .map_err(map_bus_error)?
        .build();
    let stream = MessageStream::for_match_rule(rule, bus, Some(32))
        .await
        .map_err(map_bus_error)?;
    bus.call_method(
        Some(owner.as_str()),
        MANAGER_PATH,
        Some(MANAGER_INTERFACE),
        "Subscribe",
        &(),
    )
    .await
    .map_err(map_bus_error)?;
    Ok(stream)
}

async fn reload_observed(
    reloads: &mut (impl Stream<Item = zbus::Result<Message>> + Unpin),
) -> bool {
    // A queued signal, stream error or closed stream all invalidate the confirmation.
    poll_once(reloads.next()).await.is_some()
}

fn job_completion(
    message: &Message,
    job: &OwnedObjectPath,
    unit: &str,
) -> Option<UnitActionResult> {
    let (_, observed_job, observed_unit, result) =
        decode::<(u32, OwnedObjectPath, String, String)>(message).ok()?;
    if &observed_job != job || observed_unit != unit {
        return None;
    }
    Some(if result == "done" {
        UnitActionResult::Completed
    } else {
        UnitActionResult::Failed {
            reason: label(&result),
        }
    })
}

fn explicit_rejection(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, ..) if !matches!(name.as_str(),
        "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" |
        "org.freedesktop.DBus.Error.TimedOut" | "org.freedesktop.DBus.Error.Disconnected"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(value).unwrap()
    }

    #[test]
    fn validates_exact_service_names() {
        for name in [
            "demo.service",
            "demo@worker.service",
            "dev\\x2dname.service",
        ] {
            assert!(valid_service_name(name));
        }
        for name in [
            "demo@.service",
            "demo@a@b.service",
            ".service",
            "demo.timer",
            "system/demo.service",
            "demo*.service",
            "demo\n.service",
            "demo\u{202e}.service",
            "demo.service ",
        ] {
            assert!(!valid_service_name(name));
        }
        assert!(!valid_service_name(&format!("{}.service", "a".repeat(250))));
    }

    #[test]
    fn checks_canonical_service_state_reload_and_existing_jobs() {
        let mut target = UnitTarget {
            path: path("/unit"),
            id: "demo.service".into(),
            load_state: "loaded".into(),
            active_state: "inactive".into(),
            state_changed_at: 5,
            fragment: "/unit.service".into(),
            drop_ins: Vec::new(),
            needs_reload: false,
            can_start: true,
            can_stop: true,
            job: (0, path("/")),
        };
        assert!(target.check("demo.service", UnitAction::Start).is_ok());
        assert!(matches!(
            target.check("alias.service", UnitAction::Start),
            Err(UnitActionError::Ineligible)
        ));
        assert!(matches!(
            target.check("demo.service", UnitAction::Stop),
            Err(UnitActionError::Ineligible)
        ));
        target.active_state = "active".into();
        assert!(target.check("demo.service", UnitAction::Stop).is_ok());
        assert!(target.check("demo.service", UnitAction::Restart).is_ok());
        target.job = (1, path("/jobs/1"));
        assert!(matches!(
            target.check("demo.service", UnitAction::Restart),
            Err(UnitActionError::Busy)
        ));
        target.job = (0, path("/"));
        target.needs_reload = true;
        assert!(matches!(
            target.check("demo.service", UnitAction::Stop),
            Err(UnitActionError::Ineligible)
        ));
    }

    #[test]
    fn job_completion_requires_both_the_requested_job_and_unit() {
        let job = path("/org/freedesktop/systemd1/job/7");
        let message = |job: &OwnedObjectPath, unit: &str, result: &str| {
            Message::signal(MANAGER_PATH, MANAGER_INTERFACE, "JobRemoved")
                .unwrap()
                .build(&(7_u32, job, unit, result))
                .unwrap()
        };
        assert!(
            job_completion(
                &message(&path("/job/8"), "demo.service", "done"),
                &job,
                "demo.service"
            )
            .is_none()
        );
        assert!(
            job_completion(
                &message(&job, "other.service", "done"),
                &job,
                "demo.service"
            )
            .is_none()
        );
        assert!(matches!(
            job_completion(&message(&job, "demo.service", "done"), &job, "demo.service"),
            Some(UnitActionResult::Completed)
        ));
        assert!(
            matches!(job_completion(&message(&job, "demo.service", "timeout"), &job, "demo.service"),
            Some(UnitActionResult::Failed { reason }) if reason == "timeout")
        );
    }

    #[test]
    fn completed_manager_reload_invalidates_an_otherwise_current_confirmation() {
        use futures_lite::{future::block_on, stream};

        let completed_reload = Message::signal(MANAGER_PATH, MANAGER_INTERFACE, "Reloading")
            .unwrap()
            .build(&(false,))
            .unwrap();
        assert!(block_on(reload_observed(&mut stream::iter([Ok(
            completed_reload
        )]))));
        assert!(block_on(reload_observed(&mut stream::empty())));
        assert!(!block_on(reload_observed(&mut stream::pending())));
    }
}
