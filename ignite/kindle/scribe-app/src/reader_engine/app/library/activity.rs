//! Reading activity for the Books library (FT.4C): which books were read, when, and how far.
//!
//! One small record per book, keyed by the book's **content identity** (SHA-256 and length, the
//! same identity the position store uses), never by its file name. The library recognises a file
//! by the file stamp (device, inode, length, modification and status-change times) the identity
//! was computed for, so entering the library only `stat`s files: nothing is opened, hashed or
//! rendered. A file whose stamp changed (rewritten, or renamed on file systems that update the
//! change time) shows no progress until it is opened again, which re-establishes its identity.
//!
//! Progress is the page the reader last saved out of the page total under the layout it was read
//! in, recorded only when the position store holds that page. It is never estimated: a book
//! whose position could not be saved, or whose position is a protected fallback, keeps its
//! earlier progress (or none).
//!
//! The file is written atomically, is bounded to [`MAX_ENTRIES`] books (least recently read
//! dropped first) and [`MAX_BYTES`], and is advisory: when it is missing or unreadable the
//! library simply shows no history. It never touches book files or the position store.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::reader_engine::{DocumentIdentity, FileIdentity, FileStamp, KnownIdentity};

use super::super::ReaderPaths;

const VERSION: u32 = 1;
pub const MAX_ENTRIES: usize = 512;
const MAX_BYTES: u64 = 256 * 1024;
const FILE_NAME: &str = "reading-activity-v1.json";
const PENDING_NAME: &str = "reading-activity-v1.tmp";
const MAX_NAME_CHARS: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StampRecord {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl From<FileStamp> for StampRecord {
    fn from(stamp: FileStamp) -> Self {
        Self {
            dev: stamp.dev,
            ino: stamp.ino,
            len: stamp.len,
            mtime: stamp.mtime,
            ctime: stamp.ctime,
        }
    }
}

/// The saved page and page total of a book when it was last closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub page: u32,
    pub total: u32,
}

impl Progress {
    /// Percent read, counting the saved page (1..=100).
    pub fn percent(self) -> u32 {
        if self.total == 0 {
            return 0;
        }
        ((u64::from(self.page.min(self.total - 1)) + 1) * 100 / u64::from(self.total)) as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Hex SHA-256 of the book's content.
    sha256: String,
    len: u64,
    stamp: StampRecord,
    /// The file name it was last read under (display only, never an identity).
    pub name: String,
    /// Seconds since the Unix epoch, by the device clock.
    pub read_at: u64,
    pub progress: Option<Progress>,
}

impl Entry {
    fn identity_matches(&self, identity: &DocumentIdentity) -> bool {
        self.len == identity.len && self.sha256 == hex(&identity.sha256)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    books: Vec<Entry>,
}

/// The library's view of reading activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    entries: Vec<Entry>,
}

impl Activity {
    /// Reads the activity record. A missing file is empty history; an unreadable one is an
    /// error the caller reports while showing no history.
    pub fn load(paths: &ReaderPaths) -> Result<Self, String> {
        let path = activity_path(paths)?;
        if !require_regular(&path)? {
            return Ok(Self::default());
        }
        let mut bytes = Vec::new();
        File::open(&path)
            .map_err(|error| error.to_string())?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("reading activity exceeds size limit".into());
        }
        let record: Record = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if record.version != VERSION {
            return Err("unsupported reading activity version".into());
        }
        let mut entries = record.books;
        entries.truncate(MAX_ENTRIES);
        Ok(Self { entries })
    }

    /// The entry recorded for the file with `stamp`, if that exact file was read before.
    pub fn for_stamp(&self, stamp: FileStamp) -> Option<&Entry> {
        let stamp = StampRecord::from(stamp);
        self.entries.iter().find(|entry| entry.stamp == stamp)
    }

    /// The entry for a file whose metadata is `metadata` (see [`Self::for_stamp`]).
    pub fn for_metadata(&self, metadata: &fs::Metadata) -> Option<&Entry> {
        FileIdentity::from_metadata(metadata)
            .stamp()
            .and_then(|stamp| self.for_stamp(stamp))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records that the book with `known` identity, read as `name`, was closed at `read_at`.
    /// `progress` replaces the earlier progress only when given; the least recently read entries
    /// beyond [`MAX_ENTRIES`] are dropped.
    pub fn note(
        &mut self,
        known: KnownIdentity,
        name: &Path,
        progress: Option<Progress>,
        read_at: u64,
    ) {
        let name: String = name
            .to_string_lossy()
            .chars()
            .filter(|ch| !ch.is_control())
            .take(MAX_NAME_CHARS)
            .collect();
        let earlier = self
            .entries
            .iter()
            .position(|entry| entry.identity_matches(&known.identity))
            .map(|index| self.entries.remove(index));
        let stamp = StampRecord::from(known.stamp);
        // Another identity recorded for the same file stamp is stale (impossible unless the
        // file system reused the stamp): drop it so a stamp maps to one identity.
        self.entries.retain(|entry| entry.stamp != stamp);
        self.entries.insert(
            0,
            Entry {
                sha256: hex(&known.identity.sha256),
                len: known.identity.len,
                stamp,
                name,
                read_at,
                progress: progress.or(earlier.and_then(|entry| entry.progress)),
            },
        );
        self.entries
            .sort_by_key(|entry| std::cmp::Reverse(entry.read_at));
        self.entries.truncate(MAX_ENTRIES);
    }

    /// Writes the record atomically (staged file, `fsync`, rename).
    pub fn save(&self, paths: &ReaderPaths) -> Result<(), String> {
        let path = activity_path(paths)?;
        require_regular(&path)?;
        let pending = path.with_file_name(PENDING_NAME);
        if require_regular(&pending)? {
            fs::remove_file(&pending).map_err(|error| error.to_string())?;
        }
        let bytes = serde_json::to_vec(&Record {
            version: VERSION,
            books: self.entries.clone(),
        })
        .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("reading activity exceeds size limit".into());
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)
            .map_err(|error| error.to_string())?;
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&pending, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&pending);
        }
        result.map_err(|error| error.to_string())
    }
}

/// Records a finished reading session: load, note, save. Best effort for the caller, which only
/// logs a failure (the position store is unaffected).
pub fn record(
    paths: &ReaderPaths,
    known: KnownIdentity,
    name: &Path,
    progress: Option<Progress>,
    read_at: u64,
) -> Result<(), String> {
    // An unreadable record is replaced rather than blocking all future history.
    let mut activity = Activity::load(paths).unwrap_or_default();
    activity.note(known, name, progress, read_at);
    activity.save(paths)
}

fn activity_path(paths: &ReaderPaths) -> Result<std::path::PathBuf, String> {
    let preferences = paths.preferences_path()?;
    Ok(preferences.with_file_name(FILE_NAME))
}

fn require_regular(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => Ok(true),
        Ok(_) => Err("unsafe reading activity file".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests;
