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
        invert_comics: false,
    }
}

#[test]
fn defaults_preserve_original_layout_and_missing_file_is_read_only() {
    let fixture = Fixture::new();
    let loaded = load(&fixture.paths).unwrap();
    assert_eq!(loaded, ReadingPreferences::default());
    assert_eq!(
        loaded.layout(),
        PageLayout {
            width: 550.0,
            height: 720.0,
            em: 12.0,
        }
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
fn typography_applies_to_epub_only_and_margin_preserves_layout_aspect() {
    let prefs = large();
    assert_eq!(prefs.for_book(Path::new("Book.EPUB")), prefs);
    for name in ["book.pdf", "book.CBZ", "book.txt"] {
        assert_eq!(
            prefs.for_book(Path::new(name)),
            ReadingPreferences::default()
        );
    }
    let layout = prefs.layout();
    assert_eq!(layout.em, 16.0);
    assert!((layout.width - 462.0).abs() < 0.001);
    assert!((layout.height - 604.8).abs() < 0.001);
    let sizes = FontSize::ALL.map(|font| ReadingPreferences { font, ..prefs }.layout().em);
    assert_eq!(sizes, [10.0, 12.0, 16.0, 20.0]);
}

#[test]
fn malformed_unknown_and_oversized_records_are_not_rewritten_on_read() {
    let fixture = Fixture::new();
    let path = fixture.paths.preferences_path().unwrap();
    for bytes in [
        b"bad".as_slice(),
        br#"{"version":2,"preferences":{"font":"normal","margins":"default"}}"#.as_slice(),
        br#"{"version":1,"preferences":{"font":"huge","margins":"default"}}"#.as_slice(),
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
