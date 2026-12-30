//! Zero-allocation packet parser shared by the XDP data path and host tests.
//!
//! The data path must never allocate, never log per packet and never fault on a
//! malformed frame.  Every read therefore goes through [`Pkt::bytes`], which
//! performs the same bounds check the verifier needs:
//!
//! * on the kernel side the implementation is a thin wrapper around
//!   `data`/`data_end` and is inlined into the XDP program,
//! * on hosts `&[u8]` implements [`Pkt`], so the L0 fixtures and the future L3
//!   replay use exactly the same parser code.
//!
//! The parser is deliberately conservative about what it rejects:
//!
//! * up to two stacked 802.1Q/802.1ad tags are accepted (double VLAN),
//! * L4 metadata uses both the declared IP length and captured frame bounds.
//!   The existing rule and observation fields retain their frame-based ports,
//! * non-first fragments carry no L4 header, so their ports are `0`,
//! * IPv6 extension headers are only walked while looking for a Fragment
//!   header. A chain without one keeps the base-header Next Header value as
//!   the protocol.
//!
//! Rejects carry a [`ParseError`] naming the first check that failed.  The
//! caller only needs `is_ok()` to decide `XDP_PASS`, but the reason keeps the
//! test assertions precise.

use crate::{FAMILY_IPV4, FAMILY_IPV6, MATCH_FLAG_FRAGMENT, MATCH_FLAG_UNRESOLVED, MatchFields};

/// Ethernet II header length: destination MAC, source MAC, ethertype.
const ETH_HDR_LEN: usize = 14;

/// One 802.1Q/802.1ad tag: TCI plus the inner ethertype.
const VLAN_HDR_LEN: usize = 4;

/// Maximum number of stacked VLAN tags the parser walks.
const MAX_VLAN_TAGS: usize = 2;

const ETH_P_IP: u16 = 0x0800;
const ETH_P_IPV6: u16 = 0x86dd;
const ETH_P_8021Q: u16 = 0x8100;
const ETH_P_8021AD: u16 = 0x88a8;

/// Fixed IPv4 header length without options.
const IPV4_HDR_LEN: usize = 20;
/// Smallest legal `ihl` value (five 32-bit words).
const IPV4_MIN_IHL: usize = 5;

/// IPv6 has a fixed 40-byte base header; there is no `ihl` equivalent.
const IPV6_HDR_LEN: usize = 40;

/// L4 protocol numbers whose first four bytes are the source/destination port.
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;

/// No supported L4 header at the parsed position.
pub const L4_UNAVAILABLE: u8 = 0;
/// Both ports are present and the complete transport header is unavailable.
pub const L4_PORTS_ONLY: u8 = 1;
/// The complete TCP or UDP header is present.
pub const L4_COMPLETE: u8 = 2;
/// The declared or captured bytes end before the complete port pair.
pub const L4_TRUNCATED: u8 = 3;

/// No Fragment header or IPv4 fragmentation was observed.
pub const FRAG_NONE: u8 = 0;
/// IPv4 offset zero with MF set, or IPv6 Fragment header with offset zero.
pub const FRAG_FIRST: u8 = 1;
/// Fragment with a nonzero offset.
pub const FRAG_NON_FIRST: u8 = 2;

const IPV6_NEXT_HOP_BY_HOP: u8 = 0;
const IPV6_NEXT_ROUTING: u8 = 43;
const IPV6_NEXT_FRAGMENT: u8 = 44;
const IPV6_NEXT_AH: u8 = 51;
const IPV6_NEXT_DEST: u8 = 60;
const MAX_IPV6_EXT_HEADERS: usize = 8;

/// A packet buffer the parser can read from.
///
/// `bytes` returns `None` when `[off, off + len)` is not entirely inside the
/// packet.  Implementations must not read outside that range.
pub trait Pkt {
    /// Borrows `len` bytes starting at `off`, or `None` when out of bounds.
    fn bytes(&self, off: usize, len: usize) -> Option<&[u8]>;
}

impl Pkt for [u8] {
    #[inline(always)]
    fn bytes(&self, off: usize, len: usize) -> Option<&[u8]> {
        self.get(off..off.checked_add(len)?)
    }
}

/// Parsed IP addresses, observation fields and bounded transport metadata.
///
/// IPv4 addresses stay left-aligned in the 16-byte fields with the remaining
/// bytes zero, exactly like [`crate::AggKey::src_prefix`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L3Info {
    /// Source address, raw network-order bytes; zero-padded for IPv4.
    pub src: [u8; 16],
    /// Destination address, raw network-order bytes; zero-padded for IPv4.
    pub dst: [u8; 16],
    /// Fragment identification value. IPv4 IDs are zero-extended.
    pub frag_id: u32,
    /// Source port in network order for the existing sampling path.
    pub src_port: u16,
    /// Destination port in network order for existing rules and observations.
    pub dst_port: u16,
    /// IPv4 protocol / IPv6 base Next Header or parsed fragment L4 protocol.
    pub protocol: u8,
    /// [`FAMILY_IPV4`] or [`FAMILY_IPV6`].
    pub family: u8,
    /// Fragment offset in the wire header's eight-byte units.
    pub frag_off: u16,
    /// Transport fields checked against both packet boundaries.
    pub l4: L4Info,
    /// Fragment category, using the `FRAG_*` constants above.
    pub frag: u8,
    /// IPv4 protocol or the IPv6 Fragment header's Next Header. Valid when
    /// a fragment was observed.
    pub frag_protocol: u8,
}

impl L3Info {
    /// Writes the existing rule and observation projection in place.
    #[inline(always)]
    pub fn write_match_fields(&self, fields: &mut MatchFields) {
        fields.src = self.src;
        fields.dst = self.dst;
        fields.dst_port = self.dst_port;
        fields.family = self.family;
        fields.protocol = self.protocol;
        fields.flags = match self.frag {
            FRAG_FIRST => MATCH_FLAG_FRAGMENT,
            FRAG_NON_FIRST => MATCH_FLAG_FRAGMENT | MATCH_FLAG_UNRESOLVED,
            _ => 0,
        };
        fields.pad = 0;
    }
}

/// First failed check while parsing a frame.
///
/// The variant is diagnostic only; the data path treats every error the same
/// way (`XDP_PASS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The frame is shorter than the 14-byte Ethernet header.
    ShortEthernet,
    /// A VLAN tag was announced but its four bytes are not in the frame.
    ShortVlan,
    /// The innermost ethertype is neither IPv4 nor IPv6.
    UnsupportedEtherType,
    /// The fixed IPv4/IPv6 header is not fully present.
    ShortIpHeader,
    /// The IP version nibble does not match the ethertype.
    UnsupportedIpVersion,
    /// IPv4 `ihl` is below the legal minimum of 5.
    BadIpv4Ihl,
    /// IPv4 options extend past the end of the frame.
    ShortIpv4Options,
}

/// Copies `N` bytes at `off` onto the stack.
///
/// Fixed-size copies keep the verifier's bounds reasoning simple: the packet is
/// read once into a local array and every later field access is stack-only.
#[inline(always)]
fn take<const N: usize>(p: &(impl Pkt + ?Sized), off: usize) -> Option<[u8; N]> {
    let src = p.bytes(off, N)?;
    if src.len() != N {
        return None;
    }
    let mut out = [0u8; N];
    // SAFETY: `src.len() == N` was checked above and `out` is exactly `N`
    // bytes, so the copy stays inside both buffers.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), out.as_mut_ptr(), N);
    }
    Some(out)
}

#[inline(always)]
fn take_bounded<const N: usize>(
    p: &(impl Pkt + ?Sized),
    off: usize,
    ip_end: usize,
) -> Option<[u8; N]> {
    if off.checked_add(N)? > ip_end {
        return None;
    }
    take(p, off)
}

#[inline(always)]
fn range_bounded(p: &(impl Pkt + ?Sized), off: usize, len: usize, ip_end: usize) -> bool {
    let Some(end) = off.checked_add(len) else {
        return false;
    };
    end <= ip_end && p.bytes(off, len).is_some()
}

/// Parses Ethernet (with up to two stacked VLAN tags) and the IP header.
///
/// Returns addresses as raw network-order bytes, left-aligned in 16-byte fields.
/// Any malformed or unsupported frame is reported as `Err`; the caller passes
/// it to the stack unchanged.
#[inline(always)]
pub fn parse_ip(p: &(impl Pkt + ?Sized)) -> Result<L3Info, ParseError> {
    let eth = take::<ETH_HDR_LEN>(p, 0).ok_or(ParseError::ShortEthernet)?;
    let mut ether_type = u16::from_be_bytes([eth[12], eth[13]]);
    let mut l3_offset = ETH_HDR_LEN;
    let mut tags = 0;

    while tags < MAX_VLAN_TAGS && (ether_type == ETH_P_8021Q || ether_type == ETH_P_8021AD) {
        let vlan = take::<VLAN_HDR_LEN>(p, l3_offset).ok_or(ParseError::ShortVlan)?;
        ether_type = u16::from_be_bytes([vlan[2], vlan[3]]);
        l3_offset += VLAN_HDR_LEN;
        tags += 1;
    }

    match ether_type {
        ETH_P_IP => parse_ipv4(p, l3_offset),
        ETH_P_IPV6 => parse_ipv6(p, l3_offset),
        _ => Err(ParseError::UnsupportedEtherType),
    }
}

/// Transport metadata bounded by the captured frame and the declared IP end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L4Info {
    /// Protocol at the parsed transport position, or the last known Next Header.
    pub protocol: u8,
    /// Source port in network order, valid when `ports_available()` is true.
    pub src_port: u16,
    /// Destination port in network order, valid when `ports_available()` is true.
    pub dst_port: u16,
    /// Header availability, using the `L4_*` constants.
    pub status: u8,
    tcp_flags: u8,
}

impl L4Info {
    #[inline(always)]
    const fn unavailable(protocol: u8) -> Self {
        Self {
            protocol,
            src_port: 0,
            dst_port: 0,
            status: L4_UNAVAILABLE,
            tcp_flags: 0,
        }
    }

    /// Both port fields are present, including when the wire port is zero.
    pub const fn ports_available(&self) -> bool {
        matches!(self.status, L4_PORTS_ONLY | L4_COMPLETE)
    }

    /// The flags byte belongs to a complete TCP header, including TCP options.
    pub const fn tcp_flags(&self) -> Option<u8> {
        if self.protocol == IPPROTO_TCP && self.status == L4_COMPLETE {
            Some(self.tcp_flags)
        } else {
            None
        }
    }
}

#[inline(always)]
fn read_ports(p: &(impl Pkt + ?Sized), offset: usize, protocol: u8) -> Option<(u16, u16)> {
    if !matches!(protocol, IPPROTO_TCP | IPPROTO_UDP) {
        return None;
    }
    let ports = take::<4>(p, offset)?;
    // Keep the original wire bytes. ABI consumers decode with u16::from_be.
    Some((
        u16::from_ne_bytes([ports[0], ports[1]]),
        u16::from_ne_bytes([ports[2], ports[3]]),
    ))
}

#[inline(always)]
fn parse_l4(p: &(impl Pkt + ?Sized), offset: usize, ip_end: usize, protocol: u8) -> L4Info {
    let mut info = L4Info::unavailable(protocol);
    if !matches!(protocol, IPPROTO_TCP | IPPROTO_UDP) {
        return info;
    }
    info.status = L4_TRUNCATED;
    if offset + 4 > ip_end {
        return info;
    }
    let Some((src_port, dst_port)) = read_ports(p, offset, protocol) else {
        return info;
    };
    info.src_port = src_port;
    info.dst_port = dst_port;
    info.status = L4_PORTS_ONLY;

    if protocol == IPPROTO_UDP {
        if range_bounded(p, offset, 8, ip_end) {
            info.status = L4_COMPLETE;
        }
        return info;
    }

    if let Some([offset_byte, flags]) = take_bounded::<2>(p, offset + 12, ip_end) {
        let header_len = usize::from(offset_byte >> 4) * 4;
        if header_len >= 20 && range_bounded(p, offset, header_len, ip_end) {
            info.status = L4_COMPLETE;
            info.tcp_flags = flags;
        }
    }
    info
}

/// Parses the fixed IPv4 header at `l3_offset`.
#[inline(always)]
fn parse_ipv4(p: &(impl Pkt + ?Sized), l3_offset: usize) -> Result<L3Info, ParseError> {
    let ip = p
        .bytes(l3_offset, IPV4_HDR_LEN)
        .ok_or(ParseError::ShortIpHeader)?;
    let version_ihl = ip[0];
    if version_ihl >> 4 != 4 {
        return Err(ParseError::UnsupportedIpVersion);
    }

    let ihl = (version_ihl & 0x0f) as usize;
    if ihl < IPV4_MIN_IHL {
        return Err(ParseError::BadIpv4Ihl);
    }

    // The fixed 20 bytes were checked above; also make sure IPv4 options
    // (ihl > 5) are inside the frame before deriving the L4 offset from them.
    let header_len = ihl * 4;
    if p.bytes(l3_offset, header_len).is_none() {
        return Err(ParseError::ShortIpv4Options);
    }

    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    let ip_end = l3_offset + total_len;
    let protocol = ip[9];
    let frag_field = u16::from_be_bytes([ip[6], ip[7]]);
    let frag_offset = frag_field & 0x1fff;
    let frag = if frag_offset != 0 {
        FRAG_NON_FIRST
    } else if frag_field & 0x2000 != 0 {
        FRAG_FIRST
    } else {
        FRAG_NONE
    };
    let l4_offset = l3_offset + header_len;
    let l4 = match frag {
        FRAG_NON_FIRST => L4Info::unavailable(protocol),
        _ => parse_l4(p, l4_offset, ip_end, protocol),
    };
    let (src_port, dst_port) = if frag == FRAG_NONE {
        read_ports(p, l4_offset, protocol).unwrap_or_default()
    } else {
        (l4.src_port, l4.dst_port)
    };

    let mut src = [0u8; 16];
    let mut dst = [0u8; 16];
    src[..4].copy_from_slice(&ip[12..16]);
    dst[..4].copy_from_slice(&ip[16..20]);

    Ok(L3Info {
        src,
        dst,
        src_port,
        dst_port,
        protocol,
        family: FAMILY_IPV4,
        l4,
        frag,
        frag_id: u16::from_be_bytes([ip[4], ip[5]]) as u32,
        frag_off: frag_offset,
        frag_protocol: protocol,
    })
}

/// Parses the fixed 40-byte IPv6 base header at `l3_offset`.
///
/// Extension headers are walked only to find a Fragment header. A chain that
/// has no Fragment header keeps the base-header Next Header as the protocol,
/// preserving the existing non-fragment IPv6 behavior.
#[inline(always)]
fn parse_ipv6(p: &(impl Pkt + ?Sized), l3_offset: usize) -> Result<L3Info, ParseError> {
    let ip = p
        .bytes(l3_offset, IPV6_HDR_LEN)
        .ok_or(ParseError::ShortIpHeader)?;

    // The version is the high nibble of the first header byte.
    if ip[0] >> 4 != 6 {
        return Err(ParseError::UnsupportedIpVersion);
    }

    let base_protocol = ip[6];
    let payload_len = u16::from_be_bytes([ip[4], ip[5]]) as usize;
    let ip_end = l3_offset + IPV6_HDR_LEN + payload_len;

    let payload_offset = l3_offset + IPV6_HDR_LEN;
    let mut frag = FRAG_NONE;
    let mut frag_id = 0u32;
    let mut frag_off = 0u16;
    let mut frag_protocol = 0;
    let mut next = base_protocol;
    let mut cursor = payload_offset;
    let mut depth = 0usize;

    while depth < MAX_IPV6_EXT_HEADERS {
        let is_ah = next == IPV6_NEXT_AH;
        match next {
            IPV6_NEXT_HOP_BY_HOP | IPV6_NEXT_ROUTING | IPV6_NEXT_DEST | IPV6_NEXT_AH => {
                let Some(header) = take_bounded::<2>(p, cursor, ip_end) else {
                    break;
                };
                let units = usize::from(header[1]);
                let header_len = if is_ah {
                    (units + 2) * 4
                } else {
                    (units + 1) * 8
                };
                if (is_ah && header_len < 12) || !range_bounded(p, cursor, header_len, ip_end) {
                    break;
                }
                next = header[0];
                cursor += header_len;
            }
            IPV6_NEXT_FRAGMENT if frag == FRAG_NONE => {
                let Some(header) = take_bounded::<8>(p, cursor, ip_end) else {
                    break;
                };
                let offset_flags = u16::from_be_bytes([header[2], header[3]]);
                frag_off = (offset_flags >> 3) & 0x1fff;
                if frag_off == 0 && offset_flags & 1 == 0 {
                    // An atomic fragment cannot seed the cache.
                    break;
                }
                frag = if frag_off != 0 {
                    FRAG_NON_FIRST
                } else {
                    FRAG_FIRST
                };
                frag_id = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
                frag_protocol = header[0];
                next = frag_protocol;
                cursor += 8;
                if frag == FRAG_NON_FIRST {
                    break;
                }
            }
            // ESP, a repeated Fragment header, and other unsupported headers
            // end the walk. Only TCP and UDP can expose transport fields.
            _ => break,
        }
        depth += 1;
    }

    let l4 = match frag {
        FRAG_FIRST => parse_l4(p, cursor, ip_end, next),
        FRAG_NON_FIRST => L4Info::unavailable(frag_protocol),
        _ => parse_l4(p, payload_offset, ip_end, base_protocol),
    };
    let (src_port, dst_port, protocol) = match frag {
        FRAG_FIRST => (l4.src_port, l4.dst_port, l4.protocol),
        FRAG_NON_FIRST => (0, 0, frag_protocol),
        _ => {
            let ports = read_ports(p, payload_offset, base_protocol).unwrap_or_default();
            (ports.0, ports.1, base_protocol)
        }
    };

    let mut src = [0u8; 16];
    let mut dst = [0u8; 16];
    src.copy_from_slice(&ip[8..24]);
    dst.copy_from_slice(&ip[24..40]);

    Ok(L3Info {
        src,
        dst,
        src_port,
        dst_port,
        protocol,
        family: FAMILY_IPV6,
        l4,
        frag,
        frag_id,
        frag_off,
        frag_protocol,
    })
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    const MAC_DST: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
    const MAC_SRC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];

    fn eth(ether_type: u16) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&MAC_DST);
        frame.extend_from_slice(&MAC_SRC);
        frame.extend_from_slice(&ether_type.to_be_bytes());
        frame
    }

    fn vlan(tci: u16, inner: u16) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(&tci.to_be_bytes());
        tag.extend_from_slice(&inner.to_be_bytes());
        tag
    }

    fn ipv4(protocol: u8, frag_off: u16, src: [u8; 4], dst: [u8; 4], l4: &[u8]) -> Vec<u8> {
        let mut ip = Vec::new();
        ip.push(0x45); // version 4, ihl 5
        ip.push(0); // tos
        ip.extend_from_slice(&(20u16 + l4.len() as u16).to_be_bytes());
        ip.extend_from_slice(&1u16.to_be_bytes()); // id
        ip.extend_from_slice(&frag_off.to_be_bytes());
        ip.push(64); // ttl
        ip.push(protocol);
        ip.extend_from_slice(&0u16.to_be_bytes()); // checksum (unchecked)
        ip.extend_from_slice(&src);
        ip.extend_from_slice(&dst);
        ip.extend_from_slice(l4);
        ip
    }

    fn ipv6(next_header: u8, src: [u8; 16], dst: [u8; 16], l4: &[u8]) -> Vec<u8> {
        let mut ip = Vec::new();
        ip.extend_from_slice(&[0x60, 0, 0, 0]);
        ip.extend_from_slice(&(l4.len() as u16).to_be_bytes());
        ip.push(next_header);
        ip.push(64); // hop limit
        ip.extend_from_slice(&src);
        ip.extend_from_slice(&dst);
        ip.extend_from_slice(l4);
        ip
    }

    fn ports(src: u16, dst: u16) -> Vec<u8> {
        let mut l4 = Vec::new();
        l4.extend_from_slice(&src.to_be_bytes());
        l4.extend_from_slice(&dst.to_be_bytes());
        l4
    }

    fn tcp(src: u16, dst: u16, flags: u8) -> Vec<u8> {
        let mut l4 = ports(src, dst);
        l4.extend_from_slice(&[0u8; 8]);
        l4.push(0x50); // data offset = 5 words
        l4.push(flags);
        l4.extend_from_slice(&[0u8; 6]);
        l4
    }

    fn assert_port_rule(info: &L3Info, protocol: u8, port: u16, blocked: bool) {
        let mut fields = MatchFields::default();
        info.write_match_fields(&mut fields);
        let mut rule = crate::RuleEntry {
            action: crate::ACTION_BLOCK,
            rule_index: 1,
            protocol,
            dst_port_count: 1,
            ..Default::default()
        };
        rule.dst_ports[0] = port.to_be();
        let decision = crate::evaluate(&[rule], 1, &fields, crate::ACTION_PASS);
        assert_eq!(decision.action == crate::ACTION_BLOCK, blocked);
        assert_eq!(decision.rule_id, u32::from(blocked));
    }

    #[test]
    fn u_parse_single_vlan_ipv4_tcp() {
        let mut frame = eth(ETH_P_8021Q);
        frame.extend_from_slice(&vlan(100, ETH_P_IP));
        frame.extend_from_slice(&ipv4(
            IPPROTO_TCP,
            0x4000,
            [10, 0, 0, 1],
            [10, 0, 0, 2],
            &ports(12345, 80),
        ));

        let info = parse_ip(&frame[..]).expect("single VLAN IPv4 TCP");
        assert_eq!(info.family, FAMILY_IPV4);
        assert_eq!(info.src[..4], [10, 0, 0, 1]);
        assert_eq!(info.dst[..4], [10, 0, 0, 2]);
        assert_eq!(info.src[4..], [0u8; 12]);
        assert_eq!(u16::from_be(info.src_port), 12345);
        assert_eq!(u16::from_be(info.dst_port), 80);
        assert_eq!(info.protocol, IPPROTO_TCP);
        assert_eq!(info.l4.status, L4_PORTS_ONLY);
        assert_eq!(info.l4.tcp_flags(), None);
        assert_eq!(info.frag, FRAG_NONE);
    }

    #[test]
    fn u_parse_double_vlan_ipv6_udp() {
        let src = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let dst = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        let mut frame = eth(ETH_P_8021AD);
        frame.extend_from_slice(&vlan(100, ETH_P_8021Q));
        frame.extend_from_slice(&vlan(200, ETH_P_IPV6));
        frame.extend_from_slice(&ipv6(IPPROTO_UDP, src, dst, &ports(5000, 53)));

        let info = parse_ip(&frame[..]).expect("QinQ IPv6 UDP");
        assert_eq!(info.family, FAMILY_IPV6);
        assert_eq!(info.src, src);
        assert_eq!(info.dst, dst);
        assert_eq!(u16::from_be(info.src_port), 5000);
        assert_eq!(u16::from_be(info.dst_port), 53);
        assert_eq!(info.protocol, IPPROTO_UDP);
        assert_eq!(info.l4.status, L4_PORTS_ONLY);
    }

    #[test]
    fn u_parse_three_vlan_tags_are_rejected() {
        let mut frame = eth(ETH_P_8021Q);
        frame.extend_from_slice(&vlan(1, ETH_P_8021Q));
        frame.extend_from_slice(&vlan(2, ETH_P_8021Q));
        frame.extend_from_slice(&vlan(3, ETH_P_IP));
        frame.extend_from_slice(&ipv4(
            IPPROTO_UDP,
            0,
            [10, 0, 0, 1],
            [10, 0, 0, 2],
            &ports(1, 2),
        ));
        assert_eq!(
            parse_ip(&frame[..]).unwrap_err(),
            ParseError::UnsupportedEtherType
        );
    }

    #[test]
    fn u_parse_non_first_fragment_has_no_ports() {
        // Offset field 185 -> the fragment starts in the middle of the payload.
        let frame = {
            let mut frame = eth(ETH_P_IP);
            frame.extend_from_slice(&ipv4(
                IPPROTO_UDP,
                185,
                [10, 0, 0, 1],
                [10, 0, 0, 2],
                &ports(4000, 5000),
            ));
            frame
        };
        let info = parse_ip(&frame[..]).expect("non-first fragment is accepted");
        assert_eq!(info.src_port, 0);
        assert_eq!(info.dst_port, 0);
        assert_eq!(info.protocol, IPPROTO_UDP);
    }

    #[test]
    fn u_parse_first_fragment_parses_ports() {
        let mut frame = eth(ETH_P_IP);
        frame.extend_from_slice(&ipv4(
            IPPROTO_UDP,
            0x2000, // MF set, offset 0
            [10, 0, 0, 1],
            [10, 0, 0, 2],
            &ports(4000, 5000),
        ));
        let info = parse_ip(&frame[..]).expect("first fragment is accepted");
        assert_eq!(u16::from_be(info.src_port), 4000);
        assert_eq!(u16::from_be(info.dst_port), 5000);
        assert_eq!(info.frag, FRAG_FIRST);
        assert_eq!(info.frag_id, 1);
        assert_eq!(info.frag_off, 0);
    }

    #[test]
    fn u_parse_truncated_frames_are_rejected() {
        assert_eq!(
            parse_ip(&[0u8; 10][..]).unwrap_err(),
            ParseError::ShortEthernet
        );

        let mut vlan_frame = eth(ETH_P_8021Q);
        vlan_frame.extend_from_slice(&[0, 1]);
        assert_eq!(
            parse_ip(&vlan_frame[..]).unwrap_err(),
            ParseError::ShortVlan
        );

        let mut short_ipv4 = eth(ETH_P_IP);
        short_ipv4.extend_from_slice(&[0u8; 19]);
        assert_eq!(
            parse_ip(&short_ipv4[..]).unwrap_err(),
            ParseError::ShortIpHeader
        );

        let mut short_ipv6 = eth(ETH_P_IPV6);
        short_ipv6.extend_from_slice(&[0u8; 39]);
        assert_eq!(
            parse_ip(&short_ipv6[..]).unwrap_err(),
            ParseError::ShortIpHeader
        );

        // ihl says six words but only five are present.
        let mut options_truncated = eth(ETH_P_IP);
        options_truncated.extend_from_slice(&[0x46; 20]);
        assert_eq!(
            parse_ip(&options_truncated[..]).unwrap_err(),
            ParseError::ShortIpv4Options
        );
    }

    #[test]
    fn u_parse_truncated_l4_keeps_the_packet() {
        let mut frame = eth(ETH_P_IP);
        frame.extend_from_slice(&ipv4(IPPROTO_TCP, 0, [10, 0, 0, 1], [10, 0, 0, 2], &[]));

        let info = parse_ip(&frame[..]).expect("IP header alone is enough");
        assert_eq!(info.src_port, 0);
        assert_eq!(info.dst_port, 0);
        assert_eq!(info.protocol, IPPROTO_TCP);
        assert_eq!(info.l4.status, L4_TRUNCATED);
        assert!(!info.l4.ports_available());
        assert_eq!(info.l4.tcp_flags(), None);
    }

    #[test]
    fn u_parse_ip_total_length_limits_l4_reads() {
        let mut frame = eth(ETH_P_IP);
        frame.extend_from_slice(&ipv4(
            IPPROTO_TCP,
            0,
            [10, 0, 0, 1],
            [10, 0, 0, 2],
            &tcp(12345, 443, 0x12),
        ));
        assert_eq!(parse_ip(&frame[..]).unwrap().l4.tcp_flags(), Some(0x12));
        // Keep the captured TCP bytes but advertise only the four port bytes.
        frame[16..18].copy_from_slice(&24u16.to_be_bytes());

        let info = parse_ip(&frame[..]).expect("short declared payload is accepted");
        assert_eq!(u16::from_be(info.dst_port), 443);
        assert_eq!(info.l4.status, L4_PORTS_ONLY);
        assert!(info.l4.ports_available());
        assert_eq!(info.l4.dst_port, info.dst_port);
        assert_eq!(info.l4.tcp_flags(), None);

        // Keep accepting the L3 header and preserve the observation port.
        frame[16..18].copy_from_slice(&19u16.to_be_bytes());
        let info = parse_ip(&frame[..]).expect("captured IPv4 header is accepted");
        assert_eq!(u16::from_be(info.dst_port), 443);
        assert_eq!(info.l4.status, L4_TRUNCATED);
        assert_eq!(info.l4.dst_port, 0);
        assert_port_rule(&info, IPPROTO_TCP, 443, true);
    }

    #[test]
    fn u_parse_ipv6_declared_and_captured_lengths_bound_transport() {
        let mut frame = eth(ETH_P_IPV6);
        frame.extend_from_slice(&ipv6(IPPROTO_TCP, [0; 16], [1; 16], &tcp(80, 443, 0x02)));
        let full = parse_ip(&frame[..]).unwrap();
        assert_eq!(full.l4.tcp_flags(), Some(0x02));

        let partial = parse_ip(&frame[..frame.len() - 1]).unwrap();
        assert_eq!(partial.l4.status, L4_PORTS_ONLY);
        assert_eq!(partial.l4.tcp_flags(), None);
        assert_port_rule(&partial, IPPROTO_TCP, 443, true);

        frame[18..20].copy_from_slice(&3u16.to_be_bytes());
        let padding = parse_ip(&frame[..]).unwrap();
        assert_eq!(padding.l4.status, L4_TRUNCATED);
        assert_eq!(padding.l4.tcp_flags(), None);
        assert_port_rule(&padding, IPPROTO_TCP, 443, true);
    }

    #[test]
    fn u_parse_ipv6_fragment_extension_is_bounded_and_exposes_inner_l4() {
        let mut frame = eth(ETH_P_IPV6);
        let mut payload = Vec::new();
        payload.extend_from_slice(&[IPV6_NEXT_AH, 0, 0, 0, 0, 0, 0, 0]);
        payload.extend_from_slice(&[
            IPV6_NEXT_FRAGMENT,
            2,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ]);
        payload.extend_from_slice(&[IPV6_NEXT_DEST, 0, 0, 1, 0, 0, 0x12, 0x34]);
        payload.extend_from_slice(&[IPPROTO_TCP, 0, 0, 0, 0, 0, 0, 0]);
        payload.extend_from_slice(&tcp(5000, 443, 0x18));
        frame.extend_from_slice(&ipv6(IPV6_NEXT_HOP_BY_HOP, [0; 16], [1; 16], &payload));

        let info = parse_ip(&frame[..]).expect("IPv6 first fragment is accepted");
        assert_eq!(info.protocol, IPPROTO_TCP);
        assert_eq!(info.frag, FRAG_FIRST);
        assert_eq!(info.frag_id, 0x1234);
        assert_eq!(info.frag_protocol, IPV6_NEXT_DEST);
        assert_eq!(u16::from_be(info.dst_port), 443);
        assert_eq!(info.l4.protocol, IPPROTO_TCP);
        assert_eq!(u16::from_be(info.l4.dst_port), 443);
        assert_eq!(info.l4.tcp_flags(), Some(0x18));
        assert_port_rule(&info, IPPROTO_TCP, 443, true);

        // ESP stops the walk even with a complete Fragment header later in the frame.
        frame[ETH_HDR_LEN + IPV6_HDR_LEN] = 50;
        assert_eq!(parse_ip(&frame[..]).unwrap().frag, FRAG_NONE);
    }

    #[test]
    fn u_parse_ipv6_non_first_fragment_hides_l4_fields() {
        let mut frame = eth(ETH_P_IPV6);
        let payload = [IPPROTO_TCP, 0, 0, 8 << 3, 0, 0, 0x12, 0x35, 1, 2, 3, 4];
        frame.extend_from_slice(&ipv6(IPV6_NEXT_FRAGMENT, [0; 16], [1; 16], &payload));

        let info = parse_ip(&frame[..]).expect("IPv6 non-first fragment is accepted");
        assert_eq!(info.protocol, IPPROTO_TCP);
        assert_eq!(info.frag_protocol, IPPROTO_TCP);
        assert_eq!(info.frag, FRAG_NON_FIRST);
        assert_eq!(info.frag_off, 8);
        assert_eq!(info.frag_id, 0x1235);
        assert_eq!(info.l4.status, L4_UNAVAILABLE);
        assert_eq!(info.src_port, 0);
        assert_eq!(info.dst_port, 0);
    }

    #[test]
    fn u_parse_ipv6_fragment_walk_stops_at_eight_headers() {
        let mut frame = eth(ETH_P_IPV6);
        for preceding in [7, 8] {
            frame.truncate(ETH_HDR_LEN);
            let mut payload = Vec::new();
            for _ in 1..preceding {
                payload.extend_from_slice(&[IPV6_NEXT_DEST, 0, 0, 0, 0, 0, 0, 0]);
            }
            payload.extend_from_slice(&[IPV6_NEXT_FRAGMENT, 0, 0, 0, 0, 0, 0, 0]);
            payload.extend_from_slice(&[IPPROTO_UDP, 0, 0, 1, 0, 0, 0, 1]);
            payload.extend_from_slice(&[0, 53, 0, 54, 0, 8, 0, 0]);
            frame.extend_from_slice(&ipv6(IPV6_NEXT_DEST, [0; 16], [1; 16], &payload));

            let info = parse_ip(&frame[..]).unwrap();
            if preceding == 7 {
                assert_eq!(info.protocol, IPPROTO_UDP);
                assert_eq!(u16::from_be(info.dst_port), 54);
                assert_eq!(info.frag, FRAG_FIRST);
                assert_eq!(info.l4.status, L4_COMPLETE);
                assert_eq!(u16::from_be(info.l4.dst_port), 54);
            } else {
                assert_eq!(info.protocol, IPV6_NEXT_DEST);
                assert_eq!(info.dst_port, 0);
                assert_eq!(info.frag, FRAG_NONE);
                assert_eq!(info.l4.status, L4_UNAVAILABLE);
            }
        }
    }

    #[test]
    fn u_parse_rejects_bad_versions_and_ihl() {
        let mut wrong_version = eth(ETH_P_IP);
        wrong_version.extend_from_slice(&[0x65; 20]);
        assert_eq!(
            parse_ip(&wrong_version[..]).unwrap_err(),
            ParseError::UnsupportedIpVersion
        );

        let mut bad_ihl = eth(ETH_P_IP);
        bad_ihl.extend_from_slice(&[0x44; 20]);
        assert_eq!(parse_ip(&bad_ihl[..]).unwrap_err(), ParseError::BadIpv4Ihl);

        let mut wrong_v6 = eth(ETH_P_IPV6);
        wrong_v6.extend_from_slice(&[0x40; 40]);
        assert_eq!(
            parse_ip(&wrong_v6[..]).unwrap_err(),
            ParseError::UnsupportedIpVersion
        );
    }

    #[test]
    fn u_parse_rejects_unknown_ethertype() {
        let mut arp = eth(0x0806);
        arp.extend_from_slice(&[0u8; 28]);
        assert_eq!(
            parse_ip(&arp[..]).unwrap_err(),
            ParseError::UnsupportedEtherType
        );
    }

    #[test]
    fn u_parse_ipv6_extension_header_reports_base_protocol() {
        let mut frame = eth(ETH_P_IPV6);
        frame.extend_from_slice(&ipv6(
            0, // hop-by-hop extension header
            [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
            &[0u8; 8],
        ));
        let info = parse_ip(&frame[..]).expect("extension header is not walked");
        assert_eq!(info.protocol, 0);
        assert_eq!(info.src_port, 0);
        assert_eq!(info.dst_port, 0);
    }

    /// Directory holding the shared fixture frames and their index.
    fn fixtures_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../probe/tests/fixtures/frames")
    }

    /// Parses a textual address into the left-aligned 16-byte ABI form.
    fn fixture_addr(family: u8, text: &str) -> [u8; 16] {
        let mut addr = [0u8; 16];
        if family == FAMILY_IPV4 {
            let parsed: std::net::Ipv4Addr = text.parse().expect("IPv4 fixture address");
            addr[..4].copy_from_slice(&parsed.octets());
        } else {
            let parsed: std::net::Ipv6Addr = text.parse().expect("IPv6 fixture address");
            addr.copy_from_slice(&parsed.octets());
        }
        addr
    }

    /// Replays every row of `index.tsv` through [`parse_ip`].
    ///
    /// The same frames are reused by the future L3 replay, so the expected
    /// values live in the table instead of being duplicated per test.
    #[test]
    fn u_parse_fixture_table_matches_the_index() {
        let dir = fixtures_dir();
        let index = std::fs::read_to_string(dir.join("index.tsv")).expect("read fixture index");
        let mut seen = 0usize;

        for raw in index.lines() {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 8, "index row must have 8 columns: {line}");

            let file = cols[0];
            let bytes =
                std::fs::read(dir.join(file)).unwrap_or_else(|err| panic!("read {file}: {err}"));
            let parsed = parse_ip(&bytes[..]);

            if cols[7] != "1" {
                assert!(parsed.is_err(), "{file} must be rejected, got {parsed:?}");
                seen += 1;
                continue;
            }

            let info = parsed.unwrap_or_else(|err| panic!("{file} must parse, got {err:?}"));
            let family: u8 = cols[1].parse().expect("family column");
            assert_eq!(info.family, family, "{file}: family");
            assert_eq!(info.src, fixture_addr(family, cols[2]), "{file}: src");
            assert_eq!(info.dst, fixture_addr(family, cols[3]), "{file}: dst");
            assert_eq!(
                u16::from_be(info.src_port),
                cols[4].parse::<u16>().expect("sport"),
                "{file}: sport"
            );
            assert_eq!(
                u16::from_be(info.dst_port),
                cols[5].parse::<u16>().expect("dport"),
                "{file}: dport"
            );
            assert_eq!(
                info.protocol,
                cols[6].parse::<u8>().expect("proto"),
                "{file}: proto"
            );
            seen += 1;
        }

        assert_eq!(seen, 16, "fixture index must cover all 16 frames");
    }
}
