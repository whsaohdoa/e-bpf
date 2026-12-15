//! CLI-level guard rails for `traffic watch` (E11 W6, GT-12).
//!
//! Every case here fails argument validation before binding a socket, so the
//! tests never open a real listening port. The HTTP/SSE behaviour itself is
//! covered at the interface level in `tests/web.rs`.

use std::process::{Command, Output};

const MISSING_STATE: &str = "/nonexistent-traffic-watch-state.ndjson";

fn run_watch(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_traffic"))
        .arg("watch")
        .args(args)
        .env_remove("TRAFFIC_WATCH_TOKEN")
        .env_remove("TRAFFIC_WATCH_OPERATOR_TOKEN")
        .output()
        .expect("spawn traffic watch")
}

#[test]
fn gt12_watch_rejects_non_loopback_listen_addresses() {
    for listen in [
        "0.0.0.0:0",
        "0.0.0.0:8080",
        "[::1]:0",
        "127.0.0.2:0",
        "localhost:0",
        "192.168.1.10:80",
        "127.0.0.1:not-a-port",
        "127.0.0.1",
    ] {
        let output = run_watch(&[
            "--state",
            "-",
            "--token",
            "viewer-secret-xyz",
            "--listen",
            listen,
        ]);
        assert_eq!(output.status.code(), Some(2), "{listen}: {output:?}");
        assert!(
            output.stdout.is_empty(),
            "listen {listen} must not print a URL"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("listen"), "{listen}: {stderr}");
        assert!(
            !stderr.contains("viewer-secret-xyz"),
            "token leaked on stderr: {stderr}"
        );
    }
}

#[test]
fn gt12_watch_requires_distinct_valid_tokens() {
    let cases: &[(&[&str], &str)] = &[
        (&["--state", MISSING_STATE], "token"),
        (&["--state", MISSING_STATE, "--token", ""], "empty"),
        (
            &[
                "--state",
                MISSING_STATE,
                "--token",
                "same-token",
                "--operator-token",
                "same-token",
            ],
            "must differ",
        ),
        (
            &["--state", MISSING_STATE, "--token", "has space"],
            "printable ascii",
        ),
        (
            &["--state", MISSING_STATE, "--token", "tab\there"],
            "printable ascii",
        ),
        (
            &[
                "--state",
                MISSING_STATE,
                "--token-file",
                "/nonexistent-traffic-watch-token",
            ],
            "token file",
        ),
    ];
    for (args, needle) in cases {
        let output = run_watch(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?} must not print a URL");
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }
}

#[test]
fn gt12_watch_accepts_distinct_viewer_and_operator_tokens() {
    // Both roles may be configured as long as their values differ; the missing
    // state path is reached only after token validation, and the missing state
    // is a plain I/O error (exit 1), never a hang or a URL.
    let output = run_watch(&[
        "--state",
        MISSING_STATE,
        "--listen",
        "127.0.0.1:0",
        "--token",
        "viewer-token",
        "--operator-token",
        "operator-token",
    ]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("traffic-watch-state"), "{stderr}");
    assert!(!stderr.contains("viewer-token"), "token leaked: {stderr}");
    assert!(!stderr.contains("operator-token"), "token leaked: {stderr}");
}

#[test]
fn gt12_watch_help_never_reveals_token_values() {
    let output = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .args(["watch", "--help"])
        .env("TRAFFIC_WATCH_TOKEN", "help-viewer-secret-xyz")
        .env("TRAFFIC_WATCH_OPERATOR_TOKEN", "help-operator-secret-xyz")
        .output()
        .expect("spawn traffic watch --help");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("--listen"), "{stdout}");
    assert!(stdout.contains("--state"), "{stdout}");
    for flag in [
        "--from",
        "--viewer-token-file",
        "--operator-token-file",
        "TRAFFIC_WATCH_TOKEN",
    ] {
        assert!(stdout.contains(flag), "help misses {flag}: {stdout}");
    }
    for secret in ["help-viewer-secret-xyz", "help-operator-secret-xyz"] {
        assert!(!stdout.contains(secret), "help leaked {secret}");
        assert!(!stderr.contains(secret), "help leaked {secret}");
    }
}

#[test]
fn gt12_watch_reads_role_tokens_from_files() {
    let dir = std::env::temp_dir().join(format!(
        "traffic-watch-cli-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let viewer = dir.join("viewer.token");
    let operator = dir.join("operator.token");
    std::fs::write(&viewer, "file-viewer-secret\n").expect("write viewer token");
    std::fs::write(&operator, "file-operator-secret\r\n").expect("write operator token");
    let output = run_watch(&[
        "--from",
        MISSING_STATE,
        "--viewer-token-file",
        viewer.to_str().expect("viewer path"),
        "--operator-token-file",
        operator.to_str().expect("operator path"),
    ]);
    // Tokens parsed and accepted, then the missing state fails as plain I/O.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("traffic-watch-state"), "{stderr}");
    assert!(!stderr.contains("file-viewer-secret"), "{stderr}");
    assert!(!stderr.contains("file-operator-secret"), "{stderr}");
    // The same value in both role files is rejected before any file is opened.
    let output = run_watch(&[
        "--state",
        MISSING_STATE,
        "--token-file",
        viewer.to_str().expect("viewer path"),
        "--operator-token-file",
        viewer.to_str().expect("viewer path"),
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("must differ"), "{stderr}");
    assert!(!stderr.contains("file-viewer-secret"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gt12_watch_reads_one_token_from_stdin() {
    use std::{io::Write as _, process::Stdio};
    // State from stdin and a token from stdin are mutually exclusive: reject
    // before reading so neither pipe can block the other.
    let output = run_watch(&["--state", "-", "--token-file", "-"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("stdin"), "{stderr}");

    let mut child = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .arg("watch")
        .args(["--state", MISSING_STATE, "--token-file", "-"])
        .env_remove("TRAFFIC_WATCH_TOKEN")
        .env_remove("TRAFFIC_WATCH_OPERATOR_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn traffic watch");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(b"stdin-viewer-secret\n")
        .expect("write token line");
    let output = child.wait_with_output().expect("wait traffic watch");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("traffic-watch-state"), "{stderr}");
    assert!(!stderr.contains("stdin-viewer-secret"), "{stderr}");
}
