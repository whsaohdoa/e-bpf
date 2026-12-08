//! The reporting port: `AggRecord` → `WindowReport` and batch cutting.
//!
//! This is the write side of the aggregation pipeline that the probe already
//! drives (`probe::sink::AggSink`): the scan loop hands over merged rows, this
//! module converts them into contract-shaped windows, selects what fits the
//! per-window limits (E8-2) and commits them to the bounded spool, which the
//! reporter drains in batches that respect §2.7 (E8-3).
//!
//! Two conversions deserve attention:
//!
//! - `key_hash` is computed once, here, from the aggregation key
//!   (`crate::keyhash`). The control plane never recomputes it (§5.5): a hash
//!   that differs between the two sides would turn every report into an alert.
//! - `first_seen`/`last_seen` are monotonic nanoseconds. The wire carries them
//!   as *offsets from the window start* (proto comments in `control.proto`), so
//!   they are plain subtractions and need no clock at all. Only
//!   `window_start` — a display value — is converted to wall clock (§9);
//!   alignment always uses `window_id`, which is monotonic bucket arithmetic
//!   (`ts_ns / window_ns`) and therefore stable across the two clocks.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use probe::{
    aggregate::AggRecord,
    sink::{AggSink, ReportSample, SampleSink},
};
use probe_common::{
    ACTION_BLOCK, ACTION_PASS, DIRECTION_INGRESS, FAMILY_IPV4, FAMILY_IPV6, ProbeConfig,
};
use prost::Message as _;

use crate::{clock::ClockOffset, epoch, keyhash, pb, spool::Spool};

/// §2.7: at most 1000 windows per `ReportWindows` call.
pub const MAX_WINDOWS_PER_BATCH: usize = 1_000;

/// §2.7: at most 4 MiB per `ReportWindows` call.
pub const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// ADR-0005 / §4.3: at most 1000 samples per window, independent of the byte
/// budget.  Beyond this the samples are truncated deterministically (block rows
/// first, then ascending `key_hash`) and the window is flagged `truncated`.
pub const MAX_SAMPLES_PER_WINDOW: usize = 1_000;

/// §4.3: per-window wire budget.  `MAX_BATCH_BYTES` is 4 MiB; leaving a margin
/// keeps a single large window from consuming an entire batch and from tripping
/// the control plane's receive limit (§6.4 #17).  Aggregates are kept first,
/// samples fill the rest, and any omission sets `truncated`.
pub const MAX_WINDOW_WIRE_BYTES: usize = 3_500_000;

/// Contract: `Sample.five_tuple` is display-only and capped at 128 bytes
/// (`probe/src/sink.rs` already truncates it; this is the defensive second gate
/// for samples that arrive from another source).
const MAX_FIVE_TUPLE_BYTES: usize = 128;

/// Nanoseconds per millisecond, for `WindowReport.window_ms`.
const NANOS_PER_MS: u64 = 1_000_000;

/// An [`AggSink`] that queues contract windows for the state machine.
///
/// `write_rows` and `flush` are O(rows) and never block on the network: the
/// probe's scan loop must not care whether the control plane is reachable.
///
/// It is also the [`SampleSink`] of the pipeline (§5.5): the samples of a window
/// arrive through [`SampleSink::write_report_samples`] and are stashed until the
/// aggregate rows of that same window show up in [`AggSink::write_rows`], which
/// is where they are joined.  Both ports share one instance (the pipeline writes
/// samples first), and the sink is `Clone`-able because the probe owns it.
#[derive(Clone)]
pub struct ReportSink {
    /// Bounded store for closed windows (E8-3); the reporter drains it.
    spool: Arc<dyn Spool>,
    samples: SampleStash,
    clock: ClockOffset,
    /// Window-level metadata stamped into every emitted window (§4.2, §4.6).
    ///
    /// The pipeline writes through *clones* of this sink, so the applied
    /// configuration is shared through a handle instead of being copied into
    /// each clone: the next window sees the configuration that is in effect
    /// when it is assembled.
    meta: WindowMeta,
    /// Boot epoch stamped into every wire window id (E8-4 D9).  It is never
    /// zero: windows are always reported under a resolvable epoch.
    epoch: u64,
    limits: Limits,
    /// `false` when sample reporting is switched off (`--report-samples=off`):
    /// an aggregate row then has no sample *by design*, so it must not be
    /// flagged `sample_dropped`.
    expect_samples: bool,
    counters: Counters,
}

/// Selection limits of one window (see [`MAX_SAMPLES_PER_WINDOW`] and
/// [`MAX_WINDOW_WIRE_BYTES`]); configurable for tests and the CLI.
#[derive(Clone, Copy, Debug)]
struct Limits {
    max_samples: usize,
    max_window_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_samples: MAX_SAMPLES_PER_WINDOW,
            max_window_bytes: MAX_WINDOW_WIRE_BYTES,
        }
    }
}

/// Defensive-fixup counters, observable so tests can assert that a fixup
/// happened instead of only that nothing panicked.
#[derive(Clone, Debug, Default)]
struct Counters {
    duplicate_samples: Arc<AtomicU64>,
    clamped_offsets: Arc<AtomicU64>,
    truncated_five_tuples: Arc<AtomicU64>,
}

/// Window-level metadata shared between the data-path sink and the agent loop.
///
/// v2 requires `config_version`, `src_prefix_v4_bits` and `src_prefix_v6_bits`
/// on every `WindowReport` (§4.2), and every aggregate row inside a window must
/// share them.  The agent applies a new configuration only after the open window
/// closes (§4.6), so one snapshot per window is enough: it is published exactly
/// once, right after `Probe::apply_config` flushed the rows bucketed with the old
/// width.
///
/// The pipeline writes through clones of the same [`ReportSink`], so the values
/// live behind one shared handle rather than being copied into each clone.  All
/// reads and writes happen on the agent-loop thread that also drives the
/// pipeline, and an update is bracketed between window emissions, so a window
/// never observes a half-updated snapshot; relaxed orderings are therefore
/// enough.
#[derive(Clone, Debug)]
pub struct WindowMeta {
    shared: Arc<WindowMetaShared>,
}

#[derive(Debug)]
struct WindowMetaShared {
    config_version: AtomicU64,
    window_ns: AtomicU64,
    src_prefix_v4_bits: AtomicU32,
    src_prefix_v6_bits: AtomicU32,
}

/// One read of [`WindowMeta`], taken once per emitted window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowMetadata {
    /// Envelope version of the configuration in effect; `0` = default config.
    pub config_version: u64,
    /// Window width of that configuration, used for `window_ms` and offsets.
    pub window_ns: u64,
    /// `ProbeConfig.ipv4_prefix_len` written to the data path.
    pub src_prefix_v4_bits: u32,
    /// `ProbeConfig.ipv6_prefix_len` written to the data path.
    pub src_prefix_v6_bits: u32,
}

impl WindowMeta {
    /// Metadata of a configuration that has not been published yet: version `0`
    /// (the contract's "default configuration") with the *real* prefix lengths
    /// the data path was bootstrapped with — never invented zeroes.
    pub fn new(config_version: u64, config: &ProbeConfig) -> Self {
        let meta = Self::from_window_ns(config.window_ns);
        meta.publish(config_version, config);
        meta
    }

    /// Metadata without a known prefix configuration (`new`, and sinks used by
    /// unit tests that do not exercise the metadata fields).
    fn from_window_ns(window_ns: u64) -> Self {
        Self {
            shared: Arc::new(WindowMetaShared {
                config_version: AtomicU64::new(0),
                window_ns: AtomicU64::new(window_ns),
                src_prefix_v4_bits: AtomicU32::new(0),
                src_prefix_v6_bits: AtomicU32::new(0),
            }),
        }
    }

    /// Publishes the configuration that is now in effect in the data path.
    ///
    /// Called after a successful apply; the windows already flushed by that
    /// apply were assembled with the previous snapshot.
    pub fn update(&self, config_version: u64, config: &ProbeConfig) {
        self.publish(config_version, config);
    }

    fn publish(&self, config_version: u64, config: &ProbeConfig) {
        self.shared
            .config_version
            .store(config_version, Ordering::Relaxed);
        self.shared
            .window_ns
            .store(config.window_ns, Ordering::Relaxed);
        self.shared
            .src_prefix_v4_bits
            .store(u32::from(config.ipv4_prefix_len), Ordering::Relaxed);
        self.shared
            .src_prefix_v6_bits
            .store(u32::from(config.ipv6_prefix_len), Ordering::Relaxed);
    }

    /// The snapshot an emitted window is stamped with.
    pub fn snapshot(&self) -> WindowMetadata {
        WindowMetadata {
            config_version: self.shared.config_version.load(Ordering::Relaxed),
            window_ns: self.shared.window_ns.load(Ordering::Relaxed),
            src_prefix_v4_bits: self.shared.src_prefix_v4_bits.load(Ordering::Relaxed),
            src_prefix_v6_bits: self.shared.src_prefix_v6_bits.load(Ordering::Relaxed),
        }
    }
}

impl ReportSink {
    /// `window_ns` is the window length of the *applied* configuration; it is
    /// part of the wire format (`window_ms`) and of the offset arithmetic.
    pub fn new(clock: ClockOffset, window_ns: u64, spool: Arc<dyn Spool>) -> Self {
        Self {
            spool,
            samples: SampleStash::default(),
            clock,
            // The bootstrap window width; the binary replaces the version and
            // prefix lengths from the configuration actually written to the
            // data path through `with_window_meta`, so a window never carries
            // guessed metadata.
            meta: WindowMeta::from_window_ns(window_ns),
            // E8-4: tests and any caller that does not know the epoch yet use
            // the first real epoch.  Zero is the legacy (E8-3) marker and must
            // never be stamped by this sink.
            epoch: 1,
            limits: Limits::default(),
            expect_samples: true,
            counters: Counters::default(),
        }
    }

    /// Sets the boot epoch stamped into reported window ids (E8-4 D9).
    ///
    /// The value comes from [`crate::epoch::resolve_epoch`] at startup; see
    /// `<state-dir>/epoch.json`.
    pub fn with_epoch(mut self, epoch: u64) -> Self {
        assert!(
            (1..=epoch::MAX_EPOCH).contains(&epoch),
            "the boot epoch must be in 1..={}, got {epoch}",
            epoch::MAX_EPOCH
        );
        self.epoch = epoch;
        self
    }

    /// The epoch this sink stamps into wire window ids.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Replaces the window-level metadata stamped into new windows (§4.2).
    ///
    /// The binary creates the handle from the bootstrap configuration and passes
    /// a clone to the agent loop, which updates it after every successful apply:
    /// the sink the pipeline writes through is a different clone, so both see
    /// the new values.
    pub fn with_window_meta(mut self, meta: WindowMeta) -> Self {
        self.meta = meta;
        self
    }

    /// The shared handle the agent loop updates after a configuration apply.
    pub fn window_meta(&self) -> WindowMeta {
        self.meta.clone()
    }

    /// Overrides the per-window selection limits.
    pub fn with_limits(mut self, max_samples: usize, max_window_bytes: usize) -> Self {
        self.limits = Limits {
            max_samples,
            max_window_bytes,
        };
        self
    }

    /// Declares whether samples are expected at all (`--report-samples`).
    ///
    /// With `expect_samples = false` the windows carry aggregate rows only and
    /// their `sample_dropped` flags keep the value reported by the pipeline.
    pub fn expect_samples(mut self, expect_samples: bool) -> Self {
        self.expect_samples = expect_samples;
        self
    }

    /// A handle the reporter (or a test) uses to drain the spool.
    pub fn spool(&self) -> Arc<dyn Spool> {
        Arc::clone(&self.spool)
    }

    /// A handle to the samples stashed for windows that are not queued yet.
    pub fn samples(&self) -> SampleStash {
        self.samples.clone()
    }

    /// Samples dropped because `(window_id, key_hash)` was already present.
    pub fn duplicate_samples(&self) -> u64 {
        self.counters.duplicate_samples.load(Ordering::Relaxed)
    }

    /// `ts_offset_ns` values outside `[0, window_ns)` that were clamped.
    pub fn clamped_offsets(&self) -> u64 {
        self.counters.clamped_offsets.load(Ordering::Relaxed)
    }

    /// `five_tuple` strings that exceeded [`MAX_FIVE_TUPLE_BYTES`] and were cut.
    pub fn truncated_five_tuples(&self) -> u64 {
        self.counters.truncated_five_tuples.load(Ordering::Relaxed)
    }
}

/// Report samples waiting for the aggregate rows of their window.
///
/// The pipeline writes the samples of a closed window before its aggregate rows,
/// so the two arrive in one `report_closed` step; a map keyed by `window_id`
/// keeps that join independent of the order the rows are grouped in.  Windows are
/// strictly increasing, so inserting samples of a newer window evicts every older
/// window that never got its aggregate rows -- an orphan sample can only mean a
/// window the pipeline never reports, and dropping it here bounds the memory.
#[derive(Clone, Default)]
pub struct SampleStash {
    pending: Arc<Mutex<HashMap<u64, Vec<ReportSample>>>>,
}

impl SampleStash {
    /// Stashes `samples`, dropping windows older than the oldest one in the call.
    pub fn insert(&self, samples: &[ReportSample]) {
        let Some(oldest) = samples.iter().map(|sample| sample.window_id).min() else {
            return;
        };
        let mut pending = self.lock();
        pending.retain(|window_id, _| *window_id >= oldest);
        for sample in samples {
            pending
                .entry(sample.window_id)
                .or_default()
                .push(sample.clone());
        }
    }

    /// Takes the stashed samples of one window.
    pub fn take(&self, window_id: u64) -> Vec<ReportSample> {
        self.lock().remove(&window_id).unwrap_or_default()
    }

    /// Number of windows currently waiting, for assertions.
    pub fn windows(&self) -> usize {
        self.lock().len()
    }

    /// Number of samples currently waiting, for assertions.
    pub fn len(&self) -> usize {
        self.lock().values().map(Vec::len).sum()
    }

    /// `true` when no sample is waiting.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, Vec<ReportSample>>> {
        // No code panics while holding this lock (`insert` only clones and moves),
        // so a poisoned lock cannot happen; recover instead of panicking in the
        // probe's reporting path.
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One aggregate row prepared for deterministic ordering (E8-2).
struct PreparedRow {
    window_id: u64,
    complete: bool,
    block: bool,
    key_hash: [u8; 32],
    aggregate: pb::Aggregate,
}

impl AggSink for ReportSink {
    /// Groups `rows` into contract windows and selects what fits the limits.
    ///
    /// E8-2 replaces the old "one oversized window is dropped entirely" policy:
    /// aggregate rows are kept in a deterministic order (block rows first, then
    /// ascending `key_hash`) until the byte budget is spent, then the samples of
    /// the kept keys fill the remaining budget in the same order, at most
    /// `max_samples`.  Any omission sets `truncated`, and a key whose sample was
    /// dropped for any reason gets `sample_dropped` (§4.3, D2/D3).
    ///
    /// E8-4: the pipeline counts windows from zero in this boot, so this is
    /// where the boot epoch is stamped: the spool, the reporter and the wire see
    /// `wire_window_id(epoch, mono)` only.  Samples are stashed per monotonic
    /// window id, so the join happens before the stamping.
    fn write_rows(&mut self, rows: &[AggRecord]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        // One snapshot for the whole batch: the rows handed to `write_rows`
        // belong to windows assembled with the configuration in effect now, and
        // a mid-window configuration change is deferred until the window closes
        // (§4.6), so a single window can never mix two snapshots.
        let meta = self.meta.snapshot();
        let window_ms = (meta.window_ns / NANOS_PER_MS) as u32;
        // Rows for one window are usually adjacent, but nothing in the pipeline
        // promises it.  Sort once with an explicit total order -- window id, then
        // block rows, then key_hash -- so the wire content never depends on the
        // order the pipeline happened to emit (no HashMap/insertion order; D1).
        // The key hash is computed once here instead of twice.
        let mut prepared: Vec<PreparedRow> = rows
            .iter()
            .map(|row| {
                let wire_window = epoch::wire_window_id(self.epoch, row.window_id);
                let window_start_mono = epoch::window_start_ns(wire_window, meta.window_ns);
                let key_hash = keyhash::key_hash(&row.key);
                PreparedRow {
                    window_id: wire_window,
                    complete: row.window_complete,
                    block: row.key.action == ACTION_BLOCK,
                    key_hash,
                    aggregate: pb::Aggregate {
                        key_hash: key_hash.to_vec(),
                        packets: row.count,
                        // Offsets from the window start, in monotonic nanoseconds:
                        // both sides share the time base, so no clock conversion
                        // applies.
                        first_seen_offset_ns: row.first_seen.saturating_sub(window_start_mono),
                        last_seen_offset_ns: row.last_seen.saturating_sub(window_start_mono),
                        sample_dropped: row.sample_dropped,
                        degraded: row.degraded,
                        // v2 dimensions come from the same `AggKey` that produced
                        // `key_hash` (§4.5): the hash layout must not change, only
                        // the contract gains readable dimensions.
                        direction: wire_direction(row.key.direction),
                        family: wire_family(row.key.family),
                        action: wire_action(row.key.action),
                        reason: u32::from(row.key.reason),
                        rule_index: row.key.rule_id,
                        src_prefix: row.key.src_prefix.to_vec(),
                        dst_addr: row.key.dst_addr.to_vec(),
                        // The data path stores the port in network byte order,
                        // the contract carries the host-order number (§4.3).
                        dst_port: u32::from(u16::from_be(row.key.dst_port)),
                        protocol: u32::from(row.key.protocol),
                    },
                }
            })
            .collect();
        prepared.sort_by(|a, b| {
            a.window_id
                .cmp(&b.window_id)
                .then_with(|| b.block.cmp(&a.block)) // `true` (block) sorts first
                .then_with(|| a.key_hash.cmp(&b.key_hash))
        });
        // Rows of one window are now adjacent, so grouping is a single pass.
        let mut windows: Vec<pb::WindowReport> = Vec::new();
        let mut current_window: Option<u64> = None;
        for prepared in prepared {
            if current_window == Some(prepared.window_id) {
                let window = windows.last_mut().expect("current window was pushed");
                // Defensive de-duplication: aggregation is per key already, but a
                // repeated row must not double count.  Same key => same hash, so
                // duplicates are adjacent after the sort.
                if let Some(last) = window.aggregates.last_mut()
                    && last.key_hash == prepared.key_hash
                {
                    let aggregate = prepared.aggregate;
                    last.packets = last.packets.saturating_add(aggregate.packets);
                    last.first_seen_offset_ns = last
                        .first_seen_offset_ns
                        .min(aggregate.first_seen_offset_ns);
                    last.last_seen_offset_ns =
                        last.last_seen_offset_ns.max(aggregate.last_seen_offset_ns);
                    last.sample_dropped |= aggregate.sample_dropped;
                    last.degraded |= aggregate.degraded;
                    continue;
                }
                window.aggregates.push(prepared.aggregate);
                continue;
            }
            current_window = Some(prepared.window_id);
            windows.push(pb::WindowReport {
                window_id: prepared.window_id,
                window_ms,
                complete: prepared.complete,
                // Display value only; alignment uses `window_id` (§9), and the
                // multiplication runs on the monotonic part (§4.2).
                window_start: Some(
                    self.clock
                        .timestamp(epoch::window_start_ns(prepared.window_id, meta.window_ns)),
                ),
                // Window-level metadata of the configuration that produced the
                // rows: the apply that changes it flushes the old window first
                // (§4.6), so one snapshot covers the whole window.
                config_version: meta.config_version,
                src_prefix_v4_bits: meta.src_prefix_v4_bits,
                src_prefix_v6_bits: meta.src_prefix_v6_bits,
                aggregates: vec![prepared.aggregate],
                truncated: false,
                samples: Vec::new(),
            });
        }
        for window in &mut windows {
            // The pipeline stashes samples under the monotonic id; the wire id
            // in the window only differs in its high epoch bits.
            let stashed = self.samples.take(epoch::mono_window_of(window.window_id));
            self.assemble_window(window, stashed);
            let samples = std::mem::take(&mut window.samples);
            match self.spool.commit(window, &samples, self.expect_samples) {
                Ok(crate::spool::CommitOutcome::Stored) => {}
                Ok(outcome) => log::warn!(
                    "window {}: spool degraded the commit to {outcome:?}",
                    window.window_id
                ),
                Err(error) => log::error!(
                    "window {}: spool commit failed: {error:#}",
                    window.window_id
                ),
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        // The spool already fsyncs every commit; this is the explicit flush
        // point the shutdown path uses before the final report (§5.4).
        self.spool.flush()
    }
}

impl ReportSink {
    /// Joins the stashed samples of one window and applies the selection limits.
    ///
    /// The budget is accumulated field by field (each row's own `encoded_len`),
    /// never by re-encoding the whole window per row (that would be O(n^2), §6.4
    /// #17); a single `encoded_len` re-check at the end proves the invariant.
    fn assemble_window(&self, window: &mut pb::WindowReport, stashed: Vec<ReportSample>) {
        let limits = self.limits;
        // Clamping uses the window width the rows were bucketed with.
        let meta = self.meta.snapshot();
        // Header size with the worst-case `truncated` flag, so the incremental
        // accounting below can only over-estimate, never under-estimate.
        let header = pb::WindowReport {
            window_id: window.window_id,
            window_ms: window.window_ms,
            complete: window.complete,
            window_start: window.window_start,
            config_version: window.config_version,
            src_prefix_v4_bits: window.src_prefix_v4_bits,
            src_prefix_v6_bits: window.src_prefix_v6_bits,
            aggregates: Vec::new(),
            samples: Vec::new(),
            truncated: true,
        }
        .encoded_len();
        let mut bytes = header;
        let mut truncated = false;
        // 1. Aggregates first: a strict prefix of the deterministic order, so the
        //    block rows the operator cares about survive a tight budget.
        let aggregates = std::mem::take(&mut window.aggregates);
        let mut kept = Vec::with_capacity(aggregates.len());
        for aggregate in aggregates {
            let size = aggregate.encoded_len();
            if bytes + size > limits.max_window_bytes {
                truncated = true;
                break;
            }
            bytes += size;
            kept.push(aggregate);
        }
        window.aggregates = kept;
        // A sample is only reportable when its aggregate row was kept: dropping
        // an aggregate and keeping its sample would make the window contradict
        // itself (§4.3 #4).
        let kept_keys: HashSet<Vec<u8>> = window
            .aggregates
            .iter()
            .map(|aggregate| aggregate.key_hash.clone())
            .collect();
        // 2. Samples: defensive de-duplication (first one wins), orphan removal,
        //    deterministic order (block first, then ascending key_hash), then the
        //    count and byte limits.
        let mut seen: HashSet<[u8; 32]> = HashSet::with_capacity(stashed.len());
        let mut candidates: Vec<ReportSample> = Vec::with_capacity(stashed.len());
        for sample in stashed {
            if !seen.insert(sample.key_hash) {
                self.counters
                    .duplicate_samples
                    .fetch_add(1, Ordering::Relaxed);
                log::debug!(
                    "window {}: dropping a duplicate sample for key {}",
                    window.window_id,
                    hex(&sample.key_hash)
                );
                continue;
            }
            if !kept_keys.contains(sample.key_hash.as_slice()) {
                // No aggregate row: the pipeline never aggregated this key (or
                // the row was truncated away).  That is not a sample loss the
                // control plane can act on, and it is not truncation either.
                continue;
            }
            candidates.push(sample);
        }
        candidates.sort_by(|a, b| {
            b.block
                .cmp(&a.block)
                .then_with(|| a.key_hash.cmp(&b.key_hash))
        });
        let mut samples: Vec<pb::Sample> = Vec::with_capacity(candidates.len());
        let mut reported: HashSet<Vec<u8>> = HashSet::with_capacity(candidates.len());
        for sample in candidates {
            if samples.len() >= limits.max_samples {
                truncated = true;
                break;
            }
            // Defensive fixups: the eBPF side should already satisfy these, but a
            // bad value must not panic or poison the window (§4.3 #7).
            let five_tuple =
                truncate_five_tuple(&sample.five_tuple, &self.counters.truncated_five_tuples);
            let ts_offset_ns = clamp_offset(
                sample.ts_offset_ns,
                meta.window_ns,
                &self.counters.clamped_offsets,
            );
            let out = pb::Sample {
                // `ReportSample.key_hash` is `[u8; 32]`, so the 32-byte contract
                // is enforced by the type.
                key_hash: sample.key_hash.to_vec(),
                five_tuple,
                ts_offset_ns,
            };
            let size = out.encoded_len();
            if bytes + size > limits.max_window_bytes {
                truncated = true;
                break;
            }
            bytes += size;
            reported.insert(out.key_hash.clone());
            samples.push(out);
        }
        window.samples = samples;
        // 3. Flags (D2/D3).  `truncated` means the window is a *selection* of
        //    what the pipeline produced: an aggregate or a sample was omitted for
        //    a count/byte limit.  An orphan sample and `--report-samples=off` are
        //    not truncation.
        window.truncated = truncated;
        if self.expect_samples {
            // A key whose sample is missing for *any* reason is marked, so the
            // control plane can tell "not sampled" from "sampled but not
            // reported".  A sample cut by the limits above lands here too.
            for aggregate in &mut window.aggregates {
                if !reported.contains(aggregate.key_hash.as_slice()) {
                    aggregate.sample_dropped = true;
                }
            }
        }
        let final_size = window.encoded_len();
        if final_size > limits.max_window_bytes {
            // The incremental accounting is conservative; this is the hard
            // guarantee and the last line of defence (§6.4 #17).
            log::warn!(
                "window {}: {final_size} bytes exceeds the {}-byte window budget after selection; re-truncating",
                window.window_id,
                limits.max_window_bytes
            );
            fit_window(window, limits.max_window_bytes);
        }
    }
}

/// Direction byte value 2 of the ABI/key contract (`DIRECTION_EGRESS`).
///
/// `probe-common` only defines and emits `DIRECTION_INGRESS` (Train 0 observes
/// ingress only); the value is pinned here so an egress key produced by a
/// future data path still maps onto `DIRECTION_EGRESS` instead of degrading to
/// "unspecified".
const DIRECTION_EGRESS: u8 = 2;

/// Maps the data-path direction byte onto the v2 enum (§4.3).
///
/// Anything that is neither ingress nor egress cannot be mapped honestly, so it
/// is reported as `DIRECTION_UNSPECIFIED` (which the control plane rejects) and
/// logged, instead of silently becoming a plausible direction that would be
/// wrong in the other direction.
fn wire_direction(direction: u8) -> i32 {
    match direction {
        DIRECTION_INGRESS => pb::Direction::Ingress as i32,
        DIRECTION_EGRESS => pb::Direction::Egress as i32,
        other => {
            log::warn!(
                "aggregate key carries unknown direction {other}; reporting DIRECTION_UNSPECIFIED"
            );
            pb::Direction::Unspecified as i32
        }
    }
}

/// Maps the data-path family byte (the `AF_INET`/`AF_INET6` numbering used by
/// the ABI) onto the v2 enum (§4.3).  `FAMILY_ANY` is a real ABI value and stays
/// zero.
fn wire_family(family: u8) -> i32 {
    match family {
        FAMILY_IPV4 => pb::Family::Ipv4 as i32,
        FAMILY_IPV6 => pb::Family::Ipv6 as i32,
        other => {
            log::warn!(
                "aggregate key carries unknown address family {other}; reporting FAMILY_ANY"
            );
            pb::Family::Any as i32
        }
    }
}

/// Maps the data-path action byte onto the v2 enum (§4.3).  The ABI values are
/// already 0/1, so `ACTION_PASS` -> `ACTION_PASS` and `ACTION_BLOCK` ->
/// `ACTION_BLOCK`; an unknown byte is logged and reported as pass, the only
/// safe default for an observer.
fn wire_action(action: u8) -> i32 {
    match action {
        ACTION_BLOCK => pb::Action::Block as i32,
        ACTION_PASS => pb::Action::Pass as i32,
        other => {
            log::warn!("aggregate key carries unknown action {other}; reporting ACTION_PASS");
            pb::Action::Pass as i32
        }
    }
}

/// Clamps a sample offset into `[0, window_ns)`, counting the fixup.
fn clamp_offset(offset: u64, window_ns: u64, counter: &AtomicU64) -> u64 {
    if offset < window_ns {
        return offset;
    }
    counter.fetch_add(1, Ordering::Relaxed);
    let clamped = window_ns.saturating_sub(1);
    log::warn!("sample ts_offset_ns {offset} outside [0, {window_ns}); clamped to {clamped}");
    clamped
}

/// Caps `five_tuple` at [`MAX_FIVE_TUPLE_BYTES`], cutting on a char boundary so
/// the string stays valid UTF-8.
fn truncate_five_tuple(five_tuple: &str, counter: &AtomicU64) -> String {
    if five_tuple.len() <= MAX_FIVE_TUPLE_BYTES {
        return five_tuple.to_owned();
    }
    let mut end = MAX_FIVE_TUPLE_BYTES;
    while !five_tuple.is_char_boundary(end) {
        end -= 1;
    }
    counter.fetch_add(1, Ordering::Relaxed);
    log::warn!(
        "sample five_tuple of {} bytes truncated to {end} bytes",
        five_tuple.len()
    );
    five_tuple[..end].to_owned()
}

/// Short hex rendering of a key hash for log lines.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Enforces the per-window byte budget as a last resort: aggregates are kept
/// before samples and only tails are dropped.  [`ReportSink::assemble_window`]
/// calls it when the incremental accounting still exceeds the budget, so a
/// window can never reach the spool (or the wire) larger than its limit.
pub(crate) fn fit_window(window: &mut pb::WindowReport, limit: usize) {
    if window.encoded_len() <= limit {
        return;
    }
    window.truncated = true;
    let had_samples = !window.samples.is_empty();
    // Samples whose aggregate row is missing cannot be reported; remove them
    // before fitting so the two lists stay consistent.
    let kept_keys: HashSet<Vec<u8>> = window
        .aggregates
        .iter()
        .map(|aggregate| aggregate.key_hash.clone())
        .collect();
    let mut samples = std::mem::take(&mut window.samples);
    samples.retain(|sample| kept_keys.contains(&sample.key_hash));
    window.samples = samples;
    // Header = current size minus every row, then fit aggregates first.
    let aggregate_sizes: Vec<usize> = window
        .aggregates
        .iter()
        .map(|aggregate| aggregate.encoded_len())
        .collect();
    let sample_sizes: Vec<usize> = window
        .samples
        .iter()
        .map(|sample| sample.encoded_len())
        .collect();
    let mut bytes = window.encoded_len()
        - aggregate_sizes.iter().sum::<usize>()
        - sample_sizes.iter().sum::<usize>();
    let mut kept_aggregates = 0usize;
    for size in &aggregate_sizes {
        if bytes + size > limit {
            break;
        }
        bytes += size;
        kept_aggregates += 1;
    }
    window.aggregates.truncate(kept_aggregates);
    let kept_keys: HashSet<Vec<u8>> = window
        .aggregates
        .iter()
        .map(|aggregate| aggregate.key_hash.clone())
        .collect();
    window
        .samples
        .retain(|sample| kept_keys.contains(&sample.key_hash));
    let mut kept_samples = 0usize;
    for sample in &window.samples {
        let size = sample.encoded_len();
        if bytes + size > limit {
            break;
        }
        bytes += size;
        kept_samples += 1;
    }
    window.samples.truncate(kept_samples);
    if had_samples {
        let reported: HashSet<Vec<u8>> = window
            .samples
            .iter()
            .map(|sample| sample.key_hash.clone())
            .collect();
        for aggregate in &mut window.aggregates {
            if !reported.contains(&aggregate.key_hash) {
                aggregate.sample_dropped = true;
            }
        }
    }
    if window.encoded_len() > limit {
        // A header larger than the budget cannot be sent at all; lose the rows
        // (and keep the visible `truncated` tombstone) rather than looping.
        log::error!(
            "window {} cannot fit the {limit}-byte budget; dropping all rows",
            window.window_id
        );
        window.aggregates.clear();
        window.samples.clear();
    }
}

impl SampleSink for ReportSink {
    fn write_report_samples(&mut self, samples: &[ReportSample]) -> Result<()> {
        self.samples.insert(samples);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        // Same as the aggregate port: the spool fsyncs each commit.
        Ok(())
    }
}

/// Deadline for the final partial-window report of a graceful shutdown (§2.6:
/// the whole shutdown has a 5s budget, of which this report may take 2s).
pub const SHUTDOWN_REPORT_DEADLINE: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use probe_common::AggKey;

    use super::*;
    use crate::spool::MemorySpool;

    fn key(seed: u8) -> AggKey {
        let mut key = AggKey::default();
        key.dst_addr[0] = seed;
        key
    }

    /// A distinct key per `n` (the `u8` helper only covers 256 values).
    fn key_n(n: u16) -> AggKey {
        let mut key = AggKey::default();
        key.dst_addr[0] = n as u8;
        key.dst_addr[1] = (n >> 8) as u8;
        key
    }

    fn block_key(mut key: AggKey) -> AggKey {
        key.action = ACTION_BLOCK;
        key
    }

    fn row_of(window_id: u64, key: AggKey) -> AggRecord {
        AggRecord {
            window_id,
            key,
            count: 3,
            first_seen: window_id * 1_000_000_000 + 10,
            last_seen: window_id * 1_000_000_000 + 900,
            sample_dropped: false,
            degraded: false,
            window_complete: true,
        }
    }

    fn row(window_id: u64, seed: u8) -> AggRecord {
        row_of(window_id, key(seed))
    }

    fn block_row(window_id: u64, seed: u8) -> AggRecord {
        row_of(window_id, block_key(key(seed)))
    }

    fn sink_with(spool: Arc<MemorySpool>) -> ReportSink {
        // 1s windows; wall clock and monotonic sampled at the same instant.
        ReportSink::new(
            ClockOffset::new(1_700_000_000_000_000_000, 0),
            1_000_000_000,
            spool,
        )
    }

    fn sink() -> ReportSink {
        sink_with(Arc::new(MemorySpool::new()))
    }

    /// One batch as the reporter would take it, acked immediately (destructive,
    /// like a successful `ReportWindows`).
    fn take_batch(sink: &ReportSink) -> Option<pb::ReportWindowsRequest> {
        let spool = sink.spool();
        let windows = spool
            .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
            .expect("read spool");
        if windows.is_empty() {
            return None;
        }
        if let Some(last) = windows.last() {
            spool.drop_through(last.window_id).expect("ack batch");
        }
        Some(pb::ReportWindowsRequest { windows })
    }

    #[test]
    fn rows_become_one_window_with_offsets() {
        let mut sink = sink();
        AggSink::write_rows(&mut sink, &[row(7, 1), row(7, 2), row(8, 3)]).expect("write_rows");

        let spool = sink.spool();
        assert_eq!(spool.stats().windows, 2);
        let batch = take_batch(&sink).expect("one batch");
        assert_eq!(batch.windows.len(), 2);

        let first = &batch.windows[0];
        assert_eq!(first.window_id, epoch::wire_window_id(1, 7));
        assert_eq!(first.window_ms, 1_000);
        assert!(first.complete);
        assert_eq!(first.aggregates.len(), 2);
        assert_eq!(first.aggregates[0].packets, 3);
        assert_eq!(first.aggregates[0].first_seen_offset_ns, 10);
        assert_eq!(first.aggregates[0].last_seen_offset_ns, 900);
        // window 7 starts at 7s monotonic = 1_700_000_007s wall clock.
        let start = first.window_start.as_ref().expect("window_start");
        assert_eq!(start.seconds, 1_700_000_007);
        assert_eq!(start.nanos, 0);

        assert_eq!(batch.windows[1].window_id, epoch::wire_window_id(1, 8));
        assert_eq!(spool.stats().windows, 0, "an acked batch is deleted");
    }

    #[test]
    fn write_rows_stamps_the_configured_epoch_and_keeps_display_time_mono() {
        let mut sink = sink().with_epoch(3);
        AggSink::write_rows(&mut sink, &[row(7, 1)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert_eq!(window.window_id, epoch::wire_window_id(3, 7));
        assert_eq!(epoch::mono_window_of(window.window_id), 7);
        assert_eq!(window.aggregates[0].first_seen_offset_ns, 10);
        assert_eq!(window.aggregates[0].last_seen_offset_ns, 900);
        // The displayed start still comes from the monotonic window, not from
        // `wire_window_id(epoch, mono) * window_ns`.
        let start = window.window_start.as_ref().expect("window_start");
        assert_eq!(start.seconds, 1_700_000_007);
        assert_eq!(start.nanos, 0);
    }

    #[test]
    fn the_worst_case_wire_id_does_not_overflow_the_display_time() {
        let mut sink = sink().with_epoch(epoch::MAX_EPOCH);
        let mut record = row(7, 1);
        record.window_id = epoch::MONO_MASK;
        AggSink::write_rows(&mut sink, &[record]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert_eq!(
            window.window_id,
            epoch::wire_window_id(epoch::MAX_EPOCH, epoch::MONO_MASK)
        );
        assert_eq!(epoch::mono_window_of(window.window_id), epoch::MONO_MASK);
        assert!(
            window.window_start.is_some(),
            "display arithmetic must stay on the monotonic part and saturate"
        );
    }

    #[test]
    fn key_hash_is_the_thirty_two_byte_digest() {
        let mut sink = sink();
        AggSink::write_rows(&mut sink, &[row(1, 9)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let hash = &batch.windows[0].aggregates[0].key_hash;
        assert_eq!(hash.len(), 32);
        assert_eq!(hash, &keyhash::key_hash(&key(9)));
    }

    #[test]
    fn thousand_and_one_windows_are_two_batches() {
        let spool = Arc::new(MemorySpool::new());
        for window_id in 0..=1_000u64 {
            spool
                .commit(
                    &pb::WindowReport {
                        window_id,
                        window_ms: 1_000,
                        ..Default::default()
                    },
                    &[],
                    false,
                )
                .expect("commit");
        }
        let first = spool
            .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
            .expect("first batch");
        assert_eq!(first.len(), MAX_WINDOWS_PER_BATCH);
        assert_eq!(first[0].window_id, 0);
        assert_eq!(first[MAX_WINDOWS_PER_BATCH - 1].window_id, 999);
        spool.drop_through(999).expect("ack first batch");
        let second = spool
            .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
            .expect("second batch");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].window_id, 1_000);
        spool.drop_through(1_000).expect("ack second batch");
        assert_eq!(spool.stats().windows, 0);
    }

    #[test]
    fn an_oversized_window_is_truncated_not_dropped() {
        // A budget that only fits a few of window 2's rows: E8-2 keeps a
        // deterministic prefix, flags the window and still sends it.
        let mut sink = sink().with_limits(MAX_SAMPLES_PER_WINDOW, 400);
        AggSink::write_rows(&mut sink, &[row(1, 1)]).expect("write_rows");
        let rows: Vec<AggRecord> = (0..20).map(|n| row(2, n)).collect();
        AggSink::write_rows(&mut sink, &rows).expect("write_rows");
        AggSink::write_rows(&mut sink, &[row(3, 3)]).expect("write_rows");

        let batch = take_batch(&sink).expect("all three windows");
        let ids: Vec<u64> = batch
            .windows
            .iter()
            .map(|w| epoch::mono_window_of(w.window_id))
            .collect();
        assert_eq!(ids, vec![1, 2, 3], "window 2 is truncated, not dropped");
        let window = &batch.windows[1];
        assert!(window.truncated, "aggregates were omitted for the budget");
        assert!(!window.aggregates.is_empty(), "the aggregate always wins");
        assert!(window.encoded_len() <= 400);
    }

    #[test]
    fn byte_limit_splits_before_a_window_that_would_overflow() {
        let spool = Arc::new(MemorySpool::new());
        let filler = "y".repeat(MAX_BATCH_BYTES / 2 + 100);
        for window_id in 1..=2u64 {
            spool
                .commit(
                    &pb::WindowReport {
                        window_id,
                        samples: vec![pb::Sample {
                            five_tuple: filler.clone(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    &[],
                    false,
                )
                .expect("commit");
        }
        let first = spool
            .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
            .expect("first batch");
        assert_eq!(first.len(), 1, "two would exceed 4 MiB");
        assert_eq!(first[0].window_id, 1);
        spool.drop_through(1).expect("ack");
        let second = spool
            .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
            .expect("second batch");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].window_id, 2);
    }

    fn report_sample(window_id: u64, key_hash: [u8; 32], five_tuple: &str) -> ReportSample {
        ReportSample {
            window_id,
            key_hash,
            ts_offset_ns: 42,
            five_tuple: five_tuple.to_owned(),
            block: false,
        }
    }

    #[test]
    fn samples_are_joined_into_the_window_of_their_key_hash() {
        let mut sink = sink();
        let first = keyhash::key_hash(&key(1));
        let orphan = keyhash::key_hash(&key(9));
        SampleSink::write_report_samples(
            &mut sink,
            &[
                report_sample(7, first, "10.0.0.1:1 -> 10.0.0.2:2 tcp"),
                report_sample(7, orphan, "10.0.0.3:3 -> 10.0.0.4:4 udp"),
            ],
        )
        .expect("write_report_samples");

        AggSink::write_rows(&mut sink, &[row(7, 1)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert_eq!(window.aggregates.len(), 1);
        assert_eq!(
            window.samples.len(),
            1,
            "the sample without an aggregate row is dropped: {:?}",
            window.samples
        );
        assert_eq!(window.samples[0].key_hash, first.to_vec());
        assert_eq!(window.samples[0].ts_offset_ns, 42);
        assert_eq!(window.samples[0].five_tuple, "10.0.0.1:1 -> 10.0.0.2:2 tcp");
        assert!(!window.truncated, "an orphan sample is not truncation");
        assert!(
            !window.aggregates[0].sample_dropped,
            "the aggregate's sample was reported"
        );
        assert!(sink.samples().is_empty(), "nothing left stashed");
    }

    #[test]
    fn samples_arriving_after_their_rows_are_not_lost() {
        // The pipeline guarantees samples first; the stash must not depend on it
        // for windows that are still queued but whose samples were late.
        let stash = SampleStash::default();
        let digest = keyhash::key_hash(&key(1));
        stash.insert(&[report_sample(3, digest, "a -> b tcp")]);
        assert_eq!(stash.len(), 1);
        assert_eq!(stash.windows(), 1);
        assert_eq!(stash.take(3).len(), 1);
        assert_eq!(stash.take(3).len(), 0);
        assert!(stash.is_empty());
    }

    #[test]
    fn samples_of_windows_that_never_produced_rows_are_evicted() {
        let stash = SampleStash::default();
        let digest = keyhash::key_hash(&key(1));
        stash.insert(&[report_sample(1, digest, "old tcp")]);
        stash.insert(&[report_sample(4, digest, "new tcp")]);
        assert_eq!(stash.windows(), 1, "window 1 is gone");
        assert!(stash.take(1).is_empty());
        assert_eq!(stash.take(4).len(), 1);
    }

    #[test]
    fn rows_without_samples_mark_sample_dropped() {
        let mut sink = sink();
        AggSink::write_rows(&mut sink, &[row(2, 1)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        assert!(batch.windows[0].samples.is_empty());
        assert!(
            batch.windows[0].aggregates[0].sample_dropped,
            "D3: a missing sample is flagged whatever the reason"
        );
        assert!(
            !batch.windows[0].truncated,
            "missing samples are not truncation"
        );
    }

    #[test]
    fn samples_are_sorted_block_first_and_deduplicated() {
        let mut sink = sink();
        let pass = key(2);
        let block = block_key(key(1));
        let pass_hash = keyhash::key_hash(&pass);
        let block_hash = keyhash::key_hash(&block);
        // Written in an order that is neither block-first nor duplicate-free.
        SampleSink::write_report_samples(
            &mut sink,
            &[
                report_sample(5, pass_hash, "pass"),
                report_sample(5, block_hash, "block"),
                report_sample(5, pass_hash, "duplicate"),
            ],
        )
        .expect("write_report_samples");
        AggSink::write_rows(&mut sink, &[row_of(5, pass), row_of(5, block)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        let tuples: Vec<&str> = window
            .samples
            .iter()
            .map(|sample| sample.five_tuple.as_str())
            .collect();
        assert_eq!(tuples, vec!["block", "pass"], "block first, one per key");
        assert_eq!(sink.duplicate_samples(), 1);
        assert!(!window.truncated);
    }

    #[test]
    fn more_than_max_samples_are_truncated_deterministically() {
        let build = || {
            let mut sink = sink();
            let rows: Vec<AggRecord> = (0..=MAX_SAMPLES_PER_WINDOW as u16)
                .map(|n| row_of(11, key_n(n)))
                .collect();
            let samples: Vec<ReportSample> = rows
                .iter()
                .map(|row| report_sample(11, keyhash::key_hash(&row.key), "tcp"))
                .collect();
            SampleSink::write_report_samples(&mut sink, &samples).expect("write_report_samples");
            AggSink::write_rows(&mut sink, &rows).expect("write_rows");
            let batch = take_batch(&sink).expect("one batch");
            batch.windows[0].clone()
        };
        let window = build();
        assert_eq!(window.samples.len(), MAX_SAMPLES_PER_WINDOW);
        assert!(window.truncated, "a sample was omitted for the count limit");
        assert_eq!(window.aggregates.len(), MAX_SAMPLES_PER_WINDOW + 1);
        let reported: HashSet<Vec<u8>> = window
            .samples
            .iter()
            .map(|sample| sample.key_hash.clone())
            .collect();
        let without_sample: Vec<&pb::Aggregate> = window
            .aggregates
            .iter()
            .filter(|aggregate| !reported.contains(&aggregate.key_hash))
            .collect();
        assert_eq!(without_sample.len(), 1);
        assert!(without_sample[0].sample_dropped);
        assert!(window.encoded_len() <= MAX_WINDOW_WIRE_BYTES);
        // The same input produces the same selection: no map/insertion order.
        assert_eq!(window, build());
    }

    #[test]
    fn aggregate_byte_budget_keeps_block_rows_and_drops_the_tail() {
        // A budget that fits only a part of the block rows; the pass rows come
        // later in the deterministic order and must be the ones dropped.
        let mut sink = sink().with_limits(MAX_SAMPLES_PER_WINDOW, 400);
        let mut rows: Vec<AggRecord> = (0..10).map(|n| block_row(3, n)).collect();
        rows.extend((0..10).map(|n| row(3, n)));
        let samples: Vec<ReportSample> = rows
            .iter()
            .map(|row| report_sample(3, keyhash::key_hash(&row.key), "tcp"))
            .collect();
        SampleSink::write_report_samples(&mut sink, &samples).expect("write_report_samples");
        AggSink::write_rows(&mut sink, &rows).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert!(window.truncated, "aggregates were omitted for the budget");
        assert!(!window.aggregates.is_empty());
        assert!(window.encoded_len() <= 400);
        let block_hashes: HashSet<Vec<u8>> = (0..10)
            .map(|n| keyhash::key_hash(&block_key(key(n))).to_vec())
            .collect();
        assert!(
            window
                .aggregates
                .iter()
                .all(|aggregate| block_hashes.contains(&aggregate.key_hash)),
            "block rows win the budget"
        );
        let kept: HashSet<Vec<u8>> = window
            .aggregates
            .iter()
            .map(|aggregate| aggregate.key_hash.clone())
            .collect();
        assert!(
            window
                .samples
                .iter()
                .all(|sample| kept.contains(&sample.key_hash)),
            "a truncated aggregate must not leave its sample behind"
        );
        assert!(window.samples.len() < 20);
        assert!(window.aggregates.iter().all(|aggregate| {
            aggregate.sample_dropped
                || window
                    .samples
                    .iter()
                    .any(|sample| sample.key_hash == aggregate.key_hash)
        }));
    }

    #[test]
    fn sample_byte_budget_drops_samples_and_flags_the_aggregates() {
        // The v2 rows and header are ~315 bytes for 3 aggregates; 500 leaves
        // room for exactly one ~160-byte sample.
        let mut sink = sink().with_limits(MAX_SAMPLES_PER_WINDOW, 500);
        let rows: Vec<AggRecord> = (0..3).map(|n| row(9, n)).collect();
        let filler = "t".repeat(100);
        let samples: Vec<ReportSample> = rows
            .iter()
            .map(|row| report_sample(9, keyhash::key_hash(&row.key), &filler))
            .collect();
        SampleSink::write_report_samples(&mut sink, &samples).expect("write_report_samples");
        AggSink::write_rows(&mut sink, &rows).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert!(window.truncated, "samples were omitted for the budget");
        assert_eq!(window.samples.len(), 1);
        assert_eq!(window.aggregates.len(), 3);
        assert_eq!(
            window
                .aggregates
                .iter()
                .filter(|aggregate| aggregate.sample_dropped)
                .count(),
            2
        );
    }

    #[test]
    fn sample_reporting_off_never_marks_sample_dropped() {
        let mut sink = sink().expect_samples(false);
        AggSink::write_rows(&mut sink, &[row(2, 1), row(2, 2)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert!(window.samples.is_empty());
        assert!(!window.truncated, "--report-samples=off is not truncation");
        assert!(
            window
                .aggregates
                .iter()
                .all(|aggregate| !aggregate.sample_dropped),
            "samples are absent by design, not dropped"
        );
    }

    #[test]
    fn out_of_range_ts_offsets_are_clamped_not_panicking() {
        let mut sink = sink();
        let digest = keyhash::key_hash(&key(1));
        SampleSink::write_report_samples(
            &mut sink,
            &[ReportSample {
                window_id: 7,
                key_hash: digest,
                ts_offset_ns: u64::MAX,
                five_tuple: "a -> b tcp".to_owned(),
                block: false,
            }],
        )
        .expect("write_report_samples");
        AggSink::write_rows(&mut sink, &[row(7, 1)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        assert_eq!(batch.windows[0].samples[0].ts_offset_ns, 999_999_999);
        assert_eq!(sink.clamped_offsets(), 1);
    }

    #[test]
    fn oversized_five_tuples_are_truncated_to_128_bytes() {
        let mut sink = sink();
        let digest = keyhash::key_hash(&key(1));
        SampleSink::write_report_samples(&mut sink, &[report_sample(4, digest, &"f".repeat(200))])
            .expect("write_report_samples");
        AggSink::write_rows(&mut sink, &[row(4, 1)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        assert_eq!(batch.windows[0].samples[0].five_tuple.len(), 128);
        assert_eq!(sink.truncated_five_tuples(), 1);
    }

    #[test]
    fn aggregate_dimensions_come_from_the_aggregate_key() {
        // IPv4, ingress, a blocked rule hit: the readable dimensions must come
        // from the same `AggKey` that produced `key_hash` (§4.5).
        let mut ipv4 = AggKey {
            direction: DIRECTION_INGRESS,
            family: FAMILY_IPV4,
            action: ACTION_BLOCK,
            reason: 7,
            rule_id: 42,
            ..Default::default()
        };
        ipv4.src_prefix[..4].copy_from_slice(&[10, 1, 2, 0]);
        ipv4.dst_addr[..4].copy_from_slice(&[10, 9, 8, 7]);
        ipv4.dst_port = 8_080_u16.to_be();
        ipv4.protocol = 6;
        let ipv4_hash = keyhash::key_hash(&ipv4);

        // IPv6, egress, TCP: the full 16-byte addresses pass through unchanged.
        let ipv6 = AggKey {
            direction: DIRECTION_EGRESS,
            family: FAMILY_IPV6,
            action: ACTION_PASS,
            src_prefix: [
                0x20, 0x01, 0x0d, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
            ],
            dst_addr: [
                0x20, 0x01, 0x0d, 0xb8, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32,
            ],
            dst_port: 443_u16.to_be(),
            protocol: 17, // UDP
            ..Default::default()
        };

        // Unspecified direction/family/action must not become a garbage enum
        // value: each falls back to its explicitly documented zero value.
        let unknown = AggKey::default();

        let mut sink = sink();
        AggSink::write_rows(
            &mut sink,
            &[row_of(5, ipv4), row_of(6, ipv6), row_of(7, unknown)],
        )
        .expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        assert_eq!(batch.windows.len(), 3);

        let row = &batch.windows[0].aggregates[0];
        assert_eq!(
            row.key_hash,
            ipv4_hash.to_vec(),
            "the hash must stay the existing keyhash output"
        );
        assert_eq!(row.direction, pb::Direction::Ingress as i32);
        assert_eq!(row.family, pb::Family::Ipv4 as i32);
        assert_eq!(row.action, pb::Action::Block as i32);
        assert_eq!(row.reason, 7);
        assert_eq!(row.rule_index, 42);
        assert_eq!(row.src_prefix.len(), 16);
        assert_eq!(&row.src_prefix[..4], &[10, 1, 2, 0]);
        assert!(
            row.src_prefix[4..].iter().all(|byte| *byte == 0),
            "an IPv4 prefix must be expanded with a zero tail"
        );
        assert_eq!(row.dst_addr.len(), 16);
        assert_eq!(&row.dst_addr[..4], &[10, 9, 8, 7]);
        assert_eq!(row.dst_port, 8_080, "network order becomes the host number");
        assert_eq!(row.protocol, 6);

        let row = &batch.windows[1].aggregates[0];
        assert_eq!(row.direction, pb::Direction::Egress as i32);
        assert_eq!(row.family, pb::Family::Ipv6 as i32);
        assert_eq!(row.action, pb::Action::Pass as i32);
        assert_eq!(row.src_prefix, ipv6.src_prefix.to_vec());
        assert_eq!(row.dst_addr, ipv6.dst_addr.to_vec());
        assert_eq!(row.dst_port, 443);
        assert_eq!(row.protocol, 17);

        let row = &batch.windows[2].aggregates[0];
        assert_eq!(row.direction, pb::Direction::Unspecified as i32);
        assert_eq!(row.family, pb::Family::Any as i32);
        assert_eq!(row.action, pb::Action::Pass as i32);

        // IPv4 addresses never carry a stray tail even when the key is IPv6-sized.
        assert!(batch
            .windows
            .iter()
            .flat_map(|window| window.aggregates.iter())
            .all(|aggregate| aggregate.src_prefix.len() == 16 && aggregate.dst_addr.len() == 16));
    }

    #[test]
    fn window_metadata_tracks_the_applied_configuration() {
        let mut config = ProbeConfig {
            version: 4,
            window_ns: 1_000_000_000,
            ipv4_prefix_len: 24,
            ipv6_prefix_len: 56,
            ..ProbeConfig::default()
        };
        let meta = WindowMeta::new(4, &config);
        let mut sink = sink_with(Arc::new(MemorySpool::new())).with_window_meta(meta.clone());

        AggSink::write_rows(&mut sink, &[row(7, 1)]).expect("write_rows");
        let batch = take_batch(&sink).expect("one batch");
        let window = &batch.windows[0];
        assert_eq!(window.window_ms, 1_000);
        assert_eq!(window.config_version, 4);
        assert_eq!(window.src_prefix_v4_bits, 24);
        assert_eq!(window.src_prefix_v6_bits, 56);

        // A later apply publishes a new snapshot: the next window carries it, and
        // its `window_ms` follows the new configuration.
        config.version = 5;
        config.window_ns = 2_000_000_000;
        config.ipv4_prefix_len = 16;
        meta.update(5, &config);
        AggSink::write_rows(&mut sink, &[row(9, 2)]).expect("write_rows");
        let batch = take_batch(&sink).expect("second batch");
        let window = &batch.windows[0];
        assert_eq!(window.window_ms, 2_000);
        assert_eq!(window.config_version, 5);
        assert_eq!(window.src_prefix_v4_bits, 16);
        assert_eq!(window.src_prefix_v6_bits, 56);
    }
}
