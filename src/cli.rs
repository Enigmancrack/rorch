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
use crate::engine::{self, Engine};
use crate::executors::{LiveSessions, RealWorker};
use crate::model::{RunState, Task};
use crate::store::{STALE_GRACE_MS, Store, Usage, goal_hash};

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

/// `--rounds`: how many verify attempts a run may spend. Mirrors the config
/// clamp in `Config::normalize` (1..=64) so the flag cannot set a budget the
/// config loader would have rejected.
fn round_budget(raw: &str) -> std::result::Result<u32, String> {
    let value: u32 = raw
        .parse()
        .map_err(|_| format!("{raw} is not a whole number"))?;
    if !(1..=64).contains(&value) {
        return Err("must be between 1 and 64".to_string());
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
        /// Dispatch a plan from a JSON file instead of asking the brain to plan.
        #[arg(long, value_name = "PATH")]
        plan: Option<PathBuf>,
        /// Verification rounds before the run ends as failed (default: config, 2).
        #[arg(long, value_name = "N", value_parser = round_budget)]
        rounds: Option<u32>,
        /// Print the plan and exit without creating a session, dispatching or storing a run.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Skip the verify call: the run ends unverified and acceptance stays with the operator.
        #[arg(long = "no-verify", conflicts_with = "strict")]
        no_verify: bool,
        /// Do not warn when a stored run already has the same goal and acceptance.
        #[arg(long)]
        force: bool,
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
        /// Only runs whose process died and that a sweep closed as abandoned.
        #[arg(long)]
        stale: bool,
        /// Show stored tokens and task counts per run and per verdict.
        #[arg(long, conflicts_with = "stale")]
        usage: bool,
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
            plan,
            rounds,
            dry_run,
            no_verify,
            force,
            strict,
        } => {
            let mut cfg = Config::load();
            // `--rounds` is the CLI override for `[run] max_rounds`; everything
            // downstream (engine, banner, explain) reads `cfg.max_rounds`.
            if let Some(rounds) = rounds {
                cfg.max_rounds = rounds;
            }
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
                goal, acceptance, thread_id, cfg, stream, json_out, false, no_brain, strict, plan,
                dry_run, no_verify, force,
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
                goal, criteria, tid, cfg, !no_stream, json_out, false, false, strict, None, false,
                false, false,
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
                None,
                false,
                false,
                false,
            )
            .await
        }
        Command::Status {
            limit,
            stale,
            usage,
        } => status(limit, stale, usage).await,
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
    plan: Option<PathBuf>,
    dry_run: bool,
    no_verify: bool,
    force: bool,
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
    let mut cfg = cfg;
    // `--strict` promises a run that fails when verification did not happen, and
    // `--no-brain` deliberately leaves verification to the operator: the pair is a
    // contradiction, so it is refused as bad usage before anything is created.
    if strict && no_brain {
        usage_exit(
            "--strict cannot be used with --no-brain: the cheap lane leaves verification to the operator",
        );
    }
    // Without a brain there is no repair round: one round is the whole budget.
    if no_brain {
        cfg.max_rounds = 1;
    }
    if dry_run && no_brain && plan.is_none() {
        usage_exit("nothing to plan: no brain and no --plan");
    }
    // A `--plan` file is validated through the same checks a brain plan goes
    // through, before anything is created; an invalid plan is a usage error.
    let plan_file = plan.map(
        |path| match engine::load_plan_file(&path, cfg.max_tasks, &goal) {
            Ok(plan) => plan,
            Err(err) => usage_exit(&format!("--plan {}: {err:#}", path.display())),
        },
    );
    // A dry run stops after the planning phase: no session, no store row, no dispatch.
    if dry_run {
        if let Some(plan_file) = &plan_file {
            report_plan(&thread_id, &plan_file.tasks, json_out);
            return Ok(());
        }
        let api = Arc::new(Api::new(&cfg)?);
        let brain = brain::make_brain(&cfg, api).await?;
        let draft = engine::draft_plan(&cfg, brain.as_ref(), &goal, &acceptance, &[], None).await;
        for note in &draft.notes {
            eprintln!("[rorch] {}", note.console());
        }
        report_plan(&thread_id, &draft.tasks, json_out);
        return Ok(());
    }
    let api = Arc::new(Api::new(&cfg)?);
    // Started from a plain shell there is no parent chat session: without one the workers are
    // top-level sessions (no sub-agent nesting, nothing for `link_parent` to notify) and a
    // session-brain has no session to run in. Give the run its own session and parent everything
    // to it.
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
    // Close out runs whose process died before this one starts: `run` and
    // `resume` both pass through here, and a corpse must not sit in `dispatch`
    // looking like live work while a new run shares the ledger.
    for stale_id in store.sweep_stale(STALE_GRACE_MS).await? {
        eprintln!("[rorch] abandoned {stale_id}: process died");
    }
    // Same normalized goal and acceptance as an earlier run? Say so, then keep
    // going: the ledger already holds 2–3 copies of some goals and repeated work
    // is the operator's call, not something rorch silently pays for. `--force`
    // silences the warning; the stored fingerprint is the same either way.
    if !resume && !force && !goal.trim().is_empty() {
        let hash = goal_hash(&goal, &acceptance);
        for prior in store.prior_goals(&hash, &thread_id, 3).await? {
            eprintln!("[rorch] {}", prior.warning());
        }
    }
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
    let engine = match plan_file {
        Some(plan_file) => engine.with_plan_file(plan_file),
        None => engine,
    };
    let engine = if no_verify {
        engine.without_verify()
    } else {
        engine
    };

    if !json_out {
        banner(&cfg, brain.as_ref(), &thread_id, resume, no_brain);
    }
    let cancel = engine.cancel_handle();
    spawn_cancel_watcher(cancel);

    let state = engine.run(&goal, &acceptance, &thread_id, resume).await?;
    if json_out {
        print_json(&state, usage_store.usage(&thread_id).await?);
    } else {
        print_result(&state);
    }
    if state.fail_kind.as_deref() == Some("report") {
        report_fail(&state);
        std::process::exit(exit_code_for(&state));
    }
    if state.verdict.as_deref() == Some("unverified") {
        warn_unverified(&state, no_verify);
        // `--strict` asked for a gate and the run has no verdict to gate on:
        // that is exit 2 (bad usage), the same code clap uses, so a script
        // branching on 2 covers both a bad flag and a missing verdict.
        if strict {
            eprintln!(
                "error: --strict: the run ended unverified; acceptance is left to the operator."
            );
            std::process::exit(2);
        }
        if !state.any_task_completed() {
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

/// Exit code for a report fail. A work fail keeps the documented `0` (the run
/// happened; acceptance is short of evidence on disk) and an infrastructure
/// error is `1`, so a script can tell "work is done, the write-up is objected
/// to" apart from both without parsing stderr.
const REPORT_FAIL_EXIT: i32 = 3;

/// Exit code a finished run reports. Documented codes stay untouched — `0`
/// when the command ran (a work fail included), `1` infrastructure, `2` usage —
/// and a report fail adds its own so a script can branch on "work is done, the
/// write-up is objected to" without reading stderr.
fn exit_code_for(state: &RunState) -> i32 {
    if state.fail_kind.as_deref() == Some("report") {
        REPORT_FAIL_EXIT
    } else {
        0
    }
}

/// A report fail means every acceptance criterion was met and the verifier still
/// said `fail`: the deliverable is done, the objection is to its wording or its
/// citations. No second round runs, so the operator gets the synthesis plus the
/// objections and a distinct exit code to branch on.
fn report_fail(state: &RunState) {
    eprintln!(
        "{}",
        "REPORT FAIL: every acceptance criterion is met; the verifier objects to the write-up."
            .yellow()
            .bold()
    );
    for issue in &state.issues {
        eprintln!("  - {issue}");
    }
    eprintln!(
        "WARN no second round was dispatched: a retry would repeat finished work. The RESULT above is the deliverable."
    );
    eprintln!(
        "WARN inspect the evidence with `rorch trace {}`.",
        state.run_id
    );
}

/// An unverified run is not a pass: say so on stderr and hand the operator the
/// acceptance criteria to run, whatever the exit code says.
///
/// The reason matters: with `--no-verify` the brain was fine and verification was
/// deliberately skipped, so blaming the brain would send the operator debugging a
/// healthy endpoint.
fn warn_unverified(state: &RunState, no_verify: bool) {
    let reason = if no_verify {
        "WARN verification skipped by --no-verify: acceptance is left to the operator."
    } else {
        "WARN verification did not run (brain unavailable); acceptance is left to the operator."
    };
    eprintln!("{}", reason.yellow().bold());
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

fn banner(cfg: &Config, brain: &dyn Brain, thread_id: &str, resume: bool, no_brain: bool) {
    let verb = if resume { "resuming" } else { "run" };
    println!("{} · {verb} {}", "rorch".bold(), thread_id.cyan());
    if no_brain {
        println!("  lane: local single-writer lane · verify = operator");
    }
    println!("  brain: {}", brain.label());
    println!(
        "  workers: {} · {} in parallel · timeout {} s · max {} tasks",
        cfg.executor, cfg.max_parallel, cfg.task_timeout, cfg.max_tasks
    );
    println!(
        "  rounds: {} · verify attempts before the run ends failed (--rounds N)",
        cfg.max_rounds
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
        "fail_kind": state.fail_kind,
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

/// `--dry-run` output: the plan the run would dispatch, without a session or a store row.
/// `--json` keeps the `run --json` schema and adds `"dry_run": true`; the planned tasks
/// replace the result array.
fn report_plan(thread_id: &str, tasks: &[Task], json_out: bool) {
    if json_out {
        let planned: Vec<_> = tasks
            .iter()
            .map(|task| {
                serde_json::json!({
                    "id": task.id,
                    "role": task.role,
                    "brief": task.brief,
                    "depends_on": task.depends_on,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "schema_version": 1,
            "thread_id": thread_id,
            "dry_run": true,
            "verdict": serde_json::Value::Null,
            "rounds": 0,
            "synthesis": "",
            "usage": Usage::default(),
            "tasks": planned,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return;
    }
    println!("{} · {} task(s)", "PLAN (dry run)".bold(), tasks.len());
    println!("  thread: {thread_id}");
    println!("  {:<14} {:<11} {:<14} brief", "id", "role", "depends_on");
    for task in tasks {
        let depends = if task.depends_on.is_empty() {
            "-".to_string()
        } else {
            task.depends_on.join(",")
        };
        let brief = task
            .brief
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim();
        let brief: String = brief.chars().take(110).collect();
        println!(
            "  {:<14} {:<11} {:<14} {brief}",
            task.id, task.role, depends
        );
    }
    println!("  nothing was created, dispatched or stored.");
}

/// Bad usage discovered after clap has parsed: same wording style as clap, exit 2.
fn usage_exit(message: &str) -> ! {
    eprintln!("error: {message}");
    std::process::exit(2)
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
    // An abandoned run has no live task status to colour: the whole round died
    // with the process, so the subgraph itself carries the colour.
    if record.phase == "abandoned" {
        println!("  classDef abandoned {}", status_style("abandoned"));
        println!("  class round{round} abandoned");
    }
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
        "abandoned" => "fill:#6d4c41,color:#ffffff",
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

async fn status(limit: usize, stale: bool, usage: bool) -> Result<()> {
    let store = Store::open(&config::store_path()).await?;
    // A run whose process died never leaves its phase on its own, so close the
    // corpses before listing: the ledger must not show them as in-flight work.
    for id in store.sweep_stale(STALE_GRACE_MS).await? {
        eprintln!("[rorch] abandoned {id}: process died");
    }
    if usage {
        return print_usage(&store, limit).await;
    }
    let runs = if stale {
        store.abandoned_runs(limit).await?
    } else {
        store.list_runs(limit).await?
    };
    if runs.is_empty() {
        println!(
            "{}",
            if stale {
                "no abandoned runs"
            } else {
                "no runs yet"
            }
        );
        return Ok(());
    }
    for run in runs {
        let verdict = run.verdict.unwrap_or_else(|| "-".into());
        let error = run
            .error
            .filter(|e| !e.is_empty())
            .map(|e| format!(" · {}", e.chars().take(80).collect::<String>()))
            .unwrap_or_default();
        // `reported_cost` is the endpoint's own number, not a calculation. A
        // session brain exports none, so `0.000000` would claim a free run:
        // print the field only when the endpoint actually reported a cost.
        let cost = if run.reported_cost > 0.0 {
            format!(" reported_cost={:.6}", run.reported_cost)
        } else {
            String::new()
        };
        println!(
            "{}  {:<9} verdict={:<10} rounds={} output_tokens={}{cost}{error}",
            run.id, run.phase, verdict, run.rounds, run.output_tokens
        );
    }
    Ok(())
}

/// `status --usage`: stored spend per run and per verdict. Costs are only what
/// the endpoint reported; a blank cost is unknown, not zero.
async fn print_usage(store: &Store, limit: usize) -> Result<()> {
    let rows = store.usage_rows(limit).await?;
    if rows.is_empty() {
        println!("no runs yet");
        return Ok(());
    }
    println!(
        "{}",
        "USAGE (sums of stored results; a blank cost means the endpoint reported none)".bold()
    );
    println!(
        "  {:<14} {:<9} {:<10} {:>5} {:>7} {:>13}  cost",
        "run", "phase", "verdict", "tasks", "results", "output_tokens"
    );
    for row in &rows {
        println!(
            "  {:<14} {:<9} {:<10} {:>5} {:>7} {:>13}  {}",
            row.id,
            row.phase,
            verdict_label(&row.verdict),
            row.tasks,
            row.results,
            row.output_tokens,
            cost_cell(row.reported_cost)
        );
    }
    println!("{}", "  by verdict".bold());
    println!(
        "  {:<10} {:>4} {:>5} {:>7} {:>13}  cost",
        "verdict", "runs", "tasks", "results", "output_tokens"
    );
    let mut runs = 0;
    let mut tasks = 0;
    let mut results = 0;
    let mut tokens = 0;
    let mut cost = 0.0;
    for verdict in crate::store::sum_by_verdict(&rows) {
        runs += verdict.runs;
        tasks += verdict.tasks;
        results += verdict.results;
        tokens += verdict.output_tokens;
        cost += verdict.reported_cost;
        println!(
            "  {:<10} {:>4} {:>5} {:>7} {:>13}  {}",
            verdict_label(&verdict.verdict),
            verdict.runs,
            verdict.tasks,
            verdict.results,
            verdict.output_tokens,
            cost_cell(verdict.reported_cost)
        );
    }
    println!(
        "  {:<10} {:>4} {:>5} {:>7} {:>13}  {}",
        "total",
        runs,
        tasks,
        results,
        tokens,
        cost_cell(cost)
    );
    Ok(())
}

fn verdict_label(verdict: &Option<String>) -> &str {
    verdict.as_deref().unwrap_or("-")
}

fn cost_cell(cost: f64) -> String {
    if cost > 0.0 {
        format!("{cost:.6}")
    } else {
        "-".to_string()
    }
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
        "  · Verification: max {} round(s), after that the run ends as failed (--rounds N).",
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
    // `via = "session"` runs the brain as a child of the calling chat session and
    // never talks to `[llm] base_url`. Doctor has to respect that: resolving the
    // model or preflighting the endpoint here would send HTTP the run itself
    // never sends (and `model = ""` means "the session's own model", which no
    // /v1/models lookup can answer).
    let session_brain = cfg.via == "session";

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
    if session_brain {
        let model = cfg.model.trim();
        println!(
            "brain   session · {} · agent {}",
            if model.is_empty() || model == "auto" {
                "this session's model"
            } else {
                model
            },
            cfg.brain_agent
        );
    } else {
        println!("brain   {} · {}", cfg.via, cfg.model);
    }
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

    // Only the HTTP brain resolves a model over the wire; the session brain runs
    // on the calling session's model, so there is nothing to look up.
    if !session_brain {
        let model = brain::resolve_model(&cfg).await;
        println!("model   {} ({})", model.0, model.1);
    }

    let dir = state_dir();
    match writable_dir(&dir) {
        Ok(Some(true)) => println!("state   {} writable", dir.display()),
        // Absent state is normal before the first `run`; `doctor` stays read-only.
        Ok(Some(false)) => unreachable!("a non-writable dir is reported as an error"),
        Ok(None) => println!("state   {} missing", dir.display()),
        Err(err) => {
            let message = format!("state dir {} not writable: {err}", dir.display());
            println!("state   fail  {message}");
            failures.push(message);
        }
    }

    // Derive the ledger from the same resolved directory the `state` line used,
    // so the two lines cannot disagree about where the store lives.
    let store = config::store_path();
    let store = match store.file_name() {
        Some(name) => dir.join(name),
        None => store,
    };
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
        if session_brain {
            // The session brain needs a chat session to be a child of; that is the
            // whole preflight. No request leaves the machine.
            let parent = cfg.parent_session();
            if parent.is_empty() {
                let message = "OPENCODE_SESSION_ID is not set: via = \"session\" needs a chat \
                               session to run the brain in (export it, or set via = \"http\")"
                    .to_string();
                println!("deep    fail  {message}");
                failures.push(message);
            } else {
                println!("deep    ok · session {parent} (no HTTP preflight)");
            }
        } else {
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

/// The state dir, absolute whenever the process can name its CWD:
/// `RORCH_STORE`'s parent when set, otherwise `$HOME/.local/share/rorch`.
/// A relative `RORCH_STORE` keeps the base `config::store_path` uses — the CWD —
/// so `doctor` inspects the directory the run will actually write to.
fn state_dir() -> std::path::PathBuf {
    state_dir_from(
        std::env::var_os("RORCH_STORE").map(std::path::PathBuf::from),
        std::env::var_os("HOME").map(std::path::PathBuf::from),
    )
}

/// Pure core of [`state_dir`]. The two branches have different bases on purpose:
/// a relative store parent is CWD-relative (that is what the store itself is),
/// while `$HOME` is empty or relative in containers and `env -i` shells, so it is
/// only made absolute *after* joining `data_dir` — probing it against the CWD
/// first is what produced a `.local/share/rorch` in the caller's directory.
///
/// `std::path::absolute` does no filesystem access. Its fallback (a deleted CWD)
/// returns the path unchanged, so the result is absolute only when the CWD itself
/// is resolvable.
fn state_dir_from(
    store: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    let home = home
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(config::home);
    let absolute = |path: std::path::PathBuf| {
        if path.is_absolute() {
            path
        } else {
            std::path::absolute(&path).unwrap_or(path)
        }
    };
    match store.filter(|path| !path.as_os_str().is_empty()) {
        Some(store) => {
            let parent = match store.parent() {
                // No parent at all (a root path): the store *is* the directory base.
                None => store,
                // `runs.sqlite` has an empty parent, which means the CWD.
                Some(dir) if dir.as_os_str().is_empty() => std::path::PathBuf::from("."),
                Some(dir) => dir.to_path_buf(),
            };
            absolute(parent)
        }
        None => absolute(home.join(config::data_dir())),
    }
}

/// Read-only check: `Some(true)` when the directory exists and the caller may
/// write to it, `Some(false)` when it exists but cannot take state, `None` when
/// it is missing (including a directory that vanished between the `metadata` and
/// the probe). `doctor` never creates anything here — the first `run` owns that.
fn writable_dir(dir: &std::path::Path) -> std::io::Result<Option<bool>> {
    let meta = match std::fs::metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} exists but is not a directory",
            dir.display()
        )));
    }
    match dir_writable(dir)? {
        Some(true) => Ok(Some(true)),
        Some(false) => Err(std::io::Error::other("directory is not writable")),
        // The directory went away between `stat` and the probe: still missing.
        None => Ok(None),
    }
}

/// Whether the calling process may write into `dir`, per `access(2)` with
/// `W_OK`. `Permissions::readonly()` only reads the owner write bit, so a
/// root-owned 0755 state dir looked writable to an unprivileged caller; the
/// kernel answers for the real credentials instead. `None` means the probe found
/// no such path (it disappeared after the caller's `metadata`).
fn dir_writable(dir: &std::path::Path) -> std::io::Result<Option<bool>> {
    use std::os::unix::ffi::OsStrExt;

    let raw = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|err| std::io::Error::other(format!("path is not usable: {err}")))?;
    // SAFETY: `raw` is a non-null, NUL-terminated C string borrowed from `dir`,
    // which outlives this call; `access(2)` only reads it and takes no fd, so no
    // ownership or close is involved.
    let ok = unsafe { libc::access(raw.as_ptr(), libc::W_OK) } == 0;
    if ok {
        return Ok(Some(true));
    }
    let err = std::io::Error::last_os_error();
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => Ok(Some(false)),
        std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(err),
    }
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

    #[test]
    fn state_dir_is_absolute_even_with_a_relative_home() {
        let dir = state_dir_from(None, Some(PathBuf::from("relative-home")));
        assert!(dir.is_absolute(), "state dir stayed relative: {dir:?}");
        assert!(
            dir.ends_with("relative-home/.local/share/rorch"),
            "unexpected state dir: {dir:?}"
        );
    }

    #[test]
    fn state_dir_falls_back_to_the_passwd_home_when_home_is_empty() {
        let dir = state_dir_from(None, Some(PathBuf::from("")));
        assert!(dir.is_absolute(), "state dir stayed relative: {dir:?}");
        assert!(
            dir.ends_with(".local/share/rorch"),
            "unexpected state dir: {dir:?}"
        );
    }

    #[test]
    fn state_dir_uses_the_store_parent() {
        let dir = state_dir_from(
            Some(PathBuf::from("/srv/rorch/state/runs.sqlite")),
            Some(PathBuf::from("/home/tester")),
        );
        assert_eq!(dir, PathBuf::from("/srv/rorch/state"));
    }

    #[test]
    fn state_dir_resolves_a_relative_store_against_the_cwd_not_home() {
        let cwd = std::path::absolute(".").unwrap();
        for store in ["runs.sqlite", "./runs.sqlite"] {
            let dir = state_dir_from(
                Some(PathBuf::from(store)),
                Some(PathBuf::from("/home/tester")),
            );
            assert_eq!(dir, cwd, "{store} must resolve against the CWD: {dir:?}");
            assert!(
                !dir.starts_with("/home/tester"),
                "{store} leaked into $HOME: {dir:?}"
            );
        }
    }

    #[test]
    fn state_dir_treats_an_empty_store_as_unset() {
        // `config::store_path` filters an empty `RORCH_STORE`, so `doctor` must too.
        let dir = state_dir_from(Some(PathBuf::from("")), Some(PathBuf::from("/home/tester")));
        assert_eq!(dir, PathBuf::from("/home/tester/.local/share/rorch"));
    }

    #[test]
    fn writable_dir_keeps_missing_distinct_from_unusable() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(writable_dir(&tmp.path().join("absent")).unwrap(), None);
        assert_eq!(writable_dir(tmp.path()).unwrap(), Some(true));
        let file = tmp.path().join("plain-file");
        std::fs::write(&file, b"x").unwrap();
        assert!(writable_dir(&file).is_err(), "a file is not a state dir");
    }

    #[test]
    fn writable_dir_reports_a_vanished_directory_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("vanishing");
        std::fs::create_dir(&dir).unwrap();
        // The `metadata` in `writable_dir` succeeds, then the probe hits ENOENT.
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(writable_dir(&dir).unwrap(), None);
        assert_eq!(dir_writable(&dir).unwrap(), None);
    }

    #[test]
    fn writable_dir_rejects_a_directory_the_caller_cannot_write() {
        use std::os::unix::fs::PermissionsExt;

        // Root may write anywhere, so `access(W_OK)` cannot be exercised as root.
        // SAFETY: `geteuid` has no arguments and no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("read-only");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = writable_dir(&dir).expect_err("0555 must not report writable");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
    }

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

    #[test]
    fn a_report_fail_gets_its_own_exit_code_and_everything_else_stays_zero() {
        let mut state = RunState::new("r", "g", vec![]);
        assert_eq!(exit_code_for(&state), 0, "a run without a verdict exits 0");
        state.verdict = Some("pass".into());
        assert_eq!(exit_code_for(&state), 0);
        state.verdict = Some("fail".into());
        state.fail_kind = Some("work".into());
        assert_eq!(
            exit_code_for(&state),
            0,
            "a work fail keeps the documented 0"
        );
        state.fail_kind = Some("report".into());
        assert_eq!(exit_code_for(&state), REPORT_FAIL_EXIT);
        assert_eq!(REPORT_FAIL_EXIT, 3, "3 is unused: 0 ok, 1 infra, 2 usage");
    }
}
