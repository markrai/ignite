//! The CAST panel of the reader controls (FT.4D.2b): choose an Ignite TV receiver, type its
//! address or the pairing code shown on the TV, and stop casting.
//!
//! A full-screen panel in the style of the reader's CONTENTS and GO TO panels: a header with a
//! button at each end, a body, and a footer. It is pure state, hit testing and painting; the
//! reader loop owns the framebuffer and refreshes, and [`super::service::CastService`] does the
//! work. The panel is only ever open while the user is choosing; nothing of it stays on screen
//! while reading.
//!
//! - List: the receivers found (and paired ones at their last address), with REFRESH, ENTER
//!   ADDRESS and STOP CASTING (CANCEL while a connection is starting).
//! - Address: a keypad for a private IPv4 address (the TV shows its address).
//! - Code: a keypad for the six-digit code the TV shows while pairing. Opens by itself when the
//!   receiver asks for a code, and closes by itself when pairing ends either way.
//! - Forget (FT.4D RC): FORGET TV lists every paired TV; choosing one asks for confirmation, then
//!   its key is deleted (and a TV being cast to is asked to delete its key too).

use std::net::SocketAddrV4;

use kindle_platform::FbGeometry;

use super::discovery::parse_manual;
use super::service::{CastView, Phase};
use crate::ui_gfx::{fit_text, scale_to_fit, Canvas, Rect, UiPoint, BLACK, GLYPH_H, GRAY, WHITE};

/// The longest typed address ("255.255.255.255").
const MAX_ADDRESS: usize = 15;
const CODE_DIGITS: usize = 6;

/// What a tap on the panel hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastHit {
    Close,
    Refresh,
    Row(usize),
    MoreRows,
    EnterAddress,
    Stop,
    Key(Key),
    Cancel,
    Confirm,
    /// FORGET TV: list the paired TVs.
    Forget,
    /// A paired TV in the FORGET TV list.
    Paired(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Digit(u8),
    Dot,
    Clear,
    Delete,
}

/// What the service should do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastRequest {
    Refresh,
    Connect {
        address: SocketAddrV4,
        name: Option<String>,
    },
    Code(String),
    /// Stop casting, or abandon a connection or pairing in progress.
    Stop,
    /// The panel closed: stop discovering (a session keeps running).
    Close,
    /// Delete the pairing with this receiver id (FT.4D RC).
    Forget {
        receiver: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    None,
    Repaint,
    Request(CastRequest),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    List { first: usize },
    Address { typed: String },
    Code { typed: String },
    Forget { first: usize },
    ConfirmForget { index: usize },
}

const ADDRESS_KEYS: [Key; 12] = [
    Key::Digit(1),
    Key::Digit(2),
    Key::Digit(3),
    Key::Digit(4),
    Key::Digit(5),
    Key::Digit(6),
    Key::Digit(7),
    Key::Digit(8),
    Key::Digit(9),
    Key::Dot,
    Key::Digit(0),
    Key::Delete,
];

const CODE_KEYS: [Key; 12] = [
    Key::Digit(1),
    Key::Digit(2),
    Key::Digit(3),
    Key::Digit(4),
    Key::Digit(5),
    Key::Digit(6),
    Key::Digit(7),
    Key::Digit(8),
    Key::Digit(9),
    Key::Clear,
    Key::Digit(0),
    Key::Delete,
];

struct Metrics {
    margin: u32,
    bar: u32,
    unit: u32,
    width: u32,
    height: u32,
}

impl Metrics {
    fn new(geo: &FbGeometry) -> Self {
        Self {
            margin: geo.xres / 32,
            bar: geo.yres / 14,
            unit: (geo.xres / 220).clamp(1, 8),
            width: geo.xres,
            height: geo.yres,
        }
    }

    fn inner(&self) -> u32 {
        self.width - 2 * self.margin
    }

    fn third_at(&self, index: u32, y: u32) -> Rect {
        let third = self.inner() / 3;
        let w = if index == 2 {
            self.inner() - 2 * third
        } else {
            third
        };
        Rect::new(self.margin + index * third, y, w, self.bar)
    }

    fn header(&self, index: u32) -> Rect {
        self.third_at(index, self.margin)
    }

    fn footer(&self, index: u32) -> Rect {
        self.third_at(index, self.height - self.margin - self.bar)
    }

    fn body(&self) -> Rect {
        let top = self.margin + self.bar + self.margin / 2;
        let bottom = self.height - self.margin - self.bar - self.margin / 2;
        Rect::new(self.margin, top, self.inner(), bottom.saturating_sub(top))
    }

    /// The status block at the top of the list body: phase, detail, and the trust note.
    fn status(&self) -> Rect {
        let body = self.body();
        Rect::new(body.x, body.y, body.w, self.bar * 2)
    }

    fn row_height(&self) -> u32 {
        (self.bar * 8 / 10).max(GLYPH_H * 3)
    }

    fn list_top(&self) -> u32 {
        self.status().bottom() + self.margin / 2
    }

    fn rows(&self) -> usize {
        let body = self.body();
        (body.bottom().saturating_sub(self.list_top()) / self.row_height()).max(2) as usize
    }

    fn row(&self, index: usize) -> Rect {
        let body = self.body();
        let h = self.row_height();
        Rect::new(body.x, self.list_top() + index as u32 * h, body.w, h)
    }

    fn display(&self) -> Rect {
        let body = self.body();
        Rect::new(body.x, body.y, body.w, self.bar * 2)
    }

    fn key(&self, index: u32) -> Rect {
        let body = self.body();
        let top = body.y + self.bar * 2 + self.margin;
        let h = (body.bottom().saturating_sub(top) / 4).min(self.bar * 2);
        let w = body.w / 3;
        let (row, col) = (index / 3, index % 3);
        Rect::new(body.x + col * w, top + row * h, w, h)
    }
}

pub struct CastPanel {
    metrics: Metrics,
    view: CastView,
    mode: Mode,
}

impl CastPanel {
    pub fn new(geo: &FbGeometry, view: CastView) -> Self {
        let mut panel = Self {
            metrics: Metrics::new(geo),
            view: CastView {
                phase: Phase::Idle,
                discovering: false,
                rows: Vec::new(),
                paired: Vec::new(),
                note: None,
            },
            mode: Mode::List { first: 0 },
        };
        panel.sync(view);
        panel
    }

    /// Takes the service's latest view. Returns true when the panel must be repainted. The code
    /// keypad opens when the receiver asks for a code and closes when pairing ends.
    pub fn sync(&mut self, view: CastView) -> bool {
        let before = (self.view.clone(), self.mode.clone());
        let pairing = matches!(view.phase, Phase::Pairing { .. });
        match &self.mode {
            Mode::Code { .. } if !pairing => self.mode = Mode::List { first: 0 },
            Mode::List { .. }
            | Mode::Address { .. }
            | Mode::Forget { .. }
            | Mode::ConfirmForget { .. }
                if pairing =>
            {
                self.mode = Mode::Code {
                    typed: String::new(),
                }
            }
            _ => {}
        }
        match &mut self.mode {
            Mode::List { first } if *first >= view.rows.len() => *first = 0,
            Mode::Forget { .. } if view.paired.is_empty() => self.mode = Mode::List { first: 0 },
            Mode::Forget { first } if *first >= view.paired.len() => *first = 0,
            // The TV being confirmed changed (forgotten, or the list moved): start again.
            Mode::ConfirmForget { index }
                if view.paired.get(*index).map(|p| &p.receiver)
                    != self.view.paired.get(*index).map(|p| &p.receiver) =>
            {
                self.mode = Mode::List { first: 0 }
            }
            _ => {}
        }
        self.view = view;
        before != (self.view.clone(), self.mode.clone())
    }

    fn rows_shown(&self) -> (usize, bool) {
        let count = match self.mode {
            Mode::Forget { .. } => self.view.paired.len(),
            _ => self.view.rows.len(),
        };
        let room = self.metrics.rows();
        if count <= room {
            (room, false)
        } else {
            // The last slot becomes MORE.
            (room - 1, true)
        }
    }

    fn active(&self) -> bool {
        !matches!(self.view.phase, Phase::Idle | Phase::Disconnected { .. })
    }

    pub fn hit(&self, p: UiPoint) -> Option<CastHit> {
        let m = &self.metrics;
        if p.x >= m.width || p.y >= m.height {
            return None;
        }
        let inside = |rect: Rect| rect.contains(p.x, p.y);
        match &self.mode {
            Mode::List { first } => {
                if inside(m.header(0)) {
                    return Some(CastHit::Close);
                }
                if inside(m.header(2)) {
                    return Some(CastHit::Refresh);
                }
                if inside(m.footer(0)) {
                    return Some(CastHit::EnterAddress);
                }
                if inside(m.footer(1)) && !self.view.paired.is_empty() {
                    return Some(CastHit::Forget);
                }
                if inside(m.footer(2)) && self.active() {
                    return Some(CastHit::Stop);
                }
                let (shown, more) = self.rows_shown();
                for slot in 0..shown {
                    let index = first + slot;
                    if index >= self.view.rows.len() {
                        break;
                    }
                    if inside(m.row(slot)) {
                        return Some(CastHit::Row(index));
                    }
                }
                (more && inside(m.row(shown))).then_some(CastHit::MoreRows)
            }
            Mode::Forget { first } => {
                if inside(m.header(0)) {
                    return Some(CastHit::Cancel);
                }
                let (shown, more) = self.rows_shown();
                for slot in 0..shown {
                    let index = first + slot;
                    if index >= self.view.paired.len() {
                        break;
                    }
                    if inside(m.row(slot)) {
                        return Some(CastHit::Paired(index));
                    }
                }
                (more && inside(m.row(shown))).then_some(CastHit::MoreRows)
            }
            Mode::ConfirmForget { .. } => {
                if inside(m.header(0)) {
                    return Some(CastHit::Cancel);
                }
                inside(m.header(2)).then_some(CastHit::Confirm)
            }
            Mode::Address { .. } | Mode::Code { .. } => {
                if inside(m.header(0)) {
                    return Some(CastHit::Cancel);
                }
                if inside(m.header(2)) {
                    return Some(CastHit::Confirm);
                }
                let keys = self.keys();
                (0..keys.len() as u32)
                    .find(|index| inside(m.key(*index)))
                    .map(|index| CastHit::Key(keys[index as usize]))
            }
        }
    }

    fn keys(&self) -> &'static [Key; 12] {
        match self.mode {
            Mode::Address { .. } => &ADDRESS_KEYS,
            _ => &CODE_KEYS,
        }
    }

    fn typed_address(&self) -> Option<SocketAddrV4> {
        match &self.mode {
            Mode::Address { typed } => parse_manual(typed),
            _ => None,
        }
    }

    fn typed_code(&self) -> Option<String> {
        match &self.mode {
            Mode::Code { typed } if typed.len() == CODE_DIGITS => Some(typed.clone()),
            _ => None,
        }
    }

    pub fn activate(&mut self, hit: CastHit) -> Outcome {
        match hit {
            CastHit::Close => Outcome::Request(CastRequest::Close),
            CastHit::Refresh => Outcome::Request(CastRequest::Refresh),
            CastHit::Stop => Outcome::Request(CastRequest::Stop),
            CastHit::Row(index) => match self.view.rows.get(index) {
                Some(row) => Outcome::Request(CastRequest::Connect {
                    address: row.address,
                    name: Some(row.name.clone()),
                }),
                None => Outcome::None,
            },
            CastHit::MoreRows => {
                let (shown, _) = self.rows_shown();
                let (first, count) = match &mut self.mode {
                    Mode::List { first } => (first, self.view.rows.len()),
                    Mode::Forget { first } => (first, self.view.paired.len()),
                    _ => return Outcome::None,
                };
                *first += shown;
                if *first >= count {
                    *first = 0;
                }
                Outcome::Repaint
            }
            CastHit::Forget => {
                if self.view.paired.is_empty() {
                    return Outcome::None;
                }
                self.mode = Mode::Forget { first: 0 };
                Outcome::Repaint
            }
            CastHit::Paired(index) => {
                if index >= self.view.paired.len() {
                    return Outcome::None;
                }
                self.mode = Mode::ConfirmForget { index };
                Outcome::Repaint
            }
            CastHit::EnterAddress => {
                self.mode = Mode::Address {
                    typed: String::new(),
                };
                Outcome::Repaint
            }
            CastHit::Cancel => {
                let pairing = matches!(self.mode, Mode::Code { .. });
                self.mode = Mode::List { first: 0 };
                if pairing {
                    Outcome::Request(CastRequest::Stop)
                } else {
                    Outcome::Repaint
                }
            }
            CastHit::Confirm => {
                if let Mode::ConfirmForget { index } = self.mode {
                    self.mode = Mode::List { first: 0 };
                    return match self.view.paired.get(index) {
                        Some(tv) => Outcome::Request(CastRequest::Forget {
                            receiver: tv.receiver.clone(),
                        }),
                        None => Outcome::Repaint,
                    };
                }
                if let Some(address) = self.typed_address() {
                    self.mode = Mode::List { first: 0 };
                    return Outcome::Request(CastRequest::Connect {
                        address,
                        name: None,
                    });
                }
                match self.typed_code() {
                    Some(code) => {
                        if let Mode::Code { typed } = &mut self.mode {
                            typed.clear();
                        }
                        Outcome::Request(CastRequest::Code(code))
                    }
                    None => Outcome::None,
                }
            }
            CastHit::Key(key) => {
                let (typed, limit) = match &mut self.mode {
                    Mode::Address { typed } => (typed, MAX_ADDRESS),
                    Mode::Code { typed } => (typed, CODE_DIGITS),
                    Mode::List { .. } | Mode::Forget { .. } | Mode::ConfirmForget { .. } => {
                        return Outcome::None
                    }
                };
                match key {
                    Key::Digit(d) if typed.len() < limit => typed.push(char::from(b'0' + d)),
                    Key::Dot
                        if typed.len() < limit && !typed.ends_with('.') && !typed.is_empty() =>
                    {
                        typed.push('.')
                    }
                    Key::Delete => {
                        typed.pop();
                    }
                    Key::Clear => typed.clear(),
                    _ => return Outcome::None,
                }
                Outcome::Repaint
            }
        }
    }

    /// Paints the whole panel; returns the area it covers (the full screen).
    pub fn paint(&self, canvas: &mut Canvas<'_>) -> Vec<Rect> {
        let m = &self.metrics;
        canvas.fill_all(WHITE);
        match &self.mode {
            Mode::List { first } => self.paint_list(canvas, *first),
            Mode::Address { typed } => {
                let valid = self.typed_address().is_some();
                self.header(canvas, "CANCEL", "TV ADDRESS", ("CONNECT", valid));
                self.keypad(
                    canvas,
                    typed,
                    "The address is shown at the bottom of the Ignite TV screen.",
                );
            }
            Mode::Code { typed } => {
                let name = match &self.view.phase {
                    Phase::Pairing { name } => name.as_str(),
                    _ => "the TV",
                };
                let valid = typed.len() == CODE_DIGITS;
                self.header(canvas, "CANCEL", "PAIRING CODE", ("PAIR", valid));
                let shown: String = typed
                    .chars()
                    .chain(std::iter::repeat('_'))
                    .take(CODE_DIGITS)
                    .flat_map(|c| [c, ' '])
                    .collect();
                self.keypad(
                    canvas,
                    shown.trim_end(),
                    &format!("Enter the code shown on {}.", printable(name)),
                );
            }
            Mode::Forget { first } => self.paint_forget(canvas, *first),
            Mode::ConfirmForget { index } => self.paint_confirm_forget(canvas, *index),
        }
        vec![Rect::new(0, 0, m.width, m.height)]
    }

    fn button(&self, canvas: &mut Canvas<'_>, rect: Rect, label: &str, enabled: bool) {
        let ink = if enabled { BLACK } else { GRAY };
        canvas.frame(rect.inset(2), 2, ink);
        let inner = rect.inset(8);
        let scale = scale_to_fit(
            label,
            self.metrics.unit.saturating_sub(2).max(1),
            2,
            inner.w,
        );
        canvas.text_centered(inner, scale, label, ink);
    }

    fn header(&self, canvas: &mut Canvas<'_>, left: &str, title: &str, right: (&str, bool)) {
        let m = &self.metrics;
        self.button(canvas, m.header(0), left, true);
        canvas.text_centered(m.header(1), m.unit.saturating_sub(2).max(1), title, BLACK);
        self.button(canvas, m.header(2), right.0, right.1);
    }

    fn line(&self, canvas: &mut Canvas<'_>, rect: Rect, scale: u32, text: &str, ink: u8) {
        let y = rect.y + rect.h.saturating_sub(GLYPH_H * scale) / 2;
        canvas.text(rect.x, y, scale, &fit_text(text, scale, rect.w), ink);
    }

    fn paint_list(&self, canvas: &mut Canvas<'_>, first: usize) {
        let m = &self.metrics;
        let refresh = if self.view.discovering {
            ("SEARCHING", false)
        } else {
            ("REFRESH", true)
        };
        self.header(canvas, "CLOSE", "IGNITE TV", refresh);

        let status = m.status();
        let third = status.h / 3;
        let big = m.unit.saturating_sub(3).max(1);
        let small = m.unit.saturating_sub(4).max(1);
        let (headline, detail) = self.status_text();
        self.line(
            canvas,
            Rect::new(status.x, status.y, status.w, third),
            big,
            &headline,
            BLACK,
        );
        self.line(
            canvas,
            Rect::new(status.x, status.y + third, status.w, third),
            small,
            &detail,
            GRAY,
        );
        self.line(
            canvas,
            Rect::new(status.x, status.y + 2 * third, status.w, third),
            small,
            "Experimental. Use on a trusted home network only: pages are not encrypted.",
            GRAY,
        );
        canvas.fill(Rect::new(status.x, status.bottom(), status.w, 2), BLACK);

        let connected = match &self.view.phase {
            Phase::Connected { name, .. } => Some(name.as_str()),
            _ => None,
        };
        let (shown, more) = self.rows_shown();
        for slot in 0..shown {
            let Some(row) = self.view.rows.get(first + slot) else {
                break;
            };
            let rect = m.row(slot);
            let selected = connected == Some(row.name.as_str());
            if selected {
                canvas.fill(rect.inset(2), BLACK);
            }
            let ink = if selected { WHITE } else { BLACK };
            let half = rect.h / 2;
            let name = printable(&row.name);
            let tag = match (selected, row.paired, row.found) {
                (true, _, _) => "CASTING",
                (false, true, true) => "PAIRED",
                (false, true, false) => "PAIRED · LAST SEEN",
                (false, false, _) => "NEW · NEEDS CODE",
            };
            self.line(
                canvas,
                Rect::new(rect.x + 12, rect.y, rect.w - 24, half),
                big,
                &name,
                ink,
            );
            let detail = format!("{}   {tag}", row.address.ip());
            let detail_ink = if selected { WHITE } else { GRAY };
            self.line(
                canvas,
                Rect::new(rect.x + 12, rect.y + half, rect.w - 24, half),
                small,
                &detail,
                detail_ink,
            );
            if !selected {
                canvas.fill(Rect::new(rect.x, rect.bottom() - 1, rect.w, 1), GRAY);
            }
        }
        if more {
            let pages = self.view.rows.len().div_ceil(shown.max(1));
            let page = first / shown.max(1) + 1;
            self.button(
                canvas,
                m.row(shown),
                &format!("MORE TVS ({page}/{pages})"),
                true,
            );
        }

        self.button(canvas, m.footer(0), "ENTER ADDRESS", true);
        if !self.view.paired.is_empty() {
            self.button(canvas, m.footer(1), "FORGET TV", true);
        }
        let stop = match &self.view.phase {
            Phase::Connected { .. } => "STOP CASTING",
            _ => "CANCEL",
        };
        if self.active() {
            self.button(canvas, m.footer(2), stop, true);
        }
    }

    fn paint_forget(&self, canvas: &mut Canvas<'_>, first: usize) {
        let m = &self.metrics;
        self.button(canvas, m.header(0), "BACK", true);
        canvas.text_centered(
            m.header(1),
            m.unit.saturating_sub(2).max(1),
            "FORGET A TV",
            BLACK,
        );
        let status = m.status();
        let big = m.unit.saturating_sub(3).max(1);
        let small = m.unit.saturating_sub(4).max(1);
        let half = status.h / 2;
        self.line(
            canvas,
            Rect::new(status.x, status.y, status.w, half),
            big,
            "Choose a TV to forget",
            BLACK,
        );
        self.line(
            canvas,
            Rect::new(status.x, status.y + half, status.w, half),
            small,
            "Its pairing key is deleted from this Kindle.",
            GRAY,
        );
        canvas.fill(Rect::new(status.x, status.bottom(), status.w, 2), BLACK);
        let (shown, more) = self.rows_shown();
        for slot in 0..shown {
            let Some(tv) = self.view.paired.get(first + slot) else {
                break;
            };
            let rect = m.row(slot);
            let half = rect.h / 2;
            self.line(
                canvas,
                Rect::new(rect.x + 12, rect.y, rect.w - 24, half),
                big,
                &printable(&tv.name),
                BLACK,
            );
            self.line(
                canvas,
                Rect::new(rect.x + 12, rect.y + half, rect.w - 24, half),
                small,
                "PAIRED · TAP TO FORGET",
                GRAY,
            );
            canvas.fill(Rect::new(rect.x, rect.bottom() - 1, rect.w, 1), GRAY);
        }
        if more {
            let pages = self.view.paired.len().div_ceil(shown.max(1));
            let page = first / shown.max(1) + 1;
            self.button(
                canvas,
                m.row(shown),
                &format!("MORE TVS ({page}/{pages})"),
                true,
            );
        }
    }

    fn paint_confirm_forget(&self, canvas: &mut Canvas<'_>, index: usize) {
        let m = &self.metrics;
        self.header(canvas, "CANCEL", "FORGET TV", ("FORGET", true));
        let name = self
            .view
            .paired
            .get(index)
            .map_or_else(String::new, |tv| printable(&tv.name));
        let body = m.body();
        let big = m.unit.saturating_sub(3).max(1);
        let small = m.unit.saturating_sub(4).max(1);
        let lines = [
            (format!("Forget {name}?"), big, BLACK),
            (
                "This Kindle deletes its pairing key for this TV.".to_owned(),
                small,
                GRAY,
            ),
            (
                "Casting to it again needs the code shown on the TV.".to_owned(),
                small,
                GRAY,
            ),
            (
                "If you are casting to it now, casting stops and the TV deletes its key too."
                    .to_owned(),
                small,
                GRAY,
            ),
        ];
        for (n, (text, scale, ink)) in lines.iter().enumerate() {
            self.line(
                canvas,
                Rect::new(body.x, body.y + n as u32 * m.bar, body.w, m.bar),
                *scale,
                text,
                *ink,
            );
        }
    }

    fn status_text(&self) -> (String, String) {
        let note = self.view.note.clone().unwrap_or_default();
        match &self.view.phase {
            Phase::Connected { name, nav1 } => (
                format!("Casting to {}", printable(name)),
                if *nav1 {
                    "Page turns on the Kindle or the Roku remote show on both.".into()
                } else {
                    "Page turns show on both. Update Ignite TV for more remote keys.".into()
                },
            ),
            Phase::Connecting { name } => (
                format!("Connecting to {}...", printable(name)),
                "Keep Ignite TV open on the Roku.".into(),
            ),
            Phase::Pairing { name } => (
                format!("Pairing with {}", printable(name)),
                "Enter the code shown on the TV.".into(),
            ),
            Phase::Disconnected { reason } => ("Disconnected".into(), reason.clone()),
            Phase::Idle if self.view.discovering => (
                "Searching for TVs...".into(),
                "Open Ignite TV on the Roku. Tap a TV when it appears.".into(),
            ),
            Phase::Idle if self.view.rows.is_empty() && note.is_empty() => (
                "Not casting".into(),
                "Tap REFRESH to find TVs, or enter a TV's address.".into(),
            ),
            Phase::Idle => ("Not casting".into(), {
                if note.is_empty() {
                    "Choose a TV.".into()
                } else {
                    note.clone()
                }
            }),
        }
    }

    fn keypad(&self, canvas: &mut Canvas<'_>, typed: &str, hint: &str) {
        let m = &self.metrics;
        let display = m.display();
        let half = display.h / 2;
        let shown = if typed.is_empty() { "_" } else { typed };
        canvas.text_centered(
            Rect::new(display.x, display.y, display.w, half),
            m.unit,
            shown,
            BLACK,
        );
        let small = m.unit.saturating_sub(4).max(1);
        canvas.text_centered(
            Rect::new(display.x, display.y + half, display.w, half),
            small,
            &fit_text(hint, small, display.w),
            GRAY,
        );
        for (index, key) in self.keys().iter().enumerate() {
            let label = match key {
                Key::Digit(d) => char::from(b'0' + d).to_string(),
                Key::Dot => ".".into(),
                Key::Clear => "CLEAR".into(),
                Key::Delete => "DEL".into(),
            };
            self.button(
                canvas,
                m.key(index as u32).inset(m.margin / 4),
                &label,
                true,
            );
        }
    }
}

/// Receiver names come from the network: show printable ASCII only, bounded.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(64)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::service::{PairedTv, Row};

    fn geo() -> FbGeometry {
        FbGeometry {
            xres: 1860,
            yres: 2480,
            xres_virtual: 1860,
            yres_virtual: 2480,
            xoffset: 0,
            yoffset: 0,
            bits_per_pixel: 8,
            line_length: 1860,
            smem_len: 1860 * 2480,
        }
    }

    fn view(phase: Phase, rows: usize) -> CastView {
        CastView {
            phase,
            discovering: false,
            rows: (0..rows)
                .map(|n| Row {
                    receiver: format!("{n:032x}"),
                    name: format!("TV {n}"),
                    address: SocketAddrV4::new([192, 168, 1, 10 + n as u8].into(), 8790),
                    paired: n % 2 == 0,
                    found: true,
                })
                .collect(),
            paired: (0..rows)
                .filter(|n| n % 2 == 0)
                .map(|n| PairedTv {
                    receiver: format!("{n:032x}"),
                    name: format!("TV {n}"),
                })
                .collect(),
            note: None,
        }
    }

    fn center(rect: Rect) -> UiPoint {
        UiPoint::new(rect.x + rect.w / 2, rect.y + rect.h / 2)
    }

    fn type_keys(panel: &mut CastPanel, keys: &[Key]) {
        for key in keys {
            panel.activate(CastHit::Key(*key));
        }
    }

    #[test]
    fn rows_connect_and_more_pages_through_them() {
        let mut panel = CastPanel::new(&geo(), view(Phase::Idle, 30));
        let m = &panel.metrics;
        assert_eq!(panel.hit(center(m.row(0))), Some(CastHit::Row(0)));
        assert_eq!(panel.hit(center(m.header(0))), Some(CastHit::Close));
        assert_eq!(panel.hit(center(m.header(2))), Some(CastHit::Refresh));
        assert_eq!(panel.hit(center(m.footer(0))), Some(CastHit::EnterAddress));
        assert_eq!(panel.hit(center(m.footer(2))), None, "no STOP while idle");
        let (shown, more) = panel.rows_shown();
        assert!(more);
        assert_eq!(panel.hit(center(m.row(shown))), Some(CastHit::MoreRows));
        assert_eq!(panel.activate(CastHit::MoreRows), Outcome::Repaint);
        let row = panel.metrics.row(0);
        assert_eq!(panel.hit(center(row)), Some(CastHit::Row(shown)));
        assert_eq!(
            panel.activate(CastHit::Row(shown)),
            Outcome::Request(CastRequest::Connect {
                address: SocketAddrV4::new([192, 168, 1, 10 + shown as u8].into(), 8790),
                name: Some(format!("TV {shown}")),
            })
        );
    }

    #[test]
    fn manual_address_accepts_only_private_ipv4() {
        let mut panel = CastPanel::new(&geo(), view(Phase::Idle, 0));
        assert_eq!(panel.activate(CastHit::EnterAddress), Outcome::Repaint);
        assert_eq!(
            panel.hit(center(panel.metrics.key(9))),
            Some(CastHit::Key(Key::Dot))
        );
        type_keys(
            &mut panel,
            &[Key::Digit(8), Key::Dot, Key::Digit(8), Key::Dot],
        );
        type_keys(&mut panel, &[Key::Digit(8), Key::Dot, Key::Digit(8)]);
        assert_eq!(
            panel.activate(CastHit::Confirm),
            Outcome::None,
            "public address"
        );
        for _ in 0..7 {
            panel.activate(CastHit::Key(Key::Delete));
        }
        type_keys(
            &mut panel,
            &[Key::Digit(1), Key::Digit(0), Key::Dot, Key::Dot],
        );
        type_keys(
            &mut panel,
            &[Key::Digit(0), Key::Dot, Key::Digit(0), Key::Dot],
        );
        type_keys(&mut panel, &[Key::Digit(7)]);
        assert_eq!(
            panel.mode,
            Mode::Address {
                typed: "10.0.0.7".into()
            },
            "no double dots"
        );
        assert_eq!(
            panel.activate(CastHit::Confirm),
            Outcome::Request(CastRequest::Connect {
                address: "10.0.0.7:8790".parse().unwrap(),
                name: None
            })
        );
        assert_eq!(panel.mode, Mode::List { first: 0 });
    }

    #[test]
    fn code_entry_opens_for_pairing_and_closes_after() {
        let mut panel = CastPanel::new(
            &geo(),
            view(
                Phase::Connecting {
                    name: "TV 1".into(),
                },
                2,
            ),
        );
        assert_eq!(
            panel.hit(center(panel.metrics.footer(2))),
            Some(CastHit::Stop),
            "CANCEL while connecting"
        );
        assert!(panel.sync(view(
            Phase::Pairing {
                name: "Living Room".into()
            },
            2
        )));
        assert!(matches!(panel.mode, Mode::Code { .. }));
        type_keys(&mut panel, &[Key::Digit(1), Key::Digit(2), Key::Digit(3)]);
        assert_eq!(
            panel.activate(CastHit::Confirm),
            Outcome::None,
            "six digits"
        );
        type_keys(
            &mut panel,
            &[Key::Digit(4), Key::Digit(5), Key::Digit(6), Key::Digit(7)],
        );
        assert_eq!(
            panel.activate(CastHit::Confirm),
            Outcome::Request(CastRequest::Code("123456".into()))
        );
        assert!(panel.sync(view(
            Phase::Connected {
                name: "Living Room".into(),
                nav1: true
            },
            2
        )));
        assert_eq!(panel.mode, Mode::List { first: 0 });
        assert_eq!(
            panel.hit(center(panel.metrics.footer(2))),
            Some(CastHit::Stop)
        );
        assert_eq!(
            panel.activate(CastHit::Stop),
            Outcome::Request(CastRequest::Stop)
        );
        assert!(
            !panel.sync(view(
                Phase::Connected {
                    name: "Living Room".into(),
                    nav1: true
                },
                2
            )),
            "an unchanged view needs no repaint"
        );
    }

    #[test]
    fn cancelling_the_code_abandons_pairing() {
        let mut panel = CastPanel::new(&geo(), view(Phase::Pairing { name: "TV".into() }, 0));
        assert_eq!(
            panel.hit(center(panel.metrics.header(0))),
            Some(CastHit::Cancel)
        );
        assert_eq!(
            panel.activate(CastHit::Cancel),
            Outcome::Request(CastRequest::Stop)
        );
    }

    #[test]
    fn paints_every_mode_within_the_screen() {
        let g = geo();
        let mut fb = vec![0u8; (g.xres * g.yres) as usize];
        for phase in [
            Phase::Idle,
            Phase::Connecting { name: "x".into() },
            Phase::Pairing {
                name: "Den\u{7}TV".into(),
            },
            Phase::Connected {
                name: "TV 0".into(),
                nav1: false,
            },
            Phase::Disconnected {
                reason: "The TV ended the session.".into(),
            },
        ] {
            let mut panel = CastPanel::new(&g, view(phase, 20));
            let mut canvas = Canvas::new(&mut fb, &g).unwrap();
            assert_eq!(
                panel.paint(&mut canvas),
                vec![Rect::new(0, 0, g.xres, g.yres)]
            );
            panel.activate(CastHit::EnterAddress);
            let mut canvas = Canvas::new(&mut fb, &g).unwrap();
            panel.paint(&mut canvas);
        }
        assert_eq!(printable("Den\u{7}TV\u{e9}"), "DenTV");
    }

    #[test]
    fn forget_lists_paired_tvs_and_asks_before_deleting_a_key() {
        let panel = CastPanel::new(&geo(), view(Phase::Idle, 0));
        let m = &panel.metrics;
        assert_eq!(panel.hit(center(m.footer(1))), None, "nothing to forget");

        let mut panel = CastPanel::new(&geo(), view(Phase::Idle, 4));
        let m = &panel.metrics;
        assert_eq!(panel.hit(center(m.footer(1))), Some(CastHit::Forget));
        assert_eq!(panel.activate(CastHit::Forget), Outcome::Repaint);
        let m = &panel.metrics;
        // TVs 0 and 2 are paired; the list shows exactly those.
        assert_eq!(panel.hit(center(m.row(0))), Some(CastHit::Paired(0)));
        assert_eq!(panel.hit(center(m.row(1))), Some(CastHit::Paired(1)));
        assert_eq!(panel.hit(center(m.row(2))), None);
        assert_eq!(
            panel.hit(center(m.header(2))),
            None,
            "no action without a choice"
        );
        // BACK returns to the list without deleting anything.
        assert_eq!(panel.activate(CastHit::Cancel), Outcome::Repaint);
        assert_eq!(panel.mode, Mode::List { first: 0 });

        panel.activate(CastHit::Forget);
        assert_eq!(panel.activate(CastHit::Paired(1)), Outcome::Repaint);
        let m = &panel.metrics;
        assert_eq!(panel.hit(center(m.header(2))), Some(CastHit::Confirm));
        assert_eq!(
            panel.hit(center(m.row(0))),
            None,
            "only CANCEL or FORGET now"
        );
        assert_eq!(
            panel.activate(CastHit::Confirm),
            Outcome::Request(CastRequest::Forget {
                receiver: format!("{:032x}", 2)
            })
        );
        assert_eq!(panel.mode, Mode::List { first: 0 });

        // CANCEL on the confirmation deletes nothing.
        panel.activate(CastHit::Forget);
        panel.activate(CastHit::Paired(0));
        assert_eq!(panel.activate(CastHit::Cancel), Outcome::Repaint);
        assert_eq!(panel.mode, Mode::List { first: 0 });

        // The TV being confirmed disappears (forgotten elsewhere): start again, never forget
        // whichever TV moved into its place.
        panel.activate(CastHit::Forget);
        panel.activate(CastHit::Paired(0));
        let mut changed = view(Phase::Idle, 4);
        changed.paired.remove(0);
        assert!(panel.sync(changed));
        assert_eq!(panel.mode, Mode::List { first: 0 });

        // A pairing request interrupts: the code keypad opens.
        panel.activate(CastHit::Forget);
        panel.sync(view(Phase::Pairing { name: "TV".into() }, 4));
        assert!(matches!(panel.mode, Mode::Code { .. }));

        // It paints in every forget state.
        let g = geo();
        let mut fb = vec![0u8; (g.xres * g.yres) as usize];
        // Enough paired TVs to need MORE in the forget list.
        let mut panel = CastPanel::new(&g, view(Phase::Idle, 40));
        for hit in [CastHit::Forget, CastHit::MoreRows, CastHit::Paired(0)] {
            panel.activate(hit);
            let mut canvas = Canvas::new(&mut fb, &g).unwrap();
            assert_eq!(
                panel.paint(&mut canvas),
                vec![Rect::new(0, 0, g.xres, g.yres)]
            );
        }
    }
}
