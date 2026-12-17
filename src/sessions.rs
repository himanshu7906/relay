use crate::{Run, memory::clip};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};

pub const MAX_OPEN: usize = 16;
const MAX_EVENTS: usize = 36;
const MAX_TURNS: usize = 8;

#[derive(Clone, Deserialize, Serialize)]
pub struct Event {
    pub at: i64,
    pub agent: String,
    pub label: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Session {
    #[serde(skip)]
    pub id: i64,
    pub run: Option<Run>,
    pub turns: Vec<Run>,
    pub activity: Vec<Event>,
    pub started: Option<i64>,
    pub finished: Option<i64>,
}

impl Session {
    pub fn begin(&mut self, run: Run) {
        if let Some(mut previous) = self.run.take() {
            previous.response = clip(&previous.response, 8000).to_owned();
            self.turns.push(previous);
            if self.turns.len() > MAX_TURNS {
                self.turns.remove(0);
            }
        }
        self.started = Some(Utc::now().timestamp_millis());
        self.finished = None;
        self.activity.clear();
        self.event(&run.agent, "Prompt received. Preparing the run.");
        self.run = Some(run);
    }

    pub fn event(&mut self, agent: &str, label: &str) {
        if self
            .activity
            .last()
            .is_some_and(|event| event.agent == agent && event.label == label)
        {
            return;
        }
        if self.activity.len() >= MAX_EVENTS {
            self.activity.remove(0);
        }
        self.activity.push(Event {
            at: Utc::now().timestamp_millis(),
            agent: agent.into(),
            label: label.into(),
        });
    }

    pub fn summary(&self) -> Value {
        let title = self
            .turns
            .first()
            .or(self.run.as_ref())
            .map_or("New session", |run| {
                let line = run.task.lines().next().unwrap_or_default();
                if line.is_empty() {
                    "New session"
                } else {
                    clip(line, 70)
                }
            });
        json!({"id":self.id,"title":title,"status":self.run.as_ref().map_or("idle",|run|run.status.as_str())})
    }
}

#[derive(Clone)]
pub struct SessionStore(SqlitePool);

impl SessionStore {
    pub async fn open(
        pool: SqlitePool,
        legacy: Option<Run>,
    ) -> Result<(Self, Vec<Session>), String> {
        let store = Self(pool);
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS relay_sessions(
            id INTEGER PRIMARY KEY, payload TEXT NOT NULL, closed_at INTEGER
        ) STRICT; CREATE INDEX IF NOT EXISTS relay_sessions_closed ON relay_sessions(closed_at);",
        )
        .execute(&store.0)
        .await
        .map_err(|error| error.to_string())?;
        let total: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM relay_sessions)")
            .fetch_one(&store.0)
            .await
            .map_err(|error| error.to_string())?;
        if total == 0 {
            store
                .insert(Session {
                    run: legacy,
                    ..Session::default()
                })
                .await?;
        }
        let rows = sqlx::query(
            "SELECT id,payload FROM relay_sessions WHERE closed_at IS NULL ORDER BY id LIMIT ?",
        )
        .bind(MAX_OPEN as i64)
        .fetch_all(&store.0)
        .await
        .map_err(|error| error.to_string())?;
        let mut sessions = rows
            .into_iter()
            .map(Self::decode)
            .collect::<Result<Vec<_>, _>>()?;
        if sessions.is_empty() {
            sessions.push(store.insert(Session::default()).await?);
        }
        for session in &mut sessions {
            if let Some(run) = &mut session.run
                && run.status == "running"
            {
                run.status = "interrupted".into();
                run.detail =
                    "The previous process ended. Review the working tree before resuming.".into();
                let agent = run.agent.clone();
                session.finished = Some(Utc::now().timestamp_millis());
                session.event(&agent, "The app closed before this run finished.");
                store.save(session).await?;
            }
        }
        Ok((store, sessions))
    }

    fn decode(row: sqlx::sqlite::SqliteRow) -> Result<Session, String> {
        let payload: String = row.get("payload");
        let mut session: Session =
            serde_json::from_str(&payload).map_err(|error| error.to_string())?;
        session.id = row.get("id");
        Ok(session)
    }

    pub async fn insert(&self, mut session: Session) -> Result<Session, String> {
        let payload = serde_json::to_string(&session).map_err(|error| error.to_string())?;
        let result = sqlx::query("INSERT INTO relay_sessions(payload) VALUES(?)")
            .bind(payload)
            .execute(&self.0)
            .await
            .map_err(|error| error.to_string())?;
        session.id = result.last_insert_rowid();
        Ok(session)
    }

    pub async fn save(&self, session: &Session) -> Result<(), String> {
        let payload = serde_json::to_string(session).map_err(|error| error.to_string())?;
        sqlx::query("UPDATE relay_sessions SET payload=? WHERE id=?")
            .bind(payload)
            .bind(session.id)
            .execute(&self.0)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn close(&self, id: i64) -> Result<(), String> {
        sqlx::query("UPDATE relay_sessions SET closed_at=? WHERE id=? AND closed_at IS NULL")
            .bind(Utc::now().timestamp_millis())
            .bind(id)
            .execute(&self.0)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn reopen(&self) -> Result<Option<Session>, String> {
        let row = sqlx::query("UPDATE relay_sessions SET closed_at=NULL WHERE id=(
            SELECT id FROM relay_sessions WHERE closed_at IS NOT NULL ORDER BY closed_at DESC,id DESC LIMIT 1
        ) RETURNING id,payload").fetch_optional(&self.0).await.map_err(|error| error.to_string())?;
        row.map(Self::decode).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn independent_sessions_restore_and_reopen() -> Result<(), String> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .map_err(|error| error.to_string())?;
        let (store, mut tabs) = SessionStore::open(pool.clone(), None).await?;
        let first = tabs.first_mut().ok_or("Missing first tab")?;
        first.begin(Run {
            status: "running".into(),
            task: "First task".into(),
            agent: "codex".into(),
            model: String::new(),
            account: String::new(),
            attempts: Vec::new(),
            detail: String::new(),
            response: String::new(),
        });
        store.save(first).await?;
        let second = store.insert(Session::default()).await?;
        store.close(second.id).await?;
        let restored = store
            .reopen()
            .await?
            .ok_or("Closed tab could not be reopened")?;
        assert_eq!(restored.id, second.id);
        assert!(restored.run.is_none());
        let (_, recovered) = SessionStore::open(pool, None).await?;
        assert_eq!(recovered.len(), 2);
        assert_eq!(
            recovered[0].run.as_ref().ok_or("Lost draft run")?.status,
            "interrupted"
        );
        assert!(recovered[1].run.is_none());
        Ok(())
    }
}
