use std::io::Read as _;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use std::sync::Arc;

use skope::agent::provider::chatgpt_auth::{self, ChatGptAuth};
use skope::agent::{AnthropicProvider, ChatGptProvider, OpenAiProvider, Provider};
use skope::config::{self, ProviderKind, SkopeConfig};
use skope::core::{self, ProviderStatus};
use skope::fs::daemon::{acquire, bootstrap, LockFile};
use skope::fs::session::WorkspacePaths;
use skope::kernel::PythonPath;
use skope::mcp::{self, McpArgs};
use skope::permissions::Autonomy;
use skope::tui::{self, SpawnOptions, TuiArgs};

/// skope — LLM-native sandboxed Python session with a plan-first agent.
#[derive(Debug, Parser)]
#[command(name = "skope", version, about, after_help = HELP_FOOTER)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

const HELP_FOOTER: &str = "\
Configuration:
  macOS/Linux: ${XDG_CONFIG_HOME:-~/.config}/skope/config.json
  Windows:     %APPDATA%\\skope\\config.json
  Run `skope login` to connect Probabl, Anthropic, OpenAI Subscription,
  OpenAI, or a custom compatible endpoint.

Env vars:
  PROBABL_API_KEY        ANTHROPIC_API_KEY      OPENAI_API_KEY
  PROBABL_BASE_URL       ANTHROPIC_BASE_URL     OPENAI_BASE_URL
  CHATGPT_BASE_URL       CHATGPT_AUTH_BASE_URL
  SKOPE_HOME             Override the platform config directory.
  SKOPE_LOG              Tracing filter (e.g. `debug`).
";

#[derive(Debug, Subcommand)]
enum Command {
    /// Print version and exit.
    Version,
    /// Run the per-workspace daemon (UDS WebSocket server).
    Daemon(DaemonArgs),
    /// Open a terminal client against a running daemon (see
    /// `design/24-tui.md`).
    Tui(TuiCliArgs),
    /// Serve skope as an MCP server over stdio so a host LLM (Claude
    /// Code) can drive it as a subagent (see `design/26-mcp-bridge.md`).
    Mcp(McpCliArgs),
    /// Authenticate against a remote LLM provider.
    Login(LoginArgs),
}

#[derive(Debug, clap::Args)]
struct LoginArgs {
    /// Provider to connect. Omit in an interactive terminal to open the wizard.
    provider: Option<String>,

    /// Read an API key from stdin.
    #[arg(long, conflicts_with = "api_key_env")]
    api_key_stdin: bool,

    /// Read an API key from this environment variable.
    #[arg(long, value_name = "NAME")]
    api_key_env: Option<String>,

    /// Custom provider wire protocol (`openai` or `anthropic`).
    #[arg(long)]
    protocol: Option<String>,

    /// Custom provider API base URL.
    #[arg(long)]
    base_url: Option<String>,

    /// Custom provider model id.
    #[arg(long)]
    model: Option<String>,
}

#[derive(Debug, clap::Args)]
struct TuiCliArgs {
    /// Workspace root. Defaults to the current directory.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Force TCP connection to this address; skips lock-file discovery
    /// and auto-spawn.
    #[arg(long)]
    addr: Option<std::net::SocketAddr>,

    /// Disable ANSI styling (useful when piping output).
    #[arg(long)]
    no_color: bool,

    /// Refuse to auto-spawn a daemon when none is running.
    #[arg(long)]
    no_spawn: bool,

    #[command(flatten)]
    spawn: SpawnCliArgs,

    /// Initial autonomy level (`L2` or `L3`) for the auto-spawned daemon.
    #[arg(long)]
    autonomy: Option<String>,

    /// Enable debug logging in the auto-spawned daemon.
    #[arg(long)]
    debug: bool,
}

/// Settings shared by clients that may auto-spawn a daemon.
#[derive(Debug, clap::Args)]
struct SpawnCliArgs {
    /// Reuse an existing session by id for the auto-spawned daemon.
    #[arg(long)]
    session: Option<String>,

    /// Python interpreter for the auto-spawned daemon.
    #[arg(long)]
    python: Option<PathBuf>,

    /// Exact HTTP/WebSocket bind address for the auto-spawned daemon.
    /// Defaults to 127.0.0.1:0 (an OS-selected port).
    #[arg(long)]
    http: Option<std::net::SocketAddr>,

    /// LLM model id for the auto-spawned daemon.
    #[arg(long)]
    model: Option<String>,

    /// LLM provider for the auto-spawned daemon.
    /// One of `probabl`, `anthropic`, `openai-subscription`, `openai`, `custom`.
    #[arg(long)]
    provider: Option<String>,

    /// Override the chosen provider's API base URL.
    #[arg(long)]
    base_url: Option<String>,
}

#[derive(Debug, clap::Args)]
struct McpCliArgs {
    /// Workspace root. Defaults to the current directory.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Force TCP connection to this address; skips lock-file discovery
    /// and auto-spawn.
    #[arg(long)]
    addr: Option<std::net::SocketAddr>,

    /// Refuse to auto-spawn a daemon when none is running.
    #[arg(long)]
    no_spawn: bool,

    #[command(flatten)]
    spawn: SpawnCliArgs,
}

#[derive(Debug, clap::Args)]
struct DaemonArgs {
    /// Workspace root. Defaults to the current directory.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Reuse an existing session by id (must already exist under
    /// `.skope/sessions/<id>/`). Defaults to a fresh session.
    #[arg(long)]
    session: Option<String>,

    /// Bind address for the local HTTP/WebSocket server. Defaults to
    /// `127.0.0.1:8765`. Use `127.0.0.1:0` for an OS-picked port.
    #[arg(long, default_value = "127.0.0.1:8765")]
    http: std::net::SocketAddr,

    /// Explicit path to a Python interpreter. By default the workspace uses
    /// pixi when configured, otherwise uv.
    #[arg(long)]
    python: Option<PathBuf>,

    /// LLM model id. Defaults to the per-provider built-in
    /// unless overridden by the platform config file.
    #[arg(long)]
    model: Option<String>,

    /// LLM provider. Defaults to the configured default, or auto-detects
    /// when exactly one credential is available.
    #[arg(long)]
    provider: Option<String>,

    /// Override the chosen provider's API base URL. Falls through to
    /// the provider BASE_URL env var, then config file,
    /// then the built-in default.
    #[arg(long)]
    base_url: Option<String>,

    /// Initial autonomy level: `L2` (default, prompt on dangerous) or
    /// `L3` (yolo, auto inside the allow-list). Toggleable at runtime
    /// via the UI. Falls through to `autonomy` in
    /// the platform config file, then the built-in default `L2`.
    #[arg(long)]
    autonomy: Option<String>,

    /// Enable verbose (debug) logging. Equivalent to `SKOPE_LOG=debug`.
    #[arg(long)]
    debug: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Version) | None => {
            init_tracing(false);
            println!("skope {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(Command::Daemon(args)) => {
            init_tracing(args.debug);
            run_daemon(args)
        }
        Some(Command::Tui(args)) => {
            // The TUI runs in alt-screen mode and owns the terminal —
            // any stray tracing output corrupts the display. Don't
            // install a global subscriber unless `SKOPE_LOG` is set
            // (advanced debugging only; the user is on their own
            // re-routing output then).
            if std::env::var_os("SKOPE_LOG").is_some() {
                init_tracing_at("warn");
            }
            run_tui(args)
        }
        Some(Command::Mcp(args)) => {
            // stdout is the JSON-RPC channel — logs MUST go to stderr, and
            // only when explicitly requested (a stray subscriber writing to
            // stdout would corrupt the protocol stream).
            if std::env::var_os("SKOPE_LOG").is_some() {
                init_tracing_stderr("info");
            }
            run_mcp(args)
        }
        Some(Command::Login(args)) => {
            init_tracing(false);
            run_login(args)
        }
    }
}

fn run_login(args: LoginArgs) -> Result<()> {
    let mode = skope::invocation::detect();
    match run_login_inner(args, mode) {
        Ok(()) => Ok(()),
        Err(error) if mode == skope::invocation::Mode::Machine => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "error": {"code": "login_failed", "message": error.to_string()}
                })
            );
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn run_login_inner(args: LoginArgs, mode: skope::invocation::Mode) -> Result<()> {
    let provider = match args.provider.as_deref() {
        Some(provider) => provider.to_string(),
        None if mode == skope::invocation::Mode::Interactive => prompt_provider()?,
        None => bail!("provider is required in a non-interactive shell"),
    };
    let kind = ProviderKind::parse(&provider).map_err(|error| anyhow!(error))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    if kind == ProviderKind::ChatGpt {
        if mode == skope::invocation::Mode::Machine {
            bail!("OpenAI Subscription login requires an interactive browser flow");
        }
        let cfg = SkopeConfig::load()?;
        let auth_base_url = config::resolve_chatgpt_auth_base_url(None, &cfg);
        runtime.block_on(chatgpt_auth::run_login_flow(&auth_base_url))?;
        config::save_login_config(kind, None)?;
        eprintln!("OpenAI Subscription connected and set as default.");
        return Ok(());
    }

    let custom = if kind == ProviderKind::Custom {
        let protocol = required_login_value(args.protocol.clone(), "protocol", mode)?;
        if !matches!(protocol.as_str(), "openai" | "anthropic") {
            bail!("custom protocol must be `openai` or `anthropic`");
        }
        let base_url = required_login_value(args.base_url.clone(), "base URL", mode)?;
        let model = required_login_value(args.model.clone(), "model", mode)?;
        Some((protocol, base_url, model))
    } else {
        None
    };

    let api_key = read_login_api_key(&args, kind, mode)?;
    skope::auth::save_api_key(kind, &api_key)?;
    config::save_login_config(
        kind,
        custom.as_ref().map(|(protocol, base_url, model)| {
            (protocol.as_str(), base_url.as_str(), model.as_str())
        }),
    )?;

    if mode == skope::invocation::Mode::Machine {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "provider": login_provider_id(kind),
                "configured": true,
                "default": true,
            })
        );
    } else {
        eprintln!("{} connected and set as default.", provider_label(kind));
    }
    Ok(())
}

fn prompt_provider() -> Result<String> {
    eprintln!("Choose provider:\n");
    eprintln!("  1. Probabl");
    eprintln!("  2. Anthropic");
    eprintln!("  3. OpenAI Subscription");
    eprintln!("  4. OpenAI");
    eprintln!("  5. Custom\n");
    eprint!("Select provider: ");
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .context("read provider selection")?;
    match input.trim() {
        "1" => Ok("probabl".into()),
        "2" => Ok("anthropic".into()),
        "3" => Ok("openai-subscription".into()),
        "4" => Ok("openai".into()),
        "5" => Ok("custom".into()),
        _ => bail!("invalid provider selection"),
    }
}

fn required_login_value(
    value: Option<String>,
    label: &str,
    mode: skope::invocation::Mode,
) -> Result<String> {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        return Ok(value);
    }
    if mode == skope::invocation::Mode::Machine {
        bail!("custom provider requires {label}");
    }
    eprint!("{label}: ");
    let mut value = String::new();
    std::io::stdin()
        .read_line(&mut value)
        .with_context(|| format!("read {label}"))?;
    let value = value.trim().to_string();
    if value.is_empty() {
        bail!("{label} is required");
    }
    Ok(value)
}

fn read_login_api_key(
    args: &LoginArgs,
    kind: ProviderKind,
    mode: skope::invocation::Mode,
) -> Result<String> {
    if args.api_key_stdin {
        let mut value = String::new();
        std::io::stdin()
            .read_to_string(&mut value)
            .context("read API key from stdin")?;
        return Ok(value);
    }
    if let Some(name) = &args.api_key_env {
        return std::env::var(name)
            .with_context(|| format!("environment variable `{name}` is not set"));
    }
    if let Some(name) = kind.api_key_env() {
        if let Ok(value) = std::env::var(name) {
            if !value.is_empty() {
                return Ok(value);
            }
        }
    }
    if mode == skope::invocation::Mode::Machine {
        bail!(
            "API key must be supplied through the provider environment variable, --api-key-env, or --api-key-stdin"
        );
    }
    rpassword::prompt_password("API key: ").context("read API key")
}

fn login_provider_id(kind: ProviderKind) -> &'static str {
    if kind == ProviderKind::ChatGpt {
        "openai-subscription"
    } else {
        kind.id()
    }
}

fn provider_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Probabl => "Probabl",
        ProviderKind::Anthropic => "Anthropic",
        ProviderKind::ChatGpt => "OpenAI Subscription",
        ProviderKind::OpenAi => "OpenAI",
        ProviderKind::Custom => "Custom",
    }
}

fn run_tui(args: TuiCliArgs) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    runtime.block_on(tui::run(TuiArgs {
        workspace: args.workspace,
        addr: args.addr,
        no_color: args.no_color,
        no_spawn: args.no_spawn,
        spawn: args.spawn.into_options(args.autonomy, args.debug),
    }))
}

fn run_mcp(args: McpCliArgs) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    runtime.block_on(mcp::run(McpArgs {
        workspace: args.workspace,
        addr: args.addr,
        no_spawn: args.no_spawn,
        spawn: args.spawn.into_options(None, false),
    }))
}

impl SpawnCliArgs {
    fn into_options(self, autonomy: Option<String>, debug: bool) -> SpawnOptions {
        SpawnOptions {
            session: self.session,
            python: self.python,
            http: self.http,
            model: self.model,
            provider: self.provider,
            base_url: self.base_url,
            autonomy,
            debug,
            config_home: None,
            binary: None,
        }
    }
}

fn init_tracing(debug: bool) {
    init_tracing_at(if debug { "debug" } else { "info" });
}

/// Like [`init_tracing_at`] but routes to stderr — for `skope mcp`, where
/// stdout is reserved for the JSON-RPC protocol stream.
fn init_tracing_stderr(default: &str) {
    let filter = EnvFilter::try_from_env("SKOPE_LOG").unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

fn init_tracing_at(default: &str) {
    let filter = EnvFilter::try_from_env("SKOPE_LOG").unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

fn run_daemon(args: DaemonArgs) -> Result<()> {
    let workspace_root = match args.workspace {
        Some(p) => std::path::absolute(p).context("resolve workspace path")?,
        None => std::env::current_dir().context("get current dir")?,
    };
    let paths = WorkspacePaths::new(workspace_root);
    info!(workspace = %paths.root().display(), "bootstrapping workspace");
    let cfg = SkopeConfig::load().context("load skope config")?;
    bootstrap(&paths)?;

    let session = skope::fs::session::resolve_session(&paths, args.session.as_deref())
        .context("resolve daemon session")?;
    info!(session = %session, "session ready");

    let daemon_lock = acquire(&paths, session.as_str()).context("acquire daemon lock")?;
    let sock = daemon_lock.sock().to_path_buf();
    info!(sock = %sock.display(), "lock acquired");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    let python = match args.python {
        Some(p) => PythonPath(p),
        None => skope::environment::resolve(paths.root()).context("prepare Python environment")?,
    };
    info!(python = %python.as_path().display(), "python interpreter");
    let (provider, provider_status) = pick_provider(
        args.provider.as_deref(),
        args.model.as_deref(),
        args.base_url.as_deref(),
        &cfg,
    )?;

    let autonomy_raw = config::resolve_autonomy(args.autonomy.as_deref(), &cfg);
    let autonomy = Autonomy::parse(&autonomy_raw)
        .with_context(|| format!("invalid autonomy `{autonomy_raw}` (expected L2 or L3)"))?;
    let cfg = Arc::new(cfg);

    let server_paths = paths.clone();
    let tcp_bind = args.http;
    // Refuse to bind anything other than localhost. The embedded web UI
    // and the WS upgrade path have no origin checks; exposing the
    // control plane on a routable interface would let any host on the
    // network drive cell execution and the agent. If the user really
    // wants a remote daemon, they have to come back with explicit
    // intent — for now we just fail loud at startup.
    if !tcp_bind.ip().is_loopback() {
        anyhow::bail!("--http must bind to a loopback address (127.0.0.1 or ::1); got {tcp_bind}",);
    }
    let result = runtime.block_on(async move {
        let shutdown = async {
            if let Err(e) = shutdown_signal().await {
                error!(error = %e, "failed to install ctrl_c handler");
            }
        };
        core::run(
            server_paths,
            session,
            sock,
            tcp_bind,
            python,
            provider,
            provider_status,
            autonomy,
            cfg,
            shutdown,
        )
        .await
    });

    // Always try to remove the lock — even if the server errored — so the
    // next invocation isn't blocked by our stale entry.
    if let Err(e) = LockFile::remove(&paths) {
        error!(error = %e, "remove lock failed");
    }
    info!("daemon stopped");
    result
}

#[cfg(unix)]
async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

#[cfg(windows)]
async fn shutdown_signal() -> std::io::Result<()> {
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = ctrl_break.recv() => Ok(()),
    }
}

/// Choose and construct a `Provider` per the resolution cascade:
/// `--provider` flag → `config.default_provider` → auto-detect by
/// available credentials. If the user explicitly named a provider (via
/// flag or config) but its credentials are missing, surface the error.
/// If nothing is configured and nothing is auto-detectable, return
/// `(None, configured=false)` — the daemon will run with the agent
/// disabled, same as before.
fn pick_provider(
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_base_url: Option<&str>,
    cfg: &SkopeConfig,
) -> Result<(Option<Arc<dyn Provider>>, ProviderStatus)> {
    let (kind, explicit) = match cli_provider {
        Some(s) => (Some(ProviderKind::parse(s).map_err(|e| anyhow!(e))?), true),
        None => match cfg.default_provider.as_deref() {
            Some(s) => (Some(ProviderKind::parse(s).map_err(|e| anyhow!(e))?), true),
            None => (detect_available_provider(), false),
        },
    };
    let Some(kind) = kind else {
        info!("agent disabled (no provider credentials)");
        return Ok((
            None,
            ProviderStatus {
                configured: false,
                model: String::new(),
            },
        ));
    };

    let model = config::resolve_model(kind, cli_model, cfg);
    let base_url = config::resolve_base_url(kind, cli_base_url, cfg);

    let built = match kind {
        ProviderKind::Probabl => build_openai_compatible(kind, &model, &base_url),
        ProviderKind::Anthropic => build_anthropic(&model, &base_url),
        ProviderKind::OpenAi => build_openai_compatible(kind, &model, &base_url),
        ProviderKind::ChatGpt => build_chatgpt(&model, &base_url, cfg),
        ProviderKind::Custom => build_custom(&model, &base_url, cfg),
    };

    match built {
        Ok(p) => {
            info!(provider = kind.id(), model = %model, "agent provider configured");
            Ok((
                Some(p),
                ProviderStatus {
                    configured: true,
                    model,
                },
            ))
        }
        Err(e) if explicit => Err(e.context(format!(
            "configure provider `{}` (explicitly requested)",
            kind.id()
        ))),
        Err(e) => {
            warn!(provider = kind.id(), error = %e, "auto-selected provider unavailable; agent disabled");
            Ok((
                None,
                ProviderStatus {
                    configured: false,
                    model: String::new(),
                },
            ))
        }
    }
}

/// Auto-select only when exactly one credential is available.
fn detect_available_provider() -> Option<ProviderKind> {
    let mut available = [
        ProviderKind::Probabl,
        ProviderKind::Anthropic,
        ProviderKind::OpenAi,
        ProviderKind::ChatGpt,
        ProviderKind::Custom,
    ]
    .into_iter()
    .filter(|kind| match kind {
        ProviderKind::ChatGpt => config::auth_file(*kind).is_file(),
        _ => skope::auth::available(*kind),
    });
    let first = available.next()?;
    available.next().is_none().then_some(first)
}

fn build_anthropic(model: &str, base_url: &str) -> Result<Arc<dyn Provider>> {
    let key = skope::auth::api_key(ProviderKind::Anthropic)?;
    Ok(Arc::new(
        AnthropicProvider::new(key, model.to_string(), base_url.to_string())
            .context("build Anthropic provider")?,
    ))
}

fn build_openai_compatible(
    kind: ProviderKind,
    model: &str,
    base_url: &str,
) -> Result<Arc<dyn Provider>> {
    let key = skope::auth::api_key(kind)?;
    Ok(Arc::new(
        OpenAiProvider::new(key, model.to_string(), base_url.to_string())
            .with_context(|| format!("build {} provider", kind.id()))?,
    ))
}

fn build_custom(model: &str, base_url: &str, cfg: &SkopeConfig) -> Result<Arc<dyn Provider>> {
    if model.is_empty() || base_url.is_empty() {
        bail!("custom provider requires `model` and `base_url`; run `skope login custom`");
    }
    let protocol = cfg
        .provider(ProviderKind::Custom)
        .and_then(|provider| provider.protocol.as_deref())
        .context("custom provider requires `protocol`; run `skope login custom`")?;
    let key = skope::auth::api_key(ProviderKind::Custom)?;
    match protocol {
        "openai" => Ok(Arc::new(
            OpenAiProvider::new(key, model.to_string(), base_url.to_string())
                .context("build custom OpenAI provider")?,
        )),
        "anthropic" => Ok(Arc::new(
            AnthropicProvider::new(key, model.to_string(), base_url.to_string())
                .context("build custom Anthropic provider")?,
        )),
        other => bail!("unknown custom provider protocol `{other}`"),
    }
}

fn build_chatgpt(model: &str, base_url: &str, cfg: &SkopeConfig) -> Result<Arc<dyn Provider>> {
    let auth = ChatGptAuth::load().context("load ChatGPT credentials")?;
    let auth_base_url = config::resolve_chatgpt_auth_base_url(None, cfg);
    Ok(Arc::new(
        ChatGptProvider::new(auth, model.to_string(), base_url.to_string(), auth_base_url)
            .context("build ChatGPT provider")?,
    ))
}
