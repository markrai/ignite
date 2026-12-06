use super::*;
use crate::reader_engine::tests::TempDocumentDir;

struct Fixture {
    _files: TempDocumentDir,
    paths: ReaderPaths,
}

impl Fixture {
    fn new() -> Self {
        let files = TempDocumentDir::new("reading-activity");
        let root = files.0.join("reader");
        fs::create_dir_all(root.join("books")).unwrap();
        let paths = ReaderPaths::new(&root, &[]).unwrap();
        Self {
            _files: files,
            paths,
        }
    }
}

fn stamp(ino: u64) -> FileStamp {
    FileStamp {
        dev: 1,
        ino,
        len: 100,
        mtime: (1_700_000_000, 0),
        ctime: (1_700_000_000, 0),
    }
}

fn known(content: u8, ino: u64) -> KnownIdentity {
    KnownIdentity {
        stamp: stamp(ino),
        identity: DocumentIdentity {
            sha256: [content; 32],
            len: 100,
        },
    }
}

fn progress(page: u32, total: u32) -> Option<Progress> {
    Some(Progress { page, total })
}

#[test]
fn missing_history_is_empty_and_records_round_trip_by_file_stamp() {
    let fixture = Fixture::new();
    assert!(Activity::load(&fixture.paths).unwrap().is_empty());
    record(
        &fixture.paths,
        known(1, 10),
        Path::new("A.epub"),
        progress(4, 40),
        100,
    )
    .unwrap();
    let activity = Activity::load(&fixture.paths).unwrap();
    let entry = activity.for_stamp(stamp(10)).unwrap();
    assert_eq!((entry.name.as_str(), entry.read_at), ("A.epub", 100));
    assert_eq!(entry.progress.unwrap().percent(), 12);
    assert!(
        activity.for_stamp(stamp(11)).is_none(),
        "another file is unknown"
    );
    assert!(
        fs::read_dir(fixture.paths.books())
            .unwrap()
            .next()
            .is_none(),
        "the books folder is never touched"
    );
}

#[test]
fn identity_not_name_keys_history_and_unknown_progress_keeps_the_last_saved() {
    let mut activity = Activity::default();
    activity.note(
        known(1, 10),
        Path::new("old name.pdf"),
        progress(9, 10),
        100,
    );
    // The same content read again after a rename (new stamp, new name) is one book.
    activity.note(known(1, 20), Path::new("new name.pdf"), None, 200);
    assert_eq!(activity.len(), 1);
    assert!(
        activity.for_stamp(stamp(10)).is_none(),
        "the old file stamp is dropped"
    );
    let entry = activity.for_stamp(stamp(20)).unwrap();
    assert_eq!(entry.name, "new name.pdf");
    assert_eq!(entry.read_at, 200);
    assert_eq!(
        entry.progress,
        progress(9, 10),
        "no new saved position: the last saved progress stands, nothing is estimated"
    );
    activity.note(
        known(1, 20),
        Path::new("new name.pdf"),
        progress(0, 12),
        300,
    );
    assert_eq!(
        activity.for_stamp(stamp(20)).unwrap().progress,
        progress(0, 12)
    );
    // A different book never inherits another book's progress.
    activity.note(known(2, 30), Path::new("other.pdf"), None, 400);
    assert_eq!(activity.for_stamp(stamp(30)).unwrap().progress, None);
}

#[test]
fn history_is_bounded_to_the_most_recently_read() {
    let mut activity = Activity::default();
    for index in 0..(MAX_ENTRIES as u64 + 40) {
        let mut book = known(0, 1_000 + index);
        book.identity.sha256[..8].copy_from_slice(&index.to_be_bytes());
        activity.note(book, Path::new("book.pdf"), None, index);
    }
    assert_eq!(activity.len(), MAX_ENTRIES);
    assert!(activity.for_stamp(stamp(1_000)).is_none(), "oldest dropped");
    assert!(activity
        .for_stamp(stamp(1_000 + MAX_ENTRIES as u64 + 39))
        .is_some());
}

#[test]
fn unreadable_history_is_reported_then_replaced_and_percent_counts_the_page() {
    let fixture = Fixture::new();
    let path = activity_path(&fixture.paths).unwrap();
    fs::write(&path, b"{ not json").unwrap();
    assert!(Activity::load(&fixture.paths).is_err());
    record(
        &fixture.paths,
        known(3, 7),
        Path::new("c.cbz"),
        progress(19, 20),
        5,
    )
    .unwrap();
    assert_eq!(Activity::load(&fixture.paths).unwrap().len(), 1);
    fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
    assert!(Activity::load(&fixture.paths).is_err());

    assert_eq!(Progress { page: 0, total: 10 }.percent(), 10);
    assert_eq!(Progress { page: 9, total: 10 }.percent(), 100);
    assert_eq!(
        Progress {
            page: 50,
            total: 10
        }
        .percent(),
        100
    );
    assert_eq!(Progress { page: 0, total: 0 }.percent(), 0);
}

#[cfg(unix)]
#[test]
fn a_symlinked_history_file_is_refused() {
    let fixture = Fixture::new();
    let path = activity_path(&fixture.paths).unwrap();
    let outside = fixture.paths.books().join("..").join("elsewhere.json");
    fs::write(&outside, b"{}").unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    assert!(Activity::load(&fixture.paths).is_err());
    assert!(record(&fixture.paths, known(1, 1), Path::new("a.pdf"), None, 1).is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"{}");
}
