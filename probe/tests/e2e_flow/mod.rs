use std::{sync::Barrier, thread};

use aya::maps::{Array, Map, MapData, PerCpuArray};
use probe::pipeline::FlowCounters;
use probe_common::{
    MatchFields, STATS_FLOW_REPEAT,
    flow::{FLOW_CAPACITY, FLOW_WAYS, FlowKey, FlowSlot, TCP_IDLE_NS, UDP_IDLE_NS},
    parse::parse_ip,
};

use super::*;

mod performance;

const BPF_F_LOCK: u64 = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct Bucket {
    lock_and_padding: u64,
    slots: [FlowSlot; FLOW_WAYS],
}

// SAFETY: explicit padding and integer fields match the BTF array value.
unsafe impl aya::Pod for Bucket {}

fn last_seen(flows: &Array<MapData, Bucket>, key: &FlowKey) -> Option<u64> {
    flows
        .get(&key.bucket(), BPF_F_LOCK)
        .unwrap()
        .slots
        .iter()
        .find(|slot| slot.last_seen_ns != 0 && slot.key == *key)
        .map(|slot| slot.last_seen_ns)
}

fn flow_key(frame: &[u8]) -> FlowKey {
    let packet = parse_ip(frame).unwrap();
    let mut fields = MatchFields::default();
    packet.write_match_fields(&mut fields);
    FlowKey::from_fields(&fields, packet.src_port)
}

fn block_port(port: u16) -> RuleEntry {
    RuleEntry {
        rule_index: 1,
        priority: 1,
        dst_port_count: 1,
        dst_ports: [port.to_be(), 0, 0, 0, 0, 0, 0, 0],
        action: ACTION_BLOCK,
        ..RuleEntry::default()
    }
}

fn send_same_flow(env: &Env, frame: &[u8], count: usize) -> [usize; 2] {
    // SAFETY: Linux CPU affinity calls accept a zeroed cpu_set_t and its size.
    let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&allowed);
    assert_eq!(unsafe { libc::sched_getaffinity(0, size, &mut allowed) }, 0);
    let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
        .take(2)
        .collect();
    let cpus: [usize; 2] = cpus.try_into().expect("E-12 needs two allowed CPUs");
    let barrier = Barrier::new(cpus.len());
    let iface = env.pair.sender_iface();
    thread::scope(|scope| {
        for cpu in cpus {
            let barrier = &barrier;
            scope.spawn(move || {
                // SAFETY: cpu is in the affinity mask returned by the kernel.
                let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
                unsafe { libc::CPU_SET(cpu, &mut mask) };
                let result = unsafe { libc::sched_setaffinity(0, size, &mask) };
                barrier.wait();
                assert_eq!(result, 0);
                probe_testkit::raw::FrameSender::open(iface)
                    .unwrap()
                    .send_repeat(frame, count)
                    .unwrap();
            });
        }
    });
    cpus
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e --case E-12`"]
fn case_e12_flow_observation() {
    let env = Env::new("e12");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let window = WINDOW_MS * NANOS_PER_MS;
    let mut probe = attach_flow_probe(&env, window, true);
    let program = net::xdp_prog_id(env.pair.probe_iface()).unwrap().unwrap();
    let maps = net::prog_map_ids(program).unwrap();
    let mut flows = Array::try_from(Map::Array(MapData::from_id(maps["FLOWS"]).unwrap())).unwrap();
    let stats: PerCpuArray<_, u64> =
        PerCpuArray::try_from(Map::PerCpuArray(MapData::from_id(maps["STATS"]).unwrap())).unwrap();
    let udp = env.frame("ipv4_udp.bin");
    let tcp = env.frame("ipv6_tcp.bin");
    let udp_key = flow_key(&udp);
    let tcp_key = flow_key(&tcp);
    let blocked = with_udp_dst_port(&udp, BLOCKED_PORT);
    let sender = env.sender();

    probe
        .apply_config(probe_config(1, window), &[block_port(BLOCKED_PORT)])
        .unwrap();
    wait_window_start(window);
    let first_window = net::monotonic_ns() / window;
    let cpus = send_same_flow(&env, &udp, 64);
    let mut parsed = 128;
    let mut check = |extra, expected| {
        parsed += extra;
        wait_for("E-12 flow counters", || {
            let counters = probe.kernel_counters();
            (counters.packets_total == parsed && counters.flow == expected).then_some(())
        });
    };
    let mut expected = FlowCounters {
        first: 1,
        repeat: 127,
        ..FlowCounters::default()
    };
    check(0, expected);
    let repeated = stats.get(&STATS_FLOW_REPEAT, 0).unwrap();
    for cpu in cpus {
        assert!(
            repeated[cpu] > 0,
            "CPU {cpu} did not update the shared flow"
        );
    }

    sender.send(&blocked).unwrap();
    for name in [
        "ipv4_truncated_l4.bin",
        "ipv4_frag_first.bin",
        "ipv4_frag_nonfirst.bin",
    ] {
        sender.send(&env.frame(name)).unwrap();
    }
    sender.send(&env.frame("ipv4_tcp.bin")[..38]).unwrap(); // IPv4 header and ports only.
    expected.unknown = 4;
    check(5, expected);
    assert_eq!(last_seen(&flows, &flow_key(&blocked)), None);

    wait_for("aggregation window advances", || {
        (net::monotonic_ns() / window > first_window).then_some(())
    });
    sender.send(&udp).unwrap();
    sender.send_repeat(&tcp, 2).unwrap();
    expected.first += 1;
    expected.repeat += 2;
    check(3, expected);
    let last = last_seen(&flows, &udp_key).unwrap();

    probe
        .apply_config(probe_config(2, window), &[block_port(PASS_PORT)])
        .unwrap();
    sender.send(&udp).unwrap();
    wait_for("E-12 blocked packet", || {
        (probe.kernel_counters().packets_total == 137).then_some(())
    });
    assert_eq!(probe.kernel_counters().flow, expected);
    assert_eq!(last_seen(&flows, &udp_key), Some(last));
    probe
        .apply_config(probe_config(3, window), &[block_port(BLOCKED_PORT)])
        .unwrap();
    sender.send(&udp).unwrap();
    expected.repeat += 1;
    wait_for("E-12 flow survives hot update", || {
        (probe.kernel_counters().flow == expected).then_some(())
    });

    // Age resident timestamps without wall-clock sleeps, then exercise real XDP renewal.
    for (key, ttl, frame) in [(&udp_key, UDP_IDLE_NS, &udp), (&tcp_key, TCP_IDLE_NS, &tcp)] {
        let old = net::monotonic_ns()
            .checked_sub(ttl)
            .expect("kernel uptime must exceed the flow TTL");
        let index = key.bucket();
        let mut bucket = flows.get(&index, BPF_F_LOCK).unwrap();
        bucket
            .slots
            .iter_mut()
            .find(|slot| slot.key == *key)
            .unwrap()
            .last_seen_ns = old;
        flows.set(index, bucket, BPF_F_LOCK).unwrap();
        send_same_flow(&env, frame, 1);
        expected.expired += 1;
        expected.repeat += 1;
    }
    wait_for("E-12 both TTLs renewed", || {
        (probe.kernel_counters().flow == expected).then_some(())
    });

    let pressure = FLOW_CAPACITY + 8192;
    let mut churn = udp.clone();
    for id in 0..pressure {
        churn[29] = 10 + (id >> 16) as u8; // Same source /24, distinct full addresses.
        churn[34..36].copy_from_slice(&(id as u16).to_be_bytes());
        sender.send(&churn).unwrap();
    }
    expected.first += u64::from(pressure);
    let replaced = wait_for("E-12 capacity pressure", || {
        let counters = probe.kernel_counters().flow;
        (counters.first == expected.first).then_some(counters.replaced)
    });
    let resident = flows
        .iter()
        .map(|bucket| {
            bucket
                .unwrap()
                .slots
                .iter()
                .filter(|slot| slot.last_seen_ns != 0)
                .count()
        })
        .sum::<usize>();
    assert!(resident > FLOW_CAPACITY as usize / 2 && resident <= FLOW_CAPACITY as usize);
    assert_eq!(replaced + resident as u64, u64::from(pressure) + 2);
    expected.replaced = replaced;
    let evicted = (0..pressure).any(|id| {
        churn[29] = 10 + (id >> 16) as u8;
        churn[34..36].copy_from_slice(&(id as u16).to_be_bytes());
        last_seen(&flows, &flow_key(&churn)).is_none()
    });
    assert!(
        evicted,
        "the pressure burst must have evicted at least one key"
    );
    sender.send(&churn).unwrap();
    expected.first += 1;
    expected.replaced += 1;
    wait_for("E-12 evicted flow is first again", || {
        (probe.kernel_counters().flow == expected).then_some(())
    });

    let summary = probe.shutdown().unwrap();
    let rows = env.aggs();
    assert_eq!(total_count(&rows), summary.kernel.packets_total);
    assert_eq!(summary.kernel.flow, expected);
    assert_eq!(
        rows.iter()
            .filter(|row| row.action == "block" && row.rule_id == 1)
            .map(|row| row.count)
            .sum::<u64>(),
        2
    );
    assert!(
        rows.iter()
            .filter(|row| row.action == "pass" && row.dst_port == PASS_PORT && row.rule_id == 0)
            .map(|row| row.window_start_ms)
            .collect::<BTreeSet<_>>()
            .len()
            >= 2
    );
    assert_csv_shape(&env.samples_csv(), 7);
    assert_csv_shape(&env.aggregates_csv(), 16);
    fs::write(
        env.dir.join("flow.txt"),
        format!("shared CPUs: {cpus:?}\nresident: {resident}/{FLOW_CAPACITY}\n{summary:?}\n"),
    )
    .unwrap();
    probe.detach();

    if std::env::var_os("PROBE_FLOW_PERF").is_some() {
        performance::compare(&env);
    }
}
