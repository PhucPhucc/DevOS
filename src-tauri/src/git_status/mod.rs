mod repository;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
use std::{ffi::OsString, process::ExitCode, time::Duration};
#[cfg(target_os = "linux")]
use std::{
    io::{self, Write},
    os::fd::OwnedFd,
    process::Stdio,
};

#[cfg(target_os = "linux")]
use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus,
};
#[cfg(target_os = "linux")]
use rustix::process::{Resource, Rlimit, fchdir, setrlimit};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
#[cfg(target_os = "linux")]
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const WORKER_ARGUMENT: &str = "--devos-git-status-worker";
const DEADLINE: Duration = Duration::from_secs(5);
const OUTPUT_LIMIT: u64 = 4096;
const MEMORY_LIMIT: u64 = 512 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatus {
    sampled_at: String,
    #[serde(flatten)]
    status: Status,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Status {
    Available {
        branch: Option<String>,
        detached: bool,
        unborn: bool,
        ahead: Option<u64>,
        behind: Option<u64>,
        staged: u64,
        unstaged: u64,
        untracked: u64,
        conflicted: u64,
        excluded_paths: u64,
    },
    Unavailable {
        reason: Unavailable,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Unavailable {
    NotRepository,
    AccessDenied,
    EngineUnavailable,
    UnsupportedRepository,
    GitFile,
    ExternalObjectStore,
    SubmodulesUnsupported,
    TimedOut,
    OutputLimit,
    ReadFailed,
}

impl GitStatus {
    fn sampled(status: Status) -> Self {
        Self {
            sampled_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .expect("the current UTC time is an RFC 3339 timestamp"),
            status,
        }
    }

    pub(crate) fn unavailable(reason: Unavailable) -> Self {
        Self::sampled(Status::Unavailable { reason })
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn sample(root: OwnedFd) -> GitStatus {
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(WORKER_ARGUMENT)
        .env_clear()
        .stdin(Stdio::from(root));
    match supervise(command, DEADLINE).await {
        Ok(status) => GitStatus::sampled(status),
        Err(reason) => GitStatus::unavailable(reason),
    }
}

#[cfg(windows)]
pub(crate) async fn sample(root: OwnedHandle) -> GitStatus {
    windows::sample(root).await
}

#[cfg(target_os = "linux")]
async fn supervise(mut command: Command, deadline: Duration) -> Result<Status, Unavailable> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Unavailable::EngineUnavailable)?;
    let stdout = child.stdout.take().ok_or(Unavailable::EngineUnavailable)?;
    timeout(deadline, async {
        let mut data = Vec::new();
        stdout
            .take(OUTPUT_LIMIT + 1)
            .read_to_end(&mut data)
            .await
            .map_err(|_| Unavailable::ReadFailed)?;
        if data.len() as u64 > OUTPUT_LIMIT {
            return Err(Unavailable::OutputLimit);
        }
        if !child
            .wait()
            .await
            .map_err(|_| Unavailable::ReadFailed)?
            .success()
        {
            return Err(Unavailable::ReadFailed);
        }
        serde_json::from_slice::<Status>(&data).map_err(|_| Unavailable::ReadFailed)
    })
    .await
    .map_err(|_| Unavailable::TimedOut)?
}

pub fn is_worker_request(mut arguments: impl Iterator<Item = OsString>) -> bool {
    let _ = arguments.next();
    arguments.next().as_deref() == Some(std::ffi::OsStr::new(WORKER_ARGUMENT))
}

pub fn parse_worker_request(mut arguments: impl Iterator<Item = OsString>) -> Option<()> {
    let _ = arguments.next()?;
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new(WORKER_ARGUMENT)) {
        return None;
    }
    arguments.next().is_none().then_some(())
}

#[cfg(target_os = "linux")]
pub fn run_worker(descriptors_closed: bool) -> ExitCode {
    let root = io::stdin();
    let status = if descriptors_closed && confine(&root).is_ok() {
        fchdir(&root)
            .map_err(|_| Unavailable::AccessDenied)
            .and_then(|()| repository::sample())
    } else {
        Err(Unavailable::EngineUnavailable)
    }
    .unwrap_or_else(|reason| Status::Unavailable { reason });

    let result = serde_json::to_writer(io::stdout().lock(), &status)
        .and_then(|()| io::stdout().flush().map_err(serde_json::Error::io));
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(windows)]
pub fn run_worker() -> ExitCode {
    windows::run_worker()
}

#[cfg(target_os = "linux")]
fn confine(root: &io::Stdin) -> Result<(), ()> {
    setrlimit(
        Resource::As,
        Rlimit {
            current: Some(MEMORY_LIMIT),
            maximum: Some(MEMORY_LIMIT),
        },
    )
    .map_err(|_| ())?;

    let status = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V3))
        .map_err(|_| ())?
        .create()
        .map_err(|_| ())?
        .add_rule(PathBeneath::new(
            root,
            AccessFs::ReadFile | AccessFs::ReadDir,
        ))
        .map_err(|_| ())?
        .restrict_self()
        .map_err(|_| ())?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err(());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn confinement_denies_outside_reads_writes_and_execution() {
        const OUTSIDE_FILE: &str = "DEVOS_TEST_GIT_OUTSIDE_FILE";
        if let Some(outside) = std::env::var_os(OUTSIDE_FILE) {
            use std::io::Read;
            let mut proc_status = std::fs::File::open("/proc/thread-self/status").unwrap();
            confine(&io::stdin()).unwrap();
            let mut status = String::new();
            proc_status.read_to_string(&mut status).unwrap();
            assert_eq!(
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("NoNewPrivs:"))
                    .map(str::trim),
                Some("1")
            );
            assert_eq!(std::fs::read("allowed.txt").unwrap(), b"fixture");
            let denied = io::ErrorKind::PermissionDenied;
            assert_eq!(std::fs::read(outside).unwrap_err().kind(), denied);
            assert_eq!(
                std::fs::write("blocked.txt", "").unwrap_err().kind(),
                denied
            );
            assert_eq!(
                std::process::Command::new("./fixture-executable")
                    .status()
                    .unwrap_err()
                    .kind(),
                denied
            );
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(root.path().join("allowed.txt"), "fixture").unwrap();
        std::fs::copy("/usr/bin/true", root.path().join("fixture-executable")).unwrap();
        let test = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git_status::tests::confinement_denies_outside_reads_writes_and_execution",
            ])
            .env(OUTSIDE_FILE, outside.path())
            .current_dir(root.path())
            .stdin(Stdio::from(std::fs::File::open(root.path()).unwrap()))
            .output()
            .unwrap();
        assert!(
            test.status.success(),
            "{}{}",
            String::from_utf8_lossy(&test.stdout),
            String::from_utf8_lossy(&test.stderr),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_output_flood_is_rejected_without_buffering_the_stream() {
        tauri::async_runtime::block_on(async {
            let mut flood = Command::new("/usr/bin/yes");
            flood.stdin(Stdio::null());
            assert!(matches!(
                supervise(flood, DEADLINE).await,
                Err(Unavailable::OutputLimit)
            ));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timeout_and_missing_worker_are_unavailable() {
        tauri::async_runtime::block_on(async {
            let mut slow = Command::new("/usr/bin/sleep");
            slow.arg("30").stdin(Stdio::null());
            assert!(matches!(
                supervise(slow, Duration::from_millis(40)).await,
                Err(Unavailable::TimedOut)
            ));
            let missing = Command::new("/dev/null/missing-devos-worker");
            assert!(matches!(
                supervise(missing, DEADLINE).await,
                Err(Unavailable::EngineUnavailable)
            ));
        });
    }

    #[test]
    fn worker_argument_detection_catches_malformed_invocations() {
        let args = |items: &[&str]| {
            items
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert!(!is_worker_request(args(&["devos"])));
        assert!(!is_worker_request(args(&["devos", "--other"])));
        assert_eq!(parse_worker_request(args(&["devos"])), None);

        assert!(is_worker_request(args(&[
            "devos",
            "--devos-git-status-worker"
        ])));
        assert_eq!(
            parse_worker_request(args(&["devos", "--devos-git-status-worker"])),
            Some(())
        );

        assert!(is_worker_request(args(&[
            "devos",
            "--devos-git-status-worker",
            "--unexpected"
        ])));
        assert_eq!(
            parse_worker_request(args(&[
                "devos",
                "--devos-git-status-worker",
                "--unexpected"
            ])),
            None
        );
    }
}
