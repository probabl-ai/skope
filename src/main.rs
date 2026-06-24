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
use skope::kernel::{find_python, PythonPath};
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
  ~/.skope/config.json     Per-provider `model` + `base_url`, and an
                           optional `default_provider` for auto-spawned
                           daemons.
  ~/.skope/auth/           Per-provider credentials (mode 0600).
                           anthropic.json / openai.json accept
                           { \"api_key\": \"...\" }; run `skope login chatgpt`
                           to populate chatgpt.json via OAuth.

Env vars:
  ANTHROPIC_API_KEY      OPENAI_API_KEY
  ANTHROPIC_BASE_URL     OPENAI_BASE_URL     (also OPENAI_API_BASE)
  CHATGPT_BASE_URL       CHATGPT_AUTH_BASE_URL
  SKOPE_HOME             Override the ~/.skope directory.
  SKOPE_LOG              Tracing filter (e.g. `debug`).

Setting resolution order (each setting independently):
  CLI flag  >  env var  >  ~/.skope/config.json  >  built-in default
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
    #[command(subcommand)]
    which: LoginCommand,
}

#[derive(Debug, Subcommand)]
enum LoginCommand {
    /// OAuth against your ChatGPT/Codex subscription. Saves tokens to
    /// `~/.skope/auth/chatgpt.json` so `--provider chatgpt` can use
    /// them.
    Chatgpt,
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

    // --- forwarded to the auto-spawned daemon (no effect when
    //     attaching to an existing one) ---
    /// Reuse an existing session by id for the auto-spawned daemon.
    #[arg(long)]
    session: Option<String>,

    /// Python interpreter for the auto-spawned daemon.
    #[arg(long)]
    python: Option<PathBuf>,

    /// HTTP/WebSocket bind address for the auto-spawned daemon.
    #[arg(long)]
    http: Option<std::net::SocketAddr>,

    /// LLM model id for the auto-spawned daemon.
    #[arg(long)]
    model: Option<String>,

    /// LLM provider for the auto-spawned daemon.
    /// One of `anthropic`, `openai`, `chatgpt`.
    #[arg(long)]
    provider: Option<String>,

    /// Override the chosen provider's API base URL.
    #[arg(long)]
    base_url: Option<String>,

    /// Initial autonomy level (`L2` or `L3`) for the auto-spawned daemon.
    #[arg(long)]
    autonomy: Option<String>,

    /// Enable debug logging in the auto-spawned daemon.
    #[arg(long)]
    debug: bool,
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

    // --- forwarded to the auto-spawned daemon (no effect when
    //     attaching to an existing one). Autonomy is always L2. ---
    /// Reuse an existing session by id for the auto-spawned daemon.
    #[arg(long)]
    session: Option<String>,

    /// Python interpreter for the auto-spawned daemon.
    #[arg(long)]
    python: Option<PathBuf>,

    /// HTTP/WebSocket bind address for the auto-spawned daemon.
    #[arg(long)]
    http: Option<std::net::SocketAddr>,

    /// LLM model id for the auto-spawned daemon.
    #[arg(long)]
    model: Option<String>,

    /// LLM provider for the auto-spawned daemon.
    /// One of `anthropic`, `openai`, `chatgpt`.
    #[arg(long)]
    provider: Option<String>,

    /// Override the chosen provider's API base URL.
    #[arg(long)]
    base_url: Option<String>,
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

    /// Explicit path to a Python interpreter. Defaults to `python3` (or
    /// `python`) discovered on PATH.
    #[arg(long)]
    python: Option<PathBuf>,

    /// LLM model id. Defaults to the per-provider built-in
    /// (anthropic → claude-opus-4-8, openai → gpt-5.5, chatgpt → gpt-5.5)
    /// unless overridden by `~/.skope/config.json`.
    #[arg(long)]
    model: Option<String>,

    /// LLM provider. One of `anthropic`, `openai`, `chatgpt`. Defaults
    /// to `~/.skope/config.json`'s `default_provider`, or auto-detects
    /// in the order anthropic → openai → chatgpt based on which
    /// credentials are present. If none, the agent is disabled and only
    /// manual cell_run remains available.
    #[arg(long)]
    provider: Option<String>,

    /// Override the chosen provider's API base URL. Falls through to
    /// {ANTHROPIC,OPENAI,CHATGPT}_BASE_URL env var, then config file,
    /// then the built-in default.
    #[arg(long)]
    base_url: Option<String>,

    /// Initial autonomy level: `L2` (default, prompt on dangerous) or
    /// `L3` (yolo, auto inside the allow-list). Toggleable at runtime
    /// via the UI. Falls through to `autonomy` in
    /// `~/.skope/config.json`, then the built-in default `L2`.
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    match args.which {
        LoginCommand::Chatgpt => {
            let cfg = SkopeConfig::load().unwrap_or_default();
            let auth_base_url = config::resolve_chatgpt_auth_base_url(None, &cfg);
            runtime.block_on(chatgpt_auth::run_login_flow(&auth_base_url))
        }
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
        spawn: SpawnOptions {
            session: args.session,
            python: args.python,
            http: args.http,
            model: args.model,
            provider: args.provider,
            base_url: args.base_url,
            autonomy: args.autonomy,
            debug: args.debug,
            binary: None,
        },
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
        spawn: SpawnOptions {
            session: args.session,
            python: args.python,
            http: args.http,
            model: args.model,
            provider: args.provider,
            base_url: args.base_url,
            // Forced to L2 inside the bridge so gates fire.
            autonomy: Some("L2".into()),
            debug: false,
            binary: None,
        },
    }))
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
        Some(p) => p,
        None => std::env::current_dir().context("get current dir")?,
    };
    let paths = WorkspacePaths::new(workspace_root);
    info!(workspace = %paths.root().display(), "bootstrapping workspace");
    bootstrap(&paths)?;

    let session = skope::fs::session::resolve_session(&paths, args.session.as_deref())
        .context("resolve daemon session")?;
    info!(session = %session, "session ready");

    let sock = acquire(&paths, session.as_str()).context("acquire daemon lock")?;
    info!(sock = %sock.display(), "lock acquired");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    let python = match args.python {
        Some(p) => PythonPath(p),
        None => find_python().context("locate python interpreter")?,
    };
    info!(python = %python.as_path().display(), "python interpreter");

    let cfg = SkopeConfig::load().unwrap_or_else(|e| {
        warn!(error = %e, "ignoring malformed ~/.skope/config.json; using defaults");
        SkopeConfig::default()
    });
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
            if let Err(e) = tokio::signal::ctrl_c().await {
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
        ProviderKind::Anthropic => build_anthropic(&model, &base_url),
        ProviderKind::OpenAi => build_openai(&model, &base_url),
        ProviderKind::ChatGpt => build_chatgpt(&model, &base_url, cfg),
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

/// Auto-detect in priority order: Anthropic env → OpenAI env/file →
/// ChatGPT file. Returns the first provider with usable credentials, or
/// `None` if nothing is configured anywhere.
fn detect_available_provider() -> Option<ProviderKind> {
    if env_nonempty("ANTHROPIC_API_KEY") || config::auth_file(ProviderKind::Anthropic).exists() {
        return Some(ProviderKind::Anthropic);
    }
    if env_nonempty("OPENAI_API_KEY") || config::auth_file(ProviderKind::OpenAi).exists() {
        return Some(ProviderKind::OpenAi);
    }
    if config::auth_file(ProviderKind::ChatGpt).exists() {
        return Some(ProviderKind::ChatGpt);
    }
    None
}

fn env_nonempty(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
}

fn build_anthropic(model: &str, base_url: &str) -> Result<Arc<dyn Provider>> {
    let key = anthropic_api_key()?;
    Ok(Arc::new(
        AnthropicProvider::new(key, model.to_string(), base_url.to_string())
            .context("build Anthropic provider")?,
    ))
}

/// Resolve the Anthropic API key: `ANTHROPIC_API_KEY` env first, then an
/// `api_key` field in `~/.skope/auth/anthropic.json`. Mirrors
/// [`openai_api_key`] so an Anthropic-compatible endpoint (e.g. a custom
/// gateway) can be driven from the auth dir without a shell export.
fn anthropic_api_key() -> Result<String> {
    if let Ok(k) = std::env::var("ANTHROPIC_API_KEY") {
        if !k.is_empty() {
            return Ok(k);
        }
    }
    let path = config::auth_file(ProviderKind::Anthropic);
    if path.exists() {
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let v: serde_json::Value =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        if let Some(k) = v.get("api_key").and_then(|s| s.as_str()) {
            if !k.is_empty() {
                return Ok(k.to_string());
            }
        }
    }
    bail!(
        "ANTHROPIC_API_KEY is not set and {} has no `api_key`",
        path.display()
    );
}

fn build_openai(model: &str, base_url: &str) -> Result<Arc<dyn Provider>> {
    let key = openai_api_key()?;
    Ok(Arc::new(
        OpenAiProvider::new(key, model.to_string(), base_url.to_string())
            .context("build OpenAI provider")?,
    ))
}

fn openai_api_key() -> Result<String> {
    if let Ok(k) = std::env::var("OPENAI_API_KEY") {
        if !k.is_empty() {
            return Ok(k);
        }
    }
    let path = config::auth_file(ProviderKind::OpenAi);
    if path.exists() {
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let v: serde_json::Value =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        if let Some(k) = v.get("api_key").and_then(|s| s.as_str()) {
            if !k.is_empty() {
                return Ok(k.to_string());
            }
        }
    }
    bail!(
        "OPENAI_API_KEY is not set and {} has no `api_key`",
        path.display()
    );
}

fn build_chatgpt(model: &str, base_url: &str, cfg: &SkopeConfig) -> Result<Arc<dyn Provider>> {
    let auth = ChatGptAuth::load().context("load ChatGPT credentials")?;
    let auth_base_url = config::resolve_chatgpt_auth_base_url(None, cfg);
    Ok(Arc::new(
        ChatGptProvider::new(auth, model.to_string(), base_url.to_string(), auth_base_url)
            .context("build ChatGPT provider")?,
    ))
}
