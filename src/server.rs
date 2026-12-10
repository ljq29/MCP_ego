//! `ego-bridge serve`: an MCP server over Streamable HTTP plus the versioned
//! REST API. Both use [`crate::run::RunManager`] for execution.

use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::artifact::ArtifactStore;
use crate::audit::{AuditConfig, AuditLog, AuditRecord, now_rfc3339};
use crate::auth::AuthState;
use crate::config;
use crate::hex;
use crate::protocol::{FilePayload, HelpArgs, NodejsArgs, RunResult, ServerArgs};
use crate::rest::{self, AppState};
use crate::run::{ExecutionError, InputFile, InputSource, ManagerOptions, RunManager, RunSpec};
use crate::runner::{self, Invocation, RunError};
use crate::tokens::{Principal, TokenStore};

pub use crate::options::ServeOptions;

const INSTRUCTIONS: &str = "\
This server drives the ego lite browser on a remote host, exactly like the local `ego-browser` command.
1. Call `skill` once and follow the guide it returns. Wherever the guide says to run
   `ego-browser nodejs`, call the `nodejs` tool with the same script instead.
2. `nodejs` defaults to workspace mode: the script runs in an empty per-run working
   directory, `files` are written to relative paths, and only the relative paths in
   `outputs` come back. No preamble is injected and no SDK is patched. Scripts should
   use relative paths.
3. For scripts written against absolute paths, pass `mode: \"mirror\"`; that is the
   compatibility mode used by the bundled `ego-browser` client. It maps absolute
   caller paths into a per-run mirror and returns every changed file.
4. `help` and `version` mirror `ego-browser help [topic]` and `ego-browser --version`.
5. The REST API (see /docs) exposes the same execution core with async runs, SSE
   output, and uploaded/downloadable artifacts.";

/// The authenticated MCP client, read from request extensions.
fn client_name(parts: &http::request::Parts) -> String {
    parts
        .extensions
        .get::<Principal>()
        .map_or_else(|| "unknown".to_owned(), |principal| principal.name.clone())
}

fn invalid(err: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(err.to_string(), None)
}

fn internal(err: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(err.to_string(), None)
}

fn image_mime(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext)?;
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Text for MCP clients plus the full result as structured content, which
/// the `ego-browser` client reads.
fn to_tool_result(result: &RunResult) -> Result<CallToolResult, ErrorData> {
    let mut text = result.stdout.clone();
    if !result.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&result.stderr);
    }
    if result.exit_code != 0 {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("[exit code {}]", result.exit_code));
    }
    let mut content = vec![ContentBlock::text(text)];
    for file in &result.files {
        let size = file.content_base64.len() / 4 * 3;
        content.push(ContentBlock::text(format!(
            "[file written] {} (~{size} bytes, see structuredContent.files)",
            file.path
        )));
        if let Some(mime) = image_mime(&file.path) {
            content.push(ContentBlock::image(file.content_base64.clone(), mime));
        }
    }
    let mut tool_result = if result.exit_code == 0 {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    };
    tool_result.structured_content = Some(serde_json::to_value(result).map_err(internal)?);
    Ok(tool_result)
}

#[derive(Clone)]
pub struct Bridge {
    state: AppState,
    tool_router: ToolRouter<Self>,
}

impl Bridge {
    fn new(state: AppState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    async fn audit(&self, record: AuditRecord<'_>) {
        if let Err(err) = self.state.audit.append(&record).await {
            tracing::error!(%err, "write audit log");
        }
    }

    /// Run a command that needs no files, under the concurrency limit.
    async fn run_simple(
        &self,
        tool: &str,
        client: &str,
        server_name: Option<&str>,
        invocation: Result<Invocation, RunError>,
        cancel: &CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        let started = Instant::now();
        let outcome = async {
            let invocation = invocation.map_err(|err| match err {
                RunError::InvalidServerName(message) => invalid(message),
                RunError::InvalidInputType(message) => invalid(message),
                other => internal(other),
            })?;
            let output = self
                .state
                .manager
                .run_command(invocation, cancel)
                .await
                .map_err(internal)?;
            Ok::<_, ErrorData>(RunResult {
                exit_code: output.exit_code,
                stdout: output.stdout,
                stderr: output.stderr,
                files: Vec::new(),
            })
        }
        .await;
        let error = outcome.as_ref().err().map(|err| err.message.to_string());
        self.audit(AuditRecord {
            time: now_rfc3339(),
            request_id: None,
            client,
            transport: "mcp",
            operation: tool,
            mode: None,
            run_id: None,
            server_name,
            script_sha256: None,
            script_bytes: None,
            script: None,
            files_in: Vec::new(),
            files_out: Vec::new(),
            exit_code: outcome.as_ref().ok().map(|result| result.exit_code),
            status: None,
            duration_ms: started.elapsed().as_millis(),
            error: error.as_deref(),
        })
        .await;
        to_tool_result(&outcome?)
    }

    async fn run_script(
        &self,
        client: &str,
        args: &NodejsArgs,
        cancel: &CancellationToken,
    ) -> Result<RunResult, ErrorData> {
        let started = Instant::now();
        let outcome = self.execute_script(args, cancel).await;
        let error = outcome.as_ref().err().map(|err| err.message.to_string());
        let files_out: Vec<&str> = outcome
            .as_ref()
            .map(|result| result.files.iter().map(|file| file.path.as_str()).collect())
            .unwrap_or_default();
        let script_sha256 = hex::hex(&Sha256::digest(args.script.as_bytes()));
        self.audit(AuditRecord {
            time: now_rfc3339(),
            request_id: None,
            client,
            transport: "mcp",
            operation: "nodejs",
            mode: Some(args.mode.as_str()),
            run_id: None,
            server_name: args.server_name.as_deref(),
            script_sha256: Some(&script_sha256),
            script_bytes: Some(args.script.len()),
            script: self.state.audit.script_body(&args.script),
            files_in: args.files.iter().map(|file| file.path.as_str()).collect(),
            files_out,
            exit_code: outcome.as_ref().ok().map(|result| result.exit_code),
            status: None,
            duration_ms: started.elapsed().as_millis(),
            error: error.as_deref(),
        })
        .await;
        outcome
    }

    async fn execute_script(
        &self,
        args: &NodejsArgs,
        cancel: &CancellationToken,
    ) -> Result<RunResult, ErrorData> {
        let timeout = match args.timeout_ms {
            Some(0) => return Err(invalid("timeout_ms must be at least 1")),
            Some(millis) => Duration::from_millis(millis).min(self.state.manager.max_timeout()),
            None => self.state.manager.default_timeout(),
        };
        let mut inputs = Vec::with_capacity(args.files.len());
        for file in &args.files {
            let bytes = BASE64.decode(&file.content_base64).map_err(|err| {
                invalid(format!("input {} is not valid base64: {err}", file.path))
            })?;
            inputs.push(InputFile {
                path: file.path.clone(),
                source: InputSource::Inline(bytes),
            });
        }
        let spec = RunSpec {
            mode: args.mode,
            script: args.script.clone(),
            server_name: args.server_name.clone(),
            print: args.print,
            strip_types: args.strip_types,
            input_type: args.input_type.clone(),
            timeout,
            inputs,
            dirs: args.dirs.clone(),
            outputs: args.outputs.clone(),
        };
        let outcome = self
            .state
            .manager
            .execute_once(spec, cancel)
            .await
            .map_err(map_execution_error)?;
        let mut stderr = outcome.stderr;
        if !outcome.missing.is_empty() {
            stderr.push_str(&format!(
                "ego-bridge: declared outputs not found: {}\n",
                outcome.missing.join(", ")
            ));
        }
        Ok(RunResult {
            exit_code: outcome.exit_code,
            stdout: outcome.stdout,
            stderr,
            files: outcome
                .files
                .into_iter()
                .map(|file| FilePayload {
                    path: file.path,
                    content_base64: BASE64.encode(file.bytes),
                })
                .collect(),
        })
    }
}

fn map_execution_error(err: ExecutionError) -> ErrorData {
    match err {
        ExecutionError::Spec(err) => invalid(err),
        ExecutionError::Run(RunError::InvalidServerName(message)) => invalid(message),
        ExecutionError::Run(RunError::InvalidInputType(message)) => invalid(message),
        ExecutionError::TooManyRuns => ErrorData::invalid_params(
            "too many queued or running runs; retry later",
            Some(serde_json::json!({
                "code": "too_many_runs",
                "retryable": true,
            })),
        ),
        ExecutionError::Cancelled => ErrorData::invalid_params(
            "run cancelled before start",
            Some(serde_json::json!({
                "code": "cancelled",
                "retryable": true,
            })),
        ),
        other => internal(other),
    }
}

#[tool_router]
impl Bridge {
    #[tool(
        description = "Same as `ego-browser skill`: print the ego-browser usage guide for the host's ego lite version. Read it before your first `nodejs` call."
    )]
    async fn skill(
        &self,
        Parameters(args): Parameters<ServerArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        let server_name = args.server_name.as_deref();
        self.run_simple(
            "skill",
            &client,
            server_name,
            runner::skill(server_name),
            &context.ct,
        )
        .await
    }

    #[tool(description = "Same as `ego-browser help [topic]`.")]
    async fn help(
        &self,
        Parameters(args): Parameters<HelpArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        self.run_simple(
            "help",
            &client,
            args.server_name.as_deref(),
            runner::help(&args),
            &context.ct,
        )
        .await
    }

    #[tool(
        description = "Same as `ego-browser --version`: ego lite, Chromium and Node versions on the host."
    )]
    async fn version(
        &self,
        Parameters(args): Parameters<ServerArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        let server_name = args.server_name.as_deref();
        self.run_simple(
            "version",
            &client,
            server_name,
            runner::version(server_name),
            &context.ct,
        )
        .await
    }

    #[tool(
        description = "Same as `ego-browser nodejs`: run a browser script with the ego-browser API on the host. Default `mode` is `workspace`: relative `files` are uploaded into a fresh working directory, relative `outputs` (files or directories) are returned, and nothing else is exposed. `mode: \"mirror\"` is the compatibility mode for absolute caller paths."
    )]
    async fn nodejs(
        &self,
        Parameters(args): Parameters<NodejsArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        let result = self.run_script(&client, &args, &context.ct).await?;
        to_tool_result(&result)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ego-bridge", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

fn build_mcp_config(
    options: &ServeOptions,
    cancel: CancellationToken,
) -> StreamableHttpServerConfig {
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    hosts.extend(options.allowed_hosts.iter().cloned());
    let mut config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(hosts)
        .with_sse_keep_alive(Some(Duration::from_secs(15)))
        // Stateless: every call stands alone, and a client that disconnects
        // cancels its run (rmcp only cancels on disconnect without sessions).
        .with_legacy_session_mode(false)
        .with_cancellation_token(cancel.child_token());
    config.max_request_body_bytes = options.max_request_bytes;
    config
}

/// The router plus the manager, so `serve` and tests can cancel runs on
/// shutdown.
pub struct AppHandle {
    pub router: axum::Router,
    pub manager: Arc<RunManager>,
}

/// Build the HTTP app and return its run manager.
pub fn app_with_manager(
    options: &ServeOptions,
    cancel: CancellationToken,
) -> std::io::Result<AppHandle> {
    options
        .validate()
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    std::fs::create_dir_all(&options.home)?;
    config::restrict_dir(&options.home)?;

    let cleaner_cancel = cancel.clone();
    let artifacts = Arc::new(ArtifactStore::new(
        options.home.join("artifacts"),
        options.max_artifact_store_bytes,
        options.max_artifact_bytes,
        options.artifact_ttl,
    )?);
    let audit = Arc::new(AuditLog::new(
        config::audit_path(&options.home),
        AuditConfig {
            include_script_body: options.audit_script_body,
            max_bytes: options.max_audit_bytes,
        },
    ));
    let manager = Arc::new(RunManager::new(ManagerOptions {
        home: options.home.clone(),
        ego_browser: options.ego_browser.clone(),
        max_concurrent_runs: options.max_concurrent_runs,
        max_queued_runs: options.max_queued_runs,
        default_timeout: options.default_timeout,
        max_timeout: options.max_timeout,
        max_stream_bytes: options.max_stream_bytes,
        max_output_file_bytes: options.max_output_file_bytes,
        max_input_bytes: u64::try_from(options.max_request_bytes).unwrap_or(u64::MAX),
        event_buffer_bytes: options.event_buffer_bytes,
        artifact_store: Arc::clone(&artifacts),
        audit: Arc::clone(&audit),
    })?);

    let state = AppState {
        manager: Arc::clone(&manager),
        artifacts: Arc::clone(&artifacts),
        options: Arc::new(options.clone()),
        auth: AuthState {
            tokens: TokenStore::new(config::tokens_path(&options.home)),
            allow_query_token: options.allow_query_token,
            home: options.home.clone(),
        },
        audit,
    };

    let cleaner_artifacts = Arc::clone(&artifacts);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = cleaner_cancel.cancelled() => break,
                _ = ticker.tick() => cleaner_artifacts.prune_expired(),
            }
        }
    });

    let mcp_config = build_mcp_config(options, cancel);
    let factory_state = state.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Bridge::new(factory_state.clone())),
        Arc::new(LocalSessionManager::default()),
        mcp_config,
    );
    let protected = rest::protected_routes().layer(middleware::from_fn_with_state(
        state.clone(),
        rest::require_auth,
    ));
    let mcp_router =
        Router::<AppState>::new()
            .nest_service("/mcp", mcp)
            .layer(middleware::from_fn_with_state(
                state.clone(),
                rest::require_execute_auth,
            ));

    if options.allow_query_token {
        tracing::warn!(
            "query-string bearer tokens are enabled; URLs containing them may leak through logs and history"
        );
    }
    if !options.cors_origins.is_empty() {
        tracing::info!(origins = ?options.cors_origins, "CORS enabled for explicit origins");
    }

    let manager = Arc::clone(&state.manager);
    let router = Router::new()
        .merge(rest::public_routes())
        .merge(protected)
        .merge(mcp_router)
        .merge(crate::setup::routes())
        .fallback(rest::fallback)
        .method_not_allowed_fallback(rest::method_not_allowed)
        .layer(DefaultBodyLimit::max(options.max_request_bytes))
        .layer(middleware::from_fn_with_state(state.clone(), rest::cors))
        .layer(middleware::from_fn(rest::request_id))
        .with_state(state);
    Ok(AppHandle { router, manager })
}

/// Router-only convenience used by tests and embedders.
pub fn app(options: &ServeOptions, cancel: CancellationToken) -> std::io::Result<axum::Router> {
    app_with_manager(options, cancel).map(|handle| handle.router)
}
pub async fn serve(options: ServeOptions) -> anyhow::Result<()> {
    serve_with_shutdown(options, wait_for_signal()).await
}

/// Serve until the supplied shutdown future resolves. The 10-second drain
/// limit starts only after shutdown, so a normal server runs indefinitely.
pub async fn serve_with_shutdown<F>(options: ServeOptions, shutdown: F) -> anyhow::Result<()>
where
    F: Future<Output = ()>,
{
    let cancel = CancellationToken::new();
    let handle = app_with_manager(&options, cancel.clone())?;
    let manager = Arc::clone(&handle.manager);
    let listener = tokio::net::TcpListener::bind(options.listen).await?;
    tracing::info!(
        listen = %listener.local_addr()?,
        ego_browser = %options.ego_browser.display(),
        home = %options.home.display(),
        "ego-bridge serving MCP at /mcp and REST at /v1 (docs: /docs)"
    );
    let shutdown_cancel = cancel.clone();
    let server = axum::serve(listener, handle.router)
        .with_graceful_shutdown(async move { cancel.cancelled_owned().await })
        .into_future();
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => result,
        _ = shutdown => {
            // Stop admitting new REST/MCP work, cancel queued and active runs,
            // then let axum drain. SSE streams end when their run closes.
            manager.cancel_all();
            shutdown_cancel.cancel();
            match tokio::time::timeout(Duration::from_secs(10), &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!("HTTP shutdown exceeded 10s; continuing run cleanup");
                    Ok(())
                }
            }
        }
    };
    manager.shutdown(Duration::from_secs(3)).await;
    result?;
    Ok(())
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!(%err, "install SIGTERM handler");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        let close = ctrl_close();
        let shutdown = ctrl_shutdown();
        let interrupt = ctrl_break();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match close {
                    Ok(mut signal) => { signal.recv().await; }
                    Err(_) => std::future::pending::<()>().await,
                }
            } => {
                tracing::warn!("console close requested; attempting graceful shutdown");
            }
            _ = async {
                match shutdown {
                    Ok(mut signal) => { signal.recv().await; }
                    Err(_) => std::future::pending::<()>().await,
                }
            } => {
                tracing::warn!("system shutdown requested; attempting graceful shutdown");
            }
            _ = async {
                match interrupt {
                    Ok(mut signal) => { signal.recv().await; }
                    Err(_) => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::map_execution_error;
    use crate::run::ExecutionError;
    use rmcp::model::ErrorCode;

    #[test]
    fn admission_rejections_use_invalid_params_with_a_retryable_code() {
        let error = map_execution_error(ExecutionError::TooManyRuns);
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(
            error.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("too_many_runs")
        );
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data["retryable"].as_bool()),
            Some(true)
        );
    }
}
