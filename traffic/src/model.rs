use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::Deserialize;

use crate::frame::Tuple;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
pub struct Addresses(pub IpAddr, pub IpAddr);

pub fn mask(ip: IpAddr, bits: u8) -> IpAddr {
    match ip {
        IpAddr::V4(v) => {
            Ipv4Addr::from(v.to_bits() & !u32::MAX.checked_shr(bits.into()).unwrap_or(0)).into()
        }
        IpAddr::V6(v) => {
            Ipv6Addr::from(v.to_bits() & !u128::MAX.checked_shr(bits.into()).unwrap_or(0)).into()
        }
    }
}

impl TryFrom<String> for Addresses {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        let parse = |a: &str| a.parse::<IpAddr>().map_err(|_| "invalid IP");
        if let Some((host, bits)) = s.split_once('/') {
            let host = parse(host)?;
            let n = bits.parse::<u8>().map_err(|_| "invalid prefix")?;
            let start = mask(host, n);
            let end = match start {
                IpAddr::V4(v) if n <= 32 => IpAddr::from(Ipv4Addr::from(
                    v.to_bits() | u32::MAX.checked_shr(n.into()).unwrap_or(0),
                )),
                IpAddr::V6(v) if n <= 128 => IpAddr::from(Ipv6Addr::from(
                    v.to_bits() | u128::MAX.checked_shr(n.into()).unwrap_or(0),
                )),
                _ => return Err("invalid prefix"),
            };
            return Ok(Self(start, end));
        }
        let (a, b) = s.split_once('-').unwrap_or((&s, &s));
        let (a, b) = (parse(a)?, parse(b)?);
        if a.is_ipv4() != b.is_ipv4() || a > b {
            return Err("invalid address range");
        }
        Ok(Self(a, b))
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Number {
    Int(u16),
    Text(String),
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(try_from = "Number")]
pub struct Ports(pub u16, pub u16);

impl TryFrom<Number> for Ports {
    type Error = &'static str;
    fn try_from(n: Number) -> Result<Self, Self::Error> {
        let (a, b) = match n {
            Number::Int(v) => (v, v),
            Number::Text(s) => {
                let (a, b) = s.split_once('-').unwrap_or((&s, &s));
                (
                    a.parse().map_err(|_| "invalid port")?,
                    b.parse().map_err(|_| "invalid port")?,
                )
            }
        };
        if a > b {
            return Err("reversed port range");
        }
        Ok(Self(a, b))
    }
}

// SplitMix64, indexed by seed, field and packet ordinal.
pub fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Distribution {
    #[default]
    Roundrobin,
    Uniform,
    Zipf,
}

impl Distribution {
    fn index(self, max: u128, n: u64, seed: u64) -> u128 {
        if max == 0 {
            return 0;
        }
        if matches!(self, Self::Roundrobin) {
            return (n as u128)
                .checked_rem(max.wrapping_add(1))
                .unwrap_or(n as u128);
        }
        let mut rand = mix(seed.wrapping_add(n));
        if matches!(self, Self::Uniform) {
            let value = ((rand as u128) << 64) | u128::from(mix(rand));
            return value.checked_rem(max.wrapping_add(1)).unwrap_or(value);
        }
        // Zipf(1): sample a power-of-two bucket, then accept with probability base/rank.
        let buckets = max.saturating_add(1).ilog2() + 1;
        loop {
            let base = 1u128 << (rand % u64::from(buckets));
            rand = mix(rand);
            let offset = (((rand as u128) << 64) | u128::from(mix(rand))) & (base - 1);
            let rank = base + offset;
            rand = mix(mix(rand));
            if rank - 1 <= max && (rand as f64) * (rank as f64) < (u64::MAX as f64) * (base as f64)
            {
                return rank - 1;
            }
        }
    }
    fn port(self, ports: Ports, n: u64, seed: u64) -> u16 {
        ports.0 + self.index((ports.1 - ports.0).into(), n, seed) as u16
    }
    fn ip(self, range: Addresses, n: u64, seed: u64) -> IpAddr {
        match (range.0, range.1) {
            (IpAddr::V4(a), IpAddr::V4(b)) => Ipv4Addr::from(
                a.to_bits() + self.index((b.to_bits() - a.to_bits()).into(), n, seed) as u32,
            )
            .into(),
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                Ipv6Addr::from(a.to_bits() + self.index(b.to_bits() - a.to_bits(), n, seed)).into()
            }
            _ => range.0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dist {
    src: Distribution,
    sport: Distribution,
    dport: Distribution,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct L3 {
    pub family: u8,
    pub src: Addresses,
    pub dst: Addresses,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct L4 {
    pub proto: String,
    #[serde(default)]
    pub sport: Ports,
    #[serde(default)]
    pub dport: Ports,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Fixed,
    Zeros,
    Seq,
    Random,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Payload {
    pub size: u16,
    pub kind: Kind,
}
impl Default for Payload {
    fn default() -> Self {
        Self {
            size: 64,
            kind: Kind::Fixed,
        }
    }
}
impl Payload {
    pub fn bytes(&self, seq: u64, seed: u64) -> Vec<u8> {
        let mut data = vec![0; self.size.into()];
        match self.kind {
            Kind::Fixed => data.fill(0x41),
            Kind::Zeros => {}
            Kind::Seq => {
                if let Some(head) = data.get_mut(..4) {
                    head.copy_from_slice(&(seq as u32).to_be_bytes())
                }
            }
            Kind::Random => {
                for (i, chunk) in data.chunks_mut(8).enumerate() {
                    chunk.copy_from_slice(
                        &mix(seed ^ mix(seq) ^ i as u64).to_be_bytes()[..chunk.len()],
                    );
                }
            }
        }
        data
    }
}

#[derive(Debug)]
pub struct Flow {
    pub ip: L3,
    pub ports: L4,
    pub protocol: u8,
    pub dist: Dist,
    pub payload: Payload,
    pub ethernet: crate::frame::Ethernet,
}
impl Flow {
    pub fn tuple(&self, n: u64, seed: u64) -> Tuple {
        Tuple {
            src: self.dist.src.ip(self.ip.src, n, seed),
            dst: Distribution::Roundrobin.ip(self.ip.dst, n, seed),
            sport: self.dist.sport.port(self.ports.sport, n, mix(seed)),
            dport: self.dist.dport.port(self.ports.dport, n, mix(mix(seed))),
            protocol: self.protocol,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_ranges() {
        for (value, end) in [
            ("::/0", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            ("127.0.0.1/30", "127.0.0.3"),
        ] {
            let a = Addresses::try_from(value.to_string()).unwrap();
            assert_eq!(a.1.to_string(), end);
            for mode in [
                Distribution::Roundrobin,
                Distribution::Uniform,
                Distribution::Zipf,
            ] {
                for i in 0..100 {
                    assert!((a.0..=a.1).contains(&mode.ip(a, i, 42)))
                }
            }
        }
        assert!(Addresses::try_from("10.0.0.1/33".to_string()).is_err());
        assert_eq!(
            Payload {
                size: 4,
                kind: Kind::Seq
            }
            .bytes(123, 42),
            123u32.to_be_bytes()
        );
    }
}
