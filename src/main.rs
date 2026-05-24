use anyhow::Result;
use clap::{Parser, Subcommand};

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
}

fn main() -> Result<()> {
    init_tracing();

    let cli = Cli::parse();
    match cli.command {
        Some(Command::Version) | None => {
            println!("skope {}", env!("CARGO_PKG_VERSION"));
        }
    }
    Ok(())
}

fn init_tracing() {
    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::try_from_env("SKOPE_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    fmt().with_env_filter(filter).with_target(false).init();
}
