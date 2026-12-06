//! The Books library (D.1, refined in FT.4C).
//!
//! Entering the library lists the books folder and `stat`s each file: nothing is opened, hashed
//! or rendered. Covers, embedded titles and authors arrive lazily from the single preview
//! worker, only for books on screen (and, while searching, cached titles only). Reading progress
//! and "recently read" come from the reading activity record (see [`activity`]), matched to files
//! by file stamp, so they are shown only where they are known.
//!
//! The screen: NOTEBOOKS, SEARCH and SETTINGS on top; format filters (ALL, EPUB, PDF, CBZ), the
//! sort order (title, recently read, recently added) and REFRESH (or CLEAR while a search is
//! applied); a CONTINUE READING card for the most recently read book; the books; and a pager.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use kindle_platform::FbGeometry;

use super::gesture::Gesture;
use super::label::{self, Align};
use super::preferences::{self, ReadingPreferences};
use super::settings::{SettingsAction, SettingsOutcome, SettingsPanel};
use super::ReaderPaths;
use crate::keyboard::{EditorKey, KeyboardLayout, TitleEditor};
use crate::reader_engine::{FileIdentity, FileStamp};
use crate::ui_gfx::{text_width, Canvas, Rect, UiPoint, BLACK, GLYPH_H, GRAY, WHITE};

pub mod activity;
pub mod preview;
use activity::{Activity, Progress};
use preview::{Preview, Request, Response, Thumbnail};

const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_BOOKS: usize = 512;
/// Book rows on a page: one slot fewer when the CONTINUE READING card is shown.
const SLOTS: usize = 6;
/// Book rows above the search keyboard.
const SEARCH_ROWS: usize = 4;
/// Previews (covers and text) kept in memory, most recently used last.
const PREVIEW_MEMORY: usize = 3 * SLOTS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Pdf,
    Epub,
    Cbz,
}

impl Format {
    pub const ALL: [Self; 3] = [Self::Epub, Self::Pdf, Self::Cbz];

    fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        if extension.eq_ignore_ascii_case("pdf") {
            Some(Self::Pdf)
        } else if extension.eq_ignore_ascii_case("epub") {
            Some(Self::Epub)
        } else if extension.eq_ignore_ascii_case("cbz") {
            Some(Self::Cbz)
        } else {
            None
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::Epub => "EPUB",
            Self::Cbz => "CBZ",
        }
    }
}

/// The last reading of a book, when the activity record knows this exact file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub read_at: u64,
    pub progress: Option<Progress>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BookEntry {
    /// The file name inside the books folder (a location, never an identity).
    pub name: PathBuf,
    /// The file name as text.
    pub title: String,
    pub format: Format,
    /// When the file arrived or last changed (its status-change time), for "recently added".
    pub added: i64,
    stamp: Option<FileStamp>,
    pub reading: Option<Reading>,
}

impl BookEntry {
    fn stem(&self) -> String {
        self.name
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.title.clone())
    }
}

#[cfg(unix)]
fn added_time(metadata: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ctime()
}

#[cfg(not(unix))]
fn added_time(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |age| age.as_secs() as i64)
}

/// Lists the supported regular files of the books folder (one `lstat` each; nothing opened).
pub fn discover(paths: &ReaderPaths) -> Result<Vec<BookEntry>, String> {
    let root = paths.books();
    let info = fs::symlink_metadata(root).map_err(|error| error.to_string())?;
    if !info.file_type().is_dir() {
        return Err("book directory is no longer a directory".into());
    }
    let mut books = Vec::new();
    let entries = fs::read_dir(root).map_err(|error| error.to_string())?;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DIRECTORY_ENTRIES {
            return Err("book directory exceeds discovery limit".into());
        }
        let entry = entry.map_err(|error| error.to_string())?;
        let name = PathBuf::from(entry.file_name());
        let Some(format) = Format::from_path(&name) else {
            continue;
        };
        // `DirEntry::metadata` does not follow symlinks: links are not books.
        let metadata = entry.metadata().map_err(|error| error.to_string())?;
        if !metadata.file_type().is_file() {
            continue;
        }
        if books.len() >= MAX_BOOKS {
            return Err("book library exceeds discovery limit".into());
        }
        paths.book(&name)?;
        let title = name.to_string_lossy().into_owned();
        books.push(BookEntry {
            name,
            title,
            format,
            added: added_time(&metadata),
            stamp: FileIdentity::from_metadata(&metadata).stamp(),
            reading: None,
        });
    }
    books.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(books)
}

/// Library order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    /// By file name, numbers in natural order ("Vol 2" before "Vol 10").
    #[default]
    Title,
    /// Most recently read first; books never read follow by title.
    Recent,
    /// Most recently added (or changed) file first.
    Added,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Self::Title => Self::Recent,
            Self::Recent => Self::Added,
            Self::Added => Self::Title,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Title => "SORT: TITLE",
            Self::Recent => "SORT: READ",
            Self::Added => "SORT: ADDED",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryAction {
    Notebooks,
    Refresh,
    Previous,
    Next,
    /// Open the book with this index in [`BookList::book`] (stable across sorting and filters).
    Open(usize),
    ReadingSettings,
    Settings(SettingsAction),
    /// Open the search keyboard.
    Search,
    /// A search keyboard key.
    Key(EditorKey),
    ClearSearch,
    /// Show one format, or all (`None`).
    Filter(Option<Format>),
    CycleSort,
}

/// How much of the panel an action changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redraw {
    None,
    /// The list changed in place (typing, filter, sort, covers): a partial update suffices.
    Partial,
    /// The screen changed (page, modal, search keyboard): a full refresh clears ghosting.
    Full,
}

/// Title and author of a book, from its preview or the preview cache.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BookText {
    title: Option<String>,
    author: Option<String>,
}

pub struct BookList {
    books: Vec<BookEntry>,
    /// Indices into `books`: filtered, searched and sorted.
    view: Vec<usize>,
    page: usize,
    filter: Option<Format>,
    sort: Sort,
    query: String,
    search: Option<TitleEditor>,
    message: Option<String>,
    activity_error: bool,
    generation: u64,
    /// Full previews (cover and text), by file name, most recently used last. `None` marks a
    /// book whose preview failed (shown as unreadable).
    previews: Vec<(PathBuf, Option<Preview>)>,
    /// Embedded text of every book seen this session (bounded by the library size).
    texts: HashMap<PathBuf, BookText>,
    /// Books whose cached text was looked up for search this generation.
    text_checked: HashSet<PathBuf>,
    in_flight: Option<PathBuf>,
    preferences: ReadingPreferences,
    settings: Option<SettingsPanel>,
    preference_error: bool,
}

impl BookList {
    pub fn new(paths: &ReaderPaths) -> Self {
        let loaded = preferences::load(paths);
        let mut list = Self {
            books: Vec::new(),
            view: Vec::new(),
            page: 0,
            filter: None,
            sort: Sort::default(),
            query: String::new(),
            search: None,
            message: None,
            activity_error: false,
            generation: 0,
            previews: Vec::new(),
            texts: HashMap::new(),
            text_checked: HashSet::new(),
            in_flight: None,
            preferences: loaded.as_ref().copied().unwrap_or_default(),
            settings: None,
            preference_error: loaded.is_err(),
        };
        list.refresh(paths);
        if list.preference_error {
            list.report("Reading settings could not be loaded; using defaults.".into());
        }
        list
    }

    /// Lists the folder again and re-reads reading activity. Previews and texts are dropped (a
    /// file may have been replaced under the same name); in-flight results are rejected.
    pub fn refresh(&mut self, paths: &ReaderPaths) {
        match discover(paths) {
            Ok(books) => {
                self.books = books;
                self.message = None;
            }
            Err(error) => {
                self.books.clear();
                self.message = Some(error);
            }
        }
        match Activity::load(paths) {
            Ok(activity) => {
                self.activity_error = false;
                for book in &mut self.books {
                    book.reading =
                        book.stamp
                            .and_then(|stamp| activity.for_stamp(stamp))
                            .map(|entry| Reading {
                                read_at: entry.read_at,
                                progress: entry.progress,
                            });
                }
            }
            Err(error) => {
                eprintln!("reading_activity_load_failed detail={error}");
                self.activity_error = true;
            }
        }
        self.generation = self.generation.wrapping_add(1);
        self.previews.clear();
        self.texts.clear();
        self.text_checked.clear();
        self.in_flight = None;
        self.rebuild_view();
    }

    /// Re-reads the preferences file (the reader may have applied new settings).
    pub fn reload_preferences(&mut self, paths: &ReaderPaths) {
        match preferences::load(paths) {
            Ok(loaded) => {
                self.preferences = loaded;
                self.preference_error = false;
            }
            Err(error) => eprintln!("reading_preferences_reload_failed detail={error}"),
        }
    }

    fn searching(&self) -> bool {
        self.search.is_some() || !self.query.trim().is_empty()
    }

    /// The most recently read book that is in the folder now.
    pub fn continue_index(&self) -> Option<usize> {
        self.books
            .iter()
            .enumerate()
            .filter_map(|(index, book)| book.reading.map(|reading| (index, reading.read_at)))
            .max_by_key(|(_, read_at)| *read_at)
            .map(|(index, _)| index)
    }

    fn shows_card(&self) -> bool {
        !self.searching() && self.continue_index().is_some()
    }

    fn rows(&self) -> usize {
        if self.search.is_some() {
            SEARCH_ROWS
        } else if self.shows_card() {
            SLOTS - 1
        } else {
            SLOTS
        }
    }

    fn pages(&self) -> usize {
        self.view.len().div_ceil(self.rows()).max(1)
    }

    fn text(&self, index: usize) -> Option<&BookText> {
        self.texts.get(&self.books.get(index)?.name)
    }

    fn matches(&self, index: usize, terms: &[String]) -> bool {
        let book = &self.books[index];
        let mut haystack = book.title.to_lowercase();
        if let Some(text) = self.text(index) {
            for part in [&text.title, &text.author].into_iter().flatten() {
                haystack.push(' ');
                haystack.push_str(&part.to_lowercase());
            }
        }
        terms.iter().all(|term| haystack.contains(term.as_str()))
    }

    fn rebuild_view(&mut self) {
        let terms: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let mut view: Vec<usize> = (0..self.books.len())
            .filter(|index| {
                self.filter
                    .is_none_or(|format| self.books[*index].format == format)
            })
            .filter(|index| self.matches(*index, &terms))
            .collect();
        let stems: Vec<String> = self.books.iter().map(BookEntry::stem).collect();
        let by_title = |a: &usize, b: &usize| natural_cmp(&stems[*a], &stems[*b]);
        match self.sort {
            Sort::Title => view.sort_by(by_title),
            Sort::Recent => view.sort_by(|a, b| {
                let read = |index: &usize| self.books[*index].reading.map(|r| r.read_at);
                read(b).cmp(&read(a)).then_with(|| by_title(a, b))
            }),
            Sort::Added => view.sort_by(|a, b| {
                self.books[*b]
                    .added
                    .cmp(&self.books[*a].added)
                    .then_with(|| by_title(a, b))
            }),
        }
        self.view = view;
        self.page = self.page.min(self.pages() - 1);
    }

    /// Book indices on the current page.
    fn visible(&self) -> &[usize] {
        let rows = self.rows();
        let start = (self.page * rows).min(self.view.len());
        &self.view[start..(start + rows).min(self.view.len())]
    }

    fn preview(&self, index: usize) -> Option<&Option<Preview>> {
        let name = &self.books.get(index)?.name;
        self.previews
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, preview)| preview)
    }

    /// The next preview to fetch: covers for the CONTINUE READING card and the visible books,
    /// then, while searching, the cached text of books not yet known.
    pub fn next_preview(&mut self) -> Option<Request> {
        if self.settings.is_some() || self.in_flight.is_some() {
            return None;
        }
        let card = self.shows_card().then(|| self.continue_index()).flatten();
        let wanted = card
            .into_iter()
            .chain(self.visible().iter().copied())
            .find(|index| self.preview(*index).is_none());
        if let Some(index) = wanted {
            let name = self.books[index].name.clone();
            self.in_flight = Some(name.clone());
            return Some(Request {
                generation: self.generation,
                name,
                text_only: false,
            });
        }
        if !self.searching() {
            return None;
        }
        let name = self
            .books
            .iter()
            .map(|book| &book.name)
            .find(|name| !self.texts.contains_key(*name) && !self.text_checked.contains(*name))?
            .clone();
        self.text_checked.insert(name.clone());
        self.in_flight = Some(name.clone());
        Some(Request {
            generation: self.generation,
            name,
            text_only: true,
        })
    }

    /// Accepts a preview result. Results are keyed by file name and generation, so a result
    /// for a book that was refreshed, or that a sort or filter moved, never lands on another
    /// book. Returns true when the screen should be repainted.
    pub fn apply_preview(&mut self, response: Response) -> bool {
        let request = response.request;
        if self.in_flight.as_ref() == Some(&request.name) {
            self.in_flight = None;
        }
        if request.generation != self.generation
            || !self.books.iter().any(|book| book.name == request.name)
        {
            return false;
        }
        if let Some(preview) = &response.preview {
            self.texts.insert(
                request.name.clone(),
                BookText {
                    title: preview.title.clone(),
                    author: preview.author.clone(),
                },
            );
        }
        if request.text_only {
            if response.preview.is_some() && !self.query.trim().is_empty() {
                let before = self.view.clone();
                self.rebuild_view();
                return self.settings.is_none() && self.view != before;
            }
            return false;
        }
        self.previews.retain(|(name, _)| *name != request.name);
        self.previews.push((request.name.clone(), response.preview));
        if self.previews.len() > PREVIEW_MEMORY {
            // Evict the least recently used preview that is not on screen.
            let shown: Vec<&PathBuf> = self
                .visible()
                .iter()
                .chain(self.continue_index().as_ref())
                .map(|index| &self.books[*index].name)
                .collect();
            if let Some(position) = self
                .previews
                .iter()
                .position(|(name, _)| !shown.contains(&name))
            {
                self.previews.remove(position);
            }
        }
        if !self.query.trim().is_empty() {
            self.rebuild_view();
        }
        let index = self.books.iter().position(|book| book.name == request.name);
        self.settings.is_none()
            && index.is_some_and(|index| {
                self.visible().contains(&index)
                    || (self.shows_card() && self.continue_index() == Some(index))
            })
    }

    pub fn preferences(&self) -> ReadingPreferences {
        self.preferences
    }

    pub fn book(&self, index: usize) -> Option<&BookEntry> {
        self.books.get(index)
    }

    /// The embedded title when known, otherwise the file name without extension.
    pub fn display_title(&self, index: usize) -> Option<String> {
        let book = self.books.get(index)?;
        let embedded = self
            .text(index)
            .and_then(|text| text.title.clone())
            .filter(|title| !title.trim().is_empty());
        Some(embedded.unwrap_or_else(|| book.stem()))
    }

    /// Whether book `index` is still a regular file in the books folder (it may have been
    /// removed since the list was read). Never modifies anything.
    pub fn available(&self, index: usize, paths: &ReaderPaths) -> bool {
        self.books
            .get(index)
            .and_then(|book| paths.book(&book.name).ok())
            .and_then(|path| fs::symlink_metadata(path).ok())
            .is_some_and(|info| info.file_type().is_file())
    }

    pub fn report(&mut self, message: String) {
        self.message = Some(message);
    }

    pub fn navigate(&mut self, action: LibraryAction, paths: &ReaderPaths) -> Redraw {
        if let Some(panel) = self.settings.as_mut() {
            let LibraryAction::Settings(action) = action else {
                return Redraw::None;
            };
            return match panel.apply(action) {
                SettingsOutcome::Edited => Redraw::Partial,
                SettingsOutcome::Cancel => {
                    self.settings = None;
                    Redraw::Full
                }
                SettingsOutcome::Apply(next) => match preferences::save(paths, next) {
                    Ok(()) => {
                        self.preferences = next;
                        self.preference_error = false;
                        self.message = None;
                        self.settings = None;
                        Redraw::Full
                    }
                    Err(error) => {
                        eprintln!("reading_preferences_save_failed detail={error}");
                        self.preference_error = true;
                        panel.set_error(true);
                        Redraw::Partial
                    }
                },
            };
        }
        if let Some(editor) = self.search.as_mut() {
            let LibraryAction::Key(key) = action else {
                return Redraw::None;
            };
            return match key {
                EditorKey::Submit => {
                    self.search = None;
                    self.query = self.query.trim().to_owned();
                    self.rebuild_view();
                    Redraw::Full
                }
                EditorKey::Cancel => {
                    self.search = None;
                    self.query.clear();
                    self.page = 0;
                    self.rebuild_view();
                    Redraw::Full
                }
                key => {
                    let _ = editor.apply(key);
                    if editor.text() != self.query {
                        self.query = editor.text().to_owned();
                        self.page = 0;
                        self.rebuild_view();
                    }
                    Redraw::Partial
                }
            };
        }
        match action {
            LibraryAction::ReadingSettings => {
                self.settings = Some(SettingsPanel::new(self.preferences));
                Redraw::Full
            }
            LibraryAction::Search => {
                self.search = Some(TitleEditor::new(&self.query));
                self.page = 0;
                self.rebuild_view();
                Redraw::Full
            }
            LibraryAction::ClearSearch => {
                self.query.clear();
                self.page = 0;
                self.rebuild_view();
                Redraw::Partial
            }
            LibraryAction::Filter(filter) if filter != self.filter => {
                self.filter = filter;
                self.page = 0;
                self.rebuild_view();
                Redraw::Partial
            }
            LibraryAction::CycleSort => {
                self.sort = self.sort.next();
                self.page = 0;
                self.rebuild_view();
                Redraw::Partial
            }
            LibraryAction::Refresh => {
                self.refresh(paths);
                Redraw::Full
            }
            LibraryAction::Previous if self.page > 0 => {
                self.page -= 1;
                Redraw::Full
            }
            LibraryAction::Next if self.page + 1 < self.pages() => {
                self.page += 1;
                Redraw::Full
            }
            _ => Redraw::None,
        }
    }

    pub fn gesture(&self, geo: &FbGeometry, gesture: Gesture) -> Option<LibraryAction> {
        match gesture {
            Gesture::Tap { start, end } => {
                let action = self.hit(geo, start)?;
                (self.hit(geo, end) == Some(action)).then_some(action)
            }
            Gesture::Swipe { start, end } => {
                if self.settings.is_some() || self.search.is_some() {
                    return None;
                }
                let layout = Layout::new(geo).ok()?;
                let bounds = layout.content;
                let edge = geo.xres * 8 / 100;
                if !bounds.contains(start.x, start.y)
                    || !bounds.contains(end.x, end.y)
                    || start.x < edge
                    || start.x >= geo.xres - edge
                {
                    return None;
                }
                if end.x < start.x && self.page + 1 < self.pages() {
                    Some(LibraryAction::Next)
                } else if end.x > start.x && self.page > 0 {
                    Some(LibraryAction::Previous)
                } else {
                    None
                }
            }
        }
    }

    fn filter_actions(&self) -> [(LibraryAction, String); 6] {
        let last = if self.query.trim().is_empty() {
            (LibraryAction::Refresh, "REFRESH".to_owned())
        } else {
            (LibraryAction::ClearSearch, "CLEAR".to_owned())
        };
        [
            (LibraryAction::Filter(None), "ALL".into()),
            (LibraryAction::Filter(Some(Format::Epub)), "EPUB".into()),
            (LibraryAction::Filter(Some(Format::Pdf)), "PDF".into()),
            (LibraryAction::Filter(Some(Format::Cbz)), "CBZ".into()),
            (LibraryAction::CycleSort, self.sort.label().into()),
            last,
        ]
    }

    pub fn hit(&self, geo: &FbGeometry, p: UiPoint) -> Option<LibraryAction> {
        if let Some(panel) = &self.settings {
            return panel.hit(geo, p).map(LibraryAction::Settings);
        }
        let layout = Layout::new(geo).ok()?;
        if let Some(editor) = &self.search {
            if let Some(key) = KeyboardLayout::docked(geo, editor.symbols()).hit(p) {
                return Some(LibraryAction::Key(key));
            }
            return self
                .visible()
                .iter()
                .enumerate()
                .find(|(slot, _)| layout.search_slot(*slot).contains(p.x, p.y))
                .map(|(_, index)| LibraryAction::Open(*index));
        }
        for (rect, action) in [
            (layout.top[0], LibraryAction::Notebooks),
            (layout.top[1], LibraryAction::Search),
            (layout.top[2], LibraryAction::ReadingSettings),
            (layout.previous, LibraryAction::Previous),
            (layout.next, LibraryAction::Next),
        ] {
            if rect.contains(p.x, p.y) {
                return Some(action);
            }
        }
        for (slot, (action, _)) in self.filter_actions().into_iter().enumerate() {
            if layout.filter_slot(slot).contains(p.x, p.y) {
                return Some(action);
            }
        }
        let first = usize::from(self.shows_card());
        if first == 1 && layout.slot(0).contains(p.x, p.y) {
            return self.continue_index().map(LibraryAction::Open);
        }
        self.visible()
            .iter()
            .enumerate()
            .find(|(row, _)| layout.slot(first + row).contains(p.x, p.y))
            .map(|(_, index)| LibraryAction::Open(*index))
    }

    pub fn paint(&self, fb: &mut [u8], geo: &FbGeometry) -> Result<(), String> {
        let layout = Layout::new(geo)?;
        let mut canvas = Canvas::new(fb, geo)?;
        if let Some(panel) = &self.settings {
            return panel.paint(&mut canvas, geo);
        }
        canvas.fill_all(WHITE);
        let scale = layout.unit;
        let small = scale.saturating_sub(3).max(2);
        if let Some(editor) = &self.search {
            self.paint_search_field(&mut canvas, &layout, scale, small);
            for (slot, index) in self.visible().iter().enumerate() {
                self.paint_book(&mut canvas, layout.search_slot(slot), *index, scale, small);
            }
            let keyboard = KeyboardLayout::docked(geo, editor.symbols());
            crate::keyboard::paint_docked_search_keys(&mut canvas, &keyboard, editor);
            return Ok(());
        }

        let query = self.query.trim();
        let search_label = if query.is_empty() {
            "SEARCH".to_owned()
        } else {
            format!("\"{query}\"")
        };
        for (rect, text) in layout
            .top
            .iter()
            .zip(["NOTEBOOKS", &search_label, "SETTINGS"])
        {
            canvas.frame(*rect, 2, BLACK);
            label::draw_line(
                &mut canvas,
                rect.inset(8),
                scale,
                text,
                BLACK,
                Align::Center,
            );
        }
        for (slot, (action, text)) in self.filter_actions().iter().enumerate() {
            let rect = layout.filter_slot(slot);
            let selected =
                matches!(action, LibraryAction::Filter(filter) if *filter == self.filter);
            let (background, ink) = if selected {
                (BLACK, WHITE)
            } else {
                (WHITE, BLACK)
            };
            canvas.fill(rect.inset(2), background);
            canvas.frame(rect.inset(2), 2, BLACK);
            let fit = crate::ui_gfx::scale_to_fit(text, small, 1, rect.w.saturating_sub(16));
            canvas.text_centered(rect.inset(4), fit, text, ink);
        }

        let first = usize::from(self.shows_card());
        if let Some(index) = self.continue_index().filter(|_| first == 1) {
            self.paint_card(&mut canvas, layout.slot(0), index, scale, small);
        }
        for (row, index) in self.visible().iter().enumerate() {
            self.paint_book(&mut canvas, layout.slot(first + row), *index, scale, small);
        }

        let empty = if self.books.is_empty() {
            "No books yet. Copy PDF, EPUB or CBZ files to the books folder."
        } else if self.view.is_empty() {
            "No books match this search or filter."
        } else if self.activity_error {
            "Reading history could not be read."
        } else {
            ""
        };
        let message = self.message.as_deref().unwrap_or(empty);
        label::draw_line(
            &mut canvas,
            layout.message,
            small,
            message,
            BLACK,
            Align::Center,
        );
        for (rect, text, enabled) in [
            (layout.previous, "PREV", self.page > 0),
            (layout.next, "NEXT", self.page + 1 < self.pages()),
        ] {
            let ink = if enabled { BLACK } else { GRAY };
            canvas.frame(rect, 2, ink);
            canvas.text_centered(rect.inset(4), scale, text, ink);
        }
        let pager = format!(
            "{}/{} · {} BOOKS",
            self.page + 1,
            self.pages(),
            self.view.len()
        );
        let fit = crate::ui_gfx::scale_to_fit(&pager, scale, 1, layout.pager.w);
        canvas.text_centered(layout.pager, fit, &pager, BLACK);
        Ok(())
    }

    fn paint_search_field(&self, canvas: &mut Canvas<'_>, layout: &Layout, scale: u32, small: u32) {
        let field = layout.search_field;
        canvas.frame(field, 4, BLACK);
        let inner = field.inset(16);
        let count = format!("{} FOUND", self.view.len());
        let count_w = text_width(&count, small);
        canvas.text(
            inner.right().saturating_sub(count_w),
            inner.y + inner.h.saturating_sub(GLYPH_H * small) / 2,
            small,
            &count,
            GRAY,
        );
        let text_room = Rect::new(
            inner.x,
            inner.y,
            inner.w.saturating_sub(count_w + 3 * scale),
            inner.h,
        );
        let shown = if self.query.is_empty() {
            "Search titles and file names".to_owned()
        } else {
            self.query.clone()
        };
        let ink = if self.query.is_empty() { GRAY } else { BLACK };
        let width = label::draw_line(canvas, text_room, scale, &shown, ink, Align::Left);
        let caret_x = if self.query.is_empty() {
            inner.x
        } else {
            inner.x + width + scale
        };
        canvas.fill(
            Rect::new(
                caret_x.min(text_room.right()),
                inner.y + inner.h / 6,
                6,
                inner.h * 2 / 3,
            ),
            BLACK,
        );
    }

    fn paint_cover(&self, canvas: &mut Canvas<'_>, cover: Rect, index: usize, small: u32) {
        let book = &self.books[index];
        match self.preview(index) {
            Some(Some(Preview {
                thumbnail: Some(thumb),
                ..
            })) => {
                let invert = book.format == Format::Cbz && self.preferences.invert_comics;
                paint_thumbnail(canvas, cover, thumb, invert);
            }
            state => {
                // Placeholder: the format, and why there is no cover once that is known.
                canvas.fill(cover, WHITE);
                canvas.frame(cover, 3, GRAY);
                let label = book.format.label();
                let fit =
                    crate::ui_gfx::scale_to_fit(label, small + 2, 1, cover.w.saturating_sub(12));
                canvas.text_centered(cover, fit, label, BLACK);
                let note = match state {
                    Some(None) => "UNREADABLE",
                    Some(Some(_)) => "NO COVER",
                    None => "",
                };
                let note_rect = Rect::new(
                    cover.x,
                    cover.bottom().saturating_sub(cover.h / 4),
                    cover.w,
                    cover.h / 5,
                );
                let fit = crate::ui_gfx::scale_to_fit(note, small, 1, cover.w.saturating_sub(8));
                canvas.text_centered(note_rect, fit, note, GRAY);
            }
        }
    }

    fn meta_line(&self, index: usize) -> String {
        let book = &self.books[index];
        match self.text(index).and_then(|text| text.author.as_deref()) {
            Some(author) => format!("{author} · {}", book.format.label()),
            None => book.format.label().to_owned(),
        }
    }

    fn paint_progress(canvas: &mut Canvas<'_>, rect: Rect, progress: Progress, small: u32) {
        let percent = progress.percent();
        let label = format!("{percent}%");
        let label_w = text_width("100%", small);
        let bar = Rect::new(
            rect.x,
            rect.y + rect.h / 2 - 4,
            rect.w.saturating_sub(label_w + 4 * small),
            8,
        );
        canvas.frame(bar, 2, BLACK);
        let filled = (u64::from(bar.w) * u64::from(percent) / 100) as u32;
        canvas.fill(Rect::new(bar.x, bar.y, filled, bar.h), BLACK);
        canvas.text(
            bar.right() + 2 * small,
            rect.y + rect.h.saturating_sub(GLYPH_H * small) / 2,
            small,
            &label,
            BLACK,
        );
    }

    fn paint_book(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        index: usize,
        scale: u32,
        small: u32,
    ) {
        canvas.frame(rect, 2, GRAY);
        let cover = Rect::new(rect.x + 6, rect.y + 6, rect.h * 5 / 7, rect.h - 12);
        self.paint_cover(canvas, cover, index, small);
        let text = Rect::new(
            cover.right() + 16,
            rect.y + 6,
            rect.right().saturating_sub(cover.right() + 28),
            rect.h - 12,
        );
        let line = text.h / 3;
        let title = self.display_title(index).unwrap_or_default();
        label::draw_line(
            canvas,
            Rect::new(text.x, text.y, text.w, line),
            scale,
            &title,
            BLACK,
            Align::Left,
        );
        let meta = self.meta_line(index);
        label::draw_line(
            canvas,
            Rect::new(text.x, text.y + line, text.w, line),
            small,
            &meta,
            GRAY,
            Align::Left,
        );
        if let Some(progress) = self.books[index]
            .reading
            .and_then(|reading| reading.progress)
        {
            Self::paint_progress(
                canvas,
                Rect::new(text.x, text.y + 2 * line, text.w, line),
                progress,
                small,
            );
        }
    }

    fn paint_card(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        index: usize,
        scale: u32,
        small: u32,
    ) {
        canvas.frame(rect, 4, BLACK);
        let cover = Rect::new(rect.x + 8, rect.y + 8, rect.h * 5 / 7, rect.h - 16);
        self.paint_cover(canvas, cover, index, small);
        let text = Rect::new(
            cover.right() + 16,
            rect.y + 8,
            rect.right().saturating_sub(cover.right() + 28),
            rect.h - 16,
        );
        let line = text.h / 4;
        canvas.text(
            text.x,
            text.y + line.saturating_sub(GLYPH_H * small) / 2,
            small,
            "CONTINUE READING",
            GRAY,
        );
        let title = self.display_title(index).unwrap_or_default();
        label::draw_line(
            canvas,
            Rect::new(text.x, text.y + line, text.w, line),
            scale,
            &title,
            BLACK,
            Align::Left,
        );
        let meta = self.meta_line(index);
        label::draw_line(
            canvas,
            Rect::new(text.x, text.y + 2 * line, text.w, line),
            small,
            &meta,
            GRAY,
            Align::Left,
        );
        if let Some(progress) = self.books[index]
            .reading
            .and_then(|reading| reading.progress)
        {
            Self::paint_progress(
                canvas,
                Rect::new(text.x, text.y + 3 * line, text.w, line),
                progress,
                small,
            );
        }
    }
}

/// Compares names case-insensitively with digit runs as numbers ("Vol 2" < "Vol 10").
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut digits = String::new();
                    while let Some(ch) = chars.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(ch);
                        chars.next();
                    }
                    digits
                };
                let (x, y) = (take(&mut a), take(&mut b));
                let (tx, ty) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                let order = tx.len().cmp(&ty.len()).then_with(|| tx.cmp(ty));
                if order != Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                a.next();
                b.next();
            }
        }
    }
}

fn paint_thumbnail(canvas: &mut Canvas<'_>, rect: Rect, thumb: &Thumbnail, invert: bool) {
    if !thumb.valid() || rect.w == 0 || rect.h == 0 {
        return;
    }
    // Scale to fit the cover box (up or down), keeping the aspect ratio.
    let (width, height) = if u64::from(rect.w) * u64::from(thumb.height)
        <= u64::from(rect.h) * u64::from(thumb.width)
    {
        (rect.w, (rect.w * thumb.height / thumb.width).max(1))
    } else {
        ((rect.h * thumb.width / thumb.height).max(1), rect.h)
    };
    let left = rect.x + (rect.w - width) / 2;
    let top = rect.y + (rect.h - height) / 2;
    for y in 0..height {
        for x in 0..width {
            let source_y = y * thumb.height / height;
            let source_x = x * thumb.width / width;
            let index = (source_y * thumb.width + source_x) as usize;
            let value = thumb.pixels[index];
            canvas.put(left + x, top + y, if invert { !value } else { value });
        }
    }
}

struct Layout {
    /// NOTEBOOKS, SEARCH, SETTINGS.
    top: [Rect; 3],
    filters: Rect,
    /// The book slots (CONTINUE READING card and rows).
    content: Rect,
    slot_height: u32,
    search_field: Rect,
    previous: Rect,
    pager: Rect,
    next: Rect,
    message: Rect,
    unit: u32,
}

impl Layout {
    fn new(geo: &FbGeometry) -> Result<Self, String> {
        if geo.xres < 240 || geo.yres < 480 {
            return Err("book library viewport too small".into());
        }
        let margin = geo.xres / 32;
        let width = geo.xres - 2 * margin;
        let bar = geo.yres / 14;
        let gap = margin / 2;
        let third = width / 3;
        let top = [0, 1, 2].map(|i| {
            let w = if i == 2 { width - 2 * third } else { third };
            Rect::new(margin + i * third, margin, w, bar)
        });
        let filters = Rect::new(margin, margin + bar + gap, width, bar * 3 / 4);
        let pager_y = geo.yres - margin - bar;
        let message_h = bar * 2 / 3;
        let message = Rect::new(margin, pager_y - message_h - gap / 2, width, message_h);
        let content_top = filters.bottom() + gap;
        let content_bottom = message.y.saturating_sub(gap / 2);
        let slot_height = content_bottom.saturating_sub(content_top) / SLOTS as u32;
        Ok(Self {
            top,
            filters,
            content: Rect::new(margin, content_top, width, slot_height * SLOTS as u32),
            slot_height,
            search_field: Rect::new(margin, margin, width, bar),
            previous: Rect::new(margin, pager_y, third, bar),
            pager: Rect::new(margin + third, pager_y, third, bar),
            next: Rect::new(margin + 2 * third, pager_y, width - 2 * third, bar),
            message,
            unit: (geo.xres / 220).clamp(1, 8),
        })
    }

    /// Book slot `slot` (0 = top), with a small gap below.
    fn slot(&self, slot: usize) -> Rect {
        Rect::new(
            self.content.x,
            self.content.y + slot as u32 * self.slot_height,
            self.content.w,
            self.slot_height.saturating_sub(8),
        )
    }

    /// Book slot `slot` while the search keyboard is open (below the search field).
    fn search_slot(&self, slot: usize) -> Rect {
        let top = self.search_field.bottom() + (self.filters.y - self.top[0].bottom());
        Rect::new(
            self.content.x,
            top + slot as u32 * self.slot_height,
            self.content.w,
            self.slot_height.saturating_sub(8),
        )
    }

    fn filter_slot(&self, slot: usize) -> Rect {
        let count = 6;
        let w = self.filters.w / count;
        let width = if slot as u32 + 1 == count {
            self.filters.w - (count - 1) * w
        } else {
            w
        };
        Rect::new(
            self.filters.x + slot as u32 * w,
            self.filters.y,
            width,
            self.filters.h,
        )
    }
}

#[cfg(test)]
mod tests;
