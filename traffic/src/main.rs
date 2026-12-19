#![forbid(unsafe_code)]

use std::{
    env::{self, VarError},
    fs,
    io::{self, BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    thread,
};

use clap::{Args, Parser, Subcommand};
use traffic::{
    pcap::{self, Pace, Speed},
    plan::Sequence,
    replay::{Config as ReplayConfig, DryRunClock, DryRunSender, Outcome, PreloadSource, replay},
    scenario::{self, MAX_RATE, MAX_THREADS, Prefix, Scenario},
    schedule::Clock,
    send::Sender,
};

#[derive(Parser)]
#[command(version, about = "Local traffic development tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Serve the local experiment console on IPv4 loopback.
    Console(ConsoleOptions),
    #[command(hide = true)]
    ConsoleRelay {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1024..))]
        port: u16,
    },
    #[command(hide = true)]
    ConsoleSender,
    /// Compare a deterministic plan with a finished probe aggregates.csv.
    Verify {
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        csv: String,
        #[arg(long)]
        iface: Option<String>,
        #[arg(long,default_value_t=10000,value_parser=clap::value_parser!(u64).range(1..))]
        window_ms: u64,
        /// Expected first window boundary (Unix ms).
        #[arg(long)]
        start_ms: Option<u64>,
        /// Include windows starting at or after this boundary.
        #[arg(long)]
        from_ms: Option<u64>,
        /// Exclude windows starting at or after this boundary.
        #[arg(long)]
        to_ms: Option<u64>,
        /// Disable the one-window tolerance.
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        ignore_action: bool,
        /// Require the same action and rule for every expected key.
        #[arg(long,conflicts_with="ignore_action",value_name="pass:0|block:N",value_parser=action)]
        assert_action: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send to paired loopback receivers, or preview any offline profile.
    Send {
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        dry_run: bool,
        /// Read pause, resume, rate N and stop from stdin. EOF stops the run.
        #[arg(long, conflicts_with = "dry_run")]
        control_stdin: bool,
        #[arg(long, conflicts_with = "dry_run")]
        no_fail_fast: bool,
        /// Send raw Ethernet frames with AF_PACKET/sendmmsg (needs CAP_NET_RAW).
        #[arg(long, conflicts_with = "dry_run", requires = "iface")]
        raw: bool,
        /// Interface used by --raw.
        #[arg(long, requires = "raw")]
        iface: Option<String>,
        /// Stop on the first send failure (default).
        #[arg(long, conflicts_with_all=["no_fail_fast","dry_run"])]
        fail_fast: bool,
        #[arg(long,default_value="ndjson",value_parser=["ndjson"])]
        stats: String,
    },
    /// Replay a classic pcap file (EN10MB) at its original pace or a fixed rate.
    Replay {
        /// Classic pcap file to replay (µs or ns timestamps, either byte order).
        pcap: String,
        /// Scale original inter-frame intervals by 1 / X (X > 1 is faster; default 1).
        #[arg(long, conflicts_with = "rate", value_name = "X", value_parser = parse_speed)]
        speed: Option<String>,
        /// Ignore original timestamps and schedule uniformly at N pps.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=MAX_RATE))]
        rate: Option<u64>,
        /// Replay-time budget in seconds (default: replay the file once).
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        secs: Option<u64>,
        /// Stop after this many frames were handed to the sender.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        count: Option<u64>,
        /// Restart at the first record at EOF; requires --secs or --count.
        #[arg(long = "loop")]
        loop_forever: bool,
        /// Send non-IP frames raw instead of skipping and counting them.
        #[arg(long)]
        send_non_ip: bool,
        /// Load every record into memory first (bounded by --preload-max-bytes).
        #[arg(long)]
        preload: bool,
        /// Maximum stream bytes a preloaded pcap may occupy.
        #[arg(long, default_value_t = pcap::DEFAULT_PRELOAD_MAX_BYTES,
              value_parser = clap::value_parser!(u64).range(1..))]
        preload_max_bytes: u64,
        /// Parse and pace on a virtual clock, write stats, and open no socket.
        #[arg(long)]
        dry_run: bool,
        /// Interface used by raw AF_PACKET replay (needs CAP_NET_RAW).
        #[arg(long)]
        iface: Option<String>,
        #[arg(long,default_value="ndjson",value_parser=["ndjson"])]
        stats: String,
    },
    /// Serve a local read-only watch dashboard for an NDJSON state stream.
    ///
    /// Binds only IPv4 loopback; read endpoints need a viewer or operator
    /// token. The dashboard has no write or control endpoints.
    Watch {
        #[command(flatten)]
        options: WatchOptions,
    },
}
#[derive(Args)]
struct ConsoleOptions {
    #[arg(long, default_value = "127.0.0.1:0")]
    listen: String,
    #[arg(long)]
    workspace: PathBuf,
    #[arg(long)]
    scenario_dir: Option<PathBuf>,
    #[arg(long)]
    viewer_token_file: Option<String>,
    #[arg(long)]
    operator_token_file: Option<String>,
}
#[derive(Args)]
struct WatchOptions {
    /// NDJSON state input: a file path, or '-' to read stdin.
    #[arg(long, visible_alias = "from")]
    state: String,
    /// IPv4 loopback address; port 0 picks a free port.
    #[arg(long, default_value = "127.0.0.1:0")]
    listen: String,
    /// Viewer token value (or TRAFFIC_WATCH_TOKEN). Prefer --viewer-token-file.
    #[arg(long, visible_alias = "viewer-token", conflicts_with = "token_file")]
    token: Option<String>,
    /// File containing the viewer token, trimmed; '-' reads one line of stdin.
    #[arg(long, visible_alias = "viewer-token-file", conflicts_with = "token")]
    token_file: Option<String>,
    /// Operator token value (or TRAFFIC_WATCH_OPERATOR_TOKEN); read-only for now.
    #[arg(long, conflicts_with = "operator_token_file")]
    operator_token: Option<String>,
    /// File containing the operator token, trimmed; '-' reads one line of stdin.
    #[arg(long, conflicts_with = "operator_token")]
    operator_token_file: Option<String>,
}
#[derive(Args)]
struct Input {
    #[arg(long)]
    scenario: String,
    #[arg(long,alias="rate",value_parser=clap::value_parser!(u64).range(1..=MAX_RATE))]
    pps: Option<u64>,
    #[arg(long)]
    seed: Option<u64>,
    /// Active seconds, default 1 or enough time for --count.
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..=3600))]
    secs: Option<u64>,
    /// Sender threads (raw only; defaults to the scenario's threads).
    #[arg(long,value_parser=clap::value_parser!(u16).range(1..=i64::from(MAX_THREADS)))]
    threads: Option<u16>,
    /// Limit the number of attempted packets, within the time budget.
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    count: Option<u64>,
    #[arg(long,default_value_t=24,value_parser=clap::value_parser!(u8).range(0..=32))]
    src_prefix_v4: u8,
    #[arg(long,default_value_t=64,value_parser=clap::value_parser!(u8).range(0..=128))]
    src_prefix_v6: u8,
    #[arg(long,default_value_t=true,action=clap::ArgAction::Set)]
    strict_labels: bool,
}
impl Input {
    fn duration(&self, rate: u64) -> u64 {
        self.secs
            .unwrap_or_else(|| self.count.map_or(1, |n| n.div_ceil(rate)).min(3600))
    }
    fn load(&self) -> io::Result<(Scenario, u64)> {
        let path = &self.scenario;
        let text =
            fs::read_to_string(path).map_err(|e| io::Error::other(format!("{path}: {e}")))?;
        let mut s = scenario::load(
            &text,
            Prefix(self.src_prefix_v4, self.src_prefix_v6),
            self.strict_labels,
        )
        .map_err(|e| io::Error::new(e.kind(), format!("{path}:{e}")))?;
        if let Some(rate) = self.pps {
            s.rate = rate
        }
        if let Some(seed) = self.seed {
            s.seed = seed
        }
        let budget = s.rate * self.duration(s.rate);
        let count = self.count.unwrap_or(budget);
        if count > budget {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "count exceeds pps * secs",
            ));
        }
        for warning in &s.warnings {
            eprintln!("warning: {warning}")
        }
        Ok((s, count))
    }
}
fn preview(input: &Input, s: &Scenario, count: Option<u64>, threads: u16) -> io::Result<()> {
    let scenarios = s
        .partitioned(threads)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let secs = input.duration(s.rate);
    let planned = count.unwrap_or(s.rate * secs);
    let rate_split = traffic::send::split_rate(s.rate, threads);
    let per_thread: Vec<u64> = match count {
        Some(c) => traffic::send::split_count(Some(c), threads)
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect(),
        None => rate_split.iter().map(|r| r * secs).collect(),
    };
    let mut totals = vec![0u64; s.profiles.len()];
    let mut hashes = vec![0u64; s.profiles.len()];
    for (i, scenario) in scenarios.iter().enumerate() {
        let mut seq = Sequence::new(scenario);
        for _ in 0..per_thread[i] {
            seq.packet();
        }
        for (j, c) in seq.counts.iter().enumerate() {
            totals[j] += c;
        }
        for (j, h) in seq.hashes.iter().enumerate() {
            hashes[j] ^= h;
        }
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "scenario={} seed={} rate_pps={} secs={} threads={} planned={} prefixes={:?} strict_labels={}",
        input.scenario, s.seed, s.rate, secs, threads, planned, s.prefix, input.strict_labels
    )?;
    for i in 0..usize::from(threads) {
        writeln!(
            out,
            "thread={} target_pps={} packets={}",
            i, rate_split[i], per_thread[i]
        )?;
    }
    for (i, p) in s.profiles.iter().enumerate() {
        writeln!(
            out,
            "profile={} weight={} planned={} tuple_hash={:016x} labels={:?} config={:?} fixtures={:?} udp={:?}",
            p.name,
            p.weight,
            totals[i],
            hashes[i],
            p.labels,
            p.flow,
            p.files,
            p.udp().map(|_| "supported")
        )?;
    }
    Ok(())
}
fn action(text: &str) -> Result<String, String> {
    if let Some((a, id)) = text.split_once(':')
        && matches!(a, "pass" | "block")
        && let Ok(id) = id.parse::<u32>()
    {
        return Ok(format!("{a}:{id}"));
    }
    Err("expected pass:ID or block:ID".into())
}
fn parse_speed(text: &str) -> Result<String, String> {
    text.parse::<Speed>()
        .map(|_| text.to_string())
        .map_err(|e| e.to_string())
}
fn replay_summary(outcome: &Outcome, config: &ReplayConfig) -> String {
    format!(
        "replay: planned={} sent={} skipped={} failed={} loops={} eof={} truncated={}",
        outcome.planned(config),
        outcome.sent,
        outcome.skipped,
        outcome.attempted - outcome.sent,
        outcome.loops,
        outcome.eof,
        outcome.truncated,
    )
}
/// Replay `path` through the shared sender, streaming or with a bounded
/// preload. `--preload` fails before reading when the file exceeds the cap.
fn replay_open<D: Sender, C: Clock>(
    path: &str,
    config: &ReplayConfig,
    preload: bool,
    preload_max_bytes: u64,
    sender: &mut D,
    clock: &mut C,
) -> io::Result<Outcome> {
    let mut out = io::stdout().lock();
    if preload {
        let file =
            fs::File::open(path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
        if let Ok(meta) = file.metadata()
            && meta.len() > preload_max_bytes
        {
            return Err(pcap::Error::PreloadCap {
                limit: preload_max_bytes,
                required: meta.len(),
            }
            .into_io());
        }
        let preload =
            Arc::new(pcap::preload(file, preload_max_bytes).map_err(pcap::Error::into_io)?);
        let mut open = || Ok::<_, pcap::Error>(PreloadSource::new(Arc::clone(&preload)));
        replay(path, config, &mut open, sender, clock, &mut out)
    } else {
        let mut open = || {
            let file = fs::File::open(path)
                .map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
            pcap::PcapReader::new(file)
        };
        replay(path, config, &mut open, sender, clock, &mut out)
    }
}
fn run() -> io::Result<u8> {
    match Cli::parse().command {
        Command::Console(options) => console(options),
        Command::ConsoleRelay { port } => {
            console_relay(port)?;
            Ok(0)
        }
        Command::ConsoleSender => {
            traffic::console::child::sender()?;
            Ok(0)
        }
        Command::Verify {
            input,
            csv,
            iface,
            window_ms,
            start_ms,
            from_ms,
            to_ms,
            strict,
            assert_action,
            json,
            ..
        } => {
            if !input.strict_labels {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "verify requires strict labels",
                ));
            }
            let (scenario, count) = input.load()?;
            let table = probe_testkit::csv::CsvTable::read_strict(&csv)
                .map_err(|e| io::Error::other(format!("{csv}: {e}")))?;
            let filter = traffic::observed::Filter {
                iface,
                from: from_ms,
                to: to_ms,
                action: assert_action,
            };
            let options = traffic::verify::Options {
                window_ms,
                start_ms,
                strict,
                filter,
            };
            let report = traffic::verify::compare(&scenario, count, &table, &options)
                .map_err(|e| io::Error::new(e.kind(), format!("{csv}: {e}")))?;
            report.write(io::stdout().lock(), json)?;
            Ok(report.code())
        }
        Command::Send {
            input,
            dry_run,
            control_stdin,
            no_fail_fast,
            raw,
            iface,
            ..
        } => {
            let (s, _) = input.load()?;
            let threads = input.threads.unwrap_or(s.threads);
            if dry_run {
                preview(&input, &s, input.count, threads)?;
            } else if raw {
                let available = std::thread::available_parallelism().map_or(1, |n| n.get());
                if usize::from(threads) > available {
                    eprintln!(
                        "warning: {threads} threads requested but only {available} CPUs available"
                    );
                }
                let iface = iface.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--raw requires --iface")
                })?;
                let run = traffic::stats::Run {
                    scenario: &s,
                    path: &input.scenario,
                    secs: input.duration(s.rate),
                    count: input.count,
                    fail_fast: !no_fail_fast,
                    threads,
                };
                traffic::send::run::send(run, &iface, control_stdin, io::stdout().lock())?;
            } else {
                if threads > 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--threads > 1 requires --raw; the UDP backend supports one sender",
                    ));
                }
                let run = traffic::stats::Run {
                    scenario: &s,
                    path: &input.scenario,
                    secs: input.duration(s.rate),
                    count: input.count,
                    fail_fast: !no_fail_fast,
                    threads: 1,
                };
                traffic::udp::send(run, control_stdin, io::stdout().lock())?;
            }
            Ok(0)
        }
        Command::Replay {
            pcap: path,
            speed,
            rate,
            secs,
            count,
            loop_forever,
            send_non_ip,
            preload,
            preload_max_bytes,
            dry_run,
            iface,
            ..
        } => {
            let pace = match rate {
                Some(rate) => {
                    Pace::rate(rate).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
                }
                None => {
                    let speed = speed.as_deref().unwrap_or("1");
                    let speed = speed
                        .parse::<Speed>()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
                    Pace::speed(speed)
                }
            };
            if loop_forever && secs.is_none() && count.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--loop requires --secs or --count",
                ));
            }
            let config = ReplayConfig {
                pace,
                send_non_ip,
                max_frames: count,
                max_secs: secs,
                loop_forever,
            };
            let outcome = if dry_run {
                let mut sender = DryRunSender;
                let mut clock = DryRunClock;
                replay_open(
                    &path,
                    &config,
                    preload,
                    preload_max_bytes,
                    &mut sender,
                    &mut clock,
                )?
            } else {
                let iface = iface.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "replay without --dry-run requires --iface",
                    )
                })?;
                let mut sender = traffic::send::raw::RawSender::open(&iface)?;
                let mut clock = std::time::Instant::now();
                replay_open(
                    &path,
                    &config,
                    preload,
                    preload_max_bytes,
                    &mut sender,
                    &mut clock,
                )?
            };
            eprintln!("{}", replay_summary(&outcome, &config));
            Ok(0)
        }
        Command::Watch { options } => watch(options),
    }
}
fn console_relay(port: u16) -> io::Result<()> {
    use std::net::{Ipv4Addr, Shutdown, TcpStream};
    let mut stream = TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, port).into(),
        std::time::Duration::from_secs(3),
    )?;
    let mut writer = stream.try_clone()?;
    thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut writer);
        let _ = writer.shutdown(Shutdown::Write);
    })?;
    io::copy(&mut stream, &mut io::stdout().lock())?;
    Ok(())
}

fn console(options: ConsoleOptions) -> io::Result<u8> {
    let mut stdin_taken = false;
    let viewer = resolve_watch_token(
        None,
        options.viewer_token_file,
        "TRAFFIC_CONSOLE_VIEWER_TOKEN",
        &mut stdin_taken,
    )?;
    let operator = resolve_watch_token(
        None,
        options.operator_token_file,
        "TRAFFIC_CONSOLE_OPERATOR_TOKEN",
        &mut stdin_taken,
    )?;
    if viewer.is_none() || operator.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "console requires distinct viewer and operator tokens",
        ));
    }
    let tokens = traffic::web::Tokens::new(viewer, operator)?;
    let mut catalog = traffic::console::preview::Catalog::new();
    if let Some(directory) = options.scenario_dir {
        catalog = catalog.with_registered_root(directory);
    }
    let listener = TcpListener::bind(traffic::web::parse_listen(&options.listen)?)?;
    traffic::console::http::serve(
        listener,
        &options.workspace,
        catalog,
        tokens,
        env::current_exe()?,
    )?;
    Ok(0)
}
fn resolve_watch_token(
    flag: Option<String>,
    file: Option<String>,
    env_name: &str,
    stdin_taken: &mut bool,
) -> io::Result<Option<String>> {
    if let Some(token) = flag {
        return Ok(Some(token));
    }
    if let Some(path) = file {
        if path == "-" {
            if *stdin_taken {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "stdin is already used for --state or another token",
                ));
            }
            *stdin_taken = true;
            let mut line = String::new();
            io::stdin().lock().read_line(&mut line)?;
            if line.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "token file '-': stdin is empty",
                ));
            }
            return Ok(Some(line.trim().to_owned()));
        }
        return Ok(Some(traffic::web::Tokens::read_token_file(Path::new(
            &path,
        ))?));
    }
    match env::var(env_name) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{env_name} is not valid Unicode"),
        )),
    }
}
fn watch(options: WatchOptions) -> io::Result<u8> {
    // Validate arguments before opening files or binding a socket.
    let address = traffic::web::parse_listen(&options.listen)?;
    // Stdin carries either the state stream or at most one token, never both.
    let mut stdin_taken = options.state == "-";
    let viewer = resolve_watch_token(
        options.token,
        options.token_file,
        "TRAFFIC_WATCH_TOKEN",
        &mut stdin_taken,
    )?;
    let operator = resolve_watch_token(
        options.operator_token,
        options.operator_token_file,
        "TRAFFIC_WATCH_OPERATOR_TOKEN",
        &mut stdin_taken,
    )?;
    let tokens = traffic::web::Tokens::new(viewer, operator)?;
    // Open the state input before binding so a bad path never prints a URL.
    let input: Box<dyn BufRead + Send> = if options.state == "-" {
        Box::new(BufReader::new(io::stdin()))
    } else {
        let file = fs::File::open(&options.state)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", options.state)))?;
        Box::new(BufReader::new(file))
    };
    let listener = TcpListener::bind(address)
        .map_err(|e| io::Error::other(format!("cannot bind {address}: {e}")))?;
    let port = listener.local_addr()?.port();
    let config = Arc::new(traffic::web::WatchConfig::new(port, tokens));
    let hub = Arc::new(traffic::web::Hub::new());
    // Print the accessible URL exactly once; it never carries a token.
    {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "http://127.0.0.1:{port}/");
        let _ = out.flush();
    }
    let feed_hub = Arc::clone(&hub);
    thread::Builder::new()
        .name("traffic-watch-feed".to_owned())
        .spawn(move || match traffic::web::feed_ndjson(input, &feed_hub) {
            Ok(summary) if summary.ignored > 0 => {
                eprintln!(
                    "warning: ignored {} malformed NDJSON line(s)",
                    summary.ignored
                );
            }
            Ok(_) => {}
            Err(error) => eprintln!("watch: state feed error: {error}"),
        })
        .map_err(|e| io::Error::other(format!("cannot start state feed thread: {e}")))?;
    traffic::web::serve(listener, hub, config)?;
    Ok(0)
}
fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(if e.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                1
            })
        }
    }
}
