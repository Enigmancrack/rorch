//! `rorch mcpfs`: argument surface and state handling without FUSE.

use std::process::Command;

fn rorch() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rorch"))
}

#[test]
fn help_lists_the_mcpfs_command() {
    let out = rorch().arg("--help").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("mcpfs"), "{text}");
}

#[test]
fn status_reports_not_mounted_without_state() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["mcpfs", "status"])
        .env("RORCH_MCPFS_HOME", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("not mounted"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn status_json_reports_false() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["mcpfs", "status", "--json"])
        .env("RORCH_MCPFS_HOME", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("\"mounted\":false"), "{text}");
}

#[test]
fn mount_fails_cleanly_when_the_opencode_config_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-opencode.json");
    let binary = dir.path().join("mcpfs-fusefs");
    std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
    let out = rorch()
        .args(["mcpfs", "mount", "--binary"])
        .arg(&binary)
        .env("RORCH_MCPFS_HOME", dir.path())
        .env("RORCH_OPENCODE_CONFIG", &missing)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("no-opencode.json"), "{text}");
}

#[test]
fn umount_without_state_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = rorch()
        .args(["mcpfs", "umount"])
        .env("RORCH_MCPFS_HOME", dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not mounted"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
