# Transport

Skope clients use **WebSocket**. MCP consumers use the daemon's stateless
Streamable HTTP endpoint at `/mcp`. Both run on the same loopback listener;
multiple clients can attach simultaneously.

## Why WebSocket for skope clients

- **Bidirectional in one connection.** Client commands + server events flow through the same socket. Approvals are natural request/response.
- **One protocol per client.** No "POST for commands + SSE for events" split.
- **Same wire for every client.** Web UI, VS Code extension, sub-agent host — identical setup.
- **Cheap to implement.** No header machinery or reconnect-with-Last-Event-ID
  semantics is needed for the core client protocol.

MCP uses Streamable HTTP because Claude Code and OpenCode already support it.
The MCP adapter is stateless: it does not expose SSE, assign MCP session ids,
or keep client cursors. Every request reads the current daemon state.

opencode chose HTTP+SSE because they have heterogeneous clients (curl, ACP editor wrappers, TUI in Go, web). Skope's scope is narrower; WebSocket fits.

## Per-workspace daemon

One daemon per workspace directory.

- **Auto-spawned** on first client connect.
- **Discovery via `daemon/lock`** — a tiny file in the workspace containing
  the pid and the daemon's local endpoints.
- **Ownership via `daemon/owner.lock`** — an OS-level exclusive file lock held
  for the daemon's lifetime, preventing concurrent claims of one workspace.

```
daemon/lock
{
  "pid": 48211,
  "sock": "daemon/sock",
  "tcp_addr": "127.0.0.1:8765",
  "started_at": "2025-..."
}
```

Any client opening a workspace:
1. Reads `daemon/lock`. If pid is alive, connect to its Unix socket on Unix
   or `tcp_addr` on Windows.
2. Otherwise spawn a fresh daemon, wait for the lock file, connect.

The directly invoked `skope daemon` binds `127.0.0.1:8765` by default and
fails if that address is unavailable. `--http` is exact: a custom port is not
silently replaced, while `--http 127.0.0.1:0` explicitly requests an
OS-selected port. Auto-spawning clients use port `0` unless the user forwarded
an explicit `--http`, allowing independent workspaces to run concurrently.
Clients never probe `8765` for an existing daemon; they attach only through the
workspace lock or an explicit client address.

The daemon acquires `owner.lock`, writes the metadata lock, then fills
in `tcp_addr` after every listener has bound. A published TCP endpoint is the
startup-readiness marker. It records the listener's actual address, so
port `0` and non-default loopback ports remain discoverable. `tcp_addr` is
optional when reading the file so locks written by older Unix versions remain
valid. A live legacy pid is still authoritative even without `owner.lock`, so
upgrading cannot start a competing daemon. Windows clients reject a live
legacy lock that has no TCP endpoint and require that daemon to be restarted.
If metadata is removed while a current daemon remains live, its next session
update recreates the file with both endpoints.

## Wire protocol

JSON messages over WebSocket. No subscription topics. One client, one socket, full stream of events.

### Client → server

```jsonc
{"op": "prompt",   "text": "Build a baseline on data/customers.csv"}
{"op": "approve",  "request_id": "r1", "decision": "allow"}
{"op": "deny",     "request_id": "r1", "reason": "wrong path"}
// Plan approvals (plan.create / plan.finish) use dedicated ops. approve_plan
// is the terminal decision; edit_plan commits replacement Markdown but leaves
// the approval pending (non-terminal). See designs 16 and 41.
{"op": "approve_plan", "request_id": "r1", "action": "approve"}
{"op": "approve_plan", "request_id": "r1", "action": "deny"}
{"op": "edit_plan",    "request_id": "r1", "content": "# Plan\n..."}
{"op": "cancel"}                                     // cancel current run
{"op": "autonomy", "level": "L2"}                    // change autonomy
{"op": "subscribe", "session_id": "019...", "after_seq": null} // full replay
{"op": "subscribe", "session_id": "019...", "after_seq": 41}   // records after 41
// Sessions + kernel reset (see design/25).
{"op": "kernel_reset"}                               // fresh interpreter, same session
{"op": "session_list"}                               // enumerate sessions on disk
{"op": "session_switch", "session": null}            // create + switch to a fresh session
{"op": "session_switch", "session": "019..."}
```

### Server → client

```jsonc
{"event": "session_log_header", "header": {"format":"skope-session","version":"v1","session_id":"019..."}}
{"event": "session_record", "session_id":"019...", "record":{"seq":42,"id":"019...","event":{"type":"user_message","data":{"text":"Inspect app.rs"}}}}
{"event": "session_replay_complete", "session_id":"019...", "through_seq":87, "replayed":46}
{"event": "session_replay_rejected", "session_id":"019...", "after_seq":88, "reason":"invalid_cursor"}
{"event": "approval_required",  "request": {"id": "r1", "permission": "file.author", "patterns": ["src/**"], "metadata": {"path":"src/features.py","diff":"..."}}}
// Plan approvals carry plan:true plus the current Markdown so clients can seed
// the editor; they reply with approve_plan instead of approve/deny.
{"event": "permission_pending", "request_id": "r1", "tool": "plan.create", "scope": "...", "plan": true, "plan_markdown": "# Plan\n..."}
{"event": "kernel_state",       "state": "idle" | "running" | "stalled"}
{"event": "loop_state",         "state": "idle" | "thinking" | "tool" | "waiting_approval"}
{"event": "error",              "where": "loop"|"kernel"|"daemon", "message": "..."}
// Sessions (see design/25). session_changed is broadcast to every client;
// recipients clear local state and re-send hello + subscribe.
{"event": "session_list",       "current": "019...", "sessions": [{"id": "019...", "label": "calm-river", "last_active": "…", "records": 87, "title": "…"}]}
{"event": "session_changed",    "session_id": "019...", "label": "calm-river"}
// welcome and status include context; this live event updates it after each
// normal provider request or rollover transition.
{"event": "context_status", "context": {"model":"openrouter/openai/gpt-5.6", "observed_tokens":12000, "effective_limit_tokens":1031568, "usage_ratio":0.0116, "estimated":false, "rollover_pending":false, "rollover_threshold":0.333333, "compaction_threshold":0.428571}}
```

Every durable fact produces one typed `session_record` with the same sequence
and event ID. This is a deterministic client projection, not the raw JSONL
event. It excludes native payload bytes, account fingerprints, credentials,
and other provider-private fields while preserving one record per sequence.
The header is separate because it has no sequence. Live-only deltas and status
events remain separate.

## Multi-client semantics

All connected clients are equal — same role, same permissions, all can issue commands.

- **All clients receive all events.** Daemon fans out every new session record to every connected socket.
- **Any client can approve.** First response wins; subsequent responses to the same `request_id` are logged but ignored.
- **One prompt at a time.** If a second `prompt` arrives while the loop is running, daemon returns `{"event":"error","message":"busy"}`. Client can `cancel` first.
- **No client identity required v0.** Localhost-only; physical access = authority.

## Reconnect and replay

On connect, the client subscribes with a session ID and optional sequence
cursor. `after_seq: null` replays from sequence 1. `after_seq: N` replays records
after `N`; `N` equal to the durable tail is valid. Event IDs identify facts but
are not replay cursors.

An accepted subscription sends the V1 `session_log_header`, zero or more
`session_record` events, then `session_replay_complete`. The daemon captures a
durable replay high-water mark and ensures records appended during replay are
delivered afterward without a gap. The client stores its last applied
`(session_id, sequence)`.

A mismatched session, zero or after-tail cursor, unavailable session, or corrupt
log produces `session_replay_rejected` before partial replay. The client may
clear local state and retry once with `after_seq: null`; corruption remains an
error. On `session_changed`, clients clear state and fully subscribe to the
announced session.

## Mid-run disconnect

If a client drops while a cell is executing:

- Daemon keeps running (kernel + loop continue).
- New events still append to `session.jsonl`.
- On reconnect, the client sends its last applied session ID and sequence.
- No special "resume" handshake.

## Localhost-only and auth

v0: localhost only. No authentication. Bind to `127.0.0.1` (and `::1`). Physical access to the machine = authority.

v1: optional bearer token in the lock file for shared environments (dev containers, Codespaces). Not before we need it.

## Kernel ↔ daemon pipe layout

The Python kernel is a child process of the daemon. It uses **three pipes**:

- **fd 0 (stdin):** JSON commands from daemon to kernel, one per line.
- **fd 1 (stdout):** verbatim cell output — anything the user code or a native
  library writes to file descriptor 1 (`print()`, CatBoost progress,
  joblib workers, C extensions). The daemon re-emits each line as a
  `Stdout` envelope attributed to the currently-running cell.
- **fd 2 (stderr):** same as fd 1, but for `Stderr` envelopes.
- **fd 3 (protocol):** structured envelopes from kernel to daemon, one JSON
  object per line. This is the only channel the daemon parses as
  `KernelEnvelope`. Keeping it separate from fd 1/2 means native libraries
  that write to fd 1 directly (bypassing `sys.stdout`) cannot corrupt the
  protocol.

Cell boundaries are framed on fd 3 via `started`/`done` envelopes. Because
fd 1/2 and fd 3 are independent FIFOs, the kernel emits a short
`__SKOPE_BARRIER__:<cell_id>:open` line on fd 1 just **after** `started`
and a `__SKOPE_BARRIER__:<cell_id>:close` line just **before** `done`; the
daemon's stdout/stderr drivers swallow these barriers and use them to
flip the "active cell" state in lockstep with the protocol channel. Any
output that arrives between barriers is attributed to that cell; output
that arrives outside any open barrier is dropped with a `debug!` log
(only expected during kernel boot or shutdown).

If fd 3 is not present (e.g. running the bootstrap by hand for debugging),
the kernel falls back to writing envelopes to `sys.__stdout__`; the
daemon does not support that mode.

### Windows: named pipe instead of fd 3

Windows has no fd inheritance, so the protocol channel there is a **named
pipe** rather than an inherited fd. The daemon creates a server pipe
(`\\.\pipe\skope-protocol-<ulid>`) and passes its name to the kernel via
`SKOPE_PROTOCOL_PIPE`; the bootstrap opens that path (`open(name, "wb")`)
and writes the same JSON envelopes to it. fd 0/1/2 and the barrier
framing are unchanged. WebSocket clients use the existing loopback TCP
listener. See `src/kernel/process.rs` (`spawn_with_channel`) and
`src/platform.rs`.

Windows kernel and script processes start suspended, are assigned to Job
Objects, then resume. Console break events provide cooperative cancellation;
forced shutdown terminates the Job Object so descendants cannot escape during
the assignment window or outlive the direct child. An auto-spawned daemon is
placed in a new process group and listens for both Ctrl-C and Ctrl-Break, but
is not Job-owned because an MCP-spawned daemon intentionally survives bridge
process restarts.

## Open questions

1. **Unix socket on supported platforms** vs. always-TCP. Unix sockets give filesystem-permission auth for free. (Lean: TCP for v0, both later. You said "doesn't matter at this moment".)
