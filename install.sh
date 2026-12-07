#!/usr/bin/env bash
# Canonical rorch install: build, copy the binary, keep the `orch` alias working.
# The binary in ~/.local/bin must never drift from target/release — a copy is a
# build artifact, so reinstall after every `cargo build --release`.
set -euo pipefail

cd "$(dirname "$0")"
cargo build --release
install -m 0755 target/release/rorch "$HOME/.local/bin/rorch"
ln -sfn rorch "$HOME/.local/bin/orch"
printf 'installed %s\n' "$("$HOME/.local/bin/rorch" --version)"
printf 'alias     %s -> rorch\n' "$HOME/.local/bin/orch"

# Register the rorch agent so worker sessions are labelled as agents instead of
# reading like shell work. Idempotent: an existing entry is left untouched.
opencode_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
if [ -f "$opencode_dir/opencode.json" ] && command -v python3 >/dev/null 2>&1; then
  python3 - "$opencode_dir/opencode.json" contrib/opencode/agent-rorch.json <<'PY'
import json, shutil, sys

target, contribution = sys.argv[1], sys.argv[2]
cfg = json.load(open(target))
agent = json.load(open(contribution))["agent"]["rorch"]
agents = cfg.setdefault("agent", {})
if agents.get("rorch") == agent:
    print("agent     rorch already registered")
    sys.exit(0)
shutil.copy(target, target + ".bak-rorch")
agents["rorch"] = agent
with open(target, "w") as handle:
    json.dump(cfg, handle, indent=2, ensure_ascii=False)
    handle.write("\n")
print("agent     rorch registered in " + target)
PY
else
  printf 'agent     skipped (no %s/opencode.json)\n' "$opencode_dir"
fi
