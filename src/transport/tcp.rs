//! HTTP/WS handler for localhost TCP connections.
//!
//! Hand-rolled because the requirements are tiny:
//! - `GET /` → embedded `index.html`.
//! - `GET /app.js` and `GET /style.css` → embedded static assets.
//! - `GET /ws` with the WebSocket upgrade headers → switch protocols and
//!   hand the underlying stream to the shared `handle_client` handler.
//!
//! Anything else returns 404. Anything not-GET returns 405. We trust
//! localhost-only connections (the listener binds 127.0.0.1).

use anyhow::{anyhow, bail, Context, Result};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, warn};

use crate::transport::server::{handle_client, Shared};

const INDEX_HTML: &[u8] = include_bytes!("../../web/index.html");
const APP_JS: &[u8] = include_bytes!("../../web/app.js");
const STYLE_CSS: &[u8] = include_bytes!("../../web/style.css");

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub(crate) async fn handle_connection(shared: Shared, mut stream: TcpStream) -> Result<()> {
    let req = read_request_head(&mut stream).await?;
    debug!(method = %req.method, target = %req.target, "http request");

    if req.method != "GET" {
        write_simple(
            &mut stream,
            405,
            "Method Not Allowed",
            b"only GET supported",
        )
        .await?;
        return Ok(());
    }

    match req.target.as_str() {
        "/" | "/index.html" => {
            write_static(&mut stream, INDEX_HTML, "text/html; charset=utf-8").await?;
            Ok(())
        }
        "/app.js" => {
            write_static(&mut stream, APP_JS, "application/javascript; charset=utf-8").await
        }
        "/style.css" => write_static(&mut stream, STYLE_CSS, "text/css; charset=utf-8").await,
        "/ws" => upgrade_websocket(shared, stream, req).await,
        _ => write_simple(&mut stream, 404, "Not Found", b"not found").await,
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Read until `\r\n\r\n`, parse as an HTTP/1.1 request head. Bounded so a
/// malformed peer can't OOM us.
async fn read_request_head(stream: &mut TcpStream) -> Result<Request> {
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
    parse_request(head)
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
    })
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

async fn upgrade_websocket(shared: Shared, mut stream: TcpStream, req: Request) -> Result<()> {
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

    let ws =
        WebSocketStream::from_raw_socket(stream, Role::Server, Some(WebSocketConfig::default()))
            .await;
    handle_client(shared, ws).await
}

fn ws_accept_key(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(WS_GUID.as_bytes());
    let digest = h.finalize();
    use base64_encode as b64;
    b64::encode(&digest)
}

/// Minimal base64 encoder. We avoid pulling in a crate for one call site.
mod base64_encode {
    const ALPH: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        let chunks = input.chunks(3);
        for chunk in chunks {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(ALPH[((n >> 18) & 63) as usize] as char);
            out.push(ALPH[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(ALPH[((n >> 6) & 63) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(ALPH[(n & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::encode;

        #[test]
        fn known_vectors() {
            assert_eq!(encode(b""), "");
            assert_eq!(encode(b"f"), "Zg==");
            assert_eq!(encode(b"fo"), "Zm8=");
            assert_eq!(encode(b"foo"), "Zm9v");
            assert_eq!(encode(b"foob"), "Zm9vYg==");
            assert_eq!(encode(b"fooba"), "Zm9vYmE=");
            assert_eq!(encode(b"foobar"), "Zm9vYmFy");
        }
    }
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
    }

    #[test]
    fn ws_accept_known_vector() {
        // RFC 6455 example.
        let got = ws_accept_key("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(got, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
