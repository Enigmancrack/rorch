//! Runtime configuration: config file -> environment -> defaults.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;

pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn config_dir() -> &'static str {
    ".config/rorch"
}

pub(crate) fn data_dir() -> &'static str {
    ".local/share/rorch"
}

pub fn config_path() -> PathBuf {
    if let Some(v) = env_str("RORCH_CONFIG") {
        return PathBuf::from(v);
    }
    home().join(config_dir()).join("config.toml")
}

pub fn key_path() -> PathBuf {
    if let Some(v) = env_str("RORCH_KEY_FILE") {
        return PathBuf::from(v);
    }
    home().join(config_dir()).join("api_key")
}

pub fn store_path() -> PathBuf {
    if let Some(v) = env_str("RORCH_STORE") {
        return PathBuf::from(v);
    }
    home().join(data_dir()).join("runs.sqlite")
}

pub fn bus_path() -> PathBuf {
    if let Some(v) = env_str("RORCH_BUS_DB") {
        return PathBuf::from(v);
    }
    home().join(data_dir()).join("bus.sqlite")
}

pub fn service_path() -> PathBuf {
    if let Some(v) = env_str("RORCH_SERVICE") {
        return PathBuf::from(v);
    }
    home().join(".local/state/opencode/service.json")
}

pub fn cache_path() -> PathBuf {
    home().join(".cache/rorch/models.json")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub id: String,
    pub variant: Option<String>,
}

impl ModelRef {
    pub fn parse(raw: &str) -> Option<Self> {
        let (provider, rest) = raw.split_once('/')?;
        let (id, variant) = match rest.split_once('#') {
            Some((id, variant)) => (id, Some(variant.to_string())),
            None => (rest, None),
        };
        if provider.is_empty() || id.is_empty() {
            return None;
        }
        Some(Self {
            provider: provider.to_string(),
            id: id.to_string(),
            variant,
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("providerID".into(), self.provider.clone().into());
        map.insert("id".into(), self.id.clone().into());
        if let Some(variant) = &self.variant {
            map.insert("variant".into(), variant.clone().into());
        }
        serde_json::Value::Object(map)
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f64,
    pub max_tasks: usize,
    pub max_parallel: usize,
    pub max_rounds: u32,
    pub max_consults: u32,
    pub request_timeout: u64,
    pub via: String,
    pub brain_agent: String,
    pub executor: String,
    pub worker_timeout: u64,
    pub task_timeout: u64,
    pub brain_timeout: u64,
    pub max_steps: usize,
    pub workdir: String,
    pub allowed_roots: Vec<String>,
    pub opencode_bin: String,
    pub subagent_model: String,
    pub auto_approve: bool,
    pub role_agents: HashMap<String, String>,
    /// When non-empty every worker role uses this agent, so all sessions carry one label.
    pub override_agent: String,
    /// Create worker sessions as top-level sessions instead of children of the current chat.
    pub top_level: bool,
    /// Session created for this run when rorch was started outside a chat session.
    pub run_parent: String,
    /// Post a `subagent` card into the parent session so the TUI nests the worker under the run.
    pub link_parent: bool,
    pub title_template: String,
    pub api_url: String,
    pub api_password: String,
    pub keep_children: bool,
    pub retention_days: u64,
    pub preflight: bool,
    pub fallback_models: Vec<String>,
    pub mcpfs: McpfsConfig,
    pub config_file: PathBuf,
    /// Problems found while loading (parse errors, unknown executor values,
    /// numbers that had to be clamped). `--strict` turns them into a hard error
    /// instead of silently running on defaults.
    pub problems: Vec<String>,
}

/// Executors the worker can actually dispatch to.
pub const EXECUTORS: [&str; 4] = ["session", "subagent", "llm", "tools"];

pub fn is_valid_executor(name: &str) -> bool {
    EXECUTORS.contains(&name)
}

/// Defaults for `rorch mcpfs`; CLI flags win over the config file.
#[derive(Debug, Clone)]
pub struct McpfsConfig {
    pub mountpoint: String,
    pub binary: String,
    pub wait: u64,
    pub servers: Vec<String>,
}

impl Default for McpfsConfig {
    fn default() -> Self {
        Self {
            mountpoint: String::new(),
            binary: String::new(),
            wait: 45,
            servers: Vec::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:3334/v1".into(),
            api_key: "local".into(),
            model: "auto".into(),
            temperature: 0.2,
            max_tasks: 8,
            max_parallel: 4,
            max_rounds: 2,
            max_consults: 2,
            request_timeout: 600,
            via: "http".into(),
            brain_agent: "general".into(),
            executor: "session".into(),
            worker_timeout: 900,
            task_timeout: 1800,
            brain_timeout: 180,
            max_steps: 6,
            workdir: String::new(),
            allowed_roots: Vec::new(),
            opencode_bin: "opencode".into(),
            subagent_model: String::new(),
            auto_approve: true,
            role_agents: default_role_agents(),
            override_agent: String::new(),
            // Children by default: workers are parallel sub-agents of the run that started them,
            // which is how the TUI panel and the mobile app present sub-agents.
            top_level: false,
            run_parent: String::new(),
            link_parent: true,
            title_template: "rorch: {role} · {short} · {run}".into(),
            api_url: String::new(),
            api_password: String::new(),
            keep_children: true,
            retention_days: 14,
            preflight: true,
            fallback_models: Vec::new(),
            mcpfs: McpfsConfig::default(),
            config_file: config_path(),
            problems: Vec::new(),
        }
    }
}

/// Only agents a stock OpenCode ships (`general`, `explore`): the server accepts an unknown
/// agent name when a session is created, so a missing one would not fail early.
pub fn default_role_agents() -> HashMap<String, String> {
    HashMap::from([
        ("planner".to_string(), "general".to_string()),
        ("researcher".to_string(), "explore".to_string()),
        ("coder".to_string(), "general".to_string()),
        ("reviewer".to_string(), "explore".to_string()),
        ("tester".to_string(), "general".to_string()),
        ("writer".to_string(), "general".to_string()),
    ])
}

// --- raw TOML shape (all optional so old configs keep working) -------------

#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    llm: LlmSection,
    #[serde(default)]
    run: RunSection,
    #[serde(default)]
    subagent: SubagentSection,
    #[serde(default)]
    api: ApiSection,
    #[serde(default)]
    brain: BrainSection,
    #[serde(default)]
    mcpfs: McpfsSection,
}

#[derive(Debug, Default, Deserialize)]
struct LlmSection {
    base_url: Option<String>,
    model: Option<String>,
    temperature: Option<f64>,
    request_timeout: Option<u64>,
    via: Option<String>,
    brain_agent: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RunSection {
    executor: Option<String>,
    worker_timeout: Option<u64>,
    task_timeout: Option<u64>,
    brain_timeout: Option<u64>,
    max_steps: Option<usize>,
    max_tasks: Option<usize>,
    max_parallel: Option<usize>,
    max_rounds: Option<u32>,
    max_consults: Option<u32>,
    allowed_roots: Option<Vec<String>>,
    workdir: Option<String>,
    keep_children: Option<bool>,
    retention_days: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct SubagentSection {
    opencode_bin: Option<String>,
    subagent_model: Option<String>,
    auto_approve: Option<bool>,
    title_template: Option<String>,
    agent: Option<String>,
    top_level: Option<bool>,
    link_parent: Option<bool>,
    #[serde(default)]
    role_agents: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct ApiSection {
    url: Option<String>,
    password: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct BrainSection {
    via: Option<String>,
    preflight: Option<bool>,
    fallback: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct McpfsSection {
    mountpoint: Option<String>,
    binary: Option<String>,
    wait: Option<u64>,
    servers: Option<Vec<String>>,
}

fn env_str(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn env_var(key: &str) -> Option<String> {
    env_str(&format!("RORCH_{key}"))
}

fn env_parsed<T: std::str::FromStr>(key: &str) -> Option<T> {
    env_var(key).and_then(|v| v.parse::<T>().ok())
}

fn env_bool(key: &str) -> Option<bool> {
    env_var(key).map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = Config::default();
        let path = config_path();
        cfg.config_file = path.clone();

        if let Ok(text) = fs::read_to_string(&path) {
            match toml::from_str::<RawConfig>(&text) {
                Ok(raw) => cfg.apply_raw(raw),
                Err(err) => {
                    let problem = format!("{}: {err}", path.display());
                    eprintln!("[rorch] config parse error in {problem}");
                    cfg.problems
                        .push(format!("config parse error in {problem}"));
                }
            }
        }
        cfg.apply_env();

        if cfg.api_key == "local"
            && let Ok(key) = fs::read_to_string(key_path())
        {
            let key = key.trim();
            if !key.is_empty() {
                cfg.api_key = key.to_string();
            }
        }
        cfg.normalize();
        cfg
    }

    fn apply_raw(&mut self, raw: RawConfig) {
        let llm = raw.llm;
        if let Some(v) = llm.base_url {
            self.base_url = v;
        }
        if let Some(v) = llm.model {
            self.model = v;
        }
        if let Some(v) = llm.temperature {
            self.temperature = v;
        }
        if let Some(v) = llm.request_timeout {
            self.request_timeout = v;
        }
        if let Some(v) = llm.via {
            self.via = v;
        }
        if let Some(v) = llm.brain_agent {
            self.brain_agent = v;
        }

        let run = raw.run;
        if let Some(v) = run.executor {
            self.executor = v;
        }
        if let Some(v) = run.worker_timeout {
            self.worker_timeout = v;
        }
        if let Some(v) = run.task_timeout {
            self.task_timeout = v;
        }
        if let Some(v) = run.brain_timeout {
            self.brain_timeout = v;
        }
        if let Some(v) = run.max_steps {
            self.max_steps = v;
        }
        if let Some(v) = run.max_tasks {
            self.max_tasks = v;
        }
        if let Some(v) = run.max_parallel {
            self.max_parallel = v;
        }
        if let Some(v) = run.max_rounds {
            self.max_rounds = v;
        }
        if let Some(v) = run.max_consults {
            self.max_consults = v;
        }
        if let Some(v) = run.allowed_roots {
            self.allowed_roots = v;
        }
        if let Some(v) = run.workdir {
            self.workdir = v;
        }
        if let Some(v) = run.keep_children {
            self.keep_children = v;
        }
        if let Some(v) = run.retention_days {
            self.retention_days = v;
        }

        let sub = raw.subagent;
        if let Some(v) = sub.opencode_bin {
            self.opencode_bin = v;
        }
        if let Some(v) = sub.subagent_model {
            self.subagent_model = v;
        }
        if let Some(v) = sub.auto_approve {
            self.auto_approve = v;
        }
        if let Some(v) = sub.title_template {
            self.title_template = v;
        }
        for (role, agent) in sub.role_agents {
            self.role_agents.insert(role, agent);
        }
        if let Some(v) = sub.agent {
            self.override_agent = v;
        }
        if let Some(v) = sub.top_level {
            self.top_level = v;
        }
        if let Some(v) = sub.link_parent {
            self.link_parent = v;
        }

        if let Some(v) = raw.api.url {
            self.api_url = v;
        }
        if let Some(v) = raw.api.password {
            self.api_password = v;
        }

        if let Some(v) = raw.brain.via {
            self.via = v;
        }
        if let Some(v) = raw.brain.preflight {
            self.preflight = v;
        }
        if let Some(v) = raw.brain.fallback {
            self.fallback_models = v;
        }

        if let Some(v) = raw.mcpfs.mountpoint {
            self.mcpfs.mountpoint = v;
        }
        if let Some(v) = raw.mcpfs.binary {
            self.mcpfs.binary = v;
        }
        if let Some(v) = raw.mcpfs.wait {
            self.mcpfs.wait = v;
        }
        if let Some(v) = raw.mcpfs.servers {
            self.mcpfs.servers = v;
        }
    }

    fn apply_env(&mut self) {
        if let Some(v) = env_var("BASE_URL") {
            self.base_url = v;
        }
        if let Some(v) = env_var("API_KEY") {
            self.api_key = v;
        }
        if let Some(v) = env_var("MODEL") {
            self.model = v;
        }
        if let Some(v) = env_var("VIA") {
            self.via = v;
        }
        if let Some(v) = env_var("BRAIN_AGENT") {
            self.brain_agent = v;
        }
        if let Some(v) = env_var("EXECUTOR") {
            self.executor = v;
        }
        if let Some(v) = env_var("WORKDIR") {
            self.workdir = v;
        }
        if let Some(v) = env_var("OPENCODE_BIN") {
            self.opencode_bin = v;
        }
        if let Some(v) = env_var("SUBAGENT_MODEL") {
            self.subagent_model = v;
        }
        if let Some(v) = env_var("API_URL") {
            self.api_url = v;
        }
        if let Some(v) = env_var("API_PASSWORD") {
            self.api_password = v;
        }
        if let Some(v) = env_parsed("TEMPERATURE") {
            self.temperature = v;
        }
        if let Some(v) = env_parsed("TIMEOUT") {
            self.request_timeout = v;
        }
        if let Some(v) = env_parsed("WORKER_TIMEOUT") {
            self.worker_timeout = v;
        }
        if let Some(v) = env_parsed("TASK_TIMEOUT") {
            self.task_timeout = v;
        }
        if let Some(v) = env_parsed("BRAIN_TIMEOUT") {
            self.brain_timeout = v;
        }
        if let Some(v) = env_parsed("MAX_STEPS") {
            self.max_steps = v;
        }
        if let Some(v) = env_parsed("MAX_TASKS") {
            self.max_tasks = v;
        }
        if let Some(v) = env_parsed("MAX_PARALLEL") {
            self.max_parallel = v;
        }
        if let Some(v) = env_parsed("MAX_ROUNDS") {
            self.max_rounds = v;
        }
        if let Some(v) = env_parsed("MAX_CONSULTS") {
            self.max_consults = v;
        }
        if let Some(v) = env_parsed("RETENTION_DAYS") {
            self.retention_days = v;
        }
        if let Some(v) = env_bool("LINK_PARENT") {
            self.link_parent = v;
        }
        if let Some(v) = env_bool("KEEP_CHILDREN") {
            self.keep_children = v;
        }
        if let Some(v) = env_bool("PREFLIGHT") {
            self.preflight = v;
        }
        if let Some(v) = env_var("FALLBACK_MODELS") {
            self.fallback_models = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
    }

    fn normalize(&mut self) {
        self.max_parallel =
            self.clamp_report("run.max_parallel", self.max_parallel as u64, 1, 32) as usize;
        self.max_tasks = self.clamp_report("run.max_tasks", self.max_tasks as u64, 1, 32) as usize;
        self.max_rounds = self.clamp_report("run.max_rounds", self.max_rounds as u64, 1, 64) as u32;
        self.max_consults =
            self.clamp_report("run.max_consults", self.max_consults as u64, 0, 64) as u32;
        self.worker_timeout =
            self.clamp_report("run.worker_timeout", self.worker_timeout, 1, 86_400);
        self.request_timeout =
            self.clamp_report("llm.request_timeout", self.request_timeout, 1, 3_600);
        self.brain_timeout = self.clamp_report("run.brain_timeout", self.brain_timeout, 1, 86_400);
        self.retention_days =
            self.clamp_report("run.retention_days", self.retention_days, 1, 3_650);
        self.task_timeout = self.task_timeout.max(self.worker_timeout);
        self.task_timeout = self.clamp_report("run.task_timeout", self.task_timeout, 1, 604_800);
        self.via = self.via.to_ascii_lowercase();
        self.executor = self.executor.to_ascii_lowercase();
        if !is_valid_executor(&self.executor) {
            let problem = format!(
                "run.executor = {:?} is not one of {}; falling back to \"session\"",
                self.executor,
                EXECUTORS.join(", ")
            );
            eprintln!("[rorch] config: {problem}");
            self.problems.push(problem);
            self.executor = "session".into();
        }
        if self.workdir.is_empty() {
            self.workdir = home().display().to_string();
        }
        if self.allowed_roots.is_empty() {
            self.allowed_roots = vec![self.workdir.clone()];
        }
    }

    /// Clamp a number into range and record when the configured value had to
    /// be changed, so `--strict` can refuse to run on a config rorch rewrote.
    fn clamp_report(&mut self, field: &str, value: u64, low: u64, high: u64) -> u64 {
        let clamped = value.clamp(low, high);
        if clamped != value {
            let problem =
                format!("{field} = {value} clamped to {clamped} (allowed {low}..={high})");
            eprintln!("[rorch] config: {problem}");
            self.problems.push(problem);
        }
        clamped
    }

    pub fn agent_for(&self, role: &str) -> String {
        if !self.override_agent.trim().is_empty() {
            return self.override_agent.trim().to_string();
        }
        self.role_agents
            .get(role)
            .cloned()
            .unwrap_or_else(|| "explore".to_string())
    }

    pub fn title_for(
        &self,
        agent: &str,
        role: &str,
        task_id: &str,
        brief: &str,
        run_id: &str,
    ) -> String {
        let short: String = brief.split_whitespace().collect::<Vec<_>>().join(" ");
        let short: String = short.chars().take(44).collect();
        let run_tail: String = run_id
            .chars()
            .rev()
            .take(9)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        self.title_template
            .replace("{agent}", agent)
            .replace("{role_label}", role)
            .replace("{role}", role)
            .replace("{task}", task_id)
            .replace("{short}", &short)
            .replace("{run}", &run_tail)
            .chars()
            .take(80)
            .collect()
    }

    pub fn parent_session(&self) -> String {
        if !self.run_parent.is_empty() {
            return self.run_parent.clone();
        }
        if self.top_level {
            return String::new();
        }
        env_var("PARENT_SESSION")
            .or_else(|| {
                env::var("OPENCODE_SESSION_ID")
                    .ok()
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_agent_override_labells_every_role_and_can_go_top_level() {
        let raw: RawConfig =
            toml::from_str("[subagent]\nagent = \"rorch\"\ntop_level = true\n").unwrap();
        let mut cfg = Config::default();
        cfg.apply_raw(raw);
        for role in [
            "planner",
            "researcher",
            "coder",
            "reviewer",
            "tester",
            "writer",
        ] {
            assert_eq!(cfg.agent_for(role), "rorch");
        }
        assert!(cfg.parent_session().is_empty());
    }

    #[test]
    fn link_parent_defaults_on_and_the_flag_turns_it_off() {
        assert!(Config::default().link_parent);
        let raw: RawConfig = toml::from_str("[subagent]\nlink_parent = false\n").unwrap();
        let mut cfg = Config::default();
        cfg.apply_raw(raw);
        assert!(!cfg.link_parent);
    }

    #[test]
    fn mcpfs_section_overrides_defaults() {
        let raw: RawConfig =
            toml::from_str("[mcpfs]\nwait = 7\nservers = [\"rust-anything\"]\nmountpoint = \"/tmp/m\"\nbinary = \"/opt/mcpfs\"\n")
                .unwrap();
        let mut cfg = Config::default();
        cfg.apply_raw(raw);
        assert_eq!(cfg.mcpfs.wait, 7);
        assert_eq!(cfg.mcpfs.servers, vec!["rust-anything"]);
        assert_eq!(cfg.mcpfs.mountpoint, "/tmp/m");
        assert_eq!(cfg.mcpfs.binary, "/opt/mcpfs");
    }

    #[test]
    fn mcpfs_defaults_are_stable() {
        let cfg = Config::default();
        assert_eq!(cfg.mcpfs.wait, 45);
        assert!(cfg.mcpfs.servers.is_empty());
        assert!(cfg.mcpfs.mountpoint.is_empty());
        assert!(cfg.mcpfs.binary.is_empty());
    }
}
