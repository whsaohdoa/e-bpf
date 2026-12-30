use std::{fmt::Write as _, time::Instant};

use super::*;

const PASS: u16 = 18_082;
const BLOCK: u16 = 18_081;
const DGRAMS_PER_PORT: u64 = 120_000;

pub(super) fn compare(env: &Env) {
    net::enable_bpf_stats().unwrap();
    net::pin_current_cpu().unwrap();
    net::ip(&["addr", "add", "10.0.0.2/32", "dev", env.pair.probe_iface()]).unwrap();
    let sockets = [PASS, BLOCK].map(|port| {
        let socket = UdpSocket::bind(("10.0.0.2", port)).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    });
    let fixture = env.frame("ipv4_udp.bin");
    let frames = [PASS, BLOCK].map(|port| {
        with_valid_ipv4_checksum(&addressed_to_probe(&with_udp_dst_port(&fixture, port)))
    });
    let sender = env.sender();
    let mut table = String::from(
        "rules\ttracking\trepeat\tsent\treceived_pass_port\treceived_block_port\tpass_agg\tblock_agg\tpps\txdp_ns_per_packet\tthread_cpu_ns_per_packet\tflow_memlock_bytes\ttotal_map_memlock_bytes\n",
    );
    for rules_enabled in [false, true] {
        for repeat in 0..3 {
            for tracking in [repeat % 2 == 1, repeat % 2 == 0] {
                let window = 10_000 * NANOS_PER_MS;
                let mut probe = attach_flow_probe(env, window, tracking);
                if rules_enabled {
                    let mut rules = (0..19).map(|i| block_port(30_000 + i)).collect::<Vec<_>>();
                    rules.push(block_port(BLOCK));
                    for (index, rule) in rules.iter_mut().enumerate() {
                        rule.rule_index = (index + 1) as u32;
                        rule.priority = (index + 1) as u32;
                    }
                    probe.apply_config(probe_config(1, window), &rules).unwrap();
                }
                let prog = net::xdp_prog_id(env.pair.probe_iface()).unwrap().unwrap();
                let before = program_runtime(prog);
                let cpu_before = thread_cpu_ns();
                let start = Instant::now();
                let mut received = [0; 2];
                for _ in 0..DGRAMS_PER_PORT / 32 {
                    sender.send_cycle(&frames, 32).unwrap();
                    for (count, socket) in received.iter_mut().zip(&sockets) {
                        *count += drain_udp(socket) as u64;
                    }
                }
                let sent = DGRAMS_PER_PORT * 2;
                let mut expected_rx = [DGRAMS_PER_PORT; 2];
                if rules_enabled {
                    expected_rx[1] = 0;
                }
                wait_for("performance trial receives all passed frames", || {
                    for (count, socket) in received.iter_mut().zip(&sockets) {
                        *count += drain_udp(socket) as u64;
                    }
                    (received == expected_rx && probe.kernel_counters().packets_total == sent)
                        .then_some(())
                });
                let elapsed = start.elapsed();
                let cpu_ns = thread_cpu_ns() - cpu_before;
                let after = program_runtime(prog);
                assert_eq!(after.1 - before.1, sent);
                let (flow_bytes, maps_bytes) = map_memory(prog);
                if repeat == 0 && !rules_enabled {
                    let mode = if tracking { "on" } else { "off" };
                    let dump =
                        net::bpftool(&["prog", "dump", "xlated", "id", &prog.to_string()]).unwrap();
                    fs::write(env.dir.join(format!("flow-{mode}.bpf")), dump).unwrap();
                }
                let summary = probe.shutdown().unwrap();
                probe.detach();
                let rows = env.aggs();
                let blocked = if rules_enabled { DGRAMS_PER_PORT } else { 0 };
                let passed = sent - blocked;
                assert_eq!(total_count(&rows), sent);
                assert_eq!(summary.kernel.agg_overflow, 0);
                let mut aggregate_counts = [0; 2];
                for row in rows {
                    match (row.action.as_str(), row.rule_id, row.dst_port) {
                        ("pass", 0, PASS) => aggregate_counts[0] += row.count,
                        ("pass", 0, BLOCK) if !rules_enabled => aggregate_counts[0] += row.count,
                        ("block", 20, BLOCK) if rules_enabled => aggregate_counts[1] += row.count,
                        _ => panic!("unexpected performance verdict: {row:?}"),
                    }
                }
                assert_eq!(aggregate_counts, [passed, blocked]);
                let mut expected = FlowCounters::default();
                if tracking {
                    expected.first = if rules_enabled { 1 } else { 2 };
                    expected.repeat = passed - expected.first;
                }
                assert_eq!(summary.kernel.flow, expected);
                writeln!(table, "{}\t{}\t{}\t{sent}\t{}\t{}\t{passed}\t{blocked}\t{:.0}\t{:.1}\t{:.1}\t{flow_bytes}\t{maps_bytes}",
                    u8::from(rules_enabled), u8::from(tracking), repeat + 1, received[0], received[1],
                    sent as f64 / elapsed.as_secs_f64(), (after.0 - before.0) as f64 / sent as f64,
                    cpu_ns as f64 / sent as f64).unwrap();
                fs::write(env.dir.join("flow-perf.tsv"), &table).unwrap();
            }
        }
    }
}

fn program_runtime(prog: u32) -> (u64, u64) {
    let info = net::bpftool(&["prog", "show", "id", &prog.to_string()]).unwrap();
    let fields: Vec<_> = info.split_whitespace().collect();
    let field = |name| {
        fields
            .windows(2)
            .find(|f| f[0] == name)
            .map_or(0, |f| f[1].parse().unwrap())
    };
    (field("run_time_ns"), field("run_cnt"))
}

fn map_memory(prog: u32) -> (u64, u64) {
    let mut total = 0;
    let mut flow = 0;
    for (name, id) in net::prog_map_ids(prog).unwrap() {
        let info = net::bpftool(&["map", "show", "id", &id.to_string()]).unwrap();
        let bytes = info
            .split_whitespace()
            .skip_while(|word| *word != "memlock")
            .nth(1)
            .unwrap()
            .trim_end_matches('B')
            .parse::<u64>()
            .unwrap();
        total += bytes;
        if name == "FLOWS" {
            flow = bytes;
        }
    }
    assert_ne!(flow, 0);
    (flow, total)
}

fn thread_cpu_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is valid writable storage for clock_gettime.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}
