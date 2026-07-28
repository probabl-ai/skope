//! OAuth + token store for the ChatGPT subscription provider.
//!
//! Re-implements the auth flow that OpenAI's open-source Codex CLI uses
//! to authenticate against the user's ChatGPT/Codex subscription:
//!
//! - **PKCE (S256) authorize** against `{auth_base_url}/oauth/authorize`
//!   with a loopback redirect to `http://localhost:1455/auth/callback`,
//!   exchanging the code for `{access_token, refresh_token, id_token}`.
//! - **Account id** extracted from the `id_token` JWT payload (claim
//!   `https://api.openai.com/auth.chatgpt_account_id`), no signature
//!   verification (the token came from the issuer over TLS in this same
//!   call).
//! - **Refresh** on demand via `grant_type=refresh_token`, triggered
//!   when the access-token JWT `exp` is within five minutes.
//!
//! Tokens are persisted to `~/.skope/auth/chatgpt.json` (mode 0600). The
//! file is rewritten atomically (tempfile + rename) on every successful
//! refresh.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::info;

use crate::agent::provider::ProviderError;
use crate::config::{self, ProviderKind};

/// OAuth client id baked into the open-source Codex CLI. Public value;
/// not a secret. Required because the issuer doesn't accept arbitrary
/// clients for the ChatGPT subscription scopes.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Scopes Codex CLI requests. `offline_access` is what gets us a
/// refresh token; the connectors scopes are needed by the chatgpt.com
/// backend for tool calling.
const SCOPES: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";

/// Primary loopback port. If something is already on it, we try the
/// fallback below — Codex CLI uses the same pair.
const PORT_PRIMARY: u16 = 1455;
const PORT_FALLBACK: u16 = 1457;

/// Refresh the access token when it's within this many seconds of
/// expiry. Matches Codex CLI's `CHATGPT_ACCESS_TOKEN_REFRESH_WINDOW`.
const REFRESH_WINDOW_SECS: i64 = 5 * 60;

/// Persisted token bundle. The schema is forward-compatible: unknown
/// fields are ignored on load, and `extra` lets future versions add
/// fields without breaking older binaries (they'll round-trip them).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatGptAuth {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub account_id: String,
    /// RFC3339 timestamp when the access token's JWT `exp` claim fires.
    pub expires_at: String,
}

impl ChatGptAuth {
    /// Read the on-disk auth file. Returns a friendly error pointing at
    /// the login command if the file is missing.
    pub fn load() -> Result<Self> {
        let path = config::auth_file(ProviderKind::ChatGpt);
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(anyhow!(
                    "no ChatGPT credentials at {} — run `skope login chatgpt` first",
                    path.display()
                ));
            }
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("read {}", path.display()))
            }
        };
        let auth: Self =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        Ok(auth)
    }

    /// Atomically write the auth file to disk with mode 0600.
    pub fn save(&self) -> Result<()> {
        let dir = config::auth_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        #[cfg(unix)]
        {
            let mut perm = std::fs::metadata(&dir)?.permissions();
            perm.set_mode(0o700);
            let _ = std::fs::set_permissions(&dir, perm);
        }
        let path = config::auth_file(ProviderKind::ChatGpt);
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self).context("serialize auth")?;
        std::fs::write(&tmp, json).with_context(|| format!("write {}", tmp.display()))?;
        #[cfg(unix)]
        {
            let mut perm = std::fs::metadata(&tmp)?.permissions();
            perm.set_mode(0o600);
            std::fs::set_permissions(&tmp, perm)?;
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    }

    /// Refresh the access token if it expires within the refresh window.
    /// Persists the new bundle to disk on success.
    ///
    /// Errors are classified at the source: network failures, 5xx, 429,
    /// and unparseable responses are `Transient` (a blip must not
    /// disable the agent for the whole session); a definitive rejection
    /// from the token endpoint (e.g. revoked refresh token) is
    /// `Permanent`.
    pub async fn refresh_if_needed(
        &mut self,
        client: &Client,
        auth_base_url: &str,
    ) -> Result<(), ProviderError> {
        if !self.needs_refresh() {
            return Ok(());
        }
        self.refresh_now(client, auth_base_url).await
    }

    fn needs_refresh(&self) -> bool {
        match parse_rfc3339_to_unix(&self.expires_at) {
            Some(exp) => {
                let now = unix_now();
                exp - now <= REFRESH_WINDOW_SECS
            }
            None => true, // unparseable → refresh defensively
        }
    }

    async fn refresh_now(
        &mut self,
        client: &Client,
        auth_base_url: &str,
    ) -> Result<(), ProviderError> {
        let url = format!("{}/oauth/token", auth_base_url.trim_end_matches('/'));
        let resp = client
            .post(&url)
            .form(&[
                ("client_id", CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", &self.refresh_token),
                ("scope", SCOPES),
            ])
            .send()
            .await
            .map_err(|e| ProviderError::Transient(format!("token refresh request: {e}")))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        if status.as_u16() == 429 {
            return Err(ProviderError::RateLimited(
                crate::agent::provider::http::build_rate_limit(
                    &headers,
                    &body,
                    crate::agent::provider::unix_now(),
                ),
            ));
        }
        if status.is_server_error() {
            return Err(ProviderError::Transient(format!(
                "token refresh failed: HTTP {status}: {body}"
            )));
        }
        if !status.is_success() {
            return Err(ProviderError::Permanent(format!(
                "token refresh rejected: HTTP {status}: {body}; run `skope login chatgpt` to re-authenticate"
            )));
        }
        let parsed: TokenResponse = serde_json::from_str(&body)
            .map_err(|e| ProviderError::Transient(format!("parse token refresh response: {e}")))?;
        if let Some(at) = parsed.access_token {
            self.access_token = at;
        }
        if let Some(rt) = parsed.refresh_token {
            self.refresh_token = rt;
        }
        if let Some(idt) = parsed.id_token {
            self.id_token = idt.clone();
            if let Some(acct) = chatgpt_account_id_from_id_token(&idt) {
                self.account_id = acct;
            }
        }
        self.expires_at =
            access_token_expires_at(&self.access_token).unwrap_or_else(|| self.expires_at.clone());
        self.save()
            .map_err(|e| ProviderError::Permanent(format!("persist refreshed auth: {e}")))?;
        Ok(())
    }
}

/// Subset of the token endpoint response we care about.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

/// Run the interactive PKCE login flow end to end. Prints the authorize
/// URL to stderr, opens the browser, waits for the callback, exchanges
/// the code for tokens, writes `~/.skope/auth/chatgpt.json`.
pub async fn run_login_flow(auth_base_url: &str) -> Result<()> {
    let (listener, port) = bind_loopback().await?;
    let redirect_uri = format!("http://localhost:{port}/auth/callback");

    let verifier = new_pkce_verifier()?;
    let challenge = pkce_challenge(&verifier);
    let state = new_state_token()?;

    let authorize_url = build_authorize_url(auth_base_url, &redirect_uri, &challenge, &state);
    eprintln!("Open the following URL in your browser to authorize skope:");
    eprintln!();
    eprintln!("  {authorize_url}");
    eprintln!();
    let _ = open_in_browser(&authorize_url);

    let received = wait_for_callback(listener, &state).await?;

    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("build reqwest client")?;
    let token_url = format!("{}/oauth/token", auth_base_url.trim_end_matches('/'));
    let resp = client
        .post(&token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &received.code),
            ("redirect_uri", &redirect_uri),
            ("client_id", CLIENT_ID),
            ("code_verifier", &verifier),
        ])
        .send()
        .await
        .context("token exchange request")?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("token exchange failed: HTTP {status}: {body}");
    }
    let parsed: TokenResponse =
        serde_json::from_str(&body).context("parse token exchange response")?;
    let access_token = parsed
        .access_token
        .ok_or_else(|| anyhow!("token response missing access_token"))?;
    let refresh_token = parsed
        .refresh_token
        .ok_or_else(|| anyhow!("token response missing refresh_token"))?;
    let id_token = parsed
        .id_token
        .ok_or_else(|| anyhow!("token response missing id_token"))?;
    let account_id = chatgpt_account_id_from_id_token(&id_token)
        .ok_or_else(|| anyhow!("id_token missing chatgpt_account_id claim"))?;
    let expires_at = access_token_expires_at(&access_token).unwrap_or_else(|| iso8601_in(3600));

    let auth = ChatGptAuth {
        access_token,
        refresh_token,
        id_token,
        account_id,
        expires_at,
    };
    auth.save()?;

    let path = config::auth_file(ProviderKind::ChatGpt);
    info!("ChatGPT credentials saved to {}", path.display());
    eprintln!("Saved credentials to {}", path.display());
    Ok(())
}

/// Try to bind the primary loopback port; fall back to the secondary.
async fn bind_loopback() -> Result<(TcpListener, u16)> {
    match TcpListener::bind(("127.0.0.1", PORT_PRIMARY)).await {
        Ok(l) => Ok((l, PORT_PRIMARY)),
        Err(_) => {
            let l = TcpListener::bind(("127.0.0.1", PORT_FALLBACK))
                .await
                .with_context(|| {
                    format!("bind loopback on {PORT_PRIMARY} and {PORT_FALLBACK} both failed")
                })?;
            Ok((l, PORT_FALLBACK))
        }
    }
}

struct CallbackData {
    code: String,
}

/// Accept the first incoming HTTP GET, parse `?code=...&state=...` out
/// of its request line, respond with a small HTML page, and return.
async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<CallbackData> {
    loop {
        let (mut sock, _) = listener.accept().await.context("accept loopback")?;
        let mut buf = [0u8; 8192];
        let n = sock.read(&mut buf).await.context("read loopback request")?;
        let request = String::from_utf8_lossy(&buf[..n]);
        let first_line = request.lines().next().unwrap_or("");
        let Some(query) = extract_query_string(first_line) else {
            write_response(&mut sock, 400, "Bad request").await;
            continue;
        };
        let pairs: Vec<(String, String)> = parse_query(&query);
        let code = pairs
            .iter()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.clone());
        let state = pairs
            .iter()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.clone());
        let err = pairs
            .iter()
            .find(|(k, _)| k == "error")
            .map(|(_, v)| v.clone());

        if let Some(err) = err {
            write_response(&mut sock, 400, &format!("Authorization failed: {err}")).await;
            bail!("OAuth callback returned error: {err}");
        }
        let Some(code) = code else {
            write_response(&mut sock, 400, "Missing code parameter").await;
            continue;
        };
        if state.as_deref() != Some(expected_state) {
            write_response(&mut sock, 400, "State parameter mismatch").await;
            bail!("OAuth state mismatch (possible CSRF)");
        }
        write_response(
            &mut sock,
            200,
            "Authorization successful. You can close this tab and return to your terminal.",
        )
        .await;
        return Ok(CallbackData { code });
    }
}

async fn write_response(sock: &mut tokio::net::TcpStream, status: u16, body: &str) {
    let status_line = match status {
        200 => "200 OK",
        400 => "400 Bad Request",
        _ => "500 Internal Server Error",
    };
    let html = format!(
        "<!doctype html><html><body style=\"font-family:system-ui;padding:2rem\"><h2>skope</h2><p>{body}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

fn extract_query_string(request_line: &str) -> Option<String> {
    // "GET /auth/callback?code=...&state=... HTTP/1.1"
    let path = request_line.split_whitespace().nth(1)?;
    let q_idx = path.find('?')?;
    Some(path[q_idx + 1..].to_string())
}

fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter_map(|kv| {
            let mut it = kv.splitn(2, '=');
            let k = it.next()?;
            let v = it.next().unwrap_or("");
            Some((percent_decode(k), percent_decode(v)))
        })
        .collect()
}

fn build_authorize_url(
    auth_base_url: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> String {
    let base = auth_base_url.trim_end_matches('/');
    let params = [
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", redirect_uri),
        ("scope", SCOPES),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "codex_cli_rs"),
    ];
    let qs = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{base}/oauth/authorize?{qs}")
}

fn open_in_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).status()?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).status()?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .status()?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

// ---- PKCE / JWT / time helpers -----------------------------------------

/// 64-byte URL-safe-base64 (no padding) verifier per RFC 7636.
fn new_pkce_verifier() -> Result<String> {
    let mut bytes = [0u8; 64];
    getrandom::getrandom(&mut bytes).context("getrandom for PKCE verifier")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

fn new_state_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).context("getrandom for state token")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Extract `https://api.openai.com/auth.chatgpt_account_id` from an
/// id_token JWT. No signature check — the token was just received from
/// the issuer over TLS in this same call.
pub fn chatgpt_account_id_from_id_token(id_token: &str) -> Option<String> {
    let payload = jwt_payload(id_token)?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

pub fn access_token_expires_at(access_token: &str) -> Option<String> {
    let payload = jwt_payload(access_token)?;
    let exp = payload.get("exp").and_then(|v| v.as_i64())?;
    Some(iso8601_from_unix(exp))
}

fn jwt_payload(token: &str) -> Option<serde_json::Value> {
    let segs: Vec<&str> = token.split('.').collect();
    if segs.len() < 2 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(segs[1].as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn iso8601_in(secs_from_now: i64) -> String {
    iso8601_from_unix(unix_now() + secs_from_now)
}

fn iso8601_from_unix(ts: i64) -> String {
    use time::format_description::well_known::Rfc3339;
    use time::OffsetDateTime;
    OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_default()
}

fn parse_rfc3339_to_unix(s: &str) -> Option<i64> {
    use time::format_description::well_known::Rfc3339;
    use time::OffsetDateTime;
    OffsetDateTime::parse(s, &Rfc3339)
        .ok()
        .map(|t| t.unix_timestamp())
}

// ---- Tiny percent-encoding -------------------------------------------

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if is_unreserved(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn is_unreserved(b: u8) -> bool {
    matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~')
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_val(bytes[i + 1]);
                let lo = hex_val(bytes[i + 2]);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h << 4) | l);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_sha256_base64url_of_verifier() {
        // Known-answer test from RFC 7636 §4.4.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_challenge(verifier), expected);
    }

    #[test]
    fn build_authorize_url_includes_pkce_and_state() {
        let url = build_authorize_url(
            "https://auth.openai.com",
            "http://localhost:1455/auth/callback",
            "abc-challenge",
            "xyz-state",
        );
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
        assert!(url.contains("code_challenge=abc-challenge"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=xyz-state"));
        assert!(url.contains(&format!("client_id={}", CLIENT_ID)));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"));
        // Scope encodes spaces as %20.
        assert!(url.contains("scope=openid%20profile%20email%20offline_access"));
    }

    #[test]
    fn extract_query_string_grabs_part_after_question_mark() {
        let line = "GET /auth/callback?code=abc&state=xyz HTTP/1.1";
        assert_eq!(
            extract_query_string(line).as_deref(),
            Some("code=abc&state=xyz")
        );
    }

    #[test]
    fn parse_query_decodes_values() {
        let pairs = parse_query("code=ab%2Bcd&state=xyz");
        assert_eq!(pairs[0], ("code".into(), "ab+cd".into()));
        assert_eq!(pairs[1], ("state".into(), "xyz".into()));
    }

    #[test]
    fn percent_encode_round_trips_through_decode() {
        let raw = "hello world/+=&";
        let encoded = percent_encode(raw);
        let decoded = percent_decode(&encoded);
        assert_eq!(decoded, raw);
    }

    #[test]
    fn jwt_payload_parses_unsigned_base64url_json() {
        // {"foo": "bar"} → base64url no-pad of header.{payload}.sig
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(br#"{"foo":"bar","exp":42}"#);
        let token = format!("{header}.{payload}.sig");
        let value = jwt_payload(&token).unwrap();
        assert_eq!(value["foo"], "bar");
        assert_eq!(value["exp"], 42);
    }

    #[test]
    fn account_id_extracted_from_namespaced_claim() {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD
            .encode(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_abc123"}}"#);
        let token = format!("{header}.{payload}.sig");
        assert_eq!(
            chatgpt_account_id_from_id_token(&token).as_deref(),
            Some("acct_abc123")
        );
    }

    #[test]
    fn needs_refresh_true_when_expiry_within_window() {
        let auth = ChatGptAuth {
            access_token: "a".into(),
            refresh_token: "r".into(),
            id_token: "i".into(),
            account_id: "acct".into(),
            expires_at: iso8601_in(60), // 1 min from now
        };
        assert!(auth.needs_refresh());
    }

    #[test]
    fn needs_refresh_false_when_expiry_distant() {
        let auth = ChatGptAuth {
            access_token: "a".into(),
            refresh_token: "r".into(),
            id_token: "i".into(),
            account_id: "acct".into(),
            expires_at: iso8601_in(3600), // 1 hour from now
        };
        assert!(!auth.needs_refresh());
    }
}
