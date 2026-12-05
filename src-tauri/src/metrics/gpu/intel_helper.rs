use std::{
    collections::BTreeSet, fs, io, os::unix::fs::MetadataExt, path::Path, process::Stdio,
    time::Duration,
};

use intel_gpu_perf::{
    INTEGRATED_SLOT, MAX_DEVICES, MAX_ENGINES, engine_label,
    probe::{DeviceSample, MAX_FRAME, READY, SAMPLE, executable_group, in_group},
};
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};

use super::{Card, GpuIssue};

const PROBE_PATH: &str = "/usr/lib/devos/intel-gpu-probe";
const SAMPLE_TIMEOUT: Duration = Duration::from_millis(150);
const FIRST_SAMPLE_TIMEOUT: Duration = Duration::from_millis(450);
const STOP_TIMEOUT: Duration = Duration::from_millis(50);
type Topology = Vec<(String, Option<(u64, u64)>)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Access {
    HelperMissing,
    AccountNotAuthorized,
    HelperUnavailable,
}

#[derive(Default)]
pub(super) struct State {
    session: Option<Session>,
}

struct Session {
    revision: u64,
    topology: Topology,
    child: Child,
    ready: bool,
    interrupted: bool,
}

impl State {
    pub(super) async fn update(&mut self, cards: &mut [Card], revision: u64) {
        if !cards.iter().any(needs_helper) {
            self.stop().await;
            return;
        }
        match self.read(cards, revision).await {
            Ok(samples) => merge(cards, samples),
            Err(access) => {
                for card in cards.iter_mut().filter(|card| needs_helper(card)) {
                    card.device.intel_counter_access = Some(access);
                }
            }
        }
    }

    async fn read(&mut self, cards: &[Card], revision: u64) -> Result<Vec<DeviceSample>, Access> {
        let topology = cards
            .iter()
            .filter(|card| card.device.driver.as_deref() == Some("i915"))
            .map(|card| (card.device.id.clone(), card.intel_identity))
            .collect::<Vec<_>>();
        if self.session.as_mut().is_some_and(|session| {
            session.revision != revision
                || session.topology != topology
                || session.interrupted
                || !matches!(session.child.try_wait(), Ok(None))
        }) {
            self.stop().await;
            if self.session.is_some() {
                return Err(Access::HelperUnavailable);
            }
        }
        let session = match &mut self.session {
            Some(session) => session,
            slot @ None => {
                let path = Path::new(PROBE_PATH);
                verify_installation(path)?;
                slot.insert(Session::spawn(Command::new(path), revision, topology)?)
            }
        };
        // If cancellation interrupts the pipe exchange, the next observer must replace this child.
        session.interrupted = true;
        let deadline = if session.ready {
            SAMPLE_TIMEOUT
        } else {
            FIRST_SAMPLE_TIMEOUT
        };
        let result = timeout(deadline, session.exchange())
            .await
            .map_err(|_| Access::HelperUnavailable)
            .and_then(|result| result)
            .and_then(|samples| {
                validate_samples(cards, &samples)
                    .then_some(samples)
                    .ok_or(Access::HelperUnavailable)
            });
        if result.is_ok() {
            session.interrupted = false;
        } else {
            self.stop().await;
        }
        result
    }

    pub(super) async fn stop_before(&mut self, revision: u64) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.revision < revision)
        {
            self.stop().await;
        }
    }

    pub(super) async fn stop(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.interrupted = true;
            drop(session.child.stdin.take());
            drop(session.child.stdout.take());
            let _ = session.child.start_kill();
            if !matches!(timeout(STOP_TIMEOUT, session.child.wait()).await, Ok(Ok(_))) {
                tauri::async_runtime::spawn(async move {
                    let _ = session.child.wait().await;
                });
            }
        }
    }
}

impl Session {
    fn spawn(mut command: Command, revision: u64, topology: Topology) -> Result<Self, Access> {
        let child = command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Access::HelperUnavailable)?;
        Ok(Self {
            revision,
            topology,
            child,
            ready: false,
            interrupted: false,
        })
    }

    async fn exchange(&mut self) -> Result<Vec<DeviceSample>, Access> {
        let input = self.child.stdin.as_mut().ok_or(Access::HelperUnavailable)?;
        let output = self
            .child
            .stdout
            .as_mut()
            .ok_or(Access::HelperUnavailable)?;
        if !self.ready {
            let mut header = [0; READY.len()];
            output
                .read_exact(&mut header)
                .await
                .map_err(|_| Access::HelperUnavailable)?;
            if header != READY {
                return Err(Access::HelperUnavailable);
            }
            self.ready = true;
        }
        input
            .write_all(&[SAMPLE])
            .await
            .map_err(|_| Access::HelperUnavailable)?;
        read_frame(output).await
    }
}

async fn read_frame(mut output: impl AsyncRead + Unpin) -> Result<Vec<DeviceSample>, Access> {
    let length = output
        .read_u32()
        .await
        .map_err(|_| Access::HelperUnavailable)? as usize;
    if !(1..=MAX_FRAME).contains(&length) {
        return Err(Access::HelperUnavailable);
    }
    let mut bytes = vec![0; length];
    output
        .read_exact(&mut bytes)
        .await
        .map_err(|_| Access::HelperUnavailable)?;
    serde_json::from_slice(&bytes).map_err(|_| Access::HelperUnavailable)
}

fn verify_installation(path: &Path) -> Result<(), Access> {
    let executable = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Access::HelperMissing
        } else {
            Access::HelperUnavailable
        }
    })?;
    let group = executable_group(&executable).ok_or(Access::HelperUnavailable)?;
    for directory in path.ancestors().skip(1) {
        let directory = fs::symlink_metadata(directory).map_err(|_| Access::HelperUnavailable)?;
        if !directory.is_dir() || directory.uid() != 0 || directory.mode() & 0o022 != 0 {
            return Err(Access::HelperUnavailable);
        }
    }
    if !in_group(group).map_err(|_| Access::HelperUnavailable)? {
        return Err(Access::AccountNotAuthorized);
    }
    Ok(())
}

fn needs_helper(card: &Card) -> bool {
    card.intel_identity.is_some()
        && (card.rapl_denied
            || card
                .device
                .engines
                .iter()
                .any(|engine| engine.utilization_percent.issue == Some(GpuIssue::PermissionDenied)))
}

fn validate_samples(cards: &[Card], samples: &[DeviceSample]) -> bool {
    if samples.len() > MAX_DEVICES {
        return false;
    }
    let mut devices = BTreeSet::new();
    samples.iter().all(|sample| {
        let Some(card) = cards
            .iter()
            .find(|card| card.intel_identity.is_some() && card.device.id == sample.pci)
        else {
            return false;
        };
        if !devices.insert(&sample.pci)
            || sample.engines.len() > MAX_ENGINES
            || sample.power.is_ok_and(|watts| {
                sample.pci != INTEGRATED_SLOT || !(0.0..=10_000.0).contains(&watts)
            })
        {
            return false;
        }
        let mut engines = BTreeSet::new();
        sample.engines.iter().all(|engine| {
            engine_label(&engine.id).is_some()
                && engines.insert(&engine.id)
                && (card.device.engines.is_empty()
                    || card
                        .device
                        .engines
                        .iter()
                        .any(|local| local.id == engine.id))
                && !engine
                    .utilization
                    .is_ok_and(|percent| !(0.0..=100.0).contains(&percent))
        })
    })
}

fn merge(cards: &mut [Card], samples: Vec<DeviceSample>) {
    for card in cards.iter_mut().filter(|card| needs_helper(card)) {
        let Some(sample) = samples.iter().find(|sample| sample.pci == card.device.id) else {
            continue;
        };
        for engine in &mut card.device.engines {
            if engine.utilization_percent.issue == Some(GpuIssue::PermissionDenied)
                && let Some(measured) = sample
                    .engines
                    .iter()
                    .find(|reading| reading.id == engine.id)
            {
                engine.utilization_percent = measured.utilization.map_err(Into::into).into();
            }
        }
        if card.rapl_denied {
            card.device.power_watts = sample.power.map_err(Into::into).into();
        }
        if card.device.utilization_percent.issue == Some(GpuIssue::PermissionDenied)
            && card
                .device
                .engines
                .iter()
                .any(|engine| engine.utilization_percent.issue != Some(GpuIssue::PermissionDenied))
        {
            // A valid engine sample still provides no device-wide utilization metric.
            card.device.utilization_percent = Err(GpuIssue::Unsupported).into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::gpu::{Device, Vendor, intel::EngineReading};
    use intel_gpu_perf::{Issue, probe::EngineSample};

    fn denied_card() -> Card {
        let mut device = Device::unavailable(
            INTEGRATED_SLOT.into(),
            Vendor::Intel,
            Some("i915".into()),
            "Intel".into(),
            GpuIssue::PermissionDenied,
        );
        device.engines = vec![
            EngineReading {
                id: "rcs0".into(),
                label: "Render 0".into(),
                utilization_percent: Ok(32.0).into(),
            },
            EngineReading {
                id: "vcs0".into(),
                label: "Video 0".into(),
                utilization_percent: Err(GpuIssue::PermissionDenied).into(),
            },
        ];
        Card {
            device,
            nvidia_target: None,
            intel_path: None,
            intel_identity: Some((1, 2)),
            rapl_denied: true,
        }
    }

    fn engine(id: &str, value: f64) -> EngineSample {
        EngineSample {
            id: id.into(),
            utilization: Ok(value),
        }
    }

    #[test]
    fn helper_only_fills_denied_fields_and_measured_zero_is_retained() {
        let mut cards = [denied_card()];
        let samples = vec![DeviceSample {
            pci: INTEGRATED_SLOT.into(),
            engines: vec![engine("rcs0", 80.0), engine("vcs0", 0.0)],
            power: Err(Issue::Sampling),
        }];
        assert!(validate_samples(&cards, &samples));
        merge(&mut cards, samples);
        assert_eq!(
            cards[0].device.engines[0].utilization_percent.value,
            Some(32.0)
        );
        assert_eq!(
            cards[0].device.engines[1].utilization_percent.value,
            Some(0.0)
        );
        assert_eq!(cards[0].device.power_watts.issue, Some(GpuIssue::Sampling));
        assert_eq!(
            cards[0].device.utilization_percent.issue,
            Some(GpuIssue::Unsupported)
        );
    }

    #[test]
    fn foreign_or_duplicate_devices_and_engines_invalidate_the_response() {
        let cards = [denied_card()];
        let device = |pci: &str, engines| DeviceSample {
            pci: pci.into(),
            engines,
            power: Ok(2.0),
        };
        assert!(validate_samples(&cards, &[device(INTEGRATED_SLOT, vec![])]));
        assert!(!validate_samples(&cards, &[device("0000:01:00.0", vec![])]));
        assert!(!validate_samples(
            &cards,
            &[
                device(INTEGRATED_SLOT, vec![]),
                device(INTEGRATED_SLOT, vec![])
            ]
        ));
        for engines in [
            vec![engine("bcs0", 25.0)],
            vec![engine("rcs0", f64::NAN)],
            vec![engine("vcs0", 2.0), engine("vcs0", 9.0)],
        ] {
            assert!(!validate_samples(
                &cards,
                &[device(INTEGRATED_SLOT, engines)]
            ));
        }
    }

    #[test]
    fn an_untrusted_executable_is_rejected_before_spawn() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(
            verify_installation(file.path()),
            Err(Access::HelperUnavailable)
        );
        let absent = file.path().join("absent");
        assert_eq!(verify_installation(&absent), Err(Access::HelperUnavailable));
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            verify_installation(&directory.path().join("not-installed")),
            Err(Access::HelperMissing)
        );
    }

    #[test]
    fn malformed_or_oversized_frames_are_rejected_before_decode() {
        tauri::async_runtime::block_on(async {
            let too_long = ((MAX_FRAME + 1) as u32).to_be_bytes();
            assert_eq!(
                read_frame(&too_long[..]).await.unwrap_err(),
                Access::HelperUnavailable
            );
            assert_eq!(
                read_frame(b"\0\0\0\x02[".as_slice()).await.unwrap_err(),
                Access::HelperUnavailable
            );
            assert_eq!(
                read_frame(b"\0\0\0\x02{}".as_slice()).await.unwrap_err(),
                Access::HelperUnavailable
            );
            assert!(
                read_frame(b"\0\0\0\x02[]".as_slice())
                    .await
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn stuck_or_incompatible_child_is_reaped_before_replacement() {
        tauri::async_runtime::block_on(async {
            let cards = [denied_card()];
            let topology = vec![(INTEGRATED_SLOT.into(), Some((1, 2)))];
            let mut incompatible = Command::new("/bin/sh");
            // A controlled child in the test only. Production starts the verified ELF directly.
            incompatible.args(["-c", "printf 'DGPU\\000\\000\\000\\002'; exec /bin/sleep 5"]);
            let mut slow = Command::new("/bin/sleep");
            slow.arg("5");
            for command in [incompatible, slow] {
                let child = Session::spawn(command, 3, topology.clone()).unwrap();
                let mut state = State {
                    session: Some(child),
                };
                state.stop_before(2).await;
                assert!(state.session.is_some());
                assert_eq!(
                    state.read(&cards, 3).await.unwrap_err(),
                    Access::HelperUnavailable
                );
                assert!(state.session.is_none());
            }
        });
    }
}
