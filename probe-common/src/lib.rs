//! ABI shared by the XDP program and the userspace loader.
//!
//! The types in this crate are the *single* definition used by both sides:
//! `probe-ebpf` writes them into maps/ring buffers and `probe` reads them back.
//! Keep them `#[repr(C)]`, `Copy` and free of pointers.
//!
//! # ABI compatibility policy
//!
//! This stage intentionally has **no event version field and no version
//! constant**.  The eBPF object is embedded into `probe` at build time
//! (`include_bytes_aligned!`), so the object and the loader always come from the
//! same build.  Any layout change is therefore a breaking change: rebuild the
//! whole workspace, and never run an old `probe` binary against a newly built
//! object.  A version field is only worth adding once the object has to be
//! distributed independently of its loader; at that point start the field at 0.
//!
//! Userspace defences that remain: ring-buffer records must be *exactly*
//! `size_of::<SampleEvent>()` long, and `family` must be 4 or 6.  Window
//! ownership is re-checked in userspace with the same `window_ns` that was
//! written to `CONFIG`.
#![no_std]

// Unit tests need `std::fs` for the frame fixtures; the library itself stays
// `no_std` and the data path never sees this import.
#[cfg(test)]
extern crate std;

pub mod flow;
pub mod fragment;
pub mod parse;

/// [`SampleEvent::family`] value for IPv4 records.
pub const FAMILY_IPV4: u8 = 4;

/// [`SampleEvent::family`] value for IPv6 records.
pub const FAMILY_IPV6: u8 = 6;

/// `CONFIG.version`; identifies the `ProbeConfig` layout to the data path.
///
/// Version 2 added `config_generation`; version 3 uses the tail for fragments.
pub const CONFIG_VERSION: u32 = 3;

/// Direction value used by the aggregation key; Train 0 only observes ingress.
pub const DIRECTION_INGRESS: u8 = 1;

/// `action` value for a passed packet.
pub const ACTION_PASS: u8 = 0;

/// `action` value for a blocked packet (reserved for E6; unused in Train 0).
pub const ACTION_BLOCK: u8 = 1;

/// `STATS[STATS_PACKETS_TOTAL]`: parsed packets seen (all CPUs summed).
pub const STATS_PACKETS_TOTAL: u32 = 0;
/// `STATS[STATS_AGG_OVERFLOW]`: `AGG` inserts that failed (map full/OOM).
pub const STATS_AGG_OVERFLOW: u32 = 1;
/// `STATS[STATS_SAMPLE_FAILED]`: sample ring reservations that failed.
pub const STATS_SAMPLE_FAILED: u32 = 2;
/// `STATS[STATS_CONFIG_MISSING]`: packets using the fallback config.
pub const STATS_CONFIG_MISSING: u32 = 3;
/// First IPv4/IPv6 fragment observed by the parser.
pub const STATS_FRAG_FIRST: u32 = 4;
/// Non-first fragments resolved by a fresh cache entry.
pub const STATS_FRAG_HIT: u32 = 5;
/// Non-first fragments without a fresh cache entry.
pub const STATS_FRAG_MISS: u32 = 6;
/// Unresolved fragments dropped by the E6-c policy stage.
pub const STATS_FRAG_DROP_UNRESOLVED: u32 = 7;
/// First observation of a flow whose key was absent.
pub const STATS_FLOW_FIRST: u32 = 8;
/// Observation of a flow within its idle TTL.
pub const STATS_FLOW_REPEAT: u32 = 9;
/// First observation after the idle TTL of a resident flow.
pub const STATS_FLOW_EXPIRED: u32 = 10;
/// Passed IP packet without a reliable TCP/UDP tuple.
pub const STATS_FLOW_UNKNOWN: u32 = 11;
/// Eligible observation lost to a map error or contention.
pub const STATS_FLOW_UPDATE_FAILED: u32 = 12;
/// Successful first observations that replaced an occupied slot.
pub const STATS_FLOW_REPLACED: u32 = 13;
/// Number of slots in the `STATS` per-CPU array.
pub const STATS_LEN: u32 = 14;

/// Kernel fallback window when `CONFIG` is missing or `window_ns == 0`.
pub const DEFAULT_WINDOW_NS: u64 = 10_000_000_000;

/// Capacity of [`RuleTable::rules`]; the control-plane contract currently caps
/// loaded rules at 20, which leaves ABI headroom for a future limit bump.
pub const RULE_CAP: usize = 32;

/// Maximum number of destination ports in one [`RuleEntry`].
pub const MAX_RULE_PORTS: usize = 8;

/// [`Decision::reason`] when no rule matched.
pub const REASON_NONE: u32 = 0;

/// [`Decision::reason`] when a rule matched; `rule_id` is then non-zero.
pub const REASON_RULE_MATCH: u32 = 1;

/// `MatchFields.flags` bit set for first and non-first fragments.
pub const MATCH_FLAG_FRAGMENT: u8 = 1 << 0;
/// `MatchFields.flags` bit set while a non-first fragment still lacks cached
/// L4 fields. Cleared on a cache hit.
pub const MATCH_FLAG_UNRESOLVED: u8 = 1 << 1;

/// One first-packet sample, written by eBPF on the first packet of a key in a
/// window on each CPU.  Userspace deduplicates by `(window_id, AggKey)` and
/// keeps the record with the smallest `ts_ns`.
///
/// The record is exactly 64 bytes.  Type ABI: no version field, see the crate
/// docs.  `ts_ns` is a single `bpf_ktime_get_ns()` value used both to derive
/// `window_id` and as the source of `first_seen`/`last_seen`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SampleEvent {
    /// `bpf_ktime_get_ns()` timestamp (CLOCK_MONOTONIC, nanoseconds).
    pub ts_ns: u64,
    /// `ts_ns / window_ns`, computed in the data path with `CONFIG.window_ns`.
    pub window_id: u64,
    /// Source address, raw network-order bytes; zero-padded for IPv4.
    pub src_addr: [u8; 16],
    /// Destination address, raw network-order bytes; zero-padded for IPv4.
    pub dst_addr: [u8; 16],
    /// L4 source port, network byte order; `0` for ICMP/ICMPv6.
    pub src_port: u16,
    /// L4 destination port, network byte order; `0` for ICMP/ICMPv6.
    pub dst_port: u16,
    /// IPv4 protocol / IPv6 base-header Next Header.
    pub protocol: u8,
    /// [`FAMILY_IPV4`] or [`FAMILY_IPV6`].
    pub family: u8,
    /// [`ACTION_PASS`] in Train 0 (E6 hook reserved).
    pub action: u8,
    /// Reason code (0 in Train 0; E6 hook reserved).
    pub reason: u8,
    /// Rule id (0 in Train 0; E6 hook reserved).
    pub rule_id: u32,
    /// Always 0.
    pub reserved: u32,
}

/// Per-CPU aggregation key.  Exactly 56 bytes.
///
/// `rule_id` is placed directly after `window_id` so that the following byte
/// fields and the 16-byte arrays stay naturally aligned; the explicit
/// `pad: [u8; 5]` then brings the record to exactly 56 bytes.  (The same field
/// set in "logical" order would insert 2 bytes before `rule_id` and round to
/// 64 bytes.)  Every field, including the padding, is initialised explicitly:
/// uninitialised padding would split one logical key into several map entries.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(feature = "user", derive(PartialEq, Eq, Hash))]
pub struct AggKey {
    /// Window index (`ts_ns / window_ns`).
    pub window_id: u64,
    /// Rule id (0 in Train 0; E6 hook reserved).
    pub rule_id: u32,
    /// [`DIRECTION_INGRESS`].
    pub direction: u8,
    /// [`FAMILY_IPV4`] or [`FAMILY_IPV6`].
    pub family: u8,
    /// Masked source prefix; raw network-order bytes, left-aligned for IPv4.
    pub src_prefix: [u8; 16],
    /// Destination address; raw network-order bytes, left-aligned for IPv4.
    pub dst_addr: [u8; 16],
    /// L4 destination port; 0 for ICMP/ICMPv6.
    pub dst_port: u16,
    /// IPv4 protocol / IPv6 base-header Next Header.
    pub protocol: u8,
    /// [`ACTION_PASS`] in Train 0.
    pub action: u8,
    /// Reason code (0 in Train 0).
    pub reason: u8,
    /// Explicit padding, always 0.
    pub pad: [u8; 5],
}

/// Per-CPU aggregation value.  Exactly 32 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AggValue {
    /// Packets for this key/window on this CPU.
    pub count: u64,
    /// Smallest `ts_ns` among those packets.
    pub first_seen: u64,
    /// Largest `ts_ns` among those packets.
    pub last_seen: u64,
    /// A sample reservation failed for this key on this CPU.
    pub sample_dropped: u8,
    /// Reserved for the pass-ring backpressure path (unused in Train 0).
    pub degraded: u8,
    /// Explicit padding, always 0.
    pub pad: [u8; 6],
}

/// Data-path configuration written by userspace *before* attach.  Exactly 32
/// bytes.  Userspace must use the same `window_ns` it wrote here, never a
/// second local constant.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ProbeConfig {
    /// [`CONFIG_VERSION`].
    pub version: u32,
    /// Generation of the per-generation tables (today only [`RuleTable`]).
    ///
    /// `0` means "no per-generation configuration" and tells the data path not
    /// to read the rule table at all.  A non-zero value must equal
    /// [`RuleTable::generation`] before that table is used; the double-buffered
    /// map slot is `config_generation & 1`.  The field sits in the old 4..8
    /// padding hole, so every other offset is unchanged.
    pub config_generation: u32,
    /// Window width in nanoseconds; 0 makes the kernel fall back to
    /// [`DEFAULT_WINDOW_NS`] and increment `STATS_CONFIG_MISSING`.
    pub window_ns: u64,
    /// Grace period after window end in nanoseconds (userspace scan only).
    pub grace_ns: u64,
    /// Source prefix length for IPv4, 0..=32.
    pub ipv4_prefix_len: u8,
    /// Source prefix length for IPv6, 0..=128.
    pub ipv6_prefix_len: u8,
    /// Action for traffic not matching a rule (0 = pass in Train 0).
    pub default_action: u8,
    /// Unresolved fragment policy, 0 = drop, 1 = continue without port rules.
    pub frag_policy: u8,
    /// Fragment cache lifetime in milliseconds, measured from the first fragment.
    pub frag_ttl_ms: u32,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            version: 0,
            config_generation: 0,
            window_ns: 0,
            grace_ns: 0,
            ipv4_prefix_len: 0,
            ipv6_prefix_len: 0,
            default_action: ACTION_PASS,
            frag_policy: fragment::FRAG_POLICY_DROP,
            frag_ttl_ms: fragment::DEFAULT_FRAG_TTL_MS,
        }
    }
}

/// One rule of the frozen E6 rule-execution ABI.  Exactly 72 bytes.
///
/// The layout is shared by the data path and the L0 tests.  Empty slots in
/// [`RuleTable::rules`] are all zero, so a `rule_index` of 0 marks an unused
/// entry (valid indexes are 1-based).  [`evaluate`] ignores `priority`,
/// `state_mask` and `pad`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuleEntry {
    /// 1-based rule identity copied to `AggKey.rule_id` / `SampleEvent.rule_id`;
    /// 0 marks an empty slot.
    pub rule_index: u32,
    /// 1..=1000; diagnostic only.  Matching follows the array order (the table
    /// is loaded in ascending priority), never this field.
    pub priority: u32,
    /// Number of valid entries in [`RuleEntry::dst_ports`], 0..=`MAX_RULE_PORTS`.
    pub dst_port_count: u8,
    /// Prefix length for [`RuleEntry::src_prefix`], 0..=32/128; only used when
    /// `has_src_prefix == 1`.
    pub src_prefix_len: u8,
    /// Address family of [`RuleEntry::src_prefix`] (4 or 6).  Unrelated to
    /// [`RuleEntry::family`], which is the packet predicate.
    pub src_family: u8,
    /// Address family of [`RuleEntry::dst_addr`] (4 or 6); only used when
    /// `has_dst == 1`.
    pub dst_family: u8,
    /// [`ACTION_PASS`] or [`ACTION_BLOCK`].
    pub action: u8,
    /// 0 = any source, 1 = match [`RuleEntry::src_prefix`].
    pub has_src_prefix: u8,
    /// 0 = any destination, 1 = match [`RuleEntry::dst_addr`].
    pub has_dst: u8,
    /// Reserved state bitmask for later stateful policies: E6-a always writes
    /// 0 and [`evaluate`] ignores it.
    pub state_mask: u8,
    /// Masked source prefix, network order; IPv4 left-aligned, zero-padded.
    pub src_prefix: [u8; 16],
    /// Destination address, network order; IPv4 left-aligned, zero-padded.
    pub dst_addr: [u8; 16],
    /// Destination ports, network order; `[dst_port_count..]` must be 0.
    pub dst_ports: [u16; MAX_RULE_PORTS],
    /// Packet address family predicate: 0 = any, 4 or 6 = exact match.
    pub family: u8,
    /// IANA protocol predicate: 0 = any, otherwise exact match.
    pub protocol: u8,
    /// Reserved, always 0.
    pub pad: [u8; 6],
}

/// Double-buffered rule table published by userspace.  Exactly 2312 bytes.
///
/// Userspace writes a slot and reads it back before publishing the matching
/// `ProbeConfig.config_generation`; the data path only uses a table whose
/// `generation` equals that field.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RuleTable {
    /// Generation this table belongs to; must equal
    /// `ProbeConfig.config_generation`.
    pub generation: u32,
    /// Number of valid leading [`RuleTable::rules`] entries, 0..=20; the data
    /// path clamps it to [`RULE_CAP`].
    pub count: u32,
    /// Rules in ascending priority order; unused slots are all zero.
    pub rules: [RuleEntry; RULE_CAP],
}

/// Packet fields consumed by [`evaluate`].  E6-a feeds the **raw** packet
/// addresses, never the masked `AggKey.src_prefix`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchFields {
    /// Raw source address, network order; IPv4 left-aligned, zero-padded.
    pub src: [u8; 16],
    /// Raw destination address, network order; IPv4 left-aligned, zero-padded.
    pub dst: [u8; 16],
    /// L4 destination port, network order; 0 for ICMP/ICMPv6 and unresolved
    /// fragments.
    pub dst_port: u16,
    /// [`FAMILY_IPV4`] or [`FAMILY_IPV6`].
    pub family: u8,
    /// IANA protocol number (inner protocol for resolved IPv6 fragments).
    pub protocol: u8,
    /// Fragment metadata flags. Bit 0 marks a fragment and bit 1 marks an
    /// unresolved non-first fragment.
    pub flags: u8,
    /// Explicit padding, always 0.
    pub pad: u8,
}

/// Outcome of [`evaluate`]; the data path copies the fields into
/// `AggKey`/`SampleEvent` (the reason is widened explicitly, never truncated).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// [`ACTION_PASS`] or [`ACTION_BLOCK`].
    pub action: u8,
    /// Matched rule identity, 0 when no rule matched.
    pub rule_id: u32,
    /// [`REASON_NONE`] or [`REASON_RULE_MATCH`].
    pub reason: u32,
}

/// Evaluates `rules[..n]` against one packet and returns the first match.
///
/// The order is significant: the table is loaded in ascending `priority`, so
/// "first match wins" is the priority order.  The function reads only the match
/// predicates; `priority`, `state_mask` and `pad` never influence the result.
/// Entries with `rule_index == 0` are empty slots and are skipped.
///
/// With no usable rule the result is
/// `(default_action, rule_id = 0, reason = REASON_NONE)`.  This is a pure
/// function: no I/O, no allocation and no panics.  Callers bound `n` by
/// [`RULE_CAP`] so the loop bound stays verifier-provable.
pub fn evaluate(
    rules: &[RuleEntry],
    n: usize,
    fields: &MatchFields,
    default_action: u8,
) -> Decision {
    let mut decision = Decision {
        action: default_action,
        rule_id: 0,
        reason: REASON_NONE,
    };

    // `limit <= rules.len()`, so indexing below never panics even when a caller
    // passes an oversized `n`.
    //
    // The loop is written as an explicit index loop instead of
    // `rules.iter().take(limit)`: with `take` the optimizer speculates the first
    // field load of the element one past the end of a constant-length slice, and
    // the BPF verifier then rejects the program with
    // "invalid access to map value, value_size=2312 off=2312 size=4" (observed
    // with `n == RULE_CAP`).  An index loop keeps the load behind the bound
    // check, which is also what keeps the loop verifier-friendly.
    let limit = if n < rules.len() { n } else { rules.len() };
    let mut i = 0;
    while i < limit {
        let rule = &rules[i];
        if rule.rule_index != 0 && rule_matches(rule, fields) {
            decision.action = rule.action;
            decision.rule_id = rule.rule_index;
            decision.reason = REASON_RULE_MATCH;
            break;
        }
        i += 1;
    }

    decision
}

/// Per-field predicates of the E6-a matching semantics.
///
/// Family and protocol are exact-or-any.  Prefix and destination matches are
/// gated on the packet family so that an IPv4 value can never match an IPv6
/// address that happens to share its leading bytes.
fn rule_matches(rule: &RuleEntry, fields: &MatchFields) -> bool {
    if rule.family != 0 && rule.family != fields.family {
        return false;
    }
    if rule.protocol != 0 && rule.protocol != fields.protocol {
        return false;
    }
    if rule.has_src_prefix != 0 {
        if fields.family != rule.src_family {
            return false;
        }
        if mask_src_prefix(&fields.src, rule.src_prefix_len) != rule.src_prefix {
            return false;
        }
    }
    if rule.has_dst != 0 {
        if fields.family != rule.dst_family {
            return false;
        }
        if fields.dst != rule.dst_addr {
            return false;
        }
    }
    if rule.dst_port_count != 0 {
        if fields.flags & MATCH_FLAG_UNRESOLVED != 0 {
            return false;
        }
        // A corrupt table must not fault the data path: clamp the count to the
        // ABI maximum instead of trusting the byte.
        let count = core::cmp::min(rule.dst_port_count as usize, MAX_RULE_PORTS);
        let mut matched = false;
        for port in rule.dst_ports.iter().take(count) {
            if *port == fields.dst_port {
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

/// Masks a raw network-order address down to `prefix_len` bits.
///
/// IPv4 addresses are left-aligned with the remaining bytes zero, so the same
/// routine works for both families: a /24 zeroes bytes 3..16, a /0 zeroes
/// everything, and a /128 keeps all 16 bytes.  Out-of-range lengths are clamped
/// instead of panicking; the data path must never fault.
#[inline(always)]
pub fn mask_src_prefix(addr: &[u8; 16], prefix_len: u8) -> [u8; 16] {
    let mut out = [0u8; 16];
    mask_src_prefix_into(addr, prefix_len, &mut out);
    out
}

/// In-place form of [`mask_src_prefix`], byte-for-byte equivalent.
///
/// The eBPF data path is at the 512-byte BPF stack frame limit, and assigning
/// the returned `[u8; 16]` into a struct field keeps a second 16-byte temporary
/// alive; callers that already own the destination write straight into it.
#[cfg_attr(target_arch = "bpf", inline(never))]
pub fn mask_src_prefix_into(addr: &[u8; 16], prefix_len: u8, out: &mut [u8; 16]) {
    // Operate in network bit order. Splitting at 64 bits keeps the shifts
    // native to BPF and bounds the number of verifier branches.
    let [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] = *addr;
    let high = u64::from_be_bytes([a, b, c, d, e, f, g, h]);
    let low = u64::from_be_bytes([i, j, k, l, m, n, o, p]);
    let (high, low) = match prefix_len {
        0 => (0, 0),
        1..=63 => (high & (u64::MAX << (64 - prefix_len)), 0),
        64 => (high, 0),
        65..=127 => (high, low & (u64::MAX << (128 - prefix_len))),
        _ => (high, low),
    };
    out[..8].copy_from_slice(&high.to_be_bytes());
    out[8..].copy_from_slice(&low.to_be_bytes());
}

impl AggKey {
    /// Rebuilds the aggregation key of a sample so userspace can deduplicate
    /// records by exactly the same key the kernel used.
    pub fn from_sample(sample: &SampleEvent, config: &ProbeConfig) -> Self {
        let prefix_len = match sample.family {
            FAMILY_IPV4 => config.ipv4_prefix_len,
            FAMILY_IPV6 => config.ipv6_prefix_len,
            _ => 128,
        };
        Self {
            window_id: sample.window_id,
            rule_id: sample.rule_id,
            direction: DIRECTION_INGRESS,
            family: sample.family,
            src_prefix: mask_src_prefix(&sample.src_addr, prefix_len),
            dst_addr: sample.dst_addr,
            dst_port: sample.dst_port,
            protocol: sample.protocol,
            action: sample.action,
            reason: sample.reason,
            pad: [0; 5],
        }
    }
}

/// `aya::Pod` promises that the type is plain old data and can be copied from
/// map memory as-is.  Only implemented for the userspace build where `aya` is
/// available; the eBPF side uses the same definitions by construction.
// SAFETY: the four types are `#[repr(C)]`, `Copy`, pointer-free and contain
// only integer/byte-array fields, so any bit pattern is a valid value and a
// byte copy from map memory is a valid `T`.  Layout is locked by the tests
// below; the same definitions are used by the eBPF side.
#[cfg(feature = "user")]
unsafe impl aya::Pod for SampleEvent {}
#[cfg(feature = "user")]
unsafe impl aya::Pod for AggKey {}
#[cfg(feature = "user")]
unsafe impl aya::Pod for AggValue {}
#[cfg(feature = "user")]
unsafe impl aya::Pod for ProbeConfig {}
// The rule table is a map value in the linked ABI from PR2 on (userspace opens
// it as `Array::<_, RuleTable>`), so it carries the same promise: `#[repr(C)]`,
// `Copy`, pointer-free, integer/byte-array fields only.
#[cfg(feature = "user")]
unsafe impl aya::Pod for RuleTable {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_event_layout_is_pinned() {
        assert_eq!(core::mem::size_of::<SampleEvent>(), 64);
        assert_eq!(core::mem::align_of::<SampleEvent>(), 8);

        assert_eq!(core::mem::offset_of!(SampleEvent, ts_ns), 0);
        assert_eq!(core::mem::offset_of!(SampleEvent, window_id), 8);
        assert_eq!(core::mem::offset_of!(SampleEvent, src_addr), 16);
        assert_eq!(core::mem::offset_of!(SampleEvent, dst_addr), 32);
        assert_eq!(core::mem::offset_of!(SampleEvent, src_port), 48);
        assert_eq!(core::mem::offset_of!(SampleEvent, dst_port), 50);
        assert_eq!(core::mem::offset_of!(SampleEvent, protocol), 52);
        assert_eq!(core::mem::offset_of!(SampleEvent, family), 53);
        assert_eq!(core::mem::offset_of!(SampleEvent, action), 54);
        assert_eq!(core::mem::offset_of!(SampleEvent, reason), 55);
        assert_eq!(core::mem::offset_of!(SampleEvent, rule_id), 56);
        assert_eq!(core::mem::offset_of!(SampleEvent, reserved), 60);
    }

    #[test]
    fn agg_key_layout_is_pinned() {
        assert_eq!(core::mem::size_of::<AggKey>(), 56);
        assert_eq!(core::mem::align_of::<AggKey>(), 8);

        assert_eq!(core::mem::offset_of!(AggKey, window_id), 0);
        assert_eq!(core::mem::offset_of!(AggKey, rule_id), 8);
        assert_eq!(core::mem::offset_of!(AggKey, direction), 12);
        assert_eq!(core::mem::offset_of!(AggKey, family), 13);
        assert_eq!(core::mem::offset_of!(AggKey, src_prefix), 14);
        assert_eq!(core::mem::offset_of!(AggKey, dst_addr), 30);
        assert_eq!(core::mem::offset_of!(AggKey, dst_port), 46);
        assert_eq!(core::mem::offset_of!(AggKey, protocol), 48);
        assert_eq!(core::mem::offset_of!(AggKey, action), 49);
        assert_eq!(core::mem::offset_of!(AggKey, reason), 50);
        assert_eq!(core::mem::offset_of!(AggKey, pad), 51);
    }

    #[test]
    fn agg_value_and_config_layouts_are_pinned() {
        assert_eq!(core::mem::size_of::<AggValue>(), 32);
        assert_eq!(core::mem::offset_of!(AggValue, count), 0);
        assert_eq!(core::mem::offset_of!(AggValue, first_seen), 8);
        assert_eq!(core::mem::offset_of!(AggValue, last_seen), 16);
        assert_eq!(core::mem::offset_of!(AggValue, sample_dropped), 24);
        assert_eq!(core::mem::offset_of!(AggValue, degraded), 25);
        assert_eq!(core::mem::offset_of!(AggValue, pad), 26);

        assert_eq!(core::mem::size_of::<ProbeConfig>(), 32);
        assert_eq!(core::mem::offset_of!(ProbeConfig, version), 0);
        assert_eq!(core::mem::offset_of!(ProbeConfig, config_generation), 4);
        assert_eq!(core::mem::offset_of!(ProbeConfig, window_ns), 8);
        assert_eq!(core::mem::offset_of!(ProbeConfig, grace_ns), 16);
        assert_eq!(core::mem::offset_of!(ProbeConfig, ipv4_prefix_len), 24);
        assert_eq!(core::mem::offset_of!(ProbeConfig, ipv6_prefix_len), 25);
        assert_eq!(core::mem::offset_of!(ProbeConfig, default_action), 26);
        assert_eq!(core::mem::offset_of!(ProbeConfig, frag_policy), 27);
        assert_eq!(core::mem::offset_of!(ProbeConfig, frag_ttl_ms), 28);
    }

    #[test]
    fn stats_indices_are_pinned() {
        assert_eq!(STATS_PACKETS_TOTAL, 0);
        assert_eq!(STATS_AGG_OVERFLOW, 1);
        assert_eq!(STATS_SAMPLE_FAILED, 2);
        assert_eq!(STATS_CONFIG_MISSING, 3);
        assert_eq!(STATS_FRAG_FIRST, 4);
        assert_eq!(STATS_FRAG_HIT, 5);
        assert_eq!(STATS_FRAG_MISS, 6);
        assert_eq!(STATS_FRAG_DROP_UNRESOLVED, 7);
        assert_eq!(STATS_FLOW_FIRST, 8);
        assert_eq!(STATS_FLOW_REPEAT, 9);
        assert_eq!(STATS_FLOW_EXPIRED, 10);
        assert_eq!(STATS_FLOW_UNKNOWN, 11);
        assert_eq!(STATS_FLOW_UPDATE_FAILED, 12);
        assert_eq!(STATS_FLOW_REPLACED, 13);
        assert_eq!(STATS_LEN, 14);
    }

    #[test]
    fn prefix_mask_handles_boundaries_without_panic() {
        let mut addr = [0u8; 16];
        addr[..4].copy_from_slice(&[10, 99, 0, 2]);

        assert_eq!(mask_src_prefix(&addr, 0), [0u8; 16]);
        let mut expected = [0u8; 16];
        expected[..3].copy_from_slice(&[10, 99, 0]);
        assert_eq!(mask_src_prefix(&addr, 24), expected);
        assert_eq!(mask_src_prefix(&addr, 32)[..4], [10, 99, 0, 2]);
        assert_eq!(mask_src_prefix(&addr, 33), {
            let mut all = [0u8; 16];
            all[..4].copy_from_slice(&[10, 99, 0, 2]);
            all
        });

        let mut mask25 = [0u8; 16];
        mask25[..3].copy_from_slice(&[10, 99, 0]);
        assert_eq!(mask_src_prefix(&addr, 25), mask25);

        let v6: [u8; 16] = [0xfd, 0x00, 0x00, 0x99, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        let mut expected64 = [0u8; 16];
        expected64[..8].copy_from_slice(&v6[..8]);
        assert_eq!(mask_src_prefix(&v6, 64), expected64);
        assert_eq!(mask_src_prefix(&v6, 128), v6);
        assert_eq!(mask_src_prefix(&v6, 0), [0u8; 16]);
        assert_eq!(mask_src_prefix(&v6, 255), v6);
    }

    /// Deterministic address scan: masking must be idempotent and must keep
    /// exactly the bits inside the prefix.
    ///
    /// A small LCG is used instead of `proptest` on purpose: S3 does not add
    /// dev-dependencies, and the sweep below covers the same invariant space
    /// (see `verification/REPORT-parser.md`).
    #[test]
    fn u_prefix_01_mask_is_idempotent_and_keeps_prefix_bits() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..512 {
            let mut addr = [0u8; 16];
            for byte in addr.iter_mut() {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *byte = (state >> 33) as u8;
            }

            for prefix in 0..=128u8 {
                let masked = mask_src_prefix(&addr, prefix);
                assert_eq!(
                    mask_src_prefix(&masked, prefix),
                    masked,
                    "masking /{prefix} twice changed the result"
                );

                let bits = prefix as usize;
                for i in 0..16 {
                    let base = i * 8;
                    if base + 8 <= bits {
                        assert_eq!(
                            masked[i], addr[i],
                            "/{prefix}: byte {i} is inside the prefix"
                        );
                    } else if base >= bits {
                        assert_eq!(masked[i], 0, "/{prefix}: byte {i} is past the prefix");
                    } else {
                        let keep = bits - base;
                        let keep_mask = 0xffu8 << (8 - keep);
                        assert_eq!(
                            masked[i],
                            addr[i] & keep_mask,
                            "/{prefix}: byte {i} partial"
                        );
                        assert_eq!(masked[i] & !keep_mask, 0, "/{prefix}: byte {i} host bits");
                    }
                }
            }
        }
    }

    /// Family boundaries: IPv4 lives in the first four bytes, IPv6 uses all
    /// sixteen, and out-of-range lengths clamp instead of panicking.
    #[test]
    fn u_prefix_02_family_boundaries_stay_aligned() {
        let mut v4 = [0u8; 16];
        v4[..4].copy_from_slice(&[10, 99, 0, 2]);

        let host32 = mask_src_prefix(&v4, 32);
        assert_eq!(host32[..4], [10, 99, 0, 2]);
        assert_eq!(
            host32[4..],
            [0u8; 12],
            "IPv4 /32 must not leak into bytes 4..16"
        );

        assert_eq!(mask_src_prefix(&v4, 0), [0u8; 16]);

        // One bit of the first byte survives at /1; the rest is zeroed.
        let mut top_bit = [0u8; 16];
        top_bit[0] = 0x80;
        assert_eq!(mask_src_prefix(&top_bit, 1), top_bit);
        top_bit[0] = 0x7f;
        assert_eq!(mask_src_prefix(&top_bit, 1), [0u8; 16]);

        let v6: [u8; 16] = [0xfd, 0x00, 0x00, 0x99, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        assert_eq!(mask_src_prefix(&v6, 128), v6);
        assert_eq!(mask_src_prefix(&v6, 255), v6, "lengths above 128 clamp");
        assert_eq!(mask_src_prefix(&v6, 0), [0u8; 16]);

        // /33 is past the IPv4 address but still legal: the address bytes stay
        // intact and everything after them is already zero.
        assert_eq!(mask_src_prefix(&v4, 33)[..4], [10, 99, 0, 2]);
    }

    #[test]
    fn sample_key_uses_prefix_and_keeps_ports() {
        let mut sample = SampleEvent {
            ts_ns: 42,
            window_id: 7,
            src_addr: [0; 16],
            dst_addr: [0; 16],
            src_port: 0x1234,
            dst_port: 0x0050,
            protocol: 6,
            family: FAMILY_IPV4,
            action: ACTION_PASS,
            reason: 0,
            rule_id: 0,
            reserved: 0,
        };
        sample.src_addr[..4].copy_from_slice(&[10, 99, 0, 2]);
        sample.dst_addr[..4].copy_from_slice(&[10, 99, 0, 1]);

        let config = ProbeConfig {
            version: CONFIG_VERSION,
            config_generation: 0,
            window_ns: 1_000,
            grace_ns: 100,
            ipv4_prefix_len: 24,
            ipv6_prefix_len: 64,
            default_action: ACTION_PASS,
            ..ProbeConfig::default()
        };
        let key = AggKey::from_sample(&sample, &config);
        assert_eq!(key.window_id, 7);
        assert_eq!(key.family, FAMILY_IPV4);
        assert_eq!(key.src_prefix[..4], [10, 99, 0, 0]);
        assert_eq!(key.dst_addr[..4], [10, 99, 0, 1]);
        assert_eq!(key.dst_port, 0x0050);
        assert_eq!(key.protocol, 6);
        assert_eq!(key.pad, [0; 5]);
    }

    // ---- E6-a frozen ABI and evaluate() tests (PR1) -----------------------

    #[test]
    fn u_abi_07_rule_abi_layout_is_pinned() {
        assert_eq!(core::mem::size_of::<ProbeConfig>(), 32);
        assert_eq!(core::mem::align_of::<ProbeConfig>(), 8);
        assert_eq!(core::mem::offset_of!(ProbeConfig, version), 0);
        assert_eq!(core::mem::offset_of!(ProbeConfig, config_generation), 4);
        assert_eq!(core::mem::offset_of!(ProbeConfig, window_ns), 8);
        assert_eq!(core::mem::offset_of!(ProbeConfig, grace_ns), 16);
        assert_eq!(core::mem::offset_of!(ProbeConfig, ipv4_prefix_len), 24);
        assert_eq!(core::mem::offset_of!(ProbeConfig, ipv6_prefix_len), 25);
        assert_eq!(core::mem::offset_of!(ProbeConfig, default_action), 26);
        assert_eq!(core::mem::offset_of!(ProbeConfig, frag_policy), 27);
        assert_eq!(core::mem::offset_of!(ProbeConfig, frag_ttl_ms), 28);

        assert_eq!(core::mem::size_of::<RuleEntry>(), 72);
        assert_eq!(core::mem::align_of::<RuleEntry>(), 4);
        assert_eq!(core::mem::offset_of!(RuleEntry, rule_index), 0);
        assert_eq!(core::mem::offset_of!(RuleEntry, priority), 4);
        assert_eq!(core::mem::offset_of!(RuleEntry, dst_port_count), 8);
        assert_eq!(core::mem::offset_of!(RuleEntry, src_prefix_len), 9);
        assert_eq!(core::mem::offset_of!(RuleEntry, src_family), 10);
        assert_eq!(core::mem::offset_of!(RuleEntry, dst_family), 11);
        assert_eq!(core::mem::offset_of!(RuleEntry, action), 12);
        assert_eq!(core::mem::offset_of!(RuleEntry, has_src_prefix), 13);
        assert_eq!(core::mem::offset_of!(RuleEntry, has_dst), 14);
        assert_eq!(core::mem::offset_of!(RuleEntry, state_mask), 15);
        assert_eq!(core::mem::offset_of!(RuleEntry, src_prefix), 16);
        assert_eq!(core::mem::offset_of!(RuleEntry, dst_addr), 32);
        assert_eq!(core::mem::offset_of!(RuleEntry, dst_ports), 48);
        assert_eq!(core::mem::offset_of!(RuleEntry, family), 64);
        assert_eq!(core::mem::offset_of!(RuleEntry, protocol), 65);
        assert_eq!(core::mem::offset_of!(RuleEntry, pad), 66);

        assert_eq!(core::mem::size_of::<RuleTable>(), 2312);
        assert_eq!(core::mem::align_of::<RuleTable>(), 4);
        assert_eq!(core::mem::offset_of!(RuleTable, generation), 0);
        assert_eq!(core::mem::offset_of!(RuleTable, count), 4);
        assert_eq!(core::mem::offset_of!(RuleTable, rules), 8);

        // An empty slot is all zeros and is identified by `rule_index == 0`.
        // The literal spells out every field so a newly added field cannot be
        // forgotten here.
        let empty = RuleEntry {
            rule_index: 0,
            priority: 0,
            dst_port_count: 0,
            src_prefix_len: 0,
            src_family: 0,
            dst_family: 0,
            action: 0,
            has_src_prefix: 0,
            has_dst: 0,
            state_mask: 0,
            src_prefix: [0; 16],
            dst_addr: [0; 16],
            dst_ports: [0; MAX_RULE_PORTS],
            family: 0,
            protocol: 0,
            pad: [0; 6],
        };
        assert_eq!(empty.rule_index, 0);
        assert_eq!(RuleEntry::default(), empty);
        let table = RuleTable::default();
        assert_eq!(table.generation, 0);
        assert_eq!(table.count, 0);
        assert_eq!(table.rules.len(), RULE_CAP);
        assert!(table.rules.iter().all(|slot| *slot == empty));
    }

    #[test]
    fn u_abi_08_rule_constants_are_pinned() {
        assert_eq!(CONFIG_VERSION, 3);
        assert_eq!(RULE_CAP, 32);
        assert_eq!(MAX_RULE_PORTS, 8);
        assert_eq!(REASON_NONE, 0);
        assert_eq!(REASON_RULE_MATCH, 1);
        assert_eq!(ACTION_PASS, 0);
        assert_eq!(ACTION_BLOCK, 1);
    }

    fn any_rule(rule_index: u32, action: u8) -> RuleEntry {
        RuleEntry {
            rule_index,
            action,
            ..RuleEntry::default()
        }
    }

    fn family_rule(rule_index: u32, family: u8, action: u8) -> RuleEntry {
        RuleEntry {
            rule_index,
            family,
            action,
            ..RuleEntry::default()
        }
    }

    fn protocol_rule(rule_index: u32, protocol: u8, action: u8) -> RuleEntry {
        RuleEntry {
            rule_index,
            protocol,
            action,
            ..RuleEntry::default()
        }
    }

    fn priority_rule(rule_index: u32, priority: u32, action: u8) -> RuleEntry {
        RuleEntry {
            rule_index,
            priority,
            action,
            ..RuleEntry::default()
        }
    }

    fn ipv4(octets: [u8; 4]) -> [u8; 16] {
        let mut addr = [0u8; 16];
        addr[..4].copy_from_slice(&octets);
        addr
    }

    fn ipv6(last: u8) -> [u8; 16] {
        let mut addr = [0u8; 16];
        addr[0] = 0xfd;
        addr[15] = last;
        addr
    }

    fn match_fields(
        family: u8,
        src: [u8; 16],
        dst: [u8; 16],
        dst_port: u16,
        protocol: u8,
    ) -> MatchFields {
        MatchFields {
            src,
            dst,
            dst_port,
            family,
            protocol,
            flags: 0,
            pad: 0,
        }
    }

    fn ipv4_fields(src: [u8; 4], dst: [u8; 4], dst_port: u16, protocol: u8) -> MatchFields {
        match_fields(FAMILY_IPV4, ipv4(src), ipv4(dst), dst_port, protocol)
    }

    fn src_prefix_rule(
        rule_index: u32,
        family: u8,
        prefix_len: u8,
        prefix: &[u8; 16],
        action: u8,
    ) -> RuleEntry {
        RuleEntry {
            rule_index,
            action,
            has_src_prefix: 1,
            src_family: family,
            src_prefix_len: prefix_len,
            src_prefix: mask_src_prefix(prefix, prefix_len),
            ..RuleEntry::default()
        }
    }

    fn dst_rule(rule_index: u32, family: u8, dst: [u8; 16], action: u8) -> RuleEntry {
        RuleEntry {
            rule_index,
            action,
            has_dst: 1,
            dst_family: family,
            dst_addr: dst,
            ..RuleEntry::default()
        }
    }

    fn port_rule(rule_index: u32, ports: &[u16], action: u8) -> RuleEntry {
        let mut dst_ports = [0u16; MAX_RULE_PORTS];
        for (slot, port) in dst_ports.iter_mut().zip(ports.iter()) {
            *slot = *port;
        }
        RuleEntry {
            rule_index,
            action,
            dst_port_count: ports.len() as u8,
            dst_ports,
            ..RuleEntry::default()
        }
    }

    fn triple(decision: Decision) -> (u8, u32, u32) {
        (decision.action, decision.rule_id, decision.reason)
    }

    /// Stand-in for the userspace normalisation (PR2): drop disabled rules, then
    /// insert the rest in ascending priority order.
    fn normalized_rules(raw: &[(u32, u32, u8, bool)]) -> ([RuleEntry; RULE_CAP], usize) {
        let mut rules = [RuleEntry::default(); RULE_CAP];
        let mut n = 0;
        for &(rule_index, priority, action, enabled) in raw {
            if !enabled {
                continue;
            }
            let rule = priority_rule(rule_index, priority, action);
            let mut pos = n;
            while pos > 0 && rules[pos - 1].priority > rule.priority {
                rules[pos] = rules[pos - 1];
                pos -= 1;
            }
            rules[pos] = rule;
            n += 1;
        }
        (rules, n)
    }

    #[test]
    fn u_rule_01_no_rules_returns_default_action() {
        let packet = ipv4_fields([10, 0, 1, 5], [10, 0, 1, 1], 80, 6);
        let none: [RuleEntry; 0] = [];
        assert_eq!(
            triple(evaluate(&none, 0, &packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        assert_eq!(
            triple(evaluate(&none, 0, &packet, ACTION_BLOCK)),
            (ACTION_BLOCK, 0, REASON_NONE)
        );

        // `n = 0` ignores a populated array as well.
        let rules = [any_rule(1, ACTION_BLOCK)];
        assert_eq!(
            triple(evaluate(&rules, 0, &packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
    }

    #[test]
    fn u_rule_02_family_predicate_matches_exactly() {
        let v4_packet = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        let v6_packet = match_fields(FAMILY_IPV6, ipv6(2), ipv6(1), 80, 6);

        let v4_rule = family_rule(4, FAMILY_IPV4, ACTION_BLOCK);
        let v6_rule = family_rule(6, FAMILY_IPV6, ACTION_BLOCK);

        assert_eq!(
            triple(evaluate(&[v4_rule], 1, &v4_packet, ACTION_PASS)),
            (ACTION_BLOCK, 4, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[v4_rule], 1, &v6_packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        assert_eq!(
            triple(evaluate(&[v6_rule], 1, &v6_packet, ACTION_PASS)),
            (ACTION_BLOCK, 6, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[v6_rule], 1, &v4_packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // family = 0 matches both address families.
        let any = any_rule(9, ACTION_PASS);
        assert_eq!(
            triple(evaluate(&[any], 1, &v6_packet, ACTION_BLOCK)),
            (ACTION_PASS, 9, REASON_RULE_MATCH)
        );
    }

    #[test]
    fn u_rule_03_protocol_and_icmp_have_no_ports() {
        let tcp = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        let udp = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 53, 17);
        let icmp = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 0, 1);
        let icmpv6 = match_fields(FAMILY_IPV6, ipv6(2), ipv6(1), 0, 58);

        let tcp_only = protocol_rule(1, 6, ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[tcp_only], 1, &tcp, ACTION_PASS)),
            (ACTION_BLOCK, 1, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[tcp_only], 1, &udp, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        assert_eq!(
            triple(evaluate(&[tcp_only], 1, &icmp, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        let icmp_only = protocol_rule(2, 1, ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[icmp_only], 1, &icmp, ACTION_PASS)),
            (ACTION_BLOCK, 2, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[icmp_only], 1, &tcp, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // ICMP and ICMPv6 carry dst_port = 0, so a port rule never matches them.
        let port80 = port_rule(3, &[80], ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[port80], 1, &icmp, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        assert_eq!(
            triple(evaluate(&[port80], 1, &icmpv6, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        assert_eq!(
            triple(evaluate(&[port80], 1, &tcp, ACTION_PASS)),
            (ACTION_BLOCK, 3, REASON_RULE_MATCH)
        );

        // protocol = 0 is "any protocol".
        let any_proto = any_rule(4, ACTION_PASS);
        assert_eq!(
            triple(evaluate(&[any_proto], 1, &tcp, ACTION_PASS)),
            (ACTION_PASS, 4, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[any_proto], 1, &udp, ACTION_PASS)),
            (ACTION_PASS, 4, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[any_proto], 1, &icmp, ACTION_PASS)),
            (ACTION_PASS, 4, REASON_RULE_MATCH)
        );
    }

    #[test]
    fn u_rule_04_source_prefix_boundaries_and_siblings() {
        let packet = ipv4_fields([10, 0, 1, 5], [10, 0, 1, 1], 80, 6);

        let any_prefix = src_prefix_rule(1, FAMILY_IPV4, 0, &ipv4([0, 0, 0, 0]), ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[any_prefix], 1, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 1, REASON_RULE_MATCH)
        );

        let prefix8 = src_prefix_rule(2, FAMILY_IPV4, 8, &ipv4([10, 0, 0, 0]), ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[prefix8], 1, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 2, REASON_RULE_MATCH)
        );
        let outside = ipv4_fields([11, 0, 1, 5], [10, 0, 1, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&[prefix8], 1, &outside, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // A /24 matches every host in 10.0.1.0/24 but not the sibling /24.
        let prefix24 = src_prefix_rule(3, FAMILY_IPV4, 24, &ipv4([10, 0, 1, 0]), ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[prefix24], 1, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 3, REASON_RULE_MATCH)
        );
        let last_host = ipv4_fields([10, 0, 1, 200], [10, 0, 1, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&[prefix24], 1, &last_host, ACTION_PASS)),
            (ACTION_BLOCK, 3, REASON_RULE_MATCH)
        );
        let sibling = ipv4_fields([10, 0, 2, 5], [10, 0, 1, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&[prefix24], 1, &sibling, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // A /32 matches one host only, including the boundary bit.
        let host32 = src_prefix_rule(4, FAMILY_IPV4, 32, &ipv4([10, 0, 1, 5]), ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[host32], 1, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 4, REASON_RULE_MATCH)
        );
        let neighbor = ipv4_fields([10, 0, 1, 6], [10, 0, 1, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&[host32], 1, &neighbor, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        let differing_bit = ipv4_fields([10, 0, 1, 4], [10, 0, 1, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&[host32], 1, &differing_bit, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
    }

    #[test]
    fn u_rule_05_any_family_does_not_confuse_v4_prefix_with_v6_address() {
        // The packet-family predicate is "any"; only src_family restricts the
        // prefix to IPv4.
        let rule = src_prefix_rule(1, FAMILY_IPV4, 8, &ipv4([10, 0, 0, 0]), ACTION_BLOCK);
        assert_eq!(rule.family, 0);

        // An IPv6 address whose leading byte is also 0x0a must not match the
        // IPv4 10/8 prefix.
        let mut v6 = [0u8; 16];
        v6[0] = 0x0a;
        v6[15] = 1;
        let v6_packet = match_fields(FAMILY_IPV6, v6, v6, 80, 6);
        assert_eq!(
            triple(evaluate(&[rule], 1, &v6_packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // The same rule does match an IPv4 packet in 10/8.
        let v4_packet = ipv4_fields([10, 9, 9, 9], [10, 9, 9, 8], 80, 6);
        assert_eq!(
            triple(evaluate(&[rule], 1, &v4_packet, ACTION_PASS)),
            (ACTION_BLOCK, 1, REASON_RULE_MATCH)
        );
    }

    #[test]
    fn u_rule_06_destination_address_is_family_gated() {
        let rule = dst_rule(1, FAMILY_IPV4, ipv4([10, 0, 0, 1]), ACTION_BLOCK);
        let packet = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&[rule], 1, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 1, REASON_RULE_MATCH)
        );
        let other = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 2], 80, 6);
        assert_eq!(
            triple(evaluate(&[rule], 1, &other, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // IPv4 10.0.0.1 zero-padded equals the first four bytes of this IPv6
        // address; the address-family gate must still reject it.
        let mut v6 = [0u8; 16];
        v6[..4].copy_from_slice(&[10, 0, 0, 1]);
        let v6_packet = match_fields(FAMILY_IPV6, ipv6(2), v6, 80, 6);
        assert_eq!(
            triple(evaluate(&[rule], 1, &v6_packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // has_dst = 0 means "any destination address".
        let any = any_rule(2, ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[any], 1, &other, ACTION_PASS)),
            (ACTION_BLOCK, 2, REASON_RULE_MATCH)
        );
    }

    #[test]
    fn u_rule_07_destination_port_membership() {
        let single = port_rule(1, &[80], ACTION_BLOCK);
        let hit = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        let miss = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 443, 6);
        assert_eq!(
            triple(evaluate(&[single], 1, &hit, ACTION_PASS)),
            (ACTION_BLOCK, 1, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[single], 1, &miss, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        let multiple = port_rule(2, &[80, 443, 8080], ACTION_BLOCK);
        for port in [80, 443, 8080] {
            let packet = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], port, 6);
            assert_eq!(
                triple(evaluate(&[multiple], 1, &packet, ACTION_PASS)),
                (ACTION_BLOCK, 2, REASON_RULE_MATCH),
                "port {port} is in the multi-port rule"
            );
        }
        let outside = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 22, 6);
        assert_eq!(
            triple(evaluate(&[multiple], 1, &outside, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );

        // count = 0 means "any destination port", including 0 for ICMP.
        let any_port = any_rule(3, ACTION_BLOCK);
        let icmp = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 0, 1);
        assert_eq!(
            triple(evaluate(&[any_port], 1, &hit, ACTION_PASS)),
            (ACTION_BLOCK, 3, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[any_port], 1, &icmp, ACTION_PASS)),
            (ACTION_BLOCK, 3, REASON_RULE_MATCH)
        );

        // A corrupt count above the ABI maximum is clamped, never trusted: the
        // data path must not fault on a bad table.
        let corrupt = RuleEntry {
            dst_port_count: u8::MAX,
            ..port_rule(4, &[80], ACTION_BLOCK)
        };
        assert_eq!(
            triple(evaluate(&[corrupt], 1, &hit, ACTION_PASS)),
            (ACTION_BLOCK, 4, REASON_RULE_MATCH)
        );
        assert_eq!(
            triple(evaluate(&[corrupt], 1, &miss, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
    }

    #[test]
    fn u_rule_08_array_order_is_priority_order() {
        let packet = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        let first = priority_rule(7, 10, ACTION_BLOCK);
        let second = priority_rule(3, 20, ACTION_PASS);

        assert_eq!(
            triple(evaluate(&[first, second], 2, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 7, REASON_RULE_MATCH)
        );
        // Reversing the array changes the hit: the contract is the array order,
        // and the `priority` field itself is never read by the matcher.
        assert_eq!(
            triple(evaluate(&[second, first], 2, &packet, ACTION_PASS)),
            (ACTION_PASS, 3, REASON_RULE_MATCH)
        );
        // `n` stops the scan before the second rule.
        assert_eq!(
            triple(evaluate(&[second, first], 1, &packet, ACTION_PASS)),
            (ACTION_PASS, 3, REASON_RULE_MATCH)
        );
    }

    #[test]
    fn u_rule_09_disabled_rules_do_not_shift_priority_order() {
        // Rule 3 is disabled; after normalisation rule 9 (priority 10) comes
        // first and wins over rule 7 (priority 20).
        let raw = [
            (3u32, 5u32, ACTION_BLOCK, false),
            (7u32, 20u32, ACTION_BLOCK, true),
            (9u32, 10u32, ACTION_PASS, true),
        ];
        let (rules, n) = normalized_rules(&raw);
        assert_eq!(n, 2);
        assert_eq!(rules[0].rule_index, 9);
        assert_eq!(rules[0].priority, 10);
        assert_eq!(rules[1].rule_index, 7);
        assert_eq!(rules[1].priority, 20);

        let packet = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        assert_eq!(
            triple(evaluate(&rules, n, &packet, ACTION_PASS)),
            (ACTION_PASS, 9, REASON_RULE_MATCH)
        );
        // The disabled rule leaves no empty slot behind that could match.
        assert!(rules.iter().take(n).all(|rule| rule.rule_index != 0));

        // A disabled rule with the highest priority must not shadow the rest.
        let raw = [
            (1u32, 1u32, ACTION_BLOCK, false),
            (2u32, 99u32, ACTION_PASS, true),
        ];
        let (rules, n) = normalized_rules(&raw);
        assert_eq!(n, 1);
        assert_eq!(
            triple(evaluate(&rules, n, &packet, ACTION_PASS)),
            (ACTION_PASS, 2, REASON_RULE_MATCH)
        );
    }

    #[test]
    fn u_rule_10_decision_triples() {
        let packet = ipv4_fields([10, 0, 0, 2], [10, 0, 0, 1], 80, 6);
        let blocked = protocol_rule(5, 6, ACTION_BLOCK);
        assert_eq!(
            triple(evaluate(&[blocked], 1, &packet, ACTION_PASS)),
            (ACTION_BLOCK, 5, REASON_RULE_MATCH)
        );
        let passed = protocol_rule(6, 6, ACTION_PASS);
        assert_eq!(
            triple(evaluate(&[passed], 1, &packet, ACTION_PASS)),
            (ACTION_PASS, 6, REASON_RULE_MATCH)
        );

        let none: [RuleEntry; 0] = [];
        assert_eq!(
            triple(evaluate(&none, 0, &packet, ACTION_PASS)),
            (ACTION_PASS, 0, REASON_NONE)
        );
        // The miss branch carries `default_action`, 0 rule id and reason 0.
        assert_eq!(
            triple(evaluate(&none, 0, &packet, ACTION_BLOCK)),
            (ACTION_BLOCK, 0, REASON_NONE)
        );
    }

    #[test]
    fn u_rule_11_state_mask_does_not_change_matching() {
        let matching = ipv4_fields([10, 0, 1, 5], [10, 0, 1, 1], 80, 6);
        let base = RuleEntry {
            rule_index: 1,
            action: ACTION_BLOCK,
            family: FAMILY_IPV4,
            protocol: 6,
            has_src_prefix: 1,
            src_family: FAMILY_IPV4,
            src_prefix_len: 24,
            src_prefix: ipv4([10, 0, 1, 0]),
            dst_port_count: 1,
            dst_ports: [80, 0, 0, 0, 0, 0, 0, 0],
            ..RuleEntry::default()
        };
        let baseline = evaluate(&[base], 1, &matching, ACTION_PASS);
        assert_eq!(triple(baseline), (ACTION_BLOCK, 1, REASON_RULE_MATCH));

        for mask in [0x01u8, 0x0f, 0xf0, 0xff] {
            let rule = RuleEntry {
                state_mask: mask,
                ..base
            };
            assert_eq!(
                evaluate(&[rule], 1, &matching, ACTION_PASS),
                baseline,
                "state_mask {mask:#04x} changed the result"
            );
        }

        // A non-matching packet stays non-matching for every mask.
        let outside = ipv4_fields([10, 0, 2, 5], [10, 0, 1, 1], 80, 6);
        for mask in [0x01u8, 0xff] {
            let rule = RuleEntry {
                state_mask: mask,
                ..base
            };
            assert_eq!(
                triple(evaluate(&[rule], 1, &outside, ACTION_PASS)),
                (ACTION_PASS, 0, REASON_NONE)
            );
        }
    }
}
