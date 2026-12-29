use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{
    manager::{ApiError, ApiResult, Manager},
    model::Limits,
    preview::Catalog,
};
use crate::web::{MAX_HEADER_BYTES, Request, Role, Tokens};

const SOCKET_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CONNECTIONS: usize = 24;
const MAX_SUBSCRIBERS: usize = 8;
const MAX_BODY_BYTES: usize = 64 * 1024;

pub fn serve(
    listener: TcpListener,
    path: &Path,
    catalog: Catalog,
    tokens: Tokens,
    binary: PathBuf,
) -> io::Result<()> {
    let addr = listener.local_addr()?;
    if addr.ip() != std::net::Ipv4Addr::LOCALHOST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "console requires IPv4 loopback",
        ));
    }
    let manager = Arc::new(Mutex::new(Manager::open(
        path,
        catalog,
        Limits::default(),
        binary,
    )?));
    let host = addr.to_string();
    let tick = Arc::downgrade(&manager);
    thread::Builder::new()
        .name("traffic-console-manager".into())
        .spawn(move || {
            while let Some(manager) = tick.upgrade() {
                manager.lock().expect("manager lock").tick();
                drop(manager);
                thread::sleep(Duration::from_millis(10));
            }
        })?;
    let server = Arc::new(Server {
        host,
        tokens,
        manager,
        connections: AtomicUsize::new(0),
        subscribers: AtomicUsize::new(0),
    });
    {
        let mut out = io::stdout().lock();
        writeln!(out, "http://{addr}/")?;
        out.flush()?;
    }
    for stream in listener.incoming() {
        let mut stream = stream?;
        let server = Arc::clone(&server);
        if server.connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            server.connections.fetch_sub(1, Ordering::Relaxed);
            let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
            let _ = json_response(&mut stream, Err(ApiError(503, "connection_limit")));
            continue;
        }
        thread::spawn(move || {
            let _slot = Slot(&server.connections);
            let _ = server.handle(&mut stream);
        });
    }
    Ok(())
}

struct Server {
    host: String,
    tokens: Tokens,
    manager: Arc<Mutex<Manager>>,
    connections: AtomicUsize,
    subscribers: AtomicUsize,
}

struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Server {
    fn handle(&self, stream: &mut TcpStream) -> io::Result<()> {
        stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
        stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
        let mut reader = BufReader::new(&mut *stream);
        let request = match read_request(&mut reader) {
            Ok(request) => request,
            Err(error) => return json_response(reader.get_mut(), Err(error)),
        };
        let route = request
            .target
            .split_once('?')
            .map_or(request.target.as_str(), |(path, _)| path);
        let checked = self.authorize(&request, route);
        let (length, role) = match checked {
            Ok(value) => value,
            Err(error) => return json_response(reader.get_mut(), Err(error)),
        };
        if route == "/" && request.method == "GET" {
            return page(reader.get_mut());
        }
        if route == "/events" && request.method == "GET" {
            let id = request
                .header("last-event-id")
                .and_then(|value| value.parse().ok());
            return self.sse(reader.get_mut(), id);
        }
        let body = match read_body(&mut reader, length) {
            Ok(body) => body,
            Err(error) => return json_response(reader.get_mut(), Err(error)),
        };
        let result = self.dispatch(&request.method, route, &body, role);
        json_response(reader.get_mut(), result)
    }

    fn authorize(&self, request: &Request, route: &str) -> Result<(usize, Option<Role>), ApiError> {
        let host = single(request, "host")?.ok_or(ApiError(400, "host_required"))?;
        if host != self.host {
            return Err(ApiError(403, "host_not_allowed"));
        }
        let origin = single(request, "origin").map_err(|_| ApiError(403, "origin_not_allowed"))?;
        if origin.is_some_and(|origin| origin != format!("http://{host}"))
            || (request.method == "POST" && origin.is_none())
        {
            return Err(ApiError(403, "origin_not_allowed"));
        }
        if request.method != "GET" && request.method != "POST" {
            return Err(ApiError(405, "method_not_allowed"));
        }
        let mut role = None;
        if route != "/" || request.method != "GET" {
            let authenticated = single(request, "authorization")?
                .and_then(crate::web::bearer_token)
                .and_then(|token| self.tokens.authenticate(token))
                .ok_or(ApiError(401, "authentication_required"))?;
            if request.method == "POST" && authenticated != Role::Operator {
                return Err(ApiError(403, "operator_required"));
            }
            role = Some(authenticated);
        }
        if request.header("transfer-encoding").is_some() || request.header("expect").is_some() {
            return Err(ApiError(400, "unsupported_framing"));
        }
        let length = single(request, "content-length")?
            .map(|value| {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(ApiError(400, "invalid_content_length"));
                }
                value
                    .parse::<usize>()
                    .map_err(|_| ApiError(413, "body_too_large"))
            })
            .transpose()?;
        if request.method == "GET" {
            return if length.unwrap_or_default() == 0 {
                Ok((0, role))
            } else {
                Err(ApiError(400, "unexpected_body"))
            };
        }
        let length = length.ok_or(ApiError(400, "content_length_required"))?;
        if length > MAX_BODY_BYTES {
            return Err(ApiError(413, "body_too_large"));
        }
        if single(request, "content-type")?
            .is_none_or(|value| !value.eq_ignore_ascii_case("application/json"))
        {
            return Err(ApiError(400, "json_required"));
        }
        Ok((length, role))
    }

    fn dispatch(&self, method: &str, path: &str, body: &[u8], role: Option<Role>) -> ApiResult {
        let mut manager = self.manager.lock().expect("manager lock");
        let parts: Vec<_> = path.split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["", "api", "catalog"]) => manager.catalog(role),
            ("GET", ["", "api", "presets", id]) => manager.get_preset(id),
            ("GET", ["", "api", "runs"]) => Ok(manager.list()),
            ("POST", ["", "api", "previews"]) => {
                manager.preview(parse_draft_request(body, |value| value)?)
            }
            ("POST", ["", "api", "offline-validations"]) => {
                manager.validate_offline(parse_draft_request(body, |value| &value["draft"])?)
            }
            ("POST", ["", "api", "runs"]) => manager.start(parse(body)?),
            ("GET", ["", "api", "runs", id]) => manager.run(id),
            ("GET", ["", "api", "runs", id, "commands", command]) => manager.receipt(id, command),
            ("POST", ["", "api", "runs", id, "commands"]) => manager.command(id, parse(body)?),
            ("POST", ["", "api", "batches"]) => {
                let value: serde_json::Value = parse(body)?;
                manager.batch(
                    value["request_id"].as_str().unwrap_or_default().into(),
                    serde_json::from_value(value["item"].clone())
                        .map_err(|_| ApiError(400, "invalid_batch"))?,
                )
            }
            ("POST", ["", "api", "batches", id, "actions"]) => {
                let value: serde_json::Value = parse(body)?;
                manager.batch_action(id, value["action"].as_str().unwrap_or_default())
            }
            ("POST", ["", "api", "presets"]) => {
                let value: serde_json::Value = parse(body)?;
                manager.preset(
                    value["preset_id"].as_str().unwrap_or_default().into(),
                    value["name"].as_str().unwrap_or_default().into(),
                    serde_json::from_value(value["draft"].clone())
                        .map_err(|_| draft_json_error(&value["draft"], "invalid_draft"))?,
                )
            }
            ("POST", ["", "api", "runs", id, "verifications"]) => {
                manager.verifications(id, parse(body)?)
            }
            ("GET", ["", "api", "runs", id, "export"]) => manager.export(id),
            ("POST", ["", "api", "pcap", "preview"]) => {
                let value: serde_json::Value = parse(body)?;
                let bytes: Vec<u8> = serde_json::from_value(value["bytes"].clone())
                    .map_err(|_| ApiError(400, "pcap_bytes_required"))?;
                super::pcap_index::preview(&bytes, 100_000, 16 * 1024 * 1024)
                    .map(|preview| serde_json::to_value(preview).unwrap())
                    .map_err(|_| ApiError(400, "pcap_invalid"))
            }
            _ => Err(ApiError(404, "route_not_found")),
        }
    }

    fn sse(&self, stream: &mut TcpStream, mut sequence: Option<u64>) -> io::Result<()> {
        let count = self.subscribers.fetch_add(1, Ordering::Relaxed);
        let _slot = Slot(&self.subscribers);
        if count >= MAX_SUBSCRIBERS {
            return json_response(stream, Err(ApiError(503, "subscription_limit")));
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        stream.write_all(b": connected\n\n")?;
        let mut last = Instant::now();
        loop {
            let events = self.manager.lock().expect("manager lock").events(sequence);
            for event in events {
                stream.write_all(event.wire().as_bytes())?;
                sequence = event.id;
                last = Instant::now();
            }
            if last.elapsed() >= Duration::from_secs(1) {
                stream.write_all(b": heartbeat\n\n")?;
                last = Instant::now();
            }
            stream.flush()?;
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn page(out: &mut impl Write) -> io::Result<()> {
    let (head, body) = include_str!("index.html")
        .split_once("</head>")
        .expect("console page must have a head");
    let locales = concat!(
        "<script>\nconst consoleLocales = {\n",
        "'en': ['English', ",
        include_str!("locales/en.json"),
        "],\n",
        "'zh-CN': ['简体中文', ",
        include_str!("locales/zh-CN.json"),
        "]\n};\n",
        include_str!("locales/i18n.js"),
        "</script>\n"
    );
    write!(
        out,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {}\r\n\r\n",
        head.len() + locales.len() + "</head>".len() + body.len(),
        crate::web::CSP
    )?;
    for part in [head, locales, "</head>", body] {
        out.write_all(part.as_bytes())?;
    }
    Ok(())
}

fn single<'a>(request: &'a Request, name: &'a str) -> Result<Option<&'a str>, ApiError> {
    let mut values = request.header_values(name);
    let value = values.next();
    if values.next().is_some() {
        return Err(ApiError(400, "duplicate_header"));
    }
    Ok(value)
}

fn read_request(reader: &mut BufReader<&mut TcpStream>) -> Result<Request, ApiError> {
    let mut head = Vec::new();
    let deadline = Instant::now() + SOCKET_TIMEOUT;
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() == MAX_HEADER_BYTES {
            return Err(ApiError(413, "request_head_too_large"));
        }
        update_read_timeout(reader, deadline)?;
        let available = reader
            .fill_buf()
            .map_err(|_| ApiError(400, "malformed_request_head"))?;
        if available.is_empty() {
            return Err(ApiError(400, "incomplete_request_head"));
        }
        let mut consumed = 0;
        for &byte in available {
            if head.len() == MAX_HEADER_BYTES || head.ends_with(b"\r\n\r\n") {
                break;
            }
            head.push(byte);
            consumed += 1;
        }
        reader.consume(consumed);
    }
    Request::parse(&head).map_err(|_| ApiError(400, "malformed_request_head"))
}

fn update_read_timeout(
    reader: &mut BufReader<&mut TcpStream>,
    deadline: Instant,
) -> Result<(), ApiError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ApiError(400, "request_timeout"));
    }
    reader
        .get_mut()
        .set_read_timeout(Some(remaining))
        .map_err(|_| ApiError(400, "request_timeout"))
}

fn read_body(reader: &mut BufReader<&mut TcpStream>, length: usize) -> Result<Vec<u8>, ApiError> {
    let mut body = vec![0; length];
    let deadline = Instant::now() + SOCKET_TIMEOUT;
    let mut read = 0;
    while read < length {
        update_read_timeout(reader, deadline)?;
        let count = reader
            .read(&mut body[read..])
            .map_err(|_| ApiError(400, "incomplete_body"))?;
        if count == 0 {
            return Err(ApiError(400, "incomplete_body"));
        }
        read += count;
    }
    Ok(body)
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|_| ApiError(400, "invalid_json"))
}

fn parse_draft_request<T: DeserializeOwned>(
    body: &[u8],
    draft: impl FnOnce(&Value) -> &Value,
) -> Result<T, ApiError> {
    parse(body).map_err(|error| match serde_json::from_slice::<Value>(body) {
        Ok(value) => draft_json_error(draft(&value), error.1),
        Err(_) => error,
    })
}

fn draft_json_error(draft: &Value, fallback: &'static str) -> ApiError {
    let error = match draft.as_object().map(|fields| fields.get("profile_source")) {
        Some(None) => "profile_source_required",
        Some(Some(source)) if !matches!(source.as_str(), Some("scenario" | "custom")) => {
            "profile_source_must_be_scenario_or_custom"
        }
        _ => fallback,
    };
    ApiError(400, error)
}

fn json_response(out: &mut impl Write, result: ApiResult) -> io::Result<()> {
    let (status, data) = match result {
        Ok(value) => (200, value),
        Err(ApiError(status, error)) => (status, json!({"error":error})),
    };
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    };
    let body = serde_json::to_vec(&data)?;
    write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        body.len()
    )?;
    out.write_all(&body)?;
    out.flush()
}
