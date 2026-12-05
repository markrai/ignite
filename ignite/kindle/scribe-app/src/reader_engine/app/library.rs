use std::fs;
use std::path::PathBuf;

use kindle_platform::FbGeometry;

use super::gesture::Gesture;
use super::preferences::{self, FontSize, Margins, ReadingPreferences};
use super::ReaderPaths;
use crate::ui_gfx::{Canvas, Rect, UiPoint, BLACK, GRAY, WHITE};

pub mod preview;
use preview::{Preview, Request, Response, Thumbnail};

const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_BOOKS: usize = 512;
const ROWS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Pdf,
    Epub,
    Cbz,
}

impl Format {
    fn from_path(path: &std::path::Path) -> Option<Self> {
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

#[derive(Debug, PartialEq, Eq)]
pub struct BookEntry {
    pub name: PathBuf,
    pub title: String,
    pub format: Format,
}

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
        if !entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_file()
        {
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
        });
    }
    books.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(books)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryAction {
    Notebooks,
    Refresh,
    Previous,
    Next,
    Open(usize),
    ReadingSettings,
    SetFont(FontSize),
    SetMargins(Margins),
    SetInvertComics(bool),
    ResetSettings,
    ApplySettings,
    CancelSettings,
}

pub struct BookList {
    books: Vec<BookEntry>,
    page: usize,
    message: Option<String>,
    generation: u64,
    previews: [Option<Preview>; ROWS],
    attempted: [bool; ROWS],
    preferences: ReadingPreferences,
    draft: Option<ReadingPreferences>,
    preference_error: bool,
}

impl BookList {
    pub fn new(paths: &ReaderPaths) -> Self {
        let loaded = preferences::load(paths);
        let mut list = Self {
            books: Vec::new(),
            page: 0,
            message: None,
            generation: 0,
            previews: std::array::from_fn(|_| None),
            attempted: [false; ROWS],
            preferences: loaded.as_ref().copied().unwrap_or_default(),
            draft: None,
            preference_error: loaded.is_err(),
        };
        list.refresh(paths);
        if list.preference_error {
            list.report("Reading settings could not be loaded; using defaults.".into());
        }
        list
    }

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
        self.page = self.page.min(self.pages() - 1);
        self.reset_previews();
    }

    fn reset_previews(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.previews = std::array::from_fn(|_| None);
        self.attempted = [false; ROWS];
    }

    pub fn next_preview(&mut self) -> Option<Request> {
        if self.draft.is_some() {
            return None;
        }
        for row in 0..ROWS {
            let index = self.page * ROWS + row;
            let book = self.books.get(index)?;
            if !self.attempted[row] {
                self.attempted[row] = true;
                return Some(Request {
                    generation: self.generation,
                    index,
                    name: book.name.clone(),
                });
            }
        }
        None
    }

    pub fn apply_preview(&mut self, response: Response) -> bool {
        let request = response.request;
        if request.generation != self.generation
            || self.books.get(request.index).map(|book| &book.name) != Some(&request.name)
        {
            return false;
        }
        let Some(row) = request.index.checked_sub(self.page * ROWS) else {
            return false;
        };
        if row >= ROWS || !self.attempted[row] {
            return false;
        }
        self.previews[row] = response.preview;
        self.draft.is_none() && self.previews[row].is_some()
    }

    pub fn preferences(&self) -> ReadingPreferences {
        self.preferences
    }

    pub fn book(&self, index: usize) -> Option<&BookEntry> {
        self.books.get(index)
    }

    pub fn report(&mut self, message: String) {
        self.message = Some(message);
    }

    fn pages(&self) -> usize {
        self.books.len().div_ceil(ROWS).max(1)
    }

    pub fn navigate(&mut self, action: LibraryAction, paths: &ReaderPaths) {
        if let Some(draft) = self.draft.as_mut() {
            match action {
                LibraryAction::SetFont(font) => draft.font = font,
                LibraryAction::SetMargins(margins) => draft.margins = margins,
                LibraryAction::SetInvertComics(invert) => draft.invert_comics = invert,
                LibraryAction::ResetSettings => *draft = ReadingPreferences::default(),
                LibraryAction::CancelSettings => self.draft = None,
                LibraryAction::ApplySettings => {
                    let next = *draft;
                    match preferences::save(paths, next) {
                        Ok(()) => {
                            self.preferences = next;
                            self.preference_error = false;
                            self.message = None;
                            self.draft = None;
                        }
                        Err(error) => {
                            eprintln!("reading_preferences_save_failed detail={error}");
                            self.preference_error = true;
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        if action == LibraryAction::ReadingSettings {
            self.draft = Some(self.preferences);
            return;
        }
        let old_page = self.page;
        match action {
            LibraryAction::Refresh => self.refresh(paths),
            LibraryAction::Previous => self.page = self.page.saturating_sub(1),
            LibraryAction::Next => self.page = (self.page + 1).min(self.pages() - 1),
            _ => {}
        }
        if self.page != old_page && action != LibraryAction::Refresh {
            self.reset_previews();
        }
    }

    fn layout(&self, geo: &FbGeometry) -> Result<Layout, String> {
        Layout::new(geo)
    }

    pub fn gesture(&self, geo: &FbGeometry, gesture: Gesture) -> Option<LibraryAction> {
        match gesture {
            Gesture::Tap { start, end } => {
                let action = self.hit(geo, start)?;
                (self.hit(geo, end) == Some(action)).then_some(action)
            }
            Gesture::Swipe { start, end } => {
                if self.draft.is_some() {
                    return None;
                }
                let layout = self.layout(geo).ok()?;
                let bounds = Rect::new(
                    layout.margin,
                    layout.row_top,
                    layout.width,
                    layout.row_height * ROWS as u32,
                );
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

    pub fn hit(&self, geo: &FbGeometry, p: UiPoint) -> Option<LibraryAction> {
        let layout = self.layout(geo).ok()?;
        if self.draft.is_some() {
            return settings_controls(&layout)
                .into_iter()
                .find_map(|(rect, action, _)| rect.contains(p.x, p.y).then_some(action));
        }
        for (rect, action) in [
            (layout.back, LibraryAction::Notebooks),
            (layout.title, LibraryAction::ReadingSettings),
            (layout.refresh, LibraryAction::Refresh),
            (layout.previous, LibraryAction::Previous),
            (layout.next, LibraryAction::Next),
        ] {
            if rect.contains(p.x, p.y) {
                return Some(action);
            }
        }
        for row in 0..ROWS {
            let index = self.page * ROWS + row;
            if index < self.books.len() && layout.row(row).contains(p.x, p.y) {
                return Some(LibraryAction::Open(index));
            }
        }
        None
    }

    pub fn paint(&self, fb: &mut [u8], geo: &FbGeometry) -> Result<(), String> {
        let layout = self.layout(geo)?;
        let mut canvas = Canvas::new(fb, geo)?;
        canvas.fill_all(WHITE);
        let scale = layout.unit.max(1);
        if let Some(draft) = self.draft {
            paint_settings(&mut canvas, &layout, draft, self.preference_error);
            return Ok(());
        }
        for (rect, label) in [
            (layout.back, "NOTEBOOKS"),
            (layout.refresh, "REFRESH"),
            (layout.previous, "PREV"),
            (layout.next, "NEXT"),
        ] {
            canvas.frame(rect, 2, BLACK);
            canvas.text_centered(rect.inset(4), scale, label, BLACK);
        }
        canvas.frame(layout.title, 2, BLACK);
        canvas.text_centered(layout.title.inset(4), scale, "SETTINGS", BLACK);
        let pager = format!("{}/{}", self.page + 1, self.pages());
        canvas.text_centered(layout.pager, scale, &pager, BLACK);
        for row in 0..ROWS {
            let Some(book) = self.books.get(self.page * ROWS + row) else {
                break;
            };
            let rect = layout.row(row);
            let cover = Rect::new(rect.x + 4, rect.y + 4, rect.h / 2, rect.h - 8);
            canvas.frame(rect, 2, GRAY);
            let preview = self.previews[row].as_ref();
            if let Some(thumb) = preview.and_then(|preview| preview.thumbnail.as_ref()) {
                let invert = book.format == Format::Cbz && self.preferences.invert_comics;
                paint_thumbnail(&mut canvas, cover, thumb, invert);
            } else {
                canvas.fill(cover, GRAY);
                canvas.text_centered(cover, scale, book.format.label(), BLACK);
            }
            let text = Rect::new(
                cover.right() + 8,
                rect.y,
                rect.right().saturating_sub(cover.right() + 12),
                rect.h,
            );
            let title = preview
                .and_then(|preview| preview.title.as_deref())
                .unwrap_or(&book.title);
            let author = preview.and_then(|preview| preview.author.as_deref());
            let meta = author.map_or_else(
                || book.format.label().to_owned(),
                |author| format!("{author} | {}", book.format.label()),
            );
            let half = text.h / 2;
            let title_rect = Rect::new(text.x, text.y, text.w, half);
            let meta_rect = Rect::new(text.x, text.y + half, text.w, text.h - half);
            canvas.text_centered(title_rect, scale, title, BLACK);
            canvas.text_centered(meta_rect, (scale / 2).max(1), &meta, GRAY);
        }
        let message = self.message.as_deref().unwrap_or(if self.books.is_empty() {
            "No PDF, EPUB or CBZ books found."
        } else {
            ""
        });
        canvas.text_centered(layout.message, scale, message, BLACK);
        Ok(())
    }
}

fn settings_controls(layout: &Layout) -> Vec<(Rect, LibraryAction, &'static str)> {
    let mut controls = vec![
        (layout.back, LibraryAction::CancelSettings, "CANCEL"),
        (layout.refresh, LibraryAction::ApplySettings, "APPLY"),
        (layout.pager, LibraryAction::ResetSettings, "RESET"),
    ];
    for (row, count) in [(1, FontSize::ALL.len()), (3, Margins::ALL.len())] {
        let band = layout.row(row);
        let width = band.w / count as u32;
        for index in 0..count {
            let rect = Rect::new(band.x + index as u32 * width, band.y, width, band.h);
            let (action, label) = if row == 1 {
                let font = FontSize::ALL[index];
                (LibraryAction::SetFont(font), font.label())
            } else {
                let margins = Margins::ALL[index];
                (LibraryAction::SetMargins(margins), margins.label())
            };
            controls.push((rect, action, label));
        }
    }
    let toggle = invert_toggle(layout);
    let width = toggle.w / 2;
    for (index, (invert, label)) in [(false, "OFF"), (true, "ON")].into_iter().enumerate() {
        let rect = Rect::new(toggle.x + index as u32 * width, toggle.y, width, toggle.h);
        controls.push((rect, LibraryAction::SetInvertComics(invert), label));
    }
    controls
}

/// Right half of settings row 4: the OFF/ON comic inversion toggle.
fn invert_toggle(layout: &Layout) -> Rect {
    let band = layout.row(4);
    let half = band.w / 2;
    Rect::new(band.x + half, band.y, band.w - half, band.h)
}

fn paint_settings(
    canvas: &mut Canvas<'_>,
    layout: &Layout,
    draft: ReadingPreferences,
    error: bool,
) {
    let scale = layout.unit;
    canvas.text_centered(layout.title, scale, "SETTINGS", BLACK);
    canvas.text_centered(layout.row(0), scale, "EPUB FONT SIZE", BLACK);
    canvas.text_centered(layout.row(2), scale, "EPUB MARGINS", BLACK);
    let band = layout.row(4);
    let label = Rect::new(band.x, band.y, band.w / 2, band.h);
    canvas.text_centered(label, scale, "INVERT COMICS", BLACK);
    canvas.text_centered(layout.row(5), scale, "Applies when a book opens", BLACK);
    for (rect, action, label) in settings_controls(layout) {
        let selected = match action {
            LibraryAction::SetFont(font) => draft.font == font,
            LibraryAction::SetMargins(margins) => draft.margins == margins,
            LibraryAction::SetInvertComics(invert) => draft.invert_comics == invert,
            _ => false,
        };
        canvas.frame(rect, 2, BLACK);
        if selected {
            canvas.fill(rect.inset(3), BLACK);
        }
        canvas.text_centered(
            rect.inset(5),
            scale,
            label,
            if selected { WHITE } else { BLACK },
        );
    }
    if error {
        canvas.text_centered(
            layout.message,
            scale,
            "Settings not saved or unreadable",
            BLACK,
        );
    }
}

fn paint_thumbnail(canvas: &mut Canvas<'_>, rect: Rect, thumb: &Thumbnail, invert: bool) {
    if !thumb.valid() {
        return;
    }
    let width = rect.w.min(thumb.width);
    let height = rect.h.min(thumb.height);
    let (width, height) = if width * thumb.height <= height * thumb.width {
        (width, (width * thumb.height / thumb.width).max(1))
    } else {
        ((height * thumb.width / thumb.height).max(1), height)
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
    back: Rect,
    refresh: Rect,
    title: Rect,
    previous: Rect,
    next: Rect,
    pager: Rect,
    message: Rect,
    width: u32,
    row_height: u32,
    row_top: u32,
    margin: u32,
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
        let third = width / 3;
        let row_top = margin + bar;
        let footer = geo.yres - margin - 2 * bar;
        let row_height = (footer - row_top) / ROWS as u32;
        Ok(Self {
            back: Rect::new(margin, margin, third, bar),
            title: Rect::new(margin + third, margin, third, bar),
            refresh: Rect::new(margin + 2 * third, margin, third, bar),
            previous: Rect::new(margin, footer + bar, third, bar),
            pager: Rect::new(margin + third, footer + bar, third, bar),
            next: Rect::new(margin + 2 * third, footer + bar, third, bar),
            message: Rect::new(margin, footer, width, bar),
            width,
            row_height,
            row_top,
            margin,
            unit: (geo.xres / 220).clamp(1, 8),
        })
    }

    fn row(&self, row: usize) -> Rect {
        Rect::new(
            self.margin,
            self.row_top + row as u32 * self.row_height,
            self.width,
            self.row_height - 4,
        )
    }
}

#[cfg(test)]
mod tests;
