//! Managed mcpfs mount: expose configured MCP servers as a read-only filesystem.
//!
//! rorch does not speak MCP itself. `mcpfs` (openai/mcpfs) mounts every enabled
//! local stdio server from the OpenCode config as a directory of tool scripts,
//! resources and skills; workers only need a path. The mount is a separate
//! process, so the rorch binary stays dependency-free.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const BINARY_NAME: &str = "mcpfs-fusefs";
const READY_TIMEOUT: Duration = Duration::from_secs(45);

/// One local MCP server as declared in the OpenCode config.
#[derive(Debug, Clone)]
struct ServerSpec {
    name: String,
    command: Vec<String>,
    environment: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct State {
    pid: u32,
    mountpoint: String,
    servers: Vec<String>,
    started_at: u64,
    binary: String,
    log: String,
}

fn base_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RORCH_MCPFS_HOME") {
        return PathBuf::from(dir);
    }
    crate::config::home().join(".local/share/rorch/mcpfs")
}

fn state_path() -> PathBuf {
    base_dir().join("state.json")
}

fn log_path() -> PathBuf {
    base_dir().join("mount.log")
}

fn mounts_path() -> PathBuf {
    base_dir().join("mnt")
}

fn opencode_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("RORCH_OPENCODE_CONFIG") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("OPENCODE_CONFIG") {
        return PathBuf::from(path);
    }
    crate::config::home().join(".config/opencode/opencode.json")
}

fn read_state() -> Result<Option<State>> {
    let path = state_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let state = serde_json::from_str(&text)
        .with_context(|| format!("parse {} (remove it by hand if stale)", path.display()))?;
    Ok(Some(state))
}

fn write_state(state: &State) -> Result<()> {
    let path = state_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(state)?;
    fs::write(&path, text + "\n").with_context(|| format!("write {}", path.display()))
}

/// Enabled `mcp.servers` entries that are local stdio servers.
fn load_servers(path: &Path) -> Result<Vec<ServerSpec>> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let doc: Value =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    let map = doc
        .pointer("/mcp/servers")
        .and_then(Value::as_object)
        .with_context(|| format!("no mcp.servers object in {}", path.display()))?;
    let mut servers = Vec::new();
    for (name, entry) in map {
        if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("local");
        if kind != "local" {
            eprintln!("mcpfs: skipping {name}: type {kind} is not local stdio");
            continue;
        }
        let command: Vec<String> = entry
            .get("command")
            .and_then(Value::as_array)
            .map(|argv| {
                argv.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if command.is_empty() {
            eprintln!("mcpfs: skipping {name}: empty command");
            continue;
        }
        let environment = entry
            .get("environment")
            .and_then(Value::as_object)
            .map(|env| {
                env.iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        servers.push(ServerSpec {
            name: name.clone(),
            command,
            environment,
        });
    }
    servers.sort_by(|a, b| a.name.cmp(&b.name));
    ensure!(
        !servers.is_empty(),
        "no enabled local MCP servers in {}",
        path.display()
    );
    Ok(servers)
}

fn select_servers(mut servers: Vec<ServerSpec>, only: &[String]) -> Result<Vec<ServerSpec>> {
    if only.is_empty() {
        return Ok(servers);
    }
    let wanted: Vec<&str> = only
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .collect();
    let available: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
    for name in &wanted {
        ensure!(
            available.contains(name),
            "unknown MCP server: {name} (available: {})",
            available.join(", ")
        );
    }
    servers.retain(|server| wanted.contains(&server.name.as_str()));
    Ok(servers)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn find_binary(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        ensure!(path.is_file(), "mcpfs binary not found: {}", path.display());
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("RORCH_MCPFS_BIN") {
        let path = PathBuf::from(path);
        ensure!(
            path.is_file(),
            "RORCH_MCPFS_BIN does not exist: {}",
            path.display()
        );
        return Ok(path);
    }
    let built = crate::config::home()
        .join("mcpfs/target/release")
        .join(BINARY_NAME);
    if built.is_file() {
        return Ok(built);
    }
    if let Some(found) = find_on_path(BINARY_NAME) {
        return Ok(found);
    }
    bail!(
        "{BINARY_NAME} not found: build it with `cargo build --release` in ~/mcpfs, \
         put it on PATH, or pass --binary"
    )
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn safe_name(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// A server with `environment` needs a wrapper: mcpfs has no per-server env
/// option, and exporting in rorch would leak values into every other server.
fn write_wrapper(base: &Path, index: usize, server: &ServerSpec) -> Result<Option<PathBuf>> {
    if server.environment.is_empty() {
        return Ok(None);
    }
    for key in server.environment.keys() {
        ensure!(
            valid_env_name(key),
            "server {}: invalid environment variable name {key}",
            server.name
        );
    }
    let dir = base.join("wrappers");
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", dir.display()))?;
    }
    let path = dir.join(format!("{index:02}-{}.sh", safe_name(&server.name)));
    let mut body = String::from("#!/bin/sh\n# generated by rorch mcpfs; rebuilt on every mount\n");
    for (key, value) in &server.environment {
        body.push_str("export ");
        body.push_str(key);
        body.push('=');
        body.push_str(&shell_quote(value));
        body.push('\n');
    }
    body.push_str("exec");
    for part in &server.command {
        body.push(' ');
        body.push_str(&shell_quote(part));
    }
    body.push('\n');
    fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", path.display()))?;
    }
    Ok(Some(path))
}

fn build_args(base: &Path, mountpoint: &Path, servers: &[ServerSpec]) -> Result<Vec<String>> {
    let mountpoint = mountpoint
        .to_str()
        .with_context(|| format!("mount point is not UTF-8: {}", mountpoint.display()))?;
    let mut args = vec!["mount".to_string(), mountpoint.to_string()];
    for (index, server) in servers.iter().enumerate() {
        let command = match write_wrapper(base, index, server)? {
            Some(wrapper) => vec![wrapper.display().to_string()],
            None => server.command.clone(),
        };
        args.push("--server".to_string());
        args.push(server.name.clone());
        args.push("stdio://".to_string());
        args.push("--command".to_string());
        args.extend(command);
    }
    Ok(args)
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

fn is_mounted(mountpoint: &Path) -> bool {
    let target = mountpoint.to_string_lossy();
    let Ok(info) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    info.lines().any(|line| {
        line.split_whitespace()
            .nth(4)
            .is_some_and(|field| field == target)
    })
}

fn catalog_ready(mountpoint: &Path) -> bool {
    ["tools", "resources", "skills"].iter().any(|name| {
        fs::read_dir(mountpoint.join(name))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    })
}

fn tool_count(mountpoint: &Path) -> usize {
    fs::read_dir(mountpoint.join("tools"))
        .map(|entries| entries.flatten().count())
        .unwrap_or(0)
}

fn log_tail(lines: usize) -> String {
    let text = fs::read_to_string(log_path()).unwrap_or_default();
    let tail: Vec<&str> = text.lines().rev().take(lines).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn run_fusermount(mountpoint: &Path) -> Result<Output> {
    let tool = find_on_path("fusermount3")
        .or_else(|| find_on_path("fusermount"))
        .context("fusermount3/fusermount not found; unmount by hand")?;
    Command::new(tool)
        .arg("-u")
        .arg("--")
        .arg(mountpoint)
        .output()
        .context("run fusermount")
}

fn clear_stale(state: State) {
    if process_alive(state.pid) {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(state.pid.to_string())
            .status();
    }
    if is_mounted(Path::new(&state.mountpoint)) {
        let _ = run_fusermount(Path::new(&state.mountpoint));
    }
    let _ = fs::remove_file(state_path());
    let _ = fs::remove_dir_all(base_dir().join("wrappers"));
}

fn terminate(pid: u32) -> Result<()> {
    if !process_alive(pid) {
        return Ok(());
    }
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .context("send SIGTERM")?;
    ensure!(status.success(), "kill -TERM {pid} failed");
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if !process_alive(pid) {
            return Ok(());
        }
        sleep(Duration::from_millis(150));
    }
    let _ = Command::new("kill")
        .arg("-KILL")
        .arg(pid.to_string())
        .status();
    sleep(Duration::from_millis(300));
    ensure!(!process_alive(pid), "process {pid} survived SIGKILL");
    Ok(())
}

/// Mount the selected MCP servers and wait until the catalog is visible.
pub fn mount(
    only: Vec<String>,
    mountpoint: Option<PathBuf>,
    binary: Option<PathBuf>,
) -> Result<()> {
    let binary = find_binary(binary)?;
    if let Some(state) = read_state()? {
        if process_alive(state.pid) {
            bail!(
                "mcpfs is already mounted at {} (pid {}); run `rorch mcpfs umount` first",
                state.mountpoint,
                state.pid
            );
        }
        eprintln!("mcpfs: clearing stale state for pid {}", state.pid);
        clear_stale(state);
    }

    let config = opencode_config_path();
    let servers = select_servers(load_servers(&config)?, &only)?;
    let mountpoint = mountpoint.unwrap_or_else(mounts_path);
    fs::create_dir_all(&mountpoint).with_context(|| format!("create {}", mountpoint.display()))?;
    let mountpoint = fs::canonicalize(&mountpoint)
        .with_context(|| format!("resolve {}", mountpoint.display()))?;
    if is_mounted(&mountpoint) {
        bail!("{} is already a mount point", mountpoint.display());
    }
    if fs::read_dir(&mountpoint)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
    {
        eprintln!(
            "mcpfs: warning: {} is not empty; the mount hides its current contents",
            mountpoint.display()
        );
    }

    let base = base_dir();
    let args = build_args(&base, &mountpoint, &servers)?;
    fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
    let log =
        fs::File::create(log_path()).with_context(|| format!("create {}", log_path().display()))?;
    let mut child = Command::new(&binary)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            log.try_clone().context("clone mcpfs log handle")?,
        ))
        .stderr(Stdio::from(log))
        .spawn()
        .with_context(|| format!("start {}", binary.display()))?;

    let state = State {
        pid: child.id(),
        mountpoint: mountpoint.display().to_string(),
        servers: servers.iter().map(|server| server.name.clone()).collect(),
        started_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0),
        binary: binary.display().to_string(),
        log: log_path().display().to_string(),
    };
    write_state(&state)?;

    let deadline = Instant::now() + READY_TIMEOUT;
    let mut exited = None;
    while Instant::now() < deadline && exited.is_none() {
        match child.try_wait().context("poll mcpfs")? {
            Some(status) => exited = Some(status),
            None if is_mounted(&mountpoint) && catalog_ready(&mountpoint) => break,
            None => sleep(Duration::from_millis(200)),
        }
    }

    if let Some(status) = exited {
        let _ = fs::remove_file(state_path());
        let _ = fs::remove_dir_all(base.join("wrappers"));
        let tail = log_tail(20);
        bail!(
            "mcpfs exited with {status} before the catalog was ready\n{tail}\nlog: {}",
            log_path().display()
        );
    }
    if !is_mounted(&mountpoint) || !catalog_ready(&mountpoint) {
        println!(
            "mount started (pid {}) at {}",
            state.pid,
            mountpoint.display()
        );
        eprintln!(
            "mcpfs: warning: catalog not ready after {}s; discovery may still be running\n\
             mcpfs: check `rorch mcpfs status` and {}",
            READY_TIMEOUT.as_secs(),
            log_path().display()
        );
        return Ok(());
    }

    println!("mounted {} (pid {})", mountpoint.display(), state.pid);
    println!("servers: {}", state.servers.join(", "));
    println!("tools: {}", tool_count(&mountpoint));
    println!("log: {}", log_path().display());
    Ok(())
}

/// Report the mount, the process and whether the mount point is live.
pub fn status(json_out: bool) -> Result<()> {
    let Some(state) = read_state()? else {
        if json_out {
            println!("{}", serde_json::json!({"mounted": false}));
        } else {
            println!("mcpfs: not mounted");
        }
        return Ok(());
    };
    let alive = process_alive(state.pid);
    let mounted = is_mounted(Path::new(&state.mountpoint));
    if json_out {
        println!(
            "{}",
            serde_json::json!({
                "mounted": mounted && alive,
                "process_alive": alive,
                "pid": state.pid,
                "mountpoint": state.mountpoint,
                "servers": state.servers,
                "started_at": state.started_at,
                "binary": state.binary,
                "log": state.log,
                "tools": if mounted { tool_count(Path::new(&state.mountpoint)) } else { 0 },
            })
        );
        return Ok(());
    }
    println!(
        "mcpfs: {} (pid {}{})",
        state.mountpoint,
        state.pid,
        if alive { "" } else { ", dead" }
    );
    println!("servers: {}", state.servers.join(", "));
    println!(
        "mount: {} · catalog: {}",
        if mounted { "live" } else { "missing" },
        if mounted && catalog_ready(Path::new(&state.mountpoint)) {
            format!("{} tools", tool_count(Path::new(&state.mountpoint)))
        } else {
            "not ready".to_string()
        }
    );
    println!("log: {}", state.log);
    if !alive || !mounted {
        println!("hint: run `rorch mcpfs umount` to clear the stale state");
    }
    Ok(())
}

/// Stop the mount process, force an unmount if it lingers, and drop the state.
pub fn umount() -> Result<()> {
    let Some(state) = read_state()? else {
        bail!(
            "mcpfs is not mounted (no state at {})",
            state_path().display()
        );
    };
    let mountpoint = PathBuf::from(&state.mountpoint);
    terminate(state.pid)?;
    if is_mounted(&mountpoint) {
        let out = run_fusermount(&mountpoint)?;
        ensure!(
            out.status.success(),
            "fusermount failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_mounted(&mountpoint) && Instant::now() < deadline {
        sleep(Duration::from_millis(100));
    }
    ensure!(
        !is_mounted(&mountpoint),
        "{} is still mounted; try `fusermount3 -uz -- {}`",
        mountpoint.display(),
        mountpoint.display()
    );
    fs::remove_file(state_path()).with_context(|| format!("remove {}", state_path().display()))?;
    let _ = fs::remove_dir_all(base_dir().join("wrappers"));
    println!("unmounted {}", mountpoint.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, env: &[(&str, &str)]) -> ServerSpec {
        ServerSpec {
            name: name.to_string(),
            command: vec!["/bin/mcp".to_string(), "--flag value".to_string()],
            environment: env
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn select_servers_keeps_requested_names_and_rejects_unknown() {
        let servers = vec![server("beta", &[]), server("alpha", &[])];
        let picked = select_servers(servers.clone(), &["alpha".into()]).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "alpha");
        assert!(select_servers(servers, &["nope".into()]).is_err());
        assert_eq!(
            select_servers(vec![server("a", &[])], &[]).unwrap().len(),
            1
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("/tmp/x"), "'/tmp/x'");
    }

    #[test]
    fn wrapper_exports_environment_and_keeps_the_command_intact() {
        assert!(valid_env_name("VAULT_DIR"));
        assert!(!valid_env_name("1BAD"));
        let dir = tempfile::tempdir().unwrap();
        let server = server("memory", &[("VAULT_DIR", "/vault with space")]);
        let args = build_args(dir.path(), Path::new("/tmp/mnt"), &[server]).unwrap();
        assert_eq!(args[0], "mount");
        assert_eq!(args[1], "/tmp/mnt");
        assert_eq!(args[2], "--server");
        assert_eq!(args[3], "memory");
        assert_eq!(args[4], "stdio://");
        assert_eq!(args[5], "--command");
        assert!(args[6].ends_with(".sh"));
        let body = fs::read_to_string(&args[6]).unwrap();
        assert!(body.contains("export VAULT_DIR='/vault with space'"));
        assert!(body.contains("exec '/bin/mcp' '--flag value'"));
    }

    #[test]
    fn servers_without_environment_keep_the_raw_command() {
        let dir = tempfile::tempdir().unwrap();
        let args = build_args(dir.path(), Path::new("/tmp/mnt"), &[server("plain", &[])]).unwrap();
        assert_eq!(&args[6..], &["/bin/mcp", "--flag value"]);
    }
}
