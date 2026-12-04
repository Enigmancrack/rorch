# Handoff — rorch

State of the project for whoever (agent or human) continues next. Companion to
[`AGENTS.md`](../AGENTS.md) (how to work here) and [`README.md`](../README.md) (what it is).

## Current state

- **Version:** 2.1.0, published as a GitHub release with a prebuilt
  `x86_64-unknown-linux-gnu` binary and its sha256.
- **Language:** Rust only, no runtime inside the crate besides a running OpenCode server and
  an OpenAI-compatible brain endpoint.
- **Gate:** green — `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test` (29 tests), `rust-anything spec check .` (5 approved CLI cases).
- **Coverage of behaviour:** API client (retry, poll, interrupt, export), full pipeline
  (pass, replan once, invalid plan fallback, bus questions, resume without re-dispatch),
  SQLite store and bus round-trip, tool jail and shell allowlist, config precedence and title
  template, CLI surface.

## How to verify a checkout in two minutes

```bash
cargo test                        # offline
cargo build --release
./target/release/rorch --version  # rorch 2.0.2
./target/release/rorch graph      # no server needed
./target/release/rorch explain    # needs a config, no server needed
```

With a live OpenCode server: `rorch doctor --deep`, then one small
`rorch run "<small goal>" --executor llm --stream`.

## Known limitations

- Linux-first: SIGPIPE handling and process-group kill are `cfg(unix)`; Windows is untested.
- Single machine, single user. The store is SQLite WAL; do not put it on a network share.
- The in-process `tools` executor is read-only by design. Coding happens through
  `session`/`subagent` workers.
- `model = "auto"` depends on the endpoint exposing `/v1/models`; endpoints without it need an
  explicit model.
- Verification is model judgement against acceptance criteria, not a formal prover. It is
  honest about a failed verdict, but a `pass` is only as good as the criteria.
- No TUI of its own: the UI is the stream and the OpenCode session panel.

## Observability

`rorch trace <id>` reads `events` and `tasks` from the store and prints the timeline;
`rorch trace <id> --json` is the machine-readable form; `rorch graph --run <id>` renders the
task graph. These replace what LangGraph's checkpoint viewer gave the prototype, and they need
no extra process.

## Open work / next steps

1. **Trace pagination.** `trace` loads the whole event log; a `--limit` and a cursor would
   help on runs with thousands of events.
2. **Integration test for prune.** `prune_children` is exercised only through the CLI; a
   wiremock test that lists `[rorch]` sessions with old `time.updated` and asserts the DELETE
   calls would close the last untested path.
3. **Windows/MSRV CI.** Add a matrix job; the SIGPIPE block needs a non-unix branch review.
4. **Structured `--json` schema.** `print_json` emits the run state; document it as a stable
   schema or version it.
5. **Cost accounting.** Tokens and cost per task are already polled; surface them in
   `status`/`--json`.
6. **Retention for `bus.sqlite`.** `prune` cleans runs and sessions, not bus rows.
7. **Docs:** a worked example of the bus relay in the README (question → answer task →
   replayed worker).

## Environment assumptions

- `opencode` binary on `PATH` for the `subagent` executor; a server for `session`.
- Server endpoint + password from `~/.local/state/opencode/service.json`, or
  `RORCH_API_URL` / `RORCH_API_PASSWORD`.
- Brain: anything OpenAI-compatible; `[brain] preflight` checks it before a run.
- Default config path `~/.config/rorch/config.toml`; state under `~/.local/share/rorch`.

## Where to look first when something breaks

| Symptom | Look at |
|---|---|
| run ends `failed: engine_restarted` | `src/api.rs` (service pid), `src/engine.rs` (resume) |
| worker hangs past its deadline | `src/executors.rs` (timeout path), `[run] task_timeout` |
| `rorch resume` re-runs finished work | `src/store.rs` (`load_run`, `task_rows`) |
| wrong model used | `src/brain.rs` (`resolve_model`, cache), `rorch models` |
| bus question never answered | `src/engine.rs` (relay), `src/bus.rs` (mark/find) |
| child sessions pile up | `[run] keep_children`, `rorch prune`, `retention_days` |
