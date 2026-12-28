//! HTTP/1.1, both ways, for `for-youd` and `for-you`: the daemon's
//! loopback server (persistent keep-alive for request/response exchanges with
//! idle timeout and connection cap; event streams still end when the connection
//! closes) and pooled keep-alive client over plain TCP and TLS (`curl`: the
//! system's libcurl and its trust store).
use crate::abort::{Abort, AbortGuard, WakeFd};
use crate::error::GhostError;
use serde_json::Value;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, IoSlice, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;
const MAX_SERVER_CONNECTIONS: usize = 128;
const KEEP_ALIVE_BUSY_THRESHOLD: usize = (MAX_SERVER_CONNECTIONS * 3) / 4;
const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_KEEP_ALIVE_REQUESTS: usize = 1000;
const POOL_IDLE_TTL: Duration = Duration::from_secs(45);
const POOL_MAX_IDLE: usize = 16;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
#[cfg(test)]
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;
#[cfg(test)]
const MAX_SSE_EVENT_BYTES: usize = 16 * 1024 * 1024;
/// A peer that stops mid-request, or stops reading a response, is dropped after this.
const IO_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(target_os = "linux")]
const POLL_RDHUP: libc::c_short = libc::POLLRDHUP;
#[cfg(not(target_os = "linux"))]
const POLL_RDHUP: libc::c_short = 0;

/// Enable OS TCP keepalive probes when read timeouts are disabled so dead peers are still detected.
fn enable_tcp_keepalive(socket: &TcpStream) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const TCP_KEEPIDLE_OPT: libc::c_int = libc::TCP_KEEPALIVE;
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    const TCP_KEEPIDLE_OPT: libc::c_int = libc::TCP_KEEPIDLE;

    let fd = socket.as_raw_fd();
    let one: libc::c_int = 1;
    let idle: libc::c_int = 30;
    let interval: libc::c_int = 10;
    let count: libc::c_int = 3;
    let len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `fd` is a valid open socket owned by `socket` and each optval points to a `c_int`.
    unsafe {
        let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, (&raw const one).cast(), len);
        let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, TCP_KEEPIDLE_OPT, (&raw const idle).cast(), len);
        let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, (&raw const interval).cast(), len);
        let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, (&raw const count).cast(), len);
    }
}

/// Parse an HTTP `Retry-After` header (delta-seconds or RFC 9110 IMF-fixdate), capped at `MAX_RETRY_AFTER`.
pub(crate) fn parse_retry_after(headers: &[(String, String)]) -> Option<Duration> {
    let raw = headers.iter().find(|(k, _)| k == "retry-after").map(|(_, v)| v.trim()).filter(|v| !v.is_empty())?;
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    let target = parse_http_date(raw)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target.saturating_sub(now)).min(MAX_RETRY_AFTER))
}

/// Compute a jittered retry delay respecting `retry_after` when present and bounded by `cap`.
pub(crate) fn retry_delay(base: Duration, retry_after: Option<Duration>, cap: Duration) -> Duration {
    let rand = u64::from_le_bytes(crate::random::bytes::<8>());
    if let Some(after) = retry_after {
        if after.is_zero() {
            return Duration::ZERO;
        }
        let floor = after.min(cap);
        let jitter = Duration::from_millis(rand % 251);
        return floor.saturating_add(jitter).min(cap);
    }
    let base_ms = u64::try_from(base.min(cap).as_millis()).unwrap_or(u64::MAX);
    if base_ms <= 1 {
        return Duration::from_millis(base_ms);
    }
    let half = base_ms / 2;
    let span = (base_ms - half).max(1);
    Duration::from_millis(half + (rand % (span + 1))).min(cap)
}

/// Parse IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`) into Unix seconds.
fn parse_http_date(raw: &str) -> Option<u64> {
    let (_, rest) = raw.split_once(',')?;
    let mut parts = rest.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month: u32 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let tz = parts.next()?;
    if tz != "GMT" || parts.next().is_some() || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    let mut hms = time.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3600 + minute * 60 + second.min(59))
}

fn connection_header_has(headers: &[(String, String)], token: &str) -> bool {
    headers.iter().filter(|(k, _)| k == "connection").flat_map(|(_, v)| v.split(',')).any(|part| part.trim().eq_ignore_ascii_case(token))
}

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

fn has_crlf_or_nul(text: &str) -> bool {
    text.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn validate_outgoing(method: &str, target: &str, host: &str, headers: &[(&str, &str)]) -> io::Result<()> {
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || target.is_empty()
        || !target.starts_with('/')
        || target.bytes().any(|b| b <= b' ' || b == 0x7f)
        || host.is_empty()
        || has_crlf_or_nul(host)
        || host.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(bad("invalid outgoing request line or host"));
    }
    for (name, value) in headers {
        if name.is_empty() || name.bytes().any(|b| b <= b' ' || b == b':' || b == 0x7f) || has_crlf_or_nul(value) {
            return Err(bad("invalid outgoing header"));
        }
    }
    Ok(())
}

/// A connection: the socket itself, or TLS over it.
pub(crate) enum Connection {
    Plain(TcpStream),
    Tls(crate::curl::Stream),
}

impl Connection {
    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(socket) => socket,
            Self::Tls(stream) => stream.socket(),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout.is_none() {
            enable_tcp_keepalive(self.socket());
        }
        match self {
            Self::Plain(socket) => socket.set_read_timeout(timeout),
            Self::Tls(stream) => {
                stream.set_read_timeout(timeout);
                Ok(())
            }
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(socket) => socket.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Read bytes through `\n` into `out`, refusing before buffering past `max` bytes total.
fn read_line_bounded<R: Read>(reader: &mut BufReader<R>, out: &mut Vec<u8>, max: usize, label: &str) -> io::Result<usize> {
    let mut added = 0;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok(added);
        }
        let (take, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        if out.len() + take > max {
            return Err(bad(label));
        }
        out.extend_from_slice(&available[..take]);
        reader.consume(take);
        added += take;
        if done {
            return Ok(added);
        }
    }
}

/// Bytes up to and including the blank line that ends a head.
/// Returns `UnexpectedEof` only when zero bytes were received (clean idle close before a response/request);
/// a disconnect mid-head returns `InvalidData` so callers never retry a half-answered request.
fn read_head(reader: &mut BufReader<Connection>) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        if read_line_bounded(reader, &mut head, MAX_HEAD_BYTES, "head too large")? == 0 {
            if before == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed before a full head"));
            }
            return Err(bad("connection closed mid-head"));
        }
        let line = &head[before..];
        if line == b"\r\n" || line == b"\n" {
            return Ok(head);
        }
    }
}

enum Framing {
    Length(u64),
    Chunked { left: u64, done: bool },
    UntilClose,
}

/// A message body as its framing delimits it.
pub(crate) struct Body {
    reader: BufReader<Connection>,
    framing: Framing,
}

impl Body {
    fn chunk_size(&mut self) -> io::Result<u64> {
        let mut raw = Vec::new();
        if read_line_bounded(&mut self.reader, &mut raw, MAX_CHUNK_LINE_BYTES, "bad chunk size")? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk size missing"));
        }
        let line = std::str::from_utf8(&raw).map_err(|_| bad("bad chunk size"))?;
        let size = line.trim().split(';').next().unwrap_or("");
        if size.is_empty() || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad("bad chunk size"));
        }
        u64::from_str_radix(size, 16).map_err(|_| bad("bad chunk size"))
    }
}

impl Read for Body {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        match &mut self.framing {
            Framing::UntilClose => self.reader.read(buffer),
            Framing::Length(left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let want = buffer.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let read = self.reader.read(&mut buffer[..want])?;
                if read == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "body ended early"));
                }
                *left -= read as u64;
                Ok(read)
            }
            Framing::Chunked { done: true, .. } => Ok(0),
            Framing::Chunked { left, .. } if *left == 0 => {
                let size = self.chunk_size()?;
                if size == 0 {
                    // Trailers, then the blank line.
                    let mut raw = Vec::new();
                    loop {
                        let before = raw.len();
                        if read_line_bounded(&mut self.reader, &mut raw, MAX_HEAD_BYTES, "trailers too large")? == 0 {
                            break;
                        }
                        let line = &raw[before..];
                        if line == b"\r\n" || line == b"\n" {
                            break;
                        }
                    }
                    self.framing = Framing::Chunked { left: 0, done: true };
                    return Ok(0);
                }
                self.framing = Framing::Chunked { left: size, done: false };
                self.read(buffer)
            }
            Framing::Chunked { left, .. } => {
                let want = buffer.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let read = self.reader.read(&mut buffer[..want])?;
                if read == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk ended early"));
                }
                *left -= read as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    self.reader.read_exact(&mut crlf)?;
                    if crlf != *b"\r\n" {
                        return Err(bad("bad chunk terminator"));
                    }
                }
                Ok(read)
            }
        }
    }
}

fn framing(headers: &[(String, String)], default: Framing) -> io::Result<Framing> {
    let get = |name: &str| headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
    if get("transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked")) {
        return Ok(Framing::Chunked { left: 0, done: false });
    }
    let mut length: Option<u64> = None;
    for (key, value) in headers {
        if key == "content-length" {
            let parsed: u64 = value.trim().parse().map_err(|_| bad("bad content-length"))?;
            if let Some(prev) = length
                && prev != parsed
            {
                return Err(bad("conflicting content-length"));
            }
            length = Some(parsed);
        }
    }
    match length {
        Some(n) => Ok(Framing::Length(n)),
        None => Ok(default),
    }
}

fn lowercase_headers(parsed: &[httparse::Header<'_>]) -> Vec<(String, String)> {
    parsed.iter().map(|header| (header.name.to_ascii_lowercase(), String::from_utf8_lossy(header.value).trim().to_string())).collect()
}

/// `%XX` decoded as UTF-8; None when the encoding or the text is invalid.
pub(crate) fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let pair = text.get(at + 1..at + 3)?;
            out.push(u8::from_str_radix(pair, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ── Server ──────────────────────────────────────────────────────────────

/// Shared keep-alive handoff between one `Request`, its `Responder`, and the connection loop.
struct ConnSlot {
    allow_keep_alive: bool,
    body_done: AtomicBool,
    keep_alive_sent: AtomicBool,
    reader: Mutex<Option<BufReader<Connection>>>,
}

pub struct Request {
    pub(crate) method: String,
    /// The path as sent, without its query.
    pub path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    #[allow(dead_code)]
    pub(crate) peer: SocketAddr,
    body: Option<Body>,
    conn: Arc<ConnSlot>,
}

impl Request {
    /// A header's value, by lowercase name.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// Every value sent for a header, by lowercase name.
    pub(crate) fn headers<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers.iter().filter(move |(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// A query parameter's decoded value; the first when repeated.
    pub(crate) fn query(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// The path's non-empty segments, still percent-encoded.
    pub(crate) fn segments(&self) -> Vec<&str> {
        self.path.split('/').filter(|segment| !segment.is_empty()).collect()
    }

    /// The whole body, refused past `max` bytes before it is held, and when empty.
    pub fn read_body(&mut self, max: usize) -> Result<Vec<u8>, GhostError> {
        let bytes = self.read_optional_body(max)?;
        if bytes.is_empty() {
            return Err(GhostError::invalid("Request body is required."));
        }
        Ok(bytes)
    }

    /// The whole body, refused past `max` bytes before it is held; empty bodies return `Ok(Vec::new())`.
    pub fn read_optional_body(&mut self, max: usize) -> Result<Vec<u8>, GhostError> {
        let too_large = || GhostError::new("payload_too_large", "Request body is too large.", 413);
        let Some(mut body) = self.body.take() else { return Ok(Vec::new()) };
        if matches!(body.framing, Framing::Length(length) if length > max as u64) {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        (&mut body)
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| GhostError::invalid(format!("Could not read the request body: {error}")))?;
        if bytes.len() > max {
            return Err(too_large());
        }
        if matches!(body.framing, Framing::Length(0) | Framing::Chunked { done: true, .. }) {
            *self.conn.reader.lock().unwrap() = Some(body.reader);
            self.conn.body_done.store(true, Ordering::Release);
        }
        Ok(bytes)
    }
}

/// Answers one request, once.
pub struct Responder {
    stream: TcpStream,
    headers: Vec<(String, String)>,
    done: Arc<AtomicBool>,
    wake: Mutex<Option<Arc<WakeFd>>>,
    conn: Arc<ConnSlot>,
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.finish_watch();
    }
}

/// The reason phrase of each status the daemon answers with.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

impl Responder {
    fn finish_watch(&self) {
        self.done.store(true, Ordering::Release);
        if let Some(wake) = self.wake.lock().unwrap().as_ref() {
            wake.wake();
        }
    }

    /// A header every answer to this request carries (CORS, `WWW-Authenticate`).
    pub(crate) fn set_header(&mut self, name: &str, value: &str) {
        self.headers.push((name.to_string(), value.to_string()));
    }

    fn head(&self, status: u16, connection: &str, headers: &[(&str, &str)]) -> String {
        let mut head = format!("HTTP/1.1 {status} {}\r\nconnection: {connection}\r\n", reason(status));
        for (name, value) in self.headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).chain(headers.iter().copied()) {
            if !has_crlf_or_nul(name) && !has_crlf_or_nul(value) {
                let _ = write!(head, "{name}: {value}\r\n");
            }
        }
        head.push_str("\r\n");
        head
    }

    /// A whole response. A peer that has gone away is not an error worth a caller's time.
    pub fn bytes(mut self, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        self.finish_watch();
        let keep_alive = self.conn.allow_keep_alive && self.conn.body_done.load(Ordering::Acquire) && status != 413;
        let connection = if keep_alive { "keep-alive" } else { "close" };
        let length = body.len().to_string();
        let mut all = headers.to_vec();
        all.push(("content-length", &length));
        let head = self.head(status, connection, &all);
        if write_both(&mut self.stream, head.as_bytes(), body).is_ok() && keep_alive {
            self.conn.keep_alive_sent.store(true, Ordering::Release);
        } else {
            let _ = self.stream.shutdown(Shutdown::Write);
        }
    }

    pub(crate) fn json(self, status: u16, body: &Value) {
        self.bytes(status, &[("content-type", "application/json; charset=utf-8"), ("cache-control", "no-store")], body.to_string().as_bytes());
    }

    /// The `{ error: { message, code } }` envelope every client parses.
    pub(crate) fn error(self, error: &GhostError) {
        let body = serde_json::json!({ "error": { "message": error.message, "code": error.code } });
        self.json(error.status, &body);
    }

    #[cfg(test)]
    pub(crate) fn empty(self, status: u16) {
        self.bytes(status, &[], b"");
    }

    /// Start an event stream; it ends when the returned writer is dropped.
    pub fn event_stream(mut self) -> io::Result<EventStream> {
        self.finish_watch();
        let head = self.head(
            200,
            "close",
            &[
                ("content-type", "text/event-stream; charset=utf-8"),
                ("cache-control", "no-store"),
                // Local only, but a proxy in front of the daemon must not buffer the turn.
                ("x-accel-buffering", "no"),
            ],
        );
        self.stream.write_all(head.as_bytes())?;
        Ok(EventStream { stream: self.stream.try_clone()? })
    }

    /// A signal that fires when the peer closes its end before the answer: a
    /// request whose work is only for that caller stops with it. Blocks in
    /// `poll` with zero timer wakeups and exits immediately via `eventfd` as
    /// soon as this `Responder` answers or drops.
    pub(crate) fn peer_gone(&self) -> io::Result<Abort> {
        let abort = Abort::new();
        if self.done.load(Ordering::Acquire) {
            return Ok(abort);
        }
        let wake = {
            let mut slot = self.wake.lock().unwrap();
            match slot.as_ref() {
                Some(existing) => existing.clone(),
                None => {
                    let created = Arc::new(WakeFd::new()?);
                    *slot = Some(created.clone());
                    created
                }
            }
        };
        if self.done.load(Ordering::Acquire) {
            wake.wake();
            return Ok(abort);
        }
        let signal = abort.clone();
        let stream = self.stream.try_clone()?;
        let done = self.done.clone();
        std::thread::Builder::new().spawn(move || {
            let mut pfds = [
                libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN | POLL_RDHUP, revents: 0 },
                libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            while !done.load(Ordering::Acquire) {
                pfds[0].revents = 0;
                pfds[1].revents = 0;
                // SAFETY: both descriptors are owned by `stream` and `wake` for the duration of this loop.
                let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if ready < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    signal.abort();
                    break;
                }
                if pfds[1].revents != 0 || done.load(Ordering::Acquire) {
                    break;
                }
                if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL | POLL_RDHUP) != 0 {
                    signal.abort();
                    break;
                }
                if pfds[0].revents & libc::POLLIN != 0 {
                    let mut byte = [0u8; 1];
                    // SAFETY: peeking one byte without consuming or mutating socket timeouts.
                    let n = unsafe { libc::recv(stream.as_raw_fd(), byte.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
                    if n == 0 {
                        signal.abort();
                        break;
                    }
                    if n > 0 {
                        break;
                    }
                    let err = io::Error::last_os_error().kind();
                    if err != io::ErrorKind::WouldBlock && err != io::ErrorKind::Interrupted {
                        signal.abort();
                        break;
                    }
                }
            }
            drop(stream);
        })?;
        Ok(abort)
    }
}

pub struct EventStream {
    stream: TcpStream,
}

impl EventStream {
    /// Write one frame; an error means the client is gone or stopped reading.
    pub fn write(&mut self, frame: &str) -> io::Result<()> {
        self.stream.write_all(frame.as_bytes())
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Write `head` followed by `body` with vectored I/O so large bodies are never copied.
fn write_both(stream: &mut TcpStream, mut head: &[u8], mut body: &[u8]) -> io::Result<()> {
    while !head.is_empty() || !body.is_empty() {
        let written = if head.is_empty() {
            stream.write(body)
        } else if body.is_empty() {
            stream.write(head)
        } else {
            stream.write_vectored(&[IoSlice::new(head), IoSlice::new(body)])
        };
        match written {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write response")),
            Ok(count) => {
                if count >= head.len() {
                    body = &body[count - head.len()..];
                    head = &[];
                } else {
                    head = &head[count..];
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let decode = |text: &str| percent_decode(&text.replace('+', " "));
            Some((decode(key)?, decode(value)?))
        })
        .collect()
}

/// Wait for the next request on an idle keep-alive socket, waking immediately on server shutdown or peer EOF.
fn wait_next_request(reader: &BufReader<Connection>, stop_wake: &WakeFd, stopped: &Abort, idle_timeout: Duration) -> bool {
    if !reader.buffer().is_empty() {
        return !stopped.is_aborted();
    }
    let fd = reader.get_ref().socket().as_raw_fd();
    let deadline = Instant::now() + idle_timeout;
    let mut pfds = [
        libc::pollfd { fd, events: libc::POLLIN | POLL_RDHUP, revents: 0 },
        libc::pollfd { fd: stop_wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
    ];
    loop {
        if stopped.is_aborted() {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let timeout_ms = libc::c_int::try_from(remaining.as_millis().max(1)).unwrap_or(libc::c_int::MAX);
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        // SAFETY: both descriptors are live for the duration of this call.
        let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if ready == 0 || pfds[1].revents != 0 || stopped.is_aborted() {
            return false;
        }
        if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return false;
        }
        if pfds[0].revents & (libc::POLLIN | POLL_RDHUP) != 0 {
            let mut byte = [0u8; 1];
            // SAFETY: peeking one byte without consuming it to distinguish a new request from clean EOF.
            let n = unsafe { libc::recv(fd, byte.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
            if n > 0 {
                return true;
            }
            if n == 0 {
                return false;
            }
            let err = io::Error::last_os_error().kind();
            if err != io::ErrorKind::WouldBlock && err != io::ErrorKind::Interrupted {
                return false;
            }
        }
    }
}

fn accept_next(
    mut reader: BufReader<Connection>,
    peer: SocketAddr,
    server_allows_keep_alive: bool,
) -> io::Result<(Request, Responder, Arc<ConnSlot>)> {
    reader.get_ref().set_read_timeout(Some(IO_TIMEOUT))?;
    let mut writer = reader.get_ref().socket().try_clone()?;
    let head = read_head(&mut reader)?;
    let mut slots = [httparse::EMPTY_HEADER; 96];
    let mut parsed = httparse::Request::new(&mut slots);
    if !parsed.parse(&head).map_err(|_| bad("malformed request"))?.is_complete() {
        return Err(bad("incomplete request"));
    }
    let version = parsed.version.unwrap_or(1);
    let method = parsed.method.unwrap_or("GET").to_string();
    let target = parsed.path.unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers = lowercase_headers(parsed.headers);
    let client_keep_alive = if version == 0 { connection_header_has(&headers, "keep-alive") } else { !connection_header_has(&headers, "close") };
    let allow_keep_alive = server_allows_keep_alive && client_keep_alive;
    let framing = framing(&headers, Framing::Length(0))?;
    if headers.iter().any(|(key, value)| key == "expect" && value.eq_ignore_ascii_case("100-continue")) {
        writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let (body, conn) = if matches!(framing, Framing::Length(0)) {
        (
            None,
            Arc::new(ConnSlot {
                allow_keep_alive,
                body_done: AtomicBool::new(true),
                keep_alive_sent: AtomicBool::new(false),
                reader: Mutex::new(Some(reader)),
            }),
        )
    } else {
        (
            Some(Body { reader, framing }),
            Arc::new(ConnSlot {
                allow_keep_alive,
                body_done: AtomicBool::new(false),
                keep_alive_sent: AtomicBool::new(false),
                reader: Mutex::new(None),
            }),
        )
    };
    let request = Request { method, path: path.to_string(), query: parse_query(query), headers, peer, body, conn: conn.clone() };
    let responder =
        Responder { stream: writer, headers: Vec::new(), done: Arc::new(AtomicBool::new(false)), wake: Mutex::new(None), conn: conn.clone() };
    Ok((request, responder, conn))
}

/// A listening server; dropping the handle does not stop it, `close` does.
pub struct Server {
    pub(crate) address: SocketAddr,
    stop: Abort,
    stop_wake: Arc<WakeFd>,
}

impl Server {
    /// Bind and serve: each connection runs on its own thread (bounded at `MAX_SERVER_CONNECTIONS`)
    /// and reuses persistent HTTP/1.1 keep-alive connections up to `KEEP_ALIVE_IDLE_TIMEOUT`.
    pub fn start(address: SocketAddr, handle: impl Fn(Request, Responder) + Send + Sync + 'static) -> io::Result<Server> {
        let listener = TcpListener::bind(address)?;
        let address = listener.local_addr()?;
        let stop = Abort::new();
        let stopped = stop.clone();
        let stop_wake = Arc::new(WakeFd::new()?);
        let stop_wake_srv = stop_wake.clone();
        let handle = Arc::new(handle);
        let active = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            struct ActiveGuard(Arc<AtomicUsize>);
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                }
            }
            for connection in listener.incoming() {
                if stopped.is_aborted() {
                    break;
                }
                let Ok(stream) = connection else { continue };
                let Ok(peer) = stream.peer_addr() else { continue };
                if active.fetch_add(1, Ordering::AcqRel) >= MAX_SERVER_CONNECTIONS {
                    active.fetch_sub(1, Ordering::AcqRel);
                    drop(stream);
                    continue;
                }
                let handle = handle.clone();
                let active_count = active.clone();
                let active_guard = ActiveGuard(active.clone());
                let stopped = stopped.clone();
                let stop_wake = stop_wake_srv.clone();
                let _ = std::thread::Builder::new().spawn(move || {
                    let _guard = active_guard;
                    if stream.set_nodelay(true).is_err() || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err() {
                        return;
                    }
                    let mut reader = BufReader::new(Connection::Plain(stream));
                    for served in 0..MAX_KEEP_ALIVE_REQUESTS {
                        if served > 0 && !wait_next_request(&reader, &stop_wake, &stopped, KEEP_ALIVE_IDLE_TIMEOUT) {
                            break;
                        }
                        if stopped.is_aborted() {
                            break;
                        }
                        let allow_ka = served + 1 < MAX_KEEP_ALIVE_REQUESTS && active_count.load(Ordering::Relaxed) < KEEP_ALIVE_BUSY_THRESHOLD;
                        // A malformed request is answered with silence: nothing a
                        // request carries may take the daemon down.
                        let Ok((request, responder, slot)) = accept_next(reader, peer, allow_ka) else {
                            break;
                        };
                        handle(request, responder);
                        if !slot.keep_alive_sent.load(Ordering::Acquire) || stopped.is_aborted() {
                            break;
                        }
                        let Some(next_reader) = slot.reader.lock().unwrap().take() else {
                            break;
                        };
                        reader = next_reader;
                    }
                });
            }
        });
        Ok(Server { address, stop, stop_wake })
    }

    /// Stop accepting and wake all idle keep-alive connections. Requests already running finish on their own.
    pub(crate) fn close(&self) {
        self.stop.abort();
        self.stop_wake.wake();
        // Wake the accept loop so it sees the flag.
        let _ = TcpStream::connect_timeout(&self.address, Duration::from_secs(1));
    }
}

// ── Client ──────────────────────────────────────────────────────────────

pub struct ClientResponse {
    pub status: u16,
    #[cfg(test)]
    headers: Vec<(String, String)>,
    pub(crate) body: Body,
    _abort: Option<AbortGuard>,
}

impl ClientResponse {
    #[cfg(test)]
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// The rest of the body as text, lossily, up to `max` bytes.
    pub fn text(&mut self, max: u64) -> io::Result<String> {
        let mut bytes = Vec::new();
        (&mut self.body).take(max).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Change how long a read of the body may wait; None waits for ever.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.body.reader.get_ref().set_read_timeout(timeout)
    }
}

/// Where a request goes: a socket address, spoken to in plain HTTP (the
/// daemon on loopback), or a named host, over TLS or not.
#[derive(Clone, Copy, Debug)]
pub enum Address<'a> {
    Socket(SocketAddr),
    Named { host: &'a str, port: u16, tls: bool },
}

impl From<SocketAddr> for Address<'_> {
    fn from(address: SocketAddr) -> Self {
        Self::Socket(address)
    }
}

/// Connect to the first of `addresses` that answers.
fn connect(addresses: &[SocketAddr], timeout: Option<Duration>) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the name has no address");
    for address in addresses {
        let connected = match timeout {
            Some(timeout) => TcpStream::connect_timeout(address, timeout),
            None => TcpStream::connect(address),
        };
        match connected {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

pub struct ClientRequest<'a> {
    pub address: Address<'a>,
    pub method: &'a str,
    /// Path and query, already encoded.
    pub target: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    /// How long connecting, and each read up to the response head (a TLS handshake's among them), may take; None waits for ever.
    pub timeout: Option<Duration>,
    /// Aborting closes the connection, which ends a read in progress.
    pub abort: Option<&'a Abort>,
}

/// Send one request and read the response head; the body is read by the caller.
pub fn send(request: ClientRequest<'_>) -> io::Result<ClientResponse> {
    send_over(request, None)
}

/// `send`, with the certificates TLS trusts in place of the system's: a test's trusts its own.
fn send_over(request: ClientRequest<'_>, authority: Option<&Path>) -> io::Result<ClientResponse> {
    let plain = |stream: TcpStream| -> io::Result<Connection> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(request.timeout)?;
        stream.set_write_timeout(request.timeout)?;
        Ok(Connection::Plain(stream))
    };
    // The `host` header: the default port of the scheme is left out, as a browser leaves it.
    let named = |host: &str, port: u16, default: u16| {
        let bare = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
        if port == default { bare } else { format!("{bare}:{port}") }
    };
    let (mut stream, host) = match request.address {
        Address::Socket(address) => (plain(connect(&[address], request.timeout)?)?, address.to_string()),
        // The peer's certificate is verified against the trust store and the name asked for, and an abort ends
        // the connecting too. Nothing here can turn the verifying off.
        Address::Named { host, port, tls: true } => {
            (Connection::Tls(crate::curl::connect(host, port, request.timeout, request.abort, authority)?), named(host, port, 443))
        }
        Address::Named { host, port, tls: false } => {
            let addresses: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
            (plain(connect(&addresses, request.timeout)?)?, named(host, port, 80))
        }
    };
    validate_outgoing(request.method, request.target, &host, request.headers)?;
    let guard = match request.abort {
        Some(abort) => {
            let handle = stream.socket().try_clone()?;
            Some(abort.on_abort(move || {
                let _ = handle.shutdown(Shutdown::Both);
            }))
        }
        None => None,
    };
    let mut head = format!("{} {} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n", request.method, request.target);
    for (name, value) in request.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if let Some(body) = request.body {
        let _ = write!(head, "content-length: {}\r\n", body.len());
    }
    head.push_str("\r\n");
    match (&mut stream, request.body) {
        (Connection::Plain(socket), Some(body)) => write_both(socket, head.as_bytes(), body)?,
        (Connection::Plain(socket), None) => socket.write_all(head.as_bytes())?,
        (Connection::Tls(tls), Some(body)) if body.len() <= 16_384 => {
            let mut message = head.into_bytes();
            message.extend_from_slice(body);
            tls.write_all(&message)?;
        }
        (Connection::Tls(tls), Some(body)) => {
            tls.write_all(head.as_bytes())?;
            tls.write_all(body)?;
        }
        (Connection::Tls(tls), None) => tls.write_all(head.as_bytes())?,
    }
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader)?;
    let mut slots = [httparse::EMPTY_HEADER; 96];
    let mut parsed = httparse::Response::new(&mut slots);
    if !parsed.parse(&head).map_err(|_| bad("malformed response"))?.is_complete() {
        return Err(bad("incomplete response"));
    }
    let status = parsed.code.unwrap_or(0);
    let headers = lowercase_headers(parsed.headers);
    let framing = framing(&headers, Framing::UntilClose)?;
    Ok(ClientResponse {
        status,
        #[cfg(test)]
        headers,
        body: Body { reader, framing },
        _abort: guard,
    })
}

/// Check whether an idle pooled connection is still open before writing onto it.
fn pooled_conn_alive(reader: &BufReader<Connection>) -> bool {
    if !reader.buffer().is_empty() {
        return false;
    }
    let fd = reader.get_ref().socket().as_raw_fd();
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN | POLL_RDHUP, revents: 0 };
    // SAFETY: `fd` is owned by `reader` for the duration of this non-blocking check.
    let ready = unsafe { libc::poll(&raw mut pfd, 1, 0) };
    if ready == 0 {
        return true;
    }
    if ready < 0 || pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL | POLL_RDHUP) != 0 {
        return false;
    }
    if pfd.revents & libc::POLLIN != 0 {
        let mut byte = [0u8; 1];
        // SAFETY: non-blocking peek of one byte.
        let n = unsafe { libc::recv(fd, byte.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
        if n == 0 {
            return false;
        }
        if n > 0 {
            return matches!(reader.get_ref(), Connection::Tls(_));
        }
        return io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
    }
    true
}

fn is_stale_reuse_error(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted)
}

/// Lowercased HTTP header name/value pairs.
pub(crate) type Headers = Vec<(String, String)>;
/// Completed HTTP status, headers, and UTF-8 body text.
pub(crate) type TextResponse = (u16, Headers, String);

/// A reusable HTTP/1.1 keep-alive connection to one `(host, port, tls)` peer.
/// Reuses the underlying TCP/TLS socket across sequential requests (eliminating
/// per-item TLS handshakes in decision batches) and reconnects once if a pooled
/// connection was closed by the peer while idle.
pub(crate) struct KeepAlive {
    host: String,
    port: u16,
    tls: bool,
    host_header: String,
    conn: Option<BufReader<Connection>>,
}

impl KeepAlive {
    pub(crate) fn new(host: &str, port: u16, tls: bool) -> Self {
        let default = if tls { 443 } else { 80 };
        let bare = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
        let host_header = if port == default { bare } else { format!("{bare}:{port}") };
        Self { host: host.to_string(), port, tls, host_header, conn: None }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.conn.is_some()
    }

    fn is_alive(&self) -> bool {
        self.conn.as_ref().is_some_and(pooled_conn_alive)
    }

    fn open(&self, timeout: Option<Duration>, abort: Option<&Abort>) -> io::Result<BufReader<Connection>> {
        let stream = if self.tls {
            Connection::Tls(crate::curl::connect(&self.host, self.port, timeout, abort, None)?)
        } else {
            let socket = if let Ok(ip) = self.host.parse::<IpAddr>() {
                connect(&[SocketAddr::new(ip, self.port)], timeout)?
            } else {
                let addresses: Vec<SocketAddr> = (self.host.as_str(), self.port).to_socket_addrs()?.collect();
                connect(&addresses, timeout)?
            };
            socket.set_nodelay(true)?;
            socket.set_read_timeout(timeout)?;
            socket.set_write_timeout(timeout)?;
            Connection::Plain(socket)
        };
        Ok(BufReader::new(stream))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_text_with_headers(
        &mut self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Option<Duration>,
        abort: Option<&Abort>,
        max_bytes: u64,
    ) -> io::Result<TextResponse> {
        validate_outgoing(method, target, &self.host_header, headers)?;
        let mut head = format!("{method} {target} HTTP/1.1\r\nhost: {}\r\nconnection: keep-alive\r\n", self.host_header);
        for (name, value) in headers {
            let _ = write!(head, "{name}: {value}\r\n");
        }
        if let Some(body) = body {
            let _ = write!(head, "content-length: {}\r\n", body.len());
        }
        head.push_str("\r\n");

        let mut attempt = 0;
        loop {
            let mut reader = match self.conn.take() {
                Some(existing) if pooled_conn_alive(&existing) => Some(existing),
                _ => None,
            };
            let reused = reader.is_some();
            let mut reader = match reader.take() {
                Some(existing) => existing,
                None => self.open(timeout, abort)?,
            };
            let _ = reader.get_ref().set_read_timeout(timeout);
            if let Connection::Plain(socket) = reader.get_ref() {
                let _ = socket.set_write_timeout(timeout);
            }
            let guard = match abort {
                Some(abort) => {
                    let handle = reader.get_ref().socket().try_clone()?;
                    Some(abort.on_abort(move || {
                        let _ = handle.shutdown(Shutdown::Both);
                    }))
                }
                None => None,
            };
            let write_res = match (reader.get_mut(), body) {
                (Connection::Plain(socket), Some(body)) => write_both(socket, head.as_bytes(), body),
                (Connection::Plain(socket), None) => socket.write_all(head.as_bytes()),
                (Connection::Tls(tls), Some(body)) if body.len() <= 16_384 => {
                    let mut message = Vec::with_capacity(head.len() + body.len());
                    message.extend_from_slice(head.as_bytes());
                    message.extend_from_slice(body);
                    tls.write_all(&message)
                }
                (Connection::Tls(tls), Some(body)) => tls.write_all(head.as_bytes()).and_then(|()| tls.write_all(body)),
                (Connection::Tls(tls), None) => tls.write_all(head.as_bytes()),
            };
            let head_bytes = match write_res.and_then(|()| read_head(&mut reader)) {
                Ok(bytes) => bytes,
                Err(err) if reused && attempt == 0 && !abort.is_some_and(Abort::is_aborted) && is_stale_reuse_error(&err) => {
                    drop(guard);
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(err),
            };
            let mut slots = [httparse::EMPTY_HEADER; 96];
            let mut parsed = httparse::Response::new(&mut slots);
            if !parsed.parse(&head_bytes).map_err(|_| bad("malformed response"))?.is_complete() {
                return Err(bad("incomplete response"));
            }
            let status = parsed.code.unwrap_or(0);
            let resp_headers = lowercase_headers(parsed.headers);
            let framing = framing(&resp_headers, Framing::UntilClose)?;
            let peer_closes = connection_header_has(&resp_headers, "close");
            let reusable_framing = !matches!(framing, Framing::UntilClose);
            let mut body_reader = Body { reader, framing };
            let mut bytes = Vec::new();
            (&mut body_reader).take(max_bytes).read_to_end(&mut bytes)?;
            let complete = matches!(&body_reader.framing, Framing::Length(0) | Framing::Chunked { done: true, .. });
            drop(guard);
            if reusable_framing && !peer_closes && complete && !abort.is_some_and(Abort::is_aborted) {
                self.conn = Some(body_reader.reader);
            }
            return Ok((status, resp_headers, String::from_utf8_lossy(&bytes).into_owned()));
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_text(
        &mut self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Option<Duration>,
        abort: Option<&Abort>,
        max_bytes: u64,
    ) -> io::Result<(u16, String)> {
        let (status, _, text) = self.send_text_with_headers(method, target, headers, body, timeout, abort, max_bytes)?;
        Ok((status, text))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PoolKey {
    host: String,
    port: u16,
    tls: bool,
}

/// Bounded thread-safe pool of reusable HTTP/1.1 `KeepAlive` connections keyed by `(host, port, tls)`.
pub(crate) struct KeepAlivePool {
    idle: Mutex<Vec<(PoolKey, Instant, KeepAlive)>>,
    max_idle: usize,
}

impl KeepAlivePool {
    pub(crate) fn new(max_idle: usize) -> Self {
        Self { idle: Mutex::new(Vec::new()), max_idle }
    }

    pub(crate) fn take(&self, host: &str, port: u16, tls: bool) -> KeepAlive {
        let mut idle = self.idle.lock().unwrap();
        idle.retain(|(_, at, conn)| at.elapsed() < POOL_IDLE_TTL && conn.is_alive());
        if let Some(pos) = idle.iter().rposition(|(k, _, _)| k.port == port && k.tls == tls && k.host == host) {
            return idle.remove(pos).2;
        }
        KeepAlive::new(host, port, tls)
    }

    pub(crate) fn put(&self, conn: KeepAlive) {
        if !conn.is_open() || !conn.is_alive() {
            return;
        }
        let key = PoolKey { host: conn.host.clone(), port: conn.port, tls: conn.tls };
        let mut idle = self.idle.lock().unwrap();
        idle.retain(|(_, at, c)| at.elapsed() < POOL_IDLE_TTL && c.is_alive());
        if idle.len() >= self.max_idle {
            idle.remove(0);
        }
        idle.push((key, Instant::now(), conn));
    }
}

/// Process-wide HTTP/1.1 keep-alive connection pool for loopback and remote HTTP clients.
pub(crate) fn shared_pool() -> &'static KeepAlivePool {
    static POOL: OnceLock<KeepAlivePool> = OnceLock::new();
    POOL.get_or_init(|| KeepAlivePool::new(POOL_MAX_IDLE))
}

/// Send one request/response exchange through the shared `KeepAlivePool`, reusing persistent TCP/TLS sockets.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_pooled_text(
    address: Address<'_>,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Option<Duration>,
    abort: Option<&Abort>,
    max_bytes: u64,
) -> io::Result<TextResponse> {
    let pool = shared_pool();
    let mut conn = match address {
        Address::Socket(addr) => pool.take(&addr.ip().to_string(), addr.port(), false),
        Address::Named { host, port, tls } => pool.take(host, port, tls),
    };
    let result = conn.send_text_with_headers(method, target, headers, body, timeout, abort, max_bytes);
    if result.is_ok() && !abort.is_some_and(Abort::is_aborted) {
        pool.put(conn);
    }
    result
}

/// Server-sent events off a body: each frame's joined `data:` lines.
#[cfg(test)]
pub(crate) struct EventReader<R: Read> {
    reader: BufReader<R>,
}

#[cfg(test)]
impl<R: Read> EventReader<R> {
    pub(crate) fn new(body: R) -> Self {
        Self { reader: BufReader::new(body) }
    }

    /// The next event's data, or None at the end of the stream. Comments and
    /// frames without data are skipped.
    pub(crate) fn next_event(&mut self) -> io::Result<Option<String>> {
        let mut data: Option<String> = None;
        let mut raw = Vec::new();
        loop {
            raw.clear();
            if read_line_bounded(&mut self.reader, &mut raw, MAX_SSE_LINE_BYTES, "SSE line too large")? == 0 {
                return Ok(data);
            }
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if data.is_some() {
                    return Ok(data);
                }
                continue;
            }
            if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                match &mut data {
                    Some(existing) => {
                        if existing.len() + 1 + value.len() > MAX_SSE_EVENT_BYTES {
                            return Err(bad("SSE event too large"));
                        }
                        existing.push('\n');
                        existing.push_str(value);
                    }
                    None => {
                        if value.len() > MAX_SSE_EVENT_BYTES {
                            return Err(bad("SSE event too large"));
                        }
                        data = Some(value.to_string());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn get(address: SocketAddr, target: &str) -> ClientResponse {
        send(ClientRequest {
            address: address.into(),
            method: "GET",
            target,
            headers: &[],
            body: None,
            timeout: Some(Duration::from_secs(5)),
            abort: None,
        })
        .unwrap()
    }

    #[test]
    fn round_trips_json_with_a_query_and_a_body() {
        let server = Server::start(local(), |mut request, mut responder| {
            responder.set_header("x-extra", "1");
            let body = if request.method == "POST" { String::from_utf8(request.read_body(1024).unwrap()).unwrap() } else { String::new() };
            let reply = json!({ "path": request.path, "q": request.query("q"), "segments": request.segments(), "body": body, "type": request.header("content-type") });
            responder.json(200, &reply);
        })
        .unwrap();
        let mut response = get(server.address, "/api/x%20y/z?q=a+b%26c&other");
        assert_eq!((response.status, response.header("x-extra")), (200, Some("1")));
        let reply: Value = serde_json::from_str(&response.text(4096).unwrap()).unwrap();
        assert_eq!(reply, json!({ "path": "/api/x%20y/z", "q": "a b&c", "segments": ["api", "x%20y", "z"], "body": "", "type": null }));
        let mut posted = send(ClientRequest {
            address: server.address.into(),
            method: "POST",
            target: "/",
            headers: &[("content-type", "application/json")],
            body: Some(b"{\"a\":1}"),
            timeout: Some(Duration::from_secs(5)),
            abort: None,
        })
        .unwrap();
        let reply: Value = serde_json::from_str(&posted.text(4096).unwrap()).unwrap();
        assert_eq!((reply["body"].as_str(), reply["type"].as_str()), (Some("{\"a\":1}"), Some("application/json")));
        server.close();
    }

    #[test]
    fn bodies_are_bounded_and_required() {
        let server = Server::start(local(), |mut request, responder| match request.read_body(4) {
            Ok(_) => responder.empty(204),
            Err(error) => responder.error(&error),
        })
        .unwrap();
        let post = |body: &[u8]| {
            send(ClientRequest {
                address: server.address.into(),
                method: "POST",
                target: "/",
                headers: &[],
                body: Some(body),
                timeout: Some(Duration::from_secs(5)),
                abort: None,
            })
            .unwrap()
        };
        assert_eq!(post(b"1234").status, 204);
        let mut large = post(b"12345");
        assert_eq!(large.status, 413);
        assert!(large.text(4096).unwrap().contains("payload_too_large"));
        assert_eq!(post(b"").status, 400);
        server.close();
    }

    #[test]
    fn chunked_request_bodies_are_decoded() {
        let server = Server::start(local(), |mut request, responder| {
            let body = request.read_body(1024).unwrap();
            responder.bytes(200, &[], &body);
        })
        .unwrap();
        let mut stream = TcpStream::connect(server.address).unwrap();
        stream
            .write_all(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\nX\n\r\n")
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.ends_with("\r\n\r\nhello world"), "{reply}");
        server.close();
    }

    #[test]
    fn oversized_request_line_is_rejected_without_buffering_unbounded_input() {
        let server = Server::start(local(), |_, responder| responder.empty(204)).unwrap();
        let mut stream = TcpStream::connect(server.address).unwrap();
        let giant = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(MAX_HEAD_BYTES + 1024));
        let _ = stream.write_all(giant.as_bytes());
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        assert!(reply.is_empty(), "oversized head should be dropped, got: {reply}");
        server.close();
    }

    #[test]
    fn an_event_stream_ends_with_its_writer_and_reads_back_as_events() {
        let server = Server::start(local(), |_, responder| {
            let mut events = responder.event_stream().unwrap();
            events.write(": keepalive\n\n").unwrap();
            events.write("data: {\"n\":1}\n\n").unwrap();
            events.write("data: a\ndata: b\n\n").unwrap();
        })
        .unwrap();
        let response = get(server.address, "/");
        assert_eq!(response.header("content-type"), Some("text/event-stream; charset=utf-8"));
        let mut events = EventReader::new(response.body);
        assert_eq!(events.next_event().unwrap().as_deref(), Some("{\"n\":1}"));
        assert_eq!(events.next_event().unwrap().as_deref(), Some("a\nb"));
        assert_eq!(events.next_event().unwrap(), None);
        server.close();
    }

    #[test]
    fn abort_ends_a_read_in_progress_and_the_server_sees_the_peer_go() {
        let (arrived, waiting) = std::sync::mpsc::channel();
        let (seen, gone) = std::sync::mpsc::channel();
        let server = Server::start(local(), move |_, responder| {
            let peer = responder.peer_gone().unwrap();
            arrived.send(()).unwrap();
            seen.send(peer.wait(Duration::from_secs(30))).unwrap();
            drop(responder);
        })
        .unwrap();
        let abort = Abort::new();
        std::thread::scope(|scope| {
            let request = ClientRequest {
                address: server.address.into(),
                method: "GET",
                target: "/",
                headers: &[],
                body: None,
                timeout: None,
                abort: Some(&abort),
            };
            let reading = scope.spawn(|| send(request).map(|response| response.status));
            // The request is with the server, which answers nothing: the client is reading.
            waiting.recv_timeout(Duration::from_secs(30)).unwrap();
            abort.abort();
            assert!(reading.join().unwrap().is_err());
        });
        assert!(gone.recv_timeout(Duration::from_secs(30)).unwrap());
        server.close();
    }

    /// A TLS server on loopback, as Tailscale Serve is to a client, with a certificate for `localhost` made for
    /// one test and trusted nowhere else: `/events` streams one event and stays open until `release` is aborted,
    /// anything else answers JSON saying what `host` it was asked as. Returns its address and that certificate.
    ///
    /// Tests alone link system `libssl` (guaranteed alongside `libcurl` on Linux); shipped binaries never link it.
    #[cfg(target_os = "linux")]
    fn tls_server(release: Abort) -> (SocketAddr, String) {
        use std::ffi::{CString, c_char, c_int, c_uchar, c_uint, c_void};
        use std::os::unix::io::AsRawFd;

        const SSL_FILETYPE_PEM: c_int = 1;
        const OPENSSL_NPN_NEGOTIATED: c_int = 1;
        const SSL_TLSEXT_ERR_OK: c_int = 0;
        const SSL_TLSEXT_ERR_NOACK: c_int = 3;
        // As Tailscale Serve does, it offers HTTP/2 first: the client must ask for HTTP/1.1 alone.
        const ALPN_PROTOS: &[u8] = b"\x02h2\x08http/1.1";

        type AlpnSelectCb = unsafe extern "C" fn(
            ssl: *mut c_void,
            out: *mut *const c_uchar,
            outlen: *mut c_uchar,
            in_: *const c_uchar,
            inlen: c_uint,
            arg: *mut c_void,
        ) -> c_int;

        #[link(name = "ssl")]
        unsafe extern "C" {
            fn TLS_server_method() -> *const c_void;
            fn SSL_CTX_new(meth: *const c_void) -> *mut c_void;
            fn SSL_CTX_free(ctx: *mut c_void);
            fn SSL_CTX_use_certificate_file(ctx: *mut c_void, file: *const c_char, kind: c_int) -> c_int;
            fn SSL_CTX_use_PrivateKey_file(ctx: *mut c_void, file: *const c_char, kind: c_int) -> c_int;
            fn SSL_CTX_set_alpn_select_cb(ctx: *mut c_void, cb: AlpnSelectCb, arg: *mut c_void);
            fn SSL_select_next_proto(
                out: *mut *mut c_uchar,
                outlen: *mut c_uchar,
                server: *const c_uchar,
                server_len: c_uint,
                client: *const c_uchar,
                client_len: c_uint,
            ) -> c_int;
            fn SSL_new(ctx: *mut c_void) -> *mut c_void;
            fn SSL_free(ssl: *mut c_void);
            fn SSL_set_fd(ssl: *mut c_void, fd: c_int) -> c_int;
            fn SSL_accept(ssl: *mut c_void) -> c_int;
            fn SSL_read(ssl: *mut c_void, buf: *mut c_void, num: c_int) -> c_int;
            fn SSL_write(ssl: *mut c_void, buf: *const c_void, num: c_int) -> c_int;
            fn SSL_get0_alpn_selected(ssl: *const c_void, data: *mut *const c_uchar, len: *mut c_uint);
            fn SSL_shutdown(ssl: *mut c_void) -> c_int;
        }

        unsafe extern "C" fn select_alpn(
            _ssl: *mut c_void,
            out: *mut *const c_uchar,
            outlen: *mut c_uchar,
            in_: *const c_uchar,
            inlen: c_uint,
            _arg: *mut c_void,
        ) -> c_int {
            let mut chosen: *mut c_uchar = std::ptr::null_mut();
            // SAFETY: pointers are valid OpenSSL callback arguments and ALPN_PROTOS is static.
            let matched = unsafe { SSL_select_next_proto(&mut chosen, outlen, ALPN_PROTOS.as_ptr(), ALPN_PROTOS.len() as c_uint, in_, inlen) };
            if matched == OPENSSL_NPN_NEGOTIATED {
                // SAFETY: `out` is a valid non-null pointer from OpenSSL.
                unsafe { *out = chosen };
                SSL_TLSEXT_ERR_OK
            } else {
                SSL_TLSEXT_ERR_NOACK
            }
        }

        struct SslCtx(*mut c_void);
        // SAFETY: OpenSSL SSL_CTX is safe to share across threads for SSL_new once configured.
        unsafe impl Send for SslCtx {}
        unsafe impl Sync for SslCtx {}
        impl Drop for SslCtx {
            fn drop(&mut self) {
                // SAFETY: `self.0` was allocated by `SSL_CTX_new`.
                unsafe { SSL_CTX_free(self.0) };
            }
        }

        struct SslConn {
            ssl: *mut c_void,
            _socket: TcpStream,
        }
        impl SslConn {
            fn read_byte(&self) -> Option<u8> {
                let mut byte = 0u8;
                // SAFETY: `self.ssl` is valid and `byte` is 1 writable byte.
                let n = unsafe { SSL_read(self.ssl, (&mut byte as *mut u8).cast(), 1) };
                (n == 1).then_some(byte)
            }
            fn write_all(&self, mut data: &[u8]) -> bool {
                while !data.is_empty() {
                    // SAFETY: `self.ssl` is valid and `data` points to `data.len()` readable bytes.
                    let n = unsafe { SSL_write(self.ssl, data.as_ptr().cast(), data.len() as c_int) };
                    if n <= 0 {
                        return false;
                    }
                    data = &data[n as usize..];
                }
                true
            }
            fn alpn(&self) -> Option<String> {
                let (mut ptr, mut len) = (std::ptr::null(), 0u32);
                // SAFETY: `self.ssl` is a negotiated connection; OpenSSL sets `ptr` and `len`.
                unsafe { SSL_get0_alpn_selected(self.ssl, &mut ptr, &mut len) };
                if ptr.is_null() || len == 0 {
                    return None;
                }
                // SAFETY: OpenSSL guarantees `ptr` points to `len` valid bytes owned by `self.ssl`.
                let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                Some(String::from_utf8_lossy(slice).into_owned())
            }
        }
        impl Drop for SslConn {
            fn drop(&mut self) {
                // SAFETY: `self.ssl` is freed before `_socket` is dropped (Rust drops fields in order).
                unsafe {
                    SSL_shutdown(self.ssl);
                    SSL_free(self.ssl);
                }
            }
        }

        let tag = format!("ghost-tls-srv-{}-{}", std::process::id(), crate::random::uuid());
        let cert_path = std::env::temp_dir().join(format!("{tag}.crt"));
        let key_path = std::env::temp_dir().join(format!("{tag}.key"));
        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&cert_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("openssl req");
        assert!(status.success(), "openssl req failed: {status}");
        let trusted = std::fs::read_to_string(&cert_path).unwrap();
        let cert_c = CString::new(cert_path.to_str().unwrap()).unwrap();
        let key_c = CString::new(key_path.to_str().unwrap()).unwrap();
        // SAFETY: OpenSSL server context setup with valid PEM file paths.
        let ctx = unsafe {
            let raw = SSL_CTX_new(TLS_server_method());
            assert!(!raw.is_null(), "SSL_CTX_new failed");
            assert_eq!(SSL_CTX_use_certificate_file(raw, cert_c.as_ptr(), SSL_FILETYPE_PEM), 1);
            assert_eq!(SSL_CTX_use_PrivateKey_file(raw, key_c.as_ptr(), SSL_FILETYPE_PEM), 1);
            SSL_CTX_set_alpn_select_cb(raw, select_alpn, std::ptr::null_mut());
            Arc::new(SslCtx(raw))
        };
        let _ = std::fs::remove_file(&cert_path);
        let _ = std::fs::remove_file(&key_path);

        let listener = TcpListener::bind(local()).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let (ctx, release) = (ctx.clone(), release.clone());
                std::thread::spawn(move || {
                    // SAFETY: `ctx.0` is live for the thread; `socket` stays open inside `SslConn`.
                    let ssl = unsafe { SSL_new(ctx.0) };
                    if ssl.is_null() {
                        return;
                    }
                    let conn = SslConn { ssl, _socket: socket };
                    // SAFETY: `conn.ssl` and `_socket.as_raw_fd()` are both valid and owned by `conn`.
                    if unsafe { SSL_set_fd(conn.ssl, conn._socket.as_raw_fd()) != 1 || SSL_accept(conn.ssl) != 1 } {
                        return;
                    }
                    // A client that does not trust the certificate ends the handshake, and so this read.
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        match conn.read_byte() {
                            Some(byte) => head.push(byte),
                            None => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let host = head.lines().find_map(|line| line.strip_prefix("host: ")).unwrap_or("").to_string();
                    if head.starts_with("GET /events ") {
                        let event = "data: {\"n\":1}\n\n";
                        let chunk = format!("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n", event.len());
                        let _ = conn.write_all(chunk.as_bytes());
                        release.wait(Duration::from_secs(30));
                        let _ = conn.write_all(b"0\r\n\r\n");
                    } else {
                        let body = json!({ "host": host, "agreed": conn.alpn() }).to_string();
                        let reply = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}", body.len());
                        let _ = conn.write_all(reply.as_bytes());
                    }
                });
            }
        });
        (address, trusted)
    }

    // The path to a ghost on another machine, with a certificate only this test trusts: verified against the
    // trust store and the name, a JSON round-trip, and a stream that an abort ends mid-read.
    #[cfg(target_os = "linux")]
    #[test]
    fn tls_verifies_the_certificate_and_its_name_and_carries_json_and_an_aborted_stream() {
        let release = Abort::new();
        let (address, certificate) = tls_server(release.clone());
        // The file of certificates the client is told to trust in place of the system's.
        let authority = std::env::temp_dir().join(format!("ghost-tls-{}-{}.pem", std::process::id(), address.port()));
        std::fs::write(&authority, certificate).unwrap();
        let trusting = Some(authority.as_path());
        let named = |host| Address::Named { host, port: address.port(), tls: true };
        let request = |address, target, abort| ClientRequest {
            address,
            method: "GET",
            target,
            headers: &[],
            body: None,
            timeout: Some(Duration::from_secs(20)),
            abort,
        };

        // The system's trust store does not know the certificate: the shipped client refuses it.
        let refused = send(request(named("localhost"), "/", None)).err().expect("an unknown certificate is refused");
        assert!(refused.to_string().contains("certificate"), "{refused}");
        // Trusted, but for another name: refused too.
        let misnamed = send_over(request(named("127.0.0.1"), "/", None), trusting).err().expect("a certificate for another name is refused");
        assert!(misnamed.to_string().contains("no alternative certificate subject name matches"), "{misnamed}");

        // Trusted and named: the answer, asked for by host name and port.
        let mut response = send_over(request(named("localhost"), "/", None), trusting).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&response.text(4096).unwrap()).unwrap(),
            json!({ "host": format!("localhost:{}", address.port()), "agreed": "http/1.1" })
        );

        // A stream: its event arrives while the turn goes on, the read after it waits, and an abort from another
        // thread ends that read.
        let abort = Abort::new();
        let response = send_over(request(named("localhost"), "/events", Some(&abort)), trusting).unwrap();
        response.set_read_timeout(None).unwrap();
        let mut events = EventReader::new(response.body);
        assert_eq!(events.next_event().unwrap().as_deref(), Some("{\"n\":1}"));
        let stop = abort.clone();
        let stopping = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stop.abort();
        });
        assert!(events.next_event().is_err(), "an aborted stream ends the read");
        stopping.join().unwrap();
        release.abort();
        std::fs::remove_file(&authority).unwrap();
    }

    #[test]
    fn percent_decoding_refuses_a_bad_escape_and_bad_utf8() {
        assert_eq!(percent_decode("a%20b%2F%C3%BC").as_deref(), Some("a b/ü"));
        assert_eq!(percent_decode("%zz"), None);
        assert_eq!(percent_decode("%ff"), None);
    }

    #[test]
    fn keep_alive_reuses_one_connection_and_reconnects_after_peer_close() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_srv = accepts.clone();
        let server = std::thread::spawn(move || {
            // Connection 1: serve two keep-alive requests, then close cleanly so the 3rd forces reconnect.
            if let Ok((mut stream, _)) = listener.accept() {
                accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                for reply in ["first", "second"] {
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line == "\r\n" || line == "\n" {
                            break;
                        }
                        line.clear();
                    }
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{reply}", reply.len());
                    stream.write_all(resp.as_bytes()).unwrap();
                    stream.flush().unwrap();
                }
            }
            // Connection 2: serve one chunked response and close.
            if let Ok((mut stream, _)) = listener.accept() {
                accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nthird\r\n0\r\n\r\n").unwrap();
                stream.flush().unwrap();
            }
        });

        let mut client = KeepAlive::new("127.0.0.1", port, false);
        assert_eq!(client.send_text("GET", "/1", &[], None, Some(Duration::from_secs(5)), None, 4096).unwrap(), (200, "first".to_string()));
        assert_eq!(client.send_text("GET", "/2", &[], None, Some(Duration::from_secs(5)), None, 4096).unwrap(), (200, "second".to_string()));
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1, "first two requests must reuse one socket");
        assert_eq!(client.send_text("GET", "/3", &[], None, Some(Duration::from_secs(5)), None, 4096).unwrap(), (200, "third".to_string()));
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 2, "third request reconnects after peer close");
        server.join().unwrap();
    }

    #[test]
    fn server_reuses_keep_alive_connection_across_get_and_post_and_closes_cleanly_on_shutdown() {
        let peers = Arc::new(Mutex::new(Vec::<SocketAddr>::new()));
        let peers_srv = peers.clone();
        let server = Server::start(local(), move |mut request, responder| {
            peers_srv.lock().unwrap().push(request.peer);
            if request.method == "POST" {
                let body = request.read_body(1024).unwrap();
                responder.bytes(200, &[], &body);
            } else {
                responder.json(200, &json!({ "path": request.path }));
            }
        })
        .unwrap();

        let mut client = KeepAlive::new("127.0.0.1", server.address.port(), false);
        let (st1, hdr1, b1) = client.send_text_with_headers("GET", "/one", &[], None, Some(Duration::from_secs(5)), None, 4096).unwrap();
        assert_eq!(st1, 200);
        assert!(connection_header_has(&hdr1, "keep-alive"), "{hdr1:?}");
        assert_eq!(b1, "{\"path\":\"/one\"}");

        let (st2, hdr2, b2) = client.send_text_with_headers("POST", "/two", &[], Some(b"ping"), Some(Duration::from_secs(5)), None, 4096).unwrap();
        assert_eq!((st2, b2.as_str()), (200, "ping"));
        assert!(connection_header_has(&hdr2, "keep-alive"), "{hdr2:?}");

        let (st3, _, b3) = client.send_text_with_headers("GET", "/three", &[], None, Some(Duration::from_secs(5)), None, 4096).unwrap();
        assert_eq!((st3, b3.as_str()), (200, "{\"path\":\"/three\"}"));

        let seen = peers.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0], seen[1], "GET then POST must reuse the same TCP peer port");
        assert_eq!(seen[1], seen[2], "POST then GET must reuse the same TCP peer port");
        server.close();
    }

    #[test]
    fn parse_retry_after_handles_seconds_and_http_dates_and_retry_delay_jitters() {
        assert_eq!(parse_retry_after(&[("retry-after".into(), "7".into())]), Some(Duration::from_secs(7)));
        assert_eq!(parse_retry_after(&[("retry-after".into(), "9999".into())]), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after(&[("retry-after".into(), "0".into())]), Some(Duration::ZERO));
        assert_eq!(parse_retry_after(&[("retry-after".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into())]), Some(Duration::ZERO));
        assert_eq!(parse_retry_after(&[("retry-after".into(), "Thu, 01 Jan 2099 00:00:00 GMT".into())]), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after(&[("retry-after".into(), "not-a-date".into())]), None);

        let cap = Duration::from_secs(10);
        assert_eq!(retry_delay(Duration::from_secs(1), Some(Duration::ZERO), cap), Duration::ZERO);
        let d = retry_delay(Duration::from_secs(1), Some(Duration::from_secs(3)), cap);
        assert!(d >= Duration::from_secs(3) && d <= Duration::from_millis(3250), "{d:?}");
        let j = retry_delay(Duration::from_secs(2), None, cap);
        assert!(j >= Duration::from_secs(1) && j <= Duration::from_secs(2), "{j:?}");
    }

    #[test]
    fn framing_rejects_conflicting_content_length_headers() {
        let same = vec![("content-length".into(), "4".into()), ("content-length".into(), "4".into())];
        assert!(matches!(framing(&same, Framing::Length(0)), Ok(Framing::Length(4))));
        let conflicting = vec![("content-length".into(), "4".into()), ("content-length".into(), "8".into())];
        assert!(framing(&conflicting, Framing::Length(0)).is_err());
    }
}
