# Tau

Tau is a client-server agent harness written in Rust. The daemon (`taud`) runs on a remote host (typically over Tailscale) and owns sessions, SQLite state, file/attachment transfers, and model/agent execution. Native GPU-rendered clients run on Windows and Android over QUIC. Tailnet policy controls daemon reachability; Tau does not add a separate access token.

## Architecture

Rust workspace members live under `crates/`:

- `crates/daemon` — remote QUIC daemon (`taud`), SQLite session store, tool execution, and agent backends (OpenAI Codex, OpenRouter, and Antigravity ACP)
- `crates/frontend` — native Windows and Android UI client built on `chad`, `sanscale`, and `barkdown`
- `crates/net` — shared QUIC protocol messages, stream framing, and file-transfer types
- `crates/code-viewer` — syntax-highlighted repository file viewer

Windows launcher and installer crates live in a separate workspace at `crates/windows/Cargo.toml`.

## Build and test

Run from the repository root:

```sh
cargo build --locked --workspace
cargo nextest run --locked --workspace
```

Packaging entry points are `scripts/build-windows.sh`, `scripts/build-android.sh`, and `scripts/deploy-daemon.sh`. Release-script tests run with `python3 tests/release.py`.

Each crate keeps integration tests at the top level of `tests/` and private unit tests in `tests/unit/` via test-only `#[path]` modules.

## Documentation

- [Release process](docs/release.md) — client builds (Windows, Android) and separate daemon deployment
- [Codex sign-in](docs/codex-signin.md) and [reasoning recovery](docs/codex-reasoning-recovery.md)
- [Antigravity CLI](docs/antigravity.md) — daemon ACP backend setup
- [Bash launcher](docs/bash-launcher.md) — tool script execution with independent stdin
- [Desktop telemetry](docs/telemetry.md)
