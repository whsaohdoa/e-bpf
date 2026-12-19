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
    assert!(page.contains("实验控制台"));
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
