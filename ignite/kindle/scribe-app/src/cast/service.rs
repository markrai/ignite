//! Application-scoped Ignite TV casting (FT.4D.2b): one [`CastService`] lives as long as Ignite
//! does, so a session survives closing one book and opening another.
//!
//! It owns the session ([`CastController`]), the discovery round the user asked for, and the
//! receiver list the CAST panel shows (receivers found now, plus paired receivers at the address
//! they last answered on). Every call is non-blocking except [`CastService::stop`], which is
//! bounded by the transport's stop budget. With the experiment off nothing here can reach the
//! network: discovery and connections both need the [`Enablement`] that only an enabled
//! preference produces, and turning the experiment off stops whatever is running.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::Instant;

use super::discovery::{self, Discovery, DiscoveryEvent, Found, ProbeThreads};
use super::pairing::{PairingStore, Pairings};
use super::remote::{Navigation, Refusal};
use super::transport::SenderConfig;
use super::{CastController, CastStatus, Enablement};
use crate::prefs::Experiments;

/// How the Kindle names itself to receivers (shown on the TV while pairing).
pub const SENDER_NAME: &str = "Ignite on Kindle";

/// Where casting stands, as the CAST panel shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Connecting { name: String },
    Pairing { name: String },
    Connected { name: String, nav1: bool },
    Disconnected { reason: String },
}

/// One receiver the user can choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The receiver id (its pairing, when paired).
    pub receiver: String,
    pub name: String,
    pub address: SocketAddrV4,
    /// Paired before: connecting needs no code.
    pub paired: bool,
    /// Answered during the latest discovery round (otherwise its last known address).
    pub found: bool,
}

/// A TV this Kindle holds a pairing key for (FT.4D RC: listed so it can be forgotten).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedTv {
    pub receiver: String,
    pub name: String,
}

/// Everything the CAST panel paints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastView {
    pub phase: Phase,
    pub discovering: bool,
    pub rows: Vec<Row>,
    /// Every paired TV, most recently used first (with or without a known address).
    pub paired: Vec<PairedTv>,
    /// A one-line explanation (no Wi-Fi address, nothing found, ...).
    pub note: Option<String>,
}

/// One session's counters for its closing diagnostics line (FT.4D RC). Bounded (saturating);
/// never a name, address, title, path or key.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionStats {
    pub frames: u32,
    pub png: u32,
    pub jpeg: u32,
    pub bytes: u64,
    pub render_failures: u32,
    pub kindle_turns: u32,
}

pub struct CastService {
    controller: CastController,
    /// The connected session's counters and when it connected.
    stats: Option<(Instant, SessionStats)>,
    experiments: Experiments,
    config: SenderConfig,
    pairings: Pairings,
    discovery: Option<Discovery>,
    found: Vec<Found>,
    note: Option<String>,
    target: Option<String>,
    revision: u64,
    phase: Phase,
    /// A session ended without the user stopping it (the reader shows a short notice).
    dropped: Option<String>,
    /// The receiver port (8790; tests use loopback ports).
    port: u16,
    /// Probe threads of this service's discovery rounds, retiring ones included.
    probes: ProbeThreads,
    /// False when this setup has no protected storage for pairing keys: casting then refuses
    /// to connect rather than keep keys anywhere else (FT.4D RC).
    storage: bool,
    /// The TV's own rendering of the open book (FT.4D.2d).
    #[cfg(feature = "reader")]
    tv: TvLink,
}

/// The open book, its TV renderer, and the Kindle page turns the TV asked for.
#[cfg(feature = "reader")]
#[derive(Default)]
struct TvLink {
    book: Option<super::tv::TvBook>,
    renderer: Option<super::tv::TvRenderer>,
    /// The book `renderer` renders.
    rendering: Option<super::tv::TvBook>,
    /// A renderer still ending (at most one: with the active one, two threads and two books).
    retiring: Option<super::tv::TvRenderer>,
    kindle_steps: std::collections::VecDeque<i8>,
    /// What this service last set `CAST_SPANS` to (it is only written on a change).
    spans: bool,
}

impl CastService {
    /// Creates the (idle) service. Nothing touches the network until the user asks.
    pub fn new(state_dir: &Path, experiments: Experiments) -> Self {
        Self::with_storage(Some(state_dir.to_path_buf()), None, experiments)
    }

    /// The service with pairing keys in `protected` (see [`super::pairing::protected_dir_for`];
    /// `None`: this setup cannot pair). A pairing file left in `legacy` (the old USB-visible
    /// location) is moved into protected storage now and deleted; without protected storage it
    /// is only deleted. One existence check when there is nothing to move; no thread, no network.
    pub fn with_storage(
        protected: Option<std::path::PathBuf>,
        legacy: Option<&Path>,
        experiments: Experiments,
    ) -> Self {
        if let Some(legacy) = legacy {
            if legacy.join(super::pairing::PAIRINGS_FILE).exists() {
                let outcome = match &protected {
                    Some(dir) => PairingStore::new(dir).migrate_from(legacy),
                    None => std::fs::remove_file(legacy.join(super::pairing::PAIRINGS_FILE))
                        .map(|()| super::pairing::Migration::Discarded)
                        .map_err(|e| e.to_string()),
                };
                match outcome {
                    Ok(outcome) => println!("cast_pairings_migrated outcome={outcome:?}"),
                    Err(error) => println!("cast_pairings_migration_failed detail={error}"),
                }
            }
        }
        let storage = protected.is_some();
        let config = SenderConfig {
            name: SENDER_NAME.into(),
            store: protected.unwrap_or_default(),
            #[cfg(test)]
            linger: std::time::Duration::ZERO,
        };
        Self {
            controller: CastController::new(),
            stats: None,
            experiments,
            pairings: Pairings::default(),
            config,
            discovery: None,
            found: Vec::new(),
            note: None,
            target: None,
            revision: 1,
            phase: Phase::Idle,
            dropped: None,
            port: super::protocol::PORT,
            probes: ProbeThreads::default(),
            storage,
            #[cfg(feature = "reader")]
            tv: TvLink::default(),
        }
    }

    /// Probe threads alive now (tests and diagnostics).
    pub fn probe_threads(&self) -> usize {
        self.probes.live()
    }

    #[cfg(test)]
    pub(crate) fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Tests: stopped session workers take `linger` to close.
    #[cfg(test)]
    pub(crate) fn with_worker_linger(mut self, linger: std::time::Duration) -> Self {
        self.config.linger = linger;
        self
    }

    fn enablement(&self) -> Option<Enablement> {
        Enablement::from_preferences(&self.experiments)
    }

    /// True while the experiment is on: the reader then offers CAST.
    pub fn enabled(&self) -> bool {
        self.experiments.roku_cast
    }

    /// Off and fully quiet (FT.4D RC): the experiment is off and no session, discovery round or
    /// TV renderer is still running or ending. Callers then skip every cast step, so disabled
    /// casting costs no thread, socket, allocation or work in the loops that call it.
    pub fn dormant(&self) -> bool {
        if self.experiments.roku_cast || self.controller.threads() > 0 || self.discovery.is_some() {
            return false;
        }
        #[cfg(feature = "reader")]
        if self.tv.renderer.is_some() || self.tv.retiring.is_some() {
            return false;
        }
        true
    }

    /// A session is starting or running.
    pub fn is_active(&self) -> bool {
        self.controller.is_active()
    }

    pub fn is_connected(&self) -> bool {
        self.controller.is_connected()
    }

    pub fn is_discovering(&self) -> bool {
        self.discovery.is_some()
    }

    /// Changes whenever [`Self::view`] would; the reader repaints an open panel on change.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// The experiment setting changed. Turning it off stops discovery and any session at once.
    pub fn set_experiments(&mut self, experiments: Experiments) {
        self.experiments = experiments;
        if !experiments.roku_cast {
            #[cfg(feature = "reader")]
            {
                // The renderer retires on the next poll; the reader offers the book again when
                // casting is turned back on.
                self.tv.book = None;
                self.tv.kindle_steps.clear();
            }
            self.cancel_discovery();
            self.close_stats("disabled");
            if self.controller.is_active() {
                self.controller.stop();
                println!("cast_stopped_by_experiment");
            }
            self.target = None;
            self.dropped = None;
            self.found.clear();
            self.note = None;
            self.phase = Phase::Idle;
            self.changed();
        }
    }

    /// Starts a discovery round on this Kindle's Wi-Fi network (replacing a running one).
    pub fn refresh(&mut self) {
        let local = discovery::local_ipv4();
        self.refresh_from(local);
    }

    pub(crate) fn refresh_from(&mut self, local: Option<Ipv4Addr>) {
        self.cancel_discovery();
        self.pairings = self.load_pairings();
        self.found.clear();
        self.changed();
        let Some(enabled) = self.enablement() else {
            return;
        };
        let Some(local) = local else {
            self.note = Some("Connect the Kindle to Wi-Fi to find TVs.".into());
            return;
        };
        match Discovery::start_on(&enabled, local, self.port, &self.probes) {
            Some(round) => {
                println!("cast_discovery_started");
                self.note = None;
                self.discovery = Some(round);
            }
            None => {
                self.note = Some("This network can't be searched. Enter the TV's address.".into())
            }
        }
    }

    /// Stops a running discovery round (the panel closed, or a receiver was chosen).
    pub fn cancel_discovery(&mut self) {
        if let Some(mut round) = self.discovery.take() {
            round.cancel();
            println!("cast_discovery_cancelled");
            self.changed();
        }
    }

    /// Connects to the receiver at `address`, replacing any session. `name` is shown while
    /// connecting (the receiver's own name replaces it once it answers).
    pub fn connect(&mut self, address: SocketAddrV4, name: Option<String>) {
        let Some(enabled) = self.enablement() else {
            return;
        };
        if !super::is_private_lan(address.into()) {
            self.note = Some("Only TVs on this home network can be used.".into());
            self.changed();
            return;
        }
        if !self.storage {
            self.note = Some("Casting isn't available in this setup.".into());
            self.changed();
            return;
        }
        self.cancel_discovery();
        self.dropped = None;
        self.note = None;
        self.target = Some(name.unwrap_or_else(|| address.ip().to_string()));
        self.controller
            .start(enabled, address.into(), self.config.clone());
        println!("cast_connect_started");
        self.sync_phase();
    }

    /// The six-digit code shown on the TV. False when it is not a code or not expected now.
    pub fn enter_code(&mut self, code: &str) -> bool {
        self.controller.enter_code(code)
    }

    /// Stop Casting (or cancel a connection or pairing in progress). Never blocks.
    pub fn stop(&mut self) {
        self.close_stats("stopped");
        self.controller.stop();
        self.target = None;
        self.dropped = None;
        self.phase = Phase::Idle;
        self.changed();
    }

    /// Forget this TV (FT.4D RC): deletes its pairing key from this Kindle, so connecting again
    /// needs the code shown on the TV. A session with it ends, and its closing BYE asks the TV to
    /// delete its key for this Kindle too. False when the key could not be deleted.
    pub fn forget(&mut self, receiver: &str) -> bool {
        if !self.storage {
            return false;
        }
        if self.controller.receiver() == Some(receiver) {
            self.close_stats("forgotten");
            self.controller.stop_forgetting();
            self.target = None;
            self.dropped = None;
            self.phase = Phase::Idle;
        }
        let name = self
            .pairings
            .receivers
            .iter()
            .find(|p| p.receiver == receiver)
            .map(|p| p.name.clone());
        let result = PairingStore::new(&self.config.store).update(|p| p.forget(receiver));
        self.pairings = self.load_pairings();
        let forgotten = result.is_ok() && self.pairings.key_for(receiver).is_none();
        println!("cast_pairing_forgotten ok={forgotten}");
        self.note = Some(match (forgotten, name) {
            (true, Some(name)) => format!("Forgot {name}. Pair it again with its code."),
            (true, None) => "Forgot that TV.".into(),
            (false, _) => "That TV couldn't be forgotten. Try again.".into(),
        });
        self.changed();
        forgotten
    }

    fn load_pairings(&self) -> Pairings {
        if self.storage {
            PairingStore::new(&self.config.store).load()
        } else {
            Pairings::default()
        }
    }

    /// Exit: ends any session, waiting (bounded) for BYE so the TV clears before Ignite exits.
    pub fn shutdown(&mut self) {
        self.close_stats("exit");
        self.cancel_discovery();
        self.controller.shutdown();
    }

    /// A session that ended on its own since the last call (for a short notice), once.
    pub fn take_dropped(&mut self) -> Option<String> {
        self.dropped.take()
    }

    pub fn controller(&self) -> &CastController {
        &self.controller
    }

    pub fn controller_mut(&mut self) -> &mut CastController {
        &mut self.controller
    }

    /// Processes discovery results and session events, then returns the next admitted remote
    /// navigation (refusals included, for logging). Call until `None`; never blocks.
    pub fn poll(&mut self, now: Instant) -> Option<Result<Navigation, Refusal>> {
        if self.dormant() {
            return None;
        }
        self.poll_discovery();
        let next = self.controller.poll(now);
        self.sync_phase();
        #[cfg(feature = "reader")]
        self.poll_tv();
        next
    }

    fn poll_discovery(&mut self) {
        let Some(round) = self.discovery.as_mut() else {
            return;
        };
        let mut changed = false;
        while let Some(event) = round.poll() {
            changed = true;
            match event {
                DiscoveryEvent::Found(found) => {
                    if !self.found.iter().any(|f| f.receiver == found.receiver) {
                        self.found.push(found);
                    }
                }
                DiscoveryEvent::Done { probed, timed_out } => {
                    println!(
                        "cast_discovery_done probed={probed} found={} timed_out={timed_out}",
                        self.found.len()
                    );
                    if self.found.is_empty() {
                        self.note = Some(
                            "No TVs found. Open Ignite TV on the Roku, or enter its address."
                                .into(),
                        );
                    }
                }
            }
        }
        if round.is_finished() {
            self.discovery = None;
        }
        if changed {
            self.changed();
        }
    }

    fn sync_phase(&mut self) {
        let phase = match self.controller.status() {
            CastStatus::Off => Phase::Idle,
            CastStatus::Connecting => Phase::Connecting {
                name: self.target.clone().unwrap_or_default(),
            },
            CastStatus::CodeNeeded { receiver_name } => Phase::Pairing {
                name: receiver_name.clone(),
            },
            CastStatus::Connected {
                receiver_name,
                nav1,
            } => Phase::Connected {
                name: receiver_name.clone(),
                nav1: *nav1,
            },
            CastStatus::Ended { reason } if reason == "stopped" => Phase::Idle,
            CastStatus::Ended { reason } => Phase::Disconnected {
                reason: describe_end(reason),
            },
        };
        if phase == self.phase {
            return;
        }
        if matches!(phase, Phase::Connected { .. }) {
            // A new or refreshed pairing was just saved: the list marks it as paired.
            self.pairings = self.load_pairings();
            self.stats = Some((Instant::now(), SessionStats::default()));
        } else {
            self.close_stats("ended");
        }
        if let Phase::Disconnected { reason } = &phase {
            if matches!(self.phase, Phase::Connected { .. }) {
                self.dropped = Some(reason.clone());
            }
            println!("cast_session_ended reason={reason}");
        }
        self.phase = phase;
        self.changed();
    }

    /// The connected session's counters so far (tests and diagnostics).
    pub fn session_stats(&self) -> Option<SessionStats> {
        self.stats.map(|(_, stats)| stats)
    }

    fn count(&mut self, change: impl FnOnce(&mut SessionStats)) {
        if let Some((_, stats)) = &mut self.stats {
            change(stats);
        }
    }

    /// Prints the session's one-line summary (FT.4D RC diagnostics), once. Like every cast line
    /// it goes to stdout, which the lifecycle keeps in RAM (bounded) and copies to
    /// `/mnt/us/scribe-app/logs` only after Ignite has stopped, never during a USB transition.
    fn close_stats(&mut self, end: &str) {
        if let Some((since, s)) = self.stats.take() {
            println!(
                "cast_session_summary end={end} secs={} frames={} png={} jpeg={} bytes={} render_failures={} kindle_turns={}",
                since.elapsed().as_secs(),
                s.frames,
                s.png,
                s.jpeg,
                s.bytes,
                s.render_failures,
                s.kindle_turns
            );
        }
    }

    /// The CAST panel's contents.
    pub fn view(&self) -> CastView {
        let mut rows: Vec<Row> = self
            .found
            .iter()
            .map(|found| Row {
                receiver: found.receiver.clone(),
                name: found.name.clone(),
                address: found.address,
                paired: self.pairings.key_for(&found.receiver).is_some(),
                found: true,
            })
            .collect();
        // Paired receivers not found this round, most recently used first, at their last
        // address (reconnecting needs no discovery and no code).
        for pairing in self.pairings.receivers.iter().rev() {
            let Some(address) = pairing.address else {
                continue;
            };
            if self.found.iter().any(|f| f.receiver == pairing.receiver)
                || rows.iter().any(|row| row.address == address)
            {
                continue;
            }
            rows.push(Row {
                receiver: pairing.receiver.clone(),
                name: pairing.name.clone(),
                address,
                paired: true,
                found: false,
            });
        }
        let paired = self
            .pairings
            .receivers
            .iter()
            .rev()
            .map(|p| PairedTv {
                receiver: p.receiver.clone(),
                name: p.name.clone(),
            })
            .collect();
        CastView {
            phase: self.phase.clone(),
            discovering: self.discovery.is_some(),
            rows,
            paired,
            note: self.note.clone(),
        }
    }
}

/// A short, user-facing reason for an ended session.
#[cfg(feature = "reader")]
impl CastService {
    /// The book the reader has open (`None` when it closes). The TV renders it for itself while
    /// a TV is connected; a different book or typography starts a new renderer.
    pub fn set_reader_book(&mut self, book: Option<super::tv::TvBook>) {
        // Disabled casting keeps no book (and so never starts a renderer).
        let book = book.filter(|_| self.experiments.roku_cast);
        if self.tv.book != book {
            self.tv.book = book;
            self.tv.kindle_steps.clear();
            self.poll_tv();
        }
    }

    /// The Kindle displays `view` now. False when no TV renderer follows the book.
    ///
    /// The renderer owns delivery from here: a page the TV needed again (new renderer, display
    /// regained) is resent even when unchanged, and the Kindle is not asked to present it again,
    /// also when the renderer cannot render it (its failure is reported once, never retried).
    pub fn tv_show(&mut self, view: super::tv::KindleView) -> bool {
        self.poll_tv();
        let Some(renderer) = self.tv.renderer.as_ref() else {
            return false;
        };
        renderer.show(view, self.controller.page_is_due());
        self.controller.page_handed_over();
        true
    }

    /// A remote page turn for an EPUB: the TV turns its own spread (the Kindle follows). False
    /// when the TV is not rendering an EPUB (the Kindle then turns, as before).
    pub fn tv_step(&mut self, direction: i8) -> bool {
        self.tv
            .renderer
            .as_ref()
            .is_some_and(|r| r.is_reflowable() && r.step(direction))
    }

    /// A Kindle page turn the TV asked for (+1 next, -1 previous), once.
    pub fn take_kindle_step(&mut self) -> Option<i8> {
        self.tv.kindle_steps.pop_front()
    }

    /// TV render threads alive (tests and diagnostics): at most two.
    pub fn tv_threads(&self) -> usize {
        usize::from(self.tv.renderer.is_some())
            + usize::from(self.tv.retiring.as_ref().is_some_and(|r| !r.is_finished()))
    }

    fn poll_tv(&mut self) {
        use super::tv::{TvOut, TvRenderer, TvScreen};
        if self.tv.retiring.as_ref().is_some_and(|r| r.is_finished()) {
            self.tv.retiring = None;
        }
        let limits = self.controller.receiver_limits();
        let wanted = limits.and(self.tv.book.clone());
        if self.tv.renderer.is_some() && self.tv.rendering != wanted && self.tv.retiring.is_none() {
            self.tv.retiring = self.tv.renderer.take();
            if let Some(retiring) = &self.tv.retiring {
                retiring.stop();
            }
            self.tv.rendering = None;
            self.tv.kindle_steps.clear();
            println!("cast_tv_renderer_stopped");
        }
        if self.tv.renderer.is_none() && self.tv.retiring.is_none() {
            if let (Some(book), Some(limits)) = (wanted, limits) {
                let screen = TvScreen::safe(
                    limits.max_width,
                    limits.max_height,
                    limits.jpeg,
                    limits.max_body,
                );
                match TvRenderer::start(book.clone(), screen) {
                    Ok(renderer) => {
                        println!(
                            "cast_tv_renderer_started reflowable={} screen={}x{}",
                            book.reflowable, screen.width, screen.height
                        );
                        self.tv.renderer = Some(renderer);
                        self.tv.rendering = Some(book);
                        // The displayed page is presented again so the new renderer learns it.
                        self.controller.page_due_again();
                    }
                    Err(error) => println!("cast_tv_renderer_failed detail={error}"),
                }
            }
        }
        let spans = self.tv.renderer.as_ref().is_some_and(|r| r.is_reflowable());
        if spans != self.tv.spans {
            self.tv.spans = spans;
            crate::reader_engine::tv::CAST_SPANS.store(spans, std::sync::atomic::Ordering::Relaxed);
        }
        while let Some(out) = self.tv.renderer.as_ref().and_then(|r| r.poll()) {
            match out {
                TvOut::Frame(page) => {
                    if let Some(encoded) = &page.encoded {
                        let (len, jpeg) = (
                            encoded.bytes.len() as u64,
                            encoded.format == super::transport::ImageFormat::Jpeg,
                        );
                        self.count(|s| {
                            s.frames = s.frames.saturating_add(1);
                            s.bytes = s.bytes.saturating_add(len);
                            if jpeg {
                                s.jpeg = s.jpeg.saturating_add(1);
                            } else {
                                s.png = s.png.saturating_add(1);
                            }
                        });
                    }
                    self.controller.publish(page);
                }
                TvOut::KindleStep(step) => {
                    if self.tv.kindle_steps.len() < super::tv::MAX_STEPS {
                        self.tv.kindle_steps.push_back(step);
                        self.count(|s| s.kindle_turns = s.kindle_turns.saturating_add(1));
                    }
                }
                TvOut::Failed(error) => {
                    self.count(|s| s.render_failures = s.render_failures.saturating_add(1));
                    // Never a grayscale stand-in: the TV shows nothing new, reading goes on.
                    println!("cast_tv_render_failed detail={error}");
                    self.note = Some("The TV could not show this page.".into());
                    self.changed();
                }
            }
        }
    }
}

fn describe_end(reason: &str) -> String {
    let text = if reason == super::transport::STILL_CLOSING {
        "Still closing the last connection. Try again in a moment."
    } else if reason.contains("refused: bad_proof") {
        "The code didn't match. Try again."
    } else if reason.contains("(replaced)") {
        "The TV is now showing another device."
    } else if reason.contains("refused: busy") {
        "The TV is pairing with another device."
    } else if reason.contains("receiver ended the session") {
        "The TV ended the session."
    } else if reason.contains("pairing timed out") {
        "Pairing timed out."
    } else if reason.contains("prove the pairing key") {
        "That TV couldn't prove its pairing. Pair it again."
    } else if reason.contains("update Ignite TV") {
        "Update Ignite TV on the Roku, then try again."
    } else if reason.starts_with("protocol") {
        "The TV sent something unexpected."
    } else if reason.contains("connection refused") || reason.contains("timed out") {
        "The TV didn't answer. Is Ignite TV open on it?"
    } else {
        "The connection to the TV ended."
    };
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ignite-cast-svc-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn disabled_service_never_discovers_or_connects() {
        let d = dir("off");
        let mut service = CastService::new(&d, Experiments::default());
        assert!(!service.enabled());
        service.refresh_from(Some(Ipv4Addr::new(127, 0, 0, 30)));
        assert!(!service.is_discovering());
        service.connect("127.0.0.1:9".parse().unwrap(), None);
        assert!(!service.is_active());
        assert_eq!(service.view().phase, Phase::Idle);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_wifi_address_explains_and_starts_nothing() {
        let d = dir("nowifi");
        let mut service = CastService::new(&d, Experiments { roku_cast: true });
        service.refresh_from(None);
        assert!(!service.is_discovering());
        assert!(service.view().note.unwrap().contains("Wi-Fi"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn end_reasons_are_short_and_never_leak_detail() {
        assert_eq!(
            describe_end("refused: bad_proof"),
            "The code didn't match. Try again."
        );
        assert!(describe_end("connection: connection refused").contains("Ignite TV open"));
        assert_eq!(
            describe_end("connection: something odd 10.0.0.2"),
            "The connection to the TV ended."
        );
    }
}
