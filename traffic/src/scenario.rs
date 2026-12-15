use std::{io, net::IpAddr};

use serde::Deserialize;
use toml::Spanned;

use crate::{
    frame::{self, Ethernet, Tuple},
    model::*,
};

pub const MAX_RATE: u64 = 1_000_000;
pub const MAX_THREADS: u16 = 64;
#[derive(Debug, Clone, Copy)]
pub struct Prefix(pub u8, pub u8);
impl Prefix {
    pub fn bits(self, ip: IpAddr) -> u8 {
        if ip.is_ipv4() { self.0 } else { self.1 }
    }
    pub fn network(self, ip: IpAddr) -> IpAddr {
        mask(ip, self.bits(ip))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Label(pub Addresses, pub Addresses, pub Ports, pub u8);
impl Label {
    fn overlaps(self, b: Self) -> bool {
        self.3 == b.3
            && self.0.0 <= b.0.1
            && b.0.0 <= self.0.1
            && self.1.0 <= b.1.1
            && b.1.0 <= self.1.1
            && self.2.0 <= b.2.1
            && b.2.0 <= self.2.1
    }
    pub fn contains(self, t: Tuple, p: Prefix) -> bool {
        let src = p.network(t.src);
        self.overlaps(Self(
            Addresses(src, src),
            Addresses(t.dst, t.dst),
            Ports(t.dport, t.dport),
            t.protocol,
        ))
    }
}

#[derive(Clone)]
pub struct Scenario {
    pub rate: u64,
    pub seed: u64,
    pub threads: u16,
    pub profiles: Vec<Profile>,
    pub prefix: Prefix,
    pub warnings: Vec<String>,
}
impl Scenario {
    /// Build one scenario per sender thread with disjoint 5-tuple slices.
    ///
    /// Fixtures are rejected when `threads > 1` because they cannot be
    /// partitioned; single-thread runs keep the original scenario unchanged.
    pub fn partitioned(&self, threads: u16) -> Result<Vec<Scenario>, String> {
        if threads == 0 || threads > MAX_THREADS {
            return Err(format!("threads must be in 1..={MAX_THREADS}"));
        }
        if threads == 1 {
            return Ok(vec![self.clone()]);
        }
        let mut out: Vec<Scenario> = (0..threads)
            .map(|_| Scenario {
                rate: self.rate,
                seed: self.seed,
                threads,
                profiles: Vec::with_capacity(self.profiles.len()),
                prefix: self.prefix,
                warnings: vec![],
            })
            .collect();
        for p in &self.profiles {
            let Some(flow) = &p.flow else {
                return Err(format!(
                    "{}: fixtures cannot be partitioned across threads",
                    p.name
                ));
            };
            let flows = flow.partition(threads).ok_or_else(|| {
                format!(
                    "{}: no varying 5-tuple field has at least {threads} values",
                    p.name
                )
            })?;
            for (i, f) in flows.into_iter().enumerate() {
                out[i].profiles.push(Profile {
                    name: p.name.clone(),
                    weight: p.weight,
                    flow: Some(f),
                    labels: p.labels.clone(),
                    files: p.files.clone(),
                    fixtures: p.fixtures.clone(),
                });
            }
        }
        Ok(out)
    }
}
#[derive(Clone)]
pub struct Profile {
    pub name: String,
    pub weight: u32,
    pub flow: Option<Flow>,
    pub labels: Vec<Label>,
    pub files: Vec<String>,
    fixtures: Vec<Option<Tuple>>,
}
impl Profile {
    pub fn tuple(&self, n: u64, seed: u64) -> Option<Tuple> {
        match &self.flow {
            Some(f) => Some(f.tuple(n, seed)),
            None => self.fixtures[n as usize % self.fixtures.len()],
        }
    }
    pub fn udp(&self) -> Result<&Flow, String> {
        let error = |s: &str| format!("{}: UDP requires {s}", self.name);
        let f = self
            .flow
            .as_ref()
            .ok_or_else(|| error("parameterized profile"))?;
        if f.protocol != 17 || f.ethernet.vlan != 0 {
            return Err(error("l4.proto=udp, no VLAN"));
        }
        for a in [f.ip.src, f.ip.dst] {
            if !a.0.is_loopback() || !a.1.is_loopback() || a.0 != a.1 {
                return Err(error("single loopback l3.src and l3.dst"));
            }
        }
        Ok(f)
    }
}
fn one() -> u32 {
    1
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    seed: u64,
    rate_pps: u64,
    #[serde(default = "one")]
    threads: u32,
    profile: Vec<Spanned<Raw>>,
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct L2 {
    src: Option<String>,
    dst: Option<String>,
    vlan: u16,
    outer_vlan: u16,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: String,
    #[serde(default = "one")]
    weight: u32,
    l2: Option<L2>,
    l3: Option<L3>,
    l4: Option<L4>,
    dist: Option<Dist>,
    payload: Option<Payload>,
    fixtures: Option<Vec<String>>,
}
fn mac(s: Option<String>) -> Option<[u8; 6]> {
    let Some(s) = s else { return Some([0; 6]) };
    let parts = s
        .split(':')
        .map(|v| {
            if v.len() == 2 {
                u8::from_str_radix(v, 16).ok()
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    parts.try_into().ok()
}
impl Raw {
    fn validate(
        self,
        p: Prefix,
        warnings: &mut Vec<String>,
        table: Option<&probe_testkit::frames::FrameTable>,
    ) -> Result<Profile, &'static str> {
        let mut profile = Profile {
            name: self.name,
            weight: self.weight,
            flow: None,
            labels: vec![],
            files: vec![],
            fixtures: vec![],
        };
        if profile.name.trim().is_empty() {
            return Err("name is empty");
        }
        if self.weight == 0 {
            return Err("weight must be positive");
        }
        if let Some(names) = self.fixtures {
            if names.is_empty()
                || self.l2.is_some()
                || self.l3.is_some()
                || self.l4.is_some()
                || self.dist.is_some()
                || self.payload.is_some()
            {
                return Err("fixtures must be nonempty and exclusive");
            }
            profile.files = names;
            for name in &profile.files {
                let spec = table
                    .and_then(|t| t.specs.iter().find(|s| &s.file == name))
                    .ok_or("fixtures unknown file")?;
                let t = frame::parse(&spec.bytes).ok();
                profile.fixtures.push(t);
                if let Some(t) = t {
                    let s = p.network(t.src);
                    profile.labels.push(Label(
                        Addresses(s, s),
                        Addresses(t.dst, t.dst),
                        Ports(t.dport, t.dport),
                        t.protocol,
                    ));
                }
            }
            return Ok(profile);
        }
        let l = self.l2.unwrap_or_default();
        if l.src.is_some() || l.dst.is_some() {
            warnings.push(format!("{}: UDP ignores custom MAC", profile.name))
        }
        let ethernet = Ethernet {
            src: mac(l.src).ok_or("l2.src invalid MAC")?,
            dst: mac(l.dst).ok_or("l2.dst invalid MAC")?,
            vlan: l.vlan,
            outer_vlan: l.outer_vlan,
        };
        if l.vlan > 4094 || l.outer_vlan > 4094 || (l.outer_vlan > 0 && l.vlan == 0) {
            return Err("l2.vlan invalid VLAN stack");
        }
        let ip = self.l3.ok_or("l3 required")?;
        for a in [ip.src, ip.dst] {
            if ip.family != if a.0.is_ipv4() { 4 } else { 6 } {
                return Err("l3.family mismatch");
            }
        }
        let ports = self.l4.ok_or("l4 required")?;
        let protocol = match ports.proto.as_str() {
            "tcp" => 6,
            "udp" => 17,
            "icmp" => {
                if ip.family == 4 {
                    1
                } else {
                    58
                }
            }
            _ => return Err("l4.proto unsupported"),
        };
        for (range, msg) in [
            (ports.sport, "l4.sport invalid"),
            (ports.dport, "l4.dport invalid"),
        ] {
            if if matches!(protocol, 6 | 17) {
                range.0 == 0
            } else {
                range.1 != 0
            } {
                return Err(msg);
            }
        }
        let payload = self.payload.unwrap_or_default();
        if matches!(payload.kind, Kind::Seq) && payload.size < 4 {
            return Err("payload.size too small for seq");
        }
        let f = Flow {
            ip,
            ports,
            protocol,
            ethernet,
            dist: self.dist.unwrap_or_default(),
            payload,
        };
        frame::build(ethernet, f.tuple(0, 0), &f.payload.bytes(0, 0))
            .map_err(|_| "payload.size exceeds MTU")?;
        let s = f.ip.src;
        if s.0 != s.1 && p.bits(s.0) < if s.0.is_ipv4() { 32 } else { 128 } {
            warnings.push(format!(
                "{}: source prefix may merge addresses",
                profile.name
            ))
        }
        profile.labels.push(Label(
            Addresses(p.network(s.0), p.network(s.1)),
            f.ip.dst,
            f.ports.dport,
            protocol,
        ));
        profile.flow = Some(f);
        Ok(profile)
    }
}

pub fn load(text: &str, prefix: Prefix, strict: bool) -> io::Result<Scenario> {
    let error = |off: usize, msg: &str| {
        let before = &text[..text.floor_char_boundary(off)];
        let line =
            before.lines().count() + usize::from(before.is_empty() || before.ends_with('\n'));
        let col = before
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count()
            + 1;
        io::Error::new(io::ErrorKind::InvalidInput, format!("{line}:{col}: {msg}"))
    };
    let input: Input = toml::from_str(text)
        .map_err(|e: toml::de::Error| error(e.span().map_or(0, |s| s.start), &e.to_string()))?;
    for (valid, key) in [
        ((1..=MAX_RATE).contains(&input.rate_pps), "rate_pps"),
        (
            (1..=u32::from(MAX_THREADS)).contains(&input.threads),
            "threads",
        ),
        (
            !input.profile.is_empty() && input.profile.len() <= 256,
            "profile",
        ),
    ] {
        if !valid {
            return Err(error(
                text.find(key).unwrap_or(0),
                &format!("invalid {key}"),
            ));
        }
    }
    let table = if input.profile.iter().any(|x| x.get_ref().fixtures.is_some()) {
        Some(probe_testkit::frames::FrameTable::load(
            probe_testkit::frames_dir(),
        )?)
    } else {
        None
    };
    let mut warnings = vec![];
    let mut profiles: Vec<Profile> = vec![];
    let mut total = 0u32;
    for raw in input.profile {
        let span = raw.span();
        let at = |msg: &str| {
            let field = msg.split_once(' ').map_or(msg, |v| v.0);
            let key = field.rsplit_once('.').map_or(field, |v| v.1);
            // TOML table spans may include only the header.
            let offset = text[span.start..].find(key).unwrap_or(0);
            error(span.start + offset, msg)
        };
        let profile = raw
            .into_inner()
            .validate(prefix, &mut warnings, table.as_ref())
            .map_err(at)?;
        total = total
            .checked_add(profile.weight)
            .ok_or_else(|| at("weight sum overflow"))?;
        for prev in &profiles {
            if prev.name == profile.name {
                return Err(at("name duplicated"));
            }
            if profile
                .labels
                .iter()
                .any(|a| prev.labels.iter().any(|b| a.overlaps(*b)))
            {
                let msg = format!("name label overlap: {} and {}", prev.name, profile.name);
                if strict {
                    return Err(at(&msg));
                }
                warnings.push(msg);
            }
        }
        profiles.push(profile)
    }
    Ok(Scenario {
        rate: input.rate_pps,
        seed: input.seed,
        threads: input.threads as u16,
        profiles,
        prefix,
        warnings,
    })
}
