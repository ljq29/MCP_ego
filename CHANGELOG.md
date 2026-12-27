# Changelog

## v0.4.0

### Added

- **Windows Terminal tab hand-off** (adapted from `MCP_XianYu`): on Windows,
  starting `ego-bridge` with no subcommand or `serve` when not already inside a
  Windows Terminal (`WT_SESSION` unset, no `--inside-wt-tab` marker) checks for
  `WindowsTerminal.exe` processes that started before this process. If one
  exists, it runs `wt -w last new-tab --title ego-bridge --inheritEnvironment`
  to open a new tab in the most recently used WT window running the same exe,
  then exits the original console. Subcommands (`token`, `connect`, `client`,
  `service`), `--help`/`--version` and `ego-browser` invocations never rehost.
  Set `EGO_BRIDGE_NO_WT_TAB=1` to disable; `EGO_BRIDGE_WT_PATH` overrides the
  `wt.exe` path.

## v0.3.2

### Changed

- Browser auto-open is now **off by default**: the generated `config.yaml`
  template uses `open_browser: false` and a missing `open_browser` key defaults
  to `false`. Set `open_browser: true` in `config.yaml` or pass `--open-browser`
  to open `/setup#token=...` automatically. Existing `config.yaml` files keep
  their current value.

## v0.3.1

### Added

- **Standalone Windows exe**: MSVC C runtime is statically linked (`+crt-static`), so `ego-bridge.exe` runs on Windows PCs without Visual C++ Redistributable (`VCRUNTIME140.dll`) installed.

- **`config.yaml` next to the executable**: on first run a fully commented
  template is created (atomically, owner-only on Unix) holding every `serve`
  setting plus `token`, `token_scope`, `home` and `open_browser`. Comments
  survive token write-back via `yaml-edit`. Select another file with
  `--config <path>` or `EGO_BRIDGE_CONFIG`. Precedence is CLI flags / clap
  environment variables > `config.yaml` > built-in defaults. `--rotate-token`
  forces a new random token that replaces the one stored in `config.yaml`.
- **Double-click / no-subcommand interactive serve**: running `ego-bridge`
  without a subcommand starts the server with built-in defaults (overridden by
  `config.yaml`). On startup it auto-provisions a plaintext `token` into
  `config.yaml` (preserving comments) and upserts it into `tokens.json` as the
  fixed `config-agent` client under `token_scope` (default `execute`), reuses
  that token across restarts, refuses elevated Windows sessions (ego lite
  rejects them), probes the listen address to detect an already-running server,
  prints a startup summary (config path, home, listen warning, Setup/MCP/Docs/
  OpenAPI URLs, `MCP token`) and opens `/setup#token=...` in the default
  browser (`open_browser` / `--open-browser` / `EGO_BRIDGE_NO_BROWSER`).
- **Workspace mode** as the default for REST and direct MCP `nodejs` calls.
  Each run gets a fresh working directory, inputs are uploaded to relative
  paths, outputs are a relative whitelist, and no JavaScript preamble, loader or
  SDK hook is injected. The official `ego-browser` CLI is still the only
  executor.
- **Versioned HTTP API** at `/v1`: capabilities, ego metadata commands,
  asynchronous runs, pagination and status filters, cancellation, SSE output,
  artifact upload/list/metadata/download/delete, idempotency keys and unified
  structured errors with request IDs.
- **SSE run events** with `Last-Event-ID` replay, bounded per-run event buffers,
  heartbeats, synthetic `reset` after buffer loss, and optional
  `cancel_on_disconnect` cancellation.
- **Artifact store** with opaque IDs, streamed uploads, SHA-256 metadata,
  per-file/total/TTL limits, pinned run inputs, and safe temporary-directory
  cleanup.
- **Scopes**: `readonly`, `execute` and `admin`; `execute` is the default for new
  tokens, existing token files without a scope migrate to `execute`, and
  `/setup/settings` requires `admin`.
- **OpenAPI 3.1** at `/openapi.json` and a self-contained documentation UI at
  `/docs`.
- **Windows launcher** `start-ego-bridge.bat`: non-elevated check, release
  binary discovery/build fallback, `EGO_BRIDGE_LISTEN`/`settings.json`
  resolution, persistent `start-bat-agent` execute token encrypted with
  CurrentUser DPAPI and printed on every start, `/setup#token=...` auto-fill,
  `/healthz` wait, `/v1/capabilities` token verification with 401/403-only
  rotation, Setup/docs/MCP URLs and numbered connection steps. For a `0.0.0.0`
  bind it also lists active, Preferred, non-loopback IPv4 addresses by
  interface as candidate network URLs, with local `127.0.0.1` URLs for this PC
  and an explicit firewall/routing warning. It never creates an admin token by
  default and does not revoke the agent token on normal exit.
- **Documentation**: `docs/http-api.md`, plus updated README, design notes and
  Setup page guidance for Kimi Code and generic MCP JSON.
- **Windows CI and release target** (`x86_64-pc-windows-msvc`).
- Cross-platform integration tests with a Node-based fake `ego-browser`.

### Changed

- Server data `home` now defaults to the directory containing `config.yaml`
  (normally next to the executable) instead of `~/.config/ego-bridge` /
  `%USERPROFILE%\.config\ego-bridge`; override with `home` in `config.yaml` or
  `EGO_BRIDGE_HOME`.
- `token` CLI subcommands (`add`/`list`/`revoke`) use the same server home
  resolution as `serve` (and load `config.yaml`), so they share `tokens.json`.
  Client-only `connect`/`client` keep the previous client home resolution.
- `start-ego-bridge.bat` is simplified to a thin wrapper around
  `ego-bridge serve`: token provisioning, startup banner, browser launch and
  graceful shutdown are handled by the executable. It also looks for
  `ego-bridge.exe` beside the script (release zip layout) and maps
  `--new-token`/`--rotate` to `--rotate-token`.
- MCP Host allow-list validation is disabled so LAN IP addresses, tunnel
  hostnames and reverse-proxy authorities work without `--allowed-host` or
  `EGO_BRIDGE_ALLOWED_HOSTS`. Bearer-token authentication remains required.
- The default listen address is **`0.0.0.0:8787`** (all IPv4 interfaces). A
  token grants command execution on the host, so only use the default on
  networks you trust and keep a firewall, private network, or tunnel in front
  of it. Pass `--listen 127.0.0.1:8787` for a loopback-only listener. Binding
  an address does not change firewall rules.
- The bundled `ego-browser` client explicitly selects `mode: "mirror"`; direct
  MCP clients default to workspace mode and must opt into mirror for absolute
  caller paths.
- Setup page snippets can be filled locally from `#token=...`; the fragment is
  not sent to the server and is removed from the address bar.
- `/setup` now shows separate Kimi Code and generic MCP JSON, HTTP API links and
  numbered setup steps.
- Audit records use the script SHA-256 and size by default; script bodies are
  written only with `--audit-script-body`. The audit log rotates by size.
- CORS is off by default and accepts only explicit origins.
- Run output streaming is available through REST SSE; MCP still returns output
  when a call completes.
- Windows uses a Job Object with `KILL_ON_JOB_CLOSE` so detached descendants are
  killed after a normal run, not only on timeout/cancel.
- Graceful shutdown cancels queued and active runs, closes event logs and waits
  for admission/pins to be released.
- Artifact lookups/listings prune expired TTL entries; downloads stream with a
  concurrency limit; artifact list omits `next_cursor` when absent.
- `has_static_imports` is now a lexer that skips comments, strings, template text
  and regex literals; dynamic `import()`/`import.meta` are not static.
- SSE late joiners get `reset` even when resuming from `0` after buffer wrap.
- CORS/allow-list docs and OpenAPI reflect the actual behavior; unknown request
  fields are rejected for run/settings JSON.

### Security

- `config.yaml` stores the `config-agent` bearer token in plaintext (default
  `token_scope` is `execute`, i.e. command execution as the host user), and the
  startup summary prints it in the console. Anyone who can read `config.yaml`,
  scrollback or session logs holds the token; keep the folder private, prefer
  `token_scope: readonly` where execution is not needed, and rotate with
  `--rotate-token` (or `--new-token`/`--rotate` with the launcher) if it leaks.
  `tokens.json` still stores only SHA-256 digests.
- The default bind is all IPv4 interfaces. The Setup page shows a network
  exposure warning for any non-loopback configured listen address, and the
  Windows launcher labels enumerated addresses as candidates rather than
  guarantees; firewall/network-profile/tunnel configuration remains the
  operator's responsibility.
- Workspace input/output paths reject absolute paths, `..`, drive/UNC prefixes,
  backslashes, control characters, Windows device names and symlink escapes.
- Query-string tokens remain opt-in and cannot widen a token's scope.
- Run input artifacts are pinned and cannot be deleted or evicted while a run
  is queued or active.
- Slow SSE clients are isolated by bounded channels and event buffers; they do
  not block process output readers.

### Notes

- Live ego lite verification was not repeated as part of this change. Automated
  tests use a fake `ego-browser` running scripts in Node.
- `README.md`, `docs/design.md` and `docs/http-api.md` describe the current
  code; `CHANGELOG.md` intentionally does not claim live ego integration.

## v0.2.0

- Scripts with static `import`/`export` now get mapped file paths too:
  `import { writeFileSync } from "node:fs"` previously reached the host's real
  filesystem.
- A hashbang line and a leading `"use strict"` directive keep working.
- Stopping the client (Ctrl-C, lost connection) cancels the run on the host.
  The MCP endpoint is now stateless.
- Every process a run started is killed when it ends (with `killpg`, no
  external `kill`), so a background process can no longer hang a run.
- Output files are size-checked before being read; a run slot is taken before
  input files are written; `timeout_ms: 0` is rejected; time-limit messages
  show the exact limit.
- `service install` pins `EGO_BRIDGE_HOME` in the LaunchAgent, so the service
  reads the same tokens as the CLI that installed it.

## v0.1.0

First release.

- `ego-bridge serve`: MCP server over Streamable HTTP with per-client bearer
  tokens, a Host allow-list, an audit log, concurrency, time and size limits.
- Tools mirror the ego-browser CLI: `skill`, `help`, `version`, `nodejs`.
- Drop-in `ego-browser` client (link the binary as `ego-browser`) with the same
  command line, streams and exit codes.
- Transparent file mirroring: absolute paths in scripts refer to the client's
  filesystem for `node:fs`, screenshots, uploads, file choosers, downloads and
  `fetch` `saveAs`.
- `ego-bridge service install` runs the server as a macOS LaunchAgent in the
  GUI session.
