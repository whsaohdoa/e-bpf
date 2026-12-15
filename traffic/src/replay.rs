//! Pcap replay runner.
//!
//! [`replay`] reads classic pcap records through [`crate::pcap`], derives
//! deadlines with the pure [`Timeline`] state machine and hands frames to the
//! shared [`Sender`] (AF_PACKET/sendmmsg in production). The CLI only picks
//! the source, clock and sender; pacing, loop control, retries and statistics
//! live here so they can be tested without sockets or sleeps.
//!
//! Pacing:
//!
//! * `--speed X` uses the original inter-frame intervals scaled by `1 / X`;
//!   the first emitted frame of each pass is due at the loop's time base.
//! * `--rate N` ignores timestamps and spaces emitted frames at `1e9 / N` ns;
//!   skipped non-IP frames consume no rate slot.
//! * `--loop` returns to the first record at EOF with a zero gap: in speed
//!   mode the next loop's first frame reuses the previous last deadline.
//! * Frames are coalesced into batches of at most [`BATCH`] frames whose
//!   deadlines fall within the same 1 ms window (`deadline - first < 1 ms`).
//!   A batch is submitted at its first frame's deadline, so a frame is sent
//!   at most 1 ms before its nominal deadline; this keeps high pps replay to
//!   a few `sendmmsg` calls per millisecond (the shared sender's tick) at
//!   the cost of sub-millisecond burst shaping.
//!
//! Limits:
//!
//! * `max_frames` stops after that many frames were handed to the sender
//!   (skipped frames do not count).
//! * `max_secs` stops before a frame whose replay deadline is at or after
//!   `max_secs` seconds. This is replay time, not wall-clock time, so a
//!   stalled sender can never extend a run past its trace budget.
//! * A `--loop` run must be bounded by `max_frames` or `max_secs` (the CLI
//!   enforces this). A pass that emits no frames would never advance replay
//!   time, and a speed-mode trace whose deadlines never advance would spin
//!   at zero cost, so both are rejected with `InvalidInput` instead of
//!   looping forever.
//!
//! Statistics: one NDJSON row per second of replay time (and on the final
//! row), additive to the shared send schema. Top-level `run.mode` is
//! `"replay"`, `run.pcap` is the file path, `run.speed` the speed factor (or
//! `null` in rate mode) and `run.target_pps` the rate (or `null` in speed
//! mode). `replay` holds `{sent, skipped, loops, eof, truncated, records,
//! count_hit, secs_hit, skipped_reasons}`. `eof` is true when the final pass
//! reached the end of the file; a run stopped by `--secs`/`--count` reports
//! `eof: false`. `loops` counts how often the file was replayed.

use std::{
    collections::BTreeMap,
    io::{self, Write},
    sync::Arc,
    time::Duration,
};

use serde_json::json;

use crate::{
    pcap::{self, FrameClass, Pace, PcapReader, Record, Timeline},
    schedule::Clock,
    send::{BATCH, BatchResult, FailureKind, Sender},
};

/// Frames whose deadlines lie closer than this to the first frame of a batch
/// are submitted together; matches the shared sender's millisecond tick.
const COALESCE_NS: u64 = 1_000_000;

/// Backoff between retries of a blocked or transient send batch.
const RETRY_BACKOFF: Duration = Duration::from_millis(1);

/// Wall-clock budget for retrying blocked or transient send failures.
const RETRY_BUDGET: Duration = Duration::from_secs(1);

/// Record source: the streaming reader or a preloaded cursor.
pub trait RecordSource {
    /// Read the next record of the current pass, or `Ok(None)` at EOF.
    fn read_next(&mut self) -> Result<Option<Record>, pcap::Error>;
}

impl<R: io::Read> RecordSource for PcapReader<R> {
    fn read_next(&mut self) -> Result<Option<Record>, pcap::Error> {
        PcapReader::next_record(self)
    }
}

/// Cursor over a preloaded pcap. A fresh cursor is created for every loop;
/// the shared [`Arc`] keeps the loaded records alive across passes without
/// copying them.
pub struct PreloadSource {
    preload: Arc<pcap::Preload>,
    next: usize,
}

impl PreloadSource {
    pub fn new(preload: Arc<pcap::Preload>) -> Self {
        Self { preload, next: 0 }
    }
}

impl RecordSource for PreloadSource {
    fn read_next(&mut self) -> Result<Option<Record>, pcap::Error> {
        let record = self.preload.records.get(self.next).cloned();
        if record.is_some() {
            self.next += 1;
        }
        Ok(record)
    }
}

/// Clock for `--dry-run`: time never advances and waiting is a no-op, so the
/// whole file is parsed and timed without sleeping.
pub struct DryRunClock;

impl Clock for DryRunClock {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn wait(&mut self, _deadline: Duration) {}
}

/// Sender for `--dry-run`: accepts every frame without touching a socket.
pub struct DryRunSender;

impl Sender for DryRunSender {
    fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
        BatchResult::ok(frames.len())
    }
}

/// Replay configuration derived from the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Speed or rate pacing; defaults to speed 1 at the CLI.
    pub pace: Pace,
    /// Send non-IP frames raw instead of skipping and counting them.
    pub send_non_ip: bool,
    /// Maximum frames handed to the sender (`--count`).
    pub max_frames: Option<u64>,
    /// Replay-time budget in seconds (`--secs`).
    pub max_secs: Option<u64>,
    /// Restart at the first record when a pass reaches EOF (`--loop`).
    pub loop_forever: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pace: Pace::speed(pcap::Speed::ONE),
            send_non_ip: false,
            max_frames: None,
            max_secs: None,
            loop_forever: false,
        }
    }
}

/// Counts collected over the whole replay, across loops.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Pcap records consumed, including skipped frames.
    pub records: u64,
    /// Frames handed to the sender.
    pub attempted: u64,
    /// Frames fully accepted by the sender.
    pub sent: u64,
    /// Frames consumed with a short length and dropped.
    pub short: u64,
    /// Non-IP frames skipped because `send_non_ip` is false.
    pub skipped: u64,
    /// Skipped frames per parser reason.
    pub skipped_reasons: BTreeMap<&'static str, u64>,
    /// Emitted frames whose capture was truncated (`incl_len < orig_len`).
    pub truncated: u64,
    /// Number of times replay returned to the first record.
    pub loops: u64,
    /// True when the final pass reached EOF without looping again.
    pub eof: bool,
    /// True when `max_frames` stopped the run.
    pub count_hit: bool,
    /// True when `max_secs` stopped the run.
    pub secs_hit: bool,
    /// Failed batch submissions that were not `WouldBlock`.
    pub send_err: u64,
    /// Batch submissions that reported `WouldBlock`.
    pub would_block: u64,
}

impl Outcome {
    /// Frames planned: `max_frames` when given, otherwise the records read.
    pub fn planned(&self, config: &Config) -> u64 {
        config.max_frames.unwrap_or(self.records)
    }
}

struct Pending {
    deadline: u64,
    data: Vec<u8>,
}

/// Replay a classic pcap file through `sender`.
///
/// `open` must return a fresh source positioned at the first record; it is
/// called once per pass (and again for every loop). Errors in the file are
/// mapped with [`pcap::Error::into_io`] (malformed input and preload caps are
/// `InvalidInput`; I/O failures keep their kind), so the CLI exits with 2 for
/// bad pcaps and 1 for I/O errors. Send failures are returned with the
/// sender's error kind; a blocked/transient sender gets [`RETRY_BUDGET`] of
/// 1 ms backoff retries before a `TimedOut` error ends the run.
///
/// NDJSON rows are written to `out` every second of clock time and on the
/// final row; the outcome is returned on success.
pub fn replay<F, S, D, C, W>(
    path: &str,
    config: &Config,
    mut open: F,
    sender: &mut D,
    clock: &mut C,
    out: &mut W,
) -> io::Result<Outcome>
where
    F: FnMut() -> Result<S, pcap::Error>,
    S: RecordSource,
    D: Sender,
    C: Clock,
    W: Write,
{
    let mut timeline = Timeline::new(config.pace);
    let mut outcome = Outcome::default();
    let mut previous = Duration::ZERO;
    let mut last_sent = 0u64;
    let max_ns = config
        .max_secs
        .map(|secs| secs.saturating_mul(1_000_000_000));
    'passes: loop {
        let mut source = match open() {
            Ok(source) => source,
            Err(err) => {
                let err = err.into_io();
                let now = clock.now();
                let elapsed = now.saturating_sub(previous);
                write_row(
                    out,
                    path,
                    config,
                    &outcome,
                    now,
                    elapsed,
                    last_sent,
                    true,
                    Some(&err.to_string()),
                )?;
                return Err(err);
            }
        };
        let mut lookahead: Option<Pending> = None;
        let mut pass_emitted = 0u64;
        let mut pass_first: Option<u64> = None;
        let mut pass_last: Option<u64> = None;
        loop {
            let mut batch: Vec<Pending> = Vec::new();
            if let Some(frame) = lookahead.take() {
                batch.push(frame);
            }
            let mut pass_eof = false;
            let mut count_hit = false;
            let mut secs_hit = false;
            let mut failure: Option<io::Error> = None;
            'collect: while batch.len() < BATCH {
                if let Some(max) = config.max_frames
                    && outcome.attempted + batch.len() as u64 >= max
                {
                    count_hit = true;
                    break 'collect;
                }
                match source.read_next() {
                    Ok(None) => {
                        pass_eof = true;
                        break 'collect;
                    }
                    Err(err) => {
                        failure = Some(err.into_io());
                        break 'collect;
                    }
                    Ok(Some(record)) => {
                        outcome.records += 1;
                        match pcap::classify(&record.data) {
                            FrameClass::NonIp(reason) if !config.send_non_ip => {
                                outcome.skipped += 1;
                                *outcome.skipped_reasons.entry(reason).or_insert(0) += 1;
                                timeline.observe_skipped(record.timestamp_ns);
                            }
                            _ => {
                                let deadline = timeline.deadline(record.timestamp_ns);
                                if let Some(limit) = max_ns
                                    && deadline >= limit
                                {
                                    secs_hit = true;
                                    break 'collect;
                                }
                                if record.truncated() {
                                    outcome.truncated += 1;
                                }
                                let frame = Pending {
                                    deadline,
                                    data: record.data,
                                };
                                if let Some(first) = batch.first()
                                    && deadline.saturating_sub(first.deadline) >= COALESCE_NS
                                {
                                    lookahead = Some(frame);
                                    break 'collect;
                                }
                                batch.push(frame);
                            }
                        }
                    }
                }
            }
            if !batch.is_empty() {
                outcome.attempted += batch.len() as u64;
                pass_emitted += batch.len() as u64;
                pass_first.get_or_insert(batch[0].deadline);
                pass_last = Some(batch[batch.len() - 1].deadline);
                let sent = send_pending(sender, clock, &batch, &mut outcome);
                if failure.is_none()
                    && let Err(err) = sent
                {
                    failure = Some(err);
                }
            }
            let mut stop_error: Option<io::Error> = failure;
            if stop_error.is_none() && pass_eof && !count_hit && !secs_hit && config.loop_forever {
                if pass_emitted == 0 {
                    stop_error = Some(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "pcap has no sendable frames ({} records were skipped); \
                             --loop would not advance replay time",
                            outcome.records
                        ),
                    ));
                } else if config.pace.speed_factor().is_some()
                    && pass_first == pass_last
                    && config.max_frames.is_none()
                {
                    stop_error = Some(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--loop with --speed needs a pcap whose timestamps advance \
                         (zero-duration trace would send without pacing); use --rate \
                         or add --count",
                    ));
                }
            }
            let stop_eof =
                pass_eof && !config.loop_forever && stop_error.is_none() && !count_hit && !secs_hit;
            let loop_restart =
                config.loop_forever && pass_eof && stop_error.is_none() && !count_hit && !secs_hit;
            let done = stop_error.is_some() || count_hit || secs_hit || stop_eof;
            outcome.eof = stop_eof;
            outcome.count_hit = count_hit;
            outcome.secs_hit = secs_hit;
            let now = clock.now();
            let elapsed = now.saturating_sub(previous);
            if done || elapsed >= Duration::from_secs(1) {
                let error_text = stop_error.as_ref().map(ToString::to_string);
                write_row(
                    out,
                    path,
                    config,
                    &outcome,
                    now,
                    elapsed,
                    last_sent,
                    done,
                    error_text.as_deref(),
                )?;
                previous = now;
                last_sent = outcome.sent;
            }
            if let Some(err) = stop_error {
                return Err(err);
            }
            if count_hit || secs_hit || stop_eof {
                break 'passes;
            }
            if loop_restart {
                timeline.next_loop();
                outcome.loops += 1;
                break;
            }
        }
    }
    Ok(outcome)
}

/// Wait for the first frame of `frames` and submit the batch, retrying the
/// unsent suffix on `WouldBlock`/`Retryable` failures with a 1 ms backoff.
fn send_pending(
    sender: &mut impl Sender,
    clock: &mut impl Clock,
    frames: &[Pending],
    outcome: &mut Outcome,
) -> io::Result<()> {
    let mut offset = 0usize;
    let mut retry_since: Option<Duration> = None;
    while offset < frames.len() {
        clock.wait(Duration::from_nanos(frames[offset].deadline));
        let remaining: Vec<&[u8]> = frames[offset..].iter().map(|f| f.data.as_slice()).collect();
        let result = sender.send_batch(&remaining);
        let consumed = result.consumed().min(remaining.len());
        outcome.sent += result.sent as u64;
        outcome.short += result.short as u64;
        offset += consumed;
        match result.failure {
            None => {
                if consumed == 0 {
                    return Err(io::Error::other(format!(
                        "sender accepted no frame without reporting an error \
                         ({} frames pending)",
                        remaining.len()
                    )));
                }
                retry_since = None;
            }
            Some(kind) => {
                match kind {
                    FailureKind::WouldBlock => outcome.would_block += 1,
                    FailureKind::Retryable | FailureKind::Fatal => outcome.send_err += 1,
                }
                if kind == FailureKind::Fatal {
                    return Err(result
                        .error
                        .unwrap_or_else(|| io::Error::other("send failed")));
                }
                let now = clock.now();
                let started = *retry_since.get_or_insert(now);
                if now.saturating_sub(started) >= RETRY_BUDGET {
                    let detail = result
                        .error
                        .map_or_else(|| format!("{kind:?}"), |e| e.to_string());
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "send retry budget ({} ms) exhausted: {detail}",
                            RETRY_BUDGET.as_millis()
                        ),
                    ));
                }
                clock.wait(now + RETRY_BACKOFF);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_row(
    out: &mut impl Write,
    path: &str,
    config: &Config,
    outcome: &Outcome,
    now: Duration,
    elapsed: Duration,
    last_sent: u64,
    done: bool,
    runtime_error: Option<&str>,
) -> io::Result<()> {
    let pps = |frames: u64, span: Duration| {
        if span.is_zero() {
            0.0
        } else {
            frames as f64 / span.as_secs_f64()
        }
    };
    let target_pps = config.pace.rate_pps();
    let speed = config.pace.speed_factor().map(|s| s.as_f64());
    let row = json!({
        "t_ms": now.as_millis() as u64,
        "pps_avg": outcome.sent as f64 / now.as_secs_f64().max(1e-9),
        "run": {
            "mode": "replay",
            "target_pps": target_pps,
            "threads": 1,
            "seed": null,
            "scenario": null,
            "pcap": path,
            "speed": speed,
        },
        "sent": outcome.sent,
        "pps_1s": pps(outcome.sent - last_sent, elapsed),
        "errors": {
            "send_err": outcome.send_err,
            "would_block": outcome.would_block,
            "load_err": 0,
            "short_send": outcome.short,
        },
        "profiles": [],
        "threads": [{
            "id": 0,
            "target_pps": target_pps,
            "sent": outcome.sent,
            "attempted": outcome.attempted,
            "send_err": outcome.send_err,
            "would_block": outcome.would_block,
            "short_send": outcome.short,
        }],
        "paused": false,
        "planned": outcome.planned(config),
        "attempted": outcome.attempted,
        "received": 0,
        "failed": outcome.attempted - outcome.sent,
        "final": done,
        "stopped": false,
        "runtime_error": runtime_error,
        "replay": {
            "sent": outcome.sent,
            "skipped": outcome.skipped,
            "loops": outcome.loops,
            "eof": outcome.eof,
            "truncated": outcome.truncated,
            "records": outcome.records,
            "count_hit": outcome.count_hit,
            "secs_hit": outcome.secs_hit,
            "skipped_reasons": outcome.skipped_reasons,
        },
    });
    writeln!(out, "{row}")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pcap::Speed;

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend(value.to_le_bytes());
    }

    fn global(out: &mut Vec<u8>) {
        push_u32(out, 0xa1b2_c3d4);
        out.extend(2u16.to_le_bytes());
        out.extend(4u16.to_le_bytes());
        push_u32(out, 0);
        push_u32(out, 0);
        push_u32(out, 65_535);
        push_u32(out, 1);
    }

    fn push_record(out: &mut Vec<u8>, sec: u32, frac: u32, orig: u32, data: &[u8]) {
        push_u32(out, sec);
        push_u32(out, frac);
        push_u32(out, data.len() as u32);
        push_u32(out, orig);
        out.extend_from_slice(data);
    }

    fn ipv4_frame(protocol: u8) -> Vec<u8> {
        let mut frame = vec![0u8; 14 + 20 + 8];
        frame[12] = 0x08;
        frame[13] = 0x00;
        frame[14] = 0x45;
        frame[17] = 28;
        frame[22] = 64;
        frame[23] = protocol;
        frame[26..30].copy_from_slice(&[10, 0, 0, 1]);
        frame[30..34].copy_from_slice(&[10, 0, 0, 2]);
        frame[34] = 0x04;
        frame[35] = 0xd2;
        frame[36] = 0x00;
        frame[37] = 0x50;
        frame
    }

    fn non_ip_frame() -> Vec<u8> {
        let mut frame = vec![0u8; 30];
        frame[12] = 0x08;
        frame[13] = 0x06;
        frame
    }

    fn pcap(records: &[(u32, u32, u32, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        global(&mut out);
        for (sec, frac, orig, data) in records {
            push_record(&mut out, *sec, *frac, *orig, data);
        }
        out
    }

    /// Microsecond timestamps from a millisecond list.
    fn us(ms: u32) -> u32 {
        ms * 1000
    }

    #[derive(Default)]
    struct TestClock {
        now: Duration,
        waits: Vec<Duration>,
    }

    impl Clock for TestClock {
        fn now(&self) -> Duration {
            self.now
        }

        fn wait(&mut self, deadline: Duration) {
            if deadline > self.now {
                self.now = deadline;
                self.waits.push(deadline);
            }
        }
    }

    #[derive(Default)]
    struct Recorder {
        batches: Vec<Vec<Vec<u8>>>,
    }

    impl Sender for Recorder {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            self.batches
                .push(frames.iter().map(|f| f.to_vec()).collect());
            BatchResult::ok(frames.len())
        }
    }

    struct Scripted<F> {
        calls: usize,
        f: F,
    }

    impl<F> Sender for Scripted<F>
    where
        F: FnMut(&[&[u8]], usize) -> BatchResult + Send,
    {
        fn send_batch(&mut self, frames: &[&[u8]]) -> BatchResult {
            let call = self.calls;
            self.calls += 1;
            (self.f)(frames, call)
        }
    }

    fn loaded(bytes: &[u8]) -> Arc<pcap::Preload> {
        Arc::new(pcap::preload(bytes, 1 << 20).unwrap())
    }

    fn run(
        bytes: &[u8],
        config: Config,
        sender: &mut impl Sender,
        clock: &mut impl Clock,
    ) -> (io::Result<Outcome>, Vec<serde_json::Value>) {
        let preload = loaded(bytes);
        let mut open = || Ok::<_, pcap::Error>(PreloadSource::new(Arc::clone(&preload)));
        let mut out = Vec::new();
        let result = replay("fixture.pcap", &config, &mut open, sender, clock, &mut out);
        let rows = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (result, rows)
    }

    fn ms(values: &[u64]) -> Vec<Duration> {
        values.iter().map(|v| Duration::from_millis(*v)).collect()
    }

    #[test]
    fn gt07_replay_fixture_counts_skip_and_truncated() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[
            (1, us(0), 42, ip.clone()),
            (1, us(10), 30, non_ip_frame()),
            (1, us(20), 62, ip.clone()),
            (1, us(30), 42, ip.clone()),
        ]);
        let config = Config::default();
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.records, 4);
        assert_eq!(outcome.attempted, 3);
        assert_eq!(outcome.sent, 3);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(
            outcome.skipped_reasons["unsupported or truncated IP header"],
            1
        );
        assert_eq!(outcome.truncated, 1);
        assert_eq!(outcome.loops, 0);
        assert!(outcome.eof);
        assert!(!outcome.count_hit && !outcome.secs_hit);
        // The truncated frame is sent as captured (42 bytes), never padded.
        assert_eq!(sender.batches.iter().map(Vec::len).sum::<usize>(), 3);
        assert!(sender.batches.iter().flatten().all(|f| f.len() == 42));
        let last = rows.last().unwrap();
        assert_eq!(
            last["run"],
            json!({"mode":"replay","target_pps":null,"threads":1,"seed":null,"scenario":null,"pcap":"fixture.pcap","speed":1.0})
        );
        assert_eq!(last["sent"], 3);
        assert_eq!(last["attempted"], 3);
        assert_eq!(last["failed"], 0);
        assert_eq!(last["planned"], 4);
        assert_eq!(last["final"], true);
        assert_eq!(last["runtime_error"], serde_json::Value::Null);
        assert_eq!(last["replay"]["sent"], 3);
        assert_eq!(last["replay"]["skipped"], 1);
        assert_eq!(last["replay"]["loops"], 0);
        assert_eq!(last["replay"]["eof"], true);
        assert_eq!(last["replay"]["truncated"], 1);
        assert_eq!(
            last["replay"]["skipped_reasons"]["unsupported or truncated IP header"],
            1
        );
        assert_eq!(
            last["errors"],
            json!({"send_err":0,"would_block":0,"load_err":0,"short_send":0})
        );

        // --send-non-ip forces the raw non-IP frame through; nothing is skipped.
        let config = Config {
            send_non_ip: true,
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 4);
        assert_eq!(outcome.skipped, 0);
        assert_eq!(outcome.truncated, 1);
        assert_eq!(
            sender
                .batches
                .iter()
                .flatten()
                .filter(|f| f.len() == 30)
                .count(),
            1
        );
        assert_eq!(rows.last().unwrap()["replay"]["skipped"], 0);
    }

    #[test]
    fn gt07_replay_short_frame_skip_reason() {
        let bytes = pcap(&[(1, us(0), 8, vec![0u8; 8])]);
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, Config::default(), &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 0);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(outcome.skipped_reasons["short Ethernet"], 1);
        assert_eq!(rows.last().unwrap()["replay"]["eof"], true);
    }

    #[test]
    fn gt08_replay_speed_deadlines() {
        let ip = ipv4_frame(17);
        // Original timestamps: 0, 100, 350, 1000 ms.
        let bytes = pcap(&[
            (1, us(0), 42, ip.clone()),
            (1, us(100), 42, ip.clone()),
            (1, us(350), 42, ip.clone()),
            (1, us(1000), 42, ip.clone()),
        ]);
        for (speed, expected_ms) in [
            ("0.5", vec![200u64, 700, 2000]),
            ("1", vec![100, 350, 1000]),
            ("2", vec![50, 175, 500]),
            ("10", vec![10, 35, 100]),
        ] {
            let pace = Pace::speed(speed.parse::<Speed>().unwrap());
            let config = Config {
                pace,
                ..Config::default()
            };
            let mut sender = Recorder::default();
            let mut clock = TestClock::default();
            let (result, _) = run(&bytes, config, &mut sender, &mut clock);
            let outcome = result.unwrap();
            assert_eq!(outcome.sent, 4, "speed {speed}");
            assert!(outcome.eof);
            assert_eq!(
                clock.waits,
                ms(&expected_ms),
                "speed {speed}: deadline conversion must be exact"
            );
            assert_eq!(sender.batches.iter().flatten().count(), 4, "speed {speed}");
        }
        // Speed 3 rounds each deadline once from the loop base:
        // 100 ms -> 33_333_333 ns, 350 ms -> 116_666_667 ns, 1 s -> 333_333_333 ns.
        let pace = Pace::speed("3".parse::<Speed>().unwrap());
        let mut timeline = Timeline::new(pace);
        let deadlines: Vec<u64> = [0, 100, 350, 1000]
            .iter()
            .map(|v| timeline.deadline(*v * 1_000_000))
            .collect();
        assert_eq!(deadlines, vec![0, 33_333_333, 116_666_667, 333_333_333]);
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let config = Config {
            pace,
            ..Config::default()
        };
        let (result, _) = run(&bytes, config, &mut sender, &mut clock);
        result.unwrap();
        assert_eq!(
            clock.waits,
            vec![
                Duration::from_nanos(33_333_333),
                Duration::from_nanos(116_666_667),
                Duration::from_nanos(333_333_333)
            ]
        );
    }

    #[test]
    fn gt08_replay_rate_deadlines_and_skips() {
        let ip = ipv4_frame(17);
        // Original timestamps are far apart and must be ignored in rate mode.
        let bytes = pcap(&[
            (10, us(0), 42, ip.clone()),
            (20, us(500), 42, ip.clone()),
            (30, us(0), 42, ip.clone()),
        ]);
        for (rate, expected) in [(1u64, ms(&[1000, 2000])), (1000, ms(&[1, 2]))] {
            let config = Config {
                pace: Pace::rate(rate).unwrap(),
                ..Config::default()
            };
            let mut sender = Recorder::default();
            let mut clock = TestClock::default();
            let (result, _) = run(&bytes, config, &mut sender, &mut clock);
            let outcome = result.unwrap();
            assert_eq!(outcome.sent, 3, "rate {rate}");
            assert_eq!(clock.waits, expected, "rate {rate}");
        }

        // Skipped non-IP frames consume no rate slot: [IP, non-IP, IP] at
        // 1000 pps waits for 0 and 1 ms only.
        let mixed = pcap(&[
            (10, us(0), 42, ip.clone()),
            (20, us(500), 30, non_ip_frame()),
            (30, us(0), 42, ip.clone()),
        ]);
        let config = Config {
            pace: Pace::rate(1000).unwrap(),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, _) = run(&mixed, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 2);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(clock.waits, ms(&[1]));

        // 100000 pps: 10 us spacing, deadlines within a 1 ms window are
        // coalesced into batches of at most BATCH (32); the second batch
        // starts at 320 us.
        let many: Vec<_> = (0..40)
            .map(|i| (1, us(i * 10), 42, ipv4_frame(17)))
            .collect();
        let bytes = pcap(&many);
        let config = Config {
            pace: Pace::rate(100_000).unwrap(),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, _) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 40);
        assert_eq!(clock.waits, vec![Duration::from_micros(320)]);
        let sizes: Vec<usize> = sender.batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![32, 8]);
    }

    #[test]
    fn gt08_replay_loop_zero_gap_between_last_and_first() {
        let ip = ipv4_frame(17);
        // Trace duration 800 ms; --secs 3 loops 3 times and replays 11 frames.
        let bytes = pcap(&[
            (1, us(0), 42, ip.clone()),
            (1, us(400), 42, ip.clone()),
            (1, us(800), 42, ip.clone()),
        ]);
        let config = Config {
            max_secs: Some(3),
            loop_forever: true,
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 11);
        assert_eq!(outcome.attempted, 11);
        assert_eq!(outcome.loops, 3);
        // 11 frames are sent; the 12th record read is the frame due at 3.2 s,
        // which is at/after --secs and is dropped after being read.
        assert_eq!(outcome.records, 12);
        assert!(outcome.secs_hit);
        assert!(!outcome.count_hit);
        assert!(!outcome.eof);
        // Loop boundary: 800 -> 800, 1600 -> 1600, 2400 -> 2400 (zero gap);
        // a frame due exactly at the current clock reading needs no wait.
        assert_eq!(clock.waits, ms(&[400, 800, 1200, 1600, 2000, 2400, 2800]));
        assert_eq!(clock.now(), Duration::from_millis(2800));
        let last = rows.last().unwrap();
        assert_eq!(last["final"], true);
        assert_eq!(last["replay"]["loops"], 3);
        assert_eq!(last["replay"]["secs_hit"], true);
        assert_eq!(last["replay"]["eof"], false);
        assert_eq!(last["sent"], 11);
        assert_eq!(last["replay"]["sent"], 11);
    }

    #[test]
    fn gt08_replay_rate_loop_continues_spacing() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[(1, us(0), 42, ip.clone()), (1, us(1500), 42, ip.clone())]);
        let config = Config {
            pace: Pace::rate(1000).unwrap(),
            max_frames: Some(5),
            loop_forever: true,
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, _) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 5);
        assert_eq!(outcome.loops, 2);
        assert!(outcome.count_hit);
        assert!(!outcome.eof);
        assert_eq!(clock.waits, ms(&[1, 2, 3, 4]));
    }

    #[test]
    fn replay_count_limits_emitted_frames_not_skips() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[
            (1, us(0), 42, ip.clone()),
            (1, us(100), 30, non_ip_frame()),
            (1, us(200), 42, ip.clone()),
            (1, us(300), 42, ip.clone()),
        ]);
        let config = Config {
            max_frames: Some(2),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.attempted, 2);
        assert_eq!(outcome.sent, 2);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(outcome.records, 3);
        assert!(outcome.count_hit);
        assert!(!outcome.eof);
        assert_eq!(clock.waits, ms(&[200]));
        let last = rows.last().unwrap();
        assert_eq!(last["planned"], 2);
        assert_eq!(last["replay"]["count_hit"], true);
        assert_eq!(last["final"], true);
    }

    #[test]
    fn replay_skips_do_not_cancel_secs_limit() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[
            (1, us(0), 42, ip.clone()),
            (1, us(500), 42, ip.clone()),
            (1, us(1000), 30, non_ip_frame()),
            (1, us(1500), 42, ip.clone()),
        ]);
        let config = Config {
            max_secs: Some(1),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, _) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        // Frame at 1500 ms is on/after the 1 s limit; the non-IP record at
        // 1000 ms is still skipped and counted (it does not extend time).
        assert_eq!(outcome.sent, 2);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(outcome.records, 4);
        assert!(outcome.secs_hit);
        assert!(!outcome.eof);
        assert_eq!(clock.waits, ms(&[500]));
    }

    #[test]
    fn replay_fatal_error_ends_run_and_reports_row() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[
            (1, us(0), 42, ip.clone()),
            (1, us(100), 42, ip.clone()),
            (1, us(200), 42, ip.clone()),
        ]);
        let mut sender = Scripted {
            calls: 0,
            f: |frames: &[&[u8]], call: usize| {
                if call == 1 {
                    BatchResult {
                        sent: 0,
                        short: 0,
                        unsent: frames.len(),
                        partial: false,
                        failure: Some(FailureKind::Fatal),
                        error: Some(io::Error::other("socket broke")),
                    }
                } else {
                    BatchResult::ok(frames.len())
                }
            },
        };
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, Config::default(), &mut sender, &mut clock);
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), "socket broke");
        let last = rows.last().unwrap();
        assert_eq!(last["final"], true);
        assert_eq!(last["sent"], 1);
        assert_eq!(last["attempted"], 2);
        assert_eq!(last["failed"], 1);
        assert_eq!(last["errors"]["send_err"], 1);
        assert_eq!(last["runtime_error"], "socket broke");
        assert_eq!(last["replay"]["sent"], 1);
    }

    #[test]
    fn replay_retries_without_block_and_reports_counts() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[(1, us(0), 42, ip)]);
        // First two calls block; the third call completes the frame.
        let mut sender = Scripted {
            calls: 0,
            f: |frames: &[&[u8]], call: usize| match call {
                0 | 1 => BatchResult {
                    sent: 0,
                    short: 0,
                    unsent: frames.len(),
                    partial: false,
                    failure: Some(FailureKind::WouldBlock),
                    error: Some(io::ErrorKind::WouldBlock.into()),
                },
                _ => BatchResult::ok(frames.len()),
            },
        };
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, Config::default(), &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 1);
        assert_eq!(outcome.would_block, 2);
        assert_eq!(outcome.send_err, 0);
        assert_eq!(clock.waits, ms(&[1, 2]));
        let last = rows.last().unwrap();
        assert_eq!(
            last["errors"],
            json!({"send_err":0,"would_block":2,"load_err":0,"short_send":0})
        );
        assert_eq!(last["final"], true);
    }

    #[test]
    fn replay_retry_budget_times_out() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[(1, us(0), 42, ip)]);
        let mut sender = Scripted {
            calls: 0,
            f: |frames: &[&[u8]], _: usize| BatchResult {
                sent: 0,
                short: 0,
                unsent: frames.len(),
                partial: false,
                failure: Some(FailureKind::WouldBlock),
                error: Some(io::ErrorKind::WouldBlock.into()),
            },
        };
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, Config::default(), &mut sender, &mut clock);
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("retry budget"), "{err}");
        assert_eq!(clock.waits.len(), 1000);
        let last = rows.last().unwrap();
        assert_eq!(last["final"], true);
        assert_eq!(last["sent"], 0);
        assert!(
            last["runtime_error"]
                .as_str()
                .unwrap()
                .contains("retry budget")
        );
    }

    #[test]
    fn replay_loop_rejects_all_skipped_and_zero_duration_speed() {
        // All records skipped: looping would never advance replay time.
        let bytes = pcap(&[(1, us(0), 30, non_ip_frame())]);
        let config = Config {
            loop_forever: true,
            max_secs: Some(1),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("no sendable frames"), "{err}");
        assert_eq!(rows.last().unwrap()["final"], true);
        assert_eq!(rows.last().unwrap()["runtime_error"], err.to_string());

        // One-frame trace in speed mode has zero duration: looping would
        // spin without pacing unless --count bounds it.
        let bytes = pcap(&[(1, us(0), 42, ipv4_frame(17))]);
        let config = Config {
            loop_forever: true,
            max_secs: Some(1),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--rate"), "{err}");
        assert_eq!(rows.last().unwrap()["final"], true);

        // The same trace with --count is finite and allowed.
        let config = Config {
            loop_forever: true,
            max_frames: Some(3),
            ..Config::default()
        };
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 3);
        assert_eq!(outcome.loops, 2);
        assert!(outcome.count_hit);
        assert_eq!(clock.waits, Vec::<Duration>::new());
        assert_eq!(rows.last().unwrap()["final"], true);
    }

    #[test]
    fn replay_dry_run_clock_and_sender_do_not_wait() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[(1, us(0), 42, ip.clone()), (1, us(5000), 42, ip.clone())]);
        let config = Config::default();
        let mut sender = DryRunSender;
        let mut clock = DryRunClock;
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 2);
        assert!(outcome.eof);
        assert_eq!(rows.len(), 1, "dry run emits only the final row");
        assert_eq!(rows[0]["t_ms"], 0);
        assert_eq!(rows[0]["final"], true);
    }

    #[test]
    fn replay_pcap_error_maps_to_invalid_input_with_record() {
        let ip = ipv4_frame(17);
        let mut bytes = pcap(&[(1, us(0), 42, ip)]);
        // 24-byte global header + 16-byte record header + 42-byte payload;
        // eight extra bytes are a truncated second record header.
        bytes.extend_from_slice(&[0u8; 8]);
        let config = Config::default();
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let mut open = || pcap::PcapReader::new(io::Cursor::new(bytes.clone()));
        let mut out = Vec::new();
        let result = replay(
            "fixture.pcap",
            &config,
            &mut open,
            &mut sender,
            &mut clock,
            &mut out,
        );
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("record 2"), "{err}");
        assert!(err.to_string().contains("offset 82"), "{err}");
        let rows: Vec<serde_json::Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let last = rows.last().unwrap();
        assert_eq!(last["final"], true);
        assert_eq!(last["sent"], 1);
        assert!(last["runtime_error"].as_str().unwrap().contains("record 2"));
    }

    #[test]
    fn replay_records_restart_each_loop() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[(1, us(0), 42, ip.clone()), (1, us(100), 42, ip.clone())]);
        let config = Config {
            max_frames: Some(5),
            loop_forever: true,
            ..Config::default()
        };
        let mut clock = TestClock::default();
        let mut sender = Recorder::default();
        // Streaming-style source via PcapReader over the same bytes.
        let mut open = || pcap::PcapReader::new(io::Cursor::new(bytes.clone()));
        let mut out = Vec::new();
        let outcome = replay(
            "fixture.pcap",
            &config,
            &mut open,
            &mut sender,
            &mut clock,
            &mut out,
        )
        .unwrap();
        assert_eq!(outcome.sent, 5);
        assert_eq!(outcome.records, 5);
        assert_eq!(outcome.loops, 2);
        assert!(outcome.count_hit);
        // First frames of loops land on the previous loop's last deadline.
        assert_eq!(clock.waits, ms(&[100, 200]));
    }

    #[test]
    fn replay_no_loop_stops_at_eof() {
        let ip = ipv4_frame(17);
        let bytes = pcap(&[(1, us(0), 42, ip.clone()), (1, us(100), 42, ip.clone())]);
        let config = Config::default();
        let mut sender = Recorder::default();
        let mut clock = TestClock::default();
        let (result, rows) = run(&bytes, config, &mut sender, &mut clock);
        let outcome = result.unwrap();
        assert_eq!(outcome.sent, 2);
        assert!(outcome.eof);
        assert_eq!(outcome.loops, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["replay"]["records"], 2);
        assert_eq!(rows[0]["planned"], 2);
    }
}
