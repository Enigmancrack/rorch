//! Executors: how one task is actually carried out.
//!
//! `session` (default) creates a real child session through the server API, so it is
//! visible in the TUI panel; `subagent` also creates a child session first and runs the
//! CLI in it, so workers stay visible instead of disappearing from the session list;
//! `tools` is a small read-only ReAct loop; `llm` is one text call.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::api::Api;
use crate::brain::Brain;
use crate::bus::Bus;
use crate::config::Config;
use crate::model::{RunState, Task, TaskResult};
use crate::store::Store;
use crate::tools;
use owo_colors::OwoColorize;

const ROLE_BRIEFS: [(&str, &str); 6] = [
    (
        "planner",
        "You decompose work into concrete, ordered steps. Output only what the step needs.",
    ),
    (
        "researcher",
        "You gather and condense facts. Mark uncertainty instead of guessing.",
    ),
    (
        "coder",
        "You write minimal, runnable code or patches. No placeholders, no TODOs.",
    ),
    (
        "reviewer",
        "You find defects, risks and regressions. Rank by severity, no style noise.",
    ),
    (
        "tester",
        "You define and run checks that can fail. Report exact commands and outcomes.",
    ),
    (
        "writer",
        "You produce the final prose/artifact, self-contained and precise.",
    ),
];

#[async_trait]
pub trait Worker: Send + Sync {
    async fn run(&self, task: &Task, state: &RunState) -> TaskResult;
}

pub type LiveSessions = Arc<Mutex<HashSet<String>>>;

pub struct RealWorker {
    cfg: Config,
    api: Arc<Api>,
    brain: Arc<dyn Brain>,
    bus: Arc<Bus>,
    store: Store,
    live: LiveSessions,
    stream: bool,
}

impl RealWorker {
    pub fn new(
        cfg: Config,
        api: Arc<Api>,
        brain: Arc<dyn Brain>,
        bus: Arc<Bus>,
        store: Store,
        live: LiveSessions,
        stream: bool,
    ) -> Self {
        Self {
            cfg,
            api,
            brain,
            bus,
            store,
            live,
            stream,
        }
    }

    fn error(&self, task: &Task, state: &RunState, message: impl Into<String>) -> TaskResult {
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: message.into(),
            ok: false,
            round: state.round,
            ..Default::default()
        }
    }

    fn session_error(
        &self,
        task: &Task,
        state: &RunState,
        session: &str,
        message: impl Into<String>,
    ) -> TaskResult {
        let mut result = self.error(task, state, message);
        result.session_id = Some(session.to_string());
        result
    }

    async fn interrupt_failed_session(&self, session: &str) -> std::result::Result<(), String> {
        match self.api.interrupt(session).await {
            Ok(()) => {
                self.live.lock().await.remove(session);
                Ok(())
            }
            Err(err) => Err(format!("could not interrupt session {session}: {err}")),
        }
    }

    async fn checkpoint_session(
        &self,
        task: &Task,
        state: &RunState,
        session: &str,
    ) -> std::result::Result<(), String> {
        if let Err(err) = self
            .store
            .set_task_status(
                &state.run_id,
                state.round,
                &task.id,
                "running",
                Some(session),
            )
            .await
        {
            let interruption = self.interrupt_failed_session(session).await;
            return Err(match interruption {
                Ok(()) => format!(
                    "could not persist session {session} for task {}: {err}; session interrupted",
                    task.id
                ),
                Err(interrupt_err) => format!(
                    "could not persist session {session} for task {}: {err}; {interrupt_err}",
                    task.id
                ),
            });
        }
        Ok(())
    }

    async fn brief(&self, task: &Task, state: &RunState) -> String {
        let done: std::collections::HashMap<&str, &TaskResult> = state
            .results
            .iter()
            .map(|r| (r.task_id.as_str(), r))
            .collect();
        let upstream: Vec<String> = task
            .depends_on
            .iter()
            .filter_map(|dep| {
                done.get(dep.as_str()).map(|result| {
                    let head: String = result.output.chars().take(1200).collect();
                    format!("[{dep}] {head}")
                })
            })
            .collect();
        let upstream = if upstream.is_empty() {
            "(none)".to_string()
        } else {
            upstream.join("\n")
        };
        let inbox = self
            .bus
            .consume(&task.id)
            .await
            .map(|messages| {
                if messages.is_empty() {
                    "(empty)".to_string()
                } else {
                    messages
                        .iter()
                        .map(|m| format!("- {}", m.line()))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            })
            .unwrap_or_else(|_| "(unavailable)".to_string());
        let role_brief = ROLE_BRIEFS
            .iter()
            .find(|(role, _)| *role == task.role)
            .map(|(_, brief)| *brief)
            .unwrap_or(ROLE_BRIEFS[0].1);
        let run_id = &state.run_id;
        format!(
            "You are one worker in an orchestrated run. Role: {}.\n{}\n\n\
             GOAL: {}\n\nYOUR TASK ({}): {}\n\nKnown upstream results:\n{}\n\n\
             Messages for you (from other agents):\n{}\n\n\
             CONTRACT:\n\
             - Your final message is the deliverable; nobody sees your reasoning.\n\
             - Use absolute paths. Long output goes to a file — return the path plus a short summary.\n\
             - Back every finding with path:line or the command and its output; anything you did not \
             see pass is UNVERIFIED.\n\
             - Stay inside the task. Do not touch files the task does not name.\n\
             - Memory: `memory_context` when the task touches past work; store a durable outcome \
             with `remember(type=\"run\", run=\"{run_id}\", ...)` only when the task asks for it.\n\
             - Ambiguity you cannot resolve: report it and stop. Do not guess.\n\n\
             COMMUNICATION: you never contact another agent directly. If you need something only \
             another role can answer, ask through the orchestrator and you will be re-run once with \
             the reply in your inbox:\n  \
             orch bus ask --run {run_id} --from {} --to <planner|researcher|coder|reviewer|tester|writer> \"<question>\"\n\n\
             Return the work product only. No preamble, no restating the task.",
            task.role, role_brief, state.goal, task.id, task.brief, upstream, inbox, task.id,
        )
    }

    async fn run_session(&self, task: &Task, state: &RunState) -> TaskResult {
        let parent = self.cfg.parent_session();
        if parent.is_empty() {
            return self.run_subagent(task, state).await;
        }
        let agent = self.cfg.agent_for(&task.role);
        let title = self
            .cfg
            .title_for(&agent, &task.role, &task.id, &task.brief, &state.run_id);
        let prompt = self.brief(task, state).await;
        let started = now_ms();
        let session = match self.api.create_session(&parent, &title, &agent, None).await {
            Ok(session) => session,
            Err(err) => {
                return self.error(task, state, format!("session create failed: {err}"));
            }
        };
        if self.stream {
            println!(
                "  ▶ {} {} · {} · {}",
                task.id.bold(),
                task.role,
                session.bold(),
                title
            );
        }
        self.live.lock().await.insert(session.clone());
        self.link_parent(&parent, &session, &title, &agent).await;
        if let Err(err) = self.checkpoint_session(task, state, &session).await {
            return self.session_error(task, state, &session, err);
        }
        if let Err(err) = self.api.prompt(&session, &prompt).await {
            let interruption = self.interrupt_failed_session(&session).await;
            let message = match interruption {
                Ok(()) => format!("session prompt failed ({session}): {err}; session interrupted"),
                Err(interrupt_err) => {
                    format!("session prompt failed ({session}): {err}; {interrupt_err}")
                }
            };
            return self.session_error(task, state, &session, message);
        }
        let timeout = Duration::from_secs(self.cfg.task_timeout);
        let info = match self.api.wait_idle(&session, started, timeout).await {
            Ok(info) => info,
            Err(err) => {
                let interruption = self.interrupt_failed_session(&session).await;
                let _ = self.api.export(&session).await;
                let message = match interruption {
                    Ok(()) => format!(
                        "session timeout after {}s (agent {agent}, {session}): {err}; session interrupted",
                        self.cfg.task_timeout
                    ),
                    Err(interrupt_err) => format!(
                        "session timeout after {}s (agent {agent}, {session}): {err}; {interrupt_err}",
                        self.cfg.task_timeout
                    ),
                };
                return self.session_error(task, state, &session, message);
            }
        };
        let (text, tokens, cost) = match self.api.export_text(&session).await {
            Ok(export) => export,
            Err(err) => {
                self.live.lock().await.remove(&session);
                return self.session_error(
                    task,
                    state,
                    &session,
                    format!("session export failed ({session}): {err}"),
                );
            }
        };
        self.live.lock().await.remove(&session);
        if !self.cfg.keep_children {
            let _ = self.api.delete_session(&session).await;
        }
        let outcome = info.outcome.unwrap_or_else(|| "unknown".into());
        let ok = outcome == "succeeded" && !text.trim().is_empty();
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: format!(
                "[session {session} · agent {agent} · outcome {outcome} · out_tokens {tokens} · cost {cost}]\n{}",
                if text.trim().is_empty() {
                    "(no text output)"
                } else {
                    &text
                }
            ),
            ok,
            round: state.round,
            session_id: Some(session),
            cost,
            tokens,
        }
    }

    /// Record the worker in the parent session so the TUI can show it as a subagent card.
    /// Best effort: a server without the synthetic endpoint (older build) must never fail a
    /// worker, so any error is a warning and the run continues exactly as before.
    async fn link_parent(&self, parent: &str, child: &str, title: &str, agent: &str) {
        if !self.cfg.link_parent || parent.is_empty() {
            return;
        }
        if let Err(err) = self.api.link_subagent(parent, child, title, agent).await {
            tracing::warn!(
                %err,
                %child,
                "parent session cannot record the subagent card; worker keeps running unlinked"
            );
        }
    }

    async fn release_session(&self, session: &Option<String>, delete: bool) {
        if let Some(id) = session {
            self.live.lock().await.remove(id);
            if delete {
                let _ = self.api.delete_session(id).await;
            }
        }
    }

    async fn run_subagent(&self, task: &Task, state: &RunState) -> TaskResult {
        let agent = self.cfg.agent_for(&task.role);
        let title = self
            .cfg
            .title_for(&agent, &task.role, &task.id, &task.brief, &state.run_id);
        let parent = self.cfg.parent_session();
        let brief = self.brief(task, state).await;

        // Create the session up front so the worker is a child of the current
        // session in the TUI instead of an invisible headless run.
        let session = if parent.is_empty() {
            None
        } else {
            match self.api.create_session(&parent, &title, &agent, None).await {
                Ok(id) => {
                    self.live.lock().await.insert(id.clone());
                    self.link_parent(&parent, &id, &title, &agent).await;
                    Some(id)
                }
                Err(err) => {
                    return self.error(task, state, format!("child session create failed: {err}"));
                }
            }
        };

        if let Some(session_id) = &session
            && let Err(err) = self.checkpoint_session(task, state, session_id).await
        {
            return self.session_error(task, state, session_id, err);
        }

        if session.is_none() {
            tracing::warn!(
                "no parent session (OPENCODE_SESSION_ID unset): worker {agent} runs as a \
                 top-level session, not a child"
            );
        }

        let mut cmd = tokio::process::Command::new(&self.cfg.opencode_bin);
        cmd.args(subagent_args(
            &self.cfg,
            &agent,
            &title,
            session.as_deref(),
            &brief,
        ));
        cmd.current_dir(&self.cfg.workdir)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.release_session(&session, true).await;
                return self.error(
                    task,
                    state,
                    format!("subagent spawn failed ({}): {err}", self.cfg.opencode_bin),
                );
            }
        };
        let mut guard = GroupGuard::new(child.id());
        let timeout = Duration::from_secs(self.cfg.task_timeout);
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        // Read the pipes as they fill and cap what we keep, so a chatty child
        // cannot grow the process until the OOM killer takes the run with it.
        let drained = tokio::time::timeout(timeout, async move {
            let (stdout, stderr) = tokio::join!(
                read_capped(stdout_pipe, MAX_CHILD_OUTPUT),
                read_capped(stderr_pipe, MAX_CHILD_OUTPUT)
            );
            (child.wait().await, stdout, stderr)
        })
        .await;
        let (status, stdout, stderr) = match drained {
            Ok((Ok(status), stdout, stderr)) => {
                guard.disarm();
                (status, stdout, stderr)
            }
            Ok((Err(err), _, _)) => {
                guard.kill();
                self.release_session(&session, !self.cfg.keep_children)
                    .await;
                return self.error(
                    task,
                    state,
                    format!("subagent failed (agent {agent}): {err}"),
                );
            }
            Err(_) => {
                guard.kill();
                self.release_session(&session, !self.cfg.keep_children)
                    .await;
                return self.error(
                    task,
                    state,
                    format!(
                        "subagent timeout after {}s (agent {agent})",
                        self.cfg.task_timeout
                    ),
                );
            }
        };
        self.release_session(&session, !self.cfg.keep_children)
            .await;
        let (mut text, cost, tokens) = parse_jsonl(&stdout);
        if text.trim().is_empty() {
            text = if stderr.trim().is_empty() {
                stdout.chars().take(4000).collect()
            } else {
                stderr.chars().take(4000).collect()
            };
        }
        let ok = status.success() && !text.trim().is_empty();
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: format!("[agent {agent} · cost {cost} · out_tokens {tokens}]\n{text}"),
            ok,
            round: state.round,
            cost,
            tokens,
            session_id: session,
        }
    }

    async fn run_llm(&self, task: &Task, state: &RunState) -> TaskResult {
        let brief = self.brief(task, state).await;
        match self.brain.ask(&brief).await {
            Ok(text) => TaskResult {
                task_id: task.id.clone(),
                role: task.role.clone(),
                output: text,
                ok: true,
                round: state.round,
                ..Default::default()
            },
            Err(err) => self.error(task, state, format!("llm error: {err}")),
        }
    }

    async fn run_tools(&self, task: &Task, state: &RunState) -> TaskResult {
        let brief = self.brief(task, state).await;
        let specs = tools::tool_specs();
        let mut messages = vec![
            json!({"role":"system","content":"Use the read-only tools to inspect the workspace before answering."}),
            json!({"role":"user","content":brief}),
        ];
        let roots = self.cfg.allowed_roots.clone();
        let mut last_text = String::new();
        for _ in 0..self.cfg.max_steps.max(1) {
            let reply = match self.brain.chat(&messages, Some(&specs)).await {
                Ok(reply) => reply,
                Err(err) => return self.error(task, state, format!("tools error: {err}")),
            };
            last_text = reply.text.clone();
            if reply.tool_calls.is_empty() {
                return TaskResult {
                    task_id: task.id.clone(),
                    role: task.role.clone(),
                    output: reply.text,
                    ok: true,
                    round: state.round,
                    ..Default::default()
                };
            }
            let calls: Vec<Value> = reply
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": call.args.to_string()}
                    })
                })
                .collect();
            messages.push(json!({
                "role": "assistant",
                "content": reply.text,
                "tool_calls": calls
            }));
            for call in &reply.tool_calls {
                let output = match tools::call_tool(&call.name, &call.args, &roots).await {
                    Ok(output) => output,
                    Err(err) => format!("TOOL ERROR: {err}"),
                };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": output.chars().take(8000).collect::<String>()
                }));
            }
        }
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: last_text,
            ok: false,
            round: state.round,
            ..Default::default()
        }
    }
}

#[async_trait]
impl Worker for RealWorker {
    async fn run(&self, task: &Task, state: &RunState) -> TaskResult {
        match self.cfg.executor.as_str() {
            "session" => self.run_session(task, state).await,
            "subagent" => self.run_subagent(task, state).await,
            "llm" => self.run_llm(task, state).await,
            "tools" => self.run_tools(task, state).await,
            other => self.error(task, state, format!("unknown executor: {other}")),
        }
    }
}

fn subagent_args(
    cfg: &Config,
    agent: &str,
    title: &str,
    session: Option<&str>,
    brief: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "--format".into(), "json".into()];
    match session {
        Some(id) => {
            args.push("--session".into());
            args.push(id.into());
        }
        None => {
            args.push("--title".into());
            args.push(title.into());
        }
    }
    args.push("--agent".into());
    args.push(agent.into());
    if cfg.auto_approve {
        args.push("--auto".into());
    }
    if !cfg.subagent_model.is_empty() {
        args.push("--model".into());
        args.push(cfg.subagent_model.clone());
    }
    args.push(brief.into());
    args
}

fn parse_jsonl(stdout: &str) -> (String, f64, i64) {
    let mut texts: Vec<String> = Vec::new();
    let mut cost = 0.0f64;
    let mut tokens = 0i64;
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let part = event.get("part").cloned().unwrap_or(Value::Null);
        match event.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text.to_string());
                }
            }
            Some("step_finish") => {
                cost += part.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                tokens += part
                    .get("tokens")
                    .and_then(|t| t.get("output"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            }
            _ => {}
        }
    }
    (
        texts.join("\n\n").trim().to_string(),
        (cost * 10000.0).round() / 10000.0,
        tokens,
    )
}

/// Upper bound on how much of a child's stdout/stderr we keep in memory.
const MAX_CHILD_OUTPUT: usize = 8 * 1024 * 1024;

/// Kills the child's whole process group when dropped, so an aborted worker
/// (Ctrl-C, panic, engine hard timeout) cannot leave `opencode` or the MCP
/// servers it spawned behind. Disarm it once the child has exited, or a
/// recycled pid could make the signal land somewhere else.
struct GroupGuard(Option<u32>);

impl GroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self(pid)
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    fn kill(&self) {
        kill_group(self.0);
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Drain a pipe to EOF while keeping at most `cap` bytes.
async fn read_capped<R>(pipe: Option<R>, cap: usize) -> String
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match tokio::io::AsyncReadExt::read(&mut pipe, &mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                if room > 0 {
                    kept.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&kept).to_string()
}

fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: `pid` is the direct child we spawned with `process_group(0)`;
        // the negated pid addresses only that child's process group, and the
        // call has no memory-safety preconditions.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = pid;
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RunState;

    #[test]
    fn subagent_runs_in_the_child_session_and_is_never_archived() {
        let cfg = Config::default();
        let args = subagent_args(&cfg, "explore", "[rorch] t", Some("ses_child"), "do it");
        assert_eq!(args[0], "run");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--session" && w[1] == "ses_child")
        );
        assert!(!args.iter().any(|a| a == "--archived"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--agent" && w[1] == "explore")
        );
        assert_eq!(args.last().unwrap(), "do it");
    }

    #[test]
    fn subagent_without_parent_is_a_visible_top_level_session() {
        let cfg = Config::default();
        let args = subagent_args(&cfg, "explore", "my title", None, "x");
        assert!(!args.iter().any(|a| a == "--archived"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--title" && w[1] == "my title")
        );
    }

    #[tokio::test]
    async fn a_parent_without_the_synthetic_endpoint_never_fails_the_worker() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            api_url: server.uri(),
            api_password: "test".into(),
            link_parent: true,
            ..Config::default()
        };
        let worker = RealWorker::new(
            cfg,
            Arc::new(
                Api::new(&Config {
                    api_url: server.uri(),
                    api_password: "test".into(),
                    ..Config::default()
                })
                .unwrap(),
            ),
            Arc::new(crate::brain::DisabledBrain),
            Arc::new(
                Bus::open("run-link", &dir.path().join("bus.sqlite"))
                    .await
                    .unwrap(),
            ),
            Store::in_memory().await.unwrap(),
            Arc::new(Mutex::new(HashSet::new())),
            false,
        );
        // No mock mounted: the endpoint answers 404. The helper must swallow it.
        worker
            .link_parent("ses_parent", "ses_child", "title", "rorch")
            .await;
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path() == "/api/session/ses_parent/synthetic")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn link_parent_flag_off_posts_nothing() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            api_url: server.uri(),
            api_password: "test".into(),
            link_parent: false,
            ..Config::default()
        };
        let worker = RealWorker::new(
            cfg,
            Arc::new(
                Api::new(&Config {
                    api_url: server.uri(),
                    api_password: "test".into(),
                    ..Config::default()
                })
                .unwrap(),
            ),
            Arc::new(crate::brain::DisabledBrain),
            Arc::new(
                Bus::open("run-link-off", &dir.path().join("bus.sqlite"))
                    .await
                    .unwrap(),
            ),
            Store::in_memory().await.unwrap(),
            Arc::new(Mutex::new(HashSet::new())),
            false,
        );
        worker
            .link_parent("ses_parent", "ses_child", "title", "rorch")
            .await;
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn created_child_session_is_checkpointed_on_its_task() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            api_url: "http://127.0.0.1:1".into(),
            api_password: "test".into(),
            ..Config::default()
        };
        let store = Store::in_memory().await.unwrap();
        store
            .upsert_run("run-checkpoint", "goal", &[])
            .await
            .unwrap();
        let task = Task::work("t1", "coder", "work");
        store
            .save_tasks("run-checkpoint", 0, std::slice::from_ref(&task))
            .await
            .unwrap();
        let api = Arc::new(Api::new(&cfg).unwrap());
        let bus = Arc::new(
            Bus::open("run-checkpoint", &dir.path().join("bus.sqlite"))
                .await
                .unwrap(),
        );
        let live = Arc::new(Mutex::new(HashSet::new()));
        let worker = RealWorker::new(
            cfg,
            api,
            Arc::new(crate::brain::DisabledBrain),
            bus,
            store.clone(),
            live,
            false,
        );
        let state = RunState::new("run-checkpoint", "goal", Vec::new());

        worker
            .checkpoint_session(&task, &state, "ses_checkpointed")
            .await
            .unwrap();

        let rows = store.task_rows("run-checkpoint", 0).await.unwrap();
        assert!(rows.iter().any(|(id, status, session)| {
            id == "t1" && status == "running" && session.as_deref() == Some("ses_checkpointed")
        }));
    }
}
