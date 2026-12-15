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
