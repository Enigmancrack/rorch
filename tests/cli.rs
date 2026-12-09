//! CLI surface: version, help, graph, usage errors and `explain`.

use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path as url_path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn rorch() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rorch"))
}

#[test]
fn version_carries_the_binary_name() {
    let out = rorch().arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("rorch {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn help_names_the_binary_and_lists_commands() {
    let out = rorch().arg("--help").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(
        text.contains("Orchestrate OpenCode agent sessions"),
        "{text}"
    );
    assert!(text.contains("Usage: rorch <COMMAND>"), "{text}");
    assert!(text.contains("audit"), "{text}");
    assert!(text.contains("resume"), "{text}");
    assert!(text.contains("prune"), "{text}");
}

#[test]
fn graph_prints_mermaid() {
    let out = rorch().arg("graph").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(text.contains("flowchart TD"));
    assert!(text.contains("synthesize --> verify"));
}

#[test]
fn unknown_subcommand_exits_two() {
    let out = rorch().arg("nope").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unrecognized subcommand"));
}

#[test]
fn explain_reports_the_effective_config_in_english() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        "[run]\nexecutor = \"tools\"\ntask_timeout = 60\nkeep_children = true\n",
    )
    .unwrap();

    let out = rorch()
        .arg("explain")
        .env("RORCH_CONFIG", &config)
        .env_remove("RORCH_MAX_ROUNDS")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("rorch — effective configuration"), "{text}");
    assert!(text.contains("Brain: http"), "{text}");
    assert!(text.contains("Workers: tools"), "{text}");
    assert!(
        text.contains("Verification: max 2 round(s)"),
        "explain must print the allowed number of rounds: {text}"
    );
    assert!(
        text.contains("Child sessions: kept after they finish"),
        "{text}"
    );
}

// The round budget is one value the flag, the config and `explain` all read:
// `--rounds N` writes `cfg.max_rounds`, and `explain` prints whatever the
// config resolved to.
#[test]
fn explain_reports_the_configured_round_budget() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "[run]\nmax_rounds = 5\n").unwrap();

    let out = rorch()
        .arg("explain")
        .env("RORCH_CONFIG", &config)
        .env_remove("RORCH_MAX_ROUNDS")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("Verification: max 5 round(s)"),
        "explain must print the configured budget: {text}"
    );
}

async fn seeded_store(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("runs.sqlite");
    let store = rorch::store::Store::open(&path).await.unwrap();
    store
        .upsert_run("abc123def456", "goal", &["crit".into()])
        .await
        .unwrap();
    store.set_phase("abc123def456", "dispatch").await.unwrap();
    store
        .save_tasks(
            "abc123def456",
            1,
            &[rorch::model::Task::work("t1", "researcher", "brief")],
        )
        .await
        .unwrap();
    store
        .set_task_status("abc123def456", 1, "t1", "done", Some("ses_1"))
        .await
        .unwrap();
    store
        .add_event("abc123def456", "plan", "info", None, "planning", None)
        .await
        .unwrap();
    store
        .add_event(
            "abc123def456",
            "wave",
            "info",
            Some("t1"),
            "dispatched",
            None,
        )
        .await
        .unwrap();
    path
}

#[tokio::test]
async fn trace_prints_the_timeline_and_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = seeded_store(dir.path()).await;
    let out = rorch()
        .args(["trace", "abc123def456"])
        .env("RORCH_STORE", &store_path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("phase dispatch"), "{text}");
    assert!(text.contains("planning"), "{text}");
    assert!(text.contains("dispatched [t1]"), "{text}");
    assert!(text.contains("t1"), "{text}");
    assert!(text.contains("done"), "{text}");
}

#[tokio::test]
async fn trace_json_is_machine_readable() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = seeded_store(dir.path()).await;
    let out = rorch()
        .args(["trace", "abc123def456", "--json"])
        .env("RORCH_STORE", &store_path)
        .output()
        .unwrap();
    assert!(out.status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("trace --json emits JSON");
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["phase"], "dispatch");
    assert_eq!(value["events"].as_array().unwrap().len(), 2);
    assert_eq!(value["tasks"][0]["status"], "done");
}

#[tokio::test]
async fn trace_json_cursor_returns_following_event_page() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = seeded_store(dir.path()).await;
    let first = rorch()
        .args(["trace", "abc123def456", "--json", "--limit", "1"])
        .env("RORCH_STORE", &store_path)
        .output()
        .unwrap();
    assert!(first.status.success());
    let first: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    let cursor = first["next_cursor"].as_i64().unwrap().to_string();

    let second = rorch()
        .args([
            "trace",
            "abc123def456",
            "--json",
            "--limit",
            "1",
            "--cursor",
            &cursor,
        ])
        .env("RORCH_STORE", &store_path)
        .output()
        .unwrap();
    assert!(second.status.success());
    let second: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(second["events"].as_array().unwrap().len(), 1);
    assert_eq!(second["events"][0]["message"], "dispatched");
    assert!(second["next_cursor"].is_null());
}

#[tokio::test]
async fn trace_rejects_zero_limit() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["trace", "abc123def456", "--limit", "0"])
        .env("RORCH_STORE", dir.path().join("empty.sqlite"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--limit"));
}

#[tokio::test]
async fn graph_with_run_shows_task_states() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = seeded_store(dir.path()).await;
    let out = rorch()
        .args(["graph", "--run", "abc123def456"])
        .env("RORCH_STORE", &store_path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("flowchart LR"), "{text}");
    assert!(text.contains("t_t1[\"t1 · researcher · done\"]"), "{text}");
    assert!(text.contains("classDef done"), "{text}");
}

#[tokio::test]
async fn trace_of_unknown_run_fails() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["trace", "nosuchrun"])
        .env("RORCH_STORE", dir.path().join("empty.sqlite"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));
}

#[test]
fn audit_lang_is_optional() {
    let out = rorch().args(["audit", "--help"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(
        text.contains("Usage: rorch audit [OPTIONS] <PATH>"),
        "{text}"
    );
    assert!(
        !text.contains("--lang <LANG>\n\n          [required]"),
        "{text}"
    );
}

#[test]
fn invalid_executor_is_rejected_before_any_run() {
    let out = rorch()
        .args(["run", "x", "--executor", "Bogus"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert!(text.contains("invalid value 'Bogus'"), "{text}");
}

#[test]
fn invalid_via_is_rejected_before_any_run() {
    let out = rorch()
        .args(["run", "x", "--via", "nope"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert!(text.contains("invalid value 'nope'"), "{text}");
}

#[test]
fn run_help_advertises_the_no_brain_flag() {
    let out = rorch().args(["run", "--help"]).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--no-brain"), "{text}");
    assert!(text.contains("--acceptance"), "{text}");
    assert!(text.contains("--executor"), "{text}");
}

fn scratch_config(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn numeric_flags_reject_zero_before_touching_anything() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("empty.sqlite");
    for args in [
        vec!["status", "--limit", "0"],
        vec!["logs", "--limit", "0"],
        vec!["prune", "--days", "0"],
    ] {
        let out = rorch()
            .args(&args)
            .env("RORCH_STORE", &store)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {text}");
        assert!(
            text.contains("must be greater than zero"),
            "{args:?}: {text}"
        );
    }
}

#[test]
fn doctor_fails_when_the_environment_is_broken() {
    let dir = tempfile::tempdir().unwrap();
    let config = scratch_config(
        dir.path(),
        "[brain]\nbase_url = \"http://127.0.0.1:1\"\nmodel = \"stub\"\n",
    );
    let out = rorch()
        .arg("doctor")
        .env("RORCH_CONFIG", &config)
        .env("RORCH_STORE", dir.path().join("runs.sqlite"))
        .env("PATH", "")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("doctor found"), "{text}");
    assert!(text.contains("opencode"), "{text}");
}

#[test]
fn strict_refuses_a_config_that_needed_repair() {
    let dir = tempfile::tempdir().unwrap();
    let config = scratch_config(dir.path(), "[run]\nmax_parallel = 999\ntask_timeout = 60\n");
    let out = rorch()
        .args(["run", "anything", "--strict", "--no-brain"])
        .env("RORCH_CONFIG", &config)
        .env("RORCH_STORE", dir.path().join("runs.sqlite"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("--strict"), "{text}");
    assert!(text.contains("max_parallel"), "{text}");
}

// --- run --plan / --dry-run / --no-verify ----------------------------------
//
// The binary is driven for real; everything it could touch is faked:
// * the brain is a wiremock OpenAI endpoint whose answer depends on the prompt,
// * workers are the `subagent` executor pointed at a shell script that prints a
//   deliverable (no OpenCode server, no model),
// * `[subagent] top_level = true` keeps the run session-less, so no API call is
//   made for workers at all.

fn stub_opencode(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("opencode-stub");
    std::fs::write(&path, "#!/bin/sh\nprintf 'stub worker deliverable\\n'\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn stub_config(dir: &Path, base_url: &str, executor: &str) -> std::path::PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "[run]\nexecutor = {executor:?}\nmax_rounds = 1\ntask_timeout = 60\n\
             [subagent]\ntop_level = true\n\
             [llm]\nbase_url = {base_url:?}\nmodel = \"stub\"\napi_key = \"test\"\n"
        ),
    )
    .unwrap();
    path
}

fn isolated(dir: &Path, config: &Path, api_url: &str, opencode: &Path) -> Command {
    let mut cmd = rorch();
    cmd.env("RORCH_CONFIG", config)
        .env("RORCH_STORE", dir.join("runs.sqlite"))
        .env("RORCH_BUS_DB", dir.join("bus.sqlite"))
        .env("RORCH_API_URL", api_url)
        .env("RORCH_OPENCODE_BIN", opencode)
        .env_remove("OPENCODE_SESSION_ID")
        .env_remove("RORCH_PARENT_SESSION")
        .env_remove("RORCH_BASE_URL")
        .env_remove("RORCH_MODEL")
        .env_remove("RORCH_EXECUTOR")
        .env_remove("RORCH_VIA")
        .env_remove("RORCH_API_PASSWORD")
        .env_remove("RORCH_LINK_PARENT")
        .env_remove("RORCH_WORKDIR");
    cmd
}

fn chat_reply(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{"message": {"role": "assistant", "content": content}}]
    }))
}

async fn request_bodies(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect()
}

const FILE_PLAN: &str = r#"{"tasks":[{"id":"t-file","role":"writer","brief":"write the deliverable","depends_on":[]}]}"#;

#[tokio::test]
async fn plan_file_uses_file_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, FILE_PLAN).unwrap();

    let brain = MockServer::start().await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Merge the worker outputs"))
        .respond_with(chat_reply("merged deliverable"))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Check the deliverable"))
        .respond_with(chat_reply(r#"{"verdict":"pass","issues":[]}"#))
        .mount(&brain)
        .await;

    let config = stub_config(dir.path(), &format!("{}/v1", brain.uri()), "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args(["run", "plan from a file", "-a", "the deliverable", "--plan"])
        .arg(&plan_path)
        .args(["--thread-id", "planfile1", "--json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    let value: Value = serde_json::from_slice(&out.stdout).expect("run --json emits JSON");
    let tasks = value["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{value}");
    assert_eq!(tasks[0]["id"], "t-file", "{value}");
    assert_eq!(tasks[0]["role"], "writer", "{value}");
    assert_eq!(tasks[0]["ok"], true, "{value}");
    assert_eq!(value["verdict"], "pass", "{value}");

    let bodies = request_bodies(&brain).await;
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("Check the deliverable")),
        "the brain never verified: {bodies:?}"
    );
    assert!(
        !bodies.iter().any(|body| body.contains("planning node")),
        "--plan still asked the brain to plan: {bodies:?}"
    );

    let store = rorch::store::Store::open(&dir.path().join("runs.sqlite"))
        .await
        .unwrap();
    let events = store.events("planfile1", 100).await.unwrap();
    assert!(
        events.iter().any(|event| event.contains("plan: file")),
        "no plan: file event: {events:?}"
    );
}

#[tokio::test]
async fn plan_file_no_brain_skips_llm() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, FILE_PLAN).unwrap();

    let brain = MockServer::start().await;
    let config = stub_config(dir.path(), &format!("{}/v1", brain.uri()), "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args(["run", "plan from a file", "--plan"])
        .arg(&plan_path)
        .args(["--no-brain", "--thread-id", "planfile2", "--json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    let value: Value = serde_json::from_slice(&out.stdout).expect("run --json emits JSON");
    assert_eq!(value["verdict"], "unverified", "{value}");
    assert_eq!(value["tasks"][0]["id"], "t-file", "{value}");
    assert!(
        request_bodies(&brain).await.is_empty(),
        "--plan --no-brain made an LLM call"
    );
}

#[tokio::test]
async fn plan_file_dry_run_prints_plan() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, FILE_PLAN).unwrap();

    let api = MockServer::start().await;
    let store_path = dir.path().join("runs.sqlite");
    let before = rorch::store::Store::open(&store_path)
        .await
        .unwrap()
        .list_runs(50)
        .await
        .unwrap()
        .len();

    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");
    let out = isolated(dir.path(), &config, &api.uri(), &opencode)
        .args(["run", "plan from a file", "--plan"])
        .arg(&plan_path)
        .args(["--dry-run", "--thread-id", "dryfile1"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    assert!(stdout.contains("PLAN (dry run)"), "{stdout}");
    assert!(stdout.contains("t-file"), "{stdout}");
    assert!(
        !stderr.contains("[rorch] run session"),
        "a dry run created a session: {stderr}"
    );
    assert!(
        api.received_requests().await.unwrap_or_default().is_empty(),
        "a dry run talked to the OpenCode API"
    );
    let after = rorch::store::Store::open(&store_path)
        .await
        .unwrap()
        .list_runs(50)
        .await
        .unwrap()
        .len();
    assert_eq!(before, after, "a dry run wrote a store row");
}

#[tokio::test]
async fn dry_run_prints_brain_plan() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());

    let api = MockServer::start().await;
    let brain = MockServer::start().await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("planning node"))
        .respond_with(chat_reply(
            r#"{"tasks":[{"id":"t-brain","role":"researcher","brief":"find facts","depends_on":[]}]}"#,
        ))
        .mount(&brain)
        .await;

    let store_path = dir.path().join("runs.sqlite");
    let before = rorch::store::Store::open(&store_path)
        .await
        .unwrap()
        .list_runs(50)
        .await
        .unwrap()
        .len();

    let config = stub_config(dir.path(), &format!("{}/v1", brain.uri()), "subagent");
    let out = isolated(dir.path(), &config, &api.uri(), &opencode)
        .args([
            "run",
            "plan in the brain",
            "-a",
            "facts",
            "--dry-run",
            "--thread-id",
            "drybrain1",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    assert!(stdout.contains("PLAN (dry run)"), "{stdout}");
    assert!(stdout.contains("t-brain"), "{stdout}");
    assert!(stdout.contains("researcher"), "{stdout}");
    assert!(
        !stderr.contains("[rorch] run session"),
        "a dry run created a session: {stderr}"
    );
    assert!(
        api.received_requests().await.unwrap_or_default().is_empty(),
        "a dry run talked to the OpenCode API"
    );
    let after = rorch::store::Store::open(&store_path)
        .await
        .unwrap()
        .list_runs(50)
        .await
        .unwrap()
        .len();
    assert_eq!(before, after, "a dry run wrote a store row");
}

#[tokio::test]
async fn no_brain_behaviour_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args([
            "run",
            "one local task",
            "--no-brain",
            "--thread-id",
            "nobrain1",
            "--json",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    let value: Value = serde_json::from_slice(&out.stdout).expect("run --json emits JSON");
    let tasks = value["tasks"].as_array().unwrap();
    assert_eq!(
        tasks.len(),
        1,
        "--no-brain must stay one local task: {value}"
    );
    assert_eq!(tasks[0]["id"], "t1", "{value}");
    assert_eq!(tasks[0]["role"], "coder", "{value}");
}

// The cheap lane is declared, not implied: `--no-brain` must say on stdout that
// one local writer runs and the operator owns acceptance, and it must spend its
// single round. `--strict` cannot be combined with it — there is no verdict to gate on.
#[tokio::test]
async fn no_brain_banner_declares_the_cheap_lane() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args([
            "run",
            "one local task",
            "--no-brain",
            "--thread-id",
            "nobrain2",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("local single-writer lane · verify = operator"),
        "missing cheap-lane banner: {stdout}"
    );
    assert!(
        stdout.contains("rounds: 1"),
        "the cheap lane must spend exactly one round: {stdout}"
    );
}

// `--strict` turns an unverified verdict into exit 2: the gate asked for a
// verdict the brain never produced.
#[tokio::test]
async fn strict_with_unverified_verdict_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let brain = MockServer::start().await;
    // Planning and synthesis answer normally; the verify call is refused with a
    // non-retryable 4xx, so the run ends `unverified` without a backoff wait.
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("planning node"))
        .respond_with(chat_reply(
            r#"{"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}"#,
        ))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Merge the worker outputs"))
        .respond_with(chat_reply("merged deliverable"))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Check the deliverable"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&brain)
        .await;

    let config = stub_config(dir.path(), &format!("{}/v1", brain.uri()), "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args([
            "run",
            "gate the verdict",
            "-a",
            "the deliverable",
            "--strict",
            "--thread-id",
            "strict1",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("--strict: the run ended unverified"),
        "{stderr}"
    );
}

#[test]
fn strict_with_no_brain_exits_2_without_dry_run() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args(["run", "strict cheap lane", "--strict", "--no-brain"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--strict"), "{stderr}");
    assert!(stderr.contains("--no-brain"), "{stderr}");
}

// The round budget is visible in the run banner and `--rounds N` overrides
// `[run] max_rounds` (the stub config pins it to 1).
#[tokio::test]
async fn banner_prints_the_round_budget_and_rounds_flag_wins() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());

    let brain = MockServer::start().await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("planning node"))
        .respond_with(chat_reply(
            r#"{"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}"#,
        ))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Merge the worker outputs"))
        .respond_with(chat_reply("merged deliverable"))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Check the deliverable"))
        .respond_with(chat_reply(r#"{"verdict":"pass","issues":[]}"#))
        .mount(&brain)
        .await;

    let config = stub_config(dir.path(), &format!("{}/v1", brain.uri()), "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args([
            "run",
            "budget the rounds",
            "-a",
            "the deliverable",
            "--rounds",
            "3",
            "--thread-id",
            "rounds1",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("rounds: 3"),
        "--rounds 3 must override [run] max_rounds = 1 in the banner: {stdout}"
    );
    assert!(
        !stdout.contains("local single-writer lane"),
        "only --no-brain declares the cheap lane: {stdout}"
    );
}

#[test]
fn rounds_outside_one_to_sixty_four_exits_2() {
    for value in ["0", "65", "many"] {
        let out = rorch()
            .args(["run", "bad budget", "--rounds", value])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{value}: {stderr}");
        assert!(stderr.contains("--rounds"), "{value}: {stderr}");
    }
}

#[tokio::test]
async fn no_verify_skips_verify_call() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());

    let brain = MockServer::start().await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("planning node"))
        .respond_with(chat_reply(
            r#"{"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}"#,
        ))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Merge the worker outputs"))
        .respond_with(chat_reply("merged deliverable"))
        .mount(&brain)
        .await;
    Mock::given(method("POST"))
        .and(url_path("/v1/chat/completions"))
        .and(body_string_contains("Check the deliverable"))
        .respond_with(chat_reply(r#"{"verdict":"pass","issues":[]}"#))
        .mount(&brain)
        .await;

    let config = stub_config(dir.path(), &format!("{}/v1", brain.uri()), "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args([
            "run",
            "skip the verdict",
            "-a",
            "the deliverable",
            "--no-verify",
            "--thread-id",
            "noverify1",
            "--json",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    let value: Value = serde_json::from_slice(&out.stdout).expect("run --json emits JSON");
    assert_eq!(value["verdict"], "unverified", "{value}");
    assert!(
        stderr.contains(
            "WARN verification skipped by --no-verify: acceptance is left to the operator."
        ),
        "missing WARN on stderr: {stderr}"
    );
    let bodies = request_bodies(&brain).await;
    assert!(
        !bodies
            .iter()
            .any(|body| body.contains("Check the deliverable")),
        "--no-verify still called the brain to verify: {bodies:?}"
    );
}

// `--strict` rejects an unverified run and `--no-verify` guarantees one, so the pair is a
// usage error: clap must reject it before any config, store or brain is touched.
#[test]
fn strict_no_verify_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args([
            "run",
            "strict and no-verify",
            "-a",
            "the deliverable",
            "--no-verify",
            "--strict",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{stderr}");
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("cannot be used with"), "{stderr}");
    assert!(stderr.contains("--no-verify"), "{stderr}");
    assert!(stderr.contains("--strict"), "{stderr}");
}

#[test]
fn plan_file_invalid_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");

    let missing = dir.path().join("missing-plan.json");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args(["run", "plan from a missing file", "--plan"])
        .arg(&missing)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("cannot read the plan file"), "{stderr}");

    let invalid = dir.path().join("invalid-plan.json");
    std::fs::write(
        &invalid,
        r#"{"tasks":[{"id":"t1","role":"captain","brief":"x","depends_on":[]}]}"#,
    )
    .unwrap();
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args(["run", "plan from an invalid file", "--plan"])
        .arg(&invalid)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("unsupported role"), "{stderr}");
    assert!(stderr.contains("captain"), "{stderr}");
}

#[test]
fn dry_run_no_brain_without_plan_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let opencode = stub_opencode(dir.path());
    let config = stub_config(dir.path(), "http://127.0.0.1:1/v1", "subagent");
    let out = isolated(dir.path(), &config, "http://127.0.0.1:1", &opencode)
        .args(["run", "nothing to plan", "--dry-run", "--no-brain"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("nothing to plan"), "{stderr}");
}

// --- doctor with via = "session" -------------------------------------------
//
// `[llm] via = "session"` runs the brain inside the calling chat session. Doctor
// used to resolve the model and preflight the endpoint anyway, so it reported
// "Model auto not available"/"HTTP 400" on a configuration the run never sends.
// The regression test points `[llm] base_url` at a listener that counts every
// accepted connection: a clean `doctor --deep` must accept zero.

/// A listener standing in for the brain endpoint. It never answers: it only
/// counts the TCP connections a `doctor` run makes to it.
struct BrainProbe {
    url: String,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl BrainProbe {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind brain probe");
        listener
            .set_nonblocking(true)
            .expect("brain probe non-blocking");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let counted = Arc::clone(&connections);
        let halted = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !halted.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        counted.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            connections,
            stop,
            thread: Some(thread),
        }
    }

    /// Drain anything still queued and stop counting.
    fn accepted(&mut self) -> usize {
        std::thread::sleep(Duration::from_millis(100));
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("brain probe thread");
        }
        self.connections.load(Ordering::SeqCst)
    }
}

fn session_doctor(dir: &Path, brain: &BrainProbe, api_url: &str) -> Command {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("bin");
    std::fs::create_dir_all(&path).unwrap();
    // `doctor` only looks the binary up on PATH; the stub is never executed.
    let opencode = path.join("opencode");
    std::fs::write(&opencode, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

    // The service file is faked as well: it is read before RORCH_API_URL is
    // consulted, and the real one would drag a live server into the test.
    let service_dir = dir.join(".local/state/opencode");
    std::fs::create_dir_all(&service_dir).unwrap();
    let service = service_dir.join("service.json");
    std::fs::write(
        &service,
        format!("{{\"url\": {api_url:?}, \"password\": \"test\", \"pid\": 1}}"),
    )
    .unwrap();

    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[llm]\nvia = \"session\"\nbase_url = \"{}/v1\"\nmodel = \"\"\n\
             [run]\nexecutor = \"session\"\ntask_timeout = 60\n",
            brain.url
        ),
    )
    .unwrap();

    let mut cmd = rorch();
    cmd.args(["doctor", "--deep"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("RORCH_CONFIG", &config)
        .env("RORCH_STORE", dir.join("runs.sqlite"))
        .env("RORCH_SERVICE", &service)
        .env("RORCH_API_URL", api_url)
        .env("PATH", &path)
        .env_remove("OPENCODE_SESSION_ID")
        .env_remove("RORCH_PARENT_SESSION")
        .env_remove("RORCH_VIA")
        .env_remove("RORCH_MODEL")
        .env_remove("RORCH_BASE_URL")
        .env_remove("RORCH_API_PASSWORD")
        .env_remove("RORCH_TOP_LEVEL");
    cmd
}

async fn session_doctor_api() -> MockServer {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(url_path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&api)
        .await;
    api
}

// A probe that never counts would make the zero-connection assertion vacuous.
#[test]
fn brain_probe_counts_a_connection() {
    let mut brain = BrainProbe::start();
    let addr = brain.url.trim_start_matches("http://").to_string();
    std::net::TcpStream::connect(&addr).expect("connect to the brain probe");
    assert_eq!(brain.accepted(), 1, "the brain probe missed a connection");
}

#[tokio::test]
async fn doctor_with_session_brain_never_calls_http() {
    let dir = tempfile::tempdir().unwrap();
    let mut brain = BrainProbe::start();
    let api = session_doctor_api().await;

    let out = session_doctor(dir.path(), &brain, &api.uri())
        .env("OPENCODE_SESSION_ID", "ses_test")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("brain   session ·"), "{stdout}");
    for banned in ["Model auto not available", "HTTP 400", "unresolved"] {
        assert!(!stdout.contains(banned), "{banned} in: {stdout}");
        assert!(!stderr.contains(banned), "{banned} in: {stderr}");
    }
    assert_eq!(brain.accepted(), 0, "doctor talked to the brain endpoint");
}

#[tokio::test]
async fn doctor_with_session_brain_names_the_missing_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut brain = BrainProbe::start();
    let api = session_doctor_api().await;

    let out = session_doctor(dir.path(), &brain, &api.uri())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.contains("OPENCODE_SESSION_ID"), "{stderr}");
    assert_eq!(brain.accepted(), 0, "doctor talked to the brain endpoint");
}

// Observed on 2.5.0: `cd /tmp && rorch doctor` printed a relative `.local/share/rorch`
// and created it in /tmp. The state dir must be resolved against `$HOME` (absolute),
// doctor must stay read-only and it must never touch the CWD it was started from.
#[tokio::test]
async fn doctor_from_empty_cwd_creates_nothing() {
    use std::os::unix::fs::PermissionsExt;

    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = session_doctor_api().await;

    // Everything doctor needs lives under HOME, never under the CWD.
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let opencode = bin.join("opencode");
    std::fs::write(&opencode, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

    let service_dir = home.path().join(".local/state/opencode");
    std::fs::create_dir_all(&service_dir).unwrap();
    let service = service_dir.join("service.json");
    std::fs::write(
        &service,
        format!(
            "{{\"url\": {:?}, \"password\": \"test\", \"pid\": 1}}",
            api.uri()
        ),
    )
    .unwrap();

    let config = home.path().join("config.toml");
    std::fs::write(
        &config,
        "[llm]\nvia = \"session\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"\"\n\
         [run]\nexecutor = \"session\"\ntask_timeout = 60\n",
    )
    .unwrap();

    let out = rorch()
        .args(["doctor"])
        .current_dir(cwd.path())
        .env("HOME", home.path())
        .env("RORCH_CONFIG", &config)
        .env("RORCH_SERVICE", &service)
        .env("PATH", &bin)
        .env("OPENCODE_SESSION_ID", "ses_test")
        .env_remove("RORCH_STORE")
        .env_remove("RORCH_BUS_DB")
        .env_remove("RORCH_API_URL")
        .env_remove("RORCH_BASE_URL")
        .env_remove("RORCH_MODEL")
        .env_remove("RORCH_VIA")
        .env_remove("RORCH_API_PASSWORD")
        .env_remove("RORCH_OPENCODE_BIN")
        .env_remove("RORCH_PARENT_SESSION")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {stderr}");

    let line = stdout
        .lines()
        .find(|line| line.starts_with("state   "))
        .unwrap_or_else(|| panic!("doctor printed no state line: {stdout}"));
    let state = Path::new(
        line.split_whitespace()
            .nth(1)
            .unwrap_or_else(|| panic!("no path in the state line: {line}")),
    );
    assert!(state.is_absolute(), "state path is relative: {state:?}");
    assert!(
        state.starts_with(home.path()),
        "state path {state:?} escapes $HOME {:?}",
        home.path()
    );
    assert_eq!(
        std::fs::read_dir(cwd.path()).unwrap().count(),
        0,
        "doctor left files in the working directory: {stdout}"
    );
}

/// Every file under `root`, sorted, as paths relative to `root` (symlinks not followed).
fn tree(root: &Path) -> Vec<std::path::PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            out.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
            if path.is_dir() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

// A *relative* `$HOME` (e.g. `cd /tmp/x && HOME=relhome rorch doctor`) must never leak into
// doctor's output as a relative path: the state dir is resolved absolute, and doctor stays
// read-only, so nothing appears outside the relative home either way.
#[tokio::test]
async fn doctor_with_a_relative_home_reports_an_absolute_state_dir() {
    use std::os::unix::fs::PermissionsExt;

    let cwd = tempfile::tempdir().unwrap();
    let api = session_doctor_api().await;

    // `home` is the absolute path of the directory the relative `$HOME=relhome` names.
    let home = cwd.path().join("relhome");
    std::fs::create_dir_all(&home).unwrap();

    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let opencode = bin.join("opencode");
    std::fs::write(&opencode, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

    let service_dir = home.join(".local/state/opencode");
    std::fs::create_dir_all(&service_dir).unwrap();
    let service = service_dir.join("service.json");
    std::fs::write(
        &service,
        format!(
            "{{\"url\": {:?}, \"password\": \"test\", \"pid\": 1}}",
            api.uri()
        ),
    )
    .unwrap();

    let config_dir = home.join(".config/rorch");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = config_dir.join("config.toml");
    std::fs::write(
        &config,
        "[llm]\nvia = \"session\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"\"\n\
         [run]\nexecutor = \"session\"\ntask_timeout = 60\n",
    )
    .unwrap();

    let before = tree(&home);

    let out = rorch()
        .args(["doctor"])
        .current_dir(cwd.path())
        .env("HOME", "relhome")
        .env("RORCH_CONFIG", &config)
        .env("RORCH_SERVICE", &service)
        .env("PATH", &bin)
        .env("OPENCODE_SESSION_ID", "ses_test")
        .env_remove("RORCH_STORE")
        .env_remove("RORCH_BUS_DB")
        .env_remove("RORCH_API_URL")
        .env_remove("RORCH_BASE_URL")
        .env_remove("RORCH_MODEL")
        .env_remove("RORCH_VIA")
        .env_remove("RORCH_API_PASSWORD")
        .env_remove("RORCH_OPENCODE_BIN")
        .env_remove("RORCH_PARENT_SESSION")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "doctor failed with a relative $HOME: stdout: {stdout}\nstderr: {stderr}"
    );

    let line = stdout
        .lines()
        .find(|line| line.starts_with("state   "))
        .unwrap_or_else(|| panic!("doctor printed no state line: {stdout}"));
    let state = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("no path in the state line: {line}"));
    assert!(
        state.starts_with('/'),
        "state path is not absolute: {state:?} (state line: {line:?})"
    );
    assert!(
        Path::new(state).starts_with(&home),
        "state path {state:?} does not resolve under the relative $HOME {home:?}"
    );
    assert!(
        state.ends_with(".local/share/rorch"),
        "state path {state:?} is not $HOME/.local/share/rorch"
    );

    // Read-only and self-contained: no new file anywhere, inside or outside the home.
    assert_eq!(
        tree(&home),
        before,
        "doctor created or removed files under the relative $HOME: {stdout}"
    );
    assert!(
        !home.join(".local/share/rorch").exists(),
        "doctor created the state dir: {stdout}"
    );
    let cwd_entries: Vec<_> = std::fs::read_dir(cwd.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(
        cwd_entries,
        vec![std::ffi::OsString::from("relhome")],
        "doctor created files next to the relative $HOME: {stdout}"
    );
}

// --- doctor: RORCH_STORE resolution -----------------------------------------
//
// `state_dir_from` used to join *every* store path onto `$HOME`, so a relative
// `RORCH_STORE` reported (and probed) a directory under `$HOME` while the ledger
// was opened from the CWD — a store under the CWD was called unwritable, and a
// plain file `$HOME/runs.sqlite` made doctor claim the state dir was not a
// directory. Doctor must resolve a relative store against the CWD, derive the
// ledger from that same directory, and stay silent about `$HOME`.

/// A `doctor` whose only possible failure is the state/ledger path: a session
/// brain (no model lookup over the wire), a reachable server, `opencode` on PATH.
fn store_doctor(cwd: &Path, home: &Path, api_url: &str, store: &str) -> Command {
    store_doctor_with(
        Path::new(env!("CARGO_BIN_EXE_rorch")),
        cwd,
        home,
        api_url,
        store,
    )
}

/// `store_doctor` with an explicit binary, so the one test that has to answer as
/// an unprivileged caller can point at a copy the caller may execute.
fn store_doctor_with(
    binary: &Path,
    cwd: &Path,
    home: &Path,
    api_url: &str,
    store: &str,
) -> Command {
    use std::os::unix::fs::PermissionsExt;

    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let opencode = bin.join("opencode");
    std::fs::write(&opencode, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

    let service_dir = home.join(".local/state/opencode");
    std::fs::create_dir_all(&service_dir).unwrap();
    let service = service_dir.join("service.json");
    std::fs::write(
        &service,
        format!("{{\"url\": {api_url:?}, \"password\": \"test\", \"pid\": 1}}"),
    )
    .unwrap();

    let config = home.join("config.toml");
    std::fs::write(
        &config,
        "[llm]\nvia = \"session\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"\"\n\
         [run]\nexecutor = \"session\"\ntask_timeout = 60\n",
    )
    .unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(binary);
    cmd.arg("doctor")
        .current_dir(cwd)
        .env("HOME", home)
        .env("RORCH_CONFIG", &config)
        .env("RORCH_STORE", store)
        .env("RORCH_SERVICE", &service)
        .env("RORCH_API_URL", api_url)
        .env("PATH", &path)
        .env_remove("OPENCODE_SESSION_ID")
        .env_remove("RORCH_PARENT_SESSION")
        .env_remove("RORCH_VIA")
        .env_remove("RORCH_MODEL")
        .env_remove("RORCH_BASE_URL")
        .env_remove("RORCH_API_PASSWORD")
        .env_remove("RORCH_TOP_LEVEL");
    cmd
}

/// The path printed on the `state`/`ledger` line of doctor's output.
fn printed_path<'a>(stdout: &'a str, prefix: &str) -> &'a str {
    let line = stdout
        .lines()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("doctor printed no `{}` line: {stdout}", prefix.trim()));
    line.split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("no path in the line {line:?}"))
}

#[tokio::test]
async fn doctor_resolves_a_dot_relative_store_against_the_cwd() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = session_doctor_api().await;

    // A decoy under $HOME: nothing doctor prints may point at it.
    std::fs::write(home.path().join("runs.sqlite"), b"decoy").unwrap();

    let out = store_doctor(&cwd, home.path(), &api.uri().to_string(), "./runs.sqlite")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "doctor failed on a writable relative store: stdout: {stdout}\nstderr: {stderr}"
    );

    let cwd = std::fs::canonicalize(&cwd).unwrap();
    let state = Path::new(printed_path(&stdout, "state   "));
    assert_eq!(
        state, cwd,
        "`RORCH_STORE=./runs.sqlite` did not resolve to the CWD: {stdout}"
    );
    assert!(
        !state.starts_with(std::fs::canonicalize(home.path()).unwrap()),
        "the state dir leaked into $HOME: {stdout}"
    );
    let ledger = Path::new(printed_path(&stdout, "ledger  "));
    assert_eq!(
        ledger,
        cwd.join("runs.sqlite"),
        "the ledger is not derived from the state dir: {stdout}"
    );
}

#[tokio::test]
async fn doctor_does_not_mistake_a_file_in_home_for_the_state_dir() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = session_doctor_api().await;

    // `runs.sqlite` has no parent component: it is the CWD's file, never $HOME's.
    std::fs::write(home.path().join("runs.sqlite"), b"not a directory").unwrap();

    let out = store_doctor(&cwd, home.path(), &api.uri().to_string(), "runs.sqlite")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "doctor failed on `RORCH_STORE=runs.sqlite`: stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains("not a directory") && !stderr.contains("not a directory"),
        "doctor called a plain relative store a non-directory: stdout: {stdout}\nstderr: {stderr}"
    );

    let cwd = std::fs::canonicalize(&cwd).unwrap();
    assert_eq!(
        Path::new(printed_path(&stdout, "state   ")),
        cwd,
        "`RORCH_STORE=runs.sqlite` did not resolve to the CWD: {stdout}"
    );
    assert_eq!(
        Path::new(printed_path(&stdout, "ledger  ")),
        cwd.join("runs.sqlite"),
        "the ledger does not follow the state dir: {stdout}"
    );
}

#[tokio::test]
async fn doctor_fails_a_state_dir_the_caller_cannot_write() {
    use std::os::unix::fs::PermissionsExt;

    // Root may write anywhere, so `access(W_OK)` cannot be exercised as root.
    // SAFETY: `geteuid` has no arguments and no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let state_dir = root.path().join("state");
    std::fs::create_dir(&state_dir).unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = session_doctor_api().await;

    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let store = state_dir.join("runs.sqlite");
    let out = store_doctor(
        root.path(),
        home.path(),
        &api.uri().to_string(),
        &store.to_string_lossy(),
    )
    .output()
    .unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(1),
        "a caller-owned 0555 state dir passed doctor: stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("not writable"),
        "doctor printed no not-writable state line: {stdout}"
    );
    assert!(
        stderr.contains("not writable") && stderr.contains("doctor found 1 problem(s)"),
        "the not-writable dir is not the one reported problem: {stderr}"
    );
}

/// The bug the old probe hid: `Permissions::readonly()` only reads the owner
/// write bit, so a root-owned 0755 state dir was "writable" to `enigma` and the
/// run died on the first `Store::open`. A caller-owned 0555 directory cannot
/// show that difference — there the owner bit already answers "not writable" —
/// so the fixture is a directory the caller may read but not write while it is
/// **not** the caller's own: `/` (root:root 0755) reached via
/// `RORCH_STORE=/runs.sqlite`.
#[tokio::test]
async fn doctor_rejects_a_root_owned_0755_state_dir_for_an_unprivileged_caller() {
    use std::os::unix::fs::PermissionsExt;

    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = session_doctor_api().await;
    let store = "/runs.sqlite";

    // SAFETY: `geteuid` takes no argument and has no preconditions.
    let mut cmd = if unsafe { libc::geteuid() } == 0 {
        // Root ignores ownership bits, so `access(W_OK)` answers "yes" and this
        // assertion would be vacuous. Probe as `nobody` instead of returning
        // early: a root CI image still has to fail if the mode-bit check comes
        // back.
        use std::os::unix::process::CommandExt;

        let bin = home.path().join("bin/rorch-as-nobody");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_rorch"), &bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // `tempfile` hands out 0700; `nobody` has to reach the config, the fake
        // `service.json` and the binary underneath it.
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cmd = store_doctor_with(
            &bin,
            home.path(),
            home.path(),
            &api.uri().to_string(),
            store,
        );
        cmd.uid(65534).gid(65534);
        cmd
    } else {
        store_doctor(cwd.path(), home.path(), &api.uri().to_string(), store)
    };

    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(1),
        "doctor blessed a root-owned 0755 state dir: stdout: {stdout}\nstderr: {stderr}"
    );
    // The message, not only the exit code: `Permissions::readonly()` reads the
    // owner bit of `/` and finds it set, so a passing run has to name `/` as
    // the directory the kernel refused.
    assert!(
        stdout.contains("state dir / not writable"),
        "doctor did not report `/` as a not-writable state dir: {stdout}"
    );
    assert!(
        stderr.contains("not writable"),
        "the failure was not the writability probe: {stderr}"
    );
}

// --- status: honest usage, sweep of dead runs ------------------------------

fn result_of(task: &str, tokens: i64, cost: f64) -> rorch::model::TaskResult {
    rorch::model::TaskResult {
        task_id: task.into(),
        role: "coder".into(),
        output: "done".into(),
        ok: true,
        tokens,
        cost,
        ..Default::default()
    }
}

/// `via = "session"` exports cost 0, so `reported_cost=0.000000` would claim a
/// free run. Tokens, however, are always known and must always print.
#[tokio::test]
async fn status_prints_tokens_and_only_a_cost_the_endpoint_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let store = rorch::store::Store::open(&path).await.unwrap();
        store.upsert_run("runcost", "goal", &[]).await.unwrap();
        store.set_phase("runcost", "done").await.unwrap();
        store
            .save_result("runcost", &result_of("t1", 500, 0.125))
            .await
            .unwrap();
        store
            .set_outcome("runcost", Some("pass"), 1, 0, None)
            .await
            .unwrap();

        store.upsert_run("runsession", "goal", &[]).await.unwrap();
        store.set_phase("runsession", "done").await.unwrap();
        store
            .save_result("runsession", &result_of("t1", 700, 0.0))
            .await
            .unwrap();
        store
            .set_outcome("runsession", Some("unverified"), 1, 0, None)
            .await
            .unwrap();
    }
    let out = rorch()
        .arg("status")
        .env("RORCH_STORE", &path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = |id: &str| {
        text.lines()
            .find(|line| line.starts_with(id))
            .unwrap_or_else(|| panic!("no row for {id} in:\n{text}"))
            .to_string()
    };
    let cost = line("runcost");
    assert!(cost.contains("output_tokens=500"), "{cost}");
    assert!(cost.contains("reported_cost=0.125000"), "{cost}");

    let session = line("runsession");
    assert!(session.contains("output_tokens=700"), "{session}");
    assert!(
        !session.contains("reported_cost"),
        "a run with no reported cost must not print one: {session}"
    );
    assert!(
        !text.contains("reported_cost=0.000000"),
        "cost 0 is unknown, not free:\n{text}"
    );
}

/// `status --usage` must add up to the same totals the per-run view shows, and a
/// retry must count as a result row, not as a second task.
#[tokio::test]
async fn status_usage_rolls_up_tokens_per_run_and_per_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let store = rorch::store::Store::open(&path).await.unwrap();
        store.upsert_run("usagepass", "goal", &[]).await.unwrap();
        store
            .save_tasks(
                "usagepass",
                0,
                &[
                    rorch::model::Task::work("t1", "coder", "one"),
                    rorch::model::Task::work("t2", "coder", "two"),
                ],
            )
            .await
            .unwrap();
        for (task, tokens) in [("t1", 100), ("t2", 50), ("t1", 25)] {
            store
                .save_result("usagepass", &result_of(task, tokens, 0.0))
                .await
                .unwrap();
        }
        store.set_phase("usagepass", "done").await.unwrap();
        store
            .set_outcome("usagepass", Some("pass"), 1, 0, None)
            .await
            .unwrap();

        store
            .upsert_run("usageunverified", "goal", &[])
            .await
            .unwrap();
        store
            .save_tasks(
                "usageunverified",
                0,
                &[rorch::model::Task::work("t1", "coder", "one")],
            )
            .await
            .unwrap();
        store
            .save_result("usageunverified", &result_of("t1", 40, 0.0))
            .await
            .unwrap();
        store.set_phase("usageunverified", "done").await.unwrap();
        store
            .set_outcome("usageunverified", Some("unverified"), 1, 0, None)
            .await
            .unwrap();
    }
    let out = rorch()
        .args(["status", "--usage"])
        .env("RORCH_STORE", &path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains(
            "USAGE (sums of stored results; a blank cost means the endpoint reported none)"
        ),
        "{text}"
    );
    let row = |id: &str| {
        text.lines()
            .find(|line| line.trim_start().starts_with(id))
            .unwrap_or_else(|| panic!("no row for {id} in:\n{text}"))
            .to_string()
    };
    let pass = row("usagepass");
    assert!(pass.contains("175"), "{pass}");
    assert!(pass.trim_end().ends_with('-'), "cost cell: {pass}");
    assert!(row("usageunverified").contains("40"), "{text}");

    assert!(text.contains("by verdict"), "{text}");
    let total = text
        .lines()
        .find(|line| line.trim_start().starts_with("total"))
        .expect("total row");
    // runs, tasks, results, tokens — a retry is a result, not a task.
    let cells: Vec<&str> = total.split_whitespace().collect();
    assert_eq!(cells[1], "2", "{total}");
    assert_eq!(cells[2], "3", "{total}");
    assert_eq!(cells[3], "4", "{total}");
    assert_eq!(cells[4], "215", "{total}");
}

/// The flag pair changes what the subcommand means, so it must not be accepted
/// together.
#[test]
fn status_usage_conflicts_with_stale() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["status", "--usage", "--stale"])
        .env("RORCH_STORE", dir.path().join("runs.sqlite"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be used with"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `status` closes out corpses before listing: a run stuck in `dispatch` since a
/// killed process must read as `abandoned`, and the run next to it that
/// heartbeat a minute ago must stay live.
#[tokio::test]
async fn status_sweeps_a_dead_run_and_spares_a_live_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let store = rorch::store::Store::open(&path).await.unwrap();
        for id in ["deadrun", "liverun"] {
            store.upsert_run(id, "goal", &[]).await.unwrap();
            store.set_phase(id, "dispatch").await.unwrap();
            store
                .save_tasks(id, 0, &[rorch::model::Task::work("t1", "coder", "work")])
                .await
                .unwrap();
        }
        // A run that already reached a verdict is terminal, however old it is:
        // the sweep must not resurrect it as `abandoned`.
        store.upsert_run("finished", "goal", &[]).await.unwrap();
        store.set_phase("finished", "done").await.unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE runs SET updated_at = updated_at - 7200000 WHERE id IN ('deadrun', 'finished')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET updated_at = updated_at - 60000 WHERE id = 'liverun'",
            [],
        )
        .unwrap();
    }
    let out = rorch()
        .arg("status")
        .env("RORCH_STORE", &path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("[rorch] abandoned deadrun: process died"),
        "the run must be reported when the sweep closes it: {err}"
    );
    let dead = text
        .lines()
        .find(|line| line.starts_with("deadrun"))
        .expect("dead run row");
    assert!(dead.contains("abandoned"), "{dead}");
    assert!(dead.contains("process died"), "{dead}");
    let live = text
        .lines()
        .find(|line| line.starts_with("liverun"))
        .expect("live run row");
    assert!(live.contains("dispatch"), "{live}");
    let finished = text
        .lines()
        .find(|line| line.starts_with("finished"))
        .expect("finished run row");
    assert!(
        finished.contains("done"),
        "a run with a verdict is never swept: {finished}"
    );

    let store = rorch::store::Store::open(&path).await.unwrap();
    assert_eq!(
        store.load_run("deadrun").await.unwrap().unwrap().phase,
        "abandoned"
    );
    assert_eq!(
        store.load_run("liverun").await.unwrap().unwrap().phase,
        "dispatch"
    );
    assert_eq!(
        store.load_run("finished").await.unwrap().unwrap().phase,
        "done"
    );
}

/// An empty ledger is not an error and must not print a header with no rows
/// under it: `status --usage` says exactly what the plain view says.
#[test]
fn status_usage_on_an_empty_ledger_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["status", "--usage"])
        .env("RORCH_STORE", dir.path().join("runs.sqlite"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.trim(), "no runs yet", "{text}");
    assert!(!text.contains("by verdict"), "{text}");
}

/// `status --usage` must sweep like the plain view does: a run whose process
/// died is listed as `abandoned` with its stored tokens intact, not as live work.
#[tokio::test]
async fn status_usage_sweeps_a_dead_run_before_listing_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let store = rorch::store::Store::open(&path).await.unwrap();
        store.upsert_run("corpse", "goal", &[]).await.unwrap();
        store.set_phase("corpse", "dispatch").await.unwrap();
        store
            .save_tasks(
                "corpse",
                0,
                &[rorch::model::Task::work("t1", "coder", "work")],
            )
            .await
            .unwrap();
        store
            .save_result("corpse", &result_of("t1", 700, 0.0))
            .await
            .unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE runs SET updated_at = updated_at - 7200000 WHERE id = 'corpse'",
            [],
        )
        .unwrap();
    }
    let out = rorch()
        .args(["status", "--usage"])
        .env("RORCH_STORE", &path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("abandoned corpse"),
        "the sweep must report what it closed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let row = text
        .lines()
        .find(|line| line.trim_start().starts_with("corpse"))
        .unwrap_or_else(|| panic!("no row for corpse in:\n{text}"));
    assert!(row.contains("abandoned"), "{row}");
    assert!(row.contains("700"), "tokens survive the sweep: {row}");

    let store = rorch::store::Store::open(&path).await.unwrap();
    assert_eq!(
        store.load_run("corpse").await.unwrap().unwrap().phase,
        "abandoned"
    );
}
