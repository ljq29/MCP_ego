//! Runtime options for `ego-bridge serve`, shared by the server, the REST API
//! and the tests.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Tunables for `ego-bridge serve`.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub listen: SocketAddr,
    pub home: PathBuf,
    pub ego_browser: PathBuf,
    /// Extra `Host` header values to accept (for example the tailnet name).
    pub allowed_hosts: Vec<String>,
    /// Accept a query-string token when no Authorization header is present.
    /// Disabled by default because URLs leak into logs and history.
    pub allow_query_token: bool,
    /// Exact origins allowed by CORS. Empty means CORS is disabled.
    pub cors_origins: Vec<String>,
    pub max_concurrent_runs: usize,
    pub max_queued_runs: usize,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub max_request_bytes: usize,
    pub max_script_bytes: usize,
    /// Largest total of output files returned per run.
    pub max_output_file_bytes: u64,
    /// Largest stdout or stderr kept per run.
    pub max_stream_bytes: usize,
    /// Largest accepted artifact, both uploaded and produced by a run.
    pub max_artifact_bytes: u64,
    /// Total capacity of the artifact store.
    pub max_artifact_store_bytes: u64,
    /// How long an unpinned artifact is retained.
    pub artifact_ttl: Duration,
    /// Per-run SSE replay buffer. Old events are dropped, never blocking the
    /// process output readers.
    pub event_buffer_bytes: usize,
    /// Write the script body to the audit log. Off by default; only the
    /// SHA-256 digest and size are recorded otherwise.
    pub audit_script_body: bool,
    /// Size at which the audit log rotates (three rotated files are kept).
    pub max_audit_bytes: u64,
}

impl ServeOptions {
    /// Reject bindings and origins that are unsafe or malformed at startup.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_concurrent_runs == 0 {
            return Err("max_concurrent_runs must be at least 1".to_owned());
        }
        if self.max_request_bytes == 0 {
            return Err("max_request_bytes must be at least 1".to_owned());
        }
        if self.default_timeout.is_zero() || self.default_timeout > self.max_timeout {
            return Err(
                "default_timeout must be greater than zero and no larger than max_timeout"
                    .to_owned(),
            );
        }
        if self.max_artifact_bytes == 0 || self.max_artifact_store_bytes == 0 {
            return Err("artifact limits must be at least 1".to_owned());
        }
        if self.max_artifact_store_bytes < self.max_artifact_bytes {
            return Err("max_artifact_store_bytes must be at least max_artifact_bytes".to_owned());
        }
        for origin in &self.cors_origins {
            validate_origin(origin)?;
        }
        Ok(())
    }
}

fn validate_origin(origin: &str) -> Result<(), String> {
    if origin == "*" {
        return Err(
            "wildcard CORS origins are not allowed; configure an explicit origin".to_owned(),
        );
    }
    let url =
        url::Url::parse(origin).map_err(|err| format!("invalid CORS origin {origin:?}: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("CORS origin {origin:?} must use http or https"));
    }
    if url.host().is_none() {
        return Err(format!("CORS origin {origin:?} has no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("CORS origin {origin:?} must not carry credentials"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(format!(
            "CORS origin {origin:?} must be only scheme://host[:port]"
        ));
    }
    Ok(())
}

/// Normalize an origin for exact comparison with the `Origin` header.
pub fn normalize_origin(origin: &str) -> String {
    origin.trim_end_matches('/').to_ascii_lowercase()
}

/// Maximum number of caller inputs per run.
pub const MAX_INPUTS: usize = 64;
/// Maximum number of declared workspace outputs per run.
pub const MAX_OUTPUTS: usize = 128;
/// Runs kept in memory for status queries.
pub const MAX_RETAINED_RUNS: usize = 1000;
/// Longest accepted script, independent of the request limit.
pub const MAX_SCRIPT_BYTES: usize = 4 * 1024 * 1024;
/// Longest accepted idempotency key.
pub const MAX_IDEMPOTENCY_KEY: usize = 128;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_wildcard_and_path_origins() {
        assert!(validate_origin("https://app.example.com").is_ok());
        assert!(validate_origin("https://app.example.com:8443").is_ok());
        assert!(validate_origin("https://app.example.com/").is_ok());
        assert!(validate_origin("*").is_err());
        assert!(validate_origin("https://app.example.com/path").is_err());
        assert!(validate_origin("file:///tmp").is_err());
    }

    #[test]
    fn normalizes_for_comparison() {
        assert_eq!(
            normalize_origin("HTTPS://App.Example.com/"),
            "https://app.example.com"
        );
    }
    #[test]
    fn rejects_a_default_timeout_longer_than_the_maximum() {
        let options = ServeOptions {
            listen: SocketAddr::from(([127, 0, 0, 1], 8787)),
            home: PathBuf::from("."),
            ego_browser: PathBuf::from("ego-browser"),
            allowed_hosts: Vec::new(),
            allow_query_token: false,
            cors_origins: Vec::new(),
            max_concurrent_runs: 1,
            max_queued_runs: 1,
            default_timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(60),
            max_request_bytes: 1,
            max_script_bytes: 1,
            max_output_file_bytes: 1,
            max_stream_bytes: 1,
            max_artifact_bytes: 1,
            max_artifact_store_bytes: 1,
            artifact_ttl: Duration::from_secs(1),
            event_buffer_bytes: 1,
            audit_script_body: false,
            max_audit_bytes: 1,
        };
        assert!(options.validate().is_err());
    }
}
