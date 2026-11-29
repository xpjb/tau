# Antigravity CLI backend

Antigravity is an opt-in backend on the Tau daemon. It runs `agy acp` over
stdio; existing Tau clients work without a protocol change.

1. Install [Antigravity CLI](https://antigravity.google/docs/getting-started?tab=cli)
   on the daemon host (`agy` 1.5.18+ with `agy acp`).
2. Sign in on that host with `/absolute/path/to/agy acp --login`. To isolate the
   CLI profile, set `TAU_ANTIGRAVITY_HOME` to a private absolute directory owned
   by the daemon user and pass it as `HOME` during initial sign-in. Tau passes
   `--gemini-dir <TAU_ANTIGRAVITY_HOME>/.gemini` to `agy acp`.
3. Set `TAU_ANTIGRAVITY_BIN=/absolute/path/to/agy` in the daemon environment
   (`/etc/tau2-beta.env` for Tau Beta) and restart the daemon.
4. Select `antigravity/default` or a discovered `antigravity/<model>` entry.
   Discovered models and context windows persist in `antigravity-catalog.json`.

Antigravity runs its own tools in `TAU_CWD`. By default Tau runs `agy acp` with
`--sandbox`, isolated `HOME`, and rejects ACP permission requests. Set
`TAU_ANTIGRAVITY_HOST_TOOLS=1` to run with `--dangerously-skip-permissions`,
preserving the daemon's real `HOME` and standard shell/toolchain environment
variables while stripping Tau/provider secrets.

Tau lazy-starts one persistent `agy acp` worker per active Antigravity chat and
reuses it across consecutive turns until model/thinking/settings change, abort,
idle sleep, close, or shutdown. Custom Tau system and project instructions are
sent via ACP `_meta.antigravity.systemPrompt.append`, and Tau exposes its
`send_file` delivery tool over an authenticated loopback MCP endpoint in
`mcpServers`. Context usage (`used` and `size`) is reported through
`ContextUsage`, and read-only Antigravity plan and quota windows are served
through `GetCodexUsage` with `provider: "antigravity"`.
