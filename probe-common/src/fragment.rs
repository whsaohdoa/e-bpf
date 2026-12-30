//! Fragment cache layout and policy shared by XDP and host tests.

use crate::{ACTION_BLOCK, Decision, MATCH_FLAG_UNRESOLVED, MatchFields, REASON_NONE};

pub const FRAG_POLICY_DROP: u8 = 0;
pub const FRAG_POLICY_PASS: u8 = 1;
pub const DEFAULT_FRAG_TTL_MS: u32 = 2_000;
pub const FRAG_CACHE_CAPACITY: u32 = 65_536;

/// IPv6 uses Fragment Next Header as the discriminator available in every
/// fragment. When extension headers follow it, the value carries the final L4 protocol.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FragKey {
    pub family: u8,
    pub proto: u8,
    pub src: [u8; 16],
    pub dst: [u8; 16],
    pub pad: [u8; 2],
    pub id: u32,
}

impl FragKey {
    #[inline(always)]
    pub fn new(fields: &MatchFields, proto: u8, id: u32) -> Self {
        Self {
            family: fields.family,
            proto,
            src: fields.src,
            dst: fields.dst,
            pad: [0; 2],
            id,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FragValue {
    pub src_port: u16,
    pub dst_port: u16,
    pub tcp_flags: u8,
    pub protocol: u8,
    pub pad: [u8; 2],
    pub seen_at: u64,
}

#[cfg(feature = "user")]
// SAFETY: Both cache structs have explicit padding and contain only integers.
unsafe impl aya::Pod for FragKey {}

#[cfg(feature = "user")]
// SAFETY: Same layout guarantee as FragKey.
unsafe impl aya::Pod for FragValue {}

/// Plain packets bypass the fragment cache entirely.
#[inline(always)]
pub const fn uses_fragment_cache(flags: u8) -> bool {
    flags & crate::MATCH_FLAG_FRAGMENT != 0
}

impl FragValue {
    #[inline(always)]
    pub fn resolve(
        &self,
        now_ns: u64,
        ttl_ms: u32,
        fields: &mut MatchFields,
        src_port: &mut u16,
    ) -> bool {
        if now_ns.saturating_sub(self.seen_at) > u64::from(ttl_ms) * 1_000_000 {
            return false;
        }
        *src_port = self.src_port;
        fields.dst_port = self.dst_port;
        fields.protocol = self.protocol;
        fields.flags &= !MATCH_FLAG_UNRESOLVED;
        true
    }
}

#[inline(always)]
pub const fn drop_unresolved(flags: u8, policy: u8) -> bool {
    flags & MATCH_FLAG_UNRESOLVED != 0 && policy != FRAG_POLICY_PASS
}

pub const FRAGMENT_DROP: Decision = Decision {
    action: ACTION_BLOCK,
    rule_id: 0,
    reason: REASON_NONE,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ACTION_PASS, FAMILY_IPV4, FAMILY_IPV6, MATCH_FLAG_FRAGMENT, MATCH_FLAG_UNRESOLVED,
        RuleEntry, evaluate,
        parse::{FRAG_FIRST, FRAG_NON_FIRST, L3Info, parse_ip},
    };

    fn ipv4_fragment(offset: u16) -> L3Info {
        let mut frame = [0u8; 14 + 20 + 8];
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        frame[14] = 0x45;
        frame[16..18].copy_from_slice(&28u16.to_be_bytes());
        frame[18..20].copy_from_slice(&0x1234u16.to_be_bytes());
        frame[20..22].copy_from_slice(&offset.to_be_bytes());
        frame[22] = 64;
        frame[23] = 17;
        frame[26..30].copy_from_slice(&[10, 0, 0, 1]);
        frame[30..34].copy_from_slice(&[10, 0, 0, 2]);
        if offset & 0x1fff == 0 {
            frame[34..36].copy_from_slice(&4000u16.to_be_bytes());
            frame[36..38].copy_from_slice(&5000u16.to_be_bytes());
        }
        parse_ip(&frame[..]).unwrap()
    }

    #[test]
    fn u_frag_ipv4_key_flags_hit_miss_ttl_and_id_reuse() {
        let first = ipv4_fragment(0x2000);
        assert_eq!(first.frag, FRAG_FIRST);
        assert_eq!(first.family, FAMILY_IPV4);
        assert_eq!(first.frag_id, 0x1234);
        assert_eq!(first.frag_protocol, 17);
        assert_eq!(u16::from_be(first.src_port), 4000);
        assert_eq!(u16::from_be(first.dst_port), 5000);
        let mut fields = MatchFields::default();
        first.write_match_fields(&mut fields);
        assert_eq!(fields.flags, MATCH_FLAG_FRAGMENT);
        let key = FragKey::new(&fields, first.frag_protocol, first.frag_id);
        assert_eq!((key.family, key.proto, key.id), (4, 17, 0x1234));
        assert_eq!(&key.src[..4], &[10, 0, 0, 1]);

        let value = FragValue {
            src_port: first.src_port,
            dst_port: first.dst_port,
            tcp_flags: 0,
            protocol: 17,
            pad: [0; 2],
            seen_at: 50,
        };
        let nonfirst = ipv4_fragment(8);
        assert_eq!(nonfirst.frag, FRAG_NON_FIRST);
        let mut unresolved = MatchFields::default();
        nonfirst.write_match_fields(&mut unresolved);
        assert_eq!(
            unresolved.flags,
            MATCH_FLAG_FRAGMENT | MATCH_FLAG_UNRESOLVED
        );
        let later_key = FragKey::new(&unresolved, nonfirst.frag_protocol, nonfirst.frag_id);
        let mut cache = std::collections::HashMap::new();
        assert!(!cache.contains_key(&later_key));
        assert!(drop_unresolved(unresolved.flags, FRAG_POLICY_DROP));
        assert!(!drop_unresolved(unresolved.flags, FRAG_POLICY_PASS));
        cache.insert(key, value);
        let mut hit = unresolved;
        let mut src_port = 0;
        assert!(cache[&later_key].resolve(1_000_050, 1, &mut hit, &mut src_port));
        assert_eq!(hit.flags, MATCH_FLAG_FRAGMENT);
        assert_eq!(src_port, first.src_port);
        assert_eq!(hit.dst_port, first.dst_port);
        assert!(!cache[&later_key].resolve(1_000_051, 1, &mut unresolved, &mut src_port));
        assert_eq!(unresolved.dst_port, 0);
        assert!(drop_unresolved(unresolved.flags, FRAG_POLICY_DROP));
        cache.insert(
            key,
            FragValue {
                dst_port: 6000u16.to_be(),
                seen_at: 1_000_051,
                ..value
            },
        );
        assert!(cache[&later_key].resolve(1_000_052, 1, &mut unresolved, &mut src_port));
        assert_eq!(u16::from_be(unresolved.dst_port), 6000);
        let mut plain = MatchFields::default();
        ipv4_fragment(0).write_match_fields(&mut plain);
        assert!(!uses_fragment_cache(plain.flags));
        assert!(uses_fragment_cache(fields.flags));
        assert!(uses_fragment_cache(unresolved.flags));
        assert_eq!(core::mem::size_of::<FragKey>(), 40);
        assert_eq!(core::mem::offset_of!(FragKey, id), 36);
        assert_eq!(core::mem::size_of::<FragValue>(), 16);
        assert_eq!(core::mem::offset_of!(FragValue, seen_at), 8);
    }

    #[test]
    fn u_frag_ipv6_key_uses_fragment_protocol_and_id() {
        let mut frame = [0u8; 14 + 40 + 8 + 8];
        frame[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
        frame[14] = 0x60;
        frame[18..20].copy_from_slice(&16u16.to_be_bytes());
        frame[20] = 44;
        frame[21] = 64;
        frame[22..38].copy_from_slice(&[1; 16]);
        frame[38..54].copy_from_slice(&[2; 16]);
        frame[54] = 17;
        frame[57] = 1;
        frame[58..62].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        frame[62..64].copy_from_slice(&4000u16.to_be_bytes());
        frame[64..66].copy_from_slice(&5000u16.to_be_bytes());
        let first = parse_ip(&frame[..]).unwrap();
        assert_eq!(first.frag, FRAG_FIRST);
        assert_eq!(first.protocol, 17);
        assert_eq!(first.frag_id, 0x1234_5678);
        let mut fields = MatchFields::default();
        first.write_match_fields(&mut fields);
        let key = FragKey::new(&fields, first.frag_protocol, first.frag_id);
        assert_eq!(
            (key.family, key.proto, key.id),
            (FAMILY_IPV6, 17, 0x1234_5678)
        );
        frame[56..58].copy_from_slice(&(1u16 << 3).to_be_bytes());
        let later = parse_ip(&frame[..]).unwrap();
        assert_eq!(later.frag, FRAG_NON_FIRST);
        assert_eq!(later.protocol, 17);
    }

    #[test]
    fn u_frag_unresolved_skips_only_port_predicates() {
        let port_rule = RuleEntry {
            rule_index: 1,
            dst_port_count: 1,
            dst_ports: [0; 8],
            action: crate::ACTION_BLOCK,
            ..RuleEntry::default()
        };
        let fields = MatchFields {
            flags: MATCH_FLAG_FRAGMENT | MATCH_FLAG_UNRESOLVED,
            ..Default::default()
        };
        let decision = evaluate(&[port_rule], 1, &fields, ACTION_PASS);
        assert_eq!(decision.action, ACTION_PASS);
        let broad = RuleEntry {
            rule_index: 2,
            dst_port_count: 0,
            ..port_rule
        };
        assert_eq!(
            evaluate(&[port_rule, broad], 2, &fields, ACTION_PASS).rule_id,
            2
        );
        assert_eq!(FRAGMENT_DROP.action, crate::ACTION_BLOCK);
    }
}
