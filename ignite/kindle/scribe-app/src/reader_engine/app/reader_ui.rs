//! Controls of the immersive reader: EPUB (FT.4A), PDF and CBZ (FT.4B).
//!
//! Reading is distraction-free: the page fills the screen above a one-line status. A tap (finger
//! or pen) in the left or right third turns the page, as before; a tap in the middle third opens
//! the controls over the page:
//!
//! - top: BOOKS (close the book), the title, SETTINGS (the shared reading settings);
//! - bottom: chapter and progress, a scrubber (tap to jump to that point of the book), previous
//!   and next chapter, CONTENTS (table of contents), GO TO (page number), and RETURN TO PAGE n
//!   after a jump;
//! - fixed layouts (PDF, CBZ) add a view row: FIT PAGE / FIT WIDTH, zoom out, the zoom level (tap
//!   to reset), zoom in, CROP, the reading direction and, for comics, INVERT.
//!
//! With right-to-left reading (manga) the page-turn zones, swipes and the scrubber are mirrored.
//!
//! In builds with the experimental Ignite TV feature, and only while the user has it enabled, the
//! bottom button row also offers CAST, which opens the cast panel (`crate::cast::panel`).
//!
//! Tapping the page outside the controls closes them. Everything here is pure state, hit testing
//! and painting; the reader loop owns the framebuffer, display authority and refreshes.

use kindle_platform::FbGeometry;

use super::display::Action;
use super::gesture::Gesture;
use super::preferences::ReadingPreferences;
use super::settings::{SettingsAction, SettingsOutcome, SettingsPanel};
use crate::reader_engine::fixed::{Frame, PageFit, Pan, ReadingDirection};
use crate::reader_engine::ContentsEntry;
use crate::ui_gfx::{
    fit_text, scale_to_fit, text_width, Canvas, Rect, UiPoint, BLACK, GLYPH_H, GRAY, WHITE,
};

/// What the reader is showing, for the status line and the controls.
#[derive(Clone, Copy, Debug)]
pub struct ReadingStatus<'a> {
    pub page: u32,
    pub total: u32,
    pub title: &'a str,
    pub contents: &'a [ContentsEntry],
    pub return_to: Option<u32>,
    /// Fixed layouts only: how pages are framed and drawn.
    pub view: Option<ViewStatus>,
    /// Internal links of the displayed page, on the panel (FT.5A; reflowable pages only).
    pub links: &'a [ScreenLink],
}

/// An internal link of the displayed page: where it is on the panel and the page it leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenLink {
    pub rect: Rect,
    pub page: u32,
}

/// How far (pixels) outside a link a tap still follows it, for finger-sized taps on small text.
const LINK_SLOP: u32 = 24;

/// The link a tap at `p` follows: one containing it, else the nearest within [`LINK_SLOP`].
fn link_at(links: &[ScreenLink], p: UiPoint) -> Option<u32> {
    let distance = |rect: &Rect| {
        let dx = rect
            .x
            .saturating_sub(p.x)
            .max(p.x.saturating_sub(rect.right().saturating_sub(1)));
        let dy = rect
            .y
            .saturating_sub(p.y)
            .max(p.y.saturating_sub(rect.bottom().saturating_sub(1)));
        dx.max(dy)
    };
    links
        .iter()
        .map(|link| (distance(&link.rect), link.page))
        .filter(|(d, _)| *d <= LINK_SLOP)
        .min_by_key(|(d, _)| *d)
        .map(|(_, page)| page)
}

/// The fixed-layout view the controls show and change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewStatus {
    /// The requested frame (its pan is irrelevant here).
    pub frame: Frame,
    /// Comic inversion, for image archives only (`None` hides the control).
    pub invert: Option<bool>,
}

/// A change to the fixed-layout view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewAction {
    Fit,
    ZoomOut,
    ZoomReset,
    ZoomIn,
    Crop,
    Direction,
    Invert,
}

impl ViewStatus {
    fn actions(self) -> &'static [ViewAction] {
        use ViewAction::*;
        if self.invert.is_some() {
            &[Fit, ZoomOut, ZoomReset, ZoomIn, Crop, Direction, Invert]
        } else {
            &[Fit, ZoomOut, ZoomReset, ZoomIn, Crop, Direction]
        }
    }

    fn label(self, action: ViewAction) -> (String, bool) {
        let frame = self.frame;
        match action {
            ViewAction::Fit => (frame.fit.label().into(), true),
            ViewAction::ZoomOut => ("-".into(), frame.can_zoom_out()),
            ViewAction::ZoomReset => (format!("{}%", frame.zoom_percent()), frame.can_zoom_out()),
            ViewAction::ZoomIn => ("+".into(), frame.can_zoom_in()),
            ViewAction::Crop => (if frame.crop { "CROP ON" } else { "CROP OFF" }.into(), true),
            ViewAction::Direction => (frame.direction.label().into(), true),
            ViewAction::Invert => (
                if self.invert == Some(true) {
                    "INVERT ON"
                } else {
                    "INVERT OFF"
                }
                .into(),
                true,
            ),
        }
    }

    /// The view after `action`, or `None` when it changes nothing (a zoom bound).
    pub fn apply(self, action: ViewAction) -> Option<Self> {
        let mut next = self;
        let frame = &mut next.frame;
        match action {
            ViewAction::Fit => {
                frame.fit = match frame.fit {
                    PageFit::Page => PageFit::Width,
                    PageFit::Width => PageFit::Page,
                }
            }
            ViewAction::ZoomOut if frame.can_zoom_out() => frame.zoom -= 1,
            ViewAction::ZoomReset if frame.can_zoom_out() => frame.zoom = 0,
            ViewAction::ZoomIn if frame.can_zoom_in() => frame.zoom += 1,
            ViewAction::ZoomOut | ViewAction::ZoomReset | ViewAction::ZoomIn => return None,
            ViewAction::Crop => frame.crop = !frame.crop,
            ViewAction::Direction => {
                frame.direction = match frame.direction {
                    ReadingDirection::LeftToRight => ReadingDirection::RightToLeft,
                    ReadingDirection::RightToLeft => ReadingDirection::LeftToRight,
                }
            }
            ViewAction::Invert => next.invert = Some(!next.invert?),
        }
        frame.pan = Pan::Start;
        Some(next)
    }
}

impl ReadingStatus<'_> {
    /// True when pages read right to left (manga): page-turn zones and the scrubber mirror.
    pub fn rtl(&self) -> bool {
        self.view.is_some_and(|view| view.frame.direction.is_rtl())
    }
}

impl ReadingStatus<'_> {
    /// The innermost table-of-contents entry that starts at or before the page.
    pub fn chapter(&self) -> Option<&ContentsEntry> {
        let mut best: Option<&ContentsEntry> = None;
        for entry in self.contents {
            if entry.page <= self.page && best.is_none_or(|b| entry.page >= b.page) {
                best = Some(entry);
            }
        }
        best
    }

    fn chapter_index(&self) -> Option<usize> {
        let chapter = self.chapter()?;
        self.contents
            .iter()
            .position(|entry| std::ptr::eq(entry, chapter))
    }

    /// Percentage of the book read, counting the current page.
    pub fn percent(&self) -> u32 {
        if self.total == 0 {
            return 0;
        }
        ((u64::from(self.page) + 1) * 100 / u64::from(self.total)) as u32
    }

    fn starts(&self) -> Vec<u32> {
        let mut starts: Vec<u32> = self.contents.iter().map(|entry| entry.page).collect();
        starts.sort_unstable();
        starts.dedup();
        starts
    }

    /// Start of the next chapter, if any.
    pub fn next_chapter(&self) -> Option<u32> {
        self.starts().into_iter().find(|start| *start > self.page)
    }

    /// Start of the current chapter when the page is inside it, otherwise of the previous one.
    pub fn previous_chapter(&self) -> Option<u32> {
        self.starts()
            .into_iter()
            .rev()
            .find(|start| *start < self.page)
    }

    /// Pages after this one before the next chapter (or the end of the book).
    pub fn pages_left_in_chapter(&self) -> u32 {
        let end = self.next_chapter().unwrap_or(self.total);
        end.saturating_sub(self.page + 1)
    }

    /// The footer: chapter (or book title) and "page of total · percent".
    pub fn status_line(&self) -> super::display::StatusLine {
        let left = self
            .chapter()
            .map(|entry| entry.title.as_str())
            .unwrap_or(self.title);
        super::display::StatusLine {
            left: display_text(left),
            right: format!("{} of {} · {}%", self.page + 1, self.total, self.percent()),
        }
    }
}

/// Folds typographic punctuation the bitmap font lacks into ASCII equivalents.
pub fn display_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' | '`' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{00AB}' | '\u{00BB}' => out.push('"'),
            '\u{2010}'..='\u{2015}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\u{00A0}' | '\u{2009}' | '\u{202F}' => out.push(' '),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

/// A hit target. Pen and finger taps activate a target only when press and release hit the
/// same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Reading (no controls shown): the three page zones.
    TurnPrevious,
    TurnNext,
    ShowControls,
    /// An internal link of the page, leading to this page.
    Link(u32),
    /// Controls.
    Books,
    Settings,
    Dismiss,
    Scrub,
    PreviousChapter,
    NextChapter,
    Contents,
    GoTo,
    Return,
    /// Table of contents.
    Entry(usize),
    ContentsPrevious,
    ContentsNext,
    ContentsClose,
    /// Go to page.
    Digit(u8),
    Delete,
    Clear,
    GoCancel,
    GoConfirm,
    /// Reading settings.
    Setting(SettingsAction),
    /// Fixed-layout view row.
    View(ViewAction),
    /// CAST in the controls, and the cast panel's own targets (FT.4D.2b).
    #[cfg(feature = "experimental_roku_cast")]
    Cast,
    #[cfg(feature = "experimental_roku_cast")]
    CastPanel(crate::cast::panel::CastHit),
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    None,
    Turn(Action),
    Leave,
    /// Jump to a page, remembering the current one for RETURN.
    Jump(u32),
    /// Jump back to the remembered page.
    Return(u32),
    /// The controls changed: repaint them over the page.
    Repaint,
    /// The controls closed: restore the page under them.
    Close,
    /// Persist and apply these preferences (the settings panel closed).
    Apply(ReadingPreferences),
    /// Change the fixed-layout view (the controls stay open).
    View(ViewStatus),
    /// CAST was tapped: the loop opens the cast panel with the service's view.
    #[cfg(feature = "experimental_roku_cast")]
    OpenCast,
    /// The cast panel asks the casting service for something (it closed itself on `Close`).
    #[cfg(feature = "experimental_roku_cast")]
    Cast(crate::cast::panel::CastRequest),
}

enum Panel {
    Controls,
    Settings(SettingsPanel),
    Contents {
        first: usize,
    },
    GoTo {
        digits: String,
    },
    #[cfg(feature = "experimental_roku_cast")]
    Cast(Box<crate::cast::panel::CastPanel>),
}

/// Largest page number the go-to keypad accepts, in digits.
const MAX_DIGITS: usize = 7;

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

    fn third(&self, index: u32) -> Rect {
        let third = self.inner() / 3;
        let w = if index == 2 {
            self.inner() - 2 * third
        } else {
            third
        };
        Rect::new(self.margin + index * third, self.margin, w, self.bar)
    }

    fn top_band(&self) -> Rect {
        Rect::new(0, 0, self.width, self.margin + self.bar + self.margin / 2)
    }

    fn bottom_rows(&self, band: Band) -> u32 {
        3 + u32::from(band.view) + u32::from(band.ret)
    }

    fn bottom_band(&self, band: Band) -> Rect {
        let h = self.margin / 2 + self.bar * self.bottom_rows(band) + self.margin;
        Rect::new(0, self.height - h, self.width, h)
    }

    /// Row `index` of the bottom band (0 = status, 1 = scrubber, 2 = buttons, then the view row
    /// for fixed layouts and the return row after a jump; see [`Band`]).
    fn bottom_row(&self, band: Band, index: u32) -> Rect {
        let band = self.bottom_band(band);
        Rect::new(
            self.margin,
            band.y + self.margin / 2 + index * self.bar,
            self.inner(),
            self.bar,
        )
    }

    #[cfg(test)]
    fn quarter(&self, row: Rect, index: u32) -> Rect {
        self.slot(row, index, 4)
    }

    /// Slot `index` of `count` equal slots across `row` (the last takes the remainder).
    fn slot(&self, row: Rect, index: u32, count: u32) -> Rect {
        let q = row.w / count.max(1);
        let w = if index + 1 == count {
            row.w - (count - 1) * q
        } else {
            q
        };
        Rect::new(row.x + index * q, row.y, w, row.h)
    }

    /// Full-screen panels: header, list or keypad area, footer.
    fn footer_third(&self, index: u32) -> Rect {
        let third = self.inner() / 3;
        let w = if index == 2 {
            self.inner() - 2 * third
        } else {
            third
        };
        Rect::new(
            self.margin + index * third,
            self.height - self.margin - self.bar,
            w,
            self.bar,
        )
    }

    fn body(&self) -> Rect {
        let top = self.margin + self.bar + self.margin / 2;
        let bottom = self.height - self.margin - self.bar - self.margin / 2;
        Rect::new(self.margin, top, self.inner(), bottom.saturating_sub(top))
    }

    fn contents_row_height(&self) -> u32 {
        (self.bar * 7 / 10).max(GLYPH_H * 2)
    }

    fn contents_rows(&self) -> usize {
        (self.body().h / self.contents_row_height()).max(1) as usize
    }

    fn contents_row(&self, row: usize) -> Rect {
        let body = self.body();
        let h = self.contents_row_height();
        Rect::new(body.x, body.y + row as u32 * h, body.w, h)
    }

    fn goto_display(&self) -> Rect {
        let body = self.body();
        Rect::new(body.x, body.y, body.w, self.bar * 2)
    }

    fn key(&self, index: u32) -> Rect {
        let body = self.body();
        let top = body.y + self.bar * 2 + self.margin;
        let rows = 4;
        let h = (body.bottom().saturating_sub(top) / rows).min(self.bar * 2);
        let w = body.w / 3;
        let (row, col) = (index / 3, index % 3);
        Rect::new(body.x + col * w, top + row * h, w, h)
    }
}

/// Which optional rows the controls' bottom band has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Band {
    /// The fixed-layout view row (row 3).
    view: bool,
    /// RETURN TO PAGE n (the last row).
    ret: bool,
}

impl Band {
    fn of(status: &ReadingStatus<'_>) -> Self {
        Self {
            view: status.view.is_some(),
            ret: status.return_to.is_some(),
        }
    }

    const VIEW_ROW: u32 = 3;

    fn return_row(self) -> u32 {
        3 + u32::from(self.view)
    }
}

/// Keypad layout: 1-9, then CLEAR, 0, DEL.
const KEYS: [Target; 12] = [
    Target::Digit(1),
    Target::Digit(2),
    Target::Digit(3),
    Target::Digit(4),
    Target::Digit(5),
    Target::Digit(6),
    Target::Digit(7),
    Target::Digit(8),
    Target::Digit(9),
    Target::Clear,
    Target::Digit(0),
    Target::Delete,
];

pub struct ReaderUi {
    geo: FbGeometry,
    metrics: Metrics,
    panel: Option<Panel>,
    /// The full (library-wide, unfiltered) preferences the settings panel starts from.
    preferences: ReadingPreferences,
    /// CAST in the controls: `None` hides it (the experiment is off), otherwise whether a
    /// session is running.
    #[cfg(feature = "experimental_roku_cast")]
    cast: Option<bool>,
}

impl ReaderUi {
    pub fn new(geo: FbGeometry, preferences: ReadingPreferences) -> Self {
        Self {
            metrics: Metrics::new(&geo),
            geo,
            panel: None,
            preferences,
            #[cfg(feature = "experimental_roku_cast")]
            cast: None,
        }
    }

    /// Shows CAST in the controls (`Some(casting)`) or hides it (`None`). Returns true when the
    /// open controls must be repainted. Hiding it also closes an open cast panel.
    #[cfg(feature = "experimental_roku_cast")]
    pub fn set_cast(&mut self, cast: Option<bool>) -> bool {
        if self.cast == cast {
            return false;
        }
        self.cast = cast;
        if cast.is_none() && self.cast_open() {
            self.panel = None;
        }
        matches!(self.panel, Some(Panel::Controls))
    }

    #[cfg(feature = "experimental_roku_cast")]
    pub fn cast_open(&self) -> bool {
        matches!(self.panel, Some(Panel::Cast(_)))
    }

    /// Opens the cast panel (replacing the controls).
    #[cfg(feature = "experimental_roku_cast")]
    pub fn open_cast(&mut self, view: crate::cast::service::CastView) {
        if self.cast.is_some() {
            self.panel = Some(Panel::Cast(Box::new(crate::cast::panel::CastPanel::new(
                &self.geo, view,
            ))));
        }
    }

    /// Gives an open cast panel the service's latest view; true when it must be repainted.
    #[cfg(feature = "experimental_roku_cast")]
    pub fn sync_cast(&mut self, view: crate::cast::service::CastView) -> bool {
        match self.panel.as_mut() {
            Some(Panel::Cast(panel)) => panel.sync(view),
            _ => false,
        }
    }

    /// The bottom button row: chapter navigation, CONTENTS, GO TO and, when offered, CAST.
    fn button_row(&self, status: &ReadingStatus<'_>) -> Vec<(Target, &'static str, bool)> {
        let mut row = vec![
            (
                Target::PreviousChapter,
                "< CHAPTER",
                status.previous_chapter().is_some(),
            ),
            (Target::Contents, "CONTENTS", !status.contents.is_empty()),
            (Target::GoTo, "GO TO", true),
        ];
        #[cfg(feature = "experimental_roku_cast")]
        if let Some(casting) = self.cast {
            row.push((Target::Cast, if casting { "CASTING" } else { "CAST" }, true));
        }
        row.push((
            Target::NextChapter,
            "CHAPTER >",
            status.next_chapter().is_some(),
        ));
        row
    }

    pub fn is_open(&self) -> bool {
        self.panel.is_some()
    }

    /// True while a full-screen panel (settings, contents, go-to) hides the page. The controls
    /// bands leave the page visible.
    pub fn covers_page(&self) -> bool {
        match self.panel {
            Some(Panel::Settings(_) | Panel::Contents { .. } | Panel::GoTo { .. }) => true,
            #[cfg(feature = "experimental_roku_cast")]
            Some(Panel::Cast(_)) => true,
            _ => false,
        }
    }

    /// Drops any open controls without an event (display authority was lost).
    pub fn reset(&mut self) {
        self.panel = None;
    }

    /// Marks a failed settings save; the settings panel stays open.
    pub fn settings_failed(&mut self) {
        if let Some(Panel::Settings(panel)) = self.panel.as_mut() {
            panel.set_error(true);
        }
    }

    pub fn hit(&self, p: UiPoint, status: &ReadingStatus<'_>) -> Option<Target> {
        let m = &self.metrics;
        if p.x >= m.width || p.y >= m.height {
            return None;
        }
        match &self.panel {
            None => {
                // A link wins over the page-turn zones (FT.5A); elsewhere taps turn as before.
                if let Some(page) = link_at(status.links, p) {
                    return Some(Target::Link(page));
                }
                let (left, right) = if status.rtl() {
                    (Target::TurnNext, Target::TurnPrevious)
                } else {
                    (Target::TurnPrevious, Target::TurnNext)
                };
                Some(if p.x < m.width / 3 {
                    left
                } else if p.x >= m.width - m.width / 3 {
                    right
                } else {
                    Target::ShowControls
                })
            }
            Some(Panel::Controls) => {
                let ret = Band::of(status);
                let candidates = [
                    (m.third(0), Target::Books),
                    (m.third(2), Target::Settings),
                    (m.bottom_row(ret, 1), Target::Scrub),
                ];
                if let Some((_, target)) = candidates.iter().find(|(r, _)| r.contains(p.x, p.y)) {
                    return Some(*target);
                }
                let buttons = self.button_row(status);
                let count = buttons.len() as u32;
                let row = m.bottom_row(ret, 2);
                if let Some(index) =
                    (0..count).find(|index| m.slot(row, *index, count).contains(p.x, p.y))
                {
                    return Some(buttons[index as usize].0);
                }
                if let Some(view) = status.view {
                    let row = m.bottom_row(ret, Band::VIEW_ROW);
                    let actions = view.actions();
                    let count = actions.len() as u32;
                    if let Some(index) =
                        (0..count).find(|index| m.slot(row, *index, count).contains(p.x, p.y))
                    {
                        return Some(Target::View(actions[index as usize]));
                    }
                }
                if ret.ret && m.bottom_row(ret, ret.return_row()).contains(p.x, p.y) {
                    return Some(Target::Return);
                }
                if m.top_band().contains(p.x, p.y) || m.bottom_band(ret).contains(p.x, p.y) {
                    return None;
                }
                Some(Target::Dismiss)
            }
            Some(Panel::Settings(panel)) => panel.hit(&self.geo, p).map(Target::Setting),
            Some(Panel::Contents { first }) => {
                if m.third(0).contains(p.x, p.y) {
                    return Some(Target::ContentsClose);
                }
                if m.footer_third(0).contains(p.x, p.y) {
                    return Some(Target::ContentsPrevious);
                }
                if m.footer_third(2).contains(p.x, p.y) {
                    return Some(Target::ContentsNext);
                }
                (0..m.contents_rows())
                    .find(|row| m.contents_row(*row).contains(p.x, p.y))
                    .map(|row| first + row)
                    .filter(|index| *index < status.contents.len())
                    .map(Target::Entry)
            }
            #[cfg(feature = "experimental_roku_cast")]
            Some(Panel::Cast(panel)) => panel.hit(p).map(Target::CastPanel),
            Some(Panel::GoTo { .. }) => {
                if m.third(0).contains(p.x, p.y) {
                    return Some(Target::GoCancel);
                }
                if m.third(2).contains(p.x, p.y) {
                    return Some(Target::GoConfirm);
                }
                (0..KEYS.len() as u32)
                    .find(|index| m.key(*index).contains(p.x, p.y))
                    .map(|index| KEYS[index as usize])
            }
        }
    }

    /// The page a scrubber tap at `x` selects (mirrored for right-to-left reading).
    fn scrub_page(&self, x: u32, total: u32, rtl: bool) -> u32 {
        let m = &self.metrics;
        if total <= 1 {
            return 0;
        }
        let mut offset = x.saturating_sub(m.margin).min(m.inner());
        if rtl {
            offset = m.inner() - offset;
        }
        let page = u64::from(offset) * u64::from(total - 1) + u64::from(m.inner() / 2);
        (page / u64::from(m.inner().max(1))) as u32
    }

    /// Activates `target`, hit at `at` (the release point).
    pub fn activate(&mut self, target: Target, at: UiPoint, status: &ReadingStatus<'_>) -> UiEvent {
        match target {
            Target::TurnPrevious => UiEvent::Turn(Action::Previous),
            Target::TurnNext => UiEvent::Turn(Action::Next),
            Target::ShowControls => self.open(Panel::Controls),
            // A link to the page already shown does nothing (the tap is still consumed).
            Target::Link(page) if page == status.page => UiEvent::None,
            Target::Link(page) => self.jump(page),
            Target::Dismiss => self.close(),
            Target::Books => {
                self.panel = None;
                UiEvent::Leave
            }
            Target::Settings => self.open(Panel::Settings(SettingsPanel::new(self.preferences))),
            Target::Scrub => self.jump(self.scrub_page(at.x, status.total, status.rtl())),
            Target::PreviousChapter => match status.previous_chapter() {
                Some(page) => self.jump(page),
                None => UiEvent::None,
            },
            Target::NextChapter => match status.next_chapter() {
                Some(page) => self.jump(page),
                None => UiEvent::None,
            },
            Target::Contents if status.contents.is_empty() => UiEvent::None,
            Target::Contents => {
                let rows = self.metrics.contents_rows();
                let index = status.chapter_index().unwrap_or(0);
                self.open(Panel::Contents {
                    first: index / rows * rows,
                })
            }
            Target::GoTo => self.open(Panel::GoTo {
                digits: String::new(),
            }),
            Target::Return => match status.return_to {
                Some(page) => {
                    self.panel = None;
                    UiEvent::Return(page)
                }
                None => UiEvent::None,
            },
            Target::Entry(index) => match status.contents.get(index) {
                Some(entry) => self.jump(entry.page),
                None => UiEvent::None,
            },
            Target::ContentsPrevious | Target::ContentsNext => {
                let rows = self.metrics.contents_rows();
                let Some(Panel::Contents { first }) = self.panel.as_mut() else {
                    return UiEvent::None;
                };
                let next = if target == Target::ContentsNext {
                    *first + rows
                } else {
                    first.saturating_sub(rows)
                };
                if next == *first || next >= status.contents.len() {
                    return UiEvent::None;
                }
                *first = next;
                UiEvent::Repaint
            }
            Target::ContentsClose | Target::GoCancel => self.close(),
            Target::Digit(_) | Target::Delete | Target::Clear => {
                let Some(Panel::GoTo { digits }) = self.panel.as_mut() else {
                    return UiEvent::None;
                };
                match target {
                    Target::Digit(digit) if digits.len() < MAX_DIGITS => {
                        if !(digits.is_empty() && digit == 0) {
                            digits.push(char::from(b'0' + digit));
                        }
                    }
                    Target::Delete => {
                        digits.pop();
                    }
                    Target::Clear => digits.clear(),
                    _ => return UiEvent::None,
                }
                UiEvent::Repaint
            }
            Target::GoConfirm => match self.typed_page(status.total) {
                Some(page) => self.jump(page),
                None => UiEvent::None,
            },
            Target::View(action) => match status.view.and_then(|view| view.apply(action)) {
                Some(view) => UiEvent::View(view),
                None => UiEvent::None,
            },
            #[cfg(feature = "experimental_roku_cast")]
            Target::Cast if self.cast.is_some() => UiEvent::OpenCast,
            #[cfg(feature = "experimental_roku_cast")]
            Target::Cast => UiEvent::None,
            #[cfg(feature = "experimental_roku_cast")]
            Target::CastPanel(hit) => {
                use crate::cast::panel::{CastRequest, Outcome};
                let Some(Panel::Cast(panel)) = self.panel.as_mut() else {
                    return UiEvent::None;
                };
                match panel.activate(hit) {
                    Outcome::None => UiEvent::None,
                    Outcome::Repaint => UiEvent::Repaint,
                    Outcome::Request(CastRequest::Close) => {
                        self.panel = None;
                        UiEvent::Cast(CastRequest::Close)
                    }
                    Outcome::Request(request) => UiEvent::Cast(request),
                }
            }
            Target::Setting(action) => {
                let Some(Panel::Settings(panel)) = self.panel.as_mut() else {
                    return UiEvent::None;
                };
                match panel.apply(action) {
                    SettingsOutcome::Edited => UiEvent::Repaint,
                    SettingsOutcome::Cancel => self.close(),
                    SettingsOutcome::Apply(preferences) => UiEvent::Apply(preferences),
                }
            }
        }
    }

    /// Closes the settings panel after `saved` was persisted.
    pub fn settings_applied(&mut self, saved: ReadingPreferences) {
        self.preferences = saved;
        if matches!(self.panel, Some(Panel::Settings(_))) {
            self.panel = None;
        }
    }

    /// A finger gesture: taps go through [`Self::hit`]; horizontal swipes turn pages while
    /// reading and page the table of contents. Returns the target and release point to activate.
    pub fn gesture(
        &self,
        gesture: Gesture,
        status: &ReadingStatus<'_>,
    ) -> Option<(Target, UiPoint)> {
        match gesture {
            Gesture::Tap { start, end } => {
                let target = self.hit(start, status)?;
                (self.hit(end, status) == Some(target)).then_some((target, end))
            }
            Gesture::Swipe { start, end } => {
                let m = &self.metrics;
                let edge = m.width * 8 / 100;
                if start.x < edge || start.x >= m.width - edge {
                    return None;
                }
                // A leftward swipe moves forward, except right to left (manga), where it is
                // mirrored like the tap zones.
                let forward = (end.x < start.x) != status.rtl();
                match &self.panel {
                    None => Some((
                        if forward {
                            Target::TurnNext
                        } else {
                            Target::TurnPrevious
                        },
                        end,
                    )),
                    Some(Panel::Contents { .. }) => Some((
                        if forward {
                            Target::ContentsNext
                        } else {
                            Target::ContentsPrevious
                        },
                        end,
                    )),
                    _ => None,
                }
            }
        }
    }

    fn typed_page(&self, total: u32) -> Option<u32> {
        let Some(Panel::GoTo { digits }) = &self.panel else {
            return None;
        };
        let number: u32 = digits.parse().ok()?;
        (1..=total).contains(&number).then(|| number - 1)
    }

    fn open(&mut self, panel: Panel) -> UiEvent {
        self.panel = Some(panel);
        UiEvent::Repaint
    }

    fn close(&mut self) -> UiEvent {
        if self.panel.take().is_some() {
            UiEvent::Close
        } else {
            UiEvent::None
        }
    }

    fn jump(&mut self, page: u32) -> UiEvent {
        self.panel = None;
        UiEvent::Jump(page)
    }

    /// Paints the open panel over the page and returns the screen areas it covers.
    pub fn paint(
        &self,
        canvas: &mut Canvas<'_>,
        status: &ReadingStatus<'_>,
    ) -> Result<Vec<Rect>, String> {
        let m = &self.metrics;
        let full = Rect::new(0, 0, m.width, m.height);
        match &self.panel {
            None => Ok(Vec::new()),
            Some(Panel::Controls) => {
                self.paint_controls(canvas, status);
                Ok(vec![m.top_band(), m.bottom_band(Band::of(status))])
            }
            Some(Panel::Settings(panel)) => {
                panel.paint(canvas, &self.geo)?;
                Ok(vec![full])
            }
            Some(Panel::Contents { first }) => {
                self.paint_contents(canvas, status, *first);
                Ok(vec![full])
            }
            Some(Panel::GoTo { digits }) => {
                self.paint_goto(canvas, status, digits);
                Ok(vec![full])
            }
            #[cfg(feature = "experimental_roku_cast")]
            Some(Panel::Cast(panel)) => Ok(panel.paint(canvas)),
        }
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

    fn header(
        &self,
        canvas: &mut Canvas<'_>,
        left: &str,
        title: &str,
        right: Option<(&str, bool)>,
    ) {
        let m = &self.metrics;
        canvas.fill_all(WHITE);
        self.button(canvas, m.third(0), left, true);
        canvas.text_centered(m.third(1), m.unit.saturating_sub(2).max(1), title, BLACK);
        if let Some((label, enabled)) = right {
            self.button(canvas, m.third(2), label, enabled);
        }
    }

    fn paint_controls(&self, canvas: &mut Canvas<'_>, status: &ReadingStatus<'_>) {
        let m = &self.metrics;
        let ret = Band::of(status);
        let small = m.unit.saturating_sub(3).max(1);

        let top = m.top_band();
        canvas.fill(top, WHITE);
        canvas.fill(
            Rect::new(0, top.bottom().saturating_sub(3), m.width, 3),
            BLACK,
        );
        self.button(canvas, m.third(0), "BOOKS", true);
        let title = display_text(status.title);
        let middle = m.third(1).inset(8);
        let scale = scale_to_fit(&title, small, 2, middle.w);
        canvas.text_centered(middle, scale, &title, BLACK);
        self.button(canvas, m.third(2), "SETTINGS", true);

        let band = m.bottom_band(ret);
        canvas.fill(band, WHITE);
        canvas.fill(Rect::new(0, band.y, m.width, 3), BLACK);

        let row = m.bottom_row(ret, 0);
        let chapter = status
            .chapter()
            .map(|entry| display_text(&entry.title))
            .unwrap_or_default();
        let left_pages = status.pages_left_in_chapter();
        let progress = format!(
            "{} of {} · {}% · {} left in chapter",
            status.page + 1,
            status.total,
            status.percent(),
            left_pages,
        );
        let half = row.h / 2;
        let y = row.y + half.saturating_sub(GLYPH_H * small) / 2;
        canvas.text(row.x, y, small, &fit_text(&chapter, small, row.w), BLACK);
        let progress = fit_text(&progress, small, row.w);
        canvas.text(
            row.x,
            row.y + half + half.saturating_sub(GLYPH_H * small) / 2,
            small,
            &progress,
            GRAY,
        );

        let scrub = m.bottom_row(ret, 1);
        let mid = scrub.y + scrub.h / 2;
        canvas.fill(Rect::new(scrub.x, mid - 2, scrub.w, 4), BLACK);
        let total = status.total.max(1);
        // Offsets along the scrubber run right to left for right-to-left reading.
        let along = |offset: u32| {
            if status.rtl() {
                scrub.w - 1 - offset.min(scrub.w - 1)
            } else {
                offset
            }
        };
        for start in status.starts() {
            let x =
                scrub.x + along((u64::from(start) * u64::from(scrub.w) / u64::from(total)) as u32);
            canvas.fill(
                Rect::new(x.min(scrub.right() - 3), mid - scrub.h / 8, 3, scrub.h / 4),
                BLACK,
            );
        }
        let read = along(if total <= 1 {
            0
        } else {
            (u64::from(status.page) * u64::from(scrub.w - 1) / u64::from(total - 1)) as u32
        });
        let knob = (scrub.h / 3).max(6);
        let kx = (scrub.x + read)
            .saturating_sub(knob / 2)
            .min(scrub.right() - knob);
        canvas.fill(Rect::new(kx, mid - knob / 2, knob, knob), BLACK);

        let row = m.bottom_row(ret, 2);
        let buttons = self.button_row(status);
        let count = buttons.len() as u32;
        for (index, (_, label, enabled)) in buttons.iter().enumerate() {
            self.button(canvas, m.slot(row, index as u32, count), label, *enabled);
        }
        if let Some(view) = status.view {
            let row = m.bottom_row(ret, Band::VIEW_ROW);
            let actions = view.actions();
            let count = actions.len() as u32;
            for (index, action) in actions.iter().enumerate() {
                let (label, enabled) = view.label(*action);
                self.button(canvas, m.slot(row, index as u32, count), &label, enabled);
            }
        }
        if let Some(page) = status.return_to {
            let label = format!("RETURN TO PAGE {}", page + 1);
            self.button(canvas, m.bottom_row(ret, ret.return_row()), &label, true);
        }
    }

    fn paint_contents(&self, canvas: &mut Canvas<'_>, status: &ReadingStatus<'_>, first: usize) {
        let m = &self.metrics;
        self.header(canvas, "CLOSE", "CONTENTS", None);
        let current = status.chapter_index();
        let scale = m.unit.saturating_sub(3).max(1);
        for row in 0..m.contents_rows() {
            let index = first + row;
            let Some(entry) = status.contents.get(index) else {
                break;
            };
            let rect = m.contents_row(row);
            let selected = current == Some(index);
            if selected {
                canvas.fill(rect.inset(2), BLACK);
            }
            let ink = if selected { WHITE } else { BLACK };
            let number = format!("{}", entry.page + 1);
            let number_w = text_width(&number, scale);
            let indent = u32::from(entry.depth.min(4)) * scale * 12;
            let y = rect.y + rect.h.saturating_sub(GLYPH_H * scale) / 2;
            let room = rect.w.saturating_sub(indent + number_w + 24 + 4 * scale);
            let title = fit_text(&display_text(&entry.title), scale, room);
            canvas.text(rect.x + 12 + indent, y, scale, &title, ink);
            canvas.text(rect.right() - 12 - number_w, y, scale, &number, ink);
            if !selected {
                canvas.fill(Rect::new(rect.x, rect.bottom() - 1, rect.w, 1), GRAY);
            }
        }
        let rows = m.contents_rows();
        let pages = status.contents.len().div_ceil(rows).max(1);
        let page = first / rows + 1;
        self.button(canvas, m.footer_third(0), "PREV", first > 0);
        canvas.text_centered(m.footer_third(1), scale, &format!("{page}/{pages}"), BLACK);
        self.button(
            canvas,
            m.footer_third(2),
            "NEXT",
            first + rows < status.contents.len(),
        );
    }

    fn paint_goto(&self, canvas: &mut Canvas<'_>, status: &ReadingStatus<'_>, digits: &str) {
        let m = &self.metrics;
        let valid = self.typed_page(status.total).is_some();
        self.header(canvas, "CANCEL", "GO TO PAGE", Some(("GO", valid)));
        let display = m.goto_display();
        let half = display.h / 2;
        let typed = if digits.is_empty() { "_" } else { digits };
        canvas.text_centered(
            Rect::new(display.x, display.y, display.w, half),
            m.unit,
            typed,
            BLACK,
        );
        let hint = format!("of {} (now {})", status.total, status.page + 1);
        canvas.text_centered(
            Rect::new(display.x, display.y + half, display.w, half),
            m.unit.saturating_sub(3).max(1),
            &hint,
            GRAY,
        );
        for (index, key) in KEYS.iter().enumerate() {
            let label = match key {
                Target::Digit(d) => char::from(b'0' + d).to_string(),
                Target::Clear => "CLEAR".into(),
                _ => "DEL".into(),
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

#[cfg(test)]
mod tests;
