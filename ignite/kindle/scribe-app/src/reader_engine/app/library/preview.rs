use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};

use mupdf::MetadataName;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::reader_engine::{
    regular_file_metadata, reject_symlink_components, stamp_is_settled, Book, FileIdentity,
    ReaderError,
};

use super::ReaderPaths;

pub const THUMB_WIDTH: u32 = 160;
pub const THUMB_HEIGHT: u32 = 224;
const MAX_TEXT_CHARS: usize = 200;
const CACHE_SLOTS: usize = 64;
const MAX_CACHE_BYTES: usize = 160 * 1024;
const CACHE_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Thumbnail {
    pub fn valid(&self) -> bool {
        self.width > 0
            && self.width <= THUMB_WIDTH
            && self.height > 0
            && self.height <= THUMB_HEIGHT
            && self.pixels.len() == self.width as usize * self.height as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub title: Option<String>,
    pub author: Option<String>,
    pub thumbnail: Option<Thumbnail>,
}

impl Preview {
    fn valid(&self) -> bool {
        [&self.title, &self.author].into_iter().all(|text| {
            text.as_ref().is_none_or(|text| {
                !text.is_empty()
                    && text.chars().count() <= MAX_TEXT_CHARS
                    && !text.chars().any(char::is_control)
            })
        }) && self.thumbnail.as_ref().is_none_or(Thumbnail::valid)
    }
}

fn clean_text(text: String) -> Option<String> {
    let text: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_TEXT_CHARS)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn extract(path: &Path) -> Result<Preview, ReaderError> {
    let mut book = Book::open_path(path)?;
    if book.doc.needs_password()? {
        return Err(ReaderError("book requires a password".into()));
    }
    let title = book
        .doc
        .metadata(MetadataName::Title)
        .ok()
        .and_then(clean_text);
    let author = book
        .doc
        .metadata(MetadataName::Author)
        .ok()
        .and_then(clean_text);
    let thumbnail = (|| {
        if book.is_reflowable()? {
            book.layout(550.0, 720.0, 12.0)?;
        }
        let page = book.render_page_gray(0, THUMB_WIDTH, THUMB_HEIGHT)?;
        Ok::<Thumbnail, ReaderError>(Thumbnail {
            width: page.width,
            height: page.height,
            pixels: page.pixels().to_vec(),
        })
    })()
    .ok();
    Ok(Preview {
        title,
        author,
        thumbnail,
    })
}

#[derive(Serialize, Deserialize)]
struct Record {
    schema: u32,
    key: String,
    preview: Preview,
}

fn cache_location(
    paths: &ReaderPaths,
    path: &Path,
    identity: &FileIdentity,
) -> Option<(PathBuf, String)> {
    let stamp = identity.stamp().filter(|stamp| stamp_is_settled(*stamp))?;
    let cache = paths.preview_cache().ok()?;
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let slot = usize::from(digest[0]) % CACHE_SLOTS;
    let key = format!("{digest:x}:{stamp:?}");
    Some((cache.join(format!("slot-{slot:02}.json")), key))
}

fn load_cache(path: &Path, key: &str) -> Option<Preview> {
    let info = fs::symlink_metadata(path).ok()?;
    if !info.is_file() || info.len() > MAX_CACHE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_CACHE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_CACHE_BYTES {
        return None;
    }
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    (record.schema == CACHE_SCHEMA && record.key == key && record.preview.valid())
        .then_some(record.preview)
}

fn store_cache(path: &Path, key: String, preview: &Preview) -> std::io::Result<()> {
    let record = Record {
        schema: CACHE_SCHEMA,
        key,
        preview: preview.clone(),
    };
    let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
    if bytes.len() > MAX_CACHE_BYTES {
        return Err(std::io::Error::other("preview cache record exceeds limit"));
    }
    let pending = path.with_file_name("pending.json");
    match fs::symlink_metadata(&pending) {
        Ok(info) if info.is_file() => fs::remove_file(&pending)?,
        Ok(_) => return Err(std::io::Error::other("unsafe preview cache staging path")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Ok(info) = fs::symlink_metadata(path) {
        if !info.is_file() {
            return Err(std::io::Error::other("unsafe preview cache slot"));
        }
    }
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        file.write_all(&bytes)?;
        drop(file);
        fs::rename(&pending, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&pending);
    }
    result
}

fn file_identity(path: &Path) -> Result<FileIdentity, ReaderError> {
    reject_symlink_components(path)?;
    Ok(FileIdentity::from_metadata(&regular_file_metadata(path)?))
}

fn preview(paths: &ReaderPaths, name: &Path) -> Result<Preview, ReaderError> {
    let path = paths.book(name).map_err(ReaderError)?;
    let before = file_identity(&path)?;
    let cache = cache_location(paths, &path, &before);
    if let Some((slot, key)) = &cache {
        if let Some(cached) = load_cache(slot, key) {
            if file_identity(&path)? == before {
                return Ok(cached);
            }
            return Err(ReaderError("book changed during cache lookup".into()));
        }
    }
    let result = extract(&path)?;
    if file_identity(&path)? != before {
        return Err(ReaderError("book changed during preview extraction".into()));
    }
    if let Some((slot, key)) = cache {
        if result.thumbnail.is_some() {
            let _ = store_cache(&slot, key, &result);
        }
    }
    Ok(result)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub generation: u64,
    pub index: usize,
    pub name: PathBuf,
}

pub struct Response {
    pub request: Request,
    pub preview: Option<Preview>,
}

pub struct Worker {
    sender: Option<SyncSender<Request>>,
    receiver: Receiver<Response>,
    join: Option<JoinHandle<()>>,
    busy: bool,
}

impl Worker {
    pub fn start(paths: ReaderPaths) -> std::io::Result<Self> {
        let (sender, requests) = mpsc::sync_channel::<Request>(1);
        let (responses, receiver) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name("book-preview".into())
            .spawn(move || {
                while let Ok(request) = requests.recv() {
                    let result = preview(&paths, &request.name);
                    let response = Response {
                        request,
                        preview: result.ok(),
                    };
                    if responses.send(response).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            receiver,
            join: Some(join),
            busy: false,
        })
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    pub fn submit(&mut self, request: Request) -> Result<(), String> {
        if self.busy {
            return Err("preview worker busy".into());
        }
        self.sender
            .as_ref()
            .ok_or("preview worker stopped")?
            .try_send(request)
            .map_err(|error| error.to_string())?;
        self.busy = true;
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Option<Response>, String> {
        match self.receiver.try_recv() {
            Ok(response) => {
                self.busy = false;
                Ok(Some(response))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err("preview worker stopped".into()),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests;
