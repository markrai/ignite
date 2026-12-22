//! Detect Kindle orientation events that can repaint the stock X11 layer over Ignite.
//!
//! Ignite is registered upright-only and draws directly into `/dev/fb0`. On Scribe FW 5.18.6,
//! the stock window manager can still repaint its white background window after an accelerometer
//! orientation interrupt without sending Ignite an app lifecycle or framebuffer-rotation event.
//! The dedicated `bma4xy_feature` evdev node reports those interrupts as `ABS_PRESSURE` values.
//! This observer never grabs the node; the runtime debounces events and reconstructs its current
//! view after the stock relayout settles.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kindle_platform::codes::{abs, ev};
use kindle_platform::{decode_native, RawInputEvent, INPUT_EVENT_SIZE};

const DEVICE_NAME: &str = "bma4xy_feature";
const SYS_CLASS_INPUT: &str = "/sys/class/input";
const DEV_INPUT: &str = "/dev/input";

/// Delay after the newest sensor event before Ignite retakes the panel.
pub(crate) const SETTLE: Duration = Duration::from_millis(1200);

fn orientation_value(event: RawInputEvent) -> Option<i32> {
    (event.ev_type == ev::ABS && event.code == abs::PRESSURE).then_some(event.value)
}

fn device_path() -> Option<String> {
    device_path_in(Path::new(SYS_CLASS_INPUT), Path::new(DEV_INPUT))
}

/// Resolve the event node by its kernel-reported name; event numbering is never assumed.
fn device_path_in(sys_class_input: &Path, dev_input: &Path) -> Option<String> {
    let mut entries: Vec<_> = fs::read_dir(sys_class_input).ok()?.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_name = entry.file_name();
        let Some(event) = file_name.to_str() else {
            continue;
        };
        if !event.starts_with("event") {
            continue;
        }
        let Ok(name) = fs::read_to_string(entry.path().join("device/name")) else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(DEVICE_NAME) {
            let path = dev_input.join(event);
            if path.exists() {
                return Some(path.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Non-grabbing observer for the Kindle orientation feature node.
pub(crate) struct Watcher {
    latest: Arc<Mutex<Option<i32>>>,
}

#[derive(Default)]
pub(crate) struct Repaint {
    due: Option<Instant>,
}

impl Repaint {
    pub(crate) fn observe(&mut self, now: Instant, display_valid: bool, latest: Option<i32>) {
        if !display_valid {
            self.clear();
        } else if latest.is_some() {
            self.due = Some(now + SETTLE);
        }
    }

    /// A settle repaint is scheduled (OR.2 folds an orientation re-present into it).
    pub(crate) fn pending(&self) -> bool {
        self.due.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.due = None;
    }

    pub(crate) fn take_due(&mut self, now: Instant, eligible: bool) -> bool {
        if eligible && self.due.is_some_and(|due| now >= due) {
            self.clear();
            true
        } else {
            false
        }
    }
}

impl Watcher {
    /// `None` on hosts or Kindle firmware without the confirmed feature node.
    pub(crate) fn start() -> Option<Self> {
        let path = device_path()?;
        let mut input = match File::open(&path) {
            Ok(input) => input,
            Err(error) => {
                println!("orientation_watch=unavailable path={path} reason={error}");
                return None;
            }
        };
        let latest = Arc::new(Mutex::new(None));
        let slot = Arc::downgrade(&latest);
        let thread_path = path.clone();
        std::thread::Builder::new()
            .name("orientation-watch".into())
            .spawn(move || loop {
                let mut record = [0u8; INPUT_EVENT_SIZE];
                if let Err(error) = input.read_exact(&mut record) {
                    println!("orientation_watch=stopped path={thread_path} reason={error}");
                    return;
                }
                let Some(slot) = slot.upgrade() else {
                    return;
                };
                let Some(event) = decode_native(&record) else {
                    continue;
                };
                if let Some(value) = orientation_value(event) {
                    let Ok(mut latest) = slot.lock() else {
                        return;
                    };
                    *latest = Some(value);
                }
            })
            .map_err(|error| {
                println!("orientation_watch=unavailable path={path} reason={error}");
            })
            .ok()?;
        println!("orientation_watch=started path={path}");
        Some(Self { latest })
    }

    pub(crate) fn take_latest(&self) -> Option<i32> {
        self.latest.lock().ok()?.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kindle_platform::KernelTimestamp;

    fn record(ev_type: u16, code: u16, value: i32) -> RawInputEvent {
        RawInputEvent {
            time: KernelTimestamp::default(),
            ev_type,
            code,
            value,
        }
    }

    #[test]
    fn only_orientation_feature_records_trigger_repaint() {
        assert_eq!(
            orientation_value(record(ev::ABS, abs::PRESSURE, 2)),
            Some(2)
        );
        assert_eq!(orientation_value(record(ev::ABS, abs::X, 2)), None);
        assert_eq!(orientation_value(record(ev::SYN, 0, 0)), None);
    }

    #[test]
    fn repaint_debounces_and_survives_busy_ui() {
        let start = Instant::now();
        let mut repaint = Repaint::default();
        repaint.observe(start, true, Some(1));
        let next = start + Duration::from_millis(500);
        repaint.observe(next, true, Some(2));
        assert!(!repaint.take_due(start + SETTLE, true));
        assert!(!repaint.take_due(next + SETTLE, false));
        assert!(repaint.take_due(next + SETTLE, true));
        assert!(!repaint.take_due(next + SETTLE, true));
    }

    #[test]
    fn invalid_display_cancels_and_ignores_repaint() {
        let start = Instant::now();
        let mut repaint = Repaint::default();
        repaint.observe(start, true, Some(1));
        repaint.observe(start, false, None);
        assert!(!repaint.take_due(start + SETTLE, true));
        repaint.observe(start, false, Some(2));
        assert!(!repaint.take_due(start + SETTLE, true));
    }

    #[test]
    fn latest_value_is_bounded_and_consumed_once() {
        let latest = Arc::new(Mutex::new(None));
        let watcher = Watcher {
            latest: Arc::clone(&latest),
        };
        for value in 0..1000 {
            *latest.lock().unwrap() = Some(value);
        }
        assert_eq!(watcher.take_latest(), Some(999));
        assert_eq!(watcher.take_latest(), None);
    }
}
