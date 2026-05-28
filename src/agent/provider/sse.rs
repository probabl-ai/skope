//! Minimal SSE (server-sent events) framing shared by streaming
//! providers. Splits a raw byte stream into event blocks and extracts the
//! `data:` payload. Provider-specific JSON parsing stays in the provider;
//! this module only knows about the SSE envelope, which Anthropic and the
//! OpenAI Responses API share.

/// Offset of the next SSE block terminator (`\n\n` or `\r\n\r\n`) in
/// `buf`, or `None` if no complete block is buffered yet.
pub fn find_sse_terminator(buf: &[u8]) -> Option<usize> {
    if let Some(p) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some(p);
    }
    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(p);
    }
    None
}

/// Length of the terminator at the front of `buf` (2 for `\n\n`, 4 for
/// `\r\n\r\n`). Defaults to 2 defensively when the caller has already
/// trimmed up to the block boundary.
pub fn sse_term_len(buf: &[u8]) -> usize {
    if buf.starts_with(b"\r\n\r\n") {
        4
    } else {
        2
    }
}

/// Concatenate the `data:` lines of one SSE block into a single payload,
/// or `None` if the block carries no data line.
pub fn sse_data(block: &str) -> Option<String> {
    let mut data = String::new();
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
            data.push('\n');
        }
    }
    if data.is_empty() {
        None
    } else {
        Some(data.trim_end_matches('\n').to_string())
    }
}
