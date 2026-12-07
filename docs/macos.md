# macOS

What actually happens on a Mac today, what is verified, and what is blocked. Read this before
filing a macOS bug: the difference between "compiles" and "supported" matters here.

## Status

| Piece | State |
|---|---|
| `cargo build --release` on macOS | unverified natively. The code compiles for both Apple targets (`aarch64-apple-darwin`, `x86_64-apple-darwin`), but no machine or runner of this project has executed the build. |
| Platform code (`src/platform.rs`) | written for macOS: process liveness without `/proc`, mount table parsing from `mount` output, `umount -f` for teardown. |
| `rorch doctor` | reports the platform wing: `wing  macos ready|partial · macFUSE … · umount …`. |
| `rorch run` without mcpfs | expected to work: it only needs the OpenCode server plus a brain endpoint, both platform-neutral. |
| `mcpfs` (`rorch mcpfs mount`) | **broken on macOS.** The external backend `mcpfs-fusefs` cannot be built against macFUSE, see below. |
| Published macOS archive | none, deliberately. |

## Install

```bash
# Rust (the project needs 1.89+; Homebrew's rustup is the easiest route)
brew install rustup
rustup default stable

git clone https://github.com/Enigmancrack/rorch
cd rorch
./install.sh                      # builds and installs to ~/.local/bin/rorch + orch
rorch doctor                      # shows the macos wing and what is missing
```

`install.sh` is plain `cargo build --release`, `install -m 0755` and a symlink, so it behaves the
same on macOS as on Linux.

## macFUSE

`rorch mcpfs` needs a FUSE mount. On macOS that means [macFUSE](https://macfuse.github.io/) plus a
`mcpfs-fusefs` binary built against it:

```bash
brew install --cask macfuse       # kernel extension, needs a reboot and a manual allow in
                                  # System Settings → Privacy & Security
```

Then check the wing:

```bash
rorch doctor | grep wing
```

## The blocker

`mcpfs-fusefs` cannot be compiled for macOS with the current dependency set:

```
$ cargo build -p mcpfs-fusefs        # on macOS
thread 'main' panicked ... unimplemented!("Building without libfuse is only supported on Linux")
```

`fuser 0.16` in `~/mcpfs/fusefs/Cargo.toml` is declared without the `libfuse` feature, and its
build script refuses every non-Linux target in that configuration:

```
#[cfg(all(not(feature = "libfuse"), not(target_os = "linux")))]
unimplemented!("Building without libfuse is only supported on Linux");
```

With `libfuse` enabled, the build script switches to `pkg-config` probing for `fuse`/`osxfuse`,
which is exactly what a macFUSE install provides — but that change belongs upstream in `mcpfs`,
not in rorch. Until it lands, `rorch mcpfs` is Linux-only and this repository publishes no macOS
archive.

## CI

`.github/workflows/ci.yml` contains a full macOS matrix (`macos-13` Intel, `macos-14` Apple
Silicon: format, clippy, tests, release build, `--version`) plus a non-gating job that records
whether the `mcpfs` backend builds against macFUSE.

Both are guarded by the repository variable `ENABLE_MACOS_CI`:

```bash
gh variable set ENABLE_MACOS_CI --body true    # once a runner is available
```

They are off by default because the account that owns this repository cannot use GitHub-hosted
macOS runners — the jobs come back as `The configuration 'macos-14-arm64-us-default' is not
supported`. With the variable unset they report `skipped` instead of failing, so Linux CI stays
honest.
