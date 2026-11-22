use sqlx::SqlitePool;

pub(crate) struct EditorProfile {
    pub name: String,
    pub executable: String,
    pub args_template: Vec<String>,
    pub executable_identity: String,
}

#[derive(sqlx::FromRow)]
struct StoredEditorProfile {
    name: String,
    executable: String,
    args_template: String,
    executable_identity: String,
}

pub(crate) struct EditorRepository<'a>(pub(super) &'a SqlitePool);

impl EditorRepository<'_> {
    pub(crate) async fn list(&self) -> Result<Vec<EditorProfile>, sqlx::Error> {
        sqlx::query_as::<_, StoredEditorProfile>(
            "SELECT name, executable, args_template, executable_identity
             FROM editor_profiles ORDER BY name, executable",
        )
        .fetch_all(self.0)
        .await?
        .into_iter()
        .map(|row| {
            Ok(EditorProfile {
                name: row.name,
                executable: row.executable,
                args_template: serde_json::from_str(&row.args_template)
                    .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
                executable_identity: row.executable_identity,
            })
        })
        .collect()
    }

    pub(crate) async fn save(&self, profile: &EditorProfile) -> Result<(), sqlx::Error> {
        let template = serde_json::to_string(&profile.args_template)
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        sqlx::query(
            "INSERT INTO editor_profiles (name, executable, args_template, executable_identity)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (name, executable) DO UPDATE SET
                 args_template = excluded.args_template,
                 executable_identity = excluded.executable_identity",
        )
        .bind(&profile.name)
        .bind(&profile.executable)
        .bind(template)
        .bind(&profile.executable_identity)
        .execute(self.0)
        .await?;
        Ok(())
    }
}
