//! The data plane as the agent's state machine sees it (S-C).
//!
//! [`DataPlane`] is the small surface [`crate::agent_loop::AgentLoop`] needs to
//! keep samples moving while it talks to the control plane: drain the ring,
//! advance the window watermark, flush the open windows on shutdown.  It exists
//! as a trait so the S-B state-machine tests can run without a kernel, and
//! [`AttachedProbe`] is its one production implementation: it owns a
//! [`probe::driver::Probe`] (the eBPF object, the XDP link and the session) and
//! therefore also implements [`ConfigApply`], because applying a configuration
//! *is* a data-path operation.
//!
//! Ownership is the point of this module: the agent loop owns the data plane, so
//! nothing else can call `apply` concurrently with a heartbeat or a report.  The
//! binary reads the probe back with [`AttachedProbe::into_probe`] once the loop
//! has stopped, and only then detaches.

use anyhow::Result;
use probe::{
    driver::{Probe, ProbeOptions},
    pipeline::Summary,
    sink::{AggSink, SampleSink, Sink},
};
use probe_common::ProbeConfig;

use crate::{
    agent_loop::{ApplyFailure, ConfigApply},
    pb,
};

/// The data path operations the agent loop drives.
///
/// Every method is synchronous and cheap: the loop calls [`DataPlane::drain`]
/// and [`DataPlane::tick`] on a fixed cadence, so a probe that had to block here
/// would stall heartbeats and reports.
pub trait DataPlane {
    /// The configuration currently installed in the data path.
    fn config(&self) -> ProbeConfig;

    /// Deadline (monotonic nanoseconds) until which the data path still holds a
    /// window that may receive rows, or `None` when no window is open.
    ///
    /// Contract §4.6: a new configuration must not be applied while a window is
    /// open, otherwise that window's rows and its `config_version`/prefix
    /// metadata would describe two configurations.  The loop parks the envelope
    /// until this deadline passed.  The default (no information → no open
    /// window) keeps simple test doubles working; the production driver
    /// overrides it with [`OpenWindowTracker`].
    fn open_window_deadline(&mut self, _now_ns: u64) -> Option<u64> {
        None
    }

    /// Moves every record the kernel has already produced into the session.
    fn drain(&mut self);

    /// Reports the windows the watermark closed and buffers the samples.
    fn tick(&mut self, now_ns: u64) -> Result<()>;

    /// Writes every still-open window with `window_complete = 0`.
    ///
    /// Used on shutdown, before the final report, so a partial window is not
    /// lost.  It is idempotent: the rows it wrote are not written again.
    fn flush_pending(&mut self) -> Result<()>;

    /// Final drain + flush + counters, once the loop has stopped.
    fn shutdown(&mut self) -> Result<Summary>;
}

/// Tracks whether the data path still has a window that can receive rows.
///
/// The userspace pipeline closes a window only when a packet of a *later* window
/// arrives (or on shutdown), so the wire never sees the boundary the kernel
/// would.  Deferring a configuration (§4.6) therefore needs a deadline: once a
/// packet was observed at monotonic time `t` in window `w = t / window_ns`, that
/// window stays open until `(w + 1) * window_ns + grace_ns` — the moment the
/// watermark closes it.  Even if no further packet arrives, the loop applies the
/// parked configuration at that deadline, so a silent data path cannot defer a
/// configuration forever.
#[derive(Debug)]
struct OpenWindowTracker {
    window_ns: u64,
    grace_ns: u64,
    last_packets_total: u64,
    open_until_ns: Option<u64>,
}

impl OpenWindowTracker {
    /// Builds a tracker whose baseline is the packet counter right after an
    /// attach or an apply (that apply flushed everything before it).
    fn new(config: &ProbeConfig, packets_total: u64) -> Self {
        Self {
            window_ns: config.window_ns,
            grace_ns: config.grace_ns,
            last_packets_total: packets_total,
            open_until_ns: None,
        }
    }

    /// Records whether new packets arrived and returns the open window's
    /// deadline.  `window_ns == 0` means windows never close, so no configuration
    /// could ever be deferred — apply immediately.
    fn observe(&mut self, now_ns: u64, packets_total: u64) -> Option<u64> {
        if packets_total > self.last_packets_total && self.window_ns > 0 {
            let window_start = (now_ns / self.window_ns) * self.window_ns;
            let end = window_start
                .saturating_add(self.window_ns)
                .saturating_add(self.grace_ns);
            self.open_until_ns = Some(self.open_until_ns.map_or(end, |open| open.max(end)));
        }
        self.last_packets_total = packets_total;
        match self.open_until_ns {
            Some(deadline) if deadline > now_ns => Some(deadline),
            _ => None,
        }
    }
}

/// A [`Probe`] whose configuration is driven by the control plane.
///
/// `applied_version`/`applied_sha256` are the *envelope* values of the last
/// successful apply, mirroring what [`ConfigApply`] reports.  They start at 0/0
/// and stay there until the control plane sends a configuration: the CLI flags
/// are a bootstrap value, never an applied configuration.
pub struct AttachedProbe {
    probe: Probe,
    applied_version: u64,
    applied_sha256: [u8; 32],
    /// What the next heartbeat should report.  Set to `Applied` by the first
    /// successful [`ConfigApply::apply`], never by the bootstrap configuration.
    state: pb::ConfigState,
    /// Open-window bookkeeping for deferred configuration (§4.6).
    window: OpenWindowTracker,
}

impl AttachedProbe {
    /// Wraps an already attached probe with no applied configuration.
    pub fn new(probe: Probe) -> Self {
        let config = *probe.config();
        let window = OpenWindowTracker::new(&config, probe.kernel_counters().packets_total);
        Self {
            probe,
            applied_version: 0,
            applied_sha256: [0u8; 32],
            state: pb::ConfigState::Missing,
            window,
        }
    }

    /// Attaches the data path, mapping every failure to `bpf.attach_failed`.
    ///
    /// Loading the object, writing `CONFIG`, attaching the program and taking
    /// the maps all happen before the first `Register`, so a failure here can
    /// only be reported by exiting non-zero; there is no envelope to ack yet.
    pub fn attach(
        opt: &ProbeOptions,
        requested: ProbeConfig,
        sink: Box<dyn Sink + Send>,
        agg_sink: Box<dyn AggSink + Send>,
        sample_sink: Box<dyn SampleSink + Send>,
    ) -> Result<Self, ApplyFailure> {
        Probe::attach(opt, requested, sink, agg_sink, sample_sink)
            .map(Self::new)
            .map_err(|error| ApplyFailure::attach_failed(format!("{error:#}")))
    }

    /// Gives the probe back so the binary can shut it down and detach it.
    pub fn into_probe(self) -> Probe {
        self.probe
    }

    /// Records the envelope version and digest of a successful apply.
    pub fn record_applied(&mut self, version: u64, sha256: [u8; 32]) {
        self.applied_version = version;
        self.applied_sha256 = sha256;
    }

    /// Digest of the last applied envelope (`[0; 32]` before the first one).
    pub fn applied_sha256(&self) -> [u8; 32] {
        self.applied_sha256
    }
}

impl ConfigApply for AttachedProbe {
    fn apply(
        &mut self,
        cfg: &ProbeConfig,
        rules: &[probe_common::RuleEntry],
    ) -> Result<ProbeConfig, ApplyFailure> {
        // The probe writes CONFIG, reads it back, flushes the rows that were
        // bucketed with the old width and only then swaps the configuration.
        // A failure means the data path keeps the previous configuration: there
        // is no fallback to defaults (contract §5.3).
        let applied = self
            .probe
            .apply_config(*cfg, rules)
            .map_err(|error| ApplyFailure::write_config_failed(format!("{error:#}")))?;
        if !rules.is_empty() {
            log::info!(
                "installed {} rule(s) with config generation {}",
                rules.len(),
                applied.config_generation
            );
        }
        self.window = OpenWindowTracker::new(&applied, self.probe.kernel_counters().packets_total);
        self.state = pb::ConfigState::Applied;
        Ok(applied)
    }

    fn applied_version(&self) -> u64 {
        // Stays 0 for the whole run: the envelope version never reaches this
        // trait (`ProbeConfig::version` is the ABI version of the struct) and
        // the loop owns the authoritative value, so seeding the loop from here
        // must not claim a configuration this process has not applied in this
        // run.  Only the binary writes the field, after the loop has stopped,
        // to persist `applied.json`.
        self.applied_version
    }

    fn config_state(&self) -> pb::ConfigState {
        self.state
    }

    fn set_config_state(&mut self, state: pb::ConfigState) {
        // The loop parks a received config while a window is open (§4.6) and the
        // heartbeat must report APPLYING until the ACK; it also restores the
        // previous state when a deferred apply fails or shutdown drops the
        // pending config.
        self.state = state;
    }
}

impl DataPlane for AttachedProbe {
    fn config(&self) -> ProbeConfig {
        *self.probe.config()
    }

    fn open_window_deadline(&mut self, now_ns: u64) -> Option<u64> {
        // Reading the counter is what makes "a window is open" observable: the
        // kernel side never tells userspace about a boundary, but the first
        // packet of a new window does close the previous one.
        let packets_total = self.probe.kernel_counters().packets_total;
        self.window.observe(now_ns, packets_total)
    }

    fn drain(&mut self) {
        self.probe.drain();
    }

    fn tick(&mut self, now_ns: u64) -> Result<()> {
        self.probe.tick(now_ns)
    }

    fn flush_pending(&mut self) -> Result<()> {
        self.probe.flush_pending()
    }

    fn shutdown(&mut self) -> Result<Summary> {
        self.probe.shutdown()
    }
}
