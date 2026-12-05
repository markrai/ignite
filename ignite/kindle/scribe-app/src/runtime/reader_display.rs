use super::*;
use crate::display_events::{ReaderDisplaySource, ReaderObservation};
use crate::reader_engine::app::display::{self, Notice, Presentation, ReaderScreen, Viewport};
use crate::reader_engine::app::gesture::{Gesture, Tracker};
use crate::reader_engine::app::library::{
    preview::Worker as PreviewWorker, BookList, LibraryAction,
};
use crate::reader_engine::app::preferences::{self, ReadingPreferences};
use crate::reader_engine::app::{ReaderMode, ReaderPaths, DEFAULT_READER_ROOT};
use crate::reader_engine::coordinator::SavePolicy;

pub(super) struct Launch {
    paths: ReaderPaths,
    book: PathBuf,
    preferences: Option<ReadingPreferences>,
}

impl Launch {
    pub(super) fn for_book(
        paths: ReaderPaths,
        book: PathBuf,
        preferences: ReadingPreferences,
    ) -> Self {
        Self {
            paths,
            book,
            preferences: Some(preferences),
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
    pub touch: Option<&'a (TouchPump, TouchMapping)>,
    pub display: &'a mut DisplayEventReceiver,
    pub authority_source: ReaderDisplaySource,
    pub calibration: &'a DeviceCalibration,
    pub stop: &'a AtomicBool,
}

impl Devices<'_> {
    fn observation(&self) -> ReaderObservation {
        self.display.reader_observation_for(self.authority_source)
    }

    fn retains_authority(&self, expected: ReaderObservation) -> bool {
        expected.retains_authority(self.observation(), self.stop.load(Ordering::SeqCst))
    }
}

struct ReaderTouch {
    tracker: Tracker,
    barrier: Instant,
    clock: Instant,
    last_pen: Instant,
    proximity: Option<bool>,
    ended: bool,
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
        };
        result.reset(touch);
        result
    }

    fn reset(&mut self, touch: Option<&(TouchPump, TouchMapping)>) {
        self.barrier = Instant::now();
        self.tracker
            .reset(touch.and_then(|(pump, _)| pump.contacts_clear()) == Some(true));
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
        touch: Option<&(TouchPump, TouchMapping)>,
        input: &InputPump,
        visible: bool,
    ) -> Option<Gesture> {
        let (pump, mapping) = touch?;
        if self.ended {
            return None;
        }
        let proximity = input.tool_in_proximity();
        if proximity != self.proximity {
            self.proximity = proximity;
            self.note_pen();
        }
        let blocked = !visible || !self.pen_quiet(input);
        if blocked {
            self.tracker.poison_active();
        }
        for _ in 0..64 {
            let Some((at, item)) = pump.try_next() else {
                break;
            };
            match item {
                TouchPoll::Frame(frame) => {
                    let stale = at <= self.barrier || at.elapsed() > Duration::from_millis(250);
                    let ms = at.saturating_duration_since(self.clock).as_millis() as u64;
                    let blocked = blocked
                        || stale
                        || at.saturating_duration_since(self.last_pen)
                            < Duration::from_millis(crate::touch::STYLUS_QUIET_MS)
                        || input.tool_in_proximity() != Some(false)
                        || input.backlog() != 0;
                    if let Some(gesture) = self.tracker.frame(&frame, mapping, ms, blocked) {
                        return Some(gesture);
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
        None
    }
}

pub(super) fn run(
    launch: Launch,
    devices: Devices<'_>,
) -> Result<Option<(ReaderObservation, Option<String>)>, String> {
    if devices.ctrl.is_armed() || !devices.ctrl.is_idle() {
        return Err("reader display requires idle disarmed ownership".into());
    }
    if devices.stop.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let geo = devices.ctrl.transport().geometry();
    let preferences = launch
        .preferences
        .unwrap_or_else(|| {
            preferences::load(&launch.paths).unwrap_or_else(|error| {
                eprintln!("reading_preferences_load_failed detail={error}");
                ReadingPreferences::default()
            })
        })
        .for_book(&launch.book);
    let view = Viewport::new(&geo)?
        .with_margins(preferences.margins)
        .with_inverted_pages(preferences.inverts_pages(&launch.book));
    let layout = preferences.layout();
    let mut mode = ReaderMode::start(launch.paths, SavePolicy::default())
        .map_err(|error| error.to_string())?;
    mode.enter(&launch.book, layout)
        .map_err(|error| format!("reader enter: {error:?}"))?;
    let mut screen = ReaderScreen::new(mode, view);
    let mut finger = ReaderTouch::new(geo.xres, devices.touch);
    let start = Instant::now();
    let mut down = None;
    let mut visible = false;
    let mut observed = devices.observation();
    let mut input_ready = false;
    let mut failure = None;
    let mut book_error = None;
    if !observed.awake {
        screen.suspend();
    }

    while !screen.is_closed() {
        let current = devices.observation();
        if current.generation != observed.generation {
            screen.suspend();
            finger.reset(devices.touch);
            visible = false;
            input_ready = false;
            down = None;
            if current.permits_presentation() {
                screen.resume();
            }
        }
        observed = current;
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

        match devices.input.poll_event() {
            Ok(SourcePoll::Event(event)) => {
                finger.note_pen();
                let point = UiPoint::from_page(device_to_page(
                    devices.calibration,
                    event.device.x,
                    event.device.y,
                ));
                let action = point.and_then(|point| view.action(point.x, point.y));
                match event.kind {
                    StylusEventKind::Down
                        if visible && input_ready && event.tool == StylusTool::Pen =>
                    {
                        down = action;
                    }
                    StylusEventKind::Down => down = None,
                    StylusEventKind::Move if down != action => down = None,
                    StylusEventKind::Up => {
                        if let Some(action) = down.take().filter(|old| Some(*old) == action) {
                            if failure.is_none() && devices.retains_authority(observed) {
                                screen
                                    .action(action)
                                    .map_err(|error| format!("reader action: {error:?}"))?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(SourcePoll::StreamGap { .. }) => {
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
        if let Some(action) = finger
            .poll(devices.touch, devices.input, touch_allowed)
            .and_then(|gesture| view.gesture(gesture))
        {
            if devices.retains_authority(observed) && finger.pen_quiet(devices.input) {
                screen
                    .action(action)
                    .map_err(|error| format!("reader touch action: {error:?}"))?;
            }
        }

        let notice = screen
            .tick_with(start.elapsed(), |pixels, total| {
                let before = devices.observation();
                if !observed.retains_authority(before, devices.stop.load(Ordering::SeqCst)) {
                    return Presentation::Interrupted;
                }
                let transport = devices.ctrl.transport_mut();
                let compose_start = Instant::now();
                if let Err(error) = display::compose_with_view(
                    transport.fb.as_slice_mut(),
                    &geo,
                    pixels,
                    total,
                    view,
                ) {
                    return Presentation::Failed(error);
                }
                let compose_elapsed = compose_start.elapsed();
                if !before.retains_authority(
                    devices.display.reader_observation_for(devices.authority_source),
                    devices.stop.load(Ordering::SeqCst),
                ) {
                    return Presentation::Interrupted;
                }
                let refresh_start = Instant::now();
                let result = transport.refresh_full();
                let refresh_elapsed = refresh_start.elapsed();
                finger.reset(devices.touch);
                if !devices.retains_authority(before) {
                    visible = false;
                    input_ready = false;
                    down = None;
                    return Presentation::Interrupted;
                }
                match result {
                    Ok((marker, 0)) => {
                        input_ready = false;
                        visible = true;
                        down = None;
                        println!("reader_presented page={} marker={marker}", pixels.page);
                        println!(
                            "reader_presentation_timing page={} marker={marker} render_us={} copy_us={} compose_us={} refresh_us={}",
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
            Some(Notice::Closed) | None => {}
        }
        thread::sleep(Duration::from_millis(2));
    }
    screen.shutdown()?;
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
    if devices.ctrl.is_armed() || !devices.ctrl.is_idle() {
        return Err("book library requires idle disarmed ownership".into());
    }
    if devices.stop.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let geo = devices.ctrl.transport().geometry();
    let mut list = BookList::new(paths);
    let mut finger = ReaderTouch::new(geo.xres, devices.touch);
    let mut previews = PreviewWorker::start(paths.clone()).ok();
    let mut preview_dirty = false;
    let mut last_paint = Instant::now();
    let mut pending = None;
    let mut painted = None;
    let mut ready = false;
    let mut down = None;
    loop {
        if devices.stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let current = devices.observation();
        if !current.watcher_alive {
            return Err("book library display watcher stopped".into());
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
                match action {
                    LibraryAction::Notebooks => return Ok(painted),
                    LibraryAction::Open(index) => {
                        let Some(book) = list.book(index) else {
                            continue;
                        };
                        let launch =
                            Launch::for_book(paths.clone(), book.name.clone(), list.preferences());
                        let result = run(
                            launch,
                            Devices {
                                ctrl: &mut *devices.ctrl,
                                input: &mut *devices.input,
                                touch: devices.touch,
                                display: &mut *devices.display,
                                authority_source: devices.authority_source,
                                calibration: devices.calibration,
                                stop: devices.stop,
                            },
                        )?;
                        let Some((_, error)) = result else {
                            return Ok(None);
                        };
                        list.refresh(paths);
                        if let Some(error) = error {
                            eprintln!("book_open_failed detail={error}");
                            list.report("Book could not be opened or rendered.".into());
                        }
                        painted = None;
                        ready = false;
                        down = None;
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
            && finger.idle_for_repaint(devices.touch)
            && last_paint.elapsed() >= Duration::from_millis(750);
        if painted != Some(current) || refresh_previews {
            ready = false;
            down = None;
            painted = None;
            if devices.retains_authority(current) {
                let transport = devices.ctrl.transport_mut();
                list.paint(transport.fb.as_slice_mut(), &geo)?;
                if current.retains_authority(
                    devices
                        .display
                        .reader_observation_for(devices.authority_source),
                    devices.stop.load(Ordering::SeqCst),
                ) {
                    let (_, collision) = transport.refresh_full()?;
                    finger.reset(devices.touch);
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
                finger.note_pen();
                let point = UiPoint::from_page(device_to_page(
                    devices.calibration,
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
        let gesture = finger.poll(devices.touch, devices.input, touch_allowed);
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
                    list.navigate(action, paths);
                    preview_dirty = false;
                    painted = None;
                    ready = false;
                    finger.reset(devices.touch);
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
        thread::sleep(Duration::from_millis(2));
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
