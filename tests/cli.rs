//! CLI surface: version, help, graph, usage errors and `explain`.

use std::process::Command;

fn rorch() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rorch"))
}

#[test]
fn version_carries_the_binary_name() {
    let out = rorch().arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "rorch 2.0.2\n");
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
