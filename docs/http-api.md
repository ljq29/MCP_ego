# ego-bridge HTTP API

This is the reference for the versioned REST API served by `ego-bridge serve`.
The same process also serves MCP at `/mcp`; both share one `RunManager`, one
concurrency limit, one timeout policy and one artifact store.

- OpenAPI 3.1: `GET /openapi.json`
- Interactive reference: `GET /docs`
- Health: `GET /healthz`
- MCP: `POST /mcp`

Set `$BASE` to the bridge origin, for example `http://127.0.0.1:8787`.

The default listen address is **`0.0.0.0:8787`**, which binds every IPv4
interface. A token grants command execution on the host, so restrict
reachability with a firewall, a trusted private network, or a tunnel, or pass
`--listen 127.0.0.1:8787` to keep it loopback-only. Use
`http://127.0.0.1:8787` locally; `0.0.0.0` is a bind address, not a destination.
A remote client must use an address it can route to, never its own
`127.0.0.1`.

## Authentication and scopes

Every `/v1` request and `/mcp` request needs a bearer token:

```http
Authorization: Bearer egb_...
```

Create tokens on the host:

```sh
ego-bridge token add agent-a                 # execute (default)
ego-bridge token add dashboard --scope readonly
ego-bridge token add operator --scope admin
```

| Scope | May do |
|---|---|
| `readonly` | Read capabilities, ego metadata, run status/output/events, artifact metadata and content |
| `execute` | Everything readonly, plus create/cancel runs, upload/delete artifacts, and call MCP tools |
| `admin` | Everything execute, plus change persisted host settings |

Scopes are ordered `readonly < execute < admin`. A new token defaults to
`execute`. `POST /setup/settings` requires `admin`. `/mcp` requires `execute`.

Query-string credentials are disabled by default. If the operator starts the
server with `--allow-query-token`, one unambiguous `?token=...` is accepted when
no `Authorization` header is present. A present but invalid header never falls
back to the query value, duplicate `token` parameters fail closed, and a query
token carries exactly the same scope as the same token in a header.

The `/setup` page can also read `#token=...` (a URL fragment). Fragments are
never sent to the server; the page uses the value only to fill its snippets and
then removes it from the address bar. Fragments are a Setup-page convenience,
not an API authentication mechanism.

CORS is off by default. Start the server with repeated
`--cors-origin https://app.example.com` to allow exact origins. Wildcards and
credentials-bearing origins are rejected.

## Errors and request IDs

Errors use one envelope:

```json
{
  "error": {
    "code": "invalid_request",
    "message": "output path \"../x\": path must not contain `..`",
    "request_id": "rid_3f9a2c1b7d4e",
    "details": { "required": "execute", "granted": "readonly" }
  }
}
```

The same request ID is returned in the `X-Request-Id` response header. A caller
may send `X-Request-Id` (1-64 safe characters) to correlate logs.

Common codes and statuses:

| HTTP | `code` | Meaning |
|---|---|---|
| 400 | `invalid_request`, `invalid_json`, `invalid_body`, `invalid_path` | Bad JSON, bad path/encoding, bad mode/timeout/cursor/status |
| 401 | `unauthorized` | Missing, invalid or revoked token; `WWW-Authenticate` is set |
| 403 | `forbidden` | Token scope is too low |
| 404 | `not_found` | Unknown run, artifact or endpoint |
| 405 | `method_not_allowed` | Known path, unsupported method |
| 409 | `idempotency_conflict` | Same key, different request |
| 409 | `run_not_active` | Cancel requested for a terminal run |
| 409 | `artifact_in_use` | Artifact is pinned by a queued/running run |
| 413 | `artifact_too_large`, `body_too_large` | Per-file or request limit |
| 429 | `too_many_runs` | Queued+running admission limit; `Retry-After: 1` |
| 500 | `internal_error` | Bridge/storage/process failure; details are logged, not returned |
| 507 | `storage_full` | Artifact store cannot make room |

## Modes

`POST /v1/runs` accepts `mode`:

- `workspace` (default): a fresh working directory per run. No preamble is
  injected, no SDK is patched, and the script should use relative paths.
- `mirror`: compatibility mode for absolute POSIX caller paths. A per-run
  mirror plus the JavaScript preamble maps `fs`, screenshots, uploads, file
  choosers, downloads and `fetch` `saveAs` into that mirror.

### Workspace inputs and outputs

`inputs` are uploaded artifacts written to relative target paths:

```json
{
  "mode": "workspace",
  "inputs": [{ "path": "input/report.pdf", "artifact_id": "art_..." }],
  "outputs": ["out"],
  "script": "import fs from 'node:fs'; fs.mkdirSync('out'); fs.writeFileSync('out/result.txt', fs.readFileSync('input/report.pdf'));"
}
```

Path rules for `inputs[].path` and `outputs`:

- Must be relative.
- No `..`, no absolute paths, no drive prefixes (`C:`), no UNC paths.
- No backslashes; use `/`.
- No NUL/control characters, Windows device names (`CON`, `COM1`, …), or
  non-portable characters (`* ? < > | "`).
- Existing symlink parents are rejected; output traversal does not follow
  symlinks.

Only `outputs` are returned. A declared output may be a file or a directory; a
directory is walked without following symlinks. Missing paths appear in
`missing_outputs`; unsafe, symlinked or over-limit files appear in
`skipped_outputs`.

`mirror` accepts absolute POSIX caller paths in `inputs[].path`, accepts
`dirs`, and rejects `outputs`; it returns every changed file.

## Common limits

Defaults from `ego-bridge serve`; see `GET /v1/capabilities` for the running
values.

| Limit | Default |
|---|---|
| Request body | 160 MiB |
| Script bytes | 4 MiB |
| Inputs per run | 64 |
| Declared outputs per run | 128 |
| Concurrent runs | 4 |
| Queued runs (in addition to concurrent slots) | 64 |
| Default run timeout | 10m |
| Maximum `timeout_ms` | 60m |
| stdout/stderr kept per run | 16 MiB each |
| Total returned files per run | 64 MiB |
| Single artifact | 64 MiB |
| Artifact store | 1 GiB |
| Artifact TTL (unpinned) | 7d |
| SSE replay buffer per run | 4 MiB |
| Idempotency key | 1-128 printable ASCII, no spaces |
| Page size | 1-100 (default 20) |

## Pagination

List endpoints accept `limit` (1-100, default 20) and `cursor` from the previous
response's `next_cursor`:

```json
{
  "items": [],
  "next_cursor": "42"
}
```

Pass `?limit=20&cursor=42` to fetch the next page. Omitting `next_cursor` means
there are no more matching items. Cursors are run/artifact sequence values and
must be treated as opaque strings.

## Capabilities

```http
GET /v1/capabilities
```

Requires `readonly`. Returns the bridge version, modes, default mode, auth
scopes, whether query tokens are enabled, feature flags, limits, and links to
`/openapi.json`, `/docs` and `/mcp`.

## ego metadata commands

```http
GET /v1/ego/version?server_name=app-a
GET /v1/ego/skill?server_name=app-a
GET /v1/ego/help?topic=nodejs&server_name=app-a
```

Requires `readonly`. These run the host's `ego-browser --version`, `skill` or
`help`. The response is the same for all three:

```json
{
  "stdout": "fake guide\n",
  "stderr": "",
  "exit_code": 0,
  "timed_out": false,
  "cancelled": false
}
```

A non-zero CLI exit code is returned in the body, not as an HTTP error. A
bridge-side timeout produces `exit_code: 124`.

## Runs

### Create a run

```http
POST /v1/runs
Authorization: Bearer <execute-token>
Idempotency-Key: optional-key
Content-Type: application/json
```

Request body:

```json
{
  "mode": "workspace",
  "script": "console.log('hello')",
  "print": false,
  "strip_types": false,
  "input_type": "module",
  "timeout_ms": 60000,
  "inputs": [
    { "path": "input.txt", "artifact_id": "art_0123456789abcdef0123456789abcdef" }
  ],
  "outputs": ["out"],
  "dirs": []
}
```

Only `script` is required. `mode` defaults to `workspace`. `timeout_ms` must be
1..`max_timeout`; omission uses the server default. `input_type` is `module` or
`commonjs`. Workspace scripts with static imports are run as modules
automatically; no script content is prepended.

The response is `202 Accepted` with a `Location: /v1/runs/{id}` header and the
new `RunRecord` (status `queued`). Use `GET /v1/runs/{id}` or the SSE endpoint
to follow it.

Idempotency:

- The key is scoped to the calling token name.
- The same key and same normalized request returns the original run with
  `Idempotent-Replay: true`.
- The same key and a different request returns `409 idempotency_conflict`.
- Missing artifacts return `404 not_found`.
- Invalid paths, modes, timeouts or script size are rejected before a run is
  queued.
- Replay entries are retained while their run record is retained (up to 1000
  runs). A 4096-entry soft guard removes entries whose runs were already pruned;
  it does not discard entries for runs that are still queryable.

### List runs

```http
GET /v1/runs?limit=20&status=queued,running&cursor=42
```

Requires `readonly`. Returns summaries, newest first:

```json
{
  "items": [
    {
      "id": "run_...",
      "mode": "workspace",
      "status": "running",
      "created_at": "2026-12-10T06:00:00.000Z",
      "started_at": "2026-12-10T06:00:00.010Z",
      "artifact_count": 0
    }
  ],
  "next_cursor": "41"
}
```

`status` is a comma-separated filter over `queued`, `running`, `succeeded`,
`failed`, `cancelled`, `timed_out`. Optional fields such as `started_at`,
`finished_at`, `exit_code` and `error` are omitted when absent, not emitted as
JSON `null`.

### Get a run

```http
GET /v1/runs/{id}
```

Requires `readonly`. `RunRecord` adds:

- `finished_at`, `cancel_requested`
- `stdout`, `stderr` (capped by the stream limit)
- `artifacts` (metadata for each produced artifact)
- `missing_outputs`, `skipped_outputs`
- `artifact_errors` (publishing failures, if any)

Run statuses:

| Status | Meaning |
|---|---|
| `queued` | Waiting for a concurrency slot; inputs are pinned |
| `running` | Process started |
| `succeeded` | Exit code 0 |
| `failed` | Non-zero exit, spawn failure or bridge error |
| `cancelled` | Cancelled by DELETE, SSE disconnect, or client disconnect |
| `timed_out` | Hit its time limit; exit code 124 |

Cancellation uses exit code 130. The whole process group/tree is killed when a
run ends, so child processes cannot outlive it. On Windows a Job Object with
`KILL_ON_JOB_CLOSE` covers detached descendants after a normal exit as well as
timeout/cancel. Server shutdown cancels queued and active runs, closes their
event logs, and refuses new admissions. On Windows, Ctrl+C is the reliable
graceful stop; a console-close event starts the same cleanup but the OS may
force termination after its short close timeout.

### Cancel a run

```http
DELETE /v1/runs/{id}
```

Requires `execute`. Cancels a queued or running run and reuses the process-group
cleanup. Returns `200` with the terminal record, or `202` if cancellation was
requested but the run is still winding down. A run that already finished
returns `409 run_not_active` with its status and exit code.

### Stream run events (SSE)

```http
GET /v1/runs/{id}/events
Last-Event-ID: 42
```

Requires `readonly`. Query options:

- `last_event_id=42` — fallback for clients that cannot set a header.
- `cancel_on_disconnect=true` — cancel the run if the SSE response is dropped.
  This option additionally requires `execute`.

Event names and data:

| Event | Data |
|---|---|
| `status` | `type`, `seq`, `run_id`, `status`, `exit_code`, `error`, `at` |
| `stdout` / `stderr` | `type`, `seq`, `run_id`, `encoding: "base64"`, `data_base64` |
| `artifact` | `type`, `seq`, `run_id`, `artifact` metadata |
| `done` | `type`, `seq`, `run_id`, `status`, `exit_code`, `artifacts` |
| `reset` | `run_id`, `earliest_seq` (synthetic, after buffer loss) |

The SSE `id:` is the event sequence number. Reconnect with `Last-Event-ID` to
resume after that sequence. If the requested point was already dropped from the
bounded per-run buffer (default 4 MiB), the stream emits `reset` with the
earliest retained sequence. This also applies to a fresh client (`last = 0`)
when the buffer has already wrapped; a dropped prefix is never silent.
Heartbeat comments keep idle connections alive.

The stream is written through a bounded channel and event log. A slow client
cannot block the process output readers; old events are dropped instead. Event
output is base64 so arbitrary bytes survive.

With `cancel_on_disconnect=true`, dropping the response cancels the run. A
client disconnect is also noticed by the per-second heartbeat write, so a run
with no output does not wait for its timeout.

## Artifacts

Artifacts are opaque IDs (`art_...`). Callers never pass a host path. Uploads
are streamed to disk, capped per file and bounded by the total store.

### Upload

```http
POST /v1/artifacts
Authorization: Bearer <execute-token>
X-Artifact-Name: input.pdf
Content-Type: application/pdf

<raw bytes>
```

`X-Artifact-Name` is a display name only (or use `?name=`); it is sanitized and
never used as a filesystem path. The response is `201` with artifact metadata
and a `Location` header. Over-limit uploads are aborted and their temporary
directory is removed.

### List and metadata

```http
GET /v1/artifacts?limit=20&cursor=42
GET /v1/artifacts/{id}
```

Requires `readonly`.

```json
{
  "id": "art_...",
  "name": "input.pdf",
  "size": 1234,
  "sha256": "…64 hex…",
  "content_type": "application/pdf",
  "created_at": "2026-12-10T06:00:00.000Z",
  "source": "upload"
}
```

Run outputs use their relative path as the display name, for example
`out/result.txt`; the name is still only metadata. `run_id` is omitted for
uploads and present for run outputs only when applicable.

### Download

```http
GET /v1/artifacts/{id}/content
If-None-Match: "sha256"
```

Requires `readonly`. Returns the bytes with `Content-Type`,
`Content-Disposition`, `Content-Length`, `ETag` and
`Cache-Control: private, max-age=0, must-revalidate`. The body is streamed, not
buffered; a bounded number of downloads may run concurrently. A matching
`If-None-Match` returns `304` without taking a download slot.

### Delete

```http
DELETE /v1/artifacts/{id}
```

Requires `execute`. Returns `204`. An artifact pinned by a queued or running run
returns `409 artifact_in_use`; an unknown ID returns `404`.

### Retention and pinning

- The store has a per-file limit, a total capacity and a TTL.
- Inputs of queued/running runs are pinned from submission until terminal
  state. Pinned artifacts are never evicted or deleted.
- Output artifacts are published at run completion and are not pinned; they can
  expire or be evicted later.
- Deleting an artifact removes its index entry and directory. Temporary upload
  directories are removed on abort and at startup.

## Setup and host settings

```http
GET /setup
GET /setup#token=...
POST /setup/settings
```

`GET /setup` is an unauthenticated HTML page. It shows the MCP URL, Kimi Code
JSON, generic MCP JSON, numbered connection steps and links to `/docs` and
`/openapi.json`.

When opened with `#token=...`, the page fills the snippets locally, then removes
the fragment from the address bar. The fragment is never sent to the server.
The page also accepts a pasted token. It never writes a token to storage.

The Setup page builds its MCP URL from `X-Forwarded-Proto`/`X-Forwarded-Host`
when present (first comma-separated value), otherwise from the request `Host`.
This supports a reverse proxy that terminates TLS; the proxy must overwrite
these headers rather than append untrusted client values.

`POST /setup/settings` requires `admin` and persists the next listen address in
`settings.json`. The default is `0.0.0.0:8787` (all IPv4 interfaces). It takes
effect on the next restart; rebinding is not live. Port 0 is rejected.

The Windows launcher creates a persistent `start-bat-agent` **execute** token
when that name is absent. It encrypts the plaintext with CurrentUser DPAPI into
`start-bat-agent.token.dpapi` under the bridge home and prints it on every start
as `MCP token (execute):`; `tokens.json` keeps only the hash and no admin token
is created. It opens `/setup#token=...` every time; the fragment is used
locally and removed from the address bar. After `/healthz` it verifies the
token with `GET /v1/capabilities`: only an explicit 401/403 revokes and
recreates the fixed name and rewrites the DPAPI file, while network errors and
5xx never rotate it. If the name exists without a DPAPI file (an older
launcher), it revokes that one name, creates and saves a replacement, and tells
the user to update old MCP configurations. Normal exit does **not** revoke the
token, `--new-token` revokes and recreates that fixed name only, and a startup
failure deletes the ciphertext of a token this run created.
It uses `EGO_BRIDGE_LISTEN` when set, otherwise the same `settings.json` as
`serve`, and supports `EGO_BRIDGE_NO_BROWSER=1` for automation; the token is
still printed without a browser. For a `0.0.0.0` bind it prints the local
`127.0.0.1` Setup/MCP URLs and candidate URLs for the PC's active non-loopback
IPv4 addresses, grouped by interface. Candidate reachability depends on
firewall and routing, and a remote agent must not use `127.0.0.1` to reach this
PC. Printing the token makes the console and its scrollback a credential
surface; the DPAPI file is readable only by the same Windows user on the same
machine.

## Examples

### curl: upload an input, run, poll

```sh
BASE=http://127.0.0.1:8787
TOKEN=egb_...

ARTIFACT=$(curl -sS -X POST "$BASE/v1/artifacts" \
  -H "Authorization: Bearer $TOKEN" \
  -H "X-Artifact-Name: input.txt" \
  -H "Content-Type: text/plain" \
  --data-binary 'hello' | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')

RUN=$(curl -sS -X POST "$BASE/v1/runs" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"mode\":\"workspace\",\"script\":\"import fs from 'node:fs'; fs.mkdirSync('out'); fs.writeFileSync('out/result.txt', fs.readFileSync('input.txt','utf8').toUpperCase());\",\"inputs\":[{\"path\":\"input.txt\",\"artifact_id\":\"$ARTIFACT\"}],\"outputs\":[\"out\"]}")

RUN_ID=$(printf '%s' "$RUN" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
curl -sS -H "Authorization: Bearer $TOKEN" "$BASE/v1/runs/$RUN_ID"
```

### curl: follow SSE with replay

```sh
curl -N -H "Authorization: Bearer $TOKEN" \
  -H "Last-Event-ID: 0" \
  "$BASE/v1/runs/$RUN_ID/events"
```

### JavaScript: create a run and stream events

```js
const BASE = "http://127.0.0.1:8787";
const TOKEN = process.env.EGO_BRIDGE_TOKEN;

const created = await fetch(`${BASE}/v1/runs`, {
  method: "POST",
  headers: {
    Authorization: `Bearer ${TOKEN}`,
    "Content-Type": "application/json",
  },
  body: JSON.stringify({
    mode: "workspace",
    script: "console.log('hello from workspace')",
    outputs: [],
  }),
});
if (!created.ok) throw new Error(await created.text());
const run = await created.json();

const response = await fetch(`${BASE}/v1/runs/${run.id}/events`, {
  headers: {
    Authorization: `Bearer ${TOKEN}`,
    "Last-Event-ID": "0",
  },
});
const reader = response.body.getReader();
const decoder = new TextDecoder();
let buffer = "";
for (;;) {
  const { value, done } = await reader.read();
  if (done) break;
  buffer += decoder.decode(value, { stream: true });
  const blocks = buffer.split("\n\n");
  buffer = blocks.pop();
  for (const block of blocks) {
    const event = block.match(/^event: (.+)$/m)?.[1];
    const data = block.match(/^data: (.+)$/m)?.[1];
    if (event && data) console.log(event, JSON.parse(data));
  }
}
```

### Python: create, poll and download an artifact

```python
import base64
import os
import time

import requests

BASE = "http://127.0.0.1:8787"
TOKEN = os.environ["EGO_BRIDGE_TOKEN"]
headers = {"Authorization": f"Bearer {TOKEN}"}

upload = requests.post(
    f"{BASE}/v1/artifacts",
    headers={**headers, "X-Artifact-Name": "input.txt"},
    data=b"hello",
    timeout=30,
)
upload.raise_for_status()
artifact_id = upload.json()["id"]

created = requests.post(
    f"{BASE}/v1/runs",
    headers={**headers, "Content-Type": "application/json"},
    json={
        "mode": "workspace",
        "script": (
            "import fs from 'node:fs';"
            "fs.mkdirSync('out');"
            "fs.writeFileSync('out/result.txt',"
            " fs.readFileSync('input.txt','utf8').toUpperCase());"
        ),
        "inputs": [{"path": "input.txt", "artifact_id": artifact_id}],
        "outputs": ["out"],
    },
    timeout=30,
)
created.raise_for_status()
run_id = created.json()["id"]

while True:
    run = requests.get(f"{BASE}/v1/runs/{run_id}", headers=headers, timeout=30).json()
    if run["status"] in {"succeeded", "failed", "cancelled", "timed_out"}:
        break
    time.sleep(0.2)

for artifact in run["artifacts"]:
    content = requests.get(
        f"{BASE}/v1/artifacts/{artifact['id']}/content",
        headers=headers,
        timeout=30,
    )
    content.raise_for_status()
    print(artifact["name"], content.content)
```

### Python: read SSE without EventSource

```python
import requests

with requests.get(
    f"{BASE}/v1/runs/{run_id}/events",
    headers={"Authorization": f"Bearer {TOKEN}", "Last-Event-ID": "0"},
    stream=True,
    timeout=60,
) as response:
    for line in response.iter_lines(decode_unicode=True):
        if line:
            print(line)
```

## OpenAPI and docs

- MCP transport errors, including a 405 produced by the MCP service, are MCP
  protocol responses rather than the REST `ErrorEnvelope`. Every `/v1` error,
  including 404/405 fallbacks, uses the envelope.
- `GET /openapi.json` returns an OpenAPI 3.1 document with authentication,
  parameters, request/response schemas, errors, SSE, idempotency, pagination and
  limits. It contains no credentials.
- `GET /docs` is a self-contained UI that reads `/openapi.json`. Its token input
  is kept in memory and is not embedded in the page.

## Audit behavior

Every execution is appended to `audit.jsonl` (owner-only where supported) with
client, transport, operation, mode, run ID, script SHA-256 and size, input/output
names, exit code, status, duration and error. The script body is omitted by
default; `--audit-script-body` opts in. The file rotates at `--max-audit-mib`
and keeps three rotated files.

## Notes and non-goals

- A token is a shell on the host. `nodejs` can read and write anything the host
  user can; workspace path validation is not a sandbox.
- `localhost` inside a script means the host, not the caller.
- MCP output is returned when a run ends. REST exposes incremental output
  through SSE.
- `ego-browser import` and `upgrade` are not reachable through the bridge.
