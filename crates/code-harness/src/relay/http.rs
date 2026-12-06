//! Minimal loopback HTTP/1.1 Streamable HTTP handler for the MCP relay.
//!
//! Security controls:
//! - Strict `Host` verification requiring explicit `:<port>` and rejecting duplicates.
//! - Rejects duplicate `Content-Length` and simultaneous `Transfer-Encoding` + `Content-Length`.
//! - Rejects any `Origin` header (prevents cross-origin browser/DNS-rebinding requests).
//! - Requires valid `Authorization: Bearer <token>` on `/mcp` (never logged).
//! - Handles `GET /.well-known/oauth-protected-resource*` (404), `GET /mcp` (405),
//!   `DELETE /mcp` (204 without Content-Length), and `POST /mcp` (JSON-RPC 2.0).

use crate::relay::{
    dispatch::{RelayBackend, dispatch_rpc},
    tokens::TokenRegistry,
};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

struct ParsedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

pub(super) async fn handle_connection(
    mut socket: TcpStream,
    port: u16,
    tokens: Arc<TokenRegistry>,
    backend: Arc<dyn RelayBackend>,
    cancel: CancellationToken,
) {
    let parsed = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(IO_TIMEOUT, read_http_request(&mut socket)) => match res {
            Ok(Ok(req)) => req,
            Ok(Err((status, msg))) => {
                let _ = write_response_timed(&mut socket, status, Some("text/plain; charset=utf-8"), msg.as_bytes(), &[]).await;
                return;
            }
            Err(_) => {
                let _ = write_response_timed(&mut socket, "408 Request Timeout", Some("text/plain"), b"timeout", &[]).await;
                return;
            }
        }
    };

    if !host_is_loopback(parsed.headers.get("host").map(String::as_str), port) {
        let _ = write_response_timed(
            &mut socket,
            "403 Forbidden",
            Some("text/plain"),
            b"invalid host",
            &[],
        )
        .await;
        return;
    }
    if parsed.headers.contains_key("origin") {
        let _ = write_response_timed(
            &mut socket,
            "403 Forbidden",
            Some("text/plain"),
            b"cross-origin requests are forbidden",
            &[],
        )
        .await;
        return;
    }

    // `agy` probes RFC 9728 OAuth protected-resource metadata without Authorization.
    // Returning 404 tells it no OAuth flow is configured so it uses the static Bearer header.
    if parsed.method == "GET"
        && parsed
            .path
            .starts_with("/.well-known/oauth-protected-resource")
    {
        let _ =
            write_response_timed(&mut socket, "404 Not Found", Some("text/plain"), b"", &[]).await;
        return;
    }

    if parsed.path != "/mcp" {
        let _ = write_response_timed(
            &mut socket,
            "404 Not Found",
            Some("text/plain"),
            b"not found",
            &[],
        )
        .await;
        return;
    }

    if cancel.is_cancelled() {
        return;
    }
    let Some(token_str) = extract_bearer(parsed.headers.get("authorization").map(String::as_str))
    else {
        let _ = write_response_timed(
            &mut socket,
            "401 Unauthorized",
            Some("text/plain"),
            b"unauthorized",
            &[("WWW-Authenticate", "Bearer")],
        )
        .await;
        return;
    };
    let Some(scope) = tokens.authenticate(token_str) else {
        let _ = write_response_timed(
            &mut socket,
            "401 Unauthorized",
            Some("text/plain"),
            b"invalid or expired session token",
            &[("WWW-Authenticate", "Bearer")],
        )
        .await;
        return;
    };

    match parsed.method.as_str() {
        // `opencode` probes `GET /mcp` for optional server-initiated SSE stream.
        "GET" => {
            let _ = write_response_timed(
                &mut socket,
                "405 Method Not Allowed",
                Some("text/plain"),
                b"SSE stream not offered",
                &[("Allow", "POST, DELETE")],
            )
            .await;
        }
        // RFC 9112 §6.3: 204 responses MUST NOT send Content-Length.
        "DELETE" => {
            let _ = write_response_timed(&mut socket, "204 No Content", None, b"", &[]).await;
        }
        "POST" => {
            let frame: Value = match serde_json::from_slice::<Value>(&parsed.body) {
                Ok(val) if val.is_object() => val,
                _ => {
                    let body = br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#;
                    let _ = write_response_timed(
                        &mut socket,
                        "400 Bad Request",
                        Some("application/json"),
                        body,
                        &[],
                    )
                    .await;
                    return;
                }
            };
            let dispatched = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = dispatch_rpc(&backend, &scope, &frame) => res,
            };
            match dispatched {
                None => {
                    let _ = write_response_timed(
                        &mut socket,
                        "202 Accepted",
                        Some("application/json"),
                        b"",
                        &[],
                    )
                    .await;
                }
                Some(reply) => {
                    let payload = serde_json::to_vec(&reply).unwrap_or_default();
                    let session_hdr = scope.session_id();
                    let extra = if is_safe_header_value(session_hdr) && !session_hdr.is_empty() {
                        vec![("Mcp-Session-Id", session_hdr)]
                    } else {
                        Vec::new()
                    };
                    let _ = write_response_timed(
                        &mut socket,
                        "200 OK",
                        Some("application/json"),
                        &payload,
                        &extra,
                    )
                    .await;
                }
            }
        }
        _ => {
            let _ = write_response_timed(
                &mut socket,
                "405 Method Not Allowed",
                Some("text/plain"),
                b"method not allowed",
                &[("Allow", "POST, DELETE")],
            )
            .await;
        }
    }
}

fn host_is_loopback(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    let lower = host.trim().to_ascii_lowercase();
    lower == format!("127.0.0.1:{port}")
        || lower == format!("localhost:{port}")
        || lower == format!("[::1]:{port}")
}

fn is_safe_header_value(val: &str) -> bool {
    !val.bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || b < 0x20 || b == 0x7f)
}

fn extract_bearer(header: Option<&str>) -> Option<&str> {
    let value = header?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

async fn read_http_request(
    socket: &mut TcpStream,
) -> Result<ParsedRequest, (&'static str, &'static str)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(("431 Request Header Fields Too Large", "headers too large"));
        }
        let n = socket
            .read(&mut chunk)
            .await
            .map_err(|_| ("400 Bad Request", "read failed"))?;
        if n == 0 {
            return Err(("400 Bad Request", "empty request"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_text = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| ("400 Bad Request", "invalid header UTF-8"))?;
    let mut lines = header_text.split("\r\n");
    let req_line = lines
        .next()
        .ok_or(("400 Bad Request", "missing request line"))?;
    if req_line.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err((
            "400 Bad Request",
            "invalid control character in request line",
        ));
    }
    let mut parts = req_line.split(' ');
    let method_raw = parts.next().ok_or(("400 Bad Request", "missing method"))?;
    let raw_target = parts.next().ok_or(("400 Bad Request", "missing target"))?;
    let version = parts
        .next()
        .ok_or(("400 Bad Request", "missing HTTP version"))?;
    if parts.next().is_some() {
        return Err(("400 Bad Request", "malformed request line"));
    }
    if method_raw.is_empty() || !method_raw.bytes().all(is_http_tchar) {
        return Err(("400 Bad Request", "invalid HTTP method"));
    }
    if raw_target.is_empty() || !raw_target.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(("400 Bad Request", "invalid request target"));
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(("400 Bad Request", "unsupported HTTP version"));
    }
    let method = method_raw.to_owned();
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.contains('\n') || line.contains('\r') {
            return Err(("400 Bad Request", "invalid header line break"));
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(("400 Bad Request", "malformed header line"));
        };
        if k.is_empty() || k.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(("400 Bad Request", "invalid header name"));
        }
        let key = k.to_ascii_lowercase();
        let val = v.trim().to_owned();
        if matches!(
            key.as_str(),
            "host" | "content-length" | "transfer-encoding" | "authorization" | "origin"
        ) && headers.contains_key(&key)
        {
            return Err(("400 Bad Request", "duplicate security-sensitive header"));
        }
        headers.insert(key, val);
    }

    let has_te = headers.contains_key("transfer-encoding");
    let has_cl = headers.contains_key("content-length");
    if has_te && has_cl {
        return Err((
            "400 Bad Request",
            "conflicting Transfer-Encoding and Content-Length",
        ));
    }

    let trailing = buf[(header_end + 4)..].to_vec();
    let body = if let Some(te) = headers.get("transfer-encoding") {
        if !te.trim().eq_ignore_ascii_case("chunked") {
            return Err(("400 Bad Request", "unsupported transfer-encoding"));
        }
        read_chunked_body(socket, trailing).await?
    } else if let Some(len_str) = headers.get("content-length") {
        if len_str.is_empty() || !len_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(("400 Bad Request", "invalid content-length"));
        }
        let content_len: usize = len_str
            .parse()
            .map_err(|_| ("400 Bad Request", "invalid content-length"))?;
        if content_len > MAX_BODY_BYTES {
            return Err(("413 Payload Too Large", "body exceeds limit"));
        }
        let mut body = trailing;
        while body.len() < content_len {
            let n = socket
                .read(&mut chunk)
                .await
                .map_err(|_| ("400 Bad Request", "body read failed"))?;
            if n == 0 {
                return Err(("400 Bad Request", "truncated body"));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        body
    } else {
        // Without Content-Length or Transfer-Encoding, HTTP/1.1 requests carry no body.
        Vec::new()
    };

    Ok(ParsedRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn read_chunked_body(
    socket: &mut TcpStream,
    mut raw: Vec<u8>,
) -> Result<Vec<u8>, (&'static str, &'static str)> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];

    loop {
        let crlf = loop {
            if let Some(pos) = find_crlf(&raw) {
                break pos;
            }
            if raw.len() > 1024 {
                return Err(("400 Bad Request", "chunk size line too long"));
            }
            let n = socket
                .read(&mut tmp)
                .await
                .map_err(|_| ("400 Bad Request", "chunk read failed"))?;
            if n == 0 {
                return Err(("400 Bad Request", "truncated chunked body"));
            }
            raw.extend_from_slice(&tmp[..n]);
        };

        let size_line = std::str::from_utf8(&raw[..crlf])
            .map_err(|_| ("400 Bad Request", "invalid chunk size"))?;
        if size_line.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Err(("400 Bad Request", "bare line break in chunk size"));
        }
        let size_hex = match size_line.split_once(';') {
            Some((before, _)) => before.trim_end_matches([' ', '\t']),
            None => size_line,
        };
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(("400 Bad Request", "bad chunk hex size"));
        }
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| ("400 Bad Request", "bad chunk hex size"))?;
        raw.drain(..(crlf + 2));

        if chunk_size == 0 {
            // Consume and validate the complete trailer section terminated by an empty CRLF line.
            const MAX_TRAILER_BYTES: usize = 4096;
            let mut trailer_seen = 0usize;
            loop {
                let line_end = loop {
                    if let Some(pos) = find_crlf(&raw) {
                        break pos;
                    }
                    if trailer_seen + raw.len() > MAX_TRAILER_BYTES {
                        return Err(("400 Bad Request", "chunked trailer exceeds limit"));
                    }
                    let n = socket
                        .read(&mut tmp)
                        .await
                        .map_err(|_| ("400 Bad Request", "chunked trailer read failed"))?;
                    if n == 0 {
                        return Err(("400 Bad Request", "truncated chunked terminator"));
                    }
                    raw.extend_from_slice(&tmp[..n]);
                };
                if line_end == 0 {
                    raw.drain(..2);
                    return Ok(out);
                }
                if raw[..line_end].iter().any(|&b| b == b'\r' || b == b'\n') {
                    return Err(("400 Bad Request", "invalid chunked trailer line break"));
                }
                trailer_seen = trailer_seen.saturating_add(line_end + 2);
                if trailer_seen > MAX_TRAILER_BYTES {
                    return Err(("400 Bad Request", "chunked trailer exceeds limit"));
                }
                raw.drain(..(line_end + 2));
            }
        }
        if out.len().saturating_add(chunk_size) > MAX_BODY_BYTES {
            return Err(("413 Payload Too Large", "chunked body exceeds limit"));
        }

        while raw.len() < chunk_size + 2 {
            let n = socket
                .read(&mut tmp)
                .await
                .map_err(|_| ("400 Bad Request", "chunk payload read failed"))?;
            if n == 0 {
                return Err(("400 Bad Request", "truncated chunk payload"));
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        if &raw[chunk_size..chunk_size + 2] != b"\r\n" {
            return Err(("400 Bad Request", "chunk payload missing CRLF terminator"));
        }
        out.extend_from_slice(&raw[..chunk_size]);
        raw.drain(..(chunk_size + 2));
    }
}

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

async fn write_response_timed(
    socket: &mut TcpStream,
    status: &str,
    content_type: Option<&str>,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    tokio::time::timeout(
        IO_TIMEOUT,
        write_response(socket, status, content_type, body, extra_headers),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "response write timeout"))?
}

async fn write_response(
    socket: &mut TcpStream,
    status: &str,
    content_type: Option<&str>,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nCache-Control: no-store\r\nConnection: close\r\n");
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in extra_headers {
        if is_safe_header_value(k) && is_safe_header_value(v) {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        socket.write_all(body).await?;
    }
    socket.flush().await
}
