use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use rorch::brain::{Brain, ChatReply};
use rorch::bus::Bus;
use rorch::config::Config;
use rorch::executors::Worker;
use rorch::model::{RunState, Task, TaskResult};

pub fn test_cfg(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.api_url = "http://127.0.0.1:1".into();
    cfg.api_password = "test".into();
    cfg.via = "http".into();
    cfg.model = "stub".into();
    cfg.executor = "llm".into();
    cfg.max_parallel = 2;
    cfg.max_rounds = 2;
    cfg.max_consults = 2;
    cfg.max_tasks = 4;
    cfg.task_timeout = 5;
    cfg.worker_timeout = 5;
    cfg.brain_timeout = 5;
    cfg.workdir = dir.display().to_string();
    cfg.allowed_roots = vec![cfg.workdir.clone()];
    cfg.keep_children = true;
    cfg
}

pub struct StubBrain {
    pub plan: Value,
    pub verdict: &'static str,
    pub plan_calls: AtomicUsize,
}

impl StubBrain {
    pub fn new(plan: Value, verdict: &'static str) -> Self {
        Self {
            plan,
            verdict,
            plan_calls: AtomicUsize::new(0),
        }
    }

    pub fn one_task() -> Self {
        Self::new(
            json!({"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}),
            "pass",
        )
    }
}

#[async_trait]
impl Brain for StubBrain {
    async fn ask(&self, prompt: &str) -> Result<String> {
        if prompt.contains("planning node") || prompt.contains("resend ONLY") {
            self.plan_calls.fetch_add(1, Ordering::SeqCst);
            return Ok(self.plan.to_string());
        }
        if prompt.contains("Merge the worker outputs") {
            return Ok("# deliverable\nmerged output".into());
        }
        if prompt.contains("Check the deliverable") {
            return Ok(json!({"verdict": self.verdict, "issues": []}).to_string());
        }
        Ok("work".into())
    }

    async fn chat(&self, _messages: &[Value], _tools: Option<&Value>) -> Result<ChatReply> {
        Ok(ChatReply::default())
    }

    fn label(&self) -> String {
        "stub".into()
    }

    fn model(&self) -> String {
        "stub".into()
    }
}

/// One queued answer to `Check the deliverable`: the verdict plus the single
/// objection the verifier reports. `("pass", "")` is a clean pass.
pub type Step = (&'static str, &'static str);

/// A brain driven by a script instead of a model: an initial plan, the plan to
/// use once the prompt carries the "WORK ALREADY COMPLETED" block, and a queue
/// of verification steps. Every prompt is recorded, so a test can assert what
/// the planner was actually told in each round.
pub struct FakeBrain {
    plan: Value,
    retry_plan: Value,
    steps: Mutex<Vec<Step>>,
    pub prompts: Mutex<Vec<String>>,
}

impl FakeBrain {
    /// `steps` are consumed in order; the last one repeats, so a test lists only
    /// the verdicts it wants to change.
    pub fn new(plan: Value, retry_plan: Value, steps: Vec<Step>) -> Self {
        Self {
            plan,
            retry_plan,
            steps: Mutex::new(steps),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Brain for FakeBrain {
    async fn ask(&self, prompt: &str) -> Result<String> {
        self.prompts.lock().await.push(prompt.to_string());
        if prompt.contains("planning node") || prompt.contains("resend ONLY") {
            return Ok(if prompt.contains("WORK ALREADY COMPLETED") {
                self.retry_plan.to_string()
            } else {
                self.plan.to_string()
            });
        }
        if prompt.contains("Merge the worker outputs") {
            return Ok("# deliverable\nmerged output".into());
        }
        if prompt.contains("Check the deliverable") {
            let mut steps = self.steps.lock().await;
            let step = if steps.len() > 1 {
                steps.remove(0)
            } else {
                steps.first().copied().unwrap_or(("pass", ""))
            };
            let issues: Vec<&str> = if step.1.is_empty() {
                vec![]
            } else {
                vec![step.1]
            };
            return Ok(json!({"verdict": step.0, "issues": issues}).to_string());
        }
        Ok("work".into())
    }

    async fn chat(&self, _messages: &[Value], _tools: Option<&Value>) -> Result<ChatReply> {
        Ok(ChatReply::default())
    }

    fn label(&self) -> String {
        "fake".into()
    }

    fn model(&self) -> String {
        "fake".into()
    }
}

pub struct StubWorker {
    pub bus: Option<Arc<Bus>>,
    pub ask_once: bool,
    pub runs: AtomicUsize,
    seen: Mutex<HashSet<String>>,
    pub delay: Duration,
}

impl StubWorker {
    pub fn new(bus: Option<Arc<Bus>>) -> Self {
        Self {
            bus,
            ask_once: false,
            runs: AtomicUsize::new(0),
            seen: Mutex::new(HashSet::new()),
            delay: Duration::ZERO,
        }
    }

    pub fn asking(bus: Arc<Bus>) -> Self {
        Self {
            bus: Some(bus),
            ask_once: true,
            runs: AtomicUsize::new(0),
            seen: Mutex::new(HashSet::new()),
            delay: Duration::ZERO,
        }
    }
}

#[async_trait]
impl Worker for StubWorker {
    async fn run(&self, task: &Task, state: &RunState) -> TaskResult {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        if let (Some(bus), true) = (&self.bus, self.ask_once) {
            let mut seen = self.seen.lock().await;
            if task.id == "t1" && seen.insert("t1".to_string()) {
                let _ = bus
                    .send("t1", "reviewer", "is it safe?", "question", "")
                    .await;
            }
        }
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: format!("output for {}", task.id),
            ok: true,
            round: state.rounds,
            ..Default::default()
        }
    }
}
