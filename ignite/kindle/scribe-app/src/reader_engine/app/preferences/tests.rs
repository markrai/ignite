use super::*;
use crate::reader_engine::tests::TempDocumentDir;

struct Fixture {
    _files: TempDocumentDir,
    paths: ReaderPaths,
}

impl Fixture {
    fn new() -> Self {
        let files = TempDocumentDir::new("reading-preferences");
        let root = files.0.join("reader");
        fs::create_dir_all(root.join("books")).unwrap();
        let paths = ReaderPaths::new(&root, &[]).unwrap();
        Self {
            _files: files,
            paths,
        }
    }
}

fn large() -> ReadingPreferences {
    ReadingPreferences {
        font: FontSize::Large,
        margins: Margins::Wide,
        ..ReadingPreferences::default()
    }
}

#[test]
fn defaults_preserve_original_layout_and_missing_file_is_read_only() {
    let fixture = Fixture::new();
    let loaded = load(&fixture.paths).unwrap();
    assert_eq!(loaded, ReadingPreferences::default());
    // Defaults keep the book's own typography; only the outer margins are Ignite's.
    assert_eq!(
        loaded.page_layout(1625, 2340),
        PageLayout {
            width: 500.0,
            height: 720.0,
            em: 12.0,
            style: TextStyle {
                managed_margins: true,
                ..TextStyle::BOOK
            },
        }
    );
    assert!(loaded.book_styles);
    assert_eq!(
        loaded
            .text_style()
            .user_css()
            .as_deref()
            .map(|css| css.starts_with("@page")),
        Some(true)
    );
    assert!(!fixture.paths.preferences_path().unwrap().exists());
    assert!(!fixture.paths.positions().exists());
}

#[test]
fn explicit_preferences_round_trip_and_reset() {
    let fixture = Fixture::new();
    for font in FontSize::ALL {
        for margins in Margins::ALL {
            let value = ReadingPreferences {
                font,
                margins,
                invert_comics: font == FontSize::Large,
                family: FontFamily::ALL[font as usize % 3],
                line_spacing: LineSpacing::ALL[margins as usize % 4],
                align: TextAlign::ALL[(font as usize + margins as usize) % 3],
                book_styles: margins != Margins::Wide,
                fit: if (font as usize).is_multiple_of(2) {
                    PageFit::Page
                } else {
                    PageFit::Width
                },
                crop: margins == Margins::Narrow,
                direction: if (margins as usize).is_multiple_of(2) {
                    ReadingDirection::LeftToRight
                } else {
                    ReadingDirection::RightToLeft
                },
            };
            save(&fixture.paths, value).unwrap();
            assert_eq!(load(&fixture.paths).unwrap(), value);
        }
    }
    save(&fixture.paths, ReadingPreferences::default()).unwrap();
    assert_eq!(load(&fixture.paths).unwrap(), ReadingPreferences::default());
    assert!(!fixture.paths.positions().exists());
}

#[test]
fn typography_applies_to_epub_only_and_layout_fills_the_text_area() {
    let prefs = ReadingPreferences {
        family: FontFamily::Sans,
        line_spacing: LineSpacing::Loose,
        align: TextAlign::Justify,
        book_styles: false,
        ..large()
    };
    assert_eq!(prefs.for_book(Path::new("Book.EPUB")), prefs);
    for name in ["book.pdf", "book.CBZ", "book.txt"] {
        assert_eq!(
            prefs.for_book(Path::new(name)),
            ReadingPreferences::default()
        );
    }
    assert!(ReadingPreferences::is_reflowable_book(Path::new("a.Epub")));
    assert!(!ReadingPreferences::is_reflowable_book(Path::new("a.pdf")));
    // A 1625 x 2470 px text area is 500 x 760 pt at 3.25 px/pt: the page fills it exactly.
    let layout = prefs.page_layout(1625, 2470);
    assert_eq!(layout.em, 16.0);
    assert!((layout.width - 500.0).abs() < 0.001);
    assert!((layout.height - 760.0).abs() < 0.001);
    assert_eq!(
        layout.style,
        TextStyle {
            font: FontFamily::Sans,
            line_spacing: LineSpacing::Loose,
            align: TextAlign::Justify,
            book_styles: false,
            managed_margins: true,
        }
    );
    let sizes = FontSize::ALL.map(|font| {
        ReadingPreferences { font, ..prefs }
            .page_layout(300, 300)
            .em
    });
    assert_eq!(sizes, [9.0, 10.0, 12.0, 14.0, 16.0, 20.0, 24.0, 30.0]);
    let margins = Margins::ALL.map(Margins::side_permille);
    assert!(margins.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn records_from_earlier_builds_keep_their_values_and_book_typography() {
    let fixture = Fixture::new();
    let path = fixture.paths.preferences_path().unwrap();
    fs::write(
        &path,
        br#"{"version":1,"preferences":{"font":"extra_large","margins":"medium","invert_comics":true}}"#,
    )
    .unwrap();
    let loaded = load(&fixture.paths).unwrap();
    assert_eq!(loaded.font, FontSize::ExtraLarge);
    assert_eq!(loaded.margins, Margins::Medium);
    assert!(loaded.invert_comics);
    assert_eq!(loaded.family, FontFamily::Book);
    assert_eq!(loaded.line_spacing, LineSpacing::Book);
    assert_eq!(loaded.align, TextAlign::Book);
    assert!(loaded.book_styles);
}

#[test]
fn malformed_unknown_and_oversized_records_are_not_rewritten_on_read() {
    let fixture = Fixture::new();
    let path = fixture.paths.preferences_path().unwrap();
    for bytes in [
        b"bad".as_slice(),
        br#"{"version":2,"preferences":{"font":"normal","margins":"default"}}"#.as_slice(),
        br#"{"version":1,"preferences":{"font":"enormous","margins":"default"}}"#.as_slice(),
        br#"{"version":1,"preferences":{"font":"normal","margins":"default","extra":1}}"#
            .as_slice(),
    ] {
        fs::write(&path, bytes).unwrap();
        assert!(load(&fixture.paths).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    let bytes = vec![b' '; MAX_BYTES as usize + 1];
    fs::write(&path, &bytes).unwrap();
    assert!(load(&fixture.paths).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn blocked_staging_preserves_committed_preferences() {
    let fixture = Fixture::new();
    save(&fixture.paths, large()).unwrap();
    let path = fixture.paths.preferences_path().unwrap();
    let pending = path.with_file_name("reading-preferences-v1.tmp");
    fs::create_dir(&pending).unwrap();
    assert!(save(&fixture.paths, ReadingPreferences::default()).is_err());
    assert_eq!(load(&fixture.paths).unwrap(), large());
    assert!(pending.is_dir());
}

#[cfg(unix)]
#[test]
fn symlink_paths_never_read_or_overwrite_external_files() {
    let fixture = Fixture::new();
    let sentinel = fixture._files.0.join("sentinel");
    fs::write(&sentinel, b"outside").unwrap();
    let path = fixture.paths.preferences_path().unwrap();
    std::os::unix::fs::symlink(&sentinel, &path).unwrap();
    assert!(load(&fixture.paths).is_err());
    assert!(save(&fixture.paths, large()).is_err());
    fs::remove_file(&path).unwrap();
    let pending = path.with_file_name("reading-preferences-v1.tmp");
    std::os::unix::fs::symlink(&sentinel, &pending).unwrap();
    assert!(save(&fixture.paths, large()).is_err());
    assert!(!path.exists());
    assert_eq!(fs::read(&sentinel).unwrap(), b"outside");
}

#[test]
fn comic_inversion_applies_to_cbz_only_and_defaults_off() {
    let prefs = ReadingPreferences {
        invert_comics: true,
        ..large()
    };
    assert!(prefs.inverts_pages(Path::new("Comic.CBZ")));
    assert_eq!(
        prefs.for_book(Path::new("comic.cbz")),
        ReadingPreferences {
            invert_comics: true,
            ..ReadingPreferences::default()
        }
    );
    for name in ["book.epub", "book.PDF", "book.txt"] {
        assert!(!prefs.inverts_pages(Path::new(name)), "{name}");
    }
    assert!(!prefs.for_book(Path::new("book.epub")).invert_comics);
    assert!(!large().inverts_pages(Path::new("comic.cbz")));
    assert!(!ReadingPreferences::default().invert_comics);
}

#[test]
fn records_written_before_comic_inversion_still_load() {
    let fixture = Fixture::new();
    let path = fixture.paths.preferences_path().unwrap();
    fs::write(
        &path,
        br#"{"version":1,"preferences":{"font":"large","margins":"wide"}}"#,
    )
    .unwrap();
    assert_eq!(load(&fixture.paths).unwrap(), large());
    let inverted = ReadingPreferences {
        invert_comics: true,
        ..large()
    };
    save(&fixture.paths, inverted).unwrap();
    assert_eq!(load(&fixture.paths).unwrap(), inverted);
}

#[test]
fn fixed_layout_framing_applies_to_pdf_and_cbz_and_older_records_keep_whole_pages() {
    let prefs = ReadingPreferences {
        fit: PageFit::Width,
        crop: true,
        direction: ReadingDirection::RightToLeft,
        invert_comics: true,
        ..large()
    };
    let comic = prefs.for_book(Path::new("manga.cbz"));
    assert_eq!(
        (comic.fit, comic.crop, comic.direction, comic.invert_comics),
        (PageFit::Width, true, ReadingDirection::RightToLeft, true)
    );
    assert_eq!(comic.font, FontSize::default(), "typography is EPUB only");
    let pdf = prefs.for_book(Path::new("paper.PDF"));
    assert_eq!(
        (pdf.fit, pdf.crop, pdf.invert_comics),
        (PageFit::Width, true, false)
    );
    let epub = prefs.for_book(Path::new("novel.epub"));
    assert_eq!(
        (epub.fit, epub.crop, epub.direction),
        (PageFit::Page, false, ReadingDirection::LeftToRight)
    );
    let frame = comic.frame();
    assert_eq!(
        (frame.fit, frame.crop, frame.direction, frame.zoom),
        (PageFit::Width, true, ReadingDirection::RightToLeft, 0),
        "zoom always starts at the fitted size"
    );
    assert!(ReadingPreferences::default().frame().is_plain());
    assert!(ReadingPreferences::is_comic_book(Path::new("A.Cbz")));
    assert!(!ReadingPreferences::is_comic_book(Path::new("a.pdf")));

    let fixture = Fixture::new();
    let path = fixture.paths.preferences_path().unwrap();
    fs::write(
        &path,
        br#"{"version":1,"preferences":{"font":"large","margins":"wide","invert_comics":true}}"#,
    )
    .unwrap();
    let loaded = load(&fixture.paths).unwrap();
    assert_eq!(
        (loaded.fit, loaded.crop, loaded.direction),
        (PageFit::Page, false, ReadingDirection::LeftToRight)
    );
    save(&fixture.paths, prefs).unwrap();
    assert_eq!(load(&fixture.paths).unwrap(), prefs);
}
