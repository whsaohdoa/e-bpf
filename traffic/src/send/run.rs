//! Multi-threaded scheduling and statistics loop for raw frame senders.

use std::{
    collections::VecDeque,
    io::{self, BufRead, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

use serde_json::json;

use super::{BATCH, FailureKind, Sender, raw::RawSender, split_count, split_rate};
use crate::{
    frame,
    plan::Sequence,
    scenario::{MAX_RATE, MAX_THREADS, Scenario},
    schedule::{Clock, Schedule},
    stats::Run,
};

const RUNNING: u8 = 0;
const PAUSED: u8 = 1;
const STOPPED: u8 = 2;
const MAX_PENDING: usize = 4096;
/// After the schedule is done, retry unsent frames at most this many times
/// before giving up and reporting them as not sent.
const MAX_DRAIN_RETRIES: u32 = 50;
const FNV_BASIS: u64 = 0xcbf29ce484222325;

/// Send raw Ethernet frames on `iface` using `--threads` senders.
///
/// Returns `Err` when any frame was short or not accepted (`send_err` or
/// `failed`), while recovered `would_block` waiting alone is not an error.
pub fn send(run: Run<'_>, iface: &str, stdin: bool, out: impl Write) -> io::Result<()> {
    let threads = run.threads;
    if threads == 0 || threads > MAX_THREADS {
        return Err(invalid(format!("threads must be in 1..={MAX_THREADS}")));
    }
    if run.scenario.profiles.iter().any(|p| p.flow.is_none()) {
        return Err(invalid(
            "raw send requires parameterized profiles (fixtures are not supported)",
        ));
    }
    let scenarios = run.scenario.partitioned(threads).map_err(invalid)?;
    let mut senders = Vec::with_capacity(usize::from(threads));
    for _ in 0..threads {
        senders.push(RawSender::open(iface)?);
    }
    run_with(&run, scenarios, senders, || Instant::now(), stdin, out)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

#[derive(Default)]
struct ThreadCounters {
    attempted: AtomicU64,
    sent: AtomicU64,
    send_err: AtomicU64,
    would_block: AtomicU64,
    short_send: AtomicU64,
}

struct Shared {
    state: AtomicU8,
    rate: AtomicU64,
    fatal: AtomicBool,
    last_error: Mutex<Option<String>>,
    attempted: AtomicU64,
    sent: AtomicU64,
    send_err: AtomicU64,
    would_block: AtomicU64,
    short_send: AtomicU64,
    profile_sent: Vec<AtomicU64>,
    profile_hash: Vec<AtomicU64>,
    threads: Vec<ThreadCounters>,
}

impl Shared {
    fn new(profiles: usize, threads: usize) -> Self {
        Self {
            state: AtomicU8::new(RUNNING),
            rate: AtomicU64::new(0),
            fatal: AtomicBool::new(false),
            last_error: Mutex::new(None),
            attempted: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            send_err: AtomicU64::new(0),
            would_block: AtomicU64::new(0),
            short_send: AtomicU64::new(0),
            profile_sent: (0..profiles).map(|_| AtomicU64::new(0)).collect(),
            // XOR aggregate of per-thread sequence hashes: an odd number of
            // threads starts at the FNV basis, an even number at zero.
            profile_hash: (0..profiles)
                .map(|_| AtomicU64::new(if threads % 2 == 1 { FNV_BASIS } else { 0 }))
                .collect(),
            threads: (0..threads).map(|_| ThreadCounters::default()).collect(),
        }
    }
}

fn record_error(shared: &Shared, message: String) {
    if let Ok(mut guard) = shared.last_error.lock() {
        *guard = Some(message);
    }
}

/// Apply one control line to the shared state. Errors leave the state as is.
fn apply_control(line: &str, state: &AtomicU8, rate: &AtomicU64) -> Result<(), &'static str> {
    match line.trim() {
        "pause" => state
            .compare_exchange(RUNNING, PAUSED, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| "invalid control transition"),
        "resume" => state
            .compare_exchange(PAUSED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| "invalid control transition"),
        "stop" => {
            if state.load(Ordering::Acquire) == STOPPED {
                Err("invalid control transition")
            } else {
                state.store(STOPPED, Ordering::Release);
                Ok(())
            }
        }
        cmd if cmd.starts_with("rate ") => {
            let value: u64 = cmd[5..].parse().map_err(|_| "invalid rate")?;
            if !(1..=MAX_RATE).contains(&value) {
                return Err("rate out of range");
            }
            rate.store(value, Ordering::Release);
            Ok(())
        }
        _ => Err("invalid control transition"),
    }
}

/// Mirror the shared control state and global rate onto one thread schedule.
fn sync_schedule(
    schedule: &mut Schedule,
    state: &AtomicU8,
    rate: &AtomicU64,
    threads: u16,
    index: usize,
) {
    match state.load(Ordering::Acquire) {
        PAUSED => {
            if !schedule.paused() && !schedule.stopped() {
                let _ = schedule.control("pause");
            }
        }
        STOPPED => {
            if !schedule.stopped() {
                let _ = schedule.control("stop");
            }
        }
        _ => {
            if schedule.paused() {
                let _ = schedule.control("resume");
            }
        }
    }
    let target = split_rate(rate.load(Ordering::Acquire), threads)[index];
    if schedule.rate() != target {
        schedule.set_rate(target);
    }
}

struct Args {
    secs: u64,
    count: Option<u64>,
    threads: u16,
    index: usize,
}

struct EndInfo {
    now: Duration,
    stopped: bool,
    paused: bool,
}

struct RowState {
    previous: Duration,
    last_total: u64,
    last_profiles: Vec<u64>,
}

impl RowState {
    fn new(profiles: usize) -> Self {
        Self {
            previous: Duration::ZERO,
            last_total: 0,
            last_profiles: vec![0; profiles],
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_row<W: Write>(
    out: &mut W,
    run: &Run<'_>,
    shared: &Shared,
    now: Duration,
    final_row: bool,
    stopped: bool,
    paused: bool,
    runtime_error: Option<String>,
    state: &mut RowState,
) -> io::Result<()> {
    let elapsed = now.saturating_sub(state.previous).as_secs_f64();
    let pps = |n: u64| {
        if elapsed > 0.0 {
            n as f64 / elapsed
        } else {
            0.0
        }
    };
    let profile_sent: Vec<u64> = shared
        .profile_sent
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .collect();
    let total: u64 = profile_sent.iter().sum();
    let attempted = shared.attempted.load(Ordering::Relaxed);
    let send_err = shared.send_err.load(Ordering::Relaxed);
    let would_block = shared.would_block.load(Ordering::Relaxed);
    let short_send = shared.short_send.load(Ordering::Relaxed);
    let rate = shared.rate.load(Ordering::Acquire);
    let rate_split = split_rate(rate, run.threads);
    let profiles: Vec<_> = run
        .scenario
        .profiles
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let sent = profile_sent[i];
            let hash = shared.profile_hash[i].load(Ordering::Relaxed);
            json!({
                "name": p.name,
                "sent": sent,
                "pps_1s": pps(sent.saturating_sub(state.last_profiles[i])),
                "weight": p.weight,
                "tuple_hash": format!("{hash:016x}")
            })
        })
        .collect();
    let threads: Vec<_> = shared
        .threads
        .iter()
        .enumerate()
        .map(|(i, t)| {
            json!({
                "id": i,
                "target_pps": rate_split[i],
                "sent": t.sent.load(Ordering::Relaxed),
                "attempted": t.attempted.load(Ordering::Relaxed),
                "send_err": t.send_err.load(Ordering::Relaxed),
                "would_block": t.would_block.load(Ordering::Relaxed),
                "short_send": t.short_send.load(Ordering::Relaxed)
            })
        })
        .collect();
    let row = json!({
        "t_ms": now.as_millis() as u64,
        "pps_avg": total as f64 / now.as_secs_f64().max(1e-9),
        "run": {
            "mode": "send",
            "target_pps": rate,
            "threads": run.threads,
            "seed": run.scenario.seed,
            "scenario": run.path,
            "pcap": null,
            "speed": null
        },
        "sent": total,
        "pps_1s": pps(total.saturating_sub(state.last_total)),
        "errors": {
            "send_err": send_err,
            "would_block": would_block,
            "load_err": 0,
            "short_send": short_send
        },
        "profiles": profiles,
        "threads": threads,
        "paused": paused,
        "planned": run.count.unwrap_or(run.scenario.rate * run.secs),
        "attempted": attempted,
        "received": 0,
        "failed": attempted.saturating_sub(total),
        "final": final_row,
        "stopped": stopped,
        "runtime_error": runtime_error
    });
    writeln!(out, "{row}")?;
    out.flush()?;
    state.previous = now;
    state.last_total = total;
    state.last_profiles = profile_sent;
    Ok(())
}

fn spawn_stdin() -> Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(8);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

#[allow(clippy::too_many_arguments)]
fn worker<S, C, F>(
    shared: Arc<Shared>,
    scenario: Scenario,
    mut sender: S,
    mut clock: C,
    args: Args,
    control: Option<Receiver<String>>,
    mut on_tick: F,
) -> EndInfo
where
    S: Sender,
    C: Clock,
    F: FnMut(Duration, bool, bool, bool) -> io::Result<()>,
{
    let initial = split_rate(shared.rate.load(Ordering::Acquire), args.threads)[args.index];
    let limit = split_count(args.count, args.threads)[args.index];
    let mut schedule = Schedule::new(initial, args.secs.saturating_mul(1000), limit);
    let mut seq = Sequence::new(&scenario);
    let profiles = scenario.profiles.len();
    let mut prev_hashes = vec![FNV_BASIS; profiles];
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    let mut pending_ids: VecDeque<usize> = VecDeque::new();
    let mut drain_retries = 0u32;
    loop {
        if let Some(rx) = &control {
            loop {
                match rx.try_recv() {
                    Ok(line) => {
                        if let Err(e) = apply_control(&line, &shared.state, &shared.rate) {
                            eprintln!("control: {e}");
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        shared.state.store(STOPPED, Ordering::Release);
                        break;
                    }
                }
            }
        }
        sync_schedule(
            &mut schedule,
            &shared.state,
            &shared.rate,
            args.threads,
            args.index,
        );
        if shared.fatal.load(Ordering::Acquire) {
            break;
        }
        if schedule.done() {
            if pending.is_empty() || drain_retries >= MAX_DRAIN_RETRIES {
                break;
            }
            drain_retries += 1;
            let next = clock.now() + Duration::from_millis(1);
            clock.wait(next);
        }
        let n = if schedule.done() {
            0
        } else {
            schedule.tick(&mut clock)
        };
        for _ in 0..n {
            let (id, tuple) = seq.packet();
            let Some(tuple) = tuple else {
                record_error(&shared, format!("thread {}: no tuple", args.index));
                shared.fatal.store(true, Ordering::Release);
                break;
            };
            let Some(flow) = scenario.profiles[id].flow.as_ref() else {
                record_error(&shared, format!("thread {}: no flow", args.index));
                shared.fatal.store(true, Ordering::Release);
                break;
            };
            let ordinal = seq.counts[id].saturating_sub(1);
            let payload = flow.payload.bytes(ordinal, scenario.seed);
            let frame = match frame::build(flow.ethernet, tuple, &payload) {
                Ok(frame) => frame,
                Err(e) => {
                    record_error(
                        &shared,
                        format!("thread {}: frame build failed: {e}", args.index),
                    );
                    shared.fatal.store(true, Ordering::Release);
                    break;
                }
            };
            shared.attempted.fetch_add(1, Ordering::Relaxed);
            shared.threads[args.index]
                .attempted
                .fetch_add(1, Ordering::Relaxed);
            if pending.len() < MAX_PENDING {
                pending.push_back(frame);
                pending_ids.push_back(id);
            }
        }
        if shared.fatal.load(Ordering::Acquire) {
            break;
        }
        while !pending.is_empty() {
            let k = pending.len().min(BATCH);
            let refs: Vec<&[u8]> = pending.iter().take(k).map(Vec::as_slice).collect();
            let mut result = sender.send_batch(&refs);
            if result.sent > 0 {
                shared.sent.fetch_add(result.sent as u64, Ordering::Relaxed);
                shared.threads[args.index]
                    .sent
                    .fetch_add(result.sent as u64, Ordering::Relaxed);
                for j in 0..result.sent {
                    let id = pending_ids[j];
                    shared.profile_sent[id].fetch_add(1, Ordering::Relaxed);
                }
            }
            if result.short > 0 {
                shared
                    .short_send
                    .fetch_add(result.short as u64, Ordering::Relaxed);
                shared.threads[args.index]
                    .short_send
                    .fetch_add(result.short as u64, Ordering::Relaxed);
                record_error(
                    &shared,
                    format!(
                        "thread {}: short send on {} frame(s)",
                        args.index, result.short
                    ),
                );
            }
            let failure = result.failure;
            if let Some(kind) = failure {
                let err = result
                    .error
                    .take()
                    .unwrap_or_else(|| io::Error::other("send failure"));
                match kind {
                    FailureKind::WouldBlock => {
                        shared.would_block.fetch_add(1, Ordering::Relaxed);
                        shared.threads[args.index]
                            .would_block
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    FailureKind::Retryable | FailureKind::Fatal => {
                        shared.send_err.fetch_add(1, Ordering::Relaxed);
                        shared.threads[args.index]
                            .send_err
                            .fetch_add(1, Ordering::Relaxed);
                        record_error(&shared, format!("thread {}: {err}", args.index));
                        if kind == FailureKind::Fatal {
                            shared.fatal.store(true, Ordering::Release);
                        }
                    }
                }
            }
            let consumed = result.sent + result.short;
            for _ in 0..consumed {
                let _ = pending.pop_front();
                let _ = pending_ids.pop_front();
            }
            if shared.fatal.load(Ordering::Acquire) {
                break;
            }
            if failure.is_some() || consumed == 0 {
                break;
            }
        }
        for i in 0..profiles {
            let current = seq.hashes[i];
            let delta = prev_hashes[i] ^ current;
            if delta != 0 {
                shared.profile_hash[i].fetch_xor(delta, Ordering::Relaxed);
                prev_hashes[i] = current;
            }
        }
        if shared.fatal.load(Ordering::Acquire) {
            break;
        }
        let now = clock.now();
        let done = schedule.done() && pending.is_empty();
        if let Err(e) = on_tick(now, done, schedule.stopped(), schedule.paused()) {
            record_error(&shared, format!("thread {}: {e}", args.index));
            shared.fatal.store(true, Ordering::Release);
            break;
        }
        if done {
            break;
        }
    }
    EndInfo {
        now: clock.now(),
        stopped: schedule.stopped(),
        paused: schedule.paused(),
    }
}

fn run_with<S, C, W>(
    run: &Run<'_>,
    scenarios: Vec<Scenario>,
    senders: Vec<S>,
    clocks: impl Fn() -> C + Send + Sync + 'static,
    stdin: bool,
    mut out: W,
) -> io::Result<()>
where
    S: Sender + Send + 'static,
    C: Clock + Send + 'static,
    W: Write,
{
    let threads = usize::from(run.threads);
    if scenarios.len() != threads || senders.len() != threads {
        return Err(invalid("sender, scenario and thread counts differ"));
    }
    let shared = Arc::new(Shared::new(run.scenario.profiles.len(), threads));
    shared.rate.store(run.scenario.rate, Ordering::Release);

    let mut scenario_iter = scenarios.into_iter();
    let Some(scenario0) = scenario_iter.next() else {
        return Err(invalid("no sender scenario"));
    };
    let mut sender_iter = senders.into_iter();
    let Some(sender0) = sender_iter.next() else {
        return Err(invalid("no sender"));
    };
    let clocks = Arc::new(clocks);
    let mut handles = Vec::new();
    for (offset, (scenario, sender)) in scenario_iter.zip(sender_iter).enumerate() {
        let index = offset + 1;
        if index >= threads {
            break;
        }
        let shared = shared.clone();
        let clocks = clocks.clone();
        let args = Args {
            secs: run.secs,
            count: run.count,
            threads: run.threads,
            index,
        };
        let handle = std::thread::Builder::new()
            .name(format!("traffic-send-{index}"))
            .spawn(move || {
                let clock = clocks();
                worker(shared, scenario, sender, clock, args, None, |_, _, _, _| {
                    Ok(())
                })
            })?;
        handles.push(handle);
    }
    let control = if stdin { Some(spawn_stdin()) } else { None };
    let row_shared = shared.clone();
    let mut row_state = RowState::new(run.scenario.profiles.len());
    let clock0 = clocks();
    let end = worker(
        shared.clone(),
        scenario0,
        sender0,
        clock0,
        Args {
            secs: run.secs,
            count: run.count,
            threads: run.threads,
            index: 0,
        },
        control,
        |now, done, stopped, paused| {
            if !done && now.saturating_sub(row_state.previous).as_secs_f64() >= 1.0 {
                let error = row_shared
                    .last_error
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone());
                write_row(
                    &mut out,
                    run,
                    &row_shared,
                    now,
                    false,
                    stopped,
                    paused,
                    error,
                    &mut row_state,
                )?;
            }
            Ok(())
        },
    );

    let mut join_error: Option<io::Error> = None;
    for handle in handles {
        if handle.join().is_err() && join_error.is_none() {
            join_error = Some(io::Error::other("sender thread panicked"));
        }
    }
    if let Some(e) = join_error {
        return Err(e);
    }

    let attempted = shared.attempted.load(Ordering::Relaxed);
    let sent = shared.sent.load(Ordering::Relaxed);
    let send_err = shared.send_err.load(Ordering::Relaxed);
    let failed = attempted.saturating_sub(sent);
    let fatal = shared.fatal.load(Ordering::Acquire);
    let last_error = shared
        .last_error
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let runtime_error = match last_error {
        Some(e) => Some(e),
        None if failed > 0 && !end.stopped => Some(format!("{failed} frames not sent")),
        None => None,
    };
    write_row(
        &mut out,
        run,
        &shared,
        end.now,
        true,
        end.stopped,
        end.paused,
        runtime_error.clone(),
        &mut row_state,
    )?;
    if fatal || send_err > 0 || (failed > 0 && !end.stopped) {
        return Err(io::Error::other(
            runtime_error.unwrap_or_else(|| format!("{failed} frames not sent")),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::{
        scenario::{Prefix, load},
        schedule::Virtual,
        send::BatchResult,
    };

    const BASE: &str = "seed = 1\nrate_pps = 1000\n[[profile]]\nname = \"p\"\nweight = 2\nl3 = { family = 4, src = \"10.0.0.1\", dst = \"10.0.1.1\" }\nl4 = { proto = \"udp\", sport = \"40000-40003\", dport = 8080 }\npayload = { size = 32, kind = \"seq\" }\n";

    fn base(extra: &str) -> Scenario {
        load(&format!("{BASE}{extra}"), Prefix(24, 64), true).unwrap()
    }

    #[derive(Default)]
    struct OkSender;
    impl Sender for OkSender {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            BatchResult::ok(frames.len())
        }
    }

    struct FailFirst {
        kind: FailureKind,
        calls: usize,
    }
    impl Sender for FailFirst {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            let n = frames.len();
            self.calls += 1;
            if self.calls == 1 {
                BatchResult {
                    sent: 0,
                    short: 0,
                    unsent: n,
                    partial: false,
                    failure: Some(self.kind),
                    error: Some(io::Error::other("scripted failure")),
                }
            } else {
                BatchResult::ok(n)
            }
        }
    }

    struct AlwaysBlock;
    impl Sender for AlwaysBlock {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            BatchResult {
                sent: 0,
                short: 0,
                unsent: frames.len(),
                partial: false,
                failure: Some(FailureKind::WouldBlock),
                error: Some(io::Error::from_raw_os_error(libc::EAGAIN)),
            }
        }
    }

    struct PartialFatal {
        calls: usize,
    }
    impl Sender for PartialFatal {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            let n = frames.len();
            self.calls += 1;
            if self.calls == 1 {
                BatchResult {
                    sent: 1,
                    short: 0,
                    unsent: n - 1,
                    partial: true,
                    failure: Some(FailureKind::Fatal),
                    error: Some(io::Error::other("fatal send")),
                }
            } else {
                BatchResult::ok(n)
            }
        }
    }

    struct Partial {
        calls: usize,
    }
    impl Sender for Partial {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            let n = frames.len();
            self.calls += 1;
            if self.calls == 1 && n > 1 {
                BatchResult {
                    sent: 1,
                    short: 0,
                    unsent: n - 1,
                    partial: true,
                    failure: None,
                    error: None,
                }
            } else {
                BatchResult::ok(n)
            }
        }
    }

    struct ShortOnce {
        calls: usize,
    }
    impl Sender for ShortOnce {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            let n = frames.len();
            self.calls += 1;
            if self.calls == 1 {
                BatchResult {
                    sent: 0,
                    short: 1,
                    unsent: 0,
                    partial: false,
                    failure: None,
                    error: None,
                }
            } else {
                BatchResult::ok(n)
            }
        }
    }

    fn run<'a>(s: &'a Scenario, secs: u64, count: Option<u64>, threads: u16) -> Run<'a> {
        Run {
            scenario: s,
            path: "input",
            secs,
            count,
            fail_fast: false,
            threads,
        }
    }

    fn rows(out: &[u8]) -> Vec<Value> {
        String::from_utf8(out.to_vec())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn single_thread_count_and_error_accounting() {
        let s = base("");
        let r = run(&s, 1, Some(10), 1);
        let mut out = Vec::new();
        let scenarios = s.partitioned(1).unwrap();
        run_with(
            &r,
            scenarios,
            vec![FailFirst {
                kind: FailureKind::WouldBlock,
                calls: 0,
            }],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap();
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["sent"], 10);
        assert_eq!(row["attempted"], 10);
        assert_eq!(row["errors"]["would_block"], 1);
        assert_eq!(row["errors"]["send_err"], 0);
        assert_eq!(row["final"], true);
        assert_eq!(row["runtime_error"], Value::Null);

        let mut out = Vec::new();
        let scenarios = s.partitioned(1).unwrap();
        let err = run_with(
            &r,
            scenarios,
            vec![FailFirst {
                kind: FailureKind::Retryable,
                calls: 0,
            }],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("scripted failure"));
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["sent"], 10);
        assert_eq!(row["errors"]["send_err"], 1);
        assert_eq!(row["runtime_error"], "thread 0: scripted failure");
    }

    #[test]
    fn fatal_partial_drops_pending_and_fails() {
        let mut s = base("");
        s.rate = 2000;
        let r = run(&s, 1, Some(2), 1);
        let mut out = Vec::new();
        let scenarios = s.partitioned(1).unwrap();
        let err = run_with(
            &r,
            scenarios,
            vec![PartialFatal { calls: 0 }],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("fatal send"));
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["attempted"], 2);
        assert_eq!(row["sent"], 1);
        assert_eq!(row["failed"], 1);
        assert_eq!(row["errors"]["send_err"], 1);
        assert_eq!(row["errors"]["short_send"], 0);
        assert_eq!(row["runtime_error"], "thread 0: fatal send");
    }

    #[test]
    fn partial_batch_is_retried() {
        let s = base("");
        let mut s = s;
        s.rate = 2000;
        let r = run(&s, 1, Some(4), 1);
        let mut out = Vec::new();
        let scenarios = s.partitioned(1).unwrap();
        run_with(
            &r,
            scenarios,
            vec![Partial { calls: 0 }],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap();
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["sent"], 4);
        assert_eq!(row["attempted"], 4);
        assert_eq!(row["errors"]["short_send"], 0);
        assert_eq!(row["failed"], 0);
    }

    #[test]
    fn short_send_is_counted_and_fails() {
        let s = base("");
        let r = run(&s, 1, Some(1), 1);
        let mut out = Vec::new();
        let scenarios = s.partitioned(1).unwrap();
        let err = run_with(
            &r,
            scenarios,
            vec![ShortOnce { calls: 0 }],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("short send"), "{err}");
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["attempted"], 1);
        assert_eq!(row["sent"], 0);
        assert_eq!(row["failed"], 1);
        assert_eq!(row["errors"]["short_send"], 1);
    }

    #[test]
    fn four_threads_count_sums_to_sent() {
        let mut s = base("");
        s.rate = 8;
        let r = run(&s, 1, Some(4), 4);
        let mut out = Vec::new();
        let scenarios = s.partitioned(4).unwrap();
        run_with(
            &r,
            scenarios,
            vec![OkSender, OkSender, OkSender, OkSender],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap();
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["attempted"], 4);
        assert_eq!(row["sent"], 4);
        assert_eq!(row["failed"], 0);
        assert_eq!(row["run"]["threads"], 4);
        let threads = row["threads"].as_array().unwrap();
        assert_eq!(threads.len(), 4);
        let sum: u64 = threads.iter().map(|t| t["sent"].as_u64().unwrap()).sum();
        assert_eq!(sum, 4);
        assert_eq!(row["profiles"][0]["sent"], 4);
    }

    #[test]
    fn two_threads_split_profile_weights() {
        let text = "seed = 1\nrate_pps = 12\n[[profile]]\nname = \"a\"\nweight = 2\nl3 = { family = 4, src = \"10.0.0.1\", dst = \"10.0.1.1\" }\nl4 = { proto = \"udp\", sport = \"40000-40001\", dport = 8080 }\npayload = { size = 32, kind = \"seq\" }\n[[profile]]\nname = \"b\"\nweight = 1\nl3 = { family = 4, src = \"10.0.0.1\", dst = \"10.0.1.1\" }\nl4 = { proto = \"udp\", sport = \"40000-40001\", dport = 9090 }\npayload = { size = 32, kind = \"seq\" }\n";
        let s = load(text, Prefix(24, 64), true).unwrap();
        let r = run(&s, 1, Some(12), 2);
        let mut out = Vec::new();
        let scenarios = s.partitioned(2).unwrap();
        run_with(
            &r,
            scenarios,
            vec![OkSender, OkSender],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap();
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["sent"], 12);
        assert_eq!(row["profiles"][0]["sent"], 8);
        assert_eq!(row["profiles"][1]["sent"], 4);
    }

    #[test]
    fn pending_queue_overflow_counts_dropped_frames() {
        let mut s = base("");
        s.rate = 1_000_000;
        let r = run(&s, 1, Some(5000), 1);
        let mut out = Vec::new();
        let scenarios = s.partitioned(1).unwrap();
        let err = run_with(
            &r,
            scenarios,
            vec![AlwaysBlock],
            || Virtual::default(),
            false,
            &mut out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("5000 frames not sent"), "{err}");
        let parsed = rows(&out);
        let row = parsed.last().unwrap();
        assert_eq!(row["attempted"], 5000);
        assert_eq!(row["sent"], 0);
        assert!(row["errors"]["would_block"].as_u64().unwrap() >= 5);
        assert_eq!(row["failed"], 5000);
    }

    #[test]
    fn control_transitions() {
        let state = AtomicU8::new(RUNNING);
        let rate = AtomicU64::new(1000);
        assert!(apply_control("pause", &state, &rate).is_ok());
        assert_eq!(state.load(Ordering::Acquire), PAUSED);
        assert!(apply_control("pause", &state, &rate).is_err());
        assert!(apply_control("resume", &state, &rate).is_ok());
        assert_eq!(state.load(Ordering::Acquire), RUNNING);
        assert!(apply_control("rate 2500", &state, &rate).is_ok());
        assert_eq!(rate.load(Ordering::Acquire), 2500);
        for bad in ["rate 0", "rate 9999999", "oops", "", "rate x"] {
            assert!(apply_control(bad, &state, &rate).is_err(), "{bad:?}");
            assert_eq!(rate.load(Ordering::Acquire), 2500);
            assert_eq!(state.load(Ordering::Acquire), RUNNING);
        }
        assert!(apply_control("stop", &state, &rate).is_ok());
        assert_eq!(state.load(Ordering::Acquire), STOPPED);
        assert!(apply_control("resume", &state, &rate).is_err());
        assert!(apply_control("stop", &state, &rate).is_err());
    }

    #[test]
    fn sync_mirrors_state_and_split_rate() {
        let state = AtomicU8::new(RUNNING);
        let rate = AtomicU64::new(100);
        let mut schedule = Schedule::new(50, 1000, None);
        sync_schedule(&mut schedule, &state, &rate, 2, 0);
        assert_eq!(schedule.rate(), 50);
        assert!(apply_control("pause", &state, &rate).is_ok());
        sync_schedule(&mut schedule, &state, &rate, 2, 0);
        assert!(schedule.paused());
        assert!(apply_control("resume", &state, &rate).is_ok());
        sync_schedule(&mut schedule, &state, &rate, 2, 0);
        assert!(!schedule.paused());
        assert!(apply_control("rate 101", &state, &rate).is_ok());
        sync_schedule(&mut schedule, &state, &rate, 2, 0);
        assert_eq!(schedule.rate(), 51);
        assert!(apply_control("stop", &state, &rate).is_ok());
        sync_schedule(&mut schedule, &state, &rate, 2, 0);
        assert!(schedule.stopped());
    }
}
