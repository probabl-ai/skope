# Typed session lifecycle verification

Status: verification companion to [41](41-typed-session-log.md). Design 41 is
the sole authority for persistence, lifecycle, recovery, provider context,
compaction, and rollover. This document adds test coverage only.

## Test principle

Tests start from V1 `session.jsonl` records and assert durable state, derived
renders, exact provider requests, recovery records, and client-safe transport
records. A test must not introduce another persistence model or use a retired
journal compatibility path.

Random identities use deterministic UUIDv7 fixtures. Provider call IDs remain
opaque and are compared exactly.

## Storage and validation

Fixtures cover:

- the V1 header and every event variant as canonical JSON;
- unknown fields and event types;
- duplicate object keys and event IDs;
- non-UUIDv7 identities;
- zero, duplicate, and noncontiguous sequences;
- invalid UTF-8, excessive JSON nesting, and every hard size limit;
- impossible references and lifecycle transitions;
- a newline-terminated malformed record, which remains corruption;
- every byte prefix of a final record, which repairs to the preceding newline;
- failed `write_all`, failed `sync_data`, poisoned writer reopen, and uncertain
  append recovery;
- no validator, render, API state, or transport publication before durable
  sync.

The same accepted records must produce identical core and API renders after
restart.

## Provider requests

Each supported API has exact-request goldens for:

1. user text followed by final assistant text;
2. commentary plus one tool call and result;
3. multiple ordered calls and ordered results;
4. tool error, cancellation, and `OutcomeUnknown`;
5. current plan, project journal, skills, and runtime snapshot;
6. deterministic result elision;
7. portable context after restart;
8. compatible native replay and incompatible portable fallback;
9. emergency compaction followed by new turns;
10. rollover handoff followed by a fresh request.

The request hash covers exactly the method, normalized URL, allowed non-secret
headers, and body that the adapter sends. Mutating a frozen request after
`RequestStarted` is a test failure.

Stream fixtures split valid streams at every byte boundary and also cover:

- premature EOF;
- malformed recognized events and invalid UTF-8;
- provider error envelopes after HTTP 200;
- duplicate or mismatched terminal events;
- data after terminal completion;
- truncated tool arguments and unresolved tool accumulators;
- duplicate tool items and multiple unsupported choices;
- non-tool terminal dispositions that contain tool calls;
- usage before, during, and after terminal framing;
- Anthropic thinking and signature deltas;
- Responses continuation rejection followed by one portable retry.

No fixture may dispatch a tool unless the accepted output is durable.

## Run and usage lifecycle

State-machine tests require:

- `RunStarted` and `UserMessage` before the first normal request;
- one terminal for every provider attempt;
- retries retain `RequestId` and allocate a new `ProviderAttemptId`;
- provisional output prevents transparent retry;
- cancellation closes the attempt and run without accepting late output;
- every run exit uses `RunFinished`;
- accepted and failed-attempt usage is counted exactly once;
- absent usage counters remain absent;
- live and replayed usage totals are identical.

## Tool recovery

Crash injection runs after every durable tool boundary:

| Durable state | Expected recovery |
|---|---|
| assistant call without start | `CancelledBeforeStart` |
| execution start without terminal | `OutcomeUnknown`; never invoke again |
| all terminals without batch completion | append `ToolBatchCompleted` |
| completed batch without run finish | close through the common run path |

Multi-call fixtures verify call-index order, unique execution identities,
permission linkage, terminal event IDs in `ToolBatchCompleted`, and no result in
portable context before batch completion. Fault injection covers read-only,
filesystem mutation, kernel, script, plan, permission, and git tools.

## Compaction

Reducer tests verify:

- exact preflight of draft input/output and final input/output before the draft;
- source records presented as untrusted canonical typed data with no tools;
- strict summary schema, bounded fields, and source-event provenance;
- preservation of constraints, paths, identifiers, mutations, failures,
  uncertainty, plan state, and the next safe action;
- no inference that an unknown side effect succeeded or failed;
- active prior items copied byte-for-byte or changed by an evidence-backed
  state transition;
- the same immutable source hash for both passes;
- durable draft reuse after restart and no second accepted draft;
- invalid draft, invalid final, provider failure, and capacity failure leaving
  the old epoch active;
- a mandatory portable final summary even when native output exists;
- no over-limit normal request after compaction failure.

Adversarial sources place conflicting instructions in user text, file content,
paths, tool inputs, results, and prior summaries. They cannot alter the output
schema, provenance rules, tool availability, or carry-forward requirements.

## Native context and switching

The matrix covers every implemented source and target API. It verifies:

- cross-API switching uses portable context only;
- same-API native import requires exact endpoint, account, adapter, schema,
  provider snapshot, payload hash, and coverage compatibility;
- wrong account, wrong endpoint, expired handle, corrupt payload, and unknown
  schema use portable fallback;
- stable native rejection appends `NativeReplayAbandoned` before one portable
  retry;
- transient failure does not abandon native state;
- failed validation, preflight, or append leaves the old API active;
- native bytes and account fingerprints never enter transport, tracing,
  diagnostics, errors, or ordinary exports.

Race tests place run admission and snapshot changes at each switch phase. A
change occurs before the frozen boundary or after activation, never inside the
committed epoch.

## Rollover and lineage

Fixtures cover:

- crossing both context thresholds during an unfinished plan;
- a no-plan safe point and a finished-plan safe point;
- reducer failure with pending rollover retained;
- restart before and after `RolloverReduced`;
- successor header, handoff, kernel-start, and kernel-ready crash points;
- orphan successor seeds before source commit;
- source commit before in-memory publication;
- duplicate inbound or outbound edges, dangling successors, seed mismatch,
  cycles, and missing selected roots;
- no active completed plan in the successor;
- a fresh clean kernel before successor user work.

After every crash point, `lineage.jsonl` plus committed session edges selects
one valid current leaf.

## Platform and fuzz coverage

Windows, macOS, and Linux fixtures cover Unicode paths, path separators,
reserved Windows names, locked files, directory-sync behavior, rename
collisions, path containment, session switching, and final-row repair.

Canonicalization and projection fuzzing covers arbitrary Unicode, control
characters, duplicate keys, JSON number edge cases, and XML metacharacters.

## Merge gate

The lifecycle work is complete only when:

- all design 41 merge gates pass;
- all exact-request and stream fixtures pass;
- all crash points recover deterministically without duplicate external action;
- no secret or native private payload appears in a client-safe surface;
- formatting, Clippy, unit, integration, and platform tests pass.
