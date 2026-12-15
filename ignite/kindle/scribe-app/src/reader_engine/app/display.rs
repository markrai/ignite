use std::time::Duration;

use kindle_platform::FbGeometry;

use super::gesture::Gesture;
use super::preferences::Margins;
use super::reader_ui::ScreenLink;
use super::{ModeError, ModeState, ReaderMode};
use crate::reader_engine::coordinator::{CoordinatorError, Event};
use crate::reader_engine::fixed::{self, Frame, Pan, Placement, Step};
use crate::reader_engine::session::{PageLayout, SaveStatus};
use crate::reader_engine::worker::{PagePixels, PageRequestId};
use crate::reader_engine::{ContentsEntry, KnownIdentity};
use crate::ui_gfx::{text_width, Canvas, Rect, BLACK, GLYPH_H, GRAY, WHITE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Previous,
    Home,
    Next,
}

/// Where the reader draws. `Classic`: a PREV / BACK n/N / NEXT bar above the page (D.2; kept for
/// the diagnostic). `Immersive` (EPUB, FT.4A): the page fills the panel inside Ignite's margins,
/// above a one-line status footer. `Fixed` (PDF, CBZ, FT.4B): the page may use the whole panel;
/// the status line is drawn only into blank space the page leaves below it. Controls appear only
/// on request (see `reader_ui`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chrome {
    Classic,
    Immersive { side: u32, top: u32, footer: u32 },
    Fixed { status: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    width: u32,
    height: u32,
    bar: u32,
    invert: bool,
    chrome: Chrome,
}

impl Viewport {
    pub fn new(geo: &FbGeometry) -> Result<Self, String> {
        if geo.xres < 60 || geo.yres < 56 {
            return Err("reader viewport is too small".into());
        }
        Ok(Self {
            width: geo.xres,
            height: geo.yres,
            bar: (geo.yres / 8).min(130),
            invert: false,
            chrome: Chrome::Classic,
        })
    }

    /// The full-screen EPUB viewport: side margins from `margins`, a top margin of at least
    /// 2.5% of the height, and a status footer of about 1/26 of the height.
    pub fn immersive(geo: &FbGeometry, margins: Margins) -> Result<Self, String> {
        let base = Self::new(geo)?;
        let side = geo.xres * margins.side_permille() / 1000;
        let top = side.max(geo.yres / 40);
        let footer = (geo.yres / 26).max(GLYPH_H * 3);
        if side * 2 >= geo.xres || top + footer >= geo.yres {
            return Err("reader viewport is too small".into());
        }
        Ok(Self {
            chrome: Chrome::Immersive { side, top, footer },
            ..base
        })
    }

    /// The full-screen fixed-layout viewport (PDF, CBZ): no margins and no reserved status line.
    pub fn fixed(geo: &FbGeometry) -> Result<Self, String> {
        let base = Self::new(geo)?;
        Ok(Self {
            chrome: Chrome::Fixed {
                status: (geo.yres / 26).max(GLYPH_H * 3),
            },
            ..base
        })
    }

    pub fn is_fixed(self) -> bool {
        matches!(self.chrome, Chrome::Fixed { .. })
    }

    pub fn inverts_pages(self) -> bool {
        self.invert
    }

    /// Draws rendered page pixels as their negative (the reader chrome is unaffected).
    pub fn with_inverted_pages(mut self, invert: bool) -> Self {
        self.invert = invert;
        self
    }

    /// True for the full-screen viewports (EPUB and fixed layouts).
    pub fn is_immersive(self) -> bool {
        !matches!(self.chrome, Chrome::Classic)
    }

    pub fn render_box(self) -> (u32, u32) {
        match self.chrome {
            Chrome::Classic => (self.width, self.height - self.bar),
            Chrome::Immersive { side, top, footer } => {
                (self.width - 2 * side, self.height - top - footer)
            }
            Chrome::Fixed { .. } => (self.width, self.height),
        }
    }

    /// Top-left of a `width` x `height` page, centred in the render box (screen coordinates).
    fn page_origin(self, width: u32, height: u32) -> (u32, u32) {
        let (box_w, box_h) = self.render_box();
        let (left, top) = match self.chrome {
            Chrome::Classic => (0, self.bar),
            Chrome::Immersive { side, top, .. } => (side, top),
            Chrome::Fixed { .. } => (0, 0),
        };
        (
            left + box_w.saturating_sub(width) / 2,
            top + box_h.saturating_sub(height) / 2,
        )
    }

    /// The immersive status line (empty for the classic viewport). For fixed layouts it is only
    /// painted where a page leaves room (see [`Self::status_fits`]).
    pub fn footer(self) -> Rect {
        match self.chrome {
            Chrome::Classic => Rect::new(0, 0, 0, 0),
            Chrome::Immersive { side, footer, .. } => {
                Rect::new(side, self.height - footer, self.width - 2 * side, footer)
            }
            Chrome::Fixed { status } => {
                let side = self.width / 32;
                Rect::new(side, self.height - status, self.width - 2 * side, status)
            }
        }
    }

    /// True when the status line can be drawn without covering a `width` x `height` page:
    /// always for EPUB, and for fixed layouts only in blank space below the centred page.
    pub fn status_fits(self, width: u32, height: u32) -> bool {
        match self.chrome {
            Chrome::Classic => false,
            Chrome::Immersive { .. } => true,
            Chrome::Fixed { status } => {
                let (_, top) = self.page_origin(width, height);
                top + height + status <= self.height
            }
        }
    }

    pub fn gesture(self, gesture: Gesture) -> Option<Action> {
        let content =
            |p: crate::ui_gfx::UiPoint| p.x < self.width && p.y >= self.bar && p.y < self.height;
        let tap = |p: crate::ui_gfx::UiPoint| {
            if let Some(action) = self.action(p.x, p.y) {
                return Some(action);
            }
            if !content(p) {
                return None;
            }
            if p.x < self.width / 3 {
                Some(Action::Previous)
            } else if p.x >= self.width - self.width / 3 {
                Some(Action::Next)
            } else {
                None
            }
        };
        match gesture {
            Gesture::Tap { start, end } => {
                let action = tap(start)?;
                (tap(end) == Some(action)).then_some(action)
            }
            Gesture::Swipe { start, end } => {
                let edge = self.width * 8 / 100;
                if !content(start)
                    || !content(end)
                    || start.x < edge
                    || start.x >= self.width - edge
                {
                    return None;
                }
                if end.x < start.x {
                    Some(Action::Next)
                } else if end.x > start.x {
                    Some(Action::Previous)
                } else {
                    None
                }
            }
        }
    }

    pub fn action(self, x: u32, y: u32) -> Option<Action> {
        if x >= self.width || y >= self.bar {
            return None;
        }
        if x < self.width / 3 {
            Some(Action::Previous)
        } else if x < (self.width / 3) * 2 {
            Some(Action::Home)
        } else {
            Some(Action::Next)
        }
    }
}

pub fn compose(
    fb: &mut [u8],
    geo: &FbGeometry,
    page: &PagePixels,
    total: u32,
) -> Result<(), String> {
    compose_with_view(fb, geo, page, total, Viewport::new(geo)?)
}

pub fn compose_with_view(
    fb: &mut [u8],
    geo: &FbGeometry,
    page: &PagePixels,
    total: u32,
    view: Viewport,
) -> Result<(), String> {
    compose_page(fb, geo, page, total, view, None)
}

/// The links of `page` where it is drawn on the panel (see [`compose_page`]).
fn screen_links(view: Viewport, page: &PagePixels) -> Vec<ScreenLink> {
    let (left, top) = view.page_origin(page.width, page.height);
    page.links
        .iter()
        .map(|link| ScreenLink {
            rect: Rect::new(left + link.x, top + link.y, link.w, link.h),
            page: link.page,
        })
        .collect()
}

/// The one-line status of the immersive reader: the chapter on the left, progress on the right.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusLine {
    pub left: String,
    pub right: String,
}

/// Composes an immersive page: the page inside the margins and `status` in the footer.
pub fn compose_immersive(
    fb: &mut [u8],
    geo: &FbGeometry,
    page: &PagePixels,
    total: u32,
    view: Viewport,
    status: &StatusLine,
) -> Result<(), String> {
    if !view.is_immersive() {
        return Err("immersive composition requires an immersive viewport".into());
    }
    compose_page(fb, geo, page, total, view, Some(status))
}

/// Paints `status` into the footer of an immersive viewport, over whatever is there.
pub fn paint_status(canvas: &mut Canvas<'_>, view: Viewport, status: &StatusLine) {
    let footer = view.footer();
    if footer.w == 0 {
        return;
    }
    canvas.fill(footer, WHITE);
    let scale = status_scale(view);
    let y = footer.y + footer.h.saturating_sub(GLYPH_H * scale) / 2;
    let right = crate::ui_gfx::fit_text(&status.right, scale, footer.w / 2);
    let right_w = text_width(&right, scale);
    let left_room = footer.w.saturating_sub(right_w + 4 * scale);
    let left = crate::ui_gfx::fit_text(&status.left, scale, left_room);
    canvas.text(footer.x, y, scale, &left, BLACK);
    canvas.text(
        footer.right().saturating_sub(right_w),
        y,
        scale,
        &right,
        BLACK,
    );
}

fn status_scale(view: Viewport) -> u32 {
    (view.footer().h / (GLYPH_H * 2)).clamp(1, 4)
}

fn compose_page(
    fb: &mut [u8],
    geo: &FbGeometry,
    page: &PagePixels,
    total: u32,
    view: Viewport,
    status: Option<&StatusLine>,
) -> Result<(), String> {
    if view.width != geo.xres || view.height != geo.yres {
        return Err("reader viewport does not match framebuffer".into());
    }
    let (width, height) = view.render_box();
    let expected = (page.width as usize)
        .checked_mul(page.height as usize)
        .ok_or("reader pixels overflow")?;
    if page.width == 0
        || page.height == 0
        || page.width > width
        || page.height > height
        || page.pixels.len() != expected
        || page.page >= total
    {
        return Err("invalid reader page pixels".into());
    }
    if geo.xoffset.checked_add(geo.xres).is_none() || geo.yoffset.checked_add(geo.yres).is_none() {
        return Err("reader framebuffer geometry overflow".into());
    }
    {
        let mut canvas = Canvas::new(fb, geo)?;
        canvas.fill_all(WHITE);
        match status {
            Some(status) if view.status_fits(page.width, page.height) => {
                paint_status(&mut canvas, view, status)
            }
            Some(_) => {}
            None => paint_classic_bar(&mut canvas, view, page.page, total),
        }
    }
    let (left, top) = view.page_origin(page.width, page.height);
    let x = geo.xoffset + left;
    let y = geo.yoffset + top;
    for (row, pixels) in page.pixels.chunks_exact(page.width as usize).enumerate() {
        let start = (y as usize + row) * geo.line_length as usize + x as usize;
        let target = &mut fb[start..start + pixels.len()];
        if view.invert {
            for (out, &value) in target.iter_mut().zip(pixels) {
                *out = !value;
            }
        } else {
            target.copy_from_slice(pixels);
        }
    }
    Ok(())
}

fn paint_classic_bar(canvas: &mut Canvas<'_>, view: Viewport, page: u32, total: u32) {
    let third = view.width / 3;
    let scale = (view.bar / 14).clamp(1, 8);
    let previous_ink = if page == 0 { GRAY } else { BLACK };
    let next_ink = if page + 1 == total { GRAY } else { BLACK };
    canvas.text_centered(
        Rect::new(0, 0, third, view.bar),
        scale,
        "PREV",
        previous_ink,
    );
    let label = format!("BACK {}/{}", page + 1, total);
    canvas.text_centered(Rect::new(third, 0, third, view.bar), scale, &label, BLACK);
    canvas.text_centered(
        Rect::new(third * 2, 0, view.width - third * 2, view.bar),
        scale,
        "NEXT",
        next_ink,
    );
}

#[derive(Debug)]
pub enum Notice {
    OpenFailed(String),
    RenderFailed(String),
    DisplayFailed(String),
    SaveFailed(String),
    CloseExhausted(String),
    SaveComplete(SaveStatus),
    /// The book was re-laid out; the next presentation shows the restored position.
    Relaid,
    /// A requested relayout was dropped because the displayed position could not be saved
    /// first; the book stays in its previous layout and its page is requested again.
    RelayoutAbandoned(String),
    Closed,
}

/// What a presentation callback may show besides the page.
pub struct PresentInfo<'a> {
    /// The viewport to compose into (it changes when a relayout changes the margins).
    pub view: Viewport,
    pub total: u32,
    pub contents: &'a [ContentsEntry],
    pub return_to: Option<u32>,
    /// The frame this page was rendered with (fixed layouts; [`Frame::FIT`] for EPUB).
    pub frame: Frame,
}

/// A finished reading session, for the library (see [`ReaderScreen::reading_record`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingRecord {
    pub identity: KnownIdentity,
    /// The saved page and the page total under the layout it was read in.
    pub progress: Option<(u32, u32)>,
}

#[derive(Debug)]
pub enum Presentation {
    Presented,
    Interrupted,
    Failed(String),
}

const MAX_CLOSE_SAVE_FAILURES: u8 = 3;
/// Consecutive save failures a requested relayout waits through before it is abandoned (a
/// relayout starts only once the displayed position is durable).
const MAX_RELAYOUT_SAVE_FAILURES: u8 = 3;

pub struct ReaderScreen {
    mode: ReaderMode,
    view: Viewport,
    total: u32,
    desired: Option<u32>,
    pending: Option<u32>,
    expected: Option<PageRequestId>,
    leaving: bool,
    suspended: bool,
    confirmed: Option<u32>,
    initial: Option<u32>,
    acknowledging: Option<u32>,
    close_failures: u8,
    contents: Vec<ContentsEntry>,
    return_to: Option<u32>,
    /// A requested relayout not yet accepted by the coordinator, and whether one is running.
    relayout: Option<(PageLayout, Viewport)>,
    relayouting: Option<Viewport>,
    relayout_save_failures: u8,
    /// The page whose presentation last completed on the panel (`None` while nothing of this
    /// book is known to be visible: before the first page, after suspension or a relayout).
    displayed: Option<u32>,
    /// A full-screen panel covers the page: pages are neither requested nor presented (and so
    /// never acknowledged) until it closes.
    covered: bool,
    /// Fixed layouts (FT.4B): the frame the next request uses (the latest intent, including the
    /// window position), the frame of the request in flight, and the frame and placement of the
    /// displayed page. Reflowable pages always use [`Frame::FIT`].
    frame: Frame,
    requested_frame: Option<Frame>,
    displayed_frame: Option<(Frame, Placement)>,
    /// The open book's identity (FT.4C reading activity) and the last save outcome.
    identity: Option<KnownIdentity>,
    last_save: Option<SaveStatus>,
    /// The internal links of the last presented page, on the panel (FT.5A). Only offered while
    /// that page is the displayed one.
    links: (u32, Vec<ScreenLink>),
}

impl ReaderScreen {
    pub fn new(mode: ReaderMode, view: Viewport) -> Self {
        Self {
            contents: Vec::new(),
            return_to: None,
            relayout: None,
            relayouting: None,
            relayout_save_failures: 0,
            displayed: None,
            covered: false,
            frame: Frame::FIT,
            requested_frame: None,
            displayed_frame: None,
            identity: None,
            last_save: None,
            links: (0, Vec::new()),
            mode,
            view,
            total: 0,
            desired: None,
            pending: None,
            expected: None,
            leaving: false,
            suspended: false,
            confirmed: None,
            initial: None,
            acknowledging: None,
            close_failures: 0,
        }
    }

    pub fn view(&self) -> Viewport {
        self.view
    }

    pub fn total(&self) -> u32 {
        self.total
    }

    /// The latest requested page (`None` before the book opened). Page turns step from it, so
    /// quick taps are not lost while a page renders; it may not be on the panel yet.
    pub fn requested_page(&self) -> Option<u32> {
        self.desired
    }

    /// The page last presented on the panel: what reading status, chapter navigation and the
    /// return target describe.
    pub fn displayed_page(&self) -> Option<u32> {
        self.displayed
    }

    /// The frame the next page request uses.
    pub fn frame(&self) -> Frame {
        self.frame
    }

    /// The frame and placement of the displayed page (fixed layouts).
    pub fn displayed_frame(&self) -> Option<(Frame, Placement)> {
        self.displayed_frame
    }

    /// Changes how pages are framed and/or drawn (fit, zoom, crop, direction, inversion) and
    /// shows the requested page again with them. The window returns to the start of the page
    /// unless only the direction-free drawing changed. Returns false when navigation is paused.
    pub fn reframe(&mut self, view: Viewport, frame: Frame) -> bool {
        let Some(page) = self.desired else {
            self.view = view;
            self.frame = frame;
            return false;
        };
        if !self.navigable() {
            return false;
        }
        self.view = view;
        self.frame = frame;
        self.pending = Some(page);
        true
    }

    /// Marks the page as covered by a full-screen panel (or uncovered). While covered, a page
    /// that finishes rendering is discarded and requested again once the panel closes, so a
    /// position is never acknowledged for a page the reader could not see.
    pub fn set_covered(&mut self, covered: bool) {
        self.covered = covered;
    }

    pub fn contents(&self) -> &[ContentsEntry] {
        &self.contents
    }

    /// The internal links of the displayed page, where they are on the panel (none while no page
    /// is displayed, so a tap never follows a link of a page the reader cannot see).
    pub fn links(&self) -> &[ScreenLink] {
        match self.displayed {
            Some(page) if page == self.links.0 && !self.relayout_pending() => &self.links.1,
            _ => &[],
        }
    }

    /// The page a jump left, offered as "return" until the next jump or relayout.
    pub fn return_to(&self) -> Option<u32> {
        self.return_to
    }

    /// True while a relayout is requested or running (navigation is paused).
    pub fn relayout_pending(&self) -> bool {
        self.relayout.is_some() || self.relayouting.is_some()
    }

    fn navigable(&self) -> bool {
        !self.suspended
            && !self.leaving
            && !self.relayout_pending()
            && self.mode.state() == ModeState::Active
    }

    /// Jumps to `page` (table of contents, scrubber, go-to, return). Returns false when nothing
    /// changes (same page, out of range, or navigation paused). The page left is remembered as
    /// the return target, except when returning.
    pub fn go_to(&mut self, page: u32, remember: bool) -> bool {
        let Some(current) = self.desired else {
            return false;
        };
        if !self.navigable() || page >= self.total || page == current {
            return false;
        }
        // Return to the page that was on the panel, not one still rendering.
        self.return_to = if remember {
            self.displayed.or(self.return_to)
        } else {
            None
        };
        self.frame.pan = Pan::Start;
        self.desired = Some(page);
        self.pending = Some(page);
        true
    }

    /// Re-lays out the book with `layout`, then shows it through `view`. The position is kept
    /// (see `ReaderSession::relayout`); outstanding page work is cancelled and the displayed
    /// position is saved first. Returns false (and changes nothing) while leaving, before the
    /// book is open, or while another relayout is requested or running.
    pub fn relayout(&mut self, layout: PageLayout, view: Viewport) -> bool {
        if self.leaving || self.mode.state() != ModeState::Active || self.relayout_pending() {
            return false;
        }
        self.relayout = Some((layout, view));
        self.relayout_save_failures = 0;
        self.pending = None;
        self.expected = None;
        self.mode.quiesce();
        true
    }

    pub fn action(&mut self, action: Action) -> Result<(), ModeError> {
        if self.suspended {
            return Ok(());
        }
        if action == Action::Home {
            return self.leave();
        }
        if !self.navigable() {
            return Ok(());
        }
        let Some(current) = self.desired else {
            return Ok(());
        };
        let forward = action == Action::Next;
        // A framed page larger than the screen is walked window by window first. The walk steps
        // from the latest intent, using the geometry of the displayed page when it is the same
        // page at the same scale (otherwise the page is not known yet, and the turn changes page).
        let geometry = self
            .displayed_frame
            .filter(|(frame, _)| self.displayed == Some(current) && frame.same_scale(self.frame))
            .map(|(_, placement)| placement)
            .filter(Placement::pans);
        let step = match geometry {
            Some(geometry) => fixed::step(&geometry, self.frame.pan, self.frame.direction, forward),
            None => Step::Page { forward },
        };
        match step {
            Step::Pan(pan) => {
                self.frame.pan = pan;
                self.pending = Some(current);
            }
            Step::Page { forward } => {
                let target = if forward {
                    current.saturating_add(1).min(self.total.saturating_sub(1))
                } else {
                    current.saturating_sub(1)
                };
                if target != current {
                    self.frame.pan = if forward { Pan::Start } else { Pan::End };
                    self.desired = Some(target);
                    self.pending = Some(target);
                }
            }
        }
        Ok(())
    }

    pub fn suspend(&mut self) {
        self.suspended = true;
        self.displayed = None;
        self.displayed_frame = None;
        self.pending = None;
        self.expected = None;
        self.mode.suspend_work();
    }

    pub fn resume(&mut self) {
        if !self.suspended || self.leaving {
            return;
        }
        self.suspended = false;
        let resumed = self.acknowledging.or(self.confirmed).or(self.initial);
        if resumed != self.desired {
            self.frame.pan = Pan::Start;
        }
        self.desired = resumed;
        self.pending = self.desired;
    }

    pub fn leave(&mut self) -> Result<(), ModeError> {
        self.mode.leave()?;
        self.leaving = true;
        self.pending = None;
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.mode.state() == ModeState::Closed
    }

    fn dispatch(&mut self) -> Result<(), ModeError> {
        if let Some((layout, view)) = self.relayout {
            if self.leaving {
                self.relayout = None;
                return Ok(());
            }
            if self.suspended {
                // Display authority is elsewhere: start nothing until it returns.
                return Ok(());
            }
            self.mode.quiesce();
            match self.mode.relayout(layout) {
                Ok(()) => {
                    self.relayout = None;
                    self.relayout_save_failures = 0;
                    self.relayouting = Some(view);
                }
                Err(ModeError::Coordinator(CoordinatorError::Busy)) => {}
                Err(error) => return Err(error),
            }
            return Ok(());
        }
        if self.relayouting.is_some() {
            return Ok(());
        }
        let Some(page) = self.pending else {
            return Ok(());
        };
        if self.leaving || self.suspended || self.covered {
            return Ok(());
        }
        let (width, height) = self.view.render_box();
        match self
            .mode
            .request_framed_page(page, width, height, self.frame)
        {
            Ok(request) => {
                self.expected = Some(request);
                self.requested_frame = Some(self.frame);
                self.pending = None;
            }
            Err(ModeError::Coordinator(CoordinatorError::Busy)) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub fn tick(
        &mut self,
        now: Duration,
        mut present: impl FnMut(&PagePixels, u32) -> Result<(), String>,
    ) -> Result<Option<Notice>, ModeError> {
        self.tick_with(now, |pixels, info| match present(pixels, info.total) {
            Ok(()) => Presentation::Presented,
            Err(error) => Presentation::Failed(error),
        })
    }

    pub fn tick_with(
        &mut self,
        now: Duration,
        mut present: impl FnMut(&PagePixels, &PresentInfo<'_>) -> Presentation,
    ) -> Result<Option<Notice>, ModeError> {
        self.dispatch()?;
        match self.mode.poll(now)? {
            Some(Event::Opened {
                selected_page,
                page_count,
                contents,
                identity,
                ..
            }) if !self.leaving => {
                self.identity = identity;
                self.contents = contents;
                self.total = page_count;
                self.initial = selected_page;
                self.desired = selected_page;
                self.pending = if self.suspended { None } else { selected_page };
                if selected_page.is_none() {
                    self.leave()?;
                    return Ok(Some(Notice::OpenFailed("no safe resume page".into())));
                }
            }
            Some(Event::Relaid {
                page_count,
                selected_page,
                contents,
            }) => {
                let Some(view) = self.relayouting.take() else {
                    return Err(ModeError::InvalidState);
                };
                if self.leaving {
                    return Ok(None);
                }
                self.view = view;
                self.contents = contents;
                self.total = page_count;
                self.return_to = None;
                self.displayed = None;
                self.displayed_frame = None;
                self.confirmed = None;
                self.acknowledging = None;
                self.initial = selected_page;
                self.desired = selected_page;
                self.pending = if self.suspended { None } else { selected_page };
                if selected_page.is_none() {
                    self.leave()?;
                    return Ok(Some(Notice::RenderFailed("no page after relayout".into())));
                }
                self.dispatch()?;
                return Ok(Some(Notice::Relaid));
            }
            Some(Event::RelayoutFailed(error)) => {
                self.relayouting = None;
                if !self.leaving {
                    self.leave()?;
                }
                return Ok(Some(Notice::RenderFailed(format!("relayout: {error:?}"))));
            }
            Some(Event::PageReady { request, pixels }) => {
                if self.leaving
                    || self.suspended
                    || self.relayout_pending()
                    || self.expected != Some(request)
                    || self.pending.is_some()
                    || self.desired != Some(pixels.page)
                {
                    self.mode.discard(pixels.token)?;
                } else if self.covered {
                    // Rendered while a full-screen panel opened over the page: unseen, so not
                    // acknowledged. It is requested again when the panel closes.
                    self.mode.discard(pixels.token)?;
                    self.expected = None;
                    self.pending = Some(pixels.page);
                } else {
                    let info = PresentInfo {
                        view: self.view,
                        total: self.total,
                        contents: &self.contents,
                        return_to: self.return_to,
                        frame: self.requested_frame.unwrap_or(self.frame),
                    };
                    match present(&pixels, &info) {
                        Presentation::Presented => {
                            self.mode.presented(pixels.token)?;
                            self.acknowledging = Some(pixels.page);
                            self.displayed = Some(pixels.page);
                            self.links = (pixels.page, screen_links(self.view, &pixels));
                            self.displayed_frame = Some((
                                self.requested_frame.unwrap_or(self.frame),
                                pixels.placement,
                            ));
                        }
                        Presentation::Interrupted => {
                            self.mode.discard(pixels.token)?;
                            self.suspend();
                        }
                        Presentation::Failed(error) => {
                            self.mode.discard(pixels.token)?;
                            self.leave()?;
                            return Ok(Some(Notice::DisplayFailed(error)));
                        }
                    }
                }
            }
            Some(Event::OpenFailed(error)) => {
                return Ok(Some(Notice::OpenFailed(format!("{error:?}"))));
            }
            Some(Event::RenderFailed { request, error }) if self.expected == Some(request) => {
                if self.pending.is_none() {
                    self.leave()?;
                    return Ok(Some(Notice::RenderFailed(format!("{error:?}"))));
                }
            }
            Some(Event::Presented) => {
                self.confirmed = self.acknowledging.take();
            }
            Some(Event::SaveFailed(error)) => {
                let detail = format!("{error:?}");
                if self.relayout.is_some() && !self.leaving {
                    self.relayout_save_failures = self.relayout_save_failures.saturating_add(1);
                    if self.relayout_save_failures >= MAX_RELAYOUT_SAVE_FAILURES {
                        // Keep reading in the current layout; the save keeps retrying.
                        self.relayout = None;
                        self.relayout_save_failures = 0;
                        self.pending = if self.suspended { None } else { self.desired };
                        self.dispatch()?;
                        return Ok(Some(Notice::RelayoutAbandoned(detail)));
                    }
                }
                if self.leaving {
                    self.close_failures = self.close_failures.saturating_add(1);
                    if self.close_failures >= MAX_CLOSE_SAVE_FAILURES {
                        return Ok(Some(Notice::CloseExhausted(detail)));
                    }
                }
                return Ok(Some(Notice::SaveFailed(detail)));
            }
            Some(Event::SaveComplete(status)) => {
                self.close_failures = 0;
                self.last_save = Some(status);
                return Ok(Some(Notice::SaveComplete(status)));
            }
            Some(Event::Closed) => return Ok(Some(Notice::Closed)),
            Some(Event::AcknowledgeFailed(_) | Event::CloseFailed(_)) => {
                return Err(ModeError::InvalidState);
            }
            _ => {}
        }
        self.dispatch()?;
        Ok(None)
    }

    /// What the library may record after a clean close: the book's identity and, when the
    /// position store holds the last confirmed page, that page out of the page total. A protected
    /// fallback position is never reported as progress, and nothing is reported before a page
    /// was confirmed or while the close has not completed.
    pub fn reading_record(&self) -> Option<ReadingRecord> {
        if !self.is_closed() {
            return None;
        }
        let identity = self.identity?;
        let page = self.confirmed?;
        let durable = matches!(
            self.last_save,
            Some(SaveStatus::Saved(_) | SaveStatus::Unchanged)
        );
        Some(ReadingRecord {
            identity,
            progress: (durable && self.total > 0).then_some((page, self.total)),
        })
    }

    pub fn abort(self) -> Result<(), String> {
        self.mode
            .abort()
            .map_err(|_| "reader worker panicked during abort".to_owned())
    }

    pub fn shutdown(self) -> Result<(), String> {
        self.mode
            .shutdown()
            .map_err(|_| "reader screen did not close".to_owned())?
            .map_err(|_| "reader worker panicked".to_owned())
    }
}

#[cfg(test)]
mod tests;
