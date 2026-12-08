//! FT.5B.2b: USB drive-mode (storage) transitions, host side.
//!
//! volumd exports the userstore (`/mnt/us`) to a USB host about 0.6–0.8 s after it first
//! announces drive mode, whatever apps are doing (U1A evidence: `driveModeStateChanged` STARTING
//! 0.802 s and `userstoreIsLikelyToUnMount` 0.584 s before `userstoreUnAvailable`; deferrals are
//! bounded). These notices are **advisory**: they may arrive late, out of order, twice or not at
//! all. Crash safety does not depend on them: the executables run from RAM (U1B.1 runtime
//! staging) and logs go to RAM (U1B.1a), so storage loss cannot SIGBUS or panic either process.
//!
//! What the notices add is a best-effort graceful exit through the established lifecycle path:
//!
//! 1. A committed transition (`driveModeStateChanged` with a non-zero state, or
//!    `userstoreUnAvailable` if that was missed) starts one leave, never more.
//! 2. The host asks volumd for one bounded deferral, if storage is still mounted.
//! 3. The child gets SIGTERM, its ordinary shutdown signal, so it stops taking input, saves
//!    through the existing persistence contracts (fsynced strokes, atomic positions) and exits.
//!    The wait is bounded by [`STORAGE_SHUTDOWN_BUDGET`]; then the child is killed, which the
//!    same contracts already tolerate (torn tails are recovered; previous positions survive).
//! 4. The deferral is released, and the host hands the panel to Kindle Home, so appmgrd unloads
//!    Ignite normally.
//! 5. Post-shutdown work (qualification, deferred install) is refused for the rest of this host's
//!    life: it would otherwise run against storage that is gone or that just came back. Work
//!    already running re-checks before each irreversible step (FT.5B.3).
//!
//! FT.5B.3 additions: while drive mode is on, storage is unavailable or a leave is in progress,
//! a launch (`go`) is refused instead of starting an app that cannot reach its data. Once drive
//! mode is off and storage is available again, the leave re-arms, so a later USB connection in
//! the same host process (a paused Ignite brought back) is handled again.
//!
//! `userstoreIsLikelyToUnMount` alone only records the warning: volumd retracts it
//! (`userstoreNotUnMountingNevermind`) for a charger, and Ignite must not exit for a charger.

use std::process::Child;
use std::time::{Duration, Instant};

pub const VOLUMD: &str = "com.lab126.volumd";
pub const EVENT_DRIVE_MODE_STATE_CHANGED: &str = "driveModeStateChanged";
pub const EVENT_USERSTORE_LIKELY_TO_UNMOUNT: &str = "userstoreIsLikelyToUnMount";
pub const EVENT_USERSTORE_NOT_UNMOUNTING: &str = "userstoreNotUnMountingNevermind";
pub const EVENT_USERSTORE_UNAVAILABLE: &str = "userstoreUnAvailable";
pub const EVENT_USERSTORE_AVAILABLE: &str = "userstoreAvailable";

/// Every volumd event the host subscribes to.
pub const SUBSCRIBED_EVENTS: [&str; 5] = [
    EVENT_DRIVE_MODE_STATE_CHANGED,
    EVENT_USERSTORE_LIKELY_TO_UNMOUNT,
    EVENT_USERSTORE_NOT_UNMOUNTING,
    EVENT_USERSTORE_UNAVAILABLE,
    EVENT_USERSTORE_AVAILABLE,
];

/// `driveModeStateChanged` parameter: 0 = OFF (FW 5.18.6: 2 = STARTING, 1 = ON; STOPPING exists).
pub const DRIVE_MODE_OFF: i32 = 0;

/// volumd write-only properties (U1A `lipc-probe`): request one more bounded wait, or release.
pub const PROP_DEFER_UNMOUNT: &str = "userstoreDeferUnmountRequest";
pub const PROP_READY_TO_UNMOUNT: &str = "userstoreReadyToUnMount";

/// SIGTERM → exit budget for a storage leave. Measured hosted shutdown is 0.22–0.54 s; volumd
/// exports the userstore after about 0.8 s (up to about 3.2 s with deferrals), after which saving
/// is impossible anyway. The ordinary unload budget (45 s) is far too long here.
pub const STORAGE_SHUTDOWN_BUDGET: Duration = Duration::from_secs(2);
/// After SIGKILL, how long to wait for the kernel to reap the child before giving up on it.
pub const KILL_REAP_BUDGET: Duration = Duration::from_secs(1);
/// Bound for one `lipc-set-prop` helper process.
pub const HELPER_BUDGET: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageEvent {
    /// `driveModeStateChanged`; `None` when the parameter could not be read.
    DriveMode(Option<i32>),
    LikelyToUnmount,
    NotUnmounting,
    Unavailable,
    Available,
}

impl StorageEvent {
    pub fn parse(name: &str, param: Option<i32>) -> Option<Self> {
        Some(match name {
            EVENT_DRIVE_MODE_STATE_CHANGED => Self::DriveMode(param),
            EVENT_USERSTORE_LIKELY_TO_UNMOUNT => Self::LikelyToUnmount,
            EVENT_USERSTORE_NOT_UNMOUNTING => Self::NotUnmounting,
            EVENT_USERSTORE_UNAVAILABLE => Self::Unavailable,
            EVENT_USERSTORE_AVAILABLE => Self::Available,
            _ => return None,
        })
    }
}

/// What the host must do for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageAction {
    None,
    /// Start the one leave. `defer` is false once storage is already gone.
    Leave {
        defer: bool,
    },
}

/// Storage transition state for one host process. Pure; the host serializes calls.
#[derive(Debug, Default, Clone)]
pub struct StorageTransition {
    likely: bool,
    unavailable: bool,
    /// A leave started and storage has not settled back (drive mode off and available) since.
    leaving: bool,
    /// `driveModeStateChanged` last reported a non-zero (STARTING, ON) state.
    drive_mode: bool,
    /// Any leave happened in this process: permanent, it blocks post-shutdown work.
    transitioned: bool,
}

impl StorageTransition {
    pub const fn new() -> Self {
        Self {
            likely: false,
            unavailable: false,
            leaving: false,
            drive_mode: false,
            transitioned: false,
        }
    }

    pub fn observe(&mut self, event: StorageEvent) -> StorageAction {
        match event {
            StorageEvent::LikelyToUnmount => {
                self.likely = true;
                StorageAction::None
            }
            StorageEvent::NotUnmounting => {
                self.likely = false;
                StorageAction::None
            }
            StorageEvent::Available => {
                self.likely = false;
                self.unavailable = false;
                self.rearm_if_settled();
                StorageAction::None
            }
            StorageEvent::DriveMode(Some(DRIVE_MODE_OFF)) => {
                self.drive_mode = false;
                self.rearm_if_settled();
                StorageAction::None
            }
            // An unreadable state cannot tell STARTING from OFF, so it waits for
            // `userstoreUnAvailable` instead of guessing.
            StorageEvent::DriveMode(None) => StorageAction::None,
            StorageEvent::DriveMode(Some(_)) => {
                self.drive_mode = true;
                self.leave()
            }
            StorageEvent::Unavailable => {
                self.unavailable = true;
                self.leave()
            }
        }
    }

    fn leave(&mut self) -> StorageAction {
        if self.leaving {
            return StorageAction::None;
        }
        self.leaving = true;
        self.transitioned = true;
        StorageAction::Leave {
            defer: !self.unavailable,
        }
    }

    /// Drive mode is off and storage is available: the next transition starts a new leave.
    fn rearm_if_settled(&mut self) {
        if !self.drive_mode && !self.unavailable {
            self.leaving = false;
        }
    }

    /// Post-shutdown work (qualification, deferred install) may run only if this host never saw
    /// a committed transition and storage was not reported unavailable. A leave is permanent for
    /// the process: storage that came back mid-session is not evidence of an ordinary session.
    pub fn permits_post_shutdown_work(&self) -> bool {
        !self.transitioned && !self.leaving && !self.unavailable && !self.drive_mode
    }

    /// A launch may start the app only while drive mode is off, storage is available and no
    /// leave is in progress. Unlike post-shutdown work, launches are allowed again after storage
    /// has settled back. A charger's `userstoreIsLikelyToUnMount` alone never refuses a launch.
    pub fn permits_launch(&self) -> bool {
        !self.leaving && !self.unavailable && !self.drive_mode
    }

    #[cfg(test)]
    pub fn leaving(&self) -> bool {
        self.leaving
    }

    pub fn label(&self) -> &'static str {
        if self.unavailable {
            "unavailable"
        } else if self.leaving {
            "leaving"
        } else if self.drive_mode {
            "drive_mode"
        } else if self.likely {
            "likely_to_unmount"
        } else if self.transitioned {
            "available_after_transition"
        } else {
            "available"
        }
    }
}

/// How a bounded stop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// Exited within the budget after SIGTERM; `success` is its exit status.
    Exited { success: bool, elapsed: Duration },
    /// Did not exit within the budget; SIGKILL was sent and the child was reaped.
    Killed { elapsed: Duration },
    /// Still not reaped after SIGKILL (for example blocked in uninterruptible I/O). The caller
    /// must not wait on it further.
    Unreaped { elapsed: Duration },
    /// `try_wait` failed.
    WaitFailed(String),
}

/// SIGTERM was already sent by the caller. Wait at most `budget` for the child, then SIGKILL it
/// and wait at most `reap_budget`. Never blocks longer than `budget + reap_budget` (plus one
/// poll interval).
pub fn wait_or_kill(
    child: &mut Child,
    budget: Duration,
    reap_budget: Duration,
    poll: Duration,
) -> StopOutcome {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return StopOutcome::Exited {
                    success: status.success(),
                    elapsed: started.elapsed(),
                }
            }
            Ok(None) if started.elapsed() < budget => std::thread::sleep(poll),
            Ok(None) => break,
            Err(error) => return StopOutcome::WaitFailed(error.to_string()),
        }
    }
    let _ = child.kill();
    let killed_at = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return StopOutcome::Killed {
                    elapsed: started.elapsed(),
                }
            }
            Ok(None) if killed_at.elapsed() < reap_budget => std::thread::sleep(poll),
            Ok(None) => {
                return StopOutcome::Unreaped {
                    elapsed: started.elapsed(),
                }
            }
            Err(error) => return StopOutcome::WaitFailed(error.to_string()),
        }
    }
}

/// Run a short helper (such as `lipc-set-prop`), killing it after `budget`. Returns its success.
pub fn run_bounded(command: &mut std::process::Command, budget: Duration) -> Result<bool, String> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    match wait_or_kill(
        &mut child,
        budget,
        KILL_REAP_BUDGET,
        Duration::from_millis(10),
    ) {
        StopOutcome::Exited { success, .. } => Ok(success),
        StopOutcome::Killed { .. } => Err("helper timed out and was killed".into()),
        StopOutcome::Unreaped { .. } => Err("helper timed out and could not be reaped".into()),
        StopOutcome::WaitFailed(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const STARTING: i32 = 2;
    const ON: i32 = 1;

    fn run(events: &[StorageEvent]) -> (StorageTransition, Vec<StorageAction>) {
        let mut state = StorageTransition::default();
        let actions = events.iter().map(|event| state.observe(*event)).collect();
        (state, actions)
    }

    #[test]
    fn parses_only_the_subscribed_volumd_events() {
        for name in SUBSCRIBED_EVENTS {
            assert!(StorageEvent::parse(name, Some(1)).is_some(), "{name}");
        }
        assert_eq!(
            StorageEvent::parse(EVENT_DRIVE_MODE_STATE_CHANGED, Some(STARTING)),
            Some(StorageEvent::DriveMode(Some(STARTING)))
        );
        assert_eq!(StorageEvent::parse("goingToScreenSaver", None), None);
    }

    #[test]
    fn the_observed_usb_sequence_leaves_once_with_a_deferral() {
        // U1A: STARTING, LikelyToUnMount, ON, UnAvailable, later OFF and Available.
        let (state, actions) = run(&[
            StorageEvent::DriveMode(Some(STARTING)),
            StorageEvent::LikelyToUnmount,
            StorageEvent::DriveMode(Some(ON)),
            StorageEvent::Unavailable,
            StorageEvent::DriveMode(Some(DRIVE_MODE_OFF)),
            StorageEvent::Available,
        ]);
        assert_eq!(
            actions,
            [
                StorageAction::Leave { defer: true },
                StorageAction::None,
                StorageAction::None,
                StorageAction::None,
                StorageAction::None,
                StorageAction::None,
            ]
        );
        assert!(!state.permits_post_shutdown_work(), "a leave is permanent");
    }

    #[test]
    fn duplicate_notifications_start_one_leave() {
        let (_, actions) = run(&[
            StorageEvent::DriveMode(Some(STARTING)),
            StorageEvent::DriveMode(Some(STARTING)),
            StorageEvent::Unavailable,
            StorageEvent::Unavailable,
        ]);
        let leaves = actions
            .iter()
            .filter(|action| matches!(action, StorageAction::Leave { .. }))
            .count();
        assert_eq!(leaves, 1);
    }

    #[test]
    fn a_missed_starting_leaves_on_unavailable_without_deferring() {
        let (state, actions) = run(&[StorageEvent::Unavailable]);
        assert_eq!(actions, [StorageAction::Leave { defer: false }]);
        assert_eq!(state.label(), "unavailable");
        assert!(!state.permits_post_shutdown_work());
    }

    #[test]
    fn likely_to_unmount_alone_never_leaves_and_can_be_retracted() {
        // A charger: volumd warns, then retracts.
        let (state, actions) = run(&[StorageEvent::LikelyToUnmount, StorageEvent::NotUnmounting]);
        assert_eq!(actions, [StorageAction::None, StorageAction::None]);
        assert_eq!(state.label(), "available");
        assert!(state.permits_post_shutdown_work());
    }

    #[test]
    fn an_unreadable_drive_mode_state_waits_for_unavailable() {
        let (state, actions) = run(&[StorageEvent::DriveMode(None), StorageEvent::Unavailable]);
        assert_eq!(
            actions,
            [StorageAction::None, StorageAction::Leave { defer: false }]
        );
        assert!(state.leaving());
    }

    #[test]
    fn drive_mode_off_alone_changes_nothing() {
        let (state, actions) = run(&[StorageEvent::DriveMode(Some(DRIVE_MODE_OFF))]);
        assert_eq!(actions, [StorageAction::None]);
        assert!(state.permits_post_shutdown_work());
    }

    #[test]
    fn storage_reported_unavailable_blocks_post_shutdown_work_until_it_returns() {
        // e.g. unavailability recorded without a leave
        let mut state = StorageTransition {
            unavailable: true,
            ..StorageTransition::default()
        };
        assert!(!state.permits_post_shutdown_work());
        state.observe(StorageEvent::Available);
        assert!(state.permits_post_shutdown_work());
    }

    #[test]
    fn launches_are_refused_from_the_first_notice_until_storage_has_settled_back() {
        let mut state = StorageTransition::default();
        assert!(state.permits_launch());
        state.observe(StorageEvent::DriveMode(Some(STARTING)));
        assert!(!state.permits_launch(), "drive mode starting");
        state.observe(StorageEvent::Unavailable);
        assert!(!state.permits_launch(), "storage exported");
        state.observe(StorageEvent::Available);
        assert!(!state.permits_launch(), "drive mode still on");
        state.observe(StorageEvent::DriveMode(Some(DRIVE_MODE_OFF)));
        assert!(state.permits_launch(), "drive mode off and storage back");
        assert_eq!(state.label(), "available_after_transition");
        assert!(
            !state.permits_post_shutdown_work(),
            "post-shutdown work stays refused for the process"
        );
    }

    #[test]
    fn a_settled_transition_rearms_the_leave_for_the_next_connection() {
        // Paused Ignite brought back after one USB session, then connected again.
        let (state, actions) = run(&[
            StorageEvent::DriveMode(Some(STARTING)),
            StorageEvent::Unavailable,
            StorageEvent::DriveMode(Some(DRIVE_MODE_OFF)),
            StorageEvent::Available,
            StorageEvent::DriveMode(Some(STARTING)),
            StorageEvent::DriveMode(Some(ON)),
        ]);
        let leaves: Vec<_> = actions
            .iter()
            .filter(|action| matches!(action, StorageAction::Leave { .. }))
            .collect();
        assert_eq!(leaves, [&StorageAction::Leave { defer: true }; 2]);
        assert!(state.leaving());
    }

    #[test]
    fn storage_back_with_drive_mode_still_on_does_not_rearm() {
        // Available before OFF: wait for OFF before another leave can start.
        let (state, actions) = run(&[
            StorageEvent::DriveMode(Some(STARTING)),
            StorageEvent::Unavailable,
            StorageEvent::Available,
            StorageEvent::DriveMode(Some(ON)),
        ]);
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, StorageAction::Leave { .. }))
                .count(),
            1
        );
        assert!(!state.permits_launch());
    }

    #[test]
    fn a_charger_never_refuses_a_launch() {
        let (state, _) = run(&[StorageEvent::LikelyToUnmount]);
        assert!(state.permits_launch());
        assert!(state.permits_post_shutdown_work());
    }

    fn spawn(script: &str) -> Child {
        Command::new("sh").args(["-c", script]).spawn().unwrap()
    }

    fn term(child: &Child) {
        // SAFETY: plain kill(2) on our own child's pid.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
    }

    #[test]
    fn a_child_that_honours_sigterm_exits_within_the_budget() {
        let mut child = spawn("trap 'exit 0' TERM; while :; do sleep 0.05; done");
        std::thread::sleep(Duration::from_millis(100));
        term(&child);
        let outcome = wait_or_kill(
            &mut child,
            Duration::from_secs(5),
            Duration::from_secs(1),
            Duration::from_millis(10),
        );
        match outcome {
            StopOutcome::Exited { success, elapsed } => {
                assert!(success);
                assert!(elapsed < Duration::from_secs(5));
            }
            other => panic!("expected a graceful exit, got {other:?}"),
        }
    }

    #[test]
    fn a_child_that_ignores_sigterm_is_killed_within_a_bounded_time() {
        // Stands in for a child stuck saving to storage that is gone.
        let mut child = spawn("trap '' TERM; while :; do sleep 0.05; done");
        std::thread::sleep(Duration::from_millis(100));
        term(&child);
        let budget = Duration::from_millis(300);
        let started = Instant::now();
        let outcome = wait_or_kill(
            &mut child,
            budget,
            Duration::from_secs(1),
            Duration::from_millis(10),
        );
        assert!(matches!(outcome, StopOutcome::Killed { .. }), "{outcome:?}");
        assert!(started.elapsed() < budget + Duration::from_secs(1));
        assert!(child.try_wait().unwrap().is_some(), "reaped");
    }

    #[test]
    fn a_hung_helper_is_killed() {
        let started = Instant::now();
        let result = run_bounded(
            Command::new("sh").args(["-c", "sleep 30"]),
            Duration::from_millis(200),
        );
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(
            run_bounded(&mut Command::new("true"), HELPER_BUDGET),
            Ok(true)
        );
    }
}
