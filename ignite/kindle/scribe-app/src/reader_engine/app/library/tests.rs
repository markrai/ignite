use super::*;
use crate::reader_engine::tests::TempDocumentDir;

fn geometry() -> FbGeometry {
    FbGeometry {
        xres: 1860,
        yres: 2480,
        xres_virtual: 1864,
        yres_virtual: 2481,
        xoffset: 2,
        yoffset: 1,
        bits_per_pixel: 8,
        line_length: 1872,
        smem_len: 1872 * 2481,
    }
}

struct Fixture {
    _files: TempDocumentDir,
    paths: ReaderPaths,
}

impl Fixture {
    fn new() -> Self {
        let files = TempDocumentDir::new("reader-library");
        let root = files.0.join("reader");
        fs::create_dir_all(root.join("books")).unwrap();
        let paths = ReaderPaths::new(&root, &[]).unwrap();
        Self {
            _files: files,
            paths,
        }
    }

    fn add(&self, name: &str) {
        fs::write(self.paths.books().join(name), b"fixture").unwrap();
    }
}

#[test]
fn discover_supported_regular_files_without_opening_them() {
    let fixture = Fixture::new();
    for name in ["z.PDF", "a.epub", "b.CbZ", "ignored.txt"] {
        fixture.add(name);
    }
    fs::create_dir(fixture.paths.books().join("folder.pdf")).unwrap();
    let books = discover(&fixture.paths).unwrap();
    assert_eq!(books.len(), 3);
    assert_eq!(books[0].name, PathBuf::from("a.epub"));
    assert_eq!(books[0].format, Format::Epub);
    assert_eq!(books[1].format, Format::Cbz);
    assert_eq!(books[2].format, Format::Pdf);
    assert!(!fixture.paths.positions().exists());
}

#[cfg(unix)]
#[test]
fn discovery_does_not_follow_symlinked_books() {
    let fixture = Fixture::new();
    fixture.add("book.pdf");
    std::os::unix::fs::symlink(
        fixture.paths.books().join("book.pdf"),
        fixture.paths.books().join("alias.pdf"),
    )
    .unwrap();
    assert_eq!(discover(&fixture.paths).unwrap().len(), 1);
}

#[test]
fn over_limit_fails_instead_of_silently_truncating() {
    let fixture = Fixture::new();
    for index in 0..=MAX_BOOKS {
        fixture.add(&format!("{index}.pdf"));
    }
    assert!(discover(&fixture.paths).is_err());
    let list = BookList::new(&fixture.paths);
    assert!(list.books.is_empty());
    assert!(list.message.is_some());
}

#[test]
fn visible_rows_map_to_exact_entries_and_refresh_clamps_page() {
    let fixture = Fixture::new();
    for index in 0..8 {
        fixture.add(&format!("{index}.pdf"));
    }
    let mut list = BookList::new(&fixture.paths);
    let geo = geometry();
    let layout = Layout::new(&geo).unwrap();
    let row = layout.row(0);
    let point = UiPoint { x: row.x, y: row.y };
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::Open(0)));
    list.navigate(LibraryAction::Next, &fixture.paths);
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::Open(6)));
    let empty = layout.row(2);
    assert_eq!(
        list.hit(
            &geo,
            UiPoint {
                x: empty.x,
                y: empty.y,
            },
        ),
        None
    );
    for index in 1..8 {
        fs::remove_file(fixture.paths.books().join(format!("{index}.pdf"))).unwrap();
    }
    list.refresh(&fixture.paths);
    assert_eq!(list.page, 0);
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::Open(0)));
}

#[test]
fn painting_never_touches_offscreen_pixels() {
    let fixture = Fixture::new();
    fixture.add("book.pdf");
    let list = BookList::new(&fixture.paths);
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    list.paint(&mut fb, &geo).unwrap();
    assert!(fb[..geo.line_length as usize].iter().all(|b| *b == 0x5a));
    for row in 1..=geo.yres as usize {
        let offset = row * geo.line_length as usize;
        assert_eq!(&fb[offset..offset + 2], &[0x5a; 2]);
        assert_eq!(&fb[offset + 1862..offset + 1872], &[0x5a; 10]);
    }
}

#[test]
fn home_books_control_is_opt_in_and_does_not_overlap_search() {
    use crate::home::{HomeHit, HomeLayout, HomeState};
    let geo = geometry();
    let mut state = HomeState::selecting(0, 1);
    assert!(HomeLayout::new(&geo, &state, 1).books_button.is_none());
    state.books = true;
    state.sync = true;
    let layout = HomeLayout::new(&geo, &state, 1);
    let button = layout.books_button.unwrap();
    assert!(!button.intersects(&layout.search));
    assert!(!button.intersects(&layout.sync_button));
    let point = UiPoint {
        x: button.x,
        y: button.y,
    };
    assert_eq!(layout.hit(point, &state, 1), Some(HomeHit::Books));
}

fn test_preview(title: &str) -> Preview {
    Preview {
        title: Some(title.into()),
        author: Some("An Author".into()),
        thumbnail: Some(Thumbnail {
            width: 2,
            height: 2,
            pixels: vec![0, 100, 200, 255],
        }),
    }
}

#[test]
fn only_visible_entries_are_scheduled_and_old_page_results_are_rejected() {
    let fixture = Fixture::new();
    for index in 0..8 {
        fixture.add(&format!("{index}.pdf"));
    }
    let mut list = BookList::new(&fixture.paths);
    let old = list.next_preview().unwrap();
    assert_eq!(old.index, 0);
    list.navigate(LibraryAction::Next, &fixture.paths);
    assert!(!list.apply_preview(Response {
        request: old,
        preview: Some(test_preview("stale")),
    }));
    let current = list.next_preview().unwrap();
    assert_eq!(current.index, 6);
    assert!(list.apply_preview(Response {
        request: current,
        preview: Some(test_preview("current")),
    }));
    assert_eq!(
        list.previews[0].as_ref().unwrap().title.as_deref(),
        Some("current")
    );
    assert_eq!(list.next_preview().unwrap().index, 7);
    assert!(list.next_preview().is_none());
    assert!(list.previews[1..].iter().all(Option::is_none));
}

#[test]
fn explicit_refresh_rejects_in_flight_result_and_preserves_filename_identity() {
    let fixture = Fixture::new();
    fixture.add("book.pdf");
    let mut list = BookList::new(&fixture.paths);
    let old = list.next_preview().unwrap();
    list.refresh(&fixture.paths);
    assert!(!list.apply_preview(Response {
        request: old,
        preview: Some(test_preview("obsolete")),
    }));
    let request = list.next_preview().unwrap();
    assert!(list.apply_preview(Response {
        request,
        preview: Some(test_preview("Embedded title")),
    }));
    assert_eq!(list.book(0).unwrap().name, PathBuf::from("book.pdf"));
    assert_eq!(list.book(0).unwrap().title, "book.pdf");
}

#[test]
fn thumbnail_composition_centers_gray_pixels_without_touching_padding() {
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
    let rect = Rect::new(10, 10, 10, 10);
    let thumb = test_preview("title").thumbnail.unwrap();
    paint_thumbnail(&mut canvas, rect, &thumb, false);
    let offset = ((geo.yoffset + 14) * geo.line_length + geo.xoffset + 14) as usize;
    assert_eq!(&fb[offset..offset + 2], &[0, 100]);
    let next = offset + geo.line_length as usize;
    assert_eq!(&fb[next..next + 2], &[200, 255]);
    assert_eq!(fb[offset - 1], 0x5a);

    let mut inverted = vec![0x5a; geo.smem_len as usize];
    let mut canvas = Canvas::new(&mut inverted, &geo).unwrap();
    paint_thumbnail(&mut canvas, rect, &thumb, true);
    assert_eq!(&inverted[offset..offset + 2], &[255, 155]);
    assert_eq!(&inverted[next..next + 2], &[55, 0]);
    assert_eq!(inverted[offset - 1], 0x5a);
}

#[test]
fn finger_selection_uses_exact_card_and_swipes_page_only_inside_content() {
    let fixture = Fixture::new();
    for index in 0..8 {
        fixture.add(&format!("{index}.pdf"));
    }
    let mut list = BookList::new(&fixture.paths);
    let geo = geometry();
    let layout = Layout::new(&geo).unwrap();
    let row = layout.row(0);
    let p = UiPoint {
        x: row.x + 20,
        y: row.y + 20,
    };
    assert_eq!(
        list.gesture(&geo, Gesture::Tap { start: p, end: p }),
        Some(LibraryAction::Open(0))
    );
    let second = UiPoint {
        x: p.x,
        y: layout.row(1).y + 20,
    };
    assert_eq!(
        list.gesture(
            &geo,
            Gesture::Tap {
                start: p,
                end: second
            }
        ),
        None
    );
    let start = UiPoint {
        x: geo.xres * 3 / 4,
        y: p.y,
    };
    let end = UiPoint {
        x: geo.xres / 4,
        y: p.y,
    };
    let next = Gesture::Swipe { start, end };
    let previous = Gesture::Swipe {
        start: end,
        end: start,
    };
    assert_eq!(list.gesture(&geo, previous), None);
    assert_eq!(list.gesture(&geo, next), Some(LibraryAction::Next));
    list.navigate(LibraryAction::Next, &fixture.paths);
    assert_eq!(list.gesture(&geo, next), None);
    assert_eq!(list.gesture(&geo, previous), Some(LibraryAction::Previous));
    assert_eq!(
        list.gesture(&geo, Gesture::Tap { start: p, end: p }),
        Some(LibraryAction::Open(6))
    );
    let header = UiPoint {
        x: start.x,
        y: layout.title.y,
    };
    assert_eq!(
        list.gesture(&geo, Gesture::Swipe { start: header, end }),
        None
    );
}

#[test]
fn reading_settings_draft_is_modal_and_only_apply_changes_preferences() {
    use crate::reader_engine::app::preferences::{FontSize, Margins};
    use crate::reader_engine::app::settings::{SettingsAction, SettingsLayout};
    let fixture = Fixture::new();
    fixture.add("book.epub");
    let mut list = BookList::new(&fixture.paths);
    let geo = geometry();
    let layout = Layout::new(&geo).unwrap();
    let point = UiPoint {
        x: layout.title.x + 1,
        y: layout.title.y + 1,
    };
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::ReadingSettings));
    list.navigate(LibraryAction::ReadingSettings, &fixture.paths);
    assert!(list.next_preview().is_none());
    let controls = SettingsLayout::new(&geo).unwrap().controls();
    for (rect, action, _) in &controls {
        let center = UiPoint {
            x: rect.x + rect.w / 2,
            y: rect.y + rect.h / 2,
        };
        assert_eq!(
            list.hit(&geo, center),
            Some(LibraryAction::Settings(*action))
        );
        assert_eq!(
            list.gesture(
                &geo,
                Gesture::Tap {
                    start: center,
                    end: center
                }
            ),
            Some(LibraryAction::Settings(*action))
        );
    }
    // Swipes never page the catalog under the modal.
    let a = UiPoint { x: 900, y: 1200 };
    let b = UiPoint { x: 300, y: 1200 };
    assert_eq!(
        list.gesture(&geo, Gesture::Swipe { start: a, end: b }),
        None
    );

    let set = |action| LibraryAction::Settings(action);
    list.navigate(
        set(SettingsAction::Font(FontSize::ExtraLarge)),
        &fixture.paths,
    );
    list.navigate(set(SettingsAction::Margins(Margins::Wide)), &fixture.paths);
    assert_eq!(list.preferences(), ReadingPreferences::default());
    list.navigate(set(SettingsAction::Cancel), &fixture.paths);
    assert!(list.settings.is_none());
    assert!(!fixture.paths.preferences_path().unwrap().exists());

    list.navigate(LibraryAction::ReadingSettings, &fixture.paths);
    list.navigate(set(SettingsAction::Font(FontSize::Large)), &fixture.paths);
    list.navigate(
        set(SettingsAction::Margins(Margins::Medium)),
        &fixture.paths,
    );
    list.navigate(set(SettingsAction::InvertComics(true)), &fixture.paths);
    list.navigate(set(SettingsAction::BookStyles(false)), &fixture.paths);
    list.navigate(set(SettingsAction::Apply), &fixture.paths);
    let saved = ReadingPreferences {
        font: FontSize::Large,
        margins: Margins::Medium,
        invert_comics: true,
        book_styles: false,
        ..ReadingPreferences::default()
    };
    assert_eq!(list.preferences(), saved);
    assert_eq!(BookList::new(&fixture.paths).preferences(), saved);
    assert!(list.settings.is_none());
    assert_eq!(list.book(0).unwrap().name, PathBuf::from("book.epub"));
}

#[test]
fn failed_settings_apply_keeps_active_value_and_draft() {
    use crate::reader_engine::app::preferences::FontSize;
    use crate::reader_engine::app::settings::SettingsAction;
    let fixture = Fixture::new();
    let mut list = BookList::new(&fixture.paths);
    let path = fixture.paths.preferences_path().unwrap();
    fs::create_dir(&path).unwrap();
    let set = |action| LibraryAction::Settings(action);
    list.navigate(LibraryAction::ReadingSettings, &fixture.paths);
    list.navigate(set(SettingsAction::Font(FontSize::Large)), &fixture.paths);
    list.navigate(set(SettingsAction::Apply), &fixture.paths);
    assert_eq!(list.preferences(), ReadingPreferences::default());
    assert_eq!(
        list.settings.as_ref().unwrap().draft().font,
        FontSize::Large
    );
    assert!(list.preference_error);
    assert!(path.is_dir());
    list.navigate(set(SettingsAction::Reset), &fixture.paths);
    assert_eq!(
        list.settings.as_ref().unwrap().draft(),
        ReadingPreferences::default()
    );
}

#[test]
fn reload_picks_up_settings_applied_inside_a_book_and_titles_fall_back_to_file_names() {
    let fixture = Fixture::new();
    fixture.add("Pride and Prejudice.epub");
    let mut list = BookList::new(&fixture.paths);
    assert_eq!(
        list.display_title(0).as_deref(),
        Some("Pride and Prejudice")
    );
    assert_eq!(list.display_title(1), None);
    let applied = ReadingPreferences {
        invert_comics: true,
        ..ReadingPreferences::default()
    };
    preferences::save(&fixture.paths, applied).unwrap();
    list.reload_preferences(&fixture.paths);
    assert_eq!(list.preferences(), applied);
}
