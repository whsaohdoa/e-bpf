use std::time::{Duration, Instant};

use crate::scenario::MAX_RATE;

pub trait Clock {
    fn now(&self) -> Duration;
    fn wait(&mut self, deadline: Duration);
}
impl Clock for Instant {
    fn now(&self) -> Duration {
        self.elapsed()
    }
    fn wait(&mut self, deadline: Duration) {
        if let Some(delay) = deadline.checked_sub(self.elapsed()) {
            std::thread::sleep(delay)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum State {
    Running,
    Paused,
    Stopped,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Schedule {
    state: State,
    rate: u64,
    remaining_ms: u64,
    active_ms: u64,
    limit: u64,
    carry: u64,
    wall_ms: u64,
}
impl Schedule {
    pub fn new(rate: u64, ms: u64, count: Option<u64>) -> Self {
        Self {
            rate,
            state: State::Running,
            remaining_ms: ms,
            active_ms: 0,
            limit: count.unwrap_or(u64::MAX),
            carry: 0,
            wall_ms: 0,
        }
    }
    pub fn rate(&self) -> u64 {
        self.rate
    }
    pub fn stopped(&self) -> bool {
        self.state == State::Stopped
    }
    pub fn paused(&self) -> bool {
        self.state == State::Paused
    }
    pub fn active_ms(&self) -> u64 {
        self.active_ms
    }
    /// Set the per-thread rate directly. Multi-thread runs pass a global
    /// rate split through the shared control state and apply each slice here.
    pub fn set_rate(&mut self, rate: u64) {
        self.rate = rate.min(MAX_RATE);
    }
    pub fn done(&self) -> bool {
        self.stopped() || self.remaining_ms == 0 || self.limit == 0
    }
    pub fn control(&mut self, line: &str) -> Result<(), &'static str> {
        if self.done() {
            return Err("run finished");
        }
        match line.trim() {
            "pause" if self.state == State::Running => self.state = State::Paused,
            "resume" if self.state == State::Paused => self.state = State::Running,
            "stop" => self.state = State::Stopped,
            cmd if cmd.starts_with("rate ") => {
                let rate = cmd[5..].parse().map_err(|_| "invalid rate")?;
                if !(1..=MAX_RATE).contains(&rate) {
                    return Err("rate out of range");
                }
                self.rate = rate;
            }
            _ => return Err("invalid control transition"),
        }
        Ok(())
    }
    // Keep deadlines absolute. Paused ticks advance wall time only.
    pub fn tick(&mut self, clock: &mut impl Clock) -> u64 {
        self.tick_until(clock, Duration::MAX)
    }

    pub(crate) fn tick_until(&mut self, clock: &mut impl Clock, wall: Duration) -> u64 {
        if self.done() {
            return 0;
        }
        self.wall_ms += 1;
        clock.wait(Duration::from_millis(self.wall_ms).min(wall));
        if self.state == State::Paused || clock.now() >= wall {
            return 0;
        }
        self.remaining_ms -= 1;
        self.active_ms += 1;
        self.carry += self.rate;
        let n = (self.carry / 1000).min(self.limit);
        self.carry %= 1000;
        self.limit -= n;
        n
    }
}

#[cfg(test)]
#[derive(Default)]
pub struct Virtual(pub Duration);
#[cfg(test)]
impl Clock for Virtual {
    fn now(&self) -> Duration {
        self.0
    }
    fn wait(&mut self, t: Duration) {
        self.0 = t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_tick_stops_at_wall_deadline() {
        let mut clock = Virtual::default();
        let mut schedule = Schedule::new(1000, 10, Some(5));
        let deadline = Duration::from_millis(5);
        assert_eq!(schedule.tick_until(&mut clock, deadline), 1);
        schedule.control("pause").unwrap();
        for _ in 0..3 {
            assert_eq!(schedule.tick_until(&mut clock, deadline), 0);
        }
        schedule.control("resume").unwrap();
        assert_eq!(schedule.tick_until(&mut clock, deadline), 0);
        assert_eq!(clock.now(), deadline);
        assert_eq!(schedule.active_ms(), 1);
    }
    #[test]
    fn gt01_counts() {
        let mut c = Virtual::default();
        for rate in [1, 997, 1001, 100_000, MAX_RATE] {
            let mut s = Schedule::new(rate, 3000, None);
            for _ in 0..3 {
                assert_eq!((0..1000).map(|_| s.tick(&mut c)).sum::<u64>(), rate);
            }
            assert!(s.done());
            assert_eq!(c.now(), Duration::from_secs(3));
        }
        let mut s = Schedule::new(1500, 1000, Some(2));
        assert_eq!([s.tick(&mut c), s.tick(&mut c), s.tick(&mut c)], [1, 1, 0]);
    }
    #[test]
    fn gt02_transitions() {
        let mut s = Schedule::new(500, 2000, None);
        let mut c = Virtual::default();
        assert_eq!(s.tick(&mut c), 0);
        s.control("pause").unwrap();
        for _ in 0..5000 {
            assert_eq!(s.tick(&mut c), 0);
        }
        let before = s.clone();
        for cmd in ["pause", "rate 0", "rate 9999999", "oops"] {
            assert!(s.control(cmd).is_err());
            assert_eq!(s, before);
        }
        s.control("rate 2500").unwrap();
        s.control("resume").unwrap();
        assert_eq!(s.tick(&mut c), 3);
        assert_eq!(s.tick(&mut c), 2);
        s.control("stop").unwrap();
        assert!(s.control("resume").is_err());
        assert_eq!(s.tick(&mut c), 0);
    }
}
