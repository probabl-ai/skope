# MCP daemon endpoint

The daemon is the only long-lived skope process. It owns the Web UI, MCP
endpoint, journal, agent, and Python kernel for one workspace.

## Endpoints

The loopback TCP listener exposes:

```text
http://127.0.0.1:<port>/       embedded Web UI
http://127.0.0.1:<port>/mcp    MCP Streamable HTTP
ws://127.0.0.1:<port>/ws       skope client protocol
```

The MCP endpoint is stateless. It does not assign an MCP session id, keep a
cursor, emit SSE, or maintain per-client state. Every request reads the current
daemon session and returns a complete snapshot. The daemon remains the source
of truth.

Only `POST /mcp` is supported. GET returns `405`; the server has no
server-to-client stream. Notifications return `202 Accepted`. The endpoint
accepts JSON-RPC `initialize`, `ping`, `tools/list`, and `tools/call` plus the
standard initialized/cancelled notifications.

## Tools

The endpoint exposes four tools:

- `skope_start { prompt }`
- `skope_status {}`
- `skope_resolve { decision, plan? }`
- `skope_stop {}`

Tool calls dispatch directly through `core::ops`, the same path used by the
WebSocket clients. `skope_status` and every successful tool call return the
complete current snapshot:

```json
{
  "state": "idle | running | gate",
  "note": "latest agent text",
  "summary": "latest completed run text",
  "error": "latest agent error",
  "gate": {},
  "plan": {
    "progress": "2 done · 0 in_progress · 1 planned",
    "steps": [],
    "markdown": "..."
  }
}
```

Fields are omitted when they do not apply. There is no delta envelope or
client-specific cursor.

## Remote use

The daemon binds loopback only. Forward its port instead of exposing MCP:

```sh
ssh -L 8765:127.0.0.1:8765 user@remote-host
```

Claude Code uses `http://127.0.0.1:8765/mcp` with the HTTP transport. OpenCode
uses a remote MCP entry with the same URL. Closing the SSH tunnel disconnects
the clients but does not stop the daemon; stopping `skope daemon` stops the
kernel and both endpoints.

## Removed design

This replaces the `skope mcp` stdio bridge from designs 26, 28, 29, and 30.
The bridge's pump, reconnect loop, detached daemon, per-client cursor, delta
fold, and stdio process are not part of the daemon endpoint.
