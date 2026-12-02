//! Gate F11.1 display-event relay from the `scribe-lifecycle` host.
//!
//! The host owns the Kindle LIPC boundary and forwards two proven FW 5.18.6 powerd events as
//! lines on this process's stdin (`--display-events-stdin`):
//!
//! - `display-invalidate` — `goingToScreenSaver`: the screensaver is about to own `/dev/fb0`.
//! - `display-restore` — `exitingScreenSaver`: blanket has unmapped the screensaver and cleared
//!   the panel; Scribe must re-present its current UI.
//!
//! A reader thread only bumps atomic generation counters. No framebuffer, storage, or UI work
//! happens off the main loop.
//!
//! The pipe also proves the host is alive: the host closes it before every deliberate stop,
//! and it closes when the host dies. EOF therefore ends the hosted session cleanly (the
//! session's stop flag) — a child never outlives its host holding the singleton, the stylus
//! grab or the panel. One reader serves the whole process; each page session (including an
//! in-process restart) retargets it at its own counters and stop flag.

use std::io::BufRead;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const RELAY_INVALIDATE: &str = "display-invalidate";
pub const RELAY_RESTORE: &str = "display-restore";

#[cfg(feature = "reader")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostedMonitorStatus {
    #[default]
    AwaitingSnapshot,
    Ready,
    Unavailable,
    Lost,
}

#[cfg(feature = "reader")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostedDisplayState {
    #[default]
    Unknown,
    Awake,
    Asleep,
}

#[cfg(feature = "reader")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostedDisplayObservation {
    pub generation: u64,
    pub status: HostedMonitorStatus,
    pub display: HostedDisplayState,
}

#[cfg(feature = "reader")]
impl HostedDisplayObservation {
    pub fn ready_awake(self) -> bool {
        self.status == HostedMonitorStatus::Ready && self.display == HostedDisplayState::Awake
    }

    fn advance(&mut self) {
        if let Some(next) = self.generation.checked_add(1) {
            self.generation = next;
        } else {
            self.status = HostedMonitorStatus::Lost;
            self.display = HostedDisplayState::Unknown;
        }
    }

    fn lose(&mut self) {
        self.status = HostedMonitorStatus::Lost;
        self.display = HostedDisplayState::Unknown;
        self.advance();
    }

    fn apply_line(&mut self, line: &str) {
        let line = line.trim();
        if self.status == HostedMonitorStatus::Lost {
            return;
        }
        if line.starts_with("display-monitor-") {
            if self.status != HostedMonitorStatus::AwaitingSnapshot {
                self.lose();
                return;
            }
            let (status, display) = match line {
                "display-monitor-v1 ready unknown" => {
                    (HostedMonitorStatus::Ready, HostedDisplayState::Unknown)
                }
                "display-monitor-v1 ready awake" => {
                    (HostedMonitorStatus::Ready, HostedDisplayState::Awake)
                }
                "display-monitor-v1 ready asleep" => {
                    (HostedMonitorStatus::Ready, HostedDisplayState::Asleep)
                }
                "display-monitor-v1 unavailable unknown" => (
                    HostedMonitorStatus::Unavailable,
                    HostedDisplayState::Unknown,
                ),
                _ => {
                    self.lose();
                    return;
                }
            };
            self.status = status;
            self.display = display;
            self.advance();
        } else if matches!(line, RELAY_INVALIDATE | RELAY_RESTORE) {
            match self.status {
                HostedMonitorStatus::Ready => {
                    self.display = if line == RELAY_INVALIDATE {
                        HostedDisplayState::Asleep
                    } else {
                        HostedDisplayState::Awake
                    };
                    self.advance();
                }
                HostedMonitorStatus::AwaitingSnapshot => self.lose(),
                _ => {}
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct DisplayEventCounters {
    invalidations: AtomicU64,
    restores: AtomicU64,
    #[cfg(feature = "reader")]
    reader_state: AtomicU64,
    #[cfg(feature = "reader")]
    watcher_alive: AtomicBool,
    #[cfg(feature = "reader")]
    hosted_monitor: Mutex<HostedDisplayObservation>,
}

impl DisplayEventCounters {
    /// Apply one relay line. Unknown lines are ignored (forward compatibility).
    pub fn apply_line(&self, line: &str) -> bool {
        match line.trim() {
            RELAY_INVALIDATE => {
                #[cfg(feature = "reader")]
                self.reader_transition(false);
                self.invalidations.fetch_add(1, Ordering::SeqCst);
                true
            }
            RELAY_RESTORE => {
                #[cfg(feature = "reader")]
                self.reader_transition(true);
                self.restores.fetch_add(1, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    #[cfg(feature = "reader")]
    fn reader_transition(&self, awake: bool) {
        let _ = self
            .reader_state
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
                Some((state & !1).wrapping_add(2) | u64::from(!awake))
            });
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.invalidations.load(Ordering::SeqCst),
            self.restores.load(Ordering::SeqCst),
        )
    }
}

/// What the main loop must do after draining new relay events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayEvents {
    pub invalidated: bool,
    pub restored: bool,
}

/// Main-loop side: remembers the generations already handled.
#[derive(Debug)]
pub struct DisplayEventReceiver {
    counters: Arc<DisplayEventCounters>,
    seen: (u64, u64),
}

#[cfg(feature = "reader")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderDisplaySource {
    Standalone,
    Hosted,
}

#[cfg(feature = "reader")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderObservation {
    pub source: ReaderDisplaySource,
    pub generation: u64,
    pub awake: bool,
    pub watcher_alive: bool,
}

#[cfg(feature = "reader")]
impl ReaderObservation {
    pub fn permits_presentation(self) -> bool {
        self.awake && self.watcher_alive
    }

    pub fn retains_authority(self, current: Self, stopping: bool) -> bool {
        !stopping && self.permits_presentation() && self == current
    }
}

impl DisplayEventReceiver {
    #[cfg(feature = "reader")]
    pub fn reader_observation_for(&self, source: ReaderDisplaySource) -> ReaderObservation {
        match source {
            ReaderDisplaySource::Standalone => self.reader_observation(),
            ReaderDisplaySource::Hosted => {
                let observed = self.hosted_reader_observation();
                ReaderObservation {
                    source,
                    generation: observed.generation,
                    awake: observed.ready_awake(),
                    watcher_alive: observed.status == HostedMonitorStatus::Ready,
                }
            }
        }
    }

    #[cfg(feature = "reader")]
    pub fn reader_observation(&self) -> ReaderObservation {
        let state = self.counters.reader_state.load(Ordering::SeqCst);
        ReaderObservation {
            source: ReaderDisplaySource::Standalone,
            generation: state >> 1,
            awake: state & 1 == 0,
            watcher_alive: self.counters.watcher_alive.load(Ordering::SeqCst),
        }
    }

    #[cfg(feature = "reader")]
    pub fn hosted_reader_observation(&self) -> HostedDisplayObservation {
        *self
            .counters
            .hosted_monitor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    pub fn new(counters: Arc<DisplayEventCounters>) -> Self {
        let seen = counters.snapshot();
        Self { counters, seen }
    }

    pub fn take(&mut self) -> DisplayEvents {
        let now = self.counters.snapshot();
        let out = DisplayEvents {
            invalidated: now.0 != self.seen.0,
            restored: now.1 != self.seen.1,
        };
        self.seen = now;
        out
    }
}

/// Where relay lines go: the current page session's counters and stop flag.
type RelayTarget = (Arc<DisplayEventCounters>, Arc<AtomicBool>);

struct RelayState {
    current: Option<RelayTarget>,
    #[cfg(feature = "reader")]
    monitor: HostedDisplayObservation,
}

impl RelayState {
    const fn new() -> Self {
        Self {
            current: None,
            #[cfg(feature = "reader")]
            monitor: HostedDisplayObservation {
                generation: 0,
                status: HostedMonitorStatus::AwaitingSnapshot,
                display: HostedDisplayState::Unknown,
            },
        }
    }

    #[cfg(feature = "reader")]
    fn publish_monitor(&self) {
        if let Some((counters, _)) = self.current.as_ref() {
            *counters
                .hosted_monitor
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = self.monitor;
        }
    }

    fn retarget(&mut self, counters: Arc<DisplayEventCounters>, stop: Arc<AtomicBool>) {
        #[cfg(feature = "reader")]
        if let Some((old, _)) = self.current.as_ref() {
            if !Arc::ptr_eq(old, &counters) {
                old.hosted_monitor
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .lose();
            }
        }
        self.current = Some((counters, stop));
        #[cfg(feature = "reader")]
        self.publish_monitor();
    }

    fn apply_line(&mut self, line: &str) {
        #[cfg(feature = "reader")]
        {
            self.monitor.apply_line(line);
            self.publish_monitor();
        }
        if let Some((counters, _)) = self.current.as_ref() {
            counters.apply_line(line);
        }
    }

    fn host_gone(&mut self) {
        #[cfg(feature = "reader")]
        {
            self.monitor.lose();
            self.publish_monitor();
        }
        if let Some((_, stop)) = self.current.as_ref() {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

static RELAY_TARGET: Mutex<RelayState> = Mutex::new(RelayState::new());
static RELAY_STARTED: AtomicBool = AtomicBool::new(false);
static HOST_GONE: AtomicBool = AtomicBool::new(false);

fn relay_until_eof(mut input: impl BufRead, target: &Mutex<RelayState>) {
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(n) if n > 0 && line.ends_with('\n') => {
                target
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .apply_line(&line);
            }
            _ => break,
        }
    }
}

fn host_gone(target: &Mutex<RelayState>, gone: &AtomicBool) {
    let mut relay = target.lock().unwrap_or_else(|p| p.into_inner());
    relay.host_gone();
    gone.store(true, Ordering::SeqCst);
}

/// Route the stdin relay to this page session (`counters`, and `stop` on host EOF), starting
/// the one process-wide reader on first use.
pub fn spawn_stdin_reader(counters: Arc<DisplayEventCounters>, stop: Arc<AtomicBool>) {
    RELAY_TARGET
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retarget(counters, stop);
    if HOST_GONE.load(Ordering::SeqCst) {
        host_gone(&RELAY_TARGET, &HOST_GONE);
        return;
    }
    if RELAY_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        relay_until_eof(std::io::stdin().lock(), &RELAY_TARGET);
        host_gone(&RELAY_TARGET, &HOST_GONE);
        println!("display_events=host relay closed; ending the hosted session");
    });
}

/// The hosting `scribe-lifecycle` has gone (its relay pipe closed): no in-process restart.
pub fn host_relay_closed() -> bool {
    HOST_GONE.load(Ordering::SeqCst)
}

/// Map one `lipc-wait-event` output line for powerd to a relay line (the event name may be
/// preceded by a timestamp or followed by arguments).
pub fn relay_for_powerd_output(line: &str) -> Option<&'static str> {
    line.split_whitespace().find_map(|t| match t {
        "goingToScreenSaver" => Some(RELAY_INVALIDATE),
        "exitingScreenSaver" => Some(RELAY_RESTORE),
        _ => None,
    })
}

static POWERD_WATCHER: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);
const LIPC_WAIT_EVENT: &str = "/usr/bin/lipc-wait-event";

/// Non-hosted runs (e.g. SSH-launched test sessions) have no `scribe-lifecycle` relay: watch the
/// SAME two powerd events with the device's `lipc-wait-event` and feed the same counters.
/// Returns false when unavailable (off-device). Stopped by [`stop_powerd_watcher`].
pub fn spawn_powerd_watcher(counters: Arc<DisplayEventCounters>) -> bool {
    if !std::path::Path::new(LIPC_WAIT_EVENT).exists() {
        return false;
    }
    let child = std::process::Command::new(LIPC_WAIT_EVENT)
        .args([
            "-m",
            "com.lab126.powerd",
            "goingToScreenSaver,exitingScreenSaver",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return false;
    };
    *POWERD_WATCHER.lock().unwrap() = Some(child);
    #[cfg(feature = "reader")]
    counters.watcher_alive.store(true, Ordering::SeqCst);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(relay) = relay_for_powerd_output(&line) {
                counters.apply_line(relay);
            }
        }
        #[cfg(feature = "reader")]
        counters.watcher_alive.store(false, Ordering::SeqCst);
    });
    true
}

/// Stop the non-hosted powerd watcher (idempotent).
pub fn stop_powerd_watcher() {
    if let Some(mut c) = POWERD_WATCHER.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn relay_follows_the_current_session_and_eof_stops_it() {
        let target = Mutex::new(RelayState::new());
        let gone = AtomicBool::new(false);
        let (first, stop1) = (
            Arc::new(DisplayEventCounters::default()),
            Arc::new(AtomicBool::new(false)),
        );
        target
            .lock()
            .unwrap()
            .retarget(Arc::clone(&first), Arc::clone(&stop1));
        relay_until_eof(
            std::io::Cursor::new(
                "display-invalidate
",
            ),
            &target,
        );
        assert_eq!(first.snapshot(), (1, 0));
        // An in-process restart retargets the same reader: lines reach only the new session.
        let (second, stop2) = (
            Arc::new(DisplayEventCounters::default()),
            Arc::new(AtomicBool::new(false)),
        );
        target
            .lock()
            .unwrap()
            .retarget(Arc::clone(&second), Arc::clone(&stop2));
        relay_until_eof(
            std::io::Cursor::new(
                "display-restore
unknown
",
            ),
            &target,
        );
        assert_eq!((first.snapshot(), second.snapshot()), ((1, 0), (0, 1)));
        // EOF = the host is gone: the current session stops (the previous one is untouched).
        assert!(!stop2.load(Ordering::SeqCst));
        host_gone(&target, &gone);
        assert!(stop2.load(Ordering::SeqCst) && gone.load(Ordering::SeqCst));
        assert!(!stop1.load(Ordering::SeqCst));
    }

    use super::*;

    #[cfg(feature = "reader")]
    #[test]
    fn reader_authority_sources_do_not_fall_back_to_each_other() {
        let counters = Arc::new(DisplayEventCounters::default());
        let rx = DisplayEventReceiver::new(Arc::clone(&counters));
        counters.watcher_alive.store(true, Ordering::SeqCst);
        assert!(rx
            .reader_observation_for(ReaderDisplaySource::Standalone)
            .permits_presentation());
        assert!(!rx
            .reader_observation_for(ReaderDisplaySource::Hosted)
            .permits_presentation());
        let mut relay = RelayState::new();
        relay.retarget(counters, Arc::new(AtomicBool::new(false)));
        relay.apply_line("display-monitor-v1 ready unknown");
        assert!(!rx
            .reader_observation_for(ReaderDisplaySource::Hosted)
            .permits_presentation());
        relay.apply_line(RELAY_RESTORE);
        let before = rx.reader_observation_for(ReaderDisplaySource::Hosted);
        assert!(before.permits_presentation());
        assert!(before.retains_authority(before, false));
        assert!(!before.retains_authority(before, true));
        let other_source = ReaderObservation {
            source: ReaderDisplaySource::Standalone,
            ..before
        };
        assert!(!before.retains_authority(other_source, false));
        relay.apply_line(RELAY_INVALIDATE);
        let asleep = rx.reader_observation_for(ReaderDisplaySource::Hosted);
        assert!(!asleep.permits_presentation());
        assert!(!asleep.retains_authority(asleep, false));
        relay.apply_line(RELAY_RESTORE);
        let after = rx.reader_observation_for(ReaderDisplaySource::Hosted);
        assert!(after.permits_presentation());
        assert!(!before.retains_authority(after, false));
        relay.host_gone();
        assert!(!rx
            .reader_observation_for(ReaderDisplaySource::Hosted)
            .permits_presentation());
    }

    #[cfg(feature = "reader")]
    #[test]
    fn hosted_monitor_refuses_legacy_or_incomplete_authority() {
        let mut legacy = HostedDisplayObservation::default();
        assert!(!legacy.ready_awake());
        legacy.apply_line(RELAY_RESTORE);
        assert!(!legacy.ready_awake());
        legacy.apply_line("display-monitor-v1 ready awake");
        assert_eq!(legacy.status, HostedMonitorStatus::Lost);

        let mut failed = HostedDisplayObservation::default();
        failed.apply_line("display-monitor-v1 unavailable unknown");
        failed.apply_line(RELAY_RESTORE);
        assert_eq!(failed.status, HostedMonitorStatus::Unavailable);
        assert!(!failed.ready_awake());
    }

    #[cfg(feature = "reader")]
    #[test]
    fn hosted_monitor_tracks_transitions_and_rejects_duplicate_or_bad_snapshots() {
        let mut monitor = HostedDisplayObservation::default();
        monitor.apply_line("display-monitor-v1 ready unknown");
        assert_eq!(monitor.status, HostedMonitorStatus::Ready);
        assert!(!monitor.ready_awake());
        monitor.apply_line(RELAY_RESTORE);
        assert!(monitor.ready_awake());
        let awake_generation = monitor.generation;
        monitor.apply_line(RELAY_INVALIDATE);
        assert!(!monitor.ready_awake());
        monitor.apply_line(RELAY_RESTORE);
        assert!(monitor.ready_awake());
        assert_eq!(monitor.generation, awake_generation + 2);
        monitor.apply_line("display-monitor-v1 ready awake");
        assert_eq!(monitor.status, HostedMonitorStatus::Lost);
        monitor.apply_line(RELAY_RESTORE);
        assert!(!monitor.ready_awake());

        let mut malformed = HostedDisplayObservation::default();
        malformed.apply_line("display-monitor-v2 ready awake");
        assert_eq!(malformed.status, HostedMonitorStatus::Lost);
    }

    #[cfg(feature = "reader")]
    #[test]
    fn hosted_monitor_requires_complete_snapshot_and_preserves_legacy_events() {
        let target = Mutex::new(RelayState::new());
        let counters = Arc::new(DisplayEventCounters::default());
        let stop = Arc::new(AtomicBool::new(false));
        target.lock().unwrap().retarget(Arc::clone(&counters), stop);
        let mut rx = DisplayEventReceiver::new(counters);
        relay_until_eof(
            std::io::Cursor::new("display-monitor-v1 ready awake"),
            &target,
        );
        assert!(!rx.hosted_reader_observation().ready_awake());
        assert_eq!(
            rx.hosted_reader_observation().status,
            HostedMonitorStatus::AwaitingSnapshot
        );
        relay_until_eof(
            std::io::Cursor::new("display-monitor-v1 ready asleep\ndisplay-restore\n"),
            &target,
        );
        assert!(rx.hosted_reader_observation().ready_awake());
        assert_eq!(
            rx.take(),
            DisplayEvents {
                invalidated: false,
                restored: true,
            }
        );
    }

    #[cfg(feature = "reader")]
    #[test]
    fn hosted_monitor_survives_retarget_and_revokes_previous_session_and_eof() {
        let target = Mutex::new(RelayState::new());
        let gone = AtomicBool::new(false);
        let first = Arc::new(DisplayEventCounters::default());
        let stop1 = Arc::new(AtomicBool::new(false));
        target
            .lock()
            .unwrap()
            .retarget(Arc::clone(&first), Arc::clone(&stop1));
        let rx1 = DisplayEventReceiver::new(first);
        relay_until_eof(
            std::io::Cursor::new("display-monitor-v1 ready awake\n"),
            &target,
        );
        let awake = rx1.hosted_reader_observation();
        assert!(awake.ready_awake());

        let second = Arc::new(DisplayEventCounters::default());
        let stop2 = Arc::new(AtomicBool::new(false));
        target
            .lock()
            .unwrap()
            .retarget(Arc::clone(&second), Arc::clone(&stop2));
        let rx2 = DisplayEventReceiver::new(second);
        assert!(!rx1.hosted_reader_observation().ready_awake());
        assert_eq!(rx2.hosted_reader_observation(), awake);

        host_gone(&target, &gone);
        assert!(!rx2.hosted_reader_observation().ready_awake());
        assert!(gone.load(Ordering::SeqCst));
        assert!(stop2.load(Ordering::SeqCst));
        assert!(!stop1.load(Ordering::SeqCst));

        let third = Arc::new(DisplayEventCounters::default());
        target
            .lock()
            .unwrap()
            .retarget(Arc::clone(&third), Arc::new(AtomicBool::new(false)));
        assert_eq!(
            DisplayEventReceiver::new(third)
                .hosted_reader_observation()
                .status,
            HostedMonitorStatus::Lost
        );
    }

    #[test]
    fn powerd_output_lines_map_to_the_same_relay() {
        assert_eq!(
            relay_for_powerd_output("goingToScreenSaver"),
            Some(RELAY_INVALIDATE)
        );
        assert_eq!(
            relay_for_powerd_output("exitingScreenSaver 1"),
            Some(RELAY_RESTORE)
        );
        assert_eq!(
            relay_for_powerd_output("1790000000.123 goingToScreenSaver 2"),
            Some(RELAY_INVALIDATE)
        );
        assert_eq!(relay_for_powerd_output("outOfScreenSaver 1"), None);
        assert_eq!(relay_for_powerd_output(""), None);
    }

    #[cfg(feature = "reader")]
    #[test]
    fn reader_observation_preserves_last_transition_and_detects_watcher_loss() {
        let counters = Arc::new(DisplayEventCounters::default());
        let rx = DisplayEventReceiver::new(Arc::clone(&counters));
        counters.watcher_alive.store(true, Ordering::SeqCst);
        let initial = rx.reader_observation();
        assert!(initial.awake && initial.watcher_alive);
        counters.apply_line(RELAY_INVALIDATE);
        counters.apply_line(RELAY_RESTORE);
        let restored = rx.reader_observation();
        assert!(restored.awake);
        assert_ne!(restored.generation, initial.generation);
        counters.apply_line(RELAY_RESTORE);
        counters.apply_line(RELAY_INVALIDATE);
        assert!(!rx.reader_observation().awake);
        counters.watcher_alive.store(false, Ordering::SeqCst);
        assert!(!rx.reader_observation().watcher_alive);
    }

    #[test]
    fn relay_lines_bump_generations_and_repeated_cycles_are_not_lost() {
        let c = Arc::new(DisplayEventCounters::default());
        let mut rx = DisplayEventReceiver::new(Arc::clone(&c));
        assert_eq!(rx.take(), DisplayEvents::default());
        assert!(c.apply_line("display-invalidate\n"));
        assert_eq!(
            rx.take(),
            DisplayEvents {
                invalidated: true,
                restored: false
            }
        );
        assert_eq!(rx.take(), DisplayEvents::default());
        // Two full cycles between polls: both kinds still observed.
        for _ in 0..2 {
            c.apply_line(RELAY_INVALIDATE);
            c.apply_line(RELAY_RESTORE);
        }
        assert_eq!(
            rx.take(),
            DisplayEvents {
                invalidated: true,
                restored: true
            }
        );
        assert!(!c.apply_line("unrelated"));
        assert_eq!(rx.take(), DisplayEvents::default());
    }
}
