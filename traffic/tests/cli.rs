use std::{fs, path::PathBuf, process::Command};

use traffic::observed::HEADER;

#[test]
fn gt09_cli_exit_codes() {
    let path = std::env::temp_dir().join(format!("traffic-{}-cli.csv", std::process::id()));
    let check = |code: i32, args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_traffic"))
            .args([
                "verify",
                "--scenario",
                "examples/local.toml",
                "--window-ms",
                "1000",
                "--csv",
            ])
            .arg(&path)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(code), "{result:?}");
        result.stdout
    };
    assert!(!path.exists());
    check(1, &[]);
    for text in [
        "".to_string(),
        format!("{HEADER}\n1,2"),
        format!("{HEADER}\n{HEADER}"),
    ] {
        fs::write(&path, text).unwrap();
        check(1, &[]);
    }
    let row = "1000,2000,lo,ingress,127.0.0.0/24,127.0.0.2,5300,17,pass,0,1000,1000,1999,0,0,1";
    fs::write(&path, format!("{HEADER}\n{row}\n")).unwrap();
    check(0, &["--strict", "--assert-action", "pass:0"]);
    check(2, &["--from-ms", "2000", "--to-ms", "1000"]);
    check(3, &["--iface", "other"]);
    check(3, &["--from-ms", "2000"]);
    let json: serde_json::Value =
        serde_json::from_slice(&check(3, &["--count", "999", "--json"])).unwrap();
    assert_eq!(json["differences"][0]["delta"], 1);
    fs::remove_file(path).unwrap();
}

#[test]
fn w4_cli_threads_and_raw_errors() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_traffic"))
            .args(["send", "--scenario", "examples/local.toml"])
            .args(args)
            .output()
            .unwrap()
    };
    let out = run(&["--dry-run", "--threads", "2"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("threads=2"), "{stdout}");
    assert!(stdout.contains("thread=0 target_pps="), "{stdout}");
    assert!(stdout.contains("thread=1 target_pps="), "{stdout}");
    assert!(stdout.contains("profile=dns"), "{stdout}");

    // Multi-threaded UDP is rejected before any socket is opened.
    let out = run(&["--threads", "2"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("--threads > 1 requires --raw"), "{stderr}");

    // --raw and --iface require each other.
    let out = run(&["--raw"]);
    let code = out.status.code();
    assert_eq!(code, Some(2), "{out:?}");
    let out = run(&["--iface", "lo"]);
    let code = out.status.code();
    assert_eq!(code, Some(2), "{out:?}");
    let out = run(&["--raw", "--dry-run", "--iface", "lo"]);
    let code = out.status.code();
    assert_eq!(code, Some(2), "{out:?}");

    // Missing interfaces fail with a diagnostic naming the interface.
    let out = run(&[
        "--raw",
        "--iface",
        "e11-no-such-iface0",
        "--count",
        "1",
        "--rate",
        "1000",
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("e11-no-such-iface0"), "{stderr}");
    assert!(stderr.contains("not found"), "{stderr}");
}

#[test]
fn gt03_cli_location() {
    let input = PathBuf::from("examples/invalid.toml");
    let output = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .args(["send", "--dry-run", "--scenario"])
        .arg(input)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("invalid.toml:6:")
    );
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}

fn pcap_global(out: &mut Vec<u8>, magic: u32, linktype: u32) {
    push_u32(out, magic);
    out.extend(2u16.to_le_bytes());
    out.extend(4u16.to_le_bytes());
    push_u32(out, 0);
    push_u32(out, 0);
    push_u32(out, 65_535);
    push_u32(out, linktype);
}

fn pcap_record(out: &mut Vec<u8>, sec: u32, usec: u32, orig: u32, data: &[u8]) {
    push_u32(out, sec);
    push_u32(out, usec);
    push_u32(out, data.len() as u32);
    push_u32(out, orig);
    out.extend_from_slice(data);
}

fn ipv4_frame() -> Vec<u8> {
    let mut frame = vec![0u8; 14 + 20 + 8];
    frame[12] = 0x08;
    frame[13] = 0x00;
    frame[14] = 0x45;
    frame[17] = 28;
    frame[22] = 64;
    frame[23] = 17;
    frame[26..30].copy_from_slice(&[10, 0, 0, 1]);
    frame[30..34].copy_from_slice(&[10, 0, 0, 2]);
    frame[34] = 0x04;
    frame[35] = 0xd2;
    frame[36] = 0x00;
    frame[37] = 0x50;
    frame
}

fn non_ip_frame() -> Vec<u8> {
    let mut frame = vec![0u8; 30];
    frame[12] = 0x08;
    frame[13] = 0x06;
    frame
}

#[test]
fn w5_cli_replay_dry_run_and_errors() {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let pcap_path = dir.join(format!("traffic-{pid}-replay.pcap"));
    let bad_path = dir.join(format!("traffic-{pid}-bad.pcap"));
    let magic_path = dir.join(format!("traffic-{pid}-magic.pcap"));
    let link_path = dir.join(format!("traffic-{pid}-link.pcap"));
    let missing_path = dir.join(format!("traffic-{pid}-missing.pcap"));
    let ip = ipv4_frame();
    let mut bytes = Vec::new();
    pcap_global(&mut bytes, 0xa1b2_c3d4, 1);
    pcap_record(&mut bytes, 1, 0, 42, &ip);
    pcap_record(&mut bytes, 1, 10_000, 30, &non_ip_frame());
    // Truncated capture: orig_len 62, only 42 bytes stored.
    pcap_record(&mut bytes, 1, 20_000, 62, &ip);
    pcap_record(&mut bytes, 1, 30_000, 42, &ip);
    fs::write(&pcap_path, &bytes).unwrap();
    let replay = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_traffic"))
            .args(["replay"])
            .arg(&pcap_path)
            .args(args)
            .output()
            .unwrap()
    };
    let parse_rows = |stdout: Vec<u8>| -> Vec<serde_json::Value> {
        String::from_utf8(stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };

    // Dry run: NDJSON stats on stdout, a human summary on stderr.
    let out = replay(&["--dry-run", "--speed", "2"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let rows = parse_rows(out.stdout);
    let last = rows.last().unwrap();
    assert_eq!(last["run"]["mode"], "replay");
    assert_eq!(last["run"]["pcap"], pcap_path.to_string_lossy().as_ref());
    assert_eq!(last["run"]["speed"], 2.0);
    assert_eq!(last["run"]["target_pps"], serde_json::Value::Null);
    assert_eq!(last["planned"], 4);
    assert_eq!(last["sent"], 3);
    assert_eq!(last["replay"]["skipped"], 1);
    assert_eq!(last["replay"]["truncated"], 1);
    assert_eq!(last["replay"]["loops"], 0);
    assert_eq!(last["replay"]["eof"], true);
    assert_eq!(last["final"], true);
    assert_eq!(last["runtime_error"], serde_json::Value::Null);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("planned=4"), "{stderr}");
    assert!(stderr.contains("sent=3"), "{stderr}");
    assert!(stderr.contains("skipped=1"), "{stderr}");

    // Rate mode with loop, count and forced non-IP sends; preload path.
    let out = replay(&[
        "--dry-run",
        "--rate",
        "1000",
        "--loop",
        "--count",
        "3",
        "--send-non-ip",
        "--preload",
    ]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let rows = parse_rows(out.stdout);
    let last = rows.last().unwrap();
    assert_eq!(last["run"]["target_pps"], 1000);
    assert_eq!(last["run"]["speed"], serde_json::Value::Null);
    assert_eq!(last["sent"], 3);
    assert_eq!(last["replay"]["skipped"], 0);
    assert_eq!(last["replay"]["count_hit"], true);
    assert_eq!(last["replay"]["eof"], false);

    // --loop must be bounded.
    let out = replay(&["--dry-run", "--loop"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("--loop requires --secs or --count")
    );
    // --speed and --rate are mutually exclusive; a bad speed is an arg error.
    let out = replay(&["--dry-run", "--speed", "2", "--rate", "1000"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let out = replay(&["--dry-run", "--speed", "0"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    // The real path requires an interface before any pcap is parsed.
    let out = replay(&[]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("requires --iface")
    );

    // Bad magic and unsupported linktype are rejected with exit 2.
    let mut magic = Vec::new();
    pcap_global(&mut magic, 0xdead_beef, 1);
    fs::write(&magic_path, &magic).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .args(["replay"])
        .arg(&magic_path)
        .args(["--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("bad magic"), "{stderr}");
    let mut link = Vec::new();
    pcap_global(&mut link, 0xa1b2_c3d4, 101);
    fs::write(&link_path, &link).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .args(["replay"])
        .arg(&link_path)
        .args(["--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("unsupported pcap linktype 101"), "{stderr}");

    // A truncated record reports its record number and byte offset.
    let mut bad = Vec::new();
    pcap_global(&mut bad, 0xa1b2_c3d4, 1);
    pcap_record(&mut bad, 1, 0, 42, &ip);
    bad.extend_from_slice(&[0u8; 8]);
    fs::write(&bad_path, &bad).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .args(["replay"])
        .arg(&bad_path)
        .args(["--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("record 2"), "{stderr}");
    assert!(stderr.contains("offset 82"), "{stderr}");

    // Missing file is an I/O error (exit 1), not malformed input.
    let out = Command::new(env!("CARGO_BIN_EXE_traffic"))
        .args(["replay"])
        .arg(&missing_path)
        .args(["--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("missing.pcap"), "{stderr}");

    // Preload refuses a file larger than the configured cap.
    let out = replay(&["--dry-run", "--preload", "--preload-max-bytes", "10"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("preload memory cap exceeded"), "{stderr}");

    for path in [&pcap_path, &bad_path, &magic_path, &link_path] {
        let _ = fs::remove_file(path);
    }
}
