use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use serde_json::{Value, json};

static NEXT_WORKSPACE: AtomicUsize = AtomicUsize::new(1);

struct Console {
    child: Child,
    workspace: PathBuf,
    host: String,
}

impl Console {
    fn open() -> Self {
        let workspace = std::env::temp_dir().join(format!(
            "traffic-console-http-{}-{}",
            std::process::id(),
            NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut child = Command::new(env!("CARGO_BIN_EXE_traffic"))
            .args(["console", "--listen", "127.0.0.1:0", "--workspace"])
            .arg(&workspace)
            .env("TRAFFIC_CONSOLE_VIEWER_TOKEN", "test-viewer")
            .env("TRAFFIC_CONSOLE_OPERATOR_TOKEN", "test-operator")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut console = Self {
            child,
            workspace,
            host: String::new(),
        };
        console.host = line
            .trim()
            .strip_prefix("http://")
            .expect("console URL")
            .trim_end_matches('/')
            .into();
        console
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(&self.host).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        headers: &str,
        body: &str,
    ) -> (u16, Value) {
        let mut stream = self.connect();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-{token}\r\n{headers}\r\n{body}", self.host).unwrap();
        let mut result = String::new();
        stream.read_to_string(&mut result).unwrap();
        let (head, body) = result.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap())
    }

    fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let body = body.to_string();
        let headers = format!(
            "Origin: http://{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            self.host,
            body.len()
        );
        self.call("POST", path, "operator", &headers, &body)
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.workspace);
    }
}

#[test]
fn authorized_start_and_control_retry() {
    let console = Console::open();
    let mut page = String::new();
    let mut stream = console.connect();
    write!(stream, "GET / HTTP/1.1\r\nHost: {}\r\n\r\n", console.host).unwrap();
    stream.read_to_string(&mut page).unwrap();
    assert!(page.contains("Content-Type: text/html"));
    assert!(page.contains("<title>Traffic Console</title>"));
    assert!(!page.contains("sessionStorage"));
    assert!(!page.contains("test-operator"));
    let origin = format!(
        "Origin: http://{}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n",
        console.host
    );
    assert_eq!(
        console
            .call("POST", "/api/previews", "viewer", &origin, "{}")
            .0,
        403
    );
    assert_eq!(
        console
            .call(
                "POST",
                "/api/previews",
                "operator",
                "Content-Length: 2\r\n",
                "{}"
            )
            .0,
        403
    );
    assert_eq!(
        console
            .call(
                "POST",
                "/api/previews",
                "operator",
                &format!("{origin}Content-Length: 2\r\n"),
                "{}"
            )
            .0,
        400
    );
    let (status, preview) = console.post(
        "/api/previews",
        json!({
            "scenario_id":"local", "environment_id":"loopback", "seed":"9007199254740993",
            "target_pps":10, "active_secs":3, "wall_secs":6, "max_attempts":50
        }),
    );
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["seed"], "9007199254740993");
    let request = json!({"request_id":"start-test","preview_id":preview["preview_id"]});
    let rival = json!({"request_id":"rival","preview_id":preview["preview_id"]});
    let ((status, run), (rival_status, rival_run)) = std::thread::scope(|scope| {
        let first = scope.spawn(|| console.post("/api/runs", request.clone()));
        let second = scope.spawn(|| console.post("/api/runs", rival.clone()));
        (first.join().unwrap(), second.join().unwrap())
    });
    let (run, request) = if status == 200 {
        assert_eq!(rival_status, 409, "{rival_run}");
        (run, request)
    } else {
        assert_eq!((status, rival_status), (409, 200));
        (rival_run, rival)
    };
    let (_, repeat) = console.post("/api/runs", request);
    assert_eq!(run["run_id"], repeat["run_id"]);
    let id = run["run_id"].as_str().unwrap();
    let path = format!("/api/runs/{id}");
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let ready = loop {
        let (_, current) = console.call("GET", &path, "viewer", "", "");
        if current["state"] == "running" {
            break current;
        }
        assert!(std::time::Instant::now() < deadline, "{current}");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        console
            .post(
                &format!("{path}/commands"),
                json!({
                    "command_id":"stale","control_revision":0,"action":{"kind":"pause"}
                })
            )
            .0,
        409
    );
    let stop = json!({
        "command_id":"stop","control_revision":ready["control_revision"],"action":{"kind":"stop"}
    });
    let (status, receipt) = console.post(&format!("{path}/commands"), stop.clone());
    assert_eq!(status, 200);
    assert_eq!(receipt["status"], "accepted");
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        let (_, current) = console.call("GET", &path, "viewer", "", "");
        if current["state"] == "stopped" {
            assert_eq!(current["final_statistics"], true);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{current}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        console.post(&format!("{path}/commands"), stop).1["status"],
        "applied"
    );
    let mut stream = console.connect();
    write!(
        stream,
        "GET /events HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-viewer\r\n\r\n",
        console.host
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line.trim() == "event: snapshot" {
            break;
        }
    }
}

#[test]
fn presets_are_persisted_and_readable_by_viewers() {
    let console = Console::open();
    let draft = json!({"scenario_id":"local","environment_id":"loopback","seed":"42","weights":{},"target_pps":20,"active_secs":2,"wall_secs":4,"max_attempts":40});
    let (status, saved) = console.post(
        "/api/presets",
        json!({"preset_id":"preset-a","name":"Preset A","draft":draft.clone()}),
    );
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["revision"], 1);
    let (status, catalog) = console.call("GET", "/api/catalog", "viewer", "", "");
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(catalog["presets"][0]["preset_id"], "preset-a");
    let (status, loaded) = console.call("GET", "/api/presets/preset-a", "viewer", "", "");
    assert_eq!(status, 200, "{loaded}");
    assert_eq!(loaded["draft"]["target_pps"], 20);
    let (status, duplicate) = console.post(
        "/api/presets",
        json!({"preset_id":"preset-a","name":"Changed","draft":draft}),
    );
    assert_eq!(status, 409, "{duplicate}");
}

fn packet_draft() -> Value {
    json!({
        "scenario_id":"local", "environment_id":"loopback", "seed":"42",
        "target_pps":4800, "active_secs":30, "wall_secs":60, "max_attempts":1000000,
        "packet_profiles":[
            {"share":60,"message":{"protocol":"dns","template":"protocol_error_response",
                "query_name":"missing.example.test","record_type":"AAAA","destination_port":15301}},
            {"share":40,"message":{"protocol":"udp","source_port":44529,
                "destination_port":15302,"payload_size":32}}
        ]
    })
}

#[test]
fn packet_profiles_forecast_and_validate_received_datagrams() {
    let console = Console::open();
    let mut draft = packet_draft();
    let (status, preview) = console.post("/api/previews", draft.clone());
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["planned"], 144_000);
    assert_eq!(preview["profiles"][0]["planned"], 86_400);
    assert_eq!(preview["profiles"][1]["planned"], 57_600);

    draft["packet_profiles"][1]["share"] = json!(39);
    assert_eq!(console.post("/api/previews", draft.clone()).0, 400);
    draft["packet_profiles"][1]["share"] = json!(40);
    draft["packet_profiles"][1]["message"]["destination_port"] = json!(65536);
    assert_eq!(console.post("/api/previews", draft).0, 400);
    let mut draft = packet_draft();
    draft["max_attempts"] = json!(10);
    let (status, preview) = console.post("/api/previews", draft);
    assert_eq!(status, 200, "{preview}");
    let (status, run) = console.post(
        "/api/runs",
        json!({
            "request_id":"packet-run", "preview_id":preview["preview_id"]
        }),
    );
    assert_eq!(status, 200, "{run}");
    let path = format!("/api/runs/{}", run["run_id"].as_str().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        let (_, current) = console.call("GET", &path, "viewer", "", "");
        if current["state"] == "completed" {
            let sample = &current["sample"];
            assert_eq!(sample["sent"], 10);
            assert_eq!(sample["received"], 10);
            assert_eq!(
                sample["profiles"][0]["validation"],
                json!({"received":6,"rejected":0})
            );
            assert_eq!(
                sample["profiles"][1]["validation"],
                json!({"received":4,"rejected":0})
            );
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{current}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn offline_rejection_is_saved_and_cannot_be_started() {
    let console = Console::open();
    let mut draft = packet_draft();
    draft["packet_profiles"][0]["message"]["template"] = json!("offline_invalid_sample");
    draft["packet_profiles"][0]["share"] = json!(0);
    draft["packet_profiles"][1]["share"] = json!(0);
    assert_eq!(console.post("/api/previews", draft.clone()).0, 400);
    let request = json!({"request_id":"offline-fixture","draft":draft});
    let (status, run) = console.post("/api/offline-validations", request.clone());
    assert_eq!(status, 200, "{run}");
    assert_eq!(run["state"], "completed");
    assert_eq!(run["sample"]["sent"], 0);
    assert_eq!(run["sample"]["received"], 0);
    assert_eq!(run["preview"]["live_eligible"], false);
    let sample = &run["offline_results"][0];
    assert_eq!(sample["received"], 1);
    assert_eq!(sample["expected"], "Rejected");
    assert_eq!(sample["actual"], sample["expected"]);
    assert_eq!(run["offline_results"][1]["actual"], "Accepted");
    assert_eq!(
        console.post("/api/offline-validations", request).1["run_id"],
        run["run_id"]
    );
    let id = run["run_id"].as_str().unwrap();
    assert_eq!(
        console
            .call("GET", &format!("/api/runs/{id}"), "viewer", "", "")
            .1,
        run
    );
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(
            console
                .workspace
                .join("runs")
                .join(id)
                .join("manifest.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["offline_results"], run["offline_results"]);
    assert!(console.call("GET", "/api/runs", "viewer", "", "").1["active_run_id"].is_null());
}
