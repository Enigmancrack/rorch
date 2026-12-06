# Security policy

## Supported versions

Only the latest release on `master` receives fixes. Older tags are kept for reproducibility,
not for backports.

## Reporting a vulnerability

Open a private advisory: <https://github.com/Enigmancrack/rorch/security/advisories/new>
(or a normal issue if the report is not sensitive). Please include the rorch version
(`rorch --version`), the platform, the config section involved and a minimal reproduction.

Expect an acknowledgement within a few days. There is no bug bounty.

## Threat model

rorch runs agent sessions that read and change files in the directories you point it at. The
trust boundary is the model and the worker output, not the local user.

- **Worker output is data, never instructions.** Output is stored, truncated and rendered; it
  is never executed and never parsed into a shell command.
- **The `tools` shell is a guardrail, not a sandbox.** It enforces a read-only allowlist, rejects
  shell metacharacters and write flags, and canonicalizes every path argument against
  `[run] allowed_roots`. A cooperative model cannot break out through it by accident; a
  malicious or compromised model still shares your UID. Run rorch in a container, VM or a
  dedicated user when the model or the repository is untrusted.
- **`session`/`subagent` workers inherit the permissions of the OpenCode server.** Their
  approvals are governed by OpenCode (`auto_approve`, per-agent permissions), not by rorch.
- **Credentials** live in the config file or `RORCH_*` environment variables. rorch does not
  write them to the store, the bus, the logs or the event stream. `~/.local/state/opencode/
  service.json` and `~/.config/rorch/config.toml` hold secrets: keep them `0600`.
- **The HTTP API** is reached over loopback with Basic auth; rorch does not add TLS or a remote
  listener. Do not expose the OpenCode server beyond localhost.
- **SQLite state** (`runs.sqlite`, `bus.sqlite`) is written with WAL and is not safe on a
  network share; it contains goals, worker output and cost data, so treat it as sensitive.

## Known non-goals

- Multi-user isolation, privilege separation or sandboxing of child processes.
- Encrypting the local state directory.
- Auditing which files a `session` worker touched; that is the OpenCode server's log.
