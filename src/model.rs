//! Shared data types for the orchestrator.

use serde::{Deserialize, Serialize};

pub const ROLES: [&str; 6] = [
    "planner",
    "researcher",
    "coder",
    "reviewer",
    "tester",
    "writer",
];

pub fn is_role(value: &str) -> bool {
    ROLES.contains(&value)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub role: String,
    pub brief: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub reply_to: String,
}

fn default_kind() -> String {
    "work".to_string()
}

impl Task {
    pub fn work(id: impl Into<String>, role: impl Into<String>, brief: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: role.into(),
            brief: brief.into(),
            depends_on: Vec::new(),
            kind: default_kind(),
            reply_to: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TaskResult {
    pub task_id: String,
    pub role: String,
    pub output: String,
    pub ok: bool,
    pub round: u32,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub tokens: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub verdict: String,
    #[serde(default)]
    pub issues: Vec<String>,
}

impl Verdict {
    pub fn passed(&self) -> bool {
        self.verdict == "pass"
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunState {
    pub run_id: String,
    pub goal: String,
    pub acceptance: Vec<String>,
    pub tasks: Vec<Task>,
    pub results: Vec<TaskResult>,
    pub synthesis: String,
    pub issues: Vec<String>,
    pub verdict: Option<String>,
    pub rounds: u32,
    pub round: u32,
    pub consults: u32,
}

impl RunState {
    pub fn new(
        run_id: impl Into<String>,
        goal: impl Into<String>,
        acceptance: Vec<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            goal: goal.into(),
            acceptance,
            ..Default::default()
        }
    }

    pub fn results_for_round(&self, round: u32) -> Vec<&TaskResult> {
        self.results.iter().filter(|r| r.round == round).collect()
    }

    pub fn result_count(&self, round: u32, task_id: &str) -> usize {
        self.results
            .iter()
            .filter(|r| r.round == round && r.task_id == task_id)
            .count()
    }

    pub fn done_ids(&self, round: u32) -> Vec<String> {
        self.results
            .iter()
            .filter(|r| r.round == round)
            .map(|r| r.task_id.clone())
            .collect()
    }
}
