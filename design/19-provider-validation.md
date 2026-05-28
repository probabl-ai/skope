# Provider validation

Skope probes the LLM provider's credentials and configured model **once
at daemon startup**, so the user discovers a bad key or a bad model id
in seconds rather than after typing their first prompt and watching
the request hang for minutes.

## Why

Before this feature, `ANTHROPIC_API_KEY` was kept verbatim. If the
value was wrong (or the default model id `claude-opus-4-7` was
mistyped), the user only learned about it when the first `AgentRun`
went out. Until then, the daemon happily claimed `"agent enabled"`.

## The probe

The `Provider` trait gains a `validate()` method that providers can
override; the default impl returns `Ok(())` so non-Anthropic providers
don't need to do anything.

`AnthropicProvider::validate()` issues a single non-streaming POST to
`/v1/messages` with `max_tokens: 1` and a one-token user message. The
call is wrapped in a tight 10-second `tokio::time::timeout`.

| Outcome | Classification | Daemon behavior |
|---|---|---|
| 2xx | `Ok(())` | Keep provider, log `agent provider validated`. |
| 401 / 403 | `Permanent("invalid or unauthorized API key …")` | Drop provider; agent disabled for the session. |
| 404 / 400 mentioning `model` | `Permanent("unknown or unsupported model id …")` | Drop provider; agent disabled. |
| Other 4xx | `Permanent("validation failed …")` | Drop provider; agent disabled. |
| 5xx / 429 | `Transient(...)` | Keep provider configured; surface warning. |
| Network / timeout | `Transient(...)` | Keep provider configured; surface warning. |

The cost of the probe is a handful of input tokens. We considered
calling `GET /v1/models` instead but that endpoint does not validate
inference-eligibility for the model id the user passed; the
`messages.create` probe checks both key and model in one round trip.

## Daemon-side flow

1. `main.rs` reads `ANTHROPIC_API_KEY`. If empty → `configured=false`,
   provider is `None`, status struct says `ok=false, error=None`.
2. If set → construct `AnthropicProvider`, then call `validate()`
   inside the tokio runtime block.
3. On `Permanent` error → log `error!`, drop the provider, store the
   message on `ProviderStatus::error`.
4. On `Transient` error → log `warn!`, keep the provider configured,
   store the message on `ProviderStatus::error` (with `ok=false` so
   the UI can still warn the user).
5. Pass the resulting `(Option<Provider>, ProviderStatus)` to
   `core::run`.

## Wire protocol

A single new event:

```jsonc
{
  "event": "agent_provider_status",
  "configured": true,
  "ok": false,
  "model": "claude-opus-4-7",
  "error": "unknown or unsupported model id (HTTP 404): …"
}
```

`core::run` emits this once, right after `SessionHandle` is created,
via the existing `LiveEvent → Event` mapping in `transport::ws`. New
clients connecting later receive the latest value through the
broadcast channel's buffer.

## What we deliberately do not do (yet)

- No retry of the probe. One shot; if the network is flaky the user
  retries by restarting the daemon.
- No re-validation on `SetAutonomy` or other ops. The key and model
  are decided at boot.
- No periodic re-check.
- No cost or token-usage surfacing — see the user's earlier "no cost"
  ask in the conversation that introduced this feature.
- No layered timeouts on the streaming call itself; only the probe is
  timeout-bounded to 10s. The 300s total on streaming stays.

## Open questions

1. **Model-listing fallback.** If the probe returns 404, should we
   also call `GET /v1/models` to suggest a close match? Defer.
2. **Cache the validation result across daemon restarts.** For now we
   always probe. If startup latency becomes a problem, add a
   `state/provider_cache.json` keyed by `(key_hash, model)`.

## 2026-05 update: probe moved off the startup critical path

The original "validate before binding the listener" flow was painful
for the TUI client: launching the daemon and then waiting up to ten
seconds for the Anthropic round trip to return before the WS socket
even existed meant `skope tui` could feel cold even when the kernel and
git repo were already warm. We now run the probe in the background.

### What changed

- `main.rs` no longer awaits `validate()`. It builds the provider
  (purely local: parse the key, set up `reqwest`) and passes it
  straight into `core::run`.
- `ProviderStatus` is now a thin snapshot — `{ configured, model }`.
  The `ok` and `error` fields moved off the struct because they're not
  known yet when `core::run` starts.
- `core::run` does two things right after creating the `SessionHandle`:
  1. Emits an **optimistic** `LiveEvent::AgentProviderStatus { ok: configured, error: None }`. UIs that paint a status badge can render immediately; for the configured case this initially reads as "agent enabled, probing."
  2. Spawns `run_provider_validation(state, provider, model)`. That helper calls `validate()`, then re-emits `AgentProviderStatus` with the real outcome. On `Permanent` it also calls `state.disable_provider()`, which atomically drops the `Arc<dyn Provider>` so the next `AgentRun` sees `None` and returns the same "agent disabled" error path as a fully unconfigured daemon.

### The replay problem (and the cache)

`tokio::sync::broadcast` does **not** replay history to subscribers
that connect after a send. With validation now spawned on a separate
task, a client that connects *between* the optimistic emit and the
final emit will subscribe in time to receive the final one — but a
client that connects *after* the final emit would otherwise see
nothing. The original synchronous design hid this because the only
relevant event fired late, after all early subscribers existed.

To fix that, `SessionHandle` keeps the most recently emitted
`AgentProviderStatus` in a `Mutex<Option<LiveEvent>>`. `emit_live`
special-cases the variant and writes the cache. `ws::drive` reads
`current_provider_status()` immediately after subscribing and forwards
it to the client before entering the receive loop. New clients now see
the same status as old ones regardless of when they arrive.

### Updated wire protocol expectations

The event shape is unchanged, but clients should expect **at least
two** `agent_provider_status` events during a typical session:

1. The optimistic one on first connection (`ok` mirrors `configured`,
   `error: null`).
2. The probe result, with the real `ok` / `error`.

A client connecting after the probe finishes sees only the cached
final value (1 event).

### Why we didn't switch the `provider` field to `arc-swap`

The `disable_provider` path needs to atomically null out an
`Arc<dyn Provider>`. `arc-swap::ArcSwapOption` would have been the
ideal fit but `RefCnt` requires `Sized`, which a trait object isn't.
Wrapping in another `Arc` to satisfy the bound buys nothing over the
existing `Mutex` — reads happen at most once per `AgentRun`, which is
already gated on the user typing a prompt. We kept the `Mutex`.

### Tests

`src/core/mod.rs` has unit tests for the three branches via a fake
`Provider`:

- `validation_ok_keeps_provider_and_emits_ok_status`
- `validation_permanent_disables_provider`
- `validation_transient_keeps_provider`
- `current_provider_status_caches_latest_emit` covers the broadcast
  replay fix.
