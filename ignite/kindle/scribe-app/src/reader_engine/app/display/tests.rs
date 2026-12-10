use std::fs;
use std::path::Path;
use std::time::Instant;

use super::*;
use crate::reader_engine::app::ReaderPaths;
use crate::reader_engine::coordinator::SavePolicy;
use crate::reader_engine::fixed::{Frame, Pan, Placement};
use crate::reader_engine::session::PageLayout;
use crate::reader_engine::tests::{stored_zip, TempDocumentDir};
use crate::ui_gfx::{Rect, BLACK, WHITE};

struct Fixture {
    _files: TempDocumentDir,
    root: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let files = TempDocumentDir::new("reader-display");
        let root = files.0.join("reader");
        fs::create_dir_all(root.join("books")).unwrap();
        let archive = stored_zip(&[
            ("001.pgm", b"P5\n2 2\n255\n\x00\xff\x80\x40"),
            ("002.pgm", b"P5\n2 2\n255\n\xff\xff\xff\xff"),
            ("003.pgm", b"P5\n2 2\n255\n\x00\x00\x00\x00"),
        ]);
        fs::write(root.join("books/book.cbz"), archive).unwrap();
        Self {
            _files: files,
            root,
        }
    }

    fn screen(&self) -> ReaderScreen {
        let paths = ReaderPaths::new(&self.root, &[]).unwrap();
        let mut mode = ReaderMode::start(paths, SavePolicy::default()).unwrap();
        let layout = PageLayout {
            width: 260.0,
            height: 360.0,
            em: 18.0,
            style: crate::reader_engine::typography::TextStyle::BOOK,
        };
        mode.enter(Path::new("book.cbz"), layout).unwrap();
        ReaderScreen::new(mode, Viewport::new(&geometry()).unwrap())
    }

    fn screen_with(&self, view: Viewport) -> ReaderScreen {
        let paths = ReaderPaths::new(&self.root, &[]).unwrap();
        let mut mode = ReaderMode::start(paths, SavePolicy::default()).unwrap();
        let (width, height) = view.render_box();
        let layout = PageLayout {
            width: width as f32,
            height: height as f32,
            em: 12.0,
            style: crate::reader_engine::typography::TextStyle::BOOK,
        };
        mode.enter(Path::new("book.cbz"), layout).unwrap();
        ReaderScreen::new(mode, view)
    }
}

fn geometry() -> FbGeometry {
    FbGeometry {
        xres: 80,
        yres: 96,
        xres_virtual: 84,
        yres_virtual: 98,
        xoffset: 2,
        yoffset: 1,
        bits_per_pixel: 8,
        line_length: 88,
        smem_len: 88 * 98,
    }
}

fn spin(mut poll: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !poll() {
        assert!(Instant::now() < deadline, "reader display did not progress");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn close(screen: &mut ReaderScreen) -> Vec<Notice> {
    let mut notices = Vec::new();
    spin(|| {
        let notice = screen
            .tick(Duration::ZERO, |_, _| panic!("paint after close"))
            .unwrap();
        if let Some(notice) = notice {
            notices.push(notice);
        }
        screen.is_closed()
    });
    notices
}

fn first_page(screen: &mut ReaderScreen) {
    spin(|| {
        let mut shown = false;
        let notice = screen
            .tick(Duration::ZERO, |pixels, total| {
                assert_eq!(pixels.page, 0);
                assert_eq!(total, 3);
                shown = true;
                Ok(())
            })
            .unwrap();
        assert!(matches!(notice, None | Some(Notice::SaveComplete(_))));
        shown
    });
}

#[test]
fn viewport_hit_targets_are_bounded() {
    let view = Viewport::new(&geometry()).unwrap();
    assert_eq!(view.render_box(), (80, 84));
    assert_eq!(view.action(0, 0), Some(Action::Previous));
    assert_eq!(view.action(26, 0), Some(Action::Home));
    assert_eq!(view.action(52, 0), Some(Action::Next));
    assert_eq!(view.action(80, 0), None);
    assert_eq!(view.action(20, 12), None);
}

#[test]
fn composition_centers_gray_pixels_and_preserves_stride_padding() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    spin(|| {
        let mut done = false;
        screen
            .tick(Duration::ZERO, |pixels, total| {
                compose(&mut fb, &geo, pixels, total).unwrap();
                let view = Viewport::new(&geo).unwrap();
                let (width, height) = view.render_box();
                let x = geo.xoffset + (width - pixels.width) / 2;
                let y = geo.yoffset + view.bar + (height - pixels.height) / 2;
                for (row, bytes) in pixels
                    .pixels
                    .chunks_exact(pixels.width as usize)
                    .enumerate()
                {
                    let offset = (y as usize + row) * geo.line_length as usize + x as usize;
                    assert_eq!(&fb[offset..offset + bytes.len()], bytes);
                }
                for row in 0..geo.yres_virtual as usize {
                    let start = row * geo.line_length as usize;
                    let data = &fb[start..start + geo.line_length as usize];
                    if row == 0 || row > geo.yres as usize {
                        assert!(data.iter().all(|byte| *byte == 0x5a));
                    } else {
                        assert_eq!(&data[..2], &[0x5a; 2]);
                        assert_eq!(&data[82..], &[0x5a; 6]);
                    }
                }
                let before = fb.clone();
                assert!(compose(&mut fb, &geo, pixels, 0).is_err());
                assert_eq!(fb, before);
                let mut invalid = geo;
                invalid.bits_per_pixel = 16;
                assert!(compose(&mut fb, &invalid, pixels, total).is_err());
                assert_eq!(fb, before);
                done = true;
                Ok(())
            })
            .unwrap();
        done
    });
    screen.action(Action::Home).unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();
}

#[test]
fn successful_presentation_flushes_before_home_handoff() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    assert!(!fixture.root.join("positions").exists());
    screen.action(Action::Home).unwrap();
    let notices = close(&mut screen);
    assert!(matches!(
        notices.as_slice(),
        [Notice::SaveComplete(SaveStatus::Saved(1)), Notice::Closed]
    ));
    assert!(fixture.root.join("positions").is_dir());
    screen.shutdown().unwrap();
}

#[test]
fn refresh_failure_never_acknowledges_or_saves_the_page() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    spin(|| {
        matches!(
            screen
                .tick(Duration::ZERO, |_, _| Err(
                    "simulated refresh failure".into()
                ))
                .unwrap(),
            Some(Notice::DisplayFailed(_))
        )
    });
    let notices = close(&mut screen);
    assert!(matches!(notices.as_slice(), [Notice::Closed]));
    assert!(!fixture.root.join("positions").exists());
    screen.shutdown().unwrap();
}

#[test]
fn navigation_coalesces_while_acknowledgment_is_pending() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    screen.action(Action::Next).unwrap();
    screen.action(Action::Next).unwrap();
    spin(|| {
        let mut shown = false;
        let notice = screen
            .tick(Duration::ZERO, |pixels, _| {
                assert_eq!(pixels.page, 2);
                shown = true;
                Ok(())
            })
            .unwrap();
        assert!(notice.is_none());
        shown
    });
    screen.action(Action::Home).unwrap();
    let notices = close(&mut screen);
    assert!(matches!(
        notices.as_slice(),
        [Notice::SaveComplete(SaveStatus::Saved(1)), Notice::Closed]
    ));
    screen.shutdown().unwrap();
}

#[test]
fn leaving_during_open_cannot_paint_over_home() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    screen.action(Action::Home).unwrap();
    assert!(matches!(close(&mut screen).as_slice(), [Notice::Closed]));
    assert!(!fixture.root.join("positions").exists());
    screen.shutdown().unwrap();
}

#[test]
fn newer_navigation_suppresses_the_initial_unread_render() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    spin(|| {
        screen
            .tick(Duration::ZERO, |_, _| panic!("unexpected initial paint"))
            .unwrap();
        screen.desired == Some(0)
    });
    screen.action(Action::Next).unwrap();
    screen.action(Action::Next).unwrap();
    spin(|| {
        let mut shown = false;
        screen
            .tick(Duration::ZERO, |pixels, _| {
                assert_eq!(pixels.page, 2);
                shown = true;
                Ok(())
            })
            .unwrap();
        shown
    });
    screen.action(Action::Home).unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();
}

#[test]
fn failed_later_refresh_flushes_only_the_prior_confirmed_page() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    spin(|| {
        matches!(
            screen
                .tick(Duration::ZERO, |pixels, _| {
                    assert_eq!(pixels.page, 1);
                    Err("display ownership lost".into())
                })
                .unwrap(),
            Some(Notice::DisplayFailed(_))
        )
    });
    let notices = close(&mut screen);
    assert!(matches!(
        notices.as_slice(),
        [Notice::SaveComplete(SaveStatus::Saved(1)), Notice::Closed]
    ));
    screen.shutdown().unwrap();

    let mut reopened = fixture.screen();
    first_page(&mut reopened);
    reopened.action(Action::Home).unwrap();
    close(&mut reopened);
    reopened.shutdown().unwrap();
}

#[test]
fn suspend_flushes_confirmed_page_and_resume_discards_unread_intent() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    screen.action(Action::Next).unwrap();
    screen.suspend();
    screen.action(Action::Next).unwrap();
    spin(|| {
        matches!(
            screen
                .tick(Duration::ZERO, |_, _| panic!("paint while suspended"))
                .unwrap(),
            Some(Notice::SaveComplete(SaveStatus::Saved(1)))
        )
    });
    assert!(fixture.root.join("positions").is_dir());
    screen.resume();
    first_page(&mut screen);
    screen.action(Action::Home).unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();
}

#[test]
fn interrupted_refresh_resumes_prior_confirmed_page() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    spin(|| {
        let mut interrupted = false;
        screen
            .tick_with(Duration::ZERO, |pixels, _| {
                assert_eq!(pixels.page, 1);
                interrupted = true;
                Presentation::Interrupted
            })
            .unwrap();
        interrupted
    });
    assert!(screen.suspended);
    screen.resume();
    first_page(&mut screen);
    screen.action(Action::Home).unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();
}

#[test]
fn suspend_during_open_defers_the_first_presentation() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    screen.suspend();
    spin(|| {
        screen
            .tick(Duration::ZERO, |_, _| {
                panic!("paint while opening suspended")
            })
            .unwrap();
        screen.initial == Some(0)
    });
    assert!(screen.pending.is_none());
    screen.resume();
    first_page(&mut screen);
    screen.action(Action::Home).unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();
}

#[test]
fn repeated_failed_close_saves_report_exhaustion_without_clean_handoff() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    fs::write(fixture.root.join("positions"), b"blocked").unwrap();
    screen.action(Action::Home).unwrap();
    for attempt in 0..3 {
        let now = Duration::from_secs(attempt * 2);
        spin(|| {
            let notice = screen
                .tick(now, |_, _| panic!("paint during close"))
                .unwrap();
            match notice {
                Some(Notice::SaveFailed(_)) => {
                    assert!(attempt < 2);
                    true
                }
                Some(Notice::CloseExhausted(_)) => {
                    assert_eq!(attempt, 2);
                    true
                }
                Some(other) => panic!("unexpected notice {other:?}"),
                None => false,
            }
        });
        assert!(!screen.is_closed());
    }
    screen.abort().unwrap();
    assert_eq!(
        fs::read(fixture.root.join("positions")).unwrap(),
        b"blocked"
    );
}

#[test]
fn finger_navigation_preserves_pen_targets_and_reserves_edges() {
    use crate::ui_gfx::UiPoint;
    let view = Viewport::new(&geometry()).unwrap();
    let point = |x, y| UiPoint { x, y };
    let tap = |x, y| Gesture::Tap {
        start: point(x, y),
        end: point(x, y),
    };
    let swipe = |x, y, ex, ey| Gesture::Swipe {
        start: point(x, y),
        end: point(ex, ey),
    };
    assert_eq!(view.gesture(tap(10, 40)), Some(Action::Previous));
    assert_eq!(view.gesture(tap(65, 40)), Some(Action::Next));
    assert_eq!(view.gesture(tap(40, 40)), None);
    assert_eq!(view.gesture(tap(40, 2)), Some(Action::Home));
    assert_eq!(view.action(65, 40), None);
    assert_eq!(view.gesture(swipe(65, 40, 10, 40)), Some(Action::Next));
    assert_eq!(view.gesture(swipe(10, 40, 65, 40)), Some(Action::Previous));
    assert_eq!(view.gesture(swipe(79, 40, 10, 40)), None);
    assert_eq!(view.gesture(swipe(65, 2, 10, 2)), None);
    assert_eq!(view.gesture(swipe(65, 40, 10, 2)), None);
    assert_eq!(view.gesture(tap(80, 40)), None);
    assert_eq!(
        view.gesture(Gesture::Tap {
            start: point(25, 40),
            end: point(30, 40),
        }),
        None
    );
}

#[test]
fn immersive_viewport_fills_the_panel_inside_margins_above_the_status_line() {
    let geo = geometry();
    let classic = Viewport::new(&geo).unwrap();
    assert!(!classic.is_immersive());
    assert_eq!(
        classic.render_box(),
        (80, 84),
        "PDF/CBZ geometry is unchanged"
    );
    assert_eq!(classic.footer().w, 0);

    let view = Viewport::immersive(&geo, Margins::Default).unwrap();
    assert!(view.is_immersive());
    // 6% side margins (4 px), top margin max(4, 96/40), footer max(96/26, 3 glyph rows).
    assert_eq!(view.render_box(), (72, 71));
    assert_eq!(view.footer(), Rect::new(4, 75, 72, 21));
    let widths = Margins::ALL.map(|m| Viewport::immersive(&geo, m).unwrap().render_box().0);
    assert!(
        widths.windows(2).all(|pair| pair[0] > pair[1]),
        "{widths:?}"
    );
    assert!(Viewport::immersive(
        &FbGeometry {
            xres: 60,
            yres: 20,
            ..geo
        },
        Margins::Default
    )
    .is_err());
}

#[test]
fn immersive_composition_draws_page_in_margins_and_status_without_bar() {
    let geo = geometry();
    let view = Viewport::immersive(&geo, Margins::Default).unwrap();
    let fixture = Fixture::new();
    let mut screen = fixture.screen_with(view);
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let status = StatusLine {
        left: "Ch 1".into(),
        right: "1 of 3 · 33%".into(),
    };
    spin(|| {
        let mut done = false;
        screen
            .tick_with(Duration::ZERO, |pixels, info| {
                assert_eq!(info.view, view);
                assert!(compose_with_view(&mut [0; 4], &geo, pixels, info.total, view).is_err());
                assert!(compose_immersive(
                    &mut fb.clone(),
                    &geo,
                    pixels,
                    info.total,
                    Viewport::new(&geo).unwrap(),
                    &status
                )
                .is_err());
                compose_immersive(&mut fb, &geo, pixels, info.total, view, &status).unwrap();
                let (x, y) = view.page_origin(pixels.width, pixels.height);
                for (row, bytes) in pixels
                    .pixels
                    .chunks_exact(pixels.width as usize)
                    .enumerate()
                {
                    let offset = (geo.yoffset + y + row as u32) as usize * geo.line_length as usize
                        + (geo.xoffset + x) as usize;
                    assert_eq!(&fb[offset..offset + bytes.len()], bytes);
                }
                let row = |r: u32| {
                    let start = (geo.yoffset + r) as usize * geo.line_length as usize
                        + geo.xoffset as usize;
                    &fb[start..start + geo.xres as usize]
                };
                // No classic bar: the rows above the page are paper.
                assert!((0..y).all(|r| row(r).iter().all(|&v| v == WHITE)));
                let footer = view.footer();
                assert!(
                    (footer.y..footer.bottom()).any(|r| row(r).contains(&BLACK)),
                    "status text is drawn"
                );
                done = true;
                Presentation::Presented
            })
            .unwrap();
        done
    });
}

fn present_next(screen: &mut ReaderScreen) -> u32 {
    let mut shown = None;
    spin(|| {
        screen
            .tick(Duration::ZERO, |pixels, _| {
                shown = Some(pixels.page);
                Ok(())
            })
            .unwrap();
        shown.is_some()
    });
    shown.unwrap()
}

#[test]
fn jumps_remember_the_page_left_and_return_clears_it() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    assert_eq!(screen.displayed_page(), Some(0));
    assert!(!screen.go_to(0, true), "same page");
    assert!(!screen.go_to(3, true), "out of range");
    assert!(screen.go_to(2, true));
    assert_eq!(screen.return_to(), Some(0));
    assert_eq!(present_next(&mut screen), 2);
    assert!(screen.go_to(0, false));
    assert_eq!(screen.return_to(), None);
    assert_eq!(present_next(&mut screen), 0);
    screen.leave().unwrap();
    close(&mut screen);
}

#[test]
fn relayout_pauses_navigation_saves_first_and_switches_viewport() {
    let fixture = Fixture::new();
    let geo = geometry();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    assert_eq!(present_next(&mut screen), 1);
    assert!(screen.go_to(2, true));
    let view = Viewport::immersive(&geo, Margins::Narrow).unwrap();
    let (w, h) = view.render_box();
    let layout = PageLayout {
        width: w as f32,
        height: h as f32,
        em: 12.0,
        style: crate::reader_engine::typography::TextStyle::BOOK,
    };
    assert!(screen.relayout(layout, view));
    assert!(screen.relayout_pending());
    assert!(
        !screen.relayout(layout, Viewport::new(&geo).unwrap()),
        "a second relayout cannot replace the pending one"
    );
    assert_eq!(screen.relayout, Some((layout, view)));
    screen.action(Action::Next).unwrap();
    assert!(!screen.go_to(0, true), "navigation waits for the relayout");
    let mut notices = Vec::new();
    let mut shown = None;
    spin(|| {
        let notice = screen
            .tick_with(Duration::ZERO, |pixels, info| {
                assert_eq!(info.view, view, "pages after a relayout use its viewport");
                shown = Some(pixels.page);
                Presentation::Presented
            })
            .unwrap();
        if let Some(notice) = notice {
            notices.push(notice);
        }
        shown.is_some()
    });
    assert!(notices.iter().any(|n| matches!(n, Notice::SaveComplete(_))));
    assert!(notices.iter().any(|n| matches!(n, Notice::Relaid)));
    // The confirmed page (1) is kept: the unpresented jump to 2 was cancelled.
    assert_eq!(shown, Some(1));
    assert_eq!(screen.view(), view);
    assert_eq!(screen.return_to(), None);
    assert!(!screen.relayout_pending());
    screen.leave().unwrap();
    close(&mut screen);
}

fn narrow_layout() -> (PageLayout, Viewport) {
    let view = Viewport::immersive(&geometry(), Margins::Narrow).unwrap();
    let (w, h) = view.render_box();
    let layout = PageLayout {
        width: w as f32,
        height: h as f32,
        em: 12.0,
        style: crate::reader_engine::typography::TextStyle::BOOK,
    };
    (layout, view)
}

#[test]
fn status_and_return_follow_the_displayed_page_while_turns_follow_intent() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    assert_eq!(screen.requested_page(), Some(1));
    assert_eq!(
        screen.displayed_page(),
        Some(0),
        "page 1 is still rendering"
    );
    screen.action(Action::Next).unwrap();
    assert_eq!(
        screen.requested_page(),
        Some(2),
        "quick turns step from the latest intent"
    );
    assert!(screen.go_to(1, true));
    assert_eq!(
        screen.return_to(),
        Some(0),
        "return goes to the page that was on the panel, not one still rendering"
    );
    assert_eq!(present_next(&mut screen), 1);
    assert_eq!(screen.displayed_page(), Some(1));
    screen.suspend();
    assert_eq!(screen.displayed_page(), None, "nothing known on the panel");
    screen.leave().unwrap();
    close(&mut screen);
}

#[test]
fn a_page_finished_under_a_full_screen_panel_is_never_acknowledged() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    // Let page 0's acknowledgment settle so the next request is accepted at once.
    spin(|| {
        screen
            .tick(Duration::ZERO, |_, _| panic!("nothing to present"))
            .unwrap();
        screen.confirmed == Some(0)
    });
    screen.action(Action::Next).unwrap();
    screen.dispatch().unwrap();
    assert_eq!(screen.pending, None, "page 1 is rendering");
    // Settings (or contents, go-to) opens over the page before it is ready.
    screen.set_covered(true);
    spin(|| {
        screen
            .tick_with(Duration::ZERO, |_, _| panic!("presented under a panel"))
            .unwrap();
        screen.pending == Some(1)
    });
    assert!(screen.expected.is_none());
    for _ in 0..20 {
        screen
            .tick_with(Duration::ZERO, |_, _| panic!("requested under a panel"))
            .unwrap();
        assert!(
            screen.expected.is_none(),
            "nothing is requested while covered"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(screen.displayed_page(), Some(0));
    // Closing without seeing it: only page 0 was ever acknowledged.
    screen.leave().unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();
    let mut reopened = fixture.screen();
    first_page(&mut reopened);

    // Once the panel closes the page is requested again and presented normally.
    reopened.action(Action::Next).unwrap();
    reopened.set_covered(true);
    for _ in 0..5 {
        reopened
            .tick_with(Duration::ZERO, |_, _| panic!("presented under a panel"))
            .unwrap();
    }
    reopened.set_covered(false);
    assert_eq!(present_next(&mut reopened), 1);
    assert_eq!(reopened.displayed_page(), Some(1));
    reopened.leave().unwrap();
    close(&mut reopened);
}

#[test]
fn relayout_is_not_dispatched_while_suspended() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    first_page(&mut screen);
    let (layout, view) = narrow_layout();
    screen.suspend();
    assert!(screen.relayout(layout, view));
    spin(|| {
        matches!(
            screen
                .tick(Duration::ZERO, |_, _| panic!("paint while suspended"))
                .unwrap(),
            Some(Notice::SaveComplete(_))
        )
    });
    for _ in 0..20 {
        let notice = screen
            .tick(Duration::ZERO, |_, _| panic!("paint while suspended"))
            .unwrap();
        assert!(notice.is_none(), "{notice:?}");
        assert!(
            screen.relayouting.is_none(),
            "relayout started while suspended"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(screen.relayout.is_some());
    screen.resume();
    let mut relaid = false;
    let mut shown = None;
    spin(|| {
        let notice = screen
            .tick_with(Duration::ZERO, |pixels, info| {
                assert_eq!(info.view, view);
                shown = Some(pixels.page);
                Presentation::Presented
            })
            .unwrap();
        relaid |= matches!(notice, Some(Notice::Relaid));
        shown.is_some()
    });
    assert!(relaid);
    assert_eq!(shown, Some(0));
    screen.leave().unwrap();
    close(&mut screen);
}

#[test]
fn persistent_save_failures_abandon_the_relayout_and_keep_reading() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    let original = screen.view();
    first_page(&mut screen);
    fs::write(fixture.root.join("positions"), b"blocked").unwrap();
    let (layout, view) = narrow_layout();
    assert!(screen.relayout(layout, view));
    let mut failures = 0;
    let mut abandoned = false;
    for attempt in 0..3u64 {
        let now = Duration::from_secs(attempt * 2);
        spin(|| {
            let notice = screen
                .tick(now, |_, _| panic!("paint before the relayout resolves"))
                .unwrap();
            match notice {
                Some(Notice::SaveFailed(_)) => {
                    assert!(attempt < 2);
                    failures += 1;
                    true
                }
                Some(Notice::RelayoutAbandoned(_)) => {
                    assert_eq!(attempt, 2);
                    abandoned = true;
                    true
                }
                Some(other) => panic!("unexpected notice {other:?}"),
                None => false,
            }
        });
        assert!(
            screen.relayouting.is_none(),
            "never relaid without a durable position"
        );
    }
    assert_eq!((failures, abandoned), (2, true));
    assert!(!screen.relayout_pending());
    // Reading continues in the old layout: the page comes back and navigation works.
    let later = Duration::from_secs(6);
    let mut shown = None;
    spin(|| {
        screen
            .tick_with(later, |pixels, info| {
                assert_eq!(info.view, original);
                shown = Some(pixels.page);
                Presentation::Presented
            })
            .unwrap();
        shown.is_some()
    });
    assert_eq!(shown, Some(0));
    assert!(screen.go_to(2, true));
    // A later relayout can still be requested.
    assert!(screen.relayout(layout, view));
    fs::remove_file(fixture.root.join("positions")).unwrap();
    screen.leave().unwrap();
    spin(|| {
        screen.tick(Duration::from_secs(60), |_, _| Ok(())).unwrap();
        screen.is_closed()
    });
}

#[test]
fn inverted_view_draws_page_negative_and_leaves_chrome_alone() {
    let fixture = Fixture::new();
    let mut screen = fixture.screen();
    let geo = geometry();
    let mut plain = vec![0x5a; geo.smem_len as usize];
    let mut inverted = plain.clone();
    spin(|| {
        let mut done = false;
        screen
            .tick(Duration::ZERO, |pixels, total| {
                let view = Viewport::new(&geo).unwrap();
                compose_with_view(&mut plain, &geo, pixels, total, view).unwrap();
                compose_with_view(
                    &mut inverted,
                    &geo,
                    pixels,
                    total,
                    view.with_inverted_pages(true),
                )
                .unwrap();
                let (width, height) = view.render_box();
                let x = (geo.xoffset + (width - pixels.width) / 2) as usize;
                let y = (geo.yoffset + view.bar + (height - pixels.height) / 2) as usize;
                let page_rows = y..y + pixels.height as usize;
                let page_cols = x..x + pixels.width as usize;
                for (index, (&a, &b)) in plain.iter().zip(&inverted).enumerate() {
                    let row = index / geo.line_length as usize;
                    let col = index % geo.line_length as usize;
                    if page_rows.contains(&row) && page_cols.contains(&col) {
                        assert_eq!(b, !a, "page pixel {row},{col}");
                    } else {
                        assert_eq!(b, a, "chrome pixel {row},{col}");
                    }
                }
                done = true;
                Ok(())
            })
            .unwrap();
        done
    });
}

fn present_framed(screen: &mut ReaderScreen) -> (u32, Placement, Frame) {
    let mut shown = None;
    spin(|| {
        screen
            .tick_with(Duration::ZERO, |pixels, info| {
                assert_eq!(
                    (pixels.width, pixels.height),
                    (pixels.placement.width, pixels.placement.height)
                );
                shown = Some((pixels.page, pixels.placement, info.frame));
                Presentation::Presented
            })
            .unwrap();
        shown.is_some()
    });
    shown.unwrap()
}

#[test]
fn fixed_viewport_uses_the_whole_panel_and_draws_status_only_in_blank_space() {
    let geo = geometry();
    let view = Viewport::fixed(&geo).unwrap();
    assert!(view.is_fixed() && view.is_immersive());
    assert_eq!(view.render_box(), (geo.xres, geo.yres));
    assert!(view.status_fits(80, 40), "a wide page leaves room below");
    assert!(!view.status_fits(80, 96), "a full page is never covered");
    let fixture = Fixture::new();
    let mut screen = fixture.screen_with(view);
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let status = StatusLine {
        left: "Comic".into(),
        right: "1 of 3".into(),
    };
    spin(|| {
        let mut done = false;
        screen
            .tick_with(Duration::ZERO, |pixels, info| {
                // The 2 x 2 page fits as 80 x 80: centred, 8 rows of blank space below, which is
                // less than the status line, so nothing is drawn over or under the page.
                assert_eq!((pixels.width, pixels.height), (80, 80));
                compose_immersive(&mut fb, &geo, pixels, info.total, view, &status).unwrap();
                let footer = view.footer();
                let row = |r: u32| {
                    let start = (geo.yoffset + r) as usize * geo.line_length as usize
                        + geo.xoffset as usize;
                    fb[start..start + geo.xres as usize].to_vec()
                };
                assert!((footer.bottom() - 4..footer.bottom())
                    .all(|r| row(r).iter().all(|&v| v == WHITE)));
                done = true;
                Presentation::Presented
            })
            .unwrap();
        done
    });
    screen.leave().unwrap();
    close(&mut screen);
}

#[test]
fn zoomed_pages_are_walked_in_reading_order_before_turning() {
    let fixture = Fixture::new();
    let view = Viewport::fixed(&geometry()).unwrap();
    let mut screen = fixture.screen_with(view);
    let zoomed = Frame {
        zoom: 3,
        ..Frame::FIT
    };
    assert!(
        !screen.reframe(view, zoomed),
        "nothing to show before the book opens"
    );
    let (page, placement, frame) = present_framed(&mut screen);
    assert_eq!((page, frame), (0, zoomed));
    // 2 x 2 px page fitted to 80 x 80, at 300%: 240 x 240 under an 80 x 96 window.
    assert_eq!(
        (
            placement.virtual_width,
            placement.virtual_height,
            placement.width,
            placement.height
        ),
        (240, 240, 80, 96)
    );
    assert_eq!(screen.displayed_frame(), Some((zoomed, placement)));

    screen.action(Action::Next).unwrap();
    assert_eq!(
        screen.requested_page(),
        Some(0),
        "the window moves on the same page"
    );
    let (page, placement, _) = present_framed(&mut screen);
    assert_eq!((page, placement.x, placement.y), (0, 72, 0));

    // Quick taps step from the latest intent, not from what is displayed.
    screen.action(Action::Next).unwrap();
    screen.action(Action::Next).unwrap();
    let (_, placement, _) = present_framed(&mut screen);
    assert_eq!((placement.x, placement.y), (160, 0));
    screen.action(Action::Next).unwrap();
    let (_, placement, _) = present_framed(&mut screen);
    assert_eq!((placement.x, placement.y), (0, 86), "next row");

    // A jump opens the page at its start; going back from a start shows the previous page's end.
    assert!(screen.go_to(1, true));
    let (page, placement, frame) = present_framed(&mut screen);
    assert_eq!(
        (page, placement.x, placement.y, frame.pan),
        (1, 0, 0, Pan::Start)
    );
    screen.action(Action::Previous).unwrap();
    let (page, placement, frame) = present_framed(&mut screen);
    assert_eq!((page, frame.pan), (0, Pan::End));
    assert_eq!(
        (placement.x, placement.y),
        (placement.max_x(), placement.max_y())
    );
    assert_eq!(screen.displayed_page(), Some(0));

    // Back to the whole page: a turn changes page again.
    assert!(screen.reframe(view, Frame::FIT));
    let (_, placement, _) = present_framed(&mut screen);
    assert!(!placement.pans());
    screen.action(Action::Next).unwrap();
    assert_eq!(present_framed(&mut screen).0, 1);
    screen.leave().unwrap();
    close(&mut screen);
    screen.shutdown().unwrap();

    // The position saved is the page, whatever the window.
    let mut reopened = fixture.screen_with(view);
    let (page, _, _) = present_framed(&mut reopened);
    assert_eq!(page, 1);
    reopened.leave().unwrap();
    close(&mut reopened);
}

#[test]
fn reframing_respects_the_modal_barrier_and_suspension() {
    let fixture = Fixture::new();
    let view = Viewport::fixed(&geometry()).unwrap();
    let mut screen = fixture.screen_with(view);
    present_framed(&mut screen);
    let rtl = Frame {
        direction: crate::reader_engine::fixed::ReadingDirection::RightToLeft,
        zoom: 1,
        ..Frame::FIT
    };
    screen.set_covered(true);
    assert!(screen.reframe(view.with_inverted_pages(true), rtl));
    for _ in 0..10 {
        screen
            .tick_with(Duration::ZERO, |_, _| panic!("presented under a panel"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    screen.set_covered(false);
    let (page, placement, frame) = present_framed(&mut screen);
    assert_eq!((page, frame), (0, rtl));
    assert_eq!(
        placement.x,
        placement.max_x(),
        "right to left starts at the right"
    );
    assert!(screen.view().inverts_pages());
    screen.suspend();
    assert!(!screen.reframe(view, Frame::FIT), "paused while suspended");
    assert_eq!(screen.frame(), rtl);
    screen.resume();
    screen.leave().unwrap();
    close(&mut screen);
}

#[test]
fn a_clean_close_reports_the_saved_page_for_the_library() {
    let fixture = Fixture::new();
    // Identities are offered for reuse only once the file's stamp has settled.
    std::thread::sleep(Duration::from_millis(3_200));
    let mut screen = fixture.screen();
    first_page(&mut screen);
    screen.action(Action::Next).unwrap();
    assert_eq!(present_next(&mut screen), 1);
    assert_eq!(
        screen.reading_record(),
        None,
        "nothing until the book is closed"
    );
    screen.leave().unwrap();
    close(&mut screen);
    let record = screen.reading_record().expect("record after a clean close");
    assert_eq!(record.progress, Some((1, 3)));
    assert_eq!(
        record.identity.identity.len,
        fs::metadata(fixture.root.join("books/book.cbz"))
            .unwrap()
            .len()
    );
    screen.shutdown().unwrap();

    // Closing before any page was confirmed reports nothing.
    let mut early = fixture.screen();
    early.leave().unwrap();
    close(&mut early);
    assert_eq!(early.reading_record(), None);
}

#[test]
fn links_of_the_displayed_page_are_offered_where_the_page_is_drawn() {
    let files = TempDocumentDir::new("reader-display-links");
    let root = files.0.join("reader");
    fs::create_dir_all(root.join("books")).unwrap();
    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let package = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="id">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">links</dc:identifier><dc:title>Links</dc:title><dc:language>en</dc:language></metadata>
<manifest><item id="a" href="a.xhtml" media-type="application/xhtml+xml"/><item id="b" href="b.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="a"/><itemref idref="b"/></spine>
</package>"#;
    let a = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>A</title></head><body><p><a href="b.xhtml">GO</a></p></body></html>"#;
    let b = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>B</title></head><body><p>End.</p></body></html>"#;
    let epub = stored_zip(&[
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container),
        ("content.opf", package),
        ("a.xhtml", a),
        ("b.xhtml", b),
    ]);
    fs::write(root.join("books/book.epub"), epub).unwrap();
    let view = Viewport::immersive(&geometry(), Margins::Default).unwrap();
    let (width, height) = view.render_box();
    let paths = ReaderPaths::new(&root, &[]).unwrap();
    let mut mode = ReaderMode::start(paths, SavePolicy::default()).unwrap();
    let layout = PageLayout {
        width: width as f32,
        height: height as f32,
        em: 12.0,
        style: crate::reader_engine::typography::TextStyle::BOOK,
    };
    mode.enter(Path::new("book.epub"), layout).unwrap();
    let mut screen = ReaderScreen::new(mode, view);
    assert!(screen.links().is_empty(), "nothing displayed yet");
    assert_eq!(present_next(&mut screen), 0);

    let links = screen.links().to_vec();
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0].page, 1);
    let (side, top) = (view.footer().x, 4);
    let area = Rect::new(side, top, width, height);
    assert!(
        links[0].rect.x >= area.x
            && links[0].rect.y >= area.y
            && links[0].rect.right() <= area.right()
            && links[0].rect.bottom() <= area.bottom(),
        "on the panel, inside the page area: {links:?} {area:?}"
    );

    // While the next page renders the old one is still shown, and so are its links.
    assert!(screen.go_to(1, true));
    assert_eq!(screen.links(), links.as_slice());
    assert_eq!(present_next(&mut screen), 1);
    assert!(screen.links().is_empty(), "the second page has none");
    assert!(screen.go_to(0, false));
    assert_eq!(present_next(&mut screen), 0);
    assert_eq!(screen.links().len(), 1);
    screen.suspend();
    assert!(
        screen.links().is_empty(),
        "nothing is visible while suspended"
    );
    screen.leave().unwrap();
    close(&mut screen);
}

/// FT.4D.2b: a Roku key and a Kindle tap reach the same reader target, turn the same page
/// through the same `ReaderScreen` (and so save the same position) for EPUB, PDF and CBZ, and
/// right-to-left (manga) books mirror LEFT/RIGHT while REWIND/FAST FORWARD keep reading order.
/// The presented page encodes for the TV through the existing publication path.
#[cfg(feature = "experimental_roku_cast")]
#[test]
fn remote_keys_and_local_taps_share_one_navigation_path_in_every_format() {
    use crate::cast::image::{encode_page, Gray};
    use crate::cast::protocol::MAX_BODY;
    use crate::cast::remote::{action_for, resolve, Direction, Navigation, RemoteKey, Surface};
    use crate::reader_engine::app::preferences::ReadingPreferences;
    use crate::reader_engine::app::reader_ui::{
        ReaderUi, ReadingStatus, Target, UiEvent, ViewStatus,
    };
    use crate::reader_engine::fixed::ReadingDirection;
    use crate::reader_engine::tests::pdf_from;
    use crate::ui_gfx::UiPoint;

    let mut paragraphs = String::new();
    for index in 0..60 {
        paragraphs.push_str(&format!(
            "<p>Passage {index}: a quiet valley with streams.</p>"
        ));
    }
    let html = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>T</title></head><body>{paragraphs}</body></html>"#
    );
    let epub = stored_zip(&[
        ("mimetype", b"application/epub+zip"),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="c.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
            "c.opf",
            br#"<?xml version="1.0" encoding="UTF-8"?><package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">cast</dc:identifier><dc:title>Cast</dc:title><dc:language>en</dc:language></metadata><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#,
        ),
        ("c.xhtml", html.as_bytes()),
    ]);
    let page = |n: usize| {
        let content = format!("0 g {} 10 20 20 re f", 10 + n * 30);
        [
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 160] /Contents {} 0 R >>",
                6 + n
            ),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ]
    };
    let [p0, c0] = page(0);
    let [p1, c1] = page(1);
    let [p2, c2] = page(2);
    let pdf = pdf_from(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
        p0,
        p1,
        p2,
        c0,
        c1,
        c2,
    ]);
    let cbz = stored_zip(&[
        ("001.pgm", b"P5\n2 2\n255\n\x00\xff\x80\x40"),
        ("002.pgm", b"P5\n2 2\n255\n\xff\xff\xff\xff"),
        ("003.pgm", b"P5\n2 2\n255\n\x00\x00\x00\x00"),
    ]);
    let files = TempDocumentDir::new("reader-cast-nav");
    let root = files.0.join("reader");
    fs::create_dir_all(root.join("books")).unwrap();
    let books = [
        ("book.epub", epub, ReadingDirection::LeftToRight, false),
        ("book.pdf", pdf, ReadingDirection::LeftToRight, true),
        ("book.cbz", cbz, ReadingDirection::LeftToRight, true),
        // Distinct bytes: positions are keyed by content identity, not by file name.
        (
            "manga.cbz",
            stored_zip(&[
                ("a.pgm", b"P5\n2 2\n255\n\x10\x20\x30\x40"),
                ("b.pgm", b"P5\n2 2\n255\n\x50\x60\x70\x80"),
                ("c.pgm", b"P5\n2 2\n255\n\x90\xa0\xb0\xc0"),
            ]),
            ReadingDirection::RightToLeft,
            true,
        ),
    ];
    for (name, bytes, _, _) in &books {
        fs::write(root.join("books").join(name), bytes).unwrap();
    }
    // Identities (and so reading records) settle once the files' stamps are old enough.
    std::thread::sleep(Duration::from_millis(3_200));

    let geo = geometry();
    for (name, _, direction, fixed) in books {
        let paths = ReaderPaths::new(&root, &[]).unwrap();
        let mut mode = ReaderMode::start(paths, SavePolicy::default()).unwrap();
        let view = Viewport::new(&geo).unwrap();
        let (width, height) = view.render_box();
        let layout = PageLayout {
            width: width as f32,
            height: height as f32,
            em: 12.0,
            style: crate::reader_engine::typography::TextStyle::BOOK,
        };
        mode.enter(Path::new(name), layout).unwrap();
        let mut screen = ReaderScreen::new(mode, view);
        if fixed {
            // As the reader loop does for fixed layouts: the frame is set before the first page.
            screen.reframe(
                view,
                Frame {
                    direction,
                    ..screen.frame()
                },
            );
        }
        let mut published = Vec::new();
        let mut present = |screen: &mut ReaderScreen| -> (u32, u32) {
            let mut shown = None;
            spin(|| {
                screen
                    .tick_with(Duration::ZERO, |pixels, info| {
                        // What publish_page hands the TV: the rendered page, encoded on the worker.
                        let stride = pixels.pixels.len() / pixels.height as usize;
                        let gray = Gray {
                            width: pixels.width,
                            height: pixels.height,
                            stride,
                            pixels: &pixels.pixels,
                        };
                        let (_, _, png) = encode_page(&gray, 1920, 1080, MAX_BODY).unwrap();
                        assert!(png.starts_with(b"\x89PNG"));
                        published.push(pixels.page);
                        shown = Some((pixels.page, info.total));
                        Presentation::Presented
                    })
                    .unwrap();
                shown.is_some()
            });
            shown.unwrap()
        };
        let (first, total) = present(&mut screen);
        assert_eq!(first, 0, "{name}");
        assert!(total >= 3, "{name}: {total} pages");

        let rtl = direction.is_rtl();
        let remote_direction = if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        };
        let surface = Surface::Reader {
            direction: remote_direction,
            controls_open: false,
        };
        let mut ui = ReaderUi::new(geo, ReadingPreferences::default());
        let status = |page: u32| ReadingStatus {
            page,
            total,
            title: name,
            contents: &[],
            return_to: None,
            view: fixed.then_some(ViewStatus {
                frame: Frame {
                    direction,
                    ..Frame::FIT
                },
                invert: None,
            }),
            links: &[],
        };
        let remote = |key| match resolve(action_for(key, remote_direction), surface) {
            Ok(Navigation::Reader(target)) => target,
            other => panic!("{name}: {key:?} -> {other:?}"),
        };
        let right_edge = UiPoint::new(geo.xres - 2, geo.yres / 2);
        let left_edge = UiPoint::new(1, geo.yres / 2);
        // The same physical side means the same thing on the Kindle and on the remote.
        assert_eq!(
            ui.hit(right_edge, &status(0)),
            Some(remote(RemoteKey::Right)),
            "{name}"
        );
        assert_eq!(
            ui.hit(left_edge, &status(0)),
            Some(remote(RemoteKey::Left)),
            "{name}"
        );
        let forward = if rtl {
            RemoteKey::Left
        } else {
            RemoteKey::Right
        };
        assert_eq!(remote(forward), Target::TurnNext, "{name}");
        assert_eq!(remote(RemoteKey::FastForward), Target::TurnNext, "{name}");
        assert_eq!(remote(RemoteKey::Rewind), Target::TurnPrevious, "{name}");

        let back_point = if rtl { right_edge } else { left_edge };
        let back = ui.hit(back_point, &status(1)).unwrap();
        let mut turn = |screen: &mut ReaderScreen, target: Target, page: u32| {
            let UiEvent::Turn(action) = ui.activate(target, UiPoint::new(0, 0), &status(page))
            else {
                panic!("{name}: {target:?} is not a turn");
            };
            screen.action(action).unwrap();
        };
        // Remote forward, then a local tap back, then remote forward twice: one shared state.
        turn(&mut screen, remote(forward), 0);
        assert_eq!(present(&mut screen).0, 1, "{name}: remote turn");
        turn(&mut screen, back, 1);
        assert_eq!(present(&mut screen).0, 0, "{name}: local turn");
        turn(&mut screen, remote(RemoteKey::FastForward), 0);
        assert_eq!(present(&mut screen).0, 1, "{name}");
        turn(&mut screen, remote(RemoteKey::FastForward), 1);
        assert_eq!(present(&mut screen).0, 2, "{name}");
        assert_eq!(
            published,
            [0, 1, 0, 1, 2],
            "{name}: every presented page went out"
        );

        screen.leave().unwrap();
        close(&mut screen);
        let record = screen.reading_record().expect("record after a clean close");
        assert_eq!(
            record.progress,
            Some((2, total)),
            "{name}: the position the remote set"
        );
        screen.shutdown().unwrap();
    }
}
