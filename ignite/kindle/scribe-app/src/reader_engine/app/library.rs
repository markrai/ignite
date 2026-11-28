use std::fs;
use std::path::PathBuf;

use kindle_platform::FbGeometry;

use super::ReaderPaths;
use crate::ui_gfx::{Canvas, Rect, UiPoint, BLACK, GRAY, WHITE};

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
}

pub struct BookList {
    books: Vec<BookEntry>,
    page: usize,
    message: Option<String>,
}

impl BookList {
    pub fn new(paths: &ReaderPaths) -> Self {
        let mut list = Self {
            books: Vec::new(),
            page: 0,
            message: None,
        };
        list.refresh(paths);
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
        match action {
            LibraryAction::Refresh => self.refresh(paths),
            LibraryAction::Previous => self.page = self.page.saturating_sub(1),
            LibraryAction::Next => self.page = (self.page + 1).min(self.pages() - 1),
            _ => {}
        }
    }

    fn layout(&self, geo: &FbGeometry) -> Result<Layout, String> {
        Layout::new(geo)
    }

    pub fn hit(&self, geo: &FbGeometry, p: UiPoint) -> Option<LibraryAction> {
        let layout = self.layout(geo).ok()?;
        for (rect, action) in [
            (layout.back, LibraryAction::Notebooks),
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
        for (rect, label) in [
            (layout.back, "NOTEBOOKS"),
            (layout.refresh, "REFRESH"),
            (layout.previous, "PREV"),
            (layout.next, "NEXT"),
        ] {
            canvas.frame(rect, 2, BLACK);
            canvas.text_centered(rect.inset(4), scale, label, BLACK);
        }
        canvas.text_centered(layout.title, scale, "BOOKS", BLACK);
        let pager = format!("{}/{}", self.page + 1, self.pages());
        canvas.text_centered(layout.pager, scale, &pager, BLACK);
        for row in 0..ROWS {
            let Some(book) = self.books.get(self.page * ROWS + row) else {
                break;
            };
            let rect = layout.row(row);
            let cover = Rect::new(rect.x + 4, rect.y + 4, rect.h / 2, rect.h - 8);
            canvas.frame(rect, 2, GRAY);
            canvas.fill(cover, GRAY);
            canvas.text_centered(cover, scale, book.format.label(), BLACK);
            let text = Rect::new(
                cover.right() + 8,
                rect.y,
                rect.right().saturating_sub(cover.right() + 12),
                rect.h,
            );
            canvas.text_centered(text, scale, &book.title, BLACK);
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
