# Sessions and kernel reset

Session selection and Python state reset, exposed to every client over the
existing WebSocket protocol. Before this, the session was fixed at daemon
startup (`--session`) and the only way to get a fresh interpreter was to
restart the daemon.

## Model

**One daemon, one active session, switched in place.** The daemon keeps a
single active session per workspace (unchanged), but can swap it at runtime:
tear down the current `SessionState`, build a new one (validated session log,
typed renders, broadcast channels, fresh kernel), and tell every connected
client to re-bootstrap. Clients are never disconnected — the web UI is served
by this same daemon, so a daemon restart would kill the page that asked for the
switch. Design 41 defines session identity and persistence; design 03 defines
the replay wire contract.

A switch moves **all** connected clients together. Per-client sessions
(daemon hosting several live kernels) is explicitly out of scope for v0.

## Wire protocol additions

Client → server:

```jsonc
{"op": "kernel_reset"}                       // fresh interpreter, same session
{"op": "session_list"}                       // enumerate sessions on disk
{"op": "session_switch", "session": null}    // create + switch to a fresh session
{"op": "session_switch", "session": "019..."}
```

Server → client:

```jsonc
{"event": "session_list", "current": "019...", "sessions": [
  {"id": "019...", "label": "calm-river",
   "last_active": "2026-06-10T09:14:22Z", "records": 87,
   "title": "fit a baseline on june.csv"}
]}
{"event": "session_changed", "session_id": "019...", "label": "calm-river"}
```

`session_list` metadata is computed cheaply: one `stat` of `session.jsonl` for
`last_active` (mtime), a line count excluding the header for `records`, and a
bounded head-scan (first 16 KiB) for `title` — the first `UserMessage` text,
truncated. Listing does not replace strict validation when a session is opened.

Sessions are ordered most recently active first (`last_active` mtime, then
creation order for sessions without a session log yet), so the freshest session
is on top of every picker. Clients render the list as delivered — no
client-side re-sorting.

`session_changed` is broadcast to **every** connection, including the
initiator (one code path for all clients). On receiving it a client must:

1. Clear all transcript-derived state (records, sequence cursor, streaming
   buffers, running flags, pending permission cards, plan/journal caches).
2. Re-send `hello` — the fresh `welcome` carries the new session's id, plan
   and project-journal state.
3. Re-send `subscribe {session_id, after_seq: null}` — full replay of the new
   session log.

This is exactly the connect-time bootstrap, so clients treat
`session_changed` as a soft reconnect.

## Session-log event

```jsonc
{"type": "kernel_restarted", "reason": "user_requested" | "session_resumed",
 "old_pid": 4242, "new_pid": 4321}
```

A session record, **not** a live event: it replays on subscribe, so the
restart banner is durable and correctly positioned between the stale cells
and whatever runs next. Clients render it as the design/14 banner:

> Kernel restarted. In-memory state from the previous session is gone.
> Re-run cells you need, or load artifacts from disk.

`reason: session_resumed` is appended when a switch resumes an existing
session — its log shows old cells whose in-memory values no longer
exist, so the same banner applies (`old_pid` is omitted; the previous kernel
belonged to a different daemon run).

## Busy policies

- **`kernel_reset`** — refused while an **agent run** is in flight (yanking
  the namespace mid-loop produces a cascade of confusing tool failures;
  "cancel the agent first" is the simplest safe contract). A running **cell**
  does not block reset: the kernel is interrupted (SIGINT, same as
  `cell_cancel`), the cell finalizes, then the kernel is swapped. Reset
  doubles as "unstick my kernel".
- **`session_switch`** — refused while an agent run **or** a cell is in
  flight. Refusals come back as `{"event":"error","op":"session_switch"}`.

## Daemon mechanics

`core::daemon::Daemon` wraps the swappable `SessionState`:

- `current: RwLock<SessionState>` — ops resolve the state per-op, so an op
  racing a swap always lands on the new session.
- a daemon-scoped control broadcast carrying `SessionChanged` — per-session
  broadcast channels stay as they are (replay correctness pairs a receiver
  with one session log); each WS connection listens on the control channel,
  re-fetches `current()`, drops its record receiver, and forwards
  `session_changed` to its client.
- a `lifecycle` mutex serializing reset/switch against each other.

Both reset and switch **spawn the new kernel first**: if the spawn fails the
old session/kernel is untouched and the op is cleanly retryable.

Switch details: autonomy level carries over; session-scoped permission
allows are reset (fresh `PermissionStore`, persisted "always" rules
survive); pending permission prompts are structurally excluded by the
agent-busy refusal and defensively cancelled (auto-deny into the old session
log); the lock file's `session_id` is rewritten while preserving the pid
and published UDS/TCP endpoints. If the metadata file disappeared, the daemon
rebuilds it from its live endpoint state.

## Kernel death signal

`KernelEnvelope::Exited` — a synthetic, host-side envelope emitted by the
protocol driver when the kernel's protocol pipe hits EOF or errors. Never
sent by the Python side.

This exists because an in-flight `cell_run` holds a clone of the kernel
handle, which keeps the envelope broadcast sender alive — so a kernel death
mid-cell never surfaced as `RecvError::Closed` and the cell pinned the
execution slot until `cell_timeout_s`. `Exited` finalizes such cells
deterministically (`cell_aborted`, reason "kernel exited"), covering
reset-kill, switch-kill, and spontaneous kernel crashes with one mechanism.

## Known cosmetic effects

- `status.clients` counts record-broadcast receivers on the *current*
  session, so it dips right after a switch until clients resubscribe.
- A brief double-kernel overlap (<1 s) exists during spawn-first; one idle
  python interpreter for the duration of the swap.
