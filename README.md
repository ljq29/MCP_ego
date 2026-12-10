# ego-bridge

Use one machine's ego lite browser (Citro Labs) from agents on other machines.

ego-bridge is an independent project, not affiliated with or endorsed by Citro Labs.

ego lite runs on one Mac or Windows PC. Its `ego-browser` command talks to the app over
local IPC, which only works on that machine. `ego-bridge` puts an authenticated
MCP server (Streamable HTTP) and a versioned REST API in front of it, and ships a
drop-in `ego-browser` client for other machines.

```
 other machine                                      host Mac/Windows (ego lite)
┌───────────────────────────┐                    ┌──────────────────────────────────┐
│ agent / curl / SDK        │  HTTPS + token     │ ego-bridge serve                 │
│  ├ MCP  ──────────────────┼──── /mcp ─────────▶│  ├ RunManager / Executor         │
│  ├ REST ──────────────────┼──── /v1  ─────────▶│  ├ per-run workspace or mirror   │
│  └ ego-browser (client) ──┼──── MCP ──────────▶│  └ ego-browser ── local IPC ───▶ │ ego lite
└───────────────────────────┘                    └──────────────────────────────────┘
```

Two interfaces share one execution core:

- **MCP** at `/mcp` keeps the ego-browser agent workflow unchanged.
- **REST** at `/v1` adds asynchronous runs, SSE output, artifacts and OpenAPI.
- **Setup** at `/setup`, **docs** at `/docs`, **schema** at `/openapi.json`.

The full REST reference, examples and limits are in
[docs/http-api.md](docs/http-api.md).

## Quick start on Windows (recommended)

Run `start-ego-bridge.bat` from a **normal, non-elevated** terminal in the folder
that contains the project or installed binary:

```bat
start-ego-bridge.bat
```

Windows release archives include `start-ego-bridge.bat` next to the binary.

The script:

1. Refuses an elevated terminal (ego lite rejects an elevated `ego-browser`).
2. Uses `target\release\ego-bridge.exe`, then `ego-bridge.exe` on `PATH`.
3. If neither exists, runs `cargo build --release --locked` when Cargo is
   available, otherwise exits with a clear error.
4. Uses `EGO_BRIDGE_LISTEN` when set. Otherwise it reads the same
   `settings.json` as `serve` (falling back to `0.0.0.0:8787`) for the health
   check and printed URLs; it does not pass a `--listen` override. The health
   check, browser launch and "This PC" URLs always use `127.0.0.1` when the
   bind is `0.0.0.0`.
5. Creates a persistent `start-bat-agent` token with **execute** scope when that
   name does not exist. The plaintext is encrypted with Windows DPAPI for the
   current user and saved as `start-bat-agent.token.dpapi` in the bridge home
   (`%USERPROFILE%\.config\ego-bridge`, or `EGO_BRIDGE_HOME`). It never creates
   an admin token, and only the token hash is stored in `tokens.json`.
6. On every start it decrypts the DPAPI file and prints the current token as
   `MCP token (execute):`, then opens `…/setup#token=...`. The fragment is read
   only by the page and removed from the address bar. After the health check it
   calls `GET /v1/capabilities` with the token: only an explicit 401/403
   revokes and recreates the fixed `start-bat-agent` token and rewrites the
   DPAPI file. Network errors and 5xx responses never rotate it. If a token
   with that name exists but no DPAPI file does (an older launcher), it revokes
   that single name, creates and saves a new token, and tells you to update old
   MCP configurations.
7. Prints the bind address, the Setup/docs/MCP/OpenAPI URLs for this PC, and
   these numbered steps: open Setup → copy the Kimi Code or generic MCP JSON →
   add it to the agent's MCP configuration → reload the agent. When the bind is
   `0.0.0.0`, it also enumerates active, Preferred, non-loopback IPv4 addresses
   (excluding 169.254/16), labels them by `InterfaceAlias`, removes duplicates
   and prints a Setup and `/mcp` URL for each. Those are candidate addresses
   only: firewall and routing decide whether a remote agent can reach them, and
   a remote agent must never use `127.0.0.1` to reach this PC.
8. Stays in the foreground. Press Ctrl+C to stop gracefully; closing the
   window attempts a graceful `ctrl_close` shutdown, but Windows may terminate a
   console process after its short close timeout, so treat window close as a
   best-effort/hard stop. No normal-exit revoke happens, so saved MCP configurations keep
   working. `EGO_BRIDGE_NO_BROWSER=1` suppresses the browser launch for
   automation; the token is still printed in the console, so it is available
   without a browser.

> **Token exposure:** the launcher prints the execute token on every start, and
> the token is equivalent to command execution as your user. Anyone who can
> read this console, its scrollback, or a saved session log can run commands on
> this PC. Use `--new-token` if the console was captured or shared.

> **Network exposure:** the default `0.0.0.0:8787` binds every IPv4 interface.
> A token is equivalent to command execution on this PC, so any network that can
> route here may run code as your user. The candidate URLs printed by the
> launcher are not a promise of reachability: firewall rules, Windows network
> profiles and Tailscale/tunnel configuration are your responsibility. Set
> `EGO_BRIDGE_LISTEN=127.0.0.1:8787` (or pass `--listen 127.0.0.1:8787`) for a
> loopback-only listener.

## Manual start

Build once (Rust 1.89 or newer):

```sh
cargo build --release --locked
```

Create a token and start the server:

```sh
./target/release/ego-bridge token add my-agent
./target/release/ego-bridge serve
```

On Windows use `target\release\ego-bridge.exe` and a normal, non-elevated
interactive terminal. The default listen address is **`0.0.0.0:8787`**, which
binds every IPv4 interface. A token is equivalent to command execution on the
host, so treat the default as LAN/VPN-reachable unless a firewall says otherwise.
Pass `--listen 127.0.0.1:8787` to keep it loopback-only, and expose that with a
tunnel (Tailscale, Cloudflare Tunnel, SSH forwarding) when you need remote
access without opening a LAN port.

Open the Setup page locally; `0.0.0.0` is not a destination address:

```
http://127.0.0.1:8787/setup
```

The page fills a token only when the request is authenticated or when it is
opened with a fragment such as `/setup#token=...`. A fragment is never sent to
the server, and the page removes it from the address bar after reading it.
Query-string tokens remain opt-in and off by default.

## Workspace mode vs mirror mode

`workspace` is the default for REST and direct MCP `nodejs` calls. `mirror` is
the explicit compatibility mode used by the bundled `ego-browser` client.

| | `workspace` (default) | `mirror` (compatibility) |
|---|---|---|
| Working directory | Fresh empty directory per run | Host cwd; script paths map into a per-run mirror |
| Script paths | Relative paths, e.g. `out/shot.png` | Absolute POSIX caller paths, e.g. `/home/me/shot.png` |
| Inputs | Artifact uploaded to a relative target path | Files keyed by absolute caller path |
| Outputs | Only relative paths listed in `outputs` | Every changed file is returned |
| JavaScript injection | None: no preamble, no hooks, no SDK patching | Preamble maps `fs`, `Page`, `Download`, file chooser |
| Best for | API/SDK callers, isolation, predictable artifacts | Existing `ego-browser` scripts and the bundled client |

Workspace mode still executes the script with the host user's permissions. It
is not an OS sandbox; path validation only controls the paths accepted through
the API. Do not run untrusted scripts.

## MCP

MCP clients use `POST /mcp` (Streamable HTTP) with
`Authorization: Bearer <token>`. Tools:

- `skill` — the host's ego-browser guide.
- `help [topic]` — `ego-browser help`.
- `version` — ego lite, Chromium and Node versions.
- `nodejs` — run a script. Workspace mode by default; pass `mode: "mirror"` for
  absolute caller paths.

The bundled client (`ego-bridge client`, or the binary linked as `ego-browser`)
continues to use mirror mode explicitly, so existing scripts with absolute
paths keep working:

```sh
ego-bridge connect --url https://host.example.ts.net/mcp --token egb_…
ln -s "$(command -v ego-bridge)" ~/.local/bin/ego-browser
ego-browser nodejs -e 'await page.goto("https://example.com")'
```

Windows clients currently use POSIX caller paths for the drop-in mirror mode;
Windows client paths remain unsupported. Windows is fully supported as a host.

## REST API

All `/v1` endpoints require a bearer token. The main surface:

- `GET /v1/capabilities`
- `GET /v1/ego/version|skill|help`
- `POST /v1/runs`, `GET /v1/runs`, `GET /v1/runs/{id}`, `DELETE /v1/runs/{id}`
- `GET /v1/runs/{id}/events` (SSE, `Last-Event-ID`, disconnect cancellation)
- `POST/GET /v1/artifacts`, `GET/DELETE /v1/artifacts/{id}`,
  `GET /v1/artifacts/{id}/content`
- `GET /openapi.json`, `GET /docs`

A minimal run:

```sh
curl -sS -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"script":"console.log(\"hello\")","outputs":[]}' \
  http://127.0.0.1:8787/v1/runs
```

Follow it with `GET /v1/runs/{id}` or stream it with SSE. See
[docs/http-api.md](docs/http-api.md) for scopes, errors, pagination,
idempotency, artifacts, Python/JavaScript examples and every response field.

## Scopes and security

Tokens have one of three ordered scopes:

- `readonly` — read capabilities, ego metadata, runs, output and artifacts.
- `execute` — everything readonly plus create/cancel runs and manage artifacts.
  This is the default for new tokens.
- `admin` — everything execute plus `POST /setup/settings`.

```sh
ego-bridge token add agent-a                 # execute
ego-bridge token add dashboard --scope readonly
ego-bridge token add operator --scope admin
```

Only SHA-256 digests are stored in `tokens.json`. Revocation takes effect on the
next request. MCP requires `execute`; Setup settings require `admin`.

Security defaults and boundaries:

- The default listen address is `0.0.0.0:8787` (all IPv4 interfaces). Pass
  `--listen 127.0.0.1:8787` or set `settings.json` to keep it loopback-only.
- Binding an address does not configure a firewall: reachability and the
  Windows network profile/Tailscale ACLs are the operator's responsibility.
- Query-string tokens are off unless `--allow-query-token` is set; a query
  token carries the same scope as its normal bearer token and cannot escalate.
- CORS is off unless exact origins are configured with `--cors-origin`.
- Host-changing ego commands (`import`, `upgrade`) and `--sdk-path` are
  unreachable through the bridge.
- Run arguments are built from typed fields, and server names are validated.
- Per-run request, output, stream, timeout, concurrency and artifact limits
  apply.
- A run's entire process tree is terminated when it ends (Unix process group,
  Windows Job Object with `KILL_ON_JOB_CLOSE`), and server shutdown cancels
  queued and active runs.
- Audit records contain the script SHA-256 and size by default; the body is
  written only with `--audit-script-body`. The audit log rotates by size.
- A token is still a shell on the host: `nodejs` runs arbitrary Node.js code as
  your user. Treat tokens like SSH keys. The default binds all IPv4 interfaces,
  so only run it on networks you trust and keep a firewall or tailnet ACL in
  front of it.
- `start-ego-bridge.bat` saves the launcher token with CurrentUser DPAPI and
  prints it on every start. The encrypted file is only readable by the same
  Windows user on the same machine; the console output is not protected.

## Host setup (macOS, LaunchAgent)

```sh
ego-bridge token add pod-a
ego-bridge service install --allowed-host mac.your-tailnet.ts.net
```

The LaunchAgent must run in the logged-in Aqua session because ego-browser
reaches ego lite over Mach IPC. `service install` uses the same default
`0.0.0.0:8787`; when you reach this Mac through Tailscale or another tunnel,
pass `--listen 127.0.0.1:8787` to keep the listener off the LAN. Also pass the
public hostname with `--allowed-host` so the MCP transport accepts it.
`service install` is macOS-only.

## Operations

By default everything lives in `~/.config/ego-bridge`
(`%USERPROFILE%\.config\ego-bridge` on Windows), overridable with
`EGO_BRIDGE_HOME`:

| File | Purpose |
|---|---|
| `tokens.json` | client names, scopes and token digests |
| `audit.jsonl` | one JSON record per execution; rotated by size |
| `settings.json` | persisted listen address |
| `runs/` | per-run workspaces/mirrors; deleted after each run and on start |
| `artifacts/` | uploaded and produced artifacts with metadata |
| `serve.log` | LaunchAgent stdout/stderr |
| `client.json` | client URL and token |

Useful commands:

```sh
ego-bridge token list
ego-bridge token revoke pod-a
tail -f ~/.config/ego-bridge/audit.jsonl
curl -s http://127.0.0.1:8787/healthz
```

### `serve` options

| Flag | Default | Notes |
|---|---|---|
| `--listen` | `0.0.0.0:8787` | overrides `settings.json`; also `EGO_BRIDGE_LISTEN`. Binds every IPv4 interface by default |
| `--ego-browser` | PATH, then the per-user ego lite CLI | also `EGO_BROWSER_BIN` |
| `--allowed-host` | none | repeatable; MCP Host allow-list |
| `--allow-query-token` | `false` | accept `?token=…` when no Authorization header |
| `--cors-origin` | none | repeatable exact origin; CORS off when empty |
| `--max-concurrent-runs` | `4` | running scripts |
| `--max-queued-runs` | `64` | queued runs in addition to running slots |
| `--default-timeout` | `10m` | no explicit `timeout_ms` |
| `--max-timeout` | `60m` | cap for `timeout_ms` |
| `--max-request-mib` | `160` | JSON request body |
| `--max-output-mib` | `64` | total returned files per run |
| `--max-artifact-mib` | `64` | single uploaded/produced artifact |
| `--max-artifact-store-mib` | `1024` | total artifact store |
| `--artifact-ttl` | `7d` | unpinned artifact retention |
| `--max-stream-mib` | `16` | stdout/stderr kept per run |
| `--event-buffer-kib` | `4096` | per-run SSE replay buffer |
| `--audit-script-body` | `false` | write script bodies to audit log |
| `--max-audit-mib` | `16` | audit rotation size; three rotated files kept |

Run `ego-bridge serve --help` for the current list.

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

The test suite uses a fake `ego-browser` driven by Node 22.15+; it exercises
the bridge, workspace and mirror plumbing without requiring a live ego lite
installation. It is not a substitute for a live ego lite smoke test after an
upgrade. Design notes are in [docs/design.md](docs/design.md).

## License

MIT
