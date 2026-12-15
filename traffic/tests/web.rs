//! Interface-level tests for the W6 local read-only watch dashboard (GT-11, GT-12).
//!
//! Requests are fed directly to the handler and hubs are injected, so no test
//! opens a real listening port or sleeps. Synchronization between the blocking
//! NDJSON feed and SSE readers uses channels, never timers.

use std::{
    io::{self, BufReader, Cursor, Read},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use serde_json::{Value, json};
use traffic::web::{
    CSP, Hub, INDEX_HTML, REPLAY_CAPACITY, Request, Response, Role, SseEvent, Subscription, Tokens,
    WatchConfig, feed_ndjson, handle_bytes, handle_request, parse_listen,
};

const PORT: u16 = 18080;
const VIEWER: &str = "viewer-token-abc";
const OPERATOR: &str = "operator-token-xyz";

fn config() -> WatchConfig {
    WatchConfig::new(
        PORT,
        Tokens::new(Some(VIEWER.to_owned()), Some(OPERATOR.to_owned())).expect("valid tokens"),
    )
}

fn host() -> String {
    format!("127.0.0.1:{PORT}")
}

fn raw(method: &str, target: &str, headers: &[(&str, &str)]) -> String {
    let mut raw = format!("{method} {target} HTTP/1.1\r\n");
    for (name, value) in headers {
        raw.push_str(name);
        raw.push_str(": ");
        raw.push_str(value);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    raw
}

fn send_raw(hub: &Hub, config: &WatchConfig, request: &str) -> Response {
    handle_bytes(request.as_bytes(), hub, config)
}

fn get(hub: &Hub, config: &WatchConfig, target: &str, token: Option<&str>) -> Response {
    let host = host();
    let auth = token.map(|token| format!("Bearer {token}"));
    let mut headers = vec![("Host", host.as_str())];
    if let Some(auth) = auth.as_deref() {
        headers.push(("Authorization", auth));
    }
    send_raw(hub, config, &raw("GET", target, &headers))
}

fn open_events(
    hub: &Hub,
    config: &WatchConfig,
    token: &str,
    last_event_id: Option<&str>,
) -> Response {
    let host = host();
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Host", host.as_str()), ("Authorization", auth.as_str())];
    if let Some(id) = last_event_id {
        headers.push(("Last-Event-ID", id));
    }
    send_raw(hub, config, &raw("GET", "/events", &headers))
}

fn state_json(hub: &Hub, config: &WatchConfig, token: &str) -> Value {
    let response = get(hub, config, "/state.json", Some(token));
    assert_eq!(response.status(), 200);
    serde_json::from_slice(response.body_bytes().expect("JSON body")).expect("valid state JSON")
}

fn body_text(response: &Response) -> String {
    String::from_utf8(response.body_bytes().expect("buffered body").to_vec()).expect("UTF-8 body")
}

fn next_state(sub: &mut Subscription) -> (u64, Value) {
    let event = sub.try_next().expect("expected a state event");
    assert_eq!(event.event, "state");
    let id = event.id.expect("state event carries an id");
    let value: Value = serde_json::from_str(&event.data).expect("state data is JSON");
    (id, value)
}

fn next_farewell(sub: &mut Subscription) -> Value {
    let event = sub.try_next().expect("expected a farewell event");
    assert_eq!(event.event, "farewell");
    assert_eq!(event.id, None);
    serde_json::from_str(&event.data).expect("farewell data is JSON")
}

/// Blocking variants, used only when a feed thread is publishing concurrently.
fn next_state_blocking(sub: &mut Subscription) -> (u64, Value) {
    let event = sub.next().expect("expected a state event");
    assert_eq!(event.event, "state");
    let id = event.id.expect("state event carries an id");
    let value: Value = serde_json::from_str(&event.data).expect("state data is JSON");
    (id, value)
}

fn next_farewell_blocking(sub: &mut Subscription) -> Value {
    let event = sub.next().expect("expected a farewell event");
    assert_eq!(event.event, "farewell");
    assert_eq!(event.id, None);
    serde_json::from_str(&event.data).expect("farewell data is JSON")
}

fn no_more(sub: &mut Subscription) {
    if let Some(event) = sub.try_next() {
        panic!("unexpected extra SSE event: {event:?}");
    }
}

fn assert_security_headers(response: &Response) {
    assert_eq!(response.header("Content-Security-Policy"), Some(CSP));
    assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(response.header("Cache-Control"), Some("no-store"));
    assert_eq!(response.header("Referrer-Policy"), Some("no-referrer"));
    assert_eq!(response.header("X-Frame-Options"), Some("DENY"));
    assert_eq!(response.header("Connection"), Some("close"));
    assert!(
        response.header("Set-Cookie").is_none(),
        "watch must not set cookies"
    );
}

/// W2-shaped state row (no W4 additive fields).
fn state(t_ms: u64, sent: u64, pps_1s: u64) -> Value {
    json!({
        "t_ms": t_ms,
        "pps_avg": 100.0,
        "run": {
            "mode": "send",
            "target_pps": 1000,
            "threads": 1,
            "seed": 42,
            "scenario": "all",
            "pcap": null,
            "speed": null
        },
        "sent": sent,
        "pps_1s": pps_1s,
        "errors": {"send_err": 0, "would_block": 0, "load_err": 0},
        "profiles": [{
            "name": "web",
            "sent": sent,
            "pps_1s": pps_1s,
            "weight": 1,
            "tuple_hash": "abcd"
        }],
        "planned": sent,
        "attempted": sent,
        "received": 0,
        "failed": 0,
        "final": false,
        "stopped": false,
        "runtime_error": null
    })
}

/// W4-shaped state row with the additive fields (`threads`, `paused`, `errors.short_send`).
fn state_w4(t_ms: u64, sent: u64) -> Value {
    let mut row = state(t_ms, sent, 100);
    row["paused"] = json!(true);
    row["errors"]["short_send"] = json!(3);
    row["threads"] = json!([{
        "id": 0,
        "target_pps": 500,
        "sent": sent,
        "attempted": sent,
        "send_err": 0,
        "would_block": 0,
        "short_send": 3
    }]);
    row
}

// ---------------------------------------------------------------------------
// GT-11: SSE first frame, increments, reconnect with Last-Event-ID, ordering
// ---------------------------------------------------------------------------

#[test]
fn gt11_fresh_connection_first_event_is_latest_full_state_then_increments() {
    let hub = Hub::new();
    let cfg = config();
    let first = state(1000, 100, 100);
    let second = state(2000, 200, 100);
    let third = state(3000, 300, 100);
    assert_eq!(hub.push(first), 1);
    assert_eq!(hub.push(second), 2);
    assert_eq!(hub.push(third.clone()), 3);

    let response = open_events(&hub, &cfg, VIEWER, None);
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.header("Content-Type"),
        Some("text/event-stream; charset=utf-8")
    );
    assert!(response.header("Content-Length").is_none());
    assert_eq!(hub.subscriber_count(), 1);
    let mut sub = response.into_sse().expect("SSE body");

    // Fresh connection: one full snapshot at the current id, no history replay.
    let (id, value) = next_state(&mut sub);
    assert_eq!(id, 3);
    assert_eq!(value, third);
    no_more(&mut sub);

    // Increment: the next NDJSON row is delivered as the next state event.
    let fourth = state(4000, 400, 100);
    assert_eq!(hub.push(fourth.clone()), 4);
    let (id, value) = next_state(&mut sub);
    assert_eq!(id, 4);
    assert_eq!(value, fourth);
    no_more(&mut sub);

    // `/state.json` carries the exact same serialized state as the SSE data.
    let response = get(&hub, &cfg, "/state.json", Some(VIEWER));
    assert_eq!(response.status(), 200);
    let body = body_text(&response);
    let mut fresh = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    let event = fresh.try_next().expect("snapshot");
    assert_eq!(event.data, body);
    assert_eq!(
        serde_json::from_str::<Value>(&event.data).expect("JSON"),
        fourth
    );
}

#[test]
fn gt11_live_events_are_ordered_without_duplicates_or_gaps() {
    let hub = Hub::new();
    let cfg = config();
    let mut first = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    let mut second = open_events(&hub, &cfg, OPERATOR, None)
        .into_sse()
        .expect("SSE body");
    assert_eq!(hub.subscriber_count(), 2);
    assert!(first.try_next().is_none(), "nothing published yet");

    for index in 1..=5u64 {
        let row = state(index * 1000, index * 100, 100);
        assert_eq!(hub.push(row), index);
    }
    let first_ids: Vec<u64> = (1..=5)
        .map(|_| next_state(&mut first).0)
        .collect::<Vec<_>>();
    let second_ids: Vec<u64> = (1..=5)
        .map(|_| next_state(&mut second).0)
        .collect::<Vec<_>>();
    assert_eq!(first_ids, vec![1, 2, 3, 4, 5]);
    assert_eq!(second_ids, vec![1, 2, 3, 4, 5]);
    // Each event's data matches its sequence id: sent = index * 100.
    for (offset, id) in first_ids.iter().enumerate() {
        assert_eq!(*id, offset as u64 + 1);
    }
    no_more(&mut first);
    no_more(&mut second);
}

#[test]
fn gt11_disconnect_and_reconnect_with_last_event_id_has_no_duplicates_or_gaps() {
    let hub = Hub::new();
    let cfg = config();
    let mut client_a = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    let first = state(1000, 100, 100);
    let second = state(2000, 200, 100);
    hub.push(first);
    hub.push(second);
    assert_eq!(next_state(&mut client_a).0, 1);
    assert_eq!(next_state(&mut client_a).0, 2);

    // Client A disconnects after id 2; ids 3 and 4 are published while it is away.
    drop(client_a);
    let third = state(3000, 300, 100);
    let fourth = state(4000, 400, 100);
    hub.push(third.clone());
    hub.push(fourth.clone());
    assert_eq!(
        hub.subscriber_count(),
        0,
        "dead subscriber is pruned on push"
    );

    // Client B resumes from id 2 and must receive exactly 3, 4, then live 5.
    let mut client_b = open_events(&hub, &cfg, VIEWER, Some("2"))
        .into_sse()
        .expect("SSE body");
    assert_eq!(hub.subscriber_count(), 1);
    let (id, value) = next_state(&mut client_b);
    assert_eq!(id, 3);
    assert_eq!(value, third);
    let (id, value) = next_state(&mut client_b);
    assert_eq!(id, 4);
    assert_eq!(value, fourth);
    no_more(&mut client_b);

    let fifth = state(5000, 500, 100);
    assert_eq!(hub.push(fifth.clone()), 5);
    let (id, value) = next_state(&mut client_b);
    assert_eq!(id, 5);
    assert_eq!(value, fifth);
    no_more(&mut client_b);

    // Reconnecting with the current id replays nothing and only delivers future rows.
    let mut client_c = open_events(&hub, &cfg, VIEWER, Some("5"))
        .into_sse()
        .expect("SSE body");
    assert!(client_c.try_next().is_none());
    let sixth = state(6000, 600, 100);
    hub.push(sixth.clone());
    let (id, value) = next_state(&mut client_c);
    assert_eq!(id, 6);
    assert_eq!(value, sixth);
    no_more(&mut client_c);
}

#[test]
fn gt11_replay_is_bounded_and_unknown_ids_fall_back_to_snapshot() {
    let cfg = config();
    let hub = Hub::new();
    let rows: Vec<Value> = (1..=5u64)
        .map(|index| state(index * 1000, index * 100, 100))
        .collect();
    for row in &rows {
        hub.push(row.clone());
    }

    // Future / unknown / malformed ids fall back to one snapshot at the current id.
    for last in [Some("99"), Some("abc"), Some("-1"), Some("")] {
        let mut sub = open_events(&hub, &cfg, VIEWER, last)
            .into_sse()
            .expect("SSE body");
        let (id, value) = next_state(&mut sub);
        assert_eq!(id, 5, "last_event_id={last:?}");
        assert_eq!(value, rows[4]);
        no_more(&mut sub);
    }

    // Bounded buffer: publish REPLAY_CAPACITY + 10 rows, so ids 11..=266 remain.
    let hub = Hub::new();
    let total = REPLAY_CAPACITY as u64 + 10;
    for index in 1..=total {
        hub.push(state(index * 1000, index * 100, 100));
    }
    let oldest = total - REPLAY_CAPACITY as u64 + 1;
    assert_eq!(oldest, 11);

    // Older than the buffer -> snapshot only.
    let mut too_old = open_events(&hub, &cfg, VIEWER, Some("1"))
        .into_sse()
        .expect("SSE body");
    let (id, _) = next_state(&mut too_old);
    assert_eq!(id, total);
    no_more(&mut too_old);

    // Exactly at the start of the buffer and in the middle -> complete replay, in order.
    for last in [oldest - 1, 20, total - 1] {
        let mut sub = open_events(&hub, &cfg, VIEWER, Some(&last.to_string()))
            .into_sse()
            .expect("SSE body");
        let mut ids = Vec::new();
        while let Some(event) = sub.try_next() {
            assert_eq!(event.event, "state");
            let id = event.id.expect("state id");
            let value: Value = serde_json::from_str(&event.data).expect("JSON");
            assert_eq!(value["sent"], json!(id * 100));
            ids.push(id);
        }
        let expected: Vec<u64> = (last + 1..=total).collect();
        assert_eq!(ids, expected, "last_event_id={last}");
    }

    // Full replay from 0 when the buffer still holds id 1.
    let small = Hub::new();
    for index in 1..=3u64 {
        small.push(state(index * 1000, index * 100, 100));
    }
    let mut sub = open_events(&small, &cfg, VIEWER, Some("0"))
        .into_sse()
        .expect("SSE body");
    assert_eq!(next_state(&mut sub).0, 1);
    assert_eq!(next_state(&mut sub).0, 2);
    assert_eq!(next_state(&mut sub).0, 3);
    no_more(&mut sub);
}

#[test]
fn gt11_event_wire_format_and_farewell_payload() {
    let event = SseEvent {
        event: "state",
        id: Some(7),
        data: "{\"a\":1}".to_owned(),
    };
    assert_eq!(event.wire(), "event: state\nid: 7\ndata: {\"a\":1}\n\n");
    let farewell = SseEvent {
        event: "farewell",
        id: None,
        data: "{\"reason\":\"final\"}".to_owned(),
    };
    assert_eq!(
        farewell.wire(),
        "event: farewell\ndata: {\"reason\":\"final\"}\n\n"
    );

    let hub = Hub::new();
    let cfg = config();
    let mut row = state(1000, 100, 100);
    row["final"] = json!(true);
    hub.push(row.clone());
    let mut live = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    assert_eq!(next_state(&mut live).0, 1);

    hub.finish("final");
    let data = next_farewell(&mut live);
    assert_eq!(data["reason"], "final");
    assert_eq!(data["last_id"], 1);
    assert_eq!(data["final"], true);
    assert_eq!(data["stopped"], false);
    assert!(data["runtime_error"].is_null());
    assert!(
        live.try_next().is_none(),
        "subscriber channel closes after farewell"
    );
    assert_eq!(hub.subscriber_count(), 0);

    // finish is idempotent and pushes after finish are ignored.
    hub.finish("stopped");
    assert_eq!(hub.push(state(2000, 200, 100)), 1);
    assert_eq!(hub.latest().expect("latest").1, row);

    // A late subscriber gets the snapshot followed by the original farewell.
    let mut late = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    assert_eq!(next_state(&mut late).0, 1);
    let data = next_farewell(&mut late);
    assert_eq!(data["reason"], "final");
    assert!(late.try_next().is_none());
}

// A blocking reader fed by a channel, so `feed_ndjson` can be exercised live.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
    eof: bool,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.offset < self.current.len() {
                let count = buf.len().min(self.current.len() - self.offset);
                buf[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
                self.offset += count;
                return Ok(count);
            }
            if self.eof {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(chunk) if chunk.is_empty() => self.eof = true,
                Ok(chunk) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Err(_) => self.eof = true,
            }
        }
    }
}

#[test]
fn gt11_feed_ndjson_streams_increments_live_then_sends_farewell() {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let hub = Arc::new(Hub::new());
    let feed_hub = Arc::clone(&hub);
    let reader = BufReader::new(ChannelReader {
        rx,
        current: Vec::new(),
        offset: 0,
        eof: false,
    });
    let handle = thread::spawn(move || feed_ndjson(reader, &feed_hub));

    let cfg = config();
    // Subscribe before the feed publishes anything: no snapshot, only live rows.
    let mut sub = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    assert!(sub.try_next().is_none());

    let first = state(1000, 100, 100);
    let second = state(2000, 200, 100);
    tx.send(format!("{}\n", first).into_bytes())
        .expect("send row 1");
    let (id, value) = next_state_blocking(&mut sub);
    assert_eq!(id, 1);
    assert_eq!(value, first);

    // A malformed line is counted and skipped, not published.
    tx.send(b"not-json\n\n[1,2,3]\n".to_vec())
        .expect("send junk");
    tx.send(format!("{}\n", second).into_bytes())
        .expect("send row 2");
    let (id, value) = next_state_blocking(&mut sub);
    assert_eq!(id, 2);
    assert_eq!(value, second);

    tx.send(Vec::new()).expect("signal EOF");
    let farewell = next_farewell_blocking(&mut sub);
    assert_eq!(farewell["reason"], "eof");
    assert_eq!(farewell["last_id"], 2);
    assert_eq!(farewell["final"], false);
    assert!(sub.try_next().is_none());

    let summary = handle.join().expect("feed thread").expect("feed result");
    assert_eq!(summary.states, 2);
    assert_eq!(summary.ignored, 2);
    assert_eq!(summary.reason, "eof");
}

fn last_farewell(hub: &Hub) -> Value {
    let mut sub = hub.subscribe(None);
    let mut found = None;
    while let Some(event) = sub.try_next() {
        if event.event == "farewell" {
            found = Some(serde_json::from_str(&event.data).expect("farewell JSON"));
        }
    }
    found.expect("farewell event")
}

#[test]
fn gt11_feed_reason_follows_final_stopped_runtime_error_and_eof() {
    let cases: Vec<(Vec<Value>, &str, u64)> = vec![
        (vec![state(1000, 100, 100)], "eof", 0),
        (
            vec![{
                let mut row = state(1000, 100, 100);
                row["final"] = json!(true);
                row
            }],
            "final",
            0,
        ),
        (
            vec![{
                let mut row = state(1000, 100, 100);
                row["stopped"] = json!(true);
                row
            }],
            "stopped",
            0,
        ),
        (
            vec![{
                let mut row = state(1000, 100, 100);
                row["final"] = json!(true);
                row["stopped"] = json!(true);
                row["runtime_error"] = json!("send failed: permission denied");
                row
            }],
            "runtime_error",
            0,
        ),
        (vec![], "empty", 0),
    ];
    for (rows, expected_reason, expected_ignored) in cases {
        let hub = Hub::new();
        let mut input = String::new();
        for row in &rows {
            input.push_str(&row.to_string());
            input.push('\n');
        }
        let summary = feed_ndjson(Cursor::new(input), &hub).expect("feed ok");
        assert_eq!(summary.states, rows.len() as u64);
        assert_eq!(summary.ignored, expected_ignored);
        assert_eq!(summary.reason, expected_reason);
        let data = last_farewell(&hub);
        assert_eq!(data["reason"], expected_reason);
        assert_eq!(data["last_id"], rows.len() as u64);
        if let Some(last) = rows.last() {
            assert_eq!(data["final"], last["final"]);
            assert_eq!(data["stopped"], last["stopped"]);
            assert_eq!(data["runtime_error"], last["runtime_error"]);
        } else {
            assert!(data["final"].is_null());
            assert!(data["stopped"].is_null());
            assert!(data["runtime_error"].is_null());
        }
    }

    // Invalid lines only: nothing is published, reason is empty, junk is counted.
    let hub = Hub::new();
    let summary = feed_ndjson(Cursor::new("not json\n[1]\n\"str\"\n\n"), &hub).expect("feed ok");
    assert_eq!(summary.states, 0);
    assert_eq!(summary.ignored, 3);
    assert_eq!(summary.reason, "empty");
    assert!(hub.latest().is_none());
    assert_eq!(last_farewell(&hub)["reason"], "empty");
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("injected read failure"))
    }
}

#[test]
fn gt11_feed_read_error_finishes_hub_with_io_error() {
    let hub = Hub::new();
    let error = feed_ndjson(BufReader::new(FailingReader), &hub).expect_err("read must fail");
    assert_eq!(error.kind(), io::ErrorKind::Other);
    let data = last_farewell(&hub);
    assert_eq!(data["reason"], "io_error");
    assert_eq!(data["last_id"], 0);

    // A second finish call is a no-op; the hub stays finished.
    hub.finish("later");
    assert_eq!(last_farewell(&hub)["reason"], "io_error");
}

// ---------------------------------------------------------------------------
// GT-12: authentication, Host/Origin, methods, page, config validation
// ---------------------------------------------------------------------------

#[test]
fn gt12_state_json_requires_a_valid_viewer_or_operator_token() {
    let hub = Hub::new();
    let cfg = config();
    let row = state(1000, 424242, 100);
    hub.push(row.clone());

    // Missing token.
    let response = get(&hub, &cfg, "/state.json", None);
    assert_eq!(response.status(), 401);
    assert!(response.header("WWW-Authenticate").is_some());
    assert_security_headers(&response);
    let body = body_text(&response);
    assert!(!body.contains("424242"), "401 must not leak state: {body}");
    assert!(!body.contains(VIEWER), "401 must not echo tokens: {body}");

    // Wrong token, including a prefix and a longer lookalike.
    for wrong in [
        "wrong-token",
        "viewer-token-ab",
        "viewer-token-abcd",
        OPERATOR,
    ] {
        let host = host();
        let auth = format!("Bearer {wrong}");
        let response = send_raw(
            &hub,
            &cfg,
            &raw(
                "GET",
                "/state.json",
                &[("Host", host.as_str()), ("Authorization", auth.as_str())],
            ),
        );
        if wrong == OPERATOR {
            // The operator token is valid for read endpoints.
            assert_eq!(response.status(), 200);
            assert_eq!(body_text(&response), row.to_string());
        } else {
            assert_eq!(response.status(), 401, "wrong token {wrong:?}");
            assert!(!body_text(&response).contains("424242"));
            assert!(!body_text(&response).contains(wrong));
        }
    }

    // Tokens in the query string are never accepted, with or without an auth header.
    for target in [
        format!("/state.json?token={VIEWER}"),
        format!("/state.json?watch_token={VIEWER}&token={OPERATOR}"),
    ] {
        let response = get(&hub, &cfg, &target, None);
        assert_eq!(
            response.status(),
            401,
            "query token must be rejected: {target}"
        );
        let body = body_text(&response);
        assert!(!body.contains("424242"));
        assert!(!body.contains(VIEWER));
        assert!(!body.contains(OPERATOR));
    }

    // Viewer token works via Bearer and via X-Watch-Token.
    let host = host();
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[("Host", host.as_str()), ("X-Watch-Token", VIEWER)],
        ),
    );
    assert_eq!(response.status(), 200);
    assert_eq!(body_text(&response), row.to_string());

    // Bearer scheme is case-insensitive; other schemes are rejected.
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Authorization", &format!("bearer {VIEWER}")),
            ],
        ),
    );
    assert_eq!(response.status(), 200);
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Authorization", &format!("Basic {VIEWER}")),
            ],
        ),
    );
    assert_eq!(response.status(), 401);

    // Operator token alone is enough (viewer not configured).
    let operator_only = WatchConfig::new(
        PORT,
        Tokens::new(None, Some(OPERATOR.to_owned())).expect("valid tokens"),
    );
    assert_eq!(state_json(&hub, &operator_only, OPERATOR), row);
    assert_eq!(
        get(&hub, &operator_only, "/state.json", Some(VIEWER)).status(),
        401
    );

    // A presented invalid credential rejects the request even if the other header is valid.
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Authorization", "Bearer wrong-token"),
                ("X-Watch-Token", VIEWER),
            ],
        ),
    );
    assert_eq!(response.status(), 401);
    assert!(!body_text(&response).contains("424242"));
}

#[test]
fn gt12_events_requires_a_valid_token_and_registers_no_subscriber_on_401() {
    let hub = Hub::new();
    let cfg = config();
    hub.push(state(1000, 424242, 100));

    for target in [
        "/events".to_owned(),
        format!("/events?token={VIEWER}&watch_token={VIEWER}"),
    ] {
        let response = get(&hub, &cfg, &target, None);
        assert_eq!(response.status(), 401, "target {target}");
        assert_eq!(
            response.header("Content-Type"),
            Some("application/json; charset=utf-8")
        );
        assert!(!body_text(&response).contains("424242"));
        assert_eq!(
            hub.subscriber_count(),
            0,
            "401 must not register a subscriber"
        );
    }
    for token in ["wrong-token", "viewer-token-ab"] {
        let response = open_events(&hub, &cfg, token, None);
        assert_eq!(response.status(), 401);
        assert!(!body_text(&response).contains("424242"));
        assert_eq!(hub.subscriber_count(), 0);
    }

    let viewer = open_events(&hub, &cfg, VIEWER, None);
    assert_eq!(viewer.status(), 200);
    assert_eq!(hub.subscriber_count(), 1);
    let mut sub = viewer.into_sse().expect("SSE body");
    assert_eq!(next_state(&mut sub).0, 1);

    let operator = open_events(&hub, &cfg, OPERATOR, None);
    assert_eq!(operator.status(), 200);
    assert_eq!(hub.subscriber_count(), 2);
    let operator_only = WatchConfig::new(
        PORT,
        Tokens::new(None, Some(OPERATOR.to_owned())).expect("valid tokens"),
    );
    assert_eq!(
        open_events(&hub, &operator_only, VIEWER, None).status(),
        401
    );
    assert_eq!(
        open_events(&hub, &operator_only, OPERATOR, None).status(),
        200
    );
}

#[test]
fn gt12_host_header_is_whitelisted_to_loopback_and_exact_port() {
    let hub = Hub::new();
    let cfg = config();
    hub.push(state(1000, 424242, 100));
    let auth = format!("Bearer {VIEWER}");

    for host in [
        format!("127.0.0.1:{PORT}"),
        format!("localhost:{PORT}"),
        format!("LOCALHOST:{PORT}"),
    ] {
        let response = send_raw(
            &hub,
            &cfg,
            &raw(
                "GET",
                "/state.json",
                &[("Host", host.as_str()), ("Authorization", auth.as_str())],
            ),
        );
        assert_eq!(response.status(), 200, "host {host}");
    }

    for host in [
        format!("evil.example:{PORT}"),
        "evil.example".to_owned(),
        format!("127.0.0.1:{}", PORT + 1),
        "127.0.0.1".to_owned(),
        format!("0.0.0.0:{PORT}"),
        format!("127.0.0.2:{PORT}"),
        format!("[::1]:{PORT}"),
        format!("localhost.evil:{PORT}"),
        format!("127.0.0.1:{PORT}.evil"),
        format!("127.0.0.1:{PORT}:extra"),
    ] {
        let response = send_raw(
            &hub,
            &cfg,
            &raw(
                "GET",
                "/state.json",
                &[("Host", host.as_str()), ("Authorization", auth.as_str())],
            ),
        );
        assert_eq!(response.status(), 403, "host {host}");
        let body = body_text(&response);
        assert!(!body.contains("424242"), "403 must not leak state");
        assert!(!body.contains(&host), "403 must not echo Host");
    }

    // Host is validated for the static page too.
    for host in [format!("evil.example:{PORT}"), format!("0.0.0.0:{PORT}")] {
        let response = send_raw(&hub, &cfg, &raw("GET", "/", &[("Host", host.as_str())]));
        assert_eq!(response.status(), 403, "page host {host}");
    }

    // Missing and duplicate Host are 400.
    let response = send_raw(&hub, &cfg, "GET / HTTP/1.1\r\n\r\n");
    assert_eq!(response.status(), 400);
    let host = host();
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Host", "evil.example"),
                ("Authorization", auth.as_str()),
            ],
        ),
    );
    assert_eq!(response.status(), 400);
    assert!(!body_text(&response).contains("424242"));
}

#[test]
fn gt12_origin_must_be_exact_same_origin_when_present() {
    let hub = Hub::new();
    let cfg = config();
    hub.push(state(1000, 424242, 100));
    let host = host();
    let auth = format!("Bearer {VIEWER}");

    for origin in [
        format!("http://127.0.0.1:{PORT}"),
        format!("http://localhost:{PORT}"),
    ] {
        let response = send_raw(
            &hub,
            &cfg,
            &raw(
                "GET",
                "/state.json",
                &[
                    ("Host", host.as_str()),
                    ("Origin", origin.as_str()),
                    ("Authorization", auth.as_str()),
                ],
            ),
        );
        assert_eq!(response.status(), 200, "origin {origin}");
    }

    for origin in [
        format!("http://evil.example:{PORT}"),
        format!("http://127.0.0.1:{}", PORT + 1),
        format!("https://127.0.0.1:{PORT}"),
        format!("http://127.0.0.1:{PORT}/"),
        format!("http://127.0.0.2:{PORT}"),
        format!("http://localhost:{PORT}.evil"),
        format!("http://127.0.0.1:{PORT}.evil"),
        "http://127.0.0.1".to_owned(),
        "null".to_owned(),
        "".to_owned(),
    ] {
        let response = send_raw(
            &hub,
            &cfg,
            &raw(
                "GET",
                "/state.json",
                &[
                    ("Host", host.as_str()),
                    ("Origin", origin.as_str()),
                    ("Authorization", auth.as_str()),
                ],
            ),
        );
        assert_eq!(response.status(), 403, "origin {origin}");
        let body = body_text(&response);
        assert!(!body.contains("424242"), "403 must not leak state");
        if !origin.is_empty() {
            assert!(!body.contains(&origin), "403 must not echo Origin");
        }
    }

    // Invalid Origin is rejected even for the static page (no token needed).
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/",
            &[("Host", host.as_str()), ("Origin", "http://evil.example")],
        ),
    );
    assert_eq!(response.status(), 403);

    // Duplicate Origin headers are rejected.
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Origin", &format!("http://127.0.0.1:{PORT}")),
                ("Origin", &format!("http://localhost:{PORT}")),
                ("Authorization", auth.as_str()),
            ],
        ),
    );
    assert_eq!(response.status(), 403);

    // Missing Origin with an explicit token header is accepted (no cookies, no CSRF surface).
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[("Host", host.as_str()), ("Authorization", auth.as_str())],
        ),
    );
    assert_eq!(response.status(), 200);
}

#[test]
fn gt12_only_get_is_allowed_and_there_are_no_write_endpoints() {
    let hub = Hub::new();
    let cfg = config();
    hub.push(state(1000, 424242, 100));
    let host = host();
    let origin = format!("http://127.0.0.1:{PORT}");
    let auth = format!("Bearer {OPERATOR}");

    for method in ["POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "TRACE"] {
        for target in [
            "/",
            "/state.json",
            "/events",
            "/pause",
            "/resume",
            "/stop",
            "/rate",
            "/send",
        ] {
            let response = send_raw(
                &hub,
                &cfg,
                &raw(
                    method,
                    target,
                    &[
                        ("Host", host.as_str()),
                        ("Origin", origin.as_str()),
                        ("Authorization", auth.as_str()),
                    ],
                ),
            );
            assert_eq!(response.status(), 405, "{method} {target}");
            assert_eq!(response.header("Allow"), Some("GET"), "{method} {target}");
            let body = body_text(&response);
            assert!(
                !body.contains("424242"),
                "{method} {target} must not leak state"
            );
            assert_security_headers(&response);
        }
    }
    assert_eq!(
        hub.subscriber_count(),
        0,
        "write attempts must not subscribe"
    );

    // Unknown paths are 404; this includes plausible control endpoints.
    for target in [
        "/control",
        "/send",
        "/pause",
        "/resume",
        "/rate",
        "/stop",
        "/state.json/extra",
        "/events/",
        "/index.html",
        "/favicon.ico",
    ] {
        let response = get(&hub, &cfg, target, Some(VIEWER));
        assert_eq!(response.status(), 404, "target {target}");
        assert!(!body_text(&response).contains("424242"));
        assert_security_headers(&response);
    }
}

#[test]
fn gt12_security_headers_on_every_response_class() {
    let hub = Hub::new();
    let cfg = config();
    let host = host();
    let origin = format!("http://127.0.0.1:{PORT}");

    // 200 HTML, static, no token required.
    let response = send_raw(&hub, &cfg, &raw("GET", "/", &[("Host", host.as_str())]));
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.header("Content-Type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        response.header("Content-Length"),
        Some(INDEX_HTML.len().to_string().as_str())
    );
    assert_eq!(body_text(&response), INDEX_HTML);
    assert_security_headers(&response);

    // 503 before any state exists.
    let response = get(&hub, &cfg, "/state.json", Some(VIEWER));
    assert_eq!(response.status(), 503);
    assert_eq!(
        response.header("Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert!(!body_text(&response).contains("\"sent\""));
    assert_security_headers(&response);

    hub.push(state(1000, 100, 100));

    // 200 JSON.
    let response = get(&hub, &cfg, "/state.json", Some(VIEWER));
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.header("Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        response.header("Content-Length"),
        Some(body_text(&response).len().to_string().as_str())
    );
    assert_security_headers(&response);

    // 200 SSE.
    let response = open_events(&hub, &cfg, VIEWER, None);
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.header("Content-Type"),
        Some("text/event-stream; charset=utf-8")
    );
    assert_security_headers(&response);
    drop(response);

    // 401, 403, 404, 405, 400 all carry the same baseline headers.
    let response = get(&hub, &cfg, "/state.json", None);
    assert_eq!(response.status(), 401);
    assert_security_headers(&response);
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Origin", &format!("http://evil.example:{PORT}")),
            ],
        ),
    );
    assert_eq!(response.status(), 403);
    assert_security_headers(&response);
    let response = get(&hub, &cfg, "/nope", Some(VIEWER));
    assert_eq!(response.status(), 404);
    assert_security_headers(&response);
    let response = send_raw(
        &hub,
        &cfg,
        &raw(
            "POST",
            "/events",
            &[
                ("Host", host.as_str()),
                ("Origin", origin.as_str()),
                ("Authorization", "Bearer wrong"),
            ],
        ),
    );
    assert_eq!(response.status(), 405);
    assert_security_headers(&response);
    let response = send_raw(&hub, &cfg, "garbage\r\n\r\n");
    assert_eq!(response.status(), 400);
    assert_security_headers(&response);
}

#[test]
fn gt12_request_parser_rejects_malformed_requests() {
    let hub = Hub::new();
    let cfg = config();
    let host = host();

    let cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"garbage".to_vec(),
        b"GET / HTTP/2.0\r\nHost: 127.0.0.1:18080\r\n\r\n".to_vec(),
        format!("get / HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
        format!("GET / HTTP/1.1\r\nHost: {host}\r\nBad Header: x\r\n\r\n").into_bytes(),
        format!("GET / HTTP/1.1\r\nHost: {host}\r\nNoColon\r\n\r\n").into_bytes(),
        format!("GET http://127.0.0.1:{PORT}/ HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
        format!("GET  / HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes(),
        format!("GET / HTTP/1.1\r\nHost: {host}\r\nX-Bad: va\x00lue\r\n\r\n").into_bytes(),
        vec![0xff, 0xfe, 0xfd],
    ];
    for raw in cases {
        let response = handle_bytes(&raw, &hub, &cfg);
        assert_eq!(
            response.status(),
            400,
            "raw: {:?}",
            String::from_utf8_lossy(&raw)
        );
        assert_security_headers(&response);
    }

    // HTTP/1.0 with the whitelisted Host is supported.
    let response = handle_bytes(
        format!("GET / HTTP/1.0\r\nHost: {host}\r\n\r\n").as_bytes(),
        &hub,
        &cfg,
    );
    assert_eq!(response.status(), 200);

    // Request::parse + handle_request expose the same dispatch path.
    let request = Request::parse(raw("GET", "/", &[("Host", host.as_str())]).as_bytes())
        .expect("valid request");
    assert_eq!(request.method, "GET");
    assert_eq!(request.target, "/");
    assert_eq!(request.version, "HTTP/1.1");
    assert_eq!(handle_request(&request, &hub, &cfg).status(), 200);
}

#[test]
fn gt12_page_is_self_contained_offline_and_read_only() {
    let html = INDEX_HTML;
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("</html>"));

    // No external resources or network fetches; no browser-native EventSource
    // (it cannot send Authorization headers and tokens must stay out of URLs).
    for forbidden in [
        "http://",
        "https://",
        "localStorage",
        "EventSource",
        "document.cookie",
        "document.write",
        "innerHTML",
        "eval(",
        "<link",
        "<script src",
        "@import",
        "url(",
        "method: 'POST'",
        "method: 'PUT'",
        "method: 'DELETE'",
        "method: 'PATCH'",
    ] {
        assert!(
            !html.contains(forbidden),
            "page must not contain {forbidden:?}"
        );
    }
    assert!(!html.contains("POST "));
    assert!(!html.contains("action="));

    // fetch + streaming reader + Authorization + Last-Event-ID + sessionStorage.
    assert!(html.contains("fetch('/events'"));
    assert!(html.contains("Authorization"));
    assert!(html.contains("Bearer "));
    assert!(html.contains("Last-Event-ID"));
    assert!(html.contains("sessionStorage"));
    assert!(html.contains("getReader"));
    assert!(html.contains("AbortController"));
    assert!(html.contains("TextDecoder"));
    assert!(!html.contains("?token="));

    // The four required blocks and their key fields are present.
    for id in [
        "overview",
        "profiles",
        "reconcile",
        "context",
        "token-form",
        "token",
        "conn-badge",
        "conn-message",
        "ov-target",
        "ov-pps",
        "ov-t",
        "ov-paused",
        "ov-final",
        "threads-table",
        "err-send",
        "err-wouldblock",
        "err-load",
        "err-short",
        "profiles-table",
        "verify-state",
        "verify-delta",
        "verify-failed",
        "probe-avail",
        "probe-agg",
        "probe-dropped",
        "probe-sum",
        "ctx-mode",
        "ctx-scenario",
        "ctx-seed",
        "ctx-pcap",
        "ctx-speed",
        "logs",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "page is missing element id {id:?}"
        );
    }
    // Missing optional data must be shown as 未提供/不可用, never fake zeros.
    assert!(html.contains("未提供"));
    assert!(html.contains("不可用"));
    // Token input is a password field; no cookie usage.
    assert!(html.contains("type=\"password\""));
    assert!(!html.contains("document.cookie"));
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(name: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "traffic-watch-test-{}-{}-{name}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    path
}

#[test]
fn gt12_token_config_validation_roles_and_secret_hygiene() {
    // At least one token, non-empty, printable ASCII only, viewer != operator.
    for (viewer, operator) in [
        (None, None),
        (Some(String::new()), None),
        (None, Some(String::new())),
        (Some("contains space".to_owned()), None),
        (None, Some("contains\ttab".to_owned())),
        (Some("line\nbreak".to_owned()), None),
        (Some("non-ascii-é".to_owned()), None),
    ] {
        let error = Tokens::new(viewer, operator).expect_err("invalid token config");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let message = error.to_string();
        assert!(!message.contains("contains space"));
        assert!(!message.contains("non-ascii-é"));
    }
    let same = "shared-secret-value";
    let error = Tokens::new(Some(same.to_owned()), Some(same.to_owned()))
        .expect_err("identical tokens must be rejected");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(
        !error.to_string().contains(same),
        "error must not echo the token"
    );

    let tokens = Tokens::new(Some(VIEWER.to_owned()), Some(OPERATOR.to_owned())).expect("valid");
    assert_eq!(tokens.authenticate(VIEWER), Some(Role::Viewer));
    assert_eq!(tokens.authenticate(OPERATOR), Some(Role::Operator));
    assert_eq!(tokens.authenticate(""), None);
    assert_eq!(tokens.authenticate("wrong"), None);
    assert_eq!(tokens.authenticate("viewer-token-ab"), None);
    assert_eq!(tokens.authenticate("viewer-token-abcd"), None);
    assert_eq!(tokens.authenticate("VIEWER-TOKEN-ABC"), None);
    assert!(!Role::Viewer.can_control());
    assert!(Role::Operator.can_control());

    // Single-role configs authenticate only their own token.
    let viewer_only = Tokens::new(Some(VIEWER.to_owned()), None).expect("valid");
    assert_eq!(viewer_only.authenticate(VIEWER), Some(Role::Viewer));
    assert_eq!(viewer_only.authenticate(OPERATOR), None);
    let operator_only = Tokens::new(None, Some(OPERATOR.to_owned())).expect("valid");
    assert_eq!(operator_only.authenticate(OPERATOR), Some(Role::Operator));
    assert_eq!(operator_only.authenticate(VIEWER), None);

    // Debug output never reveals token values (config and request).
    let cfg = WatchConfig::new(
        PORT,
        Tokens::new(Some(VIEWER.to_owned()), Some(OPERATOR.to_owned())).expect("valid"),
    );
    for debug in [format!("{tokens:?}"), format!("{cfg:?}")] {
        assert!(!debug.contains(VIEWER));
        assert!(!debug.contains(OPERATOR));
        assert!(debug.contains("<redacted>"));
    }
    let host = host();
    let request = Request::parse(
        raw(
            "GET",
            "/state.json",
            &[
                ("Host", host.as_str()),
                ("Authorization", &format!("Bearer {VIEWER}")),
                ("X-Watch-Token", OPERATOR),
            ],
        )
        .as_bytes(),
    )
    .expect("valid request");
    let debug = format!("{request:?}");
    assert!(!debug.contains(VIEWER));
    assert!(!debug.contains(OPERATOR));
    assert!(debug.contains("<redacted>"));

    // Token files: surrounding whitespace is trimmed, missing/empty files are InvalidInput.
    let path = temp_path("token");
    std::fs::write(&path, "  file-secret-token \n").expect("write token file");
    assert_eq!(
        Tokens::read_token_file(&path).expect("read token"),
        "file-secret-token"
    );
    std::fs::write(&path, " \n\t ").expect("write empty token file");
    let error = Tokens::read_token_file(&path).expect_err("empty token file");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    let missing = temp_path("missing");
    let error = Tokens::read_token_file(&missing).expect_err("missing token file");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!error.to_string().contains("file-secret-token"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn gt12_listen_address_must_be_ipv4_loopback() {
    assert_eq!(
        parse_listen("127.0.0.1:0").expect("auto port").to_string(),
        "127.0.0.1:0"
    );
    assert_eq!(
        parse_listen("127.0.0.1:18080").expect("fixed port").port(),
        18080
    );

    for bad in [
        "0.0.0.0:18080",
        "0.0.0.0:0",
        "127.0.0.2:18080",
        "192.168.1.10:18080",
        "[::1]:18080",
        "[::]:18080",
        "localhost:18080",
        "example.com:18080",
        "::1",
        "127.0.0.1",
        "127.0.0.1:99999",
        "127.0.0.1:abc",
        "",
    ] {
        let error = parse_listen(bad).expect_err("must reject listen address");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
    }
}

#[test]
fn gt12_state_semantics_keep_w2_rows_and_w4_additive_fields_intact() {
    let hub = Hub::new();
    let cfg = config();

    // W2 row: additive fields simply do not exist; nothing is fabricated.
    let w2 = state(1000, 100, 100);
    hub.push(w2.clone());
    let json = state_json(&hub, &cfg, VIEWER);
    assert_eq!(json, w2);
    assert!(json.get("threads").is_none());
    assert!(json.get("paused").is_none());
    assert!(json["errors"].get("short_send").is_none());

    let mut sub = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    let (id, value) = next_state(&mut sub);
    assert_eq!(id, 1);
    assert_eq!(value, w2);
    no_more(&mut sub);

    // W4 row: additive fields pass through unchanged, including nested
    // errors.short_send and the per-thread array.
    let w4 = state_w4(2000, 200);
    hub.push(w4.clone());
    let json = state_json(&hub, &cfg, VIEWER);
    assert_eq!(json, w4);
    assert_eq!(json["paused"], true);
    assert_eq!(json["errors"]["short_send"], 3);
    assert_eq!(json["threads"][0]["id"], 0);
    assert_eq!(json["threads"][0]["target_pps"], 500);
    assert_eq!(json["threads"][0]["short_send"], 3);

    let mut sub = open_events(&hub, &cfg, VIEWER, Some("1"))
        .into_sse()
        .expect("SSE body");
    let (id, value) = next_state(&mut sub);
    assert_eq!(id, 2);
    assert_eq!(value, w4);
    no_more(&mut sub);

    // State rows pass through verbatim regardless of unknown future keys.
    let mut future = state(3000, 300, 100);
    future["logs"] = json!([{"level": "info", "msg": "hello"}]);
    future["verify"] = json!({"state": "ok", "delta_keys": 0, "failed_profiles": []});
    future["probe"] =
        json!({"agg_rows": 12, "sample_dropped_rows": 0, "sum_count": 48, "available": true});
    hub.push(future.clone());
    assert_eq!(state_json(&hub, &cfg, VIEWER), future);
}

#[test]
fn gt12_feed_serves_original_ndjson_text_without_float_rewriting() {
    let hub = Hub::new();
    let cfg = config();
    // serde_json's default float parser rewrites this literal when a parsed
    // value is serialized again, so the watch serves the original line text.
    let first = r#"{"t_ms":55000,"pps_1s":199972.37904731018,"sent":11000000,"final":false}"#;
    let second = r#"{"t_ms":65000,"pps_1s":199972.37904731018,"sent":13000000,"final":true}"#;
    let summary = feed_ndjson(Cursor::new(format!("{first}\n{second}\n")), &hub).expect("feed");
    assert_eq!(summary.states, 2);
    assert_eq!(summary.reason, "final");

    let response = get(&hub, &cfg, "/state.json", Some(VIEWER));
    assert_eq!(body_text(&response), second);

    let mut fresh = open_events(&hub, &cfg, VIEWER, None)
        .into_sse()
        .expect("SSE body");
    let snapshot = fresh.try_next().expect("snapshot");
    assert_eq!(snapshot.event, "state");
    assert_eq!(snapshot.id, Some(2));
    assert_eq!(snapshot.data, second);
    assert_eq!(next_farewell(&mut fresh)["last_id"], 2);

    let mut replay = open_events(&hub, &cfg, VIEWER, Some("0"))
        .into_sse()
        .expect("SSE body");
    let first_event = replay.try_next().expect("first replayed state");
    assert_eq!(first_event.id, Some(1));
    assert_eq!(first_event.data, first);
    let second_event = replay.try_next().expect("second replayed state");
    assert_eq!(second_event.id, Some(2));
    assert_eq!(second_event.data, second);
    assert_eq!(next_farewell(&mut replay)["last_id"], 2);
}
