//! Shared HTTP helpers for streaming providers: response-error
//! classification and panic-safe body truncation. Every provider that
//! talks to an HTTP+SSE LLM API (Anthropic, OpenAI, generic) reuses these
//! so the transient-vs-permanent policy lives in one place.

use reqwest::StatusCode;

use crate::agent::provider::ProviderError;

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

/// Classify a non-2xx response from a streaming call. 5xx / 429 are
/// transient (retryable); other 4xx are permanent.
pub fn classify_http_status(status: StatusCode, body: &str) -> ProviderError {
    let truncated = truncate_on_char_boundary(body, 512);
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        ProviderError::Transient(format!("HTTP {status}: {truncated}"))
    } else {
        ProviderError::Permanent(format!("HTTP {status}: {truncated}"))
    }
}

/// Classify the response to a startup validation probe. Same transient
/// policy as [`classify_http_status`], but permanent failures get a
/// friendlier prefix so the log line tells the user what to fix (a bad
/// key versus a bad model id).
pub fn classify_validate_status(status: StatusCode, body: &str) -> ProviderError {
    let truncated = truncate_on_char_boundary(body, 512);
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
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
        let _ = classify_http_status(StatusCode::BAD_REQUEST, &body);
        let _ = classify_validate_status(StatusCode::BAD_REQUEST, &body);
    }
}
