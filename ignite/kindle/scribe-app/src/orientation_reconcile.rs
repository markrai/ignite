//! Runtime orientation reconciliation (OR.2).
//!
//! The stock window manager can flip the framebuffer between the two supported portrait
//! rotations (3 and 1) while Ignite owns the panel (D0, 2026-12-21). Input mappings were derived
//! once at launch, so after a flip pen and finger landed on the point reflection of their target.
//!
//! Policy:
//! - The live framebuffer rotation (`FBIOGET_VSCREENINFO`) is the only authority. The
//!   `bma4xy_feature` sensor (PR #66 watcher) only *schedules* rotation reads; its values are
//!   never interpreted.
//! - Reads happen on sensor events (+30/+100/+300/+1000 ms, rescheduled by each event), at
//!   gesture admission (pen/finger Down) and before a gesture commits (pen/finger Up), and before
//!   a full re-present. There is no idle polling; while an unsupported rotation is held the panel
//!   is re-read every 250 ms for at most [`HOLD_LIMIT`].
//! - Pen and finger mappings are derived from one rotation value ([`apply_rotation`]), so they
//!   can never disagree.
//! - A supported change cancels every gesture in flight (screensaver contract: a wet stroke is
//!   abandoned, never committed), drops input queued before the re-present, and re-presents.
//! - An unsupported rotation with an unchanged memory layout pauses safely (no presents, input
//!   dropped) and exits cleanly after [`HOLD_LIMIT`]. A changed layout fences the framebuffer
//!   immediately and shuts down through the ordinary stop path.
//!
//! This module holds no notebook state; the notebook runtime and (OR.3) the reader each supply
//! their own gesture cancellation and re-present.

use std::time::{Duration, Instant};

use kindle_platform::gate_b;
use kindle_platform::{FbFixScreeninfo, FbVarScreeninfo, TouchContact};
use notebook_core::DeviceCalibration;

use crate::touch::{stylus_orientation_for_fb_rotate, TouchMapping};

/// Rotation reads after the newest sensor event. D0: every framebuffer flip landed 10–30 ms
/// after the last sensor event of a turn; the later reads cover a slow window manager.
pub(crate) const SENSOR_CHECKS: [Duration; 4] = [
    Duration::from_millis(30),
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(1000),
];
/// Re-read interval while an unsupported rotation is held (bounded by [`HOLD_LIMIT`]).
pub(crate) const HOLD_RECHECK: Duration = Duration::from_millis(250);
/// Approved decision 1: exit cleanly once an unsupported rotation persists this long.
pub(crate) const HOLD_LIMIT: Duration = Duration::from_secs(30);

/// What a fresh framebuffer read means relative to the snapshot Ignite mapped at launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FbState {
    /// Same memory layout, Gate B accepts the rotation.
    Supported(u32),
    /// Same memory layout (the mapping stays valid), but Gate B refuses the live state.
    Unsupported(String),
    /// The memory layout differs from the mapping (or could not be read): writing is unsafe.
    Unsafe(String),
}

/// Fields that define the mmap layout and Ignite's panel addressing.
fn layout_change(
    mapped_fix: &FbFixScreeninfo,
    mapped_var: &FbVarScreeninfo,
    fix: &FbFixScreeninfo,
    var: &FbVarScreeninfo,
) -> Option<String> {
    let fields = [
        ("xres", mapped_var.xres, var.xres),
        ("yres", mapped_var.yres, var.yres),
        ("xres_virtual", mapped_var.xres_virtual, var.xres_virtual),
        ("yres_virtual", mapped_var.yres_virtual, var.yres_virtual),
        (
            "bits_per_pixel",
            mapped_var.bits_per_pixel,
            var.bits_per_pixel,
        ),
        ("line_length", mapped_fix.line_length, fix.line_length),
        ("smem_len", mapped_fix.smem_len, fix.smem_len),
    ];
    let changed: Vec<String> = fields
        .iter()
        .filter(|(_, was, now)| was != now)
        .map(|(name, was, now)| format!("{name} {was}->{now}"))
        .collect();
    (!changed.is_empty()).then(|| changed.join(" "))
}

/// Var fields besides rotation that Gate B pins; equal to the mapped snapshot means the fixed
/// info need not be re-read (it only changes together with the variable info).
fn var_unchanged_except_rotate(mapped: &FbVarScreeninfo, var: &FbVarScreeninfo) -> bool {
    mapped.xres == var.xres
        && mapped.yres == var.yres
        && mapped.xres_virtual == var.xres_virtual
        && mapped.yres_virtual == var.yres_virtual
        && mapped.xoffset == var.xoffset
        && mapped.yoffset == var.yoffset
        && mapped.bits_per_pixel == var.bits_per_pixel
        && mapped.grayscale == var.grayscale
        && mapped.nonstd == var.nonstd
}

/// Classify a live read. `fix` is only called when the variable info differs from the mapped
/// snapshot in more than its rotation (one ioctl on the common path).
pub(crate) fn classify(
    mapped_fix: &FbFixScreeninfo,
    mapped_var: &FbVarScreeninfo,
    var: Result<FbVarScreeninfo, String>,
    fix: impl FnOnce() -> Result<FbFixScreeninfo, String>,
) -> FbState {
    let var = match var {
        Ok(v) => v,
        Err(e) => return FbState::Unsafe(format!("FBIOGET_VSCREENINFO failed: {e}")),
    };
    if var_unchanged_except_rotate(mapped_var, &var) && gate_b::rotate_is_accepted(var.rotate) {
        return FbState::Supported(var.rotate);
    }
    let fix = match fix() {
        Ok(f) => f,
        Err(e) => return FbState::Unsafe(format!("FBIOGET_FSCREENINFO failed: {e}")),
    };
    if let Some(change) = layout_change(mapped_fix, mapped_var, &fix, &var) {
        return FbState::Unsafe(format!("layout changed: {change}"));
    }
    match gate_b::check_preconditions(&fix, &var) {
        Ok(()) => FbState::Supported(var.rotate),
        Err(mismatches) => FbState::Unsupported(mismatches.join("; ")),
    }
}

/// Why a read was taken (logged; does not change the decision).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    Sensor,
    Hold,
    PenDown,
    PenUp,
    FingerDown,
    FingerUp,
    Present,
    #[cfg_attr(not(feature = "reader"), allow(dead_code))]
    ReaderEntry,
    #[cfg_attr(not(feature = "reader"), allow(dead_code))]
    ReaderReturn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The mapping in use still matches the panel.
    Current,
    /// Supported rotation changed; the mapping must switch to `to`.
    Changed {
        from: u32,
        to: u32,
        epoch: u64,
    },
    /// Unsupported rotation, layout intact: pause (no presents, no input).
    HoldEntered {
        reason: String,
    },
    HoldContinues,
    /// A supported rotation returned. `changed` = it differs from the mapping in use.
    HoldReleased {
        rotate: u32,
        changed: bool,
        epoch: u64,
    },
    /// [`HOLD_LIMIT`] elapsed while unsupported; the framebuffer is now off limits.
    HoldExpired {
        reason: String,
    },
    /// The layout changed; the framebuffer is off limits immediately.
    Unsafe {
        reason: String,
    },
}

/// Owns the current input rotation and the read schedule. One per runtime session.
#[derive(Debug)]
pub(crate) struct Reconciler {
    mapped_fix: FbFixScreeninfo,
    mapped_var: FbVarScreeninfo,
    rotate: u32,
    epoch: u64,
    sensor_at: Option<Instant>,
    next_sensor_check: usize,
    hold_since: Option<Instant>,
    last_hold_check: Option<Instant>,
    fenced: bool,
    pub(crate) reads: u64,
    pub(crate) changes: u64,
    pub(crate) holds: u64,
}

impl Reconciler {
    /// Built from the launch snapshot Gate B validated and the mapping was opened with
    /// (no extra ioctl at startup).
    pub(crate) fn new(mapped_fix: FbFixScreeninfo, mapped_var: FbVarScreeninfo) -> Self {
        Self {
            mapped_fix,
            mapped_var,
            rotate: mapped_var.rotate,
            epoch: 0,
            sensor_at: None,
            next_sensor_check: SENSOR_CHECKS.len(),
            hold_since: None,
            last_hold_check: None,
            fenced: false,
            reads: 0,
            changes: 0,
            holds: 0,
        }
    }

    pub(crate) fn rotate(&self) -> u32 {
        self.rotate
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn holding(&self) -> bool {
        self.hold_since.is_some()
    }

    pub(crate) fn fenced(&self) -> bool {
        self.fenced
    }

    /// No present may run: an unsupported rotation is held, or the framebuffer is fenced.
    pub(crate) fn presents_blocked(&self) -> bool {
        self.holding() || self.fenced
    }

    /// A sensor event arrived: restart the read schedule from it.
    pub(crate) fn on_sensor(&mut self, now: Instant) {
        self.sensor_at = Some(now);
        self.next_sensor_check = 0;
    }

    /// Whether a scheduled read is due. Pure comparison; no I/O.
    pub(crate) fn check_due(&self, now: Instant) -> bool {
        if self.fenced {
            return false;
        }
        if self.hold_since.is_some() {
            return self
                .last_hold_check
                .is_none_or(|last| now.saturating_duration_since(last) >= HOLD_RECHECK);
        }
        match (self.sensor_at, SENSOR_CHECKS.get(self.next_sensor_check)) {
            (Some(at), Some(offset)) => now >= at + *offset,
            _ => false,
        }
    }

    fn consume_schedule(&mut self, now: Instant) {
        if let Some(at) = self.sensor_at {
            while SENSOR_CHECKS
                .get(self.next_sensor_check)
                .is_some_and(|offset| now >= at + *offset)
            {
                self.next_sensor_check += 1;
            }
        }
        if self.hold_since.is_some() {
            self.last_hold_check = Some(now);
        }
    }

    /// Classify one live read (taken by the caller) and advance the state.
    pub(crate) fn observe(&mut self, now: Instant, state: FbState) -> Outcome {
        if self.fenced {
            return Outcome::Current;
        }
        self.reads += 1;
        self.consume_schedule(now);
        match state {
            FbState::Unsafe(reason) => {
                self.fenced = true;
                Outcome::Unsafe { reason }
            }
            FbState::Supported(rotate) => {
                if self.hold_since.take().is_some() {
                    self.last_hold_check = None;
                    let changed = rotate != self.rotate;
                    self.rotate = rotate;
                    self.epoch += 1;
                    if changed {
                        self.changes += 1;
                    }
                    Outcome::HoldReleased {
                        rotate,
                        changed,
                        epoch: self.epoch,
                    }
                } else if rotate != self.rotate {
                    let from = std::mem::replace(&mut self.rotate, rotate);
                    self.epoch += 1;
                    self.changes += 1;
                    Outcome::Changed {
                        from,
                        to: rotate,
                        epoch: self.epoch,
                    }
                } else {
                    Outcome::Current
                }
            }
            FbState::Unsupported(reason) => match self.hold_since {
                None => {
                    self.hold_since = Some(now);
                    self.last_hold_check = Some(now);
                    self.holds += 1;
                    Outcome::HoldEntered { reason }
                }
                Some(since) if now.saturating_duration_since(since) >= HOLD_LIMIT => {
                    self.fenced = true;
                    Outcome::HoldExpired { reason }
                }
                Some(_) => Outcome::HoldContinues,
            },
        }
    }

    /// One read through the caller's framebuffer queries.
    pub(crate) fn check(
        &mut self,
        now: Instant,
        var: impl FnOnce() -> Result<FbVarScreeninfo, String>,
        fix: impl FnOnce() -> Result<FbFixScreeninfo, String>,
    ) -> Outcome {
        if self.fenced {
            return Outcome::Current;
        }
        let state = classify(&self.mapped_fix, &self.mapped_var, var(), fix);
        self.observe(now, state)
    }
}

/// When the runtime re-presents after an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Redraw {
    /// Nothing to present (no change, or presenting is forbidden).
    None,
    /// Present as soon as the runtime is idle.
    Now,
    /// A sensor settle repaint (PR #66) is already pending: that single present serves both.
    AtSettle,
    /// The screensaver owns the panel; its restore re-presents.
    OnRestore,
}

/// What the runtime must do for one outcome. Kept pure so the policy is testable on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Cancel every gesture in flight (wet stroke abandoned, never committed) and clear any
    /// command resolved from earlier input.
    pub cancel_gestures: bool,
    /// Switch pen and finger mapping to this rotation.
    pub apply_rotation: Option<u32>,
    /// Treat the panel as not showing Ignite (input consumed until the re-present).
    pub quarantine: bool,
    pub redraw: Redraw,
    /// Fence the framebuffer, then stop the session through the ordinary stop path.
    pub fence_and_stop: bool,
}

impl Plan {
    const NOTHING: Plan = Plan {
        cancel_gestures: false,
        apply_rotation: None,
        quarantine: false,
        redraw: Redraw::None,
        fence_and_stop: false,
    };

    pub(crate) fn is_nothing(&self) -> bool {
        *self == Self::NOTHING
    }
}

/// `asleep`: the screensaver owns the panel. `settle_pending`: a PR #66 settle repaint is due.
pub(crate) fn plan(outcome: &Outcome, asleep: bool, settle_pending: bool) -> Plan {
    let redraw_for_change = if asleep {
        Redraw::OnRestore
    } else if settle_pending {
        Redraw::AtSettle
    } else {
        Redraw::Now
    };
    match outcome {
        Outcome::Current | Outcome::HoldContinues => Plan::NOTHING,
        Outcome::Changed { to, .. } => Plan {
            cancel_gestures: true,
            apply_rotation: Some(*to),
            quarantine: !asleep,
            redraw: redraw_for_change,
            fence_and_stop: false,
        },
        Outcome::HoldEntered { .. } => Plan {
            cancel_gestures: true,
            apply_rotation: None,
            quarantine: !asleep,
            redraw: Redraw::None,
            fence_and_stop: false,
        },
        Outcome::HoldReleased {
            rotate, changed, ..
        } => Plan {
            cancel_gestures: true,
            apply_rotation: changed.then_some(*rotate),
            quarantine: !asleep,
            // The stock layer may have repainted during the hold: always re-present.
            redraw: if asleep {
                Redraw::OnRestore
            } else {
                Redraw::Now
            },
            fence_and_stop: false,
        },
        Outcome::HoldExpired { .. } | Outcome::Unsafe { .. } => Plan {
            cancel_gestures: true,
            apply_rotation: None,
            quarantine: false,
            redraw: Redraw::None,
            fence_and_stop: true,
        },
    }
}

/// Derive pen and finger mapping from one rotation; either both change or neither does.
pub(crate) fn apply_rotation(
    rotate: u32,
    cal: &mut DeviceCalibration,
    touch: Option<&mut TouchMapping>,
) -> Result<(), String> {
    let orientation = stylus_orientation_for_fb_rotate(rotate)?;
    let mapping = match touch.as_deref() {
        Some(m) => Some(m.with_rotation(rotate)?),
        None => None,
    };
    cal.orientation = orientation;
    if let (Some(slot), Some(mapping)) = (touch, mapping) {
        *slot = mapping;
    }
    Ok(())
}

/// Input queued before a re-present was read under the old panel content and is dropped.
///
/// Both pumps are FIFO channels filled by their reader threads, so the items queued at the
/// moment of the re-present are exactly the next `backlog` items consumed. Counting avoids any
/// comparison between the pen (monotonic) and touch (realtime) kernel clocks.
#[derive(Debug, Default)]
pub(crate) struct StaleInput {
    stylus: usize,
    touch: usize,
    pub(crate) dropped_stylus: u64,
    pub(crate) dropped_touch: u64,
}

impl StaleInput {
    pub(crate) fn arm(&mut self, stylus_backlog: usize, touch_backlog: usize) {
        self.stylus = stylus_backlog;
        self.touch = touch_backlog;
    }

    /// Call once per consumed stylus item; true = it was queued before the boundary.
    pub(crate) fn stylus_item(&mut self) -> bool {
        let stale = self.stylus > 0;
        self.stylus = self.stylus.saturating_sub(1);
        stale
    }

    /// Call once per consumed touch item; true = it was queued before the boundary.
    pub(crate) fn touch_item(&mut self) -> bool {
        let stale = self.touch > 0;
        self.touch = self.touch.saturating_sub(1);
        stale
    }
}

/// A finger frame that starts (first contact) or ends (last lift) a gesture: the admission and
/// commit points where the rotation is re-read. Moves in between are never checked.
pub(crate) fn finger_edge(contact_was_down: bool, contacts: &[TouchContact]) -> bool {
    contact_was_down == contacts.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_ui::UiState;
    use crate::touch::{FingerAction, TouchArbiter};
    use crate::ui_gfx::{panel_geo, UiPoint};
    use kindle_platform::{ACCEPTED_ROTATE_CW, EXPECTED_ROTATE};
    use notebook_core::{portrait_wacom_calibration, DevicePoint, Orientation};

    fn snapshot(rotate: u32) -> (FbFixScreeninfo, FbVarScreeninfo) {
        let mut id = [0u8; 16];
        id[..9].copy_from_slice(b"hwtcon_v2");
        let fix = FbFixScreeninfo {
            id,
            line_length: gate_b::EXPECTED_LINE_LENGTH,
            smem_len: gate_b::EXPECTED_SMEM_LEN,
            ..Default::default()
        };
        let var = FbVarScreeninfo {
            xres: gate_b::EXPECTED_XRES,
            yres: gate_b::EXPECTED_YRES,
            xres_virtual: gate_b::EXPECTED_XRES_VIRTUAL,
            yres_virtual: gate_b::EXPECTED_YRES_VIRTUAL,
            bits_per_pixel: gate_b::EXPECTED_BPP,
            grayscale: gate_b::EXPECTED_GRAYSCALE,
            nonstd: gate_b::EXPECTED_NONSTD,
            rotate,
            ..Default::default()
        };
        assert!(
            gate_b::check_preconditions(&fix, &var).is_ok() || !gate_b::rotate_is_accepted(rotate)
        );
        (fix, var)
    }

    fn reconciler(rotate: u32) -> Reconciler {
        let (fix, var) = snapshot(rotate);
        Reconciler::new(fix, var)
    }

    /// Live read returning `var`/`fix` built from the launch snapshot.
    fn read(
        r: &mut Reconciler,
        now: Instant,
        var: FbVarScreeninfo,
        fix: FbFixScreeninfo,
    ) -> Outcome {
        r.check(now, || Ok(var), || Ok(fix))
    }

    fn read_rotate(r: &mut Reconciler, now: Instant, rotate: u32) -> Outcome {
        let (fix, var) = snapshot(rotate);
        read(r, now, var, fix)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    // ------------------------------------------------------------------ classification

    #[test]
    fn supported_rotations_take_the_one_ioctl_path() {
        let (fix, var) = snapshot(EXPECTED_ROTATE);
        for rotate in [EXPECTED_ROTATE, ACCEPTED_ROTATE_CW] {
            let live = FbVarScreeninfo { rotate, ..var };
            let state = classify(&fix, &var, Ok(live), || panic!("fix must not be read"));
            assert_eq!(state, FbState::Supported(rotate));
        }
    }

    #[test]
    fn landscape_with_same_layout_is_unsupported_not_unsafe() {
        let (fix, var) = snapshot(EXPECTED_ROTATE);
        for rotate in [0, 2, 7] {
            let live = FbVarScreeninfo { rotate, ..var };
            match classify(&fix, &var, Ok(live), || Ok(fix)) {
                FbState::Unsupported(reason) => assert!(reason.contains("rotate"), "{reason}"),
                other => panic!("rotate={rotate}: {other:?}"),
            }
        }
        // A non-layout Gate B field (pan offset) is also a pause, not a fence.
        let live = FbVarScreeninfo {
            yoffset: 2480,
            ..var
        };
        assert!(matches!(
            classify(&fix, &var, Ok(live), || Ok(fix)),
            FbState::Unsupported(_)
        ));
    }

    #[test]
    fn any_layout_change_is_unsafe() {
        let (fix, var) = snapshot(EXPECTED_ROTATE);
        let swapped = FbVarScreeninfo {
            xres: var.yres,
            yres: var.xres,
            rotate: 0,
            ..var
        };
        assert!(
            matches!(classify(&fix, &var, Ok(swapped), || Ok(fix)), FbState::Unsafe(r) if r.contains("xres"))
        );
        let stride = FbFixScreeninfo {
            line_length: 2496,
            ..fix
        };
        let live = FbVarScreeninfo { rotate: 0, ..var };
        assert!(
            matches!(classify(&fix, &var, Ok(live), || Ok(stride)), FbState::Unsafe(r) if r.contains("line_length"))
        );
        let smem = FbFixScreeninfo {
            smem_len: fix.smem_len / 2,
            ..fix
        };
        let bpp = FbVarScreeninfo {
            bits_per_pixel: 16,
            ..var
        };
        assert!(matches!(
            classify(&fix, &var, Ok(bpp), || Ok(smem)),
            FbState::Unsafe(_)
        ));
        assert!(matches!(
            classify(&fix, &var, Err("EIO".into()), || Ok(fix)),
            FbState::Unsafe(_)
        ));
        assert!(matches!(
            classify(
                &fix,
                &var,
                Ok(FbVarScreeninfo { rotate: 0, ..var }),
                || Err("EIO".into())
            ),
            FbState::Unsafe(_)
        ));
    }

    // ------------------------------------------------------------------ reconciler

    /// H23 / D2: launched at 1 (the Dec 11 incident), the panel later flips to 3.
    #[test]
    fn launch_at_1_then_flip_to_3_reconciles() {
        let t = Instant::now();
        let mut r = reconciler(ACCEPTED_ROTATE_CW);
        assert_eq!(r.rotate(), ACCEPTED_ROTATE_CW);
        assert_eq!(read_rotate(&mut r, t, ACCEPTED_ROTATE_CW), Outcome::Current);
        assert_eq!(
            read_rotate(&mut r, t, EXPECTED_ROTATE),
            Outcome::Changed {
                from: ACCEPTED_ROTATE_CW,
                to: EXPECTED_ROTATE,
                epoch: 1
            }
        );
        assert_eq!(r.rotate(), EXPECTED_ROTATE);
        assert_eq!(read_rotate(&mut r, t, EXPECTED_ROTATE), Outcome::Current);
    }

    /// Repeated flips: every change is reported once with a new epoch.
    #[test]
    fn repeated_flips_each_advance_the_epoch() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        let mut expected = 0;
        for rotate in [1, 3, 1, 1, 3, 3, 1] {
            let previous = r.rotate();
            let out = read_rotate(&mut r, t, rotate);
            if rotate == previous {
                assert_eq!(out, Outcome::Current);
                continue;
            }
            expected += 1;
            assert_eq!(
                out,
                Outcome::Changed {
                    from: previous,
                    to: rotate,
                    epoch: expected
                }
            );
        }
        assert_eq!(r.changes, 5);
        assert_eq!(r.epoch(), 5);
    }

    /// H12/H13/H17: sensor events only schedule reads; a burst restarts the schedule from the
    /// newest event, the schedule ends after +1000 ms, and nothing is due without events.
    #[test]
    fn sensor_schedule_is_bounded_and_restarts_on_each_event() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        assert!(
            !r.check_due(t + Duration::from_secs(3600)),
            "no idle polling"
        );
        r.on_sensor(t);
        assert!(!r.check_due(t + ms(29)));
        assert!(r.check_due(t + ms(30)));
        // A second event inside the burst moves the schedule.
        r.on_sensor(t + ms(20));
        assert!(!r.check_due(t + ms(49)));
        let mut due = Vec::new();
        let mut now = t + ms(20);
        while now < t + ms(5000) {
            if r.check_due(now) {
                due.push(now.duration_since(t + ms(20)).as_millis());
                assert_eq!(read_rotate(&mut r, now, EXPECTED_ROTATE), Outcome::Current);
            }
            now += ms(1);
        }
        assert_eq!(due, vec![30, 100, 300, 1000]);
        assert_eq!(r.reads, 4);
        assert_eq!(
            r.changes, 0,
            "handling without a flip never changes the mapping"
        );
    }

    /// A late read (loop was busy) consumes every offset already passed: one read, not four.
    #[test]
    fn late_read_consumes_all_passed_offsets() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        r.on_sensor(t);
        assert_eq!(
            read_rotate(&mut r, t + ms(400), EXPECTED_ROTATE),
            Outcome::Current
        );
        assert!(!r.check_due(t + ms(999)));
        assert!(r.check_due(t + ms(1000)));
    }

    /// H20: a missed sensor event. No read is scheduled, so the first Down's admission read is
    /// what detects the flip (and that Down is rejected by the caller).
    #[test]
    fn missed_sensor_event_is_caught_at_the_next_down() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        assert!(!r.check_due(t + ms(5000)));
        let out = read_rotate(&mut r, t + ms(5000), ACCEPTED_ROTATE_CW);
        assert!(matches!(out, Outcome::Changed { to: 1, .. }));
        let p = plan(&out, false, false);
        assert!(p.cancel_gestures && p.quarantine);
        assert_eq!(
            p.redraw,
            Redraw::Now,
            "no settle repaint is pending: present now"
        );
    }

    /// H14: unsupported → hold (re-read every 250 ms) → back to supported releases and redraws.
    #[test]
    fn unsupported_rotation_holds_and_releases() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        let out = read_rotate(&mut r, t, 0);
        assert!(matches!(out, Outcome::HoldEntered { .. }));
        let p = plan(&out, false, false);
        assert!(p.cancel_gestures && p.quarantine && !p.fence_and_stop);
        assert_eq!(p.redraw, Redraw::None);
        assert!(r.presents_blocked());
        assert!(!r.check_due(t + ms(249)));
        assert!(r.check_due(t + ms(250)));
        assert_eq!(read_rotate(&mut r, t + ms(250), 2), Outcome::HoldContinues);
        let out = read_rotate(&mut r, t + ms(600), ACCEPTED_ROTATE_CW);
        assert_eq!(
            out,
            Outcome::HoldReleased {
                rotate: ACCEPTED_ROTATE_CW,
                changed: true,
                epoch: 1
            }
        );
        let p = plan(&out, false, false);
        assert_eq!(p.apply_rotation, Some(ACCEPTED_ROTATE_CW));
        assert_eq!(p.redraw, Redraw::Now);
        assert!(!r.presents_blocked());
        assert!(
            !r.check_due(t + ms(5000)),
            "hold re-reads stop after release"
        );
    }

    /// Decision 1: 30 s of unsupported rotation (layout intact) exits; then no further reads.
    #[test]
    fn hold_expires_after_thirty_seconds_and_fences() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        assert!(matches!(
            read_rotate(&mut r, t, 0),
            Outcome::HoldEntered { .. }
        ));
        assert_eq!(
            read_rotate(&mut r, t + HOLD_LIMIT - ms(1), 0),
            Outcome::HoldContinues
        );
        let out = read_rotate(&mut r, t + HOLD_LIMIT, 0);
        assert!(matches!(out, Outcome::HoldExpired { .. }));
        assert!(plan(&out, false, false).fence_and_stop);
        assert!(r.fenced() && r.presents_blocked());
        assert!(!r.check_due(t + HOLD_LIMIT + ms(250)));
        let reads = r.reads;
        assert_eq!(
            r.check(t, || panic!("no ioctl once fenced"), || panic!()),
            Outcome::Current
        );
        assert_eq!(r.reads, reads);
    }

    /// Decision 1, second half: a layout change fences immediately, whatever the state.
    #[test]
    fn layout_change_fences_immediately() {
        let t = Instant::now();
        let mut r = reconciler(EXPECTED_ROTATE);
        let (fix, var) = snapshot(0);
        let landscape = FbVarScreeninfo {
            xres: var.yres,
            yres: var.xres,
            ..var
        };
        let out = read(&mut r, t, landscape, fix);
        assert!(matches!(&out, Outcome::Unsafe { reason } if reason.contains("xres")));
        let p = plan(&out, false, true);
        assert!(p.fence_and_stop && p.cancel_gestures);
        assert_eq!(
            p.redraw,
            Redraw::None,
            "nothing may be presented on the way out"
        );
        assert!(r.presents_blocked());
    }

    // ------------------------------------------------------------------ plan

    /// One full refresh per sensor-driven turn: the PR #66 settle repaint is the re-present.
    #[test]
    fn sensor_driven_change_redraws_once_at_settle() {
        let out = Outcome::Changed {
            from: 3,
            to: 1,
            epoch: 1,
        };
        assert_eq!(plan(&out, false, true).redraw, Redraw::AtSettle);
        assert_eq!(plan(&out, false, false).redraw, Redraw::Now);
    }

    /// H11 / suspend-resume: a flip while the screensaver owns the panel swaps the mapping but
    /// never presents and never quarantines over the screensaver; the restore re-presents.
    #[test]
    fn change_while_asleep_swaps_only() {
        let out = Outcome::Changed {
            from: 3,
            to: 1,
            epoch: 1,
        };
        let p = plan(&out, true, true);
        assert_eq!(p.apply_rotation, Some(1));
        assert!(!p.quarantine);
        assert_eq!(p.redraw, Redraw::OnRestore);
        let released = Outcome::HoldReleased {
            rotate: 3,
            changed: false,
            epoch: 2,
        };
        assert_eq!(plan(&released, true, false).redraw, Redraw::OnRestore);
        assert!(plan(&Outcome::Current, false, true).is_nothing());
        assert!(plan(&Outcome::HoldContinues, false, true).is_nothing());
    }

    // ------------------------------------------------------------------ mapping

    /// H1/H3/H4: one rotation value drives both pen and finger; a fixed physical spot lands on
    /// the same logical point in either orientation.
    #[test]
    fn pen_and_finger_switch_together() {
        let g = panel_geo();
        let mut cal = portrait_wacom_calibration();
        let mut touch =
            TouchMapping::for_rotation((0, 4095), (0, 4095), &g, EXPECTED_ROTATE).unwrap();
        let top_left = touch.map(0, 0).unwrap();
        cal.orientation = Orientation::Portrait0;
        let pen_top_left = cal.to_page(DevicePoint::new(cal.device_min_x, cal.device_min_y));

        apply_rotation(ACCEPTED_ROTATE_CW, &mut cal, Some(&mut touch)).unwrap();
        assert_eq!(cal.orientation, Orientation::Portrait180);
        // The device's (0,0) corner is now physically at the opposite end of the panel.
        assert_eq!(
            touch.map(0, 0).unwrap(),
            UiPoint {
                x: g.xres - 1,
                y: g.yres - 1
            }
        );
        assert_eq!(touch.map(4095, 4095).unwrap(), top_left);
        let pen_far = cal.to_page(DevicePoint::new(cal.device_max_x, cal.device_max_y));
        assert!(
            (pen_far.x - pen_top_left.x).abs() < 1.0 && (pen_far.y - pen_top_left.y).abs() < 1.0
        );

        apply_rotation(EXPECTED_ROTATE, &mut cal, Some(&mut touch)).unwrap();
        assert_eq!(cal.orientation, Orientation::Portrait0);
        assert_eq!(touch.map(0, 0).unwrap(), top_left);
    }

    #[test]
    fn unsupported_rotation_changes_neither_mapping() {
        let g = panel_geo();
        let mut cal = portrait_wacom_calibration();
        let mut touch =
            TouchMapping::for_rotation((0, 4095), (0, 4095), &g, ACCEPTED_ROTATE_CW).unwrap();
        cal.orientation = Orientation::Portrait180;
        let before = touch;
        assert!(apply_rotation(0, &mut cal, Some(&mut touch)).is_err());
        assert_eq!(cal.orientation, Orientation::Portrait180);
        assert_eq!(touch, before);
        // Pen-only sessions (no touch) still switch the pen.
        apply_rotation(EXPECTED_ROTATE, &mut cal, None).unwrap();
        assert_eq!(cal.orientation, Orientation::Portrait0);
    }

    // ------------------------------------------------------------------ stale input

    /// H9: exactly the items queued at the re-present are dropped; later ones pass.
    #[test]
    fn queued_items_at_the_boundary_are_dropped() {
        let mut s = StaleInput::default();
        assert!(
            !s.stylus_item() && !s.touch_item(),
            "nothing armed, nothing dropped"
        );
        s.arm(2, 3);
        assert!(s.stylus_item());
        assert!(s.stylus_item());
        assert!(!s.stylus_item());
        assert!(s.touch_item() && s.touch_item() && s.touch_item());
        assert!(!s.touch_item());
        // Re-arming replaces (never accumulates across) boundaries.
        s.arm(1, 0);
        s.arm(0, 0);
        assert!(!s.stylus_item());
    }

    #[test]
    fn finger_edges_are_first_contact_and_last_lift() {
        let c = [TouchContact::default()];
        assert!(finger_edge(false, &c), "first contact");
        assert!(!finger_edge(true, &c), "move");
        assert!(finger_edge(true, &[]), "last lift");
        assert!(!finger_edge(false, &[]), "idle empty frame");
    }

    // ------------------------------------------------------------------ gestures across a flip

    fn finger(x: u32, y: u32) -> TouchContact {
        TouchContact {
            x: Some(x as i32),
            y: Some(y as i32),
            ..TouchContact::default()
        }
    }

    /// H8/H19: a finger Down admitted before the flip, flip detected (sensor read), lift after:
    /// the cancellation leaves no tap, and a fresh tap afterwards works under the new mapping.
    #[test]
    fn finger_down_before_flip_never_taps_after_it() {
        let g = panel_geo();
        let ui = UiState::launch_home(0, 3);
        let mapping = TouchMapping::new((0, 1859), (0, 2479), &g).unwrap();
        let mut arb = TouchArbiter::default();
        assert_eq!(
            arb.on_frame(&[finger(900, 1200)], &mapping, 0, true, &ui, &g),
            None
        );
        // Flip detected: the runtime's cancel step.
        let mut r = reconciler(EXPECTED_ROTATE);
        let out = read_rotate(&mut r, Instant::now(), ACCEPTED_ROTATE_CW);
        assert!(plan(&out, false, true).cancel_gestures);
        arb.cancel();
        let _ = arb.take_cancelled_action();
        let mapping = mapping.with_rotation(ACCEPTED_ROTATE_CW).unwrap();
        let lifted = arb.on_frame(&[], &mapping, 60, true, &ui, &g);
        assert!(!matches!(lifted, Some(FingerAction::Tap(_))), "{lifted:?}");
        // Fresh contact after the re-present: an ordinary tap again.
        let _ = arb.on_frame(&[finger(900, 1200)], &mapping, 500, true, &ui, &g);
        let tap = arb.on_frame(&[], &mapping, 560, true, &ui, &g);
        assert!(matches!(tap, Some(FingerAction::Tap(_))), "{tap:?}");
    }
}
