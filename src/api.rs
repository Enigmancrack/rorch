//! OpenCode server client: direct HTTP instead of spawning `opencode api` processes.
//!
//! The engine writes `~/.local/state/opencode/service.json` with the live URL and a
//! password. We talk to that server with Basic auth (`opencode:<password>`) and poll
//! `GET /api/session/{id}` for `outcome`/`time.idle` instead of using the
//! experimental long-poll `wait`, which has a hard ~360 s client timeout.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::{Config, ModelRef, service_path};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionTime {
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub updated: Option<i64>,
    #[serde(default)]
    pub busy: Option<i64>,
    #[serde(default)]
    pub idle: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionInfo {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, rename = "parentID")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub time: SessionTime,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub tokens: TokenInfo,
    #[serde(default)]
    pub model: Option<ModelRefJson>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TokenInfo {
    #[serde(default)]
    pub output: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelRefJson {
    #[serde(default, rename = "providerID")]
    pub provider: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub variant: Option<String>,
}

impl ModelRefJson {
    pub fn as_ref_model(&self) -> Option<ModelRef> {
        if self.provider.is_empty() || self.id.is_empty() {
            return None;
        }
        Some(ModelRef {
            provider: self.provider.clone(),
            id: self.id.clone(),
            variant: self.variant.clone(),
        })
    }
}

#[derive(Clone)]
pub struct Api {
    client: reqwest::Client,
    base: String,
    password: String,
    pid: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ServiceFile {
    url: String,
    password: String,
    #[serde(default)]
    pid: Option<i64>,
}

impl Api {
    pub fn new(cfg: &Config) -> Result<Self> {
        let (base, password, pid) = if !cfg.api_url.is_empty() {
            (cfg.api_url.clone(), cfg.api_password.clone(), None)
        } else {
            let path = service_path();
            let text = std::fs::read_to_string(&path).with_context(|| {
                format!(
                    "OpenCode service file missing at {} — is the engine running?",
                    path.display()
                )
            })?;
            let service: ServiceFile =
                serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
            (
                service.url,
                if cfg.api_password.is_empty() {
                    service.password
                } else {
                    cfg.api_password.clone()
                },
                service.pid,
            )
        };
        if base.is_empty() {
            bail!("OpenCode server URL is empty");
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .context("build http client")?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            password,
            pid,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn pid(&self) -> Option<i64> {
        self.pid
    }

    pub fn still_alive(&self) -> bool {
        match self.pid {
            Some(pid) => crate::platform::process_alive(pid),
            None => true,
        }
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let url = format!("{}{}", self.base, path);
        let deadline = crate::deadline::tokio_at(timeout);
        // Only idempotent requests are retried. A retried POST can create a second
        // session or a second prompt — two children writing the same files — so the
        // only safe retry for a POST is an explicit 429 that the server never applied.
        let idempotent = method == reqwest::Method::GET || method == reqwest::Method::HEAD;
        let retries = if idempotent { 3 } else { 2 };
        let mut last_error = None;
        for attempt in 0..retries {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut builder = self
                .client
                .request(method.clone(), &url)
                .basic_auth("opencode", Some(&self.password))
                .timeout(remaining);
            if let Some(body) = body {
                builder = builder.json(body);
            }
            match builder.send().await {
                Ok(response) => {
                    let status = response.status();
                    let text = read_body(response, method.as_str(), path).await?;
                    if status.is_success() {
                        if text.trim().is_empty() {
                            return Ok(Value::Null);
                        }
                        return serde_json::from_str(&text)
                            .with_context(|| format!("{method} {path} returned non-JSON"));
                    }
                    if status.as_u16() == 401 || status.as_u16() == 403 {
                        bail!(
                            "{method} {path} unauthorized (HTTP {status}) — service password changed?"
                        );
                    }
                    if status.as_u16() == 404 {
                        bail!("{method} {path} not found (HTTP 404)");
                    }
                    let retryable = status.is_server_error() || status.as_u16() == 429;
                    let safe_retry = idempotent || status.as_u16() == 429;
                    last_error = Some(anyhow!(
                        "{method} {path} HTTP {status}: {}",
                        text.chars().take(300).collect::<String>()
                    ));
                    if !retryable || !safe_retry || attempt + 1 == retries {
                        break;
                    }
                }
                Err(err) => {
                    last_error = Some(anyhow!("{method} {path} transport error: {err}"));
                    // A POST transport error is ambiguous: the request may have been
                    // applied. Never replay it.
                    if !idempotent || attempt + 1 == retries {
                        break;
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300 * (1 << attempt)).min(remaining)).await;
        }
        if tokio::time::Instant::now() >= deadline {
            let detail = last_error.map(|err| format!(": {err}")).unwrap_or_default();
            bail!(
                "{method} {path} timed out after {} ms{detail}",
                timeout.as_millis()
            );
        }
        Err(last_error.unwrap_or_else(|| anyhow!("{method} {path} failed")))
    }

    async fn get(&self, path: &str, timeout: u64) -> Result<Value> {
        self.request(
            reqwest::Method::GET,
            path,
            None,
            Duration::from_secs(timeout),
        )
        .await
    }

    async fn post(&self, path: &str, body: Option<&Value>, timeout: u64) -> Result<Value> {
        self.request(
            reqwest::Method::POST,
            path,
            body,
            Duration::from_secs(timeout),
        )
        .await
    }

    pub async fn create_session(
        &self,
        parent: &str,
        title: &str,
        agent: &str,
        model: Option<&ModelRef>,
    ) -> Result<String> {
        let mut body = json!({
            "title": title,
            "agent": agent,
        });
        if !parent.is_empty() {
            body["parentID"] = json!(parent);
        }
        if let Some(model) = model {
            body["model"] = model.to_json();
        }
        let payload = self.post("/api/session", Some(&body), 60).await?;
        let data = unwrap_data(payload);
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| data.get("sessionID").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            bail!(
                "create session returned no id: {}",
                data.to_string().chars().take(300).collect::<String>()
            );
        }
        Ok(id)
    }

    /// Tell `parent` that `child` is a worker running under it, using the same
    /// `<background-result kind="subagent">` envelope the OpenCode server writes for its own
    /// background subagents. Sent with `resume: false`, so the card lands in the parent's inbox
    /// and the TUI shows it on the parent's next turn instead of waking the operator's chat with
    /// an extra model call per worker.
    ///
    /// The message id is derived from the child id: sending the same worker again returns the
    /// original card instead of adding a second one.
    pub async fn link_subagent(
        &self,
        parent: &str,
        child: &str,
        title: &str,
        agent: &str,
    ) -> Result<()> {
        if parent.is_empty() || child.is_empty() {
            bail!("link subagent needs both parent and child session ids");
        }
        let label = attribute_safe(title);
        let text = format!(
            "<background-result kind=\"subagent\" sessionID=\"{child}\" state=\"running\" \
             description=\"{label}\">\nSubagent {agent} is running in session {child} \
             ({label}).\n</background-result>"
        );
        let body = json!({
            "id": subagent_card_id(child),
            "text": text,
            "description": title,
            "metadata": {
                "source": "subagent",
                "childID": child,
                "agent": agent,
                "state": "running",
            },
            "resume": false,
        });
        self.post(&format!("/api/session/{parent}/synthetic"), Some(&body), 30)
            .await?;
        Ok(())
    }

    pub async fn prompt(&self, session: &str, text: &str) -> Result<()> {
        let body = json!({ "text": text });
        self.post(&format!("/api/session/{session}/prompt"), Some(&body), 60)
            .await?;
        Ok(())
    }

    pub async fn info(&self, session: &str) -> Result<SessionInfo> {
        let payload = self.get(&format!("/api/session/{session}"), 30).await?;
        let data = unwrap_data(payload);
        let mut info: SessionInfo =
            serde_json::from_value(data.clone()).context("parse session info")?;
        if info.id.is_empty() {
            info.id = session.to_string();
        }
        Ok(info)
    }

    pub async fn interrupt(&self, session: &str) -> Result<()> {
        self.post(
            &format!("/api/session/{session}/interrupt"),
            Some(&json!({})),
            30,
        )
        .await?;
        Ok(())
    }

    /// Every session on the server, roots and children (`/api/session?roots=false`).
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let payload = self.get("/api/session?roots=false", 30).await?;
        let data = unwrap_data(payload);
        let Value::Array(items) = data else {
            bail!(
                "session list is not an array: {}",
                data.to_string().chars().take(200).collect::<String>()
            );
        };
        let mut sessions = Vec::with_capacity(items.len());
        for item in items {
            match serde_json::from_value::<SessionInfo>(item) {
                Ok(info) => sessions.push(info),
                Err(err) => tracing::warn!(%err, "skip unparsable session"),
            }
        }
        Ok(sessions)
    }

    pub async fn delete_session(&self, session: &str) -> Result<()> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/session/{session}"),
            None,
            Duration::from_secs(30),
        )
        .await?;
        Ok(())
    }

    pub async fn export(&self, session: &str) -> Result<Value> {
        let payload = self
            .get(&format!("/api/experimental/session/{session}/export"), 120)
            .await?;
        Ok(unwrap_data(payload))
    }

    /// Assistant text + (output tokens, cost) from a session export.
    pub async fn export_text(&self, session: &str) -> Result<(String, i64, f64)> {
        let data = self.export(session).await?;
        let mut texts: Vec<String> = Vec::new();
        for message in data
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
            if kind != "assistant" {
                continue;
            }
            if let Some(content) = message.get("content").and_then(Value::as_array) {
                for part in content {
                    if part.get("type").and_then(Value::as_str) == Some("text")
                        && let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.trim().is_empty()
                    {
                        texts.push(text.to_string());
                    }
                }
            } else if let Some(text) = message.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                texts.push(text.to_string());
            }
        }
        let info = data.get("info").cloned().unwrap_or(Value::Null);
        let tokens = info
            .get("tokens")
            .and_then(|t| t.get("output"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let cost = info.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
        Ok((texts.join("\n\n").trim().to_string(), tokens, cost))
    }

    /// Poll until the session's last run has an outcome (or the deadline hits).
    pub async fn wait_idle(
        &self,
        session: &str,
        started_ms: i64,
        timeout: Duration,
    ) -> Result<SessionInfo> {
        let deadline = crate::deadline::tokio_at(timeout);
        let mut delay_ms = 700u64;
        loop {
            let info = tokio::time::timeout_at(deadline, self.info(session))
                .await
                .map_err(|_| {
                    anyhow!(
                        "session {session} did not finish within {}s",
                        timeout.as_secs()
                    )
                })??;
            let finished = info.outcome.is_some()
                || info
                    .time
                    .idle
                    .map(|idle| idle >= started_ms)
                    .unwrap_or(false);
            if finished {
                return Ok(info);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "session {session} did not finish within {}s",
                    timeout.as_secs()
                );
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(Duration::from_millis(delay_ms).min(remaining)).await;
            delay_ms = (delay_ms + 500).min(3000);
        }
    }

    pub async fn session_model(&self, session: &str) -> Option<ModelRef> {
        let info = self.info(session).await.ok()?;
        info.model.and_then(|m| m.as_ref_model())
    }

    /// Cheap reachability check used by `rorch doctor`.
    pub async fn health(&self) -> Result<usize> {
        let payload = self.get("/api/session", 10).await?;
        let data = unwrap_data(payload);
        Ok(data.as_array().map(|items| items.len()).unwrap_or(0))
    }
}

/// Largest response accepted from the OpenCode server. A runaway body is a server
/// bug, not something to buffer until the machine swaps.
const MAX_BODY: usize = 16 * 1024 * 1024;

async fn read_body(mut response: reqwest::Response, method: &str, path: &str) -> Result<String> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > MAX_BODY {
                    bail!("{method} {path} response larger than {MAX_BODY} bytes");
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => bail!("{method} {path} body read failed: {err}"),
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn unwrap_data(value: Value) -> Value {
    match value {
        Value::Object(mut map) => match map.remove("data") {
            Some(data) if !data.is_null() => data,
            _ => Value::Object(map),
        },
        other => other,
    }
}

/// Stable message id for a worker card: `msg_` + the alphanumeric tail of the child session id.
/// Posting the same worker twice therefore returns the original card.
pub fn subagent_card_id(child: &str) -> String {
    let tail: String = child
        .strip_prefix("ses_")
        .unwrap_or(child)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    format!("msg_rorch_{tail}")
}

/// Keep a title safe inside the `description="…"` attribute of the card envelope.
fn attribute_safe(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '"' => '\'',
            '<' => '(',
            '>' => ')',
            '\n' | '\r' | '\t' => ' ',
            other => other,
        })
        .collect()
}

pub fn service_file_path() -> PathBuf {
    service_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_pid_liveness_works_without_procfs() {
        let api = Api {
            client: reqwest::Client::new(),
            base: String::new(),
            password: String::new(),
            pid: Some(i64::from(std::process::id())),
        };
        assert!(api.still_alive());
    }

    #[test]
    fn invalid_service_pid_is_not_alive() {
        let api = Api {
            client: reqwest::Client::new(),
            base: String::new(),
            password: String::new(),
            pid: Some(i64::MAX),
        };
        assert!(!api.still_alive());
    }

    #[tokio::test]
    async fn request_retry_budget_is_one_overall_deadline() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/slow"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(json!({"ok": true})),
            )
            .mount(&server)
            .await;
        let api = Api::new(&Config {
            api_url: server.uri(),
            ..Config::default()
        })
        .unwrap();
        let started = tokio::time::Instant::now();
        let error = api
            .request(
                reqwest::Method::GET,
                "/slow",
                None,
                Duration::from_millis(100),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_millis(400));
    }
}
