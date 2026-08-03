//! Shared HTTP helpers for streaming providers: response-error
//! classification, rate-limit envelope parsing, and panic-safe body
//! truncation. Every provider that talks to an HTTP+SSE LLM API
//! (Anthropic, OpenAI, generic) reuses these so the
//! transient-vs-permanent policy lives in one place.

use reqwest::header::HeaderMap;
use reqwest::StatusCode;

use crate::agent::provider::{unix_now, ProviderError, RateLimitInfo};

/// Truncate to at most `max` bytes on a UTF-8 char boundary so error
/// bodies (which may contain non-ASCII) never panic when sliced.
pub fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Map a send-time `reqwest` error to a `ProviderError`. Timeouts and
/// connection failures are transient (worth a retry); everything else is
/// permanent.
pub fn classify_send_error(e: &reqwest::Error) -> ProviderError {
    if e.is_timeout() || e.is_connect() {
        ProviderError::Transient(format!("{e}"))
    } else {
        ProviderError::Permanent(format!("{e}"))
    }
}

/// Classify a non-2xx response from a streaming call. 429 carries
/// parsed rate-limit details so the retry loop can honor the advertised
/// reset; 5xx is transient (retryable); other 4xx are permanent.
pub fn classify_http_status(status: StatusCode, headers: &HeaderMap, body: &str) -> ProviderError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return ProviderError::RateLimited(build_rate_limit(headers, body, unix_now()));
    }
    let truncated = truncate_on_char_boundary(body, 512);
    if status.is_server_error() {
        ProviderError::Transient(format!("HTTP {status}: {truncated}"))
    } else {
        ProviderError::Permanent(format!("HTTP {status}: {truncated}"))
    }
}

/// Classify the response to a startup validation probe. Same policy as
/// [`classify_http_status`], but permanent failures get a friendlier
/// prefix so the log line tells the user what to fix (a bad key versus
/// a bad model id).
pub fn classify_validate_status(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> ProviderError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return ProviderError::RateLimited(build_rate_limit(headers, body, unix_now()));
    }
    let truncated = truncate_on_char_boundary(body, 512);
    if status.is_server_error() {
        return ProviderError::Transient(format!("HTTP {status}: {truncated}"));
    }
    let hint = if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        "invalid or unauthorized API key"
    } else if status == StatusCode::NOT_FOUND
        || (status == StatusCode::BAD_REQUEST && truncated.contains("model"))
    {
        "unknown or unsupported model id"
    } else {
        "validation failed"
    };
    ProviderError::Permanent(format!("{hint} (HTTP {status}): {truncated}"))
}

/// Assemble rate-limit details for a 429: error-envelope body, then
/// `Retry-After` / "try again in Ns" for the wait, then Anthropic reset
/// headers as a `resets_at` fallback.
pub(crate) fn build_rate_limit(headers: &HeaderMap, body: &str, now_unix: u64) -> RateLimitInfo {
    let mut info = parse_rate_limit_body(body, now_unix);
    info.retry_after =
        parse_retry_after(headers, now_unix).or_else(|| parse_try_again_hint(&info.message));
    if info.resets_at.is_none() {
        info.resets_at = parse_anthropic_reset(headers, now_unix);
    }
    info
}

/// Extract rate-limit details from a provider error body. The known
/// envelope shapes are structurally disjoint, so one lenient walk over
/// `serde_json::Value` covers all of them:
///   ChatGPT:   {"error":{"type":"usage_limit_reached","message":..,
///               "resets_at":<unix>,"resets_in_seconds":<u64>,..}}
///   Anthropic: {"type":"error","error":{"type":"rate_limit_error","message":..}}
///   OpenAI:    {"error":{"type":..,"code":"rate_limit_exceeded"|
///               "insufficient_quota","message":"...try again in 20s..."}}
pub(crate) fn parse_rate_limit_body(body: &str, now_unix: u64) -> RateLimitInfo {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| rate_limit_from_error_value(v.get("error")?, now_unix))
        .unwrap_or_else(|| RateLimitInfo {
            message: truncate_on_char_boundary(body, 512).to_string(),
            ..Default::default()
        })
}

/// Build `RateLimitInfo` from a JSON `error` object. Also reused by the
/// ChatGPT provider for `response.failed` SSE events, which carry the
/// same envelope inside a 200 stream.
pub(crate) fn rate_limit_from_error_value(
    err: &serde_json::Value,
    now_unix: u64,
) -> Option<RateLimitInfo> {
    let message = err
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    // OpenAI puts the stable id in `code`; ChatGPT/Anthropic in `type`.
    let kind = err
        .get("code")
        .and_then(|c| c.as_str())
        .or_else(|| err.get("type").and_then(|t| t.as_str()))
        .map(|s| s.to_string());
    let resets_at = err.get("resets_at").and_then(|v| v.as_u64()).or_else(|| {
        err.get("resets_in_seconds")
            .and_then(|v| v.as_u64())
            .map(|n| now_unix + n)
    });
    if message.is_empty() && kind.is_none() && resets_at.is_none() {
        return None;
    }
    Some(RateLimitInfo {
        message,
        kind,
        resets_at,
        retry_after: None,
    })
}

/// Classify an error object received after an HTTP 200 stream has started.
/// Gateways commonly use the same envelope for transient upstream failures,
/// so do not make every in-stream error permanent by default.
pub(crate) fn classify_stream_error_value(value: &serde_json::Value) -> ProviderError {
    let error = value.get("error").unwrap_or(value);
    if let Some(info) = rate_limit_from_error_value(error, unix_now()) {
        let is_limit = matches!(
            info.kind.as_deref(),
            Some(
                "usage_limit_reached"
                    | "rate_limit_error"
                    | "rate_limit_exceeded"
                    | "insufficient_quota"
            )
        ) || info.resets_at.is_some();
        if is_limit {
            return ProviderError::RateLimited(info);
        }
    }
    let kind = error
        .get("type")
        .and_then(|value| value.as_str())
        .or_else(|| error.get("code").and_then(|value| value.as_str()))
        .unwrap_or("");
    let message = error
        .get("message")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown provider error");
    if matches!(
        kind,
        "server_error" | "internal_server_error" | "temporarily_unavailable" | "overloaded"
    ) {
        ProviderError::Transient(message.to_string())
    } else {
        ProviderError::Permanent(message.to_string())
    }
}

/// `Retry-After`: integer seconds, or an HTTP-date. A date in the past
/// maps to a zero wait.
pub(crate) fn parse_retry_after(headers: &HeaderMap, now_unix: u64) -> Option<std::time::Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    if let Ok(secs) = raw.trim().parse::<u64>() {
        return Some(std::time::Duration::from_secs(secs));
    }
    let dt = time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc2822)
        .or_else(|_| {
            // IMF-fixdate uses "GMT", which Rfc2822 accepts, but be
            // lenient about the exact variant.
            let fmt = time::macros::format_description!(
                "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
            );
            time::PrimitiveDateTime::parse(raw, fmt).map(|p| p.assume_utc())
        })
        .ok()?;
    let target = dt.unix_timestamp().max(0) as u64;
    Some(std::time::Duration::from_secs(
        target.saturating_sub(now_unix),
    ))
}

/// Earliest future RFC3339 timestamp among `anthropic-ratelimit-*-reset`
/// headers, as a `resets_at` fallback when the body has none.
pub(crate) fn parse_anthropic_reset(headers: &HeaderMap, now_unix: u64) -> Option<u64> {
    headers
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str();
            n.starts_with("anthropic-ratelimit-") && n.ends_with("-reset")
        })
        .filter_map(|(_, value)| {
            let raw = value.to_str().ok()?;
            let dt =
                time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
                    .ok()?;
            let ts = dt.unix_timestamp();
            (ts > 0).then_some(ts as u64)
        })
        .filter(|ts| *ts > now_unix)
        .min()
}

/// OpenAI 429 messages often embed "Please try again in 20s." (or
/// `250ms` / `1.5m`) without a Retry-After header. Last-resort hint.
fn parse_try_again_hint(message: &str) -> Option<std::time::Duration> {
    let rest = &message[message.find("try again in ")? + "try again in ".len()..];
    let num_end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let value: f64 = rest[..num_end].parse().ok()?;
    let unit = rest[num_end..].trim_start();
    let secs = if unit.starts_with("ms") {
        value / 1000.0
    } else if unit.starts_with('s') {
        value
    } else if unit.starts_with('m') {
        value * 60.0
    } else {
        return None;
    };
    (secs.is_finite() && secs >= 0.0).then(|| std::time::Duration::from_secs_f64(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_handles_multibyte_at_boundary() {
        // "é" is 2 bytes; a string of them straddles any even/odd cut.
        let s = "é".repeat(400); // 800 bytes
        let out = truncate_on_char_boundary(&s, 513);
        assert!(out.len() <= 513);
        // Must be valid UTF-8 (would panic on a raw byte slice).
        assert!(s.starts_with(out));
    }

    #[test]
    fn truncate_shorter_than_max_is_identity() {
        assert_eq!(truncate_on_char_boundary("hi", 512), "hi");
    }

    #[test]
    fn classify_does_not_panic_on_unicode_body() {
        let body = "错误".repeat(500);
        let h = HeaderMap::new();
        let _ = classify_http_status(StatusCode::BAD_REQUEST, &h, &body);
        let _ = classify_validate_status(StatusCode::BAD_REQUEST, &h, &body);
    }

    const NOW: u64 = 1_781_041_435; // 2026-06-09 21:43:55 UTC

    #[test]
    fn chatgpt_usage_limit_body_parses_resets_at() {
        let body = r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"free","resets_at":1783589599,"eligible_promo":null,"resets_in_seconds":2548164}}"#;
        let info = parse_rate_limit_body(body, NOW);
        assert_eq!(info.kind.as_deref(), Some("usage_limit_reached"));
        assert_eq!(info.resets_at, Some(1_783_589_599));
        assert_eq!(info.message, "The usage limit has been reached");
    }

    #[test]
    fn chatgpt_resets_in_seconds_without_resets_at() {
        let body = r#"{"error":{"type":"rate_limit_exceeded","message":"slow down","resets_in_seconds":120}}"#;
        let info = parse_rate_limit_body(body, NOW);
        assert_eq!(info.resets_at, Some(NOW + 120));
    }

    #[test]
    fn anthropic_rate_limit_error_body() {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Number of requests has exceeded your rate limit"}}"#;
        let info = parse_rate_limit_body(body, NOW);
        assert_eq!(info.kind.as_deref(), Some("rate_limit_error"));
        assert_eq!(info.resets_at, None);
        assert!(info.message.contains("rate limit"));
    }

    #[test]
    fn openai_insufficient_quota_maps_kind_from_code() {
        let body = r#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"You exceeded your current quota"}}"#;
        let info = parse_rate_limit_body(body, NOW);
        assert_eq!(info.kind.as_deref(), Some("insufficient_quota"));
    }

    #[test]
    fn retry_after_seconds_header() {
        let mut h = HeaderMap::new();
        h.insert(reqwest::header::RETRY_AFTER, "20".parse().unwrap());
        assert_eq!(
            parse_retry_after(&h, NOW),
            Some(std::time::Duration::from_secs(20))
        );
    }

    #[test]
    fn retry_after_http_date_header() {
        // NOW is 2026-06-09 21:43:55 UTC; one minute later.
        let mut h = HeaderMap::new();
        h.insert(
            reqwest::header::RETRY_AFTER,
            "Tue, 09 Jun 2026 21:44:55 GMT".parse().unwrap(),
        );
        assert_eq!(
            parse_retry_after(&h, NOW),
            Some(std::time::Duration::from_secs(60))
        );
    }

    #[test]
    fn retry_after_past_http_date_is_zero() {
        let mut h = HeaderMap::new();
        h.insert(
            reqwest::header::RETRY_AFTER,
            "Mon, 08 Jun 2026 00:00:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&h, NOW), Some(std::time::Duration::ZERO));
    }

    #[test]
    fn anthropic_reset_header_fallback() {
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-ratelimit-requests-reset",
            "2026-06-09T21:44:55Z".parse().unwrap(),
        );
        h.insert(
            "anthropic-ratelimit-tokens-reset",
            "2026-06-09T21:45:55Z".parse().unwrap(),
        );
        // Earliest future reset wins.
        assert_eq!(parse_anthropic_reset(&h, NOW), Some(NOW + 60));
        let info = build_rate_limit(&h, "{}", NOW);
        assert_eq!(info.resets_at, Some(NOW + 60));
    }

    #[test]
    fn unparseable_429_body_still_rate_limited_with_no_info() {
        let h = HeaderMap::new();
        match classify_http_status(StatusCode::TOO_MANY_REQUESTS, &h, "<html>nope</html>") {
            ProviderError::RateLimited(info) => {
                assert_eq!(info.kind, None);
                assert_eq!(info.resets_at, None);
                assert_eq!(info.retry_after, None);
                assert_eq!(info.message, "<html>nope</html>");
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn classify_5xx_stays_transient() {
        let h = HeaderMap::new();
        assert!(matches!(
            classify_http_status(StatusCode::SERVICE_UNAVAILABLE, &h, "overloaded"),
            ProviderError::Transient(_)
        ));
        assert!(matches!(
            classify_validate_status(StatusCode::SERVICE_UNAVAILABLE, &h, "overloaded"),
            ProviderError::Transient(_)
        ));
    }

    #[test]
    fn try_again_hint_parses_units() {
        let body = r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached. Please try again in 20s."}}"#;
        let mut info = parse_rate_limit_body(body, NOW);
        info.retry_after = parse_try_again_hint(&info.message);
        assert_eq!(info.retry_after, Some(std::time::Duration::from_secs(20)));
        assert_eq!(
            parse_try_again_hint("try again in 250ms."),
            Some(std::time::Duration::from_millis(250))
        );
        assert_eq!(
            parse_try_again_hint("try again in 1.5m."),
            Some(std::time::Duration::from_secs(90))
        );
        assert_eq!(parse_try_again_hint("no hint here"), None);
    }
}
