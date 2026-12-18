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
    pub history_ready: bool,
    pub title: String,
}

impl Session {
    pub fn begin(&mut self, run: Run) {
        if self.title.is_empty() {
            self.title = clip(run.task.lines().next().unwrap_or_default(), 70).to_owned();
        }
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
        json!({"id":self.id,"title":if self.title.is_empty() { title } else { &self.title },"status":self.run.as_ref().map_or("idle",|run|run.status.as_str())})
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
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS relay_chat_history(id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL, payload TEXT NOT NULL); CREATE INDEX IF NOT EXISTS relay_chat_session ON relay_chat_history(session_id,id);")
            .execute(&store.0).await.map_err(|error| error.to_string())?;
        // Build the search index once; maintain it in the same transaction as history.
        let mut index = store.0.begin().await.map_err(|error| error.to_string())?;
        for sql in [
            "CREATE VIRTUAL TABLE IF NOT EXISTS relay_chat_search USING fts5(task, response, detail, content='')",
            "CREATE TABLE IF NOT EXISTS relay_chat_index_version(version INTEGER PRIMARY KEY)",
            "CREATE TRIGGER IF NOT EXISTS relay_chat_search_insert AFTER INSERT ON relay_chat_history BEGIN INSERT INTO relay_chat_search(rowid,task,response,detail) VALUES(new.id,json_extract(new.payload,'$.task'),json_extract(new.payload,'$.response'),json_extract(new.payload,'$.detail')); END",
        ] {
            sqlx::query(sql)
                .execute(&mut *index)
                .await
                .map_err(|error| error.to_string())?;
        }
        let indexed = sqlx::query("INSERT OR IGNORE INTO relay_chat_index_version VALUES(1)")
            .execute(&mut *index)
            .await
            .map_err(|error| error.to_string())?;
        if indexed.rows_affected() != 0 {
            sqlx::query("INSERT INTO relay_chat_search(rowid,task,response,detail) SELECT id,json_extract(payload,'$.task'),json_extract(payload,'$.response'),json_extract(payload,'$.detail') FROM relay_chat_history")
                .execute(&mut *index).await.map_err(|error| error.to_string())?;
        }
        index.commit().await.map_err(|error| error.to_string())?;
        // Migrate retained turns once, including those in closed sessions.
        let rows = sqlx::query("SELECT id,payload FROM relay_sessions WHERE coalesce(json_extract(payload,'$.history_ready'),0)=0")
            .fetch_all(&store.0).await.map_err(|error| error.to_string())?;
        for row in rows {
            let mut session = Self::decode(row)?;
            let mut tx = store.0.begin().await.map_err(|error| error.to_string())?;
            session.title = session.summary()["title"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if session.run.is_none() && session.turns.is_empty() {
                session.title.clear();
            }
            session.history_ready = true;
            let migrated = sqlx::query("UPDATE relay_sessions SET payload=? WHERE id=? AND coalesce(json_extract(payload,'$.history_ready'),0)=0")
                .bind(json!(session).to_string()).bind(session.id).execute(&mut *tx).await.map_err(|error| error.to_string())?;
            if migrated.rows_affected() != 0 {
                for turn in &session.turns {
                    sqlx::query("INSERT INTO relay_chat_history(session_id,payload) VALUES(?,?)")
                        .bind(session.id)
                        .bind(json!(turn).to_string())
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            tx.commit().await.map_err(|error| error.to_string())?;
        }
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
        session.history_ready = true;
        if session.title.is_empty() && session.run.is_some() {
            session.title = session.summary()["title"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
        }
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

    pub async fn begin(&self, previous: &Session, run: Run) -> Result<Session, String> {
        let mut next = previous.clone();
        next.begin(run);
        let mut tx = self.0.begin().await.map_err(|error| error.to_string())?;
        if let Some(turn) = &previous.run {
            sqlx::query("INSERT INTO relay_chat_history(session_id,payload) VALUES(?,?)")
                .bind(previous.id)
                .bind(json!(turn).to_string())
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
        }
        sqlx::query("UPDATE relay_sessions SET payload=? WHERE id=?")
            .bind(json!(next).to_string())
            .bind(next.id)
            .execute(&mut *tx)
            .await
            .map_err(|error| error.to_string())?;
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(next)
    }

    pub async fn summaries(&self) -> Result<Vec<Value>, String> {
        let rows = sqlx::query("SELECT id,closed_at, json_extract(payload,'$.title') AS title FROM relay_sessions ORDER BY id DESC")
            .fetch_all(&self.0).await.map_err(|error| error.to_string())?;
        Ok(rows.into_iter().map(|row| json!({"id":row.get::<i64,_>("id"),"closed":row.get::<Option<i64>,_>("closed_at").is_some(),"title":row.get::<Option<String>,_>("title").filter(|s| !s.is_empty()).unwrap_or_else(|| "New session".into())})).collect())
    }

    pub async fn history(
        &self,
        session: i64,
        query: &str,
        offset: i64,
    ) -> Result<Vec<Run>, String> {
        let rows = sqlx::query_scalar::<_, String>("SELECT payload FROM (SELECT id, payload, 0 AS current FROM relay_chat_history WHERE session_id=? UNION ALL SELECT 0, json_extract(payload,'$.run'), 1 FROM relay_sessions WHERE id=? AND json_type(payload,'$.run')='object') WHERE instr(lower(payload),lower(?))>0 ORDER BY current DESC,id DESC LIMIT 11 OFFSET ?")
            .bind(session).bind(session).bind(query).bind(offset).fetch_all(&self.0).await.map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|row| serde_json::from_str(&row).map_err(|error| error.to_string()))
            .collect()
    }

    pub async fn recall(&self, session: i64, query: &str) -> Result<Vec<Run>, String> {
        let terms = crate::memory::terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        // Terms are alphanumeric; quoting prevents FTS operators from changing the query.
        let expression = terms
            .iter()
            .take(12)
            .map(|term| format!("\"{term}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        let rows = sqlx::query_scalar::<_, String>("SELECT h.payload FROM relay_chat_search s JOIN relay_chat_history h ON h.id=s.rowid WHERE relay_chat_search MATCH ? AND h.session_id=? AND h.id NOT IN (SELECT id FROM relay_chat_history WHERE session_id=? ORDER BY id DESC LIMIT 2) ORDER BY bm25(relay_chat_search, 3.0, 1.0, 1.0), h.id DESC LIMIT 4")
            .bind(expression).bind(session).bind(session).fetch_all(&self.0).await.map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|row| serde_json::from_str(&row).map_err(|error| error.to_string()))
            .collect()
    }

    pub async fn context_counts(&self, session: i64) -> Result<i64, String> {
        sqlx::query_scalar("SELECT count(*) FROM relay_chat_history WHERE session_id=?")
            .bind(session)
            .fetch_one(&self.0)
            .await
            .map_err(|error| error.to_string())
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

    pub async fn reopen_id(&self, id: i64) -> Result<Option<Session>, String> {
        let row = sqlx::query("UPDATE relay_sessions SET closed_at=NULL WHERE id=? AND closed_at IS NOT NULL RETURNING id,payload")
            .bind(id).fetch_optional(&self.0).await.map_err(|error| error.to_string())?;
        row.map(Self::decode).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn chat_history_survives_compaction_and_is_session_scoped() -> Result<(), String> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .map_err(|e| e.to_string())?;
        let (store, mut sessions) = SessionStore::open(pool.clone(), None).await?;
        let mut session = sessions.remove(0);
        let other = store.insert(Session::default()).await?;
        for index in 0..13 {
            let run = Run {
                status: "answered".into(),
                task: format!("Task {index} unique-{index} marker{index}"),
                agent: "codex".into(),
                attempts: vec![],
                model: String::new(),
                account: String::new(),
                detail: String::new(),
                response: format!("Answer {index}"),
            };
            session = store.begin(&session, run).await?;
        }
        assert_eq!(session.turns.len(), MAX_TURNS);
        assert_eq!(store.history(session.id, "unique-0", 0).await?.len(), 1);
        assert!(
            store
                .recall(session.id, "marker0")
                .await?
                .iter()
                .any(|run| run.task.contains("marker0"))
        );
        assert!(store.recall(other.id, "marker0").await?.is_empty());
        assert!(store.history(other.id, "unique-0", 0).await?.is_empty());
        assert_eq!(store.history(session.id, "", 0).await?.len(), 11);
        assert_eq!(store.history(session.id, "", 10).await?.len(), 3);
        store.close(session.id).await?;
        let (reopened, _) = SessionStore::open(pool, None).await?;
        assert_eq!(reopened.history(session.id, "unique-0", 0).await?.len(), 1);
        assert_eq!(reopened.reopen().await?.unwrap().id, session.id);
        Ok(())
    }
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
