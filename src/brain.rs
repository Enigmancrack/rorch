//! The brain: plan, synthesise, verify.
//!
//! Default is a direct OpenAI-compatible HTTP call with a real preflight and a
//! fallback chain. `via = "session"` keeps the old behaviour (a child session of
//! the current chat) but uses polling instead of the 360 s `wait` endpoint.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::api::Api;
use crate::config::{Config, ModelRef, cache_path, home};

pub const BRAIN_SYSTEM: &str = "You are the planning brain of an orchestrator. Answer the request exactly as asked, in the requested format, with no preamble and no commentary. Always answer in the language of the task text (English unless the task is written in another language) — never switch language on your own.";

/// Extra preference list tried when `model = "auto"`. Empty by default: the engine's
/// default model, `[brain] fallback` and the endpoint's own model list are enough.
const FALLBACK_PREFERENCE: [&str; 0] = [];

#[derive(Debug, Clone, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, Default)]
pub struct ChatReply {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
}

#[async_trait]
pub trait Brain: Send + Sync {
    async fn ask(&self, prompt: &str) -> Result<String>;

    async fn chat(&self, _messages: &[Value], _tools: Option<&Value>) -> Result<ChatReply> {
        bail!("this brain back-end does not support tools")
    }

    fn label(&self) -> String;

    fn model(&self) -> String;
}

pub struct HttpBrain {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    fallbacks: Vec<String>,
    temperature: f64,
    timeout: Duration,
    source: String,
}

impl HttpBrain {
    pub async fn new(cfg: &Config) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .context("build brain client")?;
        let (model, source) = resolve_model(cfg).await;
        Ok(Self {
            client,
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            api_key: cfg.api_key.clone(),
            model,
            fallbacks: cfg.fallback_models.clone(),
            temperature: cfg.temperature,
            timeout: Duration::from_secs(cfg.brain_timeout.max(30)),
            source,
        })
    }

    fn candidates(&self) -> Vec<String> {
        let mut list = vec![self.model.clone()];
        for model in &self.fallbacks {
            if !model.is_empty() && !list.contains(model) {
                list.push(model.clone());
            }
        }
        list
    }

    async fn complete(
        &self,
        model: &str,
        messages: &[Value],
        tools: Option<&Value>,
        max_tokens: Option<u32>,
    ) -> Result<ChatReply> {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "temperature": self.temperature,
        });
        if let Some(tools) = tools
            && tools.as_array().map(|a| !a.is_empty()).unwrap_or(false)
        {
            body["tools"] = tools.clone();
        }
        if let Some(max) = max_tokens {
            body["max_tokens"] = json!(max);
        }
        let mut attempt = 0;
        loop {
            let response = self
                .client
                .post(format!("{}/chat/completions", self.base_url))
                .bearer_auth(&self.api_key)
                .timeout(self.timeout)
                .json(&body)
                .send()
                .await;
            match response {
                Ok(response) => {
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    if status.is_success() {
                        let payload: Value = serde_json::from_str(&text)
                            .with_context(|| format!("brain returned non-JSON: {}", head(&text)))?;
                        return parse_chat(&payload);
                    }
                    let retryable = status.is_server_error()
                        || status.as_u16() == 429
                        || status.as_u16() == 408;
                    if !retryable || attempt >= 2 {
                        bail!("brain model {model} HTTP {status}: {}", head(&text));
                    }
                }
                Err(err) => {
                    if attempt >= 2 {
                        bail!("brain model {model} transport error: {err}");
                    }
                }
            }
            let backoff =
                Duration::from_millis(400 * (1 << attempt)).min(Duration::from_millis(2_000));
            attempt += 1;
            tokio::time::sleep(backoff).await;
        }
    }

    async fn chat_with_fallback(
        &self,
        messages: &[Value],
        tools: Option<&Value>,
    ) -> Result<ChatReply> {
        let mut errors: Vec<String> = Vec::new();
        for model in self.candidates() {
            match self.complete(&model, messages, tools, None).await {
                Ok(reply) => return Ok(reply),
                Err(err) => errors.push(err.to_string()),
            }
        }
        Err(anyhow!(
            "all brain models failed: {}",
            errors.join(" | ").chars().take(800).collect::<String>()
        ))
    }

    pub async fn preflight(&self) -> Result<Duration> {
        let start = std::time::Instant::now();
        let messages = vec![json!({"role":"user","content":"ping"})];
        self.complete(&self.model, &messages, None, Some(5)).await?;
        Ok(start.elapsed())
    }
}

#[async_trait]
impl Brain for HttpBrain {
    async fn ask(&self, prompt: &str) -> Result<String> {
        let messages = vec![
            json!({"role":"system","content":BRAIN_SYSTEM}),
            json!({"role":"user","content":prompt}),
        ];
        Ok(self.chat_with_fallback(&messages, None).await?.text)
    }

    async fn chat(&self, messages: &[Value], tools: Option<&Value>) -> Result<ChatReply> {
        self.chat_with_fallback(messages, tools).await
    }

    fn label(&self) -> String {
        format!("{} ({}, {})", self.model, self.source, self.base_url)
    }

    fn model(&self) -> String {
        self.model.clone()
    }
}

pub struct SessionBrain {
    api: Arc<Api>,
    parent: String,
    agent: String,
    timeout: Duration,
    model: String,
    model_ref: Option<ModelRef>,
}

impl SessionBrain {
    pub fn new(cfg: &Config, api: Arc<Api>, parent: String) -> Self {
        let model_ref = if cfg.model != "auto" && cfg.model.contains('/') {
            ModelRef::parse(&cfg.model)
        } else {
            None
        };
        Self {
            api,
            parent,
            agent: cfg.brain_agent.clone(),
            timeout: Duration::from_secs(cfg.brain_timeout.max(60)),
            model: model_ref
                .as_ref()
                .map(|m| format!("{}/{}", m.provider, m.id))
                .unwrap_or_else(|| "session default".to_string()),
            model_ref,
        }
    }
}

#[async_trait]
impl Brain for SessionBrain {
    async fn ask(&self, prompt: &str) -> Result<String> {
        let started = now_ms();
        let session = self
            .api
            .create_session(
                &self.parent,
                "🧠 rorch · brain",
                &self.agent,
                self.model_ref.as_ref(),
            )
            .await?;
        self.api
            .prompt(&session, &format!("{BRAIN_SYSTEM}\n\n{prompt}"))
            .await?;
        let info = self.api.wait_idle(&session, started, self.timeout).await?;
        let (text, _, _) = self.api.export_text(&session).await?;
        if text.trim().is_empty() {
            bail!(
                "session brain returned no text (outcome {:?})",
                info.outcome.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(text)
    }

    fn label(&self) -> String {
        format!(
            "{} (this session's model, child agent {})",
            self.model, self.agent
        )
    }

    fn model(&self) -> String {
        self.model.clone()
    }
}

pub async fn make_brain(cfg: &Config, api: Arc<Api>) -> Result<Arc<dyn Brain>> {
    let parent = cfg.parent_session();
    if cfg.via == "session" && !parent.is_empty() {
        return Ok(Arc::new(SessionBrain::new(cfg, api, parent)));
    }
    if cfg.via == "session" && parent.is_empty() {
        eprintln!("[rorch] via=session without a chat session — falling back to HTTP brain");
    }
    Ok(Arc::new(HttpBrain::new(cfg).await?))
}

// --- model discovery -------------------------------------------------------

pub async fn list_models(base_url: &str, api_key: &str, timeout: u64) -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .build()?;
    let payload: Value = client
        .get(format!("{}/models", base_url.trim_end_matches('/')))
        .bearer_auth(api_key)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let items = payload
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(items
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
        .collect())
}

pub async fn probe(base_url: &str, api_key: &str, model: &str, timeout: u64) -> bool {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    let body = json!({
        "model": model,
        "messages": [{"role":"user","content":"ping"}],
        "max_tokens": 1
    });
    match client
        .post(format!(
            "{}/chat/completions",
            base_url.trim_end_matches('/')
        ))
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
    {
        Ok(response) => response.status().is_success(),
        Err(_) => false,
    }
}

pub fn engine_default_model() -> String {
    let path = home().join(".config/opencode/opencode.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    payload
        .get("model")
        .and_then(Value::as_str)
        .map(|m| m.rsplit('/').next().unwrap_or(m).to_string())
        .unwrap_or_default()
}

async fn cached_model(base_url: &str, api_key: &str) -> Option<String> {
    let text = std::fs::read_to_string(cache_path()).ok()?;
    let payload: Value = serde_json::from_str(&text).ok()?;
    if payload.get("base_url").and_then(Value::as_str) != Some(base_url) {
        return None;
    }
    let ts = payload.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
    if now_s() - ts > 6.0 * 3600.0 {
        return None;
    }
    let model = payload.get("model").and_then(Value::as_str)?.to_string();
    if probe(base_url, api_key, &model, 5).await {
        Some(model)
    } else {
        None
    }
}

fn remember_model(base_url: &str, model: &str) {
    let path = cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = json!({"base_url": base_url, "model": model, "ts": now_s()});
    let _ = std::fs::write(path, payload.to_string());
}

pub async fn resolve_model(cfg: &Config) -> (String, String) {
    let configured = cfg.model.trim();
    if !configured.is_empty() && configured != "auto" {
        return (configured.to_string(), "config".into());
    }
    if let Some(model) = cached_model(&cfg.base_url, &cfg.api_key).await {
        return (model, "cache".into());
    }
    let available = match list_models(&cfg.base_url, &cfg.api_key, 8).await {
        Ok(models) => models,
        Err(err) => return ("auto".into(), format!("unresolved: {err}")),
    };
    let mut candidates: Vec<String> = Vec::new();
    for model in [engine_default_model()]
        .into_iter()
        .chain(FALLBACK_PREFERENCE.iter().map(|s| s.to_string()))
        .chain(cfg.fallback_models.iter().cloned())
        .chain(available.iter().take(6).cloned())
    {
        if model.is_empty() || !available.contains(&model) || candidates.contains(&model) {
            continue;
        }
        candidates.push(model);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    for model in candidates {
        if std::time::Instant::now() >= deadline {
            break;
        }
        if probe(&cfg.base_url, &cfg.api_key, &model, 6).await {
            remember_model(&cfg.base_url, &model);
            return (model, "probe".into());
        }
    }
    ("auto".into(), "unresolved: no listed model answered".into())
}

fn parse_chat(payload: &Value) -> Result<ChatReply> {
    let choice = payload
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or_else(|| {
            anyhow!(
                "brain response has no choices: {}",
                head(&payload.to_string())
            )
        })?;
    let message = choice.get("message").unwrap_or(&Value::Null);
    let text = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let function = call.get("function").unwrap_or(&Value::Null);
            let args = function
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .unwrap_or(Value::Null);
            tool_calls.push(ToolCall {
                id: call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                args,
            });
        }
    }
    Ok(ChatReply { text, tool_calls })
}

fn head(text: &str) -> String {
    text.chars().take(400).collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
