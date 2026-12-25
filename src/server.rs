//! HTTP front door: serves the embedded web client and upgrades `/ws`.

use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::Duration;

use crate::hub::Hub;
use crate::log;
use crate::platform;
use crate::rtc::RtcHandle;
use crate::session;
use crate::ws;

/// Everything a connection handler needs.
pub struct Context {
    pub hub: Arc<Hub>,
    /// UDP transport, when it could be started.
    pub rtc: Option<RtcHandle>,
    pub version: &'static str,
    /// Optional access code required as `?code=...`; empty = open.
    pub access_code: String,
    pub next_session: AtomicU64,
}

macro_rules! asset {
    ($path:literal) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/web/", $path)).as_slice()
    };
}

/// Embedded static files: (URL path, content type, bytes).
static ASSETS: &[(&str, &str, &[u8])] = &[
    ("/", "text/html; charset=utf-8", asset!("index.html")),
    ("/app.css", "text/css; charset=utf-8", asset!("app.css")),
    ("/app.js", "text/javascript; charset=utf-8", asset!("dist/app.js")),
    ("/manifest.webmanifest", "application/manifest+json", asset!("manifest.webmanifest")),
    ("/icon.svg", "image/svg+xml", asset!("icon.svg")),
    ("/icon-180.png", "image/png", asset!("icon-180.png")),
    ("/icon-192.png", "image/png", asset!("icon-192.png")),
    ("/icon-512.png", "image/png", asset!("icon-512.png")),
];

const MAX_REQUEST_HEAD: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Accepts connections forever, one thread per connection.
pub fn serve(listener: TcpListener, ctx: Arc<Context>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            // A failing accept (out of handles, network stack restarting)
            // tends to keep failing; never spin on it.
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let ctx = Arc::clone(&ctx);
        let spawned = thread::Builder::new().name("conn".into()).spawn(move || handle(&ctx, stream));
        if let Err(e) = spawned {
            log!("Cannot start a connection thread: {e}");
        }
    }
}

fn handle(ctx: &Context, mut stream: TcpStream) {
    // Pen frames are tiny and latency-critical: never wait to coalesce them.
    let _ = stream.set_nodelay(true);
    let Ok(peer) = stream.peer_addr() else { return };

    // The timeout only guards the request head; a connection that trips it
    // is dropped, so the socket is never reused after a timed-out read.
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let Some((head, leftover)) = read_request_head(&mut stream) else { return };

    let mut headers = [httparse::EMPTY_HEADER; 48];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(request.parse(&head), Ok(httparse::Status::Complete(_))) {
        return respond(&mut stream, "400 Bad Request", "text/plain", b"Bad request");
    }
    if request.method != Some("GET") {
        return respond(&mut stream, "405 Method Not Allowed", "text/plain", b"Method not allowed");
    }
    let target = request.path.unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .and_then(|h| std::str::from_utf8(h.value).ok())
    };

    if path == "/ws" {
        if !authorized(ctx, query) {
            log!("Unauthorized WebSocket request from {peer}");
            return respond(&mut stream, "401 Unauthorized", "text/plain", b"Unauthorized");
        }
        let is_upgrade = header("Upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let Some(key) = header("Sec-WebSocket-Key").filter(|_| is_upgrade) else {
            return respond(&mut stream, "400 Bad Request", "text/plain", b"WebSocket upgrade expected");
        };
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            ws::accept_key(key)
        );
        if stream.write_all(response.as_bytes()).is_err() {
            return;
        }
        // From here on reads block indefinitely; liveness is the session's job.
        let _ = stream.set_read_timeout(None);
        if !platform::ack_every_segment(&stream) {
            log!("Note: immediate TCP ACKs are unavailable for {peer}");
        }
        let Ok(read_half) = stream.try_clone() else { return };
        return session::run(ctx, stream, Cursor::new(leftover).chain(read_half), peer);
    }

    // Only the page itself is gated: it is the one URL a user types, and the
    // socket — the only thing that can move the pen — is gated above.
    if path == "/" && !authorized(ctx, query) {
        log!("Unauthorized page request from {peer}");
        return respond(&mut stream, "401 Unauthorized", "text/plain", b"Unauthorized: append ?code=<access code> to the URL");
    }
    match ASSETS.iter().find(|(p, _, _)| *p == path) {
        Some((_, content_type, body)) => respond(&mut stream, "200 OK", content_type, body),
        None => respond(&mut stream, "404 Not Found", "text/plain", b"Not found"),
    }
}

/// Reads up to the blank line ending the request head. Returns the head and
/// any bytes that were read past it.
fn read_request_head(stream: &mut TcpStream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        // Re-scan the tail only: the terminator may straddle two reads.
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = from + pos + 4;
            let leftover = buf.split_off(end);
            return Some((buf, leftover));
        }
        if buf.len() > MAX_REQUEST_HEAD {
            return None;
        }
    }
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body)).and_then(|_| stream.flush());
}

fn authorized(ctx: &Context, query: &str) -> bool {
    if ctx.access_code.is_empty() {
        return true;
    }
    let got = query_param(query, "code").unwrap_or_default();
    constant_time_eq(got.as_bytes(), ctx.access_code.as_bytes())
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| percent_decode(value))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compares without an early exit, so timing does not leak how many leading
/// bytes of a guessed access code were right.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_query_parameters() {
        assert_eq!(query_param("code=abc&x=1", "code").as_deref(), Some("abc"));
        assert_eq!(query_param("x=1&code=a%20b%2Bc+d", "code").as_deref(), Some("a b+c d"));
        assert_eq!(query_param("code", "code").as_deref(), Some(""));
        assert_eq!(query_param("x=1", "code"), None);
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn every_asset_is_embedded() {
        for (path, _, body) in ASSETS {
            assert!(!body.is_empty(), "{path} is empty");
        }
    }
}
