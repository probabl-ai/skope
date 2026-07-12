//! MCP bridge: expose skope to Claude Code (and any MCP client) as a
//! planning-aware tool surface. The host LLM drives skope step by step —
//! trigger a task, read the proposed plan, decide each gate, collect the
//! results — while the daemon stays up in the background and keeps the
//! Python kernel alive across every decision.
//!
//! This is `design/12-sub-agent-mode.md` made concrete for one host, and
//! is fully specified in `design/26-mcp-bridge.md`. No new daemon
//! codepath: the bridge is a client speaking skope's existing `Op`/`Event`
//! protocol on one side and MCP (JSON-RPC over stdio) on the other.

mod bridge;
mod envelope;
mod proto;
mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, info, warn};

use crate::tui::{connect, SpawnOptions};
use bridge::Bridge;

/// Arguments for `skope mcp`.
#[derive(Debug, Clone, Default)]
pub struct McpArgs {
    /// Workspace root. Defaults to the current directory.
    pub workspace: Option<PathBuf>,
    /// Force-connect to this TCP address; skips lock-file discovery and
    /// auto-spawn.
    pub addr: Option<SocketAddr>,
    /// Refuse to auto-spawn a daemon when none is running.
    pub no_spawn: bool,
    /// Flags forwarded to the daemon when we auto-spawn it. Autonomy is
    /// always forced to L2 (so gates fire — the whole point of the
    /// bridge) regardless of what's passed here.
    pub spawn: SpawnOptions,
}

/// Entry point: resolve (or spawn) the daemon at L2, connect, prime
/// state, then serve MCP over stdio until stdin closes.
pub async fn run(args: McpArgs) -> Result<()> {
    let workspace = match args.workspace.clone() {
        Some(p) => std::path::absolute(p).context("resolve workspace path")?,
        None => std::env::current_dir().context("get current dir")?,
    };

    let mut spawn = args.spawn.clone();
    spawn.autonomy = Some("L2".into());
    let (target, owned) =
        crate::tui::resolve_or_spawn(&workspace, args.addr, args.no_spawn, &spawn)?;
    if let Some(child) = owned {
        info!(pid = child.pid(), "spawned background daemon at L2");
        child.detach();
    }
    let conn = connect(target.clone())
        .await
        .context("connect to skope daemon (auto-spawn may have failed; check daemon.log)")?;

    let mut bridge = Bridge::new(conn, target, workspace);
    bridge.prime().await.context("prime bridge state")?;
    info!("skope mcp bridge ready");

    serve_stdio(&mut bridge).await
}

/// The newline-delimited JSON-RPC loop. One request per line in, one
/// response per line out (notifications get no reply). Logs go to stderr
/// (see `main.rs`) so stdout stays a clean protocol channel.
async fn serve_stdio(bridge: &mut Bridge) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();

    while let Some(line) = lines.next_line().await.context("read stdin")? {
        if line.trim().is_empty() {
            continue;
        }
        let req: proto::Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "malformed JSON-RPC line");
                write_line(
                    &mut out,
                    &proto::error(
                        serde_json::Value::Null,
                        proto::code::PARSE_ERROR,
                        e.to_string(),
                    ),
                )
                .await?;
                continue;
            }
        };

        let is_notification = req.is_notification();
        let id = req.id.clone().unwrap_or(serde_json::Value::Null);

        let response = handle(bridge, req).await;

        // Notifications never get a reply; everything else does.
        if !is_notification {
            if let Some(resp) = response {
                write_line(&mut out, &resp).await?;
            } else {
                write_line(
                    &mut out,
                    &proto::error(id, proto::code::METHOD_NOT_FOUND, "method not found"),
                )
                .await?;
            }
        }
    }
    info!("stdin closed; bridge exiting (daemon left running)");
    Ok(())
}

/// Route one request. Returns `None` for an unknown method on a request
/// (the caller turns that into METHOD_NOT_FOUND) or for any notification.
async fn handle(bridge: &mut Bridge, req: proto::Request) -> Option<serde_json::Value> {
    let id = req.id.clone().unwrap_or(serde_json::Value::Null);
    match req.method.as_str() {
        "initialize" => Some(proto::result(id, proto::initialize_result())),
        "ping" => Some(proto::result(id, serde_json::json!({}))),
        "tools/list" => Some(proto::result(
            id,
            serde_json::json!({ "tools": tools::definitions() }),
        )),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let empty = serde_json::json!({});
            let args = req.params.get("arguments").unwrap_or(&empty);
            let payload = match tools::call(bridge, &name, args).await {
                Ok(v) => proto::tool_text(&v),
                Err(e) => {
                    debug!(tool = %name, error = %e, "tool call returned error");
                    proto::tool_error(e)
                }
            };
            Some(proto::result(id, payload))
        }
        // Notifications (initialized, cancelled, …) and anything else we
        // don't implement: no-op. The caller suppresses replies for
        // notifications; for unknown *requests* it emits METHOD_NOT_FOUND.
        m if m.starts_with("notifications/") => None,
        _ => None,
    }
}

async fn write_line<W: AsyncWriteExt + Unpin>(
    out: &mut W,
    value: &serde_json::Value,
) -> Result<()> {
    let mut line = serde_json::to_string(value).context("serialize response")?;
    line.push('\n');
    out.write_all(line.as_bytes())
        .await
        .context("write stdout")?;
    out.flush().await.context("flush stdout")?;
    Ok(())
}
