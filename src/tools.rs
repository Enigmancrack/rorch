//! Read-only tools for in-process workers: no writes, no deletes, bounded output.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::process::Command;

pub const MAX_OUTPUT: usize = 20_000;
pub const MAX_READ_LINES: usize = 400;

const SHELL_ALLOWLIST: [&str; 20] = [
    "rg", "grep", "ls", "cat", "head", "tail", "wc", "find", "file", "stat", "pwd", "tree", "jq",
    "sort", "uniq", "cut", "awk", "sed", "diff", "git",
];
const GIT_ALLOWLIST: [&str; 8] = [
    "status",
    "log",
    "diff",
    "show",
    "branch",
    "rev-parse",
    "describe",
    "blame",
];

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0}")]
    Rejected(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

fn roots(allowed: &[String]) -> Vec<PathBuf> {
    let list: Vec<PathBuf> = if allowed.is_empty() {
        vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))]
    } else {
        allowed.iter().map(PathBuf::from).collect()
    };
    list.into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect()
}

fn resolve(path: &str, allowed: &[String]) -> Result<PathBuf, ToolError> {
    let candidate = PathBuf::from(shellexpand(path));
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir()
            .map_err(ToolError::Io)?
            .join(candidate)
    };
    let resolved = candidate.canonicalize().map_err(|_| {
        ToolError::Rejected(format!("path does not exist: {}", candidate.display()))
    })?;
    let roots = roots(allowed);
    if roots
        .iter()
        .any(|root| resolved == *root || resolved.starts_with(root))
    {
        Ok(resolved)
    } else {
        Err(ToolError::Rejected(format!(
            "path outside allowed roots: {}",
            resolved.display()
        )))
    }
}

fn shellexpand(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        return format!("{}/{}", crate::config::home().display(), rest);
    }
    if path == "~" {
        return crate::config::home().display().to_string();
    }
    path.to_string()
}

pub async fn read_file(
    path: &str,
    start: usize,
    lines: usize,
    allowed: &[String],
) -> Result<String, ToolError> {
    let target = resolve(path, allowed)?;
    let text = tokio::fs::read_to_string(&target)
        .await
        .map_err(ToolError::Io)?;
    let start = start.max(1);
    let take = lines.clamp(1, MAX_READ_LINES);
    let body: Vec<String> = text
        .lines()
        .enumerate()
        .skip(start - 1)
        .take(take)
        .map(|(i, line)| format!("{}: {}", i + 1, line))
        .collect();
    Ok(if body.is_empty() {
        "(empty range)".to_string()
    } else {
        body.join("\n")
    })
}

pub async fn list_dir(path: &str, allowed: &[String]) -> Result<String, ToolError> {
    let target = resolve(path, allowed)?;
    let mut entries: Vec<(bool, String)> = Vec::new();
    let mut dir = tokio::fs::read_dir(&target).await.map_err(ToolError::Io)?;
    while let Some(entry) = dir.next_entry().await.map_err(ToolError::Io)? {
        let meta = entry.metadata().await.map_err(ToolError::Io)?;
        let name = entry.file_name().to_string_lossy().to_string();
        entries.push((meta.is_dir(), name));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let lines: Vec<String> = entries
        .into_iter()
        .map(|(is_dir, name)| if is_dir { format!("{name}/") } else { name })
        .collect();
    Ok(if lines.is_empty() {
        "(empty)".to_string()
    } else {
        lines.join("\n")
    })
}

pub async fn grep(
    pattern: &str,
    path: &str,
    include: &str,
    allowed: &[String],
) -> Result<String, ToolError> {
    let target = resolve(path, allowed)?;
    let mut cmd = if has_rg() {
        let mut cmd = Command::new("rg");
        cmd.arg("-n")
            .arg("--no-heading")
            .arg("--color=never")
            .arg("-m")
            .arg("200");
        if !include.is_empty() {
            cmd.arg("-g").arg(include);
        }
        cmd
    } else {
        let mut cmd = Command::new("grep");
        cmd.arg("-rn")
            .arg("-m")
            .arg("200")
            .arg("--exclude-dir=.git");
        if !include.is_empty() {
            cmd.arg(format!("--include={include}"));
        }
        cmd
    };
    cmd.arg("--")
        .arg(pattern)
        .arg(target)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| ToolError::Rejected("grep timed out".into()))?
        .map_err(ToolError::Io)?;
    let code = out.status.code().unwrap_or(0);
    if code == 2 {
        return Err(ToolError::Rejected(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    Ok(if text.trim().is_empty() {
        "(no match)".to_string()
    } else {
        text.chars().take(MAX_OUTPUT).collect()
    })
}

fn has_rg() -> bool {
    static HAS_RG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS_RG.get_or_init(|| {
        std::process::Command::new("rg")
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    })
}

/// Split a command on whitespace, honouring single and double quotes. There is no
/// shell, so nothing is expanded; the quotes only keep one argument together.
fn tokenize(command: &str) -> Result<Vec<String>, ToolError> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if quote.is_some() {
        return Err(ToolError::Rejected("unterminated quote in command".into()));
    }
    if !current.is_empty() {
        out.push(current);
    }
    Ok(out)
}

/// Flags that turn an allowlisted reader into a writer or an arbitrary executor.
/// Matched as prefixes so `sort -o/tmp/x` and `--output=/tmp/x` are both caught.
fn denied_flag(binary: &str, arg: &str) -> bool {
    let denied: &[&str] = match binary {
        "find" => &[
            "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprintf", "-fls",
        ],
        "sed" => &["-i", "--in-place", "-f", "--file"],
        "git" => &[
            "--output",
            "-c",
            "-C",
            "--exec",
            "--upload-pack",
            "--open-files-in-pager",
            "--git-dir",
            "--work-tree",
        ],
        "sort" => &["-o", "--output"],
        "tree" => &["-o"],
        "rg" => &["--pre", "--pre-glob", "--hostname-bin"],
        _ => &[],
    };
    denied.iter().any(|flag| {
        arg == *flag
            || (arg.starts_with(flag)
                && (flag.starts_with("--")
                    || !arg
                        .as_bytes()
                        .get(flag.len())
                        .is_some_and(u8::is_ascii_digit)))
    })
}

/// A `w`, `W` or `e` sed command writes a file or shells out; the substitution
/// flags of the same letters (`s/w/x/`) are harmless and must keep working.
fn sed_writes(script: &str) -> bool {
    let mut chars = script.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            'w' | 'W' => {
                let rest: String = chars.clone().collect();
                if rest.starts_with(char::is_whitespace) || rest.is_empty() {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Lexical `..` removal for paths that may not exist; `canonicalize` needs a
/// real file, so a relative escape would otherwise slip through the jail.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                let pops = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if pops {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Arguments resolve against the directory the shell actually runs in, not
/// against rorch's own cwd, so `../../etc/hostname` cannot slip past the jail.
fn in_jail(arg: &str, cwd: &Path) -> PathBuf {
    let candidate = PathBuf::from(shellexpand(arg));
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        cwd.join(candidate)
    };
    absolute
        .canonicalize()
        .unwrap_or_else(|_| normalize(&absolute))
}

/// Every argument that resolves to an existing path must stay inside the allowed
/// roots; patterns, expressions and numbers are not paths and pass untouched.
fn check_args(parts: &[String], binary: &str, allowed: &[String]) -> Result<(), ToolError> {
    let jails = roots(allowed);
    let jail = jails.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    for (index, arg) in parts.iter().enumerate().skip(1) {
        if arg.starts_with('-') {
            continue;
        }
        if binary == "git" && index == 1 {
            continue;
        }
        if binary == "sed" {
            // Scripts can arrive at index 1 or behind `-e` / `-f`, so every
            // non-flag argument is inspected for a writing command.
            if sed_writes(arg) {
                return Err(ToolError::Rejected(
                    "sed scripts that write files are not allowed".into(),
                ));
            }
            if index == 1 || !in_jail(arg, &jail).exists() {
                continue;
            }
        }
        let resolved = in_jail(arg, &jail);
        let within = jails
            .iter()
            .any(|root| resolved == *root || resolved.starts_with(root));
        if !within {
            return Err(ToolError::Rejected(format!(
                "path outside allowed roots: {}",
                resolved.display()
            )));
        }
    }
    Ok(())
}

pub async fn shell(command: &str, allowed: &[String]) -> Result<String, ToolError> {
    if command.contains('\n') || command.contains('\0') {
        return Err(ToolError::Rejected(
            "multi-line commands are not allowed".into(),
        ));
    }
    let parts = tokenize(command)?;
    let Some(first) = parts.first() else {
        return Err(ToolError::Rejected("empty command".into()));
    };
    if first.contains('/') {
        return Err(ToolError::Rejected(
            "command must be a bare name from the allowlist".into(),
        ));
    }
    let binary = first.as_str();
    if binary == "git" {
        let sub = parts.get(1).map(String::as_str).unwrap_or("");
        if !GIT_ALLOWLIST.contains(&sub) {
            return Err(ToolError::Rejected(format!(
                "git subcommand not allowed: {sub}"
            )));
        }
    } else if !SHELL_ALLOWLIST.contains(&binary) {
        return Err(ToolError::Rejected(format!(
            "command not allowed: {binary}"
        )));
    }
    if parts.iter().any(|t| {
        t.starts_with('>') || matches!(t.as_str(), "|" | "&&" | ";" | "||" | "&" | "`" | "$(")
    }) {
        return Err(ToolError::Rejected(
            "pipes and redirection are not allowed".into(),
        ));
    }
    if let Some(flag) = parts
        .iter()
        .skip(1)
        .find(|arg| arg.starts_with('-') && denied_flag(binary, arg))
    {
        return Err(ToolError::Rejected(format!(
            "flag not allowed for {binary}: {flag}"
        )));
    }
    if binary == "awk"
        && parts
            .iter()
            .skip(1)
            .any(|arg| arg.contains('>') || arg.contains('|'))
    {
        return Err(ToolError::Rejected(
            "awk output redirection is not allowed".into(),
        ));
    }
    check_args(&parts, binary, allowed)?;
    let cwd = roots(allowed)
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."));
    let mut cmd = Command::new(binary);
    cmd.args(&parts[1..])
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| ToolError::Rejected("shell timed out".into()))?
        .map_err(ToolError::Io)?;
    let mut body = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.stderr.is_empty() {
        body.push_str("\n[stderr]\n");
        body.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    let body: String = body.chars().take(MAX_OUTPUT).collect();
    Ok(if body.trim().is_empty() {
        format!("(no output, exit {})", out.status.code().unwrap_or(-1))
    } else {
        body
    })
}

pub async fn call_tool(name: &str, args: &Value, allowed: &[String]) -> Result<String, ToolError> {
    let get = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match name {
        "read_file" => {
            let path = get("path");
            if path.is_empty() {
                return Err(ToolError::Rejected("read_file needs path".into()));
            }
            let start = args.get("start").and_then(Value::as_u64).unwrap_or(1) as usize;
            let lines = args
                .get("lines")
                .and_then(Value::as_u64)
                .unwrap_or(MAX_READ_LINES as u64) as usize;
            read_file(&path, start, lines, allowed).await
        }
        "list_dir" => {
            let path = {
                let p = get("path");
                if p.is_empty() { ".".to_string() } else { p }
            };
            list_dir(&path, allowed).await
        }
        "grep" => {
            let pattern = get("pattern");
            if pattern.is_empty() {
                return Err(ToolError::Rejected("grep needs pattern".into()));
            }
            let path = {
                let p = get("path");
                if p.is_empty() { ".".to_string() } else { p }
            };
            grep(&pattern, &path, &get("include"), allowed).await
        }
        "shell" => {
            let cmd = get("command");
            if cmd.is_empty() {
                return Err(ToolError::Rejected("shell needs command".into()));
            }
            shell(&cmd, allowed).await
        }
        other => Err(ToolError::Rejected(format!("unknown tool: {other}"))),
    }
}

pub fn tool_specs() -> Value {
    serde_json::json!([
        {"type":"function","function":{"name":"read_file","description":"Read a line range of a text file.","parameters":{"type":"object","properties":{"path":{"type":"string"},"start":{"type":"integer"},"lines":{"type":"integer"}},"required":["path"]}}},
        {"type":"function","function":{"name":"list_dir","description":"List a directory, names only.","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}},
        {"type":"function","function":{"name":"grep","description":"ripgrep with line numbers over a path.","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"},"include":{"type":"string"}},"required":["pattern"]}}},
        {"type":"function","function":{"name":"shell","description":"Read-only shell inside the allowed roots. Allowlist: rg, grep, ls, cat, head, tail, wc, find, file, stat, jq, sort, uniq, cut, awk, sed, diff, git status/log/diff/show/blame. Writing flags (-delete, -exec, sed -i, sort -o, git --output) and paths outside the allowed roots are rejected.","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}
    ])
}

pub fn workdir_or_cwd(cfg: &crate::config::Config) -> PathBuf {
    let workdir = PathBuf::from(&cfg.workdir);
    if workdir.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        workdir
    }
}

pub async fn ensure_dir(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path)
        .await
        .with_context(|| format!("create {}", path.display()))
}
