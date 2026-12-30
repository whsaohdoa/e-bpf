//! The attached probe: eBPF object, XDP link, kernel maps and the userspace
//! [`Session`] behind one owned handle.
//!
//! [`crate::app`] and `probe-agent` drive the same object through this module, so
//! neither of them has to know how the object is loaded, how `CONFIG` is written
//! and read back, or which maps the pipeline owns.  [`Probe::attach`] keeps the
//! documented startup order ([`crate::app`] module docs): load the embedded
//! object, write `CONFIG`, read it back, attach, then take the maps.
//!
//! The configuration can change while the probe runs: [`Probe::apply_config`]
//! writes `CONFIG`, reads it back, flushes the rows of the old configuration and
//! only then swaps the userspace view.  That ordering is what makes an old window
//! settle at its own boundary instead of being rendered with the new width.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, ensure};
use aya::{
    Ebpf, EbpfLoader,
    maps::{Array, MapData, PerCpuArray, PerCpuHashMap, RingBuf},
    programs::{Xdp, XdpMode, xdp::XdpLinkId},
};
#[rustfmt::skip]
use log::{debug, info, warn};
use probe_common::{
    AggKey, AggValue, CONFIG_VERSION, ProbeConfig, RULE_CAP, RuleEntry, RuleTable,
    STATS_AGG_OVERFLOW, STATS_CONFIG_MISSING, STATS_FLOW_EXPIRED, STATS_FLOW_FIRST,
    STATS_FLOW_REPEAT, STATS_FLOW_REPLACED, STATS_FLOW_UNKNOWN, STATS_FLOW_UPDATE_FAILED,
    STATS_FRAG_DROP_UNRESOLVED, STATS_FRAG_FIRST, STATS_FRAG_HIT, STATS_FRAG_MISS,
    STATS_PACKETS_TOTAL, STATS_SAMPLE_FAILED, fragment::FRAG_POLICY_PASS,
};

/// Maximum number of rules one [`Probe::apply_config`] call accepts.
///
/// This mirrors the agent's document limit (`agent/src/config.rs`).  It is
/// deliberately below the ABI's [`RULE_CAP`] of 32 so the unused tail of
/// `RuleTable::rules` stays default-initialised and userspace validation is
/// tighter than the data path's.
pub const MAX_RULES: usize = 20;

use crate::{
    aggregate::Clock,
    pipeline::{FlowCounters, FragmentCounters, KernelCounters, Session, Summary},
    ports::{RingSampleSource, TimeSource, mono_now_ns},
    sink::{AggSink, SampleSink, Sink, SinkKind, create_agg_sink, create_sink},
};

/// Per-CPU aggregation map (`AGG`): one `(window_id, key)` slot per CPU.
type AggMap = PerCpuHashMap<MapData, AggKey, AggValue>;
/// Sample ring buffer (`SAMPLES`).
type SampleRing = RingBuf<MapData>;
/// Per-CPU counters (`STATS`).
type StatsMap = PerCpuArray<MapData, u64>;

/// Everything [`Probe::attach`] needs besides the requested configuration and
/// the two sinks.
///
/// The options mirror the `probe` CLI flags, so a caller that already has them
/// (the `probe` binary, `probe-agent`) can describe both CSV files with one
/// structure and let [`ProbeOptions::create_sink`] /
/// [`ProbeOptions::create_agg_sink`] build them.
#[derive(Clone, Debug)]
pub struct ProbeOptions {
    /// Interface the XDP program is attached to.
    pub iface: String,
    /// Observe passed TCP/UDP flows for the lifetime of this attachment.
    pub flow_tracking: bool,
    /// Sample sink backend.
    pub sink: SinkKind,
    /// Sample CSV path.
    pub out: PathBuf,
    /// Aggregate CSV path.
    pub agg_out: PathBuf,
    /// Append to the CSV files instead of truncating them on startup.
    pub append: bool,
    /// Ring drain period in milliseconds.
    pub flush_ms: u64,
    /// `AGG` scan period in milliseconds.
    pub scan_ms: u64,
    /// Wall/monotonic clock pair shared by both CSV sinks and the session.
    ///
    /// The CSV writers render `ts_unix_ms`, `first_seen` and the window bounds
    /// with this clock, so it has to be the same object the session converts
    /// kernel timestamps with; otherwise the two files could disagree by the
    /// difference between two clock samples.  `None` lets [`Probe::attach`]
    /// sample it itself, which is only useful for a caller that writes no CSV.
    pub clock: Option<Clock>,
}

impl ProbeOptions {
    /// Builds the sample sink described by these options.
    pub fn create_sink(&self) -> Result<Box<dyn Sink + Send>> {
        create_sink(self.sink, &self.out, &self.iface, self.append)
            .with_context(|| format!("open sample sink {}", self.out.display()))
    }

    /// Builds the aggregate CSV sink described by these options.
    ///
    /// `config` must be the configuration the kernel will run with; the `probe`
    /// binary passes the requested value, which [`Probe::attach`] verifies
    /// against the read-back value before anything is written.
    pub fn create_agg_sink(
        &self,
        config: ProbeConfig,
        clock: Clock,
    ) -> Result<Box<dyn AggSink + Send>> {
        create_agg_sink(&self.agg_out, &self.iface, self.append, config, clock)
            .with_context(|| format!("open aggregate sink {}", self.agg_out.display()))
    }

    /// Ring drain period.
    pub fn flush_interval(&self) -> Duration {
        Duration::from_millis(self.flush_ms)
    }

    /// `AGG` scan period.
    pub fn scan_interval(&self) -> Duration {
        Duration::from_millis(self.scan_ms)
    }
}

/// An attached XDP probe: the object, the link, the kernel counters and the
/// userspace pipeline that owns `AGG` and `SAMPLES`.
pub struct Probe {
    ebpf: Ebpf,
    link_id: XdpLinkId,
    stats_map: StatsMap,
    session: Session,
    flush_ms: u64,
    scan_ms: u64,
}

impl Probe {
    /// Loads the embedded object, applies `requested`, attaches and wires the
    /// pipeline.
    ///
    /// Must be called from a tokio runtime: the optional aya-log pipeline is
    /// pumped by a spawned task.
    pub fn attach(
        opt: &ProbeOptions,
        requested: ProbeConfig,
        sink: Box<dyn Sink + Send>,
        agg_sink: Box<dyn AggSink + Send>,
        sample_sink: Box<dyn SampleSink + Send>,
    ) -> Result<Self> {
        // Older kernels need the memlock bump before the maps are created; newer
        // ones ignore it, so a failure is only a debug event.
        raise_memlock();

        // The object is embedded at build time and always comes from the same
        // build as the binary, so no ABI version handshake is needed.
        let enabled = u8::from(opt.flow_tracking);
        let mut loader = EbpfLoader::new();
        loader.override_global("FLOW_ENABLED", &enabled, true);
        if !opt.flow_tracking {
            loader.map_max_entries("FLOWS", 1);
        }
        let mut ebpf = loader.load(aya::include_bytes_aligned!(concat!(
            env!("OUT_DIR"),
            "/probe"
        )))?;

        init_ebpf_logger(&mut ebpf)?;

        // CONFIG is written before the program is attached and then read back.
        // The read-back value is the only source userspace uses below, so the
        // kernel and userspace can never disagree about window boundaries.
        let config = configure(&mut ebpf, &requested)?;

        let link_id = attach_xdp(&mut ebpf, &opt.iface)?;
        // The `AGG`/`STATS`/`SAMPLES` maps are consumed by the pipeline, which is
        // why they are taken out of the `Ebpf` object after attaching.
        let (agg, samples, stats_map) = take_maps(&mut ebpf)?;

        let clock = match opt.clock {
            Some(clock) => clock,
            None => wall_clock()?,
        };
        let session = Session::new(
            Box::new(agg),
            Box::new(RingSampleSource::new(samples)),
            sink,
            agg_sink,
            sample_sink,
            config,
            clock,
        );

        Ok(Self {
            ebpf,
            link_id,
            stats_map,
            session,
            flush_ms: opt.flush_ms,
            scan_ms: opt.scan_ms,
        })
    }

    /// The effective configuration (read back from the kernel).
    pub fn config(&self) -> &ProbeConfig {
        self.session.config()
    }

    /// Publishes one rule set and the matching configuration generation.
    ///
    /// Order matters (design §5.2): the table is written to the *inactive*
    /// double-buffer slot and verified first, then the rows already merged into
    /// the aggregation table are flushed, and only then does `CONFIG` publish
    /// the new `config_generation`.  Any failure before the `CONFIG` write
    /// leaves the old generation — and therefore the old rules — in force.
    ///
    /// `requested.config_generation` must be non-zero and greater than the
    /// generation currently installed: `0` is reserved for the bootstrap
    /// configuration written by [`Probe::attach`], which never installs rules.
    ///
    /// Returns the read-back configuration: it, not `requested`, is the
    /// configuration the data path actually uses.
    pub fn apply_config(
        &mut self,
        requested: ProbeConfig,
        rules: &[RuleEntry],
    ) -> Result<ProbeConfig> {
        ensure!(
            requested.config_generation != 0,
            "apply_config needs a non-zero config_generation; 0 is the bootstrap attach path"
        );
        ensure!(
            rules.len() <= MAX_RULES,
            "{} rules exceed the limit of {MAX_RULES}",
            rules.len()
        );
        ensure!(
            requested.version == CONFIG_VERSION,
            "apply_config needs CONFIG version {CONFIG_VERSION}, got {}",
            requested.version
        );
        ensure!(
            requested.window_ns > 0,
            "apply_config needs a non-zero window_ns"
        );
        check_fragment_config(&requested)?;

        // Read the single publication point before touching RULES.  This makes
        // the slot check race-free with respect to this handle and lets a retry
        // distinguish a failure before CONFIG from a CONFIG write whose
        // read-back failed.
        let active = read_config(&mut self.ebpf)?;

        let mut table = RuleTable {
            generation: requested.config_generation,
            count: rules.len() as u32,
            rules: [RuleEntry::default(); RULE_CAP],
        };
        table.rules[..rules.len()].copy_from_slice(rules);

        if active.config_generation == requested.config_generation {
            let published = read_rules(&mut self.ebpf, requested.config_generation & 1)?;
            ensure!(
                same_config(&active, &requested),
                "CONFIG already publishes generation {} with different fields",
                requested.config_generation
            );
            ensure!(
                same_table(&published, &table),
                "CONFIG already publishes generation {} but RULES differs",
                requested.config_generation
            );
            // A previous call may have written CONFIG and failed while reading
            // it back.  Adopt the observed configuration before flushing any
            // packets that arrived after that publication.
            self.session.set_config(active);
            self.session.flush_pending()?;
            return Ok(active);
        }

        ensure!(
            is_new_generation(active.config_generation, requested.config_generation),
            "requested generation {} is older than active {}",
            requested.config_generation,
            active.config_generation
        );
        ensure!(
            active.config_generation == 0
                || (active.config_generation & 1) != (requested.config_generation & 1),
            "RULES slot {} is still active for generation {}",
            requested.config_generation & 1,
            active.config_generation
        );

        configure_rules(&mut self.ebpf, &table)?;
        self.session.flush_pending()?;
        let readback = configure(&mut self.ebpf, &requested)?;
        self.session.set_config(readback);
        Ok(readback)
    }

    /// Drains at most [`crate::pipeline::MAX_EVENTS_PER_TICK`] ring records.
    pub fn drain(&mut self) {
        self.session.drain_ring();
    }

    /// One pipeline iteration at `now_ns` (monotonic): drain, then report every
    /// window that closed at that instant.
    pub fn tick(&mut self, now_ns: u64) -> Result<()> {
        self.session.tick(&FrozenNow(now_ns))
    }

    /// Writes every pending row with `window_complete = false`.
    pub fn flush_pending(&mut self) -> Result<()> {
        self.session.flush_pending()
    }

    /// Reads the kernel `STATS` counters.
    pub fn kernel_counters(&self) -> KernelCounters {
        read_kernel_stats(&self.stats_map)
    }

    /// Logs the periodic metrics line, including the measured scan duration.
    pub fn log_metrics(&self, scan_ms: u64) {
        self.session
            .log_metrics(self.kernel_counters(), scan_ms, self.scan_ms);
    }

    /// Ring drain period from the options.
    pub fn flush_interval(&self) -> Duration {
        Duration::from_millis(self.flush_ms)
    }

    /// `AGG` scan period from the options.
    pub fn scan_interval(&self) -> Duration {
        Duration::from_millis(self.scan_ms)
    }

    /// Final drain, flush of every pending row and the exit summary.
    ///
    /// The kernel counters are read while the maps are still open, after the last
    /// drain; the caller detaches afterwards with [`Probe::detach`].
    pub fn shutdown(&mut self) -> Result<Summary> {
        self.session.shutdown(|| read_kernel_stats(&self.stats_map))
    }

    /// Detaches the XDP program.  Failures are only warnings: everything has been
    /// written and flushed already and the process is about to exit.
    pub fn detach(mut self) {
        detach_xdp(&mut self.ebpf, self.link_id);
    }
}

/// A [`TimeSource`] that always reports the timestamp the caller measured.
///
/// [`Probe::tick`] receives `now_ns` from its caller (the event loop), so the
/// pipeline must not sample the clock a second time: the report boundary has to
/// be the one the loop used.
struct FrozenNow(u64);

impl TimeSource for FrozenNow {
    fn mono_ns(&self) -> Result<u64> {
        Ok(self.0)
    }
}

/// Writes `CONFIG` and reads it back.
///
/// The write is fatal when it fails: without a config the data path falls back
/// to `DEFAULT_WINDOW_NS`, and userspace would then disagree with the kernel
/// about every `window_id`.  The read-back values are returned and used
/// everywhere afterwards, so userspace never keeps a second copy of `window_ns`.
fn configure(ebpf: &mut Ebpf, requested: &ProbeConfig) -> Result<ProbeConfig> {
    check_fragment_config(requested)?;
    // Borrow the map instead of taking it: the program is loaded after this
    // point and needs every map to still be owned by `ebpf`.
    {
        let map = ebpf.map_mut("CONFIG").context("map 'CONFIG' not found")?;
        let mut config: Array<&mut MapData, ProbeConfig> =
            Array::try_from(map).context("open array CONFIG")?;
        config.set(0, requested, 0).context("write CONFIG map")?;
    }
    let readback = read_config(ebpf)?;

    ensure!(
        same_config(&readback, requested),
        "CONFIG read-back ({readback:?}) differs from the requested config ({requested:?})"
    );

    info!(
        "CONFIG applied: generation={} window_ns={} grace_ns={} ipv4_prefix_len={} ipv6_prefix_len={} default_action={} frag_policy={} frag_ttl_ms={}",
        readback.config_generation,
        readback.window_ns,
        readback.grace_ns,
        readback.ipv4_prefix_len,
        readback.ipv6_prefix_len,
        readback.default_action,
        readback.frag_policy,
        readback.frag_ttl_ms,
    );
    Ok(readback)
}

/// Reads the publication point and rejects values that would make userspace
/// disagree with the data path's fallback semantics.
fn read_config(ebpf: &mut Ebpf) -> Result<ProbeConfig> {
    let map = ebpf.map_mut("CONFIG").context("map 'CONFIG' not found")?;
    let config: Array<&mut MapData, ProbeConfig> =
        Array::try_from(map).context("open array CONFIG")?;
    let readback = config.get(&0, 0).context("read CONFIG map")?;
    ensure!(
        readback.version == CONFIG_VERSION,
        "CONFIG read-back has version={} but the data path requires {CONFIG_VERSION}",
        readback.version
    );
    ensure!(
        readback.window_ns > 0,
        "CONFIG read-back has window_ns=0: the data path would fall back to the kernel default"
    );
    check_fragment_config(&readback)?;
    Ok(readback)
}

fn check_fragment_config(config: &ProbeConfig) -> Result<()> {
    ensure!(
        config.frag_policy <= FRAG_POLICY_PASS,
        "frag_policy must be 0 or 1"
    );
    ensure!(config.frag_ttl_ms > 0, "frag_ttl_ms must be positive");
    Ok(())
}

fn same_config(left: &ProbeConfig, right: &ProbeConfig) -> bool {
    left.version == right.version
        && left.config_generation == right.config_generation
        && left.window_ns == right.window_ns
        && left.grace_ns == right.grace_ns
        && left.ipv4_prefix_len == right.ipv4_prefix_len
        && left.ipv6_prefix_len == right.ipv6_prefix_len
        && left.default_action == right.default_action
        && left.frag_policy == right.frag_policy
        && left.frag_ttl_ms == right.frag_ttl_ms
}

fn is_new_generation(active: u32, requested: u32) -> bool {
    if active == 0 || active == u32::MAX {
        requested == 1
    } else {
        requested > active
    }
}

fn same_table(left: &RuleTable, right: &RuleTable) -> bool {
    left.generation == right.generation && left.count == right.count && left.rules == right.rules
}

fn read_rules(ebpf: &mut Ebpf, slot: u32) -> Result<RuleTable> {
    let map = ebpf.map_mut("RULES").context("map 'RULES' not found")?;
    let rules: Array<&mut MapData, RuleTable> = Array::try_from(map).context("open array RULES")?;
    rules.get(&slot, 0).context("read RULES map")
}

/// Writes one double-buffered rule table and reads it back field by field.
///
/// The slot is `generation & 1`, so a new table is written to the slot the
/// currently published generation is *not* using.  The whole table is compared
/// after the write: a half-visible table must never be published, because the
/// data path would then silently fall back to `default_action` (that fallback
/// exists for on-target failures, not for userspace bugs).
fn configure_rules(ebpf: &mut Ebpf, table: &RuleTable) -> Result<()> {
    let map = ebpf.map_mut("RULES").context("map 'RULES' not found")?;
    let mut rules: Array<&mut MapData, RuleTable> =
        Array::try_from(map).context("open array RULES")?;
    let slot = table.generation & 1;
    rules.set(slot, table, 0).context("write RULES map")?;
    let readback = rules.get(&slot, 0).context("read back RULES map")?;

    ensure!(
        readback.generation == table.generation
            && readback.count == table.count
            && readback.rules == table.rules,
        "RULES read-back (generation={}, count={}) differs from the written table (generation={}, count={})",
        readback.generation,
        readback.count,
        table.generation,
        table.count
    );

    info!(
        "RULES applied: generation={} slot={slot} count={}",
        readback.generation, readback.count
    );
    Ok(())
}

/// Bump the memlock rlimit. This is needed for older kernels that don't use the
/// new memcg based accounting, see https://lwn.net/Articles/837122/
///
/// Failure is not fatal: newer kernels work without the bump, so it only goes
/// to the debug log instead of aborting startup.
fn raise_memlock() {
    let rlim = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: `setrlimit` only reads the `rlimit` struct passed by pointer; the
    // pointer is valid for the duration of the call.
    let ret = unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };
    if ret != 0 {
        debug!("remove limit on locked memory failed, ret is: {ret}");
    }
}

/// Sets up the optional aya-log pipeline and pumps it from the tokio runtime.
///
/// The data path uses the `SAMPLES` ring buffer, not aya-log.  Keep the logger
/// optional so kernel-side debug output still reaches userspace if some is ever
/// added; a kernel/program without aya-log support is only a debug event.
fn init_ebpf_logger(ebpf: &mut Ebpf) -> Result<()> {
    match aya_log::EbpfLogger::init(ebpf) {
        Err(e) => debug!("eBPF logger not initialised: {e}"),
        Ok(logger) => {
            // SAFETY: The logger owns its file descriptor, which stays open and unchanged
            // while the AsyncFd owns it. We only flush the logger, never replace it.
            let mut logger = unsafe {
                tokio::io::unix::AsyncFd::register_with_interest(
                    logger,
                    tokio::io::Interest::READABLE,
                )
            }?;
            tokio::task::spawn(async move {
                loop {
                    let mut guard = logger.readable_mut().await.unwrap();
                    guard.get_inner_mut().flush();
                    guard.clear_ready();
                }
            });
        }
    }
    Ok(())
}

/// Loads and attaches the XDP program, returning the link id used on detach.
fn attach_xdp(ebpf: &mut Ebpf, iface: &str) -> Result<XdpLinkId> {
    let program: &mut Xdp = ebpf
        .program_mut("probe")
        .context("eBPF program 'probe' not found")?
        .try_into()?;
    program.load().context("load XDP program")?;
    let link_id = program
        .attach(iface, XdpMode::default())
        .with_context(|| format!("failed to attach XDP program to '{iface}'"))?;
    info!("attached XDP program to '{iface}' (link id {link_id:?})");
    Ok(link_id)
}

/// Takes the three maps the userspace side owns after attaching.
fn take_maps(ebpf: &mut Ebpf) -> Result<(AggMap, SampleRing, StatsMap)> {
    let agg = AggMap::try_from(ebpf.take_map("AGG").context("map 'AGG' not found")?)
        .context("open per-CPU hash AGG")?;
    let samples = SampleRing::try_from(
        ebpf.take_map("SAMPLES")
            .context("map 'SAMPLES' not found")?,
    )
    .context("open ring buffer SAMPLES")?;
    let stats = StatsMap::try_from(ebpf.take_map("STATS").context("map 'STATS' not found")?)
        .context("open per-CPU array STATS")?;
    Ok((agg, samples, stats))
}

/// Reads the kernel `STATS` counters (one slot per index, one value per CPU).
fn read_kernel_stats(stats_map: &StatsMap) -> KernelCounters {
    KernelCounters {
        packets_total: read_counter(stats_map, STATS_PACKETS_TOTAL),
        sample_failed: read_counter(stats_map, STATS_SAMPLE_FAILED),
        agg_overflow: read_counter(stats_map, STATS_AGG_OVERFLOW),
        config_missing: read_counter(stats_map, STATS_CONFIG_MISSING),
        fragment: FragmentCounters {
            first: read_counter(stats_map, STATS_FRAG_FIRST),
            hit: read_counter(stats_map, STATS_FRAG_HIT),
            miss: read_counter(stats_map, STATS_FRAG_MISS),
            drop_unresolved: read_counter(stats_map, STATS_FRAG_DROP_UNRESOLVED),
        },
        flow: FlowCounters {
            first: read_counter(stats_map, STATS_FLOW_FIRST),
            repeat: read_counter(stats_map, STATS_FLOW_REPEAT),
            expired: read_counter(stats_map, STATS_FLOW_EXPIRED),
            unknown: read_counter(stats_map, STATS_FLOW_UNKNOWN),
            update_failed: read_counter(stats_map, STATS_FLOW_UPDATE_FAILED),
            replaced: read_counter(stats_map, STATS_FLOW_REPLACED),
        },
    }
}

/// Reads one `STATS` index and sums it over all CPUs.
fn read_counter(stats_map: &StatsMap, index: u32) -> u64 {
    match stats_map.get(&index, 0) {
        Ok(values) => values.iter().copied().sum(),
        Err(e) => {
            warn!("failed to read STATS[{index}]: {e}");
            0
        }
    }
}

/// Pairs the wall clock with the monotonic clock so the kernel's
/// `bpf_ktime_get_ns()` timestamps can be reported as Unix milliseconds.
///
/// Callers that write CSV files sample this once and pass it through
/// [`ProbeOptions::clock`], so the sample file, the aggregate file and the
/// pipeline all convert timestamps with the same offset.
pub fn wall_clock() -> Result<Clock> {
    let unix_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_nanos();
    Ok(Clock::new(unix_ns, mono_now_ns()?))
}

/// Detaches the XDP program.  Failures are only warnings: everything has been
/// written and flushed already, and the process is about to exit.
fn detach_xdp(ebpf: &mut Ebpf, link_id: XdpLinkId) {
    let Some(program) = ebpf.program_mut("probe") else {
        warn!("eBPF program 'probe' not found before detach");
        return;
    };
    let program: &mut Xdp = match program.try_into() {
        Ok(program) => program,
        Err(e) => {
            warn!("failed to downcast XDP program for detach: {e}");
            return;
        }
    };
    if let Err(e) = program.detach(link_id) {
        warn!("failed to detach XDP program: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> ProbeOptions {
        ProbeOptions {
            iface: "lo".into(),
            flow_tracking: false,
            sink: SinkKind::Csv,
            out: "/tmp/samples.csv".into(),
            agg_out: "/tmp/aggregates.csv".into(),
            append: false,
            flush_ms: 500,
            scan_ms: 1_000,
            clock: None,
        }
    }

    #[test]
    fn intervals_come_from_the_options() {
        let opt = options();
        assert_eq!(opt.flush_interval(), Duration::from_millis(500));
        assert_eq!(opt.scan_interval(), Duration::from_millis(1_000));
    }

    /// The clock is optional precisely so that a caller without CSV files does
    /// not have to sample it; the probe samples it during attach instead.
    #[test]
    fn clock_is_optional() {
        assert!(options().clock.is_none());
    }

    #[test]
    fn frozen_now_reports_the_given_timestamp() {
        assert_eq!(FrozenNow(42).mono_ns().unwrap(), 42);
    }

    #[test]
    fn generation_successor_skips_zero_and_wraps_to_one() {
        assert!(is_new_generation(0, 1));
        assert!(is_new_generation(1, 2));
        assert!(is_new_generation(u32::MAX, 1));
    }

    #[test]
    fn same_slot_is_active_at_wrap_and_must_be_rejected() {
        let active = u32::MAX;
        let requested = 1;
        assert_eq!(active & 1, requested & 1);
        assert_ne!(active, 0);
        assert!(is_new_generation(active, requested));
        assert!(!is_new_generation(7, 3));
        assert!(is_new_generation(1, 3));
    }

    #[test]
    fn same_config_and_table_are_idempotent_for_a_readback_retry() {
        let config = ProbeConfig {
            version: CONFIG_VERSION,
            config_generation: 7,
            window_ns: 1_000,
            grace_ns: 500,
            ipv4_prefix_len: 24,
            ipv6_prefix_len: 64,
            default_action: 0,
            ..ProbeConfig::default()
        };
        assert!(same_config(&config, &config));
        assert!(!same_config(
            &config,
            &ProbeConfig {
                frag_policy: 1,
                ..config
            }
        ));
        assert!(!same_config(
            &config,
            &ProbeConfig {
                frag_ttl_ms: 1,
                ..config
            }
        ));
        assert!(
            check_fragment_config(&ProbeConfig {
                frag_policy: 2,
                ..config
            })
            .is_err()
        );
        assert!(
            check_fragment_config(&ProbeConfig {
                frag_ttl_ms: 0,
                ..config
            })
            .is_err()
        );
        let table = RuleTable {
            generation: 7,
            count: 0,
            rules: [RuleEntry::default(); RULE_CAP],
        };
        assert!(same_table(&table, &table));
    }
}
