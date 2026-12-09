use rorch::bus::Bus;
use rorch::model::{Task, TaskResult};
use rorch::store::{STALE_GRACE_MS, Store, goal_hash};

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

/// A run whose process was killed mid-dispatch never leaves its phase on its
/// own. The sweep closes it out; the run next to it that wrote a minute ago is
/// still working and must not be touched.
#[tokio::test]
async fn sweep_abandons_dead_runs_and_spares_live_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    {
        let store = Store::open(&path).await.unwrap();
        for id in ["dead", "live"] {
            store
                .upsert_run(id, "goal", &["criterion".to_string()])
                .await
                .unwrap();
            store.set_phase(id, "dispatch").await.unwrap();
            store
                .save_tasks(id, 0, &[Task::work("t1", "coder", "do the work")])
                .await
                .unwrap();
            store
                .set_task_status(id, 0, "t1", "running", Some("ses_1"))
                .await
                .unwrap();
        }
        // A run that reached a verdict is terminal, however old it is.
        store.upsert_run("finished", "goal", &[]).await.unwrap();
        store.set_phase("finished", "done").await.unwrap();

        // Two hours of silence for the corpses, one minute for the live run.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE runs SET updated_at = updated_at - 7200000 WHERE id IN ('dead', 'finished')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET updated_at = updated_at - 60000 WHERE id = 'live'",
            [],
        )
        .unwrap();
    }

    let store = Store::open(&path).await.unwrap();
    assert_eq!(
        store.sweep_stale(STALE_GRACE_MS).await.unwrap(),
        vec!["dead".to_string()]
    );

    let dead = store.load_run("dead").await.unwrap().expect("dead run");
    assert_eq!(dead.phase, "abandoned");
    assert_eq!(dead.error.as_deref(), Some("process died"));
    // Nothing was deleted: tasks, status and session id survive the sweep.
    assert_eq!(dead.state.tasks.len(), 1);
    let rows = store.task_rows("dead", 0).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "running");
    assert_eq!(rows[0].2.as_deref(), Some("ses_1"));

    let live = store.load_run("live").await.unwrap().expect("live run");
    assert_eq!(live.phase, "dispatch");
    assert!(live.error.is_none());
    assert_eq!(
        store.load_run("finished").await.unwrap().unwrap().phase,
        "done"
    );

    // Idempotent, and `status --stale` finds the corpse by name.
    assert!(store.sweep_stale(STALE_GRACE_MS).await.unwrap().is_empty());
    let abandoned = store.abandoned_runs(10).await.unwrap();
    assert_eq!(abandoned.len(), 1);
    assert_eq!(abandoned[0].id, "dead");
    assert_eq!(abandoned[0].error.as_deref(), Some("process died"));
    assert!(
        store
            .trace_events("dead")
            .await
            .unwrap()
            .iter()
            .any(|event| event.message.contains("process died"))
    );
}

/// `status --usage` reads one aggregate per run and one per verdict. `via =
/// "session"` exports cost 0, so the rollup must carry the token totals even
/// when the cost is unknown, and a retry must count as a result, not a task.
#[tokio::test]
async fn usage_rows_roll_up_tokens_and_tasks_per_run_and_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("runs.sqlite")).await.unwrap();

    store
        .upsert_run("run-pass", "goal", &["criterion".into()])
        .await
        .unwrap();
    store
        .save_tasks(
            "run-pass",
            0,
            &[
                Task::work("t1", "coder", "one"),
                Task::work("t2", "coder", "two"),
            ],
        )
        .await
        .unwrap();
    for (task, tokens) in [("t1", 100), ("t2", 50), ("t1", 25)] {
        store
            .save_result(
                "run-pass",
                &TaskResult {
                    task_id: task.into(),
                    role: "coder".into(),
                    output: "done".into(),
                    ok: true,
                    round: 0,
                    cost: 0.0,
                    tokens,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    store
        .set_outcome("run-pass", Some("pass"), 1, 0, None)
        .await
        .unwrap();

    store
        .upsert_run("run-unverified", "goal", &["criterion".into()])
        .await
        .unwrap();
    store
        .save_tasks("run-unverified", 0, &[Task::work("t1", "coder", "one")])
        .await
        .unwrap();
    store
        .save_result(
            "run-unverified",
            &TaskResult {
                task_id: "t1".into(),
                role: "coder".into(),
                output: "done".into(),
                ok: true,
                round: 0,
                cost: 0.0,
                tokens: 40,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .set_outcome("run-unverified", Some("unverified"), 1, 0, None)
        .await
        .unwrap();

    let rows = store.usage_rows(10).await.unwrap();
    assert_eq!(rows.len(), 2);
    let pass = rows
        .iter()
        .find(|row| row.id == "run-pass")
        .expect("run-pass");
    assert_eq!(pass.tasks, 2, "a retry is a result, not a second task");
    assert_eq!(pass.results, 3);
    assert_eq!(pass.output_tokens, 175);
    assert_eq!(pass.reported_cost, 0.0, "a session brain reports no cost");
    assert_eq!(pass.verdict.as_deref(), Some("pass"));

    let unverified = rows
        .iter()
        .find(|row| row.id == "run-unverified")
        .expect("run-unverified");
    assert_eq!(unverified.tasks, 1);
    assert_eq!(unverified.results, 1);
    assert_eq!(unverified.output_tokens, 40);

    // The rollup is the sum of the rows, so the two views cannot disagree.
    let verdicts = rorch::store::sum_by_verdict(&rows);
    assert_eq!(verdicts.len(), 2);
    let pass_total = verdicts
        .iter()
        .find(|verdict| verdict.verdict.as_deref() == Some("pass"))
        .expect("pass rollup");
    assert_eq!(pass_total.runs, 1);
    assert_eq!(pass_total.tasks, 2);
    assert_eq!(pass_total.results, 3);
    assert_eq!(pass_total.output_tokens, 175);
    let unverified_total = verdicts
        .iter()
        .find(|verdict| verdict.verdict.as_deref() == Some("unverified"))
        .expect("unverified rollup");
    assert_eq!(unverified_total.output_tokens, 40);

    // The limit applies to runs, newest first; one run is still one row.
    assert_eq!(store.usage_rows(1).await.unwrap().len(), 1);
}

/// The sweep must close out every phase the engine can die in, and it must never
/// touch a run that is already terminal. The SQL phase list is the contract: a
/// phase missing from it leaves a corpse on the board forever.
#[tokio::test]
async fn sweep_covers_every_in_flight_phase_and_spares_every_terminal_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.sqlite");
    let in_flight = ["new", "plan", "dispatch", "synth", "verify"];
    let terminal = ["done", "abandoned", "cancelled"];
    {
        let store = Store::open(&path).await.unwrap();
        for phase in in_flight {
            let id = format!("stale-{phase}");
            store.upsert_run(&id, "goal", &[]).await.unwrap();
            store.set_phase(&id, phase).await.unwrap();
        }
        for phase in terminal {
            let id = format!("keep-{phase}");
            store.upsert_run(&id, "goal", &[]).await.unwrap();
            store.set_phase(&id, phase).await.unwrap();
        }
        // A dispatching run that heartbeat inside the grace window is alive.
        store.upsert_run("fresh", "goal", &[]).await.unwrap();
        store.set_phase("fresh", "dispatch").await.unwrap();

        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE runs SET updated_at = updated_at - 7200000
             WHERE id LIKE 'stale-%' OR id LIKE 'keep-%'",
            [],
        )
        .unwrap();
    }

    let store = Store::open(&path).await.unwrap();
    let mut swept = store.sweep_stale(STALE_GRACE_MS).await.unwrap();
    swept.sort();
    let mut expected: Vec<String> = in_flight
        .iter()
        .map(|phase| format!("stale-{phase}"))
        .collect();
    expected.sort();
    assert_eq!(swept, expected, "every in-flight phase must be swept");

    for phase in in_flight {
        let run = store
            .load_run(&format!("stale-{phase}"))
            .await
            .unwrap()
            .expect("stale run");
        assert_eq!(run.phase, "abandoned", "phase {phase} was not swept");
        assert_eq!(run.error.as_deref(), Some("process died"));
    }
    for phase in terminal {
        let run = store
            .load_run(&format!("keep-{phase}"))
            .await
            .unwrap()
            .expect("terminal run");
        assert_eq!(run.phase, phase, "a terminal run moved out of {phase}");
    }
    assert_eq!(
        store.load_run("fresh").await.unwrap().unwrap().phase,
        "dispatch",
        "a run inside the grace window is still working"
    );
}

/// A ledger written before `runs.goal_hash` existed: opening it must add the
/// column, fill the fingerprint of every old row and keep the rows untouched.
/// A second open is a no-op — a filled hash (even a hand-written one) is never
/// recomputed, so the migration is idempotent and cannot lose data.
#[tokio::test]
async fn opening_a_ledger_without_goal_hash_migrates_and_backfills_it() {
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
                 round INTEGER NOT NULL DEFAULT 0,
                 consults INTEGER NOT NULL DEFAULT 0,
                 synthesis TEXT NOT NULL DEFAULT '',
                 error TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             INSERT INTO runs (id, goal, acceptance, verdict, created_at, updated_at)
                 VALUES ('old-pass', '  fix   the bug ', '[\"cargo test passes\"]', 'pass', 1, 1);
             INSERT INTO runs (id, goal, acceptance, created_at, updated_at)
                 VALUES ('old-nohash', 'other goal', '[]', 2, 2);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        let has_column = |conn: &rusqlite::Connection| {
            let mut stmt = conn.prepare("PRAGMA table_info(runs)").unwrap();
            stmt.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<Vec<String>>>()
                .unwrap()
                .iter()
                .any(|name| name == "goal_hash")
        };
        assert!(!has_column(&conn), "fixture must predate goal_hash");
    }

    let store = Store::open(&path).await.unwrap();
    let expected = goal_hash("fix the bug", &["cargo test passes".to_string()]);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let hash: String = conn
            .query_row("SELECT goal_hash FROM runs WHERE id='old-pass'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(hash, expected, "the old row was not backfilled");
        // Normalization means one space and no padding, in goal and criterion.
        assert_eq!(
            expected,
            goal_hash("fix the bug", &["  cargo   test  passes ".to_string()])
        );
        // No other column moved: the goal text keeps its original shape.
        let (goal, verdict): (String, Option<String>) = conn
            .query_row(
                "SELECT goal, verdict FROM runs WHERE id='old-pass'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(goal, "  fix   the bug ");
        assert_eq!(verdict.as_deref(), Some("pass"));
        // A hash that is already there is never recomputed.
        conn.execute(
            "UPDATE runs SET goal_hash='hand-written' WHERE id='old-nohash'",
            [],
        )
        .unwrap();
    }

    // Idempotent: reopening leaves the stored values alone.
    let store_again = Store::open(&path).await.unwrap();
    let hash: String = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.query_row(
            "SELECT goal_hash FROM runs WHERE id='old-nohash'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(hash, "hand-written");
    assert_eq!(store_again.list_runs(10).await.unwrap().len(), 2);
    drop(store);
}

/// The bug this fixes: the ledger held the same goal two or three times and a
/// `run` said nothing. The fingerprint ignores whitespace, the lookup reports
/// the earlier run with its verdict, and the warning names both the thread and
/// the verdict.
#[tokio::test]
async fn a_duplicate_goal_is_reported_with_the_earlier_verdict_and_thread() {
    let store = Store::in_memory().await.unwrap();
    store
        .upsert_run("first-run", " ship\n the  release ", &["tests pass".into()])
        .await
        .unwrap();
    store.set_phase("first-run", "done").await.unwrap();
    store
        .set_outcome("first-run", Some("pass"), 1, 0, None)
        .await
        .unwrap();

    // Same goal with different whitespace and the same acceptance: a duplicate.
    let hash = goal_hash("ship the release", &["tests pass".into()]);
    let priors = store.prior_goals(&hash, "second-run", 3).await.unwrap();
    assert_eq!(priors.len(), 1);
    assert_eq!(priors[0].id, "first-run");
    assert_eq!(priors[0].verdict.as_deref(), Some("pass"));
    let warning = priors[0].warning();
    assert!(warning.starts_with("WARN: "), "warning: {warning}");
    assert!(warning.contains("first-run"), "warning: {warning}");
    assert!(warning.contains("verdict: pass"), "warning: {warning}");

    // A different acceptance is a different run, and a run never matches itself.
    let other = goal_hash("ship the release", &["tests pass".into(), "docs".into()]);
    assert!(
        store
            .prior_goals(&other, "second-run", 3)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .prior_goals(&hash, "first-run", 3)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The fingerprint itself: SHA-256 over the normalized goal plus every
/// criterion, pinned to values computed outside this crate (`printf ... | sha256sum`).
#[tokio::test]
async fn goal_hash_normalizes_whitespace_and_matches_sha256_vectors() {
    assert_eq!(
        goal_hash("fix the bug", &[]),
        "280fd7e3571b7c850d6fe771aee96db0ccdeef47910414e3a4a93bb06ea9f7c2"
    );
    assert_eq!(
        goal_hash("fix the bug", &["cargo test passes".into()]),
        "59fdaa99cae05f4bfbe9a59b3f10c5b9fb49bc5a319343ffae97ffb9cd6d376f"
    );
    // Goal and criteria are separated, never concatenated: 0x1f between them.
    assert_eq!(
        goal_hash("Goal  X\n b  ", &["a  b".into()]),
        "307e51d639685f8be9a299c65ecef8ab57c055a7c73d4abd75e3bc2d17de71ae"
    );
    // Whitespace is the only thing normalized; case and wording still matter.
    assert_ne!(goal_hash("fix the bug", &[]), goal_hash("Fix the bug", &[]));
}

/// The fingerprint is written on insert and refreshed when a thread id is
/// reused with a new goal; a resume of an unknown run never clears it.
#[tokio::test]
async fn upsert_run_keeps_the_goal_hash_in_step_with_the_goal() {
    let store = Store::in_memory().await.unwrap();
    store.upsert_run("reused", "one", &[]).await.unwrap();
    store.upsert_run("reused", "two", &[]).await.unwrap();
    // The resume path writes an empty goal: it must not wipe the fingerprint.
    store.upsert_run("reused", "", &[]).await.unwrap();

    let two = store
        .prior_goals(&goal_hash("two", &[]), "probe", 3)
        .await
        .unwrap();
    assert_eq!(two.len(), 1, "the row lost the hash of its current goal");
    assert_eq!(two[0].id, "reused");
    assert_eq!(
        store
            .prior_goals(&goal_hash("one", &[]), "probe", 3)
            .await
            .unwrap()
            .len(),
        0,
        "the row still carries the stale hash"
    );
    assert_eq!(
        store
            .prior_goals(&goal_hash("two", &[]), "reused", 3)
            .await
            .unwrap()
            .len(),
        0,
        "a run never matches itself"
    );
}
