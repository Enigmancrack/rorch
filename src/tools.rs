//! Read-only tools for in-process workers: no writes, no deletes, bounded output.

use std::path::{Path, PathBuf};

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
    cmd.arg("--").arg(pattern).arg(target);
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

pub async fn shell(command: &str, allowed: &[String]) -> Result<String, ToolError> {
    let parts: Vec<&str> = command.split_whitespace().collect();
    let Some(binary) = parts.first() else {
        return Err(ToolError::Rejected("empty command".into()));
    };
    let binary = Path::new(binary)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if binary == "git" {
        let sub = parts.get(1).copied().unwrap_or("");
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
    if parts
        .iter()
        .any(|t| t.starts_with('>') || matches!(*t, "|" | "&&" | ";" | "||" | "&" | "`" | "$("))
    {
        return Err(ToolError::Rejected(
            "pipes and redirection are not allowed".into(),
        ));
    }
    let cwd = roots(allowed)
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."));
    let mut cmd = Command::new(binary);
    cmd.args(&parts[1..]).current_dir(&cwd);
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
        {"type":"function","function":{"name":"shell","description":"Read-only shell. Allowlist: rg, ls, cat, head, tail, wc, find, git status/log/diff/show.","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}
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
