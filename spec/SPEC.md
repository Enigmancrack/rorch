# rorch

A single-binary orchestrator for OpenCode agent sessions. It plans a goal, fans the
plan out to parallel workers (real child sessions, visible in the TUI), relays
questions between roles, synthesises the outputs and verifies the result. It is the
Rust replacement for the earlier Python/LangGraph prototype of the same tool.

## Inputs

- `rorch run "<goal>" [-a <criterion>]... [--thread-id ID] [--executor session|subagent|tools|llm] [--brain MODEL] [--via http|session] [--stream] [--json] [--no-brain]`
- `rorch audit <path> [--lang L] [--no-stream] [--json]`
- `rorch resume <thread-id>`, `rorch status [-n N]`, `rorch explain`, `rorch doctor [--deep]`,
  `rorch models [--probe-all]`, `rorch graph [--run ID]`, `rorch cancel <thread-id>`,
  `rorch logs <thread-id> [-n N]`, `rorch trace <thread-id> [--json] [--limit N] [--cursor ID]`,
  `rorch prune [--days N]`
- `rorch mcpfs mount [--only NAMES] [--mountpoint PATH] [--binary PATH] [--wait N] [--ensure]`,
  `rorch mcpfs status [--json] [--fix]`, `rorch mcpfs umount [--mountpoint PATH] [--all]`
- Configuration: `~/.config/rorch/config.toml` (`[llm]`, `[run]`, `[subagent]`,
  `[subagent.role_agents]`, `[api]`, `[brain]`), overridden by `RORCH_*` environment
  variables.
- The OpenCode server endpoint and password: `~/.local/state/opencode/service.json`
  (or `RORCH_API_URL` / `RORCH_API_PASSWORD`).
- The parent chat session: `OPENCODE_SESSION_ID` or `RORCH_PARENT_SESSION`.
- Brain endpoint: OpenAI-compatible `[llm] base_url` (default `http://127.0.0.1:3334/v1`).

## Outputs

- Human output on stdout: a configuration banner, `--stream` phase lines
  (`▶ plan`, `▶ wave`, `✅/❌ agent`, `▶ synthesis`, `▶ verify`), the synthesis and a
  per-agent summary. `--json` prints one object with `thread_id`, `verdict`, `rounds`,
  `synthesis`, `usage` and `tasks`, with `schema_version = 1`.
- `rorch trace --json` emits the run timeline with `schema_version = 1`, paginated events,
  `next_cursor`, task states and run-wide usage totals.
- State in `~/.local/share/rorch/runs.sqlite`: runs, tasks, results, events.
- Bus messages in `~/.local/share/rorch/bus.sqlite`.
- Child sessions are created under the parent session with the title template from
  `[subagent] title_template`; `rorch prune` removes old finished `[rorch]` sessions and
  bus messages according to the retention window.
- Exit code 0 when the command ran (even if verification failed; `verdict` says so),
  1 on an infrastructure error, 2 on bad CLI usage.

## Errors

- Missing engine or service file: a one-line error naming the file, exit 1.
- Dead or quota-limited model: preflight/fallback chain. 5xx, 408/429 and transport errors are
  retried for about 60 s across all models with exponential backoff and jitter; other 4xx
  (auth, bad request) fail fast. If planning still cannot reach a model, the run continues with
  a local one-task plan (role `coder`, goal plus acceptance criteria) and a `planning degraded`
  event. If verification cannot reach a model, the verdict is `unverified`, never `fail`; the
  run exits 1 only when no task completed, otherwise 0 with a `WARN` and the acceptance
  criteria printed for the operator. Never a silent empty result.
- A worker that exceeds `[run] task_timeout` (default 1800 s) is interrupted
  (`POST /api/session/{id}/interrupt`) and recorded as a failed result; the run
  continues with the remaining workers.
- Invalid planning output: validate task IDs, roles, task count, dependency references and
  cycles before dispatch; make one repair attempt with the validation reason, then continue with
  a single local `coder` task carrying the goal and acceptance criteria. Record the degradation.
- A dispatch wave with no ready tasks while tasks remain unfinished is an error, not a successful
  transition to synthesis.
- Resume retries unfinished runs marked `failed`. Persist child session IDs before sending work;
  if a running session cannot be inspected or interrupted, stop without dispatching a duplicate
  worker. Corrupt acceptance/dependency data in the ledger is an explicit load error.
- SIGINT/SIGTERM: every live child session is interrupted, the run is stored as
  `cancelled`, exit 0.
- An engine restart mid-run is detected from the service pid; the run ends
  `failed: engine_restarted` and `rorch resume` continues it.

## Out of scope

- A graphical UI. The terminal stream and the TUI's child-session panel are the UI.
- Editing code by itself. Workers do the work; orch only plans, dispatches and verifies.
- Running MCP servers. The engine owns them. `rorch mcpfs` only mounts what the OpenCode
  config already declares, through the external `mcpfs-fusefs` binary; rorch is not an MCP
  client and gains no protocol dependency.
- Automatic git commits or pushes from the orchestrator process.

## Open questions

- [x] Which language? Rust binary, no Python runtime.
- [x] Which brain? Direct OpenAI-compatible HTTP with preflight and a fallback chain;
      `via = "session"` stays as an opt-in.
- [x] How to deploy? A single self-contained binary; state and config live under `~/.config/rorch`
      and `~/.local/share/rorch`.
