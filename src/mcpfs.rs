//! Managed mcpfs mounts: expose configured MCP servers as read-only filesystems.
//!
//! rorch does not speak MCP itself. `mcpfs` (openai/mcpfs) mounts every enabled
//! local stdio server from the OpenCode config as a directory of tool scripts,
//! resources and skills; workers only need a path. Each mount is a separate
//! process with its own state, so the rorch binary stays dependency-free.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;

/// Serializes state mutations so two `rorch mcpfs mount` calls cannot race
/// each other's state files and wrappers.
struct StateLock {
    _file: fs::File,
}

fn lock_state() -> Result<StateLock> {
    let dir = base_dir();
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("state.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let deadline = crate::deadline::std_at(Duration::from_secs(10));
        loop {
            // SAFETY: the descriptor belongs to `file`, which outlives the call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(err).with_context(|| format!("lock {}", path.display()));
            }
            ensure!(
                Instant::now() < deadline,
                "another `rorch mcpfs` holds {}; retry in a moment",
                path.display()
            );
            sleep(Duration::from_millis(100));
        }
    }
    Ok(StateLock { _file: file })
}

const BINARY_NAME: &str = "mcpfs-fusefs";
const DEFAULT_WAIT: u64 = 45;
const POLL: Duration = Duration::from_millis(200);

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
    #[serde(default = "default_wait")]
    wait: u64,
}

fn default_wait() -> u64 {
    DEFAULT_WAIT
}

/// CLI input for `rorch mcpfs mount`.
#[derive(Debug, Default)]
pub struct MountOptions {
    pub only: Vec<String>,
    pub mountpoint: Option<PathBuf>,
    pub binary: Option<PathBuf>,
    pub wait: Option<u64>,
    pub ensure: bool,
}

fn base_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RORCH_MCPFS_HOME") {
        return PathBuf::from(dir);
    }
    crate::config::home().join(".local/share/rorch/mcpfs")
}

fn mounts_dir() -> PathBuf {
    base_dir().join("mounts")
}

fn logs_dir() -> PathBuf {
    base_dir().join("logs")
}

fn wrappers_dir(key: &str) -> PathBuf {
    base_dir().join("wrappers").join(key)
}

fn default_mountpoint() -> PathBuf {
    base_dir().join("mnt")
}

fn state_file(key: &str) -> PathBuf {
    mounts_dir().join(format!("{key}.json"))
}

fn log_file(key: &str) -> PathBuf {
    logs_dir().join(format!("{key}.log"))
}

/// Stable, file-name-safe key for a mount point. FNV-1a is small, stable and
/// dependency-free; collision risk is irrelevant for a handful of mounts.
fn state_key(mountpoint: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in mountpoint.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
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

fn read_state(key: &str) -> Result<Option<State>> {
    let path = state_file(key);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let state = serde_json::from_str(&text)
        .with_context(|| format!("parse {} (remove it by hand if stale)", path.display()))?;
    Ok(Some(state))
}

fn read_states() -> Result<Vec<(String, State)>> {
    let dir = mounts_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    let mut states = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let key = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let state: State = serde_json::from_str(&text)
            .with_context(|| format!("parse {} (remove it by hand if stale)", path.display()))?;
        states.push((key, state));
    }
    states.sort_by(|a, b| a.1.mountpoint.cmp(&b.1.mountpoint));
    Ok(states)
}

fn write_state(key: &str, state: &State) -> Result<()> {
    let path = state_file(key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(state)?;
    fs::write(&path, text + "\n").with_context(|| format!("write {}", path.display()))
}

fn remove_state(key: &str) -> Result<()> {
    let path = state_file(key);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", path.display())),
    }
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
    fs::create_dir_all(base).with_context(|| format!("create {}", base.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(base, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", base.display()))?;
    }
    let path = base.join(format!("{index:02}-{}.sh", safe_name(&server.name)));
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

/// True only for the exact process rorch started; a recycled pid is not ours.
fn pid_owned(state: &State) -> Result<bool> {
    crate::platform::process_matches(state.pid, &state.binary)
}

fn is_mounted(mountpoint: &Path) -> Result<bool> {
    crate::platform::mount_present(mountpoint)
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

fn log_tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let tail: Vec<&str> = text.lines().rev().take(lines).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn run_unmount(mountpoint: &Path, force: bool) -> Result<Output> {
    #[cfg(target_os = "linux")]
    {
        let tool = find_on_path("fusermount3")
            .or_else(|| find_on_path("fusermount"))
            .context("fusermount3/fusermount not found; unmount by hand")?;
        let mut command = Command::new(tool);
        command.arg("-u");
        if force {
            command.arg("-z");
        }
        command.arg("--").arg(mountpoint);
        crate::platform::run_bounded(command, "run fusermount", Duration::from_secs(10))
    }

    #[cfg(target_os = "macos")]
    {
        let tool = find_on_path("umount")
            .or_else(|| {
                Path::new("/sbin/umount")
                    .exists()
                    .then(|| PathBuf::from("/sbin/umount"))
            })
            .context("umount not found; install macFUSE and unmount by hand")?;
        let mut command = Command::new(tool);
        if force {
            command.arg("-f");
        }
        command.arg(mountpoint);
        crate::platform::run_bounded(command, "run umount", Duration::from_secs(10))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (mountpoint, force);
        bail!("mcpfs unmount is unsupported on {}", std::env::consts::OS)
    }
}

/// Unmount, falling back to a lazy unmount for a mount whose daemon died.
fn detach(mountpoint: &Path) -> Result<()> {
    if !is_mounted(mountpoint)? {
        return Ok(());
    }
    let mut last_error = String::new();
    for force in [false, true] {
        let out = run_unmount(mountpoint, force)?;
        if !out.status.success() {
            last_error = String::from_utf8_lossy(&out.stderr).trim().to_string();
        }
        let deadline = crate::deadline::std_at(Duration::from_secs(3));
        while is_mounted(mountpoint)? && Instant::now() < deadline {
            sleep(POLL);
        }
        if !is_mounted(mountpoint)? {
            return Ok(());
        }
    }
    bail!(
        "{} is still mounted{}; unmount by hand ({})",
        mountpoint.display(),
        if last_error.is_empty() {
            String::new()
        } else {
            format!(": {last_error}")
        },
        if cfg!(target_os = "macos") {
            format!("umount -f {}", mountpoint.display())
        } else {
            format!("fusermount3 -uz -- {}", mountpoint.display())
        }
    )
}

fn terminate(pid: u32) -> Result<()> {
    if !crate::platform::process_alive(i64::from(pid)) {
        return Ok(());
    }
    ensure!(signal(libc::SIGTERM, pid), "kill -TERM {pid} failed");
    let deadline = crate::deadline::std_at(Duration::from_secs(8));
    while Instant::now() < deadline {
        if !crate::platform::process_alive(i64::from(pid)) {
            return Ok(());
        }
        sleep(POLL);
    }
    let _ = signal(libc::SIGKILL, pid);
    sleep(Duration::from_millis(300));
    ensure!(
        !crate::platform::process_alive(i64::from(pid)),
        "process {pid} survived SIGKILL"
    );
    Ok(())
}

/// Signal both the direct child and its process group, so MCP servers that
/// mcpfs spawned do not outlive the mount. Mounts started before the group
/// change have no dedicated group; the direct signal still reaches them.
fn signal(sig: i32, pid: u32) -> bool {
    crate::platform::signal_process_group(pid, sig)
}

fn clear_stale(key: &str, state: &State) -> Result<()> {
    if pid_owned(state)? {
        terminate(state.pid)?;
    }
    detach(Path::new(&state.mountpoint))?;
    remove_state(key)?;
    let _ = fs::remove_dir_all(wrappers_dir(key));
    Ok(())
}

fn mount_is_live(state: &State) -> Result<bool> {
    Ok(pid_owned(state)? && is_mounted(Path::new(&state.mountpoint))?)
}

fn resolve_mountpoint(path: PathBuf) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .context("current directory")?
            .join(path)
    };
    let parent = absolute.parent().context("mount point needs a parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let parent =
        fs::canonicalize(parent).with_context(|| format!("resolve {}", parent.display()))?;
    let name = absolute
        .file_name()
        .context("mount point needs a directory name")?;
    Ok(parent.join(name))
}

/// Mount the selected MCP servers and wait until the catalog is visible.
pub fn mount(opts: MountOptions) -> Result<()> {
    let cfg = Config::load();
    let only = if opts.only.is_empty() {
        cfg.mcpfs.servers.clone()
    } else {
        opts.only
    };
    let wait = opts.wait.unwrap_or(cfg.mcpfs.wait);
    let _lock = lock_state()?;

    let mountpoint = resolve_mountpoint(match opts.mountpoint {
        Some(path) => path,
        None if !cfg.mcpfs.mountpoint.trim().is_empty() => {
            PathBuf::from(cfg.mcpfs.mountpoint.trim())
        }
        None => default_mountpoint(),
    })?;
    let key = state_key(&mountpoint);

    if let Some(state) = read_state(&key)? {
        if mount_is_live(&state)? {
            if opts.ensure {
                println!(
                    "already mounted at {} (pid {})",
                    state.mountpoint, state.pid
                );
                return Ok(());
            }
            bail!(
                "mcpfs is already mounted at {} (pid {}); run `rorch mcpfs umount --mountpoint {}` first",
                state.mountpoint,
                state.pid,
                state.mountpoint
            );
        }
        eprintln!("mcpfs: clearing stale state for pid {}", state.pid);
        clear_stale(&key, &state)?;
    }

    if is_mounted(&mountpoint)? {
        bail!(
            "{} is already a mount point not managed by rorch; unmount it with `fusermount3 -uz -- {}`",
            mountpoint.display(),
            mountpoint.display()
        );
    }
    fs::create_dir_all(&mountpoint).with_context(|| format!("create {}", mountpoint.display()))?;
    if fs::read_dir(&mountpoint)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
    {
        eprintln!(
            "mcpfs: warning: {} is not empty; the mount hides its current contents",
            mountpoint.display()
        );
    }

    let binary = opts.binary.or_else(|| {
        let configured = cfg.mcpfs.binary.trim();
        (!configured.is_empty()).then(|| PathBuf::from(configured))
    });
    let binary = find_binary(binary)?;
    let servers = select_servers(load_servers(&opencode_config_path())?, &only)?;

    let wrappers = wrappers_dir(&key);
    let args = build_args(&wrappers, &mountpoint, &servers)?;
    fs::create_dir_all(logs_dir()).with_context(|| format!("create {}", logs_dir().display()))?;
    let log_path = log_file(&key);
    let log =
        fs::File::create(&log_path).with_context(|| format!("create {}", log_path.display()))?;
    let mut cmd = Command::new(&binary);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            log.try_clone().context("clone mcpfs log handle")?,
        ))
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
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
        log: log_path.display().to_string(),
        wait,
    };
    write_state(&key, &state)?;

    if wait > 0 {
        let deadline = crate::deadline::std_at(Duration::from_secs(wait));
        let mut exited = None;
        while Instant::now() < deadline && exited.is_none() {
            match child.try_wait().context("poll mcpfs")? {
                Some(status) => exited = Some(status),
                None if is_mounted(&mountpoint)? && catalog_ready(&mountpoint) => break,
                None => sleep(POLL),
            }
        }
        if let Some(status) = exited {
            let _ = remove_state(&key);
            let _ = fs::remove_dir_all(&wrappers);
            let tail = log_tail(&log_path, 20);
            bail!(
                "mcpfs exited with {status} before the catalog was ready\n{tail}\nlog: {}",
                log_path.display()
            );
        }
        if !is_mounted(&mountpoint)? || !catalog_ready(&mountpoint) {
            println!(
                "mount started (pid {}) at {}",
                state.pid,
                mountpoint.display()
            );
            eprintln!(
                "mcpfs: warning: catalog not ready after {wait}s; discovery may still be running\n\
                 mcpfs: check `rorch mcpfs status` and {}",
                log_path.display()
            );
            return Ok(());
        }
    } else {
        println!(
            "mount started (pid {}) at {} (not waiting)",
            state.pid,
            mountpoint.display()
        );
        return Ok(());
    }

    println!("mounted {} (pid {})", mountpoint.display(), state.pid);
    println!("servers: {}", state.servers.join(", "));
    println!("tools: {}", tool_count(&mountpoint));
    println!("log: {}", log_path.display());
    Ok(())
}

/// Report every managed mount; exit 1 when one is stale.
pub fn status(json_out: bool, fix: bool) -> Result<()> {
    if fix {
        return status_fix(json_out);
    }
    let states = read_states()?;
    if states.is_empty() {
        if json_out {
            println!("{}", serde_json::json!({"mounts": []}));
        } else {
            println!("mcpfs: not mounted");
        }
        return Ok(());
    }
    let mut mounts = Vec::new();
    let mut stale = Vec::new();
    for (_, state) in &states {
        let alive = pid_owned(state)?;
        let mounted = is_mounted(Path::new(&state.mountpoint))?;
        let live = alive && mounted;
        let tools = if mounted {
            tool_count(Path::new(&state.mountpoint))
        } else {
            0
        };
        if !live {
            stale.push(state.mountpoint.clone());
        }
        mounts.push(serde_json::json!({
            "mounted": live,
            "process_alive": alive,
            "pid": state.pid,
            "mountpoint": state.mountpoint,
            "servers": state.servers,
            "started_at": state.started_at,
            "binary": state.binary,
            "log": state.log,
            "tools": tools,
        }));
        if !json_out {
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
                    format!("{tools} tools")
                } else {
                    "not ready".to_string()
                }
            );
            println!("log: {}", state.log);
            if !json_out {
                println!();
            }
        }
    }
    if json_out {
        println!("{}", serde_json::json!({ "mounts": mounts }));
    }
    if !stale.is_empty() {
        bail!(
            "stale mount(s): {}; run `rorch mcpfs status --fix`",
            stale.join(", ")
        );
    }
    Ok(())
}

fn status_fix(json_out: bool) -> Result<()> {
    let states = read_states()?;
    let mut restarted = 0;
    for (_, state) in states {
        if mount_is_live(&state)? {
            continue;
        }
        eprintln!("mcpfs: restarting {}", state.mountpoint);
        mount(MountOptions {
            only: state.servers.clone(),
            mountpoint: Some(PathBuf::from(&state.mountpoint)),
            binary: Some(PathBuf::from(&state.binary)),
            wait: Some(state.wait),
            ensure: true,
        })?;
        restarted += 1;
    }
    if restarted == 0 {
        println!("mcpfs: all mounts are live");
    }
    status(json_out, false)
}

/// Stop one or all managed mounts and drop their state and wrappers.
pub fn umount(mountpoint: Option<PathBuf>, all: bool) -> Result<()> {
    let _lock = lock_state()?;
    let mut targets = read_states()?;
    ensure!(!targets.is_empty(), "mcpfs is not mounted");
    if !all {
        if let Some(wanted) = mountpoint {
            let wanted = fs::canonicalize(&wanted).unwrap_or(wanted);
            targets.retain(|(_, state)| Path::new(&state.mountpoint) == wanted.as_path());
            ensure!(
                !targets.is_empty(),
                "no managed mount at {}",
                wanted.display()
            );
        } else {
            ensure!(
                targets.len() == 1,
                "multiple mounts; pass --mountpoint or --all"
            );
        }
    }
    for (key, state) in targets {
        stop(&key, &state)?;
    }
    Ok(())
}

fn stop(key: &str, state: &State) -> Result<()> {
    let mountpoint = Path::new(&state.mountpoint);
    if pid_owned(state)? {
        terminate(state.pid)?;
    }
    detach(mountpoint)?;
    remove_state(key)?;
    let _ = fs::remove_dir_all(wrappers_dir(key));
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

    #[test]
    fn state_keys_are_stable_and_path_specific() {
        let first = state_key(Path::new("/home/u/mcpfs/mnt"));
        assert_eq!(first, state_key(Path::new("/home/u/mcpfs/mnt")));
        assert_ne!(first, state_key(Path::new("/home/u/other/mnt")));
        assert_eq!(first.len(), 16);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn a_recycled_pid_is_not_owned() {
        let state = State {
            pid: std::process::id(),
            mountpoint: "/tmp/mnt".into(),
            servers: vec![],
            started_at: 0,
            binary: "/home/u/mcpfs/target/release/mcpfs-fusefs".into(),
            log: String::new(),
            wait: 1,
        };
        assert!(!pid_owned(&state).unwrap());
    }
}
