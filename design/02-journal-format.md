# Journal format

Status: historical. The session persistence format is superseded by
[41](41-typed-session-log.md).

The journal **is** the chat **is** the audit trail **is** the session state. One file per session, append-only, on disk, under skope's hidden state dir.

```
.skope/sessions/<session-id>/journal.jsonl
```

No database. Reading top to bottom reconstructs everything.

## Sessions

A skope workspace can contain many sessions. Each lives in its own folder under `.skope/sessions/`. The folder name is the session id; the canonical id format is:

```
YYYY-MM-DD-HHMMSS-<slug>
e.g. 2026-05-24-143012-bright-fox
```

- **Sortable**: chronological by default when listed.
- **Human-readable**: the slug is a short adjective-noun pair generated at creation.
- **Stable**: never renamed after creation; entries reference each other by id, never by path.

Session folders are normal directories — copyable if a user wants to archive one outside `.skope/`, but the default is ephemeral.

## Two views of the same data

```
journal.jsonl              ← machine-friendly, append-only, full fidelity
        │
        │ renderer
        ▼
<xml context>               ← model-friendly, budget-aware, ref'd payloads
```

Clients (web UI, VS Code, sub-agent) receive the raw JSONL entries via WebSocket and render however they want. The LLM sees the XML rendering, built fresh on each turn by the agent's context pipeline.

## Entry types (v0)

Every entry has the shape `{"id", "ts", "kind": {"type", ...payload}}`. The outer envelope carries the entry-level ULID `id` and the RFC3339 `ts`; the variant-specific payload (including its own discriminator `type` and any fields, even ones named `id`) lives nested under `kind`. The two namespaces never collide.

| Type | Purpose |
|---|---|
| `user_intent` | User's natural-language input |
| `plan_proposed` | Agent's plan: ordered steps with rationale |
| `plan_approved` | User accepts the plan (or auto-approved at L2+) |
| `agent_text` | Plain assistant prose |
| `agent_reasoning` | Reasoning/thinking part if the provider streams it |
| `cell_exec` | Cell sent to kernel + the returned envelope |
| `file_authored` | File created or edited, with diff + rationale |
| `skill_loaded` | A SKILL.md was loaded into context |
| `approval` | Permission request + decision (allow/deny/always) |
| `doom_loop` | Doom-loop detector fired (informational entry) |
| `tool_call` | Generic tool invocation (read, glob, grep, etc.) |
| `error` | Loop-level error (LLM failure, kernel crash, etc.) |
| `kernel_restarted` | Fresh kernel replaced the old one (user reset or session resume); in-memory state is gone — see design/25 |

`cell_exec` and `file_authored` are the two structural events. Everything else is narrative.

## JSONL shape (examples)

```jsonl
{"id":"01J...","ts":"...","kind":{"type":"user_intent","text":"Build a baseline on data/customers.csv"}}
{"id":"01J...","ts":"...","kind":{"type":"plan_proposed","steps":[{"kind":"cell","code":"..."},{"kind":"file_author","path":"src/features.py"}]}}
{"id":"01J...","ts":"...","kind":{"type":"cell_exec","cell_id":"c1","language":"python","code":"df.shape","envelope":{"status":"ok","stdout":"(10000, 12)\n","return":{"type":"tuple","preview":"(10000, 12)"},"duration_ms":7}}}
{"id":"01J...","ts":"...","kind":{"type":"file_authored","path":"src/features.py","diff":"@@ -0,0 +1,12 @@\n+def normalize(df):\n+    ...","rationale":"Extract repeated transform"}}
{"id":"01J...","ts":"...","kind":{"type":"skill_loaded","name":"audit-data"}}
{"id":"01J...","ts":"...","kind":{"type":"approval","permission":"file.author","pattern":"src/**","decision":"allow_always"}}
{"id":"01J...","ts":"...","kind":{"type":"backlog_added","id":"B1","item":"investigate spike","source":"diagnostic"}}
```

Note the last line: the inner `id` ("B1") is a backlog item id, independent of the entry envelope's `id` (the ULID). The nested layout keeps them separate.

## XML rendering (for the LLM)

The renderer is a streaming function: it walks entries in order and yields tagged blocks. Callers concatenate (whole-journal render) or stream into a budget-aware buffer. Tags use lowercase snake_case. Attributes for IDs and metadata; element bodies for content.

```xml
<user_intent id="01J...">
Build a baseline classifier on data/customers.csv
</user_intent>

<plan id="01J..." status="approved">
  <step kind="cell">df = pd.read_parquet(...)</step>
  <step kind="file_author" path="src/features.py">Codify the feature transform</step>
</plan>

<cell id="c1" language="python" status="ok" duration_ms="7">
  <code>df.shape</code>
  <stdout>(10000, 12)</stdout>
  <return type="tuple">(10000, 12)</return>
</cell>

<file_authored id="01J..." path="src/features.py">
  <rationale>Extract repeated transform into reusable module</rationale>
  <diff>
@@ -0,0 +1,12 @@
+def normalize(df):
+    ...
  </diff>
</file_authored>

<skill_loaded name="audit-data"/>
```

XML chosen because:
- Boundaries are unambiguous (no confusion with code blocks or prose).
- Nesting is natural for envelopes (stdout + return + displays + effects).
- Anthropic and OpenAI models are trained to read XML as structure.

## Handle-based references for big payloads

Large `return` values and displays are not embedded inline. The envelope carries a head preview + a `handle` that points to a file under `values/<handle>`.

```xml
<return type="pandas.DataFrame" shape="[10000,12]" handle="v-9f1">
| id | name | ... |
|----|------|-----|
| 1  | ...  | ... |
(showing 5 of 10000 rows)
</return>
```

The agent fetches the full bytes only if it explicitly needs them.

## Append-only semantics

- Entries are appended, never modified.
- Long-running events (e.g. cell still streaming output) are written as **two entries**: a `cell_started` followed later by a `cell_exec` (with full envelope) or a `cell_aborted` (on crash/cancel).
- Crash recovery: scan for `cell_started` without a matching finish; mark as `aborted` on next load.

## Storage layout

Skope owns one hidden directory at the workspace root, `.skope/`. The user's project files (`src/`, `experiments/`, `tests/`, `data/`, `pyproject.toml`, `backlog.md`, etc.) stay visible and committable; skope's internal state stays out of the way.

```
<workspace>/
├── src/                   # user code (writable: src/, experiments/, tests/)
├── experiments/
├── tests/
├── data/
├── pyproject.toml
├── backlog.md             # workspace-scoped scratch; commit if you want
├── skills/                # workspace-local SKILL.md files (optional)
└── .skope/                # skope internals — git-ignored
    ├── sessions/
    │   ├── 2026-05-24-143012-bright-fox/
    │   │   ├── journal.jsonl
    │   │   ├── plan.md
    │   │   └── snapshots/<step_id>/   # per-step file snapshots
    │   └── 2026-05-24-160155-quiet-river/
    │       └── journal.jsonl
    └── daemon/
        ├── permissions.json   # persisted permission rules
        ├── config.toml        # workspace config
        ├── owner.lock         # lifetime-held daemon ownership lock
        ├── lock               # daemon pid + local endpoints
        └── sock               # UDS for daemon ↔ clients (Unix)
```

Everything under `.skope/` is runtime state and is ignored by git via a single line:

```
/.skope/
```

If a user wants to commit a session to share it, they can copy the relevant `journal.jsonl` out to a versioned location — but the default is "ephemeral state, off the radar."

## Open questions

1. Rich format (versioned, schema'd) vs. naive JSONL — defer. v0 is naive JSONL; if the schema needs versioning we add a `v:` field on every entry.
2. Journal size growth — defer. JSONL is cheap. Real format design comes when we feel pain.
3. Branching/forking the journal — explicitly deferred (see core-ideas.md).
4. Handle-backed large payloads (`values/<handle>`) — deferred until a real writer lands. Sharing-across-sessions question revisits when the first writer appears.
