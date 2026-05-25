use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use std::sync::Arc;

use skope::agent::{AnthropicProvider, Provider};
use skope::core;
use skope::fs::session::{SessionId, WorkspacePaths};
use skope::fs::state::{acquire, bootstrap, LockFile};
use skope::kernel::{find_python, PythonPath};
use skope::permissions::Autonomy;

/// skope — LLM-native sandboxed notebook with a plan-first agent.
#[derive(Debug, Parser)]
#[command(name = "skope", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print version and exit.
    Version,
    /// Run the per-workspace daemon (UDS WebSocket server).
    Daemon(DaemonArgs),
}

#[derive(Debug, clap::Args)]
struct DaemonArgs {
    /// Workspace root. Defaults to the current directory.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Reuse an existing session by id (must already exist under
    /// `.skope/notebooks/<id>/`). Defaults to a fresh session.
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

    /// LLM model id. Defaults to claude-opus-4-7. The Anthropic API key
    /// is read from ANTHROPIC_API_KEY; if absent, the agent is disabled
    /// and only manual cell_run remains available.
    #[arg(long, default_value = "claude-opus-4-7")]
    model: String,

    /// Initial autonomy level: `L2` (default, prompt on dangerous) or
    /// `L3` (yolo, auto inside the allow-list). Toggleable at runtime
    /// via the UI.
    #[arg(long, default_value = "L2")]
    autonomy: String,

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
    }
}

fn init_tracing(debug: bool) {
    let default = if debug { "debug" } else { "info" };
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

    let session = match args.session {
        Some(raw) => SessionId::parse(&raw)
            .context("invalid --session id (expected YYYY-MM-DD-HHMMSS-<slug>)")?,
        None => SessionId::new_now()?,
    };
    // Ensure the per-session directory exists.
    std::fs::create_dir_all(paths.session_dir(&session))
        .with_context(|| format!("create session dir for {session}"))?;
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

    let provider: Option<Arc<dyn Provider>> = match std::env::var("ANTHROPIC_API_KEY") {
        Ok(key) if !key.is_empty() => {
            info!(model = %args.model, "agent enabled");
            Some(Arc::new(AnthropicProvider::new(key, args.model.clone())))
        }
        _ => {
            info!("agent disabled (ANTHROPIC_API_KEY not set)");
            None
        }
    };

    let autonomy = Autonomy::parse(&args.autonomy)
        .with_context(|| format!("invalid --autonomy `{}` (expected L2 or L3)", args.autonomy))?;

    let server_paths = paths.clone();
    let tcp_bind = args.http;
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
            autonomy,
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
