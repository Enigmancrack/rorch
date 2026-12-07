//! `rorch` CLI: plan/dispatch/verify plus status, resume, cancel, logs and prune.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgAction, Parser, Subcommand};
use owo_colors::OwoColorize;
use tokio::sync::Mutex;

use crate::api::Api;
use crate::brain::{self, Brain, HttpBrain};
use crate::bus::Bus;
use crate::config::{self, Config};
use crate::engine::Engine;
use crate::executors::{LiveSessions, RealWorker};
use crate::model::RunState;
use crate::store::{Store, Usage};

#[derive(Parser)]
#[command(
    name = "rorch",
    version,
    about = "Orchestrate OpenCode agent sessions: plan, parallel workers, verify"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// clap value parser: whole numbers greater than zero, so `--limit 0` or
/// `--days 0` fail as a usage error instead of quietly returning nothing or
/// wiping the ledger.
fn positive_int(raw: &str) -> std::result::Result<u64, String> {
    let value: u64 = raw
        .parse()
        .map_err(|_| format!("{raw} is not a whole number"))?;
    if value == 0 {
        return Err("must be greater than zero".to_string());
    }
    Ok(value)
}

/// Same validation as [`positive_int`], but for fields typed `usize` so the
/// clap definition and access agree on the type.
fn positive_usize(raw: &str) -> std::result::Result<usize, String> {
    let value: usize = raw
        .parse()
        .map_err(|_| format!("{raw} is not a whole number"))?;
    if value == 0 {
        return Err("must be greater than zero".to_string());
    }
    Ok(value)
}

#[derive(Subcommand)]
enum Command {
    /// Plan, fan out to parallel workers, synthesize and verify.
    Run {
        goal: String,
        #[arg(short = 'a', long = "acceptance", action = ArgAction::Append)]
        acceptance: Vec<String>,
        #[arg(long = "thread-id", default_value = "")]
        thread_id: String,
        #[arg(long, value_parser = ["session", "subagent", "tools", "llm"])]
        executor: Option<String>,
        #[arg(long)]
        brain: Option<String>,
        #[arg(long, value_parser = ["http", "session"])]
        via: Option<String>,
        #[arg(long)]
        stream: bool,
        #[arg(long = "json")]
        json_out: bool,
        /// Skip every brain call: local one-task plan, verification left to the operator.
        #[arg(long = "no-brain")]
        no_brain: bool,
        /// Refuse to run on a config rorch had to repair, and on an unverified verdict.
        #[arg(long)]
        strict: bool,
    },
    /// Audit a path: structure + build/test/lint + risks with file:line.
    Audit {
        path: String,
        #[arg(long, default_value = "")]
        lang: String,
        #[arg(long)]
        brain: Option<String>,
        #[arg(long, value_parser = ["http", "session"])]
        via: Option<String>,
        #[arg(short = 'a', long = "acceptance", action = ArgAction::Append)]
        acceptance: Vec<String>,
        #[arg(long = "thread-id", default_value = "")]
        thread_id: String,
        #[arg(long = "no-stream")]
        no_stream: bool,
        #[arg(long = "json")]
        json_out: bool,
        /// Refuse to run on a config rorch had to repair, and on an unverified verdict.
        #[arg(long)]
        strict: bool,
    },
    /// Continue an interrupted run from its stored state.
    Resume { thread_id: String },
    /// List stored runs.
    Status {
        #[arg(short = 'n', long, default_value_t = 20, value_parser = positive_usize)]
        limit: usize,
    },
    /// Explain the effective configuration in words.
    Explain,
    /// Check config, server, model and database.
    Doctor {
        #[arg(long)]
        deep: bool,
    },
    /// What the endpoint offers and which model the brain uses.
    Models {
        #[arg(long = "probe-all")]
        probe_all: bool,
    },
    /// Print the graph as Mermaid (the state machine, or one run with --run).
    Graph {
        /// Stored run id: prints its tasks instead of the state machine.
        #[arg(long = "run")]
        run: Option<String>,
    },
    /// Interrupt every live child session of a run.
    Cancel { thread_id: String },
    /// Print the event log of a run.
    Logs {
        thread_id: String,
        #[arg(short = 'n', long, default_value_t = 200, value_parser = positive_usize)]
        limit: usize,
    },
    /// Print the timeline of a run: phases, events, tasks and durations.
    Trace {
        thread_id: String,
        #[arg(long = "json")]
        json_out: bool,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        cursor: Option<i64>,
    },
    /// Delete runs older than the retention window.
    Prune {
        #[arg(long, value_parser = positive_int)]
        days: Option<u64>,
    },
    /// Agent message bus (agents talk through the orchestrator).
    Bus {
        #[command(subcommand)]
        action: BusCmd,
    },
    /// Mount MCP servers from the OpenCode config as a read-only filesystem.
    Mcpfs {
        #[command(subcommand)]
        action: McpfsCmd,
    },
}

#[derive(Subcommand)]
enum McpfsCmd {
    /// Start the mcpfs mount and wait until the catalog is visible.
    Mount {
        /// Mount only these servers (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Mount point (default: [mcpfs] mountpoint or ~/.local/share/rorch/mcpfs/mnt).
        #[arg(long)]
        mountpoint: Option<PathBuf>,
        /// Path to mcpfs-fusefs (default: [mcpfs] binary, ~/mcpfs/target/release or PATH).
        #[arg(long)]
        binary: Option<PathBuf>,
        /// Seconds to wait for the catalog; 0 starts the mount without waiting.
        #[arg(long)]
        wait: Option<u64>,
        /// Treat an already live mount as success instead of an error.
        #[arg(long)]
        ensure: bool,
    },
    /// Show managed mounts; exits 1 when one is stale.
    Status {
        #[arg(long = "json")]
        json_out: bool,
        /// Restart stale mounts from their stored configuration.
        #[arg(long)]
        fix: bool,
    },
    /// Stop a mount process and unmount.
    #[command(alias = "unmount")]
    Umount {
        /// Mount point to unmount (default: the only managed mount).
        #[arg(long)]
        mountpoint: Option<PathBuf>,
        /// Unmount every managed mount.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum BusCmd {
    /// Ask another agent through the orchestrator.
    Ask {
        body: String,
        #[arg(long = "run")]
        run: String,
        #[arg(long = "from")]
        sender: String,
        #[arg(long = "to")]
        recipient: String,
    },
    /// Show a worker's messages.
    Inbox {
        #[arg(long = "run")]
        run: String,
        #[arg(long = "who")]
        who: String,
        #[arg(long = "all")]
        all: bool,
    },
    /// Full conversation of one run.
    Log {
        #[arg(long = "run")]
        run: String,
    },
}

pub async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run {
            goal,
            acceptance,
            thread_id,
            executor,
            brain,
            via,
            stream,
            json_out,
            no_brain,
            strict,
        } => {
            let mut cfg = Config::load();
            if let Some(executor) = executor {
                cfg.executor = executor.to_ascii_lowercase();
            }
            if let Some(brain) = brain {
                cfg.model = brain;
            }
            if let Some(via) = via {
                cfg.via = via.to_ascii_lowercase();
            }
            run_command(
                goal, acceptance, thread_id, cfg, stream, json_out, false, no_brain, strict,
            )
            .await
        }
        Command::Audit {
            path,
            lang,
            brain,
            via,
            acceptance,
            thread_id,
            no_stream,
            json_out,
            strict,
        } => {
            let mut cfg = Config::load();
            if let Some(brain) = brain {
                cfg.model = brain;
            }
            if let Some(via) = via {
                cfg.via = via.to_ascii_lowercase();
            }
            let tid = if thread_id.is_empty() {
                short_id()
            } else {
                thread_id
            };
            let hint = if lang.is_empty() {
                String::new()
            } else {
                format!(" Language/framework: {lang}.")
            };
            let goal = AUDIT_GOAL
                .replace("{path}", &path)
                .replace("{hint}", &hint)
                .replace("{tid}", &tid);
            let criteria = if acceptance.is_empty() {
                AUDIT_ACCEPTANCE.iter().map(|s| s.to_string()).collect()
            } else {
                acceptance
            };
            run_command(
                goal, criteria, tid, cfg, !no_stream, json_out, false, false, strict,
            )
            .await
        }
        Command::Resume { thread_id } => {
            let cfg = Config::load();
            run_command(
                String::new(),
                Vec::new(),
                thread_id,
                cfg,
                true,
                false,
                true,
                false,
                false,
            )
            .await
        }
        Command::Status { limit } => status(limit).await,
        Command::Explain => explain(),
        Command::Doctor { deep } => doctor(deep).await,
        Command::Models { probe_all } => models(probe_all).await,
        Command::Graph { run } => graph(run).await,
        Command::Trace {
            thread_id,
            json_out,
            limit,
            cursor,
        } => trace(&thread_id, json_out, limit, cursor).await,
        Command::Cancel { thread_id } => cancel(&thread_id).await,
        Command::Logs { thread_id, limit } => logs(&thread_id, limit).await,
        Command::Prune { days } => prune(days).await,
        Command::Bus { action } => bus_command(action).await,
        Command::Mcpfs { action } => match action {
            McpfsCmd::Mount {
                only,
                mountpoint,
                binary,
                wait,
                ensure,
            } => crate::mcpfs::mount(crate::mcpfs::MountOptions {
                only,
                mountpoint,
                binary,
                wait,
                ensure,
            }),
            McpfsCmd::Status { json_out, fix } => crate::mcpfs::status(json_out, fix),
            McpfsCmd::Umount { mountpoint, all } => crate::mcpfs::umount(mountpoint, all),
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_command(
    goal: String,
    acceptance: Vec<String>,
    thread_id: String,
    cfg: Config,
    stream: bool,
    json_out: bool,
    resume: bool,
    no_brain: bool,
    strict: bool,
) -> Result<()> {
    if strict && !cfg.problems.is_empty() {
        bail!(
            "--strict: refusing to run, the config needed repair:\n  {}",
            cfg.problems.join("\n  ")
        );
    }
    let thread_id = if thread_id.is_empty() {
        short_id()
    } else {
        thread_id
    };
    let api = Arc::new(Api::new(&cfg)?);
    // Started from a plain shell there is no parent chat session: without one the workers are
    // top-level sessions (no sub-agent nesting, nothing for `link_parent` to notify) and a
    // session-brain has no session to run in. Give the run its own session and parent everything
    // to it.
    let mut cfg = cfg;
    if cfg.parent_session().is_empty() {
        let title = format!("rorch: run {thread_id}");
        match api
            .create_session("", &title, &cfg.agent_for("coder"), None)
            .await
        {
            Ok(session) => {
                eprintln!("[rorch] run session {session} (started outside a chat session)");
                cfg.run_parent = session;
            }
            Err(err) => eprintln!("[rorch] could not create a run session: {err}"),
        }
    }
    let store = Store::open(&config::store_path()).await?;
    let usage_store = store.clone();
    let bus = Arc::new(Bus::open(&thread_id, &config::bus_path()).await?);
    let brain: Arc<dyn Brain> = if no_brain {
        Arc::new(brain::DisabledBrain)
    } else {
        brain::make_brain(&cfg, api.clone()).await?
    };
    let live: LiveSessions = Arc::new(Mutex::new(HashSet::new()));
    let worker = Arc::new(RealWorker::new(
        cfg.clone(),
        api.clone(),
        brain.clone(),
        bus.clone(),
        store.clone(),
        live.clone(),
        stream,
    ));
    let engine = Engine::new(
        cfg.clone(),
        store,
        bus,
        api,
        brain.clone(),
        worker,
        live,
        stream,
    );

    if !json_out {
        banner(&cfg, brain.as_ref(), &thread_id, resume);
    }
    let cancel = engine.cancel_handle();
    spawn_cancel_watcher(cancel);

    let state = engine.run(&goal, &acceptance, &thread_id, resume).await?;
    if json_out {
        print_json(&state, usage_store.usage(&thread_id).await?);
    } else {
        print_result(&state);
    }
    if state.verdict.as_deref() == Some("unverified") {
        warn_unverified(&state);
        if strict || !state.any_task_completed() {
            bail!(
                "verification was unavailable; see `rorch logs {}`",
                state.run_id
            );
        }
    }
    Ok(())
}

/// Cancel the run on the first SIGINT/SIGTERM so `finalize` always runs, and
/// exit immediately on the second one instead of doing nothing.
fn spawn_cancel_watcher(cancel: tokio_util::sync::CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut sigint), Ok(mut sigterm)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) else {
                let _ = tokio::signal::ctrl_c().await;
                cancel.cancel();
                return;
            };
            let mut seen = 0;
            loop {
                tokio::select! {
                    _ = sigint.recv() => {}
                    _ = sigterm.recv() => {}
                }
                seen += 1;
                if seen == 1 {
                    eprintln!(
                        "[rorch] interrupt received, cancelling the run \
                         (Ctrl-C again to exit immediately)"
                    );
                    cancel.cancel();
                } else {
                    eprintln!("[rorch] second interrupt, exiting now");
                    std::process::exit(130);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            cancel.cancel();
        }
    });
}

/// An unverified run is not a pass: say so on stderr and hand the operator the
/// acceptance criteria to run, whatever the exit code says.
fn warn_unverified(state: &RunState) {
    eprintln!(
        "{}",
        "WARN verification did not run (brain unavailable): this run is NOT verified."
            .yellow()
            .bold()
    );
    let completed = state
        .results_for_round(state.round)
        .iter()
        .filter(|result| result.ok)
        .count();
    eprintln!(
        "WARN {completed}/{} task(s) reported success; acceptance is left to the operator.",
        state.tasks.len()
    );
    if state.acceptance.is_empty() {
        eprintln!("WARN run your own acceptance check for: {}", state.goal);
    } else {
        eprintln!("WARN run these acceptance commands yourself:");
        for criterion in &state.acceptance {
            eprintln!("  - {criterion}");
        }
    }
    eprintln!(
        "WARN inspect the evidence with `rorch trace {}`.",
        state.run_id
    );
}

fn banner(cfg: &Config, brain: &dyn Brain, thread_id: &str, resume: bool) {
    let verb = if resume { "resuming" } else { "run" };
    println!("{} · {verb} {}", "rorch".bold(), thread_id.cyan());
    println!("  brain: {}", brain.label());
    println!(
        "  workers: {} · {} in parallel · timeout {} s · max {} tasks",
        cfg.executor, cfg.max_parallel, cfg.task_timeout, cfg.max_tasks
    );
    let roles: Vec<String> = crate::model::ROLES
        .iter()
        .map(|role| format!("{}→{}", role, cfg.agent_for(role)))
        .collect();
    println!("  role: {}", roles.join(", "));
}

fn print_result(state: &RunState) {
    println!("{}", "RESULT".bold());
    if state.synthesis.trim().is_empty() {
        println!("(empty)");
    } else {
        println!("{}", state.synthesis);
    }
    println!(
        "agents: {} · verification: {}",
        state.results.len(),
        state.verdict.as_deref().unwrap_or("?")
    );
    for result in &state.results {
        let head = result
            .output
            .lines()
            .find(|line| !line.starts_with("[session") && !line.starts_with("[agent"))
            .unwrap_or("(empty)");
        let head: String = head.chars().take(110).collect();
        println!("{} ({}): {head}", result.task_id, result.role);
    }
}

fn print_json(state: &RunState, usage: Usage) {
    let tasks: Vec<_> = state
        .results
        .iter()
        .map(|result| {
            serde_json::json!({
                "id": result.task_id,
                "role": result.role,
                "ok": result.ok,
                "output": result.output,
                "output_tokens": result.tokens,
                "reported_cost": result.cost,
            })
        })
        .collect();
    let payload = serde_json::json!({
        "schema_version": 1,
        "thread_id": state.run_id,
        "verdict": state.verdict,
        "rounds": state.rounds,
        "synthesis": state.synthesis,
        "usage": usage,
        "tasks": tasks,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    );
}

async fn graph(run: Option<String>) -> Result<()> {
    let Some(run) = run else {
        println!("{GRAPH}");
        return Ok(());
    };
    let store = Store::open(&config::store_path()).await?;
    let record = store
        .load_run(&run)
        .await?
        .ok_or_else(|| anyhow!("run {run} not found"))?;
    let tasks = store.task_state(&run).await?;
    let round = record.state.round;
    let rounds = record.state.rounds.max(round);
    let verdict = record.state.verdict.as_deref().unwrap_or("-");
    println!(
        "%% rorch run {run} · phase {} · round {round}/{rounds} · verdict {verdict}",
        record.phase
    );
    println!("flowchart LR");
    println!("  subgraph round{round}[\"round {round}\"]");
    if tasks.is_empty() {
        println!("    empty[\"no tasks stored\"]");
    }
    for task in &tasks {
        println!(
            "    {}[\"{} · {} · {}\"]",
            node_id(&task.id),
            task.id,
            task.role,
            task.status
        );
    }
    println!("  end");
    for status in ["running", "done", "failed", "cancelled", "pending"] {
        let ids: Vec<String> = tasks
            .iter()
            .filter(|task| task.status == status)
            .map(|task| node_id(&task.id))
            .collect();
        if ids.is_empty() {
            continue;
        }
        println!("  classDef {status} {}", status_style(status));
        println!("  class {} {status}", ids.join(","));
    }
    Ok(())
}

fn node_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("t_{cleaned}")
}

fn status_style(status: &str) -> &'static str {
    match status {
        "done" => "fill:#1b5e20,color:#ffffff",
        "failed" => "fill:#b71c1c,color:#ffffff",
        "cancelled" => "fill:#616161,color:#ffffff",
        "running" => "fill:#0d47a1,color:#ffffff",
        _ => "fill:#37474f,color:#ffffff",
    }
}

async fn trace(thread_id: &str, json_out: bool, limit: usize, cursor: Option<i64>) -> Result<()> {
    if limit == 0 {
        bail!("trace --limit must be greater than zero");
    }
    if cursor.is_some_and(|value| value <= 0) {
        bail!("trace --cursor must be greater than zero");
    }
    let store = Store::open(&config::store_path()).await?;
    let record = store
        .load_run(thread_id)
        .await?
        .ok_or_else(|| anyhow!("run {thread_id} not found"))?;
    let page = store.trace_page(thread_id, limit, cursor).await?;
    let tasks = store.task_state(thread_id).await?;
    let usage = store.usage(thread_id).await?;

    if json_out {
        let payload = serde_json::json!({
            "schema_version": 1,
            "thread_id": thread_id,
            "phase": record.phase,
            "verdict": record.state.verdict,
            "rounds": record.state.rounds,
            "error": record.error,
            "duration_ms": page.duration_ms,
            "events": page.events,
            "next_cursor": page.next_cursor,
            "usage": usage,
            "tasks": tasks,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return Ok(());
    }

    println!(
        "{}",
        format!(
            "run {thread_id} · phase {} · verdict {} · {} round(s) · {}",
            record.phase,
            record.state.verdict.as_deref().unwrap_or("-"),
            record.state.rounds,
            human_ms(page.duration_ms)
        )
        .bold()
    );
    if let Some(error) = &record.error {
        println!("  error: {error}");
    }
    for event in &page.events {
        let offset = (event.ts - page.start_ts) as f64 / 1000.0;
        let task = event
            .task_id
            .as_ref()
            .map(|id| format!(" [{id}]"))
            .unwrap_or_default();
        println!(
            "  +{offset:>7.2}s  {:<9} {:<5} {}{task}",
            event.phase, event.level, event.message
        );
    }
    if let Some(next_cursor) = page.next_cursor {
        println!("  more events: rorch trace {thread_id} --cursor {next_cursor} --limit {limit}");
    }
    if !tasks.is_empty() {
        println!("{}", "  tasks".bold());
        for task in &tasks {
            let session = task
                .session_id
                .as_deref()
                .map(|id| format!("  {id}"))
                .unwrap_or_default();
            println!(
                "    {:<10} {:<12} {}{session}",
                task.id, task.role, task.status
            );
        }
    }
    Ok(())
}

fn human_ms(ms: i64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

async fn status(limit: usize) -> Result<()> {
    let store = Store::open(&config::store_path()).await?;
    let runs = store.list_runs(limit).await?;
    if runs.is_empty() {
        println!("no runs yet");
        return Ok(());
    }
    for run in runs {
        let verdict = run.verdict.unwrap_or_else(|| "-".into());
        let error = run
            .error
            .map(|e| format!(" · {}", e.chars().take(80).collect::<String>()))
            .unwrap_or_default();
        println!(
            "{}  {:<9} verdict={:<10} rounds={} output_tokens={} reported_cost={:.6}{error}",
            run.id, run.phase, verdict, run.rounds, run.output_tokens, run.reported_cost
        );
    }
    Ok(())
}

fn explain() -> Result<()> {
    let cfg = Config::load();
    println!("{}", "rorch — effective configuration".bold());
    println!(
        "  · Brain: {} — {}.",
        cfg.via,
        if cfg.model == "auto" {
            "auto: the model is resolved against the endpoint (cached 6 h)".to_string()
        } else {
            format!("model {}", cfg.model)
        }
    );
    println!("  · Brain endpoint: {}", cfg.base_url);
    println!(
        "  · Workers: {} (timeout {} s, {} in parallel, max {} tasks).",
        cfg.executor, cfg.task_timeout, cfg.max_parallel, cfg.max_tasks
    );
    println!(
        "  · Roles: {}.",
        crate::model::ROLES
            .iter()
            .map(|role| format!("{} → {}", role, cfg.agent_for(role)))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  · Agent questions: max {} rounds, bus {}.",
        cfg.max_consults,
        config::bus_path().display()
    );
    println!(
        "  · Verification: max {} attempts, after that the run ends as failed.",
        cfg.max_rounds
    );
    println!(
        "  · State: {} (rorch resume <thread>).",
        config::store_path().display()
    );
    println!(
        "  · Child sessions: {}",
        if cfg.keep_children {
            "kept after they finish"
        } else {
            "deleted when they finish"
        }
    );
    Ok(())
}

async fn doctor(deep: bool) -> Result<()> {
    let cfg = Config::load();
    // Every check adds a line; any `fail` makes the command exit non-zero so
    // `doctor` can gate scripts and CI instead of only looking healthy.
    let mut failures: Vec<String> = Vec::new();

    println!(
        "config  {} {}",
        cfg.config_file.display(),
        if cfg.config_file.exists() {
            "ok"
        } else {
            "missing (env/defaults in use)"
        }
    );
    for problem in &cfg.problems {
        println!("        fail  {problem}");
        failures.push(problem.clone());
    }
    println!("brain   {} · {}", cfg.via, cfg.model);
    println!(
        "workers {} (timeout {} s, parallel {})",
        cfg.executor, cfg.task_timeout, cfg.max_parallel
    );

    let bin = &cfg.opencode_bin;
    match which(bin) {
        Some(path) => println!("opencode {} ok ({})", bin, path.display()),
        None => {
            let message = format!("opencode binary {bin:?} not found on PATH");
            println!("opencode fail  {message}");
            failures.push(message);
        }
    }

    let service = config::service_path();
    let service_ok = service.exists();
    println!(
        "service {} {}",
        service.display(),
        if service_ok { "ok" } else { "missing" }
    );

    let api = Api::new(&cfg);
    match &api {
        Ok(api) => match api.health().await {
            Ok(count) => println!("server  {} reachable · {count} sessions", api.base()),
            Err(err) => {
                let message = format!("server {} unreachable: {err}", api.base());
                println!("server  fail  {message}");
                failures.push(message);
            }
        },
        Err(err) => {
            let message = format!("server not available: {err}");
            println!("server  fail  {message}");
            failures.push(message);
        }
    }

    let model = brain::resolve_model(&cfg).await;
    println!("model   {} ({})", model.0, model.1);

    let dir = std::path::PathBuf::from(config::data_dir());
    match writable_dir(&dir) {
        Ok(()) => println!("state   {} writable", dir.display()),
        Err(err) => {
            let message = format!("state dir {} not writable: {err}", dir.display());
            println!("state   fail  {message}");
            failures.push(message);
        }
    }

    let store = config::store_path();
    let ledger = if store.exists() {
        match Store::open(&store).await {
            Ok(opened) => match opened.list_runs(1).await {
                Ok(_) => "present · readable".to_string(),
                Err(err) => {
                    let message = format!("ledger {} unreadable: {err}", store.display());
                    failures.push(message.clone());
                    message
                }
            },
            Err(err) => {
                let message = format!("ledger {} unopenable: {err}", store.display());
                failures.push(message.clone());
                message
            }
        }
    } else {
        "will be created".to_string()
    };
    println!("ledger  {} {ledger}", store.display());

    let mcpfs_binary = if cfg.mcpfs.binary.trim().is_empty() {
        "auto".to_string()
    } else {
        cfg.mcpfs.binary.clone()
    };
    let wing = crate::platform::activate_wing();
    println!(
        "wing    {} {} · {}",
        wing.os,
        if wing.ready() {
            "ready"
        } else if wing.active {
            "partial"
        } else {
            "inactive"
        },
        wing.report()
    );
    println!("mcpfs   binary {mcpfs_binary}");

    if deep {
        let http = HttpBrain::new(&cfg).await?;
        match http.preflight().await {
            Ok(latency) => println!(
                "deep    ok · {} ms · model {}",
                latency.as_millis(),
                http.model()
            ),
            Err(err) => {
                println!("deep    fail  {err}");
                failures.push(format!("deep preflight failed: {err}"));
            }
        }
    }

    if failures.is_empty() {
        println!("{}", "doctor: ok".green());
        return Ok(());
    }
    bail!(
        "doctor found {} problem(s):\n  {}",
        failures.len(),
        failures.join("\n  ")
    )
}

fn which(binary: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

fn writable_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let probe = dir.join(".rorch-doctor-write");
    std::fs::write(&probe, b"ok")?;
    std::fs::remove_file(probe)
}

async fn models(probe_all: bool) -> Result<()> {
    let cfg = Config::load();
    let available = brain::list_models(&cfg.base_url, &cfg.api_key, 10)
        .await
        .with_context(|| format!("endpoint {} unreachable", cfg.base_url))?;
    let (brain_model, source) = brain::resolve_model(&cfg).await;
    println!(
        "{} {brain_model} ({source}) of {} models",
        "brain".bold(),
        available.len()
    );
    for model in available {
        let mark = if model == brain_model { "->" } else { "  " };
        let state = if probe_all {
            if brain::probe(&cfg.base_url, &cfg.api_key, &model, 8).await {
                " ok".green().to_string()
            } else {
                " fail".red().to_string()
            }
        } else {
            String::new()
        };
        println!("  {mark} {model}{state}");
    }
    Ok(())
}

async fn cancel(thread_id: &str) -> Result<()> {
    let cfg = Config::load();
    let api = Api::new(&cfg)?;
    let store = Store::open(&config::store_path()).await?;
    let record = store
        .load_run(thread_id)
        .await?
        .ok_or_else(|| anyhow!("run {thread_id} not found"))?;
    let rows = store.task_rows(thread_id, record.state.rounds).await?;
    let mut count = 0;
    for (id, status, session) in rows {
        if status != "running" {
            continue;
        }
        if let Some(session) = session {
            api.interrupt(&session).await?;
            count += 1;
            println!("interrupted {id} ({session})");
        }
    }
    store.set_phase(thread_id, "cancelled").await?;
    store
        .set_outcome(
            thread_id,
            Some("cancelled"),
            record.state.rounds,
            record.state.consults,
            Some("cancelled by user"),
        )
        .await?;
    println!("cancelled {count} live session(s)");
    Ok(())
}

async fn logs(thread_id: &str, limit: usize) -> Result<()> {
    let store = Store::open(&config::store_path()).await?;
    for line in store.events(thread_id, limit).await? {
        println!("{line}");
    }
    Ok(())
}

async fn prune(days: Option<u64>) -> Result<()> {
    let cfg = Config::load();
    let days = days.unwrap_or(cfg.retention_days);
    let store = Store::open(&config::store_path()).await?;
    let deleted = store.prune(days).await?;
    println!("deleted {deleted} run(s) older than {days} days");
    let bus = Bus::open("", &config::bus_path()).await?;
    let bus_deleted = bus.prune(days).await?;
    println!("deleted {bus_deleted} bus message(s) older than {days} days");
    if cfg.keep_children {
        match prune_children(&cfg, days).await {
            Ok(count) => println!("deleted {count} rorch child session(s) older than {days} days"),
            Err(err) => println!("child session cleanup skipped: {err}"),
        }
    }
    Ok(())
}

/// Deletes only finished `[rorch]` worker sessions older than the retention window, so
/// `keep_children = true` does not pile up transcripts forever. Best effort: a session that
/// cannot be deleted is skipped, never fatal.
async fn prune_children(cfg: &Config, days: u64) -> Result<usize> {
    let api = Api::new(cfg)?;
    let keep_ms = (days.clamp(1, 3_650) as i64).saturating_mul(86_400_000);
    let cutoff = now_ms().saturating_sub(keep_ms);
    let mut deleted = 0;
    for session in api.list_sessions().await? {
        let is_orch = session.title.starts_with("[rorch] ");
        let is_finished = session.outcome.is_some();
        let updated = session
            .time
            .updated
            .or(session.time.created)
            .unwrap_or(i64::MAX);
        if is_orch
            && is_finished
            && updated <= cutoff
            && api.delete_session(&session.id).await.is_ok()
        {
            deleted += 1;
        }
    }
    Ok(deleted)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

async fn bus_command(action: BusCmd) -> Result<()> {
    match action {
        BusCmd::Ask {
            body,
            run,
            sender,
            recipient,
        } => {
            let bus = Bus::open(&run, &config::bus_path()).await?;
            let id = bus.send(&sender, &recipient, &body, "question", "").await?;
            println!("{id}");
        }
        BusCmd::Inbox { run, who, all } => {
            let bus = Bus::open(&run, &config::bus_path()).await?;
            for message in bus.inbox(&who, !all).await? {
                println!("{}", message.line());
            }
        }
        BusCmd::Log { run } => {
            let bus = Bus::open(&run, &config::bus_path()).await?;
            let messages = bus.log().await?;
            if messages.is_empty() {
                println!("(no messages)");
            }
            for message in messages {
                println!(
                    "{:9} {} -> {}  [{}]  {}",
                    message.kind,
                    message.sender,
                    message.recipient,
                    message.status,
                    message.body.trim().chars().take(200).collect::<String>()
                );
            }
        }
    }
    Ok(())
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

const AUDIT_GOAL: &str = r#"Audit {path}.{hint} Bus run id: {tid}.
Three independent tasks: (1) map the structure: components/files and what each is responsible
for, with LOC where cheap; (2) quality gate: run the project's own build, test and lint commands
and report exact pass/fail counts and the first real errors; (3) risks: defects that break at
runtime, each with file:line and a concrete failing scenario. If you need a fact another role
owns, ask via the bus: orch bus ask --run {tid} --from <your-task-id> --to <role> "<question>".
Keep each answer under 20 lines."#;

const AUDIT_ACCEPTANCE: [&str; 3] = [
    "the structure is described concretely (files/components and responsibility)",
    "build/test/lint have a concrete result or a reason why they did not run",
    "every risk has file:line and a concrete failing scenario",
];

const GRAPH: &str = r#"flowchart TD
  START([start]) --> plan
  plan --> dispatch
  dispatch -->|Send| worker
  worker --> join
  join --> relay
  relay --> dispatch
  dispatch -->|empty batch| synthesize
  synthesize --> verify
  verify -->|pass| END([end])
  verify -->|fail, rounds left| replan
  replan --> plan"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn prune_children_deletes_only_old_rorch_sessions() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/session"))
            .and(query_param("roots", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {
                        "id": "old",
                        "title": "[rorch] old",
                        "outcome": "succeeded",
                        "time": {"updated": 1}
                    },
                    {
                        "id": "recent",
                        "title": "[rorch] recent",
                        "outcome": "succeeded",
                        "time": {"updated": now_ms()}
                    },
                    {
                        "id": "live",
                        "title": "[rorch] live",
                        "time": {"updated": 1}
                    },
                    {
                        "id": "unmanaged",
                        "title": "other agent",
                        "outcome": "succeeded",
                        "time": {"updated": 1}
                    }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/session/old"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let cfg = Config {
            api_url: server.uri(),
            api_password: "test".into(),
            ..Config::default()
        };
        assert_eq!(prune_children(&cfg, 1).await.unwrap(), 1);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method.as_str() == "DELETE")
                .map(|request| request.url.path())
                .collect::<Vec<_>>(),
            vec!["/api/session/old"]
        );
    }
}
