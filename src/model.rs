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

/// One acceptance criterion as the verifier judged it. `evidence` names the
/// path, command output or concrete result that decides it, so a failed
/// criterion can be worked on without re-reading the whole deliverable.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Criterion {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub met: bool,
    #[serde(default)]
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub verdict: String,
    #[serde(default)]
    pub issues: Vec<String>,
    /// Per-criterion judgement. Absent in older verification JSON, which keeps
    /// the previous behaviour: a fail without criteria is a missing-work fail.
    #[serde(default)]
    pub criteria: Vec<Criterion>,
}

/// Why a run failed. `Work` means at least one criterion is unmet and another
/// round can fix it; `Report` means the work is done and only the write-up or
/// its evidence is wrong, so a second dispatch would repeat finished work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    Work,
    Report,
}

impl FailKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailKind::Work => "work",
            FailKind::Report => "report",
        }
    }
}

impl Verdict {
    pub fn passed(&self) -> bool {
        self.verdict == "pass"
    }

    /// The brain could not check the deliverable, so the run is neither a pass nor a failure.
    pub fn unverified(&self) -> bool {
        self.verdict == "unverified"
    }

    pub fn unverified_with(issues: Vec<String>) -> Self {
        Self {
            verdict: "unverified".into(),
            issues,
            criteria: Vec::new(),
        }
    }

    /// Classify a failed verdict from its per-criterion judgement. No criteria
    /// (older JSON) or any unmet criterion is a work fail: the deliverable is
    /// missing something. Every criterion met and still `fail` is a report
    /// fail: the verifier objects to the write-up, not to the work.
    pub fn fail_kind(&self) -> Option<FailKind> {
        if self.verdict != "fail" {
            return None;
        }
        if self.criteria.is_empty() || self.criteria.iter().any(|criterion| !criterion.met) {
            Some(FailKind::Work)
        } else {
            Some(FailKind::Report)
        }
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
    /// Set when the run ended on a failed verification: `work` when a criterion
    /// is unmet, `report` when every criterion is met and only the write-up is
    /// objected to. Runtime-only, like the criteria it comes from.
    #[serde(default)]
    pub fail_kind: Option<String>,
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

    /// Every task of the current round reported success. Used to decide the exit
    /// code when verification itself was impossible.
    pub fn all_tasks_completed(&self) -> bool {
        let results = self.results_for_round(self.round);
        !self.tasks.is_empty()
            && self
                .tasks
                .iter()
                .all(|task| results.iter().any(|r| r.task_id == task.id && r.ok))
    }

    /// At least one task of the current round reported success.
    pub fn any_task_completed(&self) -> bool {
        self.results_for_round(self.round).iter().any(|r| r.ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_is_distinct_from_pass_and_fail() {
        let verdict = Verdict::unverified_with(vec!["brain down".into()]);
        assert!(verdict.unverified());
        assert!(!verdict.passed());
        assert_ne!(verdict.verdict, "fail");
        assert_eq!(verdict.issues, vec!["brain down".to_string()]);
        assert!(
            !Verdict {
                verdict: "fail".into(),
                issues: vec![],
                criteria: vec![],
            }
            .unverified()
        );
    }

    #[test]
    fn fail_kind_separates_missing_work_from_a_report_objection() {
        let mut verdict: Verdict = serde_json::from_str(r#"{"verdict":"fail"}"#)
            .expect("old verification JSON without criteria stays readable");
        assert!(verdict.criteria.is_empty());
        assert_eq!(verdict.fail_kind(), Some(FailKind::Work));

        verdict.criteria = vec![
            Criterion {
                text: "it builds".into(),
                met: false,
                evidence: "no cargo build output".into(),
            },
            Criterion {
                text: "it runs".into(),
                met: true,
                evidence: "t1: cargo run exit 0".into(),
            },
        ];
        assert_eq!(
            verdict.fail_kind(),
            Some(FailKind::Work),
            "one unmet criterion is missing work"
        );

        verdict.criteria[0].met = true;
        assert_eq!(verdict.fail_kind(), Some(FailKind::Report));

        verdict.verdict = "pass".into();
        assert_eq!(verdict.fail_kind(), None, "a pass needs no classification");
        assert!(verdict.passed());
    }

    #[test]
    fn criteria_are_read_from_the_verifier_json() {
        let verdict: Verdict = serde_json::from_str(
            r#"{"verdict":"fail","criteria":[{"text":"it works","met":true,"evidence":"t1 output"}],"issues":["quote the path"]}"#,
        )
        .expect("per-criterion verification JSON");
        assert_eq!(verdict.criteria.len(), 1);
        assert_eq!(verdict.criteria[0].text, "it works");
        assert!(verdict.criteria[0].met);
        assert_eq!(verdict.criteria[0].evidence, "t1 output");
        assert_eq!(verdict.issues, vec!["quote the path".to_string()]);
    }

    #[test]
    fn all_tasks_completed_needs_an_ok_result_for_every_task() {
        let mut state = RunState::new("r", "g", vec![]);
        assert!(!state.all_tasks_completed(), "no tasks is not success");
        state.tasks = vec![Task::work("t1", "coder", "brief")];
        assert!(!state.any_task_completed());
        assert!(!state.all_tasks_completed());
        state.results = vec![TaskResult {
            task_id: "t1".into(),
            role: "coder".into(),
            output: "done".into(),
            ok: true,
            round: 0,
            ..Default::default()
        }];
        assert!(state.all_tasks_completed());
        state.tasks.push(Task::work("t2", "coder", "brief"));
        assert!(state.any_task_completed());
        assert!(
            !state.all_tasks_completed(),
            "a missing task is not success"
        );
    }
}
