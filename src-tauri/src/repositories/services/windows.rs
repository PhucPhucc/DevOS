#[path = "denylist.rs"]
mod denylist;

use std::path::Path;

use serde::Serialize;
use sqlx::SqlitePool;
use uuid::Uuid;

use self::{env::EnvPreviewDto, validation::ManifestSource};

pub mod env {
    use serde::Serialize;

    pub use super::denylist::is_denied_env_name;

    #[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct EnvPreviewDto {
        pub passed_names: Vec<String>,
        pub filtered_count: usize,
    }
}

pub mod manifest {
    use serde::Serialize;

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub enum RunnerSource {
        Default,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub enum ManifestReadStatus {
        Unreadable,
    }

    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ScriptSuggestionDto {
        pub script_name: String,
    }

    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ProjectScriptsDto {
        pub project_id: String,
        pub status: ManifestReadStatus,
        pub runner: String,
        pub runner_source: RunnerSource,
        pub truncated: bool,
        pub suggestions: Vec<ScriptSuggestionDto>,
    }
}

pub mod validation {
    use std::path::{Component, Path, PathBuf};

    use serde::{Deserialize, Serialize};
    use tauri::Url;

    use super::ServiceError;

    pub const MAX_SERVICE_NAME_CHARS: usize = 80;
    pub const MAX_EXECUTABLE_BYTES: usize = 512;
    pub const MAX_ARGS_COUNT: usize = 64;
    pub const MAX_ARG_BYTES: usize = 1024;
    pub const MAX_RELATIVE_CWD_BYTES: usize = 512;
    pub const MAX_HEALTH_URL_BYTES: usize = 512;
    pub const MAX_MANIFEST_SCRIPT_NAME_BYTES: usize = 256;
    pub const ALLOWED_PACKAGE_RUNNERS: &[&str] = &["bun", "pnpm", "yarn", "npm"];

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
    pub enum ManifestSource {
        #[serde(rename = "package.json")]
        PackageJson,
    }

    pub fn has_forbidden_control_or_bidi(value: &str) -> bool {
        value.chars().any(|character| {
            character.is_control()
                || matches!(
                    character,
                    '\u{061c}'
                        | '\u{200e}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
    }

    pub fn display_text(value: &str) -> String {
        let mut display = String::with_capacity(value.len());
        for character in value.chars() {
            match character {
                '\\' => display.push_str("\\\\"),
                '\u{061c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {
                    display.extend(character.escape_unicode());
                }
                _ if character.is_control() => display.extend(character.escape_unicode()),
                _ => display.push(character),
            }
        }
        display
    }

    pub fn display_path_text(value: &str) -> String {
        let bytes = value.as_bytes();
        let is_windows_drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        if !is_windows_drive {
            return display_text(value);
        }

        let mut display = String::with_capacity(value.len());
        let mut chars = value.chars().peekable();
        while let Some(character) = chars.next() {
            match character {
                '\\' => {
                    let mut lookahead = chars.clone();
                    if lookahead.next() == Some('u') && lookahead.next() == Some('{') {
                        display.push_str("\\u{5c}");
                    } else {
                        display.push('\\');
                    }
                }
                '\u{061c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {
                    display.extend(character.escape_unicode());
                }
                _ if character.is_control() => display.extend(character.escape_unicode()),
                _ => display.push(character),
            }
        }
        display
    }

    pub fn validate_name(raw: &str) -> Result<String, ServiceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > MAX_SERVICE_NAME_CHARS
            || has_forbidden_control_or_bidi(trimmed)
        {
            return Err(ServiceError::InvalidInput(
                "Service name must be 1–80 printable characters without control characters.",
            ));
        }
        Ok(trimmed.to_owned())
    }

    pub fn validate_executable_input(raw: &str) -> Result<String, ServiceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_EXECUTABLE_BYTES
            || trimmed.contains('\0')
            || trimmed.contains('\\')
            || has_forbidden_control_or_bidi(trimmed)
        {
            return Err(ServiceError::InvalidInput(
                "Executable must be a valid command name or absolute path.",
            ));
        }

        let path = Path::new(trimmed);
        if path.is_absolute() || trimmed.starts_with('/') {
            let mut normalized = PathBuf::from("/");
            for component in path.components() {
                match component {
                    Component::RootDir => {}
                    Component::Normal(segment) => normalized.push(segment),
                    _ => {
                        return Err(ServiceError::InvalidInput(
                            "Absolute executable path cannot contain relative or parent segments.",
                        ));
                    }
                }
            }
            if normalized == Path::new("/") {
                return Err(ServiceError::InvalidInput(
                    "Executable path cannot be the filesystem root.",
                ));
            }
            return normalized
                .into_os_string()
                .into_string()
                .map_err(|_| ServiceError::InvalidInput("Executable path must be valid UTF-8."));
        }

        let mut components = path.components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => Ok(trimmed.to_owned()),
            _ => Err(ServiceError::InvalidInput(
                "Executable must be a single command name or an absolute path.",
            )),
        }
    }

    pub fn validate_args(args: &[String]) -> Result<Vec<String>, ServiceError> {
        if args.len() > MAX_ARGS_COUNT {
            return Err(ServiceError::InvalidInput(
                "Service arguments exceed the 64-item limit.",
            ));
        }
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            if arg.len() > MAX_ARG_BYTES || arg.contains('\0') {
                return Err(ServiceError::InvalidInput(
                    "Each argument must be at most 1024 bytes without NUL characters.",
                ));
            }
            out.push(arg.clone());
        }
        Ok(out)
    }

    pub fn validate_relative_cwd(raw: &str) -> Result<String, ServiceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "." {
            return Ok(String::new());
        }
        if trimmed.len() > MAX_RELATIVE_CWD_BYTES
            || trimmed.contains('\0')
            || trimmed.contains('\\')
            || has_forbidden_control_or_bidi(trimmed)
        {
            return Err(ServiceError::InvalidInput(
                "Working folder must be a relative path beneath the project root.",
            ));
        }

        let path = Path::new(trimmed);
        if path.is_absolute() || trimmed.starts_with('/') {
            return Err(ServiceError::InvalidInput(
                "Working folder must be relative to the registered project root.",
            ));
        }

        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(segment) => normalized.push(segment),
                _ => {
                    return Err(ServiceError::InvalidInput(
                        "Working folder cannot contain '.' or '..' segments.",
                    ));
                }
            }
        }
        normalized
            .into_os_string()
            .into_string()
            .map_err(|_| ServiceError::InvalidInput("Working folder must be valid UTF-8."))
    }

    pub fn validate_health_url(raw: Option<&str>) -> Result<Option<String>, ServiceError> {
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        if raw.len() > MAX_HEALTH_URL_BYTES || has_forbidden_control_or_bidi(raw) {
            return Err(ServiceError::InvalidHealthUrl);
        }
        let url = Url::parse(raw).map_err(|_| ServiceError::InvalidHealthUrl)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ServiceError::InvalidHealthUrl);
        }
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(ServiceError::InvalidHealthUrl);
        }
        if !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
            return Err(ServiceError::InvalidHealthUrl);
        }
        if url.port_or_known_default().filter(|&p| p > 0).is_none() {
            return Err(ServiceError::InvalidHealthUrl);
        }
        Ok(Some(url.into()))
    }

    pub fn is_valid_manifest_script_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= MAX_MANIFEST_SCRIPT_NAME_BYTES
            && name.trim() == name
            && !name.starts_with('-')
            && !name.contains('\0')
            && !has_forbidden_control_or_bidi(name)
    }

    pub fn validate_manifest_binding(
        manifest_source: Option<ManifestSource>,
        manifest_script_name: Option<&str>,
        executable: &str,
        args: &[String],
        relative_cwd: &str,
    ) -> Result<Option<(ManifestSource, String)>, ServiceError> {
        match (manifest_source, manifest_script_name) {
            (None, None) => Ok(None),
            (Some(ManifestSource::PackageJson), Some(script_name)) => {
                if !relative_cwd.is_empty() {
                    return Err(ServiceError::InvalidInput(
                        "Tracked package.json scripts must run in the registered project root. Convert to a manual command to use a subdirectory.",
                    ));
                }
                if !is_valid_manifest_script_name(script_name) {
                    return Err(ServiceError::InvalidInput(
                        "Manifest script name cannot be empty, start with '-', have leading/trailing whitespace, or contain control characters.",
                    ));
                }
                let runner = Path::new(executable)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or(ServiceError::InvalidInput(
                        "Tracked package.json scripts must use bun, pnpm, yarn, or npm.",
                    ))?;
                if !ALLOWED_PACKAGE_RUNNERS.contains(&runner) {
                    return Err(ServiceError::InvalidInput(
                        "Tracked package.json scripts must use bun, pnpm, yarn, or npm.",
                    ));
                }
                if args.len() != 2 || args[0] != "run" || args[1] != script_name {
                    return Err(ServiceError::InvalidInput(
                        "Tracked package.json service arguments must be [\"run\", scriptName].",
                    ));
                }
                Ok(Some((ManifestSource::PackageJson, script_name.to_owned())))
            }
            _ => Err(ServiceError::InvalidInput(
                "Manifest source and script name must both be provided or both omitted.",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalStatus {
    NeedsReview,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptDriftDto {
    pub approved_script: String,
    pub current_script: String,
    pub preview_identical: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceDefinitionDto {
    pub id: String,
    pub project_id: String,
    pub project_name: String,
    pub name: String,
    pub executable: String,
    pub resolved_executable: Option<String>,
    pub args: Vec<String>,
    pub relative_cwd: String,
    pub verified_cwd: String,
    pub health_url: Option<String>,
    pub manifest_source: Option<ManifestSource>,
    pub manifest_script_name: Option<String>,
    pub approved_script_preview: Option<String>,
    pub approval_status: ApprovalStatus,
    pub approved_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub script_drift: Option<ScriptDriftDto>,
    pub env_preview: EnvPreviewDto,
}

#[allow(dead_code)]
#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ServiceMutationResult {
    Cancelled,
}

#[allow(dead_code)]
#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ServiceDeleteResult {
    Cancelled,
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{0}")]
    InvalidInput(&'static str),
    #[error(
        "health check URL must be an HTTP or HTTPS URL targeting localhost, 127.0.0.1, or [::1] without userinfo"
    )]
    InvalidHealthUrl,
    #[error("service database operation failed")]
    Database(#[from] sqlx::Error),
}

#[derive(sqlx::FromRow)]
struct StoredServiceRow {
    id: String,
    project_id: String,
    project_canonical_path: String,
    name: String,
    executable: String,
    args_json: String,
    relative_cwd: String,
    health_url: Option<String>,
    manifest_source: Option<String>,
    manifest_script_name: Option<String>,
    approved_script_preview: Option<String>,
    approved_at: String,
    created_at: String,
    updated_at: String,
}

pub struct ServiceRepository<'a> {
    pool: &'a SqlitePool,
}

impl<'a> ServiceRepository<'a> {
    pub(crate) fn new(pool: &'a SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn list(&self) -> Result<Vec<ServiceDefinitionDto>, ServiceError> {
        let rows: Vec<StoredServiceRow> = sqlx::query_as(
            "SELECT
                s.id,
                s.project_id,
                p.canonical_path AS project_canonical_path,
                s.name,
                s.executable,
                s.args_json,
                s.relative_cwd,
                s.health_url,
                s.manifest_source,
                s.manifest_script_name,
                s.approved_script_preview,
                s.approved_at,
                s.created_at,
                s.updated_at
             FROM service_definitions s
             INNER JOIN projects p ON p.id = s.project_id
             ORDER BY p.created_at, s.created_at, s.id",
        )
        .fetch_all(self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let project_name = Path::new(&row.project_canonical_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&row.project_canonical_path)
                    .to_owned();
                let args: Vec<String> = serde_json::from_str(&row.args_json).unwrap_or_default();
                let verified_cwd = if row.relative_cwd.is_empty() {
                    row.project_canonical_path.clone()
                } else {
                    format!("{}\\{}", row.project_canonical_path, row.relative_cwd)
                };
                let manifest_source = match row.manifest_source.as_deref() {
                    Some("package.json") => Some(ManifestSource::PackageJson),
                    _ => None,
                };
                ServiceDefinitionDto {
                    id: row.id,
                    project_id: row.project_id,
                    project_name,
                    name: row.name,
                    executable: row.executable,
                    resolved_executable: None,
                    args,
                    relative_cwd: row.relative_cwd,
                    verified_cwd,
                    health_url: row.health_url,
                    manifest_source,
                    manifest_script_name: row.manifest_script_name,
                    approved_script_preview: row.approved_script_preview,
                    approval_status: ApprovalStatus::NeedsReview,
                    approved_at: row.approved_at,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    script_drift: None,
                    env_preview: EnvPreviewDto::default(),
                }
            })
            .collect())
    }

    pub async fn service_ids_for_project(
        &self,
        project_id: Uuid,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT id FROM service_definitions WHERE project_id = ?")
                .bind(project_id.to_string())
                .fetch_all(self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .filter_map(|raw| Uuid::parse_str(&raw).ok())
            .collect())
    }
}
