use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::IpAddr,
};

use probe_testkit::csv::{AggRow, CsvTable};
use serde::Serialize;

use crate::{frame::Tuple, scenario::Prefix};

pub const HEADER: &str = "window_start_ms,window_end_ms,iface,direction,src_prefix,dst_addr,dst_port,protocol,action,rule_id,count,first_seen_ms,last_seen_ms,sample_dropped,degraded,window_complete";

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct Key {
    pub src_prefix: String,
    pub dst_addr: IpAddr,
    pub dst_port: u16,
    pub protocol: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}
impl Key {
    pub fn project(t: Tuple, p: Prefix, action: Option<String>) -> Self {
        Self {
            src_prefix: format!("{}/{}", p.network(t.src), p.bits(t.src)),
            dst_addr: t.dst,
            dst_port: t.dport,
            protocol: t.protocol,
            action,
        }
    }
}
pub type Counts = BTreeMap<Key, BTreeMap<u64, u64>>;

#[derive(Default)]
pub struct Filter {
    pub iface: Option<String>,
    pub from: Option<u64>,
    pub to: Option<u64>,
    pub action: Option<String>,
}
impl Filter {
    pub fn includes(&self, time: u64) -> bool {
        self.from.is_none_or(|lo| time >= lo) && self.to.is_none_or(|hi| time < hi)
    }
}

pub struct Observed {
    pub counts: Counts,
    pub first: Option<u64>,
    pub tail: Option<u64>,
}
pub fn bad(s: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s.into())
}
pub fn add(n: &mut u64, value: u64) -> io::Result<()> {
    *n = n
        .checked_add(value)
        .ok_or_else(|| bad("aggregate count overflow"))?;
    Ok(())
}

fn key(row: &AggRow, check_action: bool) -> io::Result<Key> {
    let (addr, bits) = row
        .src_prefix
        .split_once('/')
        .ok_or_else(|| bad("src_prefix"))?;
    let ip: IpAddr = addr.parse().map_err(|_| bad("src_prefix"))?;
    let n: u8 = bits.parse().map_err(|_| bad("prefix length"))?;
    let dst: IpAddr = row.dst_addr.parse().map_err(|_| bad("dst_addr"))?;
    if ip.is_ipv4() != dst.is_ipv4()
        || n > if ip.is_ipv4() { 32 } else { 128 }
        || crate::model::mask(ip, n) != ip
    {
        return Err(bad("invalid prefix or family"));
    }
    if row.iface.is_empty()
        || !matches!(row.direction.as_str(), "ingress" | "unknown")
        || !matches!(row.action.as_str(), "pass" | "block")
        || row.count == 0
        || row.first_seen_ms > row.last_seen_ms
        || row.first_seen_ms < row.window_start_ms
        // Probe floors both the last packet and the exclusive boundary to ms.
        || row.last_seen_ms > row.window_end_ms
    {
        return Err(bad("invalid metadata, count or timestamps"));
    }
    Ok(Key {
        src_prefix: format!("{ip}/{n}"),
        dst_addr: dst,
        dst_port: row.dst_port,
        protocol: row.protocol,
        action: check_action.then(|| format!("{}:{}", row.action, row.rule_id)),
    })
}

pub fn collect(table: &CsvTable, filter: &Filter, width: u64) -> io::Result<Observed> {
    if table
        .header
        .iter()
        .map(String::as_str)
        .ne(HEADER.split(','))
    {
        return Err(bad("expected aggregates.csv header (16 columns)"));
    }
    let mut counts = Counts::new();
    let mut windows = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut sum = 0;
    let mut iface = None;
    for (i, record) in table.rows.iter().enumerate() {
        let context = |e: io::Error| bad(format!("CSV record {}: {e}", i + 2));
        let r = AggRow::from_record(&table.header, record).map_err(context)?;
        let k = key(&r, filter.action.is_some()).map_err(context)?;
        let w = r.window_start_ms;
        if !filter.includes(w) || filter.iface.as_ref().is_some_and(|v| *v != r.iface) {
            continue;
        }
        if iface.get_or_insert(r.iface.clone()) != &r.iface {
            return Err(bad("multiple interfaces: specify --iface"));
        }
        if width == 0 || w.checked_add(width) != Some(r.window_end_ms) {
            return Err(context(bad("wrong --window-ms")));
        }
        if windows
            .insert(w, r.window_complete)
            .is_some_and(|b| b != r.window_complete)
        {
            return Err(context(bad("mixed window_complete")));
        }
        if !seen.insert((w, k.clone(), r.direction, r.action, r.rule_id)) {
            return Err(context(bad("duplicate aggregate row")));
        }
        if r.window_complete {
            add(&mut sum, r.count)?;
            add(counts.entry(k).or_default().entry(w).or_default(), r.count)?;
        }
    }
    let first = windows.keys().next().copied();
    let mut tail = None;
    if let Some(anchor) = first {
        for (&t, &complete) in &windows {
            if tail.is_some() || !(t - anchor).is_multiple_of(width) {
                return Err(bad("non-tail incomplete window or misaligned start"));
            }
            if !complete {
                tail = Some(t)
            }
        }
    }
    Ok(Observed {
        counts,
        first,
        tail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gt10_cross_check() {
        let table = probe_testkit::frames::FrameTable::load(probe_testkit::frames_dir()).unwrap();
        assert_eq!(table.specs.len(), 16);
        let mut accepted = 0;
        for spec in table.specs {
            let actual = crate::frame::parse(&spec.bytes);
            assert_eq!(actual.is_ok(), spec.accept, "{}", spec.file);
            if spec.accept {
                accepted += 1;
                let t = actual.unwrap();
                assert_eq!(t.src.to_string(), spec.src.unwrap());
                assert_eq!(t.sport, spec.sport);
                let k = Key::project(t, Prefix(24, 64), None);
                let prefix = match spec.family {
                    Some(4) => "10.0.0.0/24",
                    Some(6) => "fd00::/64",
                    _ => panic!("missing family"),
                };
                assert_eq!(k.src_prefix, prefix);
                assert_eq!(k.dst_addr.to_string(), spec.dst.unwrap());
                assert_eq!((k.dst_port, k.protocol), (spec.dport, spec.protocol));
            }
        }
        assert_eq!(accepted, 9);
    }
}
