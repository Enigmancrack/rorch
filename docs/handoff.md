# Handoff — rorch

State of the project for whoever (agent or human) continues next. Companion to
[`AGENTS.md`](../AGENTS.md) (how to work here) and [`README.md`](../README.md) (what it is).

## Current state

- **Version:** 2.4.0 (tag `v2.4.0`), Linux archives for x86_64-gnu, x86_64-musl and
  aarch64-gnu, each with a sha256.
- **Language:** Rust only, no runtime inside the crate besides a running OpenCode server and
  an OpenAI-compatible brain endpoint.
- **Code gate:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
  `cargo test --all-targets` pass locally on stable (89 tests). The local `rust-anything`
  spec command was unavailable and the Rust 1.89 toolchain was not installed, so those two
  checks remain unverified here. CI runs the code gate, the MSRV job and a FUSE job that builds
  the `Enigmancrack/mcpfs` fork, mounts the fixture server, invokes a tool and unmounts.
- **Spec gate:** `rust-anything spec check .` with six approved CLI cases (the `version` and
  `mcpfs_help` snapshots were approved on 2026-12-05).
- **Coverage of behaviour:** API client (retry, poll, interrupt, export, bounded bodies), full
  pipeline (pass, replan once, planning repair and local fallback, DAG cycle rejection, stalled
  resume failure, retry of failed runs, safe live-session recovery, worker panic, cancellation,
  brain outage/unverified verdict, `--no-brain`, bus questions), brain fallback chain, SQLite
  store (including corrupt acceptance/dependency data), bus round-trip, migration from an old
  ledger and refusal of a newer one, tool jail and shell sandbox attacks, config precedence and
  clamping, CLI surface and exit codes, the `mcpfs` mount lifecycle (state, wrappers, clean errors).

## How to verify a checkout in two minutes

```bash
cargo test                        # offline
cargo build --release
./target/release/rorch --version  # rorch 2.4.0
./target/release/rorch graph      # no server needed
./target/release/rorch explain    # needs a config, no server needed
```

With a live OpenCode server: `rorch doctor --deep`, then one small
`rorch run "<small goal>" --executor llm --stream`.

## Known limitations

- Linux-first: SIGPIPE handling, SIGTERM handling and process-group kill are `cfg(unix)`;
  Windows is untested.
- Single machine, single user. The store is SQLite WAL; do not put it on a network share.
- The in-process `tools` executor is read-only by design: the shell is an allowlist plus a path
  jail, a guardrail against an accidental write, not an isolation boundary. A hostile model
  shares your UID — run rorch in a sandbox for untrusted input (see `SECURITY.md`). Coding
  happens through `session`/`subagent` workers.
- `subagent` workers need a parent session to appear in the TUI panel; the CLI run gets
  `--session <child>` and is never archived. Without `OPENCODE_SESSION_ID` it is a visible
  top-level session, not a child.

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
2. **Windows support.** MSRV (1.89) is covered by a CI job; Windows still needs the SIGPIPE
   and process-group code paths reviewed, so the support statement remains Linux-first.
3. **`doctor --fix`.** Repairs now only report; an opt-in repair path (rewrite a clamped config,
   restart a stale mcpfs mount) is the obvious next step.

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
| run refuses to start with `--strict` | `rorch explain` (repairs list), `src/config.rs` (`clamp_report`) |
| a worker died without a result | `src/engine.rs` (`run_batch` panic branch), `rorch logs` |
| deadline panics / absurd timeout | `src/deadline.rs`, the `*_timeout` key in `rorch explain` |
| `mcpfs mount` exits or the catalog is empty | `~/.local/share/rorch/mcpfs/mount.log`, `rorch mcpfs status`, `src/mcpfs.rs` |
| `mcpfs-fusefs` panics during discovery | upstream mcpfs `vfs/src/mcp.rs` (see Known limitations) |
