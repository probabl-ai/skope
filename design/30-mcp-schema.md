# MCP wire schema

The complete surface, one part per section. Decisions and rationale live in
`design/29-mcp-simple.md`; this is the reference you implement and test against.

Four tools, one envelope, two server→host calls, three states.

```
host (Claude Code)                          skope mcp                daemon
  │  initialize / tools/list / tools/call   ─────────►   pump ──► WS ──► journal
  │  ◄─── envelope (structuredContent)                    │
  │  ◄─── elicitation/create ──── answer ───►             │
  │  ◄─── notifications/progress                          │
```

## 1. Methods

| Direction | Method | Implemented |
|---|---|---|
| host → skope | `initialize` | yes |
| host → skope | `notifications/initialized` | accepted, no-op |
| host → skope | `ping` | yes → `{}` |
| host → skope | `tools/list` | yes |
| host → skope | `tools/call` | yes |
| host → skope | `notifications/cancelled` | yes — ends the named waiting call, and no reply is sent for it |
| skope → host | `elicitation/create` | yes, only if the client declared `elicitation` |
| skope → host | `notifications/progress` | yes, only if the call carried `_meta.progressToken` |

Not implemented — a request returns `-32601`, a notification is ignored:
`resources/*`, `prompts/*`, `completion/*`, `logging/*`, `roots/*`,
`sampling/createMessage`, `notifications/tools/list_changed`.

Shutdown is stdin EOF. The bridge exits; the daemon and kernel keep running.

## 2. Handshake

`initialize` result:

```jsonc
{ "protocolVersion": "2025-06-18",
  "capabilities": { "tools": { "listChanged": false } },
  "serverInfo": { "name": "skope", "version": "<CARGO_PKG_VERSION>" },
  "instructions": "skope is a persistent Python data-science agent on this \
machine, in one of three states: idle, running, gate. skope_start gives it work \
— call it again for each new task — and waits until there is news: a gate to \
answer or the run finishing. At a gate, answer with skope_resolve (approve, \
deny, or edit the plan) or the run stays parked. skope_status answers at once \
with everything readable: state, the pending gate, live jobs, what changed, and \
the plan with every step's status and result — after a run finishes that is the \
whole report, so do not ask for logs. A failed step or job brings its own output \
tail in since.errors[]. skope_stop cancels the run, or one job. Long fits run as \
detached jobs, appear in jobs[], and outlive the run that started them. The \
kernel and the journal survive restarts of this bridge." }
```

skope declares **only** `tools`. `elicitation` is a *client* capability: the
bridge reads `params.capabilities.elicitation` from the host's `initialize` and
records whether it may raise elicitations at all.

## 3. Tools

Every tool declares the same `outputSchema` (§ 4) and returns the envelope in
`structuredContent`, mirrored as JSON text in `content[0]` for clients that
ignore structured output.

```jsonc
[
 { "name": "skope_start",
   "description": "Give skope work, in words. Call it again for each new task. Waits until skope reaches its next checkpoint, so the reply is news: state=gate (answer with skope_resolve), state=idle (finished — read plan.steps[].result and summary), or state=running (25 minutes passed with no checkpoint). Refuses while a run is in flight or a gate is pending.",
   "inputSchema": { "type": "object", "additionalProperties": false,
     "required": ["prompt"],
     "properties": {
       "prompt": { "type": "string", "description": "What skope should do." } } } },

 { "name": "skope_status",
   "description": "Everything readable, right now: state, the pending gate, live jobs, what changed since your last envelope, and the plan with every step's status and one-line result. After a run finishes this is the whole report — no log fetch needed. Never blocks, never advances anything.",
   "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} } },

 { "name": "skope_resolve",
   "description": "Answer the pending gate, or the run stays parked. approve continues (on a write gate it allows that tool+scope for the rest of the session); deny refuses it; edit replaces plan.md and re-returns the same gate. Waits to the next checkpoint, like skope_start.",
   "inputSchema": { "type": "object", "additionalProperties": false,
     "required": ["decision"],
     "properties": {
       "decision": { "type": "string", "enum": ["approve", "deny", "edit"] },
       "plan": { "type": "string", "description": "Replacement plan.md text. Required when decision is edit." } } } },

 { "name": "skope_stop",
   "description": "Cancel the in-flight run, or one detached job by id. Jobs keep running when a run is cancelled; cancelling a job leaves the run alone.",
   "inputSchema": { "type": "object", "additionalProperties": false,
     "properties": { "job": { "type": "string", "description": "Job id, e.g. j-01JC…. Omit to cancel the run." } } } }
]
```

`skope_start` and `skope_resolve` wait for the next checkpoint, capped at
**1500 s** — a constant in the bridge, deliberately not a parameter (§ 6).
`skope_status` and `skope_stop` answer at once.

### 3.1 Parameter semantics

Four parameters in total. What the schemas can't say — what omission means, and
what is rejected:

| Param | Tool | Omitted | Notes |
|---|---|---|---|
| `prompt` | `start` | rejected | Free text, one task. Not a plan and not a shell command — the agent plans it. Empty or whitespace-only is refused. |
| `decision` | `resolve` | rejected | `approve` \| `deny` \| `edit`. `edit` is valid on plan gates only; on a write gate it is `isError`. |
| `plan` | `resolve` | rejected when `decision=edit`, ignored otherwise | Full replacement `plan.md` text, not a patch. Non-terminal: the gate re-opens with the new text, so you still approve or deny. |
| `job` | `stop` | cancels the run instead | Job id from `jobs[]`. Unknown id is `isError`. Cancelling a job never touches the run; cancelling the run never touches jobs. Every id is unknown until detached jobs land (`design/28` § *Gap 2*). |

No parameter is shared between tools, and none is a number — nothing to tune,
nothing for a model to guess.

## 4. The envelope

Returned by every tool. `state` and `cursor` are always present; everything else
appears when it applies — including `plan` and `since`, which are omitted rather
than sent as empty husks.

```jsonc
{ "type": "object", "additionalProperties": false,
  "required": ["state", "cursor"],
  "properties": {

    "state":  { "type": "string", "enum": ["idle", "running", "gate"] },
    "cursor": { "type": "string", "description": "Journal entry id this envelope reflects." },
    "note":   { "type": "string", "description": "Short narration, or why a run ended." },
    "summary":{ "type": "string", "description": "The agent's closing text. Present only when a run ended in this call." },

    "plan": { "type": "object", "additionalProperties": false,
      "description": "The report. Mirrors src/plans/types.rs. Absent when the session has no plan yet.",
      "properties": {
        "progress": { "type": "string", "description": "e.g. \"2 done · 1 in_progress · 1 planned\"." },
        "steps": { "type": "array", "items": {
          "type": "object", "additionalProperties": false,
          "required": ["id", "status", "question"],
          "properties": {
            "id":       { "type": "string", "description": "NN_slug, stable for the plan's life." },
            "status":   { "type": "string",
                          "enum": ["planned", "approved", "in_progress", "done", "abandoned"] },
            "question": { "type": "string", "description": "What the step set out to answer." },
            "result":   { "type": "string", "description": "One-line outcome, filled when the step is done. This is the report." },
            "reason":   { "type": "string", "description": "Why the step was abandoned. status=abandoned only." },
            "refs":     { "type": "array", "items": { "type": "string" },
                          "description": "Journal entry ids that produced the outcome." },
            "commit":   { "type": "string", "description": "Short SHA committed on done, when the step changed files." } } } },
        "markdown": { "type": "string", "description": "The full plan.md text. On skope_status replies only." } } },

    "gate": { "type": "object", "additionalProperties": false,
      "required": ["kind", "tool"],
      "description": "Present only when state is gate.",
      "properties": {
        "kind":  { "type": "string", "enum": ["plan", "write"] },
        "tool":  { "type": "string", "description": "plan.create | plan.finish | file_create | file_edit | file_delete | file_move | job_run" },
        "scope": { "type": "string", "description": "Workspace-relative path, or empty for plan gates." },
        "why":   { "type": "string", "description": "The agent's rationale." },
        "plan_markdown": { "type": "string", "description": "The full plan.md text you are deciding on. Plan gates only." } } },

    "since": { "type": "object", "additionalProperties": false,
      "description": "Delta since the envelope this host last received. Empty after a bridge restart.",
      "properties": {
        "cells": { "type": "array", "items": {
          "type": "object", "additionalProperties": false, "required": ["id", "ok"],
          "properties": { "id": { "type": "string" }, "ok": { "type": "boolean" } } } },
        "files": { "type": "array", "items": {
          "type": "object", "additionalProperties": false, "required": ["path", "op"],
          "properties": { "path": { "type": "string" },
                          "op":   { "type": "string", "enum": ["create", "edit", "delete", "move"] },
                          "+":    { "type": "integer", "description": "Lines added." },
                          "-":    { "type": "integer", "description": "Lines removed." },
                          "to":   { "type": "string", "description": "Destination path, op=move only." } } } },
        "jobs":   { "type": "array", "items": { "$ref": "#/$defs/job" } },
        "errors": { "type": "array", "items": {
          "type": "object", "additionalProperties": false, "required": ["message"],
          "properties": { "message": { "type": "string" },
                          "id":      { "type": "string", "description": "The failing execution, when there is one." },
                          "tail":    { "type": "string", "description": "Its last ~20 lines, attached automatically." } } } } } },

    "jobs": { "type": "array", "items": { "$ref": "#/$defs/job" },
              "description": "Detached jobs still alive, plus any that settled since the last envelope." } },

  "$defs": {
    "job": { "type": "object", "additionalProperties": false,
      "required": ["id", "state"],
      "properties": {
        "id":        { "type": "string", "description": "j-<ulid>." },
        "script":    { "type": "string" },
        "state":     { "type": "string",
                       "enum": ["running", "done", "failed", "cancelled", "unknown"],
                       "description": "unknown = JobStarted with no JobFinished and a dead pid, i.e. the daemon restarted under it." },
        "exit":      { "type": ["integer", "null"] },
        "elapsed_s": { "type": "integer" } } } } }
```

`jobs[]` is absent until detached jobs land (`design/28` § *Gap 2*); until then
`skope_stop { job }` reports that no such id exists rather than pretending.

`+` and `-` are the literal keys — this envelope is polled, and brevity is the
point. One field carries a body — `plan.markdown`, on `skope_status` replies
only. Results travel as `plan.steps[].result`, one line each, so a finished run
needs no log fetch; a *failure* is the exception, and `since.errors[]` brings its
own tail unasked.

## 5. States

| `state` | Means | Host's move | Refusals |
|---|---|---|---|
| `idle` | nothing in flight | read `summary` / `since`, start the next task | `skope_resolve` errors |
| `running` | agent loop working | leave it — a waiting call will return, or `skope_status` for a snapshot | `skope_start`, `skope_resolve` error |
| `gate` | parked on a decision | `skope_resolve` | `skope_start` errors |

Detached jobs are orthogonal: `jobs[]` may hold running jobs in any state,
including `idle`.

## 6. Server → host calls

### `elicitation/create` — approval

Sent when a gate opens, if the client declared `elicitation`.

```jsonc
{ "jsonrpc": "2.0", "id": "skope-1", "method": "elicitation/create",
  "params": {
    "message": "skope · titanic — approve plan?\n1. baseline logistic regression\n2. …",
    "requestedSchema": { "type": "object", "required": ["decision"],
      "properties": { "decision": { "type": "string", "enum": ["approve", "deny"] } } } } }
```

| Answer | Effect |
|---|---|
| `{"action":"accept","content":{"decision":"approve"}}` | same `Op` as `skope_resolve approve` |
| `{"action":"accept","content":{"decision":"deny"}}` | deny |
| `{"action":"decline"}` | deny |
| `{"action":"cancel"}`, error, or no reply | gate stays pending |

### `elicitation/create` — job settled

```jsonc
{ "jsonrpc": "2.0", "id": "skope-2", "method": "elicitation/create",
  "params": {
    "message": "skope · titanic — job j-01JC… finished, exit 0 (58 min)",
    "requestedSchema": { "type": "object",
      "properties": { "ack": { "type": "boolean" } } } } }
```

The answer is discarded. Requested schemas stay flat and primitive-typed, per
spec, and messages carry only skope-authored text — ids, states, plan markdown.
Never job output, never agent prose.

### `notifications/progress`

Only while a waiting call (`skope_start` / `skope_resolve`) is blocked, and only
if that call supplied `_meta.progressToken`. Every 30 s:

```jsonc
{ "jsonrpc": "2.0", "method": "notifications/progress",
  "params": { "progressToken": "<from the call>", "progress": 90, "total": 1500,
              "message": "running 03_catboost.py" } }
```

Best-effort: it keeps the host's idle timer clear and shows the user what the box
is doing. Nothing depends on it.

### Why the wait is a constant

The ceiling lives in the bridge, not in a parameter. A host cannot pick a better
value than "tell me when there is something to tell" — shorter wastes a round
trip, longer trips the host's idle abort — and a model asked for a timeout guesses
one. `skope_status` covers the only case a small `wait_s` would have served: an
immediate snapshot.

## 7. Errors

Tool-level, returned as `isError: true` with a text body so the model can
recover:

| Condition | Message |
|---|---|
| `skope_start` while `running` / `gate` | `busy: state=running — call skope_status or skope_stop` |
| `skope_resolve` with no gate pending | `no gate pending (state=idle)` |
| `skope_resolve edit` without `plan` | `decision=edit requires plan` |
| `skope_resolve` on a write gate with `edit` | `edit applies to plan gates only` |
| unknown `job` in `skope_stop` | `no job with id <id>` |
| daemon unreachable after reconnect attempts | `skope daemon unreachable — see .skope/daemon.log` |

Protocol-level JSON-RPC errors:

| Code | When |
|---|---|
| `-32700` | unparseable line |
| `-32601` | unknown method on a request |
| `-32602` | `tools/call` for an unknown tool name |

Everything else is an outcome, not an error: a denied plan, an exhausted turn
budget, a rate limit, a failed cell, a job exiting non-zero. All arrive as
`state: "idle"` with `note` and `since.errors[]`.

## 8. Id spaces

| Origin | Shape | Routing |
|---|---|---|
| host requests | any JSON-RPC id | dispatcher → tool |
| skope requests | `"skope-<n>"`, monotonic | responses go to `HashMap<Id, oneshot>` |

A message arriving on stdin **with** an id the bridge issued is a response to
skope. A message with any other id, or none, is a call from the host. The prefix
makes the two unmistakable.

## 9. Test matrix

One integration case per row, in `tests/mcp_bridge.rs`:

| Case | Asserts |
|---|---|
| `initialize` → `tools/list` | 4 tools, each with `inputSchema` + `outputSchema` |
| `skope_start` → plan gate | envelope validates against § 4; `state=gate`; `gate.plan_markdown` non-empty |
| wait ceiling reached | `state=running` returned, `cursor` advanced, no events lost on the next call |
| `skope_resolve approve` | matching `Op` on the wire; envelope advances |
| `skope_resolve edit` without `plan` | `isError`, gate still pending |
| gate with `elicitation` declared, no call in flight | `elicitation/create` on stdout; answer drives the `Op` |
| gate with no `elicitation` capability | nothing written to stdout |
| job settles | `jobs[]` shows `done` + `exit`; the citing step carries a `result` |
| job exits non-zero | `since.errors[]` carries `id` + `tail`, unasked |
| bridge restart mid-gate | gate re-surfaced, `since` empty, `state` correct |
