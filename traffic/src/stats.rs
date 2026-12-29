use std::{
    io::{self, Write},
    time::Duration,
};

use serde_json::json;

use crate::{
    frame::Tuple,
    plan::Sequence,
    scenario::Scenario,
    schedule::{Clock, Schedule},
};

#[derive(Clone, Copy, Default, serde::Serialize)]
pub struct ProfileValidation {
    pub received: u64,
    pub rejected: u64,
}

pub trait Backend {
    fn send(&mut self, id: usize, packet: Tuple, ordinal: u64) -> io::Result<()>;
    fn drain(&mut self) -> io::Result<u64>;
    fn profile_validation(&self, _id: usize) -> Option<ProfileValidation> {
        None
    }
}
pub struct Run<'a> {
    pub scenario: &'a Scenario,
    pub path: &'a str,
    pub secs: u64,
    pub count: Option<u64>,
    pub fail_fast: bool,
    pub threads: u16,
}

impl Run<'_> {
    pub fn execute(
        &self,
        clock: impl Clock,
        backend: &mut impl Backend,
        mut control: impl FnMut(&mut Schedule),
        mut out: impl Write,
    ) -> io::Result<()> {
        self.execute_until(
            clock,
            backend,
            Duration::MAX,
            |schedule, _, _| {
                control(schedule);
                Ok(())
            },
            |row, _, _| {
                writeln!(out, "{row}")?;
                out.flush()
            },
        )
    }

    pub(crate) fn execute_until(
        &self,
        mut clock: impl Clock,
        backend: &mut impl Backend,
        wall: Duration,
        mut control: impl FnMut(&mut Schedule, Duration, u64) -> io::Result<()>,
        mut emit: impl FnMut(serde_json::Value, u64, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let s = self.scenario;
        let mut schedule = Schedule::new(s.rate, self.secs * 1000, self.count);
        let mut seq = Sequence::new(s);
        let mut sent = vec![0u64; s.profiles.len()];
        let mut last = sent.clone();
        let (mut attempts, mut send_err, mut blocked, mut received) = (0u64, 0u64, 0u64, 0u64);
        let mut previous = Duration::ZERO;
        let mut failure = None;
        let mut fatal = false;
        let mut wall_hit = false;
        loop {
            let now = clock.now();
            if now < wall {
                control(&mut schedule, now, attempts)?;
            }
            for index in 0..schedule.tick_until(&mut clock, wall) {
                if clock.now() >= wall {
                    wall_hit = true;
                    break;
                }
                // Drain within a tick too, even for small kernel receive queues.
                if index > 0 && index % 16 == 0 {
                    match backend.drain() {
                        Ok(n) => received += n,
                        Err(e) => {
                            failure = Some(e);
                            fatal = true;
                            break;
                        }
                    }
                }
                let (i, t) = seq.packet();
                let t = t.ok_or_else(|| io::Error::other("no UDP tuple"))?;
                let result = backend.send(i, t, attempts);
                attempts += 1;
                match result {
                    Ok(()) => sent[i] += 1,
                    Err(e) => {
                        if e.kind() == io::ErrorKind::WouldBlock {
                            blocked += 1
                        } else {
                            send_err += 1
                        }
                        failure = Some(e);
                        if self.fail_fast {
                            fatal = true;
                            break;
                        }
                    }
                }
            }
            match backend.drain() {
                Ok(n) => received += n,
                Err(e) => {
                    failure = Some(e);
                    fatal = true
                }
            }
            let now = clock.now();
            wall_hit |= !schedule.done() && now >= wall;
            let done = schedule.done() || fatal || wall_hit;
            let elapsed = now.saturating_sub(previous).as_secs_f64();
            if !done && elapsed < 1.0 {
                continue;
            }
            let pps = |n: u64| {
                if elapsed > 0.0 {
                    n as f64 / elapsed
                } else {
                    0.0
                }
            };
            let profiles: Vec<_> = s.profiles.iter().enumerate().map(|(i, p)| {
                let mut profile = json!({
                    "name":p.name,"sent":sent[i],"pps_1s":pps(sent[i]-last[i]),"weight":p.weight,
                    "tuple_hash":format!("{:016x}",seq.hashes[i])
                });
                if let Some(validation) = backend.profile_validation(i) {
                    profile["validation"] = json!(validation);
                }
                profile
            }).collect();
            let total = sent.iter().sum::<u64>();
            let row = json!({
                "t_ms":now.as_millis() as u64,
                "pps_avg":total as f64/now.as_secs_f64().max(1e-9),
                "run":{"mode":"send","target_pps":schedule.rate(),"threads":self.threads,"seed":s.seed,"scenario":self.path,"pcap":null,"speed":null},
                "sent":total,"pps_1s":pps(total-last.iter().sum::<u64>()),
                "errors":{"send_err":send_err,"would_block":blocked,"load_err":0,"short_send":0},
                "profiles":profiles,
                "threads":[{"id":0,"target_pps":schedule.rate(),"sent":total,"attempted":attempts,"send_err":send_err,"would_block":blocked,"short_send":0}],
                "paused":schedule.paused(),
                "planned":self.count.unwrap_or(s.rate*self.secs),
                "attempted":attempts,"received":received,"failed":attempts-total,
                "final":done,"stopped":schedule.stopped(),"runtime_error":failure.as_ref().map(ToString::to_string)
            });
            emit(row, schedule.active_ms(), wall_hit)?;
            if done {
                break;
            }
            previous = now;
            last.clone_from(&sent);
        }
        if let Some(e) = failure {
            return Err(io::Error::other(e));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        scenario::{Prefix, load},
        schedule::Virtual,
    };
    struct Mock(bool);
    impl Backend for Mock {
        fn send(&mut self, _: usize, _: Tuple, n: u64) -> io::Result<()> {
            match n {
                1 => Err(io::ErrorKind::WouldBlock.into()),
                2 => Err(io::Error::other("failed")),
                _ => Ok(()),
            }
        }
        fn drain(&mut self) -> io::Result<u64> {
            if self.0 {
                Err(io::Error::other("receive"))
            } else {
                Ok(0)
            }
        }
    }
    #[test]
    fn ndjson_and_backend_errors() {
        let s = load(include_str!("../examples/local.toml"), Prefix(24, 64), true).unwrap();
        for (fail_fast, recv, attempted) in
            [(true, false, 2), (false, false, 2000), (false, true, 1)]
        {
            let mut out = Vec::new();
            let run = Run {
                scenario: &s,
                path: "input",
                secs: 2,
                count: None,
                fail_fast,
                threads: 1,
            };
            assert!(
                run.execute(Virtual::default(), &mut Mock(recv), |_| {}, &mut out)
                    .is_err()
            );
            let rows: Vec<serde_json::Value> = String::from_utf8(out)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            let r = rows.last().unwrap();
            assert_eq!(r["attempted"], attempted);
            assert_eq!(r["final"], true);
            assert_eq!(r["planned"], 2000);
            assert_eq!(
                r["run"],
                json!({"mode":"send","target_pps":1000,"threads":1,"seed":42,"scenario":"input","pcap":null,"speed":null})
            );
            if attempted == 2000 {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0]["pps_1s"], 998.0);
                assert_eq!(r["t_ms"], 2000);
                assert_eq!(r["profiles"][0]["sent"], 1998);
                assert_eq!(r["profiles"][0]["pps_1s"], 1000.0);
                assert_eq!(
                    r["errors"],
                    json!({"send_err":1,"would_block":1,"load_err":0,"short_send":0})
                );
                assert_eq!(r["paused"], false);
                assert_eq!(r["threads"][0]["sent"], 1998);
            }
        }
    }
}
