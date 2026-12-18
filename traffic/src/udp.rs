use std::{
    collections::{BTreeSet, HashMap},
    io::{self, BufRead, Write},
    net::{SocketAddr, UdpSocket},
    sync::mpsc::{self, TryRecvError},
    time::Instant,
};

use crate::{
    frame::Tuple,
    model::{Flow, Ports},
    stats::{Backend, Run},
};

pub(crate) struct Local<'a> {
    sources: HashMap<SocketAddr, UdpSocket>,
    sinks: HashMap<SocketAddr, UdpSocket>,
    flows: Vec<&'a Flow>,
    seed: u64,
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
        })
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
        let data = self.flows[id].payload.bytes(n, self.seed);
        if socket.send_to(&data, addr)? != data.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }
    fn drain(&mut self) -> io::Result<u64> {
        let mut received = 0;
        let mut bytes = [0; 1500];
        for socket in self.sinks.values() {
            for _ in 0..1024 {
                match socket.recv_from(&mut bytes) {
                    Ok((_, peer)) if self.sources.contains_key(&peer) => received += 1,
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(received)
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
