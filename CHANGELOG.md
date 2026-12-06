# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `rorch run --no-brain`: skip planning and verification LLM calls entirely, run a local
  one-task plan and print the acceptance criteria for the operator. Intended for a brain
  endpoint outage.

### Fixed

- A brain outage no longer kills a run. Planning degrades to one local `coder` task (with the
  goal and acceptance criteria) and records `planning degraded`; verification that cannot
  reach a model returns the distinct verdict `unverified` instead of `fail`, so a green wave
  is not reported as failed. `unverified` exits 1 only when no task completed; otherwise 0
  with a `WARN` and the acceptance criteria to run.
- Retryable brain failures (5xx, 408, 429, timeouts, connect errors) are retried for about
  60 s across all models with exponential backoff and jitter; other 4xx fail fast. Every
  failed request logs model, status and elapsed time, and is stored as a `warn` event for
  `rorch logs`.

## [2.3.1] — 2026-12-05

### Fixed

- `--executor subagent` workers are visible agent sessions again. The CLI run is now created
  as a child of the current session (`opencode run --session <child>`) instead of a headless
  `--archived` run, so the TUI panel shows them like `session` workers. Without
  `OPENCODE_SESSION_ID` the worker becomes a visible top-level session instead of disappearing.

## [2.3.0] — 2026-12-05

### Added

- `rorch mcpfs mount|status|umount`: mount the enabled local stdio servers from
  `~/.config/opencode/opencode.json` as a read-only filesystem through `mcpfs-fusefs`. Mounts
  are tracked per mount point (state, logs and per-server wrappers under
  `~/.local/share/rorch/mcpfs`), so several can run at once. PID identity is checked against the
  process command line; `status` exits 1 on a stale mount and `--fix` restarts it; `mount
  --wait N` and `--ensure` control readiness; `umount --all` cleans up. Defaults come from the
  `[mcpfs]` config section. The rorch binary gains no MCP dependency.
- Offline `tests/mcpfs.rs` for the command surface and state handling, and the `mcpfs_help`
  spec case.
- `.github/workflows/ci.yml`: the fmt/clippy/test gate plus a FUSE job that builds the
  `Enigmancrack/mcpfs` fork and exercises mount, tool invocation and umount on ubuntu-latest.

### Changed

- `rorch mcpfs mount` and `umount` take an exclusive lock on the state directory, so concurrent
  invocations wait instead of racing state files and wrappers.

## [2.2.1] — 2026-12-04

### Fixed

- `rorch audit` no longer requires `--lang`: the flag defaults to empty, matching the handler
  branch and the documented form `rorch audit <path> [--lang L]`.
- `--executor` and `--via` are validated by clap before a run starts (`session|subagent|tools|llm`
  and `http|session`), so a typo fails with exit 2 instead of burning a run on a bogus worker
  kind. Values are lower-cased on assignment, so `--executor Session` no longer falls through
  to "unknown executor" at task time.

## [2.2.0] — 2026-12-04

### Added

- Paginated `trace` output with event-ID cursors and a versioned JSON schema.
- Output-token and endpoint-reported cost totals in run JSON, trace JSON and `status`.
- Retention of old bus messages through `rorch prune`.
- Integration coverage for child-session pruning and focused tests for trace pagination and bus retention.
- README guidance for JSON consumers, usage fields and the bus relay.

## [2.1.0] — 2026-12-04

### Added

- `rorch trace <thread-id>` renders a run as a timeline straight from the SQLite `events`
  table: relative timestamps, phase, level, task id and message, plus the task table and the
  run's wall-clock duration. `--json` emits the same data (phase, verdict, rounds, error,
  duration_ms, events, tasks) for tooling.
- `rorch graph --run <thread-id>` draws the Mermaid flow of that specific run, grouping tasks
  into round subgraphs and colouring nodes by status (done, running, pending, failed). Plain
  `rorch graph` still prints the static state machine.

Both replace the LangGraph checkpoint view the Python v1 offered, without reintroducing a
runtime dependency: the data already lived in the store.

## [2.0.2] — 2026-12-04

### Fixed

- `prune` compared `updated_at < cutoff` with the cutoff taken at call time, so a run written
  in the same millisecond as `prune --days 0` survived and the store test flaked on CI.
  The comparison is inclusive now (`<=`), which makes pruning deterministic.

## [2.0.1] — 2026-12-04

### Fixed

- The HTTP brain retries a retryable answer (5xx, 408, 429) twice with backoff (400 ms,
  800 ms, capped at 2 s) before failing over, so one transient proxy 502 no longer kills a
  run at the planning phase.

### Changed

- The public tree is self-contained: no legacy `ORCH_*` variables, no v1 config/data
  directory fallbacks, no hard-coded model preference list.
- Added `AGENTS.md` and `docs/handoff.md` so an AI agent can pick the repository up without
  a briefing.

## [2.0.0] — 2026-12-04

First public release of `rorch`, the Rust rewrite of the earlier Python/LangGraph prototype.

### Added

- Single self-contained binary (`rorch`) with no interpreter or venv; direct HTTP transport to the
  OpenCode server (`/api/session`, `/api/session/{id}/prompt`, `…/interrupt`, `…/export`).
- Real deadlines: `time.idle` polling with `[run] task_timeout` (default 1800 s) and an
  actual `interrupt`, replacing the 360 s `wait` cap of the prototype.
- Row-level SQLite state (`runs`, `tasks`, `results`, `events`) checkpointed per wave, so
  `rorch resume` never re-dispatches a worker that already finished.
- tokio `JoinSet` + `Semaphore` + `CancellationToken` instead of a thread pool.
- Agent message bus (`rorch bus ask|inbox|log`) over SQLite: question, answer, note, handoff.
- Worker sessions stay visible in the TUI (`keep_children = true`); `rorch prune` deletes
  finished `[rorch]` sessions older than `retention_days`.
- `rorch audit <path>` three-task audit, `graph`, `explain`, `models`, `doctor --deep`.
- Full English CLI and documentation, 25 tests, CI gate (fmt, clippy `-D warnings`, test).

### Changed

- Binary, crate and configuration are named `rorch`; paths default to `~/.config/rorch` and
  `~/.local/share/rorch`.
- Environment variables use `RORCH_*`.

### Compatibility

- Fresh installs only: config `~/.config/rorch/config.toml`, state
  `~/.local/share/rorch/*.sqlite`, environment `RORCH_*`.
