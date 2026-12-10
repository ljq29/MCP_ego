# ego-bridge design

## Intent

ego lite runs on one Mac or Windows PC, and its `ego-browser` CLI reaches the
app over local IPC, which cannot leave that machine. Agents on other machines,
often on other networks, should be able to use that browser without a second
integration.

ego-bridge is one authenticated host process with two front doors:

- MCP Streamable HTTP at `/mcp`, preserving the ego-browser agent workflow.
- A versioned HTTP API at `/v1`, for asynchronous runs, SSE output and artifacts.

Both use the same execution core, limits and artifact store.

## Goals

- One authenticated host endpoint reachable over HTTPS.
- Existing ego-browser skill and command line keep working through MCP.
- A pure adapter mode that runs the official CLI in a fresh working directory
  without injecting JavaScript.
- A compatibility mode for existing absolute-path scripts.
- Per-client tokens with meaningful scopes and immediate revocation.
- Predictable run lifecycle, cancellation, timeouts and bounded memory.
- A complete, documented REST surface with OpenAPI 3.1.

## Non-goals

- Isolation between clients. A token is a shell on the host.
- Reaching the caller's `localhost` from the host browser.
- OAuth sign-in for web MCP clients (bearer tokens only).
- An OS sandbox for workspace scripts. Workspace mode restricts paths accepted
  through the API; it does not restrict what the script does with the host
  user's permissions.

## Shape

One Rust binary, `ego-bridge`:

- `serve`: axum HTTP server with:
  - `/mcp` (rmcp Streamable HTTP),
  - `/v1` REST,
  - `/setup`, `/docs`, `/openapi.json`, `/healthz`.
- `token`: create/list/revoke bearer tokens and their scopes.
- `client`: the drop-in `ego-browser` client, also selected when argv[0] is
  `ego-browser`.
- `service`: macOS LaunchAgent install/uninstall.

`RunManager` owns runs and the concurrency semaphore. `Executor` owns the
`ego-browser` process launch, timeout/cancellation and output caps. REST and
MCP never duplicate this logic:

- REST `POST /v1/runs` creates a retained `Run` and spawns a task.
- MCP `nodejs` calls `RunManager::execute_once` and returns the result directly.
- MCP `skill`/`help`/`version` call `RunManager::run_command`.

## Workspace mode (default)

Workspace mode is a pure adapter around the official CLI:

1. Create `<home>/runs/<id>/workspace`.
2. Write caller inputs to validated relative paths under that directory.
3. Run `ego-browser nodejs` with `current_dir = workspace`.
4. Pass the script on stdin unchanged. No preamble, loader, module file or SDK
   patch is added. Scripts with static imports are run with
   `--input-type=module`.
5. Walk only the declared relative `outputs` (files or directories), without
   following symlinks, within per-file and total caps.
6. Return the collected bytes as artifacts and delete the run directory.

Path rules apply to API inputs and outputs:

- relative only;
- no `..`, absolute paths, drive prefixes, UNC paths or backslashes;
- no control characters or Windows device names;
- no parent symlink components;
- output traversal does not follow symlinks.

The script itself can still use absolute host paths (for example to write a
debug file); that is a property of running code as the host user, not something
workspace mode can sandbox without OS-level isolation.

## Mirror mode (explicit compatibility)

The bundled `ego-browser` client explicitly sends `mode: "mirror"`. The server
creates `runs/<id>/fs/` and maps caller path `/a/b` to
`runs/<id>/fs/a/b`.

1. The client scans the script for absolute POSIX path literals and uploads
   existing files, creates existing directories, and creates parents of paths
   that do not exist yet.
2. The host prepends a synchronous preamble loader to stdin:
   `process.getBuiltinModule("node:module").createRequire("/")("<preamble>");`
   - Not `--sdk-path`: that flag replaces ego's own SDK.
   - Not `await import()`: top-level await changes `--print` semantics.
   - The loader stays on line 1, after an optional hashbang and a leading
     `"use strict"`.
   - Static imports are linked before any statement runs, so such a script is
     written to `runs/<id>/script.mjs` (`.mts` for `--strip-types`) and stdin
     becomes `<loader>await import("<file url>");`.
3. `preamble.mjs`:
   - `module.registerHooks` redirects `fs`/`fs/promises` imports made by the
     caller's script to path-mapping wrappers.
   - Patches `Page`, `FileChooser` and `Download` methods that take paths.
   - Maps reported paths and errors back to caller paths.
4. After the run, every new or changed file (SHA-256 compared with uploads) is
   returned within the output cap, then the run directory is deleted.

The preamble is only used in this explicit compatibility mode. It writes
nothing into the ego lite installation directory.

## Run lifecycle

- `max_concurrent_runs` controls running scripts; `max_queued_runs` controls
  additional queued runs. Admission is checked before pinning inputs.
- A queued run becomes `running` after acquiring a semaphore permit.
- `ego-browser` is the leader of its own process group on Unix, or a process
  tree on Windows. Exit, timeout and cancellation kill the group/tree with
  `killpg` or `taskkill /T /F`.
- Windows assigns the spawn to a Job Object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; closing/terminating the job kills
  descendants that detached, including after a normal leader exit. Unix uses
  the process group. There is a narrow race between `spawn` and the immediate
  `AssignProcessToJobObject`: a descendant created in that window could escape
  the job. Closing it completely would require custom `CreateProcess` with
  `PROC_THREAD_ATTRIBUTE_JOB_LIST`; the immediate assign covers normal
  `ego-browser` startup and is documented as a residual limitation.
- After the leader ends, output is drained for at most two seconds for
  processes that left the group, then readers are aborted.
- Timeout produces exit code 124 and status `timed_out`.
- Cancellation produces exit code 130 and status `cancelled`.
- stdout/stderr are capped per stream; artifacts are capped per file and total.
- A run task always removes its workspace/mirror directory, including on errors,
  with a short retry for Windows directory-handle release.
- A run-task guard releases admission and input pins even if the task panics or
  is aborted; it closes the event log with a failed/cancelled terminal state.
- Graceful shutdown stops admission, cancels queued and active runs, and waits
  for admission permits and artifact pins to be released.

## REST API

The REST surface is versioned under `/v1`:

- `GET /v1/capabilities`
- `GET /v1/ego/version|skill|help`
- `POST/GET /v1/runs`, `GET/DELETE /v1/runs/{id}`
- `GET /v1/runs/{id}/events`
- `POST/GET /v1/artifacts`, `GET/DELETE /v1/artifacts/{id}`,
  `GET /v1/artifacts/{id}/content`
- `GET /openapi.json`, `GET /docs`

All errors use one JSON envelope with a stable code, message, request ID and
optional details. `X-Request-Id` is returned on every response; 404 and 405
also use the envelope.

Pagination uses `limit` plus an opaque `next_cursor`. Idempotency is scoped to
the token name; the same key and request returns the original run, a different
request returns 409.

## SSE and backpressure

A run has a bounded event log and each SSE client gets a bounded channel.

- Output chunks are pushed synchronously into the event log by the process
  readers. The log drops oldest events when over its byte cap, so a slow client
  cannot block process output.
- A forwarding task sends events to the SSE channel. If the client falls behind,
  the channel applies backpressure only to that forwarding task.
- `Last-Event-ID` (or `last_event_id`) resumes after a sequence. If the
  requested sequence was dropped, a synthetic `reset` event reports the
  earliest retained sequence. A fresh client starting at `0` also gets `reset`
  when the buffer has already wrapped; dropped prefixes are never silent.
- SSE comments are written every second and `KeepAlive` also runs. The write
  lets the server notice a disconnected client even when the run produces no
  output.
- `cancel_on_disconnect=true` holds a guard whose drop cancels the run. It
  requires `execute` scope; a plain SSE observation requires `readonly`.

## Artifact store

Artifacts are opaque IDs (`art_<random>`), not caller paths.

- Layout: `<home>/artifacts/<id>/data` plus `meta.json`.
- Uploads are streamed to a temporary directory, hashed incrementally, then
  atomically renamed. Aborted uploads are removed; startup removes stale
  `.tmp-*` directories.
- Limits: per-file, total store capacity and TTL. Unpinned artifacts are
  evicted oldest first when space is needed; expired artifacts are pruned.
- Inputs used by a queued or running run are pinned from submission until the
  terminal state. Deletion/eviction of pinned artifacts is refused.
- Run outputs are published at completion and are not pinned; they follow the
  normal TTL/capacity policy.
- An upload semaphore bounds concurrent temporary uploads. Downloads stream
  through `ReaderStream` and hold a separate download permit until the response
  body is dropped, so large artifacts are not buffered in memory and concurrent
  downloads are bounded.
- Expired unpinned artifacts are pruned on lookups/list and by a periodic
  cleaner, not only when making room.
- Artifact names are sanitized metadata. Run outputs keep their relative path
  (`out/result.txt`) as a display name; the name is never used as a filesystem
  path.

## Authentication, scopes and setup

Tokens are random `egb_` values; only SHA-256 digests are stored. The token file
is re-read per request, so revocation is immediate. A missing `scope` in an old
`tokens.json` migrates to `execute`.

Scopes are ordered:

- `readonly`: read capabilities, ego metadata, runs/events, artifacts.
- `execute`: readonly plus create/cancel runs, artifact mutations, MCP.
- `admin`: execute plus `POST /setup/settings`.

`/setup` is unauthenticated HTML because it reveals no credential. It shows:

- the request-derived MCP URL,
- Kimi Code JSON with `deferred`,
- generic MCP JSON,
- numbered connection steps,
- links to `/docs` and `/openapi.json`,
- an admin-only settings form.

A token can be pasted into the page or supplied as `/setup#token=...`. The
fragment is read only by the browser, used to fill snippets locally, and then
removed from the address bar with `history.replaceState`. It is never sent to
the server or persisted. Server-side snippets include the token when the setup
request itself is authenticated by header or an explicitly enabled query token.

Query-string API tokens remain opt-in. An Authorization header always takes
precedence; a present but invalid header never falls back to the query string;
duplicate `token` parameters fail closed.

CORS is disabled unless exact origins are configured. The default listen
address is `0.0.0.0:8787` (all IPv4 interfaces). A token grants command
execution as the host user, so the default is only appropriate with a firewall,
a trusted private network, or a tunnel; `--listen 127.0.0.1:8787` restores a
loopback-only listener.

## Audit and logs

`audit.jsonl` records one execution per line: time, request ID, client,
transport, operation, mode, run ID, script SHA-256 and size, input/output names,
exit code, status, duration and error. The script body is omitted by default;
`--audit-script-body` opts in. The file is owner-only where supported and
rotates at `--max-audit-mib`, keeping three rotated files.

The bridge logs operational errors with tracing. Tokens, token hashes and
script bodies are not logged unless script-body audit is explicitly enabled.

## Windows launcher

`start-ego-bridge.bat` is a foreground launcher:

1. Refuses an elevated terminal.
2. Prefers `target\release\ego-bridge.exe`, then PATH; builds with Cargo when
   needed and fails clearly otherwise.
3. Uses `EGO_BRIDGE_LISTEN` when set; otherwise reads the same `settings.json`
   as `serve` (default `0.0.0.0:8787`) and normalizes `0.0.0.0`/IPv6 for the
   health URL and local browser: `0.0.0.0` is checked and opened on
   `127.0.0.1`, `::` on `::1`, and a specific address is used as-is. It does
   not pass a `--listen` override.
4. Creates a persistent `start-bat-agent` **execute** token only when that name
   is absent. The plaintext is encrypted with Windows DPAPI for the current
   user (`ConvertTo-SecureString`/`ConvertFrom-SecureString`) into
   `start-bat-agent.token.dpapi` in the bridge home and printed on every start;
   `tokens.json` still keeps only the hash. It never creates an admin token.
   On every start it opens `/setup#token=...`.
5. Starts the server in the same console and waits for `/healthz`. It then
   calls `GET /v1/capabilities` with the token: only an explicit 401/403
   revokes and recreates the fixed name and rewrites the DPAPI file; network
   errors and 5xx never rotate. If the name exists without a DPAPI file (an
   older launcher), it revokes that one name, creates and saves a new token,
   and tells the user to update old MCP configurations. `--new-token` also
   rewrites the DPAPI file; a startup failure that revokes a token created by
   this run deletes its ciphertext too.
6. Prints the bind address plus the Setup/docs/MCP/OpenAPI URLs for this PC. For
   a `0.0.0.0` bind it also enumerates active, `Preferred`, non-loopback,
   non-`169.254/16` IPv4 addresses via `Get-NetAdapter`/`Get-NetIPAddress`,
   groups them by `InterfaceAlias`, removes duplicate addresses, and prints a
   Setup and `/mcp` URL for each as a **candidate**. Enumeration is read-only,
   needs no administrator rights, and a failure adds a warning without failing
   startup. A specific bind prints only that address. The output warns that
   reachability depends on the firewall/routing and that a remote agent cannot
   use `127.0.0.1` to reach this PC. `EGO_BRIDGE_NO_BROWSER=1` suppresses the
   browser launch for automation; the token is still printed.
7. Stays in the foreground. Ctrl+C is the reliable graceful stop. Windows
   `ctrl_close`/system-shutdown events also start graceful cleanup, but Windows
   may terminate a console process after its short close timeout, so closing
   the window is a best-effort graceful/hard stop. Normal exit does not revoke
   the token, so saved MCP configurations continue to work. Startup failure
   revokes only a token this run created.

The page removes the fragment from the address bar; the server stores only the
hash. `--new-token` revokes and recreates only the fixed launcher name.

Printing the token is an explicit trade-off requested by the operator: the
console and its scrollback are a credential surface, while the DPAPI file is
bound to the Windows user and machine. Reading the console is equivalent to
holding the execute token.

## Testing and live verification

Automated tests start the real axum app with a fake `ego-browser` implemented in
Node. They exercise workspace runs, mirror path mapping, REST lifecycle, SSE,
idempotency, artifacts, scopes, OpenAPI and the MCP client. This validates the
bridge plumbing, not a live ego lite installation.

A live ego lite smoke test is still required after an ego lite upgrade,
especially for the mirror preamble's path-taking APIs. The workspace mode has
no preamble to upgrade, but the real CLI's stdin and `--input-type` behavior
should be confirmed.

## Upgrade risk

A future ego lite release may add an API that takes a file path. In mirror mode
it works but is not path-mapped until the preamble is extended. Workspace mode
does not depend on SDK hooks, but still depends on the official CLI accepting
scripts on stdin with the documented flags.
