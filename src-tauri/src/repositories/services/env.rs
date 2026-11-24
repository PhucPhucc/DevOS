use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
};

use serde::Serialize;

const EXACT_DENYLIST: &[&str] = &[
    "DATABASE_URL",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GPG_AGENT_INFO",
    "REDIS_URL",
    "SSH_AUTH_SOCK",
];

const PREFIX_DENYLIST: &[&str] = &[
    "ANTHROPIC_",
    "AWS_",
    "AZURE_",
    "DEVOS_",
    "GCP_",
    "GEMINI_",
    "GH_",
    "GITHUB_",
    "NPM_",
    "OPENAI_",
    "PYPI_",
    "STRIPE_",
];

const SUBSTRING_DENYLIST: &[&str] = &[
    "ACCESS_KEY",
    "APIKEY",
    "API_KEY",
    "AUTH_KEY",
    "COOKIE",
    "CREDENTIAL",
    "PASSWD",
    "PASSWORD",
    "PRIVATE_KEY",
    "SECRET",
    "SESSION_ID",
    "SESSION_KEY",
    "TOKEN",
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvPreviewDto {
    pub passed_names: Vec<String>,
    pub filtered_count: usize,
}

#[derive(Clone, Debug)]
pub struct ExecutionEnv {
    pub path_os: Option<OsString>,
    pub vars: Vec<(OsString, OsString)>,
}

impl ExecutionEnv {
    pub fn from_process() -> Self {
        Self {
            path_os: std::env::var_os("PATH"),
            vars: std::env::vars_os().collect(),
        }
    }

    pub fn preview(&self) -> EnvPreviewDto {
        preview_from_iter(self.vars.iter().map(|(key, _)| key.as_os_str()))
    }

    pub fn filtered_env_pairs(&self) -> Vec<(OsString, OsString)> {
        self.vars
            .iter()
            .filter_map(|(raw_key, raw_val)| {
                let name = raw_key.to_str()?;
                if !is_valid_env_name(name) || is_denied_env_name(name) {
                    return None;
                }
                if raw_val.as_encoded_bytes().contains(&0) {
                    return None;
                }
                Some((raw_key.clone(), raw_val.clone()))
            })
            .collect()
    }
}

pub fn preview_from_iter<'a, I>(keys: I) -> EnvPreviewDto
where
    I: IntoIterator<Item = &'a OsStr>,
{
    let mut passed = BTreeSet::new();
    let mut filtered_names = BTreeSet::new();
    let mut non_utf8_or_malformed = 0usize;

    for raw_key in keys {
        let Some(name) = raw_key.to_str() else {
            non_utf8_or_malformed += 1;
            continue;
        };
        if !is_valid_env_name(name) {
            non_utf8_or_malformed += 1;
            continue;
        }
        if is_denied_env_name(name) {
            filtered_names.insert(name.to_owned());
        } else {
            passed.insert(name.to_owned());
        }
    }

    EnvPreviewDto {
        passed_names: passed.into_iter().collect(),
        filtered_count: filtered_names.len() + non_utf8_or_malformed,
    }
}

fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('=')
        && !name.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
                )
        })
}

pub fn is_denied_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    EXACT_DENYLIST.contains(&upper.as_str())
        || PREFIX_DENYLIST
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        || SUBSTRING_DENYLIST
            .iter()
            .any(|needle| upper.contains(needle))
}
