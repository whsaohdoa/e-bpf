//! Directional flow observation at a single ingress attachment.

use crate::{
    MatchFields,
    parse::{FRAG_NONE, L3Info, L4_COMPLETE},
};

/// Shared capacity for TCP and UDP combined.
pub const FLOW_CAPACITY: u32 = 65_536;
pub const FLOW_WAYS: usize = 4;
pub const FLOW_BUCKETS: usize = FLOW_CAPACITY as usize / FLOW_WAYS;
pub const TCP_IDLE_NS: u64 = 120_000_000_000;
pub const UDP_IDLE_NS: u64 = 30_000_000_000;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowKey {
    pub src: [u8; 16],
    pub dst: [u8; 16],
    /// Original network byte order, as in `SampleEvent`.
    pub src_port: u16,
    pub dst_port: u16,
    pub family: u8,
    pub protocol: u8,
    pub reserved: [u8; 2],
}

impl FlowKey {
    #[inline(always)]
    pub fn from_fields(fields: &MatchFields, src_port: u16) -> Self {
        Self {
            src: fields.src,
            dst: fields.dst,
            src_port,
            dst_port: fields.dst_port,
            family: fields.family,
            protocol: fields.protocol,
            reserved: [0; 2],
        }
    }

    /// Hashes the wire tuple to a bucket. Full keys are compared within it.
    #[inline(always)]
    pub fn bucket(&self) -> u32 {
        let hash = hash_address(hash_address(0x811c9dc5, self.src), self.dst);
        let ports = u32::from(self.src_port) << 16 | u32::from(self.dst_port);
        let hash = (hash ^ ports).wrapping_mul(0x01000193);
        let hash = (hash ^ (u32::from(self.family) << 8 | u32::from(self.protocol)))
            .wrapping_mul(0x01000193);
        (hash ^ (hash >> 16)) & (FLOW_BUCKETS as u32 - 1)
    }
}

// Fixed offsets keep the verifier from having to prove a stack pointer loop.
#[inline(always)]
fn hash_address(hash: u32, addr: [u8; 16]) -> u32 {
    let [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] = addr;
    let hash = mix(hash, [a, b, c, d]);
    let hash = mix(hash, [e, f, g, h]);
    let hash = mix(hash, [i, j, k, l]);
    mix(hash, [m, n, o, p])
}

#[inline(always)]
fn mix(hash: u32, word: [u8; 4]) -> u32 {
    (hash ^ u32::from_ne_bytes(word)).wrapping_mul(0x01000193)
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FlowSlot {
    pub key: FlowKey,
    /// Monotonic nanoseconds, with zero reserved for unused slots.
    pub last_seen_ns: u64,
}

/// An update to one exclusively held bucket.
#[inline(always)]
pub fn record(
    slots: &mut [FlowSlot; FLOW_WAYS],
    key: &FlowKey,
    now_ns: u64,
) -> (Observation, bool) {
    let mut victim = 0;
    let mut victim_last = u64::MAX;
    let mut victim_live = true;
    for (index, slot) in slots.iter_mut().enumerate() {
        let last = slot.last_seen_ns;
        if last != 0 && slot.key == *key {
            slot.last_seen_ns = last.max(now_ns);
            return (observe(key.protocol, Some(last), now_ns), false);
        }
        let live =
            last != 0 && observe(slot.key.protocol, Some(last), now_ns) == Observation::Repeat;
        if (!live && victim_live) || (live == victim_live && last < victim_last) {
            victim = index;
            victim_last = last;
            victim_live = live;
        }
    }
    slots[victim] = FlowSlot {
        key: *key,
        last_seen_ns: now_ns,
    };
    (observe(key.protocol, None, now_ns), victim_last != 0)
}

/// Check parser metadata before projecting the legacy rule/sample fields into a key.
#[inline(always)]
pub const fn has_reliable_tuple(packet: &L3Info) -> bool {
    packet.frag == FRAG_NONE
        && packet.l4.status == L4_COMPLETE
        && matches!(packet.l4.protocol, 6 | 17)
}

/// A resident map value is the monotonic nanosecond timestamp of its last observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    First,
    Repeat,
    Expired,
    Unknown,
}

#[inline(always)]
pub const fn observe(protocol: u8, last_seen: Option<u64>, now_ns: u64) -> Observation {
    let ttl = match protocol {
        6 => TCP_IDLE_NS,
        17 => UDP_IDLE_NS,
        _ => return Observation::Unknown,
    };
    match last_seen {
        None => Observation::First,
        Some(last) if now_ns.saturating_sub(last) >= ttl => Observation::Expired,
        Some(_) => Observation::Repeat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_full_tuple() {
        let fields = MatchFields {
            src: [1; 16],
            dst: [2; 16],
            dst_port: 53_u16.to_be(),
            family: 6,
            protocol: 17,
            ..MatchFields::default()
        };
        let key = FlowKey::from_fields(&fields, 40_000_u16.to_be());
        assert_eq!(core::mem::size_of::<FlowKey>(), 40);
        assert_eq!(key.src, [1; 16]);
        assert_eq!(key.dst, [2; 16]);
        assert_eq!(key.reserved, [0; 2]);
        assert_ne!(
            key,
            FlowKey {
                src: key.dst,
                dst: key.src,
                src_port: key.dst_port,
                dst_port: key.src_port,
                ..key
            }
        );
        assert_ne!(key, FlowKey { family: 4, ..key });
        assert_ne!(key, FlowKey { protocol: 6, ..key });
    }

    #[test]
    fn idle_boundary_and_out_of_order_cpu_timestamps() {
        for (protocol, ttl) in [(6, TCP_IDLE_NS), (17, UDP_IDLE_NS)] {
            assert_eq!(observe(protocol, None, 50), Observation::First);
            assert_eq!(observe(protocol, Some(50), 49), Observation::Repeat);
            assert_eq!(
                observe(protocol, Some(50), 50 + ttl - 1),
                Observation::Repeat
            );
            assert_eq!(observe(protocol, Some(50), 50 + ttl), Observation::Expired);
            assert_eq!(observe(protocol, Some(51), 50 + ttl), Observation::Repeat);
        }
        assert_eq!(observe(58, None, 50), Observation::Unknown);
    }

    #[test]
    fn bucket_prefers_empty_then_expired_then_oldest() {
        let key = FlowKey::from_fields(
            &MatchFields {
                family: 4,
                protocol: 6,
                ..MatchFields::default()
            },
            1,
        );
        let mut slots = [FlowSlot {
            key,
            last_seen_ns: 0,
        }; FLOW_WAYS];
        let now = TCP_IDLE_NS + 100;
        for port in 1..=4 {
            let peer = FlowKey {
                src_port: port,
                ..key
            };
            assert_eq!(
                record(&mut slots, &peer, now - u64::from(port)),
                (Observation::First, false)
            );
        }
        assert_eq!(
            record(&mut slots, &key, now - 2),
            (Observation::Repeat, false)
        );
        assert_eq!(slots[0].last_seen_ns, now - 1);
        let next = FlowKey { src_port: 5, ..key };
        assert_eq!(record(&mut slots, &next, now), (Observation::First, true));
        assert_eq!(slots[3].key, next);

        // Even a newer timestamp can be expired when the victim uses UDP's TTL.
        slots[1].key.protocol = 17;
        slots[0].last_seen_ns = now - UDP_IDLE_NS - 10;
        slots[1].last_seen_ns = now - UDP_IDLE_NS;
        let peer = FlowKey { src_port: 6, ..key };
        assert_eq!(record(&mut slots, &peer, now), (Observation::First, true));
        assert_eq!(slots[1].key, peer);
        assert_eq!(
            record(&mut slots, &key, now - UDP_IDLE_NS + TCP_IDLE_NS),
            (Observation::Expired, false)
        );
    }
}
