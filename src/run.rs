//! Shared execution core for the MCP server and the HTTP API.
//!
//! One [`RunManager`] owns the concurrency limit, run records, the per-run
//! event log, the artifact store and the `ego-browser` process launcher. The
//! MCP tools call [`RunManager::execute_once`]/[`RunManager::run_command`];
//! the REST API additionally records queued runs and streams their events.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::artifact::{ArtifactError, ArtifactMeta, ArtifactStore};
use crate::audit::{AuditLog, AuditRecord, now_rfc3339};
use crate::hex;
use crate::mirror::{Mirror, MirrorError};
use crate::options::{MAX_INPUTS, MAX_OUTPUTS, MAX_RETAINED_RUNS, MAX_SCRIPT_BYTES};

const MAX_IDEMPOTENCY_ENTRIES: usize = 4096;
use crate::paths::{self, PathError};
use crate::protocol::{FilePayload, NodejsArgs, RunMode};
use crate::runner::{
    self, EgoBrowser, Invocation, Output, RunError, RunOptions, Stream, StreamObserver,
};

/// Where an input's bytes come from.
#[derive(Debug, Clone)]
pub enum InputSource {
    /// An artifact uploaded earlier, addressed by its opaque ID.
    Artifact(String),
    /// Bytes supplied directly (MCP `files`).
    Inline(Vec<u8>),
}

/// One caller input and the path it is written to.
#[derive(Debug, Clone)]
pub struct InputFile {
    /// Workspace mode: relative path. Mirror mode: absolute caller path.
    pub path: String,
    pub source: InputSource,
}

/// A validated description of one script run.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub mode: RunMode,
    pub script: String,
    pub server_name: Option<String>,
    pub print: bool,
    pub strip_types: bool,
    pub input_type: Option<String>,
    pub timeout: Duration,
    pub inputs: Vec<InputFile>,
    /// Mirror mode only: caller directories to create.
    pub dirs: Vec<String>,
    /// Workspace mode only: relative output paths to return.
    pub outputs: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("script is {size} bytes; the limit is {limit} bytes")]
    ScriptTooLarge { size: usize, limit: usize },
    #[error("timeout_ms must be between 1 and {max_ms}")]
    InvalidTimeout { max_ms: u64 },
    #[error("too many inputs; the limit is {0}")]
    TooManyInputs(usize),
    #[error("too many outputs; the limit is {0}")]
    TooManyOutputs(usize),
    #[error("duplicate input path {0:?}")]
    DuplicateInput(String),
    #[error("duplicate output path {0:?}")]
    DuplicateOutput(String),
    #[error("input path {path:?}: {source}")]
    BadInputPath {
        path: String,
        #[source]
        source: PathError,
    },
    #[error("output path {path:?}: {source}")]
    BadOutputPath {
        path: String,
        #[source]
        source: PathError,
    },
    #[error("mirror mode returns every changed file and does not accept `outputs`")]
    MirrorOutputs,
    #[error("workspace mode does not accept `dirs`; create parent directories with inputs")]
    WorkspaceDirs,
    #[error("mirror paths must be absolute POSIX caller paths without `..`: {0:?}")]
    MirrorPath(String),
    #[error("invalid server name {0:?}")]
    ServerName(String),
    #[error("invalid input type {0:?}; use `module` or `commonjs`")]
    InputType(String),
    #[error("input artifact id must not be empty")]
    EmptyArtifactId,
}

fn valid_server_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_mirror_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\0')
        && !path.split('/').any(|part| part == "..")
        && path.len() <= 2048
}

/// Validate a spec that was already parsed from JSON or tool arguments.
pub fn validate_spec(spec: &RunSpec, max_timeout: Duration) -> Result<(), SpecError> {
    if spec.script.len() > MAX_SCRIPT_BYTES {
        return Err(SpecError::ScriptTooLarge {
            size: spec.script.len(),
            limit: MAX_SCRIPT_BYTES,
        });
    }
    let max_ms = u64::try_from(max_timeout.as_millis()).unwrap_or(u64::MAX);
    if spec.timeout.is_zero() || spec.timeout > max_timeout {
        return Err(SpecError::InvalidTimeout { max_ms });
    }
    if let Some(name) = &spec.server_name
        && !valid_server_name(name)
    {
        return Err(SpecError::ServerName(name.clone()));
    }
    if let Some(input_type) = &spec.input_type
        && !matches!(input_type.as_str(), "module" | "commonjs")
    {
        return Err(SpecError::InputType(input_type.clone()));
    }
    if spec.inputs.len() > MAX_INPUTS {
        return Err(SpecError::TooManyInputs(MAX_INPUTS));
    }
    if spec.outputs.len() > MAX_OUTPUTS {
        return Err(SpecError::TooManyOutputs(MAX_OUTPUTS));
    }
    let mut input_paths = BTreeSet::new();
    for input in &spec.inputs {
        if let InputSource::Artifact(id) = &input.source
            && id.is_empty()
        {
            return Err(SpecError::EmptyArtifactId);
        }
        if !input_paths.insert(input.path.clone()) {
            return Err(SpecError::DuplicateInput(input.path.clone()));
        }
        match spec.mode {
            RunMode::Workspace => {
                paths::relative_path(&input.path).map_err(|source| SpecError::BadInputPath {
                    path: input.path.clone(),
                    source,
                })?;
            }
            RunMode::Mirror => {
                if !valid_mirror_path(&input.path) {
                    return Err(SpecError::MirrorPath(input.path.clone()));
                }
            }
        }
    }
    let mut output_paths = BTreeSet::new();
    for output in &spec.outputs {
        if !output_paths.insert(output.clone()) {
            return Err(SpecError::DuplicateOutput(output.clone()));
        }
        paths::relative_path(output).map_err(|source| SpecError::BadOutputPath {
            path: output.clone(),
            source,
        })?;
    }
    match spec.mode {
        RunMode::Workspace => {
            if !spec.dirs.is_empty() {
                return Err(SpecError::WorkspaceDirs);
            }
        }
        RunMode::Mirror => {
            if !spec.outputs.is_empty() {
                return Err(SpecError::MirrorOutputs);
            }
            for dir in &spec.dirs {
                if !valid_mirror_path(dir) {
                    return Err(SpecError::MirrorPath(dir.clone()));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "timed_out" | "timeout" => Some(Self::TimedOut),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub id: String,
    pub mode: RunMode,
    pub status: RunStatus,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub artifact_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunRecord {
    #[serde(flatten)]
    pub summary: RunSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    pub timeout_ms: u64,
    pub cancel_requested: bool,
    pub stdout: String,
    pub stderr: String,
    pub artifacts: Vec<ArtifactMeta>,
    pub missing_outputs: Vec<String>,
    pub skipped_outputs: Vec<String>,
    pub artifact_errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunList {
    pub items: Vec<RunSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SubmitOutcome {
    pub run: RunRecord,
    pub replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    #[error(transparent)]
    Spec(#[from] SpecError),
    #[error("idempotency key was already used with a different request")]
    IdempotencyConflict,
    #[error("too many queued or running runs; retry later")]
    TooManyRuns,
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
}

#[derive(Debug, thiserror::Error)]
pub enum CancelError {
    #[error("run not found")]
    NotFound,
    #[error("run is not active")]
    NotActive(Box<RunRecord>),
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error(transparent)]
    Run(#[from] RunError),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Mirror(#[from] MirrorError),
    #[error(transparent)]
    Spec(#[from] SpecError),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("background task failed: {0}")]
    Join(String),
    #[error("input files total more than {0} bytes")]
    InputTooLarge(u64),
    #[error("too many queued or running runs")]
    TooManyRuns,
    #[error("run cancelled before start")]
    Cancelled,
}

fn io_context(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> ExecutionError {
    let context = context.into();
    move |source| ExecutionError::Io { context, source }
}

fn rfc3339(time: SystemTime) -> String {
    humantime::format_rfc3339_millis(time).to_string()
}

fn now_system() -> SystemTime {
    SystemTime::now()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::hex(&Sha256::digest(bytes))
}

fn content_type_for(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "json" => "application/json",
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "csv" => "text/csv",
        "md" => "text/markdown",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Events

#[derive(Debug, Clone)]
pub struct EventRecord {
    pub seq: u64,
    pub kind: String,
    pub data: String,
}

#[derive(Debug, Clone)]
pub struct EventBatch {
    pub earliest: u64,
    pub closed: bool,
    pub events: Vec<EventRecord>,
}

#[derive(Debug)]
struct EventState {
    events: VecDeque<EventRecord>,
    bytes: usize,
    next_seq: u64,
    closed: bool,
}

#[derive(Debug, Clone)]
pub struct EventLog {
    inner: Arc<EventLogInner>,
}

#[derive(Debug)]
struct EventLogInner {
    state: Mutex<EventState>,
    max_bytes: usize,
    run_id: String,
}

impl EventLog {
    pub fn new(run_id: String, max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(EventLogInner {
                state: Mutex::new(EventState {
                    events: VecDeque::new(),
                    bytes: 0,
                    next_seq: 1,
                    closed: false,
                }),
                max_bytes: max_bytes.max(1024),
                run_id,
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, EventState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, kind: &str, value: Value) {
        let mut state = self.state();
        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        let mut object = match value {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("value".to_owned(), other);
                map
            }
        };
        object.insert("type".to_owned(), Value::String(kind.to_owned()));
        object.insert("seq".to_owned(), json!(seq));
        object.insert(
            "run_id".to_owned(),
            Value::String(self.inner.run_id.clone()),
        );
        let data =
            serde_json::to_string(&Value::Object(object)).unwrap_or_else(|_| String::from("{}"));
        let size = data.len().saturating_add(kind.len()).saturating_add(32);
        state.events.push_back(EventRecord {
            seq,
            kind: kind.to_owned(),
            data,
        });
        state.bytes = state.bytes.saturating_add(size);
        while state.bytes > self.inner.max_bytes && state.events.len() > 1 {
            if let Some(front) = state.events.pop_front() {
                state.bytes = state.bytes.saturating_sub(
                    front
                        .data
                        .len()
                        .saturating_add(front.kind.len())
                        .saturating_add(32),
                );
            }
        }
    }

    pub fn push_chunk(&self, stream: Stream, bytes: &[u8]) {
        let kind = match stream {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        };
        self.push(
            kind,
            json!({
                "encoding": "base64",
                "data_base64": BASE64.encode(bytes),
            }),
        );
    }

    pub fn push_status(&self, status: RunStatus, exit_code: Option<i32>, error: Option<&str>) {
        self.push(
            "status",
            json!({
                "status": status,
                "exit_code": exit_code,
                "error": error,
                "at": now_rfc3339(),
            }),
        );
    }

    pub fn close(&self) {
        self.state().closed = true;
    }

    pub fn is_closed(&self) -> bool {
        self.state().closed
    }

    pub fn since(&self, last: u64) -> EventBatch {
        let state = self.state();
        let earliest = state
            .events
            .front()
            .map(|event| event.seq)
            .unwrap_or(state.next_seq);
        EventBatch {
            earliest,
            closed: state.closed,
            events: state
                .events
                .iter()
                .filter(|event| event.seq > last)
                .cloned()
                .collect(),
        }
    }
}

struct RunObserver {
    events: EventLog,
}

impl StreamObserver for RunObserver {
    fn chunk(&self, stream: Stream, bytes: &[u8]) {
        self.events.push_chunk(stream, bytes);
    }
}

// ---------------------------------------------------------------------------
// Run state

#[derive(Debug)]
struct RunData {
    status: RunStatus,
    started_at: Option<SystemTime>,
    finished_at: Option<SystemTime>,
    exit_code: Option<i32>,
    error: Option<String>,
    stdout: String,
    stderr: String,
    artifacts: Vec<ArtifactMeta>,
    missing: Vec<String>,
    skipped: Vec<String>,
    artifact_errors: Vec<String>,
    cancel_requested: bool,
}

impl Default for RunData {
    fn default() -> Self {
        Self {
            status: RunStatus::Queued,
            started_at: None,
            finished_at: None,
            exit_code: None,
            error: None,
            stdout: String::new(),
            stderr: String::new(),
            artifacts: Vec::new(),
            missing: Vec::new(),
            skipped: Vec::new(),
            artifact_errors: Vec::new(),
            cancel_requested: false,
        }
    }
}

pub struct Run {
    pub id: String,
    pub seq: u64,
    pub principal: String,
    pub request_id: Option<String>,
    pub spec: RunSpec,
    pub script_sha256: String,
    pub script_bytes: usize,
    pub request_hash: String,
    created_at: SystemTime,
    data: Mutex<RunData>,
    pub cancel: CancellationToken,
    pub events: EventLog,
    pub inputs: Vec<String>,
}

impl Run {
    fn data(&self) -> std::sync::MutexGuard<'_, RunData> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn status(&self) -> RunStatus {
        self.data().status
    }

    pub fn summary(&self) -> RunSummary {
        let data = self.data();
        RunSummary {
            id: self.id.clone(),
            mode: self.spec.mode,
            status: data.status,
            created_at: rfc3339(self.created_at),
            started_at: data.started_at.map(rfc3339),
            finished_at: data.finished_at.map(rfc3339),
            exit_code: data.exit_code,
            error: data.error.clone(),
            artifact_count: data.artifacts.len(),
        }
    }

    pub fn record(&self) -> RunRecord {
        let data = self.data();
        RunRecord {
            summary: RunSummary {
                id: self.id.clone(),
                mode: self.spec.mode,
                status: data.status,
                created_at: rfc3339(self.created_at),
                started_at: data.started_at.map(rfc3339),
                finished_at: data.finished_at.map(rfc3339),
                exit_code: data.exit_code,
                error: data.error.clone(),
                artifact_count: data.artifacts.len(),
            },
            server_name: self.spec.server_name.clone(),
            timeout_ms: u64::try_from(self.spec.timeout.as_millis()).unwrap_or(u64::MAX),
            cancel_requested: data.cancel_requested,
            stdout: data.stdout.clone(),
            stderr: data.stderr.clone(),
            artifacts: data.artifacts.clone(),
            missing_outputs: data.missing.clone(),
            skipped_outputs: data.skipped.clone(),
            artifact_errors: data.artifact_errors.clone(),
        }
    }

    fn mark_running(&self) {
        {
            let mut data = self.data();
            data.status = RunStatus::Running;
            data.started_at = Some(now_system());
        }
        self.events.push_status(RunStatus::Running, None, None);
    }

    fn mark_cancel_requested(&self) -> bool {
        let mut data = self.data();
        if data.status.is_terminal() {
            return false;
        }
        data.cancel_requested = true;
        true
    }

    fn audit_summary(&self) -> (RunStatus, Option<i32>, Option<String>, u128) {
        let data = self.data();
        let duration = data
            .finished_at
            .and_then(|finished| finished.duration_since(self.created_at).ok())
            .map_or(0, |duration| duration.as_millis());
        (data.status, data.exit_code, data.error.clone(), duration)
    }
}

// ---------------------------------------------------------------------------
// Executor

#[derive(Debug)]
pub struct OutputFile {
    pub path: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct ExecutionOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub files: Vec<OutputFile>,
    pub missing: Vec<String>,
    pub skipped: Vec<String>,
    pub duration: Duration,
}

struct Executor {
    ego: EgoBrowser,
    runs_dir: PathBuf,
    artifacts: Arc<ArtifactStore>,
    max_output_file_bytes: u64,
    max_input_bytes: u64,
}

impl Executor {
    async fn execute(
        &self,
        id: &str,
        spec: &RunSpec,
        cancel: &CancellationToken,
        observer: Option<Arc<dyn StreamObserver>>,
    ) -> Result<ExecutionOutcome, ExecutionError> {
        let started = Instant::now();
        let run_root = self.runs_dir.join(id);
        tokio::fs::create_dir_all(&run_root)
            .await
            .map_err(io_context(format!("create {}", run_root.display())))?;
        let result = self.execute_inner(&run_root, spec, cancel, observer).await;
        let mut cleanup_error = None;
        for attempt in 0..20 {
            match tokio::fs::remove_dir_all(&run_root).await {
                Ok(()) => {
                    cleanup_error = None;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    cleanup_error = None;
                    break;
                }
                Err(err) => {
                    cleanup_error = Some(err);
                    if attempt < 19 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
        if let Some(err) = cleanup_error {
            tracing::warn!(%err, run_root = %run_root.display(), "remove run directory");
        }
        result.map(|mut outcome| {
            outcome.duration = started.elapsed();
            outcome
        })
    }

    async fn execute_inner(
        &self,
        run_root: &Path,
        spec: &RunSpec,
        cancel: &CancellationToken,
        observer: Option<Arc<dyn StreamObserver>>,
    ) -> Result<ExecutionOutcome, ExecutionError> {
        match spec.mode {
            RunMode::Workspace => {
                self.execute_workspace(run_root, spec, cancel, observer)
                    .await
            }
            RunMode::Mirror => self.execute_mirror(run_root, spec, cancel, observer).await,
        }
    }

    async fn read_inputs(&self, spec: &RunSpec) -> Result<Vec<(String, Vec<u8>)>, ExecutionError> {
        let mut prepared = Vec::with_capacity(spec.inputs.len());
        let mut total = 0_u64;
        for input in &spec.inputs {
            let bytes = match &input.source {
                InputSource::Artifact(id) => self.artifacts.read_bytes(id).await?,
                InputSource::Inline(bytes) => bytes.clone(),
            };
            total = total.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            if total > self.max_input_bytes {
                return Err(ExecutionError::InputTooLarge(self.max_input_bytes));
            }
            prepared.push((input.path.clone(), bytes));
        }
        Ok(prepared)
    }

    async fn execute_workspace(
        &self,
        run_root: &Path,
        spec: &RunSpec,
        cancel: &CancellationToken,
        observer: Option<Arc<dyn StreamObserver>>,
    ) -> Result<ExecutionOutcome, ExecutionError> {
        let workspace = run_root.join("workspace");
        tokio::fs::create_dir(&workspace)
            .await
            .map_err(io_context(format!("create {}", workspace.display())))?;
        let prepared = self.read_inputs(spec).await?;
        let workspace_for_write = workspace.clone();
        tokio::task::spawn_blocking(move || -> Result<(), ExecutionError> {
            for (path, bytes) in prepared {
                let relative = paths::relative_path(&path)?;
                paths::create_file_within(&workspace_for_write, &relative, &bytes)?;
            }
            Ok(())
        })
        .await
        .map_err(|err| ExecutionError::Join(err.to_string()))??;

        let args = nodejs_args(spec);
        let invocation = runner::workspace_nodejs(&args)?;
        let output = self
            .ego
            .run_with(
                &invocation,
                RunOptions {
                    timeout: spec.timeout,
                    cancel,
                    cwd: Some(&workspace),
                    observer,
                },
            )
            .await?;

        let root = workspace.clone();
        let outputs = spec.outputs.clone();
        let max_file = self.max_output_file_bytes;
        let max_total = self.max_output_file_bytes;
        let collected = tokio::task::spawn_blocking(move || {
            paths::collect_outputs(&root, &outputs, max_file, max_total)
        })
        .await
        .map_err(|err| ExecutionError::Join(err.to_string()))?
        .map_err(io_context("collect outputs"))?;

        let mut stderr = output.stderr;
        if !collected.skipped.is_empty() {
            stderr.push_str(&format!(
                "ego-bridge: declared outputs not returned (over the {}-byte limit or unsafe): {}\n",
                self.max_output_file_bytes,
                collected.skipped.join(", ")
            ));
        }
        Ok(ExecutionOutcome {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr,
            timed_out: output.timed_out,
            cancelled: output.cancelled,
            files: collected
                .files
                .into_iter()
                .map(|(path, bytes)| OutputFile { path, bytes })
                .collect(),
            missing: collected.missing,
            skipped: collected.skipped,
            duration: Duration::ZERO,
        })
    }

    async fn execute_mirror(
        &self,
        run_root: &Path,
        spec: &RunSpec,
        cancel: &CancellationToken,
        observer: Option<Arc<dyn StreamObserver>>,
    ) -> Result<ExecutionOutcome, ExecutionError> {
        let prepared = self.read_inputs(spec).await?;
        let mut files = Vec::with_capacity(prepared.len());
        for (path, bytes) in prepared {
            files.push(FilePayload {
                path,
                content_base64: BASE64.encode(bytes),
            });
        }
        let mirror_root = run_root.join("fs");
        let dirs = spec.dirs.clone();
        let mirror =
            tokio::task::spawn_blocking(move || Mirror::create(mirror_root, &files, &dirs))
                .await
                .map_err(|err| ExecutionError::Join(err.to_string()))??;

        let as_module = runner::has_static_imports(&spec.script)
            && !spec.print
            && spec.input_type.as_deref() != Some("commonjs");
        let module_file = as_module.then(|| {
            run_root.join(if spec.strip_types {
                "script.mts"
            } else {
                "script.mjs"
            })
        });
        if let Some(file) = &module_file {
            tokio::fs::write(file, &spec.script)
                .await
                .map_err(io_context(format!("write {}", file.display())))?;
        }
        let module_url = module_file.as_deref().map(runner::file_url);
        let source = crate::preamble::render(mirror.root(), module_url.as_deref())
            .map_err(|err| ExecutionError::Join(err.to_string()))?;
        let preamble_path = run_root.join("preamble.mjs");
        tokio::fs::write(&preamble_path, source)
            .await
            .map_err(io_context(format!("write {}", preamble_path.display())))?;
        let args = nodejs_args(spec);
        let invocation = runner::nodejs(&args, &preamble_path, module_file.as_deref())?;
        let output = self
            .ego
            .run_with(
                &invocation,
                RunOptions {
                    timeout: spec.timeout,
                    cancel,
                    cwd: None,
                    observer,
                },
            )
            .await?;

        let cap = self.max_output_file_bytes;
        let changes = tokio::task::spawn_blocking(move || mirror.changes(cap))
            .await
            .map_err(|err| ExecutionError::Join(err.to_string()))??;
        let mut stderr = output.stderr;
        if !changes.skipped.is_empty() {
            stderr.push_str(&format!(
                "ego-bridge: files not returned, over the {cap}-byte output limit: {}\n",
                changes.skipped.join(", ")
            ));
        }
        let mut files = Vec::with_capacity(changes.files.len());
        for file in changes.files {
            let bytes = BASE64
                .decode(&file.content_base64)
                .map_err(|err| ExecutionError::Join(err.to_string()))?;
            files.push(OutputFile {
                path: file.path,
                bytes,
            });
        }
        Ok(ExecutionOutcome {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr,
            timed_out: output.timed_out,
            cancelled: output.cancelled,
            files,
            missing: Vec::new(),
            skipped: changes.skipped,
            duration: Duration::ZERO,
        })
    }

    async fn run_command(
        &self,
        invocation: &Invocation,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<Output, RunError> {
        let id = new_run_id();
        let run_root = self.runs_dir.join(&id);
        if let Err(err) = tokio::fs::create_dir_all(&run_root).await {
            return Err(RunError::Io(err));
        }
        let result = self
            .ego
            .run_with(
                invocation,
                RunOptions {
                    timeout,
                    cancel,
                    cwd: Some(&run_root),
                    observer: None,
                },
            )
            .await;
        let _ = tokio::fs::remove_dir_all(&run_root).await;
        result
    }
}

fn nodejs_args(spec: &RunSpec) -> NodejsArgs {
    NodejsArgs {
        script: spec.script.clone(),
        server_name: spec.server_name.clone(),
        print: spec.print,
        strip_types: spec.strip_types,
        input_type: spec.input_type.clone(),
        mode: spec.mode,
        files: Vec::new(),
        dirs: Vec::new(),
        outputs: Vec::new(),
        timeout_ms: None,
    }
}

// ---------------------------------------------------------------------------
// Manager

#[derive(Clone)]
pub struct ManagerOptions {
    pub home: PathBuf,
    pub ego_browser: PathBuf,
    pub max_concurrent_runs: usize,
    pub max_queued_runs: usize,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub max_stream_bytes: usize,
    pub max_output_file_bytes: u64,
    pub max_input_bytes: u64,
    pub event_buffer_bytes: usize,
    pub artifact_store: Arc<ArtifactStore>,
    pub audit: Arc<AuditLog>,
}

#[derive(Debug, Clone)]
struct IdempotentEntry {
    request_hash: String,
    run_id: String,
}

struct Inner {
    executor: Executor,
    artifacts: Arc<ArtifactStore>,
    audit: Arc<AuditLog>,
    runs_dir: PathBuf,
    semaphore: Semaphore,
    default_timeout: Duration,
    max_timeout: Duration,
    max_batch: usize,
    in_flight: AtomicUsize,
    max_in_flight: usize,
    shutting_down: AtomicBool,
    next_seq: AtomicU64,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    idempotency: Mutex<HashMap<String, IdempotentEntry>>,
}

#[derive(Clone)]
pub struct RunManager {
    inner: Arc<Inner>,
}

impl RunManager {
    pub fn new(options: ManagerOptions) -> std::io::Result<Self> {
        let runs_dir = crate::config::runs_dir(&options.home);
        // Leftovers from a crash are never needed again.
        match std::fs::remove_dir_all(&runs_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::fs::create_dir_all(&runs_dir)?;
        let runs_dir = paths::strip_verbatim(std::fs::canonicalize(&runs_dir)?);
        let max_concurrent = options.max_concurrent_runs.max(1);
        let max_in_flight = max_concurrent.saturating_add(options.max_queued_runs.max(1));
        let inner = Inner {
            executor: Executor {
                ego: EgoBrowser::new(options.ego_browser, options.max_stream_bytes),
                runs_dir: runs_dir.clone(),
                artifacts: Arc::clone(&options.artifact_store),
                max_output_file_bytes: options.max_output_file_bytes,
                max_input_bytes: options.max_input_bytes,
            },
            artifacts: options.artifact_store,
            audit: options.audit,
            runs_dir,
            semaphore: Semaphore::new(max_concurrent),
            default_timeout: options.default_timeout,
            max_timeout: options.max_timeout,
            max_batch: options.event_buffer_bytes,
            in_flight: AtomicUsize::new(0),
            max_in_flight,
            shutting_down: AtomicBool::new(false),
            next_seq: AtomicU64::new(1),
            runs: Mutex::new(HashMap::new()),
            idempotency: Mutex::new(HashMap::new()),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn default_timeout(&self) -> Duration {
        self.inner.default_timeout
    }

    pub fn max_timeout(&self) -> Duration {
        self.inner.max_timeout
    }

    pub fn runs_dir(&self) -> &Path {
        &self.inner.runs_dir
    }

    pub fn artifacts(&self) -> &Arc<ArtifactStore> {
        &self.inner.artifacts
    }

    /// Create a queued run. Idempotency is scoped to the calling principal.
    pub fn submit(
        &self,
        principal: &str,
        idempotency_key: Option<&str>,
        spec: RunSpec,
        request_hash: String,
        request_id: Option<String>,
    ) -> Result<SubmitOutcome, SubmitError> {
        validate_spec(&spec, self.inner.max_timeout)?;
        let key = idempotency_key.map(|key| format!("{principal}\u{0}{key}"));
        let mut idempotency = self
            .inner
            .idempotency
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = &key
            && let Some(entry) = idempotency.get(key)
        {
            if entry.request_hash != request_hash {
                return Err(SubmitError::IdempotencyConflict);
            }
            let run = self
                .inner
                .runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&entry.run_id)
                .cloned();
            if let Some(run) = run {
                return Ok(SubmitOutcome {
                    run: run.record(),
                    replayed: true,
                });
            }
            // The retained record was pruned; treat the key as fresh.
            idempotency.remove(key);
        }

        if !self.inner.reserve_admission() {
            return Err(SubmitError::TooManyRuns);
        }

        let mut inputs: Vec<String> = Vec::new();
        for input in &spec.inputs {
            if let InputSource::Artifact(id) = &input.source {
                inputs.push(id.clone());
            }
        }
        if let Err(err) = self.inner.artifacts.pin(&inputs) {
            self.inner.in_flight.fetch_sub(1, Ordering::SeqCst);
            return Err(SubmitError::Artifact(err));
        }

        let id = new_run_id();
        let seq = self.inner.next_seq.fetch_add(1, Ordering::SeqCst);
        let run = Arc::new(Run {
            id: id.clone(),
            seq,
            principal: principal.to_owned(),
            request_id,
            script_sha256: sha256_hex(spec.script.as_bytes()),
            script_bytes: spec.script.len(),
            request_hash,
            created_at: now_system(),
            data: Mutex::new(RunData::default()),
            cancel: CancellationToken::new(),
            events: EventLog::new(id.clone(), self.inner.max_batch),
            inputs,
            spec,
        });
        {
            let mut runs = self
                .inner
                .runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            runs.insert(id.clone(), Arc::clone(&run));
            prune_runs(&mut runs, MAX_RETAINED_RUNS);
        }
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            run.mark_cancel_requested();
            run.cancel.cancel();
        }
        if let Some(key) = key {
            idempotency.insert(
                key,
                IdempotentEntry {
                    request_hash: run.request_hash.clone(),
                    run_id: id,
                },
            );
        }
        prune_idempotency(&mut idempotency, &self.inner.runs);
        drop(idempotency);
        run.events.push_status(RunStatus::Queued, None, None);

        let record = run.record();
        let inner = Arc::clone(&self.inner);
        let task_run = Arc::clone(&run);
        tokio::spawn(async move {
            run_task(inner, task_run).await;
        });
        Ok(SubmitOutcome {
            run: record,
            replayed: false,
        })
    }

    pub fn get(&self, id: &str) -> Option<RunRecord> {
        self.get_run(id).map(|run| run.record())
    }

    pub fn get_run(&self, id: &str) -> Option<Arc<Run>> {
        self.inner
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn list(&self, limit: usize, cursor: Option<u64>, statuses: &[RunStatus]) -> RunList {
        let runs = self
            .inner
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut selected: Vec<&Arc<Run>> = runs
            .values()
            .filter(|run| cursor.is_none_or(|cursor| run.seq < cursor))
            .collect();
        selected.sort_by_key(|run| std::cmp::Reverse(run.seq));
        let limit = limit.clamp(1, 100);
        let mut items = Vec::new();
        let mut next_cursor = None;
        let mut last_seq = None;
        for run in selected {
            let record = run.summary();
            if !statuses.is_empty() && !statuses.contains(&record.status) {
                continue;
            }
            if items.len() == limit {
                next_cursor = last_seq.map(|seq: u64| seq.to_string());
                break;
            }
            last_seq = Some(run.seq);
            items.push(record);
        }
        RunList { items, next_cursor }
    }

    pub async fn cancel(&self, id: &str) -> Result<RunRecord, CancelError> {
        let run = self.get_run(id).ok_or(CancelError::NotFound)?;
        if !run.mark_cancel_requested() {
            return Err(CancelError::NotActive(Box::new(run.record())));
        }
        run.cancel.cancel();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if run.status().is_terminal() {
                return Ok(run.record());
            }
            if Instant::now() >= deadline {
                return Ok(run.record());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Run one command (skill/help/version) under the concurrency limit.
    pub async fn run_command(
        &self,
        invocation: Invocation,
        cancel: &CancellationToken,
    ) -> Result<Output, RunError> {
        self.run_command_with_timeout(invocation, cancel, self.inner.default_timeout)
            .await
    }

    pub async fn run_command_with_timeout(
        &self,
        invocation: Invocation,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<Output, RunError> {
        let _permit = self
            .inner
            .semaphore
            .acquire()
            .await
            .map_err(|_| RunError::Io(std::io::Error::other("run queue is closed")))?;
        self.inner
            .executor
            .run_command(&invocation, cancel, timeout)
            .await
    }

    /// Run one script for an MCP call, sharing the executor with REST runs but
    /// without a retained run record.
    pub async fn execute_once(
        &self,
        spec: RunSpec,
        cancel: &CancellationToken,
    ) -> Result<ExecutionOutcome, ExecutionError> {
        validate_spec(&spec, self.inner.max_timeout)?;
        if !self.inner.reserve_admission() {
            return Err(ExecutionError::TooManyRuns);
        }
        let _admission = AdmissionGuard::new(Arc::clone(&self.inner));
        let permit = tokio::select! {
            permit = self.inner.semaphore.acquire() => permit.ok(),
            _ = cancel.cancelled() => None,
        };
        let Some(_permit) = permit else {
            return Err(ExecutionError::Cancelled);
        };
        if cancel.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }
        let id = new_run_id();
        self.inner.executor.execute(&id, &spec, cancel, None).await
    }

    /// Cancel every queued and running REST run. New admissions are refused.
    pub fn cancel_all(&self) -> usize {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let runs: Vec<Arc<Run>> = self
            .inner
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for run in &runs {
            run.mark_cancel_requested();
            run.cancel.cancel();
        }
        runs.len()
    }

    pub fn in_flight(&self) -> usize {
        self.inner.in_flight.load(Ordering::SeqCst)
    }

    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.in_flight() > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        true
    }

    /// Cancel all runs, stop admitting new ones, and wait for run tasks to
    /// release their admission permits and artifact pins.
    pub async fn shutdown(&self, timeout: Duration) {
        self.cancel_all();
        if !self.wait_idle(timeout).await {
            tracing::warn!(
                in_flight = self.in_flight(),
                "run shutdown grace period expired"
            );
        }
    }
}

impl Inner {
    // `fetch_update` was renamed `try_update` in newer Rust; keep MSRV 1.89 compatibility.
    #[allow(deprecated)]
    fn reserve_admission(&self) -> bool {
        if self.shutting_down.load(Ordering::SeqCst) {
            return false;
        }
        self.in_flight
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current < self.max_in_flight).then_some(current + 1)
            })
            .is_ok()
    }
}

struct AdmissionGuard {
    inner: Arc<Inner>,
}

impl AdmissionGuard {
    fn new(inner: Arc<Inner>) -> Self {
        Self { inner }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.inner.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Always releases admission and input pins, even if the run task panics or is
/// aborted. Normal completion has already set the terminal state and closed
/// the event log, so this is only a fallback for abnormal termination.
struct RunTaskGuard {
    inner: Arc<Inner>,
    run: Arc<Run>,
}

impl RunTaskGuard {
    fn new(inner: Arc<Inner>, run: Arc<Run>) -> Self {
        Self { inner, run }
    }
}

impl Drop for RunTaskGuard {
    fn drop(&mut self) {
        {
            let mut data = self.run.data();
            if !data.status.is_terminal() {
                data.status = if self.run.cancel.is_cancelled() {
                    RunStatus::Cancelled
                } else {
                    RunStatus::Failed
                };
                data.finished_at = Some(now_system());
                data.exit_code = Some(if self.run.cancel.is_cancelled() {
                    runner::CANCELLED_EXIT_CODE
                } else {
                    1
                });
                data.error = Some("run task ended before completion".to_owned());
                tracing::error!(run_id = %self.run.id, "run task ended unexpectedly");
            }
        }
        if !self.run.events.is_closed() {
            let record = self.run.record();
            self.run.events.push_status(
                record.summary.status,
                record.summary.exit_code,
                record.summary.error.as_deref(),
            );
            self.run.events.push(
                "done",
                json!({
                    "status": record.summary.status,
                    "exit_code": record.summary.exit_code,
                    "artifacts": record.artifacts,
                }),
            );
            self.run.events.close();
        }
        self.inner.artifacts.unpin(&self.run.inputs);
        self.inner.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

fn prune_idempotency_entries(
    idempotency: &mut HashMap<String, IdempotentEntry>,
    max: usize,
    retained: impl Fn(&str) -> bool,
) {
    if idempotency.len() <= max {
        return;
    }
    // Keep replay entries for every run whose record is still retained. The
    // retained run map is the real boundary; the constant is only a soft guard
    // for entries whose runs have already been pruned.
    idempotency.retain(|_, entry| retained(&entry.run_id));
}

fn prune_idempotency(
    idempotency: &mut HashMap<String, IdempotentEntry>,
    runs: &Mutex<HashMap<String, Arc<Run>>>,
) {
    if idempotency.len() <= MAX_IDEMPOTENCY_ENTRIES {
        return;
    }
    let runs = runs.lock().unwrap_or_else(PoisonError::into_inner);
    prune_idempotency_entries(idempotency, MAX_IDEMPOTENCY_ENTRIES, |run_id| {
        runs.contains_key(run_id)
    });
}

fn prune_runs(runs: &mut HashMap<String, Arc<Run>>, max: usize) {
    if runs.len() <= max {
        return;
    }
    let mut terminal: Vec<(u64, String)> = runs
        .values()
        .filter(|run| run.status().is_terminal())
        .map(|run| (run.seq, run.id.clone()))
        .collect();
    terminal.sort_unstable();
    let excess = runs.len().saturating_sub(max);
    for (_, id) in terminal.into_iter().take(excess) {
        runs.remove(&id);
    }
}

async fn run_task(inner: Arc<Inner>, run: Arc<Run>) {
    let _cleanup = RunTaskGuard::new(Arc::clone(&inner), Arc::clone(&run));
    let permit = tokio::select! {
        permit = inner.semaphore.acquire() => permit.ok(),
        _ = run.cancel.cancelled() => None,
    };
    let Some(_permit) = permit else {
        finish_cancelled(&run);
        return;
    };
    if run.cancel.is_cancelled() {
        finish_cancelled(&run);
        return;
    }
    run.mark_running();
    let observer: Arc<dyn StreamObserver> = Arc::new(RunObserver {
        events: run.events.clone(),
    });
    let result = inner
        .executor
        .execute(&run.id, &run.spec, &run.cancel, Some(observer))
        .await;

    match result {
        Ok(outcome) => {
            let status = if outcome.cancelled {
                RunStatus::Cancelled
            } else if outcome.timed_out {
                RunStatus::TimedOut
            } else if outcome.exit_code == 0 {
                RunStatus::Succeeded
            } else {
                RunStatus::Failed
            };
            let mut artifacts = Vec::new();
            let mut artifact_errors = Vec::new();
            for file in &outcome.files {
                match inner
                    .artifacts
                    .put_bytes(
                        &file.path,
                        content_type_for(&file.path),
                        &file.bytes,
                        Some(&run.id),
                    )
                    .await
                {
                    Ok(meta) => {
                        run.events.push("artifact", json!({ "artifact": &meta }));
                        artifacts.push(meta);
                    }
                    Err(err) => artifact_errors.push(format!("{}: {err}", file.path)),
                }
            }
            finish(
                &inner,
                &run,
                status,
                Some(outcome.exit_code),
                None,
                outcome.stdout,
                outcome.stderr,
                artifacts,
                outcome.missing,
                outcome.skipped,
                artifact_errors,
            )
            .await;
        }
        Err(err) => {
            finish(
                &inner,
                &run,
                RunStatus::Failed,
                None,
                Some(err.to_string()),
                String::new(),
                String::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish(
    inner: &Arc<Inner>,
    run: &Arc<Run>,
    status: RunStatus,
    exit_code: Option<i32>,
    error: Option<String>,
    stdout: String,
    stderr: String,
    artifacts: Vec<ArtifactMeta>,
    missing: Vec<String>,
    skipped: Vec<String>,
    artifact_errors: Vec<String>,
) {
    let event_artifacts = artifacts.clone();
    {
        let mut data = run.data();
        data.status = status;
        data.finished_at = Some(now_system());
        data.exit_code = exit_code;
        data.error = error.clone();
        data.stdout = stdout;
        data.stderr = stderr;
        data.artifacts = artifacts;
        data.missing = missing;
        data.skipped = skipped;
        data.artifact_errors = artifact_errors;
    }
    run.events.push_status(status, exit_code, error.as_deref());
    run.events.push(
        "done",
        json!({
            "status": status,
            "exit_code": exit_code,
            "artifacts": event_artifacts,
        }),
    );
    run.events.close();
    audit_run(inner, run).await;
}

fn finish_cancelled(run: &Arc<Run>) {
    {
        let mut data = run.data();
        data.status = RunStatus::Cancelled;
        data.finished_at = Some(now_system());
        data.exit_code = Some(runner::CANCELLED_EXIT_CODE);
    }
    run.events.push_status(
        RunStatus::Cancelled,
        Some(runner::CANCELLED_EXIT_CODE),
        None,
    );
    run.events.push(
        "done",
        json!({
            "status": RunStatus::Cancelled,
            "exit_code": runner::CANCELLED_EXIT_CODE,
            "artifacts": [],
        }),
    );
    run.events.close();
    // No executor ran, so no audit line is needed beyond the cancel itself.
}

async fn audit_run(inner: &Arc<Inner>, run: &Arc<Run>) {
    let (status, exit_code, error, duration_ms) = run.audit_summary();
    let files_in: Vec<&str> = run
        .spec
        .inputs
        .iter()
        .map(|input| input.path.as_str())
        .collect();
    let files_out_names: Vec<String> = {
        let data = run.data();
        data.artifacts
            .iter()
            .map(|artifact| artifact.name.clone())
            .collect()
    };
    let files_out: Vec<&str> = files_out_names.iter().map(String::as_str).collect();
    let audit = AuditRecord {
        time: now_rfc3339(),
        request_id: run.request_id.as_deref(),
        client: &run.principal,
        transport: "http",
        operation: "run",
        mode: Some(run.spec.mode.as_str()),
        run_id: Some(&run.id),
        server_name: run.spec.server_name.as_deref(),
        script_sha256: Some(&run.script_sha256),
        script_bytes: Some(run.script_bytes),
        script: inner.audit.script_body(&run.spec.script),
        files_in,
        files_out,
        exit_code,
        status: Some(status.as_str()),
        duration_ms,
        error: error.as_deref(),
    };
    if let Err(err) = inner.audit.append(&audit).await {
        tracing::error!(%err, "write audit log");
    }
}

fn new_run_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let suffix: u32 = rand::random();
    format!("run_{millis:x}_{suffix:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_keeps_entries_for_retained_runs_over_the_soft_cap() {
        let mut map = HashMap::new();
        for index in 0..4 {
            map.insert(
                format!("key-{index}"),
                IdempotentEntry {
                    request_hash: "hash".to_owned(),
                    run_id: if index == 0 {
                        "retained".to_owned()
                    } else {
                        format!("gone-{index}")
                    },
                },
            );
        }
        prune_idempotency_entries(&mut map, 1, |run_id| run_id == "retained");
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("key-0"));
    }

    fn test_manager(
        temp: &tempfile::TempDir,
        bin: &str,
        max_concurrent: usize,
        max_queued: usize,
    ) -> Result<RunManager, Box<dyn std::error::Error>> {
        let store = Arc::new(ArtifactStore::new(
            temp.path().join("artifacts"),
            4096,
            4096,
            Duration::from_secs(3600),
        )?);
        let audit = Arc::new(AuditLog::new(
            temp.path().join("audit.jsonl"),
            crate::audit::AuditConfig::default(),
        ));
        Ok(RunManager::new(ManagerOptions {
            home: temp.path().to_path_buf(),
            ego_browser: PathBuf::from(bin),
            max_concurrent_runs: max_concurrent,
            max_queued_runs: max_queued,
            default_timeout: Duration::from_secs(10),
            max_timeout: Duration::from_secs(60),
            max_stream_bytes: 1024,
            max_output_file_bytes: 1024,
            max_input_bytes: 1024,
            event_buffer_bytes: 4096,
            artifact_store: store,
            audit,
        })?)
    }

    fn spec(script: &str) -> RunSpec {
        RunSpec {
            mode: RunMode::Workspace,
            script: script.to_owned(),
            server_name: None,
            print: false,
            strip_types: false,
            input_type: None,
            timeout: Duration::from_secs(10),
            inputs: Vec::new(),
            dirs: Vec::new(),
            outputs: Vec::new(),
        }
    }

    #[test]
    fn validates_workspace_and_mirror_rules() {
        assert!(validate_spec(&spec("1"), Duration::from_secs(60)).is_ok());

        let mut bad = spec("1");
        bad.dirs.push("/tmp".to_owned());
        assert!(matches!(
            validate_spec(&bad, Duration::from_secs(60)),
            Err(SpecError::WorkspaceDirs)
        ));

        let mut mirror = spec("1");
        mirror.mode = RunMode::Mirror;
        mirror.outputs.push("a".to_owned());
        assert!(matches!(
            validate_spec(&mirror, Duration::from_secs(60)),
            Err(SpecError::MirrorOutputs)
        ));

        let mut traversal = spec("1");
        traversal.outputs.push("../x".to_owned());
        assert!(matches!(
            validate_spec(&traversal, Duration::from_secs(60)),
            Err(SpecError::BadOutputPath { .. })
        ));

        let mut too_slow = spec("1");
        too_slow.timeout = Duration::from_secs(120);
        assert!(matches!(
            validate_spec(&too_slow, Duration::from_secs(60)),
            Err(SpecError::InvalidTimeout { .. })
        ));
    }

    #[test]
    fn events_are_bounded_and_replayable() {
        let log = EventLog::new("run-1".to_owned(), 1024);
        for _ in 0..100 {
            log.push("stdout", json!({ "data_base64": "eA==" }));
        }
        let batch = log.since(0);
        let bytes: usize = batch
            .events
            .iter()
            .map(|event| event.data.len() + event.kind.len())
            .sum();
        assert!(bytes <= 1024 + 256, "{bytes}");
        assert!(batch.earliest > 1);
        let last = batch.events.last().map(|event| event.seq).unwrap_or(0);
        assert!(log.since(last).events.is_empty());
    }

    #[tokio::test]
    async fn artifact_pins_are_released_after_a_run() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = Arc::new(ArtifactStore::new(
            temp.path().join("artifacts"),
            4096,
            4096,
            Duration::from_secs(3600),
        )?);
        let artifact = store.put_bytes("in.txt", "text/plain", b"x", None).await?;
        let audit = Arc::new(AuditLog::new(
            temp.path().join("audit.jsonl"),
            crate::audit::AuditConfig::default(),
        ));
        // A manager without a real ego-browser is enough to check pinning.
        let manager = RunManager::new(ManagerOptions {
            home: temp.path().to_path_buf(),
            ego_browser: PathBuf::from("definitely-not-ego-browser"),
            max_concurrent_runs: 1,
            max_queued_runs: 2,
            default_timeout: Duration::from_secs(1),
            max_timeout: Duration::from_secs(60),
            max_stream_bytes: 1024,
            max_output_file_bytes: 1024,
            max_input_bytes: 1024,
            event_buffer_bytes: 4096,
            artifact_store: Arc::clone(&store),
            audit,
        })?;
        let mut spec = spec("1");
        spec.inputs.push(InputFile {
            path: "in.txt".to_owned(),
            source: InputSource::Artifact(artifact.id.clone()),
        });
        let outcome = manager.submit("test", None, spec, "hash".to_owned(), None)?;
        assert_eq!(outcome.run.summary.status, RunStatus::Queued);
        assert!(matches!(
            store.delete(&artifact.id).await,
            Err(ArtifactError::InUse)
        ));
        // The fake binary cannot start; wait for the run to fail and unpin.
        let mut status = RunStatus::Queued;
        for _ in 0..100 {
            status = manager
                .get(&outcome.run.summary.id)
                .map_or(RunStatus::Failed, |record| record.summary.status);
            if status.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(status.is_terminal(), "{status:?}");
        store.delete(&artifact.id).await?;
        Ok(())
    }
    #[test]
    fn admission_limit_is_shared_and_soft_cap_is_enforced() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let manager = test_manager(&temp, "definitely-not-ego-browser", 1, 0)?;
        assert!(manager.inner.reserve_admission());
        assert!(manager.inner.reserve_admission());
        assert!(!manager.inner.reserve_admission());
        manager.inner.in_flight.store(0, Ordering::SeqCst);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_mcp_execution_releases_admission_without_spawning()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let manager = test_manager(&temp, "definitely-not-ego-browser", 1, 2)?;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = manager.execute_once(spec("1"), &cancel).await;
        assert!(
            matches!(result, Err(ExecutionError::Cancelled)),
            "{result:?}"
        );
        assert_eq!(manager.in_flight(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn cancel_all_closes_events_and_refuses_new_runs()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let manager = test_manager(&temp, "definitely-not-ego-browser", 1, 2)?;
        let first = manager.submit("test", None, spec("1"), "h1".to_owned(), None)?;
        let second = manager.submit("test", None, spec("2"), "h2".to_owned(), None)?;
        assert_eq!(manager.cancel_all(), 2);
        assert!(manager.wait_idle(Duration::from_secs(5)).await);
        assert_eq!(manager.in_flight(), 0);
        for id in [&first.run.summary.id, &second.run.summary.id] {
            let run = manager.get_run(id).ok_or("missing run")?;
            assert!(run.status().is_terminal());
            assert!(run.events.is_closed());
        }
        let rejected = manager.submit("test", None, spec("3"), "h3".to_owned(), None);
        assert!(matches!(rejected, Err(SubmitError::TooManyRuns)));
        Ok(())
    }
}
