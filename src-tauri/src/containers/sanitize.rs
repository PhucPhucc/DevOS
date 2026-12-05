use std::collections::{BTreeMap, BTreeSet};
#[cfg(not(windows))]
use std::path::{Component, Path};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    repositories::{
        projects::{Project, RootState},
        services::{env::is_denied_env_name, validation::display_text},
    },
    services::logs::redact_log_line,
};

use super::{ComposeMetadata, ContainerEnvPreview};

pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const MAX_CMD_ARGS: usize = 64;
const MAX_CMD_ARG_CHARS: usize = 256;
const MAX_COMMAND_SUMMARY_CHARS: usize = 240;
const MAX_ENV_PREVIEW_NAMES: usize = 256;

const SECRET_FLAGS: &[&str] = &[
    "-p",
    "--password",
    "--pass",
    "--token",
    "--secret",
    "--api-key",
    "--apikey",
    "--auth",
    "--bearer",
    "--client-secret",
    "--private-key",
    "--access-token",
    "--refresh-token",
    "--db-password",
    "--database-url",
];

pub fn clamp_safe_u64(value: u64) -> u64 {
    value.min(MAX_SAFE_INTEGER)
}

pub fn validate_container_id(raw: &str) -> Option<String> {
    if !(12..=64).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(raw.to_ascii_lowercase())
}

pub fn sanitize_display_text(value: &str, max_chars: usize) -> String {
    let escaped = display_text(value);
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = escaped.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = collected
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{trimmed}…")
    } else {
        collected
    }
}

pub fn sanitize_optional_display(value: Option<&str>, max_chars: usize) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| sanitize_display_text(text, max_chars))
}

pub fn format_unix_rfc3339(timestamp: i64) -> Option<String> {
    if timestamp <= 0 {
        return None;
    }
    OffsetDateTime::from_unix_timestamp(timestamp)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
}

pub fn sanitize_docker_timestamp(raw: Option<&str>) -> Option<String> {
    let text = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if text.starts_with("0001-01-01") {
        return None;
    }
    Some(sanitize_display_text(text, 64))
}

pub fn sanitize_command_tokens(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len().min(MAX_CMD_ARGS));
    let mut expect_secret_value = false;
    let mut expect_env_assignment = false;

    for raw in tokens.iter().take(MAX_CMD_ARGS) {
        if expect_secret_value {
            out.push("[REDACTED]".to_owned());
            expect_secret_value = false;
            continue;
        }

        if expect_env_assignment {
            expect_env_assignment = false;
            out.push(redact_env_assignment_token(raw));
            continue;
        }

        let lower = raw.to_ascii_lowercase();
        if lower == "-e" || lower == "--env" {
            expect_env_assignment = true;
            out.push(sanitize_display_text(raw, MAX_CMD_ARG_CHARS));
            continue;
        }

        if SECRET_FLAGS.contains(&lower.as_str()) {
            expect_secret_value = true;
            out.push(sanitize_display_text(raw, MAX_CMD_ARG_CHARS));
            continue;
        }

        if let Some((flag, _value)) = raw.split_once('=') {
            let flag_lower = flag.to_ascii_lowercase();
            if SECRET_FLAGS.contains(&flag_lower.as_str()) {
                out.push(format!(
                    "{}=[REDACTED]",
                    sanitize_display_text(flag, MAX_CMD_ARG_CHARS)
                ));
                continue;
            }
            if (flag_lower == "-e" || flag_lower == "--env") && raw.contains('=') {
                let inner = &raw[flag.len() + 1..];
                let redacted_inner = redact_env_assignment_token(inner);
                out.push(format!(
                    "{}={redacted_inner}",
                    sanitize_display_text(flag, 32)
                ));
                continue;
            }
            if is_denied_env_name(flag) {
                out.push(format!(
                    "{}=[REDACTED]",
                    sanitize_display_text(flag, MAX_CMD_ARG_CHARS)
                ));
                continue;
            }
        }

        let (redacted, _) = redact_log_line(raw, &mut false);
        out.push(sanitize_display_text(&redacted, MAX_CMD_ARG_CHARS));
    }

    out
}

fn redact_env_assignment_token(raw: &str) -> String {
    if let Some((key, _)) = raw.split_once('=') {
        if is_denied_env_name(key) {
            return format!("{}=[REDACTED]", sanitize_display_text(key, 128));
        }
        let (redacted, _) = redact_log_line(raw, &mut false);
        return sanitize_display_text(&redacted, MAX_CMD_ARG_CHARS);
    }
    if is_denied_env_name(raw) {
        return "[REDACTED]".to_owned();
    }
    let (redacted, _) = redact_log_line(raw, &mut false);
    sanitize_display_text(&redacted, MAX_CMD_ARG_CHARS)
}

pub fn sanitize_command_string(raw: &str) -> String {
    let mut parts = Vec::new();
    let mut redact_next = false;
    let mut check_env_next = false;

    for token in raw.split_whitespace() {
        if redact_next {
            parts.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        if check_env_next {
            check_env_next = false;
            parts.push(redact_env_assignment_token(token));
            continue;
        }

        let lower = token.to_ascii_lowercase();
        if lower == "-e" || lower == "--env" {
            check_env_next = true;
            parts.push(token.to_owned());
            continue;
        }
        if SECRET_FLAGS.contains(&lower.as_str()) {
            redact_next = true;
            parts.push(token.to_owned());
            continue;
        }
        if let Some((flag, _)) = token.split_once('=')
            && SECRET_FLAGS.contains(&flag.to_ascii_lowercase().as_str())
        {
            parts.push(format!("{flag}=[REDACTED]"));
            continue;
        }
        parts.push(token.to_owned());
    }

    let joined = parts.join(" ");
    let (redacted, _) = redact_log_line(&joined, &mut false);
    sanitize_display_text(&redacted, MAX_COMMAND_SUMMARY_CHARS)
}

pub fn build_env_preview(env_entries: &[String]) -> ContainerEnvPreview {
    let mut visible = BTreeSet::new();
    let mut redacted_count = 0usize;

    for entry in env_entries {
        let key = entry.split_once('=').map_or(entry.as_str(), |(k, _)| k);
        if key.is_empty() {
            continue;
        }
        if is_denied_env_name(key) {
            redacted_count += 1;
        } else {
            let safe_name = sanitize_display_text(key, 128);
            visible.insert(safe_name);
        }
    }

    let visible_names = visible.into_iter().take(MAX_ENV_PREVIEW_NAMES).collect();
    ContainerEnvPreview {
        visible_names,
        redacted_count,
    }
}

pub fn extract_compose_metadata(
    labels: &BTreeMap<String, String>,
    projects: &[Project],
) -> Option<ComposeMetadata> {
    let raw_project = labels
        .get("com.docker.compose.project")
        .map(String::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;

    let project = sanitize_display_text(raw_project, 128);
    let service = sanitize_optional_display(
        labels.get("com.docker.compose.service").map(String::as_str),
        128,
    );
    let container_number = labels
        .get("com.docker.compose.container-number")
        .and_then(|value| value.trim().parse::<u32>().ok());
    let one_off = labels
        .get("com.docker.compose.oneoff")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));

    let project_id = labels
        .get("com.docker.compose.project.working_dir")
        .and_then(|working_dir| correlate_project_id(working_dir, projects));

    Some(ComposeMetadata {
        project,
        service,
        container_number,
        one_off,
        project_id,
    })
}

#[cfg(not(windows))]
pub(super) fn correlate_project_id(working_dir: &str, projects: &[Project]) -> Option<String> {
    let trimmed = working_dir.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let candidate = Path::new(trimmed);
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }

    projects
        .iter()
        .filter(|project| project.root_state() == RootState::Available)
        .filter(|project| candidate.starts_with(Path::new(project.canonical_path())))
        .max_by_key(|project| project.canonical_path().len())
        .map(|project| project.id().to_owned())
}

#[cfg(windows)]
fn parse_windows_drive_segments(raw: &str, allow_wsl_mnt: bool) -> Option<(char, Vec<&str>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_control)
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
    {
        return None;
    }

    let bytes = trimmed.as_bytes();
    let (drive, rest) = if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        ((bytes[0] as char).to_ascii_uppercase(), &trimmed[3..])
    } else if allow_wsl_mnt && let Some(after_mnt) = trimmed.strip_prefix("/mnt/") {
        let mut chars = after_mnt.chars();
        let drive_char = chars.next()?;
        if !drive_char.is_ascii_alphabetic() {
            return None;
        }
        let remainder = match chars.next() {
            None => "",
            Some('/') => chars.as_str(),
            _ => return None,
        };
        if remainder.contains('\\') {
            return None;
        }
        (drive_char.to_ascii_uppercase(), remainder)
    } else {
        return None;
    };

    let mut segments = Vec::new();
    for segment in rest.split(['\\', '/']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains(':') {
            return None;
        }
        segments.push(segment);
    }

    if segments.is_empty() {
        return None;
    }
    Some((drive, segments))
}

#[cfg(windows)]
fn segments_equal_case_insensitive(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right) || left.to_lowercase() == right.to_lowercase()
}

#[cfg(windows)]
pub(super) fn correlate_project_id(working_dir: &str, projects: &[Project]) -> Option<String> {
    let (cand_drive, cand_segments) = parse_windows_drive_segments(working_dir, true)?;

    projects
        .iter()
        .filter(|project| project.root_state() == RootState::Available)
        .filter_map(|project| {
            let (proj_drive, proj_segments) =
                parse_windows_drive_segments(project.canonical_path(), false)?;
            if cand_drive != proj_drive || cand_segments.len() < proj_segments.len() {
                return None;
            }
            let matches_prefix = cand_segments[..proj_segments.len()]
                .iter()
                .zip(&proj_segments)
                .all(|(a, b)| segments_equal_case_insensitive(a, b));
            matches_prefix.then_some((proj_segments.len(), project.canonical_path().len(), project))
        })
        .max_by_key(|(seg_len, char_len, _)| (*seg_len, *char_len))
        .map(|(_, _, project)| project.id().to_owned())
}
