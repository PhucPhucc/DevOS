use std::{process::Stdio, time::Duration};

use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    task::JoinSet,
    time::timeout,
};

use super::{InventoryIssue, label, sampled_at};

const QUERY_DEADLINE: Duration = Duration::from_secs(3);
const MAX_QUERY_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_QUERY_DIAGNOSTIC: usize = 16 * 1024;
const MAX_PACKAGES: usize = 30_000;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackageInventory {
    sampled_at: String,
    rpm: PackageReading,
    flatpak_user: PackageReading,
    flatpak_system: PackageReading,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PackageReading {
    Ready { packages: Vec<InstalledPackage> },
    Unavailable { issue: InventoryIssue },
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct InstalledPackage {
    name: String,
    architecture: String,
    version: Option<String>,
    branch: Option<String>,
}

pub(crate) async fn list_packages() -> PackageInventory {
    let mut probes = JoinSet::new();
    for (index, (command, parse)) in [
        (rpm_query(), parse_rpm as fn(&str) -> _),
        (flatpak_query("--user"), parse_flatpak),
        (flatpak_query("--system"), parse_flatpak),
    ]
    .into_iter()
    .enumerate()
    {
        probes.spawn(async move { (index, read_packages(command, parse).await) });
    }
    let mut results = std::array::from_fn(|_| PackageReading::Unavailable {
        issue: InventoryIssue::ReadFailed,
    });
    while let Some(result) = probes.join_next().await {
        if let Ok((index, reading)) = result {
            results[index] = reading;
        }
    }
    let [rpm, flatpak_user, flatpak_system] = results;
    PackageInventory {
        sampled_at: sampled_at(),
        rpm,
        flatpak_user,
        flatpak_system,
    }
}

fn local_query(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .current_dir("/");
    command
}

fn rpm_query() -> Command {
    let mut command = local_query("/usr/bin/rpm");
    // Use Fedora's system configuration without per-user RPM macros or rc files.
    command
        .env("HOME", "/")
        .env("XDG_CONFIG_HOME", "/dev/null")
        .args([
            "--rcfile",
            "/usr/lib/rpm/rpmrc",
            "--noplugins",
            "-qa",
            "--queryformat",
            "%{NAME}\\t%{EPOCHNUM}\\t%{VERSION}-%{RELEASE}\\t%{ARCH}\\n",
        ]);
    command
}

fn flatpak_query(scope: &str) -> Command {
    let mut command = local_query("/usr/bin/flatpak");
    for name in ["HOME", "XDG_DATA_HOME"] {
        if let Some(value) =
            std::env::var_os(name).filter(|value| std::path::Path::new(value).is_absolute())
        {
            command.env(name, value);
        }
    }
    command.args([
        "list",
        scope,
        "--columns=application:full,arch:full,branch:full,version:full",
    ]);
    command
}

async fn read_packages(
    command: Command,
    parse: fn(&str) -> Result<InstalledPackage, InventoryIssue>,
) -> PackageReading {
    match query(command, QUERY_DEADLINE)
        .await
        .and_then(|bytes| parse_packages(&bytes, parse))
    {
        Ok(packages) => PackageReading::Ready { packages },
        Err(issue) => PackageReading::Unavailable { issue },
    }
}

async fn query(mut command: Command, deadline: Duration) -> Result<Vec<u8>, InventoryIssue> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let mut diagnostics = JoinSet::new();
    diagnostics.spawn(drain_diagnostic(stderr, MAX_QUERY_DIAGNOSTIC));
    let result = timeout(deadline, async {
        let stdout = read_bounded(stdout, MAX_QUERY_OUTPUT).await?;
        let stderr = diagnostics
            .join_next()
            .await
            .expect("one diagnostic read was scheduled")
            .map_err(|_| InventoryIssue::ReadFailed)?
            .map_err(InventoryIssue::from)?;
        let status = child.wait().await?;
        if !status.success() {
            let diagnostic = String::from_utf8_lossy(&stderr).to_ascii_lowercase();
            if diagnostic.contains("permission denied")
                || diagnostic.contains("operation not permitted")
            {
                return Err(InventoryIssue::PermissionDenied);
            }
            return Err(InventoryIssue::ReadFailed);
        }
        Ok(stdout)
    })
    .await
    .unwrap_or(Err(InventoryIssue::TimedOut));
    if result.is_err() {
        let _ = timeout(Duration::from_millis(250), child.kill()).await;
    }
    result
}

async fn drain_diagnostic(
    mut reader: impl AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    (&mut reader)
        .take(limit as u64)
        .read_to_end(&mut captured)
        .await?;
    tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
    Ok(captured)
}

async fn read_bounded(
    reader: impl AsyncRead + Unpin,
    limit: usize,
) -> Result<Vec<u8>, InventoryIssue> {
    let mut output = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut output)
        .await?;
    if output.len() > limit {
        return Err(InventoryIssue::LimitReached);
    }
    Ok(output)
}

fn parse_packages(
    output: &[u8],
    parse: fn(&str) -> Result<InstalledPackage, InventoryIssue>,
) -> Result<Vec<InstalledPackage>, InventoryIssue> {
    let text = std::str::from_utf8(output).map_err(|_| InventoryIssue::MalformedData)?;
    let mut packages = Vec::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        if packages.len() >= MAX_PACKAGES {
            return Err(InventoryIssue::LimitReached);
        }
        packages.push(parse(line)?);
    }
    packages.sort_unstable();
    packages.dedup();
    Ok(packages)
}

fn parse_rpm(line: &str) -> Result<InstalledPackage, InventoryIssue> {
    let [name, epoch, version, architecture]: [&str; 4] = line
        .splitn(5, '\t')
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| InventoryIssue::MalformedData)?;
    if name.is_empty()
        || version.is_empty()
        || architecture.is_empty()
        || epoch.parse::<u32>().is_err()
    {
        return Err(InventoryIssue::MalformedData);
    }
    let version = if epoch == "0" {
        label(version)
    } else {
        label(&format!("{epoch}:{version}"))
    };
    Ok(InstalledPackage {
        name: label(name),
        architecture: label(architecture),
        version: Some(version),
        branch: None,
    })
}

fn parse_flatpak(line: &str) -> Result<InstalledPackage, InventoryIssue> {
    let mut columns = line.splitn(4, '\t');
    let [name, architecture, branch] = std::array::from_fn(|_| columns.next().unwrap_or_default());
    if name.is_empty() || architecture.is_empty() || branch.is_empty() {
        return Err(InventoryIssue::MalformedData);
    }
    Ok(InstalledPackage {
        name: label(name),
        architecture: label(architecture),
        branch: Some(label(branch)),
        version: columns.next().filter(|value| !value.is_empty()).map(label),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rpm_epoch_and_flatpak_optional_version_and_escapes_labels() {
        let rpm = parse_packages(
            b"foo\t2\t3.0-1.fc44\tx86_64\nfoo\t2\t3.0-1.fc44\tx86_64\n",
            parse_rpm,
        )
        .unwrap();
        assert_eq!(rpm.len(), 1);
        assert_eq!(rpm[0].version.as_deref(), Some("2:3.0-1.fc44"));
        let flatpak = parse_flatpak("org.test.App\tx86_64\tstable\tfirst\u{202e}").unwrap();
        assert_eq!(flatpak.branch.as_deref(), Some("stable"));
        assert_eq!(flatpak.version.as_deref(), Some("first\\u{202e}"));
        assert_eq!(
            parse_flatpak("org.test.App\taarch64\tstable\t")
                .unwrap()
                .version,
            None
        );
        assert_eq!(parse_packages(b"", parse_rpm).unwrap(), []);
    }

    #[test]
    fn refuses_malformed_and_oversized_inventories() {
        assert_eq!(parse_rpm("only-a-name"), Err(InventoryIssue::MalformedData));
        assert_eq!(
            parse_flatpak("org.test.App\tx86_64"),
            Err(InventoryIssue::MalformedData)
        );
        assert_eq!(
            parse_packages(&[0xff], parse_rpm),
            Err(InventoryIssue::MalformedData)
        );
        let large = "foo\t0\t1.0\tx86_64\n".repeat(MAX_PACKAGES + 1);
        assert_eq!(
            parse_packages(large.as_bytes(), parse_rpm),
            Err(InventoryIssue::LimitReached)
        );
    }

    #[test]
    fn query_bounds_process_lifetime_and_reports_missing_and_denied_sources() {
        tauri::async_runtime::block_on(async {
            assert_eq!(
                query(Command::new("/devos-missing-program"), QUERY_DEADLINE).await,
                Err(InventoryIssue::SourceMissing)
            );
            let mut denied = Command::new("/usr/bin/sh");
            denied.args(["-c", "printf 'error: Permission denied' >&2; exit 1"]);
            assert_eq!(
                query(denied, QUERY_DEADLINE).await,
                Err(InventoryIssue::PermissionDenied)
            );
            let mut stalled = Command::new("/usr/bin/sleep");
            stalled.arg("30");
            assert_eq!(
                query(stalled, Duration::from_millis(20)).await,
                Err(InventoryIssue::TimedOut)
            );
            let mut flood = Command::new("/usr/bin/yes");
            flood.arg("fixture");
            assert_eq!(
                query(flood, QUERY_DEADLINE).await,
                Err(InventoryIssue::LimitReached)
            );
        });
    }

    #[test]
    fn succeeds_when_zero_exit_emits_permission_warning_or_large_stderr() {
        tauri::async_runtime::block_on(async {
            let mut warning_and_large_stderr = Command::new("/usr/bin/sh");
            warning_and_large_stderr.args([
                "-c",
                "i=0; while [ $i -lt 512 ]; do printf 'warning: Permission denied on optional path\\n' >&2; i=$((i + 1)); done; printf 'demo\\t0\\t1.0-1.fc44\\tx86_64\\n'",
            ]);
            let reading = read_packages(warning_and_large_stderr, parse_rpm).await;
            assert!(matches!(
                reading,
                PackageReading::Ready { packages }
                if packages.len() == 1 && packages[0].name == "demo"
            ));
        });
    }
}
