//! Offline Ethernet frames; never passed to a network device.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuple {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub sport: u16,
    pub dport: u16,
    pub protocol: u8,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Ethernet {
    pub src: [u8; 6],
    pub dst: [u8; 6],
    pub vlan: u16,
    pub outer_vlan: u16,
}

fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in bytes.chunks(2) {
        sum += u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]) as u32;
    }
    while sum > 65535 {
        sum = (sum & 65535) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn build(eth: Ethernet, t: Tuple, payload: &[u8]) -> Result<Vec<u8>, &'static str> {
    if eth.outer_vlan > 4094 || eth.vlan > 4094 || (eth.outer_vlan != 0 && eth.vlan == 0) {
        return Err("invalid VLAN stack");
    }
    let v4 = t.src.is_ipv4();
    let header = if t.protocol == 6 { 20 } else { 8 };
    if payload.len() > 1500 - header - if v4 { 20 } else { 40 } {
        return Err("packet exceeds MTU 1500");
    }
    let len = ((header + payload.len()) as u16).to_be_bytes();
    let mut body = vec![0; header];
    body[..2].copy_from_slice(&t.sport.to_be_bytes());
    body[2..4].copy_from_slice(&t.dport.to_be_bytes());
    let offset = match t.protocol {
        6 => {
            body[12..16].copy_from_slice(&[0x50, 2, 255, 255]);
            16
        }
        17 => {
            body[4..6].copy_from_slice(&len);
            6
        }
        1 | 58 if v4 == (t.protocol == 1) && t.sport == 0 && t.dport == 0 => {
            body[0] = if v4 { 8 } else { 128 };
            2
        }
        _ => return Err("invalid protocol or ports"),
    };
    body.extend(payload);
    let mut bytes = Vec::from(eth.dst);
    bytes.extend(eth.src);
    for (tag, id) in [(0x88a8u16, eth.outer_vlan), (0x8100, eth.vlan)] {
        if id != 0 {
            bytes.extend(tag.to_be_bytes());
            bytes.extend(id.to_be_bytes());
        }
    }
    let mut pseudo = match (t.src, t.dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            bytes.extend([8, 0]);
            let start = bytes.len();
            bytes.extend([0x45, 0]);
            bytes.extend(((body.len() + 20) as u16).to_be_bytes());
            bytes.extend([0, 0, 0, 0, 64, t.protocol, 0, 0]);
            bytes.extend(s.octets());
            bytes.extend(d.octets());
            let sum = checksum(&bytes[start..]);
            bytes[start + 10..start + 12].copy_from_slice(&sum.to_be_bytes());
            bytes[start + 12..].to_vec()
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            bytes.extend([0x86, 0xdd, 0x60, 0, 0, 0]);
            bytes.extend(len);
            bytes.extend([t.protocol, 64]);
            let start = bytes.len();
            bytes.extend(s.octets());
            bytes.extend(d.octets());
            bytes[start..].to_vec()
        }
        _ => return Err("mixed IP families"),
    };
    // Extra zero words in the IPv6 pseudo-header do not affect the sum.
    pseudo.extend([0, t.protocol]);
    pseudo.extend(len);
    if t.protocol == 1 {
        pseudo.clear();
    }
    pseudo.extend(&body);
    let sum = checksum(&pseudo);
    let sum = if t.protocol == 17 && sum == 0 {
        65535
    } else {
        sum
    };
    body[offset..offset + 2].copy_from_slice(&sum.to_be_bytes());
    bytes.extend(body);
    Ok(bytes)
}

pub fn parse(frame: &[u8]) -> Result<Tuple, &'static str> {
    let mut data = frame.get(12..).ok_or("short Ethernet")?;
    for _ in 0..2 {
        if !matches!(data, [0x81, 0, ..] | [0x88, 0xa8, ..]) {
            break;
        }
        data = data.get(4..).ok_or("short VLAN")?;
    }
    let (src, dst, protocol, fragment, l4) = match data {
        [8, 0, ip @ ..] if ip.len() >= 20 && ip[0] >> 4 == 4 => {
            let ihl = usize::from(ip[0] & 15) * 4;
            if ihl < 20 || ihl > ip.len() {
                return Err("invalid IPv4 IHL");
            }
            let addr = |i: usize| IpAddr::V4(Ipv4Addr::new(ip[i], ip[i + 1], ip[i + 2], ip[i + 3]));
            (
                addr(12),
                addr(16),
                ip[9],
                (ip[6] & 31) | ip[7] != 0,
                &ip[ihl..],
            )
        }
        [0x86, 0xdd, ip @ ..] if ip.len() >= 40 && ip[0] >> 4 == 6 => {
            let addr = |i: usize| {
                let mut bytes = [0; 16];
                bytes.copy_from_slice(&ip[i..i + 16]);
                IpAddr::V6(Ipv6Addr::from(bytes))
            };
            (addr(8), addr(24), ip[6], false, &ip[40..])
        }
        _ => return Err("unsupported or truncated IP header"),
    };
    // Missing ports, non-first fragments and extension headers still count.
    let (sport, dport) = if !fragment && matches!(protocol, 6 | 17) && l4.len() >= 4 {
        (
            u16::from_be_bytes([l4[0], l4[1]]),
            u16::from_be_bytes([l4[2], l4[3]]),
        )
    } else {
        (0, 0)
    };
    Ok(Tuple {
        src,
        dst,
        sport,
        dport,
        protocol,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gt05_wire_bytes() {
        for (v, protocol, ip) in [
            (
                4,
                6,
                "4500002a00000000400666cc0a0000010a00000204d2005000000000000000005002ffffeaee0000abcd",
            ),
            (
                4,
                17,
                "4500001e00000000401166cd0a0000010a00000204d20050000a3ae8abcd",
            ),
            (
                6,
                6,
                "6000000000160640fd000000000000000000000000000001fd00000000000000000000000000000204d2005000000000000000005002ffff04ed0000abcd",
            ),
            (
                6,
                17,
                "60000000000a1140fd000000000000000000000000000001fd00000000000000000000000000000204d20050000a54e6abcd",
            ),
        ] {
            let (src, dst) = if v == 4 {
                ("10.0.0.1", "10.0.0.2")
            } else {
                ("fd00::1", "fd00::2")
            };
            let t = Tuple {
                src: src.parse().unwrap(),
                dst: dst.parse().unwrap(),
                sport: 1234,
                dport: 80,
                protocol,
            };
            for (outer_vlan, tags) in [(0, "81000007"), (9, "88a8000981000007")] {
                let eth = Ethernet {
                    src: [2, 0, 0, 0, 0, 1],
                    dst: [2, 0, 0, 0, 0, 2],
                    vlan: 7,
                    outer_vlan,
                };
                let ty = if v == 4 { "0800" } else { "86dd" };
                let hex = format!("020000000002020000000001{tags}{ty}{ip}");
                let golden: Vec<_> = (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                    .collect();
                let actual = build(eth, t, &[0xab, 0xcd]).unwrap();
                assert_eq!(actual, golden);
                assert_eq!(parse(&actual), Ok(t));
                for n in 0..32 {
                    assert!(parse(&actual[..n]).is_err());
                }
            }
        }
    }
}
