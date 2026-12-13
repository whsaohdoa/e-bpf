use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
};

use probe_testkit::csv::CsvTable;
use serde::Serialize;

use crate::{
    observed::{self, Counts, Filter, Key, add},
    plan::Sequence,
    scenario::Scenario,
};

#[derive(Serialize, Debug)]
pub struct Summary {
    pub profile: String,
    pub sent: u64,
    pub expected: u64,
    pub counted: u64,
    pub delta: i128,
}
#[derive(Serialize, Debug)]
pub struct Difference {
    pub profile: String,
    pub window_start_ms: u64,
    pub key: Key,
    pub expected: u64,
    pub counted: u64,
    pub delta: i128,
    pub category: &'static str,
}
#[derive(Serialize, Debug)]
pub struct Report {
    pub profiles: Vec<Summary>,
    pub differences: Vec<Difference>,
    pub skipped_tail: Option<u64>,
    pub rejected: u64,
    pub empty: bool,
}
impl Report {
    pub fn code(&self) -> u8 {
        if self.empty || !self.differences.is_empty() {
            3
        } else {
            0
        }
    }
    pub fn write(&self, mut out: impl Write, json: bool) -> io::Result<()> {
        if json {
            serde_json::to_writer(&mut out, self)?;
            return writeln!(out);
        }
        for p in &self.profiles {
            writeln!(
                out,
                "profile={} sent={} expected={} counted={} delta={}",
                p.profile, p.sent, p.expected, p.counted, p.delta
            )?;
        }
        if self.empty {
            writeln!(out, "no complete aggregate rows selected")?
        }
        if let Some(t) = self.skipped_tail {
            writeln!(out, "skipped incomplete window={t}")?
        }
        if self.rejected > 0 {
            writeln!(out, "rejected={}", self.rejected)?
        }
        for d in &self.differences {
            writeln!(
                out,
                "{} profile={} window={} key={:?} expected={} counted={} delta={}",
                d.category, d.profile, d.window_start_ms, d.key, d.expected, d.counted, d.delta
            )?;
        }
        Ok(())
    }
}

type Windows = BTreeMap<u64, u64>;

// Consume the earliest compatible pair. Once a window is too old it cannot
// match any later window on the other side. Counts are never reused.
fn unmatched(mut a: Windows, mut b: Windows, tolerance: u64) -> BTreeMap<u64, i128> {
    let mut misses = BTreeMap::new();
    while let (Some((&x, &n)), Some((&y, &m))) = (a.first_key_value(), b.first_key_value()) {
        if x.abs_diff(y) > tolerance {
            if x < y {
                misses.insert(x, -i128::from(n));
                a.pop_first();
            } else {
                misses.insert(y, i128::from(m));
                b.pop_first();
            }
        } else {
            a.pop_first();
            b.pop_first();
            if n > m {
                a.insert(x, n - m);
            }
            if m > n {
                b.insert(y, m - n);
            }
        }
    }
    misses.extend(a.into_iter().map(|(w, n)| (w, -i128::from(n))));
    misses.extend(b.into_iter().map(|(w, n)| (w, i128::from(n))));
    misses
}

pub struct Options {
    pub window_ms: u64,
    pub strict: bool,
    pub filter: Filter,
    pub start_ms: Option<u64>,
}
fn invalid(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s)
}

fn owner(s: &Scenario, k: &Key) -> Option<usize> {
    let (addr, bits) = k.src_prefix.split_once('/')?;
    let src = addr.parse().ok()?;
    if s.prefix.bits(src) != bits.parse::<u8>().ok()? {
        return None;
    }
    let t = crate::frame::Tuple {
        src,
        dst: k.dst_addr,
        sport: 0,
        dport: k.dst_port,
        protocol: k.protocol,
    };
    s.profiles
        .iter()
        .position(|p| p.labels.iter().any(|a| a.contains(t, s.prefix)))
}
pub fn compare(s: &Scenario, count: u64, table: &CsvTable, opt: &Options) -> io::Result<Report> {
    let width = opt.window_ms;
    let f = &opt.filter;
    if width == 0 || matches!((f.from,f.to),(Some(a),Some(b)) if a>=b) {
        return Err(invalid("invalid window range"));
    }
    let actual = observed::collect(table, f, width)?;
    let start = opt.start_ms.or(f.from).or(actual.first).unwrap_or(0);
    if actual
        .first
        .is_some_and(|w| !w.abs_diff(start).is_multiple_of(width))
    {
        return Err(invalid("start must be a window boundary"));
    }
    let mut seq = Sequence::new(s);
    let mut profiles: Vec<_> = s
        .profiles
        .iter()
        .map(|p| Summary {
            profile: p.name.clone(),
            sent: 0,
            expected: 0,
            counted: 0,
            delta: 0,
        })
        .collect();
    let mut expected = Counts::new();
    let mut rejected = 0;
    for n in 0..count {
        // Use the same 1 ms batches as Schedule, including fractional rates.
        let elapsed = ((n + 1) * 1000).div_ceil(s.rate) - 1;
        let w = start
            .checked_add(elapsed / width * width)
            .ok_or_else(|| invalid("window overflow"))?;
        let (id, t) = seq.packet();
        profiles[id].sent += 1;
        let Some(t) = t else {
            rejected += 1;
            continue;
        };
        if !f.includes(w) || Some(w) == actual.tail {
            continue;
        }
        let key = Key::project(t, s.prefix, f.action.clone());
        let windows = expected.entry(key).or_default();
        add(windows.entry(w).or_default(), 1)?;
        profiles[id].expected += 1;
    }
    let mut differences = vec![];
    let empty = actual.counts.is_empty();
    let mut counted = actual.counts;
    let keys: BTreeSet<_> = expected.keys().chain(counted.keys()).cloned().collect();
    for key in keys {
        let id = owner(s, &key);
        let name = id.map_or("<unmatched>", |i| s.profiles[i].name.as_str());
        let plan = expected.remove(&key).unwrap_or_default();
        let seen = counted.remove(&key).unwrap_or_default();
        if let Some(i) = id {
            for n in seen.values() {
                add(&mut profiles[i].counted, *n)?;
            }
        }
        let tolerance = if opt.strict { 0 } else { width };
        for (w, delta) in unmatched(plan.clone(), seen, tolerance) {
            let expected = plan.get(&w).copied().unwrap_or(0);
            // Report counts credited to this window after matching, not reused raw rows.
            let counted = u64::try_from(i128::from(expected) + delta)
                .map_err(|_| observed::bad("credited count overflow"))?;
            let category = match (expected, counted) {
                (0, _) => "extra",
                (_, 0) => "missing",
                _ => "count",
            };
            differences.push(Difference {
                profile: name.to_owned(),
                window_start_ms: w,
                key: key.clone(),
                expected,
                counted,
                delta,
                category,
            });
        }
    }
    for p in &mut profiles {
        p.delta = i128::from(p.counted) - i128::from(p.expected);
    }
    Ok(Report {
        profiles,
        differences,
        empty,
        skipped_tail: actual.tail,
        rejected,
    })
}
#[cfg(test)]
#[path = "verify_tests.rs"]
mod tests;
