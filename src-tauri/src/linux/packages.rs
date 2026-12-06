use std::{process::Stdio, time::Duration};

use futures_lite::future::zip;
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    task::JoinSet,
    time::timeout,
};

use super::{
    InventoryIssue, label,
    os::{DistributionReading, read_host_distribution},
    sampled_at,
};

const QUERY_DEADLINE: Duration = Duration::from_secs(3);
const MAX_QUERY_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_QUERY_DIAGNOSTIC: usize = 16 * 1024;
const MAX_PACKAGES: usize = 30_000;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackageInventory {
    sampled_at: String,
    native: Option<NativePackages>,
    flatpak_user: PackageReading,
    flatpak_system: PackageReading,
    #[serde(skip_serializing_if = "Option::is_none")]
    windows_sources: Option<()>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum NativeSource {
    Rpm,
    Dpkg,
    Pacman,
}

#[derive(Debug, Serialize)]
struct NativePackages {
    source: NativeSource,
    reading: PackageReading,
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
    architecture: Option<String>,
    version: Option<String>,
    branch: Option<String>,
}

pub(crate) async fn list_packages() -> PackageInventory {
    let (native, (flatpak_user, flatpak_system)) = zip(
        read_native_packages(),
        zip(
            read_packages(flatpak_query("--user"), |line| {
                parse_flatpak(line).map(Some)
            }),
            read_packages(flatpak_query("--system"), |line| {
                parse_flatpak(line).map(Some)
            }),
        ),
    )
    .await;
    PackageInventory {
        sampled_at: sampled_at(),
        native,
        flatpak_user,
        flatpak_system,
        windows_sources: None,
    }
}

impl NativeSource {
    fn for_distribution(distribution: &DistributionReading) -> Option<Self> {
        fn for_id(id: &str) -> Option<NativeSource> {
            match id {
                "fedora" | "rhel" => Some(NativeSource::Rpm),
                "debian" | "ubuntu" => Some(NativeSource::Dpkg),
                "arch" => Some(NativeSource::Pacman),
                _ => None,
            }
        }

        let DistributionReading::Ready { id, id_like, .. } = distribution else {
            return None;
        };
        id.as_deref()
            .and_then(for_id)
            .or_else(|| id_like.iter().find_map(|id| for_id(id)))
    }
}

type PackageParser = fn(&str) -> Result<Option<InstalledPackage>, InventoryIssue>;

async fn read_native_packages() -> Option<NativePackages> {
    let distribution = tokio::task::spawn_blocking(read_host_distribution)
        .await
        .ok()?
        .ok()?;
    let source = NativeSource::for_distribution(&distribution)?;
    let (command, parse): (Command, PackageParser) = match source {
        NativeSource::Rpm => (rpm_query(), |line| parse_rpm(line).map(Some)),
        NativeSource::Dpkg => (dpkg_query(), parse_dpkg),
        NativeSource::Pacman => (pacman_query(), |line| parse_pacman(line).map(Some)),
    };
    let reading = read_packages(command, parse).await;
    Some(NativePackages { source, reading })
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

fn dpkg_query() -> Command {
    let mut command = local_query("/usr/bin/dpkg-query");
    command.args([
        "--show",
        "--showformat=${db:Status-Status}\\t${Package}\\t${Architecture}\\t${Version}\\n",
    ]);
    command
}

fn pacman_query() -> Command {
    let mut command = local_query("/usr/bin/pacman");
    command.args(["--color", "never", "-Q"]);
    command
}

async fn read_packages(command: Command, parse: PackageParser) -> PackageReading {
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
    parse: PackageParser,
) -> Result<Vec<InstalledPackage>, InventoryIssue> {
    let text = std::str::from_utf8(output).map_err(|_| InventoryIssue::MalformedData)?;
    let mut packages = Vec::new();
    for (index, line) in text.lines().filter(|line| !line.is_empty()).enumerate() {
        if index >= MAX_PACKAGES {
            return Err(InventoryIssue::LimitReached);
        }
        packages.extend(parse(line)?);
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
        architecture: Some(label(architecture)),
        version: Some(version),
        branch: None,
    })
}

fn parse_dpkg(line: &str) -> Result<Option<InstalledPackage>, InventoryIssue> {
    let mut columns = line.split('\t');
    let [Some(status), Some(name), Some(architecture), Some(version)] =
        std::array::from_fn(|_| columns.next())
    else {
        return Err(InventoryIssue::MalformedData);
    };
    if name.is_empty() || columns.next().is_some() {
        return Err(InventoryIssue::MalformedData);
    }
    match status {
        "installed" if !architecture.is_empty() && !version.is_empty() => {
            Ok(Some(InstalledPackage {
                name: label(name),
                architecture: Some(label(architecture)),
                version: Some(label(version)),
                branch: None,
            }))
        }
        "not-installed" | "config-files" | "half-installed" | "unpacked" | "half-configured"
        | "triggers-awaited" | "triggers-pending" => Ok(None),
        _ => Err(InventoryIssue::MalformedData),
    }
}

fn parse_pacman(line: &str) -> Result<InstalledPackage, InventoryIssue> {
    let (name, version) = line.split_once(' ').ok_or(InventoryIssue::MalformedData)?;
    if name.is_empty()
        || version.is_empty()
        || name.contains(char::is_whitespace)
        || version.contains(char::is_whitespace)
    {
        return Err(InventoryIssue::MalformedData);
    }
    Ok(InstalledPackage {
        name: label(name),
        architecture: None,
        version: Some(label(version)),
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
        architecture: Some(label(architecture)),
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
            |line| parse_rpm(line).map(Some),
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
        assert_eq!(parse_packages(b"", parse_dpkg).unwrap(), []);
    }

    #[test]
    fn refuses_malformed_and_oversized_inventories() {
        assert_eq!(parse_rpm("only-a-name"), Err(InventoryIssue::MalformedData));
        assert_eq!(
            parse_flatpak("org.test.App\tx86_64"),
            Err(InventoryIssue::MalformedData)
        );
        assert_eq!(
            parse_packages(&[0xff], parse_dpkg),
            Err(InventoryIssue::MalformedData)
        );
        let large = "foo\t0\t1.0\tx86_64\n".repeat(MAX_PACKAGES + 1);
        assert_eq!(
            parse_packages(large.as_bytes(), |line| parse_rpm(line).map(Some)),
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
            let reading =
                read_packages(warning_and_large_stderr, |line| parse_rpm(line).map(Some)).await;
            assert!(matches!(
                reading,
                PackageReading::Ready { packages }
                if packages.len() == 1 && packages[0].name == "demo"
            ));
        });
    }

    #[test]
    fn selects_one_native_source_from_os_release() {
        use super::super::os::parse_os_release;

        for (fixture, expected) in [
            ("ID=fedora", Some(NativeSource::Rpm)),
            ("ID=debian", Some(NativeSource::Dpkg)),
            ("ID=ubuntu", Some(NativeSource::Dpkg)),
            ("ID=arch\nID_LIKE=debian", Some(NativeSource::Pacman)),
            (
                "ID=derivative\nID_LIKE=\"unknown arch debian\"",
                Some(NativeSource::Pacman),
            ),
            ("ID=unknown", None),
        ] {
            let distribution = parse_os_release(fixture).unwrap();
            assert_eq!(NativeSource::for_distribution(&distribution), expected);
        }
    }

    #[test]
    fn dpkg_counts_only_installed_packages_and_keeps_multiarch_and_full_version() {
        let packages = parse_packages(
            b"installed\tlibdemo\tamd64\t2:1.2-3ubuntu4\ninstalled\tlibdemo\ti386\t2:1.2-3ubuntu4\nconfig-files\told\tall\t1\nhalf-installed\tbroken\tamd64\t2\n",
            parse_dpkg,
        )
        .unwrap();
        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].name, "libdemo");
        assert_eq!(packages[0].architecture.as_deref(), Some("amd64"));
        assert_eq!(packages[1].architecture.as_deref(), Some("i386"));
        assert_eq!(packages[0].version.as_deref(), Some("2:1.2-3ubuntu4"));
        assert_eq!(
            parse_dpkg("installed\tfoo\tx86_64"),
            Err(InventoryIssue::MalformedData)
        );
        assert_eq!(
            parse_dpkg("unknown\tfoo\tall\t1"),
            Err(InventoryIssue::MalformedData)
        );
    }

    #[test]
    fn pacman_preserves_full_version_and_does_not_assume_architecture() {
        let package = parse_pacman("demo 3:1.4-2").unwrap();
        assert_eq!(package.name, "demo");
        assert_eq!(package.version.as_deref(), Some("3:1.4-2"));
        assert_eq!(package.architecture, None);
        assert_eq!(parse_pacman("demo"), Err(InventoryIssue::MalformedData));
        assert_eq!(
            parse_pacman("demo 3:1.4-2 extra"),
            Err(InventoryIssue::MalformedData)
        );
    }

    #[test]
    #[ignore = "requires a supported desktop distro with an installed native package database"]
    fn reference_host_inventory_matches_package_manager() {
        tauri::async_runtime::block_on(async {
            let inventory = list_packages().await;
            let native = inventory.native.expect("supported distro");
            let PackageReading::Ready { packages } = native.reading else {
                panic!("native package inventory unavailable: {:?}", native.reading);
            };

            let (command, installed): (Command, fn(&str) -> bool) = match native.source {
                NativeSource::Rpm => {
                    let mut command = local_query("/usr/bin/rpm");
                    command.args(["--noplugins", "-qa"]);
                    (command, |_| true)
                }
                NativeSource::Dpkg => {
                    let mut command = local_query("/usr/bin/dpkg-query");
                    command.args(["--show", "--showformat=${db:Status-Status}\\n"]);
                    (command, |line| line == "installed")
                }
                NativeSource::Pacman => {
                    let mut command = local_query("/usr/bin/pacman");
                    command.args(["--color", "never", "-Qq"]);
                    (command, |_| true)
                }
            };
            let output = query(command, QUERY_DEADLINE).await.unwrap();
            let records = std::str::from_utf8(&output)
                .unwrap()
                .lines()
                .filter(|line| installed(line))
                .count();
            assert!(records > 0);
            assert_eq!(packages.len(), records);
            println!("Verified {} {:?} records", records, native.source);
        });
    }
}
