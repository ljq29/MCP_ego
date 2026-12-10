//! Spawn the host's `ego-browser` with arguments built from typed tool input.
//! Callers never supply raw arguments, so `import` and `upgrade` cannot be
//! reached through the bridge.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::protocol::{HelpArgs, NodejsArgs};

/// Exit code reported when a run hits its time limit, as `timeout(1)` does.
pub const TIMEOUT_EXIT_CODE: i32 = 124;

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("invalid server name {0:?}: use up to 64 ASCII letters, digits, '-', '_' or '.'")]
    InvalidServerName(String),
    #[error("invalid input type {0:?}: use `module` or `commonjs`")]
    InvalidInputType(String),
    #[error("start {bin}: {source}")]
    Spawn {
        bin: PathBuf,
        source: std::io::Error,
    },
    #[error("talk to ego-browser: {0}")]
    Io(#[from] std::io::Error),
}

/// Which stream a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Receives output chunks as they are read, without being able to block the
/// child process. Implementations must be cheap; the run buffer is capped
/// separately.
pub trait StreamObserver: Send + Sync {
    fn chunk(&self, stream: Stream, bytes: &[u8]);
}

/// Everything one `ego-browser` execution needs beyond its arguments.
#[derive(Clone)]
pub struct RunOptions<'a> {
    pub timeout: Duration,
    pub cancel: &'a CancellationToken,
    pub cwd: Option<&'a Path>,
    pub observer: Option<Arc<dyn StreamObserver>>,
}

/// Arguments and stdin for one `ego-browser` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub args: Vec<String>,
    pub stdin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

fn server_flag(server_name: Option<&str>) -> Result<Option<String>, RunError> {
    let Some(name) = server_name else {
        return Ok(None);
    };
    let valid = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        return Err(RunError::InvalidServerName(name.to_owned()));
    }
    Ok(Some(format!("--ego-server-name={name}")))
}

fn with_server(server_name: Option<&str>, rest: &[&str]) -> Result<Vec<String>, RunError> {
    let mut args: Vec<String> = server_flag(server_name)?.into_iter().collect();
    args.extend(rest.iter().map(|arg| (*arg).to_owned()));
    Ok(args)
}

pub fn skill(server_name: Option<&str>) -> Result<Invocation, RunError> {
    Ok(Invocation {
        args: with_server(server_name, &["skill"])?,
        stdin: None,
    })
}

pub fn version(server_name: Option<&str>) -> Result<Invocation, RunError> {
    Ok(Invocation {
        args: with_server(server_name, &["--version"])?,
        stdin: None,
    })
}

pub fn help(args: &HelpArgs) -> Result<Invocation, RunError> {
    let mut rest = vec!["help"];
    if let Some(topic) = args.topic.as_deref() {
        rest.push(topic);
    }
    Ok(Invocation {
        args: with_server(args.server_name.as_deref(), &rest)?,
        stdin: None,
    })
}

/// Statement that loads the preamble.
///
/// `--sdk-path` cannot carry the preamble because it replaces ego's own SDK.
/// A synchronous `require` (Node loads ESM through it) works in module,
/// CommonJS and `--print` modes alike.
pub fn preamble_loader(preamble: &Path) -> Result<String, serde_json::Error> {
    let path = serde_json::to_string(&crate::paths::plain_path_string(preamble))?;
    Ok(format!(
        "process.getBuiltinModule(\"node:module\").createRequire(\"/\")({path});"
    ))
}

/// Put `loader` in front of the script's code without moving any line: after
/// a hashbang line and after a leading `"use strict"` directive, both of which
/// must stay first to keep their meaning.
pub fn with_loader(script: &str, loader: &str) -> String {
    let (hashbang, body) = if script.starts_with("#!") {
        match script.find('\n') {
            Some(end) => script.split_at(end + 1),
            None => (script, ""),
        }
    } else {
        ("", script)
    };
    let newline = if !hashbang.is_empty() && !hashbang.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let (directive, rest) = split_use_strict(body);
    let separator = if !directive.is_empty() && !directive.ends_with(';') {
        ";"
    } else {
        ""
    };
    format!("{hashbang}{newline}{directive}{separator}{loader}{rest}")
}

fn split_use_strict(body: &str) -> (&str, &str) {
    let start = body.len() - body.trim_start().len();
    for literal in ["\"use strict\"", "'use strict'"] {
        if body[start..].starts_with(literal) {
            let mut end = start + literal.len();
            if body[end..].starts_with(';') {
                end += 1;
            }
            return body.split_at(end);
        }
    }
    ("", body)
}

/// Whether the script has static `import`/`export` declarations. Node links
/// those before any statement runs, so the preamble's import hook would come
/// too late; such scripts are loaded as a module file after the preamble.
///
/// This is a small JavaScript lexer, not a line prefix check: comments,
/// strings, template text and regex literals are skipped, and dynamic
/// `import()`/`import.meta` are not static declarations.
pub fn has_static_imports(script: &str) -> bool {
    let mut lexer = Lexer::new(script);
    let mut previous = None;
    while let Some(token) = lexer.next() {
        match token {
            Token::Ident("import")
                if !matches!(previous, Some(Token::Punct('.')))
                    && is_static_import_next(lexer.peek()) =>
            {
                return true;
            }
            Token::Ident("export")
                if !matches!(previous, Some(Token::Punct('.')))
                    && is_static_export_next(lexer.peek()) =>
            {
                return true;
            }
            _ => {}
        }
        previous = Some(token);
    }
    false
}

fn is_static_import_next(next: Option<Token<'_>>) -> bool {
    matches!(
        next,
        Some(Token::Ident(_) | Token::String | Token::Punct('{' | '*'))
    )
}

fn is_static_export_next(next: Option<Token<'_>>) -> bool {
    match next {
        Some(Token::Ident(word)) => matches!(
            word,
            "default"
                | "const"
                | "let"
                | "var"
                | "function"
                | "class"
                | "async"
                | "type"
                | "interface"
                | "enum"
                | "namespace"
                | "declare"
                | "abstract"
        ),
        Some(Token::Punct('{' | '*' | '=')) => true,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Ident(&'a str),
    String,
    Template,
    Regex,
    Number,
    Punct(char),
}

#[derive(Debug, Clone)]
struct Lexer<'a> {
    source: &'a str,
    bytes: &'a [u8],
    index: usize,
    last: Option<Token<'a>>,
}

impl<'a> Lexer<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            index: 0,
            last: None,
        }
    }

    fn peek(&self) -> Option<Token<'a>> {
        self.clone().next()
    }

    fn next(&mut self) -> Option<Token<'a>> {
        self.skip_whitespace_and_comments();
        let byte = *self.bytes.get(self.index)?;
        let token = match byte {
            b'\'' | b'"' => {
                self.skip_string(byte);
                Token::String
            }
            b'`' => {
                self.index += 1;
                self.skip_template();
                Token::Template
            }
            b'/' if self.regex_allowed() => {
                self.skip_regex();
                Token::Regex
            }
            b'0'..=b'9' => {
                self.skip_number();
                Token::Number
            }
            b if is_ident_start(b) => {
                let start = self.index;
                self.index += 1;
                while self
                    .bytes
                    .get(self.index)
                    .is_some_and(|byte| is_ident_continue(*byte))
                {
                    self.index += 1;
                }
                Token::Ident(&self.source[start..self.index])
            }
            _ => {
                let ch = self.source[self.index..].chars().next()?;
                self.index += ch.len_utf8();
                Token::Punct(ch)
            }
        };
        self.last = Some(token);
        Some(token)
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            while self
                .bytes
                .get(self.index)
                .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                self.index += 1;
            }
            match (self.bytes.get(self.index), self.bytes.get(self.index + 1)) {
                (Some(b'/'), Some(b'/')) => {
                    self.index += 2;
                    while self
                        .bytes
                        .get(self.index)
                        .is_some_and(|byte| *byte != b'\n')
                    {
                        self.index += 1;
                    }
                }
                (Some(b'/'), Some(b'*')) => {
                    self.index += 2;
                    while self.index + 1 < self.bytes.len() {
                        if self.bytes[self.index] == b'*' && self.bytes[self.index + 1] == b'/' {
                            self.index += 2;
                            break;
                        }
                        self.index += 1;
                    }
                }
                _ => return,
            }
        }
    }

    fn skip_string(&mut self, quote: u8) {
        self.index += 1;
        while let Some(byte) = self.bytes.get(self.index).copied() {
            self.index += 1;
            match byte {
                b'\\' => self.index += 1,
                b'\n' | b'\r' => return,
                byte if byte == quote => return,
                _ => {}
            }
        }
    }

    fn skip_template(&mut self) {
        while let Some(byte) = self.bytes.get(self.index).copied() {
            match byte {
                b'\\' => self.index += 2,
                b'`' => {
                    self.index += 1;
                    return;
                }
                b'$' if self.bytes.get(self.index + 1) == Some(&b'{') => {
                    self.index += 2;
                    self.skip_expression();
                }
                _ => self.index += 1,
            }
        }
    }

    fn skip_expression(&mut self) {
        let mut depth = 1usize;
        while let Some(byte) = self.bytes.get(self.index).copied() {
            match byte {
                b'\'' | b'"' => self.skip_string(byte),
                b'`' => {
                    self.index += 1;
                    self.skip_template();
                }
                b'/' if self.bytes.get(self.index + 1) == Some(&b'/') => {
                    self.index += 2;
                    while self
                        .bytes
                        .get(self.index)
                        .is_some_and(|byte| *byte != b'\n')
                    {
                        self.index += 1;
                    }
                }
                b'/' if self.bytes.get(self.index + 1) == Some(&b'*') => {
                    self.index += 2;
                    while self.index + 1 < self.bytes.len() {
                        if self.bytes[self.index] == b'*' && self.bytes[self.index + 1] == b'/' {
                            self.index += 2;
                            break;
                        }
                        self.index += 1;
                    }
                }
                b'{' => {
                    depth += 1;
                    self.index += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.index += 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => self.index += 1,
            }
        }
    }

    fn skip_regex(&mut self) {
        self.index += 1;
        let mut in_class = false;
        while let Some(byte) = self.bytes.get(self.index).copied() {
            self.index += 1;
            match byte {
                b'\\' => self.index += 1,
                b'[' => in_class = true,
                b']' => in_class = false,
                b'/' if !in_class => {
                    while self
                        .bytes
                        .get(self.index)
                        .is_some_and(|byte| byte.is_ascii_alphabetic())
                    {
                        self.index += 1;
                    }
                    return;
                }
                b'\n' | b'\r' => return,
                _ => {}
            }
        }
    }

    fn skip_number(&mut self) {
        while self
            .bytes
            .get(self.index)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
        {
            self.index += 1;
        }
    }

    fn regex_allowed(&self) -> bool {
        match self.last {
            None => true,
            Some(Token::Punct(ch)) => matches!(
                ch,
                '(' | '['
                    | '{'
                    | ','
                    | ';'
                    | ':'
                    | '='
                    | '!'
                    | '&'
                    | '|'
                    | '?'
                    | '+'
                    | '-'
                    | '*'
                    | '%'
                    | '^'
                    | '~'
                    | '<'
                    | '>'
            ),
            Some(Token::Ident(word)) => matches!(
                word,
                "return"
                    | "typeof"
                    | "instanceof"
                    | "in"
                    | "of"
                    | "new"
                    | "delete"
                    | "void"
                    | "throw"
                    | "case"
                    | "do"
                    | "else"
                    | "yield"
                    | "await"
            ),
            _ => false,
        }
    }
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$')
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

/// `file://` URL for an absolute path.
pub fn file_url(path: &Path) -> String {
    let text = crate::paths::plain_path_string(path);
    let path = text.replace('\\', "/");
    let path = path.as_str();
    let mut url = if path.starts_with("//") {
        String::from("file:")
    } else if path.starts_with('/') {
        String::from("file://")
    } else {
        String::from("file:///")
    };
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

fn input_type_flag(value: Option<&str>) -> Result<Option<String>, RunError> {
    match value {
        None => Ok(None),
        Some(value @ ("module" | "commonjs")) => Ok(Some(format!("--input-type={value}"))),
        Some(other) => Err(RunError::InvalidInputType(other.to_owned())),
    }
}

/// Build the `ego-browser nodejs` call for workspace mode.
///
/// The script goes to stdin unchanged: no preamble, no loader and no module
/// file. Scripts with static imports are run as a module by asking
/// ego-browser for `--input-type=module`, which avoids injecting anything.
pub fn workspace_nodejs(args: &NodejsArgs) -> Result<Invocation, RunError> {
    let mut argv = with_server(args.server_name.as_deref(), &["nodejs"])?;
    if args.print {
        argv.push("--print".to_owned());
    }
    if args.strip_types {
        argv.push("--strip-types".to_owned());
    }
    let input_type =
        args.input_type.as_deref().map(str::to_owned).or_else(|| {
            (!args.print && has_static_imports(&args.script)).then(|| "module".to_owned())
        });
    if let Some(flag) = input_type_flag(input_type.as_deref())? {
        argv.push(flag);
    }
    Ok(Invocation {
        args: argv,
        stdin: Some(args.script.clone()),
    })
}

/// Build the `ego-browser nodejs` call. The script goes through stdin, which
/// ego-browser accepts up to 64 MiB and which avoids command-line limits.
///
/// With `module_file`, the caller has written the script there and stdin only
/// loads the preamble and then imports that file.
pub fn nodejs(
    args: &NodejsArgs,
    preamble: &Path,
    module_file: Option<&Path>,
) -> Result<Invocation, RunError> {
    let loader = preamble_loader(preamble).map_err(|err| RunError::Io(err.into()))?;
    let mut argv = with_server(args.server_name.as_deref(), &["nodejs"])?;
    if args.print {
        argv.push("--print".to_owned());
    }
    if args.strip_types {
        argv.push("--strip-types".to_owned());
    }
    if let Some(flag) = input_type_flag(args.input_type.as_deref())? {
        argv.push(flag);
    }
    let stdin = match module_file {
        Some(file) => {
            let url =
                serde_json::to_string(&file_url(file)).map_err(|err| RunError::Io(err.into()))?;
            format!("{loader}await import({url});")
        }
        None => with_loader(&args.script, &loader),
    };
    Ok(Invocation {
        args: argv,
        stdin: Some(stdin),
    })
}

/// How long to keep reading output after the run ended, for processes that
/// left the run's process group but still hold its stdout or stderr.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// Exit code reported when the caller cancelled the run, as for Ctrl-C.
pub const CANCELLED_EXIT_CODE: i32 = 130;

#[derive(Debug, Clone)]
pub struct EgoBrowser {
    bin: PathBuf,
    max_stream_bytes: usize,
}

enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

impl EgoBrowser {
    pub fn new(bin: PathBuf, max_stream_bytes: usize) -> Self {
        Self {
            bin,
            max_stream_bytes,
        }
    }

    /// Run `invocation` until it exits, hits `timeout`, or `cancel` fires.
    /// Every process left in the run's process group is killed when it ends.
    pub async fn run(
        &self,
        invocation: &Invocation,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Output, RunError> {
        self.run_with(
            invocation,
            RunOptions {
                timeout,
                cancel,
                cwd: None,
                observer: None,
            },
        )
        .await
    }

    /// Like [`EgoBrowser::run`], with an optional working directory and an
    /// observer for output chunks.
    pub async fn run_with(
        &self,
        invocation: &Invocation,
        options: RunOptions<'_>,
    ) -> Result<Output, RunError> {
        let mut command = Command::new(&self.bin);
        command
            .args(&invocation.args)
            .stdin(if invocation.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = options.cwd {
            command.current_dir(cwd);
        }
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        let job = crate::win_job::WinJob::create();
        let mut child = command.spawn().map_err(|source| RunError::Spawn {
            bin: self.bin.clone(),
            source,
        })?;
        // The group id outlives the leader, so keep it for after `wait`.
        let group = child.id();
        #[cfg(windows)]
        let job_assigned = group.is_some_and(|pid| job.as_ref().is_some_and(|job| job.assign(pid)));

        let stdin_task = match (child.stdin.take(), invocation.stdin.clone()) {
            (Some(mut pipe), Some(text)) => Some(tokio::spawn(async move {
                pipe.write_all(text.as_bytes()).await?;
                pipe.shutdown().await
            })),
            _ => None,
        };
        let stdout = Arc::new(Mutex::new(Capped::new(self.max_stream_bytes)));
        let stderr = Arc::new(Mutex::new(Capped::new(self.max_stream_bytes)));
        let mut readers = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            readers.push(tokio::spawn(pump(
                pipe,
                Arc::clone(&stdout),
                options.observer.clone(),
                Stream::Stdout,
            )));
        }
        if let Some(pipe) = child.stderr.take() {
            readers.push(tokio::spawn(pump(
                pipe,
                Arc::clone(&stderr),
                options.observer.clone(),
                Stream::Stderr,
            )));
        }

        let ended = tokio::select! {
            status = child.wait() => Ended::Exited(status?),
            () = tokio::time::sleep(options.timeout) => Ended::TimedOut,
            () = options.cancel.cancelled() => Ended::Cancelled,
        };
        #[cfg(unix)]
        kill_group(group);
        #[cfg(windows)]
        {
            // The job owns descendants that left the leader's process tree.
            // Terminating it also covers a normal leader exit; taskkill is a
            // fallback only when the process could not be assigned.
            if let (Some(job), true) = (&job, job_assigned) {
                job.terminate();
                // TerminateJobObject is asynchronous. Wait briefly so a
                // detached child releases its cwd and the workspace can be
                // removed immediately after the run.
                for _ in 0..40 {
                    if job.active_processes().is_none_or(|active| active == 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            if !job_assigned {
                kill_group(group);
            }
        }
        if !matches!(ended, Ended::Exited(_)) {
            // Also reaps the child.
            let _ = child.kill().await;
        }
        if let Some(task) = stdin_task {
            // A script that exits early closes stdin; that is not an error.
            task.abort();
        }
        let drained = tokio::time::timeout(PIPE_GRACE, async {
            for reader in &mut readers {
                let _ = reader.await;
            }
        })
        .await
        .is_ok();
        for reader in &readers {
            reader.abort();
        }

        let (stdout, stdout_truncated) = take_text(&stdout);
        let (mut stderr, stderr_truncated) = take_text(&stderr);
        let mut note = |line: String| {
            if !stderr.is_empty() && !stderr.ends_with('\n') {
                stderr.push('\n');
            }
            stderr.push_str(&line);
        };
        if !drained {
            note("ego-bridge: a detached process kept the output open; later output is not included\n".to_owned());
        }
        let exit_code = match ended {
            Ended::Exited(status) => exit_code(status),
            Ended::TimedOut => {
                note(format!(
                    "ego-bridge: run stopped after its {} time limit\n",
                    humantime::format_duration(options.timeout)
                ));
                TIMEOUT_EXIT_CODE
            }
            Ended::Cancelled => {
                note("ego-bridge: run cancelled by the caller\n".to_owned());
                CANCELLED_EXIT_CODE
            }
        };
        Ok(Output {
            exit_code,
            stdout,
            stderr,
            timed_out: matches!(ended, Ended::TimedOut),
            cancelled: matches!(ended, Ended::Cancelled),
            stdout_truncated,
            stderr_truncated,
        })
    }
}

/// Kill the run's process group (Unix) or process tree (Windows). Errors mean
/// the processes are already gone.
#[cfg(unix)]
fn kill_group(leader: Option<u32>) {
    let pid = leader
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw);
    if let Some(pid) = pid {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

#[cfg(windows)]
fn kill_group(leader: Option<u32>) {
    if let Some(pid) = leader {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(not(any(unix, windows)))]
fn kill_group(_leader: Option<u32>) {}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// Output kept up to a byte cap, counting what was dropped.
#[derive(Debug)]
struct Capped {
    kept: Vec<u8>,
    dropped: usize,
    cap: usize,
}

impl Capped {
    fn new(cap: usize) -> Self {
        Self {
            kept: Vec::new(),
            dropped: 0,
            cap,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let take = self.cap.saturating_sub(self.kept.len()).min(chunk.len());
        self.kept.extend_from_slice(&chunk[..take]);
        self.dropped += chunk.len() - take;
    }

    fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.kept).into_owned();
        if self.dropped > 0 {
            text.push_str(&format!(
                "\n[ego-bridge: output truncated, {} bytes dropped]\n",
                self.dropped
            ));
        }
        text
    }

    fn dropped(&self) -> usize {
        self.dropped
    }
}

fn take_text(buffer: &Mutex<Capped>) -> (String, bool) {
    let buffer = buffer.lock().unwrap_or_else(PoisonError::into_inner);
    (buffer.text(), buffer.dropped() > 0)
}

/// Copy a stream into `buffer` until it ends, optionally notifying an observer.
async fn pump(
    mut reader: impl AsyncRead + Unpin,
    buffer: Arc<Mutex<Capped>>,
    observer: Option<Arc<dyn StreamObserver>>,
    stream: Stream,
) -> std::io::Result<()> {
    let mut chunk = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(&chunk[..read]);
        if let Some(observer) = &observer {
            observer.chunk(stream, &chunk[..read]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOADER: &str = "L;";

    #[test]
    fn builds_cli_arguments_like_ego_browser() -> Result<(), RunError> {
        assert_eq!(skill(None)?.args, vec!["skill"]);
        assert_eq!(
            version(Some("app-a"))?.args,
            vec!["--ego-server-name=app-a", "--version"]
        );
        let help_args = HelpArgs {
            topic: Some("nodejs".to_owned()),
            server_name: None,
        };
        assert_eq!(help(&help_args)?.args, vec!["help", "nodejs"]);

        let run = NodejsArgs {
            script: "console.log(1)".to_owned(),
            print: true,
            input_type: Some("module".to_owned()),
            ..NodejsArgs::default()
        };
        let invocation = nodejs(&run, Path::new("/runs/1/preamble.mjs"), None)?;
        assert_eq!(
            invocation.args,
            vec!["nodejs", "--print", "--input-type=module"]
        );
        // The loader shares line 1 with the script so line numbers match.
        assert_eq!(
            invocation.stdin.as_deref(),
            Some(
                "process.getBuiltinModule(\"node:module\").createRequire(\"/\")(\"/runs/1/preamble.mjs\");console.log(1)"
            )
        );
        Ok(())
    }

    #[test]
    fn module_scripts_are_imported_after_the_preamble() -> Result<(), RunError> {
        let run = NodejsArgs {
            script: "import fs from \"node:fs\";".to_owned(),
            ..NodejsArgs::default()
        };
        let invocation = nodejs(
            &run,
            Path::new("/runs/1/preamble.mjs"),
            Some(Path::new("/runs/1/my script.mjs")),
        )?;
        let stdin = invocation.stdin.unwrap_or_default();
        assert!(
            stdin.ends_with("await import(\"file:///runs/1/my%20script.mjs\");"),
            "{stdin}"
        );
        assert!(!stdin.contains("node:fs"));
        Ok(())
    }

    #[test]
    fn file_urls_support_unix_and_windows_paths() {
        assert_eq!(
            file_url(Path::new("/runs/my script.mjs")),
            "file:///runs/my%20script.mjs"
        );
        assert_eq!(
            file_url(Path::new(r"C:\runs\my script.mjs")),
            "file:///C:/runs/my%20script.mjs"
        );
        assert_eq!(
            file_url(Path::new(r"\\server\share\script.mjs")),
            "file://server/share/script.mjs"
        );
        assert_eq!(
            file_url(Path::new(r"\\?\C:\runs\script.mjs")),
            "file:///C:/runs/script.mjs"
        );
        assert_eq!(
            file_url(Path::new(r"\\?\UNC\server\share\script.mjs")),
            "file://server/share/script.mjs"
        );
    }

    #[test]
    fn workspace_nodejs_passes_the_script_unchanged() -> Result<(), RunError> {
        let args = NodejsArgs {
            script: "import fs from \"node:fs\";\nconsole.log(1)".to_owned(),
            ..NodejsArgs::default()
        };
        let invocation = workspace_nodejs(&args)?;
        assert_eq!(invocation.args, vec!["nodejs", "--input-type=module"]);
        assert_eq!(invocation.stdin.as_deref(), Some(args.script.as_str()));
        assert!(
            !invocation
                .stdin
                .as_deref()
                .unwrap_or_default()
                .contains("preamble")
        );

        let commonjs = NodejsArgs {
            script: "console.log(1)".to_owned(),
            ..NodejsArgs::default()
        };
        assert_eq!(workspace_nodejs(&commonjs)?.args, vec!["nodejs"]);
        Ok(())
    }

    #[test]
    fn rejects_unknown_input_types() {
        let args = NodejsArgs {
            script: "1".to_owned(),
            input_type: Some("module --inspect".to_owned()),
            ..NodejsArgs::default()
        };
        assert!(matches!(
            workspace_nodejs(&args),
            Err(RunError::InvalidInputType(_))
        ));
    }

    #[test]
    fn loader_keeps_hashbang_and_use_strict_first() {
        assert_eq!(with_loader("a()\nb()", LOADER), "L;a()\nb()");
        assert_eq!(
            with_loader("#!/usr/bin/env node\na()", LOADER),
            "#!/usr/bin/env node\nL;a()"
        );
        assert_eq!(
            with_loader("#!/usr/bin/env node", LOADER),
            "#!/usr/bin/env node\nL;"
        );
        assert_eq!(
            with_loader("\"use strict\";\na()", LOADER),
            "\"use strict\";L;\na()"
        );
        assert_eq!(
            with_loader("'use strict'\na()", LOADER),
            "'use strict';L;\na()"
        );
        assert_eq!(
            with_loader("#!/bin/node\n  'use strict';x", LOADER),
            "#!/bin/node\n  'use strict';L;x"
        );
    }

    #[test]
    fn detects_static_imports_and_exports_only() {
        assert!(has_static_imports("import fs from \"node:fs\";"));
        assert!(has_static_imports("const a = 1;\n  import { x } from 'y';"));
        assert!(has_static_imports("import * as p from \"node:path\""));
        assert!(has_static_imports("import \"side-effect\";"));
        assert!(has_static_imports("import type { X } from \"y\";"));
        assert!(has_static_imports("export const a = 1;"));
        assert!(has_static_imports("export default function () {}"));
        assert!(has_static_imports("export { a as b };"));
        assert!(has_static_imports("export * from \"x\";"));
        assert!(!has_static_imports("const fs = await import(\"node:fs\");"));
        assert!(!has_static_imports("console.log(import.meta.url)"));
        assert!(!has_static_imports("const important = 1;"));
    }

    #[test]
    fn ignores_import_words_in_comments_strings_and_templates() {
        assert!(!has_static_imports("// import fs from \"node:fs\";"));
        assert!(!has_static_imports("/* export const a = 1; */"));
        assert!(!has_static_imports(
            "const a = \"import fs from 'node:fs'\";"
        ));
        assert!(!has_static_imports("const a = 'export { x }';"));
        assert!(!has_static_imports(
            "const a = `import fs from \"node:fs\"`;"
        ));
        assert!(!has_static_imports(
            "const a = `prefix ${import(\"node:fs\")} export default`;"
        ));
        assert!(!has_static_imports("const a = /import\\s+fs/;"));
        assert!(!has_static_imports("const a = obj.import; obj.export;"));
        assert!(!has_static_imports("const a = { import: 1, export: 2 };"));
    }

    #[test]
    fn rejects_server_names_that_could_smuggle_arguments() {
        for bad in ["", "a b", "x --version", "a/b", &"x".repeat(65)] {
            assert!(
                matches!(skill(Some(bad)), Err(RunError::InvalidServerName(_))),
                "{bad:?}"
            );
        }
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Invocation {
        Invocation {
            args: vec!["-c".to_owned(), script.to_owned()],
            stdin: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn captures_output_exit_code_and_stdin() -> Result<(), Box<dyn std::error::Error>> {
        let ego = EgoBrowser::new(PathBuf::from("/bin/sh"), 1024);
        let invocation = Invocation {
            stdin: Some("hello".to_owned()),
            ..sh("cat; echo err >&2; exit 3")
        };
        let output = ego
            .run(
                &invocation,
                Duration::from_secs(10),
                &CancellationToken::new(),
            )
            .await?;
        assert_eq!(output.exit_code, 3);
        assert_eq!(output.stdout, "hello");
        assert_eq!(output.stderr, "err\n");
        assert!(!output.timed_out);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stops_runs_that_exceed_the_time_limit() -> Result<(), Box<dyn std::error::Error>> {
        let ego = EgoBrowser::new(PathBuf::from("/bin/sh"), 1024);
        // The background `sleep` is a second process in the group holding
        // stdout open: the whole group must die, not only the shell.
        let started = std::time::Instant::now();
        let output = ego
            .run(
                &sh("sleep 30 & sleep 30"),
                Duration::from_millis(1500),
                &CancellationToken::new(),
            )
            .await?;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(output.timed_out);
        assert_eq!(output.exit_code, TIMEOUT_EXIT_CODE);
        assert!(
            output.stderr.contains("after its 1s 500ms time limit"),
            "{}",
            output.stderr
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_processes_do_not_outlive_a_finished_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let ego = EgoBrowser::new(PathBuf::from("/bin/sh"), 1024);
        let started = std::time::Instant::now();
        let output = ego
            .run(
                &sh("sleep 30 & echo done"),
                Duration::from_secs(60),
                &CancellationToken::new(),
            )
            .await?;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout, "done\n");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_stops_the_run() -> Result<(), Box<dyn std::error::Error>> {
        let ego = EgoBrowser::new(PathBuf::from("/bin/sh"), 1024);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let output = ego
            .run(&sh("sleep 30"), Duration::from_secs(60), &cancel)
            .await?;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(output.exit_code, CANCELLED_EXIT_CODE);
        assert!(output.stderr.contains("cancelled"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn truncates_oversized_output() -> Result<(), Box<dyn std::error::Error>> {
        let ego = EgoBrowser::new(PathBuf::from("/bin/sh"), 10);
        let output = ego
            .run(
                &sh("printf 'abcdefghijklmnop'"),
                Duration::from_secs(10),
                &CancellationToken::new(),
            )
            .await?;
        assert!(
            output
                .stdout
                .starts_with("abcdefghij\n[ego-bridge: output truncated, 6 bytes")
        );
        Ok(())
    }
}
