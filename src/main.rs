use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use clap::{Parser, Subcommand};
use ego_bridge::config::{self, ClientConfig};
use ego_bridge::protocol::{ServerArgs, TOOL_VERSION};
use ego_bridge::server::{self, ServeOptions};
use ego_bridge::tokens::{self, Scope, TokenStore};
use ego_bridge::yaml_config::{self, FileConfig};
use ego_bridge::{client, service, wt_tab};

const MIB: usize = 1024 * 1024;

const DEFAULT_MAX_CONCURRENT_RUNS: usize = 4;
const DEFAULT_MAX_QUEUED_RUNS: usize = 64;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const DEFAULT_MAX_REQUEST_MIB: usize = 160;
const DEFAULT_MAX_OUTPUT_MIB: usize = 64;
const DEFAULT_MAX_ARTIFACT_MIB: usize = 64;
const DEFAULT_MAX_ARTIFACT_STORE_MIB: usize = 1024;
const DEFAULT_ARTIFACT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEFAULT_MAX_STREAM_MIB: usize = 16;
const DEFAULT_EVENT_BUFFER_KIB: usize = 4096;
const DEFAULT_MAX_AUDIT_MIB: usize = 16;

#[derive(Debug, Parser)]
#[command(
    name = "ego-bridge",
    version,
    about = "Share this machine's ego lite browser with agents over MCP and a versioned REST API.",
    long_about = "Share this machine's ego lite browser with agents on other machines over MCP and a versioned REST API.\n\n\
        On the host: double-click ego-bridge or run `ego-bridge serve` to create config.yaml next to the executable, provision a token and start serving. `ego-bridge token add <name> [--scope readonly|execute|admin]` adds extra clients.\n\
        On a client: `ego-bridge connect --url <url>/mcp --token <token>`, then link this binary as\n\
        `ego-browser` and use it exactly like the real one. HTTP clients can use `/v1` and `/docs`."
)]
struct Cli {
    /// Path to config.yaml. Default: config.yaml next to the executable.
    #[arg(long, global = true, env = "EGO_BRIDGE_CONFIG")]
    config: Option<PathBuf>,
    /// Internal marker set when relaunched inside an existing Windows Terminal tab.
    #[arg(long = "inside-wt-tab", global = true, hide = true)]
    _inside_wt_tab: bool,
    #[command(flatten)]
    serve_args: ServeArgs,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Serve MCP at /mcp and REST at /v1 (host side).
    Serve(ServeArgs),
    /// Manage client tokens (host side).
    #[command(subcommand)]
    Token(TokenCommand),
    /// Save the bridge URL and token for this client and check they work.
    Connect {
        /// MCP endpoint, for example https://mac.example.ts.net/mcp
        #[arg(long)]
        url: String,
        #[arg(long)]
        token: String,
    },
    /// Run an ego-browser command line through the bridge (client side).
    /// Linking this binary as `ego-browser` does the same.
    Client {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install or remove the macOS LaunchAgent that keeps `serve` running.
    #[command(subcommand)]
    Service(ServiceCommand),
}

#[derive(Debug, Clone, clap::Args, Default)]
struct ServeArgs {
    /// Address to listen on. Defaults to config.yaml, then settings.json,
    /// then 0.0.0.0:8787. 0.0.0.0 binds every IPv4 interface: a token is
    /// equivalent to command execution on this host, so only expose it on
    /// networks you trust and restrict access with a firewall, private
    /// network, or tunnel. Pass 127.0.0.1:8787 to keep it on loopback.
    #[arg(long, env = "EGO_BRIDGE_LISTEN")]
    listen: Option<SocketAddr>,
    /// The host's ego-browser. Default: config.yaml, PATH, then the ego lite per-user CLI.
    #[arg(long, env = "EGO_BROWSER_BIN")]
    ego_browser: Option<PathBuf>,
    /// Accept `?token=...` as a fallback when no Authorization header is present.
    /// Opt-in because query strings are commonly written to logs and history.
    #[arg(
        long,
        env = "EGO_BRIDGE_ALLOW_QUERY_TOKEN",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    allow_query_token: Option<bool>,
    /// Exact CORS origin to allow, such as `https://app.example.com`.
    /// Repeatable. CORS is disabled when empty.
    #[arg(
        long = "cors-origin",
        env = "EGO_BRIDGE_CORS_ORIGINS",
        value_delimiter = ','
    )]
    cors_origins: Vec<String>,
    /// Scripts that may run at the same time.
    #[arg(long)]
    max_concurrent_runs: Option<usize>,
    /// Runs that may wait for a slot (plus the running ones).
    #[arg(long)]
    max_queued_runs: Option<usize>,
    /// Time limit for a run that does not ask for one.
    #[arg(long, value_parser = humantime::parse_duration)]
    default_timeout: Option<Duration>,
    /// Upper bound for any run's time limit.
    #[arg(long, value_parser = humantime::parse_duration)]
    max_timeout: Option<Duration>,
    /// Largest accepted request in MiB (scripts plus JSON metadata).
    #[arg(long)]
    max_request_mib: Option<usize>,
    /// Largest total of output files returned per run, in MiB.
    #[arg(long)]
    max_output_mib: Option<usize>,
    /// Largest single artifact, uploaded or produced, in MiB.
    #[arg(long)]
    max_artifact_mib: Option<usize>,
    /// Total artifact-store capacity in MiB.
    #[arg(long)]
    max_artifact_store_mib: Option<usize>,
    /// How long unpinned artifacts are retained.
    #[arg(long, value_parser = humantime::parse_duration)]
    artifact_ttl: Option<Duration>,
    /// Largest stdout or stderr kept per run, in MiB.
    #[arg(long)]
    max_stream_mib: Option<usize>,
    /// Per-run SSE replay buffer in KiB.
    #[arg(long)]
    event_buffer_kib: Option<usize>,
    /// Write script bodies to the audit log. Off by default; only a SHA-256
    /// digest and the script size are recorded otherwise.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    audit_script_body: Option<bool>,
    /// Size at which the audit log rotates (three rotated files are kept).
    #[arg(long)]
    max_audit_mib: Option<usize>,
    /// Force a new random token, replacing the token stored in config.yaml.
    #[arg(long, default_value_t = false)]
    rotate_token: bool,
    /// Open /setup#token=... in the default browser once ready.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    open_browser: Option<bool>,
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Create a token for a client. It is printed once and never stored.
    Add {
        name: String,
        /// readonly, execute (default) or admin.
        #[arg(long, value_parser = parse_scope, default_value = "execute")]
        scope: Scope,
    },
    /// List clients.
    List,
    /// Revoke a client's token. Takes effect on its next request.
    Revoke { name: String },
}

fn parse_scope(value: &str) -> Result<Scope, String> {
    value.parse()
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum ServiceCommand {
    /// Write and start the LaunchAgent with these `serve` options.
    Install(ServeArgs),
    /// Stop and remove the LaunchAgent.
    Uninstall,
}

#[cfg(windows)]
const EGO_BROWSER_BIN: &str = "ego-browser.exe";
#[cfg(not(windows))]
const EGO_BROWSER_BIN: &str = "ego-browser";

#[cfg(windows)]
fn default_ego_browser_local() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|home| {
        PathBuf::from(home)
            .join(".local/share/ego/active_version_dir")
            .join(EGO_BROWSER_BIN)
    })
}

#[cfg(not(windows))]
fn default_ego_browser_local() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/bin").join(EGO_BROWSER_BIN))
}

fn find_ego_browser() -> anyhow::Result<PathBuf> {
    let me = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok());
    let on_path = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|dir| dir.join(EGO_BROWSER_BIN));
    on_path
        .chain(default_ego_browser_local())
        .filter(|candidate| candidate.is_file())
        // Never pick this binary when it is linked as `ego-browser`.
        .find(|candidate| candidate.canonicalize().ok() != me)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cannot find the host's ego-browser; install ego lite or pass --ego-browser <path>"
            )
        })
}

fn mib(value: usize) -> u64 {
    u64::try_from(value.saturating_mul(MIB)).unwrap_or(u64::MAX)
}

fn config_dir(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Host-side home for `tokens.json`, `runs/`, `artifacts/` and `audit.jsonl`.
fn resolve_home(file_cfg: &FileConfig, config_path: &Path) -> PathBuf {
    if let Some(home) = std::env::var_os(config::HOME_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(home);
    }
    let dir = config_dir(config_path);
    if let Some(home) = file_cfg.home_value() {
        let path = PathBuf::from(home);
        return if path.is_absolute() {
            path
        } else {
            dir.join(path)
        };
    }
    dir
}

fn config_path_from(cli_config: Option<&Path>) -> anyhow::Result<PathBuf> {
    match cli_config {
        Some(path) => Ok(path.to_path_buf()),
        None => yaml_config::default_config_path(),
    }
}

fn load_config(cli_config: Option<&Path>) -> anyhow::Result<(PathBuf, String, FileConfig)> {
    let path = config_path_from(cli_config)?;
    let (text, config) = yaml_config::load_or_create(&path)?;
    Ok((path, text, config))
}

fn serve_options(
    args: &ServeArgs,
    file_cfg: &FileConfig,
    home: PathBuf,
) -> anyhow::Result<ServeOptions> {
    let ego_browser = match &args.ego_browser {
        Some(path) => path.clone(),
        None => match file_cfg.ego_browser_value() {
            Some(path) => path.to_path_buf(),
            None => find_ego_browser()?,
        },
    };
    let settings = config::load_settings(&home)?;
    let listen = args.listen.or(file_cfg.listen).unwrap_or(settings.listen);
    let cors_origins = if args.cors_origins.is_empty() {
        file_cfg.cors_origins.clone().unwrap_or_default()
    } else {
        args.cors_origins.clone()
    };
    let max_concurrent_runs = args
        .max_concurrent_runs
        .or(file_cfg.max_concurrent_runs)
        .unwrap_or(DEFAULT_MAX_CONCURRENT_RUNS)
        .max(1);
    let max_queued_runs = args
        .max_queued_runs
        .or(file_cfg.max_queued_runs)
        .unwrap_or(DEFAULT_MAX_QUEUED_RUNS)
        .max(1);
    let default_timeout = args
        .default_timeout
        .or(file_cfg.default_timeout)
        .unwrap_or(DEFAULT_TIMEOUT);
    let max_timeout = args
        .max_timeout
        .or(file_cfg.max_timeout)
        .unwrap_or(DEFAULT_MAX_TIMEOUT);
    let max_request_mib = args
        .max_request_mib
        .or(file_cfg.max_request_mib)
        .unwrap_or(DEFAULT_MAX_REQUEST_MIB);
    let max_output_mib = args
        .max_output_mib
        .or(file_cfg.max_output_mib)
        .unwrap_or(DEFAULT_MAX_OUTPUT_MIB);
    let max_artifact_mib = args
        .max_artifact_mib
        .or(file_cfg.max_artifact_mib)
        .unwrap_or(DEFAULT_MAX_ARTIFACT_MIB);
    let max_artifact_store_mib = args
        .max_artifact_store_mib
        .or(file_cfg.max_artifact_store_mib)
        .unwrap_or(DEFAULT_MAX_ARTIFACT_STORE_MIB);
    let artifact_ttl = args
        .artifact_ttl
        .or(file_cfg.artifact_ttl)
        .unwrap_or(DEFAULT_ARTIFACT_TTL);
    let max_stream_mib = args
        .max_stream_mib
        .or(file_cfg.max_stream_mib)
        .unwrap_or(DEFAULT_MAX_STREAM_MIB);
    let event_buffer_kib = args
        .event_buffer_kib
        .or(file_cfg.event_buffer_kib)
        .unwrap_or(DEFAULT_EVENT_BUFFER_KIB);
    let audit_script_body = args
        .audit_script_body
        .or(file_cfg.audit_script_body)
        .unwrap_or(false);
    let max_audit_mib = args
        .max_audit_mib
        .or(file_cfg.max_audit_mib)
        .unwrap_or(DEFAULT_MAX_AUDIT_MIB);
    let options = ServeOptions {
        listen,
        home,
        ego_browser,
        allow_query_token: args
            .allow_query_token
            .or(file_cfg.allow_query_token)
            .unwrap_or(false),
        cors_origins: cors_origins
            .iter()
            .map(|origin| origin.trim().to_owned())
            .filter(|origin| !origin.is_empty())
            .collect(),
        max_concurrent_runs,
        max_queued_runs,
        default_timeout,
        max_timeout,
        max_request_bytes: max_request_mib.saturating_mul(MIB),
        max_script_bytes: ego_bridge::options::MAX_SCRIPT_BYTES,
        max_output_file_bytes: mib(max_output_mib),
        max_stream_bytes: max_stream_mib.saturating_mul(MIB),
        max_artifact_bytes: mib(max_artifact_mib),
        max_artifact_store_bytes: mib(max_artifact_store_mib).max(mib(max_artifact_mib)),
        artifact_ttl,
        event_buffer_bytes: event_buffer_kib.saturating_mul(1024).max(1024),
        audit_script_body,
        max_audit_bytes: mib(max_audit_mib),
    };
    options.validate().map_err(|err| anyhow::anyhow!(err))?;
    Ok(options)
}

/// Serve flags for the LaunchAgent, resolved now because launchd starts with a
/// minimal PATH. Explicit flags take precedence over config.yaml so the
/// LaunchAgent stays deterministic; the browser is never opened from launchd
/// unless the operator explicitly asked for it.
fn service_args(args: &ServeArgs, options: &ServeOptions) -> Vec<String> {
    let bytes_to_mib = |bytes: u64| bytes / u64::try_from(MIB).unwrap_or(1);
    let mut out = vec![
        "--listen".to_owned(),
        options.listen.to_string(),
        "--ego-browser".to_owned(),
        options.ego_browser.to_string_lossy().into_owned(),
        "--max-concurrent-runs".to_owned(),
        options.max_concurrent_runs.to_string(),
        "--max-queued-runs".to_owned(),
        options.max_queued_runs.to_string(),
        "--default-timeout".to_owned(),
        humantime::format_duration(options.default_timeout).to_string(),
        "--max-timeout".to_owned(),
        humantime::format_duration(options.max_timeout).to_string(),
        "--max-request-mib".to_owned(),
        bytes_to_mib(options.max_request_bytes as u64).to_string(),
        "--max-output-mib".to_owned(),
        bytes_to_mib(options.max_output_file_bytes).to_string(),
        "--max-artifact-mib".to_owned(),
        bytes_to_mib(options.max_artifact_bytes).to_string(),
        "--max-artifact-store-mib".to_owned(),
        bytes_to_mib(options.max_artifact_store_bytes).to_string(),
        "--artifact-ttl".to_owned(),
        humantime::format_duration(options.artifact_ttl).to_string(),
        "--max-stream-mib".to_owned(),
        bytes_to_mib(options.max_stream_bytes as u64).to_string(),
        "--event-buffer-kib".to_owned(),
        (options.event_buffer_bytes / 1024).to_string(),
        "--max-audit-mib".to_owned(),
        bytes_to_mib(options.max_audit_bytes).to_string(),
    ];
    for origin in &options.cors_origins {
        out.push("--cors-origin".to_owned());
        out.push(origin.clone());
    }
    if options.allow_query_token {
        out.push("--allow-query-token".to_owned());
    }
    if options.audit_script_body {
        out.push("--audit-script-body".to_owned());
    }
    out.push("--open-browser".to_owned());
    out.push(args.open_browser.unwrap_or(false).to_string());
    out
}

fn init_tracing(default: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

async fn run_client(args: &[String]) -> anyhow::Result<i32> {
    let home = config::home_dir()?;
    let config = ClientConfig::load(&home)?;
    client::run(args, &config).await
}

#[cfg(windows)]
fn reject_elevated() -> anyhow::Result<()> {
    if std::env::var("EGO_BRIDGE_ALLOW_ELEVATED").ok().as_deref() == Some("1") {
        return Ok(());
    }
    let Ok(output) = std::process::Command::new("whoami.exe")
        .args(["/groups"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Ok(());
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.contains("S-1-16-12288") {
        anyhow::bail!(
            "ego lite rejects elevated processes (this shell has High Mandatory Level / administrator rights). \
             Run ego-bridge from a normal, non-elevated terminal, or double-click ego-bridge.exe."
        );
    }
    Ok(())
}

#[cfg(not(windows))]
fn reject_elevated() -> anyhow::Result<()> {
    Ok(())
}

fn probe_addr(listen: SocketAddr) -> SocketAddr {
    if listen.ip().is_unspecified() {
        let ip = if listen.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        };
        SocketAddr::new(ip, listen.port())
    } else {
        listen
    }
}

async fn ensure_listener_free(listen: SocketAddr, probe: SocketAddr) -> anyhow::Result<()> {
    let connected = matches!(
        tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::TcpStream::connect(probe),
        )
        .await,
        Ok(Ok(_))
    );
    if connected {
        anyhow::bail!(
            "{listen} is already accepting connections (is another ego-bridge already running?)"
        );
    }
    Ok(())
}

async fn wait_until_reachable(probe: SocketAddr, deadline: Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if matches!(
            tokio::time::timeout(
                Duration::from_millis(500),
                tokio::net::TcpStream::connect(probe),
            )
            .await,
            Ok(Ok(_))
        ) {
            return true;
        }
        if start.elapsed() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn local_base_url(listen: SocketAddr) -> String {
    let host = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    format!("http://{host}:{}", listen.port())
}

fn primary_lan_ipv4() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("10.255.255.255:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

fn should_open_browser(args: &ServeArgs, file_cfg: &FileConfig) -> bool {
    if let Some(value) = std::env::var_os("EGO_BRIDGE_NO_BROWSER")
        && !value.is_empty()
        && value.as_os_str() != std::ffi::OsStr::new("0")
    {
        return false;
    }
    args.open_browser.or(file_cfg.open_browser).unwrap_or(false)
}

fn open_browser(url: &str) -> std::io::Result<std::process::Child> {
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn print_startup_summary(
    config_path: &Path,
    home: &Path,
    listen: SocketAddr,
    scope: Scope,
    token: &str,
) {
    let base = local_base_url(listen);
    println!();
    println!("ego-bridge is running.");
    println!("  Config:  {}", config_path.display());
    println!("  Home:    {}", home.display());
    println!("  Listen:  {listen}");
    if listen.ip().is_unspecified() {
        if listen.is_ipv4() {
            println!("  WARNING: listening on all IPv4 interfaces, not only loopback.");
        } else {
            println!("  WARNING: listening on all IPv6 interfaces, not only loopback.");
        }
        println!("  A token is equivalent to command execution as this user. Restrict");
        println!("  access with a firewall, a private network or a tunnel.");
    }
    println!("  This PC:");
    println!("    Setup:   {base}/setup");
    println!("    MCP:     {base}/mcp");
    println!("    Docs:    {base}/docs");
    println!("    OpenAPI: {base}/openapi.json");
    if listen.is_ipv4()
        && listen.ip().is_unspecified()
        && let Some(ip) = primary_lan_ipv4()
    {
        let port = listen.port();
        println!();
        println!("  Candidate LAN address: {ip}");
        println!("    Setup:   http://{ip}:{port}/setup");
        println!("    MCP:     http://{ip}:{port}/mcp");
        println!("    Reachability depends on firewall and routing; verify before use.");
    }
    println!();
    println!("MCP token ({scope}): {token}");
    println!("  Saved in plaintext in {}", config_path.display());
    println!("  Anyone who can read this file can access this PC according to the token scope.");
    println!("  Use --rotate-token (or --new-token with start-ego-bridge.bat) to replace it.");
    println!("  Press Ctrl+C to stop.");
}

async fn run_serve(cli_config: Option<&Path>, args: ServeArgs) -> anyhow::Result<()> {
    init_tracing("info");
    reject_elevated()?;

    let (config_path, config_text, file_cfg) = load_config(cli_config)?;
    let home = resolve_home(&file_cfg, &config_path);
    std::fs::create_dir_all(&home)?;

    let store = TokenStore::new(config::tokens_path(&home));
    let scope = file_cfg.token_scope.unwrap_or(Scope::Execute);
    let configured_token = file_cfg.token_value().map(str::to_owned);
    let token = if args.rotate_token {
        tokens::generate_token()
    } else if let Some(token) = configured_token.clone() {
        token
    } else {
        tokens::generate_token()
    };
    store.set_token("config-agent", &token, scope)?;
    if configured_token.as_deref() != Some(token.as_str()) {
        yaml_config::write_token(&config_path, &config_text, &token)?;
    }

    let options = serve_options(&args, &file_cfg, home.clone())?;
    let probe = probe_addr(options.listen);
    ensure_listener_free(options.listen, probe).await?;

    let should_open = should_open_browser(&args, &file_cfg);
    let listen = options.listen;
    let config_path_for_task = config_path.clone();
    let home_for_task = home.clone();
    let token_for_task = token.clone();
    tokio::spawn(async move {
        let ready = wait_until_reachable(probe, Duration::from_secs(20)).await;
        print_startup_summary(
            &config_path_for_task,
            &home_for_task,
            listen,
            scope,
            &token_for_task,
        );
        if !ready {
            eprintln!("ego-bridge: warning: server did not answer on {probe} within 20s");
            return;
        }
        if should_open {
            let url = format!("{}/setup#token={}", local_base_url(listen), token_for_task);
            if let Err(err) = open_browser(&url) {
                eprintln!("ego-bridge: warning: could not open browser: {err}");
            }
        }
    });

    server::serve_with_shutdown(options, server::wait_for_signal()).await?;
    Ok(())
}

async fn run(cli: Cli) -> anyhow::Result<i32> {
    match cli.command {
        None => {
            run_serve(cli.config.as_deref(), cli.serve_args).await?;
        }
        Some(Commands::Serve(args)) => {
            run_serve(cli.config.as_deref(), args).await?;
        }
        Some(Commands::Token(command)) => {
            let (config_path, _text, file_cfg) = load_config(cli.config.as_deref())?;
            let home = resolve_home(&file_cfg, &config_path);
            let store = TokenStore::new(config::tokens_path(&home));
            match command {
                TokenCommand::Add { name, scope } => {
                    let token = store.add(&name, scope)?;
                    println!("{token}");
                    eprintln!(
                        "Token for {name:?} with {scope} scope created. It will not be shown again."
                    );
                }
                TokenCommand::List => {
                    for client in store.list()? {
                        println!(
                            "{}\t{}\tcreated {}",
                            client.name, client.scope, client.created_at
                        );
                    }
                }
                TokenCommand::Revoke { name } => {
                    if store.revoke(&name)? {
                        eprintln!("Revoked {name:?}.");
                    } else {
                        anyhow::bail!("no client named {name:?}");
                    }
                }
            }
        }
        Some(Commands::Connect { url, token }) => {
            let home = config::home_dir()?;
            let config = ClientConfig { url, token };
            let arguments = match serde_json::to_value(ServerArgs::default())? {
                serde_json::Value::Object(map) => map,
                _ => anyhow::bail!("unexpected argument encoding"),
            };
            let version = client::call(&config, TOOL_VERSION, arguments).await?;
            config.save(&home)?;
            // ego-browser prints its version on stderr.
            eprint!("{}{}", version.stdout, version.stderr);
            eprintln!(
                "Connected. Saved to {}.",
                config::client_config_path(&home).display()
            );
        }
        Some(Commands::Client { args }) => return run_client(&args).await,
        Some(Commands::Service(ServiceCommand::Install(args))) => {
            let (config_path, _text, file_cfg) = load_config(cli.config.as_deref())?;
            // launchd needs an absolute path; a relative home would resolve
            // against a different working directory.
            let home = std::path::absolute(resolve_home(&file_cfg, &config_path))?;
            let options = serve_options(&args, &file_cfg, home.clone())?;
            std::fs::create_dir_all(&home)?;
            let log = home.join("serve.log");
            let mut launch_args = service_args(&args, &options);
            launch_args.push("--config".to_owned());
            launch_args.push(
                std::path::absolute(&config_path)?
                    .to_string_lossy()
                    .into_owned(),
            );
            let path = service::install(&launch_args, &home, &log)?;
            eprintln!("Installed {} (logs: {}).", path.display(), log.display());
        }
        Some(Commands::Service(ServiceCommand::Uninstall)) => {
            let path = service::uninstall()?;
            eprintln!("Removed {}.", path.display());
        }
    }
    Ok(0)
}

fn invoked_as_ego_browser() -> bool {
    std::env::args_os()
        .next()
        .and_then(|arg0| {
            Path::new(&arg0).file_name().map(|name| {
                let name = name.to_string_lossy().to_ascii_lowercase();
                name == "ego-browser" || name == "ego-browser.exe"
            })
        })
        .unwrap_or(false)
}

fn main() -> ExitCode {
    if !invoked_as_ego_browser() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if wt_tab::maybe_rehost_into_wt(&args) {
            return ExitCode::SUCCESS;
        }
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("ego-bridge: start runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let outcome = if invoked_as_ego_browser() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        runtime.block_on(run_client(&args))
    } else {
        runtime.block_on(run(Cli::parse()))
    };
    match outcome {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(err) => {
            eprintln!("ego-bridge: {err:#}");
            ExitCode::from(u8::try_from(client::BRIDGE_ERROR_EXIT_CODE).unwrap_or(1))
        }
    }
}
