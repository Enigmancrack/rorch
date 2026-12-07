use rorch::bus::Bus;
use rorch::model::{Task, TaskResult};
use rorch::store::Store;

/// A database written by rorch 2.3.x: no `round`/`synthesis` columns and
/// `user_version` still 0. Opening it must migrate instead of failing.
#[tokio::test]
async fn opening_an_old_ledger_migrates_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE runs (
                 id TEXT PRIMARY KEY,
                 goal TEXT NOT NULL,
                 acceptance TEXT NOT NULL DEFAULT '[]',
                 phase TEXT NOT NULL DEFAULT 'new',
                 verdict TEXT,
                 rounds INTEGER NOT NULL DEFAULT 0,
                 consults INTEGER NOT NULL DEFAULT 0,
                 error TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             INSERT INTO runs (id, goal, created_at, updated_at)
                 VALUES ('old-run', 'old goal', 1, 1);
             PRAGMA user_version = 0;",
        )
        .unwrap();
    }

    let store = Store::open(&path).await.unwrap();
    let runs = store.list_runs(10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, "old-run");
    // The migrated row must be readable through the new columns.
    store.set_phase("old-run", "dispatch").await.unwrap();
    let record = store.load_run("old-run").await.unwrap().unwrap();
    assert_eq!(record.state.round, 0);
    assert_eq!(record.state.synthesis, "");
    let version: i64 = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(version, 1);
}

/// A ledger from a newer rorch must be refused, not silently relabelled.
#[tokio::test]
async fn a_newer_ledger_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let error = Store::open(&path).await.err().expect("open must fail");
    let text = format!("{error:#}");
    assert!(
        text.contains("newer than this rorch"),
        "unexpected error: {text}"
    );
}

#[tokio::test]
async fn corrupt_acceptance_criteria_fail_to_load_instead_of_disappearing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    let store = Store::open(&path).await.unwrap();
    store
        .upsert_run("corrupt-acceptance", "goal", &["criterion".into()])
        .await
        .unwrap();
    drop(store);

    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE runs SET acceptance = 'not-json' WHERE id = 'corrupt-acceptance'",
            [],
        )
        .unwrap();

    let store = Store::open(&path).await.unwrap();
    let error = store
        .load_run("corrupt-acceptance")
        .await
        .expect_err("corrupt acceptance must not load as an empty list");
    assert!(error.to_string().contains("decode acceptance criteria"));
}

#[tokio::test]
async fn corrupt_task_dependencies_fail_to_load_instead_of_disappearing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    let store = Store::open(&path).await.unwrap();
    store
        .upsert_run("corrupt-dependencies", "goal", &["criterion".into()])
        .await
        .unwrap();
    store
        .save_tasks(
            "corrupt-dependencies",
            0,
            &[Task::work("t1", "coder", "work")],
        )
        .await
        .unwrap();
    drop(store);

    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE tasks SET depends_on = 'not-json' WHERE run_id = 'corrupt-dependencies'",
            [],
        )
        .unwrap();

    let store = Store::open(&path).await.unwrap();
    let error = store
        .load_run("corrupt-dependencies")
        .await
        .expect_err("corrupt dependencies must not load as an empty list");
    assert!(
        error
            .to_string()
            .contains("decode dependencies for task t1")
    );
}

#[tokio::test]
async fn store_roundtrip_and_prune() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("runs.sqlite")).await.unwrap();
    store
        .upsert_run("run-1", "goal", &["criterion".into()])
        .await
        .unwrap();
    let tasks = vec![
        Task::work("t1", "researcher", "find facts"),
        Task::work("t2", "coder", "write code"),
    ];
    store.save_tasks("run-1", 0, &tasks).await.unwrap();
    store
        .set_task_status("run-1", 0, "t1", "running", Some("ses_1"))
        .await
        .unwrap();
    let result = TaskResult {
        task_id: "t1".into(),
        role: "researcher".into(),
        output: "found".into(),
        ok: true,
        round: 0,
        session_id: Some("ses_1".into()),
        cost: 0.1,
        tokens: 3,
    };
    store.save_result("run-1", &result).await.unwrap();
    store
        .save_result(
            "run-1",
            &TaskResult {
                task_id: "t2".into(),
                role: "coder".into(),
                output: "implemented".into(),
                ok: true,
                round: 1,
                cost: 0.2,
                tokens: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store.set_phase("run-1", "dispatch").await.unwrap();
    store.set_outcome("run-1", None, 0, 0, None).await.unwrap();

    let record = store.load_run("run-1").await.unwrap().expect("run");
    assert_eq!(record.phase, "dispatch");
    assert_eq!(record.state.goal, "goal");
    assert_eq!(record.state.tasks.len(), 2);
    assert_eq!(record.state.results.len(), 1);
    assert_eq!(record.state.results[0].output, "found");
    let rows = store.task_rows("run-1", 0).await.unwrap();
    assert!(rows.iter().any(|(id, status, session)| {
        id == "t1" && status == "running" && session.as_deref() == Some("ses_1")
    }));

    let runs = store.list_runs(10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].output_tokens, 8);
    assert!((runs[0].reported_cost - 0.3).abs() < 1e-9);
    let usage = store.usage("run-1").await.unwrap();
    assert_eq!(usage.output_tokens, 8);
    assert!((usage.reported_cost - 0.3).abs() < 1e-9);
    assert_eq!(store.events("run-1", 10).await.unwrap().len(), 0);

    // A zero retention must never wipe the ledger (it is clamped to one day).
    let deleted = store.prune(0).await.unwrap();
    assert_eq!(deleted, 0, "prune(0) must not delete anything");
    assert!(store.load_run("run-1").await.unwrap().is_some());
}

#[tokio::test]
async fn bus_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let bus = Bus::open("run-bus", &dir.path().join("bus.sqlite"))
        .await
        .unwrap();
    let question = bus
        .send("t1", "reviewer", "is it safe?", "question", "")
        .await
        .unwrap();
    let open = bus.open_questions().await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, question);
    assert!(bus.inbox("t1", true).await.unwrap().is_empty());
    let delivered = bus.consume("reviewer").await.unwrap();
    assert_eq!(delivered.len(), 1);
    let answer = bus
        .send("a-1", "t1", "ano", "answer", &question)
        .await
        .unwrap();
    bus.mark(&question, "answered").await.unwrap();
    assert!(bus.open_questions().await.unwrap().is_empty());
    let inbox = bus.consume("t1").await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].body, "ano");
    assert_eq!(inbox[0].reply_to, question);
    assert_eq!(bus.log().await.unwrap().len(), 2);
    assert!(bus.find(&answer).await.unwrap().is_some());
}

#[tokio::test]
async fn bus_prune_removes_only_messages_before_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bus.sqlite");
    let bus = Bus::open("run-bus", &path).await.unwrap();
    let old = bus.send("t1", "t2", "old", "note", "").await.unwrap();
    let recent = bus.send("t1", "t2", "recent", "note", "").await.unwrap();
    drop(bus);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("UPDATE messages SET ts=1 WHERE id=?1", [&old])
        .unwrap();
    conn.execute("UPDATE messages SET ts=100 WHERE id=?1", [&recent])
        .unwrap();
    drop(conn);

    let bus = Bus::open("run-bus", &path).await.unwrap();
    assert_eq!(bus.prune_before(50.0).await.unwrap(), 1);
    assert!(bus.find(&old).await.unwrap().is_none());
    assert_eq!(bus.find(&recent).await.unwrap().unwrap().body, "recent");
}

#[tokio::test]
async fn trace_events_and_task_state_are_ordered() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("runs.sqlite")).await.unwrap();
    store
        .upsert_run("run-t", "goal", &["criterion".into()])
        .await
        .unwrap();
    store
        .save_tasks("run-t", 0, &[Task::work("t1", "researcher", "brief")])
        .await
        .unwrap();
    store
        .set_task_status("run-t", 0, "t1", "done", Some("ses_9"))
        .await
        .unwrap();
    store
        .add_event("run-t", "plan", "info", None, "planning", None)
        .await
        .unwrap();
    store
        .add_event(
            "run-t",
            "wave",
            "info",
            Some("t1"),
            "dispatched",
            Some("{}"),
        )
        .await
        .unwrap();

    let events = store.trace_events("run-t").await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].phase, "plan");
    assert_eq!(events[1].task_id.as_deref(), Some("t1"));
    assert!(events[1].ts >= events[0].ts);

    let tasks = store.task_state("run-t").await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "done");
    assert_eq!(tasks[0].session_id.as_deref(), Some("ses_9"));

    assert!(store.trace_events("nope").await.unwrap().is_empty());
}

#[tokio::test]
async fn trace_page_cursor_continues_in_append_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("runs.sqlite")).await.unwrap();
    store.upsert_run("run-page", "goal", &[]).await.unwrap();
    for message in ["first", "second", "third"] {
        store
            .add_event("run-page", "work", "info", None, message, None)
            .await
            .unwrap();
    }

    let first = store.trace_page("run-page", 2, None).await.unwrap();
    assert_eq!(
        first
            .events
            .iter()
            .map(|event| event.message.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    let cursor = first.next_cursor.expect("there is another page");
    let second = store.trace_page("run-page", 2, Some(cursor)).await.unwrap();
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].message, "third");
    assert!(second.next_cursor.is_none());
    assert_eq!(first.duration_ms, second.duration_ms);
}
