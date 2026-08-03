# Providers

Status: provider-specific companion to
[41](41-typed-session-log.md). Design 41 is authoritative for durable requests,
attempts, usage, context, native replay, and tool dispatch. Provider selection,
login, and configuration are defined by
[27](27-first-run-and-provider-setup.md); authentication storage is defined by
[21](21-provider-auth.md).

## Supported APIs

| Configuration | API |
|---|---|
| Anthropic API | Messages |
| Public OpenAI API | Chat Completions |
| OpenAI Subscription | Codex Responses |
| Custom OpenAI-compatible endpoint | Chat Completions |
| Custom Anthropic-compatible endpoint | Messages |

One API is active for a session context epoch. An idle provider or model switch
uses the transaction in design 41; there is no mid-request or mid-tool switch.

## Adapter boundary

The common layer supplies an owned provider-neutral input and receives either
one accepted output or one classified attempt failure. Each adapter owns wire
translation, strict terminal validation, usage extraction, and compatible
native replay. It does not decide durable conversation history.

Tool definitions retain the same JSON Schema across APIs. Provider tool-call
IDs are opaque and remain unchanged through their matching results.
OpenAI-compatible endpoints may receive the durable run ID in the standard
`user` field for correlation, but correctness never depends on remote hidden
state.

## Completion rules

Each API has an explicit successful terminal:

| API | Successful terminal |
|---|---|
| Anthropic Messages | `message_stop` after a valid final `message_delta` |
| Codex Responses | successful `response.completed` |
| Chat Completions | final non-null `finish_reason`, then `[DONE]` |

EOF before that terminal is a failed attempt. Malformed recognized events,
streamed error envelopes, duplicate terminals, data after completion,
incomplete tool arguments, and tool calls under a non-tool terminal also fail
the attempt. Unknown event types may be ignored only when their envelope is
valid and omission cannot change visible meaning.

Adapters parse complete tool arguments only at the provider's block or item
boundary. Provisional output does not become durable context and cannot
dispatch tools.

## Native context

Native continuation such as `previous_response_id`, retained Anthropic
thinking, or encrypted reasoning is optional. An adapter uses it only when
design 41's provider snapshot, account, endpoint, schema, hash, and coverage
checks pass.

Portable context remains complete. A cache miss, expired response ID, provider
retention change, or incompatible model setting can reduce performance but
cannot remove logical history. Stable native rejection follows design 41's
durable abandonment and one portable retry; transient transport failure does
not abandon native state.

## Errors and privacy

HTTP and stream errors map to stable transient, permanent, rate-limited,
cancelled, native-rejected, or interrupted classifications. Provider response
bodies and unsanitized exception text are not durable error payloads.

Credentials, authorization headers, account fingerprints, request bodies, and
native private payloads never enter client transport or tracing. Diagnostics use
bounded classifications, IDs, hashes, counts, and stable fallback reasons.
