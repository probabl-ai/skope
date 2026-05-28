# Sub-agent mode

Skope can be driven by another agent. Same WebSocket protocol, same daemon, no new codepath.

## How it works

A host (Claude Code, opencode, an A2A-protocol agent, anything) opens a WebSocket to skope's daemon for a workspace and speaks the standard protocol.

```
host agent  ──[WebSocket]──→  skope daemon  ──→ kernel + loop
                  ▲
                  └── browser + VS Code can also be attached
```

The host is just another client. It receives notebook entries, can issue prompts, can approve.

## Invocation

The host (or its user) starts skope as a daemon for a workspace:

```bash
skope --workspace /path/to/project --daemon
```

Or relies on the daemon being auto-spawned when the host opens its WebSocket. Either path is supported; lock-file discovery handles both.

## What the host sees

- The full notebook stream as `notebook_entry` events.
- Approval requests as `approval_required` events. The host decides how to surface these to its user (or whether to auto-approve based on its own policy).
- Errors and kernel state.

## What the host can do

- `prompt` — send a user intent.
- `approve` / `deny` — respond to gates.
- `cancel` — interrupt the current run.
- `autonomy` — change level.

That's it. Same commands as the web UI.

## Approval policy

This is the design-critical part of sub-agent mode.

**Host owns user-facing approvals.** Skope's daemon emits approval requests; how they reach a human is the host's problem.

Three patterns hosts can choose:

1. **Pass-through** — the host surfaces approvals to its user (forward the diff, await response, send it back). Slow but safe.
2. **Auto-approve within host policy** — the host has its own permission rules; it answers approvals automatically when they match.
3. **Pre-baked plans** — the host sends a `prompt` that includes "auto-approve everything in this plan" semantics. (Not yet specified; v1.)

Skope doesn't constrain the choice. Skope only guarantees: *every* gated action emits an `approval_required` event. What happens next is the host's call.

## Multi-client implications

A host can attach simultaneously with a browser. Both receive events; either can approve. This is useful for "host runs the agent; human watches in browser":

- Host attaches, sends `prompt`.
- Human opens browser to skope's URL, sees the notebook live.
- Approvals can come from either side — first response wins.
- If the human disconnects, host keeps running.

## A2A and other protocols

There's no special "A2A mode". To bridge an A2A-style protocol, write a ~50-line adapter that:

1. Receives the A2A message.
2. Translates it to skope's `prompt` op.
3. Subscribes to skope's events.
4. Translates events back to A2A.

The adapter is a separate binary or library, not part of skope. Skope's API is intentionally narrow so adapters stay small.

## Identity and isolation

v0: no client identity. localhost-only; physical access = authority. A sub-agent host runs on the same machine.

v1: bearer-token auth in `daemon/lock` for shared environments.

## Open questions

1. **Sub-agent invocation modes**: does skope ever invoke *other* sub-agents itself (recursive task tool)? (Lean: no v0; skope is the leaf agent.)
2. **Pre-approved plans**: a `prompt` op that includes "approve all gates in this run". Useful but dangerous; defer to v1 with a strict scope.
3. **Streaming the agent's output token-by-token** to the host vs. batching at entry boundaries. (Lean: batch at entry boundaries; LLM streaming chunks are internal noise. Hosts that need finer-grained streaming will ask.)
