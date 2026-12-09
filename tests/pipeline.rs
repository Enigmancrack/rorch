mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Mutex;

use rorch::api::Api;
use rorch::brain::{Brain, DisabledBrain};
use rorch::bus::Bus;
use rorch::engine::Engine;
use rorch::executors::Worker;
use rorch::model::{RunState, Task, TaskResult};
use rorch::store::Store;

use common::{StubBrain, StubWorker};

struct RepairingBrain {
    calls: std::sync::atomic::AtomicUsize,
    repaired_plan: String,
}

#[async_trait]
impl Brain for RepairingBrain {
    async fn ask(&self, prompt: &str) -> anyhow::Result<String> {
        if prompt.contains("planning node") {
            self.calls.fetch_add(1, Ordering::SeqCst);
            return Ok("not json".into());
        }
        if prompt.contains("Validation diagnostic") {
            self.calls.fetch_add(1, Ordering::SeqCst);
            return Ok(self.repaired_plan.clone());
        }
        if prompt.contains("Merge the worker outputs") {
            return Ok("# deliverable\nrepaired plan result".into());
        }
        if prompt.contains("Check the deliverable") {
            return Ok(json!({"verdict":"pass","issues":[]}).to_string());
        }
        anyhow::bail!("unexpected prompt")
    }

    fn label(&self) -> String {
        "repairing".into()
    }

    fn model(&self) -> String {
        "repairing".into()
    }
}

struct PanicWorker;

#[async_trait]
impl Worker for PanicWorker {
    async fn run(
        &self,
        _task: &rorch::model::Task,
        _state: &rorch::model::RunState,
    ) -> rorch::model::TaskResult {
        panic!("simulated worker panic")
    }
}

async fn build(
    cfg: rorch::config::Config,
    brain: Arc<dyn Brain>,
    worker: Arc<StubWorker>,
    bus: Arc<Bus>,
) -> Engine {
    build_with_store(cfg, brain, worker, bus).await.0
}

async fn build_with_store(
    cfg: rorch::config::Config,
    brain: Arc<dyn Brain>,
    worker: Arc<StubWorker>,
    bus: Arc<Bus>,
) -> (Engine, Store) {
    let store = Store::in_memory().await.expect("store");
    let api = Arc::new(Api::new(&cfg).expect("api"));
    let live = Arc::new(Mutex::new(HashSet::new()));
    let engine = Engine::new(cfg, store.clone(), bus, api, brain, worker, live, false);
    (engine, store)
}

/// A brain whose every model is down (the 502 incident).
struct DownBrain;

#[async_trait]
impl Brain for DownBrain {
    async fn ask(&self, _prompt: &str) -> anyhow::Result<String> {
        anyhow::bail!(
            "all brain models failed: brain model big-pickle HTTP 502 after 12 ms: bad gateway"
        )
    }

    fn label(&self) -> String {
        "down".into()
    }

    fn model(&self) -> String {
        "big-pickle".into()
    }
}

/// A brain that plans and synthesises but cannot verify.
struct VerifyDownBrain;

#[async_trait]
impl Brain for VerifyDownBrain {
    async fn ask(&self, prompt: &str) -> anyhow::Result<String> {
        if prompt.contains("Check the deliverable") {
            anyhow::bail!(
                "all brain models failed: brain model big-pickle HTTP 502 after 9 ms: bad gateway"
            );
        }
        if prompt.contains("Merge the worker outputs") {
            return Ok("# deliverable\nmerged output".into());
        }
        Ok(
            json!({"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]})
                .to_string(),
        )
    }

    fn label(&self) -> String {
        "flaky".into()
    }

    fn model(&self) -> String {
        "big-pickle".into()
    }
}

#[tokio::test]
async fn full_pipeline_passes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-pass", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let plan = json!({"tasks":[
        {"id":"t1","role":"researcher","brief":"find facts","depends_on":[]},
        {"id":"t2","role":"coder","brief":"write code","depends_on":["t1"]}
    ]});
    let brain = Arc::new(StubBrain::new(plan, "pass"));
    let worker = Arc::new(StubWorker::new(None));
    let engine = build(cfg, brain, worker.clone(), bus).await;

    let state = engine
        .run("build a thing", &["it works".into()], "run-pass", false)
        .await
        .expect("run");

    assert_eq!(state.verdict.as_deref(), Some("pass"));
    assert_eq!(state.rounds, 1);
    assert_eq!(state.results.len(), 2);
    assert!(state.synthesis.starts_with("# deliverable"));
    assert_eq!(worker.runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_verification_replans_once() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-fail", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::one_task());
    let brain_for_assert = brain.clone();
    let worker = Arc::new(StubWorker::new(None));
    let engine = build(cfg, brain, worker.clone(), bus).await;

    // Turn the stub into a failing verifier without losing the handle.
    // (StubBrain::verdict is fixed, so build a second engine with "fail".)
    drop(engine);
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-fail", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let failing = Arc::new(StubBrain::new(
        json!({"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}),
        "fail",
    ));
    let engine = build(cfg, failing, worker.clone(), bus).await;
    let state = engine
        .run("build a thing", &["it works".into()], "run-fail", false)
        .await
        .expect("run");

    assert_eq!(state.verdict.as_deref(), Some("fail"));
    assert_eq!(state.rounds, 2);
    assert_eq!(
        worker.runs.load(Ordering::SeqCst),
        2,
        "round 0 dispatched t1, round 1 dispatched only its deconflicted copy"
    );
    let retry: Vec<(&str, bool)> = state
        .results
        .iter()
        .filter(|result| result.round == 1)
        .map(|result| (result.task_id.as_str(), result.ok))
        .collect();
    assert!(
        retry.contains(&("t1", true)),
        "completed work is carried into the retry round as done: {retry:?}"
    );
    assert!(
        retry.contains(&("t1-r1", true)),
        "a plan that reuses a completed id is dispatched under a fresh id: {retry:?}"
    );
    let _ = brain_for_assert;
}

#[tokio::test]
async fn invalid_plan_falls_back_to_one_coder_with_acceptance_criteria() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-bad", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::new(json!("not a plan"), "pass"));
    let brain_for_assert = brain.clone();
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) = build_with_store(cfg, brain, worker.clone(), bus).await;

    let state = engine
        .run("do it", &["the result is tested".into()], "run-bad", false)
        .await
        .expect("run");
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks[0].role, "coder");
    assert!(state.tasks[0].brief.contains("do it"));
    assert!(state.tasks[0].brief.contains("the result is tested"));
    assert_eq!(brain_for_assert.plan_calls.load(Ordering::SeqCst), 2);
    assert_eq!(worker.runs.load(Ordering::SeqCst), 1);
    assert_eq!(state.verdict.as_deref(), Some("pass"));
    let events = store.events("run-bad", 100).await.unwrap();
    assert!(
        events
            .iter()
            .any(|line| line.contains("invalid plan (") && line.contains("requesting repair")),
        "invalid plan should be recorded: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|line| line.contains("planning degraded: local plan")),
        "fallback should be recorded: {events:?}"
    );
}

#[tokio::test]
async fn valid_repair_is_dispatched_without_degrading() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-repaired", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(RepairingBrain {
        calls: std::sync::atomic::AtomicUsize::new(0),
        repaired_plan: json!({"tasks":[
            {"id":"t1","role":"coder","brief":"complete task","depends_on":[]}
        ]})
        .to_string(),
    });
    let brain_for_assert = brain.clone();
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) = build_with_store(cfg, brain, worker.clone(), bus).await;

    let state = engine
        .run("do it", &["it works".into()], "run-repaired", false)
        .await
        .expect("valid repaired plan");

    assert_eq!(brain_for_assert.calls.load(Ordering::SeqCst), 2);
    assert_eq!(worker.runs.load(Ordering::SeqCst), 1);
    assert_eq!(state.verdict.as_deref(), Some("pass"));
    let events = store.events("run-repaired", 100).await.unwrap();
    assert!(
        events
            .iter()
            .any(|line| line.contains("invalid plan") && line.contains("requesting repair"))
    );
    assert!(
        !events.iter().any(|line| line.contains("planning degraded")),
        "a successful repair is not a degraded planning outcome: {events:?}"
    );
}

#[tokio::test]
async fn worker_panic_is_persisted_as_a_failed_task_result() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-panic", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::one_task());
    let store = Store::in_memory().await.unwrap();
    let engine = Engine::new(
        cfg.clone(),
        store.clone(),
        bus,
        Arc::new(Api::new(&cfg).unwrap()),
        brain,
        Arc::new(PanicWorker),
        Arc::new(Mutex::new(HashSet::new())),
        false,
    );

    let state = engine
        .run("do it", &[], "run-panic", false)
        .await
        .expect("worker panics are task results, not engine failures");
    assert_eq!(state.results.len(), 1);
    assert!(!state.results[0].ok);
    assert!(state.results[0].output.contains("worker panicked"));
    let events = store.events("run-panic", 100).await.unwrap();
    assert!(
        events
            .iter()
            .any(|line| line.contains("worker task panicked"))
    );
}

#[tokio::test]
async fn cancellation_during_worker_execution_marks_the_run_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-cancel", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::one_task());
    let mut worker = StubWorker::new(None);
    worker.delay = std::time::Duration::from_secs(5);
    let worker = Arc::new(worker);
    let (engine, store) = build_with_store(cfg, brain, worker.clone(), bus).await;
    let cancel = engine.cancel_handle();
    let running = tokio::spawn(async move { engine.run("do it", &[], "run-cancel", false).await });

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while worker.runs.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("worker should start");
    cancel.cancel();

    let state = running.await.unwrap().expect("cancelled run");
    assert_eq!(state.verdict.as_deref(), Some("cancelled"));
    assert!(state.results.is_empty());
    let record = store.load_run("run-cancel").await.unwrap().unwrap();
    assert_eq!(record.phase, "cancelled");
}

#[tokio::test]
async fn cyclic_plan_is_repaired_then_degrades_without_stalling() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-cycle", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let cycle = json!({"tasks":[
        {"id":"t1","role":"coder","brief":"first","depends_on":["t2"]},
        {"id":"t2","role":"tester","brief":"second","depends_on":["t1"]}
    ]});
    let brain = Arc::new(StubBrain::new(cycle, "pass"));
    let brain_for_assert = brain.clone();
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) = build_with_store(cfg, brain, worker.clone(), bus).await;

    let state = engine
        .run(
            "finish safely",
            &["all work completes".into()],
            "run-cycle",
            false,
        )
        .await
        .expect("invalid cyclic plans should use the local fallback");

    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks[0].role, "coder");
    assert!(state.tasks[0].brief.contains("all work completes"));
    assert_eq!(brain_for_assert.plan_calls.load(Ordering::SeqCst), 2);
    assert_eq!(worker.runs.load(Ordering::SeqCst), 1);
    let events = store.events("run-cycle", 100).await.unwrap();
    assert!(
        events
            .iter()
            .any(|line| line.contains("task dependencies contain a cycle")),
        "cycle should be diagnosed: {events:?}"
    );
}

#[tokio::test]
async fn resuming_a_stalled_saved_plan_fails_instead_of_synthesizing() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-stalled", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) =
        build_with_store(cfg, Arc::new(StubBrain::one_task()), worker.clone(), bus).await;
    store
        .upsert_run("run-stalled", "goal", &["criterion".into()])
        .await
        .unwrap();
    store.set_phase("run-stalled", "dispatch").await.unwrap();
    let mut first = Task::work("t1", "coder", "first");
    first.depends_on.push("t2".into());
    let mut second = Task::work("t2", "tester", "second");
    second.depends_on.push("t1".into());
    store
        .save_tasks("run-stalled", 0, &[first, second])
        .await
        .unwrap();

    let error = engine
        .run("", &[], "run-stalled", true)
        .await
        .expect_err("stalled saved work must not be reported as a completed run");
    assert!(error.to_string().contains("dispatch stalled"));
    assert_eq!(worker.runs.load(Ordering::SeqCst), 0);
    let events = store.events("run-stalled", 100).await.unwrap();
    assert!(
        !events.iter().any(|line| line.contains("synthesis written")),
        "a stalled plan must not reach synthesis: {events:?}"
    );
}

#[tokio::test]
async fn resume_retries_a_previously_failed_run_with_pending_work() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-retry", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) =
        build_with_store(cfg, Arc::new(StubBrain::one_task()), worker.clone(), bus).await;
    store
        .upsert_run("run-retry", "goal", &["criterion".into()])
        .await
        .unwrap();
    store.set_phase("run-retry", "failed").await.unwrap();
    store
        .set_outcome(
            "run-retry",
            None,
            0,
            0,
            Some("previous infrastructure failure"),
        )
        .await
        .unwrap();
    store
        .save_tasks(
            "run-retry",
            0,
            &[Task::work("t1", "coder", "complete the work")],
        )
        .await
        .unwrap();

    let state = engine
        .run("", &[], "run-retry", true)
        .await
        .expect("resume should retry an unfinished failed run");
    assert_eq!(worker.runs.load(Ordering::SeqCst), 1);
    assert_eq!(state.verdict.as_deref(), Some("pass"));
}

#[tokio::test]
async fn resume_does_not_dispatch_when_a_running_session_cannot_be_checked_or_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-unknown-session", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) =
        build_with_store(cfg, Arc::new(StubBrain::one_task()), worker.clone(), bus).await;
    store
        .upsert_run("run-unknown-session", "goal", &["criterion".into()])
        .await
        .unwrap();
    store
        .set_phase("run-unknown-session", "failed")
        .await
        .unwrap();
    store
        .save_tasks(
            "run-unknown-session",
            0,
            &[Task::work("t1", "coder", "complete the work")],
        )
        .await
        .unwrap();
    store
        .set_task_status(
            "run-unknown-session",
            0,
            "t1",
            "running",
            Some("session-that-cannot-be-reached"),
        )
        .await
        .unwrap();

    let error = engine
        .run("", &[], "run-unknown-session", true)
        .await
        .expect_err("unknown live session state must stop resume");
    assert!(error.to_string().contains("cannot safely resume task"));
    assert_eq!(worker.runs.load(Ordering::SeqCst), 0);
    let rows = store.task_rows("run-unknown-session", 0).await.unwrap();
    assert!(
        rows.iter().any(|(id, status, session)| {
            id == "t1"
                && status == "running"
                && session.as_deref() == Some("session-that-cannot-be-reached")
        }),
        "keep the session checkpoint for a later safe retry: {rows:?}"
    );
}

#[tokio::test]
async fn agent_questions_go_through_the_bus() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-bus", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::one_task());
    let worker = Arc::new(StubWorker::asking(bus.clone()));
    let engine = build(cfg, brain, worker.clone(), bus.clone()).await;

    let state = engine
        .run("check safety", &["answer exists".into()], "run-bus", false)
        .await
        .expect("run");

    let log = bus.log().await.unwrap();
    let kinds: Vec<&str> = log.iter().map(|m| m.kind.as_str()).collect();
    assert!(kinds.contains(&"question"));
    assert!(kinds.contains(&"answer"));
    assert_eq!(state.consults, 1);
    assert!(state.results.iter().any(|r| r.task_id.starts_with("a-")));
    assert_eq!(
        state.results.iter().filter(|r| r.task_id == "t1").count(),
        2,
        "the asker is re-run once with the answer"
    );
    assert!(state.verdict.as_deref() == Some("pass"));
}

#[tokio::test]
async fn resume_of_finished_run_does_not_rerun_workers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-resume", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::one_task());
    let worker = Arc::new(StubWorker::new(None));
    let engine = build(cfg, brain, worker.clone(), bus).await;

    engine
        .run("g", &[], "run-resume", false)
        .await
        .expect("first run");
    let before = worker.runs.load(Ordering::SeqCst);
    let state = engine
        .run("", &[], "run-resume", true)
        .await
        .expect("resume");
    assert_eq!(worker.runs.load(Ordering::SeqCst), before);
    assert_eq!(state.verdict.as_deref(), Some("pass"));
}

#[tokio::test]
async fn resume_records_session_export_failure_instead_of_silent_empty_output() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/api/session/ses_resume"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "data": {"id": "ses_resume", "outcome": "succeeded", "time": {}}
        })))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(
            "/api/experimental/session/ses_resume/export",
        ))
        .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("export unavailable"))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = common::test_cfg(dir.path());
    cfg.api_url = server.uri();
    let bus = Arc::new(
        Bus::open("run-resume-export", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) =
        build_with_store(cfg, Arc::new(StubBrain::one_task()), worker.clone(), bus).await;
    store
        .upsert_run("run-resume-export", "g", &[])
        .await
        .unwrap();
    store
        .save_tasks(
            "run-resume-export",
            0,
            &[Task::work("t1", "researcher", "find facts")],
        )
        .await
        .unwrap();
    store
        .set_task_status("run-resume-export", 0, "t1", "running", Some("ses_resume"))
        .await
        .unwrap();

    let state = engine
        .run("", &[], "run-resume-export", true)
        .await
        .expect("resume should record export failure as a task result");

    let result = state
        .results
        .iter()
        .find(|result| result.task_id == "t1")
        .unwrap();
    assert!(!result.ok);
    assert!(result.output.contains("session export failed"));
    assert!(result.output.contains("HTTP 500"));
    assert_eq!(worker.runs.load(Ordering::SeqCst), 0);
    let tasks = store.task_state("run-resume-export").await.unwrap();
    assert_eq!(tasks[0].status, "failed");
}

#[tokio::test]
async fn brain_outage_degrades_planning_instead_of_aborting() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-down", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) = build_with_store(cfg, Arc::new(DownBrain), worker.clone(), bus).await;

    let state = engine
        .run(
            "build a thing",
            &["`cargo test` passes".into()],
            "run-down",
            false,
        )
        .await
        .expect("a brain outage must not abort the run");

    assert_eq!(state.tasks.len(), 1, "one local task replaces the plan");
    assert_eq!(state.tasks[0].role, "coder");
    assert!(state.tasks[0].brief.contains("build a thing"));
    assert!(state.tasks[0].brief.contains("`cargo test` passes"));
    assert_eq!(worker.runs.load(Ordering::SeqCst), 1);
    assert!(state.any_task_completed());
    assert!(state.all_tasks_completed());
    assert_eq!(state.verdict.as_deref(), Some("unverified"));
    assert_eq!(state.rounds, 1, "unverified must not trigger a replan");
    assert!(!state.verdict.as_deref().unwrap_or_default().eq("fail"));

    let events = store.events("run-down", 100).await.unwrap();
    assert!(
        events.iter().any(|line| line.contains("planning degraded")),
        "run log must note degraded planning: {events:?}"
    );
    assert!(
        events.iter().any(|line| line.contains("HTTP 502")),
        "run log must carry the brain failure line: {events:?}"
    );
}

#[tokio::test]
async fn verify_outage_reports_unverified_not_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-verify-down", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let engine = build(cfg, Arc::new(VerifyDownBrain), worker.clone(), bus).await;

    let state = engine
        .run("do it", &["it works".into()], "run-verify-down", false)
        .await
        .expect("run");

    assert_eq!(state.verdict.as_deref(), Some("unverified"));
    assert_eq!(
        state.rounds, 1,
        "an unreachable verifier is not a failed verdict"
    );
    assert!(state.all_tasks_completed());
    assert!(
        state.issues.iter().any(|issue| issue.contains("HTTP 502")),
        "the brain error must reach the issues: {:?}",
        state.issues
    );
    assert!(state.synthesis.starts_with("# deliverable"));
}

#[tokio::test]
async fn no_brain_runs_the_local_plan_without_llm_calls() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-no-brain", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let worker = Arc::new(StubWorker::new(None));
    let (engine, store) = build_with_store(cfg, Arc::new(DisabledBrain), worker.clone(), bus).await;

    let state = engine
        .run(
            "fix the build",
            &["`cargo build` succeeds".into()],
            "run-no-brain",
            false,
        )
        .await
        .expect("--no-brain must not abort");

    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks[0].role, "coder");
    assert!(state.tasks[0].brief.contains("`cargo build` succeeds"));
    assert_eq!(state.verdict.as_deref(), Some("unverified"));
    assert!(state.all_tasks_completed());
    let events = store.events("run-no-brain", 100).await.unwrap();
    assert!(
        events.iter().any(|line| line.contains("--no-brain")),
        "the log must say the brain was disabled: {events:?}"
    );
}

struct RecordingWorker {
    ids: Mutex<Vec<String>>,
}

#[async_trait]
impl Worker for RecordingWorker {
    async fn run(&self, task: &Task, state: &RunState) -> TaskResult {
        self.ids.lock().await.push(task.id.clone());
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: format!("output for {}", task.id),
            ok: true,
            round: state.rounds,
            tokens: 10,
            cost: 0.5,
            session_id: None,
        }
    }
}

#[tokio::test]
async fn failed_verify_retries_only_the_open_objection_and_reuses_completed_work() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-reuse", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(common::FakeBrain::new(
        json!({"tasks":[
            {"id":"t1","role":"researcher","brief":"find facts","depends_on":[]},
            {"id":"t2","role":"coder","brief":"write code","depends_on":[]}
        ]}),
        json!({"tasks":[
            {"id":"fix-evidence","role":"tester","brief":"add the missing evidence","depends_on":[]}
        ]}),
        vec![
            ("fail", "the deliverable has no test evidence"),
            ("pass", ""),
        ],
    ));
    let worker = Arc::new(RecordingWorker {
        ids: Mutex::new(Vec::new()),
    });
    let store = Store::in_memory().await.unwrap();
    let worker_trait: Arc<dyn Worker> = worker.clone();
    let engine = Engine::new(
        cfg.clone(),
        store.clone(),
        bus,
        Arc::new(Api::new(&cfg).unwrap()),
        brain.clone(),
        worker_trait,
        Arc::new(Mutex::new(HashSet::new())),
        false,
    );

    let state = engine
        .run("build a thing", &["it works".into()], "run-reuse", false)
        .await
        .expect("run");

    // Round 0 dispatched both tasks; round 1 dispatched only the remediation task.
    let mut dispatched = worker.ids.lock().await.clone();
    dispatched.sort();
    assert_eq!(
        dispatched,
        vec![
            "fix-evidence".to_string(),
            "t1".to_string(),
            "t2".to_string()
        ],
        "completed tasks must never be sent to a worker again"
    );
    assert_eq!(state.verdict.as_deref(), Some("pass"));
    assert_eq!(state.rounds, 2);

    let retry: HashSet<&str> = state
        .results
        .iter()
        .filter(|result| result.round == 1)
        .map(|result| result.task_id.as_str())
        .collect();
    assert_eq!(
        retry,
        HashSet::from(["t1", "t2", "fix-evidence"]),
        "carried results count as done in the retry round"
    );
    for id in ["t1", "t2"] {
        let carried = state
            .results
            .iter()
            .find(|result| result.round == 1 && result.task_id == id)
            .expect("carried result");
        assert!(carried.ok);
        assert_eq!(carried.tokens, 0, "a reused result is not billed again");
        assert_eq!(carried.cost, 0.0);
    }
    assert_eq!(
        store.usage("run-reuse").await.unwrap().output_tokens,
        30,
        "tokens are counted once per dispatch (3 x 10), never once per round"
    );

    let prompts = brain.prompts.lock().await.clone();
    let first_plan = prompts
        .iter()
        .find(|prompt| prompt.contains("planning node"))
        .expect("initial plan prompt");
    assert!(
        !first_plan.contains("WORK ALREADY COMPLETED"),
        "the first round has nothing to reuse"
    );
    let retry_plan = prompts
        .iter()
        .find(|prompt| prompt.contains("WORK ALREADY COMPLETED"))
        .expect("retry plan prompt");
    assert!(retry_plan.contains("PREVIOUS ATTEMPT FAILED VERIFICATION"));
    assert!(retry_plan.contains("the deliverable has no test evidence"));
    assert!(retry_plan.contains("- t1 (researcher): output for t1"));
    assert!(retry_plan.contains("- t2 (coder): output for t2"));
    assert!(retry_plan.contains("Do NOT repeat this work"));

    let retry_synthesis = prompts
        .iter()
        .rfind(|prompt| prompt.contains("Merge the worker outputs"))
        .expect("retry synthesis prompt");
    assert!(retry_synthesis.contains("output for t1"));
    assert!(retry_synthesis.contains("output for fix-evidence"));
}

/// A retry plan that names a task after work already carried forward would be
/// dead on arrival: `ready_batch` counts a carried id as done, so the task would
/// be planned and never dispatched. The engine renames it and runs it.
#[tokio::test]
async fn a_retry_plan_reusing_a_completed_id_is_renamed_and_still_dispatched() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-rename", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(common::FakeBrain::new(
        json!({"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}),
        // The retry names the carry-forward id again instead of a fresh one.
        json!({"tasks":[{"id":"t1","role":"tester","brief":"recheck the evidence","depends_on":[]}]}),
        vec![("fail", "the evidence is stale"), ("pass", "")],
    ));
    let worker = Arc::new(RecordingWorker {
        ids: Mutex::new(Vec::new()),
    });
    let store = Store::in_memory().await.unwrap();
    let worker_trait: Arc<dyn Worker> = worker.clone();
    let engine = Engine::new(
        cfg.clone(),
        store.clone(),
        bus,
        Arc::new(Api::new(&cfg).unwrap()),
        brain,
        worker_trait,
        Arc::new(Mutex::new(HashSet::new())),
        false,
    );

    let state = engine
        .run("build a thing", &["it works".into()], "run-rename", false)
        .await
        .expect("run");

    let mut dispatched = worker.ids.lock().await.clone();
    dispatched.sort();
    assert_eq!(
        dispatched,
        vec!["t1".to_string(), "t1-r1".to_string()],
        "the renamed remediation task must reach a worker"
    );
    assert_eq!(state.verdict.as_deref(), Some("pass"));
    assert_eq!(state.rounds, 2);
    let renamed = state
        .results
        .iter()
        .find(|result| result.task_id == "t1-r1")
        .expect("renamed task result");
    assert!(renamed.ok);
    assert_eq!(renamed.round, 1);
    assert!(
        store
            .events("run-rename", 100)
            .await
            .unwrap()
            .iter()
            .any(|line| line.contains("reuses the id of a carried result")),
        "the rename must be visible in the run log"
    );
}

/// Only successful work is carried forward. A task that failed was never
/// delivered, so the retry plan may name it again and it must reach a worker a
/// second time — while the plan prompt is told about the successful sibling only.
struct FailOnceWorker {
    ids: Mutex<Vec<String>>,
}

#[async_trait]
impl Worker for FailOnceWorker {
    async fn run(&self, task: &Task, state: &RunState) -> TaskResult {
        self.ids.lock().await.push(task.id.clone());
        let ok = !(task.id == "t2" && state.round == 0);
        TaskResult {
            task_id: task.id.clone(),
            role: task.role.clone(),
            output: format!("output for {} (round {})", task.id, state.round),
            ok,
            round: state.round,
            tokens: 10,
            cost: 0.5,
            session_id: None,
        }
    }
}

#[tokio::test]
async fn a_failed_task_is_not_carried_and_runs_again_when_the_retry_plans_it() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-failed", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(common::FakeBrain::new(
        json!({"tasks":[
            {"id":"t1","role":"researcher","brief":"find facts","depends_on":[]},
            {"id":"t2","role":"coder","brief":"write code","depends_on":[]}
        ]}),
        json!({"tasks":[
            {"id":"t2","role":"coder","brief":"write code that compiles","depends_on":[]}
        ]}),
        vec![("fail", "the code does not compile"), ("pass", "")],
    ));
    let worker = Arc::new(FailOnceWorker {
        ids: Mutex::new(Vec::new()),
    });
    let store = Store::in_memory().await.unwrap();
    let worker_trait: Arc<dyn Worker> = worker.clone();
    let engine = Engine::new(
        cfg.clone(),
        store.clone(),
        bus,
        Arc::new(Api::new(&cfg).unwrap()),
        brain.clone(),
        worker_trait,
        Arc::new(Mutex::new(HashSet::new())),
        false,
    );

    let state = engine
        .run("build a thing", &["it works".into()], "run-failed", false)
        .await
        .expect("run");

    let mut dispatched = worker.ids.lock().await.clone();
    dispatched.sort();
    assert_eq!(
        dispatched,
        vec!["t1".to_string(), "t2".to_string(), "t2".to_string()],
        "the failed task is not carried, so the retry dispatches it again"
    );
    assert_eq!(state.rounds, 2);
    assert_eq!(state.verdict.as_deref(), Some("pass"));

    let retry: HashSet<(&str, i64)> = state
        .results
        .iter()
        .filter(|result| result.round == 1)
        .map(|result| (result.task_id.as_str(), result.tokens))
        .collect();
    assert_eq!(
        retry,
        HashSet::from([("t1", 0), ("t2", 10)]),
        "only the successful task is carried, and it is not billed twice"
    );
    assert_eq!(
        store.usage("run-failed").await.unwrap().output_tokens,
        30,
        "two dispatches of t2 and one of t1: the carried copy costs nothing"
    );

    let prompts = brain.prompts.lock().await.clone();
    let retry_plan = prompts
        .iter()
        .find(|prompt| prompt.contains("WORK ALREADY COMPLETED"))
        .expect("retry plan prompt");
    assert!(
        retry_plan.contains("- t1 (researcher): output for t1 (round 0)"),
        "the retry plan must see the completed sibling: {retry_plan}"
    );
    assert!(
        !retry_plan.contains("output for t2"),
        "a failed task is not completed work: {retry_plan}"
    );
    assert!(
        !store
            .events("run-failed", 100)
            .await
            .unwrap()
            .iter()
            .any(|line| line.contains("reuses the id of a carried result")),
        "t2 was never carried, so its id needs no rename"
    );
}

/// A brain that answers verification with per-criterion JSON: a queue of raw
/// verdict payloads, the last one repeating, plus the two plans so a retry can
/// be told apart. Every prompt is recorded for assertions.
struct CriteriaBrain {
    plan: serde_json::Value,
    retry_plan: serde_json::Value,
    verdicts: Mutex<Vec<serde_json::Value>>,
    prompts: Mutex<Vec<String>>,
}

impl CriteriaBrain {
    fn new(
        plan: serde_json::Value,
        retry_plan: serde_json::Value,
        verdicts: Vec<serde_json::Value>,
    ) -> Self {
        Self {
            plan,
            retry_plan,
            verdicts: Mutex::new(verdicts),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Brain for CriteriaBrain {
    async fn ask(&self, prompt: &str) -> anyhow::Result<String> {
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
            let mut verdicts = self.verdicts.lock().await;
            let verdict = if verdicts.len() > 1 {
                verdicts.remove(0)
            } else {
                verdicts
                    .first()
                    .cloned()
                    .unwrap_or_else(|| json!({"verdict":"pass"}))
            };
            return Ok(verdict.to_string());
        }
        anyhow::bail!("unexpected prompt: {prompt}")
    }

    fn label(&self) -> String {
        "criteria".into()
    }

    fn model(&self) -> String {
        "criteria".into()
    }
}

/// Every acceptance criterion is met and the verifier still says `fail`: the
/// work is done and the objection is to the write-up, so a second round would
/// repeat finished work. It must not run, and the run must say why.
#[tokio::test]
async fn a_report_fail_stops_after_round_one_and_keeps_the_synthesis() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-report-fail", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(CriteriaBrain::new(
        json!({"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}),
        json!({"tasks":[{"id":"fix","role":"writer","brief":"quote the path","depends_on":[]}]}),
        vec![json!({
            "verdict":"fail",
            "criteria":[{"text":"it works","met":true,"evidence":"t1: output"}],
            "issues":["the deliverable does not quote the path its evidence came from"]
        })],
    ));
    let worker = Arc::new(RecordingWorker {
        ids: Mutex::new(Vec::new()),
    });
    let store = Store::in_memory().await.unwrap();
    let worker_trait: Arc<dyn Worker> = worker.clone();
    let engine = Engine::new(
        cfg.clone(),
        store.clone(),
        bus,
        Arc::new(Api::new(&cfg).unwrap()),
        brain.clone(),
        worker_trait,
        Arc::new(Mutex::new(HashSet::new())),
        false,
    );

    let state = engine
        .run(
            "build a thing",
            &["it works".into()],
            "run-report-fail",
            false,
        )
        .await
        .expect("run");

    assert_eq!(state.verdict.as_deref(), Some("fail"));
    assert_eq!(
        state.fail_kind.as_deref(),
        Some("report"),
        "all criteria met and still fail is a report fail"
    );
    assert_eq!(
        state.rounds, 1,
        "a report fail must not start a second round"
    );
    assert_eq!(
        worker.ids.lock().await.clone(),
        vec!["t1".to_string()],
        "nothing is dispatched in a second round"
    );
    assert_eq!(
        state.synthesis, "# deliverable\nmerged output",
        "the synthesis stays the deliverable the operator reads"
    );
    assert!(
        state
            .issues
            .iter()
            .any(|issue| issue.contains("does not quote the path")),
        "the objection reaches the operator: {:?}",
        state.issues
    );

    let prompts = brain.prompts.lock().await.clone();
    assert!(
        !prompts
            .iter()
            .any(|prompt| prompt.contains("WORK ALREADY COMPLETED")),
        "a report fail must not ask for a retry plan: {prompts:?}"
    );
    let verify_prompt = prompts
        .iter()
        .find(|prompt| prompt.contains("Check the deliverable"))
        .expect("verify prompt");
    assert!(
        verify_prompt.contains("\"criteria\"") && verify_prompt.contains("\"met\""),
        "the verifier is asked for a per-criterion judgement: {verify_prompt}"
    );

    let events = store.events("run-report-fail", 100).await.unwrap();
    assert!(
        events
            .iter()
            .any(|line| line.contains("verdict fail (report)")),
        "the run log must name the report fail: {events:?}"
    );
}

/// An unmet criterion is missing work: the targeted retry round from the
/// reuse path still runs and the run can recover to a pass.
#[tokio::test]
async fn a_work_fail_still_runs_the_targeted_second_round() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-work-fail", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(CriteriaBrain::new(
        json!({"tasks":[{"id":"t1","role":"researcher","brief":"find facts","depends_on":[]}]}),
        json!({"tasks":[{"id":"fix","role":"tester","brief":"run the test","depends_on":[]}]}),
        vec![
            json!({
                "verdict":"fail",
                "criteria":[{"text":"it works","met":false,"evidence":"no test output"}],
                "issues":["no test evidence"]
            }),
            json!({
                "verdict":"pass",
                "criteria":[{"text":"it works","met":true,"evidence":"fix: test exit 0"}],
                "issues":[]
            }),
        ],
    ));
    let worker = Arc::new(RecordingWorker {
        ids: Mutex::new(Vec::new()),
    });
    let store = Store::in_memory().await.unwrap();
    let worker_trait: Arc<dyn Worker> = worker.clone();
    let engine = Engine::new(
        cfg.clone(),
        store.clone(),
        bus,
        Arc::new(Api::new(&cfg).unwrap()),
        brain.clone(),
        worker_trait,
        Arc::new(Mutex::new(HashSet::new())),
        false,
    );

    let state = engine
        .run(
            "build a thing",
            &["it works".into()],
            "run-work-fail",
            false,
        )
        .await
        .expect("run");

    assert_eq!(state.rounds, 2, "an unmet criterion must retry");
    assert_eq!(state.verdict.as_deref(), Some("pass"));
    assert_eq!(state.fail_kind, None, "the final pass carries no fail kind");
    let mut dispatched = worker.ids.lock().await.clone();
    dispatched.sort();
    assert_eq!(
        dispatched,
        vec!["fix".to_string(), "t1".to_string()],
        "the retry dispatches only the remediation task"
    );

    let prompts = brain.prompts.lock().await.clone();
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains("WORK ALREADY COMPLETED")),
        "a work fail uses the targeted round: {prompts:?}"
    );
}
