//! Privileged end-to-end cases E-01..E-12 (TEST-PLAN §5.4).
//!
//! These cases need root, an XDP-capable kernel and the ability to create veth
//! pairs, so they are `#[ignore]`d: a plain `cargo test` never picks them up and
//! the unprivileged L0–L2 gates stay unchanged.  Run them with
//!
//! ```text
//! cargo xtask e2e              # all twelve cases, two build passes, -j 4
//! cargo xtask e2e --case e03   # one case
//! ```
//!
//! Every assertion is an event: a case waits for a log line, a CSV row or a
//! kernel counter and fails on timeout, so there is no fixed sleep anywhere and
//! `-j 4` is safe — each case owns its veth pair and its own artifact directory.

mod e2e_flow;
mod e2e_fragment;
mod e2e_support;

use std::{collections::BTreeSet, fs, io, net::UdpSocket, path::Path};

use e2e_support::{
    Env, STEP_TIMEOUT, count_for, log_text, total_count, wait_aggs, wait_aggs_pumping, wait_for,
    wait_samples, wait_window_start,
};
use probe::{
    driver::{Probe, ProbeOptions, wall_clock},
    sink::{NullSampleSink, SampleSink, SinkKind},
};
use probe_common::{
    ACTION_BLOCK, ACTION_PASS, CONFIG_VERSION, ProbeConfig, RuleEntry, STATS_CONFIG_MISSING,
    STATS_FRAG_FIRST,
};
use probe_testkit::{frames::FrameSpec, net};

/// Aggregation window used by the cases that compare CSV rows: short enough to
/// close quickly, long enough that a burst cannot straddle it by accident.
const WINDOW_MS: u64 = 200;

/// Length of an Ethernet header: `AF_PACKET`/`SOCK_RAW` rejects anything shorter
/// (`sendto` returns `EINVAL`), so runt frames cannot be injected at all.
const ETH_HEADER_LEN: usize = 14;

/// One millisecond in nanoseconds, for the `--window-ms` → `window_ns` values the
/// `CONFIG` map stores.
const NANOS_PER_MS: u64 = 1_000_000;

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e01_attach_lifecycle() {
    let env = Env::new("e01");
    let iface = env.pair.probe_iface().to_owned();

    // Nothing is attached before the probe starts, so "attached afterwards" is
    // really the probe's doing.
    assert_eq!(
        net::xdp_prog_id(&iface).unwrap(),
        None,
        "{iface} already carries an XDP program before the probe starts"
    );
    // `run_cnt` only moves while the kernel maintains program statistics.
    net::enable_bpf_stats().unwrap();

    let probe = env
        .probe()
        .window_ms(WINDOW_MS)
        .grace_ms(WINDOW_MS)
        .scan_ms(50)
        .spawn()
        .unwrap();
    probe.wait_attached(STEP_TIMEOUT).unwrap();

    let id = net::xdp_prog_id(&iface)
        .unwrap()
        .unwrap_or_else(|| panic!("bpftool net shows no XDP program on {iface} after attach"));
    // A program that has never run may not report `run_cnt` at all (bpftool omits
    // a zero counter), so an absent counter before the burst means "zero", not
    // "unsupported".
    let before = net::prog_run_cnt(id).unwrap().unwrap_or(0);

    let sent = env
        .sender()
        .send_repeat(&env.frame("ipv4_udp.bin"), 10)
        .unwrap();
    assert_eq!(sent, 10);

    // The kernel's own invocation counter: it proves the program *runs* on
    // ingress, not merely that it is attached.
    wait_for("run_cnt to grow by 10", || {
        let now = net::prog_run_cnt(id).unwrap();
        now.filter(|&count| count >= before + 10)
    });

    let outcome = probe.finish(STEP_TIMEOUT).unwrap();
    assert!(
        outcome.status.success(),
        "probe exited with {}:\n{}",
        outcome.status,
        log_text(&outcome.logs)
    );
    assert_eq!(
        outcome.stats.get("packets_total"),
        10,
        "{}",
        log_text(&outcome.logs)
    );
    // Exit detaches: the interface keeps existing, without the program.
    assert_eq!(
        net::xdp_prog_id(&iface).unwrap(),
        None,
        "probe left an XDP program attached to {iface}"
    );
    net::ip(&["link", "show", &iface]).expect("the interface must survive the probe");
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e02_one_hundred_frames_one_window() {
    let env = Env::new("e02");
    let probe = env
        .probe()
        .window_ms(WINDOW_MS)
        .grace_ms(WINDOW_MS)
        .scan_ms(50)
        .spawn()
        .unwrap();
    probe.wait_attached(STEP_TIMEOUT).unwrap();

    let sender = env.sender();
    // A hundred frames take about a millisecond, so starting just after a window
    // boundary puts the whole burst in one kernel window instead of racing it.
    wait_window_start(WINDOW_MS * NANOS_PER_MS);
    assert_eq!(
        sender.send_repeat(&env.frame("ipv4_udp.bin"), 100).unwrap(),
        100
    );

    let rows = wait_aggs(&env.aggregates_csv(), |rows| total_count(rows) >= 100);
    assert_eq!(rows.len(), 1, "expected one window, got {rows:#?}");
    let row = &rows[0];
    assert_eq!(row.count, 100);
    assert!(row.window_complete, "{row:#?}");
    assert_eq!(row.iface.as_str(), env.pair.probe_iface());
    assert_eq!(row.direction, "ingress");
    assert_eq!(row.action, "pass");
    assert_eq!(row.src_prefix, "10.0.0.0/24");
    assert_eq!(row.dst_addr, "10.0.0.2");
    assert_eq!(row.dst_port, 53);
    assert_eq!(row.protocol, 17);

    let outcome = probe.finish(STEP_TIMEOUT).unwrap();
    assert!(
        outcome.status.success(),
        "probe exited with {}:\n{}",
        outcome.status,
        log_text(&outcome.logs)
    );
    let stats = &outcome.stats;
    assert_eq!(stats.get("packets_total"), 100);
    assert_eq!(stats.get("agg_records"), 1);
    assert_eq!(stats.get("events_received"), 1);
    assert_eq!(stats.get("sample_rows"), 1);
    assert_eq!(stats.get("malformed"), 0);
    assert_eq!(stats.get("late_dropped"), 0);
    assert_eq!(stats.get("agg_overflow"), 0);
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e03_full_frame_matrix() {
    let env = Env::new("e03");
    let probe = env
        .probe()
        .window_ms(WINDOW_MS)
        .grace_ms(WINDOW_MS)
        .scan_ms(50)
        .spawn()
        .unwrap();
    probe.wait_attached(STEP_TIMEOUT).unwrap();

    let accepted = env.table.accepted().count();
    let rejected = env.table.rejected().count();
    // `sendto` on `AF_PACKET`/`SOCK_RAW` refuses frames shorter than an Ethernet
    // header, so `truncated_eth.bin` can never reach XDP: that parse path is
    // covered by the L0 parser tests, and here the sender must report it instead
    // of injecting a zero-padded frame with a different meaning.
    let (runt, injectable): (Vec<&FrameSpec>, Vec<&FrameSpec>) = env
        .table
        .specs
        .iter()
        .partition(|spec| spec.bytes.len() < ETH_HEADER_LEN);
    let sender = env.sender();
    for spec in &runt {
        let err = sender
            .send(&spec.bytes)
            .expect_err("the kernel must refuse a runt frame");
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "{}: {err}",
            spec.file
        );
    }
    assert_eq!(
        runt.len() + injectable.len(),
        accepted + rejected,
        "index.tsv holds {accepted} accepted and {rejected} rejected frames"
    );

    let frames: Vec<Vec<u8>> = injectable.iter().map(|spec| spec.bytes.clone()).collect();
    assert_eq!(sender.send_cycle(&frames, 1).unwrap(), frames.len());
    let rows = wait_aggs(&env.aggregates_csv(), |rows| {
        total_count(rows) >= accepted as u64
    });

    // The rejected frames must not create a key at all: the aggregate file holds
    // exactly the accepted fixtures, one row each.
    let mut expected: Vec<(String, u16, u8)> = env
        .table
        .accepted()
        .map(|spec| {
            (
                spec.dst.clone().unwrap_or_default(),
                spec.dport,
                spec.protocol,
            )
        })
        .collect();
    let mut actual: Vec<(String, u16, u8)> = rows
        .iter()
        .map(|row| (row.dst_addr.clone(), row.dst_port, row.protocol))
        .collect();
    expected.sort();
    actual.sort();
    assert_eq!(actual, expected, "aggregate keys differ from index.tsv");
    assert!(
        rows.iter().all(|row| row.count == 1),
        "every fixture is sent exactly once: {rows:#?}"
    );

    let samples = wait_samples(&env.samples_csv(), |rows| rows.len() >= accepted);
    let mut expected_samples: Vec<(String, String, u16, u16, u8)> = env
        .table
        .accepted()
        .map(|spec| {
            (
                spec.src.clone().unwrap_or_default(),
                spec.dst.clone().unwrap_or_default(),
                spec.sport,
                spec.dport,
                spec.protocol,
            )
        })
        .collect();
    let mut actual_samples: Vec<(String, String, u16, u16, u8)> = samples
        .iter()
        .map(|row| {
            (
                row.src_ip.clone(),
                row.dst_ip.clone(),
                row.src_port,
                row.dst_port,
                row.protocol,
            )
        })
        .collect();
    expected_samples.sort();
    actual_samples.sort();
    assert_eq!(
        actual_samples, expected_samples,
        "sample rows differ from index.tsv"
    );

    let program = net::xdp_prog_id(env.pair.probe_iface()).unwrap().unwrap();
    let maps = net::prog_map_ids(program).unwrap();
    assert_eq!(
        net::stat_counter(maps["STATS"], STATS_FRAG_FIRST).unwrap(),
        1,
        "only the IPv4 first-fragment fixture counts"
    );

    let outcome = probe.finish(STEP_TIMEOUT).unwrap();
    assert!(
        outcome.status.success(),
        "probe exited with {}:\n{}",
        outcome.status,
        log_text(&outcome.logs)
    );
    let stats = &outcome.stats;
    // `packets_total` counts packets the *kernel* parser accepted, so the seven
    // rejected fixtures never reach it; their absence shows up in the CSV key set
    // compared above, not in a counter.
    assert_eq!(stats.get("packets_total"), accepted as u64);
    assert_eq!(stats.get("agg_records"), accepted as u64);
    assert_eq!(stats.get("sample_rows"), accepted as u64);
    assert_eq!(stats.get("events_received"), accepted as u64);
    assert_eq!(stats.get("malformed"), 0);
    assert_eq!(stats.get("agg_overflow"), 0);
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e04_sigterm_flushes_partial_window() {
    let env = Env::new("e04");
    // A one-hour window cannot close while the case runs (the monotonic clock is
    // far below an hour in any test environment), so the row written on exit must
    // be the partial flush of a window that is still open.
    let probe = env
        .probe()
        .window_ms(3_600_000)
        .grace_ms(2_000)
        .scan_ms(50)
        .spawn()
        .unwrap();
    probe.wait_attached(STEP_TIMEOUT).unwrap();

    assert_eq!(
        env.sender()
            .send_repeat(&env.frame("ipv4_udp.bin"), 5)
            .unwrap(),
        5
    );
    // `sendto` returns after the peer's XDP ran (veth queues into the local
    // backlog and `local_bh_enable` drains it), so the kernel counters are final
    // when the signal is sent: no sleep needed here.
    let outcome = probe.finish(STEP_TIMEOUT).unwrap();
    assert!(
        outcome.status.success(),
        "probe exited with {}:\n{}",
        outcome.status,
        log_text(&outcome.logs)
    );
    let stats = &outcome.stats;
    assert_eq!(stats.get("packets_total"), 5);
    assert_eq!(stats.get("agg_records"), 1);
    assert_eq!(stats.get("sample_rows"), 1);
    assert_eq!(stats.get("late_dropped"), 0);

    let rows = env.aggs();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].count, 5);
    assert!(
        !rows[0].window_complete,
        "SIGTERM must report the window as incomplete: {:#?}",
        rows[0]
    );
    assert_eq!(
        rows[0].window_end_ms - rows[0].window_start_ms,
        3_600_000,
        "the row must describe the configured one-hour window"
    );
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e05_unusable_config_falls_back() {
    let env = Env::new("e05");
    let probe = env
        .probe()
        .window_ms(WINDOW_MS)
        .grace_ms(WINDOW_MS)
        .scan_ms(50)
        .spawn()
        .unwrap();
    probe.wait_attached(STEP_TIMEOUT).unwrap();
    // Every case creates the same map names, so the maps are resolved through
    // this probe's program id instead of by name: with `-j` a by-name lookup can
    // hit a concurrent case's maps.
    let prog = net::xdp_prog_id(env.pair.probe_iface())
        .unwrap()
        .expect("the case probe must be attached");
    let maps = net::prog_map_ids(prog).unwrap();
    let config_map = *maps.get("CONFIG").expect("probe loads CONFIG");
    let stats_map = *maps.get("STATS").expect("probe loads STATS");

    // A loaded `Array` map has no deletable element (`map delete` is only for
    // hash-like maps) and the probe never pins its maps, so the reachable failure
    // is an *unusable* `CONFIG`: the version no longer matches `CONFIG_VERSION`,
    // which is the same fallback the data path takes for a missing map.
    // Layout (probe-common/src/lib.rs, `ProbeConfig`): version u32 @0,
    // config_generation u32 @4, window_ns u64 @8, grace_ns u64 @16, ipv4 u8 @24,
    // ipv6 u8 @25, action @26, frag_policy @27, frag_ttl_ms @28.
    let window_ns = WINDOW_MS * NANOS_PER_MS;
    let mut config = Vec::with_capacity(32);
    config.extend_from_slice(&0u32.to_le_bytes()); // version 0 != CONFIG_VERSION
    config.extend_from_slice(&0u32.to_le_bytes()); // config_generation 0: no rules
    config.extend_from_slice(&window_ns.to_le_bytes());
    config.extend_from_slice(&window_ns.to_le_bytes()); // grace_ns
    config.extend_from_slice(&[24, 64, 0]); // prefix lengths, default action pass
    config.extend_from_slice(&[1, 1, 0, 0, 0]); // Invalid version must ignore these.
    assert_eq!(config.len(), 32);
    net::update_config(config_map, &config).unwrap();

    assert_eq!(
        env.sender()
            .send_repeat(&env.frame("ipv4_udp.bin"), 10)
            .unwrap(),
        10
    );

    // `CONFIG_MISSING` is a kernel `STATS` counter and deliberately absent from
    // the exit-only `stats:` line, so read the map while still attached.
    let missing = wait_for("STATS[CONFIG_MISSING] to count the frames", || {
        let seen = net::stat_counter(stats_map, STATS_CONFIG_MISSING).unwrap_or(0);
        (seen >= 10).then_some(seen)
    });

    let outcome = probe.finish(STEP_TIMEOUT).unwrap();
    assert!(
        outcome.status.success(),
        "probe exited with {}:\n{}",
        outcome.status,
        log_text(&outcome.logs)
    );
    assert_eq!(outcome.stats.get("packets_total"), 10);
    assert!(
        missing >= 10,
        "every frame must count as CONFIG_MISSING, saw {missing}"
    );
    // The fallback is transparent: the packets still aggregate normally.
    // Design §9 also fixes the verdict: an unusable `CONFIG` keeps the data path
    // on `XDP_PASS`, so every row is a `pass` row of the default action and no
    // rule id is ever attributed.
    let rows = env.aggs();
    assert_eq!(total_count(&rows), 10);
    assert!(
        rows.iter()
            .all(|row| row.action == "pass" && row.rule_id == 0),
        "an unusable CONFIG must fall back to XDP_PASS: {rows:#?}"
    );
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e06_small_map_overflows_without_losing_packets() {
    let env = Env::new("e06");
    // Small-map build (`--features small-maps`): `AGG` holds 1024 keys per CPU, so
    // 1100 distinct keys cannot fit.  Pin the sending thread so every insert lands
    // in one per-CPU map instead of spreading over the 20 CPUs of the dev host.
    let cpu = net::pin_current_cpu().expect("pin the sending thread");
    let probe = env
        .probe()
        .window_ms(3_600_000)
        .grace_ms(2_000)
        .scan_ms(50)
        .spawn()
        .unwrap();
    probe.wait_attached(STEP_TIMEOUT).unwrap();

    let base = env.frame("ipv4_udp.bin");
    let frames: Vec<Vec<u8>> = (1..=1100u16)
        .map(|port| with_udp_dst_port(&base, port))
        .collect();
    assert_eq!(env.sender().send_cycle(&frames, 1).unwrap(), 1100);

    let outcome = probe.finish(STEP_TIMEOUT).unwrap();
    assert!(
        outcome.status.success(),
        "probe exited with {}:\n{}",
        outcome.status,
        log_text(&outcome.logs)
    );
    let stats = &outcome.stats;
    let rows = env.aggs();
    let stored = total_count(&rows);
    let overflow = stats.get("agg_overflow");

    assert_eq!(stats.get("packets_total"), 1100);
    assert!(
        overflow > 0,
        "1100 keys must overflow a 1024-entry per-CPU map (cpu {cpu}, stored {stored})"
    );
    // Conservation, not a particular split: a packet is either aggregated once or
    // counted as overflow, never lost and never counted twice.
    assert_eq!(
        stored + overflow,
        1100,
        "stored {stored} + overflow {overflow} must equal the 1100 sent frames"
    );
    assert_eq!(rows.len() as u64, stored, "one row per stored key");
    assert!(
        rows.iter().all(|row| row.count == 1),
        "each destination port is sent exactly once"
    );
    assert!(
        stored <= 1024,
        "the small map holds at most 1024 keys, got {stored}"
    );
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e07_two_probes_share_one_csv() {
    let env = Env::new("e07");
    let left = env.pair.probe_iface().to_owned();
    let right = env.pair.sender_iface().to_owned();
    let samples = env.dir.join("samples.csv");
    let aggregates = env.dir.join("aggregates.csv");

    // Both probes append to the same two files.  The sink takes an exclusive
    // `flock` around the "is the file still empty" check, so exactly one header is
    // written no matter how the two starts interleave.
    let on_left = env
        .probe_at(&left, &samples, &aggregates)
        .window_ms(WINDOW_MS)
        .grace_ms(WINDOW_MS)
        .scan_ms(50)
        .append(true)
        .spawn()
        .unwrap();
    on_left.wait_attached(STEP_TIMEOUT).unwrap();
    let on_right = env
        .probe_at(&right, &samples, &aggregates)
        .window_ms(WINDOW_MS)
        .grace_ms(WINDOW_MS)
        .scan_ms(50)
        .append(true)
        .spawn()
        .unwrap();
    on_right.wait_attached(STEP_TIMEOUT).unwrap();

    let frame = env.frame("ipv4_udp.bin");
    // Frames sent from one end arrive on the other end's ingress only, so each
    // probe sees its own traffic.
    assert_eq!(env.sender_on(&right).send_repeat(&frame, 3).unwrap(), 3);
    assert_eq!(env.sender_on(&left).send_repeat(&frame, 4).unwrap(), 4);

    let rows = wait_aggs(&aggregates, |rows| total_count(rows) >= 7);
    assert_eq!(rows.len(), 2, "one row per interface: {rows:#?}");
    assert_eq!(count_for(&rows, &left), 3);
    assert_eq!(count_for(&rows, &right), 4);

    let sample_rows = wait_samples(&samples, |rows| rows.len() >= 2);
    let ifaces: BTreeSet<&str> = sample_rows.iter().map(|row| row.iface.as_str()).collect();
    assert_eq!(
        ifaces,
        BTreeSet::from([left.as_str(), right.as_str()]),
        "both interfaces must contribute a sample row"
    );

    let left_outcome = on_left.finish(STEP_TIMEOUT).unwrap();
    let right_outcome = on_right.finish(STEP_TIMEOUT).unwrap();
    assert!(
        left_outcome.status.success(),
        "probe on {left} exited with {}:\n{}",
        left_outcome.status,
        log_text(&left_outcome.logs)
    );
    assert!(
        right_outcome.status.success(),
        "probe on {right} exited with {}:\n{}",
        right_outcome.status,
        log_text(&right_outcome.logs)
    );
    assert_eq!(left_outcome.stats.get("packets_total"), 3);
    assert_eq!(right_outcome.stats.get("packets_total"), 4);

    // No interleaved corruption: one header per file, every row at full width.
    assert_csv_shape(&samples, 7);
    assert_csv_shape(&aggregates, 16);
}

/// E-08: one blocked rule, driven from inside the test process.
///
/// Unlike E-01..E-07 this case never spawns `probe`: the CLI deliberately does
/// not expose rules (design §6), so a rule can only be published through
/// [`probe::driver::Probe::apply_config`].  The test therefore owns the probe,
/// drives the pipeline's `tick` itself and keeps a real receiver on the probe
/// side, which turns "the rule blocked the flow" into an observable fact
/// instead of a CSV claim.
#[test]
#[ignore = "privileged: run with `cargo xtask e2e`"]
fn case_e08_rule_block() {
    let env = Env::new("e08");
    let iface = env.pair.probe_iface().to_owned();
    let window_ns = WINDOW_MS * NANOS_PER_MS;

    // The fixtures are addressed to 10.0.0.2, so the probe side must own that
    // address before a *passed* frame can reach a receiver socket.  Without it
    // the stack would discard every frame after XDP and "the receiver saw
    // nothing" would no longer be evidence that the rule blocked anything.
    net::ip(&["addr", "add", "10.0.0.2/24", "dev", &iface]).unwrap();

    // Receivers on the probe side: 8080 is the flow the rule blocks, 53 is the
    // control flow it must leave alone (the port the fixture already carries).
    let blocked_rx = UdpSocket::bind(("0.0.0.0", BLOCKED_PORT)).unwrap();
    let pass_rx = UdpSocket::bind(("0.0.0.0", PASS_PORT)).unwrap();
    blocked_rx.set_nonblocking(true).unwrap();
    pass_rx.set_nonblocking(true).unwrap();

    // `Probe::attach` wants a tokio runtime for the optional aya-log pump; the
    // test has no event loop of its own, so it enters a current-thread runtime
    // for that context and drives `tick` by hand.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("e08: build tokio runtime");
    let _guard = runtime.enter();

    let mut probe = attach_csv_probe(&env, window_ns);

    // Publish generation 1: block every frame whose UDP destination port is 8080.
    let rule = RuleEntry {
        rule_index: 1,
        priority: 1,
        dst_port_count: 1,
        dst_ports: [BLOCKED_PORT.to_be(), 0, 0, 0, 0, 0, 0, 0],
        action: ACTION_BLOCK,
        ..RuleEntry::default()
    };
    let readback = probe
        .apply_config(probe_config(1, window_ns), std::slice::from_ref(&rule))
        .unwrap_or_else(|err| panic!("e08: apply_config: {err:#}"));
    assert_eq!(
        readback.config_generation, 1,
        "the kernel must publish generation 1"
    );
    assert_eq!(readback.window_ns, window_ns);
    assert_eq!(probe.config().config_generation, 1);

    let sender = env.sender();
    // The fixtures carry an all-zero IPv4 header checksum: the XDP data path
    // never looks at it, but the kernel's IPv4 receive path rejects such a
    // header (`InCsumErrors`) before it can reach a socket.  E-08 is the one case
    // that hands frames to the real stack, so it repairs the header first.
    let pass_frame = with_valid_ipv4_checksum(&addressed_to_probe(&env.frame("ipv4_udp.bin")));
    let blocked_frame = with_valid_ipv4_checksum(&addressed_to_probe(&with_udp_dst_port(
        &env.frame("ipv4_udp.bin"),
        BLOCKED_PORT,
    )));

    // Control burst first: an unmatched frame must still be delivered, which is
    // what makes the blocked burst's zero the rule's doing and not the
    // receiver's or the fixture's.
    assert_eq!(sender.send_repeat(&pass_frame, BURST).unwrap(), BURST);
    let mut delivered = 0usize;
    let delivered = wait_for("the control burst on the probe-side receiver", || {
        delivered += drain_udp(&pass_rx);
        (delivered >= BURST).then_some(delivered)
    });
    assert_eq!(delivered, BURST, "the control burst must be delivered once");

    assert_eq!(sender.send_repeat(&blocked_frame, BURST).unwrap(), BURST);
    // `packets_total` counts every parsed packet, dropped ones included
    // (design §5.3), so it proves the data path ran the rule on the whole burst.
    let parsed = wait_for("the kernel to parse the blocked burst", || {
        let counters = probe.kernel_counters();
        (counters.packets_total >= (BURST * 2) as u64).then_some(counters.packets_total)
    });
    assert_eq!(parsed, (BURST * 2) as u64);
    assert_eq!(
        probe.kernel_counters().config_missing,
        0,
        "a valid generation 1 CONFIG must never count as missing"
    );

    // Drive the pipeline until both windows are closed and on disk.
    let rows = wait_aggs_pumping(
        &env.aggregates_csv(),
        || {
            probe
                .tick(net::monotonic_ns())
                .unwrap_or_else(|err| panic!("e08: tick: {err:#}"));
        },
        |rows| total_count(rows) >= (BURST * 2) as u64,
    );

    // The receiver side: the blocked flow produced no packets at all, and the
    // control burst was not duplicated.
    assert_eq!(
        drain_udp(&blocked_rx),
        0,
        "the receiver saw frames the rule blocked"
    );
    assert_eq!(
        drain_udp(&pass_rx),
        0,
        "the control burst must arrive exactly once"
    );

    let blocked_count: u64 = rows
        .iter()
        .filter(|row| row.action == "block")
        .map(|row| row.count)
        .sum();
    assert_eq!(blocked_count, BURST as u64, "blocked rows: {rows:#?}");
    assert!(
        rows.iter()
            .filter(|row| row.action == "block")
            .all(|row| row.rule_id == 1 && row.dst_port == BLOCKED_PORT && row.window_complete),
        "every blocked row is rule 1 on port 8080 and complete: {rows:#?}"
    );

    let pass_count: u64 = rows
        .iter()
        .filter(|row| row.action == "pass")
        .map(|row| row.count)
        .sum();
    assert_eq!(pass_count, BURST as u64, "passed rows: {rows:#?}");
    assert!(
        rows.iter()
            .filter(|row| row.action == "pass")
            .all(|row| row.rule_id == 0 && row.dst_port == PASS_PORT),
        "unmatched traffic stays on the default pass action: {rows:#?}"
    );

    let summary = probe
        .shutdown()
        .unwrap_or_else(|err| panic!("e08: shutdown: {err:#}"));
    assert_eq!(summary.kernel.packets_total, (BURST * 2) as u64);
    assert_eq!(summary.kernel.config_missing, 0);

    probe.detach();
    assert!(
        net::xdp_prog_id(&iface).unwrap().is_none(),
        "detach must remove the program"
    );
}

fn attach_csv_probe(env: &Env, window_ns: u64) -> Probe {
    attach_flow_probe(env, window_ns, false)
}

fn attach_flow_probe(env: &Env, window_ns: u64, flow_tracking: bool) -> Probe {
    let clock = wall_clock().unwrap();
    let options = ProbeOptions {
        iface: env.pair.probe_iface().to_owned(),
        flow_tracking,
        sink: SinkKind::Csv,
        out: env.samples_csv(),
        agg_out: env.aggregates_csv(),
        append: false,
        flush_ms: 10,
        scan_ms: 10,
        clock: Some(clock),
    };
    // Bootstrap: generation 0 is the reserved "no rule table yet" handshake the
    // probe binary performs at startup (`app.rs::validate`).
    let bootstrap = probe_config(0, window_ns);
    let sink = options.create_sink().unwrap();
    let agg_sink = options.create_agg_sink(bootstrap, clock).unwrap();
    let sample_sink: Box<dyn SampleSink + Send> = Box::new(NullSampleSink);

    let probe = Probe::attach(&options, bootstrap, sink, agg_sink, sample_sink)
        .unwrap_or_else(|err| panic!("{}: attach: {err:#}", env.case()));
    assert_eq!(
        probe.config().config_generation,
        0,
        "the bootstrap configuration never installs rules"
    );
    assert!(
        net::xdp_prog_id(env.pair.probe_iface()).unwrap().is_some(),
        "the case probe must be attached"
    );

    probe
}

/// E-09: apply must settle pending data before any new traffic or close scan.
#[test]
#[ignore = "privileged: run with `cargo xtask e2e --case e09`"]
fn case_e09_rule_hot_update() {
    let env = Env::new("e09");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let window_ns = WINDOW_MS * NANOS_PER_MS;
    let mut probe = attach_csv_probe(&env, window_ns);
    let rule = |port: u16| RuleEntry {
        rule_index: 1,
        priority: 1,
        dst_port_count: 1,
        dst_ports: [port.to_be(), 0, 0, 0, 0, 0, 0, 0],
        action: ACTION_BLOCK,
        ..RuleEntry::default()
    };
    let first = probe
        .apply_config(probe_config(1, window_ns), &[rule(PASS_PORT)])
        .expect("e09: publish generation 1");
    assert_eq!(first.config_generation, 1);
    assert_eq!(probe.config().config_generation, 1);
    // A retry after a CONFIG write/read-back interruption must first observe
    // the published generation.  The driver treats this same pair as an
    // idempotent success and does not rewrite the active RULES slot.
    let retry = probe
        .apply_config(probe_config(1, window_ns), &[rule(PASS_PORT)])
        .expect("e09: retry generation 1");
    assert_eq!(retry.config_generation, 1);

    // Generation 3 maps to the same slot as the active generation 1.  The
    // driver must reject it before writing RULES, leaving generation 1 live.
    let conflict = probe.apply_config(probe_config(3, window_ns), &[rule(PASS_PORT)]);
    assert!(conflict.is_err(), "e09: same-slot update must fail");
    assert_eq!(probe.config().config_generation, 1);

    // The same fixture changes from blocked to unmatched. No IP address or
    // socket is needed on this pair, even when E-08 runs concurrently.
    let sender = env.sender();
    let frame = env.frame("ipv4_udp.bin");
    let path = env.aggregates_csv();
    wait_window_start(window_ns);
    assert_eq!(sender.send_repeat(&frame, BURST).unwrap(), BURST);
    wait_for("e09: generation 1 burst in STATS", || {
        (probe.kernel_counters().packets_total >= BURST as u64).then_some(())
    });
    probe.drain();
    assert!(env.aggs().is_empty());
    let second = probe
        .apply_config(probe_config(2, window_ns), &[rule(BLOCKED_PORT)])
        .expect("e09: publish generation 2");
    assert_eq!(second.config_generation, 2);
    assert_eq!(probe.config().config_generation, 2);
    assert_eq!(probe.kernel_counters().config_missing, 0);
    let old = env.aggs();
    assert_eq!(old.len(), 1, "e09: pending row at apply: {old:?}");
    assert_eq!((old[0].action.as_str(), old[0].rule_id), ("block", 1));
    assert!(!old[0].window_complete);
    assert_eq!(old[0].count, BURST as u64);
    assert_eq!(env.samples().len(), 1, "e09: old sample flushed at apply");

    // Keep the same flow going through a second successful switch.  Generation
    // 3 now targets the slot vacated by generation 1, so it is safe to publish.
    let second_packets = probe.kernel_counters().packets_total;
    assert_eq!(sender.send_repeat(&frame, BURST).unwrap(), BURST);
    wait_for("e09: generation 2 burst in STATS", || {
        (probe.kernel_counters().packets_total >= second_packets + BURST as u64).then_some(())
    });
    probe.drain();
    let third = probe
        .apply_config(probe_config(3, window_ns), &[rule(PASS_PORT)])
        .expect("e09: publish generation 3");
    assert_eq!(third.config_generation, 3);
    assert_eq!(probe.config().config_generation, 3);
    let published = env.aggs();
    assert_eq!(published.len(), 2, "e09: two old rows at second switch");
    let generation3_start = net::monotonic_ns() / window_ns;

    wait_for("e09: fresh generation 3 window", || {
        let now = net::monotonic_ns();
        (now / window_ns > generation3_start && now % window_ns < window_ns / 10).then_some(())
    });
    assert_eq!(sender.send_repeat(&frame, BURST).unwrap(), BURST);
    let rows = wait_aggs_pumping(
        &path,
        || {
            probe
                .tick(net::monotonic_ns())
                .expect("e09: tick generation 2")
        },
        |rows| total_count(rows) >= (3 * BURST) as u64,
    );
    assert_eq!(rows.len(), 3, "e09: one row per generation: {rows:?}");
    assert_eq!(rows[0], old[0], "e09: old row changed");
    // A fast slot reuse can publish twice inside one time window.  The rows
    // still remain distinct by action/rule and are flushed in publication
    // order, so requiring a new window boundary here would miss that case.
    assert!(
        rows[1].window_start_ms >= rows[0].window_start_ms,
        "{rows:?}"
    );
    assert_eq!(rows[1], published[1], "e09: second row changed");
    assert!(!rows[1].window_complete);
    assert_eq!((rows[1].action.as_str(), rows[1].rule_id), ("pass", 0));
    assert_eq!(rows[1].count, BURST as u64);
    assert!(rows[2].window_complete);
    assert_eq!((rows[2].action.as_str(), rows[2].rule_id), ("block", 1));
    assert_eq!(rows[2].count, BURST as u64);
    for row in &rows {
        assert_eq!((row.dst_port, row.protocol), (PASS_PORT, 17));
        assert!(!row.degraded && !row.sample_dropped, "{row:?}");
    }
    let summary = probe.shutdown().expect("e09: shutdown");
    assert_eq!(summary.kernel.packets_total, total_count(&rows));
    assert_eq!(summary.kernel.config_missing, 0);
    assert_eq!(summary.kernel.agg_overflow, 0);
    assert_eq!(summary.kernel.sample_failed, 0);
    assert_eq!(summary.stats.malformed, 0);
    assert_eq!(summary.late_dropped, 0);
    assert_eq!(
        (summary.stats.agg_records, summary.stats.sample_rows),
        (3, 3)
    );
    assert_eq!(env.aggs(), rows);
    probe.detach();
    assert_eq!(net::xdp_prog_id(env.pair.probe_iface()).unwrap(), None);
}

/// Rewrites the UDP destination port of an IPv4 frame.
///
/// The data path never validates checksums (`probe-common/src/parse.rs` treats
/// the IPv4 checksum as unchecked), so changing the port creates a new
/// aggregation key without touching the checksum fields — exactly what the
/// small-map case needs: many keys out of one frame.
fn with_udp_dst_port(frame: &[u8], port: u16) -> Vec<u8> {
    let mut frame = frame.to_vec();
    let ihl = usize::from(frame[ETH_HEADER_LEN] & 0x0f) * 4;
    let offset = ETH_HEADER_LEN + ihl + 2;
    frame[offset..offset + 2].copy_from_slice(&port.to_be_bytes());
    frame
}

/// Asserts a CSV has exactly one header and only rows of `columns` fields.
fn assert_csv_shape(path: &Path, columns: usize) {
    let text =
        fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let header = text.lines().next().unwrap_or_default().to_owned();
    assert_eq!(
        header.split(',').count(),
        columns,
        "{}: header {header:?}",
        path.display()
    );
    assert_eq!(
        text.matches(header.as_str()).count(),
        1,
        "{}: the header must appear exactly once",
        path.display()
    );
    for (index, line) in text.lines().enumerate().skip(1) {
        assert_eq!(
            line.split(',').count(),
            columns,
            "{}:{}: {line:?}",
            path.display(),
            index + 1
        );
    }
}

/// UDP destination port the E-08 rule blocks.
const BLOCKED_PORT: u16 = 8080;

/// UDP destination port the E-08 rule must leave alone: the fixture's own port.
const PASS_PORT: u16 = 53;

/// Frames per burst in E-08; small enough that a receive buffer can never be the
/// reason a frame is missing.
const BURST: usize = 10;

/// The configuration `app.rs::validate` builds at startup, with the generation
/// as the only variable: 0 is the bootstrap handshake, above 0 a published rule
/// set.
///
/// `grace_ns` equals `window_ns` like every other case, so a window closes one
/// window width after it ends.
fn probe_config(config_generation: u32, window_ns: u64) -> ProbeConfig {
    ProbeConfig {
        version: CONFIG_VERSION,
        config_generation,
        window_ns,
        grace_ns: window_ns,
        ipv4_prefix_len: 24,
        ipv6_prefix_len: 64,
        default_action: ACTION_PASS,
        ..ProbeConfig::default()
    }
}

/// Reads every datagram a non-blocking receiver has queued and returns the
/// count.  Draining inside the `wait_for` predicate is what keeps E-08
/// event-driven: the frame's arrival, not a sleep, ends the wait.
fn drain_udp(socket: &UdpSocket) -> usize {
    let mut buf = [0u8; 2048];
    let mut read = 0;
    while socket.recv(&mut buf).is_ok() {
        read += 1;
    }
    read
}

/// Returns the frame with its Ethernet addresses pointing at the probe port.
///
/// The fixtures are crafted for the egress direction (probe interface as
/// source), which is what the counters care about; E-08 is the only case that
/// lets a passed frame continue into the real stack, and the kernel's L2 layer
/// drops a frame whose destination is not the receiving port's MAC.
fn addressed_to_probe(frame: &[u8]) -> Vec<u8> {
    let mut frame = frame.to_vec();
    frame[..6].copy_from_slice(&net::PROBE_SIDE_MAC);
    frame[6..12].copy_from_slice(&net::SENDER_SIDE_MAC);
    frame
}

/// Returns the frame with a correct IPv4 header checksum.
///
/// The fixtures leave the checksum at zero because the data path never validates
/// it; the kernel's own IPv4 receive path does (`InCsumErrors`), so a frame has
/// to be repaired before it is expected to reach a UDP receiver.
fn with_valid_ipv4_checksum(frame: &[u8]) -> Vec<u8> {
    let mut frame = frame.to_vec();
    let ihl = usize::from(frame[ETH_HEADER_LEN] & 0x0f) * 4;
    let checksum = ETH_HEADER_LEN + 10;
    frame[checksum..checksum + 2].copy_from_slice(&[0, 0]);
    let mut sum = 0u32;
    for word in (ETH_HEADER_LEN..ETH_HEADER_LEN + ihl).step_by(2) {
        sum += u32::from(u16::from_be_bytes([frame[word], frame[word + 1]]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    frame[checksum..checksum + 2].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    frame
}
