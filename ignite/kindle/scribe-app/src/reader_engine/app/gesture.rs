use kindle_platform::TouchFrame;

use crate::touch::{TouchMapping, SWIPE_MAX_MS, TAP_MAX_MS, TAP_MAX_TRAVEL_PX};
use crate::ui_gfx::UiPoint;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Tap { start: UiPoint, end: UiPoint },
    Swipe { start: UiPoint, end: UiPoint },
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    slot: usize,
    id: i32,
    since: u64,
    start: Option<UiPoint>,
    last: Option<UiPoint>,
    max_x: u32,
    max_y: u32,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Idle,
    Tracking(Contact),
    Poisoned,
}

pub struct Tracker {
    state: State,
    swipe_min: u32,
    tap_max: u32,
}

impl Tracker {
    pub fn new(width: u32) -> Self {
        Self {
            state: State::Poisoned,
            swipe_min: (width / 5).max(1),
            tap_max: (width / 36).clamp(1, TAP_MAX_TRAVEL_PX),
        }
    }

    pub fn reset(&mut self, all_up: bool) {
        self.state = if all_up {
            State::Idle
        } else {
            State::Poisoned
        };
    }

    pub fn poison_active(&mut self) {
        if !matches!(self.state, State::Idle) {
            self.state = State::Poisoned;
        }
    }

    #[cfg(test)]
    fn idle(&self) -> bool {
        matches!(self.state, State::Idle)
    }

    pub fn frame(
        &mut self,
        frame: &TouchFrame,
        mapping: &TouchMapping,
        now_ms: u64,
        blocked: bool,
    ) -> Option<Gesture> {
        if frame.contacts.is_empty() {
            let previous = std::mem::replace(&mut self.state, State::Idle);
            let State::Tracking(mut contact) = previous else {
                return None;
            };
            if blocked || frame.lifts.len() != 1 {
                return None;
            }
            let lift = frame.lifts[0];
            if lift.slot != contact.slot || lift.tracking_id != contact.id {
                return None;
            }
            if let (Some(x), Some(y)) = (lift.x, lift.y) {
                contact.update(mapping.map(x, y)?);
            }
            let start = contact.start?;
            let end = contact.last?;
            let duration = now_ms.checked_sub(contact.since)?;
            let dx = start.x.abs_diff(end.x);
            let dy = start.y.abs_diff(end.y);
            if duration <= TAP_MAX_MS
                && contact.max_x <= self.tap_max
                && contact.max_y <= self.tap_max
            {
                return Some(Gesture::Tap { start, end });
            }
            if duration <= SWIPE_MAX_MS
                && dx >= self.swipe_min
                && dx >= dy.saturating_mul(2)
                && dx >= contact.max_y.saturating_mul(2)
                && dx.saturating_add(self.tap_max) >= contact.max_x
            {
                return Some(Gesture::Swipe { start, end });
            }
            return None;
        }

        if blocked || frame.contacts.len() != 1 || !frame.lifts.is_empty() {
            self.state = State::Poisoned;
            return None;
        }
        let current = frame.contacts[0];
        if current.palm || current.tracking_id < 0 {
            self.state = State::Poisoned;
            return None;
        }
        if matches!(self.state, State::Idle) {
            self.state = State::Tracking(Contact {
                slot: current.slot,
                id: current.tracking_id,
                since: now_ms,
                start: None,
                last: None,
                max_x: 0,
                max_y: 0,
            });
        }
        let State::Tracking(contact) = &mut self.state else {
            return None;
        };
        if contact.slot != current.slot || contact.id != current.tracking_id || now_ms < contact.since
        {
            self.state = State::Poisoned;
            return None;
        }
        if let (Some(x), Some(y)) = (current.x, current.y) {
            if let Some(point) = mapping.map(x, y) {
                contact.update(point);
            } else {
                self.state = State::Poisoned;
            }
        } else if contact.start.is_some() {
            self.state = State::Poisoned;
        }
        None
    }
}

impl Contact {
    fn update(&mut self, point: UiPoint) {
        let start = *self.start.get_or_insert(point);
        self.last = Some(point);
        self.max_x = self.max_x.max(start.x.abs_diff(point.x));
        self.max_y = self.max_y.max(start.y.abs_diff(point.y));
    }
}

#[cfg(test)]
mod tests;
