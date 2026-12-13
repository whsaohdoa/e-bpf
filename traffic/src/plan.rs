use std::net::IpAddr;

use crate::{frame::Tuple, model::mix, scenario::Scenario};

pub struct Sequence<'a> {
    scenario: &'a Scenario,
    credit: Vec<i64>,
    total: i64,
    pub counts: Vec<u64>,
    pub hashes: Vec<u64>,
}
impl<'a> Sequence<'a> {
    pub fn new(scenario: &'a Scenario) -> Self {
        let size = scenario.profiles.len();
        Self {
            scenario,
            credit: vec![0; size],
            total: scenario.profiles.iter().map(|p| p.weight as i64).sum(),
            counts: vec![0; size],
            hashes: vec![0xcbf29ce484222325; size],
        }
    }
    // Smooth weighted round-robin; each profile advances its own sequence.
    pub fn packet(&mut self) -> (usize, Option<Tuple>) {
        let mut id = 0;
        for (i, p) in self.scenario.profiles.iter().enumerate() {
            self.credit[i] += i64::from(p.weight);
            if self.credit[i] > self.credit[id] {
                id = i
            }
        }
        self.credit[id] -= self.total;
        let t =
            self.scenario.profiles[id].tuple(self.counts[id], self.scenario.seed ^ mix(id as u64));
        self.counts[id] += 1;
        if let Some(t) = t {
            let h = &mut self.hashes[id];
            let mut hash = |bytes: &[u8]| {
                for &b in bytes {
                    *h = (*h ^ u64::from(b)).wrapping_mul(0x100000001b3)
                }
            };
            for addr in [t.src, t.dst] {
                match addr {
                    IpAddr::V4(a) => hash(&a.octets()),
                    IpAddr::V6(a) => hash(&a.octets()),
                }
            }
            hash(&t.sport.to_be_bytes());
            hash(&t.dport.to_be_bytes());
            hash(&[t.protocol]);
        }
        (id, t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::{Prefix, load};
    #[test]
    fn gt04_reproducible() {
        let run = |seed| {
            let mut s = load(
                include_str!("../examples/offline.toml"),
                Prefix(24, 64),
                true,
            )
            .unwrap();
            s.seed = seed;
            let mut seq = Sequence::new(&s);
            for _ in 0..400 {
                seq.packet();
            }
            assert_eq!(seq.counts, [200, 100, 100]);
            seq.hashes
        };
        assert_eq!(run(42), run(42));
        assert_ne!(run(42), run(43));
    }
}
