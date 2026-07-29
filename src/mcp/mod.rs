//! MCP bridge: expose skope to Claude Code (and any MCP client) as four
//! tools over three states, so a remote box can be driven asynchronously —
//! start work, be told when it needs you, read the finished plan.
//!
//! The bridge is a client of skope's own `Op`/`Event` protocol on one side
//! and an MCP server on the other. It holds no policy and no LLM: it folds
//! the journal and translates. Specified in `design/29-mcp-simple.md`, with
//! the wire reference in `design/30-mcp-schema.md`.
//!
//! Two tasks share stdout: this stdio loop (tool replies) and the pump
//! (elicitations and progress). A message arriving on stdin with an id we
//! issued is a response to us, not a call — see `proto::classify`.

mod call;
mod envelope;
mod host;
mod proto;
mod pump;
mod state;
mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{debug, info, warn};

use crate::tui::SpawnOptions;
use call::Call;
use host::Host;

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

/// Entry point: resolve (or spawn) the daemon, start the pump, then serve
/// MCP over stdio until stdin closes.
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

    let workspace_name = workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| workspace.display().to_string());

    serve_stdio(target, workspace_name).await
}

/// The newline-delimited JSON-RPC loop. One request per line in, one response
/// per line out (notifications get no reply). Logs go to stderr (see
/// `main.rs`) so stdout stays a clean protocol channel.
async fn serve_stdio(target: crate::tui::ConnectTarget, workspace_name: String) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut host = Host::new(tokio::io::stdout());

    // The pump can't start until `initialize` tells us whether the client
    // takes elicitations, so the handshake is handled before the loop and the
    // capability is baked into the `Host` we then share.
    let (host, pump) = loop {
        let Some(line) = lines.next_line().await.context("read stdin")? else {
            info!("stdin closed before initialize; nothing to do");
            return Ok(());
        };
        if line.trim().is_empty() {
            continue;
        }
        match proto::classify(&line) {
            proto::Inbound::Call(req) if req.method == "initialize" => {
                let id = req.id.clone().unwrap_or(Value::Null);
                host.set_elicitation(proto::client_supports_elicitation(&req.params));
                let host = Arc::new(host);
                host.write(&proto::result(id, proto::initialize_result()))
                    .await?;
                let pump = pump::start(target.clone(), host.clone(), workspace_name.clone())
                    .await
                    .context("attach to skope daemon")?;
                info!(
                    elicitation = host.supports_elicitation(),
                    "skope mcp bridge ready"
                );
                break (host, pump);
            }
            proto::Inbound::Call(req) => {
                // Some clients ping before initializing; answer what we can.
                let id = req.id.clone().unwrap_or(Value::Null);
                if !req.is_notification() {
                    let reply = if req.method == "ping" {
                        proto::result(id, serde_json::json!({}))
                    } else {
                        proto::error(id, proto::code::METHOD_NOT_FOUND, "initialize first")
                    };
                    host.write(&reply).await?;
                }
            }
            proto::Inbound::Answer { .. } => {}
            proto::Inbound::Junk(reason) => {
                debug!(reason, "ignoring pre-initialize line");
            }
        }
    };

    while let Some(line) = lines.next_line().await.context("read stdin")? {
        if line.trim().is_empty() {
            continue;
        }
        match proto::classify(&line) {
            proto::Inbound::Call(req) => {
                let is_notification = req.is_notification();
                let id = req.id.clone().unwrap_or(Value::Null);
                let reply = handle(&pump, &host, req).await;
                if !is_notification {
                    match reply {
                        Some(resp) => host.write(&resp).await?,
                        None => {
                            host.write(&proto::error(
                                id,
                                proto::code::METHOD_NOT_FOUND,
                                "method not found",
                            ))
                            .await?
                        }
                    }
                }
            }
            proto::Inbound::Answer { id, result } => {
                if !host.resolve(&id, result).await {
                    debug!(%id, "answer for an unknown request; dropped");
                }
            }
            proto::Inbound::Junk(reason) => {
                warn!(reason, "malformed JSON-RPC line");
                host.write(&proto::error(Value::Null, proto::code::PARSE_ERROR, reason))
                    .await?;
            }
        }
    }
    info!("stdin closed; bridge exiting (daemon left running)");
    Ok(())
}

/// Route one request. `None` means "no such method" for a request, or a
/// notification we deliberately ignore.
async fn handle(pump: &pump::Handle, host: &Arc<Host>, req: proto::Request) -> Option<Value> {
    let id = req.id.clone().unwrap_or(Value::Null);
    match req.method.as_str() {
        // A second initialize (client restart on the same pipe) is answered
        // but does not re-attach: the pump is already live.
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
            let cancel = host.begin_call(&id).await;
            let call = Call {
                pump: pump.clone(),
                host: host.clone(),
                progress_token: req.progress_token(),
                cancel: cancel.clone(),
                ceiling: call::WAIT_CEILING,
            };
            let outcome = tools::call(&call, &name, &args).await;
            host.end_call(&id).await;
            // A cancelled request gets no response: the host has already
            // stopped listening for one.
            if cancel.is_cancelled() {
                debug!(tool = %name, "call cancelled by the host; no reply sent");
                return None;
            }
            let payload = match outcome {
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
        // The host stopped caring about a call it made. Reach the waiter so
        // it stops holding its slot; without this a cancelled wait keeps
        // suppressing the elicitation for up to the wait ceiling.
        "notifications/cancelled" => {
            if let Some(target) = req.params.get("requestId") {
                let reached = host.cancel_call(target).await;
                debug!(%target, reached, "cancellation notification");
            }
            None
        }
        m if m.starts_with("notifications/") => None,
        _ => None,
    }
}
