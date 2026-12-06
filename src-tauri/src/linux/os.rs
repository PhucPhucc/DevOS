use std::{
    ffi::CStr,
    fs::{self, File},
    io::Read,
    mem::MaybeUninit,
    path::Path,
};

use serde::Serialize;

use super::{InventoryIssue, label, sampled_at};

const MAX_OS_RELEASE_BYTES: u64 = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HostPlatform {
    Linux,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OsInfo {
    platform: HostPlatform,
    sampled_at: String,
    distribution: DistributionReading,
    kernel_release: Option<String>,
    architecture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    windows_environment: Option<()>,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum DistributionReading {
    Ready {
        name: String,
        id: Option<String>,
        #[serde(skip)]
        id_like: Vec<String>,
        version_id: Option<String>,
    },
    Unavailable {
        issue: InventoryIssue,
    },
}

pub(crate) fn read_os_info() -> OsInfo {
    let distribution =
        read_host_distribution().unwrap_or_else(|issue| DistributionReading::Unavailable { issue });

    let mut system = MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname writes to this valid out-pointer. Its fields are NUL-terminated on success.
    let (kernel_release, architecture) = unsafe {
        if libc::uname(system.as_mut_ptr()) == 0 {
            let system = system.assume_init();
            (
                Some(label(
                    &CStr::from_ptr(system.release.as_ptr()).to_string_lossy(),
                )),
                Some(label(
                    &CStr::from_ptr(system.machine.as_ptr()).to_string_lossy(),
                )),
            )
        } else {
            (None, None)
        }
    };
    OsInfo {
        platform: HostPlatform::Linux,
        sampled_at: sampled_at(),
        distribution,
        kernel_release,
        architecture,
        windows_environment: None,
    }
}

pub(super) fn read_host_distribution() -> Result<DistributionReading, InventoryIssue> {
    read_distribution(
        Path::new("/etc/os-release"),
        Path::new("/usr/lib/os-release"),
    )
}

fn read_distribution(
    primary: &Path,
    fallback: &Path,
) -> Result<DistributionReading, InventoryIssue> {
    let open_release = |path: &Path| -> Result<File, InventoryIssue> {
        // Fedora's /etc/os-release is normally a symlink to /usr/lib/os-release.
        if !fs::metadata(path)?.is_file() {
            return Err(InventoryIssue::MalformedData);
        }
        Ok(File::open(path)?)
    };
    let file = match open_release(primary) {
        Err(InventoryIssue::SourceMissing) => open_release(fallback)?,
        other => other?,
    };
    let mut contents = Vec::new();
    file.take(MAX_OS_RELEASE_BYTES + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_OS_RELEASE_BYTES {
        return Err(InventoryIssue::LimitReached);
    }
    parse_os_release(std::str::from_utf8(&contents).map_err(|_| InventoryIssue::MalformedData)?)
}

pub(super) fn parse_os_release(contents: &str) -> Result<DistributionReading, InventoryIssue> {
    let (mut pretty, mut name, mut id, mut version_id) = (None, None, None, None);
    let mut id_like = Vec::new();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let field = match key {
            "PRETTY_NAME" => &mut pretty,
            "NAME" => &mut name,
            "ID" => &mut id,
            "VERSION_ID" => &mut version_id,
            "ID_LIKE" => {
                let value = parse_value(value.trim()).ok_or(InventoryIssue::MalformedData)?;
                id_like = value.split_ascii_whitespace().map(str::to_owned).collect();
                continue;
            }
            _ => continue,
        };
        let value = parse_value(value.trim()).ok_or(InventoryIssue::MalformedData)?;
        *field = (!value.is_empty()).then(|| label(&value));
    }
    let name = pretty
        .or(name)
        .or_else(|| id.clone())
        .ok_or(InventoryIssue::MalformedData)?;
    Ok(DistributionReading::Ready {
        name,
        id,
        id_like,
        version_id,
    })
}

fn parse_value(value: &str) -> Option<String> {
    if value.starts_with('\'') {
        return value
            .strip_prefix('\'')?
            .strip_suffix('\'')
            .filter(|text| !text.contains('\''))
            .map(str::to_owned);
    }
    let quoted = value.starts_with('"');
    let text = if quoted {
        value.strip_prefix('"')?.strip_suffix('"')?
    } else {
        value
    };
    let mut chars = text.chars();
    let mut parsed = String::new();
    while let Some(character) = chars.next() {
        match character {
            '\\' => {
                let escaped = chars.next()?;
                if quoted && !matches!(escaped, '"' | '\\' | '$' | '`') {
                    parsed.push('\\');
                }
                parsed.push(escaped);
            }
            '"' => return None,
            '\'' if !quoted => return None,
            _ => parsed.push(character),
        }
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_os_release_without_expanding_shell_text() {
        let fixture = "# release data\nNAME=Fedora\nPRETTY_NAME=\"Fedora \\\"Test\\\" $(literal)\"\nID='fedora'\nVERSION_ID=44\nHOSTNAME=ignored\n";
        assert!(
            matches!(parse_os_release(fixture).unwrap(), DistributionReading::Ready {name, id, version_id, ..}
            if name == "Fedora \"Test\" $(literal)" && id.as_deref() == Some("fedora") && version_id.as_deref() == Some("44"))
        );
        assert!(matches!(
            parse_os_release("NAME=\"unfinished"),
            Err(InventoryIssue::MalformedData)
        ));
    }

    #[test]
    fn uses_fallback_only_for_missing_primary_and_bounds_file_size() {
        let root = tempfile::tempdir().unwrap();
        let primary = root.path().join("etc-release");
        let fallback = root.path().join("lib-release");
        fs::write(&fallback, "NAME=Fallback").unwrap();
        assert!(
            matches!(read_distribution(&primary, &fallback).unwrap(), DistributionReading::Ready {name, ..} if name == "Fallback")
        );
        fs::write(&primary, vec![b'a'; MAX_OS_RELEASE_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            read_distribution(&primary, &fallback),
            Err(InventoryIssue::LimitReached)
        ));
        fs::remove_file(&primary).unwrap();
        fs::create_dir(&primary).unwrap();
        assert!(matches!(
            read_distribution(&primary, &fallback),
            Err(InventoryIssue::MalformedData)
        ));
    }
}
