#![cfg_attr(windows, allow(dead_code))]

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::{
    linux::valid_service_name, repositories::services::validation::has_forbidden_control_or_bidi,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(crate) struct Id(pub Uuid);

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let id = Uuid::parse_str(&value).map_err(serde::de::Error::custom)?;
        if id.get_version_num() != 4
            || id.get_variant() != uuid::Variant::RFC4122
            || value != id.to_string()
        {
            return Err(serde::de::Error::custom("expected a canonical UUID v4"));
        }
        Ok(Self(id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum Action {
    StartOwnedService { service_id: Id },
    StartUserUnit { unit_name: String },
    StopUserUnit { unit_name: String },
    RestartUserUnit { unit_name: String },
}

impl Action {
    fn parts(&self) -> (&'static str, Option<String>, Option<&str>) {
        match self {
            Self::StartOwnedService { service_id } => {
                ("startOwnedService", Some(service_id.0.to_string()), None)
            }
            Self::StartUserUnit { unit_name } => ("startUserUnit", None, Some(unit_name)),
            Self::StopUserUnit { unit_name } => ("stopUserUnit", None, Some(unit_name)),
            Self::RestartUserUnit { unit_name } => ("restartUserUnit", None, Some(unit_name)),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary {
    pub id: String,
    pub name: String,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub step_count: i64,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Step {
    pub id: String,
    pub position: i64,
    pub action: Action,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    #[serde(flatten)]
    pub summary: Summary,
    pub steps: Vec<Step>,
}

#[derive(Debug)]
pub(crate) enum RepoError {
    Invalid,
    Missing,
    Changed,
    NameConflict,
    TargetMissing,
    Limit,
    Storage,
}

impl From<sqlx::Error> for RepoError {
    fn from(error: sqlx::Error) -> Self {
        if let Some(db) = error.as_database_error() {
            if db.is_unique_violation() {
                return Self::NameConflict;
            }
            if db.is_foreign_key_violation() {
                return Self::TargetMissing;
            }
        }
        Self::Storage
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnedChoice {
    id: String,
    label: String,
}

pub(crate) async fn owned_choices(pool: &SqlitePool) -> Result<Vec<OwnedChoice>, RepoError> {
    use super::services::validation::{display_path_text, display_text};

    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT s.id, s.name, p.canonical_path FROM service_definitions s JOIN projects p ON p.id = s.project_id
        ORDER BY s.name COLLATE NOCASE, s.id LIMIT 500",
    ).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(id, service, path)| OwnedChoice {
            id,
            label: format!("{} — {}", display_text(&service), display_path_text(&path)),
        })
        .collect())
}

pub(crate) async fn list(pool: &SqlitePool) -> Result<Vec<Summary>, RepoError> {
    Ok(sqlx::query_as("SELECT id, name, revision, created_at, updated_at,
    (SELECT count(*) FROM profile_steps WHERE profile_id = profiles.id) AS step_count FROM profiles ORDER BY name, id LIMIT 100").fetch_all(pool).await?)
}

pub(crate) async fn read(pool: &SqlitePool, id: Id) -> Result<Profile, RepoError> {
    let mut tx = pool.begin().await?;
    let profile = read_in(&mut tx, &id.0.to_string()).await?;
    tx.commit().await?;
    Ok(profile)
}

async fn read_in(conn: &mut SqliteConnection, id: &str) -> Result<Profile, RepoError> {
    let summary = sqlx::query_as::<_, Summary>("SELECT id, name, revision, created_at, updated_at,
    (SELECT count(*) FROM profile_steps WHERE profile_id = profiles.id) AS step_count FROM profiles WHERE id = ?")
        .bind(id).fetch_optional(&mut *conn).await?.ok_or(RepoError::Missing)?;
    type StepRow = (String, i64, String, Option<String>, Option<String>);
    let rows: Vec<StepRow> = sqlx::query_as(
        "SELECT id, position, action_kind, service_id, unit_name FROM profile_steps WHERE profile_id = ? ORDER BY position"
    ).bind(id).fetch_all(conn).await?;
    let mut steps = Vec::with_capacity(rows.len());
    for (id, position, kind, service, unit) in rows {
        let mut value = serde_json::json!({"kind": kind});
        if let Some(service) = service {
            value["serviceId"] = service.into();
        }
        if let Some(unit) = unit {
            value["unitName"] = unit.into();
        }
        let action = serde_json::from_value(value).map_err(|_| RepoError::Storage)?;
        if position != steps.len() as i64 {
            return Err(RepoError::Storage);
        }
        steps.push(Step {
            id,
            position,
            action,
        });
    }
    validate(
        &summary.name,
        &steps
            .iter()
            .map(|step| step.action.clone())
            .collect::<Vec<_>>(),
    )?;
    Ok(Profile { summary, steps })
}

fn validate(name: &str, actions: &[Action]) -> Result<(), RepoError> {
    if name.is_empty()
        || name.len() > 120
        || name != name.trim()
        || has_forbidden_control_or_bidi(name)
        || actions.len() > 12
    {
        return Err(RepoError::Invalid);
    }
    let mut services = HashSet::new();
    let mut units = HashSet::new();
    for action in actions {
        let (_, id, unit) = action.parts();
        if id.is_some_and(|id| !services.insert(id))
            || unit.is_some_and(|unit| !valid_service_name(unit) || !units.insert(unit))
        {
            return Err(RepoError::Invalid);
        }
    }
    Ok(())
}

pub(crate) async fn save(
    pool: &SqlitePool,
    previous: Option<(Id, i64)>,
    name: String,
    actions: Vec<Action>,
) -> Result<Profile, RepoError> {
    validate(&name, &actions)?;
    let mut tx = pool.begin().await?;
    let (id, old_steps) = if let Some((id, revision)) = previous {
        let id = id.0.to_string();
        let old = read_in(&mut tx, &id).await?;
        if old.summary.revision != revision {
            return Err(RepoError::Changed);
        }
        sqlx::query("UPDATE profiles SET name = ?, revision = revision + 1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?")
            .bind(&name).bind(&id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM profile_steps WHERE profile_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        (id, old.steps)
    } else {
        let id = Uuid::new_v4().to_string();
        let result = sqlx::query(
            "INSERT INTO profiles (id, name, created_at, updated_at)
            SELECT ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now')
            WHERE (SELECT count(*) FROM profiles) < 100",
        )
        .bind(&id)
        .bind(&name)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Err(RepoError::Limit);
        }
        (id, Vec::new())
    };
    for (position, action) in actions.iter().enumerate() {
        let step_id = old_steps
            .iter()
            .find(|step| step.action == *action)
            .map_or_else(|| Uuid::new_v4().to_string(), |step| step.id.clone());
        let (kind, service, unit) = action.parts();
        sqlx::query("INSERT INTO profile_steps (id, profile_id, position, action_kind, service_id, unit_name) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(step_id).bind(&id).bind(position as i64).bind(kind).bind(service).bind(unit)
            .execute(&mut *tx).await?;
    }
    let profile = read_in(&mut tx, &id).await?;
    tx.commit().await?;
    Ok(profile)
}

pub(crate) async fn delete(pool: &SqlitePool, id: Id, revision: i64) -> Result<(), RepoError> {
    let result = sqlx::query("DELETE FROM profiles WHERE id = ? AND revision = ?")
        .bind(id.0.to_string())
        .bind(revision)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(RepoError::Changed);
    }
    Ok(())
}

pub(crate) async fn references_target(
    pool: &SqlitePool,
    id: Uuid,
    project: bool,
) -> Result<bool, sqlx::Error> {
    let sql = if project {
        "SELECT EXISTS(SELECT 1 FROM profile_steps JOIN service_definitions ON service_id = service_definitions.id WHERE project_id = ?)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM profile_steps WHERE service_id = ?)"
    };
    sqlx::query_scalar(sql)
        .bind(id.to_string())
        .fetch_one(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::settings::SettingsRepository;

    #[test]
    fn owned_choices_distinguish_matching_service_and_project_names() {
        tauri::async_runtime::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let store = SettingsRepository::open(&dir.path().join("app-data"))
                .await
                .unwrap();
            let pool = store.pool();
            for parent in ["client", "internal"] {
                let folder = dir.path().join(parent).join("workspace");
                std::fs::create_dir_all(&folder).unwrap();
                let (_, project) = store.projects().register(folder.clone()).await.unwrap();
                let service_id = Id(Uuid::new_v4());
                sqlx::query("INSERT INTO service_definitions
                    (id, project_id, name, executable, args_json, approval_digest, approved_at, created_at, updated_at)
                    VALUES (?, ?, 'API', '/usr/bin/true', '[]', '', '', '', '')")
                    .bind(service_id.0.to_string()).bind(project.id()).execute(pool).await.unwrap();

                let choices = owned_choices(pool).await.unwrap();
                let choice = choices
                    .iter()
                    .find(|choice| choice.id == service_id.0.to_string())
                    .unwrap();
                assert_eq!(choice.label, format!("API — {}", folder.display()));
                let action = Action::StartOwnedService {
                    service_id: Id(Uuid::parse_str(&choice.id).unwrap()),
                };
                let saved = save(pool, None, parent.into(), vec![action.clone()])
                    .await
                    .unwrap();
                assert_eq!(saved.steps[0].action, action);
            }
        });
    }

    #[test]
    fn reorder_keeps_ids_and_revision_conflict_preserves_definition() {
        tauri::async_runtime::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let store = SettingsRepository::open(&dir.path().join("app-data"))
                .await
                .unwrap();
            let pool = store.pool();
            let first = Action::StartUserUnit {
                unit_name: "one.service".into(),
            };
            let second = Action::StopUserUnit {
                unit_name: "two.service".into(),
            };
            let original = save(
                pool,
                None,
                "Morning".into(),
                vec![first.clone(), second.clone()],
            )
            .await
            .unwrap();
            let id = Id(Uuid::parse_str(&original.summary.id).unwrap());
            assert!(matches!(
                save(pool, None, "morning".into(), vec![]).await,
                Err(RepoError::NameConflict)
            ));
            assert!(matches!(
                save(
                    pool,
                    Some((id, 1)),
                    "Morning".into(),
                    vec![first.clone(), first.clone()]
                )
                .await,
                Err(RepoError::Invalid)
            ));
            let reordered = save(pool, Some((id, 1)), "Morning".into(), vec![second, first])
                .await
                .unwrap();
            assert_eq!(reordered.summary.revision, 2);
            assert_eq!(reordered.steps[0].id, original.steps[1].id);
            assert_eq!(reordered.steps[1].id, original.steps[0].id);
            assert!(matches!(delete(pool, id, 1).await, Err(RepoError::Changed)));
            assert!(matches!(
                save(pool, Some((id, 1)), "Stale".into(), vec![]).await,
                Err(RepoError::Changed)
            ));
            assert_eq!(read(pool, id).await.unwrap().summary.step_count, 2);
            delete(pool, id, 2).await.unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profile_steps")
                    .fetch_one(pool)
                    .await
                    .unwrap(),
                0
            );
        });
    }

    #[test]
    fn strict_actions_and_service_references_protect_project_deletion() {
        tauri::async_runtime::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let store = SettingsRepository::open(&dir.path().join("app-data"))
                .await
                .unwrap();
            let pool = store.pool();
            let folder = dir.path().join("fixture-project");
            std::fs::create_dir(&folder).unwrap();
            let (_, project) = store.projects().register(folder).await.unwrap();
            let project_id = serde_json::to_value(project).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
            let service_id = Id(Uuid::new_v4());
            sqlx::query("INSERT INTO service_definitions
                (id, project_id, name, executable, args_json, approval_digest, approved_at, created_at, updated_at)
                VALUES (?, ?, 'Fixture', '/usr/bin/true', '[]', '', '', '', '')")
                .bind(service_id.0.to_string()).bind(&project_id).execute(pool).await.unwrap();
            let profile = save(
                pool,
                None,
                "Fixture".into(),
                vec![Action::StartOwnedService { service_id }],
            )
            .await
            .unwrap();
            assert!(references_target(pool, service_id.0, false).await.unwrap());
            assert!(
                references_target(pool, Uuid::parse_str(&project_id).unwrap(), true)
                    .await
                    .unwrap()
            );
            assert!(
                sqlx::query("DELETE FROM projects WHERE id = ?")
                    .bind(&project_id)
                    .execute(pool)
                    .await
                    .is_err()
            );
            assert!(
                sqlx::query("DELETE FROM service_definitions WHERE id = ?")
                    .bind(service_id.0.to_string())
                    .execute(pool)
                    .await
                    .is_err()
            );
            for (position, kind, unit) in [
                (1, "shell", "demo.service"),
                (12, "startUserUnit", "demo.service"),
                (1, "startOwnedService", "demo.service"),
            ] {
                assert!(sqlx::query("INSERT INTO profile_steps (id, profile_id, position, action_kind, unit_name) VALUES (?, ?, ?, ?, ?)")
                    .bind(Uuid::new_v4().to_string()).bind(&profile.summary.id).bind(position).bind(kind).bind(unit)
                    .execute(pool).await.is_err());
            }
            delete(pool, Id(Uuid::parse_str(&profile.summary.id).unwrap()), 1)
                .await
                .unwrap();
            assert_eq!(
                sqlx::query("DELETE FROM projects WHERE id = ?")
                    .bind(&project_id)
                    .execute(pool)
                    .await
                    .unwrap()
                    .rows_affected(),
                1
            );
        });
    }
}
