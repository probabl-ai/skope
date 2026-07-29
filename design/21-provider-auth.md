# Provider auth

> The current CLI/storage contract is defined in
> [27](27-first-run-and-provider-setup.md). `skope login` is the single setup
> entry point; API keys live in provider-specific files under the platform
> config directory, and OpenAI Subscription uses the browser PKCE flow.

How the daemon obtains a credential for the OpenAI provider. Two sources:
a plain API key (env var, like Anthropic) and a **ChatGPT-subscription
OAuth login** (the flow Codex CLI / opencode use to let a paid ChatGPT
plan back an agent). Anthropic stays key-only for now.

This note is about *getting a bearer token in front of the request*.
The wire shape and provider selection live in
[20-providers](20-providers.md).

## Credential sources and precedence

For the OpenAI provider, resolved in order:

1. **`OPENAI_API_KEY`** — if set and non-empty, used verbatim. Simplest
   path; no login, no token store.
2. **Stored OAuth token** — if no env key, the daemon reads the token
   persisted by `skope login openai` (below) and uses its access token.
3. **Neither** — the agent is disabled for the session (`configured =
   false`), exactly as a missing `ANTHROPIC_API_KEY` disables it today.

The env key wins so CI and scripted runs stay deterministic and never
depend on a browser login having happened.

## Token storage

OAuth tokens live outside the workspace, in the user's config dir:

```
~/.config/skope/auth.json        (0600)
```

`$XDG_CONFIG_HOME` is honoured when set; otherwise `~/.config`. The file
is created with owner-only permissions and never written into `.skope/`
(which is per-workspace and git-ignored) — credentials are per-user, not
per-project, and must not leak into a workspace that might be shared.

Shape (illustrative):

```jsonc
{
  "openai": {
    "access_token": "…",
    "refresh_token": "…",
    "expires_at": "2026-05-28T12:00:00Z",
    "account_id": "…"
  }
}
```

The store is keyed by provider so a future Anthropic OAuth (or a second
account) slots in without a format change.

## The login flow

`skope login openai` runs an OAuth 2.0 Authorization Code flow with
**PKCE**, the standard for native/CLI apps that cannot keep a client
secret:

1. Generate a PKCE `code_verifier` and its S256 `code_challenge`.
2. Bind a one-shot loopback listener on `127.0.0.1:<port>` (reusing
   tokio; a tiny single-request HTTP responder, not the WS transport).
3. Open the system browser to the provider's authorize URL with the
   challenge, scopes, and `redirect_uri=http://127.0.0.1:<port>/callback`.
4. The user signs in to their ChatGPT account and approves; the browser
   is redirected back to the loopback with an authorization `code`.
5. Exchange `code` + `code_verifier` at the token endpoint for an
   access token and refresh token; persist to `auth.json`.
6. Print success and shut the listener down.

`skope auth status` reports which credential the OpenAI provider would
use (env key, stored token + expiry, or none). A future `skope logout`
removes the stored token.

### Refresh

`AuthSource::access_token()` returns a valid bearer token, refreshing
transparently when the stored access token is within a small skew of
`expires_at`. A failed refresh (revoked / expired refresh token) surfaces
as a `Permanent` provider error so the daemon disables the agent and the
status event tells the user to `skope login openai` again.

## Uncertainty: OpenAI's subscription OAuth endpoints

The exact client id, authorize/token endpoints, and scopes that grant a
**ChatGPT-subscription** plan access to the Responses API are not part of
OpenAI's officially documented public API. We follow the convention
established by the Codex CLI (the same flow `opencode` adopted). This is
the single highest-uncertainty piece of the feature: if the convention
changes, only the auth module's endpoint constants move, not the provider
or the daemon wiring. The implementation will keep these constants in one
place and clearly marked.

## Daemon-side wiring

The login flow runs in the **CLI front-end** (`skope login` /
`skope auth`), never inside the daemon's request path. The daemon only
*reads* a credential at startup:

1. Provider selection (20-providers) lands on `openai`.
2. Resolve the credential per the precedence above into an `AuthSource`
   (static key or token store).
3. Construct `OpenAiProvider` with that `AuthSource`.
4. The existing `validate()` probe + `ProviderStatus` flow and
   `core::run` handoff are unchanged — auth is invisible above the
   provider boundary.

No secret is ever forwarded over the WebSocket or written to the journal.
When the TUI auto-spawns a daemon it forwards `--provider` only; the
spawned daemon reads `~/.config/skope/auth.json` itself.

## What we deliberately do not do (yet)

- No OS keychain / secret-service integration; a 0600 file is the v0
  store. Keychain support can wrap the same `AuthSource` later.
- No Anthropic OAuth — Anthropic stays `ANTHROPIC_API_KEY` only.
- No device-code flow; the loopback-redirect PKCE flow assumes a local
  browser, which matches the macOS-dev target.
- No multi-account switching in v0 (one stored token per provider).

## Open questions

1. **Headless / remote login.** The loopback flow needs a local browser.
   For an SSH session, do we fall back to a device-code flow or a
   paste-the-URL flow? (Lean: defer; v0 target is local macOS dev.)
2. **Token encryption at rest.** 0600 protects against other users, not
   against a compromised account. Worth encrypting with an OS-derived
   key? (Lean: defer to a keychain integration.)
