use std::{
    cell::RefCell,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    model::{Limits, RunSnapshot},
    packet,
};
use crate::{
    scenario::{self, Prefix, Scenario},
    schedule::Schedule,
    stats::Run,
    udp::Local,
};

pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_BYTES: usize = 4096;
pub(crate) const SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const EVENT_BYTES: usize = 256 * 1024;
const DIAGNOSTIC_BYTES: u64 = 8192;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Pause,
    Resume,
    SetRate { pps: u64 },
    Stop,
    EmergencyStop,
}

impl Action {
    pub fn stops(&self) -> bool {
        matches!(self, Self::Stop | Self::EmergencyStop)
    }

    fn apply(&self, schedule: &mut Schedule, limits: &Limits) -> Result<(), &'static str> {
        match self {
            Self::Pause => schedule.control("pause"),
            Self::Resume => schedule.control("resume"),
            Self::SetRate { pps } if (1..=limits.max_pps).contains(pps) => {
                schedule.control(&format!("rate {pps}"))
            }
            Self::SetRate { .. } => Err("rate out of range"),
            Self::Stop | Self::EmergencyStop => schedule.control("stop"),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Prepare { snapshot: Box<RunSnapshot> },
    Release,
    Command { command_id: String, action: Action },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Ready {
        run_id: String,
    },
    State {
        state: Value,
        active_ms: u64,
        end_reason: Option<String>,
    },
    Ack {
        command_id: String,
        result: AckResult,
        reason: Option<String>,
        effective_ms: u64,
        active_ms: u64,
        attempted: u64,
        state: String,
        target_pps: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AckResult {
    Applied,
    Rejected,
}

pub struct ManagedChild {
    process: Child,
    input: Option<ChildStdin>,
    pub events: Receiver<io::Result<Event>>,
    pub diagnostics: Receiver<(Vec<u8>, u64)>,
}

impl ManagedChild {
    pub fn spawn(binary: &Path, snapshot: &RunSnapshot) -> io::Result<Self> {
        if !binary.is_absolute() {
            return Err(invalid("managed binary path must be absolute"));
        }
        let prepare = serde_json::to_vec(&Input::Prepare {
            snapshot: Box::new(snapshot.clone()),
        })?;
        if prepare.len() >= SNAPSHOT_BYTES {
            return Err(invalid("managed snapshot exceeds the protocol limit"));
        }
        let mut command = Command::new(binary);
        command
            .arg("console-sender")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut process = command.spawn()?;
        let input = process.stdin.take();
        let (tx, events) = mpsc::sync_channel(16);
        let (diagnostic_tx, diagnostics) = mpsc::sync_channel(1);
        let mut stdout = BufReader::new(process.stdout.take().expect("piped stdout"));
        let mut stderr = process.stderr.take().expect("piped stderr");
        let mut child = Self {
            process,
            input,
            events,
            diagnostics,
        };
        std::thread::Builder::new().spawn(move || {
            loop {
                let event = match read_frame(&mut stdout, EVENT_BYTES) {
                    Ok(Some(bytes)) => serde_json::from_slice(&bytes).map_err(io::Error::from),
                    Ok(None) => return,
                    Err(error) => Err(error),
                };
                let failed = event.is_err();
                if tx.send(event).is_err() || failed {
                    return;
                }
            }
        })?;
        std::thread::Builder::new().spawn(move || {
            let mut prefix = Vec::new();
            let _ = stderr
                .by_ref()
                .take(DIAGNOSTIC_BYTES)
                .read_to_end(&mut prefix);
            let omitted = io::copy(&mut stderr, &mut io::sink()).unwrap_or_default();
            let _ = diagnostic_tx.send((prefix, omitted));
        })?;
        let input = child.input()?;
        input.write_all(&prepare)?;
        input.write_all(b"\n")?;
        input.flush()?;
        Ok(child)
    }

    fn input(&mut self) -> io::Result<&mut ChildStdin> {
        self.input
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "sender input closed"))
    }

    pub fn release(&mut self) -> io::Result<()> {
        write_frame(self.input()?, &Input::Release)
    }

    pub fn command(&mut self, command_id: String, action: Action) -> io::Result<()> {
        if !valid_id(&command_id) {
            return Err(invalid("invalid command id"));
        }
        write_frame(self.input()?, &Input::Command { command_id, action })
    }

    pub fn close_input(&mut self) {
        self.input.take();
    }

    pub fn id(&self) -> u32 {
        self.process.id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.process.try_wait()
    }

    pub fn kill(&mut self) -> io::Result<()> {
        self.close_input();
        self.process.kill()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.close_input();
        if !matches!(self.try_wait(), Ok(Some(_))) {
            let _ = self.kill();
            let _ = self.process.wait();
        }
    }
}

pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(crate) fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) fn read_frame(reader: &mut impl BufRead, maximum: usize) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    let mut bounded = std::io::Read::take(reader, maximum as u64 + 1);
    if bounded.read_until(b'\n', &mut frame)? == 0 {
        return Ok(None);
    }
    if frame.len() > maximum || frame.last() != Some(&b'\n') {
        return Err(invalid("incomplete or oversized protocol frame"));
    }
    Ok(Some(frame))
}

pub(crate) fn write_frame(out: &mut impl Write, frame: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, frame)?;
    out.write_all(b"\n")?;
    out.flush()
}

pub(crate) fn snapshot_scenario(snapshot: &RunSnapshot) -> io::Result<Scenario> {
    let mut scenario = scenario::load(&snapshot.scenario_toml, Prefix(24, 64), true)
        .map_err(|_| invalid("invalid snapshot scenario"))?;
    let preview = &snapshot.preview;
    scenario.seed = preview.seed;
    scenario.rate = preview.target_pps;
    scenario.threads = 1;
    let packets = preview
        .profiles
        .iter()
        .filter_map(|profile| profile.packet.clone())
        .collect::<Vec<_>>();
    if !packets.is_empty() {
        packet::check(&packets, false)?;
        packet::apply(&mut scenario, &packets)?;
    }
    if scenario.profiles.len() != preview.profiles.len() {
        return Err(invalid("snapshot profiles do not match"));
    }
    for (profile, forecast) in scenario.profiles.iter_mut().zip(&preview.profiles) {
        if profile.name != forecast.name || forecast.weight == 0 {
            return Err(invalid("snapshot profiles do not match"));
        }
        profile.weight = forecast.weight;
    }
    Ok(scenario)
}

pub fn sender() -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(8);
    std::thread::Builder::new().spawn(move || {
        let mut reader = BufReader::new(io::stdin().lock());
        let mut cap = SNAPSHOT_BYTES;
        loop {
            let frame = read_frame(&mut reader, cap).and_then(|frame| {
                frame
                    .map(|bytes| serde_json::from_slice::<Input>(&bytes).map_err(io::Error::from))
                    .transpose()
            });
            cap = COMMAND_BYTES;
            match frame {
                Ok(Some(input)) => {
                    if tx.send(Ok(input)).is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            }
        }
    })?;
    let next = || match rx.recv_timeout(START_TIMEOUT) {
        Ok(input) => input.map(Some),
        Err(RecvTimeoutError::Disconnected) => Ok(None),
        Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "sender handshake expired",
        )),
    };
    let Some(Input::Prepare { snapshot }) = next()? else {
        return Err(invalid("expected sender snapshot"));
    };
    let limits = Limits::default();
    let p = &snapshot.preview;
    if snapshot.version != 1
        || !valid_id(&snapshot.run_id)
        || !p.live_eligible
        || !(1..=limits.max_pps).contains(&p.target_pps)
        || !(1..=limits.max_active_secs).contains(&p.active_secs)
        || !(p.active_secs..=limits.max_wall_secs).contains(&p.wall_secs)
        || !(1..=limits.max_attempts).contains(&p.max_attempts)
        || snapshot.scenario_toml.len() as u64 > limits.max_scenario_bytes
    {
        return Err(invalid("invalid managed sender budget"));
    }
    let scenario = snapshot_scenario(&snapshot)?;
    let run = Run {
        scenario: &scenario,
        path: &p.scenario_id,
        secs: p.active_secs,
        count: Some(p.max_attempts),
        fail_fast: true,
        threads: 1,
    };
    let mut backend = Local::open(&run)?.with_validation(&p.profiles);
    let out = RefCell::new(io::stdout().lock());
    write_frame(
        &mut *out.borrow_mut(),
        &json!({"kind":"ready","run_id":snapshot.run_id}),
    )?;
    match next()? {
        Some(Input::Release) => {}
        None => return Ok(()),
        _ => return Err(invalid("expected sender release")),
    }
    let reason = RefCell::new(None);
    run.execute_until(
        Instant::now(),
        &mut backend,
        Duration::from_secs(p.wall_secs),
        |schedule, elapsed, attempted| {
            let (command_id, action) = match rx.try_recv() {
                Ok(Ok(Input::Command { command_id, action })) if valid_id(&command_id) => {
                    (command_id, action)
                }
                Ok(Ok(_)) => return Err(invalid("unexpected sender command")),
                Ok(Err(error)) => return Err(error),
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    let _ = schedule.control("stop");
                    *reason.borrow_mut() = Some("stdin_closed");
                    return Ok(());
                }
            };
            let result = action.apply(schedule, &limits);
            if result.is_ok() && action.stops() {
                *reason.borrow_mut() = Some("stop_command");
            }
            let state = if schedule.stopped() {
                "stopping"
            } else if schedule.paused() {
                "paused"
            } else {
                "running"
            };
            write_frame(
                &mut *out.borrow_mut(),
                &json!({
                    "kind": "ack", "command_id": command_id,
                    "result": if result.is_ok() { "applied" } else { "rejected" },
                    "reason": result.err(),
                    "effective_ms": elapsed.as_millis() as u64,
                    "active_ms": schedule.active_ms(), "attempted": attempted,
                    "state": state, "target_pps": schedule.rate()
                }),
            )
        },
        |state: Value, active_ms, wall_hit| {
            let end_reason = if state["final"] != true {
                None
            } else if wall_hit {
                Some("wall_limit")
            } else if !state["runtime_error"].is_null() {
                Some("send_error")
            } else if state["attempted"] == p.max_attempts {
                Some("attempt_limit")
            } else {
                (*reason.borrow()).or(Some("active_limit"))
            };
            write_frame(
                &mut *out.borrow_mut(),
                &json!({
                    "kind":"state", "state":state, "active_ms":active_ms, "end_reason":end_reason
                }),
            )
        },
    )
}
