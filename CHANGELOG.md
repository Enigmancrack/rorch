# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [2.7.1] — 2026-12-25

### Changed

- Default agents are now ones a stock OpenCode ships. `planner`, `coder`, `tester`, `writer` and
  `[llm] brain_agent` use `general`; `reviewer` uses `explore`. Before, four roles named agents that
  do not exist there and the default coder had no edit tools. **The default coder can now edit
  files**; set `[subagent.role_agents] coder = "explore"` for the old behaviour.

### Fixed

- README: the prebuilt-binary steps checked a `.sha256` file they never downloaded.
- **The README now answers "what is this and how do I start" in the first screen** (#6).
  Intro, install, config, `doctor` and a first run come before anything else; verdicts, exit
  codes and a troubleshooting table follow, then commands, configuration and the reference.
  The Rust-vs-prototype comparison, invariants and architecture detail moved behind the
  Development section instead of leading the document. No behavioural change.

## [2.7.0] — 2026-12-13

A run is now honest about what it spent and what it is retrying. The second verification round
does not re-dispatch work that already passed, a failed verdict says whether the **work** or only
the **report** is wrong, and `rorch run` warns when the same goal and acceptance are already in the
ledger instead of silently paying for a second copy.

Measured on this machine's ledger (`rorch status --usage`) before the change: 103 runs, 4.41 M
output tokens in total, and **62 % of all output tokens were spent on runs that never reached a
`pass`** — fail runs alone account for 47 %. Round 1 was on average **2.6× more expensive than
round 0**, because the old replan handed the whole plan back to the workers again; the median run
cost 32 k output tokens. Those numbers are the reason for the three changes below (targeted second
round, fail classification, idempotence warning) and for making usage readable at all.

### Added
- **Targeted second round.** A verification fail no longer re-plans the goal from scratch. Every
  task that passed in the round that just failed is carried into the next round as done (no
  dispatch, no tokens, no cost), and the plan call gets the objective, the objections and the
  finished task IDs so it only plans the missing work. The round is recorded with a `plan` event
  reading `round N: reusing M completed task(s) (ids), no new dispatch`. The carried result keeps
  its output for synthesis and is never sent to a worker twice.
- **Fail classification: work vs report, and exit code `3`.** A failed verdict now carries
  `fail_kind`: `work` means at least one acceptance criterion is unmet and another round can fix
  it; `report` means the work is done and the verifier objects to the write-up or its evidence, so
  no second round is dispatched. A report fail prints `REPORT FAIL`, the objections and the
  synthesis as the deliverable, writes `fail_kind` into `run --json`, and exits **`3`** — a work
  fail keeps the documented `0` (the run happened; the evidence on disk is short). A script can
  now branch on "work is done, the write-up is objected to" without parsing stderr.
- **`--rounds N`** on `run` and `audit`: the CLI override for `[run] max_rounds` (1–64), so one
  invocation can allow or refuse a retry without editing the config. The banner and `rorch
  explain` print the effective value.
- **Stale-run sweep.** `run`, `resume` and `status` close out runs whose process died before they
  started (30 min grace, pid gone, phase still live) and say `abandoned <id>: process died`
  instead of listing a corpse as in-flight work. `status --stale` lists only those abandoned runs.
- **`status --usage`.** Stored spend per run and aggregated by verdict: tasks, results, output
  tokens and endpoint-reported cost. Tokens are the worker endpoints' own counts, so a run whose
  endpoint reported nothing shows a blank cost instead of a confident `0.000000`.
- **Goal-fingerprint idempotence.** `runs.goal_hash` stores a SHA-256 over the normalized goal and
  acceptance criteria (whitespace collapsed, criteria order significant). Before dispatch, `run`
  prints one warning per earlier run with the same fingerprint — id, verdict, phase, age — and
  keeps going: repeated work is the operator's call. `--force` silences the warning; `resume`
  never warns. The column is added by an in-place migration and backfilled for existing rows, and a
  second open writes nothing.

### Changed
- **`--no-brain` is a declared cheap lane, not an outage workaround.** The flag means "no LLM
  call at all": one local `coder` task, verification left to the operator, and the banner now
  prints `lane: local single-writer lane · verify = operator` so nobody mistakes it for a normal
  run. `--strict --no-brain` is refused as contradictory (exit `2`).
- **`--strict` with an `unverified` verdict exits `2`**, not `1`. The run is a usage outcome (the
  operator demanded a gate that no verdict can satisfy), and `2` is the code scripts already
  reserve for bad invocation.
- `rorch status` omits the cost field when the endpoint reported none, rather than printing
  `reported_cost=0.000000` for a run that did spend tokens.

## [2.6.0] — 2026-12-08

Planning and verification became optional steps instead of fixed ones, and `rorch doctor` stopped
probing the brain endpoint when the brain is a child session of the calling chat.

### Added
- `run --plan <PATH>`: dispatch a plan from a JSON file (`model::Plan`, one `tasks` array) and
  skip the brain plan call entirely; the file goes through the same validation a brain plan
  does (non-empty, unique IDs, known roles, existing dependency references, no cycles,
  `[run] max_tasks`), an invalid file is a usage error (exit `2`) naming the violation, and a
  valid one records `plan: file <path>`. Verification still asks the brain unless `--no-verify`.
- `run --dry-run`: run the planning phase only (the `--plan` file or the brain), print the plan
  as a table or as `run --json` with `"dry_run": true`, and exit `0` before the run-session
  bootstrap — no session, no store row, no dispatch. `--dry-run --no-brain` without `--plan` is
  a usage error: there is nothing to plan.
- `run --no-verify`: skip the verify call, so the run ends `unverified` with a `WARN` and the
  acceptance criteria left to the operator, the same shape as a verification outage.
  `--strict --no-verify` is refused as contradictory (exit `2`), and `--plan --no-brain` uses
  the same path, so that combination makes no LLM call at all.

### Fixed
- `rorch doctor` with `[llm] via = "session"` no longer resolves the model over HTTP and no
  longer preflights the brain endpoint. It used to print `model auto (unresolved: …)` and fail
  `--deep` with `Model auto not available`/`HTTP 400` on a configuration whose runs never call
  that endpoint. Doctor now prints one `brain   session · …` line, and `--deep` only checks that
  `OPENCODE_SESSION_ID` is set (missing is exit `1` naming the variable). `via = "http"` keeps
  the old preflight, and the real checks (config, opencode binary, server, state dir, ledger)
  still fail the command.
- The after-run `WARN` names why verification did not happen, in one message shared by every
  path: `verification skipped by --no-verify` for a deliberate skip and `brain unavailable` only
  for a real outage, so the operator can tell the two apart. The `--strict --no-verify` refusal
  (exit `2`) is covered by `strict_no_verify_exits_2` in `tests/cli.rs`.
- `rorch doctor` always names an absolute state dir: `RORCH_STORE` is resolved against the CWD
  and made absolute even when `$HOME` is relative or empty, instead of being joined onto `$HOME`
  verbatim. The writability probe now asks `access(W_OK)` instead of reading
  `Permissions::readonly()`, so a root-owned 0755 state dir is reported as not writable to an
  unprivileged caller instead of being blessed and failing on the first `Store::open`; pinned by
  `doctor_rejects_a_root_owned_0755_state_dir_for_an_unprivileged_caller` in `tests/cli.rs`.

## [2.5.0] — 2026-12-07

rorch now behaves like a native delegator: runs started from a plain shell create their own run
session, workers show up as labelled sub-agents, the brain can run as a planner sub-agent on the
session's own model, and `rorch doctor` names the platform wing it is running on. Linux release
line; macOS stays unverified for the reasons in `docs/handoff.md`.

### Added
- `[subagent] link_parent` (default `true`): after `rorch run` creates a worker session it posts
  one `subagent` card into the parent session (`POST /api/session/{parent}/synthetic`, the same
  `<background-result kind="subagent" sessionID=… state="running">` envelope OpenCode writes for
  its own background subagents), so the TUI can nest the worker under the run instead of showing
  only the shell command that started rorch. The card is queued with `resume: false` — no extra
  model call, no waking the chat — and is best effort: an older server without the endpoint logs a
  warning and the run continues. `RORCH_LINK_PARENT` overrides the flag.
- Child sessions are titled `rorch: <role> · <brief> · <run tail>` by default, so rorch work is
  recognisable as rorch in the OpenCode session list instead of looking like another shell.
- A self-activating platform wing: `rorch doctor` prints `wing <os> ready|partial · …` with the
  capabilities the running OS must provide (`/dev/fuse` + `fusermount` on Linux, macFUSE +
  `umount` on macOS). Nothing is opted into, and `partial` names the missing piece.
- `contrib/opencode/agent-rorch.json`: a write-capable OpenCode agent named `rorch`, so worker
  sessions show up as a `rorch` agent instead of the unnamed `build` default. The shipped
  default for `coder` stays `explore` (read-only) because the agent has to exist on the target
  machine first.
- `docs/macos.md`: the macOS state in one place — install, macFUSE, the wing output, the
  `fuser`/libfuse blocker quoted from its build script, and how to turn on the macOS CI jobs.
- `[subagent] agent` forces every role onto one agent, and `[subagent] top_level` creates worker
  sessions as top-level sessions instead of children of the caller, so they appear in the session
  list as agents rather than nested under the shell command that started rorch. The API call now
  omits `parentID` instead of sending an empty string.
- `[subagent] top_level` stays `false` by default: workers run as parallel sub-agents of the run
  that started them, which is how the TUI panel and the mobile app present sub-agents, instead of
  cluttering the session list with one top-level session per task.
- `install.sh` registers the `rorch` agent from `contrib/opencode/agent-rorch.json` in the local
  `opencode.json` (idempotent, keeps a `.bak-rorch` backup), so the label works on a fresh
  machine without manual configuration.

### Fixed
- Invalid planning output is validated before dispatch. Cyclic graphs, unknown dependencies,
  duplicate IDs, unsupported roles, and empty or oversized plans receive one repair attempt,
  then degrade to a logged local `coder` task with the goal and acceptance criteria.
- Dispatch now fails clearly if no task is ready while unfinished tasks remain, rather than
  synthesizing an incomplete run.
- Child session IDs are checkpointed before prompts are sent. Resume retries unfinished failed
  runs and refuses to re-dispatch a live task when its session cannot be inspected/interrupted.
- Corrupt acceptance criteria or dependency JSON in the ledger is reported as a load error
  instead of silently becoming an empty list.
- The release `manifest`/`verify` jobs address the release through the API with
  `$GITHUB_REPOSITORY` instead of `gh release ...` in a workspace that was never checked out.
  `v2.4.4` published all three archives but the manifest job died with
  `fatal: not a git repository (or any of the parent directories): .git`, so `SHA256SUMS` was
  attached by hand and the verification job was skipped. The step bodies now run unchanged
  against the published release; both the upload branch and the `SHA256SUMS already published`
  branch are exercised.

## [2.4.4] — 2026-12-07

Release-pipeline fix only; the binary is the same program as 2.4.3.

### Fixed
- The aarch64 archive is verified without an emulator. The previous step installed
  `qemu-user-static`, a virtual package on the release runner, and the binfmt fallback needed a
  foreign glibc loader the image does not ship (`Could not open '/lib/ld-linux-aarch64.so.1'`).
  `v2.4.3` therefore published only the two x86_64 archives again. The aarch64 binary is now
  checked statically (`readelf` reports AArch64, the tag version is embedded in the binary) and
  the executable `--version` proof comes from both x86_64 targets, which run natively.

## [2.4.3] — 2026-12-07

Release-pipeline fix. No runtime code changed, so the `2.4.3` and `2.4.2` binaries are the same
program. `v2.4.2` published only the two x86_64 archives because its `aarch64` job failed while
installing the emulator, which also skipped the combined `SHA256SUMS`.

### Fixed
- The release workflow installs the package newer Ubuntu runners actually ship:
  `qemu-user-static` is a virtual package there, provided by `qemu-user-binfmt` /
  `qemu-user-binfmt-hwe`, so `apt-get` exited `100` and the `aarch64-unknown-linux-gnu` archive
  was never attached to the release. The job now installs `qemu-user-binfmt` when apt knows it
  and falls back to `qemu-user-static`, and runs the aarch64 binary through
  `qemu-aarch64-static` when that launcher exists.
- The aarch64 archive is stripped with `aarch64-linux-gnu-strip`. The host `strip` printed
  `Unable to recognise the architecture of the input file` and the surrounding `|| true` hid it,
  so the archive had shipped unstripped.

## [2.4.2] — 2026-12-07

Linux release line. macOS support is **not** claimed in this version: the adapters compile and
are covered by native CI, but the external `mcpfs` backend cannot be built against macFUSE yet,
so no macOS archive is published and no macOS claim is made. See *Known limitations*.

### Added
- Native macOS CI on `macos-13` (Intel) and `macos-14` (Apple Silicon): format, clippy, the full
  test suite, a `--release` build and a `--version` check of the built binary on both
  architectures. The jobs are gated behind the `ENABLE_MACOS_CI` repository variable, because
  this account cannot use GitHub-hosted macOS runners (`The configuration
  'macos-14-arm64-us-default' is not supported`); the job definition is unchanged for the day a
  macOS runner is available.
- A non-gating macOS job that records whether the external `mcpfs` backend builds against
  macFUSE, so the blocker stays visible in CI instead of being assumed away.
- Platform-aware process liveness, mount-table inspection and unmounting in `src/platform.rs`,
  so `/proc` is no longer required; `rorch doctor` reports macFUSE and `umount` on macOS.
- The release workflow publishes a combined `SHA256SUMS` next to the per-target checksums,
  verifies each checksum it writes, executes the aarch64 binary under qemu to check its
  `--version`, then re-downloads every published asset and verifies it.

### Fixed
- The macOS process-inspection branch did not compile (`&mut Command` passed where `Command`
  was expected), so a native macOS build would have failed. Verified by typechecking
  `src/platform.rs` against `aarch64-apple-darwin` and `x86_64-apple-darwin`.
- `mcpfs mount`/`umount` printed a Linux-only `fusermount3` hint on macOS; the hint now follows
  the platform.
- API retry attempts and session polling now share one overall deadline instead of extending
  the configured timeout with retries or a slow status request.
- Resume records session-export failures as failed task results instead of silently replacing
  the missing output with an empty result.
- Final run-state and event persistence errors are logged rather than silently discarded.

### Known limitations
- macOS is untested for the `mcpfs` mount path and unsupported as a release target.
  `mcpfs-fusefs` depends on `fuser 0.16` without the `libfuse` feature, and that build script
  calls `unimplemented!("Building without libfuse is only supported on Linux")` on any
  non-Linux target. Enabling `libfuse` requires macFUSE 4 headers and a `pkg-config` probe
  upstream, not a change in rorch.

## [2.4.1] — 2026-12-06

Two defects the 2.4.0 CI run exposed, both shipped in the same release line.

### Fixed
- **`tools` shell path jail bypass.** Argument paths were canonicalised against rorch's own
  working directory instead of the directory the shell runs in, so a relative argument such as
  `cat ../../../etc/hostname` resolved outside the jail and was allowed whenever the escape
  happened to land on an existing file. Arguments are now resolved against the shell root and
  normalised lexically when the target does not exist, so a relative escape is always rejected.
- **False MSRV.** `rust-version` claimed 1.88 while `rusqlite 0.43` and `uuid 1.29.3` require
  1.89; the new MSRV job failed on the declaration, not on the code. The floor is now 1.89 in
  `Cargo.toml`, CI, README and `AGENTS.md`.

## [2.4.0] — 2026-12-06

A stability release: every finding from the pre-release audit is fixed, the `tools` shell is a
real sandbox instead of a string check, and `doctor` became a usable preflight gate.

### Added

- `--strict` for `run` and `audit`: refuses to start when the config had to be repaired, and
  turns an `unverified` verdict into a non-zero exit. The default stays forgiving (a finished
  run with no verifier exits 0 with a `WARN`).
- `src/deadline.rs`: one overflow-safe constructor (`std_at`, `tokio_at`) for every deadline.
  Absurd values from the environment or config are clamped to a 365-day horizon instead of
  panicking on `Instant + Duration`.
- `doctor` is a real preflight and exits 1 when any check fails: config file and its parse
  errors, `opencode` on `PATH`, `service.json`, server reachability, the brain model, a
  writable state directory, the SQLite ledger, and FUSE/`mcpfs-fusefs` when `mcpfs` is used.
  `--deep` still adds a live model call.
- Config repairs are recorded in `Config::problems` (visible via `rorch explain`) instead of
  only printed: out-of-range numbers are clamped and reported, an unknown executor falls back to
  `session`.
- Numeric flags (`status --limit`, `logs --limit`, `trace --limit`, `prune --days`) reject zero
  as a usage error (exit 2) instead of doing something surprising.
- Offline tests for the shell sandbox (15 attack shapes), the SQLite migration path (old ledger
  is upgraded, a newer one is refused), brain fallback (primary 404 → fallback model), CLI exit
  codes for `doctor` and `--strict`, and truncated-child-output handling. 75 tests total.
- `SECURITY.md` with the threat model, plus a `msrv` CI job pinned to Rust 1.88.
- Release artifacts for `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl` (static) and
  `aarch64-unknown-linux-gnu`, each with a sha256, and a version check of the shipped binary.

### Changed

- `rorch prune` and retention arithmetic clamp their inputs to 1–3650 days; `--days 0` no
  longer deletes every stored run.
- The store sets `PRAGMA user_version` only through `migrate()`, which refuses to open a
  database written by a newer rorch instead of silently relabelling it.
- Bus message ids use the full 128-bit UUID (a 40-bit prefix could collide on the primary key
  and abort a run).
- `sed` scripts are inspected regardless of how they are passed (`-e`, `-f` is rejected), and
  `git` refuses `--output`, `-c`, `-C`, `--git-dir`, `--work-tree` and pager/exec flags.

### Fixed

- `tools` shell sandbox: arguments are resolved and jailed to `[run] allowed_roots`, so
  `find / -delete`, `sed -i`, `sort -o`, `tree -o`, `rg --pre`, `awk '>'`, `git --output=` and
  absolute paths outside the roots are rejected. Shell metacharacters, redirects and chaining
  were already refused; quoting is now tokenized correctly (`sh -c`-free, no unterminated
  quotes).
- `api.rs` no longer retries non-idempotent POSTs on transport errors or 5xx — a retried
  `create_session` produced orphan child sessions and two writers on one file. Only HTTP 429 is
  retried for POST.
- Response bodies are read through a 16 MiB cap (`api.rs`, `brain.rs`) instead of
  `text().unwrap_or_default()`, which could OOM on a runaway endpoint and silently lose the
  body.
- Brain fallback actually gets tried: the retry budget is per model, not one 60 s budget shared
  across the whole chain.
- A panicking worker now produces a failed `TaskResult` instead of leaving a task `running` and
  the run stored as done.
- Cancellation is visible during a brain call (the heartbeat future selects on the cancel token),
  a second Ctrl-C exits `130` instead of doing nothing, and SIGTERM is handled like SIGINT so
  the run is finalized as `cancelled`.
- Every child process (subagent `opencode`, MCP server, shell tool) is killed by process group
  on timeout, cancel and drop, so grandchildren stop leaking.
- A hard timeout now interrupts and deletes the live child session instead of just dropping the
  handle, and the timeout message names the real seconds and executor.
- Store bookkeeping failures (persisting a result, opening the bus inbox, marking a relay
  message) are logged instead of killing a run that had already succeeded.
- `ensure_column` runs in a transaction, so two concurrent starts cannot both decide a column is
  missing and fail with `duplicate column name: round`.
- Child stdout/stderr are drained with a cap (8 MiB) and no longer buffered unbounded by
  `wait_with_output`.
- `mcpfs` spawns MCP servers in their own process group and terminates the group, so a wrapper
  script's children do not survive `umount`.

## [2.3.1] — 2026-12-05
