//! Finding Ignite TV receivers on the local network (FT.4D.2b), only when the user asks.
//!
//! PROTOCOL.md defines discovery as a sender-side, bounded TCP probe of the Kindle's own private
//! IPv4 /24 for port 8790, run only while the user is choosing a receiver. Every receiver greets
//! a connection with `HELLO`, so a probe learns the receiver's id and name, then closes without
//! sending anything (the receiver treats that like any abandoned connection).
//!
//! Bounds: at most [`PROBE_WORKERS`] probe threads, [`PROBE_CONNECT`] per connection attempt,
//! [`PROBE_HELLO`] to read the greeting, [`MAX_FOUND`] results, and the whole round ends after
//! [`DISCOVERY_BUDGET`]. A round is cancellable: cancelling returns at once, and the probe threads
//! stop before their next address (each finishes within one connect plus one greeting). There is
//! no background scanning, no listener, no broadcast and no multicast: nothing runs unless
//! [`Discovery::start`] was called with the experiment's [`Enablement`].
//!
//! Rounds cannot pile up (FT.4D.2c): probe threads are counted per owner ([`ProbeThreads`], one
//! per `CastService`) and capped at [`MAX_PROBE_THREADS`] (one round retiring plus one running). A round started while
//! cancelled rounds are still winding down keeps its probes queued and spawns them from
//! [`Discovery::poll`] as threads free up; neither starting nor cancelling ever waits.

use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::protocol::{FrameReader, Hello, CAP_NAV1, PORT};
use super::Enablement;

pub const PROBE_WORKERS: usize = 16;
pub const PROBE_CONNECT: Duration = Duration::from_millis(400);
pub const PROBE_HELLO: Duration = Duration::from_millis(1500);
pub const DISCOVERY_BUDGET: Duration = Duration::from_secs(12);
pub const MAX_FOUND: usize = 16;
/// Probe threads alive at once across all rounds, retiring ones included.
pub const MAX_PROBE_THREADS: usize = 2 * PROBE_WORKERS;

/// The probe threads of every round one owner started, retiring rounds included.
#[derive(Clone, Default)]
pub struct ProbeThreads(Arc<AtomicUsize>);

impl ProbeThreads {
    /// Probe threads alive now.
    pub fn live(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn acquire(&self) -> Option<ProbeSlot> {
        self.0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < MAX_PROBE_THREADS).then_some(n + 1)
            })
            .ok()
            .map(|_| ProbeSlot(Arc::clone(&self.0)))
    }
}

/// Counts a live probe thread for as long as it exists.
struct ProbeSlot(Arc<AtomicUsize>);

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A receiver that answered a probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub address: SocketAddrV4,
    pub receiver: String,
    pub name: String,
    pub nav1: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryEvent {
    Found(Found),
    /// The round is over: every address was tried, the budget ran out, or it was cancelled.
    Done {
        probed: u32,
        timed_out: bool,
    },
}

/// One discovery round. Dropping it cancels the round.
pub struct Discovery {
    stop: Arc<AtomicBool>,
    events: Receiver<DiscoveryEvent>,
    started: Instant,
    finished: bool,
    probed: Arc<AtomicU32>,
    /// Probes not yet given a thread (all threads busy with earlier, cancelled rounds).
    pending: Vec<Job>,
    threads: ProbeThreads,
}

impl Discovery {
    /// Probes the /24 around `local` (a private IPv4 address of this Kindle) for receivers.
    pub fn start(enabled: &Enablement, local: Ipv4Addr, threads: &ProbeThreads) -> Option<Self> {
        Self::start_on(enabled, local, PORT, threads)
    }

    pub(crate) fn start_on(
        _enabled: &Enablement,
        local: Ipv4Addr,
        port: u16,
        threads: &ProbeThreads,
    ) -> Option<Self> {
        if !super::is_private_lan(SocketAddr::from((local, port))) {
            return None;
        }
        let [a, b, c, own] = local.octets();
        let mut hosts: Vec<SocketAddrV4> = (1..=254u8)
            .filter(|host| *host != own)
            .map(|host| SocketAddrV4::new(Ipv4Addr::new(a, b, c, host), port))
            .collect();
        // Nearby addresses first: home routers hand out low addresses, and results arrive sooner.
        hosts.sort_by_key(|address| address.ip().octets()[3].abs_diff(own));
        let stop = Arc::new(AtomicBool::new(false));
        let probed = Arc::new(AtomicU32::new(0));
        let next = Arc::new(AtomicU32::new(0));
        let found = Arc::new(AtomicU32::new(0));
        let hosts = Arc::new(hosts);
        let (tx, events) = mpsc::sync_channel(MAX_FOUND + 1);
        let started = Instant::now();
        let workers = Arc::new(AtomicU32::new(0));
        let timed_out = Arc::new(AtomicBool::new(false));
        let pending = (0..PROBE_WORKERS)
            .map(|_| {
                workers.fetch_add(1, Ordering::SeqCst);
                Job {
                    stop: Arc::clone(&stop),
                    hosts: Arc::clone(&hosts),
                    next: Arc::clone(&next),
                    probed: Arc::clone(&probed),
                    found: Arc::clone(&found),
                    workers: Arc::clone(&workers),
                    timed_out: Arc::clone(&timed_out),
                    tx: tx.clone(),
                    deadline: started + DISCOVERY_BUDGET,
                }
            })
            .collect();
        drop(tx);
        let mut round = Self {
            stop,
            events,
            started,
            finished: false,
            probed,
            pending,
            threads: threads.clone(),
        };
        round.spawn_pending();
        Some(round)
    }

    /// Gives queued probes a thread while the process-wide cap allows (never waits).
    fn spawn_pending(&mut self) {
        if self.stop.load(Ordering::SeqCst) {
            self.pending.clear();
            return;
        }
        while let Some(job) = self.pending.pop() {
            let Some(slot) = self.threads.acquire() else {
                self.pending.push(job);
                return;
            };
            let spawned = thread::Builder::new()
                .name("ignite-tv-probe".into())
                .stack_size(64 * 1024)
                .spawn(move || {
                    let _slot = slot;
                    job.run();
                });
            if spawned.is_err() {
                // The job and its slot were dropped with the closure; the rest stay queued.
                return;
            }
        }
    }

    /// Probes still waiting for a thread (tests).
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.pending.len()
    }

    /// The next result, without blocking. `Done` comes last, exactly once.
    pub fn poll(&mut self) -> Option<DiscoveryEvent> {
        if self.finished {
            return None;
        }
        self.spawn_pending();
        match self.events.try_recv() {
            Ok(event) => {
                if matches!(event, DiscoveryEvent::Done { .. }) {
                    self.finished = true;
                }
                Some(event)
            }
            Err(mpsc::TryRecvError::Empty) => {
                // The workers watch the deadline themselves; this only covers a stuck worker.
                if self.started.elapsed() > DISCOVERY_BUDGET + PROBE_CONNECT + PROBE_HELLO {
                    self.cancel();
                    self.finished = true;
                    return Some(DiscoveryEvent::Done {
                        probed: self.probed.load(Ordering::SeqCst),
                        timed_out: true,
                    });
                }
                None
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.finished = true;
                Some(DiscoveryEvent::Done {
                    probed: self.probed.load(Ordering::SeqCst),
                    timed_out: false,
                })
            }
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Stops the round now (non-blocking). Queued probes are dropped without running.
    pub fn cancel(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.pending.clear();
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Job {
    stop: Arc<AtomicBool>,
    hosts: Arc<Vec<SocketAddrV4>>,
    next: Arc<AtomicU32>,
    probed: Arc<AtomicU32>,
    found: Arc<AtomicU32>,
    workers: Arc<AtomicU32>,
    timed_out: Arc<AtomicBool>,
    tx: SyncSender<DiscoveryEvent>,
    deadline: Instant,
}

impl Job {
    fn run(self) {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if Instant::now() >= self.deadline {
                self.timed_out.store(true, Ordering::SeqCst);
                break;
            }
            let index = self.next.fetch_add(1, Ordering::SeqCst) as usize;
            let Some(address) = self.hosts.get(index).copied() else {
                break;
            };
            let result = probe(address, self.deadline);
            self.probed.fetch_add(1, Ordering::SeqCst);
            if let Some(found) = result {
                if self.stop.load(Ordering::SeqCst) {
                    break;
                }
                if (self.found.fetch_add(1, Ordering::SeqCst) as usize) < MAX_FOUND {
                    let _ = self.tx.try_send(DiscoveryEvent::Found(found));
                }
            }
        }
    }
}

impl Drop for Job {
    /// The last job out (run or dropped unrun) reports the end of the round.
    fn drop(&mut self) {
        if self.workers.fetch_sub(1, Ordering::SeqCst) == 1 {
            let _ = self.tx.try_send(DiscoveryEvent::Done {
                probed: self.probed.load(Ordering::SeqCst),
                timed_out: self.timed_out.load(Ordering::SeqCst),
            });
        }
    }
}

/// Connects, reads the receiver's HELLO and closes. Sends nothing.
pub fn probe(address: SocketAddrV4, deadline: Instant) -> Option<Found> {
    let mut stream = TcpStream::connect_timeout(&SocketAddr::V4(address), PROBE_CONNECT).ok()?;
    let until = (Instant::now() + PROBE_HELLO).min(deadline.max(Instant::now()));
    let mut reader = FrameReader::new();
    let mut buf = vec![0u8; 8 * 1024];
    loop {
        let left = until.checked_duration_since(Instant::now())?;
        if left.is_zero() {
            return None;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        let want = reader.wanted().min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => return None,
            Ok(n) => match reader.push(&buf[..n], None) {
                Ok((_, Some(frame))) => {
                    let hello = Hello::parse(&frame).ok()?;
                    return Some(Found {
                        address,
                        nav1: hello.offers(CAP_NAV1),
                        receiver: hello.receiver,
                        name: hello.name,
                    });
                }
                Ok((_, None)) => {}
                Err(_) => return None,
            },
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// This Kindle's private IPv4 address on the LAN (Wi-Fi first), if it has one.
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let mut candidates: Vec<(bool, Ipv4Addr)> = Vec::new();
    // SAFETY: getifaddrs allocates a list that we only read and then free with freeifaddrs.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut cursor = list;
        while !cursor.is_null() {
            let entry = &*cursor;
            cursor = entry.ifa_next;
            let up = entry.ifa_flags & (libc::IFF_UP as libc::c_uint) != 0;
            let loopback = entry.ifa_flags & (libc::IFF_LOOPBACK as libc::c_uint) != 0;
            if entry.ifa_addr.is_null() || !up || loopback {
                continue;
            }
            if i32::from((*entry.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let addr = &*(entry.ifa_addr as *const libc::sockaddr_in);
            let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
            if !ip.is_private() {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy();
            candidates.push((name.starts_with("wlan"), ip));
        }
        libc::freeifaddrs(list);
    }
    candidates.sort_by_key(|(wifi, _)| !*wifi);
    candidates.first().map(|(_, ip)| *ip)
}

/// Parses a typed receiver address: a private (RFC 1918) IPv4 address, port 8790.
pub fn parse_manual(text: &str) -> Option<SocketAddrV4> {
    let ip: Ipv4Addr = text.trim().parse().ok()?;
    let address = SocketAddrV4::new(ip, PORT);
    (ip.is_private() && !ip.is_broadcast()).then_some(address)
}

/// Discovery never waits past this after cancelling (one connect plus one greeting).
pub fn cancel_bound() -> Duration {
    PROBE_CONNECT + PROBE_HELLO
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::protocol::{encode, header, Kind};
    use crate::prefs::Experiments;
    use std::io::Write;
    use std::net::TcpListener;

    fn enabled() -> Enablement {
        Enablement::from_preferences(&Experiments { roku_cast: true }).unwrap()
    }

    fn hello(id: u8, name: &str) -> Vec<u8> {
        let fields = header([
            ("proto", 2.into()),
            ("receiver", crate::cast::protocol::hex(&[id; 16]).into()),
            ("name", name.into()),
            ("nonce", crate::cast::protocol::hex(&[9; 16]).into()),
            ("max_width", 1920.into()),
            ("max_height", 1080.into()),
            ("max_body", 4194304.into()),
            ("formats", serde_json::json!(["png", "jpeg"])),
            ("caps", serde_json::json!(["nav1"])),
        ]);
        encode(Kind::Hello, &fields, &[], None).unwrap()
    }

    /// Binds `ip` on a port also free on the other test addresses (loopback /24 on Linux).
    fn bind(ip: [u8; 4], port: u16) -> Option<TcpListener> {
        TcpListener::bind(SocketAddrV4::new(ip.into(), port)).ok()
    }

    enum Behaviour {
        Greet(u8, &'static str),
        Silent,
        Garbage,
    }

    fn serve(listener: TcpListener, behaviour: Behaviour) -> thread::JoinHandle<u32> {
        listener.set_nonblocking(false).unwrap();
        thread::spawn(move || {
            let mut sent_beyond_hello = 0;
            if let Ok((mut sock, _)) = listener.accept() {
                match behaviour {
                    Behaviour::Greet(id, name) => {
                        sock.write_all(&hello(id, name)).unwrap();
                    }
                    Behaviour::Silent => {}
                    Behaviour::Garbage => {
                        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                    }
                }
                // The probe must send nothing and close.
                sock.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
                let mut buf = [0u8; 64];
                while let Ok(n) = sock.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    sent_beyond_hello += n as u32;
                }
            }
            sent_beyond_hello
        })
    }

    #[test]
    fn finds_receivers_on_the_subnet_and_sends_them_nothing() {
        // Loopback stands in for the LAN (allowed only in tests): 127.0.0.0/24.
        let first = TcpListener::bind("127.0.0.7:0").unwrap();
        let port = first.local_addr().unwrap().port();
        let (Some(second), Some(silent), Some(garbage)) = (
            bind([127, 0, 0, 9], port),
            bind([127, 0, 0, 11], port),
            bind([127, 0, 0, 13], port),
        ) else {
            eprintln!("port {port} busy on another loopback address; skipping");
            return;
        };
        let servers = [
            serve(first, Behaviour::Greet(1, "Living Room")),
            serve(second, Behaviour::Greet(2, "Bedroom")),
            serve(silent, Behaviour::Silent),
            serve(garbage, Behaviour::Garbage),
        ];
        let started = Instant::now();
        let mut round = Discovery::start_on(
            &enabled(),
            Ipv4Addr::new(127, 0, 0, 10),
            port,
            &ProbeThreads::default(),
        )
        .unwrap();
        let mut found = Vec::new();
        let done = loop {
            match round.poll() {
                Some(DiscoveryEvent::Found(f)) => found.push(f),
                Some(DiscoveryEvent::Done { probed, timed_out }) => break (probed, timed_out),
                None => thread::sleep(Duration::from_millis(20)),
            }
            assert!(started.elapsed() < DISCOVERY_BUDGET + Duration::from_secs(5));
        };
        assert_eq!(
            done,
            (253, false),
            "every other address of the /24 tried once"
        );
        assert!(round.poll().is_none(), "Done comes once");
        found.sort_by_key(|f| f.address.ip().octets()[3]);
        let names: Vec<_> = found.iter().map(|f| (f.name.as_str(), f.nav1)).collect();
        assert_eq!(names, [("Living Room", true), ("Bedroom", true)]);
        assert_eq!(found[0].receiver, crate::cast::protocol::hex(&[1; 16]));
        assert_eq!(
            found[0].address,
            SocketAddrV4::new([127, 0, 0, 7].into(), port)
        );
        for server in servers {
            assert_eq!(
                server.join().unwrap(),
                0,
                "a probe never writes to a receiver"
            );
        }
    }

    #[test]
    fn cancelling_returns_at_once_and_ends_the_round() {
        // Silent receivers (accepted by the kernel, never greeting) next to the Kindle's address
        // keep every probe waiting for its greeting timeout.
        let first = TcpListener::bind("127.0.0.101:0").unwrap();
        let port = first.local_addr().unwrap().port();
        let mut silent = vec![first];
        silent.extend((102..=140).filter_map(|host| bind([127, 0, 0, host], port)));
        silent.extend((60..=99).filter_map(|host| bind([127, 0, 0, host], port)));
        if silent.len() < 2 * PROBE_WORKERS {
            eprintln!("loopback addresses busy; skipping");
            return;
        }
        let mut round = Discovery::start_on(
            &enabled(),
            Ipv4Addr::new(127, 0, 0, 100),
            port,
            &ProbeThreads::default(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        round.cancel();
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "cancel never blocks"
        );
        let deadline = Instant::now() + cancel_bound() + Duration::from_secs(1);
        let probed = loop {
            if let Some(DiscoveryEvent::Done { probed, .. }) = round.poll() {
                break probed;
            }
            assert!(Instant::now() < deadline, "workers stop within one probe");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            probed <= 2 * PROBE_WORKERS as u32,
            "stopped early: {probed}"
        );
        drop(silent);
    }

    #[test]
    fn rapid_refresh_never_piles_up_probe_threads() {
        // Silent receivers keep each probe waiting for its greeting, so a cancelled round's
        // threads linger; a greeter next to the Kindle's address must still be found by the
        // round that is finally left running.
        let first = TcpListener::bind("127.0.0.151:0").unwrap();
        let port = first.local_addr().unwrap().port();
        let mut silent = vec![first];
        silent.extend((152..=200).filter_map(|host| bind([127, 0, 0, host], port)));
        let Some(greeter) = bind([127, 0, 0, 149], port) else {
            eprintln!("loopback addresses busy; skipping");
            return;
        };
        if silent.len() < 2 * PROBE_WORKERS {
            eprintln!("loopback addresses busy; skipping");
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let greeting = {
            let stop = Arc::clone(&stop);
            greeter.set_nonblocking(true).unwrap();
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match greeter.accept() {
                        Ok((mut sock, _)) => {
                            let _ = sock.write_all(&hello(7, "Den"));
                        }
                        Err(_) => thread::sleep(Duration::from_millis(5)),
                    }
                }
            })
        };
        let threads = ProbeThreads::default();
        let mut round = None;
        for _ in 0..8 {
            let pressed = Instant::now();
            if let Some(mut previous) = round.take() {
                Discovery::cancel(&mut previous);
            }
            round = Discovery::start_on(&enabled(), Ipv4Addr::new(127, 0, 0, 150), port, &threads);
            assert!(
                pressed.elapsed() < Duration::from_millis(50),
                "Refresh never waits"
            );
            assert!(threads.live() <= MAX_PROBE_THREADS, "{}", threads.live());
            thread::sleep(Duration::from_millis(30));
        }
        let mut round = round.unwrap();
        assert!(
            round.queued() > 0,
            "a later round waits for threads instead of adding them"
        );
        let deadline = Instant::now() + DISCOVERY_BUDGET + Duration::from_secs(5);
        let mut found = Vec::new();
        loop {
            match round.poll() {
                Some(DiscoveryEvent::Found(f)) => found.push(f.name),
                Some(DiscoveryEvent::Done { .. }) => break,
                None => thread::sleep(Duration::from_millis(10)),
            }
            assert!(threads.live() <= MAX_PROBE_THREADS, "{}", threads.live());
            assert!(Instant::now() < deadline, "the last round completes");
        }
        assert_eq!(found, ["Den"]);
        let deadline = Instant::now() + cancel_bound() + Duration::from_secs(1);
        while threads.live() > 0 {
            assert!(Instant::now() < deadline, "every probe thread exits");
            thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::SeqCst);
        greeting.join().unwrap();
        drop(silent);
    }

    #[test]
    fn only_private_networks_and_addresses() {
        assert!(Discovery::start(
            &enabled(),
            Ipv4Addr::new(8, 8, 8, 8),
            &ProbeThreads::default()
        )
        .is_none());
        assert_eq!(
            parse_manual(" 192.168.1.20 "),
            Some("192.168.1.20:8790".parse().unwrap())
        );
        assert_eq!(
            parse_manual("10.0.0.5"),
            Some("10.0.0.5:8790".parse().unwrap())
        );
        assert_eq!(
            parse_manual("172.16.4.1"),
            Some("172.16.4.1:8790".parse().unwrap())
        );
        for bad in [
            "8.8.8.8",
            "127.0.0.1",
            "192.168.1",
            "192.168.1.300",
            "",
            "1.2.3.4.5",
        ] {
            assert_eq!(parse_manual(bad), None, "{bad}");
        }
    }

    #[test]
    fn probe_ignores_closed_ports_and_non_receivers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => unreachable!(),
        };
        drop(listener);
        let started = Instant::now();
        assert_eq!(probe(address, Instant::now() + DISCOVERY_BUDGET), None);
        assert!(started.elapsed() <= PROBE_CONNECT + Duration::from_millis(200));
    }
}
