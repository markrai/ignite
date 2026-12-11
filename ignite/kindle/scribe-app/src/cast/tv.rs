//! The TV's own view of the open book (FT.4D.2d): rendered from the document, not from the
//! Kindle's grayscale page.
//!
//! One render thread per open book owns a second, read-only [`Book`] of the same file (the
//! Kindle's document is never re-laid out or touched). The UI thread only posts the Kindle's
//! displayed position (latest wins) and remote steps (bounded), and polls finished frames
//! (latest wins), so rendering and encoding never run on it.
//!
//! - **Fixed layouts (PDF, CBZ):** the TV shows the Kindle's page, rendered in RGB from the
//!   original page, fitted whole into the TV's safe area. Comic inversion is a Kindle display
//!   setting and is never applied to the TV. Colour pages are never reduced to grayscale.
//! - **EPUB:** the TV lays the book out for itself, as two landscape columns at a couch-legible
//!   size, in the Kindle's effective theme. The two layouts meet through [`TextSpan`]s
//!   (layout-independent unit offsets): the TV shows the spread that shares text with the
//!   Kindle's page, and when the remote moves the TV past the Kindle's page the Kindle is turned
//!   (with its own page turns) until its page holds the start of the TV spread. The Kindle stays
//!   authoritative for the position that is saved.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mupdf::IRect;

use super::image::png_rgb;
use super::jpeg;
use super::transport::{Encoded, ImageFormat, OutboundPage, PageKind};
use crate::reader_engine::tv::{self as render, page_holding, span_from, Rgb, TextSpan};
use crate::reader_engine::typography::TextStyle;
use crate::reader_engine::Book;

/// Share of each screen side kept clear of content (TV overscan: the action-safe area is 93%).
pub const SAFE_PERCENT: u32 = 93;
/// TV pixels per layout point for EPUB.
pub const TV_PX_PER_PT: f32 = 2.0;
/// Remote steps queued at most; more are dropped (the receiver already limits key rate).
pub const MAX_STEPS: usize = 8;
/// Kindle page turns one remote step may cause at most (a guard against a layout mismatch).
pub const MAX_CHASE: u32 = 32;
/// Chapters whose unit tables are kept.
const TABLE_CACHE: usize = 4;
/// How often the Kindle's dark mode is read again while pages are being shown.
const THEME_REFRESH: Duration = Duration::from_secs(5);
/// A PNG larger than this is re-encoded as JPEG (when the receiver takes JPEG).
const PNG_BUDGET: usize = 2 * 1024 * 1024;
const JPEG_QUALITY: u8 = 85;

/// The TV area pages are drawn in: the receiver's screen less overscan, even-sized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TvScreen {
    pub width: u32,
    pub height: u32,
    pub jpeg: bool,
    pub max_body: usize,
}

impl TvScreen {
    pub fn safe(max_width: u32, max_height: u32, jpeg: bool, max_body: usize) -> Self {
        let even = |v: u32| (v * SAFE_PERCENT / 100) & !1;
        Self {
            width: even(max_width).max(2),
            height: even(max_height).max(2),
            jpeg,
            max_body,
        }
    }
}

/// Where the theme comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeSource {
    /// The Kindle's display mode (`com.lab126.winmgr epdcMode`), re-read periodically.
    Kindle,
    /// Fixed (tests and hosts without the Kindle's display service).
    Fixed { dark: bool },
}

/// The book the TV shows.
#[derive(Clone, Debug, PartialEq)]
pub struct TvBook {
    pub path: PathBuf,
    pub title: String,
    pub reflowable: bool,
    /// The Kindle's EPUB typography (font family, spacing, alignment, publisher styles).
    pub style: TextStyle,
    /// The Kindle's base font size in points (the TV scales it to its own distance).
    pub kindle_em: f32,
    pub theme: ThemeSource,
}

/// What the Kindle displays now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KindleView {
    pub page: u32,
    pub total: u32,
    pub rtl: bool,
    /// The Kindle page's text (EPUB only).
    pub span: Option<TextSpan>,
}

pub enum TvOut {
    Frame(OutboundPage),
    /// Turn the Kindle one page (+1 next, -1 previous) so it follows the TV.
    KindleStep(i8),
    Failed(String),
}

#[derive(Default)]
struct Inbox {
    view: Option<KindleView>,
    steps: VecDeque<i8>,
    /// The TV lost what it showed (a new session, or the Kindle regained the display): the next
    /// frame goes out even when nothing changed.
    resend: bool,
}

#[derive(Default)]
struct Outbox {
    frame: Option<OutboundPage>,
    steps: VecDeque<i8>,
    failed: Option<String>,
}

struct Shared {
    stop: AtomicBool,
    inbox: Mutex<Inbox>,
    wake: Condvar,
    outbox: Mutex<Outbox>,
}

/// The render thread of one open book. Dropping it stops the thread without waiting (it ends
/// after the render in progress); owners bound how many may still be ending.
pub struct TvRenderer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    reflowable: bool,
}

impl TvRenderer {
    pub fn start(book: TvBook, screen: TvScreen) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            inbox: Mutex::new(Inbox::default()),
            wake: Condvar::new(),
            outbox: Mutex::new(Outbox::default()),
        });
        let worker = Arc::clone(&shared);
        let reflowable = book.reflowable;
        let thread = thread::Builder::new()
            .name("ignite-tv-render".into())
            .spawn(move || run(book, screen, &worker))?;
        Ok(Self {
            shared,
            thread: Some(thread),
            reflowable,
        })
    }

    pub fn is_reflowable(&self) -> bool {
        self.reflowable
    }

    /// The Kindle now displays `view` (latest wins). With `resend`, the frame for it goes out
    /// even when the TV's page did not change (the TV no longer shows it).
    pub fn show(&self, view: KindleView, resend: bool) {
        if let Ok(mut inbox) = self.shared.inbox.lock() {
            inbox.view = Some(view);
            inbox.resend |= resend;
        }
        self.shared.wake.notify_one();
    }

    /// The remote asked the TV for the next (+1) or previous (-1) spread (EPUB).
    pub fn step(&self, direction: i8) -> bool {
        let Ok(mut inbox) = self.shared.inbox.lock() else {
            return false;
        };
        if inbox.steps.len() >= MAX_STEPS {
            return false;
        }
        inbox.steps.push_back(direction.signum());
        drop(inbox);
        self.shared.wake.notify_one();
        true
    }

    /// A finished frame, a Kindle page turn to make, or a failure; never blocks.
    pub fn poll(&self) -> Option<TvOut> {
        let mut out = self.shared.outbox.lock().ok()?;
        if let Some(failed) = out.failed.take() {
            return Some(TvOut::Failed(failed));
        }
        if let Some(step) = out.steps.pop_front() {
            return Some(TvOut::KindleStep(step));
        }
        out.frame.take().map(TvOut::Frame)
    }

    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Asks the thread to end after the render in progress, without waiting.
    pub fn stop(&self) {
        self.halt();
    }

    /// Tests: waits for the thread to end.
    #[cfg(test)]
    pub(crate) fn join(mut self) {
        self.halt();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn halt(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.wake.notify_one();
    }
}

impl Drop for TvRenderer {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Reads the Kindle's display mode: `Y8INV` is the system dark mode (the panel shows Ignite's
/// black-on-white pages inverted). `None` when it cannot be read (not a Kindle).
pub fn kindle_dark_mode() -> Option<bool> {
    let mut child = Command::new("lipc-get-prop")
        .args(["com.lab126.winmgr", "epdcMode"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut text = String::new();
    use std::io::Read;
    child
        .stdout
        .take()?
        .take(64)
        .read_to_string(&mut text)
        .ok()?;
    match text.trim() {
        "Y8INV" => Some(true),
        "Y8" => Some(false),
        _ => None,
    }
}

/// The TV's EPUB stylesheet: the Kindle's typography, Ignite-managed margins, words that never
/// overflow a column, and the theme's colours (images keep theirs).
pub fn tv_css(style: &TextStyle, dark: bool) -> String {
    let mut css = TextStyle {
        managed_margins: true,
        ..*style
    }
    .user_css()
    .unwrap_or_default();
    css.push_str(
        "*{overflow-wrap:break-word !important}\
         pre{white-space:pre-wrap !important}",
    );
    if dark {
        css.push_str(
            "*{color:#ffffff !important;background-color:transparent !important;\
             border-color:#ffffff !important}",
        );
    }
    css
}

/// Foreground and background of the TV page.
pub fn theme_colours(dark: bool) -> ([u8; 3], [u8; 3]) {
    if dark {
        ([255, 255, 255], [0, 0, 0])
    } else {
        ([0, 0, 0], [255, 255, 255])
    }
}

/// The TV's text size for the Kindle's: proportionally larger or smaller, within couch range.
pub fn tv_em_px(kindle_em: f32) -> f32 {
    (22.0 + kindle_em * 0.65).clamp(26.0, 42.0)
}

/// Column geometry of an EPUB spread on the TV canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Columns {
    pub side: u32,
    pub top: u32,
    pub gutter: u32,
    pub width: u32,
    pub height: u32,
}

impl Columns {
    pub fn for_screen(screen: &TvScreen) -> Self {
        let side = screen.width * 5 / 100;
        let top = screen.height * 5 / 100;
        let gutter = screen.width * 6 / 100;
        Self {
            side,
            top,
            gutter,
            width: (screen.width - 2 * side - gutter) / 2,
            height: screen.height - 2 * top,
        }
    }

    pub fn x(&self, column: u32) -> u32 {
        self.side + column * (self.width + self.gutter)
    }
}

/// One TV page of an EPUB: one or two consecutive layout pages of one chapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spread {
    chapter: u32,
    /// First layout page, within the chapter.
    first: u32,
    pages: u32,
    /// First layout page of the chapter, in the whole document.
    chapter_first: u32,
}

struct Reflow {
    spreads: Vec<Spread>,
    /// Index of each chapter's first spread.
    chapter_spread: Vec<usize>,
    tables: VecDeque<(u32, Vec<u32>)>,
}

impl Reflow {
    fn build(book: &Book) -> Result<Self, String> {
        let counts = book.chapter_page_counts().map_err(|e| e.0)?;
        let mut spreads = Vec::new();
        let mut chapter_spread = Vec::with_capacity(counts.len());
        let mut first_page = 0u32;
        for (chapter, &pages) in counts.iter().enumerate() {
            chapter_spread.push(spreads.len());
            let mut first = 0;
            while first < pages {
                spreads.push(Spread {
                    chapter: chapter as u32,
                    first,
                    pages: (pages - first).min(2),
                    chapter_first: first_page,
                });
                first += 2;
            }
            first_page += pages;
        }
        if spreads.is_empty() {
            return Err("the book has no pages".into());
        }
        Ok(Self {
            spreads,
            chapter_spread,
            tables: VecDeque::new(),
        })
    }

    fn table(&mut self, book: &Book, chapter: u32) -> Result<&[u32], String> {
        if let Some(i) = self.tables.iter().position(|(c, _)| *c == chapter) {
            let entry = self.tables.remove(i).expect("present");
            self.tables.push_back(entry);
        } else {
            let starts = book.chapter_unit_starts(chapter).map_err(|e| e.0)?;
            if self.tables.len() >= TABLE_CACHE {
                self.tables.pop_front();
            }
            self.tables.push_back((chapter, starts));
        }
        Ok(&self.tables.back().expect("present").1)
    }

    fn span(&mut self, book: &Book, index: usize) -> Result<TextSpan, String> {
        let spread = self.spreads[index];
        let starts = self.table(book, spread.chapter)?;
        let first =
            span_from(spread.chapter, starts, spread.first).ok_or("spread outside its chapter")?;
        let last = span_from(spread.chapter, starts, spread.first + spread.pages - 1)
            .ok_or("spread outside its chapter")?;
        Ok(TextSpan {
            end: last.end,
            ..first
        })
    }

    /// The spread whose text holds `(chapter, offset)`.
    fn holding(&mut self, book: &Book, chapter: u32, offset: u32) -> Result<usize, String> {
        let Some(&base) = self.chapter_spread.get(chapter as usize) else {
            return Ok(0);
        };
        let page = page_holding(self.table(book, chapter)?, offset);
        let last = self
            .chapter_spread
            .get(chapter as usize + 1)
            .copied()
            .unwrap_or(self.spreads.len())
            .saturating_sub(1)
            .max(base);
        Ok((base + page as usize / 2).min(last))
    }
}

struct State {
    book: Book,
    meta: TvBook,
    screen: TvScreen,
    dark: bool,
    theme_read: Option<Instant>,
    reflow: Option<Reflow>,
    kindle: Option<KindleView>,
    /// Spread (EPUB) or page (fixed) on the TV.
    current: Option<usize>,
    /// What the last frame showed: (index, dark).
    shown: Option<(usize, bool)>,
    /// Kindle turns still allowed for the remote step being followed; `Some` while following.
    chase: Option<u32>,
    /// When a Kindle turn was asked for: wait for its view before asking again, for at most
    /// [`KINDLE_TURN_WAIT`] (the Kindle may not turn, for example while its controls are open).
    awaiting_kindle: Option<Instant>,
}

/// How long the TV waits for the Kindle to show a page turn it asked for.
const KINDLE_TURN_WAIT: Duration = Duration::from_secs(3);

fn run(meta: TvBook, screen: TvScreen, shared: &Shared) {
    render_loop(meta, screen, shared);
    // The TV's copy of the book is dropped by now: hand its memory back to the system (FT.4D RC).
    crate::reader_engine::release_free_memory();
}

fn render_loop(meta: TvBook, screen: TvScreen, shared: &Shared) {
    let mut state = match open(meta, screen) {
        Ok(state) => state,
        Err(error) => {
            if let Ok(mut out) = shared.outbox.lock() {
                out.failed = Some(error);
            }
            return;
        }
    };
    loop {
        let (view, steps, resend) = {
            let Ok(mut inbox) = shared.inbox.lock() else {
                return;
            };
            while inbox.view.is_none()
                && inbox.steps.is_empty()
                && !shared.stop.load(Ordering::SeqCst)
            {
                inbox = match shared.wake.wait_timeout(inbox, THEME_REFRESH) {
                    Ok((guard, _)) => guard,
                    Err(_) => return,
                };
                if inbox.view.is_none() && inbox.steps.is_empty() && state.kindle.is_some() {
                    break; // periodic theme check while a page is shown
                }
            }
            if shared.stop.load(Ordering::SeqCst) {
                return;
            }
            (
                inbox.view.take(),
                std::mem::take(&mut inbox.steps),
                std::mem::take(&mut inbox.resend),
            )
        };
        if resend {
            state.shown = None;
        }
        let mut asks = Vec::new();
        let result = state.advance(view, steps, &mut asks).and_then(|()| {
            if shared.stop.load(Ordering::SeqCst) {
                return Ok(None);
            }
            state.render_if_changed()
        });
        let Ok(mut out) = shared.outbox.lock() else {
            return;
        };
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        out.steps.extend(asks);
        match result {
            Ok(Some(frame)) => out.frame = Some(frame),
            Ok(None) => {}
            Err(error) => out.failed = Some(error),
        }
    }
}

fn open(meta: TvBook, screen: TvScreen) -> Result<State, String> {
    let book = Book::open_path(&meta.path).map_err(|e| e.0)?;
    let mut state = State {
        book,
        meta,
        screen,
        dark: false,
        theme_read: None,
        reflow: None,
        kindle: None,
        current: None,
        shown: None,
        chase: None,
        awaiting_kindle: None,
    };
    state.refresh_theme(true)?;
    Ok(state)
}

impl State {
    /// Re-reads the theme when due; an EPUB is restyled when it changed (colours only, so the
    /// pagination and every span stay the same).
    fn refresh_theme(&mut self, force: bool) -> Result<(), String> {
        if !force
            && self
                .theme_read
                .is_some_and(|at| at.elapsed() < THEME_REFRESH)
        {
            return Ok(());
        }
        self.theme_read = Some(Instant::now());
        let dark = match self.meta.theme {
            ThemeSource::Fixed { dark } => dark,
            ThemeSource::Kindle => kindle_dark_mode().unwrap_or(false),
        };
        if !self.meta.reflowable || (!force && dark == self.dark) {
            self.dark = dark;
            return Ok(());
        }
        self.dark = dark;
        let columns = Columns::for_screen(&self.screen);
        self.book
            .set_style_css(self.meta.style.book_styles, &tv_css(&self.meta.style, dark))
            .map_err(|e| e.0)?;
        self.book
            .layout(
                columns.width as f32 / TV_PX_PER_PT,
                columns.height as f32 / TV_PX_PER_PT,
                tv_em_px(self.meta.kindle_em) / TV_PX_PER_PT,
            )
            .map_err(|e| e.0)?;
        if force || self.reflow.is_none() {
            self.reflow = Some(Reflow::build(&self.book)?);
        }
        Ok(())
    }

    fn kindle_at_end(&self) -> bool {
        self.kindle.is_some_and(|k| k.page + 1 >= k.total)
    }

    /// Applies the Kindle's new position and the remote's steps; queues Kindle turns in `asks`.
    fn advance(
        &mut self,
        view: Option<KindleView>,
        steps: VecDeque<i8>,
        asks: &mut Vec<i8>,
    ) -> Result<(), String> {
        self.refresh_theme(false)?;
        if let Some(view) = view {
            self.kindle = Some(view);
            self.awaiting_kindle = None;
        }
        let Some(kindle) = self.kindle else {
            return Ok(()); // nothing to show before the Kindle says where it is
        };
        let Some(reflow) = self.reflow.as_mut() else {
            // Fixed layout: the TV shows the Kindle's page; the remote turns the Kindle.
            self.current = Some(kindle.page as usize);
            return Ok(());
        };
        let Some(kspan) = kindle.span else {
            return Ok(()); // a reflowable page always carries its span
        };
        if !steps.is_empty() {
            let last = reflow.spreads.len() - 1;
            let mut at = match self.current {
                Some(at) => at,
                None => reflow.holding(&self.book, kspan.chapter, kspan.start)?,
            };
            for step in steps {
                at = if step > 0 {
                    (at + 1).min(last)
                } else {
                    at.saturating_sub(1)
                };
            }
            self.current = Some(at);
            self.chase = Some(MAX_CHASE);
        }
        let current = match self.current {
            Some(at) => at,
            None => {
                let at = reflow.holding(&self.book, kspan.chapter, kspan.start)?;
                self.current = Some(at);
                at
            }
        };
        let tv = reflow.span(&self.book, current)?;
        if let Some(left) = self.chase {
            // Following the remote: turn the Kindle until its page holds the spread's start.
            if self
                .awaiting_kindle
                .is_some_and(|at| at.elapsed() < KINDLE_TURN_WAIT)
            {
                return Ok(());
            }
            let ahead = !tv.starts_before(kspan.chapter, kspan.end.max(kspan.start + 1))
                && !self.kindle_at_end();
            let behind = tv.starts_before(kspan.chapter, kspan.start) && kindle.page > 0;
            if (ahead || behind) && left > 0 {
                asks.push(if ahead { 1 } else { -1 });
                self.awaiting_kindle = Some(Instant::now());
                self.chase = Some(left - 1);
            } else {
                self.chase = None;
            }
            return Ok(());
        }
        // Following the Kindle: keep the spread while it shares text with the Kindle's page.
        if !tv.overlaps(&kspan) {
            self.current = Some(reflow.holding(&self.book, kspan.chapter, kspan.start)?);
        }
        Ok(())
    }

    fn render_if_changed(&mut self) -> Result<Option<OutboundPage>, String> {
        let Some(current) = self.current else {
            return Ok(None);
        };
        let key = (current, self.dark && self.meta.reflowable);
        if self.shown == Some(key) {
            return Ok(None);
        }
        let started = Instant::now();
        let spreads = self.reflow.as_ref().map(|r| r.spreads.len() as u32);
        let (rgb, page, total, rtl, artwork) = match spreads {
            Some(spreads) => {
                let rgb = self.render_spread(current)?;
                (rgb, current as u32, spreads, false, false)
            }
            None => {
                let kindle = self.kindle.ok_or("no Kindle page")?;
                let rgb = self
                    .book
                    .render_fit_rgb(kindle.page, self.screen.width, self.screen.height)
                    .map_err(|e| e.0)?;
                let comic = self
                    .meta
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("cbz"));
                (rgb, kindle.page, kindle.total, kindle.rtl, comic)
            }
        };
        let rendered = started.elapsed();
        let encoded = encode(&rgb, &self.screen, artwork)?;
        println!(
            "cast_tv_frame index={current} {}x{} format={:?} bytes={} render_ms={} encode_ms={}",
            rgb.width,
            rgb.height,
            encoded.format,
            encoded.bytes.len(),
            rendered.as_millis(),
            (started.elapsed() - rendered).as_millis()
        );
        self.shown = Some(key);
        Ok(Some(OutboundPage {
            kind: PageKind::Book,
            title: self.meta.title.clone(),
            page,
            total,
            rtl,
            width: rgb.width,
            height: rgb.height,
            stride: 0,
            gray: Vec::new(),
            encoded: Some(encoded),
            epoch: 0,
        }))
    }

    /// Draws one spread: the theme's background over the whole safe area and each layout page
    /// in its column. A page whose content is wider than its column (an image or table MuPDF
    /// could not narrow) is drawn smaller rather than cut.
    pub(crate) fn render_spread(&self, index: usize) -> Result<Rgb, String> {
        let reflow = self.reflow.as_ref().ok_or("not reflowable")?;
        let spread = reflow.spreads[index];
        let columns = Columns::for_screen(&self.screen);
        let (_, bg) = theme_colours(self.dark);
        let canvas = render::canvas(self.screen.width, self.screen.height, bg).map_err(|e| e.0)?;
        let column_pt = columns.width as f32 / TV_PX_PER_PT;
        for column in 0..spread.pages {
            let page = spread.chapter_first + spread.first + column;
            let (shrink, shift) = match self.book.content_extent_x(page).map_err(|e| e.0)? {
                Some((left, right)) if left < -0.5 || right > column_pt + 0.5 => {
                    let left = left.min(0.0);
                    let wide = (right.max(column_pt) - left).max(1.0);
                    (column_pt / wide, -left)
                }
                _ => (1.0, 0.0),
            };
            let scale = TV_PX_PER_PT * shrink;
            let x = columns.x(column) as f32 + shift * scale;
            // The clip keeps overhanging glyphs (half a margin either side) out of the other
            // column and off the canvas edge.
            let reach = columns.gutter.min(columns.side) / 2;
            let clip = IRect {
                x0: (columns.x(column) - reach) as i32,
                y0: (columns.top / 2) as i32,
                x1: (columns.x(column) + columns.width + reach) as i32,
                y1: (columns.top + columns.height + columns.top / 2) as i32,
            };
            self.book
                .draw_page_rgb(page, &canvas, x, columns.top as f32, scale, clip)
                .map_err(|e| e.0)?;
        }
        render::into_rgb(&canvas).map_err(|e| e.0)
    }
}

/// PNG for text (exact, compact on flat backgrounds); JPEG for artwork, or for a page whose PNG
/// would be too large. Never larger than the receiver accepts.
pub fn encode(rgb: &Rgb, screen: &TvScreen, artwork: bool) -> Result<Encoded, String> {
    let jpeg = |rgb: &Rgb| {
        jpeg::encode_rgb(rgb.width, rgb.height, &rgb.data, JPEG_QUALITY).map(|bytes| Encoded {
            format: ImageFormat::Jpeg,
            bytes,
        })
    };
    let encoded = if artwork && screen.jpeg {
        jpeg(rgb)
    } else {
        match png_rgb(rgb.width, rgb.height, &rgb.data) {
            Some(png) if png.len() <= PNG_BUDGET.min(screen.max_body) || !screen.jpeg => {
                Some(Encoded {
                    format: ImageFormat::Png,
                    bytes: png,
                })
            }
            _ => jpeg(rgb),
        }
    };
    let encoded = encoded.ok_or("page could not be encoded")?;
    if encoded.bytes.len() > screen.max_body {
        return Err(format!(
            "page image is {} bytes, over the receiver's {}",
            encoded.bytes.len(),
            screen.max_body
        ));
    }
    Ok(encoded)
}

#[cfg(test)]
mod bench;
#[cfg(test)]
pub(crate) mod tests;
