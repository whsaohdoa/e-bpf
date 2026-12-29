use std::{
    collections::{BTreeSet, HashMap},
    io::{self, BufRead, Write},
    net::{SocketAddr, UdpSocket},
    sync::mpsc::{self, TryRecvError},
    time::Instant,
};

use crate::{
    console::{model::ProfileForecast, packet::Message},
    frame::Tuple,
    model::{Flow, Ports},
    stats::{Backend, ProfileValidation, Run},
};

pub(crate) struct Local<'a> {
    sources: HashMap<SocketAddr, UdpSocket>,
    sinks: HashMap<SocketAddr, UdpSocket>,
    flows: Vec<&'a Flow>,
    seed: u64,
    validation: Option<ValidationReceiver<'a>>,
}

struct ValidationReceiver<'a> {
    by_pair: HashMap<(SocketAddr, SocketAddr), usize>,
    messages: Vec<(&'a Message, ProfileValidation)>,
}
fn bind(addresses: BTreeSet<SocketAddr>) -> io::Result<HashMap<SocketAddr, UdpSocket>> {
    addresses
        .into_iter()
        .map(|addr| {
            let socket =
                UdpSocket::bind(addr).map_err(|e| io::Error::other(format!("bind {addr}: {e}")))?;
            socket.set_nonblocking(true)?;
            Ok((addr, socket))
        })
        .collect()
}
fn invalid(s: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s.into())
}

impl<'a> Local<'a> {
    pub(crate) fn open(run: &Run<'a>) -> io::Result<Self> {
        let mut sources = BTreeSet::new();
        let mut sinks = BTreeSet::new();
        let mut flows = vec![];
        for p in &run.scenario.profiles {
            let f = p.udp().map_err(invalid)?;
            for (set, ip, Ports(lo, hi)) in [
                (&mut sources, f.ip.src.0, f.ports.sport),
                (&mut sinks, f.ip.dst.0, f.ports.dport),
            ] {
                for port in lo..=hi {
                    set.insert(SocketAddr::new(ip, port));
                    if set.len() > 256 {
                        return Err(invalid("UDP socket pool exceeds 256 per side"));
                    }
                }
            }
            flows.push(f);
        }
        if !sources.is_disjoint(&sinks) {
            return Err(invalid("overlapping local sender and receiver sockets"));
        }
        Ok(Self {
            flows,
            sources: bind(sources)?,
            sinks: bind(sinks)?,
            seed: run.scenario.seed,
            validation: None,
        })
    }

    pub(crate) fn with_validation(mut self, profiles: &'a [ProfileForecast]) -> Self {
        if profiles.iter().all(|profile| profile.packet.is_some()) {
            let mut by_pair = HashMap::new();
            let mut messages = Vec::new();
            for (index, (flow, profile)) in self.flows.iter().zip(profiles).enumerate() {
                let message = &profile.packet.as_ref().expect("packet profile").message;
                by_pair.insert(
                    (
                        SocketAddr::new(flow.ip.src.0, flow.ports.sport.0),
                        SocketAddr::new(flow.ip.dst.0, flow.ports.dport.0),
                    ),
                    index,
                );
                messages.push((message, ProfileValidation::default()));
            }
            self.validation = Some(ValidationReceiver { by_pair, messages });
        }
        self
    }
}
impl Backend for Local<'_> {
    fn send(&mut self, id: usize, t: Tuple, n: u64) -> io::Result<()> {
        let addr = SocketAddr::new(t.dst, t.dport);
        if !self.sinks.contains_key(&addr) {
            return Err(io::Error::other("no local receiver"));
        }
        let socket = self
            .sources
            .get(&SocketAddr::new(t.src, t.sport))
            .ok_or_else(|| io::Error::other("no local sender"))?;
        let data = if let Some(validation) = &self.validation {
            validation.messages[id].0.bytes(n, self.seed)
        } else {
            self.flows[id].payload.bytes(n, self.seed)
        };
        if socket.send_to(&data, addr)? != data.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }
    fn drain(&mut self) -> io::Result<u64> {
        let mut received = 0;
        let mut bytes = [0; 1500];
        for (destination, socket) in &self.sinks {
            for _ in 0..1024 {
                match socket.recv_from(&mut bytes) {
                    Ok((size, peer)) if self.sources.contains_key(&peer) => {
                        if let Some(validation) = &mut self.validation {
                            let Some(&id) = validation.by_pair.get(&(peer, *destination)) else {
                                continue;
                            };
                            let (message, counts) = &mut validation.messages[id];
                            counts.received += 1;
                            counts.rejected += u64::from(message.validate(&bytes[..size]).is_err());
                        }
                        received += 1;
                    }
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(received)
    }

    fn profile_validation(&self, id: usize) -> Option<ProfileValidation> {
        self.validation
            .as_ref()
            .map(|validation| validation.messages[id].1)
    }
}
pub fn send(run: Run<'_>, stdin: bool, out: impl Write) -> io::Result<()> {
    let mut backend = Local::open(&run)?;
    let (tx, rx) = mpsc::sync_channel(8);
    if stdin {
        std::thread::Builder::new().spawn(move || {
            for line in io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        })?;
    }
    let control = |s: &mut crate::schedule::Schedule| {
        if stdin {
            match rx.try_recv() {
                Ok(line) => {
                    if let Err(e) = s.control(&line) {
                        eprintln!("control: {e}")
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    let _ = s.control("stop");
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    };
    run.execute(Instant::now(), &mut backend, control, out)
}
