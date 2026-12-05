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
