//! MCP bridge: expose skope to an MCP host (Claude Code, opencode, anything)
//! as four tools over three states, so a remote box can be driven
//! asynchronously — start work, come back, read the finished plan.
//!
//! The bridge is a client of skope's own `Op`/`Event` protocol on one side and
//! an MCP server on the other. It holds no policy and no LLM: it folds the
//! journal and translates. Specified in `design/29-mcp-simple.md`, with the
//! wire reference in `design/30-mcp-schema.md`.
//!
//! Every tool answers at once, so this is a plain request/response loop: one
//! JSON object per line in, one per line out, nothing ever pushed. The pump
//! task keeps state current in the background, so an answer is always ready.

mod call;
mod envelope;
mod proto;
mod pump;
mod state;
mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, info, warn};

use crate::tui::SpawnOptions;
use call::Call;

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
    /// always L3 (see below) regardless of what's passed here.
    pub spawn: SpawnOptions,
}

/// Entry point: resolve (or spawn) the daemon, start the pump, then serve MCP
/// over stdio until stdin closes.
pub async fn run(args: McpArgs) -> Result<()> {
    let workspace = match args.workspace.clone() {
        Some(p) => std::path::absolute(p).context("resolve workspace path")?,
        None => std::env::current_dir().context("get current dir")?,
    };

    let mut spawn = args.spawn.clone();
    // L3, always. Unattended operation is the point of this surface, and a
    // daemon that stalls on every `file_create` is broken by design. A human
    // who wants to supervise attaches the web UI or the TUI to the same
    // daemon. See `design/29-mcp-simple.md` § *Autonomy*.
    spawn.autonomy = Some("L3".into());
    let (target, owned) =
        crate::tui::resolve_or_spawn(&workspace, args.addr, args.no_spawn, &spawn)?;
    if let Some(child) = owned {
        info!(pid = child.pid(), "spawned background daemon at L3");
        child.detach();
    }

    let pump = pump::start(target)
        .await
        .context("attach to skope daemon")?;
    info!("skope mcp bridge ready");
    serve_stdio(&pump).await
}

/// The newline-delimited JSON-RPC loop. One request per line in, one response
/// per line out (notifications get no reply). Logs go to stderr (see
/// `main.rs`) so stdout stays a clean protocol channel.
async fn serve_stdio(pump: &pump::Handle) -> Result<()> {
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
                    &proto::error(Value::Null, proto::code::PARSE_ERROR, e.to_string()),
                )
                .await?;
                continue;
            }
        };

        let is_notification = req.is_notification();
        let id = req.id.clone().unwrap_or(Value::Null);
        let response = handle(pump, req).await;

        // Notifications never get a reply; everything else does.
        if !is_notification {
            match response {
                Some(resp) => write_line(&mut out, &resp).await?,
                None => {
                    write_line(
                        &mut out,
                        &proto::error(id, proto::code::METHOD_NOT_FOUND, "method not found"),
                    )
                    .await?
                }
            }
        }
    }
    info!("stdin closed; bridge exiting (daemon left running)");
    Ok(())
}

/// Route one request. `None` means "no such method" for a request, or a
/// notification we deliberately ignore.
async fn handle(pump: &pump::Handle, req: proto::Request) -> Option<Value> {
    let id = req.id.clone().unwrap_or(Value::Null);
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
            if !tools::is_known(&name) {
                return Some(proto::error(
                    id,
                    proto::code::INVALID_PARAMS,
                    format!("unknown tool `{name}`"),
                ));
            }
            let empty = serde_json::json!({});
            let args = req.params.get("arguments").unwrap_or(&empty).clone();
            let call = Call { pump: pump.clone() };
            let payload = match tools::call(&call, &name, &args).await {
                Ok(envelope) => match serde_json::to_value(&envelope) {
                    Ok(v) => proto::tool_result(&v),
                    Err(e) => proto::tool_error(format!("serialize envelope: {e}")),
                },
                Err(e) => {
                    debug!(tool = %name, error = %e, "tool call returned error");
                    proto::tool_error(e)
                }
            };
            Some(proto::result(id, payload))
        }
        // Notifications (initialized, cancelled, …) and anything else we don't
        // implement: no-op. Nothing here blocks, so there is never a call for a
        // cancellation to reach.
        m if m.starts_with("notifications/") => None,
        _ => None,
    }
}

async fn write_line<W: AsyncWriteExt + Unpin>(out: &mut W, value: &Value) -> Result<()> {
    let mut line = serde_json::to_string(value).context("serialize response")?;
    line.push('\n');
    out.write_all(line.as_bytes())
        .await
        .context("write stdout")?;
    out.flush().await.context("flush stdout")
}
