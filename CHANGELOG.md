# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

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
