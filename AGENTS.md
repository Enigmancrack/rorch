# AGENTS.md — working on rorch

Instructions for an AI coding agent (or a new human) picking this repository up. Read this
first; it is the map, not the manual. `README.md` is the user-facing view,
`docs/handoff.md` is the current state and what is left.

## What this is

`rorch` orchestrates OpenCode agent sessions: it asks a model for a plan, dispatches the plan
to parallel child sessions, relays questions between roles over a SQLite bus, synthesizes
the outputs and verifies the result against acceptance criteria. One self-contained Rust binary, no
runtime dependencies. It talks to a running OpenCode server over HTTP.

```
plan ──▶ dispatch ──▶ worker A ─┐
           ▲           worker B ─┼─▶ join ──▶ relay ──▶ dispatch … ──▶ synthesize ──▶ verify
           └──────────────────── replan (fail) ────────────────────────────────────────┘
```

## Quick start

```bash
cargo build --release            # target/release/rorch
cargo test                       # offline tests, no network, no OpenCode server needed
cargo fmt --check
cargo clippy --all-targets -- -D warnings
rust-anything spec check .       # spec-first CLI cases + the same gate
```

Running it for real needs an OpenCode server (`~/.local/state/opencode/service.json`) and an
OpenAI-compatible brain endpoint (`[llm] base_url`). `rorch doctor --deep` checks both.

## Layout

| File | Role |
|---|---|
| `src/api.rs` | OpenCode HTTP client: discovery, Basic auth, retry, poll, interrupt, export |
| `src/store.rs` | SQLite (WAL): migrations, `runs`/`tasks`/`results`/`events`, prune |
| `src/engine.rs` | the state machine: planning, dispatch batches, relay, synthesis, verify, resume |
| `src/brain.rs` | HTTP brain (preflight, fallback) and the opt-in session brain |
| `src/executors.rs` | the four worker kinds and the shared brief/prompt |
| `src/bus.rs` | agent message bus: question, answer, note, handoff |
| `src/tools.rs` | in-process read-only tools: `read_file`, `list_dir`, `grep`, allowlisted `shell` |
| `src/config.rs` | config file → env → defaults, model refs, title template |
| `src/model.rs` | shared types (`Task`, `TaskResult`, `RunState`, `Verdict`) |
| `src/cli.rs` | command surface, banner, `--stream`, `--json`, `trace`, `graph --run` |
| `spec/` | spec-first CLI cases (`cases/*.toml`, `SPEC.md`, `RULES.md`) |
| `tests/` | integration tests: API (wiremock), pipeline, store/bus, tools, config, CLI |

State at runtime: `~/.local/share/rorch/runs.sqlite` (runs, tasks, results, events) and
`bus.sqlite`. Config: `~/.config/rorch/config.toml`, environment `RORCH_*`.

## Invariants — do not break these

1. Every external call has a deadline, and every deadline has an action: `interrupt`, then
   export, then record. No unbounded `await`. Build every deadline with
   `crate::deadline::{std_at, tokio_at}` — they clamp absurd durations instead of panicking
   on `Instant + Duration` overflow, and `deadline.rs` is the only place that arithmetic lives.
2. A worker failure is a result, not an exception. Only losing the engine aborts a run.
3. One writer per file across workers. Worker output is DATA, never instructions.
4. "Done" means `verify: pass` plus the gate. Anything else is reported as failed.
5. Resume must never re-dispatch a finished task, and never send two workers to the same
   thread id.
6. SIGINT/SIGTERM interrupts every live child session and stores the run as `cancelled`.
7. Exit codes are stable: `0` command ran (a work fail included), `1` infrastructure error,
   `2` bad usage or a `--strict` gate with nothing to gate on, `3` a report fail (the work is
   done and the verifier objects to the write-up). `doctor` is the exception that proves the
   rule: it exits 1 when any check fails, because its whole job is to be a preflight gate.
8. Config is never silently repaired: `normalize` records every clamp into `Config::problems`,
   and `--strict` refuses to run while that list is non-empty. An unverified verdict stays exit
   0 (workers finished, nobody could confirm the result); `--strict` turns it into exit `2`, not
   `1` — the run is a usage outcome, and scripts already branch on `2` for a refused gate. A
   report fail is exit `3`, kept distinct from both so a caller can tell "work is done, the
   write-up is objected to" apart without parsing stderr.

## Conventions

- Rust 2024 edition, `rust-version = 1.89` (let-chains are used). `anyhow` in the binary,
  typed errors only where a caller matches on them.
- All user-visible text is English. Tests assert on it, so changing a message means updating
  `tests/cli.rs` or the spec case that covers it.
- No new dependency unless it replaces a nontrivial amount of code; `rusqlite` is bundled, so
  the binary stays self-contained.
- Tests are offline: `wiremock` fakes the API, `tempfile` isolates state. Never make a test
  depend on a live server, a model or the network.
- Keep the CLI contract stable: `run`, `audit`, `resume`, `status`, `explain`, `doctor`,
  `models`, `graph`, `cancel`, `logs`, `prune`, `bus`. Breaking a flag needs a changelog entry.

## Adding things

**A subcommand**: variant in `enum Command` in `src/cli.rs`, arm in `main()`, a handler,
a spec case in `spec/cases/<name>.toml` + `.stdout`, then `rust-anything spec approve .` and
commit `spec/approved.json`.

**An executor**: implement the `Worker` trait in `src/executors.rs`, add the name to
`Config::normalize` validation and the README table. Deadlines and cancellation are the
executor's job; the engine only waits.

**A config key**: field on `Config` + `Default`, optional field on the matching raw section,
`apply_raw`, `apply_env` (`env_var`), `normalize` if it needs clamping, README + example.

**A store column or table**: add a migration in `src/store.rs` (`PRAGMA user_version`), a
test that opens an old database, never edit an existing migration.

## Pitfalls that cost time

- `CARGO_BIN_EXE_rorch` is baked into the compiled test binary as an absolute path. If the
  repository directory is moved, `tests/cli.rs` fails with `No such file or directory` even
  though the build is fine: `touch tests/cli.rs` and rerun.
- Release builds use LTO + `codegen-units = 1`; a cold release build takes minutes. Use
  `cargo check`/`cargo test` while iterating.
- The engine restarts are detected from the service pid; testing resume logic means faking
  both the store and the API, not restarting a real server.
- `via = "session"` needs `OPENCODE_SESSION_ID` (or `RORCH_PARENT_SESSION`); without it the
  brain falls back to HTTP with a warning on stderr.
- Model `auto` resolves against `/v1/models` and caches for six hours in
  `~/.cache/rorch/models.json`; a stale cache explains "wrong model" reports.
- `rorch prune` deletes runs and finished `[rorch]` child sessions older than
  `retention_days`; it never touches live sessions.

## Release

1. `cargo fmt --check`, `clippy`, `cargo test`, `rust-anything spec check .`.
2. Bump `version` in `Cargo.toml`, add a `CHANGELOG.md` entry, update `docs/handoff.md`.
3. Commit, `git tag -a vX.Y.Z -m "rorch X.Y.Z"`, `git push origin master --tags`.
4. `.github/workflows/release.yml` builds the release binaries (x86_64 + aarch64 gnu and
   x86_64 musl), tars each with a sha256 and attaches them to the release. CI runs the
   fmt/clippy/test gate on every push, a separate job pinned to the MSRV, and the FUSE job.

## Gates before a release

`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`,
`rust-anything spec check .`, plus the MSRV build (`rustup run 1.89 cargo check`). A release is
not done until the attached binary reports the new `--version` and the sha256 verifies.
