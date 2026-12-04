# Handoff — rorch

State of the project for whoever (agent or human) continues next. Companion to
[`AGENTS.md`](../AGENTS.md) (how to work here) and [`README.md`](../README.md) (what it is).

## Current state

- **Version:** 2.2.0. The Linux release archive and SHA256 were built and verified locally;
  no GitHub release or tag has been published.
- **Language:** Rust only, no runtime inside the crate besides a running OpenCode server and
  an OpenAI-compatible brain endpoint.
- **Code gate:** green — `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --all-targets` (34 tests).
- **Spec gate:** `rust-anything` is unavailable in this environment, so `rust-anything spec check .`
  and approval of the updated version snapshot remain outstanding. The five recorded CLI cases
  were manually checked against the release binary.
- **Coverage of behaviour:** API client (retry, poll, interrupt, export), full pipeline
  (pass, replan once, invalid plan fallback, bus questions, resume without re-dispatch),
  SQLite store and bus round-trip, tool jail and shell allowlist, config precedence and title
  template, CLI surface.

## How to verify a checkout in two minutes

```bash
cargo test                        # offline
cargo build --release
./target/release/rorch --version  # rorch 2.2.0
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

`rorch trace <id> [--limit N] [--cursor ID]` reads `events` and `tasks` from the store and prints
a page of the timeline; `--json` emits schema version 1 and a cursor for the next page.
`rorch status`, run JSON and trace JSON include output-token totals and endpoint-reported cost.
`rorch graph --run <id>` renders the task graph. These replace what LangGraph's checkpoint
viewer gave the prototype, and they need no extra process.

## Open work / next steps

1. **Complete spec approval.** Run `rust-anything spec check .` and approve the changed version
   snapshot when the documented tool is available.
2. **Windows/MSRV CI.** Add a matrix job only after reviewing the SIGPIPE and process-group
   code paths; until then the support statement remains Linux-first.
3. **Publish the release.** After spec approval and authorization, tag 2.2.0 and publish the
   already verified Linux archive and sha256.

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
