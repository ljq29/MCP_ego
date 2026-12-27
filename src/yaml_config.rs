//! The `config.yaml` file that lives next to the executable. It holds every
//! `serve` setting plus a plaintext bearer token that is generated on first
//! run and written back into the file without disturbing comments or layout.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;

use crate::tokens::Scope;

pub const CONFIG_FILE_NAME: &str = "config.yaml";

/// Template written on first run. Every key sits below its own comment lines
/// so that replacing a value never removes documentation.
pub const TEMPLATE: &str = r#"# ego-bridge configuration
#
# This file is created next to ego-bridge.exe on first run. Values here are
# used by `ego-bridge` (no subcommand), `ego-bridge serve` and `ego-bridge
# token` subcommands. Command-line flags and environment variables override
# these values; built-in defaults apply when a key is missing or empty.

# Address to listen on.
# Default: "0.0.0.0:8787" (all IPv4 interfaces).
# Use "127.0.0.1:8787" to keep the listener on loopback only.
# WARNING: binding 0.0.0.0 exposes the bridge to every IPv4 interface that can
# route here, and a bearer token is equivalent to command execution on this
# PC. Restrict access with a firewall, a private network or a tunnel.
listen: "0.0.0.0:8787"

# Path to the host's ego-browser executable.
# Empty: search PATH first, then the ego lite default install location.
ego_browser: ""

# Accept `?token=...` as a fallback when no Authorization header is present.
# Off by default because query strings are commonly written to logs and history.
allow_query_token: false

# Exact CORS origins to allow, for example ["https://app.example.com"].
# Leave empty to disable CORS.
cors_origins: []

# Scripts that may run at the same time.
max_concurrent_runs: 4

# Runs that may wait for a slot (plus the running ones).
max_queued_runs: 64

# Time limit for a run that does not ask for one (for example "30s" or 600).
default_timeout: "10m"

# Upper bound for any run's time limit.
max_timeout: "60m"

# Largest accepted request in MiB (scripts plus JSON metadata).
max_request_mib: 160

# Largest total of output files returned per run, in MiB.
max_output_mib: 64

# Largest single artifact, uploaded or produced, in MiB.
max_artifact_mib: 64

# Total artifact-store capacity in MiB.
max_artifact_store_mib: 1024

# How long unpinned artifacts are retained, for example "7d".
artifact_ttl: "7d"

# Largest stdout or stderr kept per run, in MiB.
max_stream_mib: 16

# Per-run SSE replay buffer in KiB.
event_buffer_kib: 4096

# Write script bodies to the audit log. Off by default; only a SHA-256 digest
# and the script size are recorded otherwise.
audit_script_body: false

# Size at which the audit log rotates, in MiB (three rotated files are kept).
max_audit_mib: 16

# Directory for tokens.json, runs/, artifacts/ and audit.jsonl.
# Empty: the directory containing this config.yaml. EGO_BRIDGE_HOME overrides.
home: ""

# Bearer token used by the built-in "config-agent" client.
# Empty: a token is generated on startup and written back into this file with
# all comments preserved, then reused on later restarts.
# WARNING: this token is stored here in PLAINTEXT and grants access according
# to token_scope. With token_scope "execute" it is equivalent to running
# commands as this user. Keep this folder private, and run with --rotate-token
# (or delete this value) if it leaks.
token: ""

# Scope of the token above: readonly, execute or admin.
token_scope: execute

# Open /setup#token=... in the default browser once the server is ready.
# Off by default. Set true (or pass --open-browser) to open it automatically.
# EGO_BRIDGE_NO_BROWSER=1 also suppresses the browser launch.
open_browser: false
"#;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub listen: Option<std::net::SocketAddr>,
    pub ego_browser: Option<PathBuf>,
    pub allow_query_token: Option<bool>,
    pub cors_origins: Option<Vec<String>>,
    pub max_concurrent_runs: Option<usize>,
    pub max_queued_runs: Option<usize>,
    #[serde(deserialize_with = "deserialize_opt_duration")]
    pub default_timeout: Option<Duration>,
    #[serde(deserialize_with = "deserialize_opt_duration")]
    pub max_timeout: Option<Duration>,
    pub max_request_mib: Option<usize>,
    pub max_output_mib: Option<usize>,
    pub max_artifact_mib: Option<usize>,
    pub max_artifact_store_mib: Option<usize>,
    #[serde(deserialize_with = "deserialize_opt_duration")]
    pub artifact_ttl: Option<Duration>,
    pub max_stream_mib: Option<usize>,
    pub event_buffer_kib: Option<usize>,
    pub audit_script_body: Option<bool>,
    pub max_audit_mib: Option<usize>,
    pub home: Option<PathBuf>,
    pub token: Option<String>,
    pub token_scope: Option<Scope>,
    pub open_browser: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DurationValue {
    Text(String),
    Seconds(u64),
}

fn deserialize_opt_duration<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<DurationValue>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(DurationValue::Text(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            humantime::parse_duration(trimmed)
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
        Some(DurationValue::Seconds(seconds)) => Ok(Some(Duration::from_secs(seconds))),
    }
}

impl FileConfig {
    pub fn token_value(&self) -> Option<&str> {
        self.token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub fn home_value(&self) -> Option<&Path> {
        self.home
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
    }

    pub fn ego_browser_value(&self) -> Option<&Path> {
        self.ego_browser
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
    }
}

/// Directory that contains the running executable.
pub fn exe_dir() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|err| anyhow::anyhow!("locate executable: {err}"))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow::anyhow!("executable {} has no parent directory", exe.display()))
}

/// Default config file location: `config.yaml` next to the executable.
pub fn default_config_path() -> anyhow::Result<PathBuf> {
    Ok(exe_dir()?.join(CONFIG_FILE_NAME))
}

/// Load the config file, creating the commented template when it is missing.
/// Returns the original text and the parsed config.
pub fn load_or_create(path: &Path) -> anyhow::Result<(String, FileConfig)> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let config = if text.trim().is_empty() {
                FileConfig::default()
            } else {
                serde_yaml_ng::from_str::<FileConfig>(&text)
                    .map_err(|err| anyhow::anyhow!("parse {}: {err}", path.display()))?
            };
            Ok((text, config))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            crate::config::write_private(path, TEMPLATE.as_bytes())
                .map_err(|err| anyhow::anyhow!("write {}: {err}", path.display()))?;
            let config = serde_yaml_ng::from_str::<FileConfig>(TEMPLATE)
                .map_err(|err| anyhow::anyhow!("parse built-in config template: {err}"))?;
            Ok((TEMPLATE.to_owned(), config))
        }
        Err(err) => Err(anyhow::anyhow!("read {}: {err}", path.display())),
    }
}

/// Set `token` in the YAML document, preserving comments and formatting, and
/// write it back to `path`. Returns the updated text.
pub fn write_token(path: &Path, current_text: &str, token: &str) -> anyhow::Result<String> {
    let document = if current_text.trim().is_empty() {
        yaml_edit::Document::from_str(TEMPLATE)
            .map_err(|err| anyhow::anyhow!("parse built-in config template: {err}"))?
    } else {
        match yaml_edit::Document::from_str(current_text) {
            Ok(document) if document.as_mapping().is_some() => document,
            Ok(_) | Err(_) => yaml_edit::Document::from_str(TEMPLATE)
                .map_err(|err| anyhow::anyhow!("parse built-in config template: {err}"))?,
        }
    };
    {
        let mapping = document
            .as_mapping()
            .ok_or_else(|| anyhow::anyhow!("config document is not a YAML mapping"))?;
        mapping.set("token", token);
    }
    let output = document.to_string();
    crate::config::write_private(path, output.as_bytes())
        .map_err(|err| anyhow::anyhow!("write {}: {err}", path.display()))?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_defaults_match_the_documented_values() -> Result<(), Box<dyn std::error::Error>> {
        let config: FileConfig = serde_yaml_ng::from_str(TEMPLATE)?;
        assert_eq!(
            config.listen.map(|listen| listen.to_string()).as_deref(),
            Some("0.0.0.0:8787")
        );
        assert_eq!(
            config.ego_browser_value().map(|path| path.to_path_buf()),
            None
        );
        assert_eq!(config.allow_query_token, Some(false));
        assert_eq!(config.cors_origins, Some(Vec::new()));
        assert_eq!(config.max_concurrent_runs, Some(4));
        assert_eq!(config.max_queued_runs, Some(64));
        assert_eq!(config.default_timeout, Some(Duration::from_secs(600)));
        assert_eq!(config.max_timeout, Some(Duration::from_secs(3600)));
        assert_eq!(config.max_request_mib, Some(160));
        assert_eq!(config.max_output_mib, Some(64));
        assert_eq!(config.max_artifact_mib, Some(64));
        assert_eq!(config.max_artifact_store_mib, Some(1024));
        assert_eq!(config.artifact_ttl, Some(Duration::from_secs(7 * 86400)));
        assert_eq!(config.max_stream_mib, Some(16));
        assert_eq!(config.event_buffer_kib, Some(4096));
        assert_eq!(config.audit_script_body, Some(false));
        assert_eq!(config.max_audit_mib, Some(16));
        assert_eq!(config.home_value(), None);
        assert_eq!(config.token_value(), None);
        assert_eq!(config.token_scope, Some(Scope::Execute));
        assert_eq!(config.open_browser, Some(false));
        assert!(TEMPLATE.contains("0.0.0.0:8787"));
        assert!(TEMPLATE.contains("127.0.0.1:8787"));
        assert!(TEMPLATE.contains("PLAINTEXT"));
        Ok(())
    }

    #[test]
    fn partial_yaml_and_unknown_keys_are_accepted() -> Result<(), Box<dyn std::error::Error>> {
        let text = "max_concurrent_runs: 9\nunknown_key: true\ndefault_timeout: 45\n";
        let config: FileConfig = serde_yaml_ng::from_str(text)?;
        assert_eq!(config.max_concurrent_runs, Some(9));
        assert_eq!(config.default_timeout, Some(Duration::from_secs(45)));
        assert_eq!(config.listen, None);
        assert_eq!(config.token_value(), None);
        Ok(())
    }

    #[test]
    fn whitespace_values_are_treated_as_unset() -> Result<(), Box<dyn std::error::Error>> {
        let text = "token: \"   \"\nhome: \"\"\nego_browser: \"\"\n";
        let config: FileConfig = serde_yaml_ng::from_str(text)?;
        assert_eq!(config.token_value(), None);
        assert_eq!(config.home_value(), None);
        assert_eq!(config.ego_browser_value(), None);
        Ok(())
    }

    #[test]
    fn load_or_create_creates_once_and_keeps_later_edits() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("nested").join(CONFIG_FILE_NAME);
        let (text, config) = load_or_create(&path)?;
        assert_eq!(text, TEMPLATE);
        assert_eq!(config.max_concurrent_runs, Some(4));
        assert!(path.is_file());

        std::fs::write(&path, "max_concurrent_runs: 9\n")?;
        let (text, config) = load_or_create(&path)?;
        assert_eq!(text, "max_concurrent_runs: 9\n");
        assert_eq!(config.max_concurrent_runs, Some(9));
        Ok(())
    }

    #[test]
    fn write_token_preserves_comments_and_custom_values() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(CONFIG_FILE_NAME);
        let custom = TEMPLATE.replace(
            "# Scripts that may run at the same time.\nmax_concurrent_runs: 4",
            "# my custom note\nmax_concurrent_runs: 9",
        );
        assert!(custom.contains("# my custom note"));
        let token = "egb_abc-123_XYZ";
        let written = write_token(&path, &custom, token)?;
        assert!(written.contains("# my custom note"));
        assert!(written.contains("max_concurrent_runs: 9"));
        assert!(written.contains("# ego-bridge configuration"));
        assert!(written.contains(token));
        let saved = std::fs::read_to_string(&path)?;
        assert_eq!(saved, written);
        let config: FileConfig = serde_yaml_ng::from_str(&written)?;
        assert_eq!(config.token_value(), Some(token));
        assert_eq!(config.max_concurrent_runs, Some(9));
        Ok(())
    }

    #[test]
    fn write_token_falls_back_to_template_for_blank_or_non_mapping_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(CONFIG_FILE_NAME);
        let written = write_token(&path, "   \n", "egb_token_value")?;
        let config: FileConfig = serde_yaml_ng::from_str(&written)?;
        assert_eq!(config.token_value(), Some("egb_token_value"));
        assert!(written.contains("# ego-bridge configuration"));

        let written = write_token(&path, "- one\n- two\n", "egb_other")?;
        let config: FileConfig = serde_yaml_ng::from_str(&written)?;
        assert_eq!(config.token_value(), Some("egb_other"));
        Ok(())
    }
}
