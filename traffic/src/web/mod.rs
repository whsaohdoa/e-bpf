//! Local read-only watch dashboard for the development traffic tool (E11 W6).
//!
//! The module owns the whole HTTP surface of `traffic watch`:
//!
//! * `GET /` - static, self-contained HTML page (`index.html` embedded with
//!   `include_str!`). It carries no run data and needs no token.
//! * `GET /state.json` - latest NDJSON state row, byte-for-byte the same JSON
//!   shape as the SSE event data. Requires a viewer or operator token.
//! * `GET /events` - Server-Sent Events stream. `event: state` with `id: <n>`
//!   and `data: <state row>`; the first event of a fresh connection is the
//!   latest full state, later events are appended rows in order. `event:
//!   farewell` reports why the feed ended (`reason`, `last_id`, `final`,
//!   `stopped`, `runtime_error`).
//!
//! Read-only by construction: there are no write endpoints, no control
//! commands, no cookies and no file writes. Every method other than `GET` is
//! answered with 405. Viewer and operator tokens both grant read access; the
//! [`Role`] enum and [`Role::can_control`] are the hook for future control
//! endpoints, and any such endpoint must require [`Role::Operator`] (the
//! read handlers below call [`Role::can_control`] nowhere on purpose). The
//! dashboard never opens sender sockets and needs no privileges.
//!
//! Security rules:
//!
//! * Tokens are accepted only from `Authorization: Bearer <token>` or
//!   `X-Watch-Token: <token>`. They are never accepted from the query string,
//!   never echoed in responses, never logged and never placed in the printed
//!   URL. Comparison is a hand-written constant-time, length-safe loop.
//! * `Host` must be exactly `127.0.0.1:<port>` or `localhost:<port>`
//!   (case-insensitive hostname, exact port); anything else is 403. A missing,
//!   duplicate or malformed `Host` is 400.
//! * `Origin`, when present, must be exactly `http://127.0.0.1:<port>` or
//!   `http://localhost:<port>`; anything else is 403. A missing Origin is
//!   accepted for non-browser GETs that still need an explicit token header;
//!   the server uses no cookies, so there is no CSRF surface. Duplicate
//!   origins are rejected.
//! * Every response carries `Content-Security-Policy` (inline only),
//!   `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`,
//!   `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY` and
//!   `Connection: close`.
//!
//! SSE reconnection uses `Last-Event-ID`:
//!
//! * no/invalid header -> one snapshot event with the current id;
//! * id equal to current -> nothing is replayed, only future events;
//! * id within the bounded replay buffer (last [`REPLAY_CAPACITY`] events) ->
//!   all events with a greater id, in order, with no duplicates or gaps;
//! * id older than the buffer or greater than the current id (unknown) -> one
//!   snapshot event with the current id, then future events.
//!
//! The server only binds the listener it is given; the CLI enforces that the
//! address is IPv4 loopback `127.0.0.1:<port>`. All tests are interface
//! level: requests are fed straight to [`handle_bytes`] and hubs are injected
//! directly, so no test opens a real listening port or sleeps.

use std::{
    collections::VecDeque,
    fmt,
    io::{self, BufRead, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread,
    time::Duration,
};

use serde_json::{Value, json};

/// The single-file dashboard page, embedded at compile time.
pub const INDEX_HTML: &str = include_str!("index.html");

/// Number of state events kept for `Last-Event-ID` replay.
pub const REPLAY_CAPACITY: usize = 256;

/// Upper bound for a request head (request line + headers).
pub const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Content-Security-Policy for the inline-only page and its fetch-based SSE.
pub const CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'";

/// Maximum number of request headers accepted by the parser.
const MAX_HEADERS: usize = 64;

/// Maximum length of a request target (path + optional query string).
const MAX_TARGET_LEN: usize = 2048;

const LOOPBACK_HOST: &str = "127.0.0.1";
const LOCALHOST_HOST: &str = "localhost";

const CONTENT_TYPE_HTML: &str = "text/html; charset=utf-8";
const CONTENT_TYPE_JSON: &str = "application/json; charset=utf-8";
const CONTENT_TYPE_SSE: &str = "text/event-stream; charset=utf-8";

/// Role attached to a valid viewer/operator token.
///
/// Both roles may read every endpoint in this milestone. Future control
/// endpoints (pause/resume/rate/stop) must require [`Role::Operator`] via
/// [`Role::can_control`]; the dashboard currently exposes no write endpoint at
/// all, which is why the read handlers only authenticate and never authorize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Read-only viewer token.
    Viewer,
    /// Operator token; read access now, control access in a future milestone.
    Operator,
}

impl Role {
    /// Whether this role may call future control endpoints.
    ///
    /// No control endpoint exists in this milestone; a future control handler
    /// must reject any request whose role does not pass this check.
    pub fn can_control(self) -> bool {
        matches!(self, Role::Operator)
    }
}

/// Hand-written constant-time, length-safe byte comparison.
///
/// The loop always touches `max(a.len(), b.len())` bytes and never exits
/// early, so content mismatches do not short-circuit. Lengths are public via
/// HTTP framing; the combined length XOR still makes different lengths fail.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    for (index, &byte) in long.iter().enumerate() {
        let other = short.get(index).copied().unwrap_or(0);
        diff |= usize::from(byte ^ other);
    }
    diff == 0
}

/// Viewer and operator tokens. Values are redacted from `Debug` output.
#[derive(Clone)]
pub struct Tokens {
    viewer: Option<String>,
    operator: Option<String>,
}

impl fmt::Debug for Tokens {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Tokens")
            .field("viewer", &self.viewer.as_ref().map(|_| "<redacted>"))
            .field("operator", &self.operator.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn validate_token(token: &str, what: &str) -> io::Result<()> {
    if token.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} must not be empty"),
        ));
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} must contain only printable ASCII characters without whitespace"),
        ));
    }
    Ok(())
}

impl Tokens {
    /// Validate a viewer/operator token pair.
    ///
    /// At least one token is required. Tokens must be non-empty printable
    /// ASCII without whitespace (they travel in HTTP headers), and when both
    /// are configured they must differ so the roles cannot be confused.
    pub fn new(viewer: Option<String>, operator: Option<String>) -> io::Result<Self> {
        if let Some(token) = &viewer {
            validate_token(token, "viewer token")?;
        }
        if let Some(token) = &operator {
            validate_token(token, "operator token")?;
        }
        if viewer.is_none() && operator.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a viewer token or an operator token is required",
            ));
        }
        if let (Some(viewer_token), Some(operator_token)) = (&viewer, &operator)
            && ct_eq(viewer_token.as_bytes(), operator_token.as_bytes())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "operator token must differ from viewer token",
            ));
        }
        Ok(Self { viewer, operator })
    }

    /// Resolve a presented token to its role, or `None` when it is invalid.
    ///
    /// Both configured tokens are compared on every call (no early exit
    /// between viewer and operator).
    pub fn authenticate(&self, candidate: &str) -> Option<Role> {
        let bytes = candidate.as_bytes();
        let viewer = self
            .viewer
            .as_deref()
            .is_some_and(|token| ct_eq(token.as_bytes(), bytes));
        let operator = self
            .operator
            .as_deref()
            .is_some_and(|token| ct_eq(token.as_bytes(), bytes));
        if operator {
            Some(Role::Operator)
        } else if viewer {
            Some(Role::Viewer)
        } else {
            None
        }
    }

    /// Read a token from a file, trimming surrounding whitespace.
    ///
    /// Missing/unreadable/empty files are `InvalidInput` (CLI exit code 2).
    /// Error messages contain the file path only, never token contents.
    pub fn read_token_file(path: &Path) -> io::Result<String> {
        let raw = std::fs::read_to_string(path).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot read token file {}: {error}", path.display()),
            )
        })?;
        let token = raw.trim().to_owned();
        if token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("token file {} is empty", path.display()),
            ));
        }
        Ok(token)
    }
}

/// Server configuration: the bound port (used for Host/Origin validation) and
/// the configured tokens.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    port: u16,
    tokens: Tokens,
}

impl WatchConfig {
    /// Build a config for a server bound to `127.0.0.1:<port>`.
    pub fn new(port: u16, tokens: Tokens) -> Self {
        Self { port, tokens }
    }

    /// TCP port the server is actually bound to (after `:0` resolution).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Configured tokens (values redacted from `Debug`).
    pub fn tokens(&self) -> &Tokens {
        &self.tokens
    }
}

/// Parse `--listen`: only IPv4 loopback `127.0.0.1:<port>` is accepted.
///
/// `0.0.0.0`, other loopback addresses such as `127.0.0.2`, IPv6 `[::1]`,
/// hostnames and non-loopback addresses are rejected with `InvalidInput`
/// (CLI exit code 2). Port `0` selects an ephemeral port.
pub fn parse_listen(text: &str) -> io::Result<SocketAddr> {
    let address: SocketAddr = text.trim().parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid --listen address {text:?}: expected 127.0.0.1:<port>"),
        )
    })?;
    if !matches!(address.ip(), IpAddr::V4(ip) if ip == Ipv4Addr::LOCALHOST) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--listen must be the IPv4 loopback address 127.0.0.1:<port>, got {text:?}"),
        ));
    }
    Ok(address)
}

/// One Server-Sent Event ready to be written to the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// SSE event name (`state`, `farewell`).
    pub event: &'static str,
    /// SSE event id; state events carry the NDJSON row sequence number.
    pub id: Option<u64>,
    /// JSON payload (a single line for state rows).
    pub data: String,
}

impl SseEvent {
    /// Render the event in `text/event-stream` wire format.
    pub fn wire(&self) -> String {
        let mut out = String::new();
        out.push_str("event: ");
        out.push_str(self.event);
        out.push('\n');
        if let Some(id) = self.id {
            out.push_str("id: ");
            out.push_str(&id.to_string());
            out.push('\n');
        }
        for line in self.data.split('\n') {
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
        out
    }
}

fn data_event(id: u64, data: &str) -> SseEvent {
    SseEvent {
        event: "state",
        id: Some(id),
        data: data.to_owned(),
    }
}

/// One stored state row: the parsed value for farewell logic and the exact
/// JSON text (without the trailing newline) for `/state.json` and SSE `data`.
///
/// Serving the original NDJSON text keeps numbers byte-for-byte identical to
/// the sender row. Re-serializing a parsed `serde_json::Value` is not exact
/// for floats: with the default parser a value such as `199972.37904731018`
/// round-trips as `199972.37904731015`.
#[derive(Clone)]
struct StoredState {
    value: Value,
    data: String,
}

struct Inner {
    next_id: u64,
    current: Option<(u64, StoredState)>,
    buffer: VecDeque<(u64, StoredState)>,
    farewell: Option<String>,
    subscribers: Vec<mpsc::Sender<SseEvent>>,
}

/// State store plus fan-out for the watch dashboard.
///
/// `push` is called once per NDJSON state row; each push gets the next
/// sequence number (starting at 1) and is forwarded to every live subscriber.
/// `finish` sends `event: farewell` to subscribers and makes later `push`
/// calls no-ops. The replay buffer is bounded to [`REPLAY_CAPACITY`] events.
pub struct Hub {
    inner: Mutex<Inner>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    /// Create an empty hub.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                next_id: 0,
                current: None,
                buffer: VecDeque::new(),
                farewell: None,
                subscribers: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Publish one state row and return its sequence id.
    ///
    /// Rows pushed after `finish` are ignored and return the last id.
    pub fn push(&self, state: Value) -> u64 {
        let data = state.to_string();
        self.push_prepared(state, data)
    }

    /// Publish a row whose exact JSON text is already available.
    fn push_prepared(&self, state: Value, data: String) -> u64 {
        let mut inner = self.lock();
        if inner.farewell.is_some() {
            return inner.next_id;
        }
        inner.next_id += 1;
        let id = inner.next_id;
        let event = data_event(id, &data);
        let stored = StoredState { value: state, data };
        inner.current = Some((id, stored.clone()));
        inner.buffer.push_back((id, stored));
        while inner.buffer.len() > REPLAY_CAPACITY {
            inner.buffer.pop_front();
        }
        inner
            .subscribers
            .retain(|sender| sender.send(event.clone()).is_ok());
        id
    }

    /// End the feed with a machine-readable reason, notifying every subscriber.
    ///
    /// Idempotent: only the first call emits `farewell`.
    pub fn finish(&self, reason: &str) {
        let mut inner = self.lock();
        if inner.farewell.is_some() {
            return;
        }
        let (last_id, final_flag, stopped_flag, runtime_error) = match &inner.current {
            Some((id, stored)) => (
                *id,
                stored.value.get("final").and_then(Value::as_bool),
                stored.value.get("stopped").and_then(Value::as_bool),
                stored
                    .value
                    .get("runtime_error")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            None => (0, None, None, Value::Null),
        };
        let data = json!({
            "reason": reason,
            "last_id": last_id,
            "final": final_flag,
            "stopped": stopped_flag,
            "runtime_error": runtime_error,
        })
        .to_string();
        let event = SseEvent {
            event: "farewell",
            id: None,
            data: data.clone(),
        };
        for sender in inner.subscribers.drain(..) {
            let _ = sender.send(event.clone());
        }
        inner.farewell = Some(data);
    }

    /// Latest published state and its id, if any.
    pub fn latest(&self) -> Option<(u64, Value)> {
        self.lock()
            .current
            .as_ref()
            .map(|(id, stored)| (*id, stored.value.clone()))
    }

    /// Latest published state as the exact JSON text (without a newline).
    pub fn latest_json(&self) -> Option<String> {
        self.lock()
            .current
            .as_ref()
            .map(|(_, stored)| stored.data.clone())
    }

    /// Number of live subscriber channels (dead ones are pruned on `push`).
    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }

    /// Open a subscriber, replaying or snapshotting according to `Last-Event-ID`.
    ///
    /// See the module docs for the four `last_event_id` cases. When the feed
    /// has already finished, the returned subscription yields the replay or
    /// snapshot followed by `farewell` and registers no live channel.
    pub fn subscribe(&self, last_event_id: Option<u64>) -> Subscription {
        let mut inner = self.lock();
        let current = inner.current.clone();
        let farewell = inner.farewell.clone();
        let mut pending = VecDeque::new();
        if let Some((current_id, current_state)) = current {
            let snapshot = match last_event_id {
                None => true,
                Some(last) if last == current_id => false,
                Some(last) if last > current_id => true,
                Some(last) => inner
                    .buffer
                    .front()
                    .is_some_and(|(oldest, _)| *oldest > last.saturating_add(1)),
            };
            if snapshot {
                pending.push_back(data_event(current_id, &current_state.data));
            } else if let Some(last) = last_event_id
                && last < current_id
            {
                for (id, stored) in inner.buffer.iter().filter(|(id, _)| *id > last) {
                    pending.push_back(data_event(*id, &stored.data));
                }
            }
        }
        let (sender, receiver) = mpsc::channel();
        if let Some(data) = farewell {
            pending.push_back(SseEvent {
                event: "farewell",
                id: None,
                data,
            });
        } else {
            inner.subscribers.push(sender);
        }
        Subscription {
            pending,
            rx: receiver,
        }
    }
}

/// A live or buffered SSE event stream for one `/events` connection.
pub struct Subscription {
    pending: VecDeque<SseEvent>,
    rx: mpsc::Receiver<SseEvent>,
}

impl Subscription {
    /// Return the next buffered or already-queued event without blocking.
    pub fn try_next(&mut self) -> Option<SseEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        self.rx.try_recv().ok()
    }
}

impl Iterator for Subscription {
    type Item = SseEvent;

    fn next(&mut self) -> Option<SseEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        self.rx.recv().ok()
    }
}

/// Summary of one `feed_ndjson` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedSummary {
    /// Number of state rows published.
    pub states: u64,
    /// Non-empty lines that were not JSON objects and were skipped.
    pub ignored: u64,
    /// Reason passed to [`Hub::finish`].
    pub reason: String,
}

/// Derive the farewell reason from the last state row.
///
/// Priority: `runtime_error` > `stopped` > `final` > `eof`; an empty feed uses
/// `empty`. The farewell payload also carries the raw `final`/`stopped`/
/// `runtime_error` fields, so the page can display them without guessing.
fn farewell_reason(last: Option<&Value>) -> String {
    let Some(state) = last else {
        return "empty".to_owned();
    };
    if state
        .get("runtime_error")
        .is_some_and(|value| !value.is_null())
    {
        return "runtime_error".to_owned();
    }
    if state.get("stopped").and_then(Value::as_bool) == Some(true) {
        return "stopped".to_owned();
    }
    if state.get("final").and_then(Value::as_bool) == Some(true) {
        return "final".to_owned();
    }
    "eof".to_owned()
}

/// Read NDJSON state rows from `reader`, publish them to `hub`, and finish the
/// hub when the input ends.
///
/// Each non-empty line that parses to a JSON object becomes one `state` event.
/// Malformed or non-object lines are counted in [`FeedSummary::ignored`] and
/// skipped (the state contract itself is owned by `stats.rs` / W4). A read
/// error finishes the hub with `io_error` and propagates the error.
pub fn feed_ndjson<R: BufRead>(mut reader: R, hub: &Hub) -> io::Result<FeedSummary> {
    let mut states = 0u64;
    let mut ignored = 0u64;
    let mut last: Option<Value> = None;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(text) {
                    Ok(value) if value.is_object() => {
                        hub.push_prepared(value.clone(), text.to_owned());
                        states += 1;
                        last = Some(value);
                    }
                    Ok(_) | Err(_) => ignored += 1,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                hub.finish("io_error");
                return Err(error);
            }
        }
    }
    let reason = farewell_reason(last.as_ref());
    hub.finish(&reason);
    Ok(FeedSummary {
        states,
        ignored,
        reason,
    })
}

/// Parsed HTTP/1.x request head. Sensitive header values are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// Uppercase HTTP method.
    pub method: String,
    /// Request target, e.g. `/state.json?ignored=1`.
    pub target: String,
    /// `HTTP/1.1` or `HTTP/1.0`.
    pub version: String,
    headers: Vec<(String, String)>,
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let shown = if name == "authorization" || name == "x-watch-token" {
                    "<redacted>"
                } else {
                    value.as_str()
                };
                (name.as_str(), shown)
            })
            .collect();
        formatter
            .debug_struct("Request")
            .field("method", &self.method)
            .field("target", &self.target)
            .field("version", &self.version)
            .field("headers", &headers)
            .finish()
    }
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

impl Request {
    /// Parse a request head (bytes up to and including `\r\n\r\n`, or without
    /// the final terminator). Only `HTTP/1.0` and `HTTP/1.1`, uppercase
    /// methods and origin-form targets are accepted. Unsupported syntax is a
    /// 400 error; there is no chunked/body handling because no write endpoint
    /// exists.
    pub fn parse(raw: &[u8]) -> Result<Self, &'static str> {
        if raw.len() > MAX_HEADER_BYTES {
            return Err("request head too large");
        }
        let text = std::str::from_utf8(raw).map_err(|_| "request head is not valid UTF-8")?;
        let head = text.split("\r\n\r\n").next().unwrap_or(text);
        let mut lines = head.split("\r\n");
        let request_line = lines.next().ok_or("missing request line")?;
        let mut parts = request_line.split(' ');
        let method = parts.next().ok_or("missing method")?;
        let target = parts.next().ok_or("missing target")?;
        let version = parts.next().ok_or("missing HTTP version")?;
        if parts.next().is_some() {
            return Err("malformed request line");
        }
        if method.is_empty() || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
            return Err("malformed method");
        }
        if !target.starts_with('/')
            || target.len() > MAX_TARGET_LEN
            || !target.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err("malformed request target");
        }
        if version != "HTTP/1.1" && version != "HTTP/1.0" {
            return Err("unsupported HTTP version");
        }
        let mut headers = Vec::new();
        for line in lines {
            if headers.len() >= MAX_HEADERS {
                return Err("too many headers");
            }
            let (name, value) = line.split_once(':').ok_or("malformed header")?;
            if name.is_empty() || !name.bytes().all(is_token_byte) {
                return Err("malformed header name");
            }
            let value = value.trim_matches(|character| character == ' ' || character == '\t');
            if value
                .bytes()
                .any(|byte| byte == 0 || byte == b'\r' || byte == b'\n')
            {
                return Err("malformed header value");
            }
            headers.push((name.to_ascii_lowercase(), value.to_owned()));
        }
        Ok(Self {
            method: method.to_owned(),
            target: target.to_owned(),
            version: version.to_owned(),
            headers,
        })
    }

    /// First value of a header (case-insensitive name).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// All values of a header, in request order.
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Response body: complete bytes or a live SSE stream.
pub enum Body {
    /// Buffered body (HTML, JSON, error).
    Bytes(Vec<u8>),
    /// Server-Sent Events stream; the connection is closed when it ends.
    Sse(Subscription),
}

/// HTTP response ready to be written to a socket or buffer.
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Response headers in wire order.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Body,
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

fn base_headers(content_type: &str) -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_owned(), content_type.to_owned()),
        ("X-Content-Type-Options".to_owned(), "nosniff".to_owned()),
        ("Content-Security-Policy".to_owned(), CSP.to_owned()),
        ("Cache-Control".to_owned(), "no-store".to_owned()),
        ("Referrer-Policy".to_owned(), "no-referrer".to_owned()),
        ("X-Frame-Options".to_owned(), "DENY".to_owned()),
        ("Connection".to_owned(), "close".to_owned()),
    ]
}

fn bytes_response(status: u16, content_type: &str, body: Vec<u8>) -> Response {
    let mut headers = base_headers(content_type);
    headers.push(("Content-Length".to_owned(), body.len().to_string()));
    Response {
        status,
        headers,
        body: Body::Bytes(body),
    }
}

fn error_response(status: u16, message: &str) -> Response {
    let body = json!({ "error": message }).to_string().into_bytes();
    let mut response = bytes_response(status, CONTENT_TYPE_JSON, body);
    if status == 401 {
        response.headers.push((
            "WWW-Authenticate".to_owned(),
            "Bearer realm=\"traffic-watch\"".to_owned(),
        ));
    } else if status == 405 {
        response
            .headers
            .push(("Allow".to_owned(), "GET".to_owned()));
    }
    response
}

impl Response {
    /// HTTP status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// First value of a response header (case-insensitive name).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Body bytes for buffered responses; `None` for an SSE stream.
    pub fn body_bytes(&self) -> Option<&[u8]> {
        match &self.body {
            Body::Bytes(bytes) => Some(bytes),
            Body::Sse(_) => None,
        }
    }

    /// Consume the response and take its SSE subscription, if any.
    pub fn into_sse(self) -> Option<Subscription> {
        match self.body {
            Body::Sse(subscription) => Some(subscription),
            Body::Bytes(_) => None,
        }
    }

    /// Write the status line, headers and body; flush after each SSE event.
    ///
    /// For [`Body::Sse`] this blocks until the feed ends or the client goes
    /// away, returning the write error in the latter case.
    pub fn write_to<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        let mut head = String::new();
        head.push_str("HTTP/1.1 ");
        head.push_str(&self.status.to_string());
        head.push(' ');
        head.push_str(reason_phrase(self.status));
        head.push_str("\r\n");
        for (name, value) in &self.headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        writer.write_all(head.as_bytes())?;
        match &mut self.body {
            Body::Bytes(bytes) => writer.write_all(bytes)?,
            Body::Sse(subscription) => {
                for event in subscription.by_ref() {
                    writer.write_all(event.wire().as_bytes())?;
                    writer.flush()?;
                }
            }
        }
        writer.flush()
    }
}

/// Validate `Host` and optional `Origin` against the bound port.
///
/// Missing/duplicate `Host` -> 400; any non-whitelisted host -> 403. A present
/// `Origin` must match the same loopback origin exactly, else 403. A missing
/// `Origin` is allowed: the page uses no cookies and read endpoints still
/// require an explicit token header.
fn validate_host_and_origin(request: &Request, port: u16) -> Result<(), Response> {
    let mut hosts = request.header_values("host");
    let Some(host) = hosts.next() else {
        return Err(error_response(400, "missing Host header"));
    };
    if hosts.next().is_some() {
        return Err(error_response(400, "duplicate Host header"));
    }
    if !host_allowed(host, port) {
        return Err(error_response(403, "host not allowed"));
    }
    let mut origins = request.header_values("origin");
    if let Some(origin) = origins.next()
        && (origins.next().is_some() || !origin_allowed(origin, port))
    {
        return Err(error_response(403, "origin not allowed"));
    }
    Ok(())
}

fn host_allowed(host_header: &str, port: u16) -> bool {
    let Some((host, port_text)) = host_header.rsplit_once(':') else {
        return false;
    };
    if port_text.parse::<u16>() != Ok(port) {
        return false;
    }
    host.eq_ignore_ascii_case(LOOPBACK_HOST) || host.eq_ignore_ascii_case(LOCALHOST_HOST)
}

fn origin_allowed(origin: &str, port: u16) -> bool {
    let Some((scheme, host_port)) = origin.split_once("://") else {
        return false;
    };
    scheme.eq_ignore_ascii_case("http") && host_allowed(host_port, port)
}

/// Extract the role from `Authorization: Bearer` or `X-Watch-Token`.
///
/// A query string is never consulted. A wrong token presented in either header
/// rejects the whole request even when the other header carries a valid token
/// (a credential that does not even parse as `Bearer <token>` is ignored when
/// `X-Watch-Token` is valid). Both roles are accepted for read endpoints.
fn request_role(request: &Request, config: &WatchConfig) -> Option<Role> {
    let bearer = request.header("authorization").and_then(bearer_token);
    let direct = request.header("x-watch-token").map(str::trim);
    let mut role = None;
    for candidate in [bearer, direct].into_iter().flatten() {
        let checked = config.tokens.authenticate(candidate)?;
        role = Some(match role {
            Some(Role::Operator) => Role::Operator,
            _ => checked,
        });
    }
    role
}

pub(crate) fn bearer_token(raw: &str) -> Option<&str> {
    let (scheme, token) = raw.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Full request dispatch on an already parsed request.
///
/// Order: Host/Origin validation, method check (only GET), then routing. The
/// page `/` is static and unauthenticated; `/state.json` and `/events` need a
/// valid viewer or operator token and return 401 otherwise without touching
/// state. Error messages are fixed strings and never echo credentials.
pub fn handle_request(request: &Request, hub: &Hub, config: &WatchConfig) -> Response {
    if let Err(response) = validate_host_and_origin(request, config.port) {
        return response;
    }
    if request.method != "GET" {
        return error_response(405, "only GET is supported; this dashboard is read-only");
    }
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    match path {
        "/" => {
            let mut headers = base_headers(CONTENT_TYPE_HTML);
            headers.push(("Content-Length".to_owned(), INDEX_HTML.len().to_string()));
            Response {
                status: 200,
                headers,
                body: Body::Bytes(INDEX_HTML.as_bytes().to_vec()),
            }
        }
        "/state.json" => {
            if request_role(request, config).is_none() {
                return error_response(401, "missing or invalid token");
            }
            match hub.latest_json() {
                Some(data) => bytes_response(200, CONTENT_TYPE_JSON, data.into_bytes()),
                None => error_response(503, "no state available yet"),
            }
        }
        "/events" => {
            if request_role(request, config).is_none() {
                return error_response(401, "missing or invalid token");
            }
            let last_event_id = request
                .header("last-event-id")
                .and_then(|raw| raw.trim().parse::<u64>().ok());
            let mut headers = base_headers(CONTENT_TYPE_SSE);
            headers.push(("X-Accel-Buffering".to_owned(), "no".to_owned()));
            Response {
                status: 200,
                headers,
                body: Body::Sse(hub.subscribe(last_event_id)),
            }
        }
        _ => error_response(404, "not found"),
    }
}

/// Parse a raw request head and dispatch it; parse failures are 400.
pub fn handle_bytes(raw: &[u8], hub: &Hub, config: &WatchConfig) -> Response {
    match Request::parse(raw) {
        Ok(request) => handle_request(&request, hub, config),
        Err(reason) => error_response(400, reason),
    }
}

/// Find the index where the request head terminator starts.
fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n".as_slice())
}

/// Serve the listener forever, one thread per connection.
///
/// Never panics on malformed HTTP or on a dropped client: each connection
/// thread ends quietly on read/write errors and the accept loop only returns
/// on a fatal listener error. Requires no privileges and opens no sender
/// sockets.
pub fn serve(listener: TcpListener, hub: Arc<Hub>, config: Arc<WatchConfig>) -> io::Result<()> {
    loop {
        let (stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let hub = Arc::clone(&hub);
        let config = Arc::clone(&config);
        let _ = thread::Builder::new()
            .name("traffic-watch-http".to_owned())
            .spawn(move || {
                let _ = serve_connection(stream, &hub, &config);
            });
    }
}

/// Handle one connection: read the request head, dispatch, write the response.
fn serve_connection(mut stream: TcpStream, hub: &Hub, config: &WatchConfig) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = find_head_end(&buffer) {
            let mut response = handle_bytes(&buffer[..end], hub, config);
            return response.write_to(&mut stream);
        }
        if buffer.len() >= MAX_HEADER_BYTES {
            let mut response = error_response(400, "request head too large");
            return response.write_to(&mut stream);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(()),
        }
    }
}
