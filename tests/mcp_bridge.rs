//! End-to-end tests for `skope mcp`: a real daemon, the real binary, real
//! JSON-RPC over its stdio pipes.
//!
//! The bridge had no integration coverage before the four-tool surface
//! (`design/29-mcp-simple.md`) landed, and it is the one component whose
//! contract is a wire format. Everything here drives the process the way a
//! host does — one JSON object per line in, one per line out.
//!
//! The gate path is exercised by appending the durable `permission_request`
//! entry through a second client, which is how a gate survives a bridge
//! restart. Paths that need a live LLM (a real run reaching a real gate, and
//! the elicitation raised when nobody is waiting) are not reachable without a
//! provider; they are covered by unit tests in `src/mcp/`.

mod common;

use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use skope::fs::journal::EntryKind;
use skope::transport::proto::Op;

/// A `skope mcp` child process, plus line-oriented pipes into it.
struct Bridge {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: i64,
}

impl Bridge {
    /// Spawn the bridge against an already-running daemon and complete the
    /// handshake. `elicitation` declares the client capability, which decides
    /// whether skope may ask the other side anything at all.
    async fn attach(addr: std::net::SocketAddr, elicitation: bool) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_skope"))
            .args(["mcp", "--addr", &addr.to_string(), "--no-spawn"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn skope mcp");

        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let mut bridge = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };

        let caps = if elicitation {
            json!({ "elicitation": {} })
        } else {
            json!({})
        };
        let init = bridge
            .request(
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": caps }),
            )
            .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            init["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        bridge
    }

    /// One request in, its response out. Lines that are not the response to
    /// this id (a notification, an elicitation) are skipped.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        );
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write request");
        self.stdin.flush().await.expect("flush");

        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.stdout.next_line())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for a response to {method}"))
                .expect("read stdout")
                .unwrap_or_else(|| panic!("bridge closed stdout before answering {method}"));
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("unparseable line `{line}`: {e}"));
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
        }
    }

    /// Send a notification: no id, so no reply is expected or read.
    async fn notify(&mut self, method: &str, params: Value) {
        let line = format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
        );
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write notification");
        self.stdin.flush().await.expect("flush");
    }

    /// Call a tool and return the envelope it produced. Panics if the call
    /// came back as an error, so a test failure names the tool.
    async fn envelope(&mut self, tool: &str, args: Value) -> Value {
        let resp = self
            .request("tools/call", json!({ "name": tool, "arguments": args }))
            .await;
        let result = &resp["result"];
        assert_ne!(
            result["isError"], true,
            "{tool} failed: {}",
            result["content"][0]["text"]
        );
        // Structured output is the contract; the text block mirrors it.
        result["structuredContent"].clone()
    }

    /// Call a tool expecting a refusal, and return its message.
    async fn tool_error(&mut self, tool: &str, args: Value) -> String {
        let resp = self
            .request("tools/call", json!({ "name": tool, "arguments": args }))
            .await;
        let result = &resp["result"];
        assert_eq!(
            result["isError"], true,
            "{tool} unexpectedly succeeded: {result}"
        );
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// Close stdin and wait: the bridge must exit cleanly, leaving the daemon
    /// running.
    async fn close(mut self) {
        drop(self.stdin);
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("bridge exits when stdin closes")
            .expect("wait");
        assert!(status.success(), "bridge exited with {status}");
    }
}

#[tokio::test]
async fn lists_four_tools_each_declaring_the_envelope() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };
    let mut bridge = Bridge::attach(daemon.tcp_addr, false).await;

    let resp = bridge.request("tools/list", json!({})).await;
    let tools = resp["result"]["tools"].as_array().cloned().expect("tools");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(
        names,
        vec!["skope_start", "skope_status", "skope_resolve", "skope_stop"]
    );
    for t in &tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        assert_eq!(t["outputSchema"]["type"], "object", "{}", t["name"]);
        assert!(
            t["outputSchema"]["properties"]["state"]["enum"].is_array(),
            "{} must publish the three states",
            t["name"]
        );
    }

    bridge.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn status_answers_at_once_on_a_fresh_session() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };
    let mut bridge = Bridge::attach(daemon.tcp_addr, false).await;

    let env = bridge.envelope("skope_status", json!({})).await;
    assert_eq!(env["state"], "idle");
    assert!(
        env.get("cursor").is_some(),
        "cursor is always present: {env}"
    );
    assert!(env.get("gate").is_none(), "nothing is pending: {env}");
    // No plan yet, no delta, and no empty husks of either.
    assert!(env.get("plan").is_none(), "{env}");
    assert!(env.get("since").is_none(), "{env}");

    bridge.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn refusals_name_the_state_and_the_way_out() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };
    let mut bridge = Bridge::attach(daemon.tcp_addr, false).await;

    // No gate is pending, so there is nothing to resolve.
    let err = bridge
        .tool_error("skope_resolve", json!({ "decision": "approve" }))
        .await;
    assert!(err.contains("no gate pending"), "{err}");

    // The test daemon has no provider, so a run cannot start — and the
    // refusal says why rather than hanging.
    let err = bridge
        .tool_error("skope_start", json!({ "prompt": "compare 3 classifiers" }))
        .await;
    assert!(err.contains("provider is disabled"), "{err}");

    // An empty prompt is refused before anything is sent.
    let err = bridge
        .tool_error("skope_start", json!({ "prompt": "  " }))
        .await;
    assert!(err.contains("empty"), "{err}");

    // Jobs are not implemented yet, and the error says so instead of
    // pretending the id was valid.
    let err = bridge
        .tool_error("skope_stop", json!({ "job": "j-01JC" }))
        .await;
    assert!(err.contains("no job with id"), "{err}");

    // An unknown tool is a protocol error, not a tool result.
    let resp = bridge
        .request(
            "tools/call",
            json!({ "name": "skope_nope", "arguments": {} }),
        )
        .await;
    assert_eq!(resp["error"]["code"], -32602, "{resp}");

    bridge.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn a_cancellation_notification_gets_no_reply_and_does_not_wedge_the_loop() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };
    let mut bridge = Bridge::attach(daemon.tcp_addr, false).await;

    // No call can be in flight long enough to cancel — every tool answers at
    // once — so this is a no-op. Notifications never get a reply, so the only
    // proof it was handled is that the next request still answers.
    bridge
        .notify(
            "notifications/cancelled",
            json!({ "requestId": 99, "reason": "user stopped the task" }),
        )
        .await;
    let pong = bridge.request("ping", json!({})).await;
    assert_eq!(pong["result"], json!({}), "{pong}");

    bridge.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn stop_is_safe_when_nothing_is_running() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };
    let mut bridge = Bridge::attach(daemon.tcp_addr, false).await;

    let env = bridge.envelope("skope_stop", json!({})).await;
    // Nothing was running, so the state is unchanged and the note reports what
    // was asked for rather than guessing an outcome.
    assert_eq!(env["state"], "idle");
    assert_eq!(env["note"], "cancelling");

    bridge.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn a_gate_in_the_journal_becomes_the_pending_gate() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };

    // A second client appends the durable record of a gate. This is the same
    // entry the daemon writes when a real tool call is gated, and the path a
    // gate takes to a bridge that reconnects.
    let mut ws = daemon.ws_tcp().await;
    common::send_op(
        &mut ws,
        &Op::Append {
            entry: Box::new(EntryKind::PermissionRequest {
                request_id: "r1".into(),
                tool: "file_edit".into(),
                scope: "src/model.py".into(),
                rationale: Some("add holdout split".into()),
            }),
        },
    )
    .await;

    // Attaching after the fact: the replay alone must rebuild the gate.
    let mut bridge = Bridge::attach(daemon.tcp_addr, false).await;
    let env = bridge.envelope("skope_status", json!({})).await;
    assert_eq!(env["state"], "gate", "{env}");
    assert_eq!(env["gate"]["kind"], "write");
    assert_eq!(env["gate"]["tool"], "file_edit");
    assert_eq!(env["gate"]["scope"], "src/model.py");
    assert_eq!(env["gate"]["why"], "add holdout split");
    // A write gate never carries plan markdown.
    assert!(env["gate"].get("plan_markdown").is_none(), "{env}");

    // While a gate is pending, new work is refused — with the way out named.
    let err = bridge
        .tool_error("skope_start", json!({ "prompt": "something else" }))
        .await;
    assert!(err.contains("state=gate"), "{err}");
    assert!(err.contains("skope_resolve"), "{err}");

    // `edit` is for plan gates only.
    let err = bridge
        .tool_error(
            "skope_resolve",
            json!({ "decision": "edit", "plan": "# Plan\n" }),
        )
        .await;
    assert!(err.contains("plan gates only"), "{err}");

    // …and `edit` without the replacement text is refused before sending.
    let err = bridge
        .tool_error("skope_resolve", json!({ "decision": "edit" }))
        .await;
    assert!(
        err.contains("plan gates only") || err.contains("requires plan"),
        "{err}"
    );

    bridge.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn the_daemon_outlives_the_bridge() {
    let Some(daemon) = common::Daemon::spawn().await else {
        eprintln!("skipping: no python interpreter");
        return;
    };

    // Two bridges in sequence against one daemon: the kernel and journal
    // belong to the daemon, so a bridge restart is invisible.
    let mut first = Bridge::attach(daemon.tcp_addr, true).await;
    let before = first.envelope("skope_status", json!({})).await;
    first.close().await;

    let mut second = Bridge::attach(daemon.tcp_addr, false).await;
    let after = second.envelope("skope_status", json!({})).await;
    assert_eq!(before["state"], after["state"]);
    second.close().await;

    daemon.shutdown().await;
}
