//! CLI surface: version, help, graph, usage errors and `explain`.

use std::process::Command;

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
        text.contains("Child sessions: kept after they finish"),
        "{text}"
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
