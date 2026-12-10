use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use ego_bridge::config::{self, ClientConfig};
use ego_bridge::protocol::{ServerArgs, TOOL_VERSION};
use ego_bridge::server::{self, ServeOptions};
use ego_bridge::tokens::{Scope, TokenStore};
use ego_bridge::{client, service};

const MIB: usize = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(
    name = "ego-bridge",
    version,
    about = "Share this machine's ego lite browser with agents over MCP and a versioned REST API.",
    long_about = "Share this machine's ego lite browser with agents on other machines over MCP and a versioned REST API.\n\n\
        On the host: `ego-bridge token add <name> [--scope readonly|execute|admin]`, then `ego-bridge serve` (or `service install`).\n\
        On a client: `ego-bridge connect --url <url>/mcp --token <token>`, then link this binary as\n\
        `ego-browser` and use it exactly like the real one. HTTP clients can use `/v1` and `/docs`."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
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

#[derive(Debug, Clone, clap::Args)]
struct ServeArgs {
    /// Address to listen on. Defaults to settings.json, or 0.0.0.0:8787.
    /// 0.0.0.0 binds every IPv4 interface: a token is equivalent to command
    /// execution on this host, so only expose it on networks you trust and
    /// restrict access with a firewall, private network, or tunnel. Pass
    /// 127.0.0.1:8787 to keep it on loopback.
    #[arg(long, env = "EGO_BRIDGE_LISTEN")]
    listen: Option<SocketAddr>,
    /// The host's ego-browser. Default: PATH, then the ego lite per-user CLI.
    #[arg(long, env = "EGO_BROWSER_BIN")]
    ego_browser: Option<PathBuf>,
    /// Extra Host header to accept, such as `mac.example.ts.net`. Repeatable.
    #[arg(
        long = "allowed-host",
        env = "EGO_BRIDGE_ALLOWED_HOSTS",
        value_delimiter = ','
    )]
    allowed_hosts: Vec<String>,
    /// Accept `?token=...` as a fallback when no Authorization header is present.
    /// Opt-in because query strings are commonly written to logs and history.
    #[arg(long, env = "EGO_BRIDGE_ALLOW_QUERY_TOKEN", default_value_t = false)]
    allow_query_token: bool,
    /// Exact CORS origin to allow, such as `https://app.example.com`.
    /// Repeatable. CORS is disabled when empty.
    #[arg(
        long = "cors-origin",
        env = "EGO_BRIDGE_CORS_ORIGINS",
        value_delimiter = ','
    )]
    cors_origins: Vec<String>,
    /// Scripts that may run at the same time.
    #[arg(long, default_value_t = 4)]
    max_concurrent_runs: usize,
    /// Runs that may wait for a slot (plus the running ones).
    #[arg(long, default_value_t = 64)]
    max_queued_runs: usize,
    /// Time limit for a run that does not ask for one.
    #[arg(long, default_value = "10m", value_parser = humantime::parse_duration)]
    default_timeout: Duration,
    /// Upper bound for any run's time limit.
    #[arg(long, default_value = "60m", value_parser = humantime::parse_duration)]
    max_timeout: Duration,
    /// Largest accepted request in MiB (scripts plus JSON metadata).
    #[arg(long, default_value_t = 160)]
    max_request_mib: usize,
    /// Largest total of output files returned per run, in MiB.
    #[arg(long, default_value_t = 64)]
    max_output_mib: usize,
    /// Largest single artifact, uploaded or produced, in MiB.
    #[arg(long, default_value_t = 64)]
    max_artifact_mib: usize,
    /// Total artifact-store capacity in MiB.
    #[arg(long, default_value_t = 1024)]
    max_artifact_store_mib: usize,
    /// How long unpinned artifacts are retained.
    #[arg(long, default_value = "7d", value_parser = humantime::parse_duration)]
    artifact_ttl: Duration,
    /// Largest stdout or stderr kept per run, in MiB.
    #[arg(long, default_value_t = 16)]
    max_stream_mib: usize,
    /// Per-run SSE replay buffer in KiB.
    #[arg(long, default_value_t = 4096)]
    event_buffer_kib: usize,
    /// Write script bodies to the audit log. Off by default; only a SHA-256
    /// digest and the script size are recorded otherwise.
    #[arg(long, default_value_t = false)]
    audit_script_body: bool,
    /// Size at which the audit log rotates (three rotated files are kept).
    #[arg(long, default_value_t = 16)]
    max_audit_mib: usize,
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

fn serve_options(args: &ServeArgs, home: PathBuf) -> anyhow::Result<ServeOptions> {
    let ego_browser = match &args.ego_browser {
        Some(path) => path.clone(),
        None => find_ego_browser()?,
    };
    let settings = config::load_settings(&home)?;
    let options = ServeOptions {
        listen: args.listen.unwrap_or(settings.listen),
        home,
        ego_browser,
        allowed_hosts: args.allowed_hosts.clone(),
        allow_query_token: args.allow_query_token,
        cors_origins: args
            .cors_origins
            .iter()
            .map(|origin| origin.trim().to_owned())
            .filter(|origin| !origin.is_empty())
            .collect(),
        max_concurrent_runs: args.max_concurrent_runs.max(1),
        max_queued_runs: args.max_queued_runs.max(1),
        default_timeout: args.default_timeout,
        max_timeout: args.max_timeout,
        max_request_bytes: args.max_request_mib.saturating_mul(MIB),
        max_script_bytes: ego_bridge::options::MAX_SCRIPT_BYTES,
        max_output_file_bytes: mib(args.max_output_mib),
        max_stream_bytes: args.max_stream_mib.saturating_mul(MIB),
        max_artifact_bytes: mib(args.max_artifact_mib),
        max_artifact_store_bytes: mib(args.max_artifact_store_mib).max(mib(args.max_artifact_mib)),
        artifact_ttl: args.artifact_ttl,
        event_buffer_bytes: args.event_buffer_kib.saturating_mul(1024).max(1024),
        audit_script_body: args.audit_script_body,
        max_audit_bytes: mib(args.max_audit_mib),
    };
    options.validate().map_err(|err| anyhow::anyhow!(err))?;
    Ok(options)
}

/// Serve flags for the LaunchAgent, with ego-browser resolved now because
/// launchd starts with a minimal PATH.
fn service_args(args: &ServeArgs, ego_browser: &Path, listen: SocketAddr) -> Vec<String> {
    let mut out = vec![
        "--listen".to_owned(),
        listen.to_string(),
        "--ego-browser".to_owned(),
        ego_browser.to_string_lossy().into_owned(),
        "--max-concurrent-runs".to_owned(),
        args.max_concurrent_runs.to_string(),
        "--max-queued-runs".to_owned(),
        args.max_queued_runs.to_string(),
        "--default-timeout".to_owned(),
        humantime::format_duration(args.default_timeout).to_string(),
        "--max-timeout".to_owned(),
        humantime::format_duration(args.max_timeout).to_string(),
        "--max-request-mib".to_owned(),
        args.max_request_mib.to_string(),
        "--max-output-mib".to_owned(),
        args.max_output_mib.to_string(),
        "--max-artifact-mib".to_owned(),
        args.max_artifact_mib.to_string(),
        "--max-artifact-store-mib".to_owned(),
        args.max_artifact_store_mib.to_string(),
        "--artifact-ttl".to_owned(),
        humantime::format_duration(args.artifact_ttl).to_string(),
        "--max-stream-mib".to_owned(),
        args.max_stream_mib.to_string(),
        "--event-buffer-kib".to_owned(),
        args.event_buffer_kib.to_string(),
        "--max-audit-mib".to_owned(),
        args.max_audit_mib.to_string(),
    ];
    for host in &args.allowed_hosts {
        out.push("--allowed-host".to_owned());
        out.push(host.clone());
    }
    for origin in &args.cors_origins {
        out.push("--cors-origin".to_owned());
        out.push(origin.clone());
    }
    if args.allow_query_token {
        out.push("--allow-query-token".to_owned());
    }
    if args.audit_script_body {
        out.push("--audit-script-body".to_owned());
    }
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

async fn run(cli: Cli) -> anyhow::Result<i32> {
    let home = config::home_dir()?;
    match cli.command {
        Commands::Serve(args) => {
            init_tracing("info");
            server::serve(serve_options(&args, home)?).await?;
        }
        Commands::Token(command) => {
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
        Commands::Connect { url, token } => {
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
        Commands::Client { args } => return run_client(&args).await,
        Commands::Service(ServiceCommand::Install(args)) => {
            // launchd needs an absolute path; a relative EGO_BRIDGE_HOME would
            // resolve against a different working directory.
            let home = std::path::absolute(&home)?;
            let options = serve_options(&args, home.clone())?;
            std::fs::create_dir_all(&home)?;
            let log = home.join("serve.log");
            let path = service::install(
                &service_args(&args, &options.ego_browser, options.listen),
                &home,
                &log,
            )?;
            eprintln!("Installed {} (logs: {}).", path.display(), log.display());
        }
        Commands::Service(ServiceCommand::Uninstall) => {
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
