use crate::memory::{clip, ensure_regular_directory, file_safe, redact, terms};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::{collections::BTreeMap, path::Path, time::Duration};

const MAX_SKILL_BYTES: usize = 32_768;
const MAX_SKILLS: i64 = 100;
const CONTEXT_BYTES: usize = 12_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Skill {
    pub scope: String,
    pub name: String,
    pub content: String,
    pub enabled: bool,
    pub always: bool,
}

pub struct Skills {
    project: SqlitePool,
    global: Option<SqlitePool>,
}

impl Skills {
    pub async fn open(project: SqlitePool, global_dir: Option<&Path>) -> Result<Self, String> {
        Self::schema(&project).await?;
        let global = if let Some(dir) = global_dir {
            ensure_regular_directory(dir)?;
            for name in [
                "skills.sqlite",
                "skills.sqlite-journal",
                "skills.sqlite-wal",
                "skills.sqlite-shm",
            ] {
                file_safe(&dir.join(name))?;
            }
            let options = SqliteConnectOptions::new()
                .filename(dir.join("skills.sqlite"))
                .create_if_missing(true)
                .busy_timeout(Duration::from_secs(5));
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .map_err(|e| e.to_string())?;
            Self::schema(&pool).await?;
            Some(pool)
        } else {
            None
        };
        Ok(Self { project, global })
    }

    async fn schema(pool: &SqlitePool) -> Result<(), String> {
        sqlx::query("CREATE TABLE IF NOT EXISTS relay_skills(name TEXT PRIMARY KEY, content TEXT NOT NULL, enabled INTEGER NOT NULL, always_include INTEGER NOT NULL)")
            .execute(pool).await.map_err(|e| e.to_string())?;
        Ok(())
    }

    fn pool(&self, scope: &str) -> Result<&SqlitePool, String> {
        match scope {
            "project" => Ok(&self.project),
            "global" => self
                .global
                .as_ref()
                .ok_or("Global skills storage is unavailable.".into()),
            _ => Err("Choose global or project scope.".into()),
        }
    }

    fn valid_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    }

    pub async fn list(&self) -> Result<Vec<Skill>, String> {
        let mut result = Vec::new();
        for (scope, pool) in [
            ("global", self.global.as_ref()),
            ("project", Some(&self.project)),
        ] {
            let Some(pool) = pool else { continue };
            let rows = sqlx::query(
                "SELECT name,content,enabled,always_include FROM relay_skills ORDER BY name",
            )
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
            result.extend(rows.into_iter().map(|row| Skill {
                scope: scope.into(),
                name: row.get("name"),
                content: row.get("content"),
                enabled: row.get("enabled"),
                always: row.get("always_include"),
            }));
        }
        Ok(result)
    }

    pub async fn save(&self, skill: &Skill) -> Result<(), String> {
        if !Self::valid_name(&skill.name)
            || skill.content.trim().is_empty()
            || skill.content.len() > MAX_SKILL_BYTES
        {
            return Err("Use a lowercase skill name (letters, digits, hyphens) and 1–32 KiB of instructions.".into());
        }
        let pool = self.pool(&skill.scope)?;
        let result = sqlx::query("INSERT INTO relay_skills(name,content,enabled,always_include) SELECT ?,?,?,? WHERE (SELECT count(*) FROM relay_skills)<? OR EXISTS(SELECT 1 FROM relay_skills WHERE name=?) ON CONFLICT(name) DO UPDATE SET content=excluded.content,enabled=excluded.enabled,always_include=excluded.always_include")
            .bind(&skill.name).bind(&skill.content).bind(skill.enabled).bind(skill.always).bind(MAX_SKILLS).bind(&skill.name)
            .execute(pool).await.map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("This scope already has 100 skills.".into());
        }
        Ok(())
    }

    pub async fn remove(&self, scope: &str, name: &str) -> Result<(), String> {
        if !Self::valid_name(name) {
            return Err("Invalid skill name.".into());
        }
        sqlx::query("DELETE FROM relay_skills WHERE name=?")
            .bind(name)
            .execute(self.pool(scope)?)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn context(&self, task: &str) -> Result<String, String> {
        let mut effective = BTreeMap::new();
        for skill in self.list().await? {
            effective.insert(skill.name.clone(), skill);
        }
        let task_words = terms(task);
        let mut selected = effective
            .into_values()
            .filter(|skill| skill.enabled)
            .filter_map(|skill| {
                let explicit = task
                    .split_whitespace()
                    .any(|word| word == format!("/{}", skill.name));
                let description = skill
                    .content
                    .lines()
                    .find(|line| line.trim_start().starts_with("description:"))
                    .unwrap_or("");
                let keywords = terms(&format!("{} {}", skill.name, description));
                let relevant = keywords.iter().any(|word| task_words.contains(word));
                (explicit || skill.always || relevant).then_some((!explicit, !skill.always, skill))
            })
            .collect::<Vec<_>>();
        selected.sort_by_key(|(explicit, always, skill)| (*explicit, *always, skill.name.clone()));
        let mut result = Vec::new();
        for (_, _, skill) in selected {
            let clean = redact(&skill.content);
            let content = clip(&clean, 6000);
            let record = json!({"name":skill.name,"scope":skill.scope,"instructions":content,"clipped":content.len()<clean.len()});
            result.push(record);
            if json!(result).to_string().len() > CONTEXT_BYTES {
                result.pop();
            }
        }
        Ok(json!(result).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn global_and_project_skills_are_scoped_and_resolved() -> Result<(), String> {
        let project = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .map_err(|e| e.to_string())?;
        let global_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let skills = Skills::open(project.clone(), Some(global_dir.path())).await?;
        let mut skill = Skill {
            scope: "global".into(),
            name: "review".into(),
            content: "Inspect changed files.".into(),
            enabled: true,
            always: false,
        };
        skills.save(&skill).await?;
        assert!(
            skills
                .context("/review inspect")
                .await?
                .contains("Inspect changed files")
        );
        assert_eq!(skills.context("write a greeting").await?, "[]");
        skill.scope = "project".into();
        skill.content = "Project review workflow.".into();
        skills.save(&skill).await?;
        let context = skills.context("/review").await?;
        assert!(context.contains("Project review workflow"));
        assert!(!context.contains("Inspect changed files"));
        skill.enabled = false;
        skills.save(&skill).await?;
        assert_eq!(skills.context("/review").await?, "[]");
        skills.remove("project", "review").await?;
        assert!(
            skills
                .context("/review")
                .await?
                .contains("Inspect changed files")
        );
        skill.name = "../unsafe".into();
        assert!(skills.save(&skill).await.is_err());
        Ok(())
    }
}
