use super::*;
use crate::reader_engine::fixed::{PageFit, Pan, ReadingDirection};

fn geometry() -> FbGeometry {
    FbGeometry {
        xres: 1860,
        yres: 2480,
        xres_virtual: 1872,
        yres_virtual: 4960,
        xoffset: 0,
        yoffset: 0,
        bits_per_pixel: 8,
        line_length: 1872,
        smem_len: 1872 * 4960,
    }
}

fn entry(title: &str, depth: u8, page: u32) -> ContentsEntry {
    ContentsEntry {
        title: title.into(),
        depth,
        page,
    }
}

fn contents() -> Vec<ContentsEntry> {
    vec![
        entry("Cover", 0, 0),
        entry("Chapter 1", 0, 3),
        entry("Part A", 1, 5),
        entry("Chapter 2", 0, 40),
        entry("Chapter 3", 0, 80),
    ]
}

fn status<'a>(
    page: u32,
    contents: &'a [ContentsEntry],
    return_to: Option<u32>,
) -> ReadingStatus<'a> {
    ReadingStatus {
        page,
        total: 100,
        title: "A \u{201C}Book\u{201D}",
        contents,
        return_to,
        view: None,
        links: &[],
    }
}

fn ui() -> ReaderUi {
    ReaderUi::new(geometry(), ReadingPreferences::default())
}

fn p(x: u32, y: u32) -> UiPoint {
    UiPoint { x, y }
}

fn center(rect: Rect) -> UiPoint {
    p(rect.x + rect.w / 2, rect.y + rect.h / 2)
}

#[test]
fn status_reports_chapter_progress_and_chapter_bounds() {
    let toc = contents();
    let s = status(6, &toc, None);
    assert_eq!(s.chapter().unwrap().title, "Part A");
    assert_eq!(s.percent(), 7);
    assert_eq!(s.next_chapter(), Some(40));
    assert_eq!(
        s.previous_chapter(),
        Some(5),
        "start of the current section"
    );
    assert_eq!(status(5, &toc, None).previous_chapter(), Some(3));
    assert_eq!(s.pages_left_in_chapter(), 33);
    assert_eq!(status(99, &toc, None).next_chapter(), None);
    assert_eq!(status(99, &toc, None).percent(), 100);
    assert_eq!(status(0, &toc, None).previous_chapter(), None);
    let line = s.status_line();
    assert_eq!(line.left, "Part A");
    assert_eq!(line.right, "7 of 100 · 7%");
    let untitled = status(1, &[], None);
    assert_eq!(untitled.status_line().left, "A \"Book\"");
    assert_eq!(untitled.next_chapter(), None);
    assert_eq!(
        display_text("a\u{2019}b \u{2014} c\u{2026}\u{00A0}"),
        "a'b - c... "
    );
}

#[test]
fn reading_taps_turn_pages_at_the_sides_and_open_controls_in_the_middle() {
    let toc = contents();
    let s = status(6, &toc, None);
    let mut ui = ui();
    assert_eq!(ui.hit(p(100, 1200), &s), Some(Target::TurnPrevious));
    assert_eq!(ui.hit(p(1800, 1200), &s), Some(Target::TurnNext));
    assert_eq!(ui.hit(p(930, 1200), &s), Some(Target::ShowControls));
    // The top band no longer belongs to a bar: page turns work over the whole height.
    assert_eq!(ui.hit(p(100, 10), &s), Some(Target::TurnPrevious));
    assert_eq!(ui.hit(p(1860, 10), &s), None);
    assert_eq!(
        ui.activate(Target::TurnNext, p(1800, 1200), &s),
        UiEvent::Turn(Action::Next)
    );
    assert_eq!(
        ui.activate(Target::ShowControls, p(930, 1200), &s),
        UiEvent::Repaint
    );
    assert!(ui.is_open());
    // While controls are open the page zones are not page turns.
    assert_eq!(ui.hit(p(100, 1200), &s), Some(Target::Dismiss));
    assert_eq!(
        ui.activate(Target::Dismiss, p(100, 1200), &s),
        UiEvent::Close
    );
    assert!(!ui.is_open());
}

#[test]
fn finger_taps_need_matching_press_and_release_and_swipes_turn_pages() {
    let toc = contents();
    let s = status(6, &toc, None);
    let ui = ui();
    let tap = |a, b| Gesture::Tap { start: a, end: b };
    assert_eq!(
        ui.gesture(tap(p(930, 1200), p(935, 1205)), &s),
        Some((Target::ShowControls, p(935, 1205)))
    );
    assert_eq!(ui.gesture(tap(p(600, 1200), p(640, 1200)), &s), None);
    let swipe = |a, b| Gesture::Swipe { start: a, end: b };
    assert_eq!(
        ui.gesture(swipe(p(1400, 1200), p(400, 1200)), &s)
            .map(|g| g.0),
        Some(Target::TurnNext)
    );
    assert_eq!(
        ui.gesture(swipe(p(400, 1200), p(1400, 1200)), &s)
            .map(|g| g.0),
        Some(Target::TurnPrevious)
    );
    assert_eq!(
        ui.gesture(swipe(p(10, 1200), p(900, 1200)), &s),
        None,
        "edge swipe"
    );
}

#[test]
fn controls_reach_books_settings_chapters_contents_goto_scrubber_and_return() {
    let toc = contents();
    let s = status(6, &toc, Some(50));
    let mut ui = ui();
    ui.activate(Target::ShowControls, p(930, 1200), &s);
    let m = &ui.metrics;
    let ret = Band {
        view: false,
        ret: true,
    };
    let targets = [
        (m.third(0), Target::Books),
        (m.third(2), Target::Settings),
        (m.bottom_row(ret, 1), Target::Scrub),
        (m.quarter(m.bottom_row(ret, 2), 0), Target::PreviousChapter),
        (m.quarter(m.bottom_row(ret, 2), 1), Target::Contents),
        (m.quarter(m.bottom_row(ret, 2), 2), Target::GoTo),
        (m.quarter(m.bottom_row(ret, 2), 3), Target::NextChapter),
        (m.bottom_row(ret, 3), Target::Return),
    ];
    for (rect, target) in targets {
        assert_eq!(ui.hit(center(rect), &s), Some(target), "{target:?}");
    }
    // Controls' own background is inert; the page between them dismisses.
    assert_eq!(ui.hit(p(930, m.top_band().bottom() - 2), &s), None);
    assert_eq!(ui.hit(p(930, 1200), &s), Some(Target::Dismiss));

    let scrub = m.bottom_row(ret, 1);
    let (left, right) = (p(scrub.x, scrub.y), p(scrub.right() - 1, scrub.y));
    assert_eq!(ui.scrub_page(left.x, 100, false), 0);
    assert_eq!(ui.scrub_page(right.x, 100, false), 99);
    assert_eq!(ui.scrub_page(scrub.x + scrub.w / 2, 100, false), 50);
    assert_eq!(ui.scrub_page(0, 1, false), 0);
    assert_eq!(ui.activate(Target::Scrub, right, &s), UiEvent::Jump(99));
    assert!(!ui.is_open(), "a jump closes the controls");

    let mut ui2 = super::tests::ui();
    ui2.activate(Target::ShowControls, p(930, 1200), &s);
    assert_eq!(
        ui2.activate(Target::NextChapter, p(0, 0), &s),
        UiEvent::Jump(40)
    );
    ui2.activate(Target::ShowControls, p(930, 1200), &s);
    assert_eq!(
        ui2.activate(Target::PreviousChapter, p(0, 0), &s),
        UiEvent::Jump(5)
    );
    ui2.activate(Target::ShowControls, p(930, 1200), &s);
    assert_eq!(
        ui2.activate(Target::Return, p(0, 0), &s),
        UiEvent::Return(50)
    );
    ui2.activate(Target::ShowControls, p(930, 1200), &s);
    assert_eq!(
        ui2.activate(Target::Settings, p(0, 0), &s),
        UiEvent::Repaint
    );
    assert!(matches!(ui2.panel, Some(Panel::Settings(_))));
    ui2.reset();
    assert!(!ui2.is_open());
    ui2.activate(Target::ShowControls, p(930, 1200), &s);
    assert_eq!(ui2.activate(Target::Books, p(0, 0), &s), UiEvent::Leave);

    let none = status(0, &[], None);
    let mut ui3 = super::tests::ui();
    ui3.activate(Target::ShowControls, p(930, 1200), &none);
    assert_eq!(
        ui3.activate(Target::Contents, p(0, 0), &none),
        UiEvent::None
    );
    assert_eq!(
        ui3.activate(Target::NextChapter, p(0, 0), &none),
        UiEvent::None
    );
    assert_eq!(ui3.activate(Target::Return, p(0, 0), &none), UiEvent::None);
    assert!(ui3.is_open());
}

#[test]
fn contents_opens_at_the_current_chapter_pages_and_jumps() {
    let mut many: Vec<ContentsEntry> = (0..40)
        .map(|i| entry(&format!("Chapter {i}"), 0, i * 2))
        .collect();
    many.push(entry("Epilogue", 1, 95));
    let s = status(61, &many, None);
    let mut ui = ui();
    let rows = ui.metrics.contents_rows();
    assert!(rows >= 10, "{rows} rows per page");
    assert_eq!(ui.activate(Target::Contents, p(0, 0), &s), UiEvent::Repaint);
    let Some(Panel::Contents { first }) = ui.panel else {
        panic!("contents not open");
    };
    assert_eq!(
        first,
        30 / rows * rows,
        "the page holding chapter 30 (page 60)"
    );
    let row = 30 - first;
    let target = ui.hit(center(ui.metrics.contents_row(row)), &s);
    assert_eq!(target, Some(Target::Entry(30)));
    assert_eq!(
        ui.hit(center(ui.metrics.footer_third(2)), &s),
        Some(Target::ContentsNext)
    );
    assert_eq!(
        ui.hit(center(ui.metrics.footer_third(0)), &s),
        Some(Target::ContentsPrevious)
    );
    while ui.activate(Target::ContentsPrevious, p(0, 0), &s) == UiEvent::Repaint {}
    let Some(Panel::Contents { first: start }) = ui.panel else {
        panic!();
    };
    assert_eq!(start, 0);
    assert_eq!(
        ui.activate(Target::ContentsNext, p(0, 0), &s),
        UiEvent::Repaint
    );
    while ui.activate(Target::ContentsNext, p(0, 0), &s) == UiEvent::Repaint {}
    let Some(Panel::Contents { first: last }) = ui.panel else {
        panic!();
    };
    assert!(last < many.len() && last + rows >= many.len());
    if last + rows > many.len() {
        let past_the_end = center(ui.metrics.contents_row(rows - 1));
        assert_eq!(ui.hit(past_the_end, &s), None, "empty rows are not entries");
    }
    assert_eq!(
        ui.gesture(
            Gesture::Swipe {
                start: p(400, 1200),
                end: p(1400, 1200)
            },
            &s
        )
        .map(|g| g.0),
        Some(Target::ContentsPrevious)
    );
    assert_eq!(
        ui.activate(Target::Entry(40), p(0, 0), &s),
        UiEvent::Jump(95)
    );
    assert!(!ui.is_open());
    ui.activate(Target::Contents, p(0, 0), &s);
    assert_eq!(
        ui.hit(center(ui.metrics.third(0)), &s),
        Some(Target::ContentsClose)
    );
    assert_eq!(
        ui.activate(Target::ContentsClose, p(0, 0), &s),
        UiEvent::Close
    );
}

#[test]
fn goto_keypad_accepts_only_pages_in_the_book() {
    let toc = contents();
    let s = status(6, &toc, None);
    let mut ui = ui();
    ui.activate(Target::GoTo, p(0, 0), &s);
    for (index, key) in KEYS.iter().enumerate() {
        assert_eq!(ui.hit(center(ui.metrics.key(index as u32)), &s), Some(*key));
    }
    assert_eq!(
        ui.hit(center(ui.metrics.third(2)), &s),
        Some(Target::GoConfirm)
    );
    assert_eq!(
        ui.activate(Target::GoConfirm, p(0, 0), &s),
        UiEvent::None,
        "nothing typed"
    );
    ui.activate(Target::Digit(0), p(0, 0), &s);
    assert_eq!(ui.typed_page(100), None, "no leading zero");
    for digit in [1, 0, 1] {
        ui.activate(Target::Digit(digit), p(0, 0), &s);
    }
    assert_eq!(ui.typed_page(100), None, "page 101 of 100");
    ui.activate(Target::Delete, p(0, 0), &s);
    assert_eq!(ui.typed_page(100), Some(9));
    ui.activate(Target::Clear, p(0, 0), &s);
    for digit in [4, 2] {
        ui.activate(Target::Digit(digit), p(0, 0), &s);
    }
    assert_eq!(
        ui.activate(Target::GoConfirm, p(0, 0), &s),
        UiEvent::Jump(41)
    );
    ui.activate(Target::GoTo, p(0, 0), &s);
    for _ in 0..12 {
        ui.activate(Target::Digit(9), p(0, 0), &s);
    }
    let Some(Panel::GoTo { digits }) = &ui.panel else {
        panic!();
    };
    assert_eq!(digits.len(), MAX_DIGITS);
    assert_eq!(ui.activate(Target::GoCancel, p(0, 0), &s), UiEvent::Close);
}

#[test]
fn settings_apply_is_reported_and_a_failure_keeps_the_panel() {
    let toc = contents();
    let s = status(6, &toc, None);
    let mut ui = ui();
    ui.activate(Target::Settings, p(0, 0), &s);
    assert_eq!(
        ui.activate(
            Target::Setting(SettingsAction::Font(
                super::super::preferences::FontSize::Huge
            )),
            p(0, 0),
            &s
        ),
        UiEvent::Repaint
    );
    let UiEvent::Apply(next) = ui.activate(Target::Setting(SettingsAction::Apply), p(0, 0), &s)
    else {
        panic!("apply not reported");
    };
    assert_eq!(next.font, super::super::preferences::FontSize::Huge);
    ui.settings_failed();
    assert!(ui.is_open());
    ui.settings_applied(next);
    assert!(!ui.is_open());
    ui.activate(Target::Settings, p(0, 0), &s);
    let Some(Panel::Settings(panel)) = &ui.panel else {
        panic!();
    };
    assert_eq!(
        panel.draft(),
        next,
        "the panel reopens on the applied values"
    );
    assert_eq!(
        ui.activate(Target::Setting(SettingsAction::Cancel), p(0, 0), &s),
        UiEvent::Close
    );
}

#[test]
fn painting_covers_only_the_controls_and_full_screen_panels() {
    let geo = geometry();
    let toc = contents();
    let s = status(6, &toc, Some(1));
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let mut ui = ui();
    {
        let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
        assert!(ui.paint(&mut canvas, &s).unwrap().is_empty());
    }
    assert!(!ui.covers_page());
    ui.activate(Target::ShowControls, p(930, 1200), &s);
    assert!(
        !ui.covers_page(),
        "the controls bands leave the page visible"
    );
    let rects = {
        let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
        ui.paint(&mut canvas, &s).unwrap()
    };
    assert_eq!(
        rects,
        vec![
            ui.metrics.top_band(),
            ui.metrics.bottom_band(Band {
                view: false,
                ret: true
            })
        ]
    );
    let line = geo.line_length as usize;
    let middle = 1200 * line;
    assert!(
        fb[middle..middle + 1860].iter().all(|&v| v == 0x5a),
        "page between bars untouched"
    );
    assert!(fb[10 * line..10 * line + 1860].iter().all(|&v| v != 0x5a));
    for panel in [Target::Contents, Target::GoTo, Target::Settings] {
        let mut ui = super::tests::ui();
        ui.activate(panel, p(0, 0), &s);
        assert!(ui.covers_page(), "{panel:?} hides the page");
        let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
        assert_eq!(
            ui.paint(&mut canvas, &s).unwrap(),
            vec![Rect::new(0, 0, 1860, 2480)],
            "{panel:?}"
        );
    }
}

fn fixed_status<'a>(
    page: u32,
    contents: &'a [ContentsEntry],
    frame: Frame,
    invert: Option<bool>,
) -> ReadingStatus<'a> {
    ReadingStatus {
        view: Some(ViewStatus { frame, invert }),
        ..status(page, contents, None)
    }
}

#[test]
fn right_to_left_mirrors_page_turn_zones_swipes_and_the_scrubber() {
    let rtl = Frame {
        direction: ReadingDirection::RightToLeft,
        ..Frame::FIT
    };
    let s = fixed_status(10, &[], rtl, Some(false));
    let ui = ui();
    assert_eq!(ui.hit(p(100, 1200), &s), Some(Target::TurnNext));
    assert_eq!(ui.hit(p(1760, 1200), &s), Some(Target::TurnPrevious));
    let swipe = |from: u32, to: u32| Gesture::Swipe {
        start: p(from, 1200),
        end: p(to, 1200),
    };
    assert_eq!(
        ui.gesture(swipe(600, 1200), &s).map(|h| h.0),
        Some(Target::TurnNext)
    );
    assert_eq!(
        ui.gesture(swipe(1200, 600), &s).map(|h| h.0),
        Some(Target::TurnPrevious)
    );
    let ltr = fixed_status(10, &[], Frame::FIT, None);
    assert_eq!(ui.hit(p(100, 1200), &ltr), Some(Target::TurnPrevious));
    assert_eq!(
        ui.gesture(swipe(1200, 600), &ltr).map(|h| h.0),
        Some(Target::TurnNext)
    );
    let m = &ui.metrics;
    assert_eq!(
        ui.scrub_page(m.margin, 100, true),
        99,
        "the start of a manga is on the right"
    );
    assert_eq!(ui.scrub_page(m.margin + m.inner(), 100, true), 0);
}

#[test]
fn fixed_layouts_add_a_view_row_that_changes_the_frame() {
    let toc = contents();
    let s = fixed_status(6, &toc, Frame::FIT, Some(false));
    let mut ui = ui();
    ui.activate(Target::ShowControls, p(930, 1200), &s);
    let band = Band {
        view: true,
        ret: false,
    };
    let m = &Metrics::new(&geometry());
    let row = m.bottom_row(band, Band::VIEW_ROW);
    let actions = [
        ViewAction::Fit,
        ViewAction::ZoomOut,
        ViewAction::ZoomReset,
        ViewAction::ZoomIn,
        ViewAction::Crop,
        ViewAction::Direction,
        ViewAction::Invert,
    ];
    for (index, action) in actions.iter().enumerate() {
        let slot = m.slot(row, index as u32, 7);
        assert_eq!(
            ui.hit(center(slot), &s),
            Some(Target::View(*action)),
            "{action:?}"
        );
    }
    // The other rows keep their places above the view row.
    assert_eq!(
        ui.hit(center(m.bottom_row(band, 1)), &s),
        Some(Target::Scrub)
    );

    let zoom_in = ui.activate(Target::View(ViewAction::ZoomIn), p(0, 0), &s);
    let UiEvent::View(view) = zoom_in else {
        panic!("expected a view change, got {zoom_in:?}");
    };
    assert_eq!(view.frame.zoom_percent(), 150);
    assert!(ui.is_open(), "the controls stay open while adjusting");
    assert_eq!(
        ui.activate(Target::View(ViewAction::ZoomOut), p(0, 0), &s),
        UiEvent::None,
        "already at the fitted size"
    );
    let changed = |action| {
        let UiEvent::View(view) = super::tests::ui().activate(Target::View(action), p(0, 0), &s)
        else {
            panic!("{action:?}");
        };
        view
    };
    assert_eq!(changed(ViewAction::Fit).frame.fit, PageFit::Width);
    assert!(changed(ViewAction::Crop).frame.crop);
    assert!(changed(ViewAction::Direction).frame.direction.is_rtl());
    assert_eq!(changed(ViewAction::Invert).invert, Some(true));
    let deepest = ViewStatus {
        frame: Frame {
            zoom: 3,
            pan: Pan::End,
            ..Frame::FIT
        },
        invert: None,
    };
    assert_eq!(deepest.apply(ViewAction::ZoomIn), None);
    let reset = deepest.apply(ViewAction::ZoomReset).unwrap();
    assert_eq!((reset.frame.zoom, reset.frame.pan), (0, Pan::Start));
    assert_eq!(
        deepest.apply(ViewAction::Invert),
        None,
        "PDFs have no inversion"
    );

    // PDFs: six slots, no INVERT; the band and paint cover the view row.
    let pdf = fixed_status(6, &toc, Frame::FIT, None);
    let row_pdf = m.bottom_row(band, Band::VIEW_ROW);
    assert_eq!(
        ui.hit(center(m.slot(row_pdf, 5, 6)), &pdf),
        Some(Target::View(ViewAction::Direction))
    );
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let rects = {
        let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
        ui.paint(&mut canvas, &pdf).unwrap()
    };
    assert_eq!(rects, vec![m.top_band(), m.bottom_band(band)]);
    assert!(
        m.bottom_band(band).h
            > m.bottom_band(Band {
                view: false,
                ret: false
            })
            .h
    );
    let line = geo.line_length as usize;
    let mid = (row_pdf.y + row_pdf.h / 2) as usize * line;
    assert!(
        fb[mid..mid + 1860].contains(&BLACK),
        "view row buttons are drawn"
    );
}

fn link(x: u32, y: u32, w: u32, h: u32, page: u32) -> ScreenLink {
    ScreenLink {
        rect: Rect::new(x, y, w, h),
        page,
    }
}

#[test]
fn a_tap_on_a_link_follows_it_and_other_taps_still_turn_pages() {
    // Two contents lines in the left third, one footnote mark in the right third.
    let links = [
        link(120, 400, 300, 60, 12),
        link(120, 470, 300, 60, 30),
        link(1500, 900, 40, 50, 99),
    ];
    let s = ReadingStatus {
        links: &links,
        ..status(2, &[], None)
    };
    let mut ui = ui();
    assert_eq!(ui.hit(p(200, 430), &s), Some(Target::Link(12)));
    assert_eq!(ui.hit(p(200, 500), &s), Some(Target::Link(30)));
    assert_eq!(ui.hit(p(1520, 920), &s), Some(Target::Link(99)));
    // Finger-sized slop picks the nearest link; beyond it the page-turn zones apply.
    assert_eq!(ui.hit(p(200, 380), &s), Some(Target::Link(12)));
    assert_eq!(
        ui.hit(p(200, 535), &s),
        Some(Target::Link(30)),
        "nearest of two"
    );
    assert_eq!(ui.hit(p(200, 1200), &s), Some(Target::TurnPrevious));
    assert_eq!(ui.hit(p(1700, 1200), &s), Some(Target::TurnNext));
    assert_eq!(ui.hit(p(930, 1200), &s), Some(Target::ShowControls));

    // Following a link is a jump: RETURN is offered as for contents jumps.
    assert_eq!(
        ui.activate(Target::Link(30), p(200, 500), &s),
        UiEvent::Jump(30)
    );
    // A link to the page already shown consumes the tap without turning.
    assert_eq!(ui.activate(Target::Link(2), p(200, 500), &s), UiEvent::None);

    // A finger tap must start and end on the same link; swipes still turn pages over links.
    let tap = |a, b| Gesture::Tap { start: a, end: b };
    assert_eq!(
        ui.gesture(tap(p(200, 430), p(205, 435)), &s),
        Some((Target::Link(12), p(205, 435)))
    );
    assert_eq!(ui.gesture(tap(p(200, 430), p(200, 500)), &s), None);
    assert_eq!(
        ui.gesture(
            Gesture::Swipe {
                start: p(600, 430),
                end: p(200, 430)
            },
            &s
        ),
        Some((Target::TurnNext, p(200, 430)))
    );

    // With the controls open, links under them are inert: the controls' own targets apply.
    assert_eq!(
        ui.activate(Target::ShowControls, p(930, 1200), &s),
        UiEvent::Repaint
    );
    assert_ne!(ui.hit(p(200, 430), &s), Some(Target::Link(12)));
}

/// FT.4D.2b: CAST appears only when offered, opens the cast panel, and the panel covers the page
/// until it closes itself.
#[cfg(feature = "experimental_roku_cast")]
#[test]
fn cast_is_offered_only_when_enabled_and_its_panel_covers_the_page() {
    use crate::cast::panel::{CastHit, CastRequest};
    use crate::cast::service::{CastView, Phase};
    let toc = contents();
    let s = status(6, &toc, None);
    let mut ui = ui();
    ui.activate(Target::ShowControls, p(930, 1200), &s);
    let ret = Band {
        view: false,
        ret: false,
    };
    let row = ui.metrics.bottom_row(ret, 2);
    let margin = ui.metrics.margin;
    let slot = |ui: &ReaderUi, i, n| center(ui.metrics.slot(row, i, n));
    let hits: Vec<_> = (0..4)
        .map(|i| ui.hit(slot(&ui, i, 4), &s).unwrap())
        .collect();
    assert!(
        !hits.contains(&Target::Cast),
        "hidden while the experiment is off"
    );

    assert!(ui.set_cast(Some(false)), "open controls repaint");
    assert!(!ui.set_cast(Some(false)));
    let hits: Vec<_> = (0..5)
        .map(|i| ui.hit(slot(&ui, i, 5), &s).unwrap())
        .collect();
    assert_eq!(
        hits,
        [
            Target::PreviousChapter,
            Target::Contents,
            Target::GoTo,
            Target::Cast,
            Target::NextChapter
        ]
    );
    assert_eq!(ui.activate(Target::Cast, p(0, 0), &s), UiEvent::OpenCast);
    let view = CastView {
        phase: Phase::Idle,
        discovering: false,
        rows: Vec::new(),
        paired: Vec::new(),
        note: None,
    };
    ui.open_cast(view.clone());
    assert!(ui.cast_open() && ui.covers_page());
    assert!(!ui.sync_cast(view.clone()));
    let close = ui.hit(p(margin + 10, margin + 10), &s);
    assert_eq!(close, Some(Target::CastPanel(CastHit::Close)));
    assert_eq!(
        ui.activate(close.unwrap(), p(0, 0), &s),
        UiEvent::Cast(CastRequest::Close)
    );
    assert!(!ui.is_open(), "closing the panel returns to the page");

    ui.open_cast(view);
    assert!(!ui.set_cast(None));
    assert!(!ui.is_open(), "turning the experiment off closes the panel");
    ui.open_cast(CastView {
        phase: Phase::Idle,
        discovering: false,
        rows: Vec::new(),
        paired: Vec::new(),
        note: None,
    });
    assert!(!ui.is_open(), "never opens while hidden");
}
