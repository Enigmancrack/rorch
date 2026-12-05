# Handoff — rorch

State of the project for whoever (agent or human) continues next. Companion to
[`AGENTS.md`](../AGENTS.md) (how to work here) and [`README.md`](../README.md) (what it is).

## Current state

- **Version:** 2.3.1 on master (subagent-visibility fix); 2.3.0 is the published GitHub release
  (tag `v2.3.0`, Linux archive + sha256). The 2.3.1 tag is not created yet.
- **Language:** Rust only, no runtime inside the crate besides a running OpenCode server and
  an OpenAI-compatible brain endpoint.
- **Code gate:** green — `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --all-targets`. CI (`.github/workflows/ci.yml`) runs the same gate and a FUSE job
  that builds the `Enigmancrack/mcpfs` fork, mounts the fixture server, invokes a tool and
  unmounts.
- **Spec gate:** `rust-anything spec check .` with six approved CLI cases (the `version` and
  `mcpfs_help` snapshots were approved on 2026-12-05).
- **Coverage of behaviour:** API client (retry, poll, interrupt, export), full pipeline
  (pass, replan once, invalid plan fallback, bus questions, resume without re-dispatch),
  SQLite store and bus round-trip, tool jail and shell allowlist, config precedence and title
  template, CLI surface, the `mcpfs` mount lifecycle (state, wrappers, clean errors).

## How to verify a checkout in two minutes

```bash
cargo test                        # offline
cargo build --release
./target/release/rorch --version  # rorch 2.3.0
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
- `subagent` workers need a parent session to appear in the TUI panel; the CLI run gets
  `--session <child>` and is never archived. Without `OPENCODE_SESSION_ID` it is a visible
  top-level session, not a child.
  `session`/`subagent` workers.
- `model = "auto"` depends on the endpoint exposing `/v1/models`; endpoints without it need an
  explicit model.
- Verification is model judgement against acceptance criteria, not a formal prover. It is
  honest about a failed verdict, but a `pass` is only as good as the criteria.
- No TUI of its own: the UI is the stream and the OpenCode session panel.
- `mcpfs` mounts are per-user and depend on `/dev/fuse`, `fusermount3` and the external
  `mcpfs-fusefs` binary. Discovery runs once per mount: a slow server delays the whole catalog,
  and a changed server list needs a remount. Several mounts are tracked independently, keyed by
  mount point; `status` exits 1 on a stale one and `--fix` restarts it.
- Local mcpfs checkout (`~/mcpfs`) carries one patch: `vfs/src/mcp.rs` used
  `settings["directoryRead"]`, which panics when a server advertises the skills extension
  without that key; it now uses `.get("directoryRead")`. The fix, a fixture mode and a
  regression test are published on the fork `Enigmancrack/mcpfs` (main, 27278b4), which the CI
  FUSE job builds; no upstream PR is open.

## Observability

`rorch trace <id> [--limit N] [--cursor ID]` reads `events` and `tasks` from the store and prints
a page of the timeline; `--json` emits schema version 1 and a cursor for the next page.
`rorch status`, run JSON and trace JSON include output-token totals and endpoint-reported cost.
`rorch graph --run <id>` renders the task graph. These replace what LangGraph's checkpoint
viewer gave the prototype, and they need no extra process.

## Open work / next steps

1. **Upstream the mcpfs panic fix.** The local `vfs/src/mcp.rs` patch (missing `directoryRead`
   key) is required for servers advertising the skills extension; a fresh clone of openai/mcpfs
   still panics until it lands.
2. **Windows/MSRV CI.** Add a matrix job only after reviewing the SIGPIPE and process-group
   code paths; until then the support statement remains Linux-first.
3. **Publish 2.3.1.** Tag the subagent-visibility fix; the Release workflow builds the Linux
   archive and attaches it with its sha256.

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
| `mcpfs mount` exits or the catalog is empty | `~/.local/share/rorch/mcpfs/mount.log`, `rorch mcpfs status`, `src/mcpfs.rs` |
| `mcpfs-fusefs` panics during discovery | upstream mcpfs `vfs/src/mcp.rs` (see Known limitations) |
