# Handoff — rorch

State of the project for whoever (agent or human) continues next. Companion to
[`AGENTS.md`](../AGENTS.md) (how to work here) and [`README.md`](../README.md) (what it is).

## Current state

- **Version:** 2.7.1 is a patch on top of 2.7.0: default agents that exist in a stock OpenCode
  (`general`, `explore`) and working README install steps. 2.7.0 was tagged `v2.7.0` and published on 2026-12-13, after the full gate passed on
  the tagged tree. `v2.6.0` was the release before it. Every release is a **Linux** release with
  archives for x86_64-gnu, x86_64-musl and aarch64-gnu, each
  with a sha256 plus a combined `SHA256SUMS`. 2.6.0 added `run --plan/--dry-run/--no-verify` and
  fixed `rorch doctor` for `[llm] via = "session"`; 2.7.0 adds the targeted second round, fail
  classification with exit `3`, `--rounds`, the stale sweep, `status --usage` and goal-fingerprint
  idempotence. Commit, tag and publish only after the gate below passes.
  The same program shipped as `v2.4.2` and `v2.4.3`, but those tags published only the two
  x86_64 archives: their aarch64 job died on the release runner's emulator (first a virtual
  `qemu-user-static` package, then a missing foreign glibc loader). 2.4.4 replaces the emulator
  with a static aarch64 check.
  macOS is not part of this release, see the macOS gate below.
- **Language:** Rust only, no runtime inside the crate besides a running OpenCode server and
  an OpenAI-compatible brain endpoint.
- **Code gate (Linux):** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --all-targets`, `rust-anything spec check .` and `rustup run 1.89.0 cargo check
  --all-targets` **pass on the 2.7.0 tree** (rerun 2026-12-13: 161 tests green across all buckets,
  `spec check` → `orch: done`, 9 of 9 approved cases, MSRV check finished in 45.71 s). Pitfall
  that fakes a broken tree: `/usr/local/bin/clippy-driver` (a foreign, root-owned build) shadows
  the rustup shim and makes clippy emit thousands of `E0514` "incompatible rustc" errors — run
  the gate with `PATH="$HOME/.cargo/bin:$PATH"`, and `rm -rf target/debug` if the cache was
  built by a different compiler.
- **Verify semantics (2.7.0):** a failed verdict carries `fail_kind`. `work` = a criterion is
  unmet and a retry can help; `report` = the deliverable is done and the verifier objects to the
  write-up, so **no second round is dispatched** — the run ends with `REPORT FAIL`, the
  objections on stderr and exit `3`. The second round itself is targeted: `carry_forward` copies
  every result that passed into the next round (tokens and cost zeroed, no dispatch) and the plan
  call receives the goal, the acceptance criteria, the objections and the finished task IDs, so it
  only plans the missing work. `--rounds N` (1–64) overrides `[run] max_rounds` for one run.
  `--strict` on an `unverified` verdict now exits `2` (was `1`).
- **Ledger hygiene (2.7.0):** `run`, `resume` and `status` sweep runs whose process died (30 min
  grace, pid gone, phase still live) and print `abandoned <id>: process died`; `status --stale`
  lists only those. `runs.goal_hash` (SHA-256 over the normalized goal plus every acceptance
  criterion, order significant) is migrated in place and backfilled; `run` warns once per earlier
  run with the same fingerprint and keeps going (`--force` silences it, `resume` never warns).
  `status --usage` prints stored tokens per run and per verdict, and a blank cost means the
  endpoint reported none — never a synthesized `0.000000`.
- **Measured spend before 2.7.0:** 103 runs, 4.41 M output tokens, 62 % of tokens on runs that
  never reached `pass`, fail runs alone 47 %, round 1 on average 2.6× round 0, median run 32 k
  output tokens. These numbers are what the targeted round and the idempotence warning target;
  re-measure with `rorch status --usage` after the next batch of runs. `rorch doctor` follows the configured brain. With `via = "http"` it
  resolves the model and `--deep` preflights the endpoint; with `via = "session"` it never sends
  a brain request — it prints `brain   session · …` and `--deep` only checks that
  `OPENCODE_SESSION_ID` is set (missing names the variable and exits 1). The
  `doctor_with_session_brain_*` tests in `tests/cli.rs` drive the binary against a listener that
  counts accepted connections and require zero.
- **Subagent cards:** `[subagent] link_parent` (default `true`) posts a `<background-result
  kind="subagent" … state="running">` synthetic card into the parent session after
  `create_session`, `resume: false` so no model call is paid; a 404/older server only warns.
- **Child session labels:** `[subagent] title_template` defaults to `rorch: {role} · {short} ·
  {run}`, so orchestrator work is distinguishable from a plain shell in the OpenCode session
  list. The role stays the session's agent; only the title carries the `rorch:` marker.
- **Sub-agent cards:** `[subagent] link_parent` (default `true`) posts a `subagent` card into the
  parent session for every worker via `POST /api/session/{parent}/synthetic`, so the TUI nests the
  worker under the run. Best effort: an older server logs a warning and the run continues.
- **Runs from a plain shell:** when neither `PARENT_SESSION` nor `OPENCODE_SESSION_ID` is set,
  `run_command` creates its own `rorch: run <id>` session and uses it as the parent, so workers are
  still sub-agents and `via = "session"` still has a session model to run on.
- **Platform wing:** `crate::platform::activate_wing()` switches itself on for the running OS and
  `rorch doctor` prints `wing <os> ready|partial · …` (`/dev/fuse` + `fusermount` on Linux,
  macFUSE + `umount` on macOS; `partial` names the missing piece). It never claims support the
  OS cannot deliver, and it is the single place both platforms report prerequisites from.
- **macOS gate:** blocked on two independent things. (a) `src/platform.rs` typechecks for
  `aarch64-apple-darwin` and `x86_64-apple-darwin`, and the CI jobs for `macos-13` (Intel) and
  `macos-14` (Apple Silicon) are written, but they are gated behind the `ENABLE_MACOS_CI`
  repository variable because this account cannot use GitHub-hosted macOS runners — a run that
  ignores the guard is cancelled with `The configuration 'macos-14-arm64-us-default' is not
  supported` — so no native macOS build has passed anywhere yet. (b) The external `mcpfs`
  backend cannot be built against macFUSE.
- **Spec gate:** `rust-anything spec check .` with nine approved CLI cases (the `version` and
  `mcpfs_help` snapshots were approved on 2026-12-05; `version` was re-approved on 2026-12-13 for
  the 2.7.0 bump).
- **Coverage of behaviour:** API client (retry, poll, interrupt, export, bounded bodies), full
  pipeline (pass, targeted second round that reuses finished tasks, report fail with exit `3`,
  planning repair and local fallback, DAG cycle rejection, stalled
  resume failure, retry of failed runs, safe live-session recovery, worker panic, cancellation,
  brain outage/unverified verdict, `--no-brain`, bus questions), brain fallback chain, SQLite
  store (including corrupt acceptance/dependency data), bus round-trip, migration from an old
  ledger and refusal of a newer one, tool jail and shell sandbox attacks, config precedence and
  clamping, CLI surface and exit codes, the `mcpfs` mount lifecycle (state, wrappers, clean errors).

## How to verify a checkout in two minutes

```bash
cargo test                        # offline
cargo build --release
./target/release/rorch --version  # rorch 2.7.1
./target/release/rorch graph      # no server needed
./target/release/rorch explain    # needs a config, no server needed
```

With a live OpenCode server: `rorch doctor --deep`, then one small
`rorch run "<small goal>" --executor llm --stream`.

## Known limitations

- Linux is supported and released. macOS is **not** supported and not released: the platform
  adapters are implemented and native CI runs them, but the `mcpfs` backend cannot be built
  against macFUSE and no native macOS build has been verified yet. Windows is not supported or
  tested. Concretely, `mcpfs-fusefs` uses `fuser 0.16` without the `libfuse` feature, and
  fuser's build script has
  `#[cfg(all(not(feature = "libfuse"), not(target_os = "linux")))] unimplemented!()`, so on
  macOS the backend build panics before compiling. Unblocking it requires macFUSE 4 headers plus
  the `libfuse` feature upstream in `Enigmancrack/mcpfs`; nothing in rorch can fix it.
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
- `mcpfs` mounts are per-user and depend on the platform FUSE implementation (`/dev/fuse` and
  `fusermount3` on Linux, macFUSE on macOS) and a compatible external `mcpfs-fusefs` binary.
  macOS compatibility of that external binary is not yet verified.
  Discovery runs once per mount: a slow server delays the whole catalog,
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
`rorch status` lists runs with token totals and the endpoint-reported cost (omitted when the
endpoint reported none); `status --usage` aggregates the same numbers per run and per verdict, and
`status --stale` narrows the list to runs the sweep closed as abandoned.
`rorch graph --run <id>` renders the task graph. These replace what LangGraph's checkpoint
viewer gave the prototype, and they need no extra process.

## Open work / next steps

1. **Unblock macOS.** Three blockers, in order: (a) this account cannot use GitHub-hosted macOS
   runners, so `ENABLE_MACOS_CI` stays unset and no native macOS build runs — a self-hosted Mac
   runner or an account with macOS minutes is required; (b) `Enigmancrack/mcpfs` must enable
   `fuser`'s `libfuse` feature and build against macFUSE 4 (`pkg-config fuse`), otherwise the
   backend does not compile on macOS at all; (c) only then can a mount be smoke-tested, which
   needs macFUSE to load its kernel extension. Until all three hold, macOS stays unclaimed and
   no macOS archive is added to `release.yml`.
2. **Keep the release pipeline honest.** 2.4.2 added a combined `SHA256SUMS`, a checksum
   re-verification, a cross-architecture check and a re-download of every published asset. Both
   `v2.4.2` and `v2.4.3` came out of that work with only two of three archives because the
   emulator step could not run on the runner; 2.4.4 checks the aarch64 binary statically and
   runs `--version` only where the binary can execute. Treat a red `manifest` or `verify` job as
   a blocking release defect, not as noise, and never publish a tag whose build matrix is
   incomplete. `v2.4.4` proved the point once more: the manifest job ran `gh release ...` in a
   workspace with no checkout and died with `fatal: not a git repository`; the jobs now talk to
   the API with `$GITHUB_REPOSITORY`, and `SHA256SUMS` for `v2.4.4` had to be attached by hand.
3. **Upstream the mcpfs panic fix.** The local `vfs/src/mcp.rs` patch (missing `directoryRead`
   key) is required for servers advertising the skills extension; a fresh clone of openai/mcpfs
   still panics until it lands.
4. **`doctor --fix`.** Repairs now only report; an opt-in repair path (rewrite a clamped config,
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
| `doctor --deep` fails with `Model auto not available` / `HTTP 400` although runs work | cause: `[llm] via = "session"` still sent an HTTP model resolve plus brain preflight → fix: 2.6.0 sends no request in session mode, prints one `brain   session · …` line and `--deep` only checks `OPENCODE_SESSION_ID` (`src/cli.rs`, `doctor`) |
| bus question never answered | `src/engine.rs` (relay), `src/bus.rs` (mark/find) |
| child sessions pile up | `[run] keep_children`, `rorch prune`, `retention_days` |
| run refuses to start with `--strict` | `rorch explain` (repairs list), `src/config.rs` (`clamp_report`) |
| `run` exits `3` although the work is done | report fail: objections on stderr under `REPORT FAIL`, no retry by design; `rorch trace <id>`, `FailKind` in `src/model.rs` |
| a worker died without a result | `src/engine.rs` (`run_batch` panic branch), `rorch logs` |
| deadline panics / absurd timeout | `src/deadline.rs`, the `*_timeout` key in `rorch explain` |
| `mcpfs mount` exits or the catalog is empty | `~/.local/share/rorch/mcpfs/mount.log`, `rorch mcpfs status`, `src/mcpfs.rs` |
| `mcpfs-fusefs` panics during discovery | upstream mcpfs `vfs/src/mcp.rs` (see Known limitations) |
