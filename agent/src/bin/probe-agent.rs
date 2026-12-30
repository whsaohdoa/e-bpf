//! `probe-agent`: the production wiring of the control agent (S-C).
//!
//! One process, two halves that must not block each other: the data path
//! ([`probe::driver::Probe`] behind [`agent::driver::AttachedProbe`]) and the
//! control loop ([`agent::agent_loop::AgentLoop`]).  The loop owns the data
//! path, so attaching, applying and draining happen on one task; the only thing
//! the loop awaits is the network.
//!
//! Startup order matters and is the contract's (§8):
//!
//! 1. parse and validate the command line, read the PEM files;
//! 2. attach the data path with the command line's *bootstrap* configuration —
//!    it is not a control-plane configuration, so no ack is sent for it and
//!    `applied_version` stays 0;
//! 3. build the report sink (CSV or the control-plane queue) and the loop;
//! 4. run until SIGINT/SIGTERM: stop pulling configuration, flush the open
//!    windows, send the final bounded report;
//! 5. flush again (idempotent), print the summary, detach, exit 0.
//!
//! A control plane that is unreachable is *not* a reason to stop the data path:
//! the probe keeps forwarding and counting, and the loop retries with backoff
//! (fail-open, see `probe/README.md`'s temporary rule).

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agent::{
    agent_loop::{AgentConfig, AgentLoop},
    client::{
        ControlClient,
        tonic::{ClientConfig, TonicClient},
    },
    clock::ClockOffset,
    driver::AttachedProbe,
    epoch::{self, EpochInputs, EpochState, EpochStateMeta},
    pb,
    report::{
        MAX_BATCH_BYTES, MAX_SAMPLES_PER_WINDOW, MAX_WINDOW_WIRE_BYTES, ReportSink, WindowMeta,
    },
    spool::{
        DEFAULT_MAX_BYTES, DEFAULT_MAX_WINDOWS, DEFAULT_RESERVE_BYTES, DiskSpool, LegacyPolicy,
        MemorySpool, Overflow, Spool, SpoolConfig, SpoolIdentity, scan_max_epoch,
    },
};
use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use probe::{
    aggregate::{Clock, NANOS_PER_MS},
    driver::{ProbeOptions, wall_clock},
    sink::{AggSink, NullSampleSink, NullSink, SampleSink, Sink, SinkKind, TeeAggSink},
};
use probe_common::{ACTION_PASS, CONFIG_VERSION, ProbeConfig};
use sha2::{Digest, Sha256};

/// Accepted `--window-ms` range, the same one [`agent::config`] enforces for a
/// control-plane document: a bootstrap configuration outside it would be
/// replaced by the first document anyway, so rejecting it early is honest.
const MIN_WINDOW_MS: u64 = 1_000;
/// Upper bound of `--window-ms`, shared with [`agent::config`].
const MAX_WINDOW_MS: u64 = 60_000;

/// Source prefix the kernel masks with when the control plane has not spoken.
/// Train 0 keeps the CLI's /24 and /64 (see `probe --src-prefix-v4/-v6`).
const BOOTSTRAP_IPV4_PREFIX_LEN: u8 = 24;
/// IPv6 counterpart of [`BOOTSTRAP_IPV4_PREFIX_LEN`].
const BOOTSTRAP_IPV6_PREFIX_LEN: u8 = 64;

/// File the binary writes after a graceful stop, next to `--state-dir`.
const APPLIED_FILE: &str = "applied.json";

/// Total time the startup may spend asking the control plane for its cursor.
///
/// This probe only runs when the persisted epoch cannot answer (first start, or
/// a reboot); it is bounded so a dead control plane never delays the data path
/// by more than the epoch bootstrap budget.
const CURSOR_PROBE_BUDGET: Duration = Duration::from_secs(5);
/// Attempts of the cursor probe (each attempt is Register + GetCursor).
const CURSOR_PROBE_ATTEMPTS: usize = 2;
/// Pause between cursor probe attempts.
const CURSOR_PROBE_GAP: Duration = Duration::from_secs(1);

/// Command line.  Every flag also reads `PROBE_AGENT_<FLAG>` so a systemd unit
/// can keep secrets out of `ps`.
#[derive(Debug, Parser)]
#[command(
    name = "probe-agent",
    version,
    about = "Attaches the XDP probe and keeps it configured from a control plane"
)]
struct Opt {
    /// Network interface to attach the XDP program to.
    #[arg(long, env = "PROBE_AGENT_IFACE", value_name = "IFACE")]
    iface: String,

    /// Control-plane gRPC endpoint.
    #[arg(
        long,
        env = "PROBE_AGENT_CONTROL_ENDPOINT",
        default_value = "https://127.0.0.1:9090",
        value_name = "URL"
    )]
    control_endpoint: String,

    /// CA bundle (PEM) that signed the control plane's certificate.
    #[arg(long, env = "PROBE_AGENT_CA", value_name = "FILE")]
    ca: PathBuf,

    /// Client certificate (PEM); its CN is the agent id the control plane sees.
    #[arg(long, env = "PROBE_AGENT_CERT", value_name = "FILE")]
    cert: PathBuf,

    /// Private key (PEM) matching `--cert`.
    #[arg(long, env = "PROBE_AGENT_KEY", value_name = "FILE")]
    key: PathBuf,

    /// Stable machine identity; defaults to `/etc/machine-id`, then a hash of
    /// the hostname.
    #[arg(long, env = "PROBE_AGENT_MACHINE_ID", value_name = "ID")]
    machine_id: Option<String>,

    /// Directory holding `applied.json` (created on the first successful stop).
    #[arg(
        long,
        env = "PROBE_AGENT_STATE_DIR",
        default_value = "/var/lib/probe-agent",
        value_name = "DIR"
    )]
    state_dir: PathBuf,

    /// Write samples and aggregates as CSV into this directory instead of
    /// discarding the samples and reporting only aggregate windows.
    #[arg(long, env = "PROBE_AGENT_CSV_DIR", value_name = "DIR")]
    csv_dir: Option<PathBuf>,

    /// Bootstrap window width in milliseconds; the first control-plane document
    /// replaces it.
    #[arg(
        long,
        env = "PROBE_AGENT_WINDOW_MS",
        default_value_t = 10_000,
        value_name = "MS"
    )]
    window_ms: u64,

    /// Bootstrap grace period in milliseconds.
    #[arg(
        long,
        env = "PROBE_AGENT_GRACE_MS",
        default_value_t = 2_000,
        value_name = "MS"
    )]
    grace_ms: u64,

    /// How often the ring buffer is drained, in milliseconds.
    #[arg(
        long,
        env = "PROBE_AGENT_FLUSH_MS",
        default_value_t = 500,
        value_name = "MS"
    )]
    flush_ms: u64,

    /// How often the aggregate map is scanned, in milliseconds.
    #[arg(
        long,
        env = "PROBE_AGENT_SCAN_MS",
        default_value_t = 1_000,
        value_name = "MS"
    )]
    scan_ms: u64,

    /// Observe passed TCP/UDP flows at ingress.
    #[arg(long, env = "PROBE_AGENT_FLOW_TRACKING")]
    flow_tracking: bool,

    /// Report samples to the control plane (`on`) or only aggregate windows
    /// (`off`, which makes the pipeline skip sample conversion too).
    #[arg(
        long,
        env = "PROBE_AGENT_REPORT_SAMPLES",
        default_value_t = ReportSamples::On,
        value_enum,
        value_name = "on|off"
    )]
    report_samples: ReportSamples,

    /// Maximum samples per reported window; the first 1000 in block/`key_hash`
    /// order are sent and the window is marked `truncated` beyond that.
    #[arg(
        long,
        env = "PROBE_AGENT_MAX_SAMPLES_PER_WINDOW",
        default_value_t = MAX_SAMPLES_PER_WINDOW,
        value_name = "N"
    )]
    max_samples_per_window: usize,

    /// Maximum wire bytes of one reported window (aggregates first, then
    /// samples).  Must not exceed the 4 MiB batch limit.
    #[arg(
        long,
        env = "PROBE_AGENT_REPORT_MAX_WINDOW_BYTES",
        default_value_t = MAX_WINDOW_WIRE_BYTES,
        value_name = "BYTES"
    )]
    report_max_window_bytes: usize,

    /// Where closed windows are spooled: `disk` survives restarts (the default),
    /// `memory` is only for tests and demos.
    #[arg(
        long,
        env = "PROBE_AGENT_SPOOL",
        default_value_t = SpoolKind::Disk,
        value_enum,
        value_name = "disk|memory"
    )]
    spool: SpoolKind,

    /// Spool directory; defaults to `<state-dir>/spool`.
    #[arg(long, env = "PROBE_AGENT_SPOOL_DIR", value_name = "DIR")]
    spool_dir: Option<PathBuf>,

    /// Upper bound of the spool's total size.
    #[arg(
        long,
        env = "PROBE_AGENT_SPOOL_MAX_BYTES",
        default_value_t = DEFAULT_MAX_BYTES,
        value_name = "BYTES"
    )]
    spool_max_bytes: u64,

    /// Upper bound of the number of spooled windows.
    #[arg(
        long,
        env = "PROBE_AGENT_SPOOL_MAX_WINDOWS",
        default_value_t = DEFAULT_MAX_WINDOWS,
        value_name = "N"
    )]
    spool_max_windows: usize,

    /// Room the spool keeps free for tombstones even when it is otherwise full.
    #[arg(
        long,
        env = "PROBE_AGENT_SPOOL_RESERVE_BYTES",
        default_value_t = DEFAULT_RESERVE_BYTES,
        value_name = "BYTES"
    )]
    spool_reserve_bytes: u64,

    /// What to do when the spool is full: `drop-newest` degrades the new window
    /// to a tombstone (the default); `drop-oldest` deletes the oldest
    /// unreported window and is an explicit opt-in.
    #[arg(
        long,
        env = "PROBE_AGENT_SPOOL_OVERFLOW",
        default_value_t = SpoolOverflow::DropNewest,
        value_enum,
        value_name = "drop-newest|drop-oldest"
    )]
    spool_overflow: SpoolOverflow,

    /// What to do with spool windows written before E8-4 (their header carries
    /// no boot epoch).  `claim` delivers them unchanged at startup (default);
    /// `quarantine` moves them to `<spool-dir>/quarantine/` instead.
    #[arg(
        long,
        env = "PROBE_AGENT_SPOOL_LEGACY",
        default_value_t = SpoolLegacy::Claim,
        value_enum,
        value_name = "claim|quarantine"
    )]
    spool_legacy: SpoolLegacy,
}

/// `--spool`: which backing store the sink commits to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SpoolKind {
    /// Bounded, crash-safe directory (default).
    Disk,
    /// In-process map; windows do not survive a restart.
    Memory,
}

/// `--spool-overflow`: what to sacrifice when the spool is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SpoolOverflow {
    /// Degrade the new window to a tombstone (default, D5).
    #[value(name = "drop-newest")]
    DropNewest,
    /// Delete the oldest unreported window (explicit opt-in only).
    #[value(name = "drop-oldest")]
    DropOldest,
}

/// `--report-samples`: whether the sample port is forwarded (§4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReportSamples {
    /// Forward samples to the control plane (default).
    On,
    /// Report aggregate windows only.
    Off,
}

impl ReportSamples {
    fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

/// `--spool-legacy`: what to do with windows written before E8-4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SpoolLegacy {
    /// Deliver windows written before E8-4 unchanged (default).
    Claim,
    /// Move windows written before E8-4 to `<spool-dir>/quarantine/`.
    Quarantine,
}

impl SpoolLegacy {
    fn policy(self) -> LegacyPolicy {
        match self {
            Self::Claim => LegacyPolicy::Claim,
            Self::Quarantine => LegacyPolicy::Quarantine,
        }
    }
}

/// The validated command line: paths turned into bytes, defaults resolved.
struct Settings {
    iface: String,
    flow_tracking: bool,
    endpoint: String,
    ca_pem: Vec<u8>,
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
    machine_id: String,
    state_dir: PathBuf,
    csv_dir: Option<PathBuf>,
    window_ns: u64,
    grace_ns: u64,
    flush_ms: u64,
    scan_ms: u64,
    report_samples: bool,
    max_samples_per_window: usize,
    report_max_window_bytes: usize,
    spool: SpoolKind,
    spool_dir: PathBuf,
    spool_max_bytes: u64,
    spool_max_windows: usize,
    spool_reserve_bytes: u64,
    spool_overflow: SpoolOverflow,
    spool_legacy: LegacyPolicy,
}

impl Opt {
    /// Turns flags into [`Settings`], naming every rejected value.
    ///
    /// All checks run *before* the first privileged operation, so a typo never
    /// leaves an XDP program attached.
    fn validate(self) -> Result<Settings> {
        if !(MIN_WINDOW_MS..=MAX_WINDOW_MS).contains(&self.window_ms) {
            bail!(
                "--window-ms must be between {MIN_WINDOW_MS} and {MAX_WINDOW_MS}, got {}",
                self.window_ms
            );
        }
        if self.grace_ms > self.window_ms {
            bail!(
                "--grace-ms ({}) must not exceed --window-ms ({})",
                self.grace_ms,
                self.window_ms
            );
        }
        if self.flush_ms == 0 {
            bail!("--flush-ms must be greater than zero");
        }
        if self.scan_ms == 0 {
            bail!("--scan-ms must be greater than zero");
        }
        if self.max_samples_per_window == 0 {
            bail!("--max-samples-per-window must be greater than zero");
        }
        if self.report_max_window_bytes == 0 {
            bail!("--report-max-window-bytes must be greater than zero");
        }
        if self.report_max_window_bytes > MAX_BATCH_BYTES {
            bail!(
                "--report-max-window-bytes ({}) must not exceed the batch limit ({MAX_BATCH_BYTES})",
                self.report_max_window_bytes
            );
        }
        if self.spool_max_bytes == 0 {
            bail!("--spool-max-bytes must be greater than zero");
        }
        if self.spool_max_windows == 0 {
            bail!("--spool-max-windows must be greater than zero");
        }
        if self.spool_reserve_bytes >= self.spool_max_bytes {
            bail!(
                "--spool-reserve-bytes ({}) must be smaller than --spool-max-bytes ({})",
                self.spool_reserve_bytes,
                self.spool_max_bytes
            );
        }
        if self.iface.trim().is_empty() {
            bail!("--iface must not be empty");
        }

        // Reading the PEM files here keeps transport errors out of the client:
        // a missing certificate must fail with its path, before Register.
        let ca_pem = read_pem(&self.ca, "CA bundle")?;
        let cert_pem = read_pem(&self.cert, "client certificate")?;
        let key_pem = read_pem(&self.key, "client private key")?;
        // The state directory anchors both `--state-dir` file and the default
        // spool location; resolve it once so the struct literal can move it.
        let state_dir = self.state_dir;
        let spool_dir = self.spool_dir.unwrap_or_else(|| state_dir.join("spool"));

        Ok(Settings {
            iface: self.iface,
            flow_tracking: self.flow_tracking,
            endpoint: self.control_endpoint,
            ca_pem,
            cert_pem,
            key_pem,
            machine_id: resolve_machine_id(self.machine_id)?,
            state_dir,
            csv_dir: self.csv_dir,
            window_ns: self.window_ms * NANOS_PER_MS,
            grace_ns: self.grace_ms * NANOS_PER_MS,
            flush_ms: self.flush_ms,
            scan_ms: self.scan_ms,
            report_samples: self.report_samples.is_on(),
            max_samples_per_window: self.max_samples_per_window,
            report_max_window_bytes: self.report_max_window_bytes,
            spool: self.spool,
            spool_dir,
            spool_max_bytes: self.spool_max_bytes,
            spool_max_windows: self.spool_max_windows,
            spool_reserve_bytes: self.spool_reserve_bytes,
            spool_overflow: self.spool_overflow,
            spool_legacy: self.spool_legacy.policy(),
        })
    }
}

impl Settings {
    /// Options for [`probe::driver::Probe`]; the CSV paths are only dereferenced
    /// when the CSV sinks are actually built.
    fn probe_options(&self, clock: Clock) -> ProbeOptions {
        let (out, agg_out) = match &self.csv_dir {
            Some(dir) => (dir.join("packets.csv"), dir.join("aggregates.csv")),
            // Unused by `NullSink`/`ReportSink`; left empty on purpose so a
            // future bug cannot silently write outside `--csv-dir`.
            None => (PathBuf::new(), PathBuf::new()),
        };
        ProbeOptions {
            iface: self.iface.clone(),
            flow_tracking: self.flow_tracking,
            sink: SinkKind::Csv,
            out,
            agg_out,
            append: true,
            flush_ms: self.flush_ms,
            scan_ms: self.scan_ms,
            clock: Some(clock),
        }
    }

    /// The bootstrap configuration for the kernel.
    ///
    /// This is *not* a control-plane document: nothing acks it and
    /// `applied_version` stays 0.  It exists so the probe forwards traffic while
    /// the loop waits for its first `GetConfig` — dropping packets because the
    /// control plane is down would be a fail-closed behaviour Train 0 does not
    /// have.
    fn bootstrap_config(&self) -> ProbeConfig {
        ProbeConfig {
            version: CONFIG_VERSION,
            config_generation: 0,
            window_ns: self.window_ns,
            grace_ns: self.grace_ns,
            ipv4_prefix_len: BOOTSTRAP_IPV4_PREFIX_LEN,
            ipv6_prefix_len: BOOTSTRAP_IPV6_PREFIX_LEN,
            default_action: ACTION_PASS,
            ..ProbeConfig::default()
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Parse first so `--help` and `--version` exit 0 (and a bad flag exits 2)
    // without touching the logger or any privileged subsystem.
    let opt = Opt::parse();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    match run(opt).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("probe-agent: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(opt: Opt) -> Result<()> {
    let settings = opt.validate()?;
    let config = settings.bootstrap_config();

    // One wall clock for both the CSV sinks and the session: the sample and
    // aggregate files must agree on what "now" was.
    let clock = wall_clock()?;
    // The report sink speaks the control plane's timestamps (unix nanos).
    let report_clock = ClockOffset::sample().context("sample the clock offset for reports")?;

    // `boot_id` names this process; Register sends it so the control plane can
    // tell sessions apart.  The spool is keyed by the *boot epoch* instead
    // (§6.4 #2, E8-4), which is persisted before anything can be written.
    let agent_config = AgentConfig::new(settings.machine_id.clone(), env!("CARGO_PKG_VERSION"));
    let boot = bootstrap_epoch(&settings, &agent_config).await?;
    log::info!(
        "boot epoch {} (os boot id {}); register boot id {} is per-process only",
        boot.epoch,
        boot.os_boot_id.as_deref().unwrap_or("<unreadable>"),
        agent_config.boot_id
    );
    let spool = open_spool(&settings, &boot)?;

    let options = settings.probe_options(clock);
    let (sink, agg_sink, sample_sink, window_meta) = build_sinks(
        &settings,
        &options,
        &report_clock,
        clock,
        spool.clone(),
        boot.epoch,
    )?;

    log::info!(
        "attaching the XDP program to '{}' with the bootstrap configuration \
         (window_ns={} grace_ns={}); the control plane replaces it on the first GetConfig",
        settings.iface,
        settings.window_ns,
        settings.grace_ns
    );
    let attached = AttachedProbe::attach(&options, config, sink, agg_sink, sample_sink).map_err(
        |failure| {
            anyhow!(
                "attach the data path failed ({}): {}",
                failure.code.as_str(),
                failure.detail
            )
        },
    )?;

    // The previous run's record is informative only: seeding the version from
    // it would let a stale configuration skip the first `GetConfig` (and leave
    // the bootstrap configuration installed while claiming otherwise).
    log_previous_applied(&settings.state_dir);

    let client = TonicClient::connect(&ClientConfig::new(
        settings.endpoint.clone(),
        settings.ca_pem.clone(),
        settings.cert_pem.clone(),
        settings.key_pem.clone(),
    ))?;
    let mut agent = AgentLoop::new(client, attached, agent_config)
        .with_spool(spool)
        .with_clock(report_clock)
        .with_window_meta(window_meta);

    let result = agent.run(shutdown_signal()).await;
    // The loop shut the data plane down itself before its final report, so the
    // exit summary is already available and nothing else may write windows.
    if let Some(summary) = agent.exit_summary() {
        log::info!("{}", summary.stats_line());
    }
    let applied_version = agent.applied_version();
    let applied_sha256 = agent.applied_sha256().to_vec();
    let mut attached = agent.into_apply();

    // Persist what the control plane last accepted, but only after a graceful
    // stop: a crashing process has no business claiming a version, and a
    // rejected document never reaches this point.
    if result.is_ok() && applied_version > 0 {
        match <[u8; 32]>::try_from(applied_sha256.as_slice()) {
            Ok(sha256) => {
                attached.record_applied(applied_version, sha256);
                if let Err(error) = write_applied(
                    &settings.state_dir,
                    applied_version,
                    attached.applied_sha256(),
                ) {
                    // A read-only state directory must not fail the agent: the
                    // data path is already flushed and reported.
                    log::warn!("cannot record the applied configuration: {error:#}");
                }
            }
            Err(_) => log::warn!(
                "the loop reported a {}-byte config digest; not writing {APPLIED_FILE}",
                applied_sha256.len()
            ),
        }
    } else if result.is_ok() {
        log::info!("no control-plane configuration was applied; {APPLIED_FILE} left untouched");
    }

    attached.into_probe().detach();

    result.map_err(|error| anyhow!("agent loop stopped: {error}"))
}

/// The packet sink, the aggregate sink, the report-sample sink and the
/// window-metadata handle shared with the agent loop (§4.2).
type Sinks = (
    Box<dyn Sink + Send>,
    Box<dyn AggSink + Send>,
    Box<dyn SampleSink + Send>,
    WindowMeta,
);

/// Builds the sinks that feed the spool-draining reporter.
///
/// The report sink is always built: without `--csv-dir` it is the aggregate
/// sink, with `--csv-dir` the CSV aggregate writer and the report sink both
/// receive every window (a [`TeeAggSink`]).  The report sink also receives the
/// samples through the sample port (§5.5, D9) unless `--report-samples=off`,
/// which plugs [`NullSampleSink`] so the pipeline skips the conversion work and
/// the windows are reported as aggregates only.
fn build_sinks(
    settings: &Settings,
    options: &ProbeOptions,
    report_clock: &ClockOffset,
    clock: Clock,
    spool: Arc<dyn Spool>,
    epoch: u64,
) -> Result<Sinks> {
    // Version 0 = no configuration published by the control plane yet; the loop
    // updates this handle after every successful apply.  The prefix lengths are
    // the bootstrap values actually written to the data path, never placeholders.
    let window_meta = WindowMeta::new(0, &settings.bootstrap_config());
    let report = ReportSink::new(*report_clock, settings.window_ns, spool)
        .with_limits(
            settings.max_samples_per_window,
            settings.report_max_window_bytes,
        )
        .expect_samples(settings.report_samples)
        .with_epoch(epoch)
        .with_window_meta(window_meta.clone());
    let samples: Box<dyn SampleSink + Send> = if settings.report_samples {
        Box::new(report.clone())
    } else {
        Box::new(NullSampleSink)
    };
    let sample_mode = if settings.report_samples {
        "with samples"
    } else {
        "aggregates only"
    };
    match &settings.csv_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create the CSV directory {}", dir.display()))?;
            let sink = options.create_sink()?;
            let agg_sink = options.create_agg_sink(settings.bootstrap_config(), clock)?;
            log::info!(
                "writing samples to {} and aggregates to {}, and reporting windows ({sample_mode}) to '{}'",
                options.out.display(),
                options.agg_out.display(),
                settings.endpoint
            );
            Ok((
                sink,
                Box::new(TeeAggSink::new(vec![agg_sink, Box::new(report)])),
                samples,
                window_meta,
            ))
        }
        None => {
            log::info!(
                "reporting windows ({sample_mode}) to '{}'",
                settings.endpoint
            );
            Ok((Box::new(NullSink), Box::new(report), samples, window_meta))
        }
    }
}

/// Opens the spool the data plane commits to.
///
/// A `disk` spool that cannot be created, found writable or scanned is a hard
/// error (§6.3 #8): silently degrading to memory would make the agent claim
/// durability it does not have.
fn open_spool(settings: &Settings, boot: &BootEpoch) -> Result<Arc<dyn Spool>> {
    match settings.spool {
        SpoolKind::Memory => {
            log::warn!("using the in-memory spool: windows do not survive a restart");
            Ok(MemorySpool::shared())
        }
        SpoolKind::Disk => {
            let config = SpoolConfig {
                dir: settings.spool_dir.clone(),
                max_bytes: settings.spool_max_bytes,
                max_windows: settings.spool_max_windows,
                reserve_bytes: settings.spool_reserve_bytes,
                overflow: match settings.spool_overflow {
                    SpoolOverflow::DropNewest => Overflow::DropNewest,
                    SpoolOverflow::DropOldest => Overflow::DropOldest,
                },
                legacy: settings.spool_legacy,
            };
            let identity = SpoolIdentity::new(boot.os_boot_id.as_deref(), boot.epoch);
            let spool = DiskSpool::open(config, identity).with_context(|| {
                format!("open the window spool at {}", settings.spool_dir.display())
            })?;
            let stats = spool.stats();
            log::info!(
                "spool at {}: {} window(s), {} byte(s), {} sample file(s), oldest window {:?}",
                settings.spool_dir.display(),
                stats.windows,
                stats.bytes,
                stats.sample_files,
                stats.oldest_window_id
            );
            Ok(Arc::new(spool))
        }
    }
}

/// The boot epoch this run writes windows under, plus the OS boot id it was
/// resolved from (kept so the spool can compute its boot hash).
struct BootEpoch {
    os_boot_id: Option<String>,
    epoch: u64,
}

/// Resolves and persists the boot epoch before the data path is attached
/// (E8-4 §4.3).
///
/// Order matters and is fail-closed:
///
/// 1. read the OS boot id and the persisted `epoch.json`; an unreadable value
///    (`0`, out of range) is an error, not a reason to guess;
/// 2. read the highest epoch present in the spool headers;
/// 3. ask the control plane for its cursor only when the local state cannot
///    answer (first start, or the host rebooted), bounded in time and treated
///    as "offline" on failure;
/// 4. resolve the epoch; with no hint at all the agent refuses to start rather
///    than invent an epoch that would merge two boots;
/// 5. persist it atomically before the spool is opened.
async fn bootstrap_epoch(settings: &Settings, cfg: &AgentConfig) -> Result<BootEpoch> {
    let os_boot_id = epoch::read_os_boot_id();
    let state = epoch::read_epoch_state(&settings.state_dir);
    if let Some(state) = state.as_ref() {
        epoch::validate_epoch_state(state).map_err(|message| anyhow!("{message}"))?;
    }
    let reuses_state =
        epoch::reuses_state(state.as_ref(), os_boot_id.as_deref(), &settings.machine_id);
    if reuses_state {
        log::info!(
            "resuming boot epoch {} from {}",
            state.as_ref().map(|state| state.epoch).unwrap_or_default(),
            settings.state_dir.join(epoch::EPOCH_STATE_FILE).display()
        );
    }
    let cursor = if reuses_state {
        None
    } else {
        probe_cursor(settings, cfg).await
    };
    let spool_max_epoch = scan_max_epoch(&settings.spool_dir).with_context(|| {
        format!(
            "read the boot epochs of the spool at {}",
            settings.spool_dir.display()
        )
    })?;
    let epoch = epoch::resolve_epoch(&EpochInputs {
        state: state.as_ref(),
        current_os_boot_id: os_boot_id.as_deref(),
        machine_id: &settings.machine_id,
        cursor,
        spool_max_epoch,
    })
    .map_err(|error| anyhow!("{error}"))?;

    let state_file = settings.state_dir.join(epoch::EPOCH_STATE_FILE);
    let new_state = EpochState::new(
        EpochStateMeta {
            machine_id: &settings.machine_id,
            os_boot_id: os_boot_id.as_deref(),
        },
        epoch,
    );
    epoch::write_epoch_state(&settings.state_dir, &new_state)
        .with_context(|| format!("persist the boot epoch to {}", state_file.display()))?;
    log::info!("boot epoch {epoch} persisted to {}", state_file.display());
    Ok(BootEpoch { os_boot_id, epoch })
}

/// Asks the control plane for its cursor during the epoch bootstrap.
///
/// Returns `None` when the control plane cannot be reached within the budget:
/// the caller then resolves the epoch from local hints only, and an agent with
/// no local hint and no network fails closed (which is the point of D9).
async fn probe_cursor(settings: &Settings, cfg: &AgentConfig) -> Option<u64> {
    let deadline = tokio::time::Instant::now() + CURSOR_PROBE_BUDGET;
    for attempt in 1..=CURSOR_PROBE_ATTEMPTS {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        match tokio::time::timeout_at(deadline, probe_cursor_once(settings, cfg)).await {
            Ok(Ok(cursor)) => {
                log::info!("control plane reachable; it last acknowledged window {cursor}");
                return Some(cursor);
            }
            Ok(Err(error)) => {
                log::warn!("cursor probe attempt {attempt} failed: {error}");
            }
            Err(_) => {
                log::warn!(
                    "cursor probe exceeded its {:?} budget; treating the control plane as offline",
                    CURSOR_PROBE_BUDGET
                );
                break;
            }
        }
        if attempt < CURSOR_PROBE_ATTEMPTS {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(remaining.min(CURSOR_PROBE_GAP)).await;
        }
    }
    log::warn!(
        "control plane unreachable during the boot epoch bootstrap; \
         resolving the epoch from local state only"
    );
    None
}

/// One Register + GetCursor round trip of the epoch bootstrap.
///
/// The registration is idempotent (§5.1); `boot_id` is the same per-process
/// random value the loop will send, and is informational only.
async fn probe_cursor_once(settings: &Settings, cfg: &AgentConfig) -> Result<u64, String> {
    let client = TonicClient::connect(&ClientConfig::new(
        settings.endpoint.clone(),
        settings.ca_pem.clone(),
        settings.cert_pem.clone(),
        settings.key_pem.clone(),
    ))
    .map_err(|error| format!("connect {error}"))?;
    let response = client
        .register(pb::RegisterRequest {
            machine_id: cfg.machine_id.clone(),
            agent_version: cfg.agent_version.clone(),
            boot_id: cfg.boot_id.clone(),
            capabilities: Some(cfg.capabilities.clone()),
        })
        .await
        .map_err(|error| format!("register {error}"))?;
    if response.status == pb::AgentStatus::Revoked as i32 {
        return Err(format!("agent {} is revoked", response.agent_id));
    }
    let cursor = client
        .get_cursor(pb::GetCursorRequest {})
        .await
        .map_err(|error| format!("get cursor {error}"))?;
    Ok(cursor.last_window_id.unwrap_or(0))
}

/// Waits for SIGINT or SIGTERM and logs which one arrived.
///
/// A failed handler installation must not stop the agent: falling back to
/// SIGINT keeps the graceful path available, and the failure is logged.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => log::info!("received SIGINT, stopping"),
                    _ = sigterm.recv() => log::info!("received SIGTERM, stopping"),
                }
            }
            Err(error) => {
                log::warn!(
                    "cannot install the SIGTERM handler ({error}); only SIGINT stops this agent"
                );
                let _ = tokio::signal::ctrl_c().await;
                log::info!("received SIGINT, stopping");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        log::info!("received a shutdown signal, stopping");
    }
}

/// Reads a PEM file, naming the file and its role when that fails.
fn read_pem(path: &Path, role: &str) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("read the {role} from {}", path.display()))
}

/// `--machine-id`, else `/etc/machine-id`, else a hash of the hostname.
fn resolve_machine_id(explicit: Option<String>) -> Result<String> {
    if let Some(id) = explicit {
        let id = id.trim().to_owned();
        if id.is_empty() {
            bail!("--machine-id must not be empty");
        }
        if id.len() > 128 {
            bail!("--machine-id must be at most 128 characters");
        }
        return Ok(id);
    }

    if let Ok(text) = std::fs::read_to_string("/etc/machine-id") {
        let id = text.trim();
        if !id.is_empty() {
            return Ok(id.to_owned());
        }
    }

    // No machine-id (containers, mostly): hash the hostname so two hosts sharing
    // a hostname collide knowingly instead of the agent id being empty.
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|text| text.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown-host".to_owned());
    let digest = Sha256::digest(hostname.as_bytes());
    Ok(format!("host-{}", hex(&digest[..8])))
}

/// Logs the last recorded applied configuration, if any.  Informative only.
fn log_previous_applied(state_dir: &Path) {
    let path = state_dir.join(APPLIED_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => log::info!("previous {}: {}", path.display(), text.trim()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            log::info!(
                "no {} yet; starting without an applied configuration",
                path.display()
            );
        }
        Err(error) => log::warn!("cannot read {}: {error}", path.display()),
    }
}

/// Atomically replaces `applied.json` with the version and digest to remember.
fn write_applied(state_dir: &Path, version: u64, sha256: [u8; 32]) -> Result<()> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("create the state directory {}", state_dir.display()))?;
    let path = state_dir.join(APPLIED_FILE);
    let temporary = state_dir.join(format!("{APPLIED_FILE}.tmp"));
    let document = serde_json::json!({
        "version": version,
        "sha256": hex(&sha256),
        "agent_version": env!("CARGO_PKG_VERSION"),
        "written_at_unix_s": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    let bytes = serde_json::to_vec_pretty(&document)?;
    std::fs::write(&temporary, bytes).with_context(|| format!("write {}", temporary.display()))?;
    std::fs::rename(&temporary, &path)
        .with_context(|| format!("replace {} with the new state", path.display()))?;
    log::info!("recorded the applied configuration in {}", path.display());
    Ok(())
}

/// Lowercase hex, for digests in log lines and `applied.json`.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
