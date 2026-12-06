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
            pixels: vec![0, 102, 204, 255],
        }),
    }
}

fn center(rect: Rect) -> UiPoint {
    UiPoint {
        x: rect.x + rect.w / 2,
        y: rect.y + rect.h / 2,
    }
}

fn names(list: &BookList) -> Vec<String> {
    list.view
        .iter()
        .map(|index| list.books[*index].title.clone())
        .collect()
}

fn answer(list: &mut BookList, request: Request, title: &str) -> bool {
    list.apply_preview(Response {
        request,
        preview: Some(test_preview(title)),
    })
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
    let point = center(layout.slot(0));
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::Open(0)));
    assert_eq!(
        list.navigate(LibraryAction::Next, &fixture.paths),
        Redraw::Full
    );
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::Open(6)));
    assert_eq!(list.hit(&geo, center(layout.slot(2))), None);
    assert_eq!(
        list.navigate(LibraryAction::Next, &fixture.paths),
        Redraw::None,
        "last page"
    );
    for index in 1..8 {
        fs::remove_file(fixture.paths.books().join(format!("{index}.pdf"))).unwrap();
    }
    list.refresh(&fixture.paths);
    assert_eq!(list.page, 0);
    assert_eq!(list.hit(&geo, point), Some(LibraryAction::Open(0)));
}

#[test]
fn filters_sorts_and_natural_title_order() {
    let fixture = Fixture::new();
    for name in [
        "Vol 10.cbz",
        "vol 2.cbz",
        "Atlas.pdf",
        "Zebra.epub",
        "Vol 1.cbz",
    ] {
        fixture.add(name);
    }
    let mut list = BookList::new(&fixture.paths);
    assert_eq!(
        names(&list),
        [
            "Atlas.pdf",
            "Vol 1.cbz",
            "vol 2.cbz",
            "Vol 10.cbz",
            "Zebra.epub"
        ]
    );
    let geo = geometry();
    let layout = Layout::new(&geo).unwrap();
    let cbz = list.hit(&geo, center(layout.filter_slot(3)));
    assert_eq!(cbz, Some(LibraryAction::Filter(Some(Format::Cbz))));
    assert_eq!(list.navigate(cbz.unwrap(), &fixture.paths), Redraw::Partial);
    assert_eq!(names(&list), ["Vol 1.cbz", "vol 2.cbz", "Vol 10.cbz"]);
    list.navigate(LibraryAction::Filter(Some(Format::Epub)), &fixture.paths);
    assert_eq!(names(&list), ["Zebra.epub"]);
    list.navigate(LibraryAction::Filter(None), &fixture.paths);
    assert_eq!(list.view.len(), 5);

    // "Recently added": newest status-change time first.
    for (index, book) in list.books.iter_mut().enumerate() {
        book.added = index as i64;
    }
    assert_eq!(
        list.hit(&geo, center(layout.filter_slot(4))),
        Some(LibraryAction::CycleSort)
    );
    list.navigate(LibraryAction::CycleSort, &fixture.paths);
    assert_eq!(list.sort, Sort::Recent);
    assert_eq!(names(&list)[0], "Atlas.pdf", "unread books follow by title");
    list.navigate(LibraryAction::CycleSort, &fixture.paths);
    assert_eq!(list.sort, Sort::Added);
    assert_eq!(names(&list)[0], list.books[4].title);
    list.navigate(LibraryAction::CycleSort, &fixture.paths);
    assert_eq!(list.sort, Sort::Title);
    assert_eq!(natural_cmp("a01", "a1"), Ordering::Equal);
    assert_eq!(natural_cmp("b", "A"), Ordering::Greater);
}

#[cfg(unix)]
#[test]
fn reading_activity_drives_continue_progress_and_recent_order() {
    use crate::reader_engine::{DocumentIdentity, KnownIdentity};
    let fixture = Fixture::new();
    for name in ["a.epub", "b.pdf", "c.cbz"] {
        fixture.add(name);
    }
    let read = |name: &str, content: u8, page: Option<u32>, at: u64| {
        let metadata = fs::symlink_metadata(fixture.paths.books().join(name)).unwrap();
        let known = KnownIdentity {
            stamp: FileIdentity::from_metadata(&metadata).stamp().unwrap(),
            identity: DocumentIdentity {
                sha256: [content; 32],
                len: 7,
            },
        };
        activity::record(
            &fixture.paths,
            known,
            Path::new(name),
            page.map(|page| Progress { page, total: 10 }),
            at,
        )
        .unwrap();
    };
    let mut list = BookList::new(&fixture.paths);
    assert_eq!(list.continue_index(), None, "no history, no card");
    assert_eq!(list.rows(), SLOTS);
    read("b.pdf", 2, Some(4), 100);
    read("c.cbz", 3, None, 200);
    list.refresh(&fixture.paths);
    assert_eq!(list.continue_index(), Some(2), "most recently read");
    assert_eq!(list.rows(), SLOTS - 1);
    let b = list.book(1).unwrap().reading.unwrap();
    assert_eq!(b.progress.unwrap().percent(), 50);
    assert_eq!(
        list.book(2).unwrap().reading.unwrap().progress,
        None,
        "unknown stays unknown"
    );
    assert_eq!(list.book(0).unwrap().reading, None);

    let geo = geometry();
    let layout = Layout::new(&geo).unwrap();
    assert_eq!(
        list.hit(&geo, center(layout.slot(0))),
        Some(LibraryAction::Open(2))
    );
    assert_eq!(
        list.hit(&geo, center(layout.slot(1))),
        Some(LibraryAction::Open(0))
    );
    // The card's cover is fetched first.
    assert_eq!(list.next_preview().unwrap().name, PathBuf::from("c.cbz"));
    list.navigate(LibraryAction::CycleSort, &fixture.paths);
    assert_eq!(names(&list), ["c.cbz", "b.pdf", "a.epub"]);
    let mut fb = vec![0x5a; geo.smem_len as usize];
    list.paint(&mut fb, &geo).unwrap();

    // A rewritten file is a different file: its old progress is not shown.
    fs::write(fixture.paths.books().join("b.pdf"), b"rewritten").unwrap();
    list.refresh(&fixture.paths);
    assert_eq!(list.book(1).unwrap().reading, None);
}

#[test]
fn search_matches_file_names_and_known_titles_through_the_keyboard() {
    let fixture = Fixture::new();
    for name in ["dune.epub", "notes.pdf", "x123.cbz"] {
        fixture.add(name);
    }
    let mut list = BookList::new(&fixture.paths);
    let geo = geometry();
    let layout = Layout::new(&geo).unwrap();
    assert_eq!(
        list.hit(&geo, center(layout.top[1])),
        Some(LibraryAction::Search)
    );
    assert_eq!(
        list.navigate(LibraryAction::Search, &fixture.paths),
        Redraw::Full
    );
    assert_eq!(list.rows(), SEARCH_ROWS);
    let keyboard = KeyboardLayout::docked(&geo, false);
    let key = |ch: char| {
        keyboard
            .keys
            .iter()
            .find(|(key, _)| *key == EditorKey::Char(ch))
            .map(|(_, rect)| center(*rect))
            .unwrap()
    };
    for ch in "dun".chars() {
        let action = list.hit(&geo, key(ch)).unwrap();
        assert_eq!(list.navigate(action, &fixture.paths), Redraw::Partial);
    }
    assert_eq!(names(&list), ["dune.epub"]);
    assert_eq!(
        list.hit(&geo, center(layout.search_slot(0))),
        Some(LibraryAction::Open(0))
    );
    list.navigate(LibraryAction::Key(EditorKey::Submit), &fixture.paths);
    assert!(list.search.is_none());
    assert_eq!(list.query, "dun");
    assert_eq!(names(&list), ["dune.epub"]);
    assert!(!list.shows_card());
    assert_eq!(
        list.hit(&geo, center(layout.filter_slot(5))),
        Some(LibraryAction::ClearSearch)
    );

    // Titles known from previews (or the preview cache) are searched too.
    list.navigate(LibraryAction::Search, &fixture.paths);
    list.navigate(LibraryAction::Key(EditorKey::Cancel), &fixture.paths);
    assert!(list.query.is_empty() && list.view.len() == 3);
    list.navigate(LibraryAction::Search, &fixture.paths);
    for ch in "arrakis".chars() {
        list.navigate(LibraryAction::Key(EditorKey::Char(ch)), &fixture.paths);
    }
    assert!(list.view.is_empty());
    // Covers of visible books come first (none visible); then cached text lookups.
    let lookup = list.next_preview().unwrap();
    assert!(lookup.text_only);
    assert!(list.next_preview().is_none(), "one request at a time");
    let name = lookup.name.clone();
    let changed = list.apply_preview(Response {
        request: lookup,
        preview: Some(Preview {
            title: Some("Arrakis Chronicles".into()),
            author: None,
            thumbnail: None,
        }),
    });
    let expected = name.to_string_lossy().into_owned();
    assert!(changed);
    assert_eq!(names(&list), [expected]);
    let mut fb = vec![0x5a; geo.smem_len as usize];
    list.paint(&mut fb, &geo).unwrap();
}

#[test]
fn previews_attach_by_file_name_whatever_the_order_and_refresh_rejects_old_results() {
    let fixture = Fixture::new();
    for index in 0..8 {
        fixture.add(&format!("{index}.pdf"));
    }
    let mut list = BookList::new(&fixture.paths);
    let first = list.next_preview().unwrap();
    assert_eq!(first.name, PathBuf::from("0.pdf"));
    // While 0.pdf renders the user changes the order: the result still belongs to 0.pdf.
    list.navigate(LibraryAction::CycleSort, &fixture.paths);
    list.navigate(LibraryAction::Next, &fixture.paths);
    assert!(
        !answer(&mut list, first, "Zero"),
        "0.pdf is not on screen any more"
    );
    assert_eq!(list.display_title(0).as_deref(), Some("Zero"));
    assert_eq!(list.display_title(6).as_deref(), Some("6"));
    let next = list.next_preview().unwrap();
    assert_eq!(next.name, PathBuf::from("6.pdf"));
    assert!(answer(&mut list, next, "Six"));
    assert_eq!(list.next_preview().unwrap().name, PathBuf::from("7.pdf"));

    // A refresh (a file may have been replaced) rejects anything still in flight.
    let old = Request {
        generation: list.generation,
        name: "7.pdf".into(),
        text_only: false,
    };
    list.refresh(&fixture.paths);
    assert!(!answer(&mut list, old, "obsolete"));
    assert_eq!(list.display_title(7).as_deref(), Some("7"));
    assert_eq!(list.book(0).unwrap().title, "0.pdf");
    // Preview memory is bounded.
    for index in 0..8 {
        let request = Request {
            generation: list.generation,
            name: format!("{index}.pdf").into(),
            text_only: false,
        };
        answer(&mut list, request, "t");
    }
    assert!(list.previews.len() <= PREVIEW_MEMORY);
}

#[test]
fn empty_and_unavailable_states_are_explicit() {
    let fixture = Fixture::new();
    let mut list = BookList::new(&fixture.paths);
    assert!(list.view.is_empty());
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    list.paint(&mut fb, &geo).unwrap();
    fixture.add("gone.epub");
    list.refresh(&fixture.paths);
    assert!(list.available(0, &fixture.paths));
    fs::remove_file(fixture.paths.books().join("gone.epub")).unwrap();
    assert!(!list.available(0, &fixture.paths));
    assert!(!list.available(9, &fixture.paths));
    // A preview that failed is remembered as unreadable, not retried on every paint.
    fixture.add("bad.pdf");
    list.refresh(&fixture.paths);
    let request = list.next_preview().unwrap();
    list.apply_preview(Response {
        request,
        preview: None,
    });
    assert_eq!(list.preview(0), Some(&None));
    assert!(list.next_preview().is_none());
    list.paint(&mut fb, &geo).unwrap();
}

#[test]
fn thumbnail_composition_scales_to_the_cover_without_touching_padding() {
    let geo = geometry();
    let mut fb = vec![0x5a; geo.smem_len as usize];
    let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
    let rect = Rect::new(10, 10, 10, 10);
    let thumb = test_preview("title").thumbnail.unwrap();
    paint_thumbnail(&mut canvas, rect, &thumb, false);
    let at = |fb: &[u8], x: u32, y: u32| {
        fb[((geo.yoffset + y) * geo.line_length + geo.xoffset + x) as usize]
    };
    assert_eq!(
        [
            at(&fb, 10, 10),
            at(&fb, 19, 10),
            at(&fb, 10, 19),
            at(&fb, 19, 19)
        ],
        [0, 102, 204, 255]
    );
    assert_eq!(at(&fb, 9, 10), 0x5a);
    assert_eq!(at(&fb, 20, 10), 0x5a);

    let mut inverted = vec![0x5a; geo.smem_len as usize];
    let mut canvas = Canvas::new(&mut inverted, &geo).unwrap();
    paint_thumbnail(&mut canvas, rect, &thumb, true);
    assert_eq!(at(&inverted, 10, 10), 255);
    assert_eq!(at(&inverted, 19, 19), 0);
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
    let row = layout.slot(0);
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
        y: layout.slot(1).y + 20,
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
        y: layout.top[2].y,
    };
    assert_eq!(
        list.gesture(&geo, Gesture::Swipe { start: header, end }),
        None
    );
    list.navigate(LibraryAction::Search, &fixture.paths);
    assert_eq!(
        list.gesture(&geo, next),
        None,
        "no paging under the keyboard"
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
    assert_eq!(
        list.hit(&geo, center(layout.top[2])),
        Some(LibraryAction::ReadingSettings)
    );
    list.navigate(LibraryAction::ReadingSettings, &fixture.paths);
    assert!(list.next_preview().is_none());
    let controls = SettingsLayout::new(&geo).unwrap().controls();
    for (rect, action, _) in &controls {
        let point = center(*rect);
        assert_eq!(
            list.hit(&geo, point),
            Some(LibraryAction::Settings(*action))
        );
        assert_eq!(
            list.gesture(
                &geo,
                Gesture::Tap {
                    start: point,
                    end: point
                }
            ),
            Some(LibraryAction::Settings(*action))
        );
    }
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
