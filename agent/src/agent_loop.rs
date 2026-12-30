//! The agent state machine: register, pull configuration, apply it, report
//! windows — in the contract's order (§8) and with the contract's retry rules
//! (§2.6).
//!
//! The loop owns no I/O of its own. It talks to a [`ControlClient`] and a
//! [`ConfigApply`], and gets its clock and its sleep from [`Sleeper`], so every
//! transition is testable without a network, a kernel or real time.
//!
//! Two deliberate properties:
//!
//! - **Fail-open.** When the agent is unconfigured or the control plane is
//!   unreachable, the data path keeps its current (or default) configuration and
//!   keeps forwarding; nothing in this loop can stop the probe from passing
//!   packets (§8.1, §10 L1 of the contract).
//! - **Single source of truth for validation.** Only [`crate::config::validate`]
//!   decides whether an envelope is usable; this module never re-implements a
//!   check. A second copy would drift from the control plane's expectations.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use prost::Message;

use crate::{
    backoff::{self, Backoff},
    client::{
        ClientError, ControlClient, Rpc,
        classify::{
            BATCH_SPLIT_BUDGET, BatchSplit, CursorAction, REPORT_WINDOW_TOO_OLD, ReportOutcome,
            classify_cursor_response, classify_report_result, plan_batch_split,
        },
    },
    clock::{ClockOffset, Sleeper, TokioSleeper},
    config,
    driver::DataPlane,
    error::{AckErrorCode, ServerErrorCode},
    pb,
    reconcile::{deadletter_batch, reconcile_cursor},
    report::{MAX_BATCH_BYTES, MAX_WINDOWS_PER_BATCH, WindowMeta},
    spool::Spool,
};

/// Contract §2.6: the whole graceful shutdown has a 5s budget, of which the
/// final report may take 2s.
pub const SHUTDOWN_REPORT_DEADLINE: Duration = Duration::from_secs(2);

/// How often the loop drains the ring and advances the window watermark.
///
/// Independent of the heartbeat cadence: a 5s heartbeat with a 10ms window would
/// let the ring overflow, so the data path is pumped five times per second even
/// while the loop is waiting for the control plane.
const DATA_PLANE_INTERVAL: Duration = Duration::from_millis(200);

/// How often the loop wakes up while a configuration is parked behind the open
/// window (§4.6), so the apply happens right after the window boundary even when
/// the next heartbeat is seconds away.
const PENDING_CONFIG_POLL: Duration = Duration::from_millis(50);

/// Last-resort heartbeat cadence, used only until the first `Register` response
/// arrives; §5.2 says the server always supplies both values.
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
/// Last-resort idle cadence, see above.
const DEFAULT_IDLE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// §6.2: the only document schema this agent understands.
pub const SUPPORTED_SCHEMA: u32 = 1;

/// How often the reporter looks at the spool while it is empty.
const REPORTER_IDLE_POLL: Duration = Duration::from_millis(100);

/// How long shutdown waits for the reporter task to notice the stop signal
/// before it aborts the task (the spool keeps the windows either way).
const REPORTER_STOP_DEADLINE: Duration = Duration::from_millis(500);

/// §6.2: `INTERNAL` is a server-side bug. The reporter backs off a bounded
/// number of times and then puts the batch back on the spool; good windows are
/// never dead-lettered for it.
const MAX_INTERNAL_ATTEMPTS: u32 = 5;

/// §2.6's longest `ReportWindows` backoff; also how long a batch that keeps
/// hitting `INTERNAL` rests before the next round tries it again.
const INTERNAL_HOLD_BACKOFF: Duration = Duration::from_secs(30);

/// §6.2: an unrecognised failure is retried this often before the batch is
/// moved to `deadletter/` and counted as a gap.
const MAX_UNKNOWN_ATTEMPTS: u32 = 3;

/// §6.2: how often one batch may be halved after `batch_too_large`. 2^10
/// already exceeds [`MAX_WINDOWS_PER_BATCH`], so this is a safety net only.
const MAX_BATCH_SPLITS: u32 = 10;

/// §2.6: how often `GetCursor` is retried while reconciling a cursor. When it
/// stays unavailable the local acknowledgement is kept (§5.6: the spool is the
/// fallback truth).
const MAX_CURSOR_RECONCILE_ATTEMPTS: u32 = 5;

/// Counters the reporter task publishes for logs and tests (§6.1).
///
/// There is no metrics dependency: the values are plain atomics exposed through
/// [`AgentLoop::reporter_stats`] and turned into structured log lines. Field
/// names match the log fields so a search for one finds both.
#[derive(Debug, Default)]
pub struct ReporterStats {
    /// Failed `ReportWindows` attempts, retried or not (`report_retries_total`).
    report_retries_total: AtomicU64,
    /// Batches the control plane accepted (any of accepted/duplicates accepted).
    batches_reported_total: AtomicU64,
    /// Windows the control plane accepted for the first time (`accepted_total`).
    accepted_total: AtomicU64,
    /// Windows the control plane already had (`duplicates_total`, §5.5: an
    /// acknowledgement that was lost was resent).
    duplicates_total: AtomicU64,
    /// Per-window rejections in `rejected_windows` (`rejected_total`).
    rejected_total: AtomicU64,
    /// Rejected windows that were too old for the control plane
    /// (`too_old_total`, §5.5).
    too_old_total: AtomicU64,
    /// Windows deleted because the server's cursor was past them or the control
    /// plane refused them (`gap_windows_total`).
    pub(crate) gap_windows_total: AtomicU64,
    /// Batches refused as `report.malformed` or `batch_too_large`
    /// (`malformed_batches_total`).
    malformed_batches_total: AtomicU64,
    /// Windows moved to `deadletter/` (`deadlettered_total`).
    deadlettered_total: AtomicU64,
    /// Batches whose accounting did not add up (`response_mismatch_total`,
    /// §5.5).
    response_mismatch_total: AtomicU64,
}

impl ReporterStats {
    /// Failed report attempts so far.
    pub fn report_retries(&self) -> u64 {
        self.report_retries_total.load(Ordering::Relaxed)
    }

    /// Batches acknowledged so far.
    pub fn batches_reported(&self) -> u64 {
        self.batches_reported_total.load(Ordering::Relaxed)
    }

    /// Windows the control plane accepted for the first time.
    pub fn accepted(&self) -> u64 {
        self.accepted_total.load(Ordering::Relaxed)
    }

    /// Windows the control plane already had.
    pub fn duplicates(&self) -> u64 {
        self.duplicates_total.load(Ordering::Relaxed)
    }

    /// Per-window rejections the control plane reported.
    pub fn rejected(&self) -> u64 {
        self.rejected_total.load(Ordering::Relaxed)
    }

    /// Rejected windows that were too old for the control plane.
    pub fn too_old(&self) -> u64 {
        self.too_old_total.load(Ordering::Relaxed)
    }

    /// Windows discarded because they were behind the server cursor.
    pub fn gap_windows(&self) -> u64 {
        self.gap_windows_total.load(Ordering::Relaxed)
    }

    /// Batches refused as malformed or too large.
    pub fn malformed_batches(&self) -> u64 {
        self.malformed_batches_total.load(Ordering::Relaxed)
    }

    /// Windows moved to the dead-letter queue.
    pub fn deadlettered(&self) -> u64 {
        self.deadlettered_total.load(Ordering::Relaxed)
    }

    /// Batches whose accounting did not add up.
    pub fn response_mismatch(&self) -> u64 {
        self.response_mismatch_total.load(Ordering::Relaxed)
    }
}

/// The data path as the state machine sees it.
///
/// Implemented by `probe`'s BPF owner in production (S-C) and by a recording
/// double in tests.
pub trait ConfigApply: Send {
    /// Writes the configuration and its rule table and reads the config back
    /// (§5.3: "写 CONFIG → 回读 → 只用回读值"), returning the value actually in
    /// effect. `rules` are the enabled rules in ascending priority order; the
    /// ABI ties them to `cfg.config_generation`, so they are always written as
    /// a pair (E6-a plan §3.3).
    fn apply(
        &mut self,
        cfg: &probe_common::ProbeConfig,
        rules: &[probe_common::RuleEntry],
    ) -> Result<probe_common::ProbeConfig, ApplyFailure>;

    /// Version currently in effect; seeds the first heartbeat.
    fn applied_version(&self) -> u64;

    /// `MISSING` / `APPLYING` / `APPLIED` / `REJECTED`, reported verbatim.
    fn config_state(&self) -> pb::ConfigState;

    /// Updates what the next heartbeat reports while an envelope is deferred.
    ///
    /// The loop parks a validated configuration when the data path still has an
    /// open window (§4.6) and reports `APPLYING` until the deferred apply ran and
    /// was ACKed; it restores the previous state if that apply fails.  The
    /// default keeps the state unchanged so test doubles stay simple.
    fn set_config_state(&mut self, _state: pb::ConfigState) {}
}

/// Why applying an otherwise valid configuration failed (§5.4 `FAILED`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyFailure {
    /// `bpf.write_config_failed` or `bpf.attach_failed`.
    pub code: AckErrorCode,
    /// Human-readable detail, ≤512 chars (§12.3).
    pub detail: String,
}

impl ApplyFailure {
    /// Truncates `detail` to the contract's 512-character limit.
    pub fn new(code: AckErrorCode, detail: impl Into<String>) -> Self {
        let mut detail: String = detail.into();
        if detail.chars().count() > 512 {
            detail = detail.chars().take(512).collect();
        }
        Self { code, detail }
    }

    /// The CONFIG map rejected the write.
    pub fn write_config_failed(detail: impl Into<String>) -> Self {
        Self::new(AckErrorCode::BpfWriteConfigFailed, detail)
    }

    /// The programs are attached but the new configuration did not take.
    pub fn attach_failed(detail: impl Into<String>) -> Self {
        Self::new(AckErrorCode::BpfAttachFailed, detail)
    }
}

/// Why [`AgentLoop::run`] stopped early.
///
/// Every variant means "exit non-zero"; a graceful shutdown returns `Ok(())`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    /// §12.2: the control plane says this agent must not continue (revoked,
    /// conflicting identity, bad credentials).
    Fatal {
        /// Contract error code.
        code: ServerErrorCode,
        /// Human-readable message.
        message: String,
    },
    /// A call failed in a way §12.1 forbids retrying (a bug or version skew).
    Rejected {
        /// The failing RPC.
        rpc: Rpc,
        /// Human-readable message.
        message: String,
    },
    /// A retryable call used up its attempts — only `AckConfig` has a limit.
    RetriesExhausted {
        /// The failing RPC.
        rpc: Rpc,
        /// How many attempts were made.
        attempts: u32,
        /// Human-readable message.
        message: String,
    },
    /// Internal control-flow signal: shutdown arrived while the loop was
    /// waiting for a retry. [`AgentLoop::run`] turns it into `Ok(())`.
    Shutdown,
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fatal { code, message } => write!(f, "fatal {code}: {message}"),
            Self::Rejected { rpc, message } => {
                write!(
                    f,
                    "{} failed and must not be retried: {message}",
                    rpc.name()
                )
            }
            Self::RetriesExhausted {
                rpc,
                attempts,
                message,
            } => write!(
                f,
                "{} gave up after {attempts} attempt(s): {message}",
                rpc.name()
            ),
            Self::Shutdown => write!(f, "shutdown requested"),
        }
    }
}

impl std::error::Error for AgentError {}

/// Everything the loop needs that is not a trait object.
#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// Stable host identity (§5.1, 1..128 chars).
    pub machine_id: String,
    /// Semver of this binary.
    pub agent_version: String,
    /// Random per process, for log correlation only (§5.1).
    pub boot_id: String,
    /// What this agent can do (§6.3 trimming input).
    pub capabilities: pb::Capabilities,
    /// Document schemas this build accepts (§5.3 step 2).
    pub supported_schemas: Vec<u32>,
    /// Graceful-shutdown budget for the final partial report (§2.6).
    pub shutdown_report_deadline: Duration,
}

impl AgentConfig {
    /// A Train 0 configuration: schema 1, default action PASS, rule execution
    /// advertised, a random `boot_id`.
    pub fn new(machine_id: impl Into<String>, agent_version: impl Into<String>) -> Self {
        Self {
            machine_id: machine_id.into(),
            agent_version: agent_version.into(),
            boot_id: random_boot_id(),
            capabilities: pb::Capabilities {
                config_schema: vec![SUPPORTED_SCHEMA],
                default_action: vec![pb::DefaultAction::Pass as i32],
                // E6-a: rules in a document are executed, so the control plane
                // must not degrade them (contract §6.3).
                rules_execution: true,
                fragment_config: true,
            },
            supported_schemas: vec![SUPPORTED_SCHEMA],
            shutdown_report_deadline: SHUTDOWN_REPORT_DEADLINE,
        }
    }
}

/// §5.1: `boot_id` is random per process and never part of an id.
fn random_boot_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stack = 0u8;
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        nanos,
        &stack as *const u8 as usize
    )
}

/// A configuration that arrived while the data path still had an open window.
///
/// §4.6: the envelope must not be applied before that window closes, otherwise
/// the rows of one window would be produced by two configurations and the
/// window-level metadata (`config_version`/prefix lengths) would be a lie.  The
/// loop validates the envelope immediately, parks it here, reports `APPLYING`
/// in the next heartbeats, and replays it from [`AgentLoop::apply_pending_due`]
/// once the deadline passed — that replay sends the ACK.
struct PendingConfig {
    /// Envelope version the ACK will carry.
    version: u64,
    /// Envelope digest the ACK will echo.
    content_sha256: Vec<u8>,
    /// The validated payload; `None` for the "same content, new version"
    /// shortcut, where there is nothing to write to the data path.
    validated: Option<config::ValidatedConfig>,
    /// `config_state` to report until the apply happens; restored when the
    /// deferred apply fails so the heartbeat never claims an unapplied config.
    state_before: pb::ConfigState,
    /// Monotonic deadline of the open window.
    deadline_ns: u64,
}

/// The state machine.
///
/// Generic over the client and the applier so tests can inject either without a
/// trait object; the reporter side is a separate task that owns an
/// `Arc<dyn Spool>` shared with the [`crate::report::ReportSink`] the probe
/// writes to (§6.1 D7), so a slow control plane never stalls the data path.
///
/// The applier is also the data plane ([`DataPlane`]): it owns the eBPF object,
/// so the loop is the only component that can drain the ring or apply a
/// configuration.  That is deliberate — a second owner would race with `apply`.
pub struct AgentLoop<C: ControlClient + 'static, A: ConfigApply + DataPlane> {
    client: Arc<C>,
    apply: A,
    /// A validated configuration parked until the open window closes (§4.6).
    pending: Option<PendingConfig>,
    /// Window metadata shared with the report sink the data path writes through;
    /// updated after every successful apply so the next window is stamped with
    /// the configuration that actually produced it.
    window_meta: Option<WindowMeta>,
    /// The exit summary of the data plane, kept so the binary can log the
    /// contract's single `stats:` line after [`Self::run`] returned.
    exit_summary: Option<probe::pipeline::Summary>,
    cfg: AgentConfig,
    /// The bounded, crash-safe window spool; also the source of truth for what
    /// is still owed to the control plane.
    spool: Arc<dyn Spool>,
    sleeper: Arc<dyn Sleeper>,
    /// Whether retry delays get the §2.6 jitter. Production keeps it on;
    /// tests turn it off so they can assert the table's milliseconds.
    backoff_jitter: bool,
    clock: Option<ClockOffset>,
    heartbeat_interval: Duration,
    idle_heartbeat_interval: Duration,
    agent_id: String,
    applied_version: u64,
    applied_sha256: Vec<u8>,
    /// `ProbeConfig::config_generation` of the last successful apply; 0 means
    /// nothing was installed in this run (the bootstrap attach). It moves by one
    /// on every apply, independent of how many rules the document carries, so
    /// the data path can always tell two rule tables apart (E6-a plan §3.3).
    config_generation: u32,
    desired_version: u64,
    desired_sha256: Vec<u8>,
    /// Last window the control plane confirmed (§5.6); windows at or below it
    /// are never resent. Shared with the reporter task.
    last_ack: Arc<AtomicU64>,
    /// Reporter task counters and the task itself, so a panic can be noticed
    /// and the task restarted without losing the spool.
    reporter_stats: Arc<ReporterStats>,
    reporter: Option<tokio::task::JoinHandle<Result<(), AgentError>>>,
    /// Shutdown broadcast to the reporter task (`true` = stop).
    stop_reporting: Option<tokio::sync::watch::Sender<bool>>,
    watch: Option<crate::client::WatchStream>,
    /// Cleared when the server answers `UNIMPLEMENTED` (§5.7).
    watch_supported: bool,
    watch_backoff: Backoff,
    watch_retry_at: tokio::time::Instant,
}

impl<C: ControlClient, A: ConfigApply + DataPlane> AgentLoop<C, A> {
    /// Builds a loop; it does nothing until [`Self::run`] is awaited.
    pub fn new(client: C, apply: A, cfg: AgentConfig) -> Self {
        let applied_version = apply.applied_version();
        Self {
            client: Arc::new(client),
            apply,
            pending: None,
            window_meta: None,
            exit_summary: None,
            cfg,
            spool: Arc::new(crate::spool::MemorySpool::new()),
            sleeper: Arc::new(TokioSleeper),
            backoff_jitter: true,
            clock: None,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            idle_heartbeat_interval: DEFAULT_IDLE_HEARTBEAT_INTERVAL,
            agent_id: String::new(),
            applied_version,
            applied_sha256: Vec::new(),
            config_generation: 0,
            desired_version: applied_version,
            desired_sha256: Vec::new(),
            last_ack: Arc::new(AtomicU64::new(0)),
            reporter_stats: Arc::new(ReporterStats::default()),
            reporter: None,
            stop_reporting: None,
            watch: None,
            watch_supported: true,
            watch_backoff: Backoff::new(
                backoff::Schedule::for_rpc(Rpc::Watch).expect("Watch has a schedule"),
            ),
            watch_retry_at: tokio::time::Instant::now(),
        }
    }

    /// Shares the spool written by [`crate::report::ReportSink`].
    ///
    /// Without this the loop would see no windows and never report.
    pub fn with_spool(mut self, spool: Arc<dyn Spool>) -> Self {
        self.spool = spool;
        self
    }

    /// Replaces the sleep implementation (tests use [`crate::clock::ManualSleeper`]).
    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Drops the retry jitter so the delays are exactly §2.6's table.
    /// Only for tests; production keeps the jitter on so a fleet that loses
    /// the control plane does not retry in lockstep.
    pub fn with_deterministic_backoff(mut self) -> Self {
        self.backoff_jitter = false;
        self
    }

    /// Supplies the monotonic→wall-clock mapping used for timestamps.
    pub fn with_clock(mut self, clock: ClockOffset) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Shares the window metadata handle of the report sink with the loop.
    ///
    /// The sink stamps every window with `config_version`/prefix lengths (§4.2);
    /// the loop is the only component that applies configurations, so it is the
    /// one that publishes them — *after* a successful apply, never before.
    pub fn with_window_meta(mut self, meta: WindowMeta) -> Self {
        self.window_meta = Some(meta);
        self
    }

    /// `true` while a validated configuration waits for the open window to
    /// close (§4.6); live for tests.
    pub fn has_pending_config(&self) -> bool {
        self.pending.is_some()
    }

    /// Version of the configuration waiting for the window to close, if any.
    pub fn pending_version(&self) -> Option<u64> {
        self.pending.as_ref().map(|pending| pending.version)
    }

    /// The spool the loop reports from.
    pub fn spool(&self) -> Arc<dyn Spool> {
        self.spool.clone()
    }

    /// Reporter counters, live for tests.
    pub fn reporter_stats(&self) -> Arc<ReporterStats> {
        self.reporter_stats.clone()
    }

    /// Agent id assigned by `Register` (empty before the first one succeeds).
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Highest window the control plane has confirmed.
    pub fn last_window_id(&self) -> u64 {
        self.last_ack.load(Ordering::Relaxed)
    }

    /// The data-plane summary of the final drain, once [`Self::run`] shut the
    /// data plane down.  `None` before that (or when the flush failed).
    pub fn exit_summary(&self) -> Option<probe::pipeline::Summary> {
        self.exit_summary
    }

    /// Runs until `shutdown` resolves.
    ///
    /// `Err` means "exit non-zero"; on a graceful shutdown the loop stops the
    /// reporter, sends one final partial report (bounded by
    /// [`Self::shutdown_report_deadline`]) and returns `Ok(())`.  The spool is
    /// left on disk in every case.
    pub async fn run(&mut self, shutdown: impl Future<Output = ()>) -> Result<(), AgentError> {
        let mut shutdown = std::pin::pin!(shutdown);
        let result = self.steps(&mut shutdown).await;
        self.stop_reporter().await;
        // §4.6 + shutdown: a parked configuration is never applied after the data
        // plane stopped (the window was not closed at a boundary), and it is not
        // ACKed either.  The behavior is explicit and documented: drop it, warn,
        // restore the pre-park state and leave the control plane's version
        // unacknowledged so it is resent after the restart.
        if let Some(pending) = self.pending.take() {
            log::warn!(
                "shutting down with config version {} still pending (open data-path window); \
                 it is neither applied nor acked and will be resent by the control plane",
                pending.version
            );
            self.apply.set_config_state(pending.state_before);
        }
        // Ordering is load-bearing: `Session::shutdown` is what closes and
        // commits the window the data plane still holds, so it has to run
        // before the final report — otherwise that window stays on disk while
        // the report claims there is nothing left to send.
        self.shutdown_data_plane();
        match result {
            Ok(()) | Err(AgentError::Shutdown) => {
                self.final_report().await;
                if let Err(error) = self.spool.flush() {
                    log::warn!("cannot fsync the spool on shutdown: {error:#}");
                }
                Ok(())
            }
            Err(error) => {
                // The process exits non-zero, but the windows the data plane
                // just flushed must still reach the spool before it is dropped.
                if let Err(error) = self.spool.flush() {
                    log::warn!("cannot fsync the spool before an error exit: {error:#}");
                }
                Err(error)
            }
        }
    }

    /// Final data-plane drain and flush; the exit summary is logged here
    /// because the loop now owns the shutdown of the data plane.
    fn shutdown_data_plane(&mut self) {
        match self.apply.shutdown() {
            Ok(summary) => {
                log::info!("{}", summary.stats_line());
                self.exit_summary = Some(summary);
            }
            Err(error) => log::warn!("cannot flush the data plane on shutdown: {error:#}"),
        }
    }

    /// Signals the reporter task and waits briefly for it to exit.
    ///
    /// A reporter blocked in a 10s RPC must not eat the shutdown budget, so the
    /// task is aborted once the deadline passes; the spool still holds every
    /// unacknowledged window.
    async fn stop_reporter(&mut self) {
        if let Some(stop) = self.stop_reporting.take() {
            let _ = stop.send(true);
        }
        let Some(mut handle) = self.reporter.take() else {
            return;
        };
        match tokio::time::timeout(REPORTER_STOP_DEADLINE, &mut handle).await {
            Ok(_) => {}
            Err(_) => {
                log::warn!("reporter task did not stop within {REPORTER_STOP_DEADLINE:?}");
                // No writes may race the final flush: cancel the task instead
                // of leaving it behind.
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    /// Drains the ring and advances the window watermark.
    ///
    /// Called on every loop iteration and on [`DATA_PLANE_INTERVAL`].  A failure
    /// is logged and otherwise ignored: the data path is fail-open, and a full
    /// ring only means samples are dropped by the kernel, never that the agent
    /// stops reporting.
    fn pump(&mut self) {
        self.apply.drain();
        match probe::ports::mono_now_ns() {
            Ok(now_ns) => {
                if let Err(error) = self.apply.tick(now_ns) {
                    log::warn!("data plane tick failed: {error:#}");
                }
            }
            Err(error) => log::warn!("cannot read the monotonic clock: {error:#}"),
        }
    }

    /// The data plane, returned once the loop has stopped.
    ///
    /// The binary needs it back to shut the probe down (final drain, counters)
    /// and to detach the XDP program; the loop itself never detaches because
    /// that would let packets bypass the program while reports are still in
    /// flight.
    pub fn into_apply(self) -> A {
        self.apply
    }

    /// Envelope version of the last configuration the control plane applied.
    pub fn applied_version(&self) -> u64 {
        self.applied_version
    }

    /// Digest of the last applied envelope (empty before the first one).
    pub fn applied_sha256(&self) -> &[u8] {
        &self.applied_sha256
    }

    /// §8: `Register` → `GetCursor` → `GetConfig` → validate → apply →
    /// `AckConfig` → `Watch` → the heartbeat/report loop.
    async fn steps<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        self.register(shutdown).await?;
        self.get_cursor(shutdown).await?;
        self.sync_config(shutdown).await?;
        self.connect_watch().await?;
        self.main_loop(shutdown).await
    }

    /// §5.1: idempotent registration; the response carries the cadence and the
    /// first desired version.
    async fn register<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let request = pb::RegisterRequest {
            machine_id: self.cfg.machine_id.clone(),
            agent_version: self.cfg.agent_version.clone(),
            boot_id: self.cfg.boot_id.clone(),
            capabilities: Some(self.cfg.capabilities.clone()),
        };
        let response = call_with_retry(
            &*self.sleeper,
            Rpc::Register,
            self.backoff_jitter,
            || self.client.register(request.clone()),
            shutdown,
        )
        .await?;

        if response.status == pb::AgentStatus::Revoked as i32 {
            // §5.2: a revoked agent stops reporting and exits non-zero.
            return Err(AgentError::Fatal {
                code: ServerErrorCode::AgentRevoked,
                message: format!("agent {} is revoked", response.agent_id),
            });
        }
        log::info!(
            "registered as {} (machine {}, group {})",
            response.agent_id,
            response.machine_id,
            response.group_id
        );
        self.agent_id = response.agent_id;
        self.desired_version = response.desired_version;
        self.desired_sha256 = response.desired_sha256;
        self.update_intervals(
            response.heartbeat_interval_ms,
            response.idle_heartbeat_interval_ms,
        );
        Ok(())
    }

    /// §5.6: the control plane owns the cursor; the agent resumes at +1.
    async fn get_cursor<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let request = pb::GetCursorRequest {};
        let response = call_with_retry(
            &*self.sleeper,
            Rpc::GetCursor,
            self.backoff_jitter,
            || self.client.get_cursor(request),
            shutdown,
        )
        .await?;
        // Absent means "never reported"; a window 0 is a real window.
        let cursor = response.last_window_id.unwrap_or(0);
        // §5.6: the server's cursor is authoritative: everything at or below it
        // is already committed (or too old to ever be accepted), so it is
        // deleted instead of resent.  Only windows more than
        // `GAP_WINDOW_TOLERANCE` behind the cursor count as gaps the control
        // plane will never see.
        match reconcile_cursor(&*self.spool, self.last_ack.load(Ordering::Relaxed), cursor) {
            Ok(plan) => {
                self.last_ack.store(cursor, Ordering::Relaxed);
                log::info!(
                    "resuming after window {cursor} ({} spooled window(s) dropped)",
                    plan.removed
                );
                if plan.gap_windows > 0 {
                    self.reporter_stats
                        .gap_windows_total
                        .fetch_add(plan.gap_windows, Ordering::Relaxed);
                    log::warn!(
                        "dropped {} spooled window(s) more than 1_000 behind the server cursor {cursor}",
                        plan.gap_windows
                    );
                }
            }
            Err(error) => log::warn!("cannot trim the spool below the server cursor: {error:#}"),
        }
        Ok(())
    }

    /// §5.3: pulls, validates, applies and — always — acknowledges.
    async fn sync_config<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        // §4.6: a configuration already waits for the open window to close.
        // Pulling another one now would only supersede it and leave the control
        // plane staring at an unacknowledged version.
        if self.pending.is_some() {
            return Ok(());
        }
        // §5.2: same content under a new version needs no download. Identical
        // bytes also mean an identical `schema_version` (it lives in the
        // envelope that the hash covers), so nothing is left to compare.
        if self.desired_version > self.applied_version
            && !self.desired_sha256.is_empty()
            && self.desired_sha256 == self.applied_sha256
        {
            let version = self.desired_version;
            let sha = self.applied_sha256.clone();
            // The version changes even though the data path does not, so the
            // next window must carry it; while a window is open the whole
            // transition (including the ACK) waits for the boundary (§4.6).
            if let Some(deadline_ns) = self.open_window_deadline() {
                self.park_config(version, sha, None, deadline_ns);
                return Ok(());
            }
            log::debug!(
                "version {version} has the applied content hash; acknowledging without a download"
            );
            self.ack(version, sha, pb::AckResult::Applied, 0, None, shutdown)
                .await?;
            self.applied_version = version;
            self.publish_window_meta(version);
            return Ok(());
        }

        let request = pb::GetConfigRequest {
            current_version: self.applied_version,
        };
        let response = call_with_retry(
            &*self.sleeper,
            Rpc::GetConfig,
            self.backoff_jitter,
            || self.client.get_config(request),
            shutdown,
        )
        .await?;

        if response.up_to_date {
            // §5.3: "nothing newer" is a normal answer, not an error.
            self.desired_version = self.applied_version;
            return Ok(());
        }
        let Some(envelope) = response.config else {
            log::warn!("GetConfig answered neither up_to_date nor a config; ignoring");
            self.desired_version = self.applied_version;
            return Ok(());
        };
        self.apply_envelope(envelope, shutdown).await
    }

    /// Validates one envelope and acknowledges the outcome — including refusals
    /// (§5.3: otherwise the control plane shows APPLYING forever).
    async fn apply_envelope<S: Future<Output = ()>>(
        &mut self,
        envelope: pb::ConfigEnvelope,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let version = envelope.version;
        let sha = envelope.content_sha256.clone();
        match config::validate(&envelope, self.applied_version, &self.cfg.supported_schemas) {
            Ok(validated) => {
                // §4.6: applying now would let one window's rows come from two
                // configurations.  Park the validated payload instead; the
                // heartbeat reports APPLYING until the deferred apply is ACKed.
                if let Some(deadline_ns) = self.open_window_deadline() {
                    self.park_config(version, sha, Some(validated), deadline_ns);
                    return Ok(());
                }
                self.apply_validated(version, sha, validated, None, shutdown)
                    .await?;
            }
            Err(rejection) => {
                // §5.3: reject without touching the data path, and say why.
                log::warn!(
                    "config version {version} rejected: {} ({})",
                    rejection.code,
                    rejection.detail
                );
                self.ack(
                    version,
                    sha,
                    pb::AckResult::Rejected,
                    0,
                    Some(ApplyFailure::new(rejection.code, rejection.detail)),
                    shutdown,
                )
                .await?;
                // Do not pull the same rejected envelope in a tight loop.
                self.desired_version = self.applied_version;
            }
        }
        Ok(())
    }

    /// Writes one validated configuration and acknowledges the outcome (§5.3).
    ///
    /// Shared by the immediate path and by [`Self::apply_pending_due`].  The
    /// deferred caller passes the state to restore if the write fails, so the
    /// heartbeat never keeps claiming `APPLYING` after a failed deferred apply.
    async fn apply_validated<S: Future<Output = ()>>(
        &mut self,
        version: u64,
        sha: Vec<u8>,
        validated: config::ValidatedConfig,
        state_before: Option<pb::ConfigState>,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let started = std::time::Instant::now();
        // The data path needs a new generation for every apply, even when the
        // rule table is unchanged: generation 0 is the bootstrap attach, and the
        // control plane's window is the only anchor for "which table is live".
        let generation = if self.config_generation == u32::MAX {
            1
        } else {
            self.config_generation + 1
        };
        let probe_config = probe_common::ProbeConfig {
            config_generation: generation,
            ..validated.probe_config
        };
        match self.apply.apply(&probe_config, &validated.rules) {
            Ok(readback) => {
                let apply_ms = elapsed_ms(started);
                self.config_generation = generation;
                if readback.version != probe_config.version
                    || readback.window_ns != probe_config.window_ns
                {
                    log::warn!(
                        "readback of version {version} differs from what was written; \
                         keeping the readback as the applied state"
                    );
                }
                // The applied *config* version is the envelope's.
                // `ProbeConfig::version` is the ABI version of the struct in
                // `probe-common` and never carries it.
                self.applied_version = version;
                self.applied_sha256 = sha.clone();
                self.publish_window_meta(version);
                log::info!(
                    "applied config version {version} ({} rules, generation {generation})",
                    validated.rule_count
                );
                self.ack(
                    version,
                    sha,
                    pb::AckResult::Applied,
                    apply_ms,
                    None,
                    shutdown,
                )
                .await?;
            }
            Err(failure) => {
                let apply_ms = elapsed_ms(started);
                log::error!(
                    "config version {version} failed to apply: {} {}",
                    failure.code,
                    failure.detail
                );
                self.ack(
                    version,
                    sha,
                    pb::AckResult::Failed,
                    apply_ms,
                    Some(failure),
                    shutdown,
                )
                .await?;
                // The data path is unchanged; do not spin on the same envelope —
                // the next heartbeat decides when to retry.  A deferred apply
                // additionally restores the state it reported before parking.
                if let Some(state) = state_before {
                    self.apply.set_config_state(state);
                }
                self.desired_version = self.applied_version;
            }
        }
        Ok(())
    }

    /// Parses a validated envelope for the open window's deadline, if any.
    ///
    /// `None` means "apply immediately" — either no window can still receive
    /// rows, windows never close, or the monotonic clock is unavailable (in
    /// which case deferring forever would be worse than applying now).
    fn open_window_deadline(&mut self) -> Option<u64> {
        match probe::ports::mono_now_ns() {
            Ok(now_ns) => self.apply.open_window_deadline(now_ns),
            Err(error) => {
                log::warn!(
                    "cannot read the monotonic clock; applying the configuration immediately: \
                     {error:#}"
                );
                None
            }
        }
    }

    /// Parks a validated configuration until the open window closes (§4.6).
    ///
    /// The state becomes `APPLYING` immediately: the control plane must never see
    /// `APPLIED` before the new configuration is actually in the data path.
    fn park_config(
        &mut self,
        version: u64,
        content_sha256: Vec<u8>,
        validated: Option<config::ValidatedConfig>,
        deadline_ns: u64,
    ) {
        let state_before = self.apply.config_state();
        self.apply.set_config_state(pb::ConfigState::Applying);
        log::info!(
            "config version {version} arrived while the data path still has an open window; \
             deferring the apply and the ack until the window closes (§4.6)"
        );
        self.pending = Some(PendingConfig {
            version,
            content_sha256,
            validated,
            state_before,
            deadline_ns,
        });
    }

    /// Applies a parked configuration once the open window has closed (§4.6).
    ///
    /// Returns `true` when the loop should restart its iteration (the deferred
    /// transition finished with an ACK, successful or not).
    async fn apply_pending_due<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<bool, AgentError> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(false);
        };
        let now_ns = match probe::ports::mono_now_ns() {
            Ok(now_ns) => now_ns,
            Err(error) => {
                // Cannot prove the window closed; keep deferring and retry on
                // the next iteration instead of applying mid-window.
                log::warn!(
                    "cannot read the monotonic clock while config version {} is pending: {error:#}",
                    pending.version
                );
                return Ok(false);
            }
        };
        if now_ns < pending.deadline_ns {
            return Ok(false);
        }
        let pending = self.pending.take().expect("checked just above");
        log::info!(
            "open window closed; applying deferred config version {} (§4.6)",
            pending.version
        );
        // Close the window before writing the configuration: exactly the flush
        // an immediate apply performs, so the rows bucketed with the old width
        // are emitted with the old metadata.
        if let Err(error) = self.apply.tick(now_ns) {
            log::warn!("data plane tick before the deferred apply failed: {error:#}");
        }
        match pending.validated {
            Some(validated) => {
                self.apply_validated(
                    pending.version,
                    pending.content_sha256,
                    validated,
                    Some(pending.state_before),
                    shutdown,
                )
                .await?;
            }
            None => {
                // Same content, new version: nothing to write, just the ACK.
                let version = pending.version;
                self.ack(
                    version,
                    pending.content_sha256,
                    pb::AckResult::Applied,
                    0,
                    None,
                    shutdown,
                )
                .await?;
                self.apply.set_config_state(pb::ConfigState::Applied);
                self.applied_version = version;
                self.publish_window_meta(version);
            }
        }
        Ok(true)
    }

    /// Publishes the configuration now in effect to the report sink.
    ///
    /// Only called after a successful apply (or the same-content shortcut), so a
    /// window can never claim a `config_version` that is not in the data path.
    fn publish_window_meta(&mut self, version: u64) {
        if let Some(meta) = self.window_meta.as_ref() {
            meta.update(version, &self.apply.config());
        }
    }

    /// Sends one ack. Bound to `AckConfig`'s five attempts (§2.6); a failure
    /// here is reported but never blocks the report queue for long.
    ///
    /// `degraded_features` is always empty now: the agent executes the rules it
    /// receives (E6-a), so there is no feature left to degrade. The field stays
    /// in the wire contract and is simply reported empty.
    #[allow(clippy::too_many_arguments)]
    async fn ack<S: Future<Output = ()>>(
        &mut self,
        version: u64,
        content_sha256: Vec<u8>,
        result: pb::AckResult,
        apply_ms: u32,
        failure: Option<ApplyFailure>,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let request = pb::AckConfigRequest {
            version,
            content_sha256,
            result: result as i32,
            applied_at: self.timestamp(),
            apply_ms,
            degraded_features: Vec::new(),
            error_code: failure
                .as_ref()
                .map(|failure| failure.code.to_string())
                .unwrap_or_default(),
            error_detail: failure
                .as_ref()
                .map(|failure| failure.detail.clone())
                .unwrap_or_default(),
        };
        let response = call_with_retry(
            &*self.sleeper,
            Rpc::AckConfig,
            self.backoff_jitter,
            || self.client.ack_config(request.clone()),
            shutdown,
        )
        .await?;
        log::info!(
            "acked config version {version} as {:?} (recorded: {})",
            result,
            response.recorded
        );
        Ok(())
    }

    /// §5.7: subscribes to push notifications.
    ///
    /// `UNIMPLEMENTED` is a legal deployment (Train 0's real control plane), so
    /// it turns the channel off for good instead of retrying. Any other failure
    /// is retried with the Watch backoff, never blocking the heartbeat loop.
    async fn connect_watch(&mut self) -> Result<(), AgentError> {
        if !self.watch_supported || self.watch.is_some() {
            return Ok(());
        }
        let request = pb::WatchRequest {
            current_version: self.applied_version,
        };
        match self.client.watch(request).await {
            Ok(Some(stream)) => {
                log::info!("watch: subscribed");
                self.watch = Some(stream);
                self.watch_backoff.reset();
            }
            Ok(None) => {
                self.watch_supported = false;
                log::info!(
                    "watch: the control plane does not implement Watch; falling back to heartbeat polling"
                );
            }
            Err(error) => return self.schedule_watch_retry(error),
        }
        Ok(())
    }

    /// Applies the Watch reconnect rule (§5.7: 1/2/4/8… capped at 60s).
    fn schedule_watch_retry(&mut self, error: ClientError) -> Result<(), AgentError> {
        if error.is_fatal() {
            return Err(AgentError::Fatal {
                code: error
                    .code()
                    .unwrap_or(ServerErrorCode::AgentUnauthenticated),
                message: error.to_string(),
            });
        }
        match self
            .watch_backoff
            .next_delay_with_retry_after(error.retry_after())
        {
            Some(delay) => {
                log::warn!("watch: {error}; reconnecting in {delay:?}");
                self.watch_retry_at = tokio::time::Instant::now() + delay;
            }
            None => {
                // Unreachable: the Watch schedule has no attempt limit, but if
                // it ever did, giving up means polling.
                log::warn!("watch: giving up after {error}; polling instead");
                self.watch_retry_at = tokio::time::Instant::now() + Duration::from_secs(60);
            }
        }
        Ok(())
    }

    /// The steady state (§8): report what is queued, catch up on configuration,
    /// otherwise heartbeat at the cadence the server asked for.
    /// The steady state: pump the data path, catch up on configuration, keep
    /// the heartbeat fresh and let the reporter task drain the spool.
    ///
    /// Reporting runs in its own task (started once the cursor is known), so an
    /// in-flight `ReportWindows` or a retry sleep can never stall the ring pump,
    /// the heartbeat or Watch (§6.1).
    async fn main_loop<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let (stop, _) = tokio::sync::watch::channel(false);
        self.stop_reporting = Some(stop);
        self.reporter = self.spawn_reporter();
        let mut next_heartbeat = tokio::time::Instant::now();
        let mut next_pump = tokio::time::Instant::now() + DATA_PLANE_INTERVAL;
        loop {
            // 0. Data path first.  The ring buffer is small and a control-plane
            //    call may take seconds, so the loop drains on every iteration
            //    and on its own cadence while it waits.
            self.pump();
            self.trim_spool();

            // 0b. A configuration parked behind the open window (§4.6): once the
            //     window closed, apply it, ACK it and start over.  Otherwise wake
            //     up soon in case the deadline is closer than the heartbeat.
            if self.pending.is_some() {
                if self.apply_pending_due(shutdown).await? {
                    continue;
                }
                next_heartbeat =
                    next_heartbeat.min(tokio::time::Instant::now() + PENDING_CONFIG_POLL);
            }

            // 1. Configuration catch-up: `desired > current` (§5.2) or a Watch
            //    notification that only names a version (§5.7).  A pending
            //    configuration owns the transition; `sync_config` is a no-op then.
            if self.pending.is_none() && self.desired_version > self.applied_version {
                self.sync_config(shutdown).await?;
                continue;
            }

            // 2. Watch reconnection, when the backoff timer has expired.
            if self.watch.is_none()
                && self.watch_supported
                && tokio::time::Instant::now() >= self.watch_retry_at
            {
                self.connect_watch().await?;
                continue;
            }

            // 3. Nothing to do: wait for the next heartbeat, the next data-plane
            //    pump, a reporter event, a notification, or shutdown.
            let sleep = tokio::time::sleep_until(next_heartbeat);
            tokio::pin!(sleep);
            let pump_due = tokio::time::sleep_until(next_pump);
            tokio::pin!(pump_due);
            match self.watch.take() {
                Some(mut watch) => {
                    let outcome = tokio::select! {
                        () = &mut *shutdown => Wait::Shutdown,
                        () = &mut sleep => Wait::Heartbeat,
                        () = &mut pump_due => Wait::Pump,
                        reporter = next_reporter_event(&mut self.reporter) => Wait::Reporter(reporter),
                        notification = watch.next() => Wait::Notification(notification),
                    };
                    match outcome {
                        Wait::Shutdown => return Ok(()),
                        Wait::Heartbeat => {
                            self.watch = Some(watch);
                            self.heartbeat(shutdown).await?;
                            next_heartbeat = tokio::time::Instant::now() + self.current_interval();
                        }
                        Wait::Pump => {
                            self.watch = Some(watch);
                            next_pump = tokio::time::Instant::now() + DATA_PLANE_INTERVAL;
                        }
                        Wait::Reporter(outcome) => {
                            self.watch = Some(watch);
                            self.handle_reporter_outcome(outcome)?;
                        }
                        Wait::Notification(Some(Ok(notification))) => {
                            self.watch = Some(watch);
                            log::info!("watch: version {} announced", notification.version);
                            // §5.7: the notification carries no body; it only
                            // tells us something newer exists.
                            self.desired_version = self.desired_version.max(notification.version);
                            // The hash we know comes from an older announcement.
                            // Keeping it would let `sync_config`'s "same content,
                            // new version" shortcut acknowledge this version
                            // without downloading it — with a stale hash.
                            self.desired_sha256.clear();
                        }
                        Wait::Notification(Some(Err(error))) => {
                            self.watch = Some(watch);
                            log::warn!("watch: stream failed: {error}");
                            self.schedule_watch_retry(error)?;
                        }
                        Wait::Notification(None) => {
                            log::info!("watch: server closed the stream; reconnecting");
                            self.watch_retry_at =
                                tokio::time::Instant::now() + self.current_interval();
                            self.watch_backoff.reset();
                        }
                    }
                }
                None => {
                    let outcome = tokio::select! {
                        () = &mut *shutdown => Wait::Shutdown,
                        () = &mut sleep => Wait::Heartbeat,
                        () = &mut pump_due => Wait::Pump,
                        reporter = next_reporter_event(&mut self.reporter) => Wait::Reporter(reporter),
                    };
                    match outcome {
                        Wait::Shutdown => return Ok(()),
                        Wait::Heartbeat => {
                            self.heartbeat(shutdown).await?;
                            next_heartbeat = tokio::time::Instant::now() + self.current_interval();
                        }
                        Wait::Pump => {
                            next_pump = tokio::time::Instant::now() + DATA_PLANE_INTERVAL;
                        }
                        Wait::Reporter(outcome) => self.handle_reporter_outcome(outcome)?,
                        Wait::Notification(_) => unreachable!("no watch connected"),
                    }
                }
            }
        }
    }

    /// Starts the reporter task with a fresh stop channel receiver.
    fn spawn_reporter(&self) -> Option<tokio::task::JoinHandle<Result<(), AgentError>>> {
        let shutdown = self.stop_reporting.as_ref()?.subscribe();
        let reporter = Reporter {
            client: self.client.clone(),
            spool: self.spool.clone(),
            sleeper: self.sleeper.clone(),
            jitter: self.backoff_jitter,
            last_ack: self.last_ack.clone(),
            stats: self.reporter_stats.clone(),
            shutdown,
        };
        Some(tokio::spawn(reporter.run()))
    }

    /// Restarts the reporter after a panic; propagates its terminal error.
    ///
    /// The spool is the source of truth, so losing the task never loses a
    /// window: a restart re-reads it from disk.
    fn handle_reporter_outcome(&mut self, outcome: ReporterOutcome) -> Result<(), AgentError> {
        match outcome {
            Ok(Ok(())) => {
                log::warn!("reporter task exited on its own; restarting it");
                self.reporter = self.spawn_reporter();
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(join) if join.is_panic() => {
                log::warn!("reporter task panicked ({join}); restarting it, the spool is intact");
                self.reporter = self.spawn_reporter();
                Ok(())
            }
            Err(join) => {
                log::warn!("reporter task ended unexpectedly ({join}); restarting it");
                self.reporter = self.spawn_reporter();
                Ok(())
            }
        }
    }

    /// Deletes spooled windows at or below the last acknowledged cursor.
    ///
    /// Normally the reporter deletes right after an acknowledgement; this is
    /// the safety net for anything it missed.
    fn trim_spool(&mut self) {
        let cursor = self.last_ack.load(Ordering::Relaxed);
        if cursor == 0 {
            return;
        }
        match self.spool.drop_through(cursor) {
            Ok(0) => {}
            Ok(removed) => {
                log::debug!("dropped {removed} spooled window(s) at or below cursor {cursor}");
            }
            Err(error) => log::warn!("cannot trim the spool: {error:#}"),
        }
    }

    /// §5.4: liveness, the desired-version hint and the capability heartbeat.
    async fn heartbeat<S: Future<Output = ()>>(
        &mut self,
        shutdown: &mut Pin<&mut S>,
    ) -> Result<(), AgentError> {
        let request = pb::HeartbeatRequest {
            current_version: self.applied_version,
            config_state: self.apply.config_state() as i32,
            last_reported_window_id: self.last_ack.load(Ordering::Relaxed),
            pending_reports: u32::try_from(self.spool.stats().windows).unwrap_or(u32::MAX),
            watch_connected: self.watch.is_some(),
            agent_time: self.timestamp(),
        };
        let response = call_with_retry(
            &*self.sleeper,
            Rpc::Heartbeat,
            self.backoff_jitter,
            || self.client.heartbeat(request),
            shutdown,
        )
        .await?;
        self.desired_version = response.desired_version;
        self.desired_sha256 = response.desired_sha256;
        self.update_intervals(
            response.heartbeat_interval_ms,
            response.idle_heartbeat_interval_ms,
        );
        Ok(())
    }

    /// §5.2: cadence comes from the server, never from a constant here.
    fn update_intervals(&mut self, heartbeat_ms: u32, idle_ms: u32) {
        if heartbeat_ms > 0 {
            self.heartbeat_interval = Duration::from_millis(u64::from(heartbeat_ms));
        }
        if idle_ms > 0 {
            self.idle_heartbeat_interval = Duration::from_millis(u64::from(idle_ms));
        }
    }

    /// Behind or with work queued: fast cadence. Caught up: idle cadence.
    fn current_interval(&self) -> Duration {
        if self.desired_version > self.applied_version || self.spool.stats().windows > 0 {
            self.heartbeat_interval
        } else {
            self.idle_heartbeat_interval
        }
    }

    /// Monotonic → wall clock, when a clock was supplied.
    fn timestamp(&self) -> Option<prost_types::Timestamp> {
        let clock = self.clock.as_ref()?;
        let mono_ns = probe::ports::mono_now_ns().ok()?;
        Some(clock.timestamp(mono_ns))
    }

    /// §2.6: a graceful shutdown ends with one best-effort partial report,
    /// bounded by [`AgentConfig::shutdown_report_deadline`].
    ///
    /// The batch goes out with `complete = false` and is never retried: the
    /// process is leaving, and the spool keeps whatever the control plane did
    /// not acknowledge.
    async fn final_report(&mut self) {
        let mut windows = match self
            .spool
            .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
        {
            Ok(windows) => windows,
            Err(error) => {
                log::warn!("cannot read the spool for the final report: {error:#}");
                return;
            }
        };
        if windows.is_empty() {
            return;
        }
        for window in &mut windows {
            window.complete = false;
        }
        let submitted = windows.len();
        let request = pb::ReportWindowsRequest { windows };
        let deadline = tokio::time::Instant::now() + self.cfg.shutdown_report_deadline;
        match tokio::time::timeout_at(deadline, self.client.report_windows(request)).await {
            Ok(Ok(response)) => {
                let ack = self
                    .last_ack
                    .fetch_max(response.last_window_id, Ordering::Relaxed)
                    .max(response.last_window_id);
                if let Err(error) = self.spool.drop_through(ack) {
                    log::warn!("cannot trim the spool after the final report: {error:#}");
                }
                log::info!("final report: {submitted} windows, cursor now {ack}");
            }
            Ok(Err(error)) => {
                // No retries: the process is leaving; the spool keeps them.
                log::warn!("final report failed ({error}); the spooled windows stay on disk");
            }
            Err(_) => {
                log::warn!(
                    "final report exceeded its {:?} budget; the spooled windows stay on disk",
                    self.cfg.shutdown_report_deadline
                );
            }
        }
    }
}

/// What the idle wait produced.
enum Wait {
    Shutdown,
    Heartbeat,
    /// The data-plane pump timer fired; nothing else has to happen.
    Pump,
    /// The reporter task ended (exit or panic); the loop restarts it.
    Reporter(ReporterOutcome),
    Notification(Option<Result<pb::ConfigNotification, ClientError>>),
}

/// Outcome of the reporter task's join handle.
type ReporterOutcome = Result<Result<(), AgentError>, tokio::task::JoinError>;

/// Awaits the reporter task, or stays pending while none is running.
async fn next_reporter_event(
    handle: &mut Option<tokio::task::JoinHandle<Result<(), AgentError>>>,
) -> ReporterOutcome {
    match handle {
        Some(handle) => (&mut *handle).await,
        None => std::future::pending().await,
    }
}

/// The reporting half of the state machine, running as its own task.
///
/// It owns nothing the data plane needs: only clones of the client, the spool
/// and the sleeper.  Single-flight comes from being the only task that calls
/// `ReportWindows`, so the loop can never have two batches in flight.
struct Reporter {
    client: Arc<dyn ControlClient>,
    spool: Arc<dyn Spool>,
    sleeper: Arc<dyn Sleeper>,
    jitter: bool,
    last_ack: Arc<AtomicU64>,
    stats: Arc<ReporterStats>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl Reporter {
    async fn run(mut self) -> Result<(), AgentError> {
        let schedule =
            backoff::Schedule::for_rpc(Rpc::ReportWindows).expect("ReportWindows has a schedule");
        let mut backoff = if self.jitter {
            Backoff::new(schedule)
        } else {
            Backoff::deterministic(schedule)
        };
        loop {
            if !self.wait_for_work().await {
                return Ok(());
            }
            let mut windows = match self
                .spool
                .oldest_batch(MAX_WINDOWS_PER_BATCH, MAX_BATCH_BYTES)
            {
                Ok(windows) => windows,
                Err(error) => {
                    log::error!("cannot read a batch from the spool: {error:#}");
                    continue;
                }
            };
            if windows.is_empty() {
                backoff.reset();
                continue;
            }
            // E8-2's byte budget normally keeps every window small, but a reused
            // spool or a lowered `--report-max-window-bytes` can still hand us a
            // window that no longer fits the message limit. Truncate it (keep
            // aggregates first, D2) rather than letting the whole batch fail
            // with `batch_too_large`.
            for window in &mut windows {
                if window.encoded_len() > MAX_BATCH_BYTES {
                    log::warn!(
                        "window {}: {} bytes exceeds the batch limit; truncating before send",
                        window.window_id,
                        window.encoded_len()
                    );
                    crate::report::fit_window(window, MAX_BATCH_BYTES);
                }
            }
            // The windows this round works through.  A `batch_too_large` reply
            // shrinks the batch; windows that are dead-lettered are removed from
            // the spool, and the next round simply re-reads it.
            let mut pending = windows;
            let mut attempts = 0u32;
            let mut internal = 0u32;
            let mut unknown = 0u32;
            let mut splits = 0u32;
            loop {
                let submitted = pending.len();
                let request = pb::ReportWindowsRequest {
                    windows: pending.clone(),
                };
                let result = self.client.report_windows(request).await;
                match classify_report_result(submitted, &result) {
                    ReportOutcome::Ok { .. } => {
                        let response = match &result {
                            Ok(response) => response,
                            // Unreachable by construction; never panic in the
                            // reporting task.
                            Err(_) => {
                                log::error!("classify_report_result disagrees with the response");
                                break;
                            }
                        };
                        let regressed = self.record(response);
                        backoff.reset();
                        // §5.5: a cursor that moved backwards means the control
                        // plane lost rows, so its per-window view is not
                        // trustworthy; only `GetCursor` may decide what to resend.
                        if regressed {
                            self.reconcile().await?;
                        }
                        break;
                    }
                    ReportOutcome::Inconsistent {
                        accounted,
                        submitted,
                    } => {
                        // §5.5: the accounting must add up.  A mismatch means the
                        // response cannot be trusted per window, so nothing is
                        // deleted and the authoritative cursor is fetched.
                        self.stats
                            .response_mismatch_total
                            .fetch_add(1, Ordering::Relaxed);
                        log::warn!(
                            "ReportWindows: submitted {submitted} windows, control plane accounted \
                             for {accounted}; nothing deleted, reconciling the cursor"
                        );
                        self.reconcile().await?;
                        if let Some(delay) = backoff.next_delay_with_retry_after(None)
                            && !self.sleep_or_shutdown(delay).await
                        {
                            return Ok(());
                        }
                        break;
                    }
                    ReportOutcome::Retryable {
                        internal: is_internal,
                    } => {
                        attempts += 1;
                        self.stats
                            .report_retries_total
                            .fetch_add(1, Ordering::Relaxed);
                        let error = result.as_ref().err();
                        let retry_after = error.and_then(|error| error.retry_after());
                        let message = error.map(ToString::to_string).unwrap_or_default();
                        if is_internal {
                            internal += 1;
                        }
                        log::warn!(
                            "ReportWindows failed ({message}); retrying (attempt {attempts})"
                        );
                        if is_internal && internal >= MAX_INTERNAL_ATTEMPTS {
                            // §6.2: `INTERNAL` is a server-side bug, the windows
                            // are still good.  They stay on the spool and a later
                            // round tries again; nothing is dead-lettered.
                            log::error!(
                                "ReportWindows failed with INTERNAL {internal} times; holding {} \
                                 window(s) on the spool",
                                pending.len()
                            );
                            if !self.sleep_or_shutdown(INTERNAL_HOLD_BACKOFF).await {
                                return Ok(());
                            }
                            backoff.reset();
                            break;
                        }
                        let Some(delay) = backoff.next_delay_with_retry_after(retry_after) else {
                            return Err(AgentError::RetriesExhausted {
                                rpc: Rpc::ReportWindows,
                                attempts,
                                message,
                            });
                        };
                        if !self.sleep_or_shutdown(delay).await {
                            return Ok(());
                        }
                    }
                    ReportOutcome::BatchTooLarge => {
                        // §6.2/§12.2: the control plane refused the batch size.
                        // Halve the window count first (then the encoded size)
                        // and resend; a single window that is still refused is
                        // malformed data, not a size problem.
                        self.stats
                            .report_retries_total
                            .fetch_add(1, Ordering::Relaxed);
                        splits += 1;
                        if splits > MAX_BATCH_SPLITS {
                            log::error!(
                                "ReportWindows kept refusing the batch as too large; \
                                 dead-lettering {} window(s)",
                                pending.len()
                            );
                            self.stats
                                .malformed_batches_total
                                .fetch_add(1, Ordering::Relaxed);
                            self.deadletter(&pending, false);
                            break;
                        }
                        match plan_batch_split(&pending, BATCH_SPLIT_BUDGET) {
                            BatchSplit::Prefix(keep) if keep < pending.len() => {
                                log::warn!(
                                    "ReportWindows refused {} window(s) as too large; retrying \
                                     with {keep}",
                                    pending.len()
                                );
                                pending.truncate(keep);
                            }
                            BatchSplit::Prefix(_) => {
                                log::error!(
                                    "ReportWindows refused a batch that already fits the local \
                                     budget; dead-lettering {} window(s) as malformed",
                                    pending.len()
                                );
                                self.stats
                                    .malformed_batches_total
                                    .fetch_add(1, Ordering::Relaxed);
                                self.deadletter(&pending, false);
                                break;
                            }
                            BatchSplit::WindowTooLarge { window_id } => {
                                if let Some(index) = pending
                                    .iter()
                                    .position(|window| window.window_id == window_id)
                                {
                                    let window = pending.remove(index);
                                    log::error!(
                                        "window {window_id} alone exceeds the batch budget; \
                                         dead-lettering it as malformed"
                                    );
                                    self.stats
                                        .malformed_batches_total
                                        .fetch_add(1, Ordering::Relaxed);
                                    self.deadletter(std::slice::from_ref(&window), false);
                                }
                                if pending.is_empty() {
                                    break;
                                }
                            }
                        }
                    }
                    ReportOutcome::Malformed => {
                        // §6.2/§12.2: the control plane will never accept these
                        // bytes; retrying forever would block the whole spool.
                        self.stats
                            .malformed_batches_total
                            .fetch_add(1, Ordering::Relaxed);
                        log::error!(
                            "ReportWindows refused the batch as report.malformed; \
                             dead-lettering {} window(s)",
                            pending.len()
                        );
                        self.deadletter(&pending, false);
                        break;
                    }
                    ReportOutcome::AuthFatal => {
                        // §12: a rejected credential cannot be retried.
                        let error = result.as_ref().err();
                        return Err(AgentError::Fatal {
                            code: error
                                .and_then(|error| error.code())
                                .unwrap_or(ServerErrorCode::AgentUnauthenticated),
                            message: error
                                .map(ToString::to_string)
                                .unwrap_or_else(|| "ReportWindows was rejected".to_string()),
                        });
                    }
                    ReportOutcome::Unknown => {
                        // §6.2: bounded retries, then the batch is considered
                        // undeliverable: dead-letter it and count the gaps.
                        attempts += 1;
                        unknown += 1;
                        self.stats
                            .report_retries_total
                            .fetch_add(1, Ordering::Relaxed);
                        let error = result.as_ref().err();
                        let retry_after = error.and_then(|error| error.retry_after());
                        let message = error.map(ToString::to_string).unwrap_or_default();
                        log::warn!(
                            "ReportWindows failed with an unrecognised error ({message}); \
                             retrying ({unknown}/{MAX_UNKNOWN_ATTEMPTS})"
                        );
                        if unknown >= MAX_UNKNOWN_ATTEMPTS {
                            log::error!(
                                "ReportWindows kept failing without a known code; \
                                 dead-lettering {} window(s)",
                                pending.len()
                            );
                            self.deadletter(&pending, true);
                            break;
                        }
                        if let Some(delay) = backoff.next_delay_with_retry_after(retry_after) {
                            if !self.sleep_or_shutdown(delay).await {
                                return Ok(());
                            }
                        } else {
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Waits for the next poll, or reports that shutdown was requested.
    ///
    /// The idle wait is a real timer: it must not burn CPU while the spool is
    /// empty, and it is not part of the retry schedule the contract pins down.
    async fn wait_for_work(&mut self) -> bool {
        if *self.shutdown.borrow() {
            return false;
        }
        tokio::select! {
            () = tokio::time::sleep(REPORTER_IDLE_POLL) => true,
            changed = self.shutdown.changed() => {
                let _ = changed;
                false
            }
        }
    }

    /// Applies a consistent `ReportWindows` response (§5.5): per-window
    /// rejections, the cursor and the counters.
    ///
    /// Returns `true` when the response cursor is *behind* the local one: a
    /// database rollback, which only `GetCursor` may confirm.  The spool is
    /// always trimmed to the response's cursor, never to the stale local one, so
    /// what the control plane lost is resent (idempotent) instead of dropped.
    fn record(&self, response: &pb::ReportWindowsResponse) -> bool {
        let local = self.last_ack.load(Ordering::Relaxed);
        for rejected in &response.rejected_windows {
            self.stats.rejected_total.fetch_add(1, Ordering::Relaxed);
            if rejected.error_code == REPORT_WINDOW_TOO_OLD {
                self.stats.too_old_total.fetch_add(1, Ordering::Relaxed);
            }
            log::warn!(
                "window {} rejected: {}",
                rejected.window_id,
                rejected.error_code
            );
            match self.spool.delete_window(rejected.window_id) {
                Ok(true) => {
                    self.stats.gap_windows_total.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false) => {}
                Err(error) => log::warn!(
                    "cannot delete rejected window {}: {error:#}",
                    rejected.window_id
                ),
            }
        }
        self.stats
            .accepted_total
            .fetch_add(u64::from(response.accepted), Ordering::Relaxed);
        self.stats
            .duplicates_total
            .fetch_add(u64::from(response.duplicates), Ordering::Relaxed);
        let cursor = response.last_window_id;
        let regressed = cursor < local;
        let ack = if regressed {
            log::warn!(
                "ReportWindows acknowledged cursor {cursor} behind the local {local}; \
                 reconciling instead of trusting it"
            );
            cursor
        } else {
            self.last_ack
                .fetch_max(cursor, Ordering::Relaxed)
                .max(cursor)
        };
        if let Err(error) = self.spool.drop_through(ack) {
            log::warn!("cannot trim the spool after an acknowledgement: {error:#}");
        }
        self.stats
            .batches_reported_total
            .fetch_add(1, Ordering::Relaxed);
        log::debug!(
            "reported windows ({} accepted, {} duplicates, {} rejected); cursor now {ack}",
            response.accepted,
            response.duplicates,
            response.rejected
        );
        regressed
    }

    /// §5.6/§6.4 #6: asks the control plane for the authoritative cursor after a
    /// response the reporter cannot trust.
    ///
    /// When `GetCursor` itself fails the local acknowledgement is kept: a
    /// question that goes unanswered must never throw spooled windows away.
    async fn reconcile(&mut self) -> Result<(), AgentError> {
        let schedule =
            backoff::Schedule::for_rpc(Rpc::GetCursor).expect("GetCursor has a schedule");
        let mut backoff = if self.jitter {
            Backoff::new(schedule)
        } else {
            Backoff::deterministic(schedule)
        };
        for attempt in 1..=MAX_CURSOR_RECONCILE_ATTEMPTS {
            let local_ack = self.last_ack.load(Ordering::Relaxed);
            let request = pb::GetCursorRequest {};
            match self.client.get_cursor(request).await {
                Ok(response) => {
                    match classify_cursor_response(&response, local_ack) {
                        CursorAction::Ignore => {
                            log::debug!("GetCursor has no cursor to apply (local {local_ack})");
                        }
                        CursorAction::Advance(cursor) => {
                            match reconcile_cursor(&*self.spool, local_ack, cursor) {
                                Ok(plan) => {
                                    if plan.rolled_back {
                                        log::warn!(
                                            "GetCursor moved the cursor back from {local_ack} to \
                                             {cursor}; what it lost is resent"
                                        );
                                    }
                                    // The server owns the cursor, including when it
                                    // moved backwards: the local value must not
                                    // shadow it.
                                    self.last_ack.store(cursor, Ordering::Relaxed);
                                    if plan.gap_windows > 0 {
                                        self.stats
                                            .gap_windows_total
                                            .fetch_add(plan.gap_windows, Ordering::Relaxed);
                                        log::warn!(
                                            "GetCursor is ahead of the spool; {} window(s) \
                                             counted as gaps",
                                            plan.gap_windows
                                        );
                                    }
                                    log::info!(
                                        "cursor reconciled to {cursor} ({} spooled window(s) \
                                         dropped)",
                                        plan.removed
                                    );
                                }
                                Err(error) => log::warn!(
                                    "cannot apply the reconciled cursor {cursor}: {error:#}"
                                ),
                            }
                        }
                    }
                    return Ok(());
                }
                Err(error) if error.is_fatal() => {
                    return Err(AgentError::Fatal {
                        code: error
                            .code()
                            .unwrap_or(ServerErrorCode::AgentUnauthenticated),
                        message: format!("GetCursor failed while reconciling: {error}"),
                    });
                }
                Err(error) if !error.retryable() => {
                    log::warn!("GetCursor failed ({error}); keeping the local cursor {local_ack}");
                    return Ok(());
                }
                Err(error) => {
                    let retry_after = error.retry_after();
                    if attempt == MAX_CURSOR_RECONCILE_ATTEMPTS {
                        log::warn!(
                            "GetCursor still failing ({error}); keeping the local cursor \
                             {local_ack}"
                        );
                        return Ok(());
                    }
                    let Some(delay) = backoff.next_delay_with_retry_after(retry_after) else {
                        log::warn!(
                            "GetCursor retries exhausted ({error}); keeping the local cursor \
                             {local_ack}"
                        );
                        return Ok(());
                    };
                    log::warn!("GetCursor failed ({error}); retrying in {delay:?}");
                    if !self.sleep_or_shutdown(delay).await {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Sleeps for `delay` unless shutdown was requested; `false` means "stop".
    async fn sleep_or_shutdown(&mut self, delay: Duration) -> bool {
        let sleep = self.sleeper.sleep(delay);
        tokio::pin!(sleep);
        tokio::select! {
            () = &mut sleep => true,
            changed = self.shutdown.changed() => {
                let _ = changed;
                false
            }
        }
    }

    /// Moves windows the control plane will never accept to `deadletter/`
    /// (§6.2).
    ///
    /// `count_gap` is set when the windows are lost for good and the control
    /// plane will never see them; per-window rejections count their own gap at
    /// the rejection instead.
    fn deadletter(&self, windows: &[pb::WindowReport], count_gap: bool) {
        let moved = deadletter_batch(&*self.spool, windows) as u64;
        self.stats
            .deadlettered_total
            .fetch_add(moved, Ordering::Relaxed);
        if count_gap {
            self.stats
                .gap_windows_total
                .fetch_add(moved, Ordering::Relaxed);
        }
        log::error!("dead-lettered {moved} of {} window(s)", windows.len());
    }
}

/// Runs `op` until it succeeds, mapping failures per §12 and sleeping per §2.6.
///
/// `x-retry-after-ms` wins over the local schedule when the server sends one
/// (§2.6's table is a default, the server's hint is knowledge).
async fn call_with_retry<S, F, Fut, T>(
    sleeper: &dyn Sleeper,
    rpc: Rpc,
    jitter: bool,
    mut op: F,
    shutdown: &mut Pin<&mut S>,
) -> Result<T, AgentError>
where
    S: Future<Output = ()>,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ClientError>>,
{
    let schedule = backoff::Schedule::for_rpc(rpc)
        .unwrap_or_else(|| backoff::Schedule::for_rpc(Rpc::Register).expect("Register has one"));
    let mut backoff = if jitter {
        Backoff::new(schedule)
    } else {
        Backoff::deterministic(schedule)
    };
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error) if error.is_fatal() => {
                return Err(AgentError::Fatal {
                    code: error
                        .code()
                        .unwrap_or(ServerErrorCode::AgentUnauthenticated),
                    message: error.to_string(),
                });
            }
            Err(error) if !error.retryable() => {
                return Err(AgentError::Rejected {
                    rpc,
                    message: error.to_string(),
                });
            }
            Err(error) => {
                let attempts = backoff.attempt() + 1;
                let Some(delay) = backoff.next_delay_with_retry_after(error.retry_after()) else {
                    return Err(AgentError::RetriesExhausted {
                        rpc,
                        attempts,
                        message: error.to_string(),
                    });
                };
                log::warn!("{} failed ({error}); retrying in {delay:?}", rpc.name());
                tokio::select! {
                    () = &mut *shutdown => return Err(AgentError::Shutdown),
                    () = sleeper.sleep(delay) => {}
                }
            }
        }
    }
}

/// Milliseconds elapsed since `started`, saturating at `u32::MAX`.
fn elapsed_ms(started: std::time::Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}
