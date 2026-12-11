//! Experimental Ignite TV casting with Roku remote navigation (FT.4D.2a).
//!
//! Compiled only with the off-by-default `experimental_roku_cast` feature, and active only after
//! the user turns it on under Preferences → Experiments ([`Enablement`]) *and* explicitly starts
//! a session. With the experiment off nothing here touches the network: a [`CastLink`] cannot be
//! constructed without an [`Enablement`], and nothing starts one at launch.
//!
//! - [`protocol`]: IGTV/1 framing and cryptography, plus the negotiated `nav1` capability.
//! - [`transport`]: the worker thread for one session (connect out, pair, pages, keys, liveness,
//!   bounded stop).
//! - [`remote`]: semantic remote actions and the gate that admits them into Ignite's own
//!   navigation.
//! - [`image`]: page images for the TV, encoded on the worker.
//! - [`pairing`]: the Kindle's pairing keys (private file).
//! - [`discovery`]: the bounded receiver probe, run only while the user chooses a TV (FT.4D.2b).
//! - [`service`]: the application-scoped casting state (discovery, session, receiver list) that
//!   outlives any one book.
//! - [`panel`]: the CAST panel of the reader controls (receiver list, address and code entry).
//!
//! [`CastController`] ties the session parts together for a UI loop. The Kindle stays authoritative: remote
//! keys become the same reader targets and UI commands as local taps, and the TV only ever shows
//! what Ignite rendered after navigating. A slow, failed or vanished TV never blocks the loop:
//! every call here is non-blocking except [`CastController::stop`], which is bounded.

pub mod discovery;
pub mod image;
pub mod jpeg;
pub mod pairing;
pub mod panel;
pub mod protocol;
pub mod remote;
pub mod service;
pub mod transport;
#[cfg(feature = "reader")]
pub mod tv;

use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use remote::{CommandGate, Navigation, Refusal, Surface};
use transport::{
    CastEvent, CastLink, OutboundPage, Retiring, SenderConfig, MAX_WORKERS, STILL_CLOSING,
};

/// Proof that the user enabled the experiment. The only way to obtain one is from the persisted
/// preference, so a disabled experiment can never reach [`CastLink::start`].
#[derive(Debug)]
pub struct Enablement(());

impl Enablement {
    pub fn from_preferences(experiments: &crate::prefs::Experiments) -> Option<Self> {
        experiments.roku_cast.then_some(Self(()))
    }
}

/// Receivers are only ever on the local network: RFC 1918 IPv4 (PROTOCOL.md discovery scope).
pub fn is_private_lan(address: SocketAddr) -> bool {
    match address.ip() {
        IpAddr::V4(v4) => v4.is_private() || (cfg!(test) && v4.is_loopback()),
        IpAddr::V6(_) => false,
    }
}

/// 16 random bytes as lowercase hex (sender ids and nonces).
pub fn random_id() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(protocol::hex(&bytes))
}

/// What the UI should show about casting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastStatus {
    Off,
    Connecting,
    /// Show a 6-digit code entry; the TV displays the code.
    CodeNeeded {
        receiver_name: String,
    },
    Connected {
        receiver_name: String,
        nav1: bool,
    },
    Ended {
        reason: String,
    },
}

/// One casting session as a UI loop sees it. Owned by the UI thread; never blocks it.
pub struct CastController {
    link: Option<CastLink>,
    gate: CommandGate,
    status: CastStatus,
    /// The surface's page has not reached the TV since the session began or the surface changed.
    page_due: bool,
    /// When the loop was last asked to present the page again (see [`Self::needs_page`]).
    page_asked: Option<Instant>,
    /// Released sessions whose workers may still be running; with the active one, at most
    /// [`MAX_WORKERS`] threads.
    retiring: Vec<Retiring>,
    /// The connected receiver's page limits.
    limits: Option<transport::ReceiverLimits>,
    /// The receiver id of the connected session.
    receiver: Option<String>,
}

/// How long a request to present the page again may go unanswered before it is repeated.
const PAGE_ASK_RETRY: Duration = Duration::from_secs(3);

impl Default for CastController {
    fn default() -> Self {
        Self::new()
    }
}

impl CastController {
    pub fn new() -> Self {
        Self {
            link: None,
            gate: CommandGate::new(),
            status: CastStatus::Off,
            page_due: false,
            page_asked: None,
            retiring: Vec::new(),
            limits: None,
            receiver: None,
        }
    }

    /// The connected receiver's page limits (`None` until connected).
    pub fn receiver_limits(&self) -> Option<transport::ReceiverLimits> {
        self.is_connected().then_some(self.limits).flatten()
    }

    /// Starts a session the user explicitly asked for, replacing any running one. Never waits:
    /// when [`MAX_WORKERS`] threads would be exceeded because earlier sessions are still closing,
    /// the attempt ends at once with [`STILL_CLOSING`] (asking again moments later works).
    pub fn start(&mut self, enabled: Enablement, receiver: SocketAddr, config: SenderConfig) {
        self.stop();
        self.reap(Instant::now());
        if self.retiring.len() >= MAX_WORKERS {
            println!("cast_start_refused retiring={}", self.retiring.len());
            self.status = CastStatus::Ended {
                reason: STILL_CLOSING.into(),
            };
            return;
        }
        self.link = Some(CastLink::start(enabled, receiver, config));
        self.status = CastStatus::Connecting;
    }

    /// Sweeps released sessions (never blocks); returns how many are still closing.
    pub fn reap(&mut self, now: Instant) -> usize {
        let mut i = 0;
        while i < self.retiring.len() {
            if self.retiring[i].reap(now) {
                self.retiring.swap_remove(i).into_join();
            } else {
                i += 1;
            }
        }
        self.retiring.len()
    }

    #[cfg(test)]
    pub(crate) fn link(&self) -> Option<&CastLink> {
        self.link.as_ref()
    }

    /// Session threads this controller has alive: the active one and those still closing.
    pub fn threads(&self) -> usize {
        self.retiring.len() + usize::from(self.link.is_some())
    }

    pub fn status(&self) -> &CastStatus {
        &self.status
    }

    pub fn is_active(&self) -> bool {
        self.link.is_some()
    }

    /// True once the handshake succeeded and until the session ends.
    pub fn is_connected(&self) -> bool {
        self.link.is_some() && self.gate.session().is_some()
    }

    pub fn enter_code(&self, code: &str) -> bool {
        self.link.as_ref().is_some_and(|link| link.enter_code(code))
    }

    /// Ends the session (Stop Casting, another TV chosen, experiment turned off) without
    /// blocking: the worker says BYE and closes on its own. The receiver clears its page when the
    /// session closes, so the TV never keeps showing the Kindle's content.
    pub fn stop(&mut self) {
        if let Some(link) = self.take_link() {
            self.retiring.extend(link.release());
            println!("cast_stopped");
        }
    }

    /// Ends the session and waits (bounded by the stop budget) for BYE to go out: Exit.
    pub fn shutdown(&mut self) {
        if let Some(link) = self.take_link() {
            let clean = link.stop();
            println!("cast_stopped clean={clean}");
        }
        // Sessions still closing get their sockets shut; the process ending finishes them.
        for retiring in &mut self.retiring {
            retiring.cut_now();
        }
        self.reap(Instant::now());
    }

    /// The receiver id of the connected session.
    pub fn receiver(&self) -> Option<&str> {
        self.receiver.as_deref().filter(|_| self.is_connected())
    }

    /// Forget this TV (FT.4D RC): ends the session like [`Self::stop`], with a closing BYE that
    /// asks the receiver to delete its pairing with this Kindle.
    pub fn stop_forgetting(&mut self) {
        if let Some(link) = &self.link {
            link.forget_on_close();
        }
        self.stop();
    }

    fn take_link(&mut self) -> Option<CastLink> {
        self.gate.end();
        self.receiver = None;
        self.page_due = false;
        self.page_asked = None;
        let link = self.link.take()?;
        self.status = CastStatus::Ended {
            reason: "stopped".into(),
        };
        Some(link)
    }

    /// Display and input ownership changed (sleep, another app, USB). While Ignite does not own
    /// the display no command is admitted and the TV is cleared; the session itself stays up so
    /// it resumes when ownership returns (a sleeping Kindle loses Wi-Fi, which ends it anyway).
    /// Called on every loop pass; the TV is cleared once per loss, not once per pass.
    pub fn set_display_owned(&mut self, owned: bool) {
        let lost = self.gate.owns_display() && !owned;
        self.gate.set_display_owned(owned);
        if lost {
            if let Some(link) = &self.link {
                link.clear("kindle_away");
            }
            // The TV was cleared: when ownership returns the displayed page goes out again.
            self.page_due = self.gate.session().is_some();
            self.page_asked = None;
        }
    }

    /// The navigation context changed: commands pressed against the old one are refused. Leaving
    /// for a surface that is never published (library, other screens) clears the TV.
    pub fn enter(&mut self, surface: Surface) {
        self.gate.enter(surface);
        self.page_due = self.gate.session().is_some();
        self.page_asked = None;
        if matches!(surface, Surface::Other | Surface::Library) {
            if let Some(link) = &self.link {
                link.clear("not_shareable");
            }
        }
    }

    /// True when the TV should get the page on the Kindle now but nothing has been published
    /// for it (a session just connected, or the surface changed while connected). The reader
    /// loop then presents the displayed page again, which publishes it. Asked again only after
    /// [`PAGE_ASK_RETRY`] without a page.
    pub fn needs_page(&self, now: Instant) -> bool {
        self.page_due
            && self.wants_pages()
            && self
                .page_asked
                .is_none_or(|asked| now.duration_since(asked) >= PAGE_ASK_RETRY)
    }

    /// The displayed page must reach the TV again (a new TV renderer needs the Kindle's page).
    pub fn page_due_again(&mut self) {
        self.page_due = self.gate.session().is_some();
        self.page_asked = None;
    }

    /// True while the TV still needs the displayed page (see [`Self::page_due_again`]).
    pub fn page_is_due(&self) -> bool {
        self.page_due
    }

    /// A TV renderer took the displayed page over (FT.4D.2d): it delivers the frame itself, so
    /// the page is no longer asked for.
    pub fn page_handed_over(&mut self) {
        self.page_due = false;
        self.page_asked = None;
    }

    /// The loop asked for the page to be presented again (see [`Self::needs_page`]).
    pub fn page_requested(&mut self, now: Instant) {
        self.page_asked = Some(now);
    }

    /// Same context, new details (page number, controls open).
    pub fn update(&mut self, surface: Surface) {
        self.gate.update(surface);
    }

    /// True when a page presented now would be sent: a connected session on a shareable
    /// surface while Ignite owns the display. Callers skip copying pixels otherwise.
    pub fn wants_pages(&self) -> bool {
        self.link.is_some()
            && self.gate.session().is_some()
            && self.gate.owns_display()
            && matches!(
                self.gate.surface(),
                Surface::Reader { .. } | Surface::Notebook { .. }
            )
    }

    /// Hands the page Ignite just presented to the TV. Only document and notebook pages are
    /// ever published, only while the surface is one of those, and only while Ignite owns the
    /// display (a page presented while ownership is being lost never goes out).
    pub fn publish(&mut self, mut page: OutboundPage) {
        if !self.wants_pages() {
            return;
        }
        if let (Some(link), Some(_)) = (&self.link, self.gate.session()) {
            page.epoch = self.gate.epoch();
            link.submit_page(page);
            self.page_due = false;
            self.page_asked = None;
        }
    }

    /// Processes transport events and commands, then returns the next admitted navigation
    /// (resolved against the current surface), refusals included for logging. Call until `None`.
    pub fn poll(&mut self, now: Instant) -> Option<Result<Navigation, Refusal>> {
        if !self.retiring.is_empty() {
            self.reap(now);
        }
        if let Some(link) = &self.link {
            // Read before draining: once the worker has exited, all its events are queued.
            let finished = link.is_finished();
            while let Some(event) = link.poll_event() {
                match event {
                    CastEvent::CodeNeeded { receiver_name } => {
                        self.status = CastStatus::CodeNeeded { receiver_name };
                    }
                    CastEvent::Connected {
                        session,
                        receiver,
                        receiver_name,
                        nav1,
                        limits,
                        ..
                    } => {
                        self.limits = Some(limits);
                        self.receiver = Some(receiver);
                        self.gate.begin(session);
                        self.page_due = true;
                        self.page_asked = None;
                        self.status = CastStatus::Connected {
                            receiver_name,
                            nav1,
                        };
                    }
                    CastEvent::PageSent { seq, epoch } => self.gate.page_sent(seq, epoch),
                    CastEvent::Shown { .. } | CastEvent::PageSkipped => {}
                    CastEvent::Ended { reason } => {
                        self.gate.end();
                        self.status = CastStatus::Ended { reason };
                    }
                }
            }
            // A worker that ended without its event reaching us (never expected: the queue only
            // drops events when full) still ends the session here.
            if finished && !matches!(self.status, CastStatus::Ended { .. }) {
                self.gate.end();
                self.status = CastStatus::Ended {
                    reason: "connection ended".into(),
                };
            }
            if matches!(self.status, CastStatus::Ended { .. }) {
                if let Some(link) = self.link.take() {
                    link.stop();
                }
            }
        }
        if let Some(link) = &self.link {
            while let Some(command) = link.poll_command() {
                if let Err(refusal) = self.gate.offer(command, now) {
                    return Some(Err(refusal));
                }
            }
        }
        self.gate.next(now)
    }
}

#[cfg(test)]
mod tests;
