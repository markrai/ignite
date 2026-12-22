use super::*;
use crate::display_events::{ReaderDisplaySource, ReaderObservation};
use crate::orientation_reconcile::{self, Outcome, Reconciler, Trigger};
use crate::orientation_watch::{Repaint, Watcher};
use crate::reader_engine::app::display::{self, Notice, Presentation, ReaderScreen, Viewport};
use crate::reader_engine::app::gesture::{Gesture, Tracker};
use crate::reader_engine::app::library::{
    activity, preview::Worker as PreviewWorker, BookList, LibraryAction, Redraw,
};
use crate::reader_engine::app::preferences::{self, ReadingPreferences};
use crate::reader_engine::app::reader_ui::{ReaderUi, ReadingStatus, Target, UiEvent, ViewStatus};
use crate::reader_engine::app::{ReaderMode, ReaderPaths, DEFAULT_READER_ROOT};
use crate::reader_engine::coordinator::SavePolicy;
use crate::reader_engine::fixed::Frame;
use crate::reader_engine::session::PageLayout;
use crate::ui_gfx::{Canvas, Rect};

pub(super) struct Launch {
    paths: ReaderPaths,
    book: PathBuf,
    preferences: Option<ReadingPreferences>,
    title: Option<String>,
}

impl Launch {
    pub(super) fn for_book(
        paths: ReaderPaths,
        book: PathBuf,
        preferences: ReadingPreferences,
        title: Option<String>,
    ) -> Self {
        Self {
            paths,
            book,
            preferences: Some(preferences),
            title,
        }
    }

    pub(super) fn parse(
        args: &[String],
        protected: &[&Path],
    ) -> Result<(Option<Self>, Option<ReaderPaths>), String> {
        let mut book = None;
        let mut root = None;
        let mut library = false;
        for (index, arg) in args.iter().enumerate() {
            let slot = match arg.as_str() {
                "--reader-display-library" if !library => {
                    library = true;
                    continue;
                }
                "--reader-display-book" => &mut book,
                "--reader-display-root" => &mut root,
                _ if arg.starts_with("--reader-display-") => {
                    return Err("unknown reader display option".into());
                }
                _ => continue,
            };
            let value = args
                .get(index + 1)
                .filter(|value| !value.is_empty() && !value.starts_with("--"))
                .ok_or("reader display option requires a value")?;
            if slot.replace(PathBuf::from(value)).is_some() {
                return Err("duplicate reader display option".into());
            }
        }
        if library && book.is_some() {
            return Err("select a book or the library, not both".into());
        }
        if book.is_none() && !library {
            return if root.is_some() {
                Err("reader display root requires a book or library".into())
            } else {
                Ok((None, None))
            };
        }
        if !args.iter().any(|arg| arg == "--confirm-write") {
            return Err("reader display requires --confirm-write".into());
        }
        // Hosted (lifecycle relay) admission covers the Books library only: the direct-book
        // diagnostic stays standalone. Hosted display authority comes from the host's
        // display-monitor snapshot, never from the live pipe alone.
        if book.is_some() && args.iter().any(|arg| arg == "--display-events-stdin") {
            return Err("direct reader display book requires a standalone launch".into());
        }
        let root = root.unwrap_or_else(|| PathBuf::from(DEFAULT_READER_ROOT));
        let paths = ReaderPaths::new(&root, protected)?;
        if let Some(book) = book {
            paths.book(&book)?;
            Ok((
                Some(Self {
                    paths,
                    book,
                    preferences: None,
                    title: None,
                }),
                None,
            ))
        } else {
            Ok((None, Some(paths)))
        }
    }
}

pub(super) struct Devices<'a> {
    pub ctrl: &'a mut KindleCtrl,
    pub input: &'a mut InputPump,
    pub touch: Option<&'a mut (TouchPump, TouchMapping)>,
    pub display: &'a mut DisplayEventReceiver,
    pub authority_source: ReaderDisplaySource,
    pub calibration: &'a mut DeviceCalibration,
    pub orient: &'a mut Reconciler,
    pub orientation_watch: Option<&'a Watcher>,
    pub orientation_repaint: &'a mut Repaint,
    pub orientation_dirty: bool,
    pub stop: &'a AtomicBool,
    /// FT.4D.2a/b: the application-scoped casting service (it outlives each book). Remote keys
    /// enter the same reader targets as local taps; presented pages go to the TV; the controls
    /// offer CAST while the experiment is enabled.
    #[cfg(feature = "experimental_roku_cast")]
    pub cast: Option<&'a mut crate::cast::service::CastService>,
}

impl Devices<'_> {
    fn observation(&self) -> ReaderObservation {
        self.display.reader_observation_for(self.authority_source)
    }

    fn retains_authority(&self, expected: ReaderObservation) -> bool {
        !self.orient.presents_blocked()
            && expected.retains_authority(self.observation(), self.stop.load(Ordering::SeqCst))
    }

    fn check_orientation(&mut self, trigger: Trigger) -> Result<bool, String> {
        let outcome = read_orientation(
            self.orient,
            self.ctrl,
            self.calibration,
            self.touch.as_deref_mut(),
            trigger,
        )?;
        let changed = !matches!(outcome, Outcome::Current | Outcome::HoldContinues);
        if changed {
            self.orientation_dirty = true;
            self.orientation_repaint.clear();
        }
        Ok(changed)
    }

    fn poll_orientation(&mut self, awake: bool, repaint_eligible: bool) -> Result<(), String> {
        let now = Instant::now();
        let latest = self.orientation_watch.and_then(Watcher::take_latest);
        if latest.is_some() {
            self.orient.on_sensor(now);
        }
        self.orientation_repaint.observe(now, awake, latest);
        if self.orient.check_due(now) {
            let trigger = if self.orient.holding() {
                Trigger::Hold
            } else {
                Trigger::Sensor
            };
            self.check_orientation(trigger)?;
        }
        if !self.orient.presents_blocked()
            && self
                .orientation_repaint
                .take_due(now, awake && repaint_eligible)
        {
            self.check_orientation(Trigger::Present)?;
            self.orientation_dirty = true;
        }
        Ok(())
    }
}

fn read_orientation(
    orient: &mut Reconciler,
    ctrl: &mut KindleCtrl,
    calibration: &mut DeviceCalibration,
    touch: Option<&mut (TouchPump, TouchMapping)>,
    trigger: Trigger,
) -> Result<Outcome, String> {
    let transport = ctrl.transport();
    let outcome = orient.check(
        Instant::now(),
        || transport.fb_query_var(),
        || transport.fb_query_fix(),
    );
    match &outcome {
        Outcome::Changed { to, .. } | Outcome::HoldReleased { rotate: to, .. } => {
            orientation_reconcile::apply_rotation(*to, calibration, touch.map(|(_, m)| m))?;
        }
        Outcome::Unsafe { .. } | Outcome::HoldExpired { .. } => {
            ctrl.transport_mut().fence_framebuffer("reader orientation");
        }
        _ => {}
    }
    if outcome != Outcome::Current {
        println!("reader_orientation trigger={trigger:?} outcome={outcome:?}");
    }
    Ok(outcome)
}

pub(super) fn validate_handoff(
    orient: &mut Reconciler,
    ctrl: &mut KindleCtrl,
    calibration: &mut DeviceCalibration,
    touch: Option<&mut (TouchPump, TouchMapping)>,
) -> Result<(), String> {
    read_orientation(orient, ctrl, calibration, touch, Trigger::ReaderReturn)?;
    if orient.presents_blocked() {
        ctrl.transport_mut()
            .fence_framebuffer("reader handoff orientation");
        return Err("reader handoff framebuffer not safe to present".into());
    }
    Ok(())
}

struct ReaderTouch {
    tracker: Tracker,
    barrier: Instant,
    clock: Instant,
    last_pen: Instant,
    proximity: Option<bool>,
    ended: bool,
    contact_down: bool,
}

impl ReaderTouch {
    fn new(width: u32, touch: Option<&(TouchPump, TouchMapping)>) -> Self {
        let now = Instant::now();
        let mut result = Self {
            tracker: Tracker::new(width),
            barrier: now,
            clock: now,
            last_pen: now,
            proximity: None,
            ended: false,
            contact_down: false,
        };
        result.reset(touch);
        result
    }

    fn reset(&mut self, touch: Option<&(TouchPump, TouchMapping)>) {
        self.barrier = Instant::now();
        let clear = touch.and_then(|(pump, _)| pump.contacts_clear()) == Some(true);
        self.contact_down = !clear;
        self.tracker.reset(clear);
    }

    fn note_pen(&mut self) {
        self.last_pen = Instant::now();
        self.tracker.poison_active();
    }

    fn idle_for_repaint(&self, touch: Option<&(TouchPump, TouchMapping)>) -> bool {
        self.ended
            || touch
                .is_none_or(|(pump, _)| pump.backlog() == 0 && pump.contacts_clear() != Some(false))
    }

    fn pen_quiet(&self, input: &InputPump) -> bool {
        input.tool_in_proximity() == Some(false)
            && input.backlog() == 0
            && self.last_pen.elapsed() >= Duration::from_millis(crate::touch::STYLUS_QUIET_MS)
    }

    fn poll(
        &mut self,
        devices: &mut Devices<'_>,
        visible: bool,
    ) -> Result<Option<Gesture>, String> {
        if self.ended || devices.touch.is_none() {
            return Ok(None);
        }
        let proximity = devices.input.tool_in_proximity();
        if proximity != self.proximity {
            self.proximity = proximity;
            self.note_pen();
        }
        let blocked = !visible || !self.pen_quiet(devices.input);
        if blocked {
            self.tracker.poison_active();
        }
        for _ in 0..64 {
            let Some((at, item)) = devices
                .touch
                .as_deref()
                .and_then(|(pump, _)| pump.try_next())
            else {
                break;
            };
            match item {
                TouchPoll::Frame(frame) => {
                    let edge =
                        orientation_reconcile::finger_edge(self.contact_down, &frame.contacts);
                    self.contact_down = !frame.contacts.is_empty();
                    if at <= self.barrier {
                        continue;
                    }
                    if edge {
                        let trigger = if self.contact_down {
                            Trigger::FingerDown
                        } else {
                            Trigger::FingerUp
                        };
                        if devices.check_orientation(trigger)? {
                            return Ok(None);
                        }
                    }
                    let stale = at.elapsed() > Duration::from_millis(250);
                    let ms = at.saturating_duration_since(self.clock).as_millis() as u64;
                    let blocked = blocked
                        || stale
                        || at.saturating_duration_since(self.last_pen)
                            < Duration::from_millis(crate::touch::STYLUS_QUIET_MS)
                        || devices.input.tool_in_proximity() != Some(false)
                        || devices.input.backlog() != 0
                        || devices.orient.presents_blocked();
                    let Some((_, mapping)) = devices.touch.as_deref() else {
                        break;
                    };
                    if let Some(gesture) = self.tracker.frame(&frame, mapping, ms, blocked) {
                        return Ok(Some(gesture));
                    }
                }
                TouchPoll::Gap => self.tracker.reset(false),
                TouchPoll::EndOfStream => {
                    self.ended = true;
                    self.tracker.reset(false);
                    break;
                }
                TouchPoll::WouldBlock => {}
            }
        }
        Ok(None)
    }
}

/// EPUB page turns use a partial GC16 update of the whole panel (only changed pixels transition,
/// no full-screen flash); every this many presentations, and on opening and after a relayout, a
/// full GC16 refresh clears accumulated ghosting.
const FULL_REFRESH_EVERY: u32 = 8;
/// Fixed layouts (PDF, CBZ: image-heavy pages, FT.4B) refresh fully on every new page. Moving the
/// window on the same page (zoom, pan, fit) is partial, with a full refresh every this many.
const FIXED_FULL_REFRESH_EVERY: u32 = 4;

/// When nothing happened for this long, the reader loop sleeps longer between polls.
const IDLE_AFTER: Duration = Duration::from_millis(1_000);
const BUSY_POLL: Duration = Duration::from_millis(2);
const IDLE_POLL: Duration = Duration::from_millis(12);

/// Full refresh decision for immersive presentations.
#[derive(Debug)]
struct RefreshPolicy {
    since_full: u32,
    force_full: bool,
    every: u32,
    /// Fixed layouts: every change of page is a full refresh.
    full_on_new_page: bool,
    last_page: Option<u32>,
}

impl RefreshPolicy {
    fn new() -> Self {
        Self {
            since_full: 0,
            force_full: true,
            every: FULL_REFRESH_EVERY,
            full_on_new_page: false,
            last_page: None,
        }
    }

    fn fixed() -> Self {
        Self {
            every: FIXED_FULL_REFRESH_EVERY,
            full_on_new_page: true,
            ..Self::new()
        }
    }

    fn next_is_full(&self, page: u32) -> bool {
        self.force_full
            || (self.full_on_new_page && self.last_page != Some(page))
            || self.since_full + 1 >= self.every
    }

    fn presented(&mut self, full: bool, page: u32) {
        self.last_page = Some(page);
        if full {
            self.since_full = 0;
            self.force_full = false;
        } else {
            self.since_full += 1;
        }
    }
}

/// Immersive reader state that lives beside the [`ReaderScreen`]: the controls, the page pixels
/// they cover (restored when they close) and the refresh policy.
struct Immersive {
    ui: ReaderUi,
    title: String,
    /// Fixed-layout books (PDF, CBZ): `Some(comic)`, where comics also offer inversion.
    fixed: Option<bool>,
    book: PathBuf,
    paths: ReaderPaths,
    preferences: ReadingPreferences,
    /// The layout the book is in.
    layout: PageLayout,
    /// The layout an accepted settings change is moving to, until the relayout completes or is
    /// abandoned.
    requested: Option<PageLayout>,
    /// The visible framebuffer rows under the open controls.
    backup: Option<Vec<u8>>,
    painted: Vec<Rect>,
    refresh: RefreshPolicy,
    /// The casting service revision the controls last reflected (FT.4D.2b).
    #[cfg(feature = "experimental_roku_cast")]
    cast_seen: u64,
    /// The layout the TV renderer was last told about (FT.4D.2d).
    #[cfg(feature = "experimental_roku_cast")]
    cast_layout: Option<PageLayout>,
}

fn visible_rows(geo: &FbGeometry) -> std::ops::Range<usize> {
    let line = geo.line_length as usize;
    geo.yoffset as usize * line..(geo.yoffset + geo.yres) as usize * line
}

/// Reading status for the controls: the displayed page (chapter, progress, chapter jumps and
/// return all describe what is on the panel). `None` while nothing is displayed or a relayout is
/// pending, which also keeps every control inert until the new layout's page appears.
fn status<'a>(
    screen: &'a ReaderScreen,
    title: &'a str,
    fixed: Option<bool>,
) -> Option<ReadingStatus<'a>> {
    if screen.relayout_pending() {
        return None;
    }
    let page = screen.displayed_page()?;
    (screen.total() > 0).then(|| ReadingStatus {
        page,
        total: screen.total(),
        title,
        contents: screen.contents(),
        return_to: screen.return_to(),
        view: view_status(screen, fixed),
        links: screen.links(),
    })
}

/// The fixed-layout view the controls show: the requested frame and, for comics, inversion.
fn view_status(screen: &ReaderScreen, fixed: Option<bool>) -> Option<ViewStatus> {
    fixed.map(|comic| ViewStatus {
        frame: screen.frame(),
        invert: comic.then(|| screen.view().inverts_pages()),
    })
}

/// Outcome of painting the controls under the display-authority checks of a page presentation.
#[derive(Debug, PartialEq, Eq)]
enum Painted {
    Done,
    Interrupted,
    /// The panel reported a refresh collision: what is visible is unknown, so the reader leaves
    /// (as for a page presentation collision).
    Collided(String),
}

/// One rectangle refresh: `(marker, collision)`, or `None` when it fell off the panel.
type RectRefresh = Result<Option<(u32, u32)>, String>;

/// Refreshes `rects` one by one, revalidating display authority before each submission and
/// after each completes, and stopping at the first collision.
fn refresh_checked(
    rects: &[Rect],
    mut authorized: impl FnMut() -> bool,
    mut refresh: impl FnMut(Rect) -> RectRefresh,
) -> Result<Painted, String> {
    for rect in rects {
        if !authorized() {
            return Ok(Painted::Interrupted);
        }
        let result = refresh(*rect)?;
        if !authorized() {
            return Ok(Painted::Interrupted);
        }
        if let Some((marker, collision)) = result {
            if collision != 0 {
                return Ok(Painted::Collided(format!(
                    "reader controls refresh collision marker={marker} collision={collision}"
                )));
            }
        }
    }
    Ok(Painted::Done)
}

impl Immersive {
    fn refresh(
        devices: &mut Devices<'_>,
        before: ReaderObservation,
        rects: &[Rect],
    ) -> Result<Painted, String> {
        let observe = std::cell::RefCell::new(devices);
        refresh_checked(
            rects,
            || observe.borrow().retains_authority(before),
            |rect| {
                observe
                    .borrow_mut()
                    .ctrl
                    .transport_mut()
                    .refresh_rect_reported(rect)
            },
        )
    }

    /// Paints the open controls over the page (restoring the page under previously painted
    /// controls first), then refreshes the union of old and new areas with partial updates.
    fn paint(
        &mut self,
        screen: &ReaderScreen,
        devices: &mut Devices<'_>,
        observed: ReaderObservation,
        geo: &FbGeometry,
    ) -> Result<Painted, String> {
        let Some(status) = status(screen, &self.title, self.fixed) else {
            return Ok(Painted::Done);
        };
        let before = devices.observation();
        if !observed.retains_authority(before, devices.stop.load(Ordering::SeqCst)) {
            return Ok(Painted::Interrupted);
        }
        let transport = devices.ctrl.transport_mut();
        let rows = visible_rows(geo);
        let fb = transport.fb.as_slice_mut();
        match &self.backup {
            Some(saved) => fb[rows.clone()].copy_from_slice(saved),
            None => self.backup = Some(fb[rows].to_vec()),
        }
        let rects = {
            let mut canvas = Canvas::new(fb, geo)?;
            self.ui.paint(&mut canvas, &status)?
        };
        let areas: Vec<Rect> = self.painted.iter().chain(&rects).copied().collect();
        self.painted = rects;
        Self::refresh(devices, before, &areas)
    }

    /// Restores the page under the closed controls.
    fn restore(
        &mut self,
        devices: &mut Devices<'_>,
        observed: ReaderObservation,
        geo: &FbGeometry,
    ) -> Result<Painted, String> {
        let Some(saved) = self.backup.take() else {
            self.painted.clear();
            return Ok(Painted::Done);
        };
        let painted = std::mem::take(&mut self.painted);
        let before = devices.observation();
        if !observed.retains_authority(before, devices.stop.load(Ordering::SeqCst)) {
            return Ok(Painted::Interrupted);
        }
        devices.ctrl.transport_mut().fb.as_slice_mut()[visible_rows(geo)].copy_from_slice(&saved);
        Self::refresh(devices, before, &painted)
    }

    /// Forgets the controls without touching the panel (the next page composition covers them,
    /// or display authority was lost).
    fn forget(&mut self) {
        self.backup = None;
        self.painted.clear();
    }

    /// Paints a one-line notice into the footer (shown until the next page replaces it).
    fn notice(
        &mut self,
        text: &str,
        view: Viewport,
        devices: &mut Devices<'_>,
        observed: ReaderObservation,
        geo: &FbGeometry,
    ) -> Result<Painted, String> {
        let before = devices.observation();
        if !observed.retains_authority(before, devices.stop.load(Ordering::SeqCst)) {
            return Ok(Painted::Interrupted);
        }
        let transport = devices.ctrl.transport_mut();
        {
            let mut canvas = Canvas::new(transport.fb.as_slice_mut(), geo)?;
            let line = display::StatusLine {
                left: text.to_owned(),
                right: String::new(),
            };
            display::paint_status(&mut canvas, view, &line);
        }
        Self::refresh(devices, before, &[view.footer()])
    }
}

/// What the reader loop must do after the controls handled a tap.
enum Follow {
    None,
    Interrupted,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn handle_ui(
    event: UiEvent,
    screen: &mut ReaderScreen,
    imm: &mut Immersive,
    devices: &mut Devices<'_>,
    observed: ReaderObservation,
    geo: &FbGeometry,
) -> Result<Follow, String> {
    let painted = match event {
        UiEvent::None => Painted::Done,
        UiEvent::Turn(action) => {
            screen
                .action(action)
                .map_err(|error| format!("reader action: {error:?}"))?;
            Painted::Done
        }
        UiEvent::Leave => {
            imm.forget();
            screen
                .leave()
                .map_err(|error| format!("reader leave: {error:?}"))?;
            Painted::Done
        }
        UiEvent::Jump(page) | UiEvent::Return(page) => {
            let remember = matches!(event, UiEvent::Jump(_));
            if screen.go_to(page, remember) {
                // The controls stay visible until the new page replaces the whole panel.
                imm.forget();
                Painted::Done
            } else {
                imm.restore(devices, observed, geo)?
            }
        }
        UiEvent::Repaint => imm.paint(screen, devices, observed, geo)?,
        UiEvent::Close => imm.restore(devices, observed, geo)?,
        #[cfg(feature = "experimental_roku_cast")]
        UiEvent::OpenCast => {
            let view = devices
                .cast
                .as_deref_mut()
                .filter(|s| s.enabled())
                .map(|service| {
                    // Opening CAST is the explicit request to choose a TV: search now, unless a
                    // session is already starting or running.
                    if !service.is_active() {
                        service.refresh();
                    }
                    imm.cast_seen = service.revision();
                    service.view()
                });
            match view {
                Some(view) => {
                    imm.ui.open_cast(view);
                    imm.paint(screen, devices, observed, geo)?
                }
                None => Painted::Done,
            }
        }
        #[cfg(feature = "experimental_roku_cast")]
        UiEvent::Cast(request) => {
            use crate::cast::panel::CastRequest;
            let closed = request == CastRequest::Close;
            if let Some(service) = devices.cast.as_deref_mut() {
                match request {
                    CastRequest::Refresh => service.refresh(),
                    CastRequest::Connect { address, name } => service.connect(address, name),
                    CastRequest::Code(code) => {
                        if !service.enter_code(&code) {
                            eprintln!("cast_code_not_accepted");
                        }
                    }
                    CastRequest::Stop => service.stop(),
                    CastRequest::Close => service.cancel_discovery(),
                    CastRequest::Forget { receiver } => {
                        service.forget(&receiver);
                    }
                }
                imm.ui
                    .set_cast(service.enabled().then(|| service.is_active()));
                imm.ui.sync_cast(service.view());
                imm.cast_seen = service.revision();
            }
            if closed {
                imm.restore(devices, observed, geo)?
            } else {
                imm.paint(screen, devices, observed, geo)?
            }
        }
        // A relayout is already requested or running (the controls are inert then, see `status`):
        // a second one must not replace it.
        UiEvent::Apply(_) if screen.relayout_pending() => Painted::Done,
        UiEvent::View(view) => {
            // Fixed layouts: the change applies at once (the controls stay open and the page is
            // shown again under them) and is remembered for next time. A failed save keeps the
            // change for this book only.
            let mut next = imm.preferences;
            next.fit = view.frame.fit;
            next.crop = view.frame.crop;
            next.direction = view.frame.direction;
            if let Some(invert) = view.invert {
                next.invert_comics = invert;
            }
            match preferences::save(&imm.paths, next) {
                Ok(()) => println!("reading_view_applied"),
                Err(error) => eprintln!("reading_preferences_save_failed detail={error}"),
            }
            imm.preferences = next;
            imm.ui.settings_applied(next);
            let drawing = screen
                .view()
                .with_inverted_pages(view.invert.unwrap_or(false));
            if screen.reframe(drawing, view.frame) {
                imm.paint(screen, devices, observed, geo)?
            } else {
                Painted::Done
            }
        }
        UiEvent::Apply(next) if imm.fixed.is_some() => match preferences::save(&imm.paths, next) {
            Ok(()) => {
                println!("reading_preferences_applied in_book=true");
                imm.ui.settings_applied(next);
                imm.preferences = next;
                let current = next.for_book(&imm.book);
                let drawing = screen
                    .view()
                    .with_inverted_pages(current.inverts_pages(&imm.book));
                let frame = Frame {
                    fit: current.fit,
                    crop: current.crop,
                    direction: current.direction,
                    ..screen.frame()
                };
                if (drawing != screen.view() || frame != screen.frame())
                    && screen.reframe(drawing, frame)
                {
                    // The settings panel stays until the page shown again replaces it.
                    imm.forget();
                    Painted::Done
                } else {
                    imm.restore(devices, observed, geo)?
                }
            }
            Err(error) => {
                eprintln!("reading_preferences_save_failed detail={error}");
                imm.ui.settings_failed();
                imm.paint(screen, devices, observed, geo)?
            }
        },
        UiEvent::Apply(next) => match preferences::save(&imm.paths, next) {
            Ok(()) => {
                println!("reading_preferences_applied in_book=true");
                imm.ui.settings_applied(next);
                imm.preferences = next;
                let current = next.for_book(&imm.book);
                let view = Viewport::immersive(geo, current.margins)?;
                let (width, height) = view.render_box();
                let layout = current.page_layout(width, height);
                if layout == imm.layout && view == screen.view() {
                    imm.restore(devices, observed, geo)?
                } else if screen.relayout(layout, view) {
                    imm.requested = Some(layout);
                    imm.refresh.force_full = true;
                    // The settings panel stays until the re-laid-out page replaces it.
                    imm.forget();
                    imm.notice("Applying settings...", view, devices, observed, geo)?
                } else {
                    imm.restore(devices, observed, geo)?
                }
            }
            Err(error) => {
                eprintln!("reading_preferences_save_failed detail={error}");
                imm.ui.settings_failed();
                imm.paint(screen, devices, observed, geo)?
            }
        },
    };
    Ok(follow_painted(painted, imm))
}

fn follow_painted(painted: Painted, imm: &mut Immersive) -> Follow {
    match painted {
        Painted::Done => Follow::None,
        Painted::Interrupted => Follow::Interrupted,
        Painted::Collided(error) => {
            imm.forget();
            Follow::Failed(error)
        }
    }
}

pub(super) fn run(
    launch: Launch,
    mut devices: Devices<'_>,
) -> Result<Option<(ReaderObservation, Option<String>)>, String> {
    if devices.ctrl.is_armed() || !devices.ctrl.is_idle() {
        return Err("reader display requires idle disarmed ownership".into());
    }
    if devices.stop.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let geo = devices.ctrl.transport().geometry();
    let all = launch.preferences.unwrap_or_else(|| {
        preferences::load(&launch.paths).unwrap_or_else(|error| {
            eprintln!("reading_preferences_load_failed detail={error}");
            ReadingPreferences::default()
        })
    });
    let preferences = all.for_book(&launch.book);
    let reflowable = ReadingPreferences::is_reflowable_book(&launch.book);
    let view = if reflowable {
        Viewport::immersive(&geo, preferences.margins)?
    } else {
        Viewport::fixed(&geo)?.with_inverted_pages(preferences.inverts_pages(&launch.book))
    };
    let (box_w, box_h) = view.render_box();
    let layout = preferences.page_layout(box_w, box_h);
    let title = launch.title.clone().unwrap_or_else(|| {
        launch
            .book
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let fixed = (!reflowable).then(|| ReadingPreferences::is_comic_book(&launch.book));
    let mut imm = Immersive {
        ui: ReaderUi::new(geo, all),
        title,
        fixed,
        book: launch.book.clone(),
        paths: launch.paths.clone(),
        preferences: all,
        layout,
        requested: None,
        backup: None,
        painted: Vec::new(),
        refresh: if reflowable {
            RefreshPolicy::new()
        } else {
            RefreshPolicy::fixed()
        },
        #[cfg(feature = "experimental_roku_cast")]
        cast_seen: 0,
        #[cfg(feature = "experimental_roku_cast")]
        cast_layout: None,
    };
    let activity_paths = launch.paths.clone();
    let mut mode = ReaderMode::start(launch.paths, SavePolicy::default())
        .map_err(|error| error.to_string())?;
    mode.enter(&launch.book, layout)
        .map_err(|error| format!("reader enter: {error:?}"))?;
    let mut screen = ReaderScreen::new(mode, view);
    if !reflowable {
        // Before the book opens this only sets how its first page will be framed.
        screen.reframe(view, preferences.frame());
    }
    let mut finger = ReaderTouch::new(geo.xres, devices.touch.as_deref());
    let start = Instant::now();
    let mut down: Option<Target> = None;
    let mut visible = false;
    let mut observed = devices.observation();
    let mut input_ready = false;
    let mut failure = None;
    let mut book_error = None;
    let mut last_activity = Instant::now();
    if !observed.awake {
        screen.suspend();
    }
    #[cfg(feature = "experimental_roku_cast")]
    if let Some(service) = devices.cast.as_deref_mut() {
        service.controller_mut().enter(cast_surface(&screen, &imm));
        imm.ui
            .set_cast(service.enabled().then(|| service.is_active()));
    }

    devices.check_orientation(Trigger::ReaderEntry)?;
    while !screen.is_closed() {
        let mut active = false;
        let current = devices.observation();
        if current.generation != observed.generation {
            devices.check_orientation(Trigger::Present)?;
        }
        let repaint_eligible = down.is_none()
            && !imm.ui.is_open()
            && finger.idle_for_repaint(devices.touch.as_deref());
        devices.poll_orientation(current.permits_presentation(), repaint_eligible)?;
        if current.generation != observed.generation || devices.orientation_dirty {
            devices.orientation_dirty = false;
            screen.suspend();
            imm.ui.reset();
            imm.forget();
            imm.refresh.force_full = true;
            finger.reset(devices.touch.as_deref());
            visible = false;
            input_ready = false;
            down = None;
            active = true;
            if current.permits_presentation() && !devices.orient.presents_blocked() {
                screen.resume();
            }
        }
        observed = current;
        if devices.orient.fenced() {
            failure = Some("reader orientation framebuffer fenced".into());
        }
        if !observed.watcher_alive {
            failure = Some("reader display watcher stopped".to_owned());
        }
        if failure.is_some() || devices.stop.load(Ordering::SeqCst) {
            screen
                .leave()
                .map_err(|error| format!("reader leave: {error:?}"))?;
            down = None;
            input_ready = false;
        }

        let mut follow = Follow::None;
        let polled = if devices.orient.presents_blocked() || failure.is_some() {
            Ok(SourcePoll::WouldBlock)
        } else {
            devices.input.poll_event()
        };
        match polled {
            Ok(SourcePoll::Event(event)) => {
                if matches!(event.kind, StylusEventKind::Down | StylusEventKind::Up) {
                    let trigger = if event.kind == StylusEventKind::Down {
                        Trigger::PenDown
                    } else {
                        Trigger::PenUp
                    };
                    if devices.check_orientation(trigger)? {
                        continue;
                    }
                }
                active = true;
                finger.note_pen();
                let point = UiPoint::from_page(device_to_page(
                    &*devices.calibration,
                    event.device.x,
                    event.device.y,
                ));
                let target = point.and_then(|point| {
                    status(&screen, &imm.title, imm.fixed)
                        .and_then(|status| imm.ui.hit(point, &status))
                });
                match event.kind {
                    StylusEventKind::Down
                        if visible && input_ready && event.tool == StylusTool::Pen =>
                    {
                        down = target;
                    }
                    StylusEventKind::Down => down = None,
                    StylusEventKind::Move if down != target => down = None,
                    StylusEventKind::Up => {
                        if let Some(target) = down.take().filter(|old| Some(*old) == target) {
                            if failure.is_none() && devices.retains_authority(observed) {
                                follow = activate(
                                    target,
                                    point,
                                    &mut screen,
                                    &mut imm,
                                    &mut devices,
                                    observed,
                                    &geo,
                                )?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(SourcePoll::StreamGap { .. }) => {
                active = true;
                finger.note_pen();
                down = None;
                input_ready = false;
            }
            Ok(SourcePoll::WouldBlock) => {
                if visible && devices.input.tool_in_proximity() == Some(false) {
                    input_ready = true;
                }
            }
            Ok(SourcePoll::EndOfStream) | Err(_) => {
                failure = Some("reader input stream ended".to_owned());
                screen
                    .leave()
                    .map_err(|error| format!("reader leave: {error:?}"))?;
            }
        }

        let touch_allowed = visible && failure.is_none() && devices.retains_authority(observed);
        let gesture = if devices.orient.presents_blocked() || failure.is_some() {
            None
        } else {
            finger.poll(&mut devices, touch_allowed)?
        };
        if devices.orientation_dirty {
            continue;
        }
        if let Some(gesture) = gesture {
            active = true;
            if devices.retains_authority(observed) && finger.pen_quiet(devices.input) {
                let hit = status(&screen, &imm.title, imm.fixed)
                    .and_then(|status| imm.ui.gesture(gesture, &status));
                if let Some((target, at)) = hit {
                    follow = activate(
                        target,
                        Some(at),
                        &mut screen,
                        &mut imm,
                        &mut devices,
                        observed,
                        &geo,
                    )?;
                }
            }
        }
        // FT.4D.2a: at most one remote action per loop pass, only while nothing local is being
        // handled and Ignite owns the display and input. It activates the same target a tap on
        // the Kindle would, so position, preferences and the open book stay the Kindle's.
        #[cfg(feature = "experimental_roku_cast")]
        if matches!(follow, Follow::None) {
            let remote = devices.cast.as_deref_mut().and_then(|service| {
                let controller = service.controller_mut();
                controller.set_display_owned(touch_allowed);
                controller.update(cast_surface(&screen, &imm));
                let target = remote_target(service);
                if touch_allowed {
                    target
                } else {
                    None
                }
            });
            if let Some(target) = remote {
                if devices.check_orientation(Trigger::Present)? {
                    continue;
                }
                active = true;
                follow = activate(
                    target,
                    Some(UiPoint { x: 0, y: 0 }),
                    &mut screen,
                    &mut imm,
                    &mut devices,
                    observed,
                    &geo,
                )?;
            }
        }
        // FT.4D.2b: casting state changes reach the controls and the cast panel, and a newly
        // connected TV gets the displayed page.
        #[cfg(feature = "experimental_roku_cast")]
        if matches!(follow, Follow::None) && failure.is_none() {
            let shown = visible && devices.retains_authority(observed);
            follow = sync_cast(&mut screen, &mut imm, &mut devices, observed, &geo, shown)?;
        }
        match follow {
            Follow::None => {}
            Follow::Interrupted => {
                screen.suspend();
                imm.ui.reset();
                imm.forget();
                visible = false;
                input_ready = false;
                down = None;
            }
            Follow::Failed(error) => {
                imm.ui.reset();
                screen
                    .leave()
                    .map_err(|error| format!("reader leave: {error:?}"))?;
                failure.get_or_insert(error);
                visible = false;
                input_ready = false;
                down = None;
            }
        }
        screen.set_covered(imm.ui.covers_page());

        let notice = screen
            .tick_with(start.elapsed(), |pixels, info| {
                let before = devices.observation();
                if !devices.retains_authority(observed) {
                    return Presentation::Interrupted;
                }
                match devices.check_orientation(Trigger::Present) {
                    Ok(false) => {}
                    Ok(true) => return Presentation::Interrupted,
                    Err(error) => return Presentation::Failed(error),
                }
                let view = info.view;
                let transport = devices.ctrl.transport_mut();
                let compose_start = Instant::now();
                imm.forget();
                let status = ReadingStatus {
                    page: pixels.page,
                    total: info.total,
                    title: &imm.title,
                    contents: info.contents,
                    return_to: info.return_to,
                    view: imm.fixed.map(|comic| ViewStatus {
                        frame: info.frame,
                        invert: comic.then(|| view.inverts_pages()),
                    }),
                    // Painting only: links matter for taps on the displayed page.
                    links: &[],
                };
                let line = status.status_line();
                let composed = display::compose_immersive(
                    transport.fb.as_slice_mut(),
                    &geo,
                    pixels,
                    info.total,
                    view,
                    &line,
                )
                .and_then(|()| {
                    // Controls opened while this page was rendering stay on top.
                    if !imm.ui.is_open() {
                        return Ok(());
                    }
                    let fb = transport.fb.as_slice_mut();
                    imm.backup = Some(fb[visible_rows(&geo)].to_vec());
                    let mut canvas = Canvas::new(fb, &geo)?;
                    imm.painted = imm.ui.paint(&mut canvas, &status)?;
                    Ok(())
                });
                if let Err(error) = composed {
                    return Presentation::Failed(error);
                }
                let compose_elapsed = compose_start.elapsed();
                if !before.retains_authority(
                    devices
                        .display
                        .reader_observation_for(devices.authority_source),
                    devices.stop.load(Ordering::SeqCst),
                ) {
                    return Presentation::Interrupted;
                }
                let full = imm.refresh.next_is_full(pixels.page);
                let refresh_start = Instant::now();
                let result = if full {
                    transport.refresh_full()
                } else {
                    transport.refresh_partial_screen()
                };
                let refresh_elapsed = refresh_start.elapsed();
                finger.reset(devices.touch.as_deref());
                if !devices.retains_authority(before) {
                    visible = false;
                    input_ready = false;
                    down = None;
                    return Presentation::Interrupted;
                }
                match result {
                    Ok((marker, 0)) => {
                        #[cfg(feature = "experimental_roku_cast")]
                        if let Some(service) = devices.cast.as_deref_mut() {
                            if service.controller().wants_pages() {
                                publish_page(service, pixels, info.total, &imm);
                            }
                        }
                        imm.refresh.presented(full, pixels.page);
                        input_ready = false;
                        visible = true;
                        down = None;
                        println!("reader_presented page={} marker={marker}", pixels.page);
                        println!(
                            "reader_presentation_timing page={} marker={marker} render_us={} copy_us={} compose_us={} refresh_us={} full={full}",
                            pixels.page,
                            pixels.render_elapsed.as_micros(),
                            pixels.copy_elapsed.as_micros(),
                            compose_elapsed.as_micros(),
                            refresh_elapsed.as_micros(),
                        );
                        Presentation::Presented
                    }
                    Ok(_) => Presentation::Failed("reader refresh collision".into()),
                    Err(error) => Presentation::Failed(error),
                }
            })
            .map_err(|error| format!("reader tick: {error:?}"))?;
        if notice.is_some() {
            active = true;
        }
        match notice {
            Some(Notice::OpenFailed(error) | Notice::RenderFailed(error)) => {
                book_error = Some(error);
            }
            Some(Notice::DisplayFailed(error)) => failure = Some(error),
            Some(Notice::SaveFailed(error)) => {
                eprintln!("reader_save_retry detail={error}");
            }
            Some(Notice::CloseExhausted(error)) => {
                screen.abort()?;
                return Err(format!("reader position not confirmed durable: {error}"));
            }
            Some(Notice::SaveComplete(status)) => println!("reader_save status={status:?}"),
            Some(Notice::Relaid) => {
                println!(
                    "reader_relaid pages={} page={:?}",
                    screen.total(),
                    screen.requested_page()
                );
                if let Some(layout) = imm.requested.take() {
                    imm.layout = layout;
                }
                imm.refresh.force_full = true;
            }
            Some(Notice::RelayoutAbandoned(error)) => {
                // The preferences were saved and apply when the book next opens; this session
                // keeps its layout, and applying the same settings again retries.
                eprintln!("reader_relayout_abandoned detail={error}");
                imm.requested = None;
                imm.refresh.force_full = true;
            }
            Some(Notice::Closed) | None => {}
        }
        if active || screen.relayout_pending() || down.is_some() {
            last_activity = Instant::now();
        }
        thread::sleep(poll_interval(
            last_activity.elapsed(),
            devices.input.backlog() == 0
                && devices.input.tool_in_proximity() != Some(true)
                && finger.idle_for_repaint(devices.touch.as_deref()),
        ));
    }
    #[cfg(feature = "experimental_roku_cast")]
    if let Some(service) = devices.cast.as_deref_mut() {
        // Back to the library: keys pressed on the book's pages no longer apply, and the TV
        // stops showing the book (the session itself stays up for the next one).
        service.set_reader_book(None);
        service
            .controller_mut()
            .enter(crate::cast::remote::Surface::Library);
    }
    let record = screen.reading_record();
    screen.shutdown()?;
    if let Some(record) = record {
        // FT.4C: the library's reading activity. Advisory: the position store already holds
        // the position, so a failure here is only logged.
        let read_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |age| age.as_secs());
        let progress = record
            .progress
            .map(|(page, total)| activity::Progress { page, total });
        match activity::record(
            &activity_paths,
            record.identity,
            &launch.book,
            progress,
            read_at,
        ) {
            Ok(()) => println!(
                "reading_activity_recorded progress={:?}",
                progress.map(|p| p.percent())
            ),
            Err(error) => eprintln!("reading_activity_record_failed detail={error}"),
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if devices.stop.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let current = devices.observation();
    if !observed.retains_authority(current, devices.stop.load(Ordering::SeqCst)) {
        return Err("reader handoff lost display authority".into());
    }
    Ok(Some((current, book_error)))
}

/// The reader as a remote navigation surface.
#[cfg(feature = "experimental_roku_cast")]
fn cast_surface(screen: &ReaderScreen, imm: &Immersive) -> crate::cast::remote::Surface {
    use crate::cast::remote::{Direction, Surface};
    let rtl = status(screen, &imm.title, imm.fixed).is_some_and(|status| status.rtl());
    Surface::Reader {
        direction: if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        },
        controls_open: imm.ui.is_open(),
    }
}

/// Brings the controls and an open cast panel up to date with the casting service, asks for
/// the displayed page to be presented again when a TV newly needs it, and shows a short notice
/// when a session drops while reading. Never blocks; nothing here is painted while the reader
/// is not visible.
#[cfg(feature = "experimental_roku_cast")]
fn sync_cast(
    screen: &mut ReaderScreen,
    imm: &mut Immersive,
    devices: &mut Devices<'_>,
    observed: ReaderObservation,
    geo: &FbGeometry,
    visible: bool,
) -> Result<Follow, String> {
    let Some(service) = devices.cast.as_deref_mut() else {
        return Ok(Follow::None);
    };
    let now = Instant::now();
    // FT.4D.2d: the TV renders the open book itself, in the reader's current typography.
    // Disabled casting builds nothing for it; the book is offered once casting is on again.
    if service.dormant() {
        imm.cast_layout = None;
    } else if imm.cast_layout != Some(imm.layout) {
        imm.cast_layout = Some(imm.layout);
        service.set_reader_book(tv_book(imm));
    }
    // Discovery runs only while the user is choosing a TV.
    if !imm.ui.cast_open() && service.is_discovering() {
        service.cancel_discovery();
    }
    let was_open = imm.ui.is_open();
    let mut repaint = imm
        .ui
        .set_cast(service.enabled().then(|| service.is_active()));
    if service.revision() != imm.cast_seen {
        imm.cast_seen = service.revision();
        repaint |= imm.ui.sync_cast(service.view());
    }
    let dropped = service.take_dropped();
    if visible
        && !imm.ui.covers_page()
        && screen.displayed_page().is_some()
        && service.controller().needs_page(now)
        && screen.reframe(screen.view(), screen.frame())
    {
        // Presenting the displayed page again publishes it (never the framebuffer).
        service.controller_mut().page_requested(now);
        println!("cast_page_requested");
    }
    if !visible {
        return Ok(Follow::None);
    }
    let painted = if was_open && !imm.ui.is_open() {
        imm.restore(devices, observed, geo)?
    } else if repaint && imm.ui.is_open() {
        imm.paint(screen, devices, observed, geo)?
    } else if dropped.is_some() && !imm.ui.is_open() {
        imm.notice(
            "Ignite TV disconnected",
            screen.view(),
            devices,
            observed,
            geo,
        )?
    } else {
        Painted::Done
    };
    Ok(follow_painted(painted, imm))
}

/// The next admitted remote action as a reader target (refusals are logged and dropped).
#[cfg(feature = "experimental_roku_cast")]
fn remote_target(service: &mut crate::cast::service::CastService) -> Option<Target> {
    use crate::cast::remote::Navigation;
    let kindle_step = |service: &mut crate::cast::service::CastService| {
        service.take_kindle_step().map(|step| {
            println!("cast_tv_kindle_follows step={step}");
            if step > 0 {
                Target::TurnNext
            } else {
                Target::TurnPrevious
            }
        })
    };
    if let Some(target) = kindle_step(service) {
        return Some(target);
    }
    while let Some(next) = service.poll(Instant::now()) {
        match next {
            // FT.4D.2d: on an EPUB the remote turns the TV's own spread; the Kindle follows
            // through the turns the TV asks for below.
            Ok(Navigation::Reader(target @ (Target::TurnNext | Target::TurnPrevious)))
                if service.tv_step(if target == Target::TurnNext { 1 } else { -1 }) =>
            {
                println!("cast_remote_tv target={target:?}");
            }
            Ok(Navigation::Reader(target)) => {
                println!("cast_remote target={target:?}");
                return Some(target);
            }
            Ok(other) => println!("cast_remote_ignored navigation={other:?}"),
            Err(refusal) => println!("cast_remote_refused reason={refusal:?}"),
        }
    }
    kindle_step(service)
}

/// Tells the TV renderer which page the Kindle presented (FT.4D.2d). The TV renders that page
/// (or, for an EPUB, the spread sharing its text) from the document itself: the Kindle's
/// grayscale pixels are never sent.
#[cfg(feature = "experimental_roku_cast")]
fn publish_page(
    service: &mut crate::cast::service::CastService,
    pixels: &crate::reader_engine::worker::PagePixels,
    total: u32,
    imm: &Immersive,
) {
    let rtl = imm.fixed.is_some() && imm.preferences.for_book(&imm.book).direction.is_rtl();
    service.tv_show(crate::cast::tv::KindleView {
        page: pixels.page,
        total,
        rtl,
        span: pixels.span,
    });
}

/// The open book as the TV renderer needs it: the reader's typography, never its geometry.
/// The book is named by its library filename, resolved exactly as the reader resolves it.
#[cfg(feature = "experimental_roku_cast")]
fn tv_book(imm: &Immersive) -> Option<crate::cast::tv::TvBook> {
    tv_book_for(
        &imm.paths,
        &imm.book,
        &imm.title,
        imm.fixed.is_none(),
        imm.layout,
        imm.preferences,
    )
}

#[cfg(feature = "experimental_roku_cast")]
fn tv_book_for(
    paths: &ReaderPaths,
    book: &Path,
    title: &str,
    reflowable: bool,
    layout: PageLayout,
    preferences: ReadingPreferences,
) -> Option<crate::cast::tv::TvBook> {
    let path = match paths.book(book) {
        Ok(path) => path,
        Err(error) => {
            println!("cast_tv_book_unresolved detail={error}");
            return None;
        }
    };
    Some(crate::cast::tv::TvBook {
        path,
        title: title.to_owned(),
        reflowable,
        style: layout.style,
        kindle_em: preferences.for_book(book).font.em(),
        theme: crate::cast::tv::ThemeSource::Kindle,
    })
}

#[cfg(all(test, feature = "experimental_roku_cast"))]
mod cast_tests {
    use super::*;

    #[test]
    fn the_tv_opens_the_book_from_the_reader_library_not_the_working_directory() {
        let root = std::env::temp_dir().join(format!("ignite-tv-book-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("books")).unwrap();
        std::fs::write(root.join("books").join("Comic 026 (2027).cbz"), b"x").unwrap();
        let paths = ReaderPaths::new(&root, &[]).unwrap();
        let preferences = ReadingPreferences::default();
        let layout = preferences.page_layout(600, 800);
        // The reader names the open book by its library filename.
        let book = tv_book_for(
            &paths,
            Path::new("Comic 026 (2027).cbz"),
            "Comic",
            false,
            layout,
            preferences,
        )
        .unwrap();
        assert_eq!(book.path, paths.books().join("Comic 026 (2027).cbz"));
        assert!(book.path.is_absolute() && book.path.exists());
        // Anything but a library filename is refused, never opened.
        assert!(tv_book_for(
            &paths,
            Path::new("../escape.cbz"),
            "x",
            false,
            layout,
            preferences
        )
        .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Loop pacing: poll quickly while anything is happening or queued, and back off after a quiet
/// second so an open book does not wake the CPU 500 times a second. Input stays queued by the
/// pumps, so the first event after a quiet spell waits at most one idle interval.
fn poll_interval(quiet_for: Duration, queues_empty: bool) -> Duration {
    if queues_empty && quiet_for >= IDLE_AFTER {
        IDLE_POLL
    } else {
        BUSY_POLL
    }
}

fn activate(
    target: Target,
    point: Option<UiPoint>,
    screen: &mut ReaderScreen,
    imm: &mut Immersive,
    devices: &mut Devices<'_>,
    observed: ReaderObservation,
    geo: &FbGeometry,
) -> Result<Follow, String> {
    let Some(point) = point else {
        return Ok(Follow::None);
    };
    let event = match status(screen, &imm.title, imm.fixed) {
        Some(status) => {
            if let Target::Link(page) = target {
                eprintln!("reader_link_followed from={} to={page}", status.page);
            }
            imm.ui.activate(target, point, &status)
        }
        None => return Ok(Follow::None),
    };
    handle_ui(event, screen, imm, devices, observed, geo)
}

pub(super) fn drain_after_reader(input: &mut InputPump) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match input.poll_event() {
            Ok(SourcePoll::Event(_) | SourcePoll::StreamGap { .. }) => {}
            Ok(SourcePoll::WouldBlock) => {
                if input.tool_in_proximity() == Some(false) && input.backlog() == 0 {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(2));
            }
            Ok(SourcePoll::EndOfStream) | Err(_) => {
                return Err("reader handoff lost pen stream".into());
            }
        }
    }
    Err("reader handoff requires pen out of proximity and drained input".into())
}

pub(super) fn drain_touch_after_reader(pump: &TouchPump) -> Result<(), String> {
    for _ in 0..1024 {
        if pump.try_next().is_none() {
            return Ok(());
        }
    }
    Err("reader handoff touch queue did not drain".into())
}

pub(super) fn run_library(
    paths: &ReaderPaths,
    devices: Devices<'_>,
) -> Result<Option<ReaderObservation>, String> {
    let mut devices = devices;
    if devices.ctrl.is_armed() || !devices.ctrl.is_idle() {
        return Err("book library requires idle disarmed ownership".into());
    }
    if devices.stop.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let geo = devices.ctrl.transport().geometry();
    let mut list = BookList::new(paths);
    let mut finger = ReaderTouch::new(geo.xres, devices.touch.as_deref());
    let mut previews = PreviewWorker::start(paths.clone()).ok();
    let mut preview_dirty = false;
    let mut last_paint = Instant::now();
    let mut last_activity = Instant::now();
    let mut pending = None;
    let mut painted = None;
    // A repaint the list asked for while the current paint is still valid (FT.4C: typing,
    // filters and covers use a partial update; page and mode changes a full one).
    let mut redraw = Redraw::None;
    let mut ready = false;
    let mut down = None;
    #[cfg(feature = "experimental_roku_cast")]
    if let Some(service) = devices.cast.as_deref_mut() {
        // The library is never shown on the TV (FT.4D.2b): it shows the receiver's idle screen.
        service
            .controller_mut()
            .enter(crate::cast::remote::Surface::Library);
    }
    devices.check_orientation(Trigger::ReaderEntry)?;
    loop {
        if devices.stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let current = devices.observation();
        if !current.watcher_alive {
            return Err("book library display watcher stopped".into());
        }
        let repaint_eligible = down.is_none()
            && pending.is_none()
            && finger.idle_for_repaint(devices.touch.as_deref());
        devices.poll_orientation(current.permits_presentation(), repaint_eligible)?;
        if devices.orientation_dirty {
            devices.orientation_dirty = false;
            pending = None;
            painted = None;
            ready = false;
            down = None;
            redraw = Redraw::Full;
            finger.reset(devices.touch.as_deref());
        }
        if devices.orient.fenced() {
            return Err("book library orientation framebuffer fenced".into());
        }
        if devices.orient.holding() {
            thread::sleep(IDLE_POLL);
            continue;
        }
        #[cfg(feature = "experimental_roku_cast")]
        if let Some(service) = devices.cast.as_deref_mut() {
            // Keeps the session current (a drop is noticed here too). Remote browsing of the
            // library is future work: keys are logged and dropped.
            while let Some(next) = service.poll(Instant::now()) {
                println!("cast_remote_ignored library={next:?}");
            }
        }
        if painted != Some(current) {
            pending = None;
        }
        if let Some(worker) = previews.as_mut() {
            match worker.poll() {
                Ok(Some(response)) => preview_dirty |= list.apply_preview(response),
                Ok(None) => {}
                Err(error) => {
                    eprintln!("book_preview_worker_failed detail={error}");
                    previews = None;
                }
            }
        }
        let preview_idle = previews.as_ref().is_none_or(|worker| !worker.busy());
        if let Some(action) = pending.filter(|_| preview_idle) {
            pending = None;
            if painted == Some(current) && devices.retains_authority(current) {
                if devices.check_orientation(Trigger::Present)? {
                    continue;
                }
                match action {
                    LibraryAction::Notebooks => return Ok(painted),
                    LibraryAction::Open(index) => {
                        let Some(book) = list.book(index) else {
                            continue;
                        };
                        if !list.available(index, paths) {
                            // Removed or replaced since the list was read: say so, never open.
                            list.refresh(paths);
                            list.report("That book is no longer in the Books folder.".into());
                            redraw = Redraw::Full;
                            continue;
                        }
                        let launch = Launch::for_book(
                            paths.clone(),
                            book.name.clone(),
                            list.preferences(),
                            list.display_title(index),
                        );
                        let result = run(
                            launch,
                            Devices {
                                ctrl: &mut *devices.ctrl,
                                input: &mut *devices.input,
                                touch: devices.touch.as_deref_mut(),
                                display: &mut *devices.display,
                                authority_source: devices.authority_source,
                                calibration: &mut *devices.calibration,
                                orient: &mut *devices.orient,
                                orientation_watch: devices.orientation_watch,
                                orientation_repaint: &mut *devices.orientation_repaint,
                                orientation_dirty: false,
                                stop: devices.stop,
                                #[cfg(feature = "experimental_roku_cast")]
                                cast: devices.cast.as_deref_mut(),
                            },
                        )?;
                        let Some((_, error)) = result else {
                            return Ok(None);
                        };
                        list.reload_preferences(paths);
                        list.refresh(paths);
                        if let Some(error) = error {
                            eprintln!("book_open_failed detail={error}");
                            list.report("Book could not be opened or rendered.".into());
                        }
                        painted = None;
                        ready = false;
                        down = None;
                        finger.reset(devices.touch.as_deref());
                        continue;
                    }
                    _ => unreachable!(),
                }
            }
        }
        let refresh_previews = preview_dirty
            && pending.is_none()
            && down.is_none()
            && devices.input.backlog() == 0
            && devices.input.tool_in_proximity() == Some(false)
            && finger.idle_for_repaint(devices.touch.as_deref())
            && last_paint.elapsed() >= Duration::from_millis(750);
        if refresh_previews && redraw == Redraw::None {
            redraw = Redraw::Partial;
        }
        let full = painted != Some(current) || redraw == Redraw::Full;
        if full || redraw != Redraw::None {
            redraw = Redraw::None;
            ready = false;
            down = None;
            painted = None;
            if devices.retains_authority(current) {
                if devices.check_orientation(Trigger::Present)? {
                    continue;
                }
                let transport = devices.ctrl.transport_mut();
                list.paint(transport.fb.as_slice_mut(), &geo)?;
                if current.retains_authority(
                    devices
                        .display
                        .reader_observation_for(devices.authority_source),
                    devices.stop.load(Ordering::SeqCst),
                ) {
                    let (_, collision) = if full {
                        transport.refresh_full()?
                    } else {
                        transport.refresh_partial_screen()?
                    };
                    finger.reset(devices.touch.as_deref());
                    if devices.retains_authority(current) {
                        if collision != 0 {
                            return Err("book library refresh collision".into());
                        }
                        painted = Some(current);
                        preview_dirty = false;
                        last_paint = Instant::now();
                    }
                }
            }
        }
        let mut selected = None;
        match devices.input.poll_event() {
            Ok(SourcePoll::Event(event)) => {
                if matches!(event.kind, StylusEventKind::Down | StylusEventKind::Up) {
                    let trigger = if event.kind == StylusEventKind::Down {
                        Trigger::PenDown
                    } else {
                        Trigger::PenUp
                    };
                    if devices.check_orientation(trigger)? {
                        continue;
                    }
                }
                finger.note_pen();
                let point = UiPoint::from_page(device_to_page(
                    &*devices.calibration,
                    event.device.x,
                    event.device.y,
                ));
                let action = point.and_then(|point| list.hit(&geo, point));
                match event.kind {
                    StylusEventKind::Down
                        if ready && event.tool == StylusTool::Pen && painted == Some(current) =>
                    {
                        down = action;
                    }
                    StylusEventKind::Down => down = None,
                    StylusEventKind::Move if down != action => down = None,
                    StylusEventKind::Up => {
                        let hit = down.take().filter(|old| Some(*old) == action);
                        if !painted.is_some_and(|expected| devices.retains_authority(expected)) {
                            continue;
                        }
                        selected = hit;
                    }
                    _ => {}
                }
            }
            Ok(SourcePoll::StreamGap { .. }) => {
                finger.note_pen();
                down = None;
                ready = false;
            }
            Ok(SourcePoll::WouldBlock) => {
                if painted.is_some() && devices.input.tool_in_proximity() == Some(false) {
                    ready = true;
                }
            }
            Ok(SourcePoll::EndOfStream) | Err(_) => {
                return Err("book library lost pen stream".into());
            }
        }
        let touch_allowed =
            painted == Some(current) && pending.is_none() && devices.retains_authority(current);
        let gesture = finger.poll(&mut devices, touch_allowed)?;
        if devices.orientation_dirty {
            continue;
        }
        if selected.is_none() && finger.pen_quiet(devices.input) {
            selected = gesture.and_then(|gesture| list.gesture(&geo, gesture));
        }
        if painted.is_some_and(|expected| devices.retains_authority(expected)) {
            match selected {
                Some(action @ (LibraryAction::Notebooks | LibraryAction::Open(_))) => {
                    pending = Some(action);
                }
                Some(action) => {
                    pending = None;
                    redraw = list.navigate(action, paths);
                    if redraw != Redraw::None {
                        preview_dirty = false;
                    }
                    finger.reset(devices.touch.as_deref());
                }
                None => {}
            }
        }
        if pending.is_none() && painted == Some(current) && devices.retains_authority(current) {
            if let Some(worker) = previews.as_mut().filter(|worker| !worker.busy()) {
                if let Some(request) = list.next_preview() {
                    if let Err(error) = worker.submit(request) {
                        eprintln!("book_preview_submit_failed detail={error}");
                        previews = None;
                    }
                }
            }
        }
        let busy = selected.is_some()
            || pending.is_some()
            || down.is_some()
            || redraw != Redraw::None
            || preview_dirty
            || previews.as_ref().is_some_and(|worker| worker.busy());
        if busy {
            last_activity = Instant::now();
        }
        thread::sleep(poll_interval(
            last_activity.elapsed(),
            devices.input.backlog() == 0
                && devices.input.tool_in_proximity() != Some(true)
                && finger.idle_for_repaint(devices.touch.as_deref()),
        ));
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn reader_root() -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ignite-reader-launch-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("books")).unwrap();
        root
    }

    #[test]
    fn hosted_launch_admits_the_library_only() {
        let root = reader_root();
        let root_arg = root.to_string_lossy().into_owned();
        let hosted = args(&[
            "--confirm-write",
            "--display-events-stdin",
            "--reader-display-library",
            "--reader-display-root",
            &root_arg,
        ]);
        let (book, library) = Launch::parse(&hosted, &[]).unwrap();
        assert!(book.is_none());
        assert_eq!(library.unwrap().books(), root.join("books"));

        let hosted_book = args(&[
            "--confirm-write",
            "--display-events-stdin",
            "--reader-display-book",
            "a.pdf",
            "--reader-display-root",
            &root_arg,
        ]);
        assert!(Launch::parse(&hosted_book, &[]).is_err());

        let standalone_book = args(&[
            "--confirm-write",
            "--reader-display-book",
            "a.pdf",
            "--reader-display-root",
            &root_arg,
        ]);
        assert!(Launch::parse(&standalone_book, &[]).unwrap().0.is_some());

        let no_write = args(&["--display-events-stdin", "--reader-display-library"]);
        assert!(Launch::parse(&no_write, &[]).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hosted_library_still_refuses_protected_overlap() {
        let root = reader_root();
        let root_arg = root.to_string_lossy().into_owned();
        let hosted = args(&[
            "--confirm-write",
            "--display-events-stdin",
            "--reader-display-library",
            "--reader-display-root",
            &root_arg,
        ]);
        assert!(Launch::parse(&hosted, &[root.as_path()]).is_err());
        assert!(Launch::parse(&hosted, &[root.join("books").as_path()]).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn controls_refresh_rechecks_authority_around_every_rect_and_stops_on_collision() {
        let rects = [
            Rect::new(0, 0, 10, 10),
            Rect::new(0, 20, 10, 10),
            Rect::new(0, 40, 10, 10),
        ];
        // All good: authority checked before and after each of the three submissions.
        let (mut checks, mut sent) = (0, Vec::new());
        let done = refresh_checked(
            &rects,
            || {
                checks += 1;
                true
            },
            |rect| {
                sent.push(rect);
                Ok(Some((7, 0)))
            },
        );
        assert_eq!(done, Ok(Painted::Done));
        assert_eq!((checks, sent.len()), (6, 3));

        // Authority lost while the first update was in flight: nothing more is submitted.
        let (mut checks, mut sent) = (0, 0);
        let lost = refresh_checked(
            &rects,
            || {
                checks += 1;
                checks < 2
            },
            |_| {
                sent += 1;
                Ok(Some((7, 0)))
            },
        );
        assert_eq!(lost, Ok(Painted::Interrupted));
        assert_eq!(sent, 1);

        // Lost before the second submission.
        let mut sent = 0;
        let mut checks = 0;
        let lost = refresh_checked(
            &rects,
            || {
                checks += 1;
                checks != 3
            },
            |_| {
                sent += 1;
                Ok(None)
            },
        );
        assert_eq!(lost, Ok(Painted::Interrupted));
        assert_eq!(
            sent, 1,
            "off-panel rects are fine but authority still gates the next"
        );

        // A collision stops the sequence and is reported, never treated as success.
        let mut sent = 0;
        let collided = refresh_checked(
            &rects,
            || true,
            |_| {
                sent += 1;
                Ok(Some((9, u32::from(sent == 2))))
            },
        );
        assert!(matches!(collided, Ok(Painted::Collided(ref e)) if e.contains("marker=9")));
        assert_eq!(sent, 2);

        // Transport errors propagate.
        assert_eq!(
            refresh_checked(&rects, || true, |_| Err("ioctl".into())),
            Err("ioctl".to_owned())
        );
    }

    #[test]
    fn page_turns_are_partial_with_a_periodic_full_refresh() {
        let mut policy = RefreshPolicy::new();
        assert!(
            policy.next_is_full(0),
            "the first page of a book is a full refresh"
        );
        policy.presented(true, 0);
        let mut fulls = Vec::new();
        for turn in 1..=24 {
            let full = policy.next_is_full(turn);
            policy.presented(full, turn);
            if full {
                fulls.push(turn);
            }
        }
        assert_eq!(fulls, [8, 16, 24]);
        policy.force_full = true;
        assert!(
            policy.next_is_full(25),
            "relayout and wake force a full refresh"
        );
        policy.presented(true, 25);
        assert!(!policy.next_is_full(26));
    }

    #[test]
    fn fixed_layouts_refresh_fully_on_every_new_page_and_partially_when_reframed() {
        let mut policy = RefreshPolicy::fixed();
        assert!(policy.next_is_full(0));
        policy.presented(true, 0);
        for page in 1..=5 {
            assert!(
                policy.next_is_full(page),
                "new page {page} is a full refresh"
            );
            policy.presented(true, page);
        }
        // Zoom and pan on page 5: partial, with a periodic full refresh.
        let mut fulls = Vec::new();
        for step in 1..=8 {
            let full = policy.next_is_full(5);
            policy.presented(full, 5);
            if full {
                fulls.push(step);
            }
        }
        assert_eq!(fulls, [4, 8]);
        assert!(policy.next_is_full(4), "going back is a new page too");
    }

    #[test]
    fn the_loop_backs_off_only_when_quiet_and_nothing_is_queued() {
        assert_eq!(poll_interval(Duration::ZERO, true), BUSY_POLL);
        assert_eq!(poll_interval(IDLE_AFTER, false), BUSY_POLL);
        assert_eq!(poll_interval(IDLE_AFTER, true), IDLE_POLL);
        assert!(
            IDLE_POLL <= Duration::from_millis(16),
            "a tap still feels immediate"
        );
    }
}
