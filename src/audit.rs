//! Append-only JSON Lines record of every execution: who, when, what ran and
//! how it ended. The file is owner-only because scripts can contain secrets,
//! so the script body is only written when explicitly enabled; by default only
//! its SHA-256 digest and size are recorded.

use std::path::{Path, PathBuf};

use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// How many rotated files to keep besides the active one.
const KEEP_ROTATED: usize = 3;

#[derive(Debug, Serialize)]
pub struct AuditRecord<'a> {
    pub time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<&'a str>,
    pub client: &'a str,
    /// `mcp` or `http`.
    pub transport: &'a str,
    /// Tool or API operation, for example `nodejs`, `skill`, `run`, `cancel`.
    pub operation: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_sha256: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_bytes: Option<usize>,
    /// Present only when script-body logging is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<&'a str>,
    pub files_in: Vec<&'a str>,
    pub files_out: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'a str>,
    pub duration_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub struct AuditConfig {
    /// Write the script body, not only its digest. Off by default.
    pub include_script_body: bool,
    /// Size at which the active file is rotated.
    pub max_bytes: u64,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            include_script_body: false,
            max_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    config: AuditConfig,
    lock: Mutex<()>,
}

impl AuditLog {
    pub fn new(path: PathBuf, config: AuditConfig) -> Self {
        Self {
            path,
            config,
            lock: Mutex::new(()),
        }
    }

    /// The script body to record, or `None` when body logging is disabled.
    pub fn script_body<'a>(&self, script: &'a str) -> Option<&'a str> {
        self.config.include_script_body.then_some(script)
    }

    pub async fn append(&self, record: &AuditRecord<'_>) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        let _guard = self.lock.lock().await;
        self.rotate_if_needed().await;
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&self.path).await?;
        file.write_all(&line).await?;
        file.flush().await
    }

    async fn rotate_if_needed(&self) {
        if self.config.max_bytes == 0 {
            return;
        }
        let size = match tokio::fs::metadata(&self.path).await {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                tracing::warn!(%err, "stat audit log");
                return;
            }
        };
        if size < self.config.max_bytes {
            return;
        }
        for index in (1..KEEP_ROTATED).rev() {
            let from = self.rotated(index);
            let to = self.rotated(index + 1);
            match tokio::fs::rename(&from, &to).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => tracing::warn!(%err, from = %from.display(), "rotate audit log"),
            }
        }
        let first = self.rotated(1);
        if let Err(err) = tokio::fs::rename(&self.path, &first).await {
            tracing::warn!(%err, "rotate audit log");
        }
    }

    fn rotated(&self, index: usize) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
}

/// The audit log path used by tests and callers that only have a home.
pub fn audit_path(home: &Path) -> PathBuf {
    crate::config::audit_path(home)
}

pub fn now_rfc3339() -> String {
    humantime::format_rfc3339_millis(std::time::SystemTime::now()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record<'a>(script: Option<&'a str>) -> AuditRecord<'a> {
        AuditRecord {
            time: now_rfc3339(),
            request_id: Some("rid_test"),
            client: "tester",
            transport: "http",
            operation: "run",
            mode: Some("workspace"),
            run_id: Some("run-1"),
            server_name: None,
            script_sha256: Some("deadbeef"),
            script_bytes: Some(3),
            script,
            files_in: Vec::new(),
            files_out: Vec::new(),
            exit_code: Some(0),
            status: Some("succeeded"),
            duration_ms: 1,
            error: None,
        }
    }

    #[tokio::test]
    async fn omits_the_script_body_by_default() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("audit.jsonl");
        let log = AuditLog::new(path.clone(), AuditConfig::default());
        let body = log.script_body("secret()");
        assert!(body.is_none());
        log.append(&record(body)).await?;
        let text = tokio::fs::read_to_string(&path).await?;
        assert!(text.contains("\"script_sha256\":\"deadbeef\""));
        assert!(!text.contains("secret"));
        Ok(())
    }

    #[tokio::test]
    async fn includes_the_body_when_enabled_and_rotates() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("audit.jsonl");
        let log = AuditLog::new(
            path.clone(),
            AuditConfig {
                include_script_body: true,
                max_bytes: 10,
            },
        );
        log.append(&record(log.script_body("secret()"))).await?;
        log.append(&record(log.script_body("secret()"))).await?;
        assert!(temp.path().join("audit.jsonl.1").exists());
        let text = tokio::fs::read_to_string(&path).await?;
        assert!(text.contains("secret()"));
        Ok(())
    }
}
