use std::{
    io::{BufRead, BufReader, Write},
    net::UdpSocket,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use traffic::console::{
    model::{Draft, Limits, ProfileSource, RunSnapshot},
    preview::{Catalog, PreviewService},
};

struct Sender {
    child: Child,
    input: Option<ChildStdin>,
    events: Receiver<Value>,
}

impl Sender {
    fn spawn(snapshot: &RunSnapshot) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_traffic"))
            .arg("console-sender")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let (tx, events) = mpsc::channel();
        let output = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let line = line.unwrap();
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut sender = Self {
            child,
            input,
            events,
        };
        sender.write(&json!({"kind":"prepare", "snapshot":snapshot}));
        sender
    }

    fn write(&mut self, value: &Value) {
        let Some(input) = &mut self.input else {
            panic!("stdin is closed")
        };
        writeln!(input, "{value}").unwrap();
    }

    fn event(&self, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let event = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if predicate(&event) {
                return event;
            }
        }
    }

    fn command(&mut self, id: &str, action: Value) -> Value {
        self.write(&json!({"kind":"command", "command_id":id, "action":action}));
        self.event(|event| event["kind"] == "ack" && event["command_id"] == id)
    }

    fn state(&self) -> Value {
        self.event(|event| event["kind"] == "state")["state"].clone()
    }

    fn exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "child failed to exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn snapshot(wall_secs: u64) -> (RunSnapshot, UdpSocket) {
    let source = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sink = UdpSocket::bind("127.0.0.2:0").unwrap();
    let mut catalog = Catalog::new();
    let toml = include_str!("../examples/local.toml")
        .replace(
            "40000-40001",
            &source.local_addr().unwrap().port().to_string(),
        )
        .replace("5300", &sink.local_addr().unwrap().port().to_string());
    catalog.register_builtin("test", &toml);
    let mut service = PreviewService::new(catalog, Limits::default(), 1);
    let preview = service
        .preview(
            Draft {
                profile_source: ProfileSource::Scenario,
                packet_profiles: Vec::new(),
                scenario_id: "test".into(),
                environment_id: Some("loopback".into()),
                seed: None,
                weights: Default::default(),
                target_pps: Some(100),
                active_secs: 3,
                wall_secs,
                max_attempts: 300,
            },
            0,
        )
        .unwrap();
    (
        service
            .consume(&preview.preview_id, 1, 1, "test".into())
            .unwrap(),
        sink,
    )
}

#[test]
fn ready_requires_both_sockets() {
    let (snapshot, _occupied) = snapshot(5);
    let mut sender = Sender::spawn(&snapshot);
    assert_eq!(
        sender.events.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert_eq!(sender.exit().code(), Some(1));
}

#[test]
fn pause_resume_rate_and_eof() {
    let (snapshot, sink) = snapshot(10);
    drop(sink);
    let mut sender = Sender::spawn(&snapshot);
    sender.event(|event| event["kind"] == "ready");
    sender.write(&json!({"kind":"release"}));
    let ack = sender.command("pause-1", json!({"kind":"pause"}));
    assert_eq!(ack["result"], "applied");
    let first = sender.state();
    let second = sender.state();
    assert_eq!(first["sent"], second["sent"]);
    assert_eq!(second["pps_1s"], 0.0);
    assert_eq!(second["paused"], true);
    let ack = sender.command("rate-2", json!({"kind":"set_rate","pps":50}));
    assert_eq!(ack["target_pps"], 50);
    assert_eq!(
        ack["active_ms"],
        sender.command("resume-3", json!({"kind":"resume"}))["active_ms"]
    );
    let next = sender.state();
    assert!(next["sent"].as_u64().unwrap() - second["sent"].as_u64().unwrap() <= 52);
    sender.input.take();
    let last = sender.event(|event| event["kind"] == "state" && event["state"]["final"] == true);
    assert_eq!(last["state"]["stopped"], true);
    assert!(sender.exit().success());
}

#[test]
fn eof_before_release_does_not_send() {
    let (snapshot, sink) = snapshot(5);
    drop(sink);
    let mut sender = Sender::spawn(&snapshot);
    sender.event(|event| event["kind"] == "ready");
    sender.input.take();
    assert_eq!(
        sender.events.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(sender.exit().success());
}

#[test]
fn attempt_budget_is_independent_of_active_time() {
    let (mut snapshot, sink) = snapshot(5);
    drop(sink);
    snapshot.preview.max_attempts = 7;
    let mut sender = Sender::spawn(&snapshot);
    sender.event(|event| event["kind"] == "ready");
    sender.write(&json!({"kind":"release"}));
    let final_event = sender.event(|event| event["state"]["final"] == true);
    assert_eq!(final_event["state"]["attempted"], 7);
    assert_eq!(final_event["state"]["sent"], 7);
    assert_eq!(final_event["end_reason"], "attempt_limit");
    assert!(sender.exit().success());
}

#[test]
fn wall_timeout_while_paused() {
    let (snapshot, sink) = snapshot(3);
    drop(sink);
    let mut sender = Sender::spawn(&snapshot);
    sender.event(|event| event["kind"] == "ready");
    sender.write(&json!({"kind":"release"}));
    sender.command("pause-1", json!({"kind":"pause"}));
    let last = sender.event(|event| event["kind"] == "state" && event["state"]["final"] == true);
    assert_eq!(last["end_reason"], "wall_limit");
    assert_eq!(last["state"]["paused"], true);
    assert!(sender.exit().success());
}
