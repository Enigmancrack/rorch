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
use rorch::model::Task;
use rorch::store::Store;

use common::{StubBrain, StubWorker};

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
    assert_eq!(state.results.len(), 1, "replan clears the previous round");
    let _ = brain_for_assert;
}

#[tokio::test]
async fn invalid_plan_falls_back_to_one_researcher() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_cfg(dir.path());
    let bus = Arc::new(
        Bus::open("run-bad", &dir.path().join("bus.sqlite"))
            .await
            .unwrap(),
    );
    let brain = Arc::new(StubBrain::new(json!("not a plan"), "pass"));
    let worker = Arc::new(StubWorker::new(None));
    let engine = build(cfg, brain, worker, bus).await;

    let state = engine
        .run("do it", &[], "run-bad", false)
        .await
        .expect("run");
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks[0].role, "researcher");
    assert_eq!(state.verdict.as_deref(), Some("pass"));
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
