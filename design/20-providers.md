# Providers

> Provider names, Probabl/custom profiles, and login behavior are superseded
> by [27](27-first-run-and-provider-setup.md). The current public OpenAI API
> implementation uses Chat Completions; OpenAI Subscription uses the Codex
> Responses backend.

Skope talks to one LLM provider per daemon. Anthropic shipped first; this
note adds OpenAI as a second provider and defines how the daemon picks
between them. The `Provider` trait (`agent::provider`) already keeps the
rest of the agent decoupled — `Message`, `ToolSpec`, and `ProviderEvent`
are the provider-neutral currency; each impl translates to and from its
own wire shape internally.

Auth (API key vs ChatGPT-subscription OAuth) is a separate concern —
see [21-provider-auth](21-provider-auth.md).

## Selection

A daemon serves exactly one provider, chosen at startup:

1. **`--provider {anthropic|openai}`** — explicit, wins if present.
2. **Inferred from `--model`** when `--provider` is absent:
   - `claude-*` → anthropic
   - `gpt-*`, `o1*`, `o3*`, `o4*`, `codex-*` → openai
   - anything else → error (ask the user to pass `--provider`).

The TUI forwards `--provider` when it auto-spawns a daemon, alongside the
existing `--model` / `--autonomy` forwarding (`tui::spawn::SpawnOptions`).

Why a flag plus inference rather than auto-detecting from whichever API
key happens to be set: a workspace may have both keys exported, and
silent selection by env-var presence is a footgun. The model name is the
thing the user actually chose; the flag is the explicit override.

There is **no config file** for this in v0. Provider and model are CLI +
env only, same as before. A `daemon/config.toml` is referenced elsewhere
in the design tree but remains deferred.

## The OpenAI provider

`OpenAiProvider` targets the **Responses API** (`POST /v1/responses`),
not Chat Completions. Responses is the surface OpenAI's own
ChatGPT-subscription / Codex flows use and the one that exposes reasoning
models cleanly; the streaming event model is richer but maps onto our
three `ProviderEvent`s without loss.

### Request shape

| Concept | Anthropic (`/v1/messages`) | OpenAI Responses (`/v1/responses`) |
|---|---|---|
| Auth header | `x-api-key` + `anthropic-version` | `Authorization: Bearer <token>` |
| System prompt | top-level `system` string | top-level `instructions` string |
| Conversation | `messages: [{role, content[]}]` | `input: [items]` |
| Tools | `[{name, description, input_schema}]` | `[{type:"function", name, description, parameters}]` |
| Tool result | content block `tool_result` | input item `function_call_output` |
| Streaming | `stream: true`, SSE | `stream: true`, SSE |

The tool `parameters` payload is the same JSON Schema we already generate
with `schemars` for `ToolSpec::input_schema` — only the envelope differs.

### Translating `Message` / `MessageBlock`

`OpenAiProvider::stream` converts the internal conversation into
Responses `input` items:

- `Role::User` text → an input message item with `role: "user"`.
- `Role::Assistant` text → `role: "assistant"`.
- `MessageBlock::ToolUse { id, name, input }` → a `function_call` item
  carrying `call_id`, `name`, and stringified `arguments`.
- `MessageBlock::ToolResult { tool_use_id, content, is_error }` → a
  `function_call_output` item keyed by `call_id`.

The system prompt is passed via `instructions`; the
`ensure_user_first` / `ensure_user_last` shaping in `agent::run` was
written for Anthropic's strict alternation but is benign here, so it
stays unchanged.

### Streaming events

The Responses SSE stream is parsed and folded into our three events:

| Responses event | `ProviderEvent` |
|---|---|
| `response.output_text.delta` | `TextDelta { delta }` |
| `response.function_call_arguments.delta` | accumulate per `call_id` |
| `response.output_item.done` (a `function_call`) | `ToolUse { id, name, input }` |
| `response.completed` | `Done { stop_reason, input_tokens, output_tokens }` |
| `[DONE]` sentinel | end of stream (fallback `Done`) |

`stop_reason` stays a free-form string downstream (the UI and telemetry
treat it opaquely), so OpenAI's status/`finish_reason` values flow
through unchanged — mirroring how Anthropic's `stop_reason` already does.

Usage tokens come from the `response.completed` event. Cancellation is
the same contract as Anthropic: the impl observes a closed `events`
channel and returns `ProviderError::Cancelled`.

### Validation

`OpenAiProvider::validate()` honours the same contract as
[19-provider-validation](19-provider-validation.md): a single cheap,
timeout-bounded probe that confirms the credential and model id. A
`Permanent` error disables the agent for the session; a `Transient` one
keeps it configured with a warning. Error classification mirrors
`classify_http_status` (5xx / 429 → `Transient`, else `Permanent`).

## What we deliberately do not do (yet)

- No third provider, no local/offline backend.
- No per-request provider switching; the daemon is single-provider for
  its lifetime.
- No Chat Completions fallback. If a deployment needs an
  OpenAI-compatible third-party server, that is a separate follow-up
  (it would target `/v1/chat/completions`, a different translation).
- No model auto-discovery or "did you mean" suggestions on a bad model
  id — same stance as the Anthropic probe.

## Open questions

1. **Reasoning-model knobs.** Responses exposes `reasoning.effort` and
   verbosity controls. Surface them as flags, or hardcode sane defaults?
   (Lean: defaults for v0; add flags when a user asks.)
2. **Chat Completions compatibility mode.** Worth a `--openai-api
   {responses|chat}` switch for third-party servers? (Lean: defer until
   someone needs it.)
