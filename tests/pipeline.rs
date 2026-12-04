mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::json;
use tokio::sync::Mutex;

use rorch::api::Api;
use rorch::bus::Bus;
use rorch::engine::Engine;
use rorch::store::Store;

use common::{StubBrain, StubWorker};

async fn build(
    cfg: rorch::config::Config,
    brain: Arc<StubBrain>,
    worker: Arc<StubWorker>,
    bus: Arc<Bus>,
) -> Engine {
    let store = Store::in_memory().await.expect("store");
    let api = Arc::new(Api::new(&cfg).expect("api"));
    let live = Arc::new(Mutex::new(HashSet::new()));
    Engine::new(cfg, store, bus, api, brain, worker, live, false)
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
