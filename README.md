# ego-bridge

Use one machine's ego lite browser (Citro Labs) from agents on other machines.

This repository (`MCP_ego`) is a maintained fork/build of
[nguyenvanduocit/ego-bridge](https://github.com/nguyenvanduocit/ego-bridge);
the upstream MIT license is retained.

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

Download the Windows release zip from
[github.com/ljq29/MCP_ego/releases](https://github.com/ljq29/MCP_ego/releases),
or build it yourself with `cargo build --release --locked` (Rust 1.89 or newer).
Release archives contain `ego-bridge.exe` and `start-ego-bridge.bat` side by side.

Start it from a **normal, non-elevated** Windows session in any of these ways:

- Double-click `ego-bridge.exe` (no subcommand starts the interactive server).
- Run `start-ego-bridge.bat` from a normal terminal (a thin wrapper around
  `ego-bridge.exe serve`; it maps `--new-token` or `--rotate` to
  `--rotate-token` and builds with Cargo if no binary is found).
- Run `ego-bridge.exe serve` manually.

ego lite rejects elevated processes, so `ego-bridge.exe` and the launcher both
refuse to start from an elevated (Administrator) shell.

### Windows Terminal tab hand-off

On Windows, host startups (double-clicking `ego-bridge.exe` or running `serve`)
check once at process entry for a `WindowsTerminal.exe` process that started
**before** this process:

- Already inside a Windows Terminal tab (`WT_SESSION` set) or relaunched with
  the internal `--inside-wt-tab` marker: runs directly in that tab.
- An existing WT window predates this process: runs
  `wt -w last new-tab --title ego-bridge --inheritEnvironment ...` to open a new
  tab in the most recently used WT window running the same exe and arguments,
  then exits the original console.
- No Windows Terminal existed at process entry: runs in the current console
  and never moves itself later, even if WT is opened afterwards.

Client/utility subcommands (`token`, `connect`, `client`, `service`),
`--help`/`--version` and invocations named `ego-browser` never rehost. Set
`EGO_BRIDGE_NO_WT_TAB=1` to disable the hand-off, or `EGO_BRIDGE_WT_PATH` to
override the `wt.exe` path. The startup banner (with the MCP token) is printed
inside the new tab, and by default no browser is opened (`open_browser: false`).

On first run, `ego-bridge.exe` creates `config.yaml` next to the executable from
a commented template. Everything `serve` needs lives there: the bind address,
ego-browser path, timeouts, size limits, `home`, `token_scope` and the bearer
`token`. If `token` is empty, a random token is generated, written back into
`config.yaml` in plaintext **with all comments preserved**, and registered as
the fixed `config-agent` client in `tokens.json` using `token_scope` (default
`execute`; only the SHA-256 hash is stored in `tokens.json`). Later starts reuse
the same token from `config.yaml`. Pass `--rotate-token` (or run
`start-ego-bridge.bat --new-token` / `--rotate`) to generate a new token and
rewrite `config.yaml`.

Precedence is **CLI flags / clap environment variables > `config.yaml` >
built-in defaults**. Pass `--config <path>` or set `EGO_BRIDGE_CONFIG` to use a
different config file; by default it is `config.yaml` next to the executable.
Server data (`tokens.json`, `runs/`, `artifacts/`, `audit.jsonl`) defaults to
the directory containing `config.yaml` (normally next to the executable) unless
`EGO_BRIDGE_HOME` is set or `home` is configured in `config.yaml` (relative
`home` values resolve against the config file's directory).

Once the server is accepting connections it prints a startup summary to the
console: config file path, home directory, listen address with a network
exposure warning, local Setup/MCP/Docs/OpenAPI URLs (plus a candidate LAN IPv4
URL when listening on `0.0.0.0`), the `MCP token (<scope>):` value and its
plaintext location in `config.yaml`. It also opens `/setup#token=...` in the
default browser when `open_browser` is true (`false` by default). Set
`open_browser: true` in `config.yaml` or pass `--open-browser` to enable it;
`EGO_BRIDGE_NO_BROWSER=1` and `--open-browser false` also suppress it. The fragment is read only by the page and removed from
the address bar. Press Ctrl+C to stop gracefully; normal exit keeps the token,
so saved MCP configurations keep working.

> **Token exposure (read this):** unlike `tokens.json`, which stores only
> SHA-256 hashes, `config.yaml` now contains a **plaintext bearer token**.
> Anyone who can read `config.yaml` (or the console output) can run commands on
> this PC as your user when `token_scope` is `execute` (or `admin`); with
> `readonly` they can still read runs, output and artifacts. Keep the folder
> private (do not commit or share `config.yaml`), consider `token_scope:
> readonly` where execution is not needed, and run with `--rotate-token` (or
> delete the `token` value) if it leaks. A token is still a shell on the host:
> treat it like an SSH private key.

> **Network exposure:** the default `0.0.0.0:8787` binds every IPv4 interface.
> A token is equivalent to command execution on this PC, so any network that can
> route here may run code as your user. Candidate LAN URLs printed by the server
> are not a promise of reachability: firewall rules, Windows network profiles
> and Tailscale/tunnel configuration are your responsibility. Set `listen:
> "127.0.0.1:8787"` in `config.yaml`, `EGO_BRIDGE_LISTEN=127.0.0.1:8787`, or
> `--listen 127.0.0.1:8787` for a loopback-only listener.

## Manual start

Build once (Rust 1.89 or newer):

```sh
cargo build --release --locked
```

Start the server (creates `config.yaml` next to the executable and provisions
the `config-agent` token on first run):

```sh
./target/release/ego-bridge serve
# or simply:
./target/release/ego-bridge
```

Additional named clients can still be created with
`ego-bridge token add my-agent`; the `token` subcommands use the same
config.yaml/home resolution as the server so they share `tokens.json`.

On Windows use `ego-bridge.exe` (double-click or `ego-bridge.exe serve`) and a
normal, non-elevated interactive terminal. The default listen address is
**`0.0.0.0:8787`**, which binds every IPv4 interface. A token is equivalent to
command execution on the host, so treat the default as LAN/VPN-reachable unless
a firewall says otherwise. Pass `--listen 127.0.0.1:8787` (or set it in
`config.yaml`) to keep it loopback-only, and expose that with a tunnel
(Tailscale, Cloudflare Tunnel, SSH forwarding) when you need remote access
without opening a LAN port.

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

Only SHA-256 digests are stored in `tokens.json`. The `config-agent` token is
stored in plaintext in `config.yaml` next to the executable; `tokens.json` keeps
only its digest. Revocation takes effect on the next request. MCP requires
`execute`; Setup settings require `admin`.

Security defaults and boundaries:

- The default listen address is `0.0.0.0:8787` (all IPv4 interfaces). Pass
  `--listen 127.0.0.1:8787`, set `listen` in `config.yaml`, or set
  `settings.json` to keep it loopback-only.
- `config.yaml` stores the bearer token in plaintext and grants access
  according to `token_scope` (default `execute` = command execution as your
  user). Keep the file private and rotate with `--rotate-token` if it leaks.
- Binding an address does not configure a firewall: reachability and the
  Windows network profile/Tailscale ACLs are the operator's responsibility.
- MCP Host allow-list validation is disabled, so any valid hostname or IP
  authority can connect. Authentication is still required; use a firewall,
  private network or tunnel to control reachability.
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
- `start-ego-bridge.bat` now runs `ego-bridge.exe serve` in the foreground;
  the exe prints the token, opens the browser and writes the token to
  `config.yaml`. Anyone who can read `config.yaml` or the console can use the
  token. `--new-token` / `--rotate` map to `--rotate-token`.

## Host setup (macOS, LaunchAgent)

```sh
ego-bridge token add pod-a
ego-bridge service install
```

The LaunchAgent must run in the logged-in Aqua session because ego-browser
reaches ego lite over Mach IPC. `service install` uses the same default
`0.0.0.0:8787` (or the resolved value from `config.yaml`); when you reach this
Mac through Tailscale or another tunnel, pass `--listen 127.0.0.1:8787` to keep
the listener off the LAN. `service install` passes the resolved settings as
explicit flags, loads `config.yaml`, resolves `home` the same way as `serve`
and appends `--open-browser false` (unless you explicitly override it) so
background restarts never open a browser. `service install` is macOS-only.

## Operations

Server data defaults to the directory containing `config.yaml` (normally next
to `ego-bridge.exe`), not `%USERPROFILE%\.config\ego-bridge`. The `home` key in
`config.yaml` (relative values resolve against the config file's directory) or
`EGO_BRIDGE_HOME` overrides it. Client-only state (`client.json` used by
`connect`/`client`) still defaults to `~/.config/ego-bridge`
(`%USERPROFILE%\.config\ego-bridge` on Windows), also overridable with
`EGO_BRIDGE_HOME`:

| File | Purpose |
|---|---|
| `config.yaml` | serve settings, `token_scope`, `home` and the plaintext bearer `token` (next to the executable unless `--config`/`EGO_BRIDGE_CONFIG` is set) |
| `tokens.json` | client names, scopes and token SHA-256 digests |
| `audit.jsonl` | one JSON record per execution; rotated by size |
| `settings.json` | legacy persisted listen address, used only when neither CLI nor `config.yaml` sets `listen` |
| `runs/` | per-run workspaces/mirrors; deleted after each run and on start |
| `artifacts/` | uploaded and produced artifacts with metadata |
| `serve.log` | LaunchAgent stdout/stderr |
| `client.json` | client URL and token |

Useful commands:

```sh
ego-bridge token list
ego-bridge token revoke pod-a
tail -f "<home>/audit.jsonl"
curl -s http://127.0.0.1:8787/healthz
```

### `serve` options

Every `serve` flag except `--rotate-token` (CLI-only) has a matching
snake_case key in `config.yaml` (for example `--open-browser` maps to
`open_browser`):
`listen`, `ego_browser`, `allow_query_token`, `cors_origins`,
`max_concurrent_runs`, `max_queued_runs`, `default_timeout`, `max_timeout`,
`max_request_mib`, `max_output_mib`, `max_artifact_mib`,
`max_artifact_store_mib`, `artifact_ttl`, `max_stream_mib`,
`event_buffer_kib`, `audit_script_body`, `max_audit_mib`, `home`, `token`,
`token_scope` and `open_browser`. Precedence is CLI flags / clap environment
variables > `config.yaml` > built-in defaults. Select another file with
`--config <path>` or `EGO_BRIDGE_CONFIG`.

| Flag | Default | Notes |
|---|---|---|
| `--listen` | `0.0.0.0:8787` | overrides `config.yaml` and `settings.json`; also `EGO_BRIDGE_LISTEN`. Binds every IPv4 interface by default |
| `--ego-browser` | `config.yaml`, PATH, then the per-user ego lite CLI | also `EGO_BROWSER_BIN` |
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
| `--rotate-token` | `false` | force a new random token and rewrite `config.yaml` |
| `--open-browser` | `config.yaml` `open_browser` | open `/setup#token=...` once ready; `EGO_BRIDGE_NO_BROWSER=1` suppresses |
| `--config` | `config.yaml` next to the exe | also `EGO_BRIDGE_CONFIG`; applies to `serve` and `token` subcommands |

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
