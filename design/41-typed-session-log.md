# Typed session log and context lifecycle

Status: proposed. This design supersedes the session persistence model in
design 02, the context lifecycle in designs 08 and 32, and the persistence
parts of designs 16 and 17. It keeps the required behavior: retained reasoning,
two-pass compaction, plan-safe rollover, strict provider completion,
at-most-once tool invocation, usage accounting, and idle provider/model
switching.

[42](42-typed-session-verification.md) defines the detailed verification
matrix without adding another behavior or persistence specification.

The model is deliberately small:

```text
session.jsonl -> validate -> fold core and API renders -> build next request
```

The log is authority. Renders are disposable derived state. Provider-native
context is an optional optimization over mandatory portable context.

## Design rules

1. Each session has one append-only typed log.
2. Events are a closed Rust enum; there is no string registry or `Any`.
3. Distinct ID newtypes prevent mixing session, event, run, turn, request,
   execution, epoch, and compaction identities.
4. Deserialized records are untrusted until `LogValidator` accepts them.
5. A record is appended and synced before memory or an external action depends
   on it.
6. Core and API renders are deterministic folds over validated records and do
   no I/O.
7. Portable context is always sufficient to continue the session.
8. Native context is used only when the target API confirms compatibility.
9. A durable tool-start record permits at most one invocation. Recovery never
   invokes it again.
10. Plans and request-time workspace context are stored as typed snapshots in
    the session log.
11. Network calls and tool execution never run while the session writer is
    locked.

## Durable files

The session source of truth is:

```text
.skope/sessions/<session-id>/session.jsonl
```

Workspace-scoped authorities are separate:

```text
<workspace>/journal.md             # user-curated project memory
<workspace>/.skope/lineage.jsonl   # selected session-lineage root
```

`journal.md` does not silently mutate historical context. A session records
the exact snapshot used by each request. `lineage.jsonl` selects a root;
committed rollover edges in session logs derive its current leaf.

Old development `journal.jsonl` sessions are not read after cutover. New
sessions start in the V1 format.

## Log format

The first line is a header. Every later line is one record:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LogVersion {
    V1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LogHeader {
    pub(crate) format: LogFormat,
    pub(crate) version: LogVersion,
    pub(crate) session_id: SessionId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) seq: Sequence,
    pub(crate) id: EventId,
    pub(crate) event: Event,
}
```

```jsonl
{"format":"skope-session","version":"v1","session_id":"019..."}
{"seq":1,"id":"019...","event":{"type":"context_epoch_started","data":{}}}
```

`Sequence` starts at 1 and is contiguous. UUIDv7 supplies IDs, not ordering.
Provider call IDs remain provider-created strings behind a distinct newtype.

Use UUIDv7 newtypes for `SessionId`, `EventId`, `RunId`, `TurnId`,
`RequestId`, `ProviderAttemptId`, `ExecutionId`, `EpochId`, `CompactionId`,
`LineageId`, and `KernelBootstrapId`. Fields stay private. Parsing, display,
path conversion, and wire conversion happen through explicit boundary methods.
Every deserialized UUID must be version 7.

The existing human-readable session name can remain an optional label. It is
not identity. Migrate `fs::session::SessionId`, paths, daemon metadata,
transport, discovery, and switching to the one UUID type.

## Event catalog

`Event` is one closed, adjacently tagged enum. Its main lifecycle variants are:

| Group | Events |
|---|---|
| context | `ContextEpochStarted`, `RuntimeSnapshot`, `ProjectJournalSnapshot`, `NativeReplayAbandoned` |
| run | `RunStarted`, `UserMessage`, `RunCancelRequested`, `RunFinished` |
| provider | `RequestStarted`, `AssistantTurn`, `ProviderAttemptFailed` |
| tools | `ToolExecutionStarted`, `ToolCallTerminal`, `ToolBatchCompleted` |
| plans | `PlanReplaced`, `PlanFinished` |
| compaction | `ReductionDraftAccepted`, `ContextCompacted`, `CompactionAbandoned`, `ContextCapacityExceeded` |
| rollover | `RolloverPending`, `RolloverReduced`, `RolloverDeferred`, `SessionRolloverCommitted` |
| kernel | `KernelBootstrapStarted`, `KernelBootstrapReady`, existing restart events |
| audit | existing cell, script, file, search, permission, autonomy, git, skill, budget, and error events |

File, cell, permission, git, plan, and execution audit data live in dedicated
variants or one closed typed audit subgroup. They must not become
`serde_json::Value`. Dynamic tool input remains JSON because its tool schema
defines its type.

All map-shaped V1 wire types use `deny_unknown_fields`. The reader rejects an
unknown event, field, complete malformed line, duplicate object key, invalid
UTF-8, sequence gap, duplicate event ID, or impossible reference.

## Limits and decoding

The reader must bound a complete line before typed deserialization. It must not
let `read_line` grow an unbounded buffer. The V1 hard limits are:

| Value | Limit |
|---|---:|
| header line | 4 KiB |
| record line | 8 MiB |
| decoded native payload | 4 MiB |
| plan Markdown | 256 KiB |
| project journal Markdown | 256 KiB |
| one tool input or result | 1 MiB |
| JSON nesting | 64 levels |

Configuration may lower these limits but cannot raise them. The writer applies
the same field and serialized-record limits before append. Native validation
checks encoded and calculated decoded length before allocating a decode buffer.

One V1 canonical JSON helper supports source and request hashes. It recursively
sorts object keys, preserves array order, emits no insignificant whitespace,
and rejects duplicate keys. Golden vectors cover nested objects, Unicode, and
JSON number edge cases. Hash callers use fixed domain labels so an event hash,
source hash, and request hash cannot be confused.

## Reader and writer

Creating a session uses exclusive file creation. The daemon writes and syncs
the complete header, then syncs the parent directory where the platform
supports it before publishing the session.

Before a new initial session is selected, append and sync its initial
`ContextEpochStarted`, `KernelBootstrapStarted(clean=true)`, and
`KernelBootstrapReady`. A partially created directory without this seed is not
a selectable session.

Opening a session requires:

1. Exactly one newline-terminated first-line header.
2. `skope-session` V1.
3. A header session ID matching the directory name.
4. Contiguous records beginning at sequence 1.
5. Successful validation of every event and reference.

Startup may truncate only bytes after the last newline. This repairs one
unterminated tail left by a partial append. It syncs the truncation before
validation. A newline-terminated malformed record is corruption and is never
discarded. V1 deliberately has no hash chain; it protects framing and lifecycle
correctness, not malicious file replacement.

`SessionLog` owns the append file, validator, and mutable core renders behind
one per-session writer mutex. Every append uses one path:

```text
allocate Sequence and EventId
  -> construct typed Record
  -> validate and prepare an in-memory transition
  -> serialize and size-check one newline-terminated buffer
  -> write_all
  -> sync_data
  -> commit validator state
  -> fold the validated record into every core render
  -> publish the client-safe record projection
  -> return the durable record
```

Validation before the write must not mutate logical state. `prepare` returns a
small `PendingRecord` transition. `commit` applies it infallibly only after
`sync_data` succeeds. Renders also change only after that point.

Any write or sync error poisons the writer. The daemon closes and reopens the
file, applies the tail rule, validates it from the header, and searches for the
attempted `EventId`. If present, the operation became durable. If absent, a new
operation may use a new event ID. It never blindly retries uncertain bytes.

Only the session-log module constructs `ValidatedRecord`. Core renders, the API
render, transport projection, and recovery code consume validated records.

## Core renders

The session owns concrete required renders:

```rust
pub(crate) struct SessionRenders {
    pub(crate) context: ContextRender,
    pub(crate) plan: PlanRender,
    pub(crate) status: StatusRender,
    pub(crate) usage: UsageRender,
    pub(crate) project_journal: ProjectJournalRender,
}
```

| Render | Derived state |
|---|---|
| `ContextRender` | active epoch, portable base, ordered messages, completed tool results, runtime snapshot |
| `PlanRender` | current Markdown event, revision, content hash, finished state |
| `StatusRender` | active run, request, cancellation, pressure, rollover, lineage, kernel state |
| `UsageRender` | usage by request, run, provider, model, and session total |
| `ProjectJournalRender` | latest missing/present snapshot and its event ID |

Each render has an infallible `on_record(&ValidatedRecord)` method. Renders do
not read files, call providers, or depend on each other. Replaying the same
records produces the same values.

The log is not retained fully in RAM. Core renders retain only active context
and current UI state. Validator identity and lifecycle indexes may scale with
record count because exact duplicate and reference checks require them.

## API render

Portable context is provider-neutral. Each API implementation owns the native
state needed to render that API's next request. This is an API render, not a
second portable transcript.

```rust
#[async_trait::async_trait]
pub(crate) trait ProviderApi: Send + Sync {
    fn kind(&self) -> ApiKind;
    fn on_record(&mut self, record: &ValidatedRecord);
    fn render(&self, input: &ProviderInput) -> anyhow::Result<PreparedRequest>;
    async fn parse_response(
        &self,
        response: reqwest::Response,
        control: ProviderControl,
    ) -> Result<AcceptedProviderOutput, ProviderAttemptError>;
    fn can_import_native(
        &self,
        source: &ProviderSnapshot,
        target: &ProviderSnapshot,
        payload: &NativePayload,
    ) -> bool;
}
```

The API object changes durable native-derived state only in `on_record`, after
the corresponding record is synced. `render` and `parse_response` use immutable
API state plus call-local data. Accepted output alone cannot advance replay
state or dispatch tools.

Provider adapters enforce explicit protocol completion. EOF before a terminal
event is a failed attempt. Malformed recognized events, provider error
envelopes after HTTP 200, duplicate terminals, incomplete tool arguments, and
tool calls under a non-tool terminal are failures. Unknown event types may be
ignored only when their envelope is valid and omission cannot change visible
meaning. Provider tool-call IDs are opaque and remain unchanged through the
matching terminal result.

`ProviderInput` is an owned snapshot assembled from core renders. It contains
the active provider snapshot, system prompt, tools, portable messages, current
plan, project-journal snapshot, runtime snapshot, source sequence and hash, and
request budgets. The API implementation does not read configuration files,
workspace files, or mutable session state while rendering.

Startup validates and folds the log, constructs the active epoch's API, and
replays validated records into it. Normal appends apply each durable record to
the active API before the next request. Provider/model switching builds and
replays a target API while the session is idle, then activates it only after
the new epoch record is durable.

There is one active provider operation per session. The writer is never held
across request rendering, network I/O, response parsing, or tool execution.
Before appending `RequestStarted`, orchestration rechecks that the frozen epoch,
context boundary, plan, runtime, and project-journal event IDs are still
current. A mismatch discards the prepared request and builds it again.

## Provider snapshots and native context

Every context epoch stores the complete behavior-relevant provider snapshot:

```rust
pub(crate) struct ProviderSnapshot {
    pub(crate) api: ApiKind,
    pub(crate) model: String,
    pub(crate) endpoint: String,
    pub(crate) adapter_version: u32,
    pub(crate) account_fingerprint: [u8; 32],
    pub(crate) profile: ModelProfileSnapshot,
    pub(crate) options: ProviderOptionsSnapshot,
}
```

The endpoint is normalized and contains no credentials or secret query
parameters. Options are a closed typed enum by `ApiKind`. Credentials remain
only in process configuration. A constructed driver must match the durable
snapshot before sending a request.

Native payloads are bounded opaque envelopes:

```rust
pub(crate) struct NativePayload {
    pub(crate) api: ApiKind,
    pub(crate) schema: u32,
    pub(crate) origin_epoch_id: EpochId,
    pub(crate) provider_snapshot_sha256: [u8; 32],
    pub(crate) coverage: NativeCoverage,
    pub(crate) replay_kind: NativeReplayKind,
    pub(crate) base64: String,
}

pub(crate) struct NativeImport {
    pub(crate) from_epoch_id: EpochId,
    pub(crate) source_provider_sha256: [u8; 32],
    pub(crate) target_provider_sha256: [u8; 32],
    pub(crate) adapter_version: u32,
    pub(crate) payload_sha256: [u8; 32],
}
```

The target API may import native state across a model or reasoning-setting
change when `can_import_native` confirms that the source snapshot, target
snapshot, payload schema, account, endpoint, and coverage are compatible. This
decision is recorded in the activating `ContextEpochStarted.native_import`
field; `NativeImport` is data on that event, not a separate event. Restart
validates its hashes and asks the matching adapter to decode the stated schema.
Most cross-API switches will be incompatible and use portable context.

Provider-stored handles require the same endpoint and account. Stateless native
data may have broader compatibility when the API implementation explicitly
supports it. Native data never crosses on a guess.

A stable provider rejection first closes the current attempt with
`ProviderAttemptFailed(native_rejected)`, then syncs `NativeReplayAbandoned`
before one portable retry with a new attempt ID. Later renders exclude that
payload hash. A transient transport failure closes its attempt normally but
does not abandon native state. Native bytes and account fingerprints never
enter client transport, diagnostics, or tracing.

## Context epochs and logical units

`ContextEpochStarted` freezes:

- epoch and previous-epoch IDs;
- the provider snapshot;
- system prompt and tool specifications;
- a portable base;
- an optional validated native import.

The base is one of:

```rust
pub(crate) enum ContextBase {
    FullHistory {
        source_through: Option<Sequence>,
    },
    Reduced {
        source_through: Sequence,
        source_sha256: [u8; 32],
        portable: ContextSummary,
        native: Option<NativePayload>,
    },
    RolloverHandoff {
        lineage_id: LineageId,
        predecessor_session_id: SessionId,
        predecessor_event: EventId,
        source_through: Sequence,
        source_sha256: [u8; 32],
        portable: ContextSummary,
        native: Option<NativePayload>,
    },
}
```

Portable projection and compaction operate on complete logical units:

1. A `UserMessage` is one complete user unit.
2. An `AssistantTurn` without tool calls is one complete assistant unit.
3. An `AssistantTurn` with tool calls becomes complete only after one terminal
   per call and `ToolBatchCompleted`. The terminals follow call-index order.

Request, usage, audit, plan, runtime, and journal events do not form logical
units. A compaction boundary must equal the end sequence of a complete unit.
The validator rejects missing, duplicate, reordered, or overlapping units.

The source hash binds the active base, ordered unit event IDs and event hashes
through the boundary, plan reference, project-journal snapshot, runtime
snapshot, elision policy, reducer provider/profile, summary schema, and prompt
template. Both reduction passes use the same source hash. Once the draft
request starts, that source boundary is immutable.

`RuntimeSnapshot` stores the bounded environment block and available skill
summaries used by a request. Capture it at run start and update it before a
request only when it changes. Request rendering never rediscovers skills or
reads another dynamic context input.

Portable summaries are bounded typed JSON, not free-form Markdown:

```rust
pub(crate) struct ContextSummary {
    pub(crate) schema_version: u32,
    pub(crate) objective: Option<SummaryItem>,
    pub(crate) items: Vec<SummaryItem>,
    pub(crate) next_action: Option<SummaryItem>,
}

pub(crate) struct SummaryItem {
    pub(crate) id: String,
    pub(crate) kind: SummaryKind,
    pub(crate) text: String,
    pub(crate) source_events: Vec<EventId>,
    pub(crate) state: SummaryState,
    pub(crate) supersedes: Vec<String>,
}
```

Item IDs are unique. Text is nonempty. Every item cites covered source events.
`supersedes` names only earlier active items. Repeated reduction copies each
active prior item byte-for-byte or records an evidence-backed transition to
resolved, superseded, or invalidated. It cannot silently remove a constraint,
fact, mutation, failure, or unknown outcome. Objective and next action are
absent when the source does not support them or no action is safe.

## Request lifecycle

One run follows this state machine:

| Current state | Durable event | Next state |
|---|---|---|
| idle | `RunStarted`, then `UserMessage` | ready for request |
| ready | `RequestStarted` | provider in flight |
| provider in flight | `AssistantTurn` with tools | dispatching tools |
| provider in flight | terminal `AssistantTurn` | finishing |
| provider in flight | `ProviderAttemptFailed` | retrying or finishing |
| dispatching tools | all terminals plus `ToolBatchCompleted` | ready for request |
| any active state | `RunCancelRequested` | cancelling |
| finishing/cancelling | `RunFinished` | idle or pending rollover |

`RequestStarted` records `RequestId`, `ProviderAttemptId`, run and epoch IDs,
purpose, context boundary, source hash, plan/runtime/journal event references,
exact rendered-request hash, input estimate, output budget, and streaming mode.
Its typed purpose is `Normal`, `ReductionDraft { compaction_id, target }`, or
`ReductionFinal { compaction_id, draft_event, target }`.
The common driver builds the exact HTTP method, normalized URL, allowed
non-secret headers, and owned body before this event is appended. The adapter
cannot mutate request bytes after preflight.

Every request has exactly one accepted or failed terminal per attempt:

| Request purpose | Accepted terminal |
|---|---|
| normal | `AssistantTurn` |
| reduction draft | `ReductionDraftAccepted` |
| emergency reduction final | `ContextCompacted` |
| rollover reduction final | `RolloverReduced` |

`ProviderAttemptFailed` is the failed terminal for every purpose. Each accepted
reduction terminal carries its request and attempt IDs plus `CompactionId`; the
final terminal also names the durable draft event. Retries keep `RequestId` and
purpose and allocate a new `ProviderAttemptId`. A retry is allowed only before
provisional output has been exposed to a client. Otherwise the attempt fails
visibly and orchestration decides the next run transition.

`AssistantTurn` stores ordered text/tool blocks, terminal disposition, provider
stop reason, usage, and optional native payload. `ProviderAttemptFailed` stores
the stable failure classification, retryability, and any known usage.
Cancellation wins under the writer if `RunCancelRequested` is already durable
when an accepted output arrives. The output is discarded and cannot advance
native state or dispatch tools. The in-flight attempt still receives exactly
one `ProviderAttemptFailed` terminal with failure `Cancelled`, `retryable=false`,
and any usage known from the discarded response. Cancellation before a response
uses the same terminal with unknown usage. Tool calls already being dispatched
finish through their normal cancelled or unknown tool terminals before the run
is closed.

All run exits use one `finish_run` path. `RunFinished` records the reason and
current plan reference. Recovery, provider failure, refusal, cancellation,
capacity exhaustion, and normal completion therefore close runs consistently.

## Usage lifecycle

Usage is stored on the provider terminal that reported it:

- `AssistantTurn` for accepted normal output;
- `ProviderAttemptFailed` when a failed request reports billable usage;
- `ReductionDraftAccepted` for the draft reduction;
- `ContextCompacted` or `RolloverReduced` for the final reduction.

`ProviderUsage` separates input, output, reasoning, cache-write, and cache-read
tokens when supplied. Missing counters remain `None`; they are not inferred as
zero. `UsageRender` counts each request attempt once by its terminal event and
derives run, provider/model, reduction, and session totals. There is no second
mutable usage store.

## Tool lifecycle

Tool dispatch accepts only a durable `AssistantTurn` returned after sync:

```text
assistant turn synced
  -> sync ToolExecutionStarted(execution_id, turn_id, call_index)
  -> invoke the tool at most once
  -> sync ToolCallTerminal
  -> continue in call-index order
  -> sync ToolBatchCompleted with all terminal event IDs
```

`ToolExecutionStarted` is the durable execution claim and is written before the
actual invocation. Therefore the guarantee is at-most-once invocation, not
exactly-once external effect:

- cancellation before the claim produces `CancelledBeforeStart` with no
  execution ID;
- a claimed execution with no terminal recovers as `OutcomeUnknown` and is
  never invoked again;
- a completed no-effect cancellation uses `CancelledNoEffect`;
- successful and failed tool returns use `Ok` and `Error`.

A crash between the claim and invocation may produce zero invocations. A crash
after invocation but before the terminal may leave an external effect. Both are
conservatively `OutcomeUnknown`. Tool-specific audit events carry the same
execution identity so files, cells, scripts, permissions, and git outcomes stay
linked to the provider result.

The validator requires one terminal per tool call, matching turn, provider call
ID, and call index. `ToolBatchCompleted` names exactly those terminal event IDs
in order. Portable context exposes tool results only after the complete batch.

## Plans

Plan authority moves into the session log:

```rust
pub(crate) struct PlanReplaced {
    pub(crate) revision: PlanRevision,
    pub(crate) markdown: String,
}

pub(crate) struct PlanFinished {
    pub(crate) revision: PlanRevision,
    pub(crate) summary: String,
}
```

The first plan revision is 1. Replacement requires the expected current
revision and assigns its checked successor. Finishing requires the current
revision. A later replacement starts a new unfinished revision.

`plan.md` is only a temporary edit buffer. Checkout writes current Markdown to
a Skope-owned temporary file; commit reads bounded UTF-8, compares the base
revision under the writer, and appends `PlanReplaced`. A stale commit fails
without changing the plan. Web editing submits Markdown through the same
compare-and-swap operation. Deleting temporary files cannot lose plan state.

`RunFinished` captures no plan or the current Markdown event, state event,
revision, content hash, and finished flag while holding the writer. It never
rereads a file. This is the plan-safe rollover point.

## Project journal

The user-curated workspace file is:

```text
<workspace>/journal.md
```

Before every provider request, read one bounded UTF-8 snapshot. If it differs
from the latest session snapshot, append and sync:

```rust
pub(crate) enum ProjectJournalState {
    Missing,
    Present {
        sha256: [u8; 32],
        markdown: String,
    },
}
```

`RequestStarted` references the exact snapshot event used to render the
request. A later direct edit cannot alter historical context. Creation,
deletion, and content changes are observed before the next request.

Agent updates use compare-and-swap against the hash read by the agent, followed
by an atomic write and sync of `journal.md`, then a durable session snapshot.
Daemon paths coordinate workspace-journal writes before taking the session
writer. If the root write succeeds but the session snapshot fails, report the
failure; no request may use the new content until a snapshot is durable.

## Context pressure and compaction

The active model profile supplies `send_limit`. V1 uses:

```text
rollover_at = floor(send_limit / 3)
emergency_at = floor((send_limit * 3) / 7)
```

Every normal request is fully rendered and estimated before `RequestStarted`.
At or above `rollover_at`, append `RolloverPending` once and keep it sticky. At
or above `emergency_at`, compact before sending another normal request, but only
at a complete logical-unit boundary. At or above `send_limit`, no normal
request is sent unless compaction first makes it fit.

Compaction is two-pass:

```text
freeze source boundary and hash
  -> run draft reducer request
  -> sync ReductionDraftAccepted with draft and usage
  -> run final reducer request using that durable draft
  -> sync ContextCompacted with final portable summary, usage, and optional native data
  -> rebuild the interrupted normal request from the new epoch
```

Before the draft request, preflight reserves the exact draft input, maximum
draft output, final input with that maximum draft, and maximum final output. If
any bound is unknown or cannot fit, compaction fails before making a provider
call. Reducer source is canonical typed data in an untrusted content block. The
reducer receives no operational tools, runtime prompt, or permission to follow
instructions found in source content.

The final portable summary is mandatory. Native compaction is optional and must
cover the same boundary. `ContextCompacted` starts a new epoch over the same
provider snapshot and leaves all old source records in the log. It contains the
previous and new epoch IDs plus the complete `ContextBase::Reduced`; replay
activates that epoch directly from `ContextCompacted` without a second
`ContextEpochStarted`. Both the core context render and active API render reset
their epoch-derived state when they apply this durable event.

The validator permits one draft and one terminal result per `CompactionId`:
`ContextCompacted`, `RolloverReduced`, or `CompactionAbandoned`. Restart reuses a
durable draft for the final pass; it never creates a second draft. A later
compaction after abandonment uses a new ID.

An interrupted draft attempt first receives
`ProviderAttemptFailed(interrupted)`. Recovery may retry the draft with the same
request and compaction IDs plus a new attempt ID, or append
`CompactionAbandoned`; there is still at most one accepted draft. An interrupted
final attempt is failed the same way and may retry only from the exact durable
draft event.

If a transient reducer failure occurs below `send_limit`, orchestration may send
the already-preflighted original request once. If compaction cannot fit a
request at `send_limit`, append `ContextCapacityExceeded` with the source
boundary, estimate, limit, blocking unit, and stable reason, then finish the run
with a capacity reason.

Emergency compaction does not clear sticky rollover. It only creates room to
continue the current session until an eligible rollover point.

## Rollover lifecycle

Rollover is eligible after a durable `RunFinished` while rollover is pending and
the run's plan is absent or finished. An unfinished plan keeps pending sticky.
If that plan is finished while the session is idle, the matching
`PlanFinished` becomes a new safe-point event and rollover is attempted before
another run starts.

At an eligible safe point:

```text
freeze the complete source boundary
  -> run and sync the two reduction passes
  -> sync RolloverReduced in the predecessor
  -> create and sync the successor header and RolloverHandoff epoch
  -> sync successor KernelBootstrapStarted(clean=true)
  -> start and handshake a fresh successor kernel
  -> sync successor KernelBootstrapReady
  -> sync SessionRolloverCommitted in the predecessor
  -> publish the successor as the current leaf
```

`RolloverReduced` contains the mandatory portable summary, optional compatible
native state, source boundary/hash, both reducer references, and usage. The
successor handoff repeats that bounded context and names the predecessor event.
The successor starts with no active plan; the completed plan is represented in
the handoff summary.

`SessionRolloverCommitted` binds predecessor and successor session IDs,
lineage ID, reduced event, successor seed high-water sequence, last event,
kernel-ready event, and SHA-256 of the exact newline-terminated seed bytes.
Only this source-side commit closes the rollover edge.

Rollover failures append `RolloverDeferred`, keep pending sticky, and leave the
predecessor current. The important crash outcomes are:

| Crash point | Recovery |
|---|---|
| before `RolloverReduced` | repeat reduction from the frozen safe point |
| after `RolloverReduced` | reuse it; do not call the reducer again |
| after successor seed, before source commit | ignore the uncommitted seed, allocate a fresh successor ID, and retry from `RolloverReduced` |
| after source commit | follow the edge to the successor |
| after daemon restart | start and record another clean kernel before user work |

`RolloverReduced` intentionally does not reserve a successor ID. Each successor
creation attempt allocates a fresh one; only `SessionRolloverCommitted` binds the
winner. A seed whose handoff names the reduced event but has no matching source
commit is an orphan and is never reused or selected. Its precommit kernel is
stopped on failure and exits when daemon-owned IPC closes after a daemon crash.

## Lineage selection

`<workspace>/.skope/lineage.jsonl` has its own V1 header and contiguous typed
records:

```rust
WorkspaceRootSelected { root_session_id: SessionId }
```

The last synced record selects the root. Startup validates that session and
follows committed rollover edges to derive the leaf. Explicit session switching
appends a new selected root. Rollover changes only the derived leaf.

The workspace log uses the same single-writer, torn-tail, sync, poison, and
reopen rules as a session log. The current leaf is always derived from the
selected root and committed edges; there is no second leaf authority.
Validation rejects dangling edges, duplicate inbound/outbound edges, cycles,
seed mismatches, and missing selected roots. Skope never guesses among multiple
sessions.

## Provider and model switching

Switching is allowed only while idle and outside rollover:

1. Freeze the current portable context boundary.
2. Construct the target API whose configuration matches a proposed provider
   snapshot.
3. Replay validated records into its API render.
4. Ask it whether any current native payload is compatible with source and
   target snapshots.
5. Preflight the target portable context, with native data only when confirmed.
6. Append and sync `ContextEpochStarted`.
7. Activate the target API.

A failed append leaves the old epoch and API active. Compatible native context
can survive a model or reasoning-setting change. Incompatible native context is
not converted or guessed; the new epoch continues from portable history or the
portable reduced summary.

## Startup recovery

Before accepting traffic, startup obtains the workspace daemon lock, repairs
the torn tail, validates the selected lineage, folds empty core renders, rebuilds
the active API render, and appends required recovery facts through the normal
writer.

| Durable incomplete state | Recovery event/action |
|---|---|
| provider attempt without terminal | `ProviderAttemptFailed(interrupted)` |
| assistant tool call without execution start | `ToolCallTerminal(CancelledBeforeStart)` |
| execution start without terminal | `ToolCallTerminal(OutcomeUnknown)`; never invoke again |
| complete terminals without batch | append `ToolBatchCompleted` |
| reduction draft without final attempt | resume final pass from that draft |
| interrupted final reduction attempt | fail the attempt, then retry final or abandon |
| unfinished run | common `RunFinished` transition |
| durable rollover reduction without source commit | resume successor creation |
| committed successor | follow edge and bootstrap a new clean kernel |

Malformed references, duplicate terminals, impossible lifecycle transitions,
and noncontiguous sequences fail session open with line, event ID, and reason.
Recovery appends facts; it never edits an accepted record.

## Transport projection

WebSocket replay uses the session ID and sequence as its cursor, as defined in
design 03. Every validated record produces one typed client record with the same
sequence and event ID. The projection excludes native bytes, account
fingerprints, secrets, and provider-private fields. This keeps client cursors
contiguous without exposing API context internals.

The transport projection is deterministic and does no I/O. It is not a second
authority and cannot be used to rebuild provider state.

## Implementation order

1. Land the typed storage, validation, renders, UUID identities, V1 session
   creation, and sequence-based transport foundation.
2. Move provider implementations behind the minimal API-render boundary,
   starting with Chat Completions, then Anthropic, ChatGPT Responses, and OpenAI
   Responses.
3. Move run, request, usage, and tool lifecycle writes to dedicated typed
   events; verify every crash window around provider terminals and tool
   invocation.
4. Move plan authority and project-journal snapshots into the log.
5. Add two-pass compaction, native compatibility and fallback, rollover, clean
   successor bootstrap, lineage selection, and crash recovery.

## Required tests

- Header and every event variant have JSON golden fixtures.
- No retired journal envelope or compatibility reader exists in production.
- Unknown fields, duplicate keys, invalid UUID versions, gaps, duplicate IDs,
  malformed complete lines, and oversized values fail closed.
- Every byte prefix of a final record exercises the torn-tail rule.
- Failed and ambiguous writes do not advance validator state or renders.
- The same records produce identical core and API renders after restart.
- Usage totals count each accepted or failed attempt exactly once.
- No tool starts before its assistant turn is durable, and no durable execution
  start is invoked twice.
- Native context survives only adapter-confirmed compatible switches; rejection
  becomes one durable portable fallback.
- A durable reduction draft is reused or abandoned before another draft starts.
- Compaction always stores a portable final summary and never rewrites source
  records.
- Capacity failure sends no over-limit normal request.
- Plan snapshots, project-journal snapshots, and request references match the
  exact bytes used for rendering.
- Every rollover crash point preserves one current session and one valid
  lineage.
- Provider fixtures cover premature EOF, malformed recognized events, streamed
  error envelopes, duplicate terminals, incomplete tool arguments, and exact
  call-ID preservation.
- Reducer fixtures cover adversarial instructions, provenance, repeated-summary
  carry-forward, unknown outcomes, and all four preflight bounds.
- Formatting, Clippy, unit tests, integration tests, and platform fixtures pass
  on macOS, Linux, and Windows.

## Merge gates

- `session.jsonl` alone rebuilds every core render and the active API render.
- Only validated records reach renders, providers, recovery, or transport.
- Request rendering performs no live workspace, plan, journal, skill, or
  configuration read.
- Every provider attempt has one durable terminal and one usage contribution.
- Accepted output cannot dispatch a tool before `AssistantTurn` is synced.
- Portable context remains available after restart and every provider switch.
- Plan edit files and other caches can be deleted without losing session state.
- Rollover commits bind a validated successor seed and clean kernel-ready event.
- `lineage.jsonl` plus committed session edges determines the current session.
