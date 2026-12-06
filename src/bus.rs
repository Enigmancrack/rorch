//! Agent message bus: questions, answers, notes and handoffs, persisted in SQLite.
//!
//! Workers never call each other directly; the engine's relay node turns an open
//! question into an answer task and the answer is delivered back to the asker.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use tokio_rusqlite::Connection;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    ts REAL NOT NULL,
    sender TEXT NOT NULL,
    recipient TEXT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    reply_to TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'new'
);
CREATE INDEX IF NOT EXISTS idx_run ON messages(run_id, status);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub run_id: String,
    pub ts: f64,
    pub sender: String,
    pub recipient: String,
    pub kind: String,
    pub body: String,
    pub reply_to: String,
    pub status: String,
}

impl Message {
    pub fn line(&self) -> String {
        format!(
            "[{}] {} -> {}: {}",
            self.kind,
            self.sender,
            self.recipient,
            self.body.trim()
        )
    }
}

#[derive(Clone)]
pub struct Bus {
    conn: Arc<Connection>,
    run_id: String,
    path: PathBuf,
}

fn now_s() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

impl Bus {
    pub async fn open(run_id: impl Into<String>, path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .await
            .with_context(|| format!("open bus {}", path.display()))?;
        conn.call(|c| {
            c.busy_timeout(std::time::Duration::from_millis(5000))?;
            c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
            c.execute_batch(SCHEMA)?;
            Ok::<(), rusqlite::Error>(())
        })
        .await?;
        Ok(Self {
            conn: Arc::new(conn),
            run_id: run_id.into(),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub async fn send(
        &self,
        sender: &str,
        recipient: &str,
        body: &str,
        kind: &str,
        reply_to: &str,
    ) -> Result<String> {
        let kinds = ["question", "answer", "note", "handoff"];
        if !kinds.contains(&kind) {
            anyhow::bail!("kind must be one of {kinds:?}");
        }
        // 128 bits of uuid, not a 40-bit slice: a collision on the primary key
        // would abort the whole run instead of just one message.
        let id = format!("m{}", uuid::Uuid::new_v4().simple());
        let (run, sender, recipient, body, kind, reply_to, id2) = (
            self.run_id.clone(),
            sender.to_string(),
            recipient.to_string(),
            body.to_string(),
            kind.to_string(),
            reply_to.to_string(),
            id.clone(),
        );
        self.conn
            .call(move |c| {
                c.execute(
                    "INSERT INTO messages (id, run_id, ts, sender, recipient, kind, body, reply_to, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'new')",
                    params![id2, run, now_s(), sender, recipient, kind, body, reply_to],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(id)
    }

    pub async fn inbox(&self, recipient: &str, unread_only: bool) -> Result<Vec<Message>> {
        let run = self.run_id.clone();
        let recipient = recipient.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let sql = if unread_only {
                    "SELECT id, run_id, ts, sender, recipient, kind, body, reply_to, status
                     FROM messages WHERE run_id=?1 AND recipient=?2 AND status='new' ORDER BY ts"
                } else {
                    "SELECT id, run_id, ts, sender, recipient, kind, body, reply_to, status
                     FROM messages WHERE run_id=?1 AND recipient=?2 ORDER BY ts"
                };
                let mut stmt = c.prepare(sql)?;
                let rows = stmt
                    .query_map(params![run, recipient], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn consume(&self, recipient: &str) -> Result<Vec<Message>> {
        let messages = self.inbox(recipient, true).await?;
        for message in &messages {
            self.mark(&message.id, "delivered").await?;
        }
        Ok(messages)
    }

    pub async fn mark(&self, id: &str, status: &str) -> Result<()> {
        let id = id.to_string();
        let status = status.to_string();
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE messages SET status=?2 WHERE id=?1",
                    params![id, status],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn open_questions(&self) -> Result<Vec<Message>> {
        let run = self.run_id.clone();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, run_id, ts, sender, recipient, kind, body, reply_to, status
                     FROM messages WHERE run_id=?1 AND kind='question' AND status='new' ORDER BY ts",
                )?;
                let rows = stmt
                    .query_map(params![run], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn log(&self) -> Result<Vec<Message>> {
        let run = self.run_id.clone();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, run_id, ts, sender, recipient, kind, body, reply_to, status
                     FROM messages WHERE run_id=?1 ORDER BY ts",
                )?;
                let rows = stmt
                    .query_map(params![run], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn prune(&self, keep_days: u64) -> Result<usize> {
        let cutoff = now_s() - keep_days as f64 * 86_400.0;
        self.prune_before(cutoff).await
    }

    pub async fn prune_before(&self, cutoff: f64) -> Result<usize> {
        let deleted = self
            .conn
            .call(move |c| {
                let deleted = c.execute("DELETE FROM messages WHERE ts <= ?1", params![cutoff])?;
                Ok::<_, rusqlite::Error>(deleted)
            })
            .await?;
        Ok(deleted)
    }

    pub async fn find(&self, id: &str) -> Result<Option<Message>> {
        let id = id.to_string();
        let row = self
            .conn
            .call(move |c| {
                let row = c
                    .query_row(
                        "SELECT id, run_id, ts, sender, recipient, kind, body, reply_to, status
                         FROM messages WHERE id=?1",
                        params![id],
                        map_message,
                    )
                    .ok();
                Ok::<_, rusqlite::Error>(row)
            })
            .await?;
        Ok(row)
    }
}

fn map_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: r.get(0)?,
        run_id: r.get(1)?,
        ts: r.get(2)?,
        sender: r.get(3)?,
        recipient: r.get(4)?,
        kind: r.get(5)?,
        body: r.get(6)?,
        reply_to: r.get(7)?,
        status: r.get(8)?,
    })
}
