//! The engine: plan -> waves of workers -> relay -> synthesize -> verify -> replan.
//!
//! Explicit async state machine. Every external call has a deadline, every
//! deadline interrupts the remote session, and progress is persisted in
//! normalized rows so a crash can be resumed without duplicating a writer.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use owo_colors::OwoColorize;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::api::Api;
use crate::brain::Brain;
use crate::bus::Bus;
use crate::config::Config;
use crate::executors::{LiveSessions, Worker};
use crate::model::{Plan, RunState, Task, TaskResult, Verdict, is_role};
use crate::store::Store;

const PLAN_PROMPT: &str = r#"You are the planning node of an orchestrator.

GOAL: {goal}

ACCEPTANCE CRITERIA:
{acceptance}

{feedback}Split the goal into at most {max_tasks} tasks. One worker executes one task with a
fresh context and sees only its brief, so every brief must be self-contained:

- the task goal in one sentence, outcome-shaped
- absolute paths to read and to write
- the exact command or check that proves this task is done
- constraints, and what the worker must not touch
- what comes back, and which file long output goes to

Rules:
- Use one task when the goal fits one worker. Fan out only for genuinely independent work.
- Partition by answer, not by activity: two tasks never write the same file.
- depends_on only for a real data dependency, where a later task reads an earlier result.
- No task that merely restates the goal, and no "review everything" catch-all.
- A fact another role owns goes into the brief; do not make a task guess it.

Roles: planner, researcher, coder, reviewer, tester, writer.

Return ONLY JSON:
{"tasks":[{"id":"t1","role":"researcher","brief":"...","depends_on":[]}]}
"#;

const REPAIR_PROMPT: &str = r#"Your previous reply was not valid JSON for the plan.

GOAL: {goal}
ACCEPTANCE CRITERIA:
{acceptance}

Resend ONLY the JSON object, no prose, no code fence, at most {max_tasks} tasks:
{"tasks":[{"id":"t1","role":"researcher","brief":"...","depends_on":[]}]}
"#;

const SYNTH_PROMPT: &str = r#"Merge the worker outputs below into one deliverable for this goal.

GOAL: {goal}
ACCEPTANCE CRITERIA:
{acceptance}

WORKER OUTPUTS:
{outputs}

Requirements: keep every exact path, command and number; add no claim that is not in the
outputs. You have no tools, so attribute evidence to the worker that produced it (`t1`), and
never write "verified" or "I ran" in your own voice. State conflicts explicitly instead of
averaging them. Anything a worker marked as a guess, or did not verify, stays marked
UNVERIFIED. Deduplicate, order by what the reader needs first. Markdown, no preamble.
"#;

const VERIFY_PROMPT: &str = r#"Check the deliverable against the acceptance criteria.

ACCEPTANCE CRITERIA:
{acceptance}

DELIVERABLE:
{synthesis}

Pass a criterion only when the deliverable shows it is met — a cited path, command output or
concrete result. A claim with no evidence behind it is unmet. Do not fail for style, wording or
extra material. Fail only for criteria that are genuinely unmet, and name the missing evidence.

Return ONLY JSON: {"verdict":"pass"|"fail","issues":["..."]}
"#;

enum Batch {
    Done(Vec<TaskResult>),
    Cancelled,
}

pub struct Engine {
    cfg: Config,
    store: Store,
    bus: Arc<Bus>,
    api: Arc<Api>,
    brain: Arc<dyn Brain>,
    worker: Arc<dyn Worker>,
    live: LiveSessions,
    cancel: CancellationToken,
    stream: bool,
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        store: Store,
        bus: Arc<Bus>,
        api: Arc<Api>,
        brain: Arc<dyn Brain>,
        worker: Arc<dyn Worker>,
        live: LiveSessions,
        stream: bool,
    ) -> Self {
        Self {
            cfg,
            store,
            bus,
            api,
            brain,
            worker,
            live,
            cancel: CancellationToken::new(),
            stream,
        }
    }

    pub fn cancel_handle(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub async fn run(
        &self,
        goal: &str,
        acceptance: &[String],
        thread_id: &str,
        resume: bool,
    ) -> Result<RunState> {
        let mut state = if resume {
            let record = self
                .store
                .load_run(thread_id)
                .await?
                .ok_or_else(|| anyhow!("run {thread_id} not found"))?;
            if matches!(record.phase.as_str(), "done" | "failed" | "cancelled") {
                return Ok(record.state);
            }
            let mut state = record.state;
            state.synthesis.clear();
            self.recover(&mut state).await?;
            state
        } else {
            let state = RunState::new(thread_id, goal, acceptance.to_vec());
            self.store.upsert_run(thread_id, goal, acceptance).await?;
            self.store.set_phase(thread_id, "plan").await?;
            self.event(thread_id, "plan", "info", None, "run created", None)
                .await;
            state
        };

        if state.goal.is_empty() {
            state.goal = goal.to_string();
        }
        if state.acceptance.is_empty() && !acceptance.is_empty() {
            state.acceptance = acceptance.to_vec();
        }

        let driven = self.drive(&mut state).await;
        match driven {
            Ok(()) => {
                self.finalize(&state, "done", None).await;
                Ok(state)
            }
            Err(_) if self.cancel.is_cancelled() => {
                self.interrupt_live().await;
                state.verdict = Some("cancelled".into());
                self.finalize(&state, "cancelled", Some("cancelled by user"))
                    .await;
                Ok(state)
            }
            Err(err) => {
                self.finalize(&state, "failed", Some(&err.to_string()))
                    .await;
                Err(err)
            }
        }
    }

    async fn drive(&self, state: &mut RunState) -> Result<()> {
        loop {
            self.check_cancel()?;

            if state.tasks.is_empty() {
                self.print_phase("plan");
                self.store.set_phase(&state.run_id, "plan").await?;
                let Some(planned) = self.with_heartbeat("plan (brain)", self.plan(state)).await
                else {
                    bail!("cancelled");
                };
                state.tasks = planned?;
                self.store
                    .save_tasks(&state.run_id, state.round, &state.tasks)
                    .await?;
                self.event(
                    &state.run_id,
                    "plan",
                    "info",
                    None,
                    &format!("{} tasks", state.tasks.len()),
                    None,
                )
                .await;
            }

            self.store.set_phase(&state.run_id, "dispatch").await?;
            loop {
                self.check_cancel()?;
                let batch = self.ready_batch(state).await?;
                if batch.is_empty() {
                    break;
                }
                self.print_phase("wave");
                for task in &batch {
                    self.store
                        .set_task_status(&state.run_id, state.round, &task.id, "running", None)
                        .await?;
                }
                let results = match self.run_batch(&batch, state).await {
                    Batch::Done(results) => results,
                    Batch::Cancelled => bail!("cancelled"),
                };
                for result in results {
                    let task = batch.iter().find(|t| t.id == result.task_id).cloned();
                    if let Err(err) = self.store.save_result(&state.run_id, &result).await {
                        // A persistence hiccup must not erase a finished run: the
                        // result stays in memory and in the event log.
                        eprintln!("[rorch] could not persist result {}: {err}", result.task_id);
                        self.event(
                            &state.run_id,
                            "dispatch",
                            "warn",
                            Some(&result.task_id),
                            "result not persisted",
                            Some(&err.to_string()),
                        )
                        .await;
                    }
                    self.store
                        .set_task_status(
                            &state.run_id,
                            state.round,
                            &result.task_id,
                            if result.ok { "done" } else { "failed" },
                            result.session_id.as_deref(),
                        )
                        .await?;
                    if let Some(task) = &task
                        && task.kind == "answer"
                    {
                        self.deliver_answer(task, &result).await?;
                    }
                    self.event(
                        &state.run_id,
                        "dispatch",
                        if result.ok { "info" } else { "warn" },
                        Some(&result.task_id),
                        if result.ok { "done" } else { "failed" },
                        None,
                    )
                    .await;
                    state.results.push(result);
                }
                self.relay(state).await?;
            }

            self.store.set_phase(&state.run_id, "synth").await?;
            self.print_phase("synthesis");
            let Some(synthesis) = self
                .with_heartbeat("synthesis (brain)", self.synthesize(state))
                .await
            else {
                bail!("cancelled");
            };
            state.synthesis = synthesis;
            self.store
                .set_synthesis(&state.run_id, &state.synthesis)
                .await?;
            self.event(
                &state.run_id,
                "synthesize",
                "info",
                None,
                "synthesis written",
                None,
            )
            .await;

            self.store.set_phase(&state.run_id, "verify").await?;
            self.print_phase("verify");
            let Some(verdict) = self
                .with_heartbeat("verify (brain)", self.verify(state))
                .await
            else {
                bail!("cancelled");
            };
            state.verdict = Some(verdict.verdict.clone());
            state.issues = verdict.issues.clone();
            state.rounds += 1;
            self.store
                .set_outcome(
                    &state.run_id,
                    Some(&verdict.verdict),
                    state.rounds,
                    state.consults,
                    None,
                )
                .await?;
            if self.stream {
                let label = if verdict.passed() {
                    "PASS".green().to_string()
                } else if verdict.unverified() {
                    "UNVERIFIED".yellow().to_string()
                } else {
                    "FAIL".red().to_string()
                };
                println!("  {label} · objections: {}", verdict.issues.len());
            }
            self.event(
                &state.run_id,
                "verify",
                if verdict.passed() { "info" } else { "warn" },
                None,
                &format!(
                    "verdict {} ({} issues)",
                    verdict.verdict,
                    verdict.issues.len()
                ),
                None,
            )
            .await;

            if verdict.passed() || verdict.unverified() || state.rounds >= self.cfg.max_rounds {
                break;
            }
            self.print_phase("retry (verify failed)");
            state.round += 1;
            self.store.set_round(&state.run_id, state.round).await?;
            state.tasks.clear();
            state.results.clear();
            state.synthesis.clear();
        }
        Ok(())
    }

    async fn plan(&self, state: &RunState) -> Result<Vec<Task>> {
        let acceptance = acceptance_text(&state.acceptance);
        let feedback = if state.issues.is_empty() {
            String::new()
        } else {
            format!(
                "PREVIOUS ATTEMPT FAILED VERIFICATION:\n{}\n\n",
                state
                    .issues
                    .iter()
                    .map(|issue| format!("- {issue}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        let prompt = PLAN_PROMPT
            .replace("{goal}", &state.goal)
            .replace("{acceptance}", &acceptance)
            .replace("{feedback}", &feedback)
            .replace("{max_tasks}", &self.cfg.max_tasks.to_string());
        let raw = match self.brain.ask(&prompt).await {
            Ok(raw) => raw,
            Err(err) => return Ok(self.degraded_plan(state, &err).await),
        };
        let mut plan = parse_plan(&raw);
        if plan.is_none() {
            eprintln!(
                "[rorch] plan JSON invalid, retrying: {:?}",
                raw.chars().take(200).collect::<String>()
            );
            let repair = REPAIR_PROMPT
                .replace("{goal}", &state.goal)
                .replace("{acceptance}", &acceptance)
                .replace("{max_tasks}", &self.cfg.max_tasks.to_string());
            match self.brain.ask(&repair).await {
                Ok(raw) => plan = parse_plan(&raw),
                Err(err) => return Ok(self.degraded_plan(state, &err).await),
            }
        }
        let mut tasks = match plan {
            Some(plan) => plan.tasks,
            None => {
                eprintln!("[rorch] plan JSON invalid twice, single-task fallback");
                vec![Task::work("t1", "researcher", state.goal.clone())]
            }
        };
        tasks.truncate(self.cfg.max_tasks);
        tasks = normalise_tasks(&mut tasks, &state.goal);
        Ok(tasks)
    }

    /// A brain outage must not abort the run: one coder task carries the goal and
    /// the acceptance criteria, and the log records that planning degraded.
    async fn degraded_plan(&self, state: &RunState, err: &anyhow::Error) -> Vec<Task> {
        eprintln!("[rorch] planning degraded: {err}");
        self.record_brain_failure(&state.run_id, "plan", err).await;
        self.event(
            &state.run_id,
            "plan",
            "warn",
            None,
            "planning degraded: brain unavailable, local plan (one coder task)",
            None,
        )
        .await;
        let brief = format!(
            "GOAL:\n{}\n\nACCEPTANCE CRITERIA:\n{}\n\nYou are the only worker. Carry out the goal \
             directly and report the evidence for every acceptance criterion. Do not assume another \
             agent will do part of it.",
            state.goal,
            acceptance_text(&state.acceptance)
        );
        vec![Task::work("t1", "coder", brief)]
    }

    /// Record one event per failed brain request, so `rorch logs` shows the model,
    /// the status and the elapsed time of every attempt.
    async fn record_brain_failure(&self, run: &str, phase: &str, err: &anyhow::Error) {
        for line in err.to_string().split(" | ") {
            let line = line.trim();
            if !line.is_empty() {
                self.event(run, phase, "warn", None, line, None).await;
            }
        }
    }

    async fn ready_batch(&self, state: &RunState) -> Result<Vec<Task>> {
        let round = state.round;
        let done: HashSet<String> = state
            .results_for_round(round)
            .iter()
            .map(|r| r.task_id.clone())
            .collect();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for result in state.results_for_round(round) {
            *counts.entry(result.task_id.clone()).or_insert(0) += 1;
        }
        let rows = self.store.task_rows(&state.run_id, round).await?;
        let running: HashSet<String> = rows
            .iter()
            .filter(|(_, status, _)| status == "running")
            .map(|(id, _, _)| id.clone())
            .collect();
        let mut ready: Vec<Task> = Vec::new();
        for task in &state.tasks {
            if running.contains(&task.id) {
                continue;
            }
            if done.contains(&task.id) {
                let inbox = match self.bus.inbox(&task.id, true).await {
                    Ok(inbox) => inbox,
                    Err(err) => {
                        eprintln!("[rorch] bus inbox unavailable for {}: {err}", task.id);
                        Vec::new()
                    }
                };
                if counts.get(&task.id).copied().unwrap_or(0) == 1 && !inbox.is_empty() {
                    self.store
                        .set_task_status(&state.run_id, round, &task.id, "pending", None)
                        .await?;
                    ready.push(task.clone());
                }
                continue;
            }
            if task
                .depends_on
                .iter()
                .all(|dep| done.contains(dep.as_str()))
            {
                ready.push(task.clone());
            }
        }
        ready.truncate(self.cfg.max_parallel);
        Ok(ready)
    }

    async fn run_batch(&self, batch: &[Task], state: &RunState) -> Batch {
        let semaphore = Arc::new(Semaphore::new(self.cfg.max_parallel));
        let mut set: JoinSet<TaskResult> = JoinSet::new();
        // tokio task id -> (task id, role), so a panicked worker can still produce a
        // failed result instead of leaving its task "running" forever.
        let mut owners: HashMap<tokio::task::Id, (String, String)> = HashMap::new();
        let hard_secs = self.cfg.task_timeout.saturating_add(30);
        let hard_timeout = Duration::from_secs(hard_secs);
        for task in batch {
            let worker = self.worker.clone();
            let snapshot = state.clone();
            let task = task.clone();
            let semaphore = semaphore.clone();
            let owner_id = task.id.clone();
            let owner_role = task.role.clone();
            let handle = set.spawn(async move {
                let _permit = semaphore.acquire_owned().await.ok();
                match tokio::time::timeout(hard_timeout, worker.run(&task, &snapshot)).await {
                    Ok(result) => result,
                    Err(_) => TaskResult {
                        task_id: task.id.clone(),
                        role: task.role.clone(),
                        output: format!("hard timeout after {hard_secs}s (executor {})", task.role),
                        ok: false,
                        round: snapshot.round,
                        ..Default::default()
                    },
                }
            });
            owners.insert(handle.id(), (owner_id, owner_role));
        }
        let mut results = Vec::new();
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    set.abort_all();
                    self.interrupt_live().await;
                    return Batch::Cancelled;
                }
                joined = set.join_next_with_id() => {
                    match joined {
                        None => break,
                        Some(Ok((id, result))) => {
                            owners.remove(&id);
                            if self.stream {
                                let mark = if result.ok {
                                    "✅".green().to_string()
                                } else {
                                    "❌".red().to_string()
                                };
                                let head = result
                                    .output
                                    .lines()
                                    .find(|line| {
                                        !line.starts_with("[session")
                                            && !line.starts_with("[agent")
                                    })
                                    .unwrap_or("(no output)");
                                let head: String = head.chars().take(80).collect();
                                println!("  {mark} {} {}: {head}", result.task_id.bold(), result.role);
                                let _ = std::io::Write::flush(&mut std::io::stdout());
                            }
                            results.push(result);
                        }
                        Some(Err(err)) => {
                            // A panicking worker must not leave its task "running" while
                            // the run is stored as done.
                            eprintln!("[rorch] worker task panicked: {err}");
                            if let Some((task_id, role)) = owners.remove(&err.id()) {
                                results.push(TaskResult {
                                    task_id,
                                    role,
                                    output: format!("worker panicked: {err}"),
                                    ok: false,
                                    round: state.round,
                                    ..Default::default()
                                });
                            }
                        }
                    }
                }
            }
        }
        Batch::Done(results)
    }

    async fn relay(&self, state: &mut RunState) -> Result<()> {
        if state.consults >= self.cfg.max_consults {
            return Ok(());
        }
        let questions = match self.bus.open_questions().await {
            Ok(questions) => questions,
            Err(err) => {
                // The bus is a convenience channel; losing it must not fail a run.
                eprintln!("[rorch] bus unavailable while relaying: {err}");
                return Ok(());
            }
        };
        if questions.is_empty() {
            return Ok(());
        }
        let round = state.round;
        for question in questions {
            let role = if is_role(&question.recipient) {
                question.recipient.clone()
            } else {
                "researcher".to_string()
            };
            let id = format!("a-{}", question.id);
            let task = Task {
                id: id.clone(),
                role,
                brief: format!(
                    "{} asks: {}\nAnswer it concretely. Your answer is delivered back through the bus.",
                    question.sender, question.body
                ),
                depends_on: Vec::new(),
                kind: "answer".to_string(),
                reply_to: question.id.clone(),
            };
            if !state.tasks.iter().any(|existing| existing.id == id) {
                state.tasks.push(task.clone());
                self.store.add_task(&state.run_id, round, &task).await?;
            }
            self.bus
                .mark(&question.id, "dispatched")
                .await
                .map_err(|err| eprintln!("[rorch] bus mark failed: {err}"))
                .ok();
        }
        state.consults += 1;
        self.store
            .set_consults(&state.run_id, state.consults)
            .await?;
        self.print_phase(&format!("relaying questions (round {})", state.consults));
        Ok(())
    }

    async fn deliver_answer(&self, task: &Task, result: &TaskResult) -> Result<()> {
        if task.reply_to.is_empty() {
            return Ok(());
        }
        if let Some(question) = self.bus.find(&task.reply_to).await? {
            if let Err(err) = self
                .bus
                .send(
                    &task.id,
                    &question.sender,
                    &result.output,
                    "answer",
                    &question.id,
                )
                .await
            {
                eprintln!("[rorch] could not deliver answer {}: {err}", task.id);
                return Ok(());
            }
            if let Err(err) = self.bus.mark(&question.id, "answered").await {
                eprintln!("[rorch] could not mark question {}: {err}", question.id);
            }
        }
        Ok(())
    }

    async fn synthesize(&self, state: &RunState) -> String {
        let outputs = state
            .results_for_round(state.round)
            .iter()
            .map(|r| format!("### {} ({})\n{}", r.task_id, r.role, r.output))
            .collect::<Vec<_>>()
            .join("\n\n");
        let outputs = if outputs.trim().is_empty() {
            "(no worker output)".to_string()
        } else {
            outputs
        };
        let mut prompt = SYNTH_PROMPT
            .replace("{goal}", &state.goal)
            .replace("{acceptance}", &acceptance_text(&state.acceptance))
            .replace("{outputs}", &outputs);
        if let Ok(questions) = self.bus.open_questions().await
            && !questions.is_empty()
        {
            prompt.push_str(
                "\n\nUNRESOLVED QUESTIONS between agents (state them, do not invent answers):\n",
            );
            for message in questions {
                prompt.push_str(&format!(
                    "- {} -> {}: {}\n",
                    message.sender, message.recipient, message.body
                ));
            }
        }
        match self.brain.ask(&prompt).await {
            Ok(text) => text,
            Err(err) => format!("(synthesis failed: {err})\n\n{outputs}"),
        }
    }

    async fn verify(&self, state: &RunState) -> Verdict {
        let prompt = VERIFY_PROMPT
            .replace("{acceptance}", &acceptance_text(&state.acceptance))
            .replace("{synthesis}", &state.synthesis);
        match self.brain.ask(&prompt).await {
            Ok(raw) => match parse_json(&raw) {
                Some(value) => {
                    serde_json::from_value::<Verdict>(value).unwrap_or_else(|_| Verdict {
                        verdict: "fail".into(),
                        issues: vec!["verification output was not parseable".into()],
                    })
                }
                None => Verdict {
                    verdict: "fail".into(),
                    issues: vec!["verification output was not parseable".into()],
                },
            },
            Err(err) => {
                eprintln!("[rorch] verification unavailable: {err}");
                self.record_brain_failure(&state.run_id, "verify", &err)
                    .await;
                Verdict::unverified_with(vec![
                    err.to_string(),
                    "the brain could not check the deliverable; run the acceptance criteria yourself"
                        .to_string(),
                ])
            }
        }
    }

    /// On resume, finish tasks that were already running before re-dispatching them.
    async fn recover(&self, state: &mut RunState) -> Result<()> {
        let round = state.round;
        let rows = self.store.task_rows(&state.run_id, round).await?;
        let existing: HashSet<String> = self
            .store
            .load_results(&state.run_id, round)
            .await?
            .into_iter()
            .map(|r| r.task_id)
            .collect();
        for (id, status, session) in rows {
            if self.cancel.is_cancelled() {
                bail!("cancelled");
            }
            if status != "running" {
                continue;
            }
            if existing.contains(&id) {
                self.store
                    .set_task_status(&state.run_id, round, &id, "done", None)
                    .await?;
                continue;
            }
            let Some(session) = session else {
                self.store
                    .set_task_status(&state.run_id, round, &id, "pending", None)
                    .await?;
                continue;
            };
            self.print_phase(&format!("resuming live agent {id}"));
            let info = match self.api.info(&session).await {
                Ok(info) => info,
                Err(_) => {
                    self.store
                        .set_task_status(&state.run_id, round, &id, "pending", None)
                        .await?;
                    continue;
                }
            };
            let info = if info.outcome.is_none() {
                let started = info.time.busy.unwrap_or(0);
                match self
                    .api
                    .wait_idle(
                        &session,
                        started,
                        Duration::from_secs(self.cfg.task_timeout),
                    )
                    .await
                {
                    Ok(info) => info,
                    Err(_) => {
                        let _ = self.api.interrupt(&session).await;
                        self.store
                            .set_task_status(&state.run_id, round, &id, "pending", None)
                            .await?;
                        continue;
                    }
                }
            } else {
                info
            };
            let outcome = info.outcome.clone().unwrap_or_else(|| "unknown".into());
            let task = state.tasks.iter().find(|t| t.id == id).cloned();
            let role = task
                .as_ref()
                .map(|t| t.role.clone())
                .unwrap_or_else(|| "researcher".into());
            if outcome == "succeeded" {
                let (text, tokens, cost) = match self.api.export_text(&session).await {
                    Ok(export) => export,
                    Err(err) => {
                        let result = TaskResult {
                            task_id: id.clone(),
                            role,
                            output: format!("session export failed ({session}): {err}"),
                            ok: false,
                            round,
                            session_id: Some(session.clone()),
                            ..Default::default()
                        };
                        self.store.save_result(&state.run_id, &result).await?;
                        self.store
                            .set_task_status(&state.run_id, round, &id, "failed", Some(&session))
                            .await?;
                        continue;
                    }
                };
                let result = TaskResult {
                    task_id: id.clone(),
                    role,
                    output: format!(
                        "[session {session} · outcome {outcome} · out_tokens {tokens}]\n{text}"
                    ),
                    ok: !text.trim().is_empty(),
                    round,
                    session_id: Some(session.clone()),
                    cost,
                    tokens,
                };
                self.store.save_result(&state.run_id, &result).await?;
                self.store
                    .set_task_status(&state.run_id, round, &id, "done", Some(&session))
                    .await?;
                state.results.push(result);
            } else {
                self.store
                    .set_task_status(&state.run_id, round, &id, "pending", None)
                    .await?;
            }
        }
        state.results = self.store.load_results(&state.run_id, round).await?;
        Ok(())
    }

    async fn interrupt_live(&self) {
        let sessions: Vec<String> = self.live.lock().await.iter().cloned().collect();
        for session in sessions {
            if let Err(err) = self.api.interrupt(&session).await {
                tracing::error!(%session, %err, "could not interrupt live session");
            }
        }
    }

    async fn finalize(&self, state: &RunState, phase: &str, error: Option<&str>) {
        if let Err(err) = self.store.set_phase(&state.run_id, phase).await {
            tracing::error!(run = %state.run_id, %err, "could not persist final run phase");
        }
        if let Err(err) = self
            .store
            .set_outcome(
                &state.run_id,
                state.verdict.as_deref(),
                state.rounds,
                state.consults,
                error,
            )
            .await
        {
            tracing::error!(run = %state.run_id, %err, "could not persist final run outcome");
        }
        if let Err(err) = self
            .store
            .add_event(&state.run_id, phase, "info", None, "run finished", error)
            .await
        {
            tracing::error!(run = %state.run_id, %err, "could not persist run completion event");
        }
        if self.stream {
            let color = if error.is_some() {
                format!("{}", phase.red())
            } else {
                format!("{}", phase.green())
            };
            println!("  {color} · thread {}", state.run_id);
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            bail!("cancelled");
        }
        Ok(())
    }

    async fn event(
        &self,
        run: &str,
        phase: &str,
        level: &str,
        task: Option<&str>,
        message: &str,
        data: Option<&str>,
    ) {
        if let Err(err) = self
            .store
            .add_event(run, phase, level, task, message, data)
            .await
        {
            tracing::warn!(%run, %phase, %err, "could not persist run event");
        }
    }

    /// Print a heartbeat every 10 s while a long brain call is in flight, so the
    /// stream never looks dead during plan, synthesis or verify. Returns `None`
    /// when the run is cancelled mid-call, so a Ctrl-C does not wait out the
    /// brain's 60 s retry budget.
    async fn with_heartbeat<F, T>(&self, label: &str, fut: F) -> Option<T>
    where
        F: Future<Output = T>,
    {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        let started = std::time::Instant::now();
        let mut fut = std::pin::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return Some(out),
                _ = self.cancel.cancelled() => return None,
                _ = tick.tick() => {
                    if self.stream {
                        println!("  · {label} {}s", started.elapsed().as_secs());
                    }
                }
            }
        }
    }

    fn print_phase(&self, label: &str) {
        if self.stream {
            println!("{} {label}", "▶".cyan());
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
    }
}

fn acceptance_text(acceptance: &[String]) -> String {
    if acceptance.is_empty() {
        "- produce a correct result".to_string()
    } else {
        acceptance
            .iter()
            .map(|criterion| format!("- {criterion}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn parse_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return Some(value);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&trimmed[start..=end]).ok()
}

fn parse_plan(raw: &str) -> Option<Plan> {
    let value = parse_json(raw)?;
    serde_json::from_value::<Plan>(value).ok()
}

fn normalise_tasks(tasks: &mut Vec<Task>, goal: &str) -> Vec<Task> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut clean: Vec<Task> = Vec::new();
    for (index, mut task) in tasks.drain(..).enumerate() {
        if task.id.trim().is_empty() {
            task.id = format!("t{}", index + 1);
        }
        if task.id.starts_with("a-") {
            task.id = format!("t{}-{}", index + 1, task.id);
        }
        if !seen.insert(task.id.clone()) {
            task.id = format!("{}-{}", task.id, index + 1);
            seen.insert(task.id.clone());
        }
        if !is_role(&task.role) {
            task.role = "researcher".to_string();
        }
        if task.brief.trim().is_empty() {
            task.brief = goal.to_string();
        }
        clean.push(task);
    }
    let known: HashSet<String> = clean.iter().map(|t| t.id.clone()).collect();
    for task in &mut clean {
        task.depends_on
            .retain(|dep| known.contains(dep) && *dep != task.id);
    }
    if clean.is_empty() {
        clean.push(Task::work("t1", "researcher", goal.to_string()));
    }
    clean
}
