#![forbid(unsafe_code)]

use std::{
    fs,
    io::{self, Write},
    process::ExitCode,
};

use clap::{Args, Parser, Subcommand};
use traffic::{
    plan::Sequence,
    scenario::{self, MAX_RATE, MAX_THREADS, Prefix, Scenario},
};

#[derive(Parser)]
#[command(version, about = "Local traffic development tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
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
fn run() -> io::Result<u8> {
    match Cli::parse().command {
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
    }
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
