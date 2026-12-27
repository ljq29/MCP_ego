//! End-to-end tests: a real `ego-bridge serve` app, the real client binary and
//! a fake `ego-browser` that runs scripts in plain Node.
//!
//! The fake is a shell script on Unix and a `.cmd` on Windows; every test that
//! does not depend on POSIX caller paths runs on both platforms.

#![allow(clippy::type_complexity)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ego_bridge::options::ServeOptions;
use ego_bridge::tokens::{Scope, TokenStore};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FAKE_EGO_JS: &str = r#"
const { spawnSync } = require("node:child_process");
let args = process.argv.slice(2);
if (args[0] && args[0].startsWith("--ego-server-name=")) {
  console.error("server=" + args[0].slice("--ego-server-name=".length));
  args.shift();
}
const command = args.shift();
if (command === "--version") {
  console.error("ego-browser 0.0.0-fake");
  process.exit(0);
}
if (command === "skill") {
  console.log("fake guide");
  process.exit(0);
}
if (command === "help") {
  console.error("help:" + (args[0] || ""));
  process.exit(0);
}
if (command === "nodejs") {
  const nodeArgs = [];
  let inputType = null;
  let print = false;
  for (const arg of args) {
    if (arg === "--strip-types") continue;
    if (arg === "--print") { print = true; continue; }
    if (arg.startsWith("--input-type=")) { inputType = arg; continue; }
    console.error("fake: unexpected nodejs argument " + arg);
    process.exit(64);
  }
  const source = require("node:fs").readFileSync(0, "utf8");
  if (inputType) nodeArgs.push(inputType);
  else if (!print) {
    // The real CLI accepts CommonJS on stdin. Tests that need ESM rely on the
    // server selecting --input-type=module, or on a static import.
    nodeArgs.push(source.includes("require(") ? "--input-type=commonjs" : "--input-type=module");
  }
  if (print) nodeArgs.push("--print");
  const result = spawnSync(process.execPath, nodeArgs, {
    input: source,
    stdio: ["pipe", "inherit", "inherit"]
  });
  process.exit(typeof result.status === "number" ? result.status : 1);
}
console.error("fake: unexpected command " + command);
process.exit(64);
"#;

struct Bridge {
    base: String,
    mcp_url: String,
    token: String,
    cancel: CancellationToken,
    manager: std::sync::Arc<ego_bridge::run::RunManager>,
    home: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn find_node() -> PathBuf {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in ["node", "node.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("node")
}

fn write_fake_ego_browser(dir: &Path) -> std::io::Result<PathBuf> {
    let node = find_node();
    let js = dir.join("fake-ego-browser.js");
    std::fs::write(&js, FAKE_EGO_JS)?;
    #[cfg(windows)]
    {
        let path = dir.join("ego-browser.cmd");
        let content = format!(
            "@echo off\r\n\"{}\" \"{}\" %*\r\n",
            node.display(),
            js.display()
        );
        std::fs::write(&path, content)?;
        Ok(path)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("ego-browser");
        let content = format!(
            "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
            node.display(),
            js.display()
        );
        std::fs::write(&path, content)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }
}

async fn start_bridge(default_timeout: Duration) -> Result<Bridge, Box<dyn std::error::Error>> {
    start_bridge_with(default_timeout, false).await
}

async fn start_bridge_with(
    default_timeout: Duration,
    allow_query_token: bool,
) -> Result<Bridge, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("host");
    let ego_browser = write_fake_ego_browser(dir.path())?;
    let token = TokenStore::new(home.join("tokens.json")).add("test-client", Scope::Execute)?;
    let options = ServeOptions {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        home: home.clone(),
        ego_browser,
        allow_query_token,
        cors_origins: Vec::new(),
        max_concurrent_runs: 2,
        max_queued_runs: 8,
        default_timeout,
        max_timeout: Duration::from_secs(120),
        max_request_bytes: 32 * 1024 * 1024,
        max_script_bytes: 4 * 1024 * 1024,
        max_output_file_bytes: 8 * 1024 * 1024,
        max_stream_bytes: 1024 * 1024,
        max_artifact_bytes: 8 * 1024 * 1024,
        max_artifact_store_bytes: 32 * 1024 * 1024,
        artifact_ttl: Duration::from_secs(3600),
        event_buffer_bytes: 1024 * 1024,
        audit_script_body: false,
        max_audit_bytes: 1024 * 1024,
    };
    let cancel = CancellationToken::new();
    let handle = ego_bridge::server::app_with_manager(&options, cancel.clone())?;
    let router = handle.router;
    let listener = tokio::net::TcpListener::bind(options.listen).await?;
    let addr = listener.local_addr()?;
    let shutdown = cancel.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move { shutdown.cancelled_owned().await })
            .await;
    });
    Ok(Bridge {
        base: format!("http://{addr}"),
        mcp_url: format!("http://{addr}/mcp"),
        token,
        cancel,
        manager: handle.manager,
        home,
        _dir: dir,
    })
}

fn free_addr() -> Result<SocketAddr, Box<dyn std::error::Error>> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    drop(listener);
    Ok(addr)
}

fn standalone_options(home: PathBuf, ego_browser: PathBuf, listen: SocketAddr) -> ServeOptions {
    ServeOptions {
        listen,
        home,
        ego_browser,
        allow_query_token: false,
        cors_origins: Vec::new(),
        max_concurrent_runs: 2,
        max_queued_runs: 8,
        default_timeout: Duration::from_secs(30),
        max_timeout: Duration::from_secs(120),
        max_request_bytes: 32 * 1024 * 1024,
        max_script_bytes: 4 * 1024 * 1024,
        max_output_file_bytes: 8 * 1024 * 1024,
        max_stream_bytes: 1024 * 1024,
        max_artifact_bytes: 8 * 1024 * 1024,
        max_artifact_store_bytes: 32 * 1024 * 1024,
        artifact_ttl: Duration::from_secs(3600),
        event_buffer_bytes: 1024 * 1024,
        audit_script_body: false,
        max_audit_bytes: 1024 * 1024,
    }
}

async fn wait_health(base: &str, timeout: Duration) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(response) = reqwest::get(format!("{base}/healthz")).await
            && response.status() == StatusCode::OK
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(boxed(format!("{base}/healthz did not become healthy")));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_pid_file(path: &Path, timeout: Duration) -> Result<u32, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Ok(pid);
        }
        if Instant::now() >= deadline {
            return Err(boxed(format!("{} was not written", path.display())));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn add_token(
    bridge: &Bridge,
    name: &str,
    scope: Scope,
) -> Result<String, Box<dyn std::error::Error>> {
    Ok(TokenStore::new(bridge.home.join("tokens.json")).add(name, scope)?)
}

fn http() -> reqwest::Client {
    reqwest::Client::new()
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

async fn response_json(
    response: reqwest::Response,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
    let status = response.status();
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, value))
}

async fn get_json(
    bridge: &Bridge,
    path: &str,
    token: &str,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
    let response = http()
        .get(format!("{}{}", bridge.base, path))
        .header("authorization", bearer(token))
        .send()
        .await?;
    response_json(response).await
}

async fn post_json(
    bridge: &Bridge,
    path: &str,
    token: &str,
    body: &Value,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
    let response = http()
        .post(format!("{}{}", bridge.base, path))
        .header("authorization", bearer(token))
        .json(body)
        .send()
        .await?;
    response_json(response).await
}

async fn upload(
    bridge: &Bridge,
    token: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
    let response = http()
        .post(format!("{}/v1/artifacts", bridge.base))
        .header("authorization", bearer(token))
        .header("x-artifact-name", name)
        .header("content-type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await?;
    response_json(response).await
}

async fn download(
    bridge: &Bridge,
    token: &str,
    id: &str,
    etag: Option<&str>,
) -> Result<(StatusCode, Vec<u8>, Option<String>), Box<dyn std::error::Error>> {
    let mut request = http()
        .get(format!("{}/v1/artifacts/{id}/content", bridge.base))
        .header("authorization", bearer(token));
    if let Some(etag) = etag {
        request = request.header("if-none-match", etag);
    }
    let response = request.send().await?;
    let status = response.status();
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response.bytes().await?;
    Ok((status, bytes.to_vec(), etag))
}

async fn create_run(
    bridge: &Bridge,
    token: &str,
    body: &Value,
    idempotency: Option<&str>,
) -> Result<(StatusCode, Value, Option<String>), Box<dyn std::error::Error>> {
    let mut request = http()
        .post(format!("{}/v1/runs", bridge.base))
        .header("authorization", bearer(token))
        .json(body);
    if let Some(key) = idempotency {
        request = request.header("idempotency-key", key);
    }
    let response = request.send().await?;
    let status = response.status();
    let replay = response
        .headers()
        .get("idempotent-replay")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, value, replay))
}

async fn wait_run(
    bridge: &Bridge,
    token: &str,
    id: &str,
    timeout: Duration,
) -> Result<Value, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let (status, value) = get_json(bridge, &format!("/v1/runs/{id}"), token).await?;
        if status != StatusCode::OK {
            return Err(boxed(format!("GET run returned {status}: {value}")));
        }
        let run_status = value["status"].as_str().unwrap_or("unknown");
        if matches!(
            run_status,
            "succeeded" | "failed" | "cancelled" | "timed_out"
        ) {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(boxed(format!("run {id} did not finish: {run_status}")));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn boxed(message: String) -> Box<dyn std::error::Error> {
    Box::new(std::io::Error::other(message))
}

#[derive(Debug)]
struct SseEvent {
    id: Option<u64>,
    event: String,
    data: String,
}

fn parse_sse(text: &str) -> Vec<SseEvent> {
    let mut events = Vec::new();
    for block in text.split("\n\n") {
        let mut id = None;
        let mut event = String::new();
        let mut data = String::new();
        for line in block.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(value) = line.strip_prefix("id:") {
                id = value.trim().parse().ok();
            } else if let Some(value) = line.strip_prefix("event:") {
                event = value.trim().to_owned();
            } else if let Some(value) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.trim_start());
            }
        }
        if !event.is_empty() || !data.is_empty() {
            events.push(SseEvent { id, event, data });
        }
    }
    events
}

async fn read_sse(
    mut response: reqwest::Response,
    max: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + max;
    let mut text = String::new();
    loop {
        if text.contains("event: done") {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, response.chunk()).await {
            Ok(Ok(Some(bytes))) => text.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(Ok(None)) => break,
            Ok(Err(err)) => return Err(err.into()),
            Err(_) => break,
        }
    }
    Ok(text)
}

async fn open_sse(
    bridge: &Bridge,
    token: &str,
    id: &str,
    query: &str,
    last: Option<u64>,
) -> Result<reqwest::Response, Box<dyn std::error::Error>> {
    let mut request = http()
        .get(format!(
            "{}/v1/runs/{id}/events{}",
            bridge.base,
            if query.is_empty() {
                String::new()
            } else {
                format!("?{query}")
            }
        ))
        .header("authorization", bearer(token));
    if let Some(last) = last {
        request = request.header("last-event-id", last.to_string());
    }
    let response = request.send().await?;
    if response.status() != StatusCode::OK {
        return Err(boxed(format!("SSE returned {}", response.status())));
    }
    Ok(response)
}

struct ClientRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn client(
    bridge: &Bridge,
    token: &str,
    args: &[&str],
    stdin: Option<&str>,
) -> Result<ClientRun, Box<dyn std::error::Error>> {
    let client_home = tempfile::tempdir()?;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ego-bridge"))
        .env("EGO_BRIDGE_NO_WT_TAB", "1")
        .arg("client")
        .args(args)
        .env("EGO_BRIDGE_HOME", client_home.path())
        .env("EGO_BRIDGE_URL", &bridge.mcp_url)
        .env("EGO_BRIDGE_TOKEN", token)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
        pipe.write_all(text.as_bytes()).await?;
        pipe.shutdown().await?;
    }
    let output = child.wait_with_output().await?;
    Ok(ClientRun {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout)?,
        stderr: String::from_utf8(output.stderr)?,
    })
}

fn workspace_body(script: &str, outputs: &[&str]) -> Value {
    json!({
        "mode": "workspace",
        "script": script,
        "outputs": outputs,
        "timeout_ms": 15_000
    })
}

// ---------------------------------------------------------------------------
// Authentication and setup

#[tokio::test]
async fn mcp_endpoint_requires_a_valid_token() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let health = http()
        .get(format!("{}/healthz", bridge.base))
        .send()
        .await?;
    assert_eq!(health.status(), 200);

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    for auth in [None, Some("Bearer egb_wrong"), Some("Basic abc")] {
        let mut request = http()
            .post(bridge.mcp_url.as_str())
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(init);
        if let Some(value) = auth {
            request = request.header("authorization", value);
        }
        let response = request.send().await?;
        assert_eq!(response.status(), 401, "auth {auth:?}");
        assert!(response.headers().contains_key("www-authenticate"));
    }

    let ok = http()
        .post(bridge.mcp_url.as_str())
        .header("authorization", bearer(&bridge.token))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(ok.status(), 200);

    let readonly = add_token(&bridge, "readonly", Scope::ReadOnly)?;
    let response = http()
        .post(bridge.mcp_url.as_str())
        .header("authorization", bearer(&readonly))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(response.status(), 403);
    Ok(())
}

#[tokio::test]
async fn mcp_accepts_a_non_loopback_host_header() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let response = http()
        .post(bridge.mcp_url.as_str())
        .header("host", "bridge.example.test:8787")
        .header("authorization", bearer(&bridge.token))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    Ok(())
}

#[tokio::test]
async fn query_tokens_are_opt_in_and_fail_closed() -> TestResult {
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

    let closed = start_bridge(Duration::from_secs(30)).await?;
    let closed_url = format!("{}?token={}", closed.mcp_url, closed.token);
    let response = http()
        .post(&closed_url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(response.status(), 401, "query token must be off by default");

    let open = start_bridge_with(Duration::from_secs(30), true).await?;
    let open_url = format!("{}?token={}", open.mcp_url, open.token);
    let response = http()
        .post(&open_url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(response.status(), 200);

    let duplicate = format!("{}?token={}&token={}", open.mcp_url, open.token, open.token);
    let response = http()
        .post(&duplicate)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(response.status(), 401, "ambiguous query tokens must fail");

    let response = http()
        .post(&open_url)
        .header("authorization", "Bearer invalid")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init)
        .send()
        .await?;
    assert_eq!(
        response.status(),
        401,
        "an invalid header must not fall back to a valid query token"
    );
    Ok(())
}

#[tokio::test]
async fn setup_page_shows_url_json_and_only_opt_in_query_tokens() -> TestResult {
    let closed = start_bridge(Duration::from_secs(30)).await?;
    let setup_url = format!("{}/setup", closed.base);
    let response = http().get(&setup_url).send().await?;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = response.text().await?;
    assert!(body.contains("/mcp"));
    assert!(body.contains("Authorization"));
    assert!(body.contains("&lt;TOKEN&gt;"));
    assert!(!body.contains("Query-token URL"));
    assert!(body.contains("value=\"0.0.0.0:8787\""));
    assert!(body.contains("Network exposure"));
    assert!(body.contains("binds all interfaces"));

    let readonly = add_token(&closed, "readonly", Scope::ReadOnly)?;
    let body = http()
        .get(format!("{}/setup", closed.base))
        .header("authorization", bearer(&readonly))
        .send()
        .await?
        .text()
        .await?;
    assert!(body.contains("Token scope: readonly"));
    assert!(body.contains("cannot use MCP"));

    let open = start_bridge_with(Duration::from_secs(30), true).await?;
    let setup_url = format!("{}/setup?token={}", open.base, open.token);
    let body = http().get(&setup_url).send().await?.text().await?;
    assert!(body.contains("Query-token URL (opt-in)"));
    assert!(body.contains(&open.token));
    assert!(body.contains("?token="));
    Ok(())
}

#[test]
fn default_listen_is_consistent_across_code_launcher_and_docs() -> TestResult {
    assert_eq!(ego_bridge::config::DEFAULT_LISTEN, "0.0.0.0:8787");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));

    let bat = std::fs::read_to_string(root.join("start-ego-bridge.bat"))?;
    assert!(
        bat.contains("ego-bridge.exe"),
        "the launcher must locate ego-bridge.exe"
    );
    assert!(
        bat.contains("serve %ARGS%"),
        "the launcher must run the binary's serve subcommand in the foreground"
    );
    assert!(
        bat.contains("--rotate-token"),
        "the launcher must map --new-token/--rotate to --rotate-token"
    );
    assert!(
        bat.contains("IsInRole") && bat.contains(":elevated"),
        "the launcher must refuse elevated shells"
    );
    assert!(
        !bat.contains("LISTEN=127.0.0.1:8787"),
        "the launcher must not keep the old loopback default"
    );

    for file in [
        "README.md",
        "CHANGELOG.md",
        "docs/http-api.md",
        "docs/design.md",
    ] {
        let text = std::fs::read_to_string(root.join(file))?;
        assert!(
            text.contains("0.0.0.0:8787"),
            "{file} must document the 0.0.0.0:8787 default"
        );
    }
    let openapi = std::fs::read_to_string(root.join("src/openapi.json"))?;
    assert!(openapi.contains("\"0.0.0.0:8787\""));

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ego-bridge"))
        .env("EGO_BRIDGE_NO_WT_TAB", "1")
        .args(["serve", "--help"])
        .output()?;
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("0.0.0.0:8787"),
        "serve --help must state the default bind"
    );
    assert!(
        help.contains("127.0.0.1:8787"),
        "serve --help must explain how to keep the listener on loopback"
    );
    Ok(())
}

#[tokio::test]
async fn setup_settings_require_admin_scope() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let url = format!("{}/setup/settings", bridge.base);
    let admin = add_token(&bridge, "admin", Scope::Admin)?;

    let response = http()
        .post(&url)
        .json(&json!({ "listen": "0.0.0.0:9876" }))
        .send()
        .await?;
    assert_eq!(response.status(), 401);

    let response = http()
        .post(&url)
        .header("authorization", bearer(&bridge.token))
        .json(&json!({ "listen": "0.0.0.0:9876" }))
        .send()
        .await?;
    assert_eq!(response.status(), 403, "execute must not change settings");

    let response = http()
        .post(&url)
        .header("authorization", bearer(&admin))
        .json(&json!({ "listen": "0.0.0.0:9876" }))
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    assert_eq!(
        ego_bridge::config::load_settings(&bridge.home)?
            .listen
            .to_string(),
        "0.0.0.0:9876"
    );

    let response = http()
        .post(&url)
        .header("authorization", bearer(&admin))
        .json(&json!({ "listen": "127.0.0.1:0" }))
        .send()
        .await?;
    assert_eq!(response.status(), 400);

    let response = http()
        .post(&url)
        .header("authorization", bearer(&admin))
        .json(&json!({ "listen": "127.0.0.1:8787", "unknown": true }))
        .send()
        .await?;
    assert_eq!(response.status(), 400);
    Ok(())
}

#[tokio::test]
async fn scopes_are_enforced_on_the_api() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let readonly = add_token(&bridge, "readonly", Scope::ReadOnly)?;
    let admin = add_token(&bridge, "admin", Scope::Admin)?;

    let (status, capabilities) = get_json(&bridge, "/v1/capabilities", &readonly).await?;
    assert_eq!(status, 200);
    assert_eq!(capabilities["default_mode"], "workspace");
    assert_eq!(capabilities["auth"]["scheme"], "bearer");

    let (status, _) = post_json(
        &bridge,
        "/v1/runs",
        &readonly,
        &workspace_body("console.log(1)", &[]),
    )
    .await?;
    assert_eq!(status, 403);

    let (status, run) = post_json(
        &bridge,
        "/v1/runs",
        &bridge.token,
        &workspace_body("console.log(1)", &[]),
    )
    .await?;
    assert_eq!(status, 202);
    let id = run["id"]
        .as_str()
        .ok_or_else(|| boxed("no run id".into()))?;
    wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;

    let (status, _) = post_json(
        &bridge,
        "/setup/settings",
        &bridge.token,
        &json!({ "listen": "127.0.0.1:8787" }),
    )
    .await?;
    assert_eq!(status, 403);
    let (status, _) = post_json(
        &bridge,
        "/setup/settings",
        &admin,
        &json!({ "listen": "127.0.0.1:8787" }),
    )
    .await?;
    assert_eq!(status, 200);
    Ok(())
}

#[tokio::test]
async fn readonly_query_token_cannot_escalate() -> TestResult {
    let bridge = start_bridge_with(Duration::from_secs(30), true).await?;
    let readonly = add_token(&bridge, "readonly", Scope::ReadOnly)?;
    let url = format!("{}/v1/capabilities?token={readonly}", bridge.base);
    let response = http().get(url).send().await?;
    assert_eq!(response.status(), 200);

    let response = http()
        .post(format!("{}/v1/runs?token={readonly}", bridge.base))
        .json(&workspace_body("console.log(1)", &[]))
        .send()
        .await?;
    assert_eq!(response.status(), 403);
    Ok(())
}

// ---------------------------------------------------------------------------
// Runs

#[tokio::test]
async fn workspace_runs_return_only_declared_outputs() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let (status, artifact) = upload(&bridge, &bridge.token, "input.txt", b"hello").await?;
    assert_eq!(status, 201);
    let artifact_id = artifact["id"]
        .as_str()
        .ok_or_else(|| boxed("no artifact id".into()))?;

    let script = r#"
import fs from "node:fs";
fs.mkdirSync("out", { recursive: true });
fs.writeFileSync("out/result.txt", fs.readFileSync("input.txt", "utf8").toUpperCase());
fs.writeFileSync("undeclared.txt", "no");
console.log(JSON.stringify({
  cwd: process.cwd(),
  files: fs.readdirSync("."),
  preamble: globalThis[Symbol.for("ego-bridge.fs")] !== undefined
}));
"#;
    let body = json!({
        "mode": "workspace",
        "script": script,
        "inputs": [{ "path": "input.txt", "artifact_id": artifact_id }],
        "outputs": ["out"],
        "timeout_ms": 15_000
    });
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202, "{run}");
    let id = run["id"]
        .as_str()
        .ok_or_else(|| boxed("no run id".into()))?;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(20)).await?;
    assert_eq!(result["status"], "succeeded", "{result}");

    let report: Value = serde_json::from_str(result["stdout"].as_str().unwrap_or("").trim())?;
    assert_eq!(
        report["preamble"], false,
        "workspace mode must not inject a preamble"
    );
    let cwd = report["cwd"].as_str().unwrap_or("");
    assert!(cwd.contains("workspace"), "{cwd}");
    let files: Vec<&str> = report["files"]
        .as_array()
        .map(|files| files.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert!(!files.contains(&"preamble.mjs"), "{files:?}");
    assert!(!files.contains(&"script.mjs"), "{files:?}");

    let artifacts = result["artifacts"]
        .as_array()
        .ok_or_else(|| boxed("no artifacts".into()))?;
    assert_eq!(artifacts.len(), 1, "{result}");
    assert_eq!(artifacts[0]["name"], "out/result.txt");
    let output_id = artifacts[0]["id"]
        .as_str()
        .ok_or_else(|| boxed("no output artifact id".into()))?;
    let (status, bytes, _) = download(&bridge, &bridge.token, output_id, None).await?;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"HELLO");
    assert!(
        artifacts
            .iter()
            .all(|artifact| artifact["name"] != "undeclared.txt")
    );
    Ok(())
}

#[tokio::test]
async fn workspace_commonjs_survives_false_import_matches() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let script = r#"
// import fs from "node:fs";
const note = "export default 1";
const fs = require("node:fs");
fs.mkdirSync("out", { recursive: true });
fs.writeFileSync("out/result.txt", note);
console.log("cjs");
"#;
    let body = json!({
        "mode": "workspace",
        "script": script,
        "outputs": ["out"],
        "timeout_ms": 15_000
    });
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202, "{run}");
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(20)).await?;
    assert_eq!(result["status"], "succeeded", "{result}");
    let artifact = result["artifacts"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or_else(|| boxed("no artifact".into()))?;
    let artifact_id = artifact["id"]
        .as_str()
        .ok_or_else(|| boxed("no artifact id".into()))?;
    let (status, bytes, _) = download(&bridge, &bridge.token, artifact_id, None).await?;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"export default 1");
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_mirror_preamble_maps_fs_paths() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let (status, artifact) = upload(&bridge, &bridge.token, "in.txt", b"hello").await?;
    assert_eq!(status, 201);
    let artifact_id = artifact["id"]
        .as_str()
        .ok_or_else(|| boxed("no artifact id".into()))?;
    let script = r#"
import fs from "node:fs";
fs.writeFileSync("/mirror/out.txt", fs.readFileSync("/mirror/in.txt", "utf8").toUpperCase());
console.log("mirror-ok");
"#;
    let body = json!({
        "mode": "mirror",
        "script": script,
        "inputs": [{ "path": "/mirror/in.txt", "artifact_id": artifact_id }],
        "dirs": ["/mirror"],
        "timeout_ms": 15_000
    });
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202, "{run}");
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(20)).await?;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(
        result["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("mirror-ok")
    );
    let artifact = result["artifacts"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or_else(|| boxed("no mirror output".into()))?;
    assert_eq!(artifact["name"], "mirror/out.txt");
    let artifact_id = artifact["id"]
        .as_str()
        .ok_or_else(|| boxed("no artifact id".into()))?;
    let (status, bytes, _) = download(&bridge, &bridge.token, artifact_id, None).await?;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"HELLO");
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_builtin_client_uses_mirror_preamble() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let run = client(
        &bridge,
        &bridge.token,
        &["nodejs", "-e", "console.log('windows-mirror-client')"],
        None,
    )
    .await?;
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(run.stdout.trim(), "windows-mirror-client");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn mirror_commonjs_survives_false_import_matches() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let script = r#"
// import fs from "node:fs";
const note = "export default";
const fs = require("node:fs");
console.log(note + ":" + typeof fs.readFileSync);
"#;
    let run = client(&bridge, &bridge.token, &["nodejs"], Some(script)).await?;
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(run.stdout.trim(), "export default:function");
    Ok(())
}

#[tokio::test]
async fn workspace_paths_are_rejected_before_execution() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    for path in [
        "../escape.txt",
        "/etc/passwd",
        "C:/Windows/System32",
        r"\\server\share\x",
        "dir\\file.txt",
        ".",
        "CON",
    ] {
        let body = json!({
            "mode": "workspace",
            "script": "1",
            "outputs": [path],
            "timeout_ms": 5_000
        });
        let (status, value, _) = create_run(&bridge, &bridge.token, &body, None).await?;
        assert_eq!(status, 400, "output {path:?}: {value}");

        let body = json!({
            "mode": "workspace",
            "script": "1",
            "inputs": [{ "path": path, "artifact_id": "art_0123456789abcdef" }],
            "timeout_ms": 5_000
        });
        let (status, value, _) = create_run(&bridge, &bridge.token, &body, None).await?;
        assert_eq!(status, 400, "input {path:?}: {value}");
    }

    let (status, _, _) = create_run(
        &bridge,
        &bridge.token,
        &json!({
            "mode": "workspace",
            "script": "1",
            "dirs": ["/tmp"],
            "timeout_ms": 5_000
        }),
        None,
    )
    .await?;
    assert_eq!(status, 400);

    let (status, _, _) = create_run(
        &bridge,
        &bridge.token,
        &json!({
            "mode": "mirror",
            "script": "1",
            "outputs": ["out"],
            "timeout_ms": 5_000
        }),
        None,
    )
    .await?;
    assert_eq!(status, 400);
    Ok(())
}

#[tokio::test]
async fn run_lifecycle_list_and_cancel() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let body = workspace_body(
        "await new Promise((resolve) => setTimeout(resolve, 60_000));",
        &[],
    );
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202);
    let id = run["id"]
        .as_str()
        .ok_or_else(|| boxed("no run id".into()))?;

    let mut seen_running = false;
    for _ in 0..100 {
        let (_, value) = get_json(&bridge, &format!("/v1/runs/{id}"), &bridge.token).await?;
        if value["status"] == "running" {
            seen_running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(seen_running);

    let (status, list) =
        get_json(&bridge, "/v1/runs?status=running&limit=10", &bridge.token).await?;
    assert_eq!(status, 200);
    assert!(
        list["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["id"] == id))
    );

    let response = http()
        .delete(format!("{}/v1/runs/{id}", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert!(matches!(
        response.status(),
        StatusCode::OK | StatusCode::ACCEPTED
    ));
    let cancelled = wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["exit_code"], 130_i64);

    let response = http()
        .delete(format!("{}/v1/runs/{id}", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert_eq!(response.status(), 409);

    let (status, short, _) = create_run(
        &bridge,
        &bridge.token,
        &workspace_body("console.log('short')", &[]),
        None,
    )
    .await?;
    assert_eq!(status, 202);
    let short_id = short["id"]
        .as_str()
        .ok_or_else(|| boxed("no short run id".into()))?;
    let finished = wait_run(&bridge, &bridge.token, short_id, Duration::from_secs(15)).await?;
    assert_eq!(finished["status"], "succeeded");
    let response = http()
        .delete(format!("{}/v1/runs/{short_id}", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert_eq!(response.status(), 409);
    Ok(())
}

#[tokio::test]
async fn graceful_shutdown_cancels_active_runs_and_closes_events() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let body = workspace_body(
        "await new Promise((resolve) => setTimeout(resolve, 60_000));",
        &[],
    );
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202);
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    for _ in 0..100 {
        let (_, value) = get_json(&bridge, &format!("/v1/runs/{id}"), &bridge.token).await?;
        if value["status"] == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bridge.manager.shutdown(Duration::from_secs(5)).await;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;
    assert_eq!(result["status"], "cancelled", "{result}");
    assert_eq!(bridge.manager.in_flight(), 0);
    let state = bridge
        .manager
        .get_run(id)
        .ok_or_else(|| boxed("no run".into()))?;
    assert!(state.events.is_closed());
    Ok(())
}

#[tokio::test]
async fn unknown_paths_and_wrong_methods_keep_request_id() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let http = http();

    let response = http
        .get(format!("{}/v1/does-not-exist", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .header("x-request-id", "test-404")
        .send()
        .await?;
    assert_eq!(response.status(), 404);
    assert_eq!(
        response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok()),
        Some("test-404")
    );
    let value: Value = response.json().await?;
    assert_eq!(value["error"]["request_id"], "test-404");

    let response = http
        .post(format!("{}/healthz", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .header("x-request-id", "test-405")
        .send()
        .await?;
    assert_eq!(response.status(), 405);
    assert_eq!(
        response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok()),
        Some("test-405")
    );
    let value: Value = response.json().await?;
    assert_eq!(value["error"]["code"], "method_not_allowed");
    assert_eq!(value["error"]["request_id"], "test-405");
    Ok(())
}

#[tokio::test]
async fn invalid_query_and_path_rejections_use_the_error_envelope() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let http = http();

    let response = http
        .get(format!(
            "{}/v1/runs/run_missing/events?cancel_on_disconnect=maybe",
            bridge.base
        ))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert_eq!(response.status(), 400);
    let value: Value = response.json().await?;
    assert_eq!(value["error"]["code"], "invalid_request");

    let response = http
        .get(format!("{}/v1/runs/%FF", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert_eq!(response.status(), 400);
    let value: Value = response.json().await?;
    assert_eq!(value["error"]["code"], "invalid_path");
    Ok(())
}

#[tokio::test]
async fn create_run_rejects_unknown_fields() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let body = json!({
        "mode": "workspace",
        "script": "1",
        "unexpected": true
    });
    let (status, value, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 400, "{value}");
    assert_eq!(value["error"]["code"], "invalid_json");
    Ok(())
}

#[tokio::test]
async fn openapi_routes_schemas_and_refs_are_consistent() -> TestResult {
    let document = ego_bridge::openapi::document();
    let paths = document["paths"]
        .as_object()
        .ok_or_else(|| boxed("no paths".into()))?;
    let expected = [
        "/healthz",
        "/openapi.json",
        "/docs",
        "/setup",
        "/setup/settings",
        "/v1/capabilities",
        "/v1/ego/version",
        "/v1/ego/skill",
        "/v1/ego/help",
        "/v1/runs",
        "/v1/runs/{id}",
        "/v1/runs/{id}/events",
        "/v1/artifacts",
        "/v1/artifacts/{id}",
        "/v1/artifacts/{id}/content",
        "/mcp",
    ];
    for path in expected {
        assert!(paths.contains_key(path), "missing OpenAPI path {path}");
    }
    let methods = [
        ("/v1/runs", "get"),
        ("/v1/runs", "post"),
        ("/v1/runs/{id}", "get"),
        ("/v1/runs/{id}", "delete"),
        ("/v1/runs/{id}/events", "get"),
        ("/v1/artifacts", "get"),
        ("/v1/artifacts", "post"),
        ("/v1/artifacts/{id}", "get"),
        ("/v1/artifacts/{id}", "delete"),
        ("/v1/artifacts/{id}/content", "get"),
    ];
    for (path, method) in methods {
        assert!(
            paths[path].get(method).is_some(),
            "missing OpenAPI method {method} {path}"
        );
    }
    for schema in ["CreateRunRequest", "HostSettings", "RunInputRequest"] {
        assert_eq!(
            document["components"]["schemas"][schema]["additionalProperties"], false,
            "{schema} must reject unknown fields"
        );
    }

    fn walk(value: &Value, document: &Value) {
        if let Some(reference) = value.get("$ref").and_then(Value::as_str)
            && let Some(pointer) = reference.strip_prefix("#/")
        {
            let mut current = document;
            for part in pointer.split('/') {
                current = &current[part];
            }
            assert!(!current.is_null(), "unresolved $ref {reference}");
        }
        match value {
            Value::Object(map) => {
                for child in map.values() {
                    walk(child, document);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, document);
                }
            }
            _ => {}
        }
    }
    walk(document, document);
    Ok(())
}

#[tokio::test]
async fn run_list_paginates_with_cursors() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    for _ in 0..2 {
        let (status, run, _) = create_run(
            &bridge,
            &bridge.token,
            &workspace_body("console.log('page')", &[]),
            None,
        )
        .await?;
        assert_eq!(status, 202);
        let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
        wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;
    }
    let (status, first) = get_json(&bridge, "/v1/runs?limit=1", &bridge.token).await?;
    assert_eq!(status, 200);
    let first_items = first["items"]
        .as_array()
        .ok_or_else(|| boxed("no items".into()))?;
    assert_eq!(first_items.len(), 1);
    let cursor = first["next_cursor"]
        .as_str()
        .ok_or_else(|| boxed("no next cursor".into()))?;
    let (status, second) = get_json(
        &bridge,
        &format!("/v1/runs?limit=1&cursor={cursor}"),
        &bridge.token,
    )
    .await?;
    assert_eq!(status, 200);
    let second_items = second["items"]
        .as_array()
        .ok_or_else(|| boxed("no items".into()))?;
    assert_eq!(second_items.len(), 1);
    assert_ne!(first_items[0]["id"], second_items[0]["id"]);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_detached_child_is_killed_and_run_dir_is_removable() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let work = tempfile::tempdir()?;
    let pid_file = work.path().join("detached.pid");
    let script = format!(
        r#"
import fs from "node:fs";
import {{ spawn }} from "node:child_process";
const child = spawn(process.execPath, ["-e", "setTimeout(() => {{}}, 60000)"], {{
  detached: true,
  stdio: "ignore"
}});
child.unref();
fs.writeFileSync({pid:?}, String(child.pid));
console.log("spawned");
"#,
        pid = pid_file.to_string_lossy()
    );
    let (status, run, _) =
        create_run(&bridge, &bridge.token, &workspace_body(&script, &[]), None).await?;
    assert_eq!(status, 202);
    let id = run["id"]
        .as_str()
        .ok_or_else(|| boxed("no run id".into()))?;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(20)).await?;
    assert_eq!(result["status"], "succeeded", "{result}");

    let pid = std::fs::read_to_string(&pid_file)?
        .trim()
        .parse::<u32>()
        .map_err(|err| boxed(format!("invalid detached pid: {err}")))?;
    let mut dead = false;
    for _ in 0..100 {
        if !process_is_alive(pid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dead, "detached child {pid} survived a normal run exit");
    assert!(
        !bridge.home.join("runs").join(id).exists(),
        "run directory survived a finished run"
    );
    Ok(())
}

#[tokio::test]
async fn non_zero_exit_is_a_failed_run() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let (status, run, _) = create_run(
        &bridge,
        &bridge.token,
        &workspace_body("console.error('boom'); process.exit(7);", &[]),
        None,
    )
    .await?;
    assert_eq!(status, 202);
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["exit_code"], 7_i64);
    assert!(result["stderr"].as_str().unwrap_or("").contains("boom"));
    Ok(())
}

#[tokio::test]
async fn idempotency_replays_and_conflicts() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let body = workspace_body("console.log('idem')", &[]);
    let (status, first, replay) = create_run(&bridge, &bridge.token, &body, Some("key-1")).await?;
    assert_eq!(status, 202);
    assert!(replay.is_none());
    let first_id = first["id"].as_str().ok_or_else(|| boxed("no id".into()))?;

    let (status, second, replay) = create_run(&bridge, &bridge.token, &body, Some("key-1")).await?;
    assert_eq!(status, 202);
    assert_eq!(second["id"], first_id);
    assert_eq!(replay.as_deref(), Some("true"));

    let different = workspace_body("console.log('different')", &[]);
    let (status, value, _) = create_run(&bridge, &bridge.token, &different, Some("key-1")).await?;
    assert_eq!(status, 409, "{value}");
    assert_eq!(value["error"]["code"], "idempotency_conflict");
    Ok(())
}

#[tokio::test]
async fn runs_hit_their_time_limit() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(1)).await?;
    let body = json!({
        "mode": "workspace",
        "script": "await new Promise((resolve) => setTimeout(resolve, 60_000));",
        "timeout_ms": 1_000
    });
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202);
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;
    assert_eq!(result["status"], "timed_out", "{result}");
    assert_eq!(result["exit_code"], 124_i64);
    Ok(())
}

#[tokio::test]
async fn sse_streams_output_and_replays() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let script = r#"
console.log("one");
await new Promise((resolve) => setTimeout(resolve, 100));
console.log("two");
"#;
    let (status, run, _) =
        create_run(&bridge, &bridge.token, &workspace_body(script, &[]), None).await?;
    assert_eq!(status, 202);
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;

    let response = open_sse(&bridge, &bridge.token, id, "", None).await?;
    let text = read_sse(response, Duration::from_secs(15)).await?;
    let events = parse_sse(&text);
    assert!(
        events.iter().any(|event| event.event == "done"),
        "no done event: {text}"
    );
    let mut stdout = String::new();
    for event in events.iter().filter(|event| event.event == "stdout") {
        let value: Value = serde_json::from_str(&event.data)?;
        let chunk = value["data_base64"].as_str().unwrap_or("");
        stdout.push_str(&String::from_utf8_lossy(&BASE64.decode(chunk)?));
    }
    assert!(stdout.contains("one"), "{stdout:?}");
    assert!(stdout.contains("two"), "{stdout:?}");
    let first_stdout = events
        .iter()
        .find(|event| event.event == "stdout")
        .and_then(|event| event.id)
        .ok_or_else(|| boxed("no stdout event id".into()))?;

    let response = open_sse(&bridge, &bridge.token, id, "", Some(first_stdout)).await?;
    let replay = read_sse(response, Duration::from_secs(15)).await?;
    let replayed = parse_sse(&replay);
    assert!(replayed.iter().any(|event| event.event == "done"));
    assert!(
        replayed
            .iter()
            .filter_map(|event| event.id)
            .all(|seq| seq > first_stdout)
    );
    Ok(())
}

#[tokio::test]
async fn sse_disconnect_cancels_when_requested() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let work = tempfile::tempdir()?;
    let pid_file = work.path().join("pid");
    let script = format!(
        r#"
import fs from "node:fs";
fs.writeFileSync({pid:?}, String(process.pid));
await new Promise((resolve) => setTimeout(resolve, 60_000));
"#,
        pid = pid_file.to_string_lossy()
    );
    let (status, run, _) =
        create_run(&bridge, &bridge.token, &workspace_body(&script, &[]), None).await?;
    assert_eq!(status, 202);
    let id = run["id"].as_str().ok_or_else(|| boxed("no id".into()))?;

    let mut pid = None;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(value) = text.trim().parse::<u32>()
        {
            pid = Some(value);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = pid.ok_or_else(|| boxed("script never started".into()))?;

    let mut response = open_sse(
        &bridge,
        &bridge.token,
        id,
        "cancel_on_disconnect=true",
        None,
    )
    .await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = false;
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(2), response.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                if String::from_utf8_lossy(&bytes).contains("event:") {
                    seen = true;
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(seen, "SSE never produced an event");
    drop(response);

    let result = wait_run(&bridge, &bridge.token, id, Duration::from_secs(15)).await?;
    assert_eq!(result["status"], "cancelled", "{result}");

    let mut dead = false;
    for _ in 0..100 {
        if !process_is_alive(pid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dead, "host process {pid} survived disconnect cancellation");
    Ok(())
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let pid = pid.to_string();
    std::process::Command::new("kill")
        .args(["-0", pid.as_str()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let output = std::process::Command::new("tasklist")
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout).contains(pid.to_string().as_str()),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Artifacts

#[tokio::test]
async fn artifacts_upload_download_delete_and_pin() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let (status, meta) = upload(&bridge, &bridge.token, "note.txt", b"artifact bytes").await?;
    assert_eq!(status, 201);
    let id = meta["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    assert_eq!(meta["size"], 14_u64);
    assert_eq!(meta["name"], "note.txt");

    let (status, bytes, etag) = download(&bridge, &bridge.token, id, None).await?;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"artifact bytes");
    let etag = etag.ok_or_else(|| boxed("no etag".into()))?;
    let (status, _, _) = download(&bridge, &bridge.token, id, Some(&etag)).await?;
    assert_eq!(status, 304);

    let (status, _) = get_json(&bridge, &format!("/v1/artifacts/{id}"), &bridge.token).await?;
    assert_eq!(status, 200);
    let (status, page) = get_json(&bridge, "/v1/artifacts?limit=10", &bridge.token).await?;
    assert_eq!(status, 200);
    assert!(
        page["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["id"] == id))
    );

    let response = http()
        .delete(format!("{}/v1/artifacts/{id}", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert_eq!(response.status(), 204);
    let (status, _) = get_json(&bridge, &format!("/v1/artifacts/{id}"), &bridge.token).await?;
    assert_eq!(status, 404);

    let (status, _) = get_json(&bridge, "/v1/artifacts/not-an-artifact", &bridge.token).await?;
    assert_eq!(status, 404);

    // An artifact used by an active run cannot be deleted.
    let (status, pinned) = upload(&bridge, &bridge.token, "pinned.txt", b"pinned").await?;
    assert_eq!(status, 201);
    let pinned_id = pinned["id"].as_str().ok_or_else(|| boxed("no id".into()))?;
    let body = json!({
        "mode": "workspace",
        "script": "await new Promise((resolve) => setTimeout(resolve, 60_000));",
        "inputs": [{ "path": "pinned.txt", "artifact_id": pinned_id }],
        "timeout_ms": 60_000
    });
    let (status, run, _) = create_run(&bridge, &bridge.token, &body, None).await?;
    assert_eq!(status, 202);
    let run_id = run["id"]
        .as_str()
        .ok_or_else(|| boxed("no run id".into()))?;

    let response = http()
        .delete(format!("{}/v1/artifacts/{pinned_id}", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert_eq!(response.status(), 409);

    let response = http()
        .delete(format!("{}/v1/runs/{run_id}", bridge.base))
        .header("authorization", bearer(&bridge.token))
        .send()
        .await?;
    assert!(matches!(
        response.status(),
        StatusCode::OK | StatusCode::ACCEPTED
    ));
    wait_run(&bridge, &bridge.token, run_id, Duration::from_secs(15)).await?;

    let mut deleted = false;
    for _ in 0..50 {
        let response = http()
            .delete(format!("{}/v1/artifacts/{pinned_id}", bridge.base))
            .header("authorization", bearer(&bridge.token))
            .send()
            .await?;
        if response.status() == StatusCode::NO_CONTENT {
            deleted = true;
            break;
        }
        assert_eq!(response.status(), StatusCode::CONFLICT);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(deleted, "artifact stayed pinned after the run finished");
    Ok(())
}

// ---------------------------------------------------------------------------
// Documentation

#[tokio::test]
async fn openapi_and_docs_are_public_and_complete() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let response = http()
        .get(format!("{}/openapi.json", bridge.base))
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    let spec: Value = response.json().await?;
    assert_eq!(spec["openapi"], "3.1.0");
    for path in [
        "/v1/capabilities",
        "/v1/runs",
        "/v1/runs/{id}",
        "/v1/runs/{id}/events",
        "/v1/artifacts",
        "/v1/artifacts/{id}/content",
        "/mcp",
    ] {
        assert!(spec["paths"].get(path).is_some(), "missing {path}");
    }
    assert!(spec["components"]["securitySchemes"]["BearerAuth"].is_object());

    let response = http().get(format!("{}/docs", bridge.base)).send().await?;
    assert_eq!(response.status(), 200);
    let body = response.text().await?;
    assert!(body.contains("ego-bridge API"));
    assert!(!body.contains("egb_"), "docs must not embed a token");
    Ok(())
}

// ---------------------------------------------------------------------------
// MCP client compatibility (mirror mode)

#[tokio::test]
async fn serve_lifecycle_runs_past_ten_seconds_and_cancels_active_run() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("host");
    let ego_browser = write_fake_ego_browser(dir.path())?;
    let token = TokenStore::new(home.join("tokens.json")).add("serve-test", Scope::Execute)?;
    let addr = free_addr()?;
    let base = format!("http://{addr}");
    let options = standalone_options(home.clone(), ego_browser, addr);
    let (shutdown, wait) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        ego_bridge::server::serve_with_shutdown(options, async move {
            let _ = wait.await;
        })
        .await
    });
    wait_health(&base, Duration::from_secs(10)).await?;
    tokio::time::sleep(Duration::from_millis(12_500)).await;
    assert!(
        !task.is_finished(),
        "serve() exited before the 12s endurance check"
    );
    wait_health(&base, Duration::from_secs(3)).await?;

    let work = tempfile::tempdir()?;
    let pid_file = work.path().join("serve-run.pid");
    let script = format!(
        r#"
import fs from "node:fs";
fs.writeFileSync({pid:?}, String(process.pid));
await new Promise((resolve) => setTimeout(resolve, 60_000));
"#,
        pid = pid_file.to_string_lossy()
    );
    let response = http()
        .post(format!("{base}/v1/runs"))
        .header("authorization", bearer(&token))
        .json(&workspace_body(&script, &[]))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let pid = wait_pid_file(&pid_file, Duration::from_secs(10)).await?;

    shutdown.send(()).ok();
    let joined = tokio::time::timeout(Duration::from_secs(15), task).await;
    let joined = joined.map_err(|_| boxed("serve() did not stop in 15s".into()))??;
    joined.map_err(|err| boxed(format!("serve() failed: {err}")))?;
    assert!(
        !process_is_alive(pid),
        "active run child {pid} survived shutdown"
    );
    Ok(())
}

#[tokio::test]
async fn binary_serve_runs_past_ten_seconds_and_stops_active_run() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("host");
    let config_path = dir.path().join("config.yaml");
    let ego_browser = write_fake_ego_browser(dir.path())?;
    let token = TokenStore::new(home.join("tokens.json")).add("serve-proc", Scope::Execute)?;
    let addr = free_addr()?;
    let base = format!("http://{addr}");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ego-bridge"))
        .env("EGO_BRIDGE_NO_WT_TAB", "1")
        .arg("serve")
        .arg("--config")
        .arg(&config_path)
        .arg("--listen")
        .arg(addr.to_string())
        .arg("--ego-browser")
        .arg(&ego_browser)
        .env("EGO_BRIDGE_HOME", &home)
        .env("EGO_BRIDGE_NO_BROWSER", "1")
        .env("EGO_BRIDGE_ALLOW_ELEVATED", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    wait_health(&base, Duration::from_secs(10)).await?;
    tokio::time::sleep(Duration::from_millis(12_500)).await;
    assert!(
        child.try_wait()?.is_none(),
        "serve binary exited before the 12s endurance check"
    );
    wait_health(&base, Duration::from_secs(3)).await?;

    let work = tempfile::tempdir()?;
    let pid_file = work.path().join("binary-run.pid");
    let script = format!(
        r#"
import fs from "node:fs";
fs.writeFileSync({pid:?}, String(process.pid));
await new Promise((resolve) => setTimeout(resolve, 60_000));
"#,
        pid = pid_file.to_string_lossy()
    );
    let response = http()
        .post(format!("{base}/v1/runs"))
        .header("authorization", bearer(&token))
        .json(&workspace_body(&script, &[]))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let pid = wait_pid_file(&pid_file, Duration::from_secs(10)).await?;

    #[cfg(unix)]
    {
        let pid_arg = child.id().unwrap_or_default().to_string();
        let status = std::process::Command::new("kill")
            .args(["-TERM", pid_arg.as_str()])
            .status()?;
        assert!(status.success(), "kill -TERM failed");
    }
    #[cfg(windows)]
    child.kill().await?;

    let waited = tokio::time::timeout(Duration::from_secs(15), child.wait()).await;
    let _status = waited.map_err(|_| boxed("serve binary did not stop in 15s".into()))??;
    #[cfg(unix)]
    assert!(_status.success(), "serve binary exited with {_status}");
    let mut dead = false;
    for _ in 0..100 {
        if !process_is_alive(pid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dead, "active run child {pid} survived server shutdown");
    Ok(())
}

#[tokio::test]
async fn simple_commands_keep_ego_browser_streams() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let version = client(&bridge, &bridge.token, &["--version"], None).await?;
    assert_eq!(version.code, Some(0));
    assert_eq!(version.stdout, "");
    assert_eq!(version.stderr, "ego-browser 0.0.0-fake\n");

    let skill = client(
        &bridge,
        &bridge.token,
        &["--ego-server-name=app-a", "skill"],
        None,
    )
    .await?;
    assert_eq!(skill.stdout, "fake guide\n");
    assert_eq!(skill.stderr, "server=app-a\n");

    let help = client(&bridge, &bridge.token, &["help", "nodejs"], None).await?;
    assert_eq!(help.stderr, "help:nodejs\n");

    let (status, version) = get_json(&bridge, "/v1/ego/version", &bridge.token).await?;
    assert_eq!(status, 200);
    assert_eq!(version["stderr"], "ego-browser 0.0.0-fake\n");
    let (status, skill) = get_json(&bridge, "/v1/ego/skill", &bridge.token).await?;
    assert_eq!(status, 200);
    assert_eq!(skill["stdout"], "fake guide\n");
    let (status, help) = get_json(&bridge, "/v1/ego/help?topic=nodejs", &bridge.token).await?;
    assert_eq!(status, 200);
    assert_eq!(help["stderr"], "help:nodejs\n");

    let audit = std::fs::read_to_string(bridge.home.join("audit.jsonl"))?;
    for operation in ["version", "skill", "help"] {
        assert!(
            audit.contains(&format!("\"operation\":\"{operation}\"")),
            "missing {operation} audit: {audit}"
        );
    }
    assert!(
        !audit.contains("\"script\":"),
        "script body was audited by default"
    );
    Ok(())
}

#[tokio::test]
async fn host_only_commands_are_refused_without_contacting_the_host() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    for command in ["upgrade", "import"] {
        let run = client(&bridge, &bridge.token, &[command], None).await?;
        assert_eq!(run.code, Some(1));
        assert!(
            run.stderr.contains("not available through ego-bridge"),
            "{}",
            run.stderr
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn scripts_use_caller_paths_and_files_round_trip() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let work = tempfile::tempdir()?;
    let work = work.path().canonicalize()?;
    let input = work.join("in.txt");
    let hidden = work.join("in.txt.hidden");
    let out_dir = work.join("out");
    std::fs::write(&input, "hello from the client")?;
    std::fs::create_dir(&out_dir)?;
    let output = out_dir.join("nested/result.txt");

    let script = format!(
        r#"
const real = process.getBuiltinModule("node:fs");
const fs = await import("node:fs/promises");
real.renameSync("{input}", "{hidden}");
try {{
  const text = await fs.readFile("{input}", "utf8");
  const viaUrl = await fs.readFile(new URL("file://{input}"), "utf8");
  await fs.mkdir("{out_dir}/nested", {{ recursive: true }});
  await fs.writeFile("{output}", text.toUpperCase());
  const realpath = await fs.realpath("{output}");
  let missing = null;
  try {{ await fs.readFile("{out_dir}/missing.txt"); }} catch (err) {{ missing = err.path; }}
  console.log(JSON.stringify({{
    text,
    viaUrl,
    realpath,
    missing,
    directOnHost: real.existsSync("{output}"),
  }}));
}} finally {{
  real.renameSync("{hidden}", "{input}");
}}
"#,
        input = input.display(),
        hidden = hidden.display(),
        out_dir = out_dir.display(),
        output = output.display(),
    );
    let run = client(&bridge, &bridge.token, &["nodejs"], Some(&script)).await?;
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    let report: Value = serde_json::from_str(run.stdout.trim())?;
    assert_eq!(report["text"], "hello from the client");
    assert_eq!(report["viaUrl"], "hello from the client");
    assert_eq!(report["realpath"], output.to_string_lossy().as_ref());
    assert_eq!(
        report["missing"],
        format!("{}/missing.txt", out_dir.display())
    );
    assert_eq!(report["directOnHost"], false);
    assert_eq!(std::fs::read_to_string(&output)?, "HELLO FROM THE CLIENT");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn static_fs_imports_use_caller_paths() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(30)).await?;
    let work = tempfile::tempdir()?;
    let work = work.path().canonicalize()?;
    let input = work.join("in.txt");
    let hidden = work.join("in.txt.hidden");
    let output = work.join("out.txt");
    std::fs::write(&input, "static")?;

    let script = format!(
        r#"import {{ readFileSync, writeFileSync, existsSync }} from "node:fs";
import {{ readFile }} from "node:fs/promises";
const real = process.getBuiltinModule("node:fs");
real.renameSync("{input}", "{hidden}");
try {{
  writeFileSync("{output}", readFileSync("{input}", "utf8") + (await readFile("{input}", "utf8")));
  console.log(JSON.stringify({{ seen: existsSync("{input}"), direct: real.existsSync("{output}") }}));
}} finally {{
  real.renameSync("{hidden}", "{input}");
}}
"#,
        input = input.display(),
        hidden = hidden.display(),
        output = output.display(),
    );
    let run = client(&bridge, &bridge.token, &["nodejs"], Some(&script)).await?;
    assert_eq!(run.code, Some(0), "stderr: {}", run.stderr);
    assert_eq!(run.stdout.trim(), r#"{"seen":true,"direct":false}"#);
    assert_eq!(std::fs::read_to_string(&output)?, "staticstatic");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_client_that_disconnects_cancels_its_run() -> TestResult {
    let bridge = start_bridge(Duration::from_secs(60)).await?;
    let work = tempfile::tempdir()?;
    let pid_file = work.path().join("pid");
    let script = format!(
        r#"process.getBuiltinModule("node:fs").writeFileSync("{}", String(process.pid));
await new Promise((r) => setTimeout(r, 60_000));"#,
        pid_file.display()
    );
    let client_home = tempfile::tempdir()?;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ego-bridge"))
        .env("EGO_BRIDGE_NO_WT_TAB", "1")
        .args(["client", "nodejs", "-e", script.as_str()])
        .env("EGO_BRIDGE_HOME", client_home.path())
        .env("EGO_BRIDGE_URL", &bridge.mcp_url)
        .env("EGO_BRIDGE_TOKEN", &bridge.token)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let mut pid = None;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(value) = text.trim().parse::<u32>()
        {
            pid = Some(value);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pid = pid.ok_or_else(|| boxed("the script never started".into()))?;
    child.kill().await?;

    let mut stopped = false;
    for _ in 0..50 {
        if !process_is_alive(pid) {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        stopped,
        "host run {pid} kept going after the client disconnected"
    );
    Ok(())
}
