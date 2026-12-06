//! The brain: plan, synthesise, verify.
//!
//! Default is a direct OpenAI-compatible HTTP call with a real preflight and a
//! fallback chain. `via = "session"` keeps the old behaviour (a child session of
//! the current chat) but uses polling instead of the 360 s `wait` endpoint.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::api::Api;
use crate::config::{Config, ModelRef, cache_path, home};

pub const BRAIN_SYSTEM: &str = "You are the planning brain of an orchestrator. Answer the request exactly as asked, in the requested format, with no preamble and no commentary. Always answer in the language of the task text (English unless the task is written in another language) — never switch language on your own.";

/// Extra preference list tried when `model = "auto"`. Empty by default: the engine's
/// default model, `[brain] fallback` and the endpoint's own model list are enough.
const FALLBACK_PREFERENCE: [&str; 0] = [];

/// Total time spent retrying transport failures across every model before giving
/// up. Sized for a proxy outage (502 for a minute), not for an afternoon.
const RETRY_BUDGET: Duration = Duration::from_secs(60);

/// First retry delay; doubled per attempt, plus up to 50 % jitter.
const RETRY_BASE: Duration = Duration::from_millis(500);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(16);

/// How one failed brain request should be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// 5xx, 408, 429 or a transport error (timeout, DNS, connect): retry.
    Retryable,
    /// Any other 4xx: request, auth or configuration problem; retrying cannot help.
    Fatal,
}

pub fn classify_status(status: u16) -> ErrorClass {
    if (500..600).contains(&status) || status == 408 || status == 429 {
        ErrorClass::Retryable
    } else if (400..500).contains(&status) {
        ErrorClass::Fatal
    } else {
        ErrorClass::Retryable
    }
}

/// One model's failed request. Kept separate from `anyhow` so the fallback loop
/// can tell an endpoint-wide auth failure from a model-specific 404.
#[derive(Debug)]
struct ModelError {
    model: String,
    status: Option<u16>,
    class: ErrorClass,
    elapsed: Duration,
    detail: String,
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = match self.status {
            Some(status) => format!("HTTP {status}"),
            None => "transport error".to_string(),
        };
        write!(
            f,
            "brain model {} {outcome} after {} ms: {}",
            self.model,
            self.elapsed.as_millis(),
            self.detail
        )
    }
}

impl std::error::Error for ModelError {}

fn jittered_backoff(attempt: u32) -> Duration {
    let base = RETRY_BASE
        .saturating_mul(2u32.saturating_pow(attempt.min(5)))
        .min(RETRY_MAX_DELAY);
    let spread = (base.as_millis() / 2) as u64;
    let extra = if spread == 0 {
        0
    } else {
        let seed = now_ms().unsigned_abs() ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        seed % spread
    };
    base + Duration::from_millis(extra)
}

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
        deadline: Instant,
    ) -> std::result::Result<ChatReply, ModelError> {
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
        let mut attempt = 0u32;
        loop {
            let started = Instant::now();
            let remaining = deadline.saturating_duration_since(started);
            // A hanging endpoint must not eat the whole retry budget in one call.
            let timeout = self.timeout.min(remaining.max(Duration::from_secs(1)));
            let response = self
                .client
                .post(format!("{}/chat/completions", self.base_url))
                .bearer_auth(&self.api_key)
                .timeout(timeout)
                .json(&body)
                .send()
                .await;
            let elapsed = started.elapsed();
            let failure = match response {
                Ok(response) => {
                    let status = response.status();
                    let text = match read_body(response).await {
                        Ok(text) => text,
                        Err(detail) => {
                            // Retryable: the endpoint produced an unusable body.
                            return Err(ModelError {
                                model: model.to_string(),
                                status: Some(status.as_u16()),
                                class: ErrorClass::Retryable,
                                elapsed,
                                detail,
                            });
                        }
                    };
                    if status.is_success() {
                        let payload: Value =
                            serde_json::from_str(&text).map_err(|_| ModelError {
                                model: model.to_string(),
                                status: Some(status.as_u16()),
                                class: ErrorClass::Retryable,
                                elapsed,
                                detail: format!("non-JSON response: {}", head(&text)),
                            })?;
                        return parse_chat(&payload).map_err(|err| ModelError {
                            model: model.to_string(),
                            status: Some(status.as_u16()),
                            class: ErrorClass::Retryable,
                            elapsed,
                            detail: err.to_string(),
                        });
                    }
                    ModelError {
                        model: model.to_string(),
                        status: Some(status.as_u16()),
                        class: classify_status(status.as_u16()),
                        elapsed,
                        detail: head(&text),
                    }
                }
                Err(err) => ModelError {
                    model: model.to_string(),
                    status: None,
                    class: ErrorClass::Retryable,
                    elapsed,
                    detail: err.to_string(),
                },
            };
            // One line per failed request: model, status, elapsed. `rorch logs`
            // additionally records these through the engine's warn events.
            eprintln!("[rorch] {failure}");
            if failure.class == ErrorClass::Fatal {
                return Err(failure);
            }
            let delay = jittered_backoff(attempt);
            attempt = attempt.saturating_add(1);
            if crate::deadline::std_at(delay) >= deadline {
                return Err(failure);
            }
            tokio::time::sleep(delay).await;
        }
    }

    async fn chat_with_fallback(
        &self,
        messages: &[Value],
        tools: Option<&Value>,
    ) -> Result<ChatReply> {
        let mut errors: Vec<String> = Vec::new();
        for model in self.candidates() {
            // Each model gets its own retry budget. A shared deadline meant the
            // first model could burn it all and the fallbacks were never tried.
            let deadline = crate::deadline::std_at(RETRY_BUDGET);
            match self.complete(&model, messages, tools, None, deadline).await {
                Ok(reply) => return Ok(reply),
                Err(err) => {
                    let endpoint_auth =
                        err.class == ErrorClass::Fatal && matches!(err.status, Some(401 | 403));
                    errors.push(err.to_string());
                    if endpoint_auth {
                        errors.push(
                            "endpoint rejected the credentials; not trying further models"
                                .to_string(),
                        );
                        break;
                    }
                }
            }
        }
        Err(anyhow!("all brain models failed: {}", errors.join(" | ")))
    }

    pub async fn preflight(&self) -> Result<Duration> {
        let start = Instant::now();
        let messages = vec![json!({"role":"user","content":"ping"})];
        let deadline = crate::deadline::std_at(self.timeout);
        self.complete(&self.model, &messages, None, Some(5), deadline)
            .await
            .map_err(anyhow::Error::new)?;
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

/// Brain for `--no-brain`: every LLM call fails immediately, so the engine uses
/// its local plan and reports verification as `unverified` without touching a model.
pub struct DisabledBrain;

#[async_trait]
impl Brain for DisabledBrain {
    async fn ask(&self, _prompt: &str) -> Result<String> {
        bail!("brain disabled by --no-brain")
    }

    fn label(&self) -> String {
        "disabled (--no-brain: local plan, verification left to the operator)".to_string()
    }

    fn model(&self) -> String {
        "disabled".to_string()
    }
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
    let deadline = crate::deadline::std_at(Duration::from_secs(20));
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

/// Largest brain response we accept; a runaway body must not swap the machine.
const MAX_BODY: usize = 16 * 1024 * 1024;

/// Read a response body with a hard cap. Returns the error text instead of a
/// String when the body is too large or the stream breaks mid-flight.
async fn read_body(mut response: reqwest::Response) -> std::result::Result<String, String> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > MAX_BODY {
                    return Err(format!("response larger than {MAX_BODY} bytes"));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => return Err(format!("body read failed: {err}")),
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_and_rate_limit_statuses_are_retryable() {
        for status in [408u16, 429, 500, 502, 503, 504] {
            assert_eq!(
                classify_status(status),
                ErrorClass::Retryable,
                "HTTP {status} must be retried"
            );
        }
    }

    #[test]
    fn auth_and_request_errors_are_fatal() {
        for status in [400u16, 401, 403, 404, 422] {
            assert_eq!(
                classify_status(status),
                ErrorClass::Fatal,
                "HTTP {status} must fail fast"
            );
        }
    }

    #[test]
    fn backoff_grows_exponentially_with_bounded_jitter() {
        for attempt in 0..6 {
            let delay = jittered_backoff(attempt);
            let base = RETRY_BASE * 2u32.pow(attempt);
            assert!(delay >= base, "attempt {attempt}: {delay:?} < {base:?}");
            assert!(
                delay <= base + base / 2,
                "attempt {attempt}: {delay:?} exceeds {base:?} plus jitter"
            );
        }
        let capped = jittered_backoff(9);
        assert!(capped <= RETRY_MAX_DELAY + RETRY_MAX_DELAY / 2);
    }

    #[tokio::test]
    async fn disabled_brain_fails_without_a_model_call() {
        let err = DisabledBrain.ask("plan").await.unwrap_err();
        assert!(err.to_string().contains("--no-brain"));
        assert_eq!(DisabledBrain.model(), "disabled");
    }
}
