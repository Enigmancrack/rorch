//! Durable state: runs, tasks, results, events. One writer, WAL, no blob checkpoints.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio_rusqlite::Connection;

use crate::model::{RunState, Task, TaskResult};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    goal TEXT NOT NULL,
    acceptance TEXT NOT NULL DEFAULT '[]',
    phase TEXT NOT NULL DEFAULT 'new',
    verdict TEXT,
    rounds INTEGER NOT NULL DEFAULT 0,
    round INTEGER NOT NULL DEFAULT 0,
    consults INTEGER NOT NULL DEFAULT 0,
    synthesis TEXT NOT NULL DEFAULT '',
    error TEXT,
    goal_hash TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tasks (
    run_id TEXT NOT NULL,
    round INTEGER NOT NULL,
    id TEXT NOT NULL,
    role TEXT NOT NULL,
    brief TEXT NOT NULL,
    depends_on TEXT NOT NULL DEFAULT '[]',
    kind TEXT NOT NULL DEFAULT 'work',
    reply_to TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending',
    session_id TEXT,
    PRIMARY KEY (run_id, round, id)
);
CREATE TABLE IF NOT EXISTS results (
    run_id TEXT NOT NULL,
    round INTEGER NOT NULL,
    task_id TEXT NOT NULL,
    attempt INTEGER NOT NULL DEFAULT 0,
    role TEXT NOT NULL,
    ok INTEGER NOT NULL,
    output TEXT NOT NULL,
    session_id TEXT,
    cost REAL NOT NULL DEFAULT 0,
    tokens INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, round, task_id, attempt)
);
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    ts INTEGER NOT NULL,
    phase TEXT NOT NULL,
    level TEXT NOT NULL DEFAULT 'info',
    task_id TEXT,
    message TEXT NOT NULL,
    data TEXT
);
CREATE INDEX IF NOT EXISTS idx_events_run ON events(run_id, id);
CREATE INDEX IF NOT EXISTS idx_tasks_run ON tasks(run_id, round, status);
"#;

/// Schema version rorch expects. Bump together with a migration step in
/// `open`; older databases are upgraded, newer ones are refused rather than
/// silently relabelled.
const SCHEMA_VERSION: i64 = 1;

#[derive(Debug, Clone)]
pub struct RunMeta {
    pub id: String,
    pub phase: String,
    pub verdict: Option<String>,
    pub rounds: u32,
    pub error: Option<String>,
    pub updated_at: i64,
    pub output_tokens: i64,
    pub reported_cost: f64,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Usage {
    pub output_tokens: i64,
    pub reported_cost: f64,
}

/// One run's spend for `rorch status --usage`: the totals `usage` reports plus
/// how many tasks the run planned and how many result rows it recorded.
#[derive(Debug, Clone, Serialize)]
pub struct RunUsage {
    pub id: String,
    pub phase: String,
    pub verdict: Option<String>,
    pub output_tokens: i64,
    pub reported_cost: f64,
    pub tasks: i64,
    pub results: i64,
}

/// Spend rolled up per verdict. `None` is a run that has no verdict yet.
#[derive(Debug, Clone, Serialize)]
pub struct VerdictUsage {
    pub verdict: Option<String>,
    pub runs: i64,
    pub tasks: i64,
    pub results: i64,
    pub output_tokens: i64,
    pub reported_cost: f64,
}

/// Roll `usage_rows` up per verdict, keeping first-seen order so the most
/// recently touched verdict prints first. Summing rows (instead of a second
/// SQL aggregate) keeps the rollup equal to the per-run figures by construction.
pub fn sum_by_verdict(rows: &[RunUsage]) -> Vec<VerdictUsage> {
    let mut out: Vec<VerdictUsage> = Vec::new();
    for row in rows {
        match out.iter_mut().find(|slot| slot.verdict == row.verdict) {
            Some(slot) => {
                slot.runs += 1;
                slot.tasks += row.tasks;
                slot.results += row.results;
                slot.output_tokens += row.output_tokens;
                slot.reported_cost += row.reported_cost;
            }
            None => out.push(VerdictUsage {
                verdict: row.verdict.clone(),
                runs: 1,
                tasks: row.tasks,
                results: row.results,
                output_tokens: row.output_tokens,
                reported_cost: row.reported_cost,
            }),
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct EventRow {
    pub id: i64,
    pub ts: i64,
    pub phase: String,
    pub level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TracePage {
    pub events: Vec<EventRow>,
    pub next_cursor: Option<i64>,
    pub duration_ms: i64,
    #[serde(skip)]
    pub start_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskState {
    pub id: String,
    pub role: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunRecord {
    pub state: RunState,
    pub phase: String,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Connection>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// SHA-256 of `data`, lowercase hex. A thin wrapper over [`Sha256::digest`]
/// keeps one stable entry point for the goal fingerprint; `tests/store_bus.rs`
/// pins the output to FIPS 180-4 vectors.
fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Trim and collapse every run of whitespace to one space, so a goal pasted
/// with different indentation or line wrapping fingerprints the same.
fn normalize_goal_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Fingerprint of a run's intent: SHA-256 over the normalized goal followed by
/// every acceptance criterion, separated by a unit separator so no pair of
/// (goal, criteria) can collide by concatenation. Criterion order is part of
/// the identity — a different order is a different run.
pub fn goal_hash(goal: &str, acceptance: &[String]) -> String {
    let mut canonical = normalize_goal_text(goal);
    for criterion in acceptance {
        canonical.push('\u{1f}');
        canonical.push_str(&normalize_goal_text(criterion));
    }
    sha256_hex(canonical.as_bytes())
}

/// An earlier run with the same [`goal_hash`]. The ledger already holds
/// duplicates; `run` reports them instead of silently paying for the work again.
#[derive(Debug, Clone, Serialize)]
pub struct PriorGoal {
    pub id: String,
    pub verdict: Option<String>,
    pub phase: String,
    pub created_at: i64,
}

impl PriorGoal {
    /// One line, stderr-shaped: `run` prints it verbatim so the tests can pin
    /// the wording without going through the binary.
    pub fn warning(&self) -> String {
        let verdict = self.verdict.as_deref().unwrap_or("none");
        format!(
            "WARN: same goal already run as {} (verdict: {verdict}, phase: {}); pass --force to silence",
            self.id, self.phase
        )
    }
}

/// How long a run may stay in an in-progress phase without a heartbeat before
/// its process counts as dead. 30 minutes matches the default `run.task_timeout`
/// (1800 s): a worker that is still working is never mistaken for a corpse, and
/// a run whose engine was SIGKILLed or whose terminal was closed is closed out.
pub const STALE_GRACE_MS: i64 = 30 * 60 * 1000;

fn ensure_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    // Check and ALTER inside one transaction: two rorch processes starting at
    // the same time must not both decide the column is missing.
    let tx = conn.unchecked_transaction()?;
    let exists: bool = {
        let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        names.iter().any(|name| name == column)
    };
    if !exists {
        tx.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    tx.commit()
}

/// Fill `goal_hash` for rows written before the column existed. Idempotent:
/// only rows with an empty hash are computed, so a second open writes nothing,
/// and no other column is touched. A row whose acceptance JSON is corrupt keeps
/// the empty hash instead of hiding data that `load_run` refuses to read.
fn backfill_goal_hashes(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    let rows: Vec<(String, String, String)> = {
        let mut stmt =
            conn.prepare("SELECT id, goal, acceptance FROM runs WHERE goal_hash = ''")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if rows.is_empty() {
        return Ok(0);
    }
    let mut filled = 0;
    let tx = conn.unchecked_transaction()?;
    for (id, goal, acceptance) in rows {
        let Ok(criteria) = serde_json::from_str::<Vec<String>>(&acceptance) else {
            continue;
        };
        let hash = goal_hash(&goal, &criteria);
        filled += tx.execute(
            "UPDATE runs SET goal_hash=?2 WHERE id=?1 AND goal_hash=''",
            params![id, hash],
        )?;
    }
    tx.commit()?;
    Ok(filled)
}

/// Read, check and (only when the DB is older) move the schema version.
fn migrate(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(format!(
                "database schema v{version} is newer than this rorch (v{SCHEMA_VERSION}); upgrade rorch"
            )),
        ));
    }
    if version == 0 {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    }
    Ok(())
}

impl Store {
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .await
            .with_context(|| format!("open {}", path.display()))?;
        conn.call(|c| {
            c.busy_timeout(std::time::Duration::from_millis(5000))?;
            c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
            c.execute_batch(SCHEMA)?;
            ensure_column(c, "runs", "round", "INTEGER NOT NULL DEFAULT 0")?;
            ensure_column(c, "runs", "synthesis", "TEXT NOT NULL DEFAULT ''")?;
            ensure_column(c, "runs", "goal_hash", "TEXT NOT NULL DEFAULT ''")?;
            migrate(c)?;
            // The index needs the column, so it is created after the migration
            // step instead of inside `SCHEMA` (which runs on old databases too).
            c.execute_batch("CREATE INDEX IF NOT EXISTS idx_runs_goal_hash ON runs(goal_hash)")?;
            backfill_goal_hashes(c)?;
            Ok::<(), rusqlite::Error>(())
        })
        .await
        .context("init schema")?;
        Ok(Self {
            conn: Arc::new(conn),
        })
    }

    pub async fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().await?;
        conn.call(|c| {
            c.execute_batch(SCHEMA)?;
            Ok::<(), rusqlite::Error>(())
        })
        .await?;
        Ok(Self {
            conn: Arc::new(conn),
        })
    }

    pub async fn upsert_run(&self, id: &str, goal: &str, acceptance: &[String]) -> Result<()> {
        let hash = if goal.trim().is_empty() {
            String::new()
        } else {
            goal_hash(goal, acceptance)
        };
        let acceptance = serde_json::to_string(acceptance)?;
        let id = id.to_string();
        let goal = goal.to_string();
        self.conn
            .call(move |c| {
                let now = now_ms();
                // `goal_hash` follows the goal that created the row: an empty
                // goal (a resume of an unknown run) never clears a stored hash.
                c.execute(
                    "INSERT INTO runs (id, goal, acceptance, goal_hash, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                     ON CONFLICT(id) DO UPDATE SET
                         updated_at=?5,
                         goal=CASE WHEN excluded.goal='' THEN runs.goal ELSE excluded.goal END,
                         goal_hash=CASE
                             WHEN excluded.goal_hash='' THEN runs.goal_hash
                             ELSE excluded.goal_hash
                         END",
                    params![id, goal, acceptance, hash, now],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    /// Earlier runs whose normalized goal + acceptance fingerprint is `hash`,
    /// newest first, skipping the run that is starting now. Drives the `run`
    /// warning: the ledger already holds 2–3 copies of some goals and nothing
    /// used to say so.
    pub async fn prior_goals(
        &self,
        hash: &str,
        exclude: &str,
        limit: usize,
    ) -> Result<Vec<PriorGoal>> {
        if hash.is_empty() {
            return Ok(Vec::new());
        }
        let hash = hash.to_string();
        let exclude = exclude.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, verdict, phase, created_at FROM runs
                     WHERE goal_hash=?1 AND id<>?2
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?3",
                )?;
                let rows = stmt
                    .query_map(params![hash, exclude, limit as i64], |r| {
                        Ok(PriorGoal {
                            id: r.get(0)?,
                            verdict: r.get(1)?,
                            phase: r.get(2)?,
                            created_at: r.get(3)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn set_phase(&self, run: &str, phase: &str) -> Result<()> {
        let run = run.to_string();
        let phase = phase.to_string();
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE runs SET phase=?2, updated_at=?3 WHERE id=?1",
                    params![run, phase, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn set_outcome(
        &self,
        run: &str,
        verdict: Option<&str>,
        rounds: u32,
        consults: u32,
        error: Option<&str>,
    ) -> Result<()> {
        let run = run.to_string();
        let verdict = verdict.map(str::to_string);
        let error = error.map(str::to_string);
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE runs SET verdict=?2, rounds=?3, consults=?4, error=?5, updated_at=?6 WHERE id=?1",
                    params![run, verdict, rounds, consults, error, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn set_consults(&self, run: &str, consults: u32) -> Result<()> {
        let run = run.to_string();
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE runs SET consults=?2, updated_at=?3 WHERE id=?1",
                    params![run, consults, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn set_round(&self, run: &str, round: u32) -> Result<()> {
        let run = run.to_string();
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE runs SET round=?2, updated_at=?3 WHERE id=?1",
                    params![run, round, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn set_synthesis(&self, run: &str, synthesis: &str) -> Result<()> {
        let run = run.to_string();
        let synthesis = synthesis.to_string();
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE runs SET synthesis=?2, updated_at=?3 WHERE id=?1",
                    params![run, synthesis, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn save_tasks(&self, run: &str, round: u32, tasks: &[Task]) -> Result<()> {
        let run = run.to_string();
        let tasks = tasks.to_vec();
        self.conn
            .call(move |c| {
                let tx = c.transaction()?;
                tx.execute(
                    "DELETE FROM tasks WHERE run_id=?1 AND round=?2",
                    params![run, round],
                )?;
                for task in &tasks {
                    tx.execute(
                        "INSERT INTO tasks (run_id, round, id, role, brief, depends_on, kind, reply_to, status)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending')",
                        params![
                            run,
                            round,
                            task.id,
                            task.role,
                            task.brief,
                            serde_json::to_string(&task.depends_on).unwrap_or_else(|_| "[]".into()),
                            task.kind,
                            task.reply_to
                        ],
                    )?;
                }
                tx.commit()?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_task(&self, run: &str, round: u32, task: &Task) -> Result<()> {
        let run = run.to_string();
        let task = task.clone();
        self.conn
            .call(move |c| {
                c.execute(
                    "INSERT OR REPLACE INTO tasks (run_id, round, id, role, brief, depends_on, kind, reply_to, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending')",
                    params![
                        run,
                        round,
                        task.id,
                        task.role,
                        task.brief,
                        serde_json::to_string(&task.depends_on).unwrap_or_else(|_| "[]".into()),
                        task.kind,
                        task.reply_to
                    ],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn set_task_status(
        &self,
        run: &str,
        round: u32,
        id: &str,
        status: &str,
        session: Option<&str>,
    ) -> Result<()> {
        let run = run.to_string();
        let id = id.to_string();
        let status = status.to_string();
        let session = session.map(str::to_string);
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE tasks SET status=?4, session_id=COALESCE(?5, session_id)
                     WHERE run_id=?1 AND round=?2 AND id=?3",
                    params![run, round, id, status, session],
                )?;
                // Heartbeat: a live run keeps `updated_at` fresh, so the stale
                // sweep can tell a working engine from a dead one.
                c.execute(
                    "UPDATE runs SET updated_at=?2 WHERE id=?1",
                    params![run, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn save_result(&self, run: &str, result: &TaskResult) -> Result<()> {
        let run = run.to_string();
        let r = result.clone();
        self.conn
            .call(move |c| {
                c.execute(
                    "INSERT INTO results (run_id, round, task_id, attempt, role, ok, output, session_id, cost, tokens, created_at)
                     VALUES (?1, ?2, ?3,
                       (SELECT COALESCE(MAX(attempt)+1, 0) FROM results WHERE run_id=?1 AND round=?2 AND task_id=?3),
                       ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        run,
                        r.round,
                        r.task_id,
                        r.role,
                        r.ok as i64,
                        r.output,
                        r.session_id,
                        r.cost,
                        r.tokens,
                        now_ms()
                    ],
                )?;
                // Heartbeat, see `set_task_status`.
                c.execute(
                    "UPDATE runs SET updated_at=?2 WHERE id=?1",
                    params![run, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn load_run(&self, run: &str) -> Result<Option<RunRecord>> {
        let run_key = run.to_string();
        let row = self
            .conn
            .call(move |c| {
                let row = c
                    .query_row(
                        "SELECT goal, acceptance, phase, verdict, rounds, round, consults, synthesis, error
                         FROM runs WHERE id=?1",
                        params![run_key],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, u32>(4)?,
                                r.get::<_, u32>(5)?,
                                r.get::<_, u32>(6)?,
                                r.get::<_, String>(7)?,
                                r.get::<_, Option<String>>(8)?,
                            ))
                        },
                    )
                    .optional()?;
                Ok::<_, rusqlite::Error>(row)
            })
            .await?;
        let Some((goal, acceptance, phase, verdict, rounds, round, consults, synthesis, error)) =
            row
        else {
            return Ok(None);
        };
        let acceptance = serde_json::from_str(&acceptance)
            .with_context(|| format!("decode acceptance criteria for run {run}"))?;
        let mut state = RunState::new(run, goal, acceptance);
        state.verdict = verdict;
        state.rounds = rounds;
        state.round = round;
        state.consults = consults;
        state.synthesis = synthesis;
        state.tasks = self.load_tasks(run, round).await?;
        state.results = self.load_results(run, round).await?;
        Ok(Some(RunRecord {
            state,
            phase,
            error,
        }))
    }

    pub async fn load_tasks(&self, run: &str, round: u32) -> Result<Vec<Task>> {
        let run = run.to_string();
        let run_context = run.clone();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, role, brief, depends_on, kind, reply_to, status, session_id
                     FROM tasks WHERE run_id=?1 AND round=?2 ORDER BY rowid",
                )?;
                let rows = stmt
                    .query_map(params![run, round], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, Option<String>>(7)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        let mut tasks = Vec::with_capacity(rows.len());
        for (id, role, brief, depends, kind, reply_to, _status, _session) in rows {
            let depends_on = serde_json::from_str(&depends).with_context(|| {
                format!("decode dependencies for task {id} in run {run_context} round {round}")
            })?;
            tasks.push(Task {
                id,
                role,
                brief,
                depends_on,
                kind,
                reply_to,
            });
        }
        Ok(tasks)
    }

    pub async fn task_rows(
        &self,
        run: &str,
        round: u32,
    ) -> Result<Vec<(String, String, Option<String>)>> {
        let run = run.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, status, session_id FROM tasks WHERE run_id=?1 AND round=?2 ORDER BY rowid",
                )?;
                let rows = stmt
                    .query_map(params![run, round], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn load_results(&self, run: &str, round: u32) -> Result<Vec<TaskResult>> {
        let run = run.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT task_id, role, ok, output, session_id, cost, tokens
                     FROM results WHERE run_id=?1 AND round=?2 ORDER BY rowid",
                )?;
                let rows = stmt
                    .query_map(params![run, round], |r| {
                        Ok(TaskResult {
                            task_id: r.get(0)?,
                            role: r.get(1)?,
                            ok: r.get::<_, i64>(2)? != 0,
                            output: r.get(3)?,
                            round,
                            session_id: r.get(4)?,
                            cost: r.get(5)?,
                            tokens: r.get(6)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    /// Successful results of one round, oldest first: the work a retry must not
    /// repeat. Later attempts of the same task win, so a task that was re-run
    /// after an answered question is carried in its final form.
    pub async fn ok_results(&self, run: &str, round: u32) -> Result<Vec<TaskResult>> {
        let mut latest: Vec<TaskResult> = Vec::new();
        for result in self.load_results(run, round).await? {
            if !result.ok {
                continue;
            }
            match latest
                .iter_mut()
                .find(|existing| existing.task_id == result.task_id)
            {
                Some(existing) => *existing = result,
                None => latest.push(result),
            }
        }
        Ok(latest)
    }

    pub async fn list_runs(&self, limit: usize) -> Result<Vec<RunMeta>> {
        self.list_runs_in_phase(limit, None).await
    }

    /// Only the runs a sweep marked `abandoned` (their process died).
    pub async fn abandoned_runs(&self, limit: usize) -> Result<Vec<RunMeta>> {
        self.list_runs_in_phase(limit, Some("abandoned")).await
    }

    async fn list_runs_in_phase(
        &self,
        limit: usize,
        phase: Option<&'static str>,
    ) -> Result<Vec<RunMeta>> {
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT runs.id, phase, verdict, rounds, error, updated_at,
                            COALESCE(SUM(results.tokens), 0),
                            COALESCE(SUM(results.cost), 0)
                     FROM runs LEFT JOIN results ON results.run_id = runs.id
                     WHERE (?2 IS NULL OR runs.phase = ?2)
                     GROUP BY runs.id
                     ORDER BY updated_at DESC LIMIT ?1",
                )?;
                let rows = stmt
                    .query_map(params![limit as i64, phase], |r| {
                        Ok(RunMeta {
                            id: r.get(0)?,
                            phase: r.get(1)?,
                            verdict: r.get(2)?,
                            rounds: r.get(3)?,
                            error: r.get(4)?,
                            updated_at: r.get(5)?,
                            output_tokens: r.get(6)?,
                            reported_cost: r.get(7)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn usage(&self, run: &str) -> Result<Usage> {
        let run = run.to_string();
        let usage = self
            .conn
            .call(move |c| {
                c.query_row(
                    "SELECT COALESCE(SUM(tokens), 0), COALESCE(SUM(cost), 0)
                     FROM results WHERE run_id=?1",
                    params![run],
                    |row| {
                        Ok(Usage {
                            output_tokens: row.get(0)?,
                            reported_cost: row.get(1)?,
                        })
                    },
                )
            })
            .await?;
        Ok(usage)
    }

    /// Every run's spend, newest first, for `rorch status --usage`. The token
    /// and cost totals come from `usage`, so this view cannot drift from what
    /// `run --json` reports for a single run.
    pub async fn usage_rows(&self, limit: usize) -> Result<Vec<RunUsage>> {
        let mut rows = Vec::new();
        for meta in self.list_runs(limit).await? {
            let usage = self.usage(&meta.id).await?;
            let (tasks, results) = self.task_counts(&meta.id).await?;
            rows.push(RunUsage {
                id: meta.id,
                phase: meta.phase,
                verdict: meta.verdict,
                output_tokens: usage.output_tokens,
                reported_cost: usage.reported_cost,
                tasks,
                results,
            });
        }
        Ok(rows)
    }

    /// Planned task rows and recorded result rows of one run, both across rounds.
    async fn task_counts(&self, run: &str) -> Result<(i64, i64)> {
        let run = run.to_string();
        let counts = self
            .conn
            .call(move |c| {
                c.query_row(
                    "SELECT (SELECT COUNT(*) FROM tasks WHERE run_id=?1),
                            (SELECT COUNT(*) FROM results WHERE run_id=?1)",
                    params![run],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await?;
        Ok(counts)
    }

    pub async fn add_event(
        &self,
        run: &str,
        phase: &str,
        level: &str,
        task_id: Option<&str>,
        message: &str,
        data: Option<&str>,
    ) -> Result<()> {
        let run = run.to_string();
        let phase = phase.to_string();
        let level = level.to_string();
        let task_id = task_id.map(str::to_string);
        let message = message.to_string();
        let data = data.map(str::to_string);
        self.conn
            .call(move |c| {
                c.execute(
                    "INSERT INTO events (run_id, ts, phase, level, task_id, message, data)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![run, now_ms(), phase, level, task_id, message, data],
                )?;
                // Heartbeat, see `set_task_status`.
                c.execute(
                    "UPDATE runs SET updated_at=?2 WHERE id=?1",
                    params![run, now_ms()],
                )?;
                Ok::<(), rusqlite::Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn events(&self, run: &str, limit: usize) -> Result<Vec<String>> {
        let run = run.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT ts, phase, level, task_id, message FROM events
                     WHERE run_id=?1 ORDER BY id LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![run, limit as i64], |r| {
                        let ts: i64 = r.get(0)?;
                        let phase: String = r.get(1)?;
                        let level: String = r.get(2)?;
                        let task: Option<String> = r.get(3)?;
                        let message: String = r.get(4)?;
                        Ok(format!(
                            "{ts} {level:<5} {phase:<9} {}{}",
                            task.map(|t| format!("[{t}] ")).unwrap_or_default(),
                            message
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    /// Full event timeline of a run, oldest first (append order, not timestamp order).
    pub async fn trace_events(&self, run: &str) -> Result<Vec<EventRow>> {
        let run = run.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, ts, phase, level, task_id, message FROM events
                     WHERE run_id=?1 ORDER BY id",
                )?;
                let rows = stmt
                    .query_map(params![run], |r| {
                        Ok(EventRow {
                            id: r.get(0)?,
                            ts: r.get(1)?,
                            phase: r.get(2)?,
                            level: r.get(3)?,
                            task_id: r.get(4)?,
                            message: r.get(5)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    /// Return one append-ordered event page and a cursor when more events remain.
    pub async fn trace_page(
        &self,
        run: &str,
        limit: usize,
        after: Option<i64>,
    ) -> Result<TracePage> {
        let run = run.to_string();
        let after = after.unwrap_or(0);
        let limit = i64::try_from(limit).context("trace limit is too large")?;
        if limit == 0 {
            anyhow::bail!("trace limit must be greater than zero");
        }
        let query_limit = limit.checked_add(1).context("trace limit is too large")?;
        let page = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, ts, phase, level, task_id, message FROM events
                     WHERE run_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
                )?;
                let mut events = stmt
                    .query_map(params![run, after, query_limit], |r| {
                        Ok(EventRow {
                            id: r.get(0)?,
                            ts: r.get(1)?,
                            phase: r.get(2)?,
                            level: r.get(3)?,
                            task_id: r.get(4)?,
                            message: r.get(5)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let has_more = events.len() as i64 > limit;
                if has_more {
                    events.pop();
                }
                let next_cursor = if has_more {
                    events.last().map(|event| event.id)
                } else {
                    None
                };
                let (start_ts, duration_ms): (i64, i64) = c.query_row(
                    "SELECT
                        COALESCE((SELECT ts FROM events WHERE run_id=?1 ORDER BY id ASC LIMIT 1), 0),
                        COALESCE(
                            (SELECT ts FROM events WHERE run_id=?1 ORDER BY id DESC LIMIT 1) -
                            (SELECT ts FROM events WHERE run_id=?1 ORDER BY id ASC LIMIT 1),
                            0
                        )",
                    params![run],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                Ok::<_, rusqlite::Error>(TracePage {
                    events,
                    next_cursor,
                    duration_ms,
                    start_ts,
                })
            })
            .await?;
        Ok(page)
    }

    /// Every task of a run with its latest status, oldest round first.
    pub async fn task_state(&self, run: &str) -> Result<Vec<TaskState>> {
        let run = run.to_string();
        let rows = self
            .conn
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT id, role, status, session_id FROM tasks
                     WHERE run_id=?1 ORDER BY round, rowid",
                )?;
                let rows = stmt
                    .query_map(params![run], |r| {
                        Ok(TaskState {
                            id: r.get(0)?,
                            role: r.get(1)?,
                            status: r.get(2)?,
                            session_id: r.get(3)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, rusqlite::Error>(rows)
            })
            .await?;
        Ok(rows)
    }

    /// Close out runs whose process died. A run is swept when it still sits in
    /// an in-progress phase (`new`, `plan`, `dispatch`, `synth`, `verify`) and
    /// nothing has touched it for `grace_ms` — the ledger's heartbeat is
    /// `runs.updated_at`, which every phase change, task status, result and event
    /// refreshes, so a live engine can never be swept out from under itself.
    ///
    /// Nothing is deleted: the phase becomes `abandoned` and the reason is stored
    /// in `error`, so `resume` still finds the tasks and results exactly as the
    /// dead process left them. Returns the ids that were flipped.
    pub async fn sweep_stale(&self, grace_ms: i64) -> Result<Vec<String>> {
        let cutoff = now_ms().saturating_sub(grace_ms.max(0));
        let abandoned = self
            .conn
            .call(move |c| {
                let ids: Vec<String> = {
                    let mut stmt = c.prepare(
                        "SELECT id FROM runs
                         WHERE phase IN ('new', 'plan', 'dispatch', 'synth', 'verify')
                           AND updated_at <= ?1
                         ORDER BY updated_at",
                    )?;
                    stmt.query_map(params![cutoff], |r| r.get(0))?
                        .collect::<rusqlite::Result<Vec<String>>>()?
                };
                if ids.is_empty() {
                    return Ok::<_, rusqlite::Error>(ids);
                }
                let now = now_ms();
                let tx = c.transaction()?;
                for id in &ids {
                    tx.execute(
                        "UPDATE runs SET phase='abandoned', error='process died', updated_at=?2
                         WHERE id=?1",
                        params![id, now],
                    )?;
                }
                tx.commit()?;
                Ok::<_, rusqlite::Error>(ids)
            })
            .await?;
        for id in &abandoned {
            self.add_event(
                id,
                "abandoned",
                "warn",
                None,
                "abandoned: process died",
                None,
            )
            .await?;
        }
        Ok(abandoned)
    }

    pub async fn prune(&self, keep_days: u64) -> Result<usize> {
        // Never let a zero (or absurd) retention wipe the ledger.
        let keep_days = keep_days.clamp(1, 3_650);
        let keep_ms = (keep_days as i64).saturating_mul(86_400_000);
        let cutoff = now_ms().saturating_sub(keep_ms);
        let deleted = self
            .conn
            .call(move |c| {
                let ids: Vec<String> = {
                    let mut stmt = c.prepare("SELECT id FROM runs WHERE updated_at <= ?1")?;
                    stmt.query_map(params![cutoff], |r| r.get(0))?
                        .collect::<rusqlite::Result<Vec<String>>>()?
                };
                let tx = c.transaction()?;
                for id in &ids {
                    tx.execute("DELETE FROM tasks WHERE run_id=?1", params![id])?;
                    tx.execute("DELETE FROM results WHERE run_id=?1", params![id])?;
                    tx.execute("DELETE FROM events WHERE run_id=?1", params![id])?;
                    tx.execute("DELETE FROM runs WHERE id=?1", params![id])?;
                }
                tx.commit()?;
                Ok::<_, rusqlite::Error>(ids.len())
            })
            .await?;
        Ok(deleted)
    }
}
