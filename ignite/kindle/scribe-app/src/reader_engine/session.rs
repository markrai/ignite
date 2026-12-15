use std::path::Path;

use super::fixed::{Frame, Placement};
use super::location::{PositionStore, PositionStoreError, Restore, SavedPosition};
use super::typography::TextStyle;
use super::{Book, ContentsEntry, GrayPage, PageLink, ReaderError};

/// Content crops remembered per session (fixed layouts with cropping on), most recent last.
const CROP_CACHE_PAGES: usize = 16;

/// Page geometry and typography of a reflowable document. Fixed-layout documents ignore it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageLayout {
    pub width: f32,
    pub height: f32,
    pub em: f32,
    pub style: TextStyle,
}

impl PageLayout {
    fn apply(&self, book: &mut Book) -> Result<(), ReaderError> {
        book.set_style(&self.style)?;
        book.layout(self.width, self.height, self.em)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenStatus {
    New,
    Saved(Restore),
}

impl OpenStatus {
    pub fn suggested_page(&self) -> Option<u32> {
        match self {
            Self::New => Some(0),
            Self::Saved(Restore::Exact { page, .. })
            | Self::Saved(Restore::Relocated { page, .. })
            | Self::Saved(Restore::Fallback { page, .. }) => Some(*page),
            Self::Saved(Restore::Rejected(_)) => None,
        }
    }
}

#[derive(Debug)]
pub enum SessionError {
    Reader(ReaderError),
    Store(PositionStoreError),
    EmptyDocument,
    PageOutOfRange { page: u32, total: u32 },
    NoSelectedPage,
    StaleRender,
    RenderTokenExhausted,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reader(error) => write!(f, "{error}"),
            Self::Store(error) => write!(f, "{error}"),
            Self::EmptyDocument => write!(f, "document has no pages"),
            Self::PageOutOfRange { page, total } => {
                write!(f, "page {page} is outside a {total}-page document")
            }
            Self::NoSelectedPage => write!(f, "no page selected for rendering"),
            Self::StaleRender => write!(f, "render acknowledgment is missing or stale"),
            Self::RenderTokenExhausted => write!(f, "render-token sequence exhausted"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<ReaderError> for SessionError {
    fn from(error: ReaderError) -> Self {
        Self::Reader(error)
    }
}

impl From<PositionStoreError> for SessionError {
    fn from(error: PositionStoreError) -> Self {
        Self::Store(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveStatus {
    NoDisplayedPage,
    ProtectedPosition,
    Unchanged,
    Saved(u64),
}

pub struct RenderedPage {
    pub page: u32,
    pub token: u64,
    pub image: GrayPage,
    /// Where the image sits on the framed page (the whole page for plain renders).
    pub placement: Placement,
    /// Internal links on the page, in the image's pixels (reflowable pages only, FT.5A).
    pub links: Vec<PageLink>,
}

#[derive(Clone)]
enum Source {
    Saved(SavedPosition),
    Page,
    Protected,
}

#[derive(Clone)]
struct Selection {
    page: u32,
    source: Source,
}

pub struct ReaderSession {
    book: Book,
    store: PositionStore,
    status: OpenStatus,
    page_count: u32,
    selected: Option<Selection>,
    rendered: Option<(u64, u32)>,
    displayed: Option<Selection>,
    persisted: Option<SavedPosition>,
    next_token: u64,
    /// Content crops of recently framed pages: bounded, so a long comic never grows it.
    crops: Vec<(u32, Option<mupdf::Rect>)>,
    /// One chapter's page unit starts, for TV spans (FT.4D.2d); cleared on relayout.
    #[cfg(feature = "experimental_roku_cast")]
    span_table: Option<(u32, Vec<u32>)>,
}

impl ReaderSession {
    pub fn open(
        path: impl AsRef<Path>,
        store: PositionStore,
        layout: PageLayout,
    ) -> Result<Self, SessionError> {
        let mut book = Book::open_path_identified(path, None)?;
        layout.apply(&mut book)?;
        let page_count = book.page_count()?;
        if page_count == 0 {
            return Err(SessionError::EmptyDocument);
        }
        let identity = book.identity().ok_or_else(|| {
            SessionError::Reader(ReaderError("identified book has no identity".into()))
        })?;
        let persisted = store.load(&identity)?;
        let status = match &persisted {
            None => OpenStatus::New,
            Some(saved) => OpenStatus::Saved(book.restore(saved)?),
        };
        let selected = match &status {
            OpenStatus::New => Some(Selection {
                page: 0,
                source: Source::Page,
            }),
            OpenStatus::Saved(restore) => selection_for(restore),
        };
        Ok(Self {
            book,
            store,
            status,
            page_count,
            selected,
            rendered: None,
            displayed: None,
            persisted,
            next_token: 0,
            crops: Vec::new(),
            #[cfg(feature = "experimental_roku_cast")]
            span_table: None,
        })
    }

    /// The table of contents for the current layout (reflowable documents only; empty for
    /// fixed layouts and when the outline cannot be read).
    /// The book's content identity and the file stamp it was computed for (`None` while the
    /// file's stamp is too recent to trust for reuse). Used to recognise the book in the library
    /// without hashing it again.
    pub fn known_identity(&self) -> Option<super::KnownIdentity> {
        self.book.known_identity()
    }

    /// The table of contents: EPUB navigation, or a PDF outline (FT.4B). Image archives have
    /// none.
    pub fn contents(&self) -> Vec<ContentsEntry> {
        self.book.contents().unwrap_or_default()
    }

    /// Applies a new layout in place and keeps the reading position: the position of the
    /// displayed page (or, before any page was displayed, the selected one) is anchored under the
    /// old layout and restored under the new one. A protected fallback stays protected. The new
    /// page must be rendered and acknowledged again before it is displayed or saved.
    ///
    /// The caller must not have an unsaved displayed position: the coordinator only relays out
    /// once pending saves are flushed.
    pub fn relayout(&mut self, layout: PageLayout) -> Result<(), SessionError> {
        let current = self.displayed.as_ref().or(self.selected.as_ref());
        let protected = matches!(current.map(|s| &s.source), Some(Source::Protected));
        let anchor = match current {
            Some(Selection {
                source: Source::Saved(position),
                ..
            }) => Some(position.clone()),
            Some(Selection {
                page,
                source: Source::Page,
            }) => Some(self.book.save_position(*page)?),
            Some(Selection {
                source: Source::Protected,
                ..
            }) => self.persisted.clone(),
            None => None,
        };
        self.rendered = None;
        self.displayed = None;
        self.selected = None;
        #[cfg(feature = "experimental_roku_cast")]
        {
            self.span_table = None;
        }
        layout.apply(&mut self.book)?;
        let page_count = self.book.page_count()?;
        if page_count == 0 {
            return Err(SessionError::EmptyDocument);
        }
        self.page_count = page_count;
        self.selected = match anchor {
            None => Some(Selection {
                page: 0,
                source: Source::Page,
            }),
            Some(saved) => match self.book.restore(&saved)? {
                restore @ (Restore::Exact { .. } | Restore::Relocated { .. }) if !protected => {
                    selection_for(&restore)
                }
                Restore::Exact { page, .. }
                | Restore::Relocated { page, .. }
                | Restore::Fallback { page, .. } => Some(Selection {
                    page,
                    source: Source::Protected,
                }),
                Restore::Rejected(_) => Some(Selection {
                    page: 0,
                    source: Source::Protected,
                }),
            },
        };
        Ok(())
    }

    pub fn status(&self) -> &OpenStatus {
        &self.status
    }

    pub fn page_count(&self) -> u32 {
        self.page_count
    }

    pub fn selected_page(&self) -> Option<u32> {
        self.selected.as_ref().map(|selection| selection.page)
    }

    pub fn displayed_page(&self) -> Option<u32> {
        self.displayed.as_ref().map(|displayed| displayed.page)
    }

    pub fn navigate_to(&mut self, page: u32) -> Result<(), SessionError> {
        if page >= self.page_count {
            return Err(SessionError::PageOutOfRange {
                page,
                total: self.page_count,
            });
        }
        if self.selected_page() != Some(page) {
            self.selected = Some(Selection {
                page,
                source: Source::Page,
            });
            self.rendered = None;
        }
        Ok(())
    }

    pub fn render_selected(
        &mut self,
        box_width: u32,
        box_height: u32,
    ) -> Result<RenderedPage, SessionError> {
        self.render_selected_framed(box_width, box_height, &Frame::FIT)
    }

    /// Renders the selected page framed by `frame` (see [`Book::render_page_framed`]). Reflowable
    /// pages are always fitted whole: their layout already matches the screen.
    /// The text page `page` shows, for the TV (FT.4D.2d). `None` for fixed layouts or when the
    /// text cannot be read. The first page of a chapter reads the whole chapter's text once.
    #[cfg(feature = "experimental_roku_cast")]
    pub fn text_span(&mut self, page: u32) -> Option<super::tv::TextSpan> {
        if !self.book.is_reflowable().ok()? {
            return None;
        }
        let (chapter, in_chapter) = self.book.location_of_page(page).ok()?;
        if self.span_table.as_ref().map(|(c, _)| *c) != Some(chapter) {
            self.span_table = Some((chapter, self.book.chapter_unit_starts(chapter).ok()?));
        }
        let (_, starts) = self.span_table.as_ref()?;
        super::tv::span_from(chapter, starts, in_chapter)
    }

    pub fn render_selected_framed(
        &mut self,
        box_width: u32,
        box_height: u32,
        frame: &Frame,
    ) -> Result<RenderedPage, SessionError> {
        self.rendered = None;
        let page = self.selected_page().ok_or(SessionError::NoSelectedPage)?;
        let token = self
            .next_token
            .checked_add(1)
            .ok_or(SessionError::RenderTokenExhausted)?;
        let reflowable = self.book.is_reflowable()?;
        let frame = if reflowable { Frame::FIT } else { *frame };
        let content = if frame.crop {
            self.content_bounds(page)?
        } else {
            None
        };
        let (image, placement) = self
            .book
            .render_page_framed(page, box_width, box_height, &frame, content)?;
        // Links are a convenience: a page whose links cannot be read is shown without them.
        let links = if reflowable {
            self.book
                .page_links(page, image.width, image.height)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.next_token = token;
        self.rendered = Some((token, page));
        Ok(RenderedPage {
            page,
            token,
            image,
            placement,
            links,
        })
    }

    fn content_bounds(&mut self, page: u32) -> Result<Option<mupdf::Rect>, SessionError> {
        if let Some(index) = self.crops.iter().position(|(p, _)| *p == page) {
            let entry = self.crops.remove(index);
            self.crops.push(entry);
            return Ok(entry.1);
        }
        let bounds = self.book.content_bounds(page)?;
        if self.crops.len() >= CROP_CACHE_PAGES {
            self.crops.remove(0);
        }
        self.crops.push((page, bounds));
        Ok(bounds)
    }

    pub(super) fn invalidate_render(&mut self) {
        self.rendered = None;
    }

    pub fn acknowledge_displayed(&mut self, token: u64) -> Result<(), SessionError> {
        let (expected, page) = self.rendered.ok_or(SessionError::StaleRender)?;
        if expected != token || self.selected_page() != Some(page) {
            return Err(SessionError::StaleRender);
        }
        self.displayed = self.selected.clone();
        self.rendered = None;
        Ok(())
    }

    pub fn save_displayed(&mut self) -> Result<SaveStatus, SessionError> {
        let Some(displayed) = &self.displayed else {
            return Ok(SaveStatus::NoDisplayedPage);
        };
        let candidate = match &displayed.source {
            Source::Protected => return Ok(SaveStatus::ProtectedPosition),
            Source::Saved(position) => position.clone(),
            Source::Page => self.book.save_position(displayed.page)?,
        };
        if self.persisted.as_ref() == Some(&candidate) {
            return Ok(SaveStatus::Unchanged);
        }
        let generation = self.store.save(&candidate)?;
        self.persisted = Some(candidate);
        Ok(SaveStatus::Saved(generation))
    }
}

fn selection_for(restore: &Restore) -> Option<Selection> {
    match restore {
        Restore::Exact { page, position } | Restore::Relocated { page, position } => {
            Some(Selection {
                page: *page,
                source: Source::Saved(position.clone()),
            })
        }
        Restore::Fallback { page, .. } => Some(Selection {
            page: *page,
            source: Source::Protected,
        }),
        Restore::Rejected(_) => None,
    }
}

#[cfg(test)]
mod tests;
