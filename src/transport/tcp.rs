//! HTTP/WS handler for localhost TCP connections.
//!
//! Tiny hand-rolled HTTP/1.1 server: serves static assets, exposes `/mcp`, and
//! upgrades `/ws` to a WebSocket handed to `transport::ws::drive`.

use anyhow::{anyhow, bail, Context, Result};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, warn};

use crate::core::Daemon;
use crate::mcp;
use crate::transport::ws;

const INDEX_HTML: &[u8] = include_bytes!("../../web/index.html");
const APP_JS: &[u8] = include_bytes!("../../web/app.js");
const STYLE_CSS: &[u8] = include_bytes!("../../web/style.css");
const MARKED_JS: &[u8] = include_bytes!("../../web/vendor/marked.min.js");
const HIGHLIGHT_JS: &[u8] = include_bytes!("../../web/vendor/highlight.min.js");
const HIGHLIGHT_CSS: &[u8] = include_bytes!("../../web/vendor/highlight.css");

const STATIC_FILES: &[(&str, &[u8], &str)] = &[
    ("/", INDEX_HTML, "text/html; charset=utf-8"),
    ("/index.html", INDEX_HTML, "text/html; charset=utf-8"),
    ("/app.js", APP_JS, "application/javascript; charset=utf-8"),
    ("/style.css", STYLE_CSS, "text/css; charset=utf-8"),
    (
        "/vendor/marked.min.js",
        MARKED_JS,
        "application/javascript; charset=utf-8",
    ),
    (
        "/vendor/highlight.min.js",
        HIGHLIGHT_JS,
        "application/javascript; charset=utf-8",
    ),
    (
        "/vendor/highlight.css",
        HIGHLIGHT_CSS,
        "text/css; charset=utf-8",
    ),
];

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Max time a client has to send the complete HTTP request head. Without
/// this, a client that opens the socket and never finishes the head blocks
/// the spawned task forever (trivial localhost resource leak / DoS).
const HEAD_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) async fn handle_connection(daemon: Daemon, mut stream: TcpStream) -> Result<()> {
    let req = tokio::time::timeout(HEAD_READ_TIMEOUT, read_request(&mut stream))
        .await
        .context("timed out reading request head")??;
    debug!(method = %req.method, target = %req.target, "http request");

    if req.target == "/mcp" {
        let response = mcp::handle(&daemon, &req.method, &req.headers, &req.body).await;
        return write_response(&mut stream, response).await;
    }
    if req.method != "GET" {
        return write_simple(
            &mut stream,
            405,
            "Method Not Allowed",
            b"only GET supported",
        )
        .await;
    }
    if req.target == "/ws" {
        return upgrade_websocket(daemon, stream, req).await;
    }
    if let Some((_, body, ct)) = STATIC_FILES.iter().find(|(p, _, _)| *p == req.target) {
        return write_static(&mut stream, body, ct).await;
    }
    write_simple(&mut stream, 404, "Not Found", b"not found").await
}

#[derive(Debug)]
struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

const MAX_BODY: usize = 1024 * 1024;

async fn read_request(stream: &mut TcpStream) -> Result<Request> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if buf.len() > 16 * 1024 {
            bail!("request head too large");
        }
        let n = stream.read(&mut tmp).await.context("read request head")?;
        if n == 0 {
            bail!("connection closed before request");
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("no header terminator"))?;
    let head = std::str::from_utf8(&buf[..head_end]).context("non-utf8 request head")?;
    let mut request = parse_request(head)?;
    let body_start = head_end + 4;
    let length = request
        .header("Content-Length")
        .unwrap_or("0")
        .parse::<usize>()
        .context("invalid Content-Length")?;
    if length > MAX_BODY {
        bail!("request body too large");
    }
    while buf.len() - body_start < length {
        let n = stream.read(&mut tmp).await.context("read request body")?;
        if n == 0 {
            bail!("connection closed before request body");
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    request.body = buf[body_start..body_start + length].to_vec();
    Ok(request)
}

fn parse_request(head: &str) -> Result<Request> {
    let mut lines = head.split("\r\n");
    let start = lines.next().ok_or_else(|| anyhow!("empty request"))?;
    let mut parts = start.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| anyhow!("missing method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| anyhow!("missing target"))?
        .to_string();
    let _version = parts.next();

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| anyhow!("bad header: {line}"))?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok(Request {
        method,
        target,
        headers,
        body: Vec::new(),
    })
}

async fn write_response(stream: &mut TcpStream, response: mcp::Response) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
        status = response.status,
        content_type = response.content_type,
        len = response.body.len(),
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&response.body).await?;
    stream.shutdown().await.ok();
    Ok(())
}

async fn write_static(stream: &mut TcpStream, body: &[u8], content_type: &str) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {len}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        ct = content_type,
        len = body.len()
    )
    .into_bytes();
    head.extend_from_slice(body);
    stream.write_all(&head).await.context("write static")?;
    stream.shutdown().await.ok();
    Ok(())
}

async fn write_simple(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
        len = body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await.ok();
    Ok(())
}

async fn upgrade_websocket(daemon: Daemon, mut stream: TcpStream, req: Request) -> Result<()> {
    let key = match req.header("Sec-WebSocket-Key") {
        Some(k) => k.to_string(),
        None => {
            warn!("ws upgrade missing Sec-WebSocket-Key");
            write_simple(
                &mut stream,
                400,
                "Bad Request",
                b"missing Sec-WebSocket-Key",
            )
            .await?;
            return Ok(());
        }
    };
    let accept = ws_accept_key(&key);
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream
        .write_all(response.as_bytes())
        .await
        .context("write ws upgrade response")?;

    let socket =
        WebSocketStream::from_raw_socket(stream, Role::Server, Some(WebSocketConfig::default()))
            .await;
    ws::drive(daemon, socket).await
}

fn ws_accept_key(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(WS_GUID.as_bytes());
    base64_encode(&h.finalize())
}

/// Minimal base64 encoder. We avoid pulling in a crate for one call site.
fn base64_encode(input: &[u8]) -> String {
    const ALPH: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPH[((n >> 18) & 63) as usize] as char);
        out.push(ALPH[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPH[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPH[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_request() {
        let head = "GET /ws HTTP/1.1\r\nHost: localhost\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nUpgrade: websocket";
        let req = parse_request(head).unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.target, "/ws");
        assert_eq!(req.header("Host"), Some("localhost"));
        assert_eq!(
            req.header("sec-websocket-key"),
            Some("dGhlIHNhbXBsZSBub25jZQ==")
        );
        assert!(req.body.is_empty());
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn ws_accept_known_vector() {
        // RFC 6455 example.
        let got = ws_accept_key("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(got, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
