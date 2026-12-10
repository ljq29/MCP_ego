//! Versioned REST API (`/v1`), SSE streaming, artifact transfer, OpenAPI and
//! the self-contained documentation UI.
//!
//! Handlers only coordinate: execution lives in [`crate::run::RunManager`], the
//! same core the MCP tools use.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Extension, FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::artifact::{ArtifactError, ArtifactMeta, ArtifactPage, ArtifactStore};
use crate::audit::{AuditLog, AuditRecord, now_rfc3339};
use crate::auth::{AuthState, optional_principal, presented_token, principal_for_token};
use crate::hex;
use crate::options::{MAX_IDEMPOTENCY_KEY, MAX_INPUTS, MAX_OUTPUTS, ServeOptions};
use crate::protocol::{HelpArgs, RunMode};
use crate::run::{RunManager, RunRecord, RunSpec, RunStatus, SpecError, SubmitError};
use crate::runner::{self, RunError};
use crate::tokens::{Principal, Scope};

/// Errors and request IDs are shared with the setup page.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<RunManager>,
    pub artifacts: Arc<ArtifactStore>,
    pub options: Arc<ServeOptions>,
    pub auth: AuthState,
    pub audit: Arc<AuditLog>,
}

#[derive(Debug, Clone)]
pub struct RequestId(pub String);

impl RequestId {
    fn generate() -> Self {
        Self(format!("rid_{}", hex::hex(&rand::random::<[u8; 12]>())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn valid_request_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn request_id_of(request: &Request) -> RequestId {
    request
        .extensions()
        .get::<RequestId>()
        .cloned()
        .unwrap_or_else(RequestId::generate)
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub request_id: Arc<str>,
    pub details: Option<Box<Value>>,
    pub www_authenticate: bool,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn new(
        request_id: &RequestId,
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            request_id: Arc::from(request_id.0.as_str()),
            details: None,
            www_authenticate: false,
            retry_after: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }

    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub fn unauthorized(request_id: &RequestId, message: impl Into<String>) -> Self {
        let mut error = Self::new(
            request_id,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            message,
        );
        error.www_authenticate = true;
        error
    }

    pub fn not_found(request_id: &RequestId, message: impl Into<String>) -> Self {
        Self::new(request_id, StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn bad_request(request_id: &RequestId, message: impl Into<String>) -> Self {
        Self::new(
            request_id,
            StatusCode::BAD_REQUEST,
            "invalid_request",
            message,
        )
    }

    pub fn internal(request_id: &RequestId, message: impl Into<String>) -> Self {
        Self::new(
            request_id,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            message,
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut error = json!({
            "code": self.code,
            "message": self.message,
            "request_id": self.request_id.as_ref(),
        });
        if let Some(details) = self.details {
            error["details"] = *details;
        }
        let mut response = (self.status, Json(json!({ "error": error }))).into_response();
        if let Ok(value) = HeaderValue::from_str(self.request_id.as_ref()) {
            response
                .headers_mut()
                .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
        }
        if self.www_authenticate {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"ego-bridge\""),
            );
        }
        if let Some(seconds) = self.retry_after
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

/// JSON extractor with structured rejections and the request ID.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let rid = request_id_of(&request);
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(|rejection| {
                let status = rejection.into_response().status();
                let code = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    "body_too_large"
                } else {
                    "invalid_body"
                };
                ApiError::new(&rid, status, code, "request body could not be read")
            })?;
        serde_json::from_slice(&bytes).map(ApiJson).map_err(|err| {
            ApiError::new(
                &rid,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                format!("invalid JSON body: {err}"),
            )
            .with_details(json!({ "line": err.line(), "column": err.column() }))
        })
    }
}

/// Path extractor with a structured rejection for invalid UTF-8/percent
/// encoding. Route IDs are generated safe values; this only protects the API
/// error contract against hostile paths.
pub struct ApiPath(pub String);

impl<S> FromRequestParts<S> for ApiPath
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let rid = parts
            .extensions
            .get::<RequestId>()
            .cloned()
            .unwrap_or_else(RequestId::generate);
        match Path::<String>::from_request_parts(parts, state).await {
            Ok(Path(value)) => Ok(ApiPath(value)),
            Err(rejection) => {
                let status = rejection.into_response().status();
                Err(ApiError::new(
                    &rid,
                    status,
                    "invalid_path",
                    "path parameter is not valid UTF-8 or percent-encoding",
                ))
            }
        }
    }
}

/// Add a request ID to the request and every response.
pub async fn request_id(mut request: Request, next: Next) -> Response {
    let incoming = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| valid_request_id(value))
        .map(str::to_owned);
    let id = incoming.map_or_else(RequestId::generate, RequestId);
    request.extensions_mut().insert(id.clone());
    let mut response = next.run(request).await;
    if let Ok(value) = HeaderValue::from_str(&id.0) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    response
}

/// CORS is off unless exact origins were configured. Preflight requests are
/// answered before authentication, and only matching origins get headers.
pub async fn cors(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if state.options.cors_origins.is_empty() {
        return next.run(request).await;
    }
    let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    else {
        return next.run(request).await;
    };
    let normalized = crate::options::normalize_origin(&origin);
    let allowed = state
        .options
        .cors_origins
        .iter()
        .any(|candidate| crate::options::normalize_origin(candidate) == normalized);
    if !allowed {
        return next.run(request).await;
    }
    let preflight = request.method() == axum::http::Method::OPTIONS
        && request
            .headers()
            .contains_key("access-control-request-method");
    if preflight {
        let mut response = StatusCode::NO_CONTENT.into_response();
        add_cors_headers(response.headers_mut(), &origin);
        return response;
    }
    let mut response = next.run(request).await;
    add_cors_headers(response.headers_mut(), &origin);
    response
}

fn add_cors_headers(headers: &mut HeaderMap, origin: &str) {
    if let Ok(value) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "authorization, content-type, idempotency-key, last-event-id, x-artifact-name, x-request-id",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("x-request-id, location, retry-after, etag"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
}

async fn authenticate_request(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    rid: &RequestId,
) -> Result<(Principal, String), ApiError> {
    let Some(token) = presented_token(headers, uri, state.auth.allow_query_token) else {
        return Err(ApiError::unauthorized(rid, "missing bearer token"));
    };
    match principal_for_token(&state.auth, &token).await {
        Ok(Some(principal)) => Ok((principal, token)),
        Ok(None) => Err(ApiError::unauthorized(
            rid,
            "invalid or revoked bearer token",
        )),
        Err(err) => {
            tracing::error!(%err, "read token store");
            Err(ApiError::internal(rid, "could not verify the bearer token"))
        }
    }
}

/// Authenticate any valid token. Handlers enforce their own minimum scope.
pub async fn require_auth(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let rid = request_id_of(&request);
    match authenticate_request(&state, request.headers(), request.uri(), &rid).await {
        Ok((principal, _)) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(err) => err.into_response(),
    }
}

/// Authenticate and require at least the `execute` scope. Used by `/mcp`,
/// whose tools run host processes.
pub async fn require_execute_auth(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let rid = request_id_of(&request);
    match authenticate_request(&state, request.headers(), request.uri(), &rid).await {
        Ok((principal, _)) => {
            if let Err(err) = require_scope(&principal, Scope::Execute, &rid) {
                return err.into_response();
            }
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(err) => err.into_response(),
    }
}

pub fn require_scope(
    principal: &Principal,
    required: Scope,
    rid: &RequestId,
) -> Result<(), ApiError> {
    if principal.scope >= required {
        return Ok(());
    }
    Err(ApiError::new(
        rid,
        StatusCode::FORBIDDEN,
        "forbidden",
        format!("this operation requires the {required} scope"),
    )
    .with_details(json!({
        "required": required,
        "granted": principal.scope,
    })))
}

fn parse_limit(raw: Option<&str>, default: usize) -> Result<usize, String> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let limit: usize = raw
        .parse()
        .map_err(|_| format!("invalid limit {raw:?}; use 1-100"))?;
    if !(1..=100).contains(&limit) {
        return Err(format!("invalid limit {raw:?}; use 1-100"));
    }
    Ok(limit)
}

fn parse_cursor(raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    raw.parse()
        .map(Some)
        .map_err(|_| format!("invalid cursor {raw:?}"))
}

// ---------------------------------------------------------------------------
// Capabilities and ego metadata

async fn capabilities(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
) -> Result<Json<Value>, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    let options = &state.options;
    Ok(Json(json!({
        "api_version": "v1",
        "bridge_version": env!("CARGO_PKG_VERSION"),
        "modes": [RunMode::Workspace, RunMode::Mirror],
        "default_mode": RunMode::Workspace,
        "auth": {
            "scheme": "bearer",
            "scopes": [Scope::ReadOnly, Scope::Execute, Scope::Admin],
            "query_token": state.auth.allow_query_token,
        },
        "features": {
            "async_runs": true,
            "sse_events": true,
            "last_event_id_replay": true,
            "idempotency": true,
            "artifacts": true,
            "workspace_mode": true,
            "mirror_mode": true,
            "cors": !options.cors_origins.is_empty(),
        },
        "limits": {
            "max_request_bytes": options.max_request_bytes,
            "max_script_bytes": options.max_script_bytes,
            "max_inputs": MAX_INPUTS,
            "max_outputs": MAX_OUTPUTS,
            "max_concurrent_runs": options.max_concurrent_runs,
            "max_queued_runs": options.max_queued_runs,
            "default_timeout_ms": u64::try_from(options.default_timeout.as_millis()).unwrap_or(u64::MAX),
            "max_timeout_ms": u64::try_from(options.max_timeout.as_millis()).unwrap_or(u64::MAX),
            "max_stream_bytes": options.max_stream_bytes,
            "max_output_bytes": options.max_output_file_bytes,
            "max_artifact_bytes": options.max_artifact_bytes,
            "max_artifact_store_bytes": options.max_artifact_store_bytes,
            "artifact_ttl_seconds": options.artifact_ttl.as_secs(),
            "event_buffer_bytes": options.event_buffer_bytes,
            "max_idempotency_key_bytes": MAX_IDEMPOTENCY_KEY,
        },
        "links": {
            "openapi": "/openapi.json",
            "docs": "/docs",
            "mcp": "/mcp",
        }
    })))
}

#[derive(Debug, Deserialize)]
struct EgoQuery {
    #[serde(default)]
    server_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HelpQuery {
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    server_name: Option<String>,
}

#[derive(Debug, Serialize)]
struct EgoCommandResponse {
    stdout: String,
    stderr: String,
    exit_code: i32,
    timed_out: bool,
    cancelled: bool,
}

async fn run_metadata_command(
    state: &AppState,
    principal: &Principal,
    rid: &RequestId,
    operation: &'static str,
    server_name: Option<&str>,
    invocation: Result<runner::Invocation, RunError>,
) -> Result<Json<EgoCommandResponse>, ApiError> {
    require_scope(principal, Scope::ReadOnly, rid)?;
    let started = Instant::now();
    let outcome = async {
        let invocation = invocation.map_err(|err| match err {
            RunError::InvalidServerName(message) | RunError::InvalidInputType(message) => {
                ApiError::bad_request(rid, message)
            }
            other => ApiError::internal(rid, other.to_string()),
        })?;
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(30).min(state.manager.default_timeout());
        state
            .manager
            .run_command_with_timeout(invocation, &cancel, timeout)
            .await
            .map_err(|err| ApiError::internal(rid, err.to_string()))
    }
    .await;
    let error = outcome.as_ref().err().map(|err| err.message.clone());
    let (exit_code, status) = match outcome.as_ref() {
        Ok(output) => (
            Some(output.exit_code),
            if output.timed_out {
                "timed_out"
            } else if output.exit_code == 0 {
                "succeeded"
            } else {
                "failed"
            },
        ),
        Err(_) => (None, "failed"),
    };
    let audit = AuditRecord {
        time: now_rfc3339(),
        request_id: Some(rid.as_str()),
        client: &principal.name,
        transport: "http",
        operation,
        mode: None,
        run_id: None,
        server_name,
        script_sha256: None,
        script_bytes: None,
        script: None,
        files_in: Vec::new(),
        files_out: Vec::new(),
        exit_code,
        status: Some(status),
        duration_ms: started.elapsed().as_millis(),
        error: error.as_deref(),
    };
    if let Err(err) = state.audit.append(&audit).await {
        tracing::error!(%err, "write audit log");
    }
    let output = outcome?;
    Ok(Json(EgoCommandResponse {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code: output.exit_code,
        timed_out: output.timed_out,
        cancelled: output.cancelled,
    }))
}

async fn ego_version(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    Query(query): Query<EgoQuery>,
) -> Result<Json<EgoCommandResponse>, ApiError> {
    run_metadata_command(
        &state,
        &principal,
        &rid,
        "version",
        query.server_name.as_deref(),
        runner::version(query.server_name.as_deref()),
    )
    .await
}

async fn ego_skill(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    Query(query): Query<EgoQuery>,
) -> Result<Json<EgoCommandResponse>, ApiError> {
    run_metadata_command(
        &state,
        &principal,
        &rid,
        "skill",
        query.server_name.as_deref(),
        runner::skill(query.server_name.as_deref()),
    )
    .await
}

async fn ego_help(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    Query(query): Query<HelpQuery>,
) -> Result<Json<EgoCommandResponse>, ApiError> {
    let args = HelpArgs {
        topic: query.topic,
        server_name: query.server_name.clone(),
    };
    run_metadata_command(
        &state,
        &principal,
        &rid,
        "help",
        query.server_name.as_deref(),
        runner::help(&args),
    )
    .await
}

// ---------------------------------------------------------------------------
// Runs

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunInputRequest {
    /// Workspace mode: relative target path. Mirror mode: absolute caller path.
    pub path: String,
    pub artifact_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRunRequest {
    #[serde(default)]
    pub mode: RunMode,
    pub script: String,
    #[serde(default)]
    pub server_name: Option<String>,
    #[serde(default)]
    pub print: bool,
    #[serde(default)]
    pub strip_types: bool,
    #[serde(default)]
    pub input_type: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub inputs: Vec<RunInputRequest>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub dirs: Vec<String>,
}

fn request_hash(request: &CreateRunRequest, rid: &RequestId) -> Result<String, ApiError> {
    let bytes = serde_json::to_vec(request)
        .map_err(|err| ApiError::internal(rid, format!("encode request: {err}")))?;
    Ok(hex::hex(&Sha256::digest(&bytes)))
}

fn idempotency_key(headers: &HeaderMap, rid: &RequestId) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| ApiError::bad_request(rid, "Idempotency-Key must be ASCII"))?;
    if value.is_empty() || value.len() > MAX_IDEMPOTENCY_KEY {
        return Err(ApiError::bad_request(
            rid,
            format!("Idempotency-Key must be 1-{MAX_IDEMPOTENCY_KEY} characters"),
        ));
    }
    if !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(ApiError::bad_request(
            rid,
            "Idempotency-Key must contain printable ASCII without spaces",
        ));
    }
    Ok(Some(value.to_owned()))
}

fn spec_from_request(
    request: &CreateRunRequest,
    manager: &RunManager,
    rid: &RequestId,
) -> Result<RunSpec, ApiError> {
    let max_timeout = manager.max_timeout();
    let timeout = match request.timeout_ms {
        Some(0) => {
            return Err(ApiError::bad_request(rid, "timeout_ms must be at least 1"));
        }
        Some(millis) => {
            let requested = Duration::from_millis(millis);
            if requested > max_timeout {
                return Err(ApiError::bad_request(
                    rid,
                    format!(
                        "timeout_ms is {millis}; the maximum is {}",
                        u64::try_from(max_timeout.as_millis()).unwrap_or(u64::MAX)
                    ),
                ));
            }
            requested
        }
        None => manager.default_timeout(),
    };
    let spec = RunSpec {
        mode: request.mode,
        script: request.script.clone(),
        server_name: request.server_name.clone(),
        print: request.print,
        strip_types: request.strip_types,
        input_type: request.input_type.clone(),
        timeout,
        inputs: request
            .inputs
            .iter()
            .map(|input| crate::run::InputFile {
                path: input.path.clone(),
                source: crate::run::InputSource::Artifact(input.artifact_id.clone()),
            })
            .collect(),
        dirs: request.dirs.clone(),
        outputs: request.outputs.clone(),
    };
    Ok(spec)
}

async fn create_run(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<CreateRunRequest>,
) -> Result<Response, ApiError> {
    require_scope(&principal, Scope::Execute, &rid)?;
    let key = idempotency_key(&headers, &rid)?;
    let spec = spec_from_request(&request, &state.manager, &rid)?;
    let hash = request_hash(&request, &rid)?;
    let outcome = state
        .manager
        .submit(
            &principal.name,
            key.as_deref(),
            spec,
            hash,
            Some(rid.0.clone()),
        )
        .map_err(|err| submit_error(err, &rid))?;
    let mut response = (StatusCode::ACCEPTED, Json(outcome.run.clone())).into_response();
    if let Ok(location) = HeaderValue::from_str(&format!("/v1/runs/{}", outcome.run.summary.id)) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    if outcome.replayed {
        response
            .headers_mut()
            .insert("idempotent-replay", HeaderValue::from_static("true"));
    }
    Ok(response)
}

fn submit_error(err: SubmitError, rid: &RequestId) -> ApiError {
    match err {
        SubmitError::Spec(err) => submit_spec_error(err, rid),
        SubmitError::IdempotencyConflict => ApiError::new(
            rid,
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "this Idempotency-Key was already used with a different request",
        ),
        SubmitError::TooManyRuns => ApiError::new(
            rid,
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_runs",
            "too many queued or running runs; retry later",
        )
        .with_retry_after(1),
        SubmitError::Artifact(ArtifactError::NotFound(id)) => {
            ApiError::not_found(rid, format!("artifact {id} was not found"))
        }
        SubmitError::Artifact(err) => artifact_error(err, rid),
    }
}

fn submit_spec_error(err: SpecError, rid: &RequestId) -> ApiError {
    let status = match &err {
        SpecError::ScriptTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::BAD_REQUEST,
    };
    ApiError::new(rid, status, "invalid_request", err.to_string())
}

#[derive(Debug, Deserialize)]
struct ListRunsQuery {
    #[serde(default)]
    limit: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

async fn list_runs(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    Query(query): Query<ListRunsQuery>,
) -> Result<Json<crate::run::RunList>, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    let limit = parse_limit(query.limit.as_deref(), 20)
        .map_err(|message| ApiError::bad_request(&rid, message))?;
    let cursor = parse_cursor(query.cursor.as_deref())
        .map_err(|message| ApiError::bad_request(&rid, message))?;
    let mut statuses = Vec::new();
    if let Some(raw) = query.status.as_deref() {
        for value in raw.split(',') {
            if value.trim().is_empty() {
                continue;
            }
            let status = RunStatus::parse(value).ok_or_else(|| {
                ApiError::bad_request(&rid, format!("unknown run status {value:?}"))
            })?;
            statuses.push(status);
        }
    }
    Ok(Json(state.manager.list(limit, cursor, &statuses)))
}

async fn get_run(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    ApiPath(id): ApiPath,
) -> Result<Json<RunRecord>, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    state
        .manager
        .get(&id)
        .map(Json)
        .ok_or_else(|| ApiError::not_found(&rid, format!("run {id} was not found")))
}

async fn cancel_run(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    ApiPath(id): ApiPath,
) -> Result<Response, ApiError> {
    require_scope(&principal, Scope::Execute, &rid)?;
    match state.manager.cancel(&id).await {
        Ok(record) => {
            audit_cancel(&state, &principal, &rid, &id, record.summary.status).await;
            let status = if record.summary.status.is_terminal() {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            };
            Ok((status, Json(record)).into_response())
        }
        Err(crate::run::CancelError::NotFound) => {
            Err(ApiError::not_found(&rid, format!("run {id} was not found")))
        }
        Err(crate::run::CancelError::NotActive(record)) => Err(ApiError::new(
            &rid,
            StatusCode::CONFLICT,
            "run_not_active",
            "the run already finished and cannot be cancelled",
        )
        .with_details(json!({
            "run_id": id,
            "status": record.summary.status,
            "exit_code": record.summary.exit_code,
        }))),
    }
}

async fn audit_cancel(
    state: &AppState,
    principal: &Principal,
    rid: &RequestId,
    run_id: &str,
    status: RunStatus,
) {
    let record = AuditRecord {
        time: now_rfc3339(),
        request_id: Some(rid.as_str()),
        client: &principal.name,
        transport: "http",
        operation: "cancel",
        mode: None,
        run_id: Some(run_id),
        server_name: None,
        script_sha256: None,
        script_bytes: None,
        script: None,
        files_in: Vec::new(),
        files_out: Vec::new(),
        exit_code: None,
        status: Some(status.as_str()),
        duration_ms: 0,
        error: None,
    };
    if let Err(err) = state.audit.append(&record).await {
        tracing::error!(%err, "write audit log");
    }
}

fn parse_cancel_on_disconnect(raw: Option<&str>, rid: &RequestId) -> Result<bool, ApiError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(false),
        Some("true" | "1") => Ok(true),
        Some("false" | "0") => Ok(false),
        Some(other) => Err(ApiError::bad_request(
            rid,
            format!("cancel_on_disconnect must be true or false, got {other:?}"),
        )),
    }
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    last_event_id: Option<String>,
    #[serde(default)]
    cancel_on_disconnect: Option<String>,
}

struct CancelGuard(CancellationToken);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn run_events(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    ApiPath(id): ApiPath,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Result<Response, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    let cancel_on_disconnect =
        parse_cancel_on_disconnect(query.cancel_on_disconnect.as_deref(), &rid)?;
    if cancel_on_disconnect {
        require_scope(&principal, Scope::Execute, &rid)?;
    }
    let run = state
        .manager
        .get_run(&id)
        .ok_or_else(|| ApiError::not_found(&rid, format!("run {id} was not found")))?;
    let raw_last = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or(query.last_event_id);
    let last = match raw_last {
        None => 0,
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| ApiError::bad_request(&rid, "Last-Event-ID must be a number"))?,
    };
    let guard = cancel_on_disconnect.then(|| Arc::new(CancelGuard(run.cancel.clone())));
    let (tx, rx) = tokio::sync::mpsc::channel::<Event>(64);
    let events = run.events.clone();
    let run_id = run.id.clone();
    tokio::spawn(async move {
        forward_events(run_id, events, last, tx, guard).await;
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|event| (Ok::<Event, Infallible>(event), rx))
    });
    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );
    let mut response = sse.into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

fn reset_required(last: u64, earliest: u64) -> bool {
    // A fresh client (last = 0) still needs a reset when the buffer already
    // wrapped; otherwise it would silently miss the dropped prefix.
    last < earliest.saturating_sub(1)
}

async fn forward_events(
    run_id: String,
    events: crate::run::EventLog,
    mut last: u64,
    tx: tokio::sync::mpsc::Sender<Event>,
    _guard: Option<Arc<CancelGuard>>,
) {
    loop {
        let batch = events.since(last);
        if reset_required(last, batch.earliest) {
            let reset = Event::default().event("reset").data(
                json!({ "run_id": run_id.as_str(), "earliest_seq": batch.earliest }).to_string(),
            );
            if tx.send(reset).await.is_err() {
                return;
            }
            last = batch.earliest.saturating_sub(1);
        }
        for record in batch.events {
            last = record.seq;
            let event = Event::default()
                .id(record.seq.to_string())
                .event(record.kind)
                .data(record.data);
            if tx.send(event).await.is_err() {
                return;
            }
        }
        if batch.closed {
            return;
        }
        tokio::select! {
            _ = tx.closed() => return,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                // Writing a comment lets hyper notice a closed client even
                // when the run produces no output for a while; the send error
                // or the next tx.closed() then releases the cancellation guard.
                if tx.send(Event::default().comment("keep-alive")).await.is_err() {
                    return;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Artifacts

fn artifact_error(err: ArtifactError, rid: &RequestId) -> ApiError {
    match err {
        ArtifactError::InvalidId => ApiError::not_found(rid, "artifact was not found"),
        ArtifactError::NotFound(id) => {
            ApiError::not_found(rid, format!("artifact {id} was not found"))
        }
        ArtifactError::InUse => ApiError::new(
            rid,
            StatusCode::CONFLICT,
            "artifact_in_use",
            "artifact is still used by an active run",
        ),
        ArtifactError::TooLarge { size, limit } => ApiError::new(
            rid,
            StatusCode::PAYLOAD_TOO_LARGE,
            "artifact_too_large",
            format!("artifact is {size} bytes; the limit is {limit} bytes"),
        ),
        ArtifactError::Capacity => ApiError::new(
            rid,
            StatusCode::INSUFFICIENT_STORAGE,
            "storage_full",
            "artifact storage is full; delete artifacts or raise the limit",
        ),
        other @ (ArtifactError::Io { .. } | ArtifactError::Meta(_)) => {
            tracing::error!(err = %other, "artifact store");
            ApiError::internal(rid, "artifact storage failed")
        }
    }
}

#[derive(Debug, Deserialize)]
struct UploadQuery {
    #[serde(default)]
    name: Option<String>,
}

async fn upload_artifact(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    require_scope(&principal, Scope::Execute, &rid)?;
    let name = headers
        .get("x-artifact-name")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or(query.name);
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut upload = state
        .artifacts
        .begin_upload(name.as_deref(), content_type.as_deref())
        .await
        .map_err(|err| artifact_error(err, &rid))?;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                upload.abort().await;
                return Err(ApiError::bad_request(
                    &rid,
                    format!("read upload body: {err}"),
                ));
            }
        };
        if let Err(err) = upload.write(&chunk).await {
            upload.abort().await;
            return Err(artifact_error(err, &rid));
        }
    }
    let meta = upload
        .finish()
        .await
        .map_err(|err| artifact_error(err, &rid))?;
    let mut response = (StatusCode::CREATED, Json(meta.clone())).into_response();
    if let Ok(location) = HeaderValue::from_str(&format!("/v1/artifacts/{}", meta.id)) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    Ok(response)
}

#[derive(Debug, Deserialize)]
struct ListArtifactsQuery {
    #[serde(default)]
    limit: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
}

async fn list_artifacts(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    Query(query): Query<ListArtifactsQuery>,
) -> Result<Json<ArtifactPage>, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    let limit = parse_limit(query.limit.as_deref(), 20)
        .map_err(|message| ApiError::bad_request(&rid, message))?;
    let cursor = parse_cursor(query.cursor.as_deref())
        .map_err(|message| ApiError::bad_request(&rid, message))?;
    Ok(Json(state.artifacts.list(limit, cursor)))
}

async fn get_artifact(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    ApiPath(id): ApiPath,
) -> Result<Json<ArtifactMeta>, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    state
        .artifacts
        .get(&id)
        .map(Json)
        .ok_or_else(|| ApiError::not_found(&rid, "artifact was not found"))
}

async fn download_artifact(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    ApiPath(id): ApiPath,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_scope(&principal, Scope::ReadOnly, &rid)?;
    let meta = state
        .artifacts
        .get(&id)
        .ok_or_else(|| ApiError::not_found(&rid, "artifact was not found"))?;
    let etag = format!("\"{}\"", meta.sha256);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value == etag.as_str() || value.trim_matches('"') == meta.sha256.as_str()
        })
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(value) = HeaderValue::from_str(&etag) {
            response.headers_mut().insert(header::ETAG, value);
        }
        return Ok(response);
    }
    let content_type = HeaderValue::from_str(&meta.content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let disposition = HeaderValue::from_str(&content_disposition(&meta.name))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    let length = HeaderValue::from_str(&meta.size.to_string())
        .unwrap_or_else(|_| HeaderValue::from_static("0"));
    let permit = state
        .artifacts
        .download_permit()
        .await
        .map_err(|err| artifact_error(err, &rid))?;
    let (_meta, file) = state
        .artifacts
        .open(&id)
        .await
        .map_err(|err| artifact_error(err, &rid))?;
    let stream = ReaderStream::new(file).map(move |chunk| {
        // Keep the download slot until the body is dropped.
        let _held = &permit;
        chunk
    });
    let body = Body::from_stream(stream);
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, content_type);
    response_headers.insert(header::CONTENT_DISPOSITION, disposition);
    response_headers.insert(header::CONTENT_LENGTH, length);
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response_headers.insert(header::ETAG, value);
    }
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=0, must-revalidate"),
    );
    Ok(response)
}

fn content_disposition(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && !matches!(ch, '"' | '\\') {
                ch
            } else {
                '_'
            }
        })
        .take(200)
        .collect();
    format!("attachment; filename=\"{safe}\"")
}

async fn delete_artifact(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(rid): Extension<RequestId>,
    ApiPath(id): ApiPath,
) -> Result<StatusCode, ApiError> {
    require_scope(&principal, Scope::Execute, &rid)?;
    state
        .artifacts
        .delete(&id)
        .await
        .map_err(|err| artifact_error(err, &rid))?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Public pages

async fn health() -> &'static str {
    "ok\n"
}

async fn openapi() -> Json<&'static Value> {
    Json(crate::openapi::document())
}

const DOCS_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'";

async fn docs() -> Response {
    let mut response = Html(include_str!("docs.html")).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DOCS_CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(health))
        .route("/openapi.json", get(openapi))
        .route("/docs", get(docs))
}

/// Unmatched paths still get the structured error envelope and request ID.
pub async fn fallback(request: Request) -> Response {
    let rid = request_id_of(&request);
    ApiError::not_found(&rid, "endpoint not found").into_response()
}

/// A known path with an unsupported method gets the same envelope.
pub async fn method_not_allowed(request: Request) -> Response {
    let rid = request_id_of(&request);
    ApiError::new(
        &rid,
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "method not allowed for this endpoint",
    )
    .into_response()
}

pub fn protected_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/ego/version", get(ego_version))
        .route("/v1/ego/skill", get(ego_skill))
        .route("/v1/ego/help", get(ego_help))
        .route("/v1/runs", get(list_runs).post(create_run))
        .route("/v1/runs/{id}", get(get_run).delete(cancel_run))
        .route("/v1/runs/{id}/events", get(run_events))
        .route("/v1/artifacts", get(list_artifacts).post(upload_artifact))
        .route(
            "/v1/artifacts/{id}",
            get(get_artifact).delete(delete_artifact),
        )
        .route("/v1/artifacts/{id}/content", get(download_artifact))
}

/// Set up the auth-aware pieces shared with the setup page.
pub async fn setup_principal(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
) -> Option<(Principal, String)> {
    optional_principal(&state.auth, headers, uri).await
}

/// Validate that the caller may change persisted settings.
pub async fn require_admin(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    rid: &RequestId,
) -> Result<Principal, ApiError> {
    let Some(token) = presented_token(headers, uri, state.auth.allow_query_token) else {
        return Err(ApiError::unauthorized(rid, "missing bearer token"));
    };
    let principal = principal_for_token(&state.auth, &token)
        .await
        .map_err(|err| {
            tracing::error!(%err, "read token store");
            ApiError::internal(rid, "could not verify the bearer token")
        })?
        .ok_or_else(|| ApiError::unauthorized(rid, "invalid or revoked bearer token"))?;
    require_scope(&principal, Scope::Admin, rid)?;
    Ok(principal)
}

#[cfg(test)]
mod tests {
    use super::reset_required;

    #[test]
    fn reset_is_required_for_a_wrapped_buffer_even_from_zero() {
        assert!(!reset_required(0, 1));
        assert!(!reset_required(0, 0));
        assert!(reset_required(0, 2));
        assert!(reset_required(3, 5));
        assert!(!reset_required(4, 5));
        assert!(!reset_required(5, 5));
    }
}
