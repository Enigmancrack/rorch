# rorch

**One goal in, several AI agents working in parallel, one verified result out.**

`rorch` is a single Rust binary that drives [OpenCode](https://opencode.ai) sessions. Give it a
goal and an acceptance criterion: it plans the work, runs the plan as real parallel child sessions
(visible in the TUI), lets workers ask each other questions, joins the output and has the result
checked against your criterion.

```
plan ──▶ dispatch ──▶ worker A ─┐
           ▲           worker B ─┼─▶ join ──▶ relay ──▶ dispatch … ──▶ synthesize ──▶ verify
           └──────────────────── replan (fail) ────────────────────────────────────────┘
```

Why people use it: one context is not enough for three files or three repositories · a run survives
a chat restart (`rorch resume`) · "done" is a verdict, not a feeling.

**Contents:** [Quick start](#quick-start) · [Results and exit codes](#results-and-exit-codes) ·
[Troubleshooting](#troubleshooting) · [When to use it](#when-to-use-it-and-when-not-to) ·
[Commands](#commands) · [How a run works](#how-a-run-works) · [Configuration](#configuration) ·
[Reference](#reference) · [Development](#development)

---

## Quick start

**You need:** Linux and a running [OpenCode](https://opencode.ai) server. That is all if you start
rorch from inside an OpenCode chat; from a plain terminal you also need an OpenAI-compatible `/v1`
endpoint for planning and verification. macOS is **not supported in this release**
([docs/macos.md](docs/macos.md)).

### 1. Install

```bash
mkdir -p ~/.local/bin
curl -fsSL https://github.com/Enigmancrack/rorch/releases/latest/download/rorch-x86_64-unknown-linux-musl.tar.gz | tar xz -C ~/.local/bin rorch
rorch --version
```

A static binary, no toolchain needed. On ARM use `rorch-aarch64-unknown-linux-gnu.tar.gz`.

<details>
<summary>Verify the checksum first, or build from source</summary>

```bash
curl -fLO https://github.com/Enigmancrack/rorch/releases/latest/download/rorch-x86_64-unknown-linux-musl.tar.gz
curl -fLO https://github.com/Enigmancrack/rorch/releases/latest/download/rorch-x86_64-unknown-linux-musl.tar.gz.sha256
sha256sum -c rorch-x86_64-unknown-linux-musl.tar.gz.sha256
tar xzf rorch-x86_64-unknown-linux-musl.tar.gz && install -Dm755 rorch ~/.local/bin/rorch
```

From source (Rust `1.89`+):

```bash
git clone https://github.com/Enigmancrack/rorch && cd rorch
./install.sh
```

`install.sh` also adds the `orch` alias and registers the `rorch` agent in
`~/.config/opencode/opencode.json` (idempotent, keeps `.bak-rorch`). Re-run it after every
`cargo build` so the installed copy never drifts from `target/release`.

</details>

### 2. Point it at a model

Put one of these in `~/.config/rorch/config.toml`.

**Inside an OpenCode chat** — reuse the chat's own model, no endpoint or key:

```toml
[llm]
via = "session"
model = ""
```

**From a plain terminal** — any OpenAI-compatible endpoint:

```toml
[llm]
base_url = "http://127.0.0.1:3334/v1"
model = "auto"            # resolved against /v1/models, cached 6 h in ~/.cache/rorch/models.json
```

`RORCH_BASE_URL`, `RORCH_API_KEY` and `RORCH_MODEL` override the second form; `rorch models` shows
what `auto` resolved to.

### 3. Check the plumbing

```bash
rorch doctor          # config, opencode on PATH, service, server, model, state dir, ledger
rorch doctor --deep   # the same plus one real model call
```

`doctor` is a gate: it exits `1` when any check fails and names the failing one. Start here whenever
something behaves unexpectedly.

### 4. First run

```bash
rorch run "add retries to the HTTP client" -a "tests pass" --stream
```

That is the whole interface: **a goal** plus **`-a`, your acceptance criterion**. `--stream` prints
the run live; without it you get a summary; `--json` gives machine-readable output.

What you will see: a banner (lane, executor, model, wave size) → one line per planned and
dispatched task → worker sessions appearing in the TUI as real child sessions → a synthesis → a
verdict. Afterwards:

```bash
rorch status          # stored runs and their verdicts
rorch trace <id>      # timeline: events, task states, duration, usage
rorch logs <id>       # raw event log
```

## Results and exit codes

| Verdict | Meaning | Next step |
|---|---|---|
| `pass` | every acceptance criterion met and verified | done |
| `fail` | a criterion is unmet; the next round replans only what is missing | read `rorch trace <id>`, fix, `rorch resume <id>` |
| `unverified` | workers finished, nobody could confirm (brain down or `--no-verify`) | check the printed criteria by hand |
| `report` fail | the work is done, the verifier objects to the write-up | the synthesis is still the deliverable |

| Exit | Meaning |
|---|---|
| `0` | the command ran; the verdict says whether it passed. A **work** fail is `0` too — the run happened, the evidence on disk is short |
| `1` | infrastructure error (no server, brain unreachable, store unreadable); also an `unverified` run where no task completed |
| `2` | bad CLI usage, `--strict` refusing a repaired config, or `--strict` on an `unverified` verdict |
| `3` | **report** fail: criteria met, write-up objected to. No second round was dispatched; the synthesis is the deliverable |

`doctor` is the exception: it exits `1` when any check fails, because its whole job is a preflight
gate.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `no server` / connection refused | OpenCode is not running, or the wrong port | start OpenCode, or set `RORCH_API_URL` + `RORCH_API_PASSWORD` |
| "wrong model" after changing the endpoint | six-hour model cache | delete `~/.cache/rorch/models.json` |
| `--strict` refuses to start | config values were clamped | `rorch explain` lists the repairs; fix them or drop `--strict` |
| worker sessions invisible | `[subagent] top_level = true`, or rorch runs outside an OpenCode session | keep `link_parent = true` and run inside a session |
| brain unreachable | endpoint down or rate-limited | `--no-brain`: one local worker, verdict left to you |
| `tests/cli.rs` fails after moving the repo | `CARGO_BIN_EXE_rorch` is baked into the test binary | `touch tests/cli.rs` and rerun |

## When to use it (and when not to)

An orchestrated run is expensive — measured on this repo, **15–40× a chat turn** (median 32 k output
tokens). Route work here when at least one holds:

- three or more files, or more than one repository;
- unknown scope, multi-source research, or a review of foreign code;
- parallel breadth: several independent angles plus a reviewer that is not the author;
- work longer than ~10 minutes, or work that must survive a session restart.

For one file, one command, a config tweak or a single read/grep/edit, stay in the chat — a narrow fix
plus a linter costs less than the planning call alone.

```bash
rorch run "<goal>" -a "<measurable acceptance criterion>" --stream
rorch audit <path> [--lang rust]     # review an existing tree: structure, gate, risks
```

A good goal carries the outcome, absolute paths, what must **not** change, and how you will recognise
that it is done. A vague goal produces a vague plan.

## Commands

Everyday:

| Command | What it does |
|---|---|
| `run <goal> -a <criterion>` | plan → parallel dispatch → synthesize → verify |
| `resume <thread-id>` | continue a stored run, skipping finished workers |
| `status [--stale] [--usage]` | stored runs, abandoned ones, or spend per run and per verdict |
| `trace <id> [--json] [--limit N] [--cursor ID]` | paginated timeline: events, task states, duration, usage |
| `logs <id>` / `cancel <thread-id>` | event log / interrupt every live child session |
| `doctor [--deep]` / `explain` / `models` | preflight / effective config and repairs / endpoint models |

Advanced:

| Command | What it does |
|---|---|
| `audit <path>` | structure + build/test/lint + risks, three fixed tasks |
| `graph [--run <id>]` | the state machine as Mermaid, or one run's tasks with their status |
| `prune [--days N]` | drop old runs, bus messages and `[rorch]` child sessions |
| `bus ask\|inbox\|log` | agent-to-agent questions through the orchestrator |
| `mcpfs mount\|status\|umount` | mount enabled MCP servers as read-only tool files |

`resume` also retries unfinished runs previously marked `failed`. Child session IDs are checkpointed
before prompts are sent; if a live session cannot be inspected or interrupted, resume stops rather
than dispatching a possible second writer.

## How a run works

1. **Plan** — a model turns the goal into `tasks[]`: each task has an `id`, a `role` and a brief,
   plus optional `depends_on`. The plan is validated before anything is dispatched (non-empty,
   unique IDs, known roles, existing dependencies, no cycles, at most `[run] max_tasks`).
2. **Dispatch** — up to `[run] max_parallel` workers start as real child sessions of the current chat
   (`parentID`), so they show in the TUI panel.
3. **Join, relay, replan** — a failed criterion does not restart everything: the next round plans
   only what is still missing, up to `[run] max_rounds`. A worker can ask another role a question
   mid-run; the orchestrator creates an answer task, records the reply on the bus and resumes the
   asking worker (`bus ask`, `bus inbox --who <id>`, `bus log`).
4. **Synthesize and verify** — outputs are joined into one deliverable and checked against your
   acceptance criteria.

## Configuration

`~/.config/rorch/config.toml`, priority config → environment → defaults.

```toml
[llm]
base_url = "http://127.0.0.1:3334/v1"
model = "auto"
temperature = 0.2
request_timeout = 1200

[run]
executor = "session"
task_timeout = 1800
max_tasks = 6
max_parallel = 3
max_rounds = 2
keep_children = true
retention_days = 14
allowed_roots = ["/home/you/projects"]
workdir = "/home/you/projects"

[brain]
preflight = true
fallback = ["gpt-4o-mini"]

[subagent]
title_template = "[rorch] {agent} · {role} · {short}"
link_parent = true
```

`[run] executor` decides how workers run:

| Value | What it is |
|---|---|
| `session` (default) | child session of the current chat via the server API (`parentID`) — visible in the TUI panel, kept after finishing |
| `subagent` | child session created first, then `opencode run --session <child> --agent … --format json` inside it — also visible in the panel; without a parent it becomes a visible top-level session |
| `tools` | in-process ReAct over read-only tools (`read_file`, `list_dir`, `grep`, sandboxed `shell`) |
| `llm` | one text call to the brain, no tools |

Role → agent defaults (`[subagent.role_agents]`): `planner`, `coder`, `tester` and `writer` →
`general`, `researcher` and `reviewer` → `explore`. Both ship with OpenCode. Worker sessions are
ordinary OpenCode agents, so the agent decides what a worker may do: `general` can edit files,
`explore` has no edit tools. To keep the coder from editing, set `coder = "explore"`. For workers
labelled `rorch`, register `contrib/opencode/agent-rorch.json` and set `coder = "rorch"`.
`[subagent] agent` overrides the whole mapping, `top_level = true` puts workers in the main session
list, and `link_parent = true` posts a `subagent` card into the parent transcript (queued with
`resume: false` — it never wakes the chat and costs no model call).

`[llm] via = "session"` (opt-in) uses a child session of the `general` agent (`brain_agent`), polled
instead of awaited; it needs `OPENCODE_SESSION_ID` (or `RORCH_PARENT_SESSION`) and otherwise falls back to HTTP
with a warning on stderr.

The `tools` shell is not a general shell: the binary must be a bare name from a fixed read-only
allowlist (`rg`, `grep`, `ls`, `cat`, `head`, `tail`, `wc`, `find`, `file`, `stat`, `pwd`, `tree`,
`jq`, `sort`, `uniq`, `cut`, `awk`, `sed`, `diff`, `git` with 8 read-only subcommands), shell
metacharacters and write flags are rejected, and every path must resolve inside
`[run] allowed_roots`. A guardrail for a cooperative agent, not a container — sandbox rorch if you
do not trust the model.

Environment: `RORCH_BASE_URL`, `RORCH_API_KEY`, `RORCH_MODEL`, `RORCH_VIA`, `RORCH_EXECUTOR`,
`RORCH_TASK_TIMEOUT`, `RORCH_BRAIN_TIMEOUT`, `RORCH_MAX_PARALLEL`, `RORCH_MAX_TASKS`,
`RORCH_MAX_ROUNDS`, `RORCH_MAX_CONSULTS`, `RORCH_WORKDIR`, `RORCH_OPENCODE_BIN`,
`RORCH_SUBAGENT_MODEL`, `RORCH_API_URL`, `RORCH_API_PASSWORD`, `RORCH_STORE`, `RORCH_BUS_DB`,
`RORCH_KEEP_CHILDREN`, `RORCH_LINK_PARENT`, `RORCH_RETENTION_DAYS`, `RORCH_FALLBACK_MODELS`,
`RORCH_CONFIG`, `RORCH_PARENT_SESSION`.

State: `~/.local/share/rorch/runs.sqlite` (`runs`, `tasks`, `results`, `events`) and `bus.sqlite`.
Server endpoint and password come from `~/.local/state/opencode/service.json` or `RORCH_API_URL` /
`RORCH_API_PASSWORD`; the parent chat session from `OPENCODE_SESSION_ID` or `RORCH_PARENT_SESSION`.

## Reference

### `--no-brain` (cheap lane, brain outage)

A brain model is retried on 5xx, 408/429 and transport errors for about 60 s across all models, with
backoff; other 4xx fail fast, each failure landing as a `warn` event in `rorch logs`. A planning
outage degrades to one local `coder` task carrying the goal and criteria; a verification outage
yields `unverified` instead of a false `fail`. An invalid plan gets one repair request, then rorch
records `planning degraded` and uses the same local fallback.

`run --no-brain` skips every LLM call up front: one local `coder` task, verification left to you, and
the banner prints `lane: local single-writer lane · verify = operator`. `--strict --no-brain` is
refused (exit `2`) — there is no verdict to gate on.

### `--plan <PATH>` (bring your own plan)

```json
{"tasks":[{"id":"t1","role":"researcher","brief":"Read src/api.rs and list every retry path with file:line. Do not modify any file.","depends_on":[]}]}
```

The file passes the same validation as a brain plan. An invalid one exits `2` with the concrete
violation (missing ID, unknown dependency, cycle, too many tasks) and never falls back to a local
plan; a valid one records `plan: file <path>` and skips the planning call. Verification still asks
the brain unless `--no-verify` is given.

### `--dry-run` (look before spending)

Runs the planning phase only — `--plan` file or brain — prints the plan (`id`, `role`,
`depends_on`, first line of the brief; `--json` emits the `run --json` schema with
`"dry_run": true`) and exits `0` before any session, dispatch or stored run exists.
`--dry-run --no-brain` without `--plan` is a usage error (exit `2`).

### `--no-verify`, `--strict`, `--rounds`

`--no-verify` ends the run as `unverified` with a `WARN` naming the reason
(`verification skipped by --no-verify` versus a real `brain unavailable`) and the criteria left for
you — the honest "I will judge this", not a pass. `--strict` demands a verdict, so
`--strict --no-verify` is refused (exit `2`, pinned by the `strict_no_verify_exits_2` test) and a
config that had to be repaired blocks the start (`rorch explain` lists the clamps). `--rounds N`
bounds verification rounds (1–64, overrides `[run] max_rounds`).

### JSON output and usage

`run --json` / `audit --json` emit schema version `1`: `schema_version`, `thread_id`, `verdict`,
`fail_kind` (`work`, `report`, or `null`), `rounds`, `synthesis`, `usage`, `tasks` — each task with
`id`, `role`, `ok`, `output`, `output_tokens`, `reported_cost`. `trace --json` adds run metadata,
`duration_ms`, one page of `events`, task states, `usage` and `next_cursor`; event IDs are stable
cursors, so pass the returned one to `--cursor` (`--limit` defaults to 100). Consumers should ignore
unknown fields; incompatible changes get a new schema version.

Usage totals sum the output tokens and costs reported by the endpoints, so they are the endpoints'
own numbers; `reported_cost` is omitted rather than printed as `0` when none was provided.
`status`, `status --usage`, `run --json` and `trace --json` surface them, grouped by verdict in
`--usage`.

### mcpfs (MCP servers as files)

`rorch mcpfs mount` starts [mcpfs](https://github.com/openai/mcpfs) against the enabled local stdio
servers in `~/.config/opencode/opencode.json` and waits for the catalog:

```bash
rorch mcpfs mount --only rust-anything   # --only repeatable or comma-separated
rorch mcpfs status                       # exit 1 when a tracked mount is stale; --fix restarts it
rorch mcpfs umount                       # --all stops every managed mount
```

Mount point defaults to `~/.local/share/rorch/mcpfs/mnt`; `tools/<name>` are executable scripts
(`echo '{}' | tools/<name>`) with `resources/`, `skills/` and `search` beside them. Point a worker at
that path instead of teaching it MCP. Servers with an `environment` block get a 0700 wrapper so
their variables are not exported globally. `mount --ensure` treats a live mount as success,
`--wait 0` starts without waiting, and `--mountpoint` allows several mounts at once.

```toml
[mcpfs]
mountpoint = "~/.local/share/rorch/mcpfs/mnt"
binary = "~/mcpfs/target/release/mcpfs-fusefs"
wait = 45
servers = ["rust-anything", "context7"]   # optional default --only
```

Needs `/dev/fuse`, `fusermount3` and an `mcpfs-fusefs` build on Linux; macOS needs macFUSE and a
macFUSE-compatible backend that does not exist yet, so mcpfs is Linux-only for now. rorch looks for
the binary in `[mcpfs] binary`, `~/mcpfs/target/release`, `PATH`, then `--binary`. Mount and umount
hold an exclusive lock on the state directory; discovery runs once per mount, so a slow server
delays the catalog and a changed server list needs a remount. Overrides: `RORCH_OPENCODE_CONFIG`,
`RORCH_MCPFS_HOME`, `RORCH_MCPFS_BIN`.

## Background: why the Rust rewrite

`rorch` grew out of a Python/LangGraph prototype that solved the same problem; the Rust line is the
supported one — same architecture, none of the runtime baggage.

| | Python prototype | rorch (Rust) |
|---|---|---|
| Install | `uv sync`, venv, five runtime deps | one self-contained binary, no interpreter |
| Transport | `opencode api` subprocess, JSONL parsing | direct HTTP to the running server |
| Timeouts | 360 s hard cap on `wait`, thread pool | `time.idle` polling with a real deadline and a real `interrupt` |
| State | single LangGraph checkpoint blob | row-level SQLite (WAL), checkpointed per wave |
| Resume | re-dispatched workers that had already run | only what was not finished |
| Startup | interpreter + imports | ~10 ms |
| Binary | — | 9.7 MB single ELF, SQLite bundled (LTO, stripped) |

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets         # offline tests: API, brain, pipeline, store, bus, tools, config, CLI
cargo +1.89 check                # MSRV (rust-version in Cargo.toml)
rust-anything spec check .       # spec cases + fmt/clippy/test/unsafe/placeholders
```

- [`AGENTS.md`](AGENTS.md) — layout, invariants, conventions, pitfalls (the map an agent needs).
- [`docs/handoff.md`](docs/handoff.md) — current state, known limitations, next steps.
- [`docs/macos.md`](docs/macos.md) — the macOS status.

## Credits

The architecture — plan → fan out → synthesize → verify, the executor set, the config schema — comes
from the earlier Python/LangGraph prototype of the same tool. Thanks to the LangGraph project for
carrying it.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
