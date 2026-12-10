//! Tool arguments and results shared by the server and the client.

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Tool names. The client and the server must agree on these.
pub const TOOL_SKILL: &str = "skill";
pub const TOOL_HELP: &str = "help";
pub const TOOL_VERSION: &str = "version";
pub const TOOL_NODEJS: &str = "nodejs";

/// How a script run relates to the host filesystem.
///
/// `Workspace` is the default: every run gets an empty working directory, the
/// caller uploads inputs to relative paths and declares the relative outputs it
/// wants back. No JavaScript is injected and no SDK is patched.
///
/// `Mirror` is the explicit compatibility mode used by the bundled
/// `ego-browser` client: absolute POSIX caller paths are mapped into a per-run
/// mirror folder by a preamble loaded into the script.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    #[default]
    Workspace,
    Mirror,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Mirror => "mirror",
        }
    }
}

/// Arguments for tools that only select an ego lite instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ServerArgs {
    /// Same as `--ego-server-name`: connect to the matching named browser
    /// service on the host. Omit for the default service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct HelpArgs {
    /// Help topic, as in `ego-browser help <topic>`. Omit for general help.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

/// A file carried across the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FilePayload {
    /// In workspace mode: the relative target path inside the run's working
    /// directory. In mirror mode: the absolute path on the caller's machine.
    pub path: String,
    /// File contents, standard base64.
    pub content_base64: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct NodejsArgs {
    /// JavaScript to run, exactly what you would pass to
    /// `ego-browser nodejs -e`.
    pub script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// Same as `ego-browser nodejs --print`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub print: bool,
    /// Same as `ego-browser nodejs --strip-types`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strip_types: bool,
    /// Same as `ego-browser nodejs --input-type=<value>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_type: Option<String>,
    /// `workspace` (default) or `mirror` (compatibility mode).
    #[serde(default)]
    pub mode: RunMode,
    /// Input files. In workspace mode `path` is relative and is recreated
    /// inside the run's working directory. In mirror mode `path` is the
    /// caller's absolute path and is served by the preamble-backed mirror.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FilePayload>,
    /// Mirror mode: directories that exist on the caller's machine and that
    /// the script writes into. Workspace mode rejects this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<String>,
    /// Workspace mode: relative paths (files or directories) to return after
    /// the run. No other file is returned. Ignored by mirror mode, which keeps
    /// returning every changed file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    /// Upper bound for this run in milliseconds. Capped by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Result of a host-side `ego-browser` invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Files the run produced or changed.
    #[serde(default)]
    pub files: Vec<FilePayload>,
}
