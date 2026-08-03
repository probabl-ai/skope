# Context rollover and emergency compaction

Status: historical. The rollover and compaction lifecycle is superseded by
[41](41-typed-session-log.md).

Long sessions must not grow until a provider rejects the next request. Skope
uses automatic session rollover as the normal path and in-place compaction only
as a last resort for a task that cannot reach a session boundary.

This note supersedes the planned `compact_summarize` and `global_budget`
behavior in design 08. It extends the one-active-session model in design 25
without adding concurrent user work or stateful MCP transport sessions.

## Policy

Context use is measured against the effective input limit: the model context
window minus the configured output allowance and a small provider-serialization
safety reserve.

| Context use | Action |
|---|---|
| Below `1/3` | Continue normally. |
| At or above `1/3` | Mark rollover pending, but finish the current top-level task. |
| Next top-level `agent_run` | Build and validate a handoff, then start the task in a fresh session. |
| At or above `3/7` during an active task | Run emergency in-place compaction before the next normal provider call. |

Rollover pending is sticky. Emergency compaction does not cancel it; the next
top-level task still rolls over.

A top-level task is an `agent_run` operation submitted while no agent run is in
flight. Skope does not infer boundaries from model prose, plan transitions, or
individual tool calls. Rollover never replaces the kernel in the middle of a
task.

The latest normal provider request determines context use. The cumulative
token total for an `AgentTurn` is billing telemetry and must not drive the
thresholds. For Anthropic, effective prompt input is `input_tokens +
cache_creation_input_tokens + cache_read_input_tokens`; for OpenAI-compatible
providers it is the reported input-token total. A conservative local estimate
is used when usage is missing. Known model limits are defined in code; unknown
models use a 128,000-token context window.

## Model limit registry

`src/agent/reducer.rs` pins raw context windows as maintenance data; runtime
does not look up model metadata over the network. Effective limits subtract the
fixed 16,384-token output reserve and 2,048-token serialization reserve from
the raw window.

The values are maintained from the [OpenAI GPT-5.6 model docs](https://platform.openai.com/docs/models/gpt-5.6), [Anthropic model overview](https://docs.anthropic.com/en/docs/about-claude/models/overview), [Moonshot Kimi K3 docs](https://platform.moonshot.ai/docs/guide/kimi-k3), and [DeepSeek API docs](https://api-docs.deepseek.com/). Kimi K3 and DeepSeek V4 use their providers' 1,048,576-token catalog/API binary limits rather than the rounded 1M descriptions.

The registry recognizes only direct IDs and `openrouter/` routes for OpenAI,
Anthropic, Moonshot, and DeepSeek. It removes a leading `~` alias marker and
the `:free` or `:batch` suffix. Unknown Claude IDs use 200,000; unknown Kimi
IDs use the safer 131,072; unknown DeepSeek IDs use 163,840. Other unknown
models retain the 128,000-token fallback.

## One two-stage reducer

Rollover and emergency compaction use the same provider-neutral reducer. Let
`C` be an immutable snapshot of the complete model-visible source context,
including the system prompt, normalized messages, tool descriptions, current
plan injection, and transient tool results.

Stage one produces a bounded draft:

```text
D = model(C + draft_request)
```

Stage two sees the same unmodified `C`, the draft request, `D`, and a validation
request:

```text
F = model(C + draft_request + D + validation_request)
```

The validation request tells the model to compare the draft with the original
context, add omissions, correct contradictions, preserve uncertainty, and emit
the complete corrected summary. Skope applies only `F`; it never falls back to
an unvalidated `D`.

Reducer calls use the current provider and model but expose no tools. Tool calls
from the reducer are errors. The calls do not become normal `agent_text` or
`user_intent` entries. Their durable representation is the reduction artifact
and lifecycle journal entries below.

Both outputs are bounded to leave room for stage two and its response. Skope
checks that `C + D + validation_request` fits before starting stage two.

The final summary is Markdown with these required sections:

```markdown
# Objective
# User Constraints
# Decisions
# Completed Work
# Current State
# Plan
# Files and Artifacts
# Failed Approaches
# Open Questions
# Next Action
```

The second pass improves coverage but cannot prove semantic completeness. Skope
therefore retains the exact source snapshot and both outputs. An omitted detail
remains recoverable even after the provider-facing context changes.

## Durable artifact

Every successful reduction writes one immutable artifact:

```text
.skope/sessions/<source-session-id>/handoffs/<handoff-id>.json
```

The artifact contains:

- schema version, mode (`rollover` or `emergency_compaction`), and timestamps;
- source and optional successor session IDs;
- the source journal boundary and hashes;
- effective context limit, observed usage, estimator, and thresholds;
- the exact provider-neutral source snapshot `C`;
- draft `D` and final `F`;
- structural validation results and warnings.

The file is written through a temporary path and atomically renamed. The
journal and workspace files are never rewritten or truncated.

## Journal entries

The source session records an applied reduction:

```jsonc
{"type":"context_reduced",
 "mode":"rollover" | "emergency_compaction",
 "handoff_id":"01J...",
 "boundary_entry_id":"01J...",
 "artifact":"handoffs/01J....json",
 "summary":"# Objective\n...",
 "successor_session_id":"2026-..."}
```

`successor_session_id` is present only for rollover. The successor starts with:

```jsonc
{"type":"session_handoff",
 "source_session_id":"2026-...",
 "handoff_id":"01J...",
 "artifact":"../<source-session-id>/handoffs/01J....json",
 "summary":"# Objective\n..."}
```

For emergency compaction, context construction uses the latest applied
`context_reduced` entry as a prefix boundary: the model sees `F` followed by
entries after `boundary_entry_id`. The full earlier journal remains the audit
trail. For rollover, the successor sees its `session_handoff` followed by its
own journal entries.

## Rollover

The next top-level `agent_run` after rollover becomes pending follows this
sequence:

1. Reserve the agent job and its cancellation token without appending the new
   prompt to the predecessor.
2. Enter a short transition state that rejects new mutations but continues to
   serve status and cancellation.
3. Capture `C`, run both reducer stages, validate `F`, and persist the artifact.
4. Allocate a fresh session ID and spawn a fresh Python kernel.
5. Create the successor session, carry over autonomy and the current plan, and
   load persisted permission rules. Session-only permission rules reset.
6. Append the source `context_reduced` entry and successor `session_handoff`.
7. Transfer the reserved agent job to the successor and publish it as current.
8. Update daemon metadata and broadcast the existing `session_changed` event.
9. Append the reserved user prompt to the successor and run it normally.
10. Shut down the predecessor kernel. Its journal and handoff artifacts remain.

The predecessor and successor kernels overlap only during spawn-first
promotion. They never execute user work concurrently.

If reduction, validation, artifact persistence, session construction, or kernel
startup fails, the predecessor remains current. The new prompt is not appended,
the rollover stays pending, and Skope records an error. Any partially created
successor kernel is shut down.

## Emergency compaction

An active task that reaches `3/7` cannot wait for the next task boundary. Before
its next normal provider call, Skope:

1. captures the current complete context `C` at a complete tool-result boundary;
2. runs and validates the same two-stage reducer;
3. persists the artifact and appends `context_reduced`;
4. replaces only the provider-facing prefix with `F`; and
5. continues with the same session ID, kernel, cancellation token, and turn
   budget.

If compaction fails, Skope keeps `C`. It may continue only when the next request
still fits. Otherwise it stops the run with a durable context-capacity error.
It never applies `D` or silently drops messages.

## MCP behavior

MCP remains stateless as defined in design 31. Skope does not assign
`Mcp-Session-Id`, add SSE, or require another `initialize` request after
rollover.

Every operational MCP snapshot includes the current application session:

```json
{
  "state": "idle",
  "session": {"id": "2026-07-29-120000-calm-river"}
}
```

Snapshots also include `context`: the configured model, latest normal-request
prompt occupancy (`observed_tokens`, or `null` before one is available),
effective limit, ratio, estimate marker, sticky rollover state, and the fixed
`1/3` rollover and `3/7` compaction thresholds. WebSocket `welcome` carries
the same snapshot and `context_status` publishes later changes. This is never
the cumulative billing-token total for an agent turn.

The Skope `session.id` changes after rollover. It is not an MCP transport
session ID. A client continues to use the same `/mcp` endpoint and initialized
interaction; its next status response observes the successor.

The rollover check belongs in the core `agent_run` path, not only in the MCP
adapter, so WebSocket and MCP clients cannot produce different session
semantics.

## Deliberate limits

- No background rollover before a new task arrives.
- No mid-task session switch.
- No concurrent user work in predecessor and successor sessions.
- No stateful MCP session registry, cursor, or SSE stream.
- No destructive journal compaction.
- No transfer of Python namespace state; rollover starts a fresh kernel.
- No inferred task boundaries or configurable threshold surface in the first
  implementation.
