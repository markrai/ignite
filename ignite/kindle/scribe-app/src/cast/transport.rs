//! The Kindle side of an Ignite TV session: one worker thread per explicitly started session.
//!
//! The Kindle connects out to the receiver (it never listens, so no firewall change), runs the
//! IGTV/1 handshake (pairing with a code typed on the Kindle when needed), then sends pages and
//! receives remote keys. Everything network-bound runs on the worker: the UI thread only hands
//! over pages (latest wins, one slot), drains a bounded command queue and polls events, all
//! without blocking. Stopping is bounded: the worker gets [`STOP_BUDGET`] to say BYE and close,
//! after which the socket is shut down under it and it is detached.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::image::{encode_page, Gray};
use super::pairing::{Pairing, PairingStore};
use super::protocol::{
    self as p, header, Frame, FrameReader, Hello, Kind, ProtocolError, Sequence, SessionKey,
    CAP_NAV1,
};
use super::remote::{RemoteCommand, RemoteKey, COMMAND_QUEUE};
use super::Enablement;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);
pub const IDLE_PING: Duration = Duration::from_secs(10);
pub const SILENCE_LIMIT: Duration = Duration::from_secs(30);
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
pub const STOP_BUDGET: Duration = Duration::from_secs(2);
const READ_SLICE: Duration = Duration::from_millis(100);
const EVENT_QUEUE: usize = 32;
/// The receiver forwards at most 10 keys per second; more is a misbehaving peer.
const KEY_RATE: u32 = 20;

/// What kind of content a page is (PROTOCOL.md `PAGE.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageKind {
    Book,
    Notebook,
}

/// One page for the TV: the rendered document page, never the framebuffer.
pub struct OutboundPage {
    pub kind: PageKind,
    pub title: String,
    pub page: u32,
    pub total: u32,
    pub rtl: bool,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub gray: Vec<u8>,
    /// The navigation epoch when the page was submitted (see `CommandGate::page_sent`).
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastEvent {
    /// The receiver needs a pairing code: show a code entry on the Kindle.
    CodeNeeded {
        receiver_name: String,
    },
    Connected {
        session: u64,
        receiver_name: String,
        paired: bool,
        nav1: bool,
    },
    /// A PAGE went out with this `seq`, submitted under `epoch`.
    PageSent {
        seq: u32,
        epoch: u64,
    },
    /// The TV displayed the PAGE with this `seq`.
    Shown {
        seq: u32,
    },
    /// The page could not be encoded within the receiver's limits; nothing was sent.
    PageSkipped,
    Ended {
        reason: String,
    },
}

#[derive(Default)]
struct Outbox {
    page: Option<OutboundPage>,
    clear: Option<String>,
}

struct Shared {
    stop: AtomicBool,
    outbox: Mutex<Outbox>,
    socket: Mutex<Option<TcpStream>>,
}

static SESSIONS: AtomicU64 = AtomicU64::new(1);

/// A running session. Dropping it stops the session within the bound.
pub struct CastLink {
    session: u64,
    shared: Arc<Shared>,
    events: Receiver<CastEvent>,
    commands: Receiver<RemoteCommand>,
    code: SyncSender<String>,
    done: Receiver<()>,
    worker: Option<JoinHandle<()>>,
}

/// Who the Kindle is to the receiver.
#[derive(Clone, Debug)]
pub struct SenderConfig {
    pub name: String,
    pub store: PathBuf,
}

impl CastLink {
    /// Starts a session with the receiver at `address`. Requires the runtime enablement: with
    /// the experiment off there is no way to reach the network from here.
    pub fn start(_enabled: Enablement, address: SocketAddr, config: SenderConfig) -> Self {
        let session = SESSIONS.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            outbox: Mutex::new(Outbox::default()),
            socket: Mutex::new(None),
        });
        let (event_tx, events) = mpsc::sync_channel(EVENT_QUEUE);
        let (command_tx, commands) = mpsc::sync_channel(COMMAND_QUEUE);
        let (code, code_rx) = mpsc::sync_channel(1);
        let (done_tx, done) = mpsc::sync_channel(1);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("ignite-tv".into())
            .spawn(move || {
                let mut worker = Worker {
                    session,
                    shared: worker_shared,
                    events: event_tx,
                    commands: command_tx,
                    code: code_rx,
                    config,
                    address,
                };
                let reason = match worker.run(address) {
                    Ok(()) => "stopped".to_owned(),
                    Err(error) => describe(&error),
                };
                worker.close();
                worker.emit(CastEvent::Ended { reason });
                let _ = done_tx.send(());
            })
            .ok();
        let link = Self {
            session,
            shared,
            events,
            commands,
            code,
            done,
            worker,
        };
        if link.worker.is_none() {
            link.shared.stop.store(true, Ordering::SeqCst);
        }
        link
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    /// Hands a page to the worker. A page not yet sent is replaced (latest wins).
    pub fn submit_page(&self, page: OutboundPage) {
        if let Ok(mut outbox) = self.shared.outbox.lock() {
            outbox.page = Some(page);
        }
    }

    /// Removes the page from the TV (document closed, display ownership lost).
    pub fn clear(&self, reason: &str) {
        if let Ok(mut outbox) = self.shared.outbox.lock() {
            outbox.page = None;
            outbox.clear = Some(reason.chars().take(64).collect());
        }
    }

    /// The pairing code the user typed on the Kindle.
    pub fn enter_code(&self, code: &str) -> bool {
        p::valid_code(code) && self.code.try_send(code.to_owned()).is_ok()
    }

    pub fn poll_event(&self) -> Option<CastEvent> {
        self.events.try_recv().ok()
    }

    /// True once the worker thread has exited (its last events may still be queued).
    pub fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
    }

    pub fn poll_command(&self) -> Option<RemoteCommand> {
        self.commands.try_recv().ok()
    }

    /// Ends the session: BYE when possible, then the socket closes. Returns within
    /// [`STOP_BUDGET`] plus scheduling, whatever the network does. For Exit, where BYE should go
    /// out before the process ends; the UI uses [`Self::release`].
    pub fn stop(mut self) -> bool {
        self.stop_now()
    }

    /// Ends the session without waiting (UI thread, FT.4D.2b): the worker is told to stop and
    /// detached. It says BYE and exits within one read slice on a live connection, and within
    /// [`CONNECT_TIMEOUT`] or [`WRITE_TIMEOUT`] when the network is stuck.
    pub fn release(mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        drop(self.worker.take());
    }

    fn stop_now(&mut self) -> bool {
        self.shared.stop.store(true, Ordering::SeqCst);
        let Some(worker) = self.worker.take() else {
            return true;
        };
        let clean = match self.done.recv_timeout(STOP_BUDGET) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        };
        if !clean {
            // Unblock a write stuck on a dead peer; the worker then exits on its own.
            if let Ok(socket) = self.shared.socket.lock() {
                if let Some(socket) = socket.as_ref() {
                    let _ = socket.shutdown(Shutdown::Both);
                }
            }
            return false;
        }
        let _ = worker.join();
        true
    }
}

impl Drop for CastLink {
    fn drop(&mut self) {
        self.stop_now();
    }
}

fn describe(error: &ProtocolError) -> String {
    match error {
        ProtocolError::Violation(why) => format!("protocol: {why}"),
        ProtocolError::Io(why) => format!("connection: {why}"),
        ProtocolError::Refused(code) => format!("refused: {code}"),
    }
}

struct Worker {
    session: u64,
    shared: Arc<Shared>,
    events: SyncSender<CastEvent>,
    commands: SyncSender<RemoteCommand>,
    code: Receiver<String>,
    config: SenderConfig,
    address: SocketAddr,
}

struct Conn {
    stream: TcpStream,
    reader: FrameReader,
    buf: Vec<u8>,
}

fn io(error: std::io::Error) -> ProtocolError {
    ProtocolError::Io(error.kind().to_string())
}

impl Worker {
    fn stopping(&self) -> bool {
        self.shared.stop.load(Ordering::SeqCst)
    }

    fn emit(&self, event: CastEvent) {
        // A full event queue drops the event: the UI must never be able to stall the worker.
        let _ = self.events.try_send(event);
    }

    fn close(&self) {
        if let Ok(mut socket) = self.shared.socket.lock() {
            if let Some(socket) = socket.take() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
    }

    fn run(&mut self, address: SocketAddr) -> p::Result<()> {
        if !super::is_private_lan(address) {
            return Err(ProtocolError::Violation(
                "receiver address is not on a private LAN",
            ));
        }
        let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(io)?;
        stream.set_nodelay(true).map_err(io)?;
        stream.set_read_timeout(Some(READ_SLICE)).map_err(io)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).map_err(io)?;
        if let Ok(mut socket) = self.shared.socket.lock() {
            *socket = Some(stream.try_clone().map_err(io)?);
        }
        let mut conn = Conn {
            stream,
            reader: FrameReader::new(),
            buf: vec![0; 64 * 1024],
        };
        let (hello, auth, paired) = self.handshake(&mut conn)?;
        let nav1 = hello.offers(CAP_NAV1);
        self.emit(CastEvent::Connected {
            session: self.session,
            receiver_name: hello.name.clone(),
            paired,
            nav1,
        });
        self.serve(&mut conn, &hello, &auth, nav1)
    }

    /// Reads one frame, waiting at most until `deadline` (and never past a stop request).
    fn read(
        &self,
        conn: &mut Conn,
        auth: Option<&SessionKey>,
        deadline: Instant,
    ) -> p::Result<Option<Frame>> {
        loop {
            if self.stopping() {
                return Err(ProtocolError::Io("stopped".into()));
            }
            let want = conn.reader.wanted().min(conn.buf.len());
            match conn.stream.read(&mut conn.buf[..want]) {
                Ok(0) => return Err(ProtocolError::Io("closed by the receiver".into())),
                Ok(n) => {
                    let (used, frame) = conn.reader.push(&conn.buf[..n], auth)?;
                    debug_assert_eq!(used, n);
                    if frame.is_some() {
                        return Ok(frame);
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(io(e)),
            }
        }
    }

    fn read_required(&self, conn: &mut Conn, deadline: Instant) -> p::Result<Frame> {
        self.read(conn, None, deadline)?
            .ok_or_else(|| ProtocolError::Io("handshake timed out".into()))
    }

    fn send(conn: &mut Conn, bytes: &[u8]) -> p::Result<()> {
        conn.stream.write_all(bytes).map_err(io)
    }

    fn handshake(&mut self, conn: &mut Conn) -> p::Result<(Hello, SessionKey, bool)> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let hello = Hello::parse(&self.read_required(conn, deadline)?)?;
        let store = PairingStore::new(&self.config.store);
        let mut pairings = store.load();
        let sender = match &pairings.sender {
            Some(sender) => sender.clone(),
            None => super::random_id().map_err(|e| ProtocolError::Io(e.to_string()))?,
        };
        let nonce = super::random_id().map_err(|e| ProtocolError::Io(e.to_string()))?;
        let ctx = p::context(&hello.receiver, &sender, &hello.nonce, &nonce);
        let name: String = self.config.name.chars().take(64).collect();
        let caps = Value::from(vec![CAP_NAV1]);
        let mut key = pairings.key_for(&hello.receiver);
        let mut paired = false;
        let mut answer = None;
        if let Some(k) = key {
            let auth = header([
                ("sender", sender.clone().into()),
                ("name", name.clone().into()),
                ("nonce", nonce.clone().into()),
                ("mac", p::auth_mac(&k, &ctx).into()),
                ("caps", caps.clone()),
            ]);
            Self::send(conn, &p::encode(Kind::Auth, &auth, &[], None)?)?;
            let reply = self.read_required(conn, deadline)?;
            match reply.kind {
                Kind::Welcome => answer = Some(reply),
                Kind::Error if reply.header.get("code") == Some(&Value::from("unpaired")) => {
                    // The receiver forgot us: pair again on this connection.
                    key = None;
                }
                Kind::Error => return Err(refused(&reply)),
                _ => return Err(ProtocolError::Violation("unexpected handshake frame")),
            }
        }
        if key.is_none() {
            let pair = header([
                ("sender", sender.clone().into()),
                ("name", name.clone().into()),
                ("nonce", nonce.clone().into()),
                ("caps", caps),
            ]);
            Self::send(conn, &p::encode(Kind::Pair, &pair, &[], None)?)?;
            self.emit(CastEvent::CodeNeeded {
                receiver_name: hello.name.clone(),
            });
            let code = self.wait_for_code(conn)?;
            let proof = header([("mac", p::pair_proof(&code, &ctx).into())]);
            Self::send(conn, &p::encode(Kind::PairProof, &proof, &[], None)?)?;
            key = Some(p::pair_key(&code, &ctx));
            let reply = self.read_required(conn, Instant::now() + HANDSHAKE_TIMEOUT)?;
            match reply.kind {
                Kind::Welcome => answer = Some(reply),
                Kind::Error => return Err(refused(&reply)),
                _ => return Err(ProtocolError::Violation("unexpected handshake frame")),
            }
            paired = true;
        }
        let (Some(key), Some(welcome)) = (key, answer) else {
            return Err(ProtocolError::Violation("handshake incomplete"));
        };
        let session = p::hex_field(&welcome.header, "session", 32)?.to_owned();
        let proof = p::hex_field(&welcome.header, "mac", 64)?;
        if !p::same(
            proof.as_bytes(),
            p::welcome_mac(&key, &ctx, &session).as_bytes(),
        ) {
            return Err(ProtocolError::Violation(
                "receiver failed to prove the pairing key",
            ));
        }
        pairings.sender = Some(sender);
        pairings.remember(Pairing {
            receiver: hello.receiver.clone(),
            name: hello.name.clone(),
            key,
            address: match self.address {
                SocketAddr::V4(v4) => Some(v4),
                SocketAddr::V6(_) => None,
            },
        });
        // A failed save only means pairing again next time.
        let _ = store.save(&pairings);
        Ok((hello, SessionKey { key, session }, paired))
    }

    /// Waits for the code typed on the Kindle, within the pairing window, while noticing a stop
    /// or the receiver ending the pairing.
    fn wait_for_code(&self, conn: &mut Conn) -> p::Result<String> {
        let deadline = Instant::now() + PAIRING_TIMEOUT;
        loop {
            if self.stopping() {
                return Err(ProtocolError::Io("stopped".into()));
            }
            match self.code.recv_timeout(READ_SLICE) {
                Ok(code) if p::valid_code(&code) => return Ok(code),
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ProtocolError::Io("stopped".into()))
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= deadline {
                return Err(ProtocolError::Io("pairing timed out".into()));
            }
            // Nothing is expected while the code is shown; a frame here ends the pairing.
            if let Some(frame) = self.read(conn, None, Instant::now())? {
                return Err(match frame.kind {
                    Kind::Error => refused(&frame),
                    _ => ProtocolError::Violation("unexpected frame while pairing"),
                });
            }
        }
    }

    fn serve(
        &mut self,
        conn: &mut Conn,
        hello: &Hello,
        auth: &SessionKey,
        nav1: bool,
    ) -> p::Result<()> {
        let mut seq = Sequence::default();
        let mut last_in = Instant::now();
        let mut last_out = Instant::now();
        let mut awaiting: Option<(u32, Instant)> = None;
        let mut key_window = (Instant::now(), 0u32);
        let send = |conn: &mut Conn,
                    seq: &mut Sequence,
                    kind: Kind,
                    mut fields: serde_json::Map<String, Value>,
                    body: &[u8]|
         -> p::Result<u32> {
            let n = seq.next_out();
            fields.insert("seq".into(), n.into());
            Self::send(conn, &p::encode(kind, &fields, body, Some(auth))?)?;
            Ok(n as u32)
        };
        loop {
            if self.stopping() {
                let _ = send(
                    conn,
                    &mut seq,
                    Kind::Bye,
                    header([("reason", "stopped".into())]),
                    &[],
                );
                return Ok(());
            }
            let (page, clear) = match self.shared.outbox.lock() {
                Ok(mut outbox) => {
                    let clear = outbox.clear.take();
                    // One PAGE awaiting SHOWN at a time; a receiver that never answers is given
                    // a while before the next page goes anyway.
                    let ready = awaiting.is_none_or(|(_, at)| at.elapsed() > SILENCE_LIMIT / 3);
                    (if ready { outbox.page.take() } else { None }, clear)
                }
                Err(_) => return Err(ProtocolError::Io("outbox poisoned".into())),
            };
            if let Some(reason) = clear {
                send(
                    conn,
                    &mut seq,
                    Kind::Clear,
                    header([("reason", reason.into())]),
                    &[],
                )?;
                awaiting = None;
                last_out = Instant::now();
            }
            if let Some(page) = page {
                let gray = Gray {
                    width: page.width,
                    height: page.height,
                    stride: page.stride,
                    pixels: &page.gray,
                };
                match encode_page(&gray, hello.max_width, hello.max_height, hello.max_body) {
                    Some((width, height, png)) => {
                        let fields = header([
                            (
                                "kind",
                                match page.kind {
                                    PageKind::Book => "book",
                                    PageKind::Notebook => "notebook",
                                }
                                .into(),
                            ),
                            (
                                "title",
                                page.title.chars().take(120).collect::<String>().into(),
                            ),
                            ("page", page.page.min(page.total.saturating_sub(1)).into()),
                            ("total", page.total.max(1).into()),
                            ("direction", if page.rtl { "rtl" } else { "ltr" }.into()),
                            ("format", "png".into()),
                            ("width", width.into()),
                            ("height", height.into()),
                        ]);
                        let n = send(conn, &mut seq, Kind::Page, fields, &png)?;
                        awaiting = Some((n, Instant::now()));
                        last_out = Instant::now();
                        self.emit(CastEvent::PageSent {
                            seq: n,
                            epoch: page.epoch,
                        });
                    }
                    None => self.emit(CastEvent::PageSkipped),
                }
            }
            if last_out.elapsed() >= IDLE_PING {
                send(conn, &mut seq, Kind::Ping, header([]), &[])?;
                last_out = Instant::now();
            }
            if last_in.elapsed() >= SILENCE_LIMIT {
                return Err(ProtocolError::Io("receiver silent for 30 s".into()));
            }
            let frame = match self.read(conn, Some(auth), Instant::now()) {
                // A stop noticed while reading: the loop's top says BYE, so the TV clears.
                Err(_) if self.stopping() => continue,
                other => other?,
            };
            let Some(frame) = frame else {
                continue;
            };
            seq.accept(&frame.header)?;
            last_in = Instant::now();
            match frame.kind {
                Kind::Shown => {
                    let shown = p::int_field(&frame.header, "page_seq", 1, i32::MAX as i64)? as u32;
                    if awaiting.is_some_and(|(n, _)| n == shown) {
                        awaiting = None;
                    }
                    self.emit(CastEvent::Shown { seq: shown });
                }
                Kind::Key => {
                    let name = p::text_field(&frame.header, "key", 16)?;
                    let shown = p::int_field(&frame.header, "shown", 0, i32::MAX as i64)? as u32;
                    let key =
                        RemoteKey::parse(name, nav1).ok_or(ProtocolError::Violation("bad key"))?;
                    if key_window.0.elapsed() >= Duration::from_secs(1) {
                        key_window = (Instant::now(), 0);
                    }
                    key_window.1 += 1;
                    if key_window.1 > KEY_RATE {
                        return Err(ProtocolError::Violation("key flood"));
                    }
                    match self.commands.try_send(RemoteCommand {
                        session: self.session,
                        key,
                        shown,
                    }) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => {
                            return Err(ProtocolError::Io("stopped".into()))
                        }
                    }
                }
                Kind::Ping => {}
                Kind::Bye => {
                    let reason = p::text_field(&frame.header, "reason", 64).unwrap_or("");
                    return Err(ProtocolError::Io(format!(
                        "receiver ended the session ({reason})"
                    )));
                }
                _ => return Err(ProtocolError::Violation("unexpected session frame")),
            }
        }
    }
}

fn refused(frame: &Frame) -> ProtocolError {
    let code = frame
        .header
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("error");
    ProtocolError::Refused(code.chars().take(32).collect())
}
