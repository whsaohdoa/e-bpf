//! `probe-agent` as a process: the command line contract (§6 of the S-C plan)
//! and the shutdown path the binary relies on (§5 of the contract).
//!
//! The CLI half runs the real binary as a child, because what it asserts is
//! exactly the process boundary clap owns: which flags are required, which exit
//! codes a usage error produces, and whether a rejected value names the offending
//! path.  The loop half runs [`AgentLoop`] against the in-process mock with a
//! fake data plane, so it needs no privileges and no kernel.

use std::{
    process::{Command, Output},
    time::Duration,
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop},
    clock::ClockOffset,
    mock::{MockConfig, MockControl, RecordingApply, config_document, wait_for},
    pb,
    report::ReportSink,
    spool::MemorySpool,
};

/// The binary under test, built by cargo for this integration test.
const BIN: &str = env!("CARGO_BIN_EXE_probe-agent");

/// A directory that only this test uses, for PEM placeholders.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("probe-agent-cli-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create a scratch directory");
    dir
}

/// Runs the binary with `args` and returns its output.
fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn probe-agent")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn help_lists_the_contract_flags_and_exits_successfully() {
    let output = run(&["--help"]);
    assert!(
        output.status.success(),
        "--help must exit 0, got {:?}: {}",
        output.status,
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    for flag in [
        "--iface",
        "--control-endpoint",
        "--ca",
        "--cert",
        "--key",
        "--machine-id",
        "--state-dir",
        "--csv-dir",
        "--window-ms",
        "--grace-ms",
        "--flush-ms",
        "--scan-ms",
        "--report-samples",
        "--max-samples-per-window",
        "--report-max-window-bytes",
        "--spool",
        "--spool-dir",
        "--spool-max-bytes",
        "--spool-max-windows",
        "--spool-reserve-bytes",
        "--spool-overflow",
        "--spool-legacy",
    ] {
        assert!(
            stdout.contains(flag),
            "--help does not document {flag}:\n{stdout}"
        );
    }
    assert!(
        stdout.contains("https://127.0.0.1:9090"),
        "--control-endpoint's default must be visible:\n{stdout}"
    );
    assert!(
        stdout.contains("3500000"),
        "--report-max-window-bytes' default must be visible:\n{stdout}"
    );
    assert!(
        stdout.contains("268435456"),
        "--spool-max-bytes' default must be visible:\n{stdout}"
    );
    assert!(
        stdout.contains("drop-newest"),
        "--spool-overflow's default must be visible:\n{stdout}"
    );
}

#[test]
fn spool_flags_are_validated_before_any_privileged_work() {
    let dir = scratch("spool");
    let placeholders = [
        "--ca".to_owned(),
        dir.join("ca.pem").display().to_string(),
        "--cert".to_owned(),
        dir.join("cert.pem").display().to_string(),
        "--key".to_owned(),
        dir.join("key.pem").display().to_string(),
    ];
    // An impossible plan (the reserve would eat the whole budget) is rejected
    // by `validate` before any file is opened or any program is attached.
    let mut args: Vec<&str> = vec!["--iface", "lo"];
    args.extend(placeholders.iter().map(String::as_str));
    args.extend(["--spool-max-bytes", "1000", "--spool-reserve-bytes", "1000"]);
    let output = run(&args);
    assert!(!output.status.success(), "an impossible budget must fail");
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("--spool-reserve-bytes") && stderr.contains("--spool-max-bytes"),
        "the error must name both flags, got: {stderr}"
    );

    // Both overflow policies parse; a typo does not.
    for policy in ["drop-newest", "drop-oldest"] {
        let mut args: Vec<&str> = vec!["--iface", "lo"];
        args.extend(placeholders.iter().map(String::as_str));
        args.extend(["--spool-overflow", policy]);
        assert_ne!(
            run(&args).status.code(),
            Some(2),
            "--spool-overflow {policy} must be accepted by clap"
        );
    }
    let mut args: Vec<&str> = vec!["--iface", "lo"];
    args.extend(placeholders.iter().map(String::as_str));
    args.extend(["--spool-overflow", "keep-everything"]);
    let output = run(&args);
    assert_eq!(
        output.status.code(),
        Some(2),
        "an unknown overflow policy is a usage error: {}",
        stderr_of(&output)
    );
}

#[test]
fn report_samples_accepts_on_and_off_and_rejects_anything_else() {
    let dir = scratch("samples");
    let placeholders = [
        "--ca".to_owned(),
        dir.join("ca.pem").display().to_string(),
        "--cert".to_owned(),
        dir.join("cert.pem").display().to_string(),
        "--key".to_owned(),
        dir.join("key.pem").display().to_string(),
    ];
    for mode in ["on", "off"] {
        let mut args: Vec<&str> = vec!["--iface", "lo"];
        args.extend(placeholders.iter().map(String::as_str));
        args.push("--report-samples");
        args.push(mode);
        let output = run(&args);
        // clap accepted the value; the run fails later on the placeholder PEM
        // file, not with the usage error clap would produce for a bad value.
        assert_ne!(
            output.status.code(),
            Some(2),
            "--report-samples {mode} must be accepted, got: {}",
            stderr_of(&output)
        );
    }

    let mut args: Vec<&str> = vec!["--iface", "lo"];
    args.extend(placeholders.iter().map(String::as_str));
    args.extend(["--report-samples", "maybe"]);
    let output = run(&args);
    assert_eq!(
        output.status.code(),
        Some(2),
        "--report-samples maybe is a usage error (2), got: {}",
        stderr_of(&output)
    );
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("--report-samples") && stderr.contains("maybe"),
        "the message must name the flag and the value:\n{stderr}"
    );
}

#[test]
fn a_missing_required_flag_is_a_usage_error() {
    // `--ca` is required: without it clap must stop with exit code 2, before any
    // file or kernel access.
    let output = run(&[
        "--iface",
        "lo",
        "--cert",
        "/nonexistent/probe/cert.pem",
        "--key",
        "/nonexistent/probe/key.pem",
    ]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a missing required flag is a usage error (2), got {:?}: {}",
        output.status,
        stderr_of(&output)
    );
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("--ca"),
        "the message must name --ca:\n{stderr}"
    );
}

#[test]
fn a_window_below_the_contract_minimum_is_rejected() {
    // The window range is checked before the PEM files are read, so placeholder
    // paths are enough: the flag must be rejected on its own.
    let dir = scratch("window");
    let output = run(&[
        "--iface",
        "lo",
        "--ca",
        dir.join("ca.pem").to_str().expect("utf-8 path"),
        "--cert",
        dir.join("cert.pem").to_str().expect("utf-8 path"),
        "--key",
        dir.join("key.pem").to_str().expect("utf-8 path"),
        "--window-ms",
        "999",
    ]);
    assert!(!output.status.success(), "--window-ms 999 must be rejected");
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("--window-ms") && stderr.contains("999"),
        "the message must name the flag and the value:\n{stderr}"
    );
    assert!(
        stderr.contains("1000"),
        "the message must name the accepted minimum:\n{stderr}"
    );
}

#[test]
fn a_missing_certificate_names_its_path() {
    let dir = scratch("cert");
    let ca = dir.join("ca.pem");
    let key = dir.join("key.pem");
    std::fs::write(&ca, b"not really a PEM").expect("write the CA placeholder");
    std::fs::write(&key, b"not really a PEM").expect("write the key placeholder");
    let missing = dir.join("absent-cert.pem");

    let output = run(&[
        "--iface",
        "lo",
        "--ca",
        ca.to_str().expect("utf-8 path"),
        "--cert",
        missing.to_str().expect("utf-8 path"),
        "--key",
        key.to_str().expect("utf-8 path"),
    ]);
    assert!(
        !output.status.success(),
        "a missing certificate must fail, got {:?}",
        output.status
    );
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains(missing.to_str().expect("utf-8 path")),
        "the error must name the path {}, got:\n{stderr}",
        missing.display()
    );
}

/// A mock that heartbeats often enough for a test to finish in a second.
fn fast_mock() -> MockConfig {
    MockConfig {
        heartbeat_interval_ms: 40,
        idle_heartbeat_interval_ms: 40,
        ..MockConfig::default()
    }
}

#[tokio::test]
async fn the_shutdown_path_applies_the_document_and_flushes_open_windows_once() -> anyhow::Result<()>
{
    let mock = MockControl::start(fast_mock()).await?;
    mock.shared().publish(1, config_document());

    let apply = RecordingApply::new();
    let sink = ReportSink::new(ClockOffset::sample()?, 1_000_000_000, MemorySpool::shared());
    let client = agent::client::tonic::TonicClient::connect(&mock.client_config())?;
    let mut agent = AgentLoop::new(
        client,
        apply.clone(),
        AgentConfig::new("machine-1", env!("CARGO_PKG_VERSION")),
    )
    .with_spool(sink.spool());

    // The binary's SIGTERM handler resolves this future; from the loop's point of
    // view it is the same "shut down now" edge.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        agent
            .run(async move {
                let _ = rx.await;
            })
            .await
    });

    wait_for(Duration::from_secs(5), || !mock.shared().acks().is_empty()).await?;
    let ack = mock.shared().acks()[0].clone();
    assert_eq!(ack.version, 1);
    assert_eq!(ack.result, pb::AckResult::Applied as i32);

    let _ = tx.send(());
    let result = task.await?;
    assert!(
        result.is_ok(),
        "a shutdown signal is a graceful stop, got {result:?}"
    );

    assert_eq!(
        apply.applied().len(),
        1,
        "the published document is applied exactly once"
    );
    // Since E8-4 C the loop closes the data plane through `DataPlane::shutdown`
    // rather than a bare `flush_pending`; `tests/shutdown.rs` owns the assertion
    // that the window it commits at exit reaches the final report.
    assert!(
        apply.drains() > 0,
        "the loop keeps draining the ring while it waits"
    );

    Ok(())
}

#[test]
fn a_disk_spool_that_cannot_be_opened_fails_instead_of_falling_back_to_memory() {
    let dir = scratch("spool-open");
    let placeholders = [
        ("--ca", dir.join("ca.pem")),
        ("--cert", dir.join("cert.pem")),
        ("--key", dir.join("key.pem")),
    ];
    for (_, path) in &placeholders {
        std::fs::write(path, b"not a real pem, only bytes").expect("write a placeholder");
    }
    // A regular file where the spool directory should be: `DiskSpool::open`
    // cannot create it and must abort (§6.3 #8) rather than pretend to have
    // durable storage.
    let blocker = dir.join("blocked");
    std::fs::write(&blocker, b"x").expect("write the blocking file");
    // The boot epoch is resolved before the spool is opened, so persist a
    // matching `epoch.json` first: with a valid local epoch the bootstrap needs
    // no network and the very next failure is the one under test.
    let state_dir = dir.join("state");
    let boot_state = agent::epoch::EpochState::new(
        agent::epoch::EpochStateMeta {
            machine_id: "cli-test-machine",
            os_boot_id: agent::epoch::read_os_boot_id().as_deref(),
        },
        5,
    );
    agent::epoch::write_epoch_state(&state_dir, &boot_state).expect("persist the boot epoch");
    let mut args: Vec<String> = vec!["--iface".into(), "lo".into()];
    for (flag, path) in &placeholders {
        args.push((*flag).into());
        args.push(path.display().to_string());
    }
    args.push("--machine-id".into());
    args.push("cli-test-machine".into());
    args.push("--state-dir".into());
    args.push(state_dir.display().to_string());
    args.push("--spool-dir".into());
    args.push(blocker.join("spool").display().to_string());

    let output = Command::new(BIN)
        .args(&args)
        .output()
        .expect("spawn probe-agent");
    assert!(
        !output.status.success(),
        "an unopenable spool must abort the agent"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("open the window spool at"),
        "the error must name the spool directory, got: {stderr}"
    );
}
