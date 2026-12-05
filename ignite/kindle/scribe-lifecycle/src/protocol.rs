//! Pure protocol helpers shared by the lifecycle host (no LIPC linkage).
//!
//! Formats proven from KOReaderIntegration `main.c` and SH Integration
//! launcher strings on Kindle FW 5.18.6.

#![cfg_attr(not(unix), allow(dead_code))]

/// Extract the appmgrd request id from a lifecycle payload (`"<id>:<rest>"`).
pub fn request_id_from_payload(payload: &str) -> &str {
    payload.split(':').next().unwrap_or("0")
}

/// Proven acknowledgement value: `"<id>:0:"`.
pub fn ack_value(request_id: &str) -> String {
    format!("{request_id}:0:")
}

/// Proven runresult value: `"0:<service>"` (no trailing colon).
pub fn runresult_value(service: &str) -> String {
    format!("0:{service}")
}

/// Result property name: `load` → `loadresult`, etc.
pub fn result_property(lifecycle_prop: &str) -> String {
    format!("{lifecycle_prop}result")
}

/// F11.1 powerd source and the two proven FW 5.18.6 screensaver events we relay.
pub const POWERD: &str = "com.lab126.powerd";
pub const EVENT_GOING_TO_SCREENSAVER: &str = "goingToScreenSaver";
/// Last powerd event of a wake, observed after blanket has cleared `/dev/fb0` to white.
pub const EVENT_EXITING_SCREENSAVER: &str = "exitingScreenSaver";

/// Kindle home (Library) app. Same proven handoff as `scribe-app`'s Home exit icon: asking
/// appmgrd to start it pauses/unloads `com.markrai.ignite` through the normal lifecycle.
pub const KINDLE_HOME_APP_URI: &str = "app://com.lab126.KPPMainApp";

/// Reserved `scribe-app` exit status: this process lost the singleton and never ran a
/// session. Distinct from `0` (hosted session ended) and `1` (startup/session failure).
/// Must stay in lockstep with `scribe_app::singleton::EXIT_ALREADY_RUNNING`.
pub const CHILD_EXIT_ALREADY_RUNNING: i32 = 79;

/// Why an *unrequested* child exit happened (for the host log). Every such exit hands the panel
/// back to Kindle Home: this host is in front, and it has no child left to draw.
///
/// - `Some(CHILD_EXIT_ALREADY_RUNNING)` → `"already_running"`: the child lost the singleton and
///   never drew. The lock owner is not this host's child, and a host only starts when appmgrd
///   considers Ignite stopped, so that owner was never activated and has no claim on the panel.
///   Keeping the host in front would only leave a blank screen.
/// - `Some(0)` / `Some(1)` / signal (`None`) → `"session_ended"`: the session ended or failed.
pub fn unrequested_exit_reason(child_exit_code: Option<i32>) -> &'static str {
    if child_exit_code == Some(CHILD_EXIT_ALREADY_RUNNING) {
        "already_running"
    } else {
        "session_ended"
    }
}

/// Child flag that enables the stdin display-event relay in `scribe-app`.
pub const CHILD_DISPLAY_EVENTS_FLAG: &str = "--display-events-stdin";
/// Relay lines written to the child's stdin (one per event).
pub const RELAY_INVALIDATE: &str = "display-invalidate";
pub const RELAY_RESTORE: &str = "display-restore";

/// Map a powerd event name to the relay line (unknown events are not relayed).
pub fn relay_line_for_powerd_event(event: &str) -> Option<&'static str> {
    match event {
        EVENT_GOING_TO_SCREENSAVER => Some(RELAY_INVALIDATE),
        EVENT_EXITING_SCREENSAVER => Some(RELAY_RESTORE),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayMonitor {
    #[default]
    Unavailable,
    Unknown,
    Awake,
    Asleep,
}

impl DisplayMonitor {
    pub fn from_subscriptions(invalidate: bool, restore: bool) -> Self {
        if invalidate && restore {
            Self::Unknown
        } else {
            Self::Unavailable
        }
    }

    pub fn observe(&mut self, event: &str) {
        if *self == Self::Unavailable {
            return;
        }
        match event {
            EVENT_GOING_TO_SCREENSAVER => *self = Self::Asleep,
            EVENT_EXITING_SCREENSAVER => *self = Self::Awake,
            _ => {}
        }
    }

    /// Seed the initial display state from powerd's `state` property, read *after* both
    /// subscriptions succeeded. Only `active` proves an awake panel and only the screensaver/suspend
    /// states prove sleep; anything else (including `activeCoveron` or a failed read) stays unknown.
    /// A transition already observed since subscription wins over the property read.
    pub fn seed_from_power_state(&mut self, power_state: Option<&str>) {
        if *self != Self::Unknown {
            return;
        }
        *self = match power_state.map(str::trim) {
            Some("active") => Self::Awake,
            Some("screenSaver" | "readyToSuspend" | "suspended") => Self::Asleep,
            _ => Self::Unknown,
        };
    }

    pub fn snapshot_line(self) -> &'static str {
        match self {
            Self::Unavailable => "display-monitor-v1 unavailable unknown",
            Self::Unknown => "display-monitor-v1 ready unknown",
            Self::Awake => "display-monitor-v1 ready awake",
            Self::Asleep => "display-monitor-v1 ready asleep",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_requires_both_subscriptions() {
        for (invalidate, restore) in [(false, false), (true, false), (false, true)] {
            let mut monitor = DisplayMonitor::from_subscriptions(invalidate, restore);
            monitor.observe(EVENT_EXITING_SCREENSAVER);
            assert_eq!(
                monitor.snapshot_line(),
                "display-monitor-v1 unavailable unknown"
            );
        }
    }

    #[test]
    fn monitor_starts_unknown_and_tracks_only_proven_transitions() {
        let mut monitor = DisplayMonitor::from_subscriptions(true, true);
        assert_eq!(monitor.snapshot_line(), "display-monitor-v1 ready unknown");
        monitor.observe("outOfScreenSaver");
        assert_eq!(monitor, DisplayMonitor::Unknown);
        monitor.observe(EVENT_GOING_TO_SCREENSAVER);
        assert_eq!(monitor.snapshot_line(), "display-monitor-v1 ready asleep");
        monitor.observe(EVENT_EXITING_SCREENSAVER);
        assert_eq!(monitor.snapshot_line(), "display-monitor-v1 ready awake");
    }

    #[test]
    fn initial_power_state_seeds_only_an_unobserved_monitor() {
        let mut monitor = DisplayMonitor::from_subscriptions(true, true);
        monitor.seed_from_power_state(Some("active"));
        assert_eq!(monitor.snapshot_line(), "display-monitor-v1 ready awake");

        for asleep in ["screenSaver", "readyToSuspend", "suspended"] {
            let mut monitor = DisplayMonitor::from_subscriptions(true, true);
            monitor.seed_from_power_state(Some(asleep));
            assert_eq!(monitor, DisplayMonitor::Asleep, "{asleep}");
        }
        for unknown in [
            None,
            Some(""),
            Some("activeCoveron"),
            Some("ACTIVE"),
            Some("awake"),
        ] {
            let mut monitor = DisplayMonitor::from_subscriptions(true, true);
            monitor.seed_from_power_state(unknown);
            assert_eq!(monitor, DisplayMonitor::Unknown, "{unknown:?}");
        }

        // A transition observed between subscription and the property read wins.
        let mut monitor = DisplayMonitor::from_subscriptions(true, true);
        monitor.observe(EVENT_GOING_TO_SCREENSAVER);
        monitor.seed_from_power_state(Some("active"));
        assert_eq!(monitor, DisplayMonitor::Asleep);
        // Later events still override a seeded state.
        let mut monitor = DisplayMonitor::from_subscriptions(true, true);
        monitor.seed_from_power_state(Some("active"));
        monitor.observe(EVENT_GOING_TO_SCREENSAVER);
        assert_eq!(monitor, DisplayMonitor::Asleep);

        // Missing subscription authority is never upgraded by a property read.
        let mut monitor = DisplayMonitor::from_subscriptions(true, false);
        monitor.seed_from_power_state(Some("active"));
        assert_eq!(
            monitor.snapshot_line(),
            "display-monitor-v1 unavailable unknown"
        );
    }

    #[test]
    fn ack_and_runresult_formats() {
        assert_eq!(ack_value("0"), "0:0:");
        assert_eq!(ack_value("2"), "2:0:");
        assert_eq!(
            runresult_value("com.markrai.ignite.lifecycleprobe"),
            "0:com.markrai.ignite.lifecycleprobe"
        );
        assert_eq!(result_property("go"), "goresult");
        assert_eq!(result_property("pause"), "pauseresult");
        assert_eq!(result_property("unload"), "unloadresult");
        assert_eq!(result_property("load"), "loadresult");
        assert_eq!(request_id_from_payload("7:app://com.markrai.ignite"), "7");
    }

    #[test]
    fn powerd_screensaver_events_map_to_relay_lines() {
        assert_eq!(
            relay_line_for_powerd_event("goingToScreenSaver"),
            Some("display-invalidate")
        );
        assert_eq!(
            relay_line_for_powerd_event("exitingScreenSaver"),
            Some("display-restore")
        );
        // Earlier wake events precede blanket's white clear; never redraw on them.
        for early in [
            "outOfScreenSaver",
            "wakeupFromSuspend",
            "resuming",
            "readyToSuspend",
        ] {
            assert_eq!(relay_line_for_powerd_event(early), None);
        }
    }

    #[test]
    fn a_singleton_loser_is_reported_distinctly() {
        assert_eq!(CHILD_EXIT_ALREADY_RUNNING, 79);
        assert_eq!(
            unrequested_exit_reason(Some(CHILD_EXIT_ALREADY_RUNNING)),
            "already_running"
        );
    }

    #[test]
    fn every_other_unrequested_exit_is_a_session_end() {
        for code in [
            Some(0),
            Some(1),
            None,
            Some(2),
            Some(64),
            Some(78),
            Some(80),
            Some(255),
        ] {
            assert_eq!(unrequested_exit_reason(code), "session_ended", "{code:?}");
        }
    }
}
