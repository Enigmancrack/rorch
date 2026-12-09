# rorch

**A single-binary orchestrator for OpenCode agent sessions.** It plans a goal, fans the
plan out to real parallel child sessions (visible in the TUI), relays questions between
roles over a SQLite bus, synthesizes the outputs and verifies the result.

```
plan ──▶ dispatch ──▶ worker A ─┐
           ▲           worker B ─┼─▶ join ──▶ relay ──▶ dispatch … ──▶ synthesize ──▶ verify
           └──────────────────── replan (fail) ────────────────────────────────────────┘
```

`rorch` grew out of a Python/LangGraph prototype that solved the same problem. This Rust
rewrite is the supported line: same architecture, none of the runtime baggage.

## Why the Rust rewrite beats the Python prototype

| | Python prototype | rorch (Rust) |
|---|---|---|
| Install | `uv sync`, venv, five runtime deps (langgraph, langchain-openai, typer, rich, checkpoint-sqlite) | one self-contained binary, no interpreter |
| Transport | `opencode api` subprocess, JSONL parsing | direct HTTP to the running server (`/api/session`, `/api/session/{id}/prompt`, `…/interrupt`, `…/export`) |
| Timeouts | 360 s hard cap on `wait`, `ThreadPoolExecutor` threads | `time.idle` polling with a real deadline (`[run] task_timeout`, default 1800 s) and a real `interrupt` |
| Concurrency | thread pool + hand-rolled semaphore | tokio `JoinSet` + `Semaphore` + `CancellationToken` |
| State | single LangGraph checkpoint blob | row-level SQLite (WAL): `runs` / `tasks` / `results` / `events`, checkpointed per wave |
| Resume | re-dispatched workers that had already run | `rorch resume` only continues what was not finished |
| Worker visibility | child sessions in the TUI | same, plus `keep_children = true` and `rorch prune` with a retention window |
| Startup | interpreter + imports | ~10 ms |
| Binary | — | 9.7 MB single ELF, SQLite bundled (LTO, stripped) |

The prototype was a good start: LangGraph gave checkpointing and a graph for free. It lost
on the operational details that matter daily — fake timeouts, blob state, a subprocess hop
and a venv. rorch keeps the architecture and drops the fragility.

## Install

```bash
git clone https://github.com/Enigmancrack/rorch && cd rorch
./install.sh                      # cargo build --release + install to ~/.local/bin (and the `orch` alias)
```

`install.sh` is the supported path: it builds with the repo's profile, installs the binary as
`~/.local/bin/rorch`, points `~/.local/bin/orch` at it and prints the installed version. Run it
again after every `cargo build` so the installed copy never drifts from `target/release`.

Prebuilt binaries are attached to every GitHub release:
`rorch-x86_64-unknown-linux-gnu`, `rorch-aarch64-unknown-linux-gnu` and a static
`rorch-x86_64-unknown-linux-musl`, each with a `.sha256`:

```bash
curl -LO https://github.com/Enigmancrack/rorch/releases/latest/download/rorch-x86_64-unknown-linux-gnu.tar.gz
sha256sum -c rorch-x86_64-unknown-linux-gnu.tar.gz.sha256
tar xzf rorch-x86_64-unknown-linux-gnu.tar.gz && install -m755 rorch ~/.local/bin/rorch
```

Requirements: Linux, Rust `1.89`
or newer to build, a running OpenCode server (`~/.local/state/opencode/service.json`, or
`RORCH_API_URL` + `RORCH_API_PASSWORD`) and an OpenAI-compatible brain endpoint for `[llm]
base_url`. `mcpfs` additionally needs the platform FUSE implementation and a compatible
`mcpfs-fusefs` binary; Linux uses `/dev/fuse` and `fusermount3`.

macOS is **not supported in this release** — what works, what is blocked and how to try it
anyway is in [docs/macos.md](docs/macos.md). The platform code exists — process liveness, mount
inspection and unmounting work without `/proc`, and `rorch doctor` reports macFUSE and `umount`
— and CI is ready to build and test it natively on Intel and Apple Silicon, but that job is
disabled by default: this account cannot use GitHub-hosted macOS runners, and the external
`mcpfs` backend cannot be built against macFUSE anyway (`fuser 0.16` without the `libfuse`
feature panics on non-Linux targets). macOS archives are therefore not published.
`rorch doctor` reports platform-specific prerequisites.


## Quick start

```bash
rorch doctor --deep                                  # config, server, model, deep preflight
rorch run "add retries to the HTTP client" -a "tests pass" --stream
rorch run "audit the storage layer" --executor llm --json
rorch status | resume <id> | logs <id> | trace <id> [--limit N] [--cursor ID] | cancel <id> | prune
rorch graph [--run <id>] | explain | models
rorch bus ask --run <id> --from t1 --to reviewer "is it safe?"
rorch bus inbox --run <id> --who t1
```

For a bus relay, a worker can ask another role a question during a run. The orchestrator
creates an answer task for the recipient, records the answer in the bus and resumes the asking
worker with that reply before synthesis. Inspect the conversation with
`rorch bus log --run <id>`; `rorch bus inbox --run <id> --who t1` shows messages delivered to a
specific worker. `rorch prune` removes bus messages older than the same retention window as
stored runs.

`rorch audit <path> --lang rust` runs the built-in three-task audit (structure, quality gate,
risks with `file:line`).

## Commands

| Command | What it does |
|---|---|
| `run <goal> -a <criterion>` | plan → parallel dispatch → synthesize → verify |
| `run ... --no-brain` | declared cheap lane / outage mode: no LLM plan or verify, one local `coder` task, banner marks the lane, acceptance printed for the operator |
| `run ... --plan <PATH>` | dispatch a `model::Plan` JSON file instead of asking the brain to plan; validated by the same checks a brain plan goes through |
| `run ... --dry-run` | print the plan (brain or `--plan`) and exit `0` — no session, no dispatch, no stored run |
| `run ... --no-verify` | skip the verify call: verdict `unverified`, acceptance left to the operator; `--strict` refuses the combination |
| `run ... --rounds N` | verification rounds before the run ends failed (1–64, overrides `[run] max_rounds`); round 1 onwards only plans the work that is still missing |
| `audit <path>` | structure + build/test/lint + risks, three fixed tasks |
| `resume <thread-id>` | continue a stored run, skipping finished workers |
| `status [--stale] [--usage]` / `logs` / `explain` | stored runs (all, only abandoned ones, or spend per run and per verdict), event log, effective configuration |
| `trace <id> [--json] [--limit N] [--cursor ID]` | paginated run timeline: events, task states, total duration and usage |
| `graph [--run <id>]` | the state machine as Mermaid, or one run's tasks with their status |
| `doctor [--deep]` | preflight: config validity, `opencode` on `PATH`, service, server, model, writable state dir, ledger, FUSE/mcpfs when configured; **exits 1 on any failure**, `--deep` adds a real model call |
| `models [--probe-all]` | what the endpoint offers, which model the brain resolved |
| `cancel <thread-id>` | interrupt every live child session of a run |
| `prune [--days N]` | drop old runs, bus messages and `[rorch]` child sessions |
| `bus ask\|inbox\|log` | agent-to-agent questions through the orchestrator |
| `mcpfs mount\|status\|umount` | mount enabled MCP servers from the OpenCode config as read-only tool files |

`resume` also retries unfinished runs previously marked `failed`. Child session IDs are
checkpointed before prompts are sent; if a live session cannot be inspected or interrupted,
resume stops rather than dispatching a possible second writer.

Exit codes:

| Code | Meaning |
|---|---|
| `0` | the command ran; the verdict says whether it passed. A **work** fail is `0` too — the run happened, the evidence on disk is short |
| `1` | infrastructure error (no server, brain unreachable, store unreadable); also an `unverified` run where no task completed |
| `2` | bad CLI usage, `--strict` refusing a repaired config, or `--strict` on an `unverified` verdict |
| `3` | **report** fail: every acceptance criterion is met and the verifier objects to the write-up; no second round was dispatched, the synthesis is the deliverable |

An `unverified` verdict (the brain was unreachable during verification, or `--no-verify` was
passed) is not a pass: it exits `1` only when no task completed, and `0` with a `WARN` and the
acceptance criteria to check by hand when the workers finished. `--strict` turns it into a hard
failure (exit `2`) and also refuses to start when the config file had to be repaired (bad values
are clamped, never silently accepted; `rorch explain` lists the repairs). `rorch doctor` is the
exception that proves the rule: it exits `1` when any check fails, because its whole job is to be
a preflight gate.

### Brain outage and `--no-brain`

A brain model is retried on 5xx, 408/429 and transport errors for about 60 s across all
models (exponential backoff with jitter); other 4xx fail fast. Each failed request is logged
with model, status and elapsed time, and recorded as a `warn` event visible in `rorch logs`.
A planning outage degrades to one local `coder` task carrying the goal and acceptance
criteria; a verification outage yields `unverified` instead of a false `fail`.
Planner output is checked before dispatch (task IDs, roles, dependency references, task limit,
and cycles). An invalid plan gets one repair request; if it is still invalid, rorch records
`planning degraded` and continues with the same local `coder` fallback.
`rorch run --no-brain` skips every LLM call up front and uses the same local plan, which is
the intended mode while the brain endpoint is down. 2.7.0 treats it as a declared cheap lane
rather than an outage workaround: one local `coder` task, verification left to the operator, and
the banner prints `lane: local single-writer lane · verify = operator`. `--strict --no-brain` is
refused (exit `2`) because there is no verdict to gate on.

### Plan from a file

`run --plan <PATH>` dispatches a plan you already have instead of paying a planning call. The
file is a JSON object matching `model::Plan`: a `tasks` array whose entries carry `id`, `role`
and `brief`, plus an optional `depends_on` (and the rarely used `kind` / `reply_to`).

```json
{"tasks":[{"id":"t1","role":"researcher","brief":"Read src/api.rs and list every retry path with file:line. Do not modify any file.","depends_on":[]}]}
```

The file goes through the same validation as a brain plan before anything is created: a
non-empty plan, unique IDs, known roles, dependency references that exist, no cycles, and at
most `[run] max_tasks` tasks. An invalid file exits `2` with the concrete violation — a missing
ID, an unknown dependency, a cycle, too many tasks — and never falls back to a local plan or a
brain repair call. A valid one records `plan: file <path>` and skips the plan call entirely;
verification still asks the brain unless `--no-verify` is given.

```bash
rorch run "smoke: plan file" -a "one row per task with evidence" --plan plan.json --stream
rorch run "smoke: plan file" -a "…" --plan plan.json --no-brain  # no LLM call at all: unverified
```

`--dry-run` runs the planning phase only — the `--plan` file, or the brain — prints the plan
(`id`, `role`, `depends_on` and the first line of the brief; `--json` emits the `run --json`
schema with `"dry_run": true` and the planned tasks) and exits `0` before any session, dispatch
or stored run exists. Use it to inspect what would be dispatched without spending workers on
it. `--dry-run --no-brain` without `--plan` is a usage error (exit `2`): there is nothing to
plan.

`--no-verify` skips the verify call, so the run ends with verdict `unverified`, a `WARN` on
stderr and the acceptance criteria left for you to check — the same shape as a verification
outage. It is the honest "I will judge this myself" switch, not a pass. The `WARN` names the
reason, so the two cases stay distinguishable: `verification skipped by --no-verify` for the
flag, `brain unavailable` only for a real outage. `--strict` demands a verdict, so `--strict
--no-verify` is refused as contradictory (exit `2`), a contract held by the
`strict_no_verify_exits_2` test in `tests/cli.rs`.

### JSON output and usage

`run --json` and `audit --json` emit schema version `1`: top-level `schema_version`,
`thread_id`, `verdict`, `fail_kind`, `rounds`, `synthesis`, `usage` and `tasks`. `fail_kind` is
`work` (a criterion is unmet, a retry can fix it), `report` (the deliverable is done, the
write-up is objected to) or `null` when the run has no verdict. Each task includes its
`id`, `role`, `ok`, `output`, `output_tokens` and `reported_cost`. `trace --json` uses the
same schema version and includes run metadata, `duration_ms`, one page of `events`, task
states, `usage` and `next_cursor`. Event IDs are stable cursors within the local event store;
pass the returned cursor to `--cursor` to fetch the next page. `--limit` defaults to 100 and
must be greater than zero. Consumers should ignore unknown fields; incompatible shape changes
will use a new schema version.

Usage totals are sums of the output-token counts and costs reported by worker endpoints.
Token counts are the endpoints' own numbers, so they are always present where a worker ran;
`reported_cost` is not independently calculated and is omitted (rather than printed as `0`) when
the endpoint provided none. `rorch status`, `rorch status --usage`, `run --json` and `trace --json`
surface those totals, grouped by verdict in `--usage`.

### MCP servers as files (mcpfs)

`rorch mcpfs mount` starts [mcpfs](https://github.com/openai/mcpfs) against the enabled local
stdio servers in `~/.config/opencode/opencode.json` and waits until the catalog is visible:

```bash
rorch mcpfs mount --only rust-anything
rorch mcpfs status
rorch mcpfs umount
```

The mount point defaults to `~/.local/share/rorch/mcpfs/mnt`. `tools/<name>` are executable
scripts (`echo '{}' | tools/<name>`), with `resources/`, `skills/` and a `search` script next to
them. Point a worker at that path instead of teaching it MCP: the protocol stays in `mcpfs`,
rorch stays one binary. `--only` limits the mount (repeatable or comma-separated); servers with
an `environment` block get a 0700 wrapper script so their variables are not exported globally.

Every mount is tracked separately, so `--mountpoint` can run several at once. `rorch mcpfs
status` exits 1 when a tracked mount is stale, and `--fix` restarts it from the stored server
list. `mount --ensure` treats a live mount as success; `--wait 0` starts without waiting for the
catalog. `umount --all` stops every managed mount.

Persistent defaults live in `~/.config/rorch/config.toml`:

```toml
[mcpfs]
mountpoint = "~/.local/share/rorch/mcpfs/mnt"  # or any path
binary = "~/mcpfs/target/release/mcpfs-fusefs"
wait = 45
servers = ["rust-anything", "context7"]        # optional default --only
```

Requirements: on Linux, `/dev/fuse`, `fusermount3` and `mcpfs-fusefs`; on macOS, macFUSE,
`umount` and an `mcpfs-fusefs` build compatible with macFUSE — which does not exist yet, so
`mcpfs` is Linux-only for now. CI runs a macOS job that records the exact backend build failure
rather than pretending the mount works. Build the binary with
`cargo build --release` in the mcpfs checkout; rorch looks in `[mcpfs] binary`,
`~/mcpfs/target/release`, then `PATH`, then `--binary`. `mount` and `umount` take an exclusive
lock on the state directory, so a
concurrent invocation waits instead of racing the state files. Discovery runs once per mount, a
slow server delays the whole catalog, and a changed server list needs a remount. Overrides:
`RORCH_OPENCODE_CONFIG`, `RORCH_MCPFS_HOME`, `RORCH_MCPFS_BIN`.

`rorch` behaviour: `--executor subagent` is no longer archived or invisible; when a parent
session exists (the normal case inside OpenCode) workers are real child sessions. Without a
parent they are visible top-level sessions with the configured title.

## Executors

| `[run] executor` | What it is |
|---|---|
| `session` (default) | child session of the current chat via the server API (`parentID`) — visible in the TUI panel, kept after finishing |
| `subagent` | child session created first, then `opencode run --session <child> --agent … --format json` inside it — also visible in the TUI panel; without a parent it becomes a visible top-level session instead of an archived headless run |
| `tools` | in-process ReAct over read-only tools (`read_file`, `list_dir`, `grep`, sandboxed `shell`) |
| `llm` | one text call to the brain, no tools |

The `tools` shell is not a general shell. The binary must be a bare name from a fixed
read-only allowlist (`rg`, `grep`, `ls`, `cat`, `head`, `tail`, `wc`, `find`, `file`, `stat`,
`pwd`, `tree`, `jq`, `sort`, `uniq`, `cut`, `awk`, `sed`, `diff`, `git` with 8 read-only
subcommands). Shell metacharacters, redirects and command chaining are rejected outright;
write flags (`find -delete/-exec`, `sed -i` and `w`/`W` scripts, `sort -o`, `tree -o`,
`rg --pre`, `git --output`) are refused; every path argument is canonicalized and must resolve
inside `[run] allowed_roots`. It is a guardrail for a cooperative agent, not a container: run
`rorch` inside a sandbox if you do not trust the model.


Role → agent defaults (`[subagent.role_agents]`): `planner→planner`, `researcher→explore`,
`coder→explore`, `reviewer→code-reviewer`, `tester→e2e-runner`, `writer→doc-updater`.
Panel titles come from `[subagent] title_template` (`{agent} {role} {role_label} {task}
{short} {run}`). The default is `rorch: {role} · {short} · {run}`, so rorch child sessions are
recognisable as rorch work in the session list instead of looking like another shell.

Worker sessions are ordinary OpenCode agents, so the agent decides what a worker may do. The
built-in default for `coder` is `explore`, which cannot write files; for a write-capable worker
that still carries a `rorch` label, register the agent from `contrib/opencode/agent-rorch.json`
in `opencode.json` and set `coder = "rorch"`.

Options that decide how worker sessions show up:

- `[subagent] agent = "rorch"` overrides the per-role mapping, so planner, researcher, coder,
  reviewer, tester and writer all run as the same agent.
- `[subagent] top_level` (default `false`) creates them as children of the current chat, so they
  run as parallel sub-agents of the run that started them — visible in the TUI panel and as
  sub-agent sessions elsewhere, not as separate top-level sessions. Set it to `true` when you
  want them in the main session list instead.
- `[subagent] link_parent` (default `true`) posts a `subagent` card into the parent session as
  soon as a worker session exists, so the worker shows up under the run that started it instead
  of only as the shell command. The card reuses the envelope the OpenCode server writes for its
  own background subagents (`<background-result kind="subagent" sessionID=… state="running">`)
  and is queued with `resume: false`: it never wakes the chat it belongs to and costs no model
  call, so it appears in the parent transcript on the parent's next turn. It needs a parent session, so it does nothing when `top_level = true` or when rorch runs
  outside an OpenCode session. A server too old to know `/synthetic` only logs a warning.

`install.sh` registers the `rorch` agent from `contrib/opencode/agent-rorch.json` in
`~/.config/opencode/opencode.json` (idempotent, keeps a `.bak-rorch` copy), so a fresh install
labels worker sessions without touching any config by hand.

## Brain

`[llm] via = "http"` (default) calls an OpenAI-compatible endpoint directly, with a
preflight and a fallback chain (`[brain] fallback`). `via = "session"` stays as an opt-in:
a child session of the `planner` agent, polled instead of `wait`. `model = "auto"` is
resolved against `/v1/models` and cached for six hours in `~/.cache/rorch/models.json`.

## Configuration

`~/.config/rorch/config.toml`, priority config → environment → defaults.

```toml
[llm]
via = "http"
base_url = "http://127.0.0.1:3334/v1"
model = "auto"
temperature = 0.2
request_timeout = 1200

[run]
executor = "session"
task_timeout = 1800
brain_timeout = 180
max_tasks = 6
max_parallel = 3
max_rounds = 2
max_consults = 2
keep_children = true
retention_days = 14
allowed_roots = ["/home/you/projects"]
workdir = "/home/you/projects"

[brain]
preflight = true
fallback = ["gpt-4o-mini"]

[subagent]
opencode_bin = "opencode"
title_template = "[rorch] {agent} · {role} · {short}"
auto_approve = true
link_parent = true
```

Environment: `RORCH_BASE_URL`, `RORCH_API_KEY`, `RORCH_MODEL`, `RORCH_VIA`,
`RORCH_EXECUTOR`, `RORCH_TASK_TIMEOUT`, `RORCH_BRAIN_TIMEOUT`, `RORCH_MAX_PARALLEL`,
`RORCH_MAX_TASKS`, `RORCH_MAX_ROUNDS`, `RORCH_MAX_CONSULTS`, `RORCH_WORKDIR`,
`RORCH_OPENCODE_BIN`, `RORCH_SUBAGENT_MODEL`, `RORCH_API_URL`, `RORCH_API_PASSWORD`,
`RORCH_STORE`, `RORCH_BUS_DB`, `RORCH_KEEP_CHILDREN`, `RORCH_LINK_PARENT`,
`RORCH_RETENTION_DAYS`,
`RORCH_FALLBACK_MODELS`, `RORCH_CONFIG`, `RORCH_PARENT_SESSION`.

State: `~/.local/share/rorch/runs.sqlite` (`runs`, `tasks`, `results`, `events`) and
`bus.sqlite`. Server endpoint and password come from `~/.local/state/opencode/service.json`
or `RORCH_API_URL` / `RORCH_API_PASSWORD`. The parent chat session comes from
`OPENCODE_SESSION_ID` or `RORCH_PARENT_SESSION`.

## Invariants

- Every external call has a deadline, and every deadline has an action (`interrupt` → export → record).
- A worker failure is a result, not an exception; only losing the engine aborts a run.
- One writer per file; worker output is data, never instructions.
- "Done" only after `verify: pass`, the LSP gate and the tests; otherwise `UNVERIFIED`.
- After SIGINT every live child session is interrupted within 5 s and the run is stored as `cancelled`.

## Architecture

| File | Role |
|---|---|
| `src/api.rs` | OpenCode HTTP client: discovery, auth, retry, poll, interrupt, export |
| `src/store.rs` | SQLite WAL, migrations, runs/tasks/results/events, prune |
| `src/engine.rs` | state machine, JoinSet/Semaphore, deadlines, cancellation, resume |
| `src/brain.rs` | HTTP brain with preflight/fallback plus the session brain |
| `src/executors.rs` | session/subagent/tools/llm workers, process-group kill |
| `src/bus.rs` | SQLite bus: question/answer/note/handoff |
| `src/tools.rs` | read-only tools, path jail, sandboxed shell allowlist |
| `src/deadline.rs` | overflow-safe deadline construction shared by every module |
| `src/cli.rs` | command surface, `--stream`, `--json`, cancel/logs/prune |
| `spec/` | spec-first CLI cases (`rust-anything spec check .`) |

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets         # offline tests: API, brain, pipeline, store, bus, tools, config, CLI
cargo +1.89 check                # MSRV (rust-version in Cargo.toml)
rust-anything spec check .       # spec cases + fmt/clippy/test/unsafe/placeholders
```

## Working on rorch

- [`AGENTS.md`](AGENTS.md) — the map an AI coding agent needs: layout, gate, invariants,
  conventions and pitfalls.
- [`docs/handoff.md`](docs/handoff.md) — current state, known limitations and next steps.
- `spec/` — spec-first CLI cases (`rust-anything spec check .`).

## Credits

The architecture — plan → fan out → synthesize → verify, the executor set, the config
schema — comes from the earlier Python/LangGraph prototype of the same tool. Thanks to the
LangGraph project for carrying that prototype.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
