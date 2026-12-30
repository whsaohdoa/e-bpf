//! The userspace pipeline: ring drain -> sample de-duplication -> window close
//! -> CSV rows.
//!
//! A [`Session`] owns every bit of state that survives one iteration of the main
//! loop (the merge table, the de-duplication store, the counters) and drives the
//! three ports in [`crate::ports`].  Keeping the state here, instead of in
//! `main()`, is what makes the whole A2/A3/A6/A7 assertion set runnable in two
//! seconds against a fake kernel: `tests/pipeline.rs` builds a `Session` with a
//! scripted ring buffer, a fake `AGG` map and in-memory sinks, then only calls
//! [`Session::drain_ring`], [`Session::report_closed`] and [`Session::shutdown`]
//! with explicit timestamps -- no sleeping, no privileges.

use anyhow::Result;
#[rustfmt::skip]
use log::{debug, info, warn};
use probe_common::{ACTION_BLOCK, AggKey, ProbeConfig, SampleEvent};

use crate::{
    aggregate::{
        AggRecord, AggTable, Clock, SampleDedup, SampleIngest, closed_window_watermark,
        window_start_ns,
    },
    keyhash,
    ports::{AggStore, Poll, SampleSource, TimeSource},
    sink::{AggSink, Event, ReportSample, SampleSink, Sink, decode_sample, format_five_tuple},
};

/// Upper bound per periodic drain; keeps the loop responsive when a large
/// backlog is waiting in the ring buffer.
pub const MAX_EVENTS_PER_TICK: usize = 8192;

/// Userspace counters reported in the one `stats:` line on exit.
///
/// `late_dropped` and `samples_deduped` live in [`crate::aggregate`] because the
/// watermark they depend on lives there; [`Summary`] joins both halves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Sample records successfully decoded from `SAMPLES` (before de-dup).
    pub events_received: u64,
    /// Sample CSV rows written (one per de-duplicated key).
    pub sample_rows: u64,
    /// Aggregate CSV rows written.
    pub agg_records: u64,
    /// Ring records with a wrong length or an unknown address family.
    pub malformed: u64,
    /// Ring reservations the data path could not complete, as observed by
    /// userspace while draining (a superset of what `STATS` reports is possible,
    /// the two are summed in [`Summary::stats_line`]).
    pub sample_failed: u64,
}

/// Kernel `STATS` counters, summed over all CPUs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KernelCounters {
    pub packets_total: u64,
    pub sample_failed: u64,
    pub agg_overflow: u64,
    pub config_missing: u64,
    pub fragment: FragmentCounters,
    pub flow: FlowCounters,
}

/// Fragment cache and policy outcomes, summed over all CPUs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FragmentCounters {
    pub first: u64,
    pub hit: u64,
    pub miss: u64,
    pub drop_unresolved: u64,
}

/// Outcomes of flow observation, summed over all CPUs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowCounters {
    pub first: u64,
    pub repeat: u64,
    pub expired: u64,
    pub unknown: u64,
    pub update_failed: u64,
    pub replaced: u64,
}

/// Everything the process reports when it exits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Userspace counters.
    pub stats: Stats,
    /// Kernel counters, read while the maps were still open.
    pub kernel: KernelCounters,
    /// Keys and samples dropped because their window had been reported already.
    pub late_dropped: u64,
    /// Duplicate samples absorbed into an already pending `(window, key)`.
    pub samples_deduped: u64,
}

impl Summary {
    /// The machine-readable contract: exactly one line, on stdout, with these
    /// tokens in this order.
    ///
    /// The verification scripts grep the tokens, so the spelling and the order
    /// are part of the ABI.  `rows_written` mirrors `sample_rows` (the sample file
    /// has exactly one row per written sample, header excluded) and
    /// `kernel_dropped` mirrors the kernel `STATS` sample-failure counter, both
    /// unchanged from before the pipeline was split out of `main()`.
    pub fn stats_line(&self) -> String {
        format!(
            "stats: packets_total={} sample_rows={} events_received={} rows_written={} agg_records={} kernel_dropped={} sample_failed={} agg_overflow={} malformed={} late_dropped={} samples_deduped={}",
            self.kernel.packets_total,
            self.stats.sample_rows,
            self.stats.events_received,
            self.stats.sample_rows,
            self.stats.agg_records,
            self.kernel.sample_failed,
            self.kernel.sample_failed + self.stats.sample_failed,
            self.kernel.agg_overflow,
            self.stats.malformed,
            self.late_dropped,
            self.samples_deduped,
        )
    }
}

/// One pipeline instance: the ports plus the state that spans the main loop.
///
/// The ports are owned (`Box<dyn ... + Send>`) instead of borrowed: a [`Session`]
/// outlives the function that built it (the agent hands it to the loop that owns
/// the attached probe), and the `Send` bound keeps the whole session movable
/// across the runtime's worker threads.  Callers construct the concrete ports
/// first and box them here.
pub struct Session {
    agg: Box<dyn AggStore + Send>,
    samples: Box<dyn SampleSource + Send>,
    sink: Box<dyn Sink + Send>,
    agg_sink: Box<dyn AggSink + Send>,
    /// Report port of the samples; the aggregate report rows piggyback on
    /// [`AggSink`], and the two are written in the same step (samples first).
    sample_sink: Box<dyn SampleSink + Send>,
    config: ProbeConfig,
    clock: Clock,
    table: AggTable,
    dedup: SampleDedup,
    stats: Stats,
}

impl Session {
    /// Wires the ports together.  `config` must be the value read back from
    /// `CONFIG`, and `clock` pairs the wall clock with the monotonic clock.
    pub fn new(
        agg: Box<dyn AggStore + Send>,
        samples: Box<dyn SampleSource + Send>,
        sink: Box<dyn Sink + Send>,
        agg_sink: Box<dyn AggSink + Send>,
        sample_sink: Box<dyn SampleSink + Send>,
        config: ProbeConfig,
        clock: Clock,
    ) -> Self {
        Self {
            agg,
            samples,
            sink,
            agg_sink,
            sample_sink,
            config,
            clock,
            table: AggTable::new(),
            dedup: SampleDedup::new(),
            stats: Stats::default(),
        }
    }

    /// The merge table, for assertions and for the metrics line.
    pub fn table(&self) -> &AggTable {
        &self.table
    }

    /// The de-duplication store.
    pub fn dedup(&self) -> &SampleDedup {
        &self.dedup
    }

    /// Userspace counters accumulated so far.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The effective configuration (read back from the kernel).
    pub fn config(&self) -> &ProbeConfig {
        &self.config
    }

    /// Number of keys currently in `AGG`; one syscall per key, so this is only
    /// used by the 5s metrics line.
    pub fn agg_len(&self) -> usize {
        self.agg.len()
    }

    /// Keys and samples dropped as late, across both stores.
    pub fn late_dropped(&self) -> u64 {
        self.table.late_dropped() + self.dedup.late_dropped()
    }

    /// Drains at most [`MAX_EVENTS_PER_TICK`] records into the de-duplication
    /// store and returns how many were handled.
    ///
    /// A record whose length is not exactly `size_of::<SampleEvent>()` (for
    /// example the 48-byte record of the previous ABI) or whose address family is
    /// neither IPv4 nor IPv6 is counted in `malformed` and never interpreted with
    /// the wrong layout.
    pub fn drain_ring(&mut self) -> usize {
        let mut handled = 0;
        while handled < MAX_EVENTS_PER_TICK {
            let polled = self.samples.next_record();
            match polled {
                Poll::Empty => break,
                Poll::ReservationFailed => {
                    handled += 1;
                    self.stats.sample_failed += 1;
                    debug!("sample ring reservation failed; sample dropped by the data path");
                }
                Poll::Record(record) => {
                    handled += 1;
                    ingest_record(
                        record,
                        &self.config,
                        self.clock,
                        &self.table,
                        &mut self.dedup,
                        &mut self.stats,
                    );
                }
            }
        }
        handled
    }

    /// Merges and removes every key of a window that is closed at `now_ns`, and
    /// writes both CSVs.
    ///
    /// Only keys of closed windows are merged and removed from `AGG`; keys of open
    /// windows stay in the map so the data path keeps its per-CPU `count` and
    /// `first_seen`/`last_seen` continuous for the whole window.  Removing them
    /// mid-window would restart the count from zero and make the data path report
    /// a second "first packet" sample for the same key.
    ///
    /// Samples of the closed windows are written together with the aggregate
    /// rows: once a window is closed the data path can no longer produce a sample
    /// for it, so the two outputs stay consistent.
    pub fn report_closed(&mut self, now_ns: u64) -> Result<()> {
        let Some(watermark) =
            closed_window_watermark(now_ns, self.config.window_ns, self.config.grace_ns)
        else {
            return Ok(());
        };
        self.scan_agg(Some(watermark));

        // Take the aggregate rows first: `take_closed` also advances the
        // "already reported" watermark, and the sample lookup below must use the
        // same watermark.  Both calls happen after the ring was drained, so no
        // sample of a newly closed window is mistaken for a late one.
        let rows = self.table.take_closed(watermark);
        let closed_samples = self.dedup.take_closed(watermark);
        if closed_samples.is_empty() && rows.is_empty() {
            return Ok(());
        }
        // Samples go out before the aggregate rows: the report side joins them
        // while it builds a window, and the CSV side must never see an aggregate
        // row whose samples are still queued.
        write_samples(
            self.sink.as_mut(),
            &closed_samples,
            self.clock,
            &mut self.stats,
        )?;
        write_report_samples(
            self.sample_sink.as_mut(),
            &closed_samples,
            &self.config,
            self.clock,
        )?;
        write_aggs(self.agg_sink.as_mut(), &rows, &mut self.stats)?;
        self.sink.flush()?;
        self.sample_sink.flush()?;
        self.agg_sink.flush()?;
        Ok(())
    }

    /// One periodic iteration: drain first, then report.
    ///
    /// Draining before scanning matters: a sample the kernel produced before a
    /// window closed must be de-duplicated before the window is reported,
    /// otherwise our own report order would make it late.
    pub fn tick(&mut self, time: &dyn TimeSource) -> Result<()> {
        self.drain_ring();
        self.report_closed(time.mono_ns()?)
    }

    /// Installs a new read-back configuration.
    ///
    /// The caller (the driver) has already written `CONFIG` and read it back, so
    /// this only updates the userspace view used for window arithmetic and for
    /// rebuilding aggregation keys.  Rows of the previous configuration must be
    /// flushed with [`Session::flush_pending`] *before* calling this, otherwise
    /// they would be rendered against the new window boundaries.
    pub fn set_config(&mut self, config: ProbeConfig) {
        self.config = config;
    }

    /// Writes every row that is still pending, all of them with
    /// `window_complete = false`.
    ///
    /// This is the "the process is still running, but these windows will never
    /// close" path: a configuration change settles the old windows at their old
    /// boundary, and the shutdown path reuses it.  It is idempotent -- once the
    /// table and the de-duplication store are empty, the next call writes
    /// nothing.
    pub fn flush_pending(&mut self) -> Result<()> {
        // All keys, because none of these windows has necessarily seen its close
        // scan (the periodic scan reports the complete ones).
        self.scan_agg(None);
        let open = self.table.take_pending();

        // Every pending sample (one row per key), including the samples of
        // windows that never closed.  They are written before the aggregate
        // rows for the same reason as in `report_closed`.
        let pending_samples = self.dedup.take_all();
        write_samples(
            self.sink.as_mut(),
            &pending_samples,
            self.clock,
            &mut self.stats,
        )?;
        write_report_samples(
            self.sample_sink.as_mut(),
            &pending_samples,
            &self.config,
            self.clock,
        )?;
        write_aggs(self.agg_sink.as_mut(), &open, &mut self.stats)?;

        // Flush both files before the caller moves on; nothing may be lost if
        // the probe is reconfigured or detached right after this.
        self.sink.flush()?;
        self.sample_sink.flush()?;
        self.agg_sink.flush()?;
        Ok(())
    }

    /// Final drain, report of everything still pending and the exit summary.
    ///
    /// `kernel_counters` is called after the last drain, while the `STATS` map is
    /// still open, so the counters include samples produced during this drain.
    /// Windows that never closed are flushed with `window_complete = 0` through
    /// [`Session::flush_pending`].
    pub fn shutdown(
        &mut self,
        kernel_counters: impl FnOnce() -> KernelCounters,
    ) -> Result<Summary> {
        // Whatever the kernel already queued must still reach disk.
        while self.drain_ring() != 0 {}

        self.flush_pending()?;

        Ok(Summary {
            stats: self.stats,
            kernel: kernel_counters(),
            late_dropped: self.late_dropped(),
            samples_deduped: self.dedup.deduped(),
        })
    }

    /// Enumerates every key of the per-CPU `AGG` store, merges its per-CPU slots
    /// and removes the key.
    ///
    /// `close_before` restricts the scan to closed windows: with
    /// `Some(watermark)` only keys with `window_id <= watermark` are read, merged
    /// and removed, while keys of still-open windows stay in the map so the data
    /// path keeps accumulating them.  `None` is the shutdown scan that drains
    /// every remaining key.  Keys of an already reported window are merged (so
    /// they are counted in `late_dropped`) and removed without being reported
    /// again.
    fn scan_agg(&mut self, close_before: Option<u64>) {
        let mut keys: Vec<AggKey> = Vec::new();
        {
            // Both borrows are of fields, so the closure never captures `self`.
            let table = &mut self.table;
            self.agg.for_each_slot(&mut |key, slot| {
                if !close_before.is_none_or(|watermark| key.window_id <= watermark) {
                    return;
                }
                table.ingest_slot(*key, slot);
                keys.push(*key);
            });
        }
        // One key has one slot per CPU, so it is pushed once per slot.
        keys.dedup();
        for key in &keys {
            self.agg.delete(key);
        }
    }

    /// Logs the running counters with `info!` every `METRICS_PERIOD`.
    ///
    /// `scan_ms` is the measured duration of the last periodic scan and
    /// `scan_interval_ms` the configured period.  This is the operational view;
    /// the machine-readable `stats:` line stays exit-only so scripts can rely on
    /// it appearing exactly once.
    pub fn log_metrics(&self, kernel: KernelCounters, scan_ms: u64, scan_interval_ms: u64) {
        info!(
            "metrics: packets_total={} agg_keys={} agg_overflow={} sample_failed={} late_dropped={} scan_ms={scan_ms} scan_interval_ms={scan_interval_ms} flow_first={} flow_repeat={} flow_expired={} flow_unknown={} flow_update_failed={} flow_replaced={} frag_first={} frag_hit={} frag_miss={} frag_drop_unresolved={}",
            kernel.packets_total,
            self.agg_len(),
            kernel.agg_overflow,
            kernel.sample_failed,
            self.late_dropped(),
            kernel.flow.first,
            kernel.flow.repeat,
            kernel.flow.expired,
            kernel.flow.unknown,
            kernel.flow.update_failed,
            kernel.flow.replaced,
            kernel.fragment.first,
            kernel.fragment.hit,
            kernel.fragment.miss,
            kernel.fragment.drop_unresolved,
        );
    }
}

/// Decodes one ring record and offers it to the de-duplication store.
///
/// The aggregation key is rebuilt exactly like the data path did: the source
/// address is masked with the prefix length from the read-back `CONFIG`, so two
/// sources in one /24 share one sample row.
fn ingest_record(
    record: &[u8],
    config: &ProbeConfig,
    clock: Clock,
    table: &AggTable,
    dedup: &mut SampleDedup,
    stats: &mut Stats,
) {
    let Some(raw) = decode_sample(record) else {
        warn!(
            "ignoring malformed sample record ({} bytes, expected {})",
            record.len(),
            std::mem::size_of::<SampleEvent>()
        );
        stats.malformed += 1;
        return;
    };
    let Some(event) = Event::from_abi(&raw, clock.unix_ms(raw.ts_ns)) else {
        // Unknown family: the record cannot be rendered without guessing which
        // address layout it uses.
        warn!(
            "ignoring sample with unsupported address family {}",
            raw.family
        );
        stats.malformed += 1;
        return;
    };
    stats.events_received += 1;

    let key = AggKey::from_sample(&raw, config);
    let late = table.is_late(raw.window_id);
    if let SampleIngest::Duplicate = dedup.ingest(raw, key, late) {
        debug!(
            "de-duplicated sample for window {} ({} -> {}), keeping the earliest ts_ns",
            raw.window_id, event.src_ip, event.dst_ip
        );
    }
}

/// Writes deduplicated samples as CSV rows and accounts for them.
fn write_samples(
    sink: &mut dyn Sink,
    records: &[SampleEvent],
    clock: Clock,
    stats: &mut Stats,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut batch: Vec<Event> = Vec::with_capacity(records.len());
    for raw in records {
        // The address family was validated when the record entered the
        // de-duplication store, so this cannot fail here.
        if let Some(event) = Event::from_abi(raw, clock.unix_ms(raw.ts_ns)) {
            batch.push(event);
        }
    }
    let written = batch.len() as u64;
    if written == 0 {
        return Ok(());
    }
    sink.write_batch(&batch)?;
    stats.sample_rows += written;
    Ok(())
}

/// Writes the report samples of the window(s) being reported.
///
/// One [`ReportSample`] per de-duplicated sample.  The aggregation key is
/// rebuilt with [`AggKey::from_sample`], exactly as when the sample was ingested
/// ([`Session::ingest_record`]), so `key_hash` is the same digest as the
/// aggregate row of that key -- that shared digest is how the control plane
/// links a sample to its aggregate (§5.5).
///
/// The port is asked whether it wants samples at all: the standalone `probe`
/// reports nothing, and skipping here keeps the digest and the five-tuple
/// formatting off its hot path.
fn write_report_samples(
    sink: &mut dyn SampleSink,
    records: &[SampleEvent],
    config: &ProbeConfig,
    clock: Clock,
) -> Result<()> {
    if records.is_empty() || !sink.wants_samples() {
        return Ok(());
    }
    let mut batch: Vec<ReportSample> = Vec::with_capacity(records.len());
    for raw in records {
        // The address family was validated on ingest, so this cannot fail here;
        // a record that still cannot be rendered is skipped, never guessed.
        let Some(event) = Event::from_abi(raw, clock.unix_ms(raw.ts_ns)) else {
            continue;
        };
        let key = AggKey::from_sample(raw, config);
        let window_start = window_start_ns(raw.window_id, config.window_ns);
        batch.push(ReportSample {
            window_id: raw.window_id,
            key_hash: keyhash::key_hash(&key),
            ts_offset_ns: raw.ts_ns.saturating_sub(window_start),
            five_tuple: format_five_tuple(&event),
            block: key.action == ACTION_BLOCK,
        });
    }
    if batch.is_empty() {
        return Ok(());
    }
    sink.write_report_samples(&batch)
}

/// Writes aggregate rows and accounts for them.
fn write_aggs(sink: &mut dyn AggSink, rows: &[AggRecord], stats: &mut Stats) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    sink.write_rows(rows)?;
    stats.agg_records += rows.len() as u64;
    Ok(())
}
