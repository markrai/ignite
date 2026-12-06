use super::*;
use crate::reader_engine::tests::{rectangle_pdf, stored_zip, TempDocumentDir};
use std::time::{Duration, Instant};

struct Fixture {
    _files: TempDocumentDir,
    paths: ReaderPaths,
}

impl Fixture {
    fn new() -> Self {
        let files = TempDocumentDir::new("book-preview");
        let root = files.0.join("reader");
        fs::create_dir_all(root.join("books")).unwrap();
        let paths = ReaderPaths::new(&root, &[]).unwrap();
        Self {
            _files: files,
            paths,
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.paths.book(Path::new(name)).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }
}

fn sample() -> Preview {
    Preview {
        title: Some("Book".into()),
        author: Some("Author".into()),
        thumbnail: Some(Thumbnail {
            width: 2,
            height: 2,
            pixels: vec![0, 85, 170, 255],
        }),
    }
}

fn epub() -> Vec<u8> {
    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="id">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
<dc:identifier id="id">urn:ignite:test</dc:identifier><dc:title>Test Title</dc:title>
<dc:creator>Test Author</dc:creator><dc:language>en</dc:language></metadata>
<manifest><item id="p" href="page.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="p"/></spine></package>"#;
    let page = br#"<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Page</title></head><body><p>Reader preview test.</p></body></html>"#;
    stored_zip(&[
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container),
        ("book.opf", opf),
        ("page.xhtml", page),
    ])
}

#[test]
fn metadata_and_first_page_preview_use_existing_native_engine() {
    let fixture = Fixture::new();
    let pdf = fixture.write("book.pdf", &rectangle_pdf());
    let result = extract(&pdf).unwrap();
    let thumb = result.thumbnail.unwrap();
    assert!(thumb.valid());
    assert_eq!((thumb.width, thumb.height), (160, 80));
    assert!(thumb.pixels.contains(&0));
    assert!(thumb.pixels.contains(&255));
    let epub = fixture.write("book.epub", &epub());
    let result = extract(&epub).unwrap();
    assert_eq!(result.title.as_deref(), Some("Test Title"));
    assert_eq!(result.author.as_deref(), Some("Test Author"));
    assert!(result.thumbnail.unwrap().valid());
    let archive = stored_zip(&[("01.pgm", b"P5\n2 2\n255\n\x00\xff\x80\x40")]);
    let cbz = fixture.write("book.cbz", &archive);
    assert!(extract(&cbz).unwrap().thumbnail.unwrap().valid());
}

#[test]
fn cache_is_disposable_bounded_and_validates_key_and_dimensions() {
    let fixture = Fixture::new();
    let slot = fixture.paths.preview_cache().unwrap().join("slot-00.json");
    let expected = sample();
    store_cache(&slot, "first".into(), &expected).unwrap();
    assert_eq!(load_cache(&slot, "first"), Some(expected.clone()));
    assert!(load_cache(&slot, "changed").is_none());
    let mut invalid = expected;
    invalid.thumbnail.as_mut().unwrap().width = THUMB_WIDTH + 1;
    store_cache(&slot, "first".into(), &invalid).unwrap();
    assert!(load_cache(&slot, "first").is_none());
    fs::write(&slot, vec![b' '; MAX_CACHE_BYTES + 1]).unwrap();
    assert!(load_cache(&slot, "first").is_none());
    fs::write(&slot, b"interrupted").unwrap();
    assert!(load_cache(&slot, "first").is_none());
}

#[cfg(unix)]
#[test]
fn cache_refuses_symlink_directory_and_slots() {
    let fixture = Fixture::new();
    let outside = fixture._files.0.join("outside");
    fs::create_dir(&outside).unwrap();
    let cache = fixture
        .paths
        .books()
        .parent()
        .unwrap()
        .join("preview-cache-v1");
    std::os::unix::fs::symlink(&outside, &cache).unwrap();
    assert!(fixture.paths.preview_cache().is_err());
    fs::remove_file(&cache).unwrap();
    let cache = fixture.paths.preview_cache().unwrap();
    let sentinel = outside.join("sentinel");
    fs::write(&sentinel, b"unchanged").unwrap();
    let slot = cache.join("slot-00.json");
    std::os::unix::fs::symlink(&sentinel, &slot).unwrap();
    assert!(store_cache(&slot, "first".into(), &sample()).is_err());
    assert!(load_cache(&slot, "first").is_none());
    assert_eq!(fs::read(sentinel).unwrap(), b"unchanged");
}

#[test]
fn worker_is_single_flight_and_bad_books_do_not_poison_it() {
    let fixture = Fixture::new();
    fixture.write("broken.pdf", b"not a document");
    fixture.write("book.pdf", &rectangle_pdf());
    let mut worker = Worker::start(fixture.paths.clone()).unwrap();
    for (index, name) in ["broken.pdf", "book.pdf"].into_iter().enumerate() {
        let request = Request {
            generation: 1,
            name: name.into(),
            text_only: false,
        };
        worker.submit(request).unwrap();
        assert!(worker.busy());
        assert!(worker
            .submit(Request {
                generation: 2,
                name: name.into(),
                text_only: false,
            })
            .is_err());
        let deadline = Instant::now() + Duration::from_secs(15);
        let response = loop {
            if let Some(response) = worker.poll().unwrap() {
                break response;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(response.request.name, PathBuf::from(name));
        assert_eq!(response.preview.is_some(), index == 1);
        assert!(!worker.busy());
    }
}

#[test]
fn metadata_is_sanitized_and_bounded() {
    assert_eq!(
        clean_text(" \nBook\tTitle ".into()).as_deref(),
        Some("Book Title")
    );
    assert!(clean_text("\n\t ".into()).is_none());
    assert_eq!(clean_text("x".repeat(1000)).unwrap().len(), MAX_TEXT_CHARS);
}

#[cfg(unix)]
#[test]
fn cache_slot_is_stable_but_replacement_changes_the_key() {
    let fixture = Fixture::new();
    let path = fixture.write("book.pdf", &rectangle_pdf());
    let mut before = file_identity(&path).unwrap();
    before.ctime = 0;
    before.ctime_nsec = 0;
    let (slot, key) = cache_location(&fixture.paths, &path, &before).unwrap();
    store_cache(&slot, key.clone(), &sample()).unwrap();
    let replacement = fixture.write("replacement.pdf", &rectangle_pdf());
    fs::rename(replacement, &path).unwrap();
    let mut after = file_identity(&path).unwrap();
    after.ctime = 0;
    after.ctime_nsec = 0;
    let (new_slot, new_key) = cache_location(&fixture.paths, &path, &after).unwrap();
    assert_eq!(slot, new_slot);
    assert_ne!(key, new_key);
    assert!(load_cache(&new_slot, &new_key).is_none());
    fs::remove_file(&path).unwrap();
    assert!(preview(&fixture.paths, Path::new("book.pdf")).is_err());
}

fn wait(worker: &mut Worker) -> Response {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(response) = worker.poll().unwrap() {
            return response;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(unix)]
#[test]
fn text_only_lookups_read_the_cache_and_never_open_books() {
    let fixture = Fixture::new();
    // Not a document: a lookup that opened it would fail; a cache lookup never opens it.
    let path = fixture.write("cached.pdf", b"not a document");
    let mut worker = Worker::start(fixture.paths.clone()).unwrap();
    let ask = |name: &str| Request {
        generation: 1,
        name: name.into(),
        text_only: true,
    };
    worker.submit(ask("cached.pdf")).unwrap();
    assert_eq!(wait(&mut worker).preview, None, "nothing cached yet");
    // Cache records exist only for settled file stamps.
    thread::sleep(Duration::from_millis(3_200));
    let identity = file_identity(&path).unwrap();
    let (slot, key) = cache_location(&fixture.paths, &path, &identity).expect("settled stamp");
    store_cache(&slot, key, &sample()).unwrap();
    worker.submit(ask("cached.pdf")).unwrap();
    let text = wait(&mut worker).preview.expect("cached text");
    assert_eq!(
        (
            text.title.as_deref(),
            text.author.as_deref(),
            text.thumbnail
        ),
        (Some("Book"), Some("Author"), None)
    );
    worker.submit(ask("missing.pdf")).unwrap();
    assert_eq!(wait(&mut worker).preview, None);
}

#[test]
fn thumbnails_are_cached_at_sixteen_gray_levels() {
    let preview = Preview {
        title: None,
        author: None,
        thumbnail: Some(Thumbnail {
            width: 4,
            height: 1,
            pixels: vec![0, 9, 100, 255],
        }),
    };
    let json = serde_json::to_string(&preview).unwrap();
    assert!(json.contains("\"016f\""), "{json}");
    let back: Preview = serde_json::from_str(&json).unwrap();
    assert_eq!(back.thumbnail.unwrap().pixels, vec![0, 17, 102, 255]);
    assert!(serde_json::from_str::<Thumbnail>(r#"{"width":1,"height":1,"pixels":"g"}"#).is_err());
    // One slot per book the library can hold.
    const _: () = assert!(CACHE_SLOTS >= super::super::MAX_BOOKS);
}
