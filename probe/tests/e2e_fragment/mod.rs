use aya::maps::{HashMap, Map, MapData};
use probe::pipeline::FragmentCounters;
use probe_common::{
    FAMILY_IPV6, MatchFields,
    fragment::{FRAG_POLICY_PASS, FragKey, FragValue},
    parse::parse_ip,
};

use super::*;

const PORT: u16 = 5000;
const WINDOW: u64 = 10_000 * NANOS_PER_MS;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn block_port() -> RuleEntry {
    RuleEntry {
        rule_index: 1,
        priority: 1,
        protocol: 17,
        dst_port_count: 1,
        dst_ports: [PORT.to_be(), 0, 0, 0, 0, 0, 0, 0],
        action: ACTION_BLOCK,
        ..RuleEntry::default()
    }
}

fn cache(env: &Env) -> HashMap<MapData, FragKey, FragValue> {
    let program = net::xdp_prog_id(env.pair.probe_iface()).unwrap().unwrap();
    let maps = net::prog_map_ids(program).unwrap();
    HashMap::try_from(Map::LruHashMap(
        MapData::from_id(maps["FRAG_CACHE"]).unwrap(),
    ))
    .unwrap()
}

fn cache_key(frame: &[u8]) -> FragKey {
    let parsed = parse_ip(frame).unwrap();
    let mut fields = MatchFields::default();
    parsed.write_match_fields(&mut fields);
    FragKey::new(&fields, parsed.frag_protocol, parsed.frag_id)
}

fn available_cpus() -> [usize; 2] {
    // SAFETY: sched_getaffinity writes exactly the supplied cpu_set_t size.
    let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&mask), &mut mask) },
        0
    );
    (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &mask) })
        .take(2)
        .collect::<Vec<_>>()
        .try_into()
        .expect("E-10 needs two allowed CPUs")
}

fn send_on_cpu(env: &Env, frame: &[u8], cpu: usize) {
    let iface = env.pair.sender_iface();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                // SAFETY: cpu belongs to the affinity mask returned by the kernel.
                let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
                unsafe { libc::CPU_SET(cpu, &mut mask) };
                assert_eq!(
                    unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&mask), &mask) },
                    0
                );
                probe_testkit::raw::FrameSender::open(iface)
                    .unwrap()
                    .send(frame)
                    .unwrap();
            })
            .join()
            .unwrap();
    });
}

fn assert_verdict(env: &Env, frame: &[u8], name: &str, expected: u32) {
    let program = net::xdp_prog_id(env.pair.probe_iface()).unwrap().unwrap();
    let path = env.dir.join(format!("{name}.bin"));
    fs::write(&path, frame).unwrap();
    let output = net::bpftool(&[
        "prog",
        "run",
        "id",
        &program.to_string(),
        "data_in",
        path.to_str().unwrap(),
    ])
    .unwrap();
    fs::write(env.dir.join(format!("{name}.txt")), &output).unwrap();
    assert!(
        output.contains(&format!("Return value: {expected},")),
        "{output}"
    );
}

fn wait_packets(probe: &Probe, count: u64, expected: FragmentCounters) {
    wait_for("fragment counters", || {
        let counters = probe.kernel_counters();
        (counters.packets_total == count && counters.fragment == expected).then_some(())
    });
}

fn assert_rows(env: &Env, expected: &[(&str, u8, u16, &str, u32, u64)]) {
    let mut actual: Vec<_> = env
        .aggs()
        .into_iter()
        .map(|row| {
            (
                row.dst_addr,
                row.protocol,
                row.dst_port,
                row.action,
                row.rule_id,
                row.count,
            )
        })
        .collect();
    actual.sort();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|&(addr, proto, port, action, rule, count)| {
            (addr.to_owned(), proto, port, action.to_owned(), rule, count)
        })
        .collect();
    expected.sort();
    assert_eq!(actual, expected);
}

fn ipv6_fragment(env: &Env, offset_flags: u16) -> Vec<u8> {
    let mut frame = env.frame("ipv6_tcp.bin");
    frame.truncate(54);
    let mut payload = vec![60, 0]; // Fragment followed by Destination Options.
    payload.extend_from_slice(&offset_flags.to_be_bytes());
    payload.extend_from_slice(&0x0123_4567u32.to_be_bytes());
    if offset_flags >> 3 == 0 {
        payload.extend_from_slice(&[17, 0, 0, 0, 0, 0, 0, 0]);
        payload.extend_from_slice(&[0x0f, 0xa0, 0x13, 0x88, 0, 16, 0, 0]);
    } else {
        payload.extend_from_slice(&[0xff; 8]);
    }
    frame[18..20].copy_from_slice(&(payload.len() as u16).to_be_bytes());
    frame[20] = 44;
    frame.extend_from_slice(&payload);
    frame
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e --case E-10`"]
fn case_e10_fragment_cache() {
    let env = Env::new("e10");
    let runtime = runtime();
    let _guard = runtime.enter();
    let mut probe = attach_csv_probe(&env, WINDOW);
    let sender = env.sender();
    let mut cache = cache(&env);
    let first = env.frame("ipv4_frag_first.bin");
    let later = env.frame("ipv4_frag_nonfirst.bin");
    let key = cache_key(&first);
    assert_eq!(cache_key(&later), key);
    let cpus = available_cpus();

    wait_window_start(WINDOW);
    sender.send(&later).unwrap();
    wait_packets(
        &probe,
        1,
        FragmentCounters {
            miss: 1,
            drop_unresolved: 1,
            ..Default::default()
        },
    );
    assert!(cache.get(&key, 0).is_err());
    send_on_cpu(&env, &first, cpus[0]);
    wait_for("bootstrap first fragment", || cache.get(&key, 0).ok());
    send_on_cpu(&env, &later, cpus[1]);
    wait_packets(
        &probe,
        3,
        FragmentCounters {
            first: 1,
            hit: 1,
            miss: 1,
            drop_unresolved: 1,
        },
    );
    assert_eq!(probe.config().config_generation, 0);
    let program = net::xdp_prog_id(env.pair.probe_iface()).unwrap().unwrap();
    let maps = net::prog_map_ids(program).unwrap();
    let stats: aya::maps::PerCpuArray<_, u64> = aya::maps::PerCpuArray::try_from(Map::PerCpuArray(
        MapData::from_id(maps["STATS"]).unwrap(),
    ))
    .unwrap();
    assert_eq!(
        stats.get(&probe_common::STATS_FRAG_FIRST, 0).unwrap()[cpus[0]],
        1
    );
    assert_eq!(
        stats.get(&probe_common::STATS_FRAG_HIT, 0).unwrap()[cpus[1]],
        1
    );
    probe
        .apply_config(
            ProbeConfig {
                frag_ttl_ms: 1_000,
                ..probe_config(1, WINDOW)
            },
            &[block_port()],
        )
        .unwrap();
    assert_rows(
        &env,
        &[
            ("10.0.0.2", 17, 0, "block", 0, 1),
            ("10.0.0.2", 17, PORT, "pass", 0, 2),
        ],
    );

    sender.send(&first).unwrap();
    let mut value = wait_for("rule packet learned", || {
        (probe.kernel_counters().fragment.first == 2)
            .then(|| cache.get(&key, 0).ok())
            .flatten()
    });
    sender.send(&later).unwrap();
    wait_packets(
        &probe,
        5,
        FragmentCounters {
            first: 2,
            hit: 2,
            miss: 1,
            drop_unresolved: 1,
        },
    );
    value.seen_at = net::monotonic_ns().saturating_sub(1_001 * NANOS_PER_MS);
    cache.insert(key, value, 0).unwrap();
    sender.send(&later).unwrap();
    wait_packets(
        &probe,
        6,
        FragmentCounters {
            first: 2,
            hit: 2,
            miss: 2,
            drop_unresolved: 2,
        },
    );

    let replacement = with_udp_dst_port(&first, PORT + 1);
    sender.send(&replacement).unwrap();
    wait_for("same ID replaced", || {
        cache
            .get(&key, 0)
            .ok()
            .filter(|v| v.dst_port == (PORT + 1).to_be())
    });
    sender.send(&later).unwrap();
    wait_packets(
        &probe,
        8,
        FragmentCounters {
            first: 3,
            hit: 3,
            miss: 2,
            drop_unresolved: 2,
        },
    );

    let v6 = ipv6_fragment(&env, 1);
    let v6_later = ipv6_fragment(&env, 2 << 3);
    let v6_key = cache_key(&v6);
    assert_eq!(v6_key, cache_key(&v6_later));
    assert_eq!((v6_key.family, v6_key.id), (FAMILY_IPV6, 0x0123_4567));
    sender.send(&v6).unwrap();
    let value = wait_for("IPv6 first fragment", || cache.get(&v6_key, 0).ok());
    assert_eq!(value.protocol, 17);
    sender.send(&v6_later).unwrap();
    wait_packets(
        &probe,
        10,
        FragmentCounters {
            first: 4,
            hit: 4,
            miss: 2,
            drop_unresolved: 2,
        },
    );

    let summary = probe.shutdown().unwrap();
    assert_eq!(summary.kernel.config_missing, 0);
    // The same unresolved key was already sampled before the rule publication.
    assert_eq!(summary.stats.sample_rows, 5);
    assert_rows(
        &env,
        &[
            ("10.0.0.2", 17, 0, "block", 0, 1),
            ("10.0.0.2", 17, 0, "block", 0, 1),
            ("10.0.0.2", 17, PORT, "pass", 0, 2),
            ("10.0.0.2", 17, PORT, "block", 1, 2),
            ("10.0.0.2", 17, PORT + 1, "pass", 0, 2),
            ("fd00::2", 17, PORT, "block", 1, 2),
        ],
    );
}

#[test]
#[ignore = "privileged: run with `cargo xtask e2e --case E-11`"]
fn case_e11_fragment_policy() {
    let env = Env::new("e11");
    let runtime = runtime();
    let _guard = runtime.enter();
    let mut probe = attach_csv_probe(&env, WINDOW);
    let sender = env.sender();
    let cache = cache(&env);
    probe
        .apply_config(probe_config(1, WINDOW), &[block_port()])
        .unwrap();
    let first = env.frame("ipv4_frag_first.bin");
    let later = env.frame("ipv4_frag_nonfirst.bin");
    let key = cache_key(&first);
    wait_window_start(WINDOW);

    assert_verdict(&env, &later, "unresolved-drop", 1);
    wait_packets(
        &probe,
        1,
        FragmentCounters {
            miss: 1,
            drop_unresolved: 1,
            ..Default::default()
        },
    );

    // The frame contains apparent ports beyond the declared IP length.
    let mut truncated = first.clone();
    truncated[16..18].copy_from_slice(&20u16.to_be_bytes());
    sender.send(&truncated).unwrap();
    sender.send(&later).unwrap();
    wait_packets(
        &probe,
        3,
        FragmentCounters {
            first: 1,
            miss: 2,
            drop_unresolved: 2,
            ..Default::default()
        },
    );
    assert!(cache.get(&key, 0).is_err());

    // Offset zero with M=0 must not seed the IPv6 cache.
    let atomic = ipv6_fragment(&env, 0);
    let v6_later = ipv6_fragment(&env, 2 << 3);
    sender.send(&atomic).unwrap();
    sender.send(&v6_later).unwrap();
    wait_packets(
        &probe,
        5,
        FragmentCounters {
            first: 1,
            miss: 3,
            drop_unresolved: 3,
            ..Default::default()
        },
    );
    assert!(cache.get(&cache_key(&v6_later), 0).is_err());

    // The data path accepts a complete first fragment even with no checksum.
    sender.send(&first).unwrap();
    wait_for("first fragment with bounded ports", || {
        cache.get(&key, 0).ok()
    });
    sender.send(&later).unwrap();
    wait_packets(
        &probe,
        7,
        FragmentCounters {
            first: 2,
            hit: 1,
            miss: 3,
            drop_unresolved: 3,
        },
    );

    let pass = ProbeConfig {
        frag_policy: FRAG_POLICY_PASS,
        ..probe_config(2, WINDOW)
    };
    probe.apply_config(pass, &[block_port()]).unwrap();
    let mut unknown = later;
    unknown[18..20].copy_from_slice(&2u16.to_be_bytes());
    assert_verdict(&env, &unknown, "unresolved-pass", 2);
    wait_packets(
        &probe,
        8,
        FragmentCounters {
            first: 2,
            hit: 1,
            miss: 4,
            drop_unresolved: 3,
        },
    );
    let broad = RuleEntry {
        rule_index: 2,
        priority: 2,
        dst_port_count: 0,
        ..block_port()
    };
    probe
        .apply_config(
            ProbeConfig {
                frag_policy: FRAG_POLICY_PASS,
                ..probe_config(3, WINDOW)
            },
            &[block_port(), broad],
        )
        .unwrap();
    assert_verdict(&env, &unknown, "pass-policy-broad-rule-drop", 1);
    wait_packets(
        &probe,
        9,
        FragmentCounters {
            first: 2,
            hit: 1,
            miss: 5,
            drop_unresolved: 3,
        },
    );

    let summary = probe.shutdown().unwrap();
    assert_eq!(summary.kernel.config_missing, 0);
    assert_rows(
        &env,
        &[
            ("10.0.0.2", 17, 0, "block", 0, 2),
            ("10.0.0.2", 17, 0, "pass", 0, 1),
            ("10.0.0.2", 17, 0, "pass", 0, 1),
            ("10.0.0.2", 17, 0, "block", 2, 1),
            ("10.0.0.2", 17, PORT, "block", 1, 2),
            ("fd00::2", 44, 0, "pass", 0, 1),
            ("fd00::2", 60, 0, "block", 0, 1),
        ],
    );
}
