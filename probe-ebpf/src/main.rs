#![no_std]
#![no_main]

use aya_ebpf::{
    bindings::xdp_action,
    helpers::bpf_ktime_get_ns,
    macros::{map, xdp},
    maps::{Array, PerCpuArray, PerCpuHashMap, RingBuf},
    programs::XdpContext,
};
use probe_common::{
    ACTION_BLOCK, ACTION_PASS, AggKey, AggValue, CONFIG_VERSION, DEFAULT_WINDOW_NS,
    DIRECTION_INGRESS, Decision, FAMILY_IPV4, MATCH_FLAG_FRAGMENT, MatchFields, ProbeConfig,
    REASON_NONE, RULE_CAP, RuleTable, STATS_AGG_OVERFLOW, STATS_CONFIG_MISSING, STATS_FRAG_FIRST,
    STATS_LEN, STATS_PACKETS_TOTAL, STATS_SAMPLE_FAILED, SampleEvent, evaluate,
    flow::has_reliable_tuple,
    mask_src_prefix_into,
    parse::{Pkt, parse_ip},
};

#[cfg(target_arch = "bpf")]
mod flow;

/// First-packet samples.  Sized as a power-of-two multiple of the page size as
/// required by the kernel ring buffer.  Samples are tiny (one per key/window
/// per CPU), so 256 KiB is far more than enough for Train 0.
#[map]
static SAMPLES: RingBuf = RingBuf::with_byte_size(256 * 1024, 0);

/// Data-path config, written once by userspace before attach.
#[map]
static CONFIG: Array<ProbeConfig> = Array::with_max_entries(1, 0);

/// Double-buffered E6 rule tables, one slot per `config_generation & 1`.
///
/// Userspace writes the inactive slot, reads it back, then publishes the
/// matching `ProbeConfig.config_generation`.  The data path takes the slot from
/// the published generation and additionally checks `RuleTable::generation`,
/// so a half-written table can never be used: it only downgrades to
/// `default_action` and increments `STATS_CONFIG_MISSING`.
#[map]
static RULES: Array<RuleTable> = Array::with_max_entries(2, 0);

/// Capacity of the per-CPU aggregation map.
///
/// The default is sized for Train 0 (131072 keys; key/value are 56/32 bytes).
/// The `small-maps` feature shrinks it to 1024 entries so the e2e suite can
/// drive `STATS_AGG_OVERFLOW` deterministically with a few thousand keys
/// instead of manufacturing >131k distinct keys.
#[cfg(not(feature = "small-maps"))]
const AGG_MAX_ENTRIES: u32 = 131_072;
#[cfg(feature = "small-maps")]
const AGG_MAX_ENTRIES: u32 = 1024;

/// Per-CPU aggregation map.
#[map]
static AGG: PerCpuHashMap<AggKey, AggValue> = PerCpuHashMap::with_max_entries(AGG_MAX_ENTRIES, 0);

/// Per-CPU counters.  Indexes are the `STATS_*` constants in `probe-common`.
#[map]
static STATS: PerCpuArray<u64> = PerCpuArray::with_max_entries(STATS_LEN, 0);

/// Borrowed view of the XDP packet window.
///
/// All verifier-visible bounds checking lives in [`Pkt::bytes`]; the parsing
/// itself is `probe_common::parse`, shared with the L0 host tests.
struct XdpPkt {
    data: usize,
    data_end: usize,
}

#[inline(never)]
fn parse_packet(
    data: usize,
    data_end: usize,
    fields: &mut MatchFields,
    src_port: &mut u16,
    reliable_tuple: &mut bool,
) -> bool {
    let frame = XdpPkt { data, data_end };
    let Ok(pkt) = parse_ip(&frame) else {
        return false;
    };
    pkt.write_match_fields(fields);
    *src_port = pkt.src_port;
    *reliable_tuple = has_reliable_tuple(&pkt);
    true
}

impl Pkt for XdpPkt {
    #[inline(always)]
    fn bytes(&self, off: usize, len: usize) -> Option<&[u8]> {
        let from = self.data.checked_add(off)?;
        let to = from.checked_add(len)?;
        if to > self.data_end {
            return None;
        }
        // SAFETY: `[from, to)` was just proven to lie inside the packet window
        // `[data, data_end)`.  XDP packet bytes are read-only for the duration
        // of this invocation and the borrow cannot outlive `self`.
        Some(unsafe { core::slice::from_raw_parts(from as *const u8, len) })
    }
}

/// Reads `CONFIG` and applies the safe fallbacks.  No packet is ever dropped
/// because of missing config, and `window_ns == 0` never divides by zero.
#[inline(always)]
fn load_config() -> ProbeConfig {
    let mut config = match CONFIG.get(0) {
        Some(config) => *config,
        None => ProbeConfig {
            version: 0,
            config_generation: 0,
            window_ns: 0,
            grace_ns: 0,
            ipv4_prefix_len: 24,
            ipv6_prefix_len: 64,
            default_action: ACTION_PASS,
            pad: [0; 5],
        },
    };

    let mut invalid = config.version != CONFIG_VERSION;
    if config.window_ns == 0 {
        config.window_ns = DEFAULT_WINDOW_NS;
        invalid = true;
    }
    if config.ipv4_prefix_len > 32 {
        config.ipv4_prefix_len = 32;
        invalid = true;
    }
    if config.ipv6_prefix_len > 128 {
        config.ipv6_prefix_len = 128;
        invalid = true;
    }
    if invalid {
        stat_inc(STATS_CONFIG_MISSING);
    }
    config
}

/// Increments the current CPU's slot of a `STATS` counter.
#[inline(always)]
fn stat_inc(index: u32) {
    if let Some(counter) = STATS.get_ptr_mut(index) {
        // SAFETY: `index` comes from the fixed `STATS_*` constants, within the
        // map's `STATS_LEN` slots, and `PerCpuArray` gives this CPU an
        // exclusive slot.
        unsafe { *counter += 1 };
    }
}

/// Identity stub for the E6-c fragment-resolution stage.
///
/// The stub must stay `#[inline(always)]` and side-effect free; PR2 proves with
/// `bpftool` instruction counts that it adds zero instructions.  E6-c will look
/// up the first-fragment cache here and may rewrite `dst_port`; the aggregation
/// key and the sample both take their destination port from `fields`, so a
/// resolved port reaches both.
///
/// Takes `&mut MatchFields` instead of an owned round trip: the XDP program
/// already sits on the 512-byte BPF stack limit (the PR1 build uses 472 of
/// 512 bytes), and a by-value return adds a second 38-byte copy to the frame.
#[inline(always)]
fn frag_resolve(_fields: &mut MatchFields) {}

/// Resolves the E6-a rule decision for one packet.
///
/// `config_generation == 0` is the bootstrap fast path and **must not touch the
/// `RULES` map**: with generation 0 the data path behaves exactly like the
/// pre-E6 build (zero extra lookups, always the default action).  A stale table
/// (generation mismatch, e.g. a half-written update) only downgrades to
/// `default_action` and increments `STATS_CONFIG_MISSING`; it never drops a
/// packet and never skips aggregation.
///
/// Takes the two config fields by value instead of `&ProbeConfig`: the XDP
/// program is at the 512-byte BPF stack limit, and materialising the whole
/// `ProbeConfig` in memory for an address just to read two scalars costs a
/// 32-byte frame slot.
#[inline(always)]
fn resolve_decision(generation: u32, default_action: u8, fields: &MatchFields) -> Decision {
    let default = Decision {
        action: default_action,
        rule_id: 0,
        reason: REASON_NONE,
    };

    if generation == 0 {
        return default;
    }

    let slot = generation & 1;
    let Some(table) = RULES.get(slot) else {
        stat_inc(STATS_CONFIG_MISSING);
        return default;
    };
    if table.generation != generation {
        stat_inc(STATS_CONFIG_MISSING);
        return default;
    }

    let n = (table.count as usize).min(RULE_CAP);
    // SAFETY: `table.rules` is a `[RuleEntry; RULE_CAP]` embedded in a map value
    // that stays alive for the duration of this call, and the slice length is
    // the compile-time `RULE_CAP`, so every `rules[i]` is bounds-provable
    // against a constant.
    let rules = unsafe { core::slice::from_raw_parts(table.rules.as_ptr(), RULE_CAP) };
    evaluate(rules, n, fields, default_action)
}

/// Reserved for stateful policy. Flow observations do not change the decision.
#[inline(always)]
fn apply_policy_stage(decision: Decision, _fields: &MatchFields) -> Decision {
    decision
}

/// Updates the per-CPU aggregate for one packet and returns `true` when this is
/// the first packet for `(key, this CPU, this window)`, i.e. when a sample must
/// be attempted.  A full `AGG` map increments `STATS_AGG_OVERFLOW` and skips
/// the sample, but never blocks the data path.
#[inline(always)]
fn aggregate(key: &AggKey, ts_ns: u64) -> bool {
    let mut value = AGG.get_ptr_mut(key);
    if value.is_none() {
        let initial = AggValue::default();
        if AGG.insert(key, &initial, 0).is_err() {
            stat_inc(STATS_AGG_OVERFLOW);
            return false;
        }
        value = AGG.get_ptr_mut(key);
    }

    let Some(value) = value else {
        // The key disappeared or the insert failed after reporting; counting it
        // as overflow keeps the failure visible without touching XDP's verdict.
        stat_inc(STATS_AGG_OVERFLOW);
        return false;
    };

    // SAFETY: per-CPU hash maps give this CPU exclusive ownership of its value
    // slot.  `value` was obtained from `get_ptr_mut` and is non-null.
    unsafe {
        if (*value).count == 0 {
            (*value).count = 1;
            (*value).first_seen = ts_ns;
            (*value).last_seen = ts_ns;
            true
        } else {
            (*value).count += 1;
            if ts_ns < (*value).first_seen {
                (*value).first_seen = ts_ns;
            }
            if ts_ns > (*value).last_seen {
                (*value).last_seen = ts_ns;
            }
            false
        }
    }
}

/// Tries to enqueue exactly one 64-byte sample.  A full ring buffer is counted
/// in `STATS[SAMPLE_FAILED]` and flagged on the aggregate; it never blocks and
/// never changes the XDP action.
#[inline(always)]
fn emit_sample(sample: SampleEvent, key: &AggKey) {
    match SAMPLES.reserve::<SampleEvent>(0) {
        // SAFETY: the reservation is exactly `size_of::<SampleEvent>()` bytes
        // and the verifier requires every reservation to be submitted or
        // discarded.
        Some(mut entry) => {
            entry.write(sample);
            entry.submit(0);
        }
        None => {
            stat_inc(STATS_SAMPLE_FAILED);
            if let Some(value) = AGG.get_ptr_mut(key) {
                // SAFETY: same per-CPU exclusive slot as in `aggregate`.
                unsafe { (*value).sample_dropped = 1 };
            }
        }
    }
}

fn try_probe(ctx: XdpContext) -> u32 {
    let mut fields = MatchFields::default();
    let mut src_port = 0;
    let mut reliable_tuple = false;
    if parse_packet(
        ctx.data(),
        ctx.data_end(),
        &mut fields,
        &mut src_port,
        &mut reliable_tuple,
    ) {
        // Exactly one ktime call per packet: the same timestamp is used for the
        // window id and for first/last_seen.
        let ts_ns = unsafe { bpf_ktime_get_ns() };
        stat_inc(STATS_PACKETS_TOTAL);
        if fields.flags == MATCH_FLAG_FRAGMENT {
            stat_inc(STATS_FRAG_FIRST);
        }

        let config = load_config();
        let window_id = ts_ns / config.window_ns;
        let prefix_len = match fields.family {
            FAMILY_IPV4 => config.ipv4_prefix_len,
            _ => config.ipv6_prefix_len,
        };
        // The fragment stage runs outside the generation check: the aggregation
        // key's port depends on it as well (E6-c will fill non-first-fragment
        // ports from the first-fragment cache).
        frag_resolve(&mut fields);

        let decision = resolve_decision(config.config_generation, config.default_action, &fields);
        // E6-a is an identity; the stateful policy stage attaches here and runs
        // on the generation==0 path too.
        let decision = apply_policy_stage(decision, &fields);

        #[cfg(target_arch = "bpf")]
        if decision.action == ACTION_PASS && flow::FLOW_ENABLED.load() != 0 {
            flow::track(&fields, src_port, ts_ns, reliable_tuple);
        }

        let mut key = AggKey {
            window_id,
            rule_id: decision.rule_id,
            direction: DIRECTION_INGRESS,
            family: fields.family,
            src_prefix: [0u8; 16],
            dst_addr: fields.dst,
            dst_port: fields.dst_port,
            protocol: fields.protocol,
            action: decision.action,
            reason: decision.reason as u8,
            pad: [0; 5],
        };
        // Written in place: the by-value `mask_src_prefix` result would keep a
        // second 16-byte temporary in a frame that has no bytes to spare.
        mask_src_prefix_into(&fields.src, prefix_len, &mut key.src_prefix);

        if aggregate(&key, ts_ns) {
            emit_sample(
                SampleEvent {
                    ts_ns,
                    window_id,
                    src_addr: fields.src,
                    dst_addr: fields.dst,
                    src_port,
                    dst_port: fields.dst_port,
                    protocol: fields.protocol,
                    family: fields.family,
                    action: decision.action,
                    reason: decision.reason as u8,
                    rule_id: decision.rule_id,
                    reserved: 0,
                },
                &key,
            );
        }

        // Blocked packets are still aggregated and sampled above, so the drop
        // remains observable in the counters and CSVs.
        if decision.action == ACTION_BLOCK {
            return xdp_action::XDP_DROP;
        }
    }

    xdp_action::XDP_PASS
}

#[xdp]
pub fn probe(ctx: XdpContext) -> u32 {
    try_probe(ctx)
}

#[cfg(all(not(test), target_arch = "bpf"))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
