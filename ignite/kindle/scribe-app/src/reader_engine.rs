//! Experimental book reader engine: MuPDF behind the off-by-default `reader` feature.
//!
//! Ordinary builds do not compile this module or link MuPDF. The feature-enabled app exposes
//! an exclusive developer lifecycle diagnostic without framebuffer or notebook initialization. It opens controlled PDF, EPUB and CBZ files without
//! copying their complete contents, while retaining an in-memory fixture path for tests.
//!
//! Everything is rendered as 8-bit gray, the Kindle panel's format, scaled to fit a box given
//! in pixels. [`Book::open_path_identified`] binds a content identity to the opened bytes, and
//! the experimental [`location`] module turns a page into a layout-independent position and
//! restores it after relayout or reopening. A host-only session composes that engine with the
//! experimental position store. The worker owns the session on a dedicated thread.
//! The reader UI (Books library and reader screens) lives in [`app`] and runs inside the app only
//! in reader-enabled builds; [`typography`] styles reflowable books.

use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use mupdf::{Colorspace, Document, Matrix, Pixmap, Rect};
use sha2::{Digest, Sha256};

pub mod app;
pub mod coordinator;
pub mod fixed;
pub mod location;
pub mod session;
#[cfg(feature = "experimental_roku_cast")]
pub mod tv;

/// Returns memory freed by a closed document to the system (FT.4D RC). glibc keeps freed heap
/// in each thread's arena, so a closed book or a stopped TV renderer would otherwise leave tens
/// of MB resident (measured: +57 MB after a War and Peace TV renderer stopped, +0.4 MB after
/// this). Call it on the worker thread that dropped the document, never on the UI thread.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only hands free pages back to the kernel; it has no preconditions.
    unsafe {
        libc::malloc_trim(0);
    }
}
pub mod typography;
pub mod worker;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub const MAX_RENDER_DIMENSION: u32 = 2_480;
pub const MAX_RENDER_PIXELS: u64 = 1_860 * 2_480;
pub const MAX_RENDER_BYTES: u64 = MAX_RENDER_PIXELS;

/// Most table-of-contents entries kept for one book.
pub const MAX_CONTENTS_ENTRIES: usize = 1_024;
/// Deepest table-of-contents level kept (0 is the top level).
const MAX_CONTENTS_DEPTH: u8 = 5;
/// Longest kept table-of-contents title, in characters.
const MAX_CONTENTS_TITLE_CHARS: usize = 160;
/// Most outline entries visited for one book (kept or skipped), bounding the walk over books
/// whose outline is mostly external links or entries past the end.
const MAX_CONTENTS_VISITS: usize = 8 * MAX_CONTENTS_ENTRIES;
/// Most title bytes read from one outline entry before whitespace folding.
const MAX_CONTENTS_TITLE_BYTES: usize = 4 * 1_024;
/// Most in-book links kept for one page (FT.5A); further links on the page are ignored.
pub const MAX_PAGE_LINKS: usize = 256;
/// Most links examined on one page, kept or not.
const MAX_PAGE_LINK_VISITS: usize = 4 * MAX_PAGE_LINKS;

/// Bounds of one table-of-contents walk (see [`Book::contents`]).
#[derive(Clone, Copy, Debug)]
struct ContentsLimits {
    entries: usize,
    visits: usize,
    depth: u8,
}

impl ContentsLimits {
    const BOOK: Self = Self {
        entries: MAX_CONTENTS_ENTRIES,
        visits: MAX_CONTENTS_VISITS,
        depth: MAX_CONTENTS_DEPTH,
    };
}

/// One table-of-contents entry, resolved to a page of the current layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentsEntry {
    pub title: String,
    pub depth: u8,
    pub page: u32,
}

const MAX_LAYOUT_DIMENSION_POINTS: f32 = 4_096.0;
const MIN_LAYOUT_DIMENSION_POINTS: f32 = 1.0;
const MIN_LAYOUT_EM_POINTS: f32 = 1.0;
const MAX_LAYOUT_EM_POINTS: f32 = 512.0;

/// An internal link on a rendered page (FT.5A): its area in the page image's pixels and the
/// page of the current layout it leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageLink {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub page: u32,
}

/// A rendered page: `width * height` gray pixels, row-major, 0 = black, 255 = white.
#[derive(Debug)]
pub struct GrayPage {
    pub width: u32,
    pub height: u32,
    pixels: Pixmap,
}

impl GrayPage {
    pub fn pixels(&self) -> &[u8] {
        self.pixels.samples()
    }
}

/// An error from MuPDF, reduced to its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderError(pub String);

impl std::fmt::Display for ReaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reader: {}", self.0)
    }
}

impl std::error::Error for ReaderError {}

impl From<mupdf::Error> for ReaderError {
    fn from(e: mupdf::Error) -> Self {
        Self(e.to_string())
    }
}

/// Content identity of the exact bytes a [`Book`] opened: SHA-256 and length. Paths and file
/// metadata are not identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocumentIdentity {
    pub sha256: [u8; 32],
    pub len: u64,
}

/// File metadata that changes whenever the file's content may have changed: device, inode,
/// length, and modification and status-change times as `(seconds, nanoseconds)`. Unix only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
}

/// An identity computed earlier, and the stamp of the file it was computed from. Supplying one
/// to [`Book::open_path_identified`] skips rehashing only if the opened file has the same stamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KnownIdentity {
    pub stamp: FileStamp,
    pub identity: DocumentIdentity,
}

/// A stamp observed this soon after the file's last status change might not change if the file
/// is rewritten within the same timestamp tick (coarse kernel clocks, 2-second FAT times), so it
/// is not offered for reuse. The next open hashes again.
const RACY_STAMP_WINDOW: Duration = Duration::from_secs(3);
const HASH_BUFFER_BYTES: usize = 64 * 1024;

/// An open document. A `Book` cannot move between threads: MuPDF objects belong to the thread
/// that created them.
pub struct Book {
    doc: Document,
    /// Set only by [`Book::open_path_identified`], from the same file handle MuPDF's input was
    /// checked against.
    identity: Option<DocumentIdentity>,
    stamp: Option<FileStamp>,
    stamp_reusable: bool,
}

impl Book {
    /// Opens a document from memory. `magic` is a MIME type or file extension that tells MuPDF
    /// the format (for example `"application/pdf"`, `"epub"`, `"cbz"`, `"text/html"`).
    pub fn open_bytes(bytes: &[u8], magic: &str) -> Result<Self, ReaderError> {
        Ok(Self {
            doc: Document::from_bytes(bytes, magic)?,
            identity: None,
            stamp: None,
            stamp_reusable: false,
        })
    }

    /// Opens a document without computing its identity. Reading positions cannot be saved or
    /// restored for it.
    pub fn open_path(path: impl AsRef<Path>) -> Result<Self, ReaderError> {
        Self::open_file(path.as_ref(), None, false)
    }

    /// Opens a document and binds its [`DocumentIdentity`] to the bytes of the opened file.
    ///
    /// The identity is hashed from the same handle whose device, inode, size and timestamps are
    /// compared with the path before and after MuPDF opens it, so a replacement or a write during
    /// opening is an error. If `known` carries this file's current stamp its identity is reused
    /// instead of rehashing. That trusts the filesystem to change the stamp whenever the content
    /// changes.
    pub fn open_path_identified(
        path: impl AsRef<Path>,
        known: Option<&KnownIdentity>,
    ) -> Result<Self, ReaderError> {
        Self::open_file(path.as_ref(), known, true)
    }

    /// The identity bound when the book was opened, if it was opened with one.
    pub fn identity(&self) -> Option<DocumentIdentity> {
        self.identity
    }

    /// The identity with the stamp it is valid for, for reuse on a later open. `None` when the
    /// book has no identity, the platform has no stamp, or the stamp was too recent to trust.
    pub fn known_identity(&self) -> Option<KnownIdentity> {
        match (self.identity, self.stamp, self.stamp_reusable) {
            (Some(identity), Some(stamp), true) => Some(KnownIdentity { stamp, identity }),
            _ => None,
        }
    }

    fn open_file(
        path: &Path,
        known: Option<&KnownIdentity>,
        identify: bool,
    ) -> Result<Self, ReaderError> {
        let path = absolute_path(path)?;
        reject_symlink_components(&path)?;
        let path_metadata = regular_file_metadata(&path)?;
        let format = validate_document_extension(&path)?;

        let file = File::open(&path)
            .map_err(|error| path_error(&path, format!("cannot open for reading: {error}")))?;
        let opened_metadata = file
            .metadata()
            .map_err(|error| path_error(&path, format!("cannot inspect opened file: {error}")))?;
        if !opened_metadata.is_file() {
            return Err(path_error(&path, "opened input is not a regular file"));
        }
        let path_identity = FileIdentity::from_metadata(&path_metadata);
        let opened_identity = FileIdentity::from_metadata(&opened_metadata);
        if path_identity != opened_identity {
            return Err(path_error(&path, "input changed before it could be opened"));
        }

        validate_document_signature(&path, &file, format)?;

        let stamp = opened_identity.stamp();
        let mut stamp_reusable = false;
        let identity = if !identify {
            None
        } else if let Some(known) = known.filter(|known| {
            Some(known.stamp) == stamp && known.identity.len == opened_metadata.len()
        }) {
            stamp_reusable = true;
            Some(known.identity)
        } else {
            let identity = hash_open_file(&path, &file, opened_metadata.len())?;
            let handle_metadata = file.metadata().map_err(|error| {
                path_error(&path, format!("cannot inspect opened file: {error}"))
            })?;
            if FileIdentity::from_metadata(&handle_metadata) != opened_identity {
                return Err(path_error(&path, "input changed while it was being hashed"));
            }
            stamp_reusable = stamp.is_some_and(stamp_is_settled);
            Some(identity)
        };

        let doc = open_mupdf_document(&path)?;
        reject_symlink_components(&path)?;
        let final_metadata = regular_file_metadata(&path)?;
        if FileIdentity::from_metadata(&final_metadata) != opened_identity {
            return Err(path_error(
                &path,
                "input changed while MuPDF was opening it",
            ));
        }
        drop(file);

        Ok(Self {
            doc,
            identity,
            stamp: stamp.filter(|_| identify),
            stamp_reusable,
        })
    }

    /// True for formats whose pages depend on the layout (EPUB, HTML), false for PDF and CBZ.
    pub fn is_reflowable(&self) -> Result<bool, ReaderError> {
        Ok(self.doc.is_reflowable()?)
    }

    /// Styles a reflowable document (see [`typography::TextStyle`]). It takes effect at the next
    /// [`Book::layout`]; fixed-layout documents ignore it. Styling is per document, so other
    /// threads' documents are unaffected.
    pub fn set_style(&mut self, style: &typography::TextStyle) -> Result<(), ReaderError> {
        let css = style.user_css();
        Ok(self.doc.style(style.book_styles, css.as_deref())?)
    }

    /// The table of contents under the current layout, in document order and bounded by
    /// [`MAX_CONTENTS_ENTRIES`]. Entries without an in-book target are skipped. A reflowable book
    /// without a usable outline gets one "Section N" entry per non-empty spine item instead.
    ///
    /// The walk itself is bounded on the Rust side: iterative, at most [`MAX_CONTENTS_DEPTH`]
    /// levels deep, at most [`MAX_CONTENTS_VISITS`] entries visited and
    /// [`MAX_CONTENTS_TITLE_BYTES`] read per title. MuPDF's native `fz_load_outline` still parses
    /// the book's complete outline before the walk starts.
    pub fn contents(&self) -> Result<Vec<ContentsEntry>, ReaderError> {
        self.contents_within(ContentsLimits::BOOK)
    }

    fn contents_within(&self, limits: ContentsLimits) -> Result<Vec<ContentsEntry>, ReaderError> {
        let page_count = self.page_count()?;
        let mut entries = Vec::new();
        let mut visits = 0usize;
        let walked =
            self.doc
                .walk_outline(u32::from(limits.depth), MAX_CONTENTS_TITLE_BYTES, |item| {
                    visits += 1;
                    let page = item.dest.map(|dest| dest.loc.page_number);
                    let title = contents_title(&item.title);
                    if let Some(page) = page.filter(|page| *page < page_count) {
                        if !title.is_empty() {
                            entries.push(ContentsEntry {
                                title,
                                depth: item.depth.min(u32::from(limits.depth)) as u8,
                                page,
                            });
                        }
                    }
                    if entries.len() >= limits.entries || visits >= limits.visits {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
        if walked.is_err() {
            // An unreadable outline is treated like a missing one (spine sections below).
            entries.clear();
        }
        if entries.is_empty() && self.is_reflowable()? {
            let mut start = 0u32;
            for (index, pages) in self.chapter_page_counts()?.into_iter().enumerate() {
                if pages > 0 && start < page_count && entries.len() < limits.entries {
                    entries.push(ContentsEntry {
                        title: format!("Section {}", index + 1),
                        depth: 0,
                        page: start,
                    });
                }
                start = start.saturating_add(pages);
            }
        }
        Ok(entries)
    }

    /// Lays out a reflowable document for a page of `width` x `height` points with a font size
    /// of `em` points. Fixed-layout documents ignore it.
    pub fn layout(&mut self, width: f32, height: f32, em: f32) -> Result<(), ReaderError> {
        validate_layout(width, height, em)?;
        Ok(self.doc.layout(width, height, em)?)
    }

    pub fn page_count(&self) -> Result<u32, ReaderError> {
        page_count_from_mupdf(self.doc.page_count()?)
    }

    /// The internal links on page `index` of a reflowable document, in the pixels of that page
    /// rendered whole at `width` x `height` (FT.5A). Only links to another page of the current
    /// layout are kept; external links (web addresses) and unresolvable ones are dropped. Fixed
    /// layouts return none. Bounded by [`MAX_PAGE_LINKS`].
    pub fn page_links(
        &self,
        index: u32,
        width: u32,
        height: u32,
    ) -> Result<Vec<PageLink>, ReaderError> {
        if !self.is_reflowable()? || width == 0 || height == 0 {
            return Ok(Vec::new());
        }
        let page_count = self.page_count()?;
        let number =
            i32::try_from(index).map_err(|_| ReaderError("page index too large".into()))?;
        let page = self.doc.load_page(number)?;
        let bounds = page.bounds()?;
        let (page_w, page_h) = (bounds.x1 - bounds.x0, bounds.y1 - bounds.y0);
        if !(page_w.is_finite() && page_h.is_finite() && page_w > 0.0 && page_h > 0.0) {
            return Ok(Vec::new());
        }
        let (sx, sy) = (width as f32 / page_w, height as f32 / page_h);
        let mut links = Vec::new();
        for link in page.links()?.take(MAX_PAGE_LINK_VISITS) {
            let Some(target) = link.dest.map(|dest| dest.loc.page_number) else {
                continue;
            };
            if target >= page_count {
                continue;
            }
            let r = link.bounds;
            let x0 = ((r.x0 - bounds.x0) * sx).clamp(0.0, width as f32);
            let y0 = ((r.y0 - bounds.y0) * sy).clamp(0.0, height as f32);
            let x1 = ((r.x1 - bounds.x0) * sx).clamp(0.0, width as f32);
            let y1 = ((r.y1 - bounds.y0) * sy).clamp(0.0, height as f32);
            if !(x0.is_finite() && y0.is_finite() && x1 > x0 && y1 > y0) {
                continue;
            }
            links.push(PageLink {
                x: x0.floor() as u32,
                y: y0.floor() as u32,
                w: (x1.ceil() - x0.floor()).max(1.0) as u32,
                h: (y1.ceil() - y0.floor()).max(1.0) as u32,
                page: target,
            });
            if links.len() >= MAX_PAGE_LINKS {
                break;
            }
        }
        // MuPDF lists a reflowed page's links last first: keep them in reading order.
        links.sort_by_key(|link| (link.y, link.x));
        Ok(links)
    }

    /// Renders page `index` (0-based) as large as fits in `box_w` x `box_h` pixels, keeping its
    /// aspect ratio.
    pub fn render_page_gray(
        &self,
        index: u32,
        box_w: u32,
        box_h: u32,
    ) -> Result<GrayPage, ReaderError> {
        validate_render_box(box_w, box_h)?;
        let index = i32::try_from(index).map_err(|_| ReaderError("page index too large".into()))?;
        let page = self.doc.load_page(index)?;
        let plan = render_plan(page.bounds()?, box_w, box_h)?;
        let pix = page.to_pixmap(
            &Matrix::new_scale(plan.scale, plan.scale),
            &Colorspace::device_gray(),
            false,
            true,
        )?;

        validate_returned_pixmap(
            &plan,
            pix.origin(),
            pix.width(),
            pix.height(),
            pix.n(),
            pix.alpha(),
            pix.stride(),
            pix.samples().len(),
        )?;
        let (width, height) = (plan.width, plan.height);
        let pixels = pix;
        Ok(GrayPage {
            width,
            height,
            pixels,
        })
    }

    /// Renders page `index` framed by `frame` (fixed layouts, FT.4B): scaled by its fit and zoom,
    /// limited to `content` (a crop, in page coordinates) when given, and cut to a window of at
    /// most `box_w` x `box_h` pixels at the frame's pan position. Only the window is allocated,
    /// whatever the zoom. A plain frame renders exactly like [`Book::render_page_gray`].
    pub fn render_page_framed(
        &self,
        index: u32,
        box_w: u32,
        box_h: u32,
        frame: &fixed::Frame,
        content: Option<Rect>,
    ) -> Result<(GrayPage, fixed::Placement), ReaderError> {
        if frame.is_plain() && content.is_none() {
            let page = self.render_page_gray(index, box_w, box_h)?;
            let placement = fixed::Placement::whole(page.width, page.height);
            return Ok((page, placement));
        }
        validate_render_box(box_w, box_h)?;
        let index = i32::try_from(index).map_err(|_| ReaderError("page index too large".into()))?;
        let page = self.doc.load_page(index)?;
        let bounds = page.bounds()?;
        let area = content.map_or(bounds, |crop| crop.intersect(&bounds));
        let window = frame_window(area, box_w, box_h, frame)?;
        let mut pixmap = Pixmap::new_with_w_h(
            &Colorspace::device_gray(),
            window.placement.width as i32,
            window.placement.height as i32,
            false,
        )?;
        pixmap.clear_with(255)?;
        {
            let device = mupdf::Device::from_pixmap(&pixmap)?;
            let ctm = Matrix::new(
                window.scale,
                0.0,
                0.0,
                window.scale,
                -area.x0 * window.scale - window.placement.x as f32,
                -area.y0 * window.scale - window.placement.y as f32,
            );
            page.run(&device, &ctm)?;
        }
        let (width, height) = (window.placement.width, window.placement.height);
        if pixmap.n() != 1
            || pixmap.alpha()
            || pixmap.width() != width
            || pixmap.height() != height
            || pixmap.stride() != width as isize
            || pixmap.samples().len() != width as usize * height as usize
        {
            return Err(ReaderError("framed pixmap has unexpected geometry".into()));
        }
        Ok((
            GrayPage {
                width,
                height,
                pixels: pixmap,
            },
            window.placement,
        ))
    }

    /// The part of page `index` that holds ink, in page coordinates, for cropping blank margins.
    /// `None` when the page is blank, or when trimming would remove almost nothing or almost
    /// everything (a crop then would not help or would be a guess). The page is rendered once at
    /// a thumbnail size ([`CROP_PREVIEW_PIXELS`] on its longer side) to find it.
    pub fn content_bounds(&self, index: u32) -> Result<Option<Rect>, ReaderError> {
        let index = i32::try_from(index).map_err(|_| ReaderError("page index too large".into()))?;
        let page = self.doc.load_page(index)?;
        let bounds = page.bounds()?;
        let plan = render_plan(bounds, CROP_PREVIEW_PIXELS, CROP_PREVIEW_PIXELS)?;
        let pix = page.to_pixmap(
            &Matrix::new_scale(plan.scale, plan.scale),
            &Colorspace::device_gray(),
            false,
            true,
        )?;
        validate_returned_pixmap(
            &plan,
            pix.origin(),
            pix.width(),
            pix.height(),
            pix.n(),
            pix.alpha(),
            pix.stride(),
            pix.samples().len(),
        )?;
        let Some((x0, y0, x1, y1)) = ink_bounds(pix.samples(), plan.width, plan.height) else {
            return Ok(None);
        };
        let (w, h) = (plan.width, plan.height);
        let kept_w = x1 - x0;
        let kept_h = y1 - y0;
        // Keep at least a fifth of each side, and trim at least ~2% somewhere.
        if kept_w * 5 < w || kept_h * 5 < h || (kept_w * 50 >= w * 49 && kept_h * 50 >= h * 49) {
            return Ok(None);
        }
        let to_page = |px: u32, origin: i32, start: f32, end: f32| {
            ((px as i32 + origin) as f32 / plan.scale).clamp(start, end)
        };
        Ok(Some(Rect::new(
            to_page(x0, plan.origin.0, bounds.x0, bounds.x1),
            to_page(y0, plan.origin.1, bounds.y0, bounds.y1),
            to_page(x1, plan.origin.0, bounds.x0, bounds.x1),
            to_page(y1, plan.origin.1, bounds.y0, bounds.y1),
        )))
    }
}

/// Longer side of the thumbnail [`Book::content_bounds`] scans.
pub const CROP_PREVIEW_PIXELS: u32 = 240;
/// Gray level below which a thumbnail pixel counts as ink.
const INK_LEVEL: u8 = 0xD8;
/// Largest scaled page side a frame may describe (the rendered window stays screen-sized).
const MAX_FRAMED_DIMENSION: f32 = 65_536.0;

/// The ink bounding box `(x0, y0, x1, y1)` (exclusive ends) of a gray thumbnail, padded by one
/// pixel. A row or column counts as ink only with at least 1% dark pixels, so scanner speckle
/// does not defeat the crop.
fn ink_bounds(samples: &[u8], width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || samples.len() != w * h {
        return None;
    }
    let mut rows = vec![0u32; h];
    let mut cols = vec![0u32; w];
    for (y, row) in samples.chunks_exact(w).enumerate() {
        for (x, &value) in row.iter().enumerate() {
            if value < INK_LEVEL {
                rows[y] += 1;
                cols[x] += 1;
            }
        }
    }
    let row_min = (width / 100).max(1);
    let col_min = (height / 100).max(1);
    let first = |counts: &[u32], min: u32| counts.iter().position(|&n| n >= min);
    let last = |counts: &[u32], min: u32| counts.iter().rposition(|&n| n >= min);
    let (y0, y1) = (first(&rows, row_min)?, last(&rows, row_min)?);
    let (x0, x1) = (first(&cols, col_min)?, last(&cols, col_min)?);
    Some((
        (x0 as u32).saturating_sub(1),
        (y0 as u32).saturating_sub(1),
        (x1 as u32 + 2).min(width),
        (y1 as u32 + 2).min(height),
    ))
}

/// The scale and window of a framed render.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameWindow {
    scale: f32,
    placement: fixed::Placement,
}

/// Scales `area` (page coordinates) by the frame's fit and zoom for a `box_w` x `box_h` screen
/// and places a window of at most the box at the frame's pan position.
fn frame_window(
    area: Rect,
    box_w: u32,
    box_h: u32,
    frame: &fixed::Frame,
) -> Result<FrameWindow, ReaderError> {
    validate_render_box(box_w, box_h)?;
    let (page_w, page_h) = (area.x1 - area.x0, area.y1 - area.y0);
    if !(page_w.is_finite() && page_h.is_finite() && page_w > 0.0 && page_h > 0.0)
        || ![area.x0, area.y0].into_iter().all(f32::is_finite)
    {
        return Err(ReaderError("page has an invalid size".into()));
    }
    let fit = match frame.fit {
        fixed::PageFit::Page => (box_w as f32 / page_w).min(box_h as f32 / page_h),
        fixed::PageFit::Width => box_w as f32 / page_w,
    };
    let mut scale = fit * f32::from(frame.zoom_percent()) / 100.0;
    // Bound the described page (not the allocation, which is the window) so coordinates stay
    // exact in f32 and u32.
    let largest = page_w.max(page_h) * scale;
    if largest > MAX_FRAMED_DIMENSION {
        scale *= MAX_FRAMED_DIMENSION / largest;
    }
    if !(scale.is_finite() && scale > 0.0) {
        return Err(ReaderError("page has an invalid scale".into()));
    }
    let virtual_width = ((page_w * scale).floor() as u32).max(1);
    let virtual_height = ((page_h * scale).floor() as u32).max(1);
    let mut placement = fixed::Placement {
        x: 0,
        y: 0,
        width: virtual_width.min(box_w),
        height: virtual_height.min(box_h),
        virtual_width,
        virtual_height,
    };
    let (x, y) = placement.resolve(frame.pan, frame.direction);
    placement.x = x;
    placement.y = y;
    Ok(FrameWindow { scale, placement })
}

/// Collapses whitespace runs and drops control characters; bounded length.
fn contents_title(raw: &str) -> String {
    raw.split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1)
        .filter(|ch| !ch.is_control())
        .take(MAX_CONTENTS_TITLE_CHARS)
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileIdentity {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            #[cfg(unix)]
            mtime: metadata.mtime(),
            #[cfg(unix)]
            mtime_nsec: metadata.mtime_nsec(),
            #[cfg(unix)]
            ctime: metadata.ctime(),
            #[cfg(unix)]
            ctime_nsec: metadata.ctime_nsec(),
        }
    }

    #[cfg(unix)]
    fn stamp(&self) -> Option<FileStamp> {
        Some(FileStamp {
            dev: self.dev,
            ino: self.ino,
            len: self.len,
            mtime: (self.mtime, self.mtime_nsec),
            ctime: (self.ctime, self.ctime_nsec),
        })
    }

    #[cfg(not(unix))]
    fn stamp(&self) -> Option<FileStamp> {
        None
    }
}

/// True when the stamp's status-change time is at least [`RACY_STAMP_WINDOW`] in the past.
fn stamp_is_settled(stamp: FileStamp) -> bool {
    let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
        return false;
    };
    let (seconds, nanos) = stamp.ctime;
    let (Ok(seconds), Ok(nanos)) = (u64::try_from(seconds), u32::try_from(nanos)) else {
        return false;
    };
    now.checked_sub(Duration::new(seconds, nanos.min(999_999_999)))
        .is_some_and(|age| age >= RACY_STAMP_WINDOW)
}

/// SHA-256 of the whole file read from `file` (the handle the path checks refer to).
fn hash_open_file(
    path: &Path,
    file: &File,
    expected_len: u64,
) -> Result<DocumentIdentity, ReaderError> {
    let mut reader = file;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|error| path_error(path, format!("cannot rewind for hashing: {error}")))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER_BYTES];
    let mut len = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| path_error(path, format!("cannot read for hashing: {error}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        len += read as u64;
    }
    if len != expected_len {
        return Err(path_error(path, "input changed while it was being hashed"));
    }
    Ok(DocumentIdentity {
        sha256: hasher.finalize().into(),
        len,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RenderPlan {
    scale: f32,
    origin: (i32, i32),
    width: u32,
    height: u32,
    stride: usize,
    bytes: usize,
}

fn absolute_path(path: &Path) -> Result<PathBuf, ReaderError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .map_err(|error| ReaderError(format!("cannot resolve document path: {error}")))
    }
}

fn reject_symlink_components(path: &Path) -> Result<(), ReaderError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let metadata = fs::symlink_metadata(&current).map_err(|error| {
            path_error(
                path,
                format!(
                    "cannot inspect path component {}: {error}",
                    current.display()
                ),
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err(path_error(
                path,
                format!(
                    "symlink path component is not allowed: {}",
                    current.display()
                ),
            ));
        }
    }
    Ok(())
}

fn regular_file_metadata(path: &Path) -> Result<Metadata, ReaderError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| path_error(path, format!("cannot inspect input: {error}")))?;
    if metadata.file_type().is_symlink() {
        return Err(path_error(path, "symlink input is not allowed"));
    }
    if !metadata.is_file() {
        return Err(path_error(path, "input is not a regular file"));
    }
    Ok(metadata)
}

#[derive(Clone, Copy)]
enum DocumentFormat {
    Pdf,
    Zip,
}

fn validate_document_extension(path: &Path) -> Result<DocumentFormat, ReaderError> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .ok_or_else(|| path_error(path, "input has no supported UTF-8 extension"))?;
    if extension.eq_ignore_ascii_case("pdf") {
        Ok(DocumentFormat::Pdf)
    } else if ["epub", "cbz"]
        .iter()
        .any(|supported| extension.eq_ignore_ascii_case(supported))
    {
        Ok(DocumentFormat::Zip)
    } else {
        Err(path_error(
            path,
            format!("unsupported document extension: {extension}"),
        ))
    }
}

fn validate_document_signature(
    path: &Path,
    file: &File,
    format: DocumentFormat,
) -> Result<(), ReaderError> {
    let mut header = Vec::with_capacity(1024);
    file.take(1024)
        .read_to_end(&mut header)
        .map_err(|error| path_error(path, format!("cannot read document signature: {error}")))?;
    let matches = match format {
        DocumentFormat::Pdf => header.starts_with(b"%PDF-"),
        DocumentFormat::Zip => header.starts_with(b"PK\x03\x04"),
    };
    if matches {
        Ok(())
    } else {
        Err(path_error(
            path,
            "document signature does not match filename extension",
        ))
    }
}

fn path_error(path: &Path, message: impl Into<String>) -> ReaderError {
    ReaderError(format!("{}: {}", path.display(), message.into()))
}

fn open_mupdf_document(path: &Path) -> Result<Document, ReaderError> {
    #[cfg(windows)]
    let document = path
        .to_str()
        .ok_or_else(|| path_error(path, "Windows document path is not valid UTF-8"))
        .and_then(|path_text| {
            Document::open(path_text).map_err(|error| {
                path_error(path, format!("MuPDF could not open document: {error}"))
            })
        });
    #[cfg(not(windows))]
    let document = Document::open(path)
        .map_err(|error| path_error(path, format!("MuPDF could not open document: {error}")));
    document
}

fn validate_render_box(width: u32, height: u32) -> Result<(), ReaderError> {
    if width == 0 || height == 0 {
        return Err(ReaderError("empty render box".into()));
    }
    if width > MAX_RENDER_DIMENSION || height > MAX_RENDER_DIMENSION {
        return Err(ReaderError(format!(
            "render dimension exceeds {MAX_RENDER_DIMENSION} pixels: {width}x{height}"
        )));
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| ReaderError("render box dimensions overflow".into()))?;
    if pixels > MAX_RENDER_PIXELS {
        return Err(ReaderError(format!(
            "render box exceeds {MAX_RENDER_PIXELS} gray pixels: {width}x{height}"
        )));
    }
    Ok(())
}

fn render_plan(bounds: Rect, box_w: u32, box_h: u32) -> Result<RenderPlan, ReaderError> {
    validate_render_box(box_w, box_h)?;
    if ![bounds.x0, bounds.y0, bounds.x1, bounds.y1]
        .into_iter()
        .all(f32::is_finite)
        || bounds.x0 >= bounds.x1
        || bounds.y0 >= bounds.y1
    {
        return Err(ReaderError("page has invalid bounds".into()));
    }
    let (page_w, page_h) = (bounds.x1 - bounds.x0, bounds.y1 - bounds.y0);
    if !(page_w.is_finite() && page_h.is_finite() && page_w > 0.0 && page_h > 0.0) {
        return Err(ReaderError("page has an invalid size".into()));
    }
    let mut scale = (box_w as f32 / page_w).min(box_h as f32 / page_h);
    if !(scale.is_finite() && scale > 0.0) {
        return Err(ReaderError("page has an invalid scale".into()));
    }

    for _ in 0..8 {
        let (origin, width, height) = rounded_pixmap_geometry(bounds, scale)?;
        if width <= box_w && height <= box_h {
            return finish_render_plan(scale, origin, width, height);
        }
        let width_factor = f64::from(box_w) / f64::from(width);
        let height_factor = f64::from(box_h) / f64::from(height);
        let mut next = (f64::from(scale) * width_factor.min(height_factor)) as f32;
        if next >= scale {
            next = f32::from_bits(scale.to_bits().saturating_sub(1));
        }
        if !(next.is_finite() && next > 0.0) {
            return Err(ReaderError("rounded page cannot fit the render box".into()));
        }
        scale = next;
    }
    Err(ReaderError(
        "rounded page geometry did not converge within the render box".into(),
    ))
}

fn rounded_pixmap_geometry(
    bounds: Rect,
    scale: f32,
) -> Result<((i32, i32), u32, u32), ReaderError> {
    let transformed = bounds.transform(&Matrix::new_scale(scale, scale));
    if ![
        transformed.x0,
        transformed.y0,
        transformed.x1,
        transformed.y1,
    ]
    .into_iter()
    .all(f32::is_finite)
    {
        return Err(ReaderError("transformed page bounds are invalid".into()));
    }
    let rounded = transformed.round();
    let width = i64::from(rounded.x1) - i64::from(rounded.x0);
    let height = i64::from(rounded.y1) - i64::from(rounded.y0);
    if width <= 0 || height <= 0 {
        return Err(ReaderError("transformed page has an empty pixmap".into()));
    }
    let width = u32::try_from(width)
        .map_err(|_| ReaderError("transformed pixmap width cannot be represented".into()))?;
    let height = u32::try_from(height)
        .map_err(|_| ReaderError("transformed pixmap height cannot be represented".into()))?;
    Ok(((rounded.x0, rounded.y0), width, height))
}

fn finish_render_plan(
    scale: f32,
    origin: (i32, i32),
    width: u32,
    height: u32,
) -> Result<RenderPlan, ReaderError> {
    if width > MAX_RENDER_DIMENSION || height > MAX_RENDER_DIMENSION {
        return Err(ReaderError(format!(
            "rounded pixmap exceeds {MAX_RENDER_DIMENSION} pixels per dimension: {width}x{height}"
        )));
    }
    let stride = usize::try_from(width)
        .map_err(|_| ReaderError("pixmap stride cannot be represented".into()))?;
    let rows = usize::try_from(height)
        .map_err(|_| ReaderError("pixmap height cannot be represented".into()))?;
    let bytes = stride
        .checked_mul(rows)
        .ok_or_else(|| ReaderError("pixmap byte count overflows".into()))?;
    let bytes_u64 = u64::try_from(bytes)
        .map_err(|_| ReaderError("pixmap byte count cannot be represented".into()))?;
    if bytes_u64 > MAX_RENDER_BYTES {
        return Err(ReaderError(format!(
            "rounded pixmap exceeds the {MAX_RENDER_BYTES}-byte output budget: {width}x{height}"
        )));
    }
    Ok(RenderPlan {
        scale,
        origin,
        width,
        height,
        stride,
        bytes,
    })
}

#[allow(clippy::too_many_arguments)]
fn validate_returned_pixmap(
    plan: &RenderPlan,
    origin: (i32, i32),
    width: u32,
    height: u32,
    components: u8,
    alpha: bool,
    stride: isize,
    sample_len: usize,
) -> Result<(), ReaderError> {
    if alpha {
        return Err(ReaderError("gray pixmap unexpectedly has alpha".into()));
    }
    if components != 1 {
        return Err(ReaderError(format!(
            "gray pixmap has {components} components"
        )));
    }
    if origin != plan.origin || width != plan.width || height != plan.height {
        return Err(ReaderError(format!(
            "MuPDF returned unexpected pixmap geometry: origin={origin:?} size={width}x{height}, expected origin={:?} size={}x{}",
            plan.origin, plan.width, plan.height
        )));
    }
    let stride = usize::try_from(stride)
        .map_err(|_| ReaderError("pixmap stride cannot be represented".into()))?;
    if stride != plan.stride {
        return Err(ReaderError(format!(
            "MuPDF returned unexpected pixmap stride: {stride}, expected {}",
            plan.stride
        )));
    }
    if sample_len != plan.bytes {
        return Err(ReaderError(format!(
            "MuPDF returned unexpected sample length: {sample_len}, expected {}",
            plan.bytes
        )));
    }
    Ok(())
}

fn validate_layout(width: f32, height: f32, em: f32) -> Result<(), ReaderError> {
    if [width, height].into_iter().all(|value| {
        value.is_finite()
            && (MIN_LAYOUT_DIMENSION_POINTS..=MAX_LAYOUT_DIMENSION_POINTS).contains(&value)
    }) && em.is_finite()
        && (MIN_LAYOUT_EM_POINTS..=MAX_LAYOUT_EM_POINTS).contains(&em)
    {
        Ok(())
    } else {
        Err(ReaderError(format!(
            "layout requires width and height in {MIN_LAYOUT_DIMENSION_POINTS}..={MAX_LAYOUT_DIMENSION_POINTS} points and em in {MIN_LAYOUT_EM_POINTS}..={MAX_LAYOUT_EM_POINTS} points"
        )))
    }
}

fn page_count_from_mupdf(count: i32) -> Result<u32, ReaderError> {
    u32::try_from(count).map_err(|_| ReaderError(format!("invalid page count: {count}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    pub(super) struct TempDocumentDir(pub(super) PathBuf);

    impl TempDocumentDir {
        pub(super) fn new(label: &str) -> Self {
            let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ignite-reader-{label}-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub(super) fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for TempDocumentDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A one-page PDF (200 x 100 pt) with a black rectangle at x 50..150, y 25..75 (PDF
    /// coordinates, origin bottom left), with a correct cross-reference table.
    pub(super) fn rectangle_pdf() -> Vec<u8> {
        let content = "0 g 50 25 100 50 re f";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>".to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn image_pdf(width: u32, height: u32) -> Vec<u8> {
        let sample_count = usize::try_from(u64::from(width) * u64::from(height)).unwrap();
        let samples = vec![0x80; sample_count];
        let content = format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q");
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>"
            )
            .into_bytes(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            )
            .into_bytes(),
            {
                let mut image = format!(
                    "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n",
                    samples.len()
                )
                .into_bytes();
                image.extend_from_slice(&samples);
                image.extend_from_slice(b"\nendstream");
                image
            },
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn long_html() -> Vec<u8> {
        let para = "<p>Ignite renders this paragraph to check that reflowable layout works. \
                    A larger font has to spread the same text over more pages.</p>";
        format!("<html><body>{}</body></html>", para.repeat(60)).into_bytes()
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = u32::MAX;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        !crc
    }

    fn push_u16(bytes: &mut Vec<u8>, value: u16) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32(bytes: &mut Vec<u8>, value: u32) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut output = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let name = name.as_bytes();
            let offset = u32::try_from(output.len()).unwrap();
            let size = u32::try_from(data.len()).unwrap();
            let name_len = u16::try_from(name.len()).unwrap();
            let crc = crc32(data);

            push_u32(&mut output, 0x0403_4b50);
            push_u16(&mut output, 20);
            push_u16(&mut output, 0);
            push_u16(&mut output, 0);
            push_u16(&mut output, 0);
            push_u16(&mut output, 0);
            push_u32(&mut output, crc);
            push_u32(&mut output, size);
            push_u32(&mut output, size);
            push_u16(&mut output, name_len);
            push_u16(&mut output, 0);
            output.extend_from_slice(name);
            output.extend_from_slice(data);

            push_u32(&mut central, 0x0201_4b50);
            push_u16(&mut central, 20);
            push_u16(&mut central, 20);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, crc);
            push_u32(&mut central, size);
            push_u32(&mut central, size);
            push_u16(&mut central, name_len);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, 0);
            push_u32(&mut central, offset);
            central.extend_from_slice(name);
        }

        let central_offset = u32::try_from(output.len()).unwrap();
        let central_size = u32::try_from(central.len()).unwrap();
        output.extend_from_slice(&central);
        push_u32(&mut output, 0x0605_4b50);
        push_u16(&mut output, 0);
        push_u16(&mut output, 0);
        push_u16(&mut output, u16::try_from(entries.len()).unwrap());
        push_u16(&mut output, u16::try_from(entries.len()).unwrap());
        push_u32(&mut output, central_size);
        push_u32(&mut output, central_offset);
        push_u16(&mut output, 0);
        output
    }

    fn epub_fixture() -> Vec<u8> {
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let package = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="bookid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="bookid">ignite-test</dc:identifier><dc:title>Ignite Test</dc:title><dc:language>en</dc:language></metadata>
<manifest><item id="page" href="page.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="page"/></spine>
</package>"#;
        let page = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Test</title></head><body><p>File-backed EPUB test.</p></body></html>"#;
        stored_zip(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", package),
            ("OEBPS/page.xhtml", page),
        ])
    }

    /// A PDF from object bodies (object 1 is the catalog), with a valid xref table.
    pub(super) fn pdf_from(objects: &[String]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn stream(content: &str) -> String {
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
    }

    /// Four 200 x 400 pt pages: shapes, a corner square, blank, and full ink; an outline names
    /// the first two.
    pub(super) fn framed_pdf() -> Vec<u8> {
        let page = |contents: u32| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 400] /Contents {contents} 0 R >>"
            )
        };
        pdf_from(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 11 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R 9 0 R] /Count 4 >>".into(),
            page(4),
            stream("0 g 10 10 30 380 re f 0.5 g 60 200 120 150 re f 0 g 150 20 40 40 re f"),
            page(6),
            stream("0 g 20 20 50 50 re f"),
            page(8),
            stream("q Q"),
            page(10),
            stream("0 g 0 0 200 400 re f"),
            "<< /Type /Outlines /First 12 0 R /Last 13 0 R /Count 2 >>".into(),
            "<< /Title (Part One) /Parent 11 0 R /Next 13 0 R /Dest [3 0 R /Fit] >>".into(),
            "<< /Title (Part Two) /Parent 11 0 R /Prev 12 0 R /Dest [5 0 R /Fit] >>".into(),
        ])
    }

    /// Asserts that `window` equals the `(x, y)` window of `full` (same scale).
    fn assert_window(window: &GrayPage, full: &GrayPage, x: u32, y: u32) {
        for row in 0..window.height {
            let w = &window.pixels()[(row * window.width) as usize..][..window.width as usize];
            let start = ((y + row) * full.width + x) as usize;
            let f = &full.pixels()[start..start + window.width as usize];
            let worst = w.iter().zip(f).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            assert!(
                worst <= 2,
                "row {row}: window differs from the full render by {worst}"
            );
        }
    }

    #[test]
    fn framed_renders_are_windows_of_the_scaled_page_and_never_exceed_the_box() {
        use super::fixed::{Frame, PageFit, Pan, Placement, ReadingDirection};
        let book = Book::open_bytes(&framed_pdf(), "application/pdf").unwrap();

        // A plain frame is exactly the whole-page render.
        let (plain, placement) = book
            .render_page_framed(0, 100, 100, &Frame::FIT, None)
            .unwrap();
        let gray = book.render_page_gray(0, 100, 100).unwrap();
        assert_eq!(plain.pixels(), gray.pixels());
        assert_eq!(placement, Placement::whole(50, 100));

        // Fit width: 200 x 400 pt at 0.5 px/pt is 100 x 200; the window is the box.
        let width = Frame {
            fit: PageFit::Width,
            ..Frame::FIT
        };
        let full = book.render_page_gray(0, 100, 200).unwrap();
        let (top, p) = book.render_page_framed(0, 100, 100, &width, None).unwrap();
        assert_eq!(
            (
                p.x,
                p.y,
                p.width,
                p.height,
                p.virtual_width,
                p.virtual_height
            ),
            (0, 0, 100, 100, 100, 200)
        );
        assert_window(&top, &full, 0, 0);
        let (bottom, p) = book
            .render_page_framed(0, 100, 100, &width.at(Pan::End), None)
            .unwrap();
        assert_eq!((p.x, p.y), (0, 100));
        assert_window(&bottom, &full, 0, 100);

        // 300% of the fitted page (0.25 px/pt): 150 x 300, windowed in reading order.
        let zoomed = Frame {
            zoom: 3,
            ..Frame::FIT
        };
        let full = book.render_page_gray(0, 150, 300).unwrap();
        for (direction, pan, origin) in [
            (ReadingDirection::LeftToRight, Pan::Start, (0, 0)),
            (ReadingDirection::LeftToRight, Pan::End, (50, 200)),
            (ReadingDirection::RightToLeft, Pan::Start, (50, 0)),
            (
                ReadingDirection::LeftToRight,
                Pan::At { x: 20, y: 70 },
                (20, 70),
            ),
        ] {
            let frame = Frame {
                direction,
                pan,
                ..zoomed
            };
            let (window, p) = book.render_page_framed(0, 100, 100, &frame, None).unwrap();
            assert_eq!((p.virtual_width, p.virtual_height), (150, 300));
            assert_eq!((p.x, p.y), origin, "{direction:?} {pan:?}");
            assert_eq!((window.width, window.height), (100, 100));
            assert_window(&window, &full, p.x, p.y);
        }

        // The largest zoom of a full-screen fit-width frame still allocates one screen.
        let deepest = Frame {
            fit: PageFit::Width,
            zoom: 3,
            pan: Pan::End,
            ..Frame::FIT
        };
        let (window, p) = book
            .render_page_framed(0, 1_860, 2_480, &deepest, None)
            .unwrap();
        assert_eq!((window.width, window.height), (1_860, 2_480));
        assert_eq!(window.pixels().len() as u64, MAX_RENDER_BYTES);
        assert!(p.virtual_width > 1_860 * 2 && p.virtual_height > 2_480 * 4);
        assert!(book.render_page_framed(0, 0, 100, &width, None).is_err());
        assert!(book
            .render_page_framed(0, 2_481, 100, &width, None)
            .is_err());
    }

    #[test]
    fn content_bounds_trim_blank_margins_only_when_it_helps() {
        let book = Book::open_bytes(&rectangle_pdf(), "application/pdf").unwrap();
        let crop = book.content_bounds(0).unwrap().expect("margins to trim");
        // The rectangle spans x 50..150 and (top-down) y 25..75 of a 200 x 100 page.
        for (got, want) in [
            (crop.x0, 50.0),
            (crop.y0, 25.0),
            (crop.x1, 150.0),
            (crop.y1, 75.0),
        ] {
            assert!((got - want).abs() <= 2.0, "crop {crop:?}");
        }
        let (window, p) = book
            .render_page_framed(
                0,
                100,
                100,
                &super::fixed::Frame {
                    crop: true,
                    ..super::fixed::Frame::FIT
                },
                Some(crop),
            )
            .unwrap();
        assert_eq!(
            (p.virtual_width, p.virtual_height),
            (window.width, window.height)
        );
        assert!(window.width >= 98 && window.height <= 52, "{p:?}");
        let dark = window.pixels().iter().filter(|v| **v < 0x80).count();
        assert!(
            dark * 10 >= window.pixels().len() * 9,
            "the crop is the content"
        );

        let framed = Book::open_bytes(&framed_pdf(), "application/pdf").unwrap();
        assert!(framed.content_bounds(2).unwrap().is_none(), "blank page");
        assert!(
            framed.content_bounds(3).unwrap().is_none(),
            "nothing to trim"
        );
        assert!(
            framed.content_bounds(1).unwrap().is_none(),
            "a small mark would be enlarged out of proportion: no crop"
        );
        assert!(framed.content_bounds(0).unwrap().is_some());
        assert_eq!(ink_bounds(&[255; 16], 4, 4), None);
        assert_eq!(ink_bounds(&[0; 3], 4, 4), None);
    }

    #[test]
    fn pdf_outlines_become_contents_and_image_archives_have_none() {
        let book = Book::open_bytes(&framed_pdf(), "application/pdf").unwrap();
        let contents = book.contents().unwrap();
        let entries: Vec<_> = contents
            .iter()
            .map(|e| (e.title.as_str(), e.depth, e.page))
            .collect();
        assert_eq!(entries, [("Part One", 0, 0), ("Part Two", 0, 1)]);
        let comic = Book::open_bytes(&cbz_fixture(), "cbz").unwrap();
        assert!(comic.contents().unwrap().is_empty());
    }

    pub(super) fn cbz_fixture() -> Vec<u8> {
        stored_zip(&[("page.pgm", b"P5\n2 2\n255\n\x00\xff\x80\x40")])
    }

    fn pixel(p: &GrayPage, x: u32, y: u32) -> u8 {
        p.pixels()[(y * p.width + x) as usize]
    }

    #[test]
    fn pdf_page_renders_to_fit_the_box_in_gray() {
        let book = Book::open_bytes(&rectangle_pdf(), "application/pdf").expect("open pdf");
        assert!(!book.is_reflowable().unwrap());
        assert_eq!(book.page_count().unwrap(), 1);

        // 200 x 100 pt into 400 x 400 px: width-limited, zoom 2 → 400 x 200.
        let page = book.render_page_gray(0, 400, 400).expect("render");
        assert_eq!((page.width, page.height), (400, 200));
        assert_eq!(page.pixels().len(), 400 * 200);
        assert!(
            pixel(&page, 200, 100) < 32,
            "rectangle centre should be black"
        );
        assert!(pixel(&page, 10, 10) > 223, "corner should be white");
        assert!(pixel(&page, 390, 190) > 223, "corner should be white");
    }

    #[test]
    fn render_rejects_an_empty_box_and_a_missing_page() {
        let book = Book::open_bytes(&rectangle_pdf(), "application/pdf").unwrap();
        assert!(book.render_page_gray(0, 0, 100).is_err());
        assert!(book
            .render_page_gray(0, MAX_RENDER_DIMENSION + 1, 1)
            .is_err());
        assert!(book.render_page_gray(0, 2_480, 2_480).is_err());
        assert!(book.render_page_gray(5, 100, 100).is_err());
    }

    #[test]
    fn layout_rejects_nonfinite_and_nonpositive_dimensions() {
        let mut book = Book::open_bytes(&long_html(), "text/html").unwrap();
        assert!(book.layout(f32::NAN, 100.0, 10.0).is_err());
        assert!(book.layout(100.0, f32::INFINITY, 10.0).is_err());
        assert!(book.layout(100.0, 100.0, 0.0).is_err());
        assert!(book.layout(0.5, 100.0, 10.0).is_err());
        assert!(book.layout(4_097.0, 100.0, 10.0).is_err());
        assert!(book.layout(100.0, 100.0, 513.0).is_err());
    }

    #[test]
    fn native_layout_wrapper_leaves_the_mupdf_context_balanced() {
        let fixtures = [(rectangle_pdf(), "application/pdf"), (cbz_fixture(), "cbz")];
        for (bytes, magic) in fixtures {
            let mut book = Book::open_bytes(&bytes, magic).unwrap();
            book.layout(300.0, 420.0, 14.0).unwrap();
            assert_eq!(book.page_count().unwrap(), 1);
            let page = book.render_page_gray(0, 100, 100).unwrap();
            assert!(!page.pixels().is_empty());
        }

        let mut epub = Document::from_bytes(&epub_fixture(), "epub").unwrap();
        assert!(epub.layout(0.0, 400.0, 12.0).is_err());
        epub.layout(300.0, 400.0, 12.0).unwrap();
        assert!(epub.page_count().unwrap() > 0);
    }

    #[test]
    fn invalid_page_counts_are_errors() {
        assert_eq!(page_count_from_mupdf(3).unwrap(), 3);
        assert!(page_count_from_mupdf(-1).is_err());
    }

    #[test]
    fn reflowable_text_repaginates_with_font_size() {
        let mut book = Book::open_bytes(&long_html(), "text/html").expect("open html");
        assert!(book.is_reflowable().unwrap());

        // Roughly the Kindle Scribe's safe area at 300 dpi, in points.
        let (w, h) = (418.0, 528.0);
        book.layout(w, h, 10.0).unwrap();
        let small = book.page_count().unwrap();
        book.layout(w, h, 20.0).unwrap();
        let large = book.page_count().unwrap();
        assert!(small >= 1);
        assert!(
            large > small,
            "a larger font should need more pages ({small} at 10 pt, {large} at 20 pt)"
        );

        let page = book.render_page_gray(0, 1740, 2200).expect("render");
        assert!(
            page.pixels().iter().any(|&v| v < 128),
            "text should leave dark pixels on the page"
        );
    }

    #[test]
    fn file_backed_pdf_epub_and_cbz_open_and_render() {
        let dir = TempDocumentDir::new("formats");
        let pdf_path = dir.write("fixture.PDF", &rectangle_pdf());
        let epub_path = dir.write("fixture.epub", &epub_fixture());
        let cbz_path = dir.write("fixture.cbz", &cbz_fixture());

        let pdf = Book::open_path(&pdf_path).expect("open file-backed PDF");
        assert_eq!(pdf.page_count().unwrap(), 1);
        assert_eq!(
            pdf.render_page_gray(0, 400, 400).unwrap().pixels().len(),
            80_000
        );

        let mut epub = Book::open_path(&epub_path).expect("open file-backed EPUB");
        assert!(epub.is_reflowable().unwrap());
        epub.layout(418.0, 528.0, 12.0).unwrap();
        assert!(epub.page_count().unwrap() >= 1);
        assert!(!epub
            .render_page_gray(0, 400, 500)
            .unwrap()
            .pixels()
            .is_empty());

        let cbz = Book::open_path(&cbz_path).expect("open file-backed CBZ");
        assert!(!cbz.is_reflowable().unwrap());
        assert_eq!(cbz.page_count().unwrap(), 1);
        assert!(!cbz
            .render_page_gray(0, 400, 400)
            .unwrap()
            .pixels()
            .is_empty());
    }

    #[test]
    fn image_heavy_pdf_renders_within_output_budget() {
        let dir = TempDocumentDir::new("image-heavy");
        let path = dir.write("image-heavy.pdf", &image_pdf(2_048, 2_048));
        let book = Book::open_path(&path).expect("open image-heavy PDF");
        let page = book
            .render_page_gray(0, 1_860, 1_860)
            .expect("render image-heavy PDF");
        assert_eq!((page.width, page.height), (1_860, 1_860));
        assert_eq!(page.pixels().len(), 1_860 * 1_860);
        assert!(page.pixels().len() as u64 <= MAX_RENDER_BYTES);
    }

    #[test]
    fn file_backed_open_rejects_invalid_inputs() {
        let dir = TempDocumentDir::new("invalid-paths");
        let unsupported = dir.write("fixture.txt", &rectangle_pdf());
        let corrupt = dir.write("corrupt.pdf", b"%PDF-1.4\ntruncated");
        let missing = dir.0.join("missing.pdf");

        assert!(Book::open_path(&missing)
            .err()
            .unwrap()
            .0
            .contains("cannot inspect"));
        assert!(Book::open_path(&dir.0)
            .err()
            .unwrap()
            .0
            .contains("not a regular file"));
        assert!(Book::open_path(&unsupported)
            .err()
            .unwrap()
            .0
            .contains("unsupported document extension"));
        assert!(Book::open_path(&corrupt)
            .err()
            .unwrap()
            .0
            .contains("MuPDF could not open document"));
    }

    #[test]
    fn file_backed_open_rejects_mismatched_signatures_and_gzip() {
        let dir = TempDocumentDir::new("mismatched-signatures");
        let zip_as_pdf = dir.write("archive.pdf", &cbz_fixture());
        let pdf_as_cbz = dir.write("document.cbz", &rectangle_pdf());
        let html_as_epub = dir.write("markup.epub", b"<html><body>book</body></html>");
        let gzip_as_pdf = dir.write(
            "compressed.pdf",
            b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03",
        );

        for path in [&zip_as_pdf, &pdf_as_cbz, &html_as_epub, &gzip_as_pdf] {
            let error = Book::open_path(path)
                .err()
                .expect("signature must be rejected");
            assert!(
                error.0.contains("document signature does not match"),
                "{}: {error}",
                path.display()
            );
        }
    }

    #[test]
    fn file_backed_signature_read_is_bounded() {
        let dir = TempDocumentDir::new("signature-window");
        let mut prefix = vec![b'A'; 1024];
        prefix.extend_from_slice(b"%PDF-1.4\n");
        let path = dir.write("hidden.pdf", &prefix);
        let error = Book::open_path(path)
            .err()
            .expect("late PDF marker must be rejected");
        assert!(error.0.contains("document signature does not match"));
    }

    #[test]
    fn file_identity_detects_replacement() {
        let dir = TempDocumentDir::new("replacement");
        let path = dir.write("fixture.pdf", &rectangle_pdf());
        let before = FileIdentity::from_metadata(&fs::metadata(&path).unwrap());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let after = FileIdentity::from_metadata(&fs::metadata(&path).unwrap());
        assert_ne!(before, after);
    }

    #[cfg(unix)]
    #[test]
    fn file_backed_open_rejects_symlink_components() {
        use std::os::unix::fs::symlink;

        let dir = TempDocumentDir::new("symlink");
        let target = dir.write("target.pdf", &rectangle_pdf());
        let direct = dir.0.join("direct.pdf");
        symlink(&target, &direct).unwrap();
        assert!(Book::open_path(&direct)
            .err()
            .unwrap()
            .0
            .contains("symlink"));

        let real_parent = dir.0.join("real");
        fs::create_dir(&real_parent).unwrap();
        let nested = real_parent.join("nested.pdf");
        fs::write(&nested, rectangle_pdf()).unwrap();
        let linked_parent = dir.0.join("linked");
        symlink(&real_parent, &linked_parent).unwrap();
        assert!(Book::open_path(linked_parent.join("nested.pdf"))
            .err()
            .unwrap()
            .0
            .contains("symlink"));
    }

    #[test]
    fn render_plan_bounds_rounding_dimensions_and_memory() {
        let full = render_plan(Rect::new(0.0, 0.0, 1_860.0, 2_480.0), 1_860, 2_480).unwrap();
        assert_eq!((full.width, full.height), (1_860, 2_480));
        assert_eq!(full.bytes as u64, MAX_RENDER_BYTES);

        let fractional =
            render_plan(Rect::new(0.25, 0.25, 200.25, 100.25), 400, 400).expect("rounded plan");
        assert_eq!(
            fractional.bytes,
            fractional.stride * fractional.height as usize
        );
        assert!(fractional.bytes as u64 <= MAX_RENDER_BYTES);
        assert!(fractional.width <= 400);
        assert!(fractional.height <= 400);

        assert!(render_plan(Rect::new(0.0, 0.0, 100.0, 100.0), 2_480, 2_480).is_err());
        assert!(render_plan(Rect::new(f32::NAN, 0.0, 100.0, 100.0), 100, 100).is_err());
        assert!(render_plan(Rect::new(-f32::MAX, 0.0, f32::MAX, 100.0), 100, 100).is_err());
    }

    #[test]
    fn returned_pixmap_geometry_stride_and_buffer_are_checked() {
        let plan = render_plan(Rect::new(0.0, 0.0, 200.0, 100.0), 400, 400).unwrap();
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width,
            plan.height,
            1,
            false,
            plan.stride as isize,
            plan.bytes
        )
        .is_ok());
        assert!(validate_returned_pixmap(
            &plan,
            (plan.origin.0 + 1, plan.origin.1),
            plan.width,
            plan.height,
            1,
            false,
            plan.stride as isize,
            plan.bytes
        )
        .is_err());
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width,
            plan.height,
            1,
            false,
            -1,
            plan.bytes
        )
        .is_err());
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width + 1,
            plan.height,
            1,
            false,
            plan.stride as isize,
            plan.bytes
        )
        .is_err());
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width,
            plan.height,
            2,
            false,
            plan.stride as isize,
            plan.bytes
        )
        .is_err());
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width,
            plan.height,
            1,
            true,
            plan.stride as isize,
            plan.bytes
        )
        .is_err());
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width,
            plan.height,
            1,
            false,
            plan.stride as isize + 1,
            plan.bytes
        )
        .is_err());
        assert!(validate_returned_pixmap(
            &plan,
            plan.origin,
            plan.width,
            plan.height,
            1,
            false,
            plan.stride as isize,
            plan.bytes - 1
        )
        .is_err());
    }

    #[test]
    fn repeated_file_open_render_and_close_cycles_recover() {
        let dir = TempDocumentDir::new("cycles");
        let path = dir.write("fixture.pdf", &rectangle_pdf());
        for _ in 0..16 {
            let book = Book::open_path(&path).unwrap();
            let page = book.render_page_gray(0, 400, 400).unwrap();
            assert_eq!(
                (page.width, page.height, page.pixels().len()),
                (400, 200, 80_000)
            );
        }
    }

    #[test]
    fn garbage_is_an_error_not_a_crash() {
        assert!(Book::open_bytes(b"not a document", "application/pdf").is_err());
    }

    fn chapter(title: &str, extra: &str) -> String {
        let body: String = (0..60)
            .map(|i| {
                format!("<p>{title} paragraph {i} with enough words to wrap a line or two.</p>")
            })
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>{title}</title></head><body>{body}{extra}</body></html>"#
        )
    }

    fn toc_epub(with_ncx: bool) -> Vec<u8> {
        toc_epub_with(with_ncx.then(|| TOC_NCX.to_owned()))
    }

    const TOC_NCX: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><head></head><docTitle><text>Contents Test</text></docTitle>
<navMap>
<navPoint id="n1" playOrder="1"><navLabel><text>  Chapter
   One  </text></navLabel><content src="c1.xhtml"/>
  <navPoint id="n2" playOrder="2"><navLabel><text>Late Section</text></navLabel><content src="c1.xhtml#late"/></navPoint>
</navPoint>
<navPoint id="n3" playOrder="3"><navLabel><text>Chapter Two</text></navLabel><content src="c2.xhtml"/></navPoint>
<navPoint id="n4" playOrder="4"><navLabel><text>Website</text></navLabel><content src="https://example.invalid/"/></navPoint>
</navMap></ncx>"#;

    /// An outline 12 levels deep along its first entry, then `wide` top-level siblings: half
    /// external links (skipped but visited), half chapter two.
    fn deep_wide_ncx(wide: usize) -> String {
        let mut ncx = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><head></head><docTitle><text>Big</text></docTitle><navMap>"#,
        );
        let mut id = 0;
        for level in 0..12 {
            id += 1;
            ncx.push_str(&format!(
                r#"<navPoint id="d{id}"><navLabel><text>Level {level}</text></navLabel><content src="c1.xhtml"/>"#
            ));
        }
        ncx.push_str(&"</navPoint>".repeat(12));
        for index in 0..wide {
            id += 1;
            let src = if index % 2 == 0 {
                "https://example.invalid/"
            } else {
                "c2.xhtml"
            };
            ncx.push_str(&format!(
                r#"<navPoint id="w{id}"><navLabel><text>Wide {index}</text></navLabel><content src="{src}"/></navPoint>"#
            ));
        }
        ncx.push_str("</navMap></ncx>");
        ncx
    }

    fn toc_epub_with(ncx: Option<String>) -> Vec<u8> {
        let with_ncx = ncx.is_some();
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let (ncx_item, spine_toc) = if with_ncx {
            (
                r#"<item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>"#,
                r#" toc="ncx""#,
            )
        } else {
            ("", "")
        };
        let package = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="bookid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="bookid">ignite-toc</dc:identifier><dc:title>Contents Test</dc:title><dc:language>en</dc:language></metadata>
<manifest>{ncx_item}<item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine{spine_toc}><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"#
        );
        let c1 = chapter(
            "One",
            r#"<h2 id="late">Late Section</h2><p>The end of one.</p>"#,
        );
        let c2 = chapter("Two", "");
        let mut entries: Vec<(&str, &[u8])> = vec![
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", package.as_bytes()),
            ("OEBPS/c1.xhtml", c1.as_bytes()),
            ("OEBPS/c2.xhtml", c2.as_bytes()),
        ];
        if let Some(ncx) = ncx.as_deref() {
            entries.push(("OEBPS/toc.ncx", ncx.as_bytes()));
        }
        stored_zip(&entries)
    }

    /// A contents page of links (like Project Gutenberg's) followed by two chapters.
    fn linked_epub() -> Vec<u8> {
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let package = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="bookid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="bookid">ignite-links</dc:identifier><dc:title>Links Test</dc:title><dc:language>en</dc:language></metadata>
<manifest><item id="toc" href="toc.xhtml" media-type="application/xhtml+xml"/><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="toc"/><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"#;
        let toc = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Contents</title></head><body>
<h1>Contents</h1>
<p><a href="c1.xhtml">CHAPTER ONE</a></p>
<p><a href="c1.xhtml#late">LATE SECTION</a></p>
<p><a href="c2.xhtml">CHAPTER TWO</a></p>
<p><a href="https://example.invalid/">WEBSITE</a></p>
<p><a href="missing.xhtml">MISSING FILE</a></p>
<p><a href="c2.xhtml#no-such-id">BAD ANCHOR</a></p>
</body></html>"#;
        let c1 = chapter(
            "One",
            r#"<h2 id="late">Late Section</h2><p>The end of one.</p>"#,
        );
        let c2 = chapter("Two", "");
        stored_zip(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", package),
            ("OEBPS/toc.xhtml", toc),
            ("OEBPS/c1.xhtml", c1.as_bytes()),
            ("OEBPS/c2.xhtml", c2.as_bytes()),
        ])
    }

    #[test]
    fn page_links_resolve_internal_links_to_pages_and_drop_the_rest() {
        let mut book = Book::open_bytes(&linked_epub(), "epub").unwrap();
        book.layout(300.0, 400.0, 12.0).unwrap();
        let counts = book.chapter_page_counts().unwrap();
        let (one, two) = (counts[0], counts[0] + counts[1]);
        let (width, height) = (600, 800);
        let links = book.page_links(0, width, height).unwrap();
        let targets: Vec<u32> = links.iter().map(|link| link.page).collect();
        assert_eq!(targets.len(), 4, "{links:?}");
        assert_eq!(targets[0], one, "chapter one");
        assert!(
            targets[1] > one && targets[1] < two,
            "the anchor inside chapter one"
        );
        assert_eq!(targets[2], two, "chapter two");
        assert_eq!(
            targets[3], two,
            "an unknown anchor falls back to its chapter; the web link and the missing file are \
             dropped, and nothing panics"
        );
        for pair in links.windows(2).take(2) {
            assert!(
                pair[0].y + pair[0].h <= pair[1].y + 1,
                "in reading order: {pair:?}"
            );
        }
        for link in &links {
            assert!(link.w > 0 && link.h > 0);
            assert!(
                link.x + link.w <= width && link.y + link.h <= height,
                "{link:?}"
            );
        }
        // Scaled with the image: the same links in an image twice the size.
        let doubled = book.page_links(0, width * 2, height * 2).unwrap();
        assert_eq!(doubled.len(), links.len());
        assert!(doubled[0].y.abs_diff(links[0].y * 2) <= 2);

        // Another layout resolves to that layout's pages.
        book.layout(300.0, 400.0, 20.0).unwrap();
        let larger = book.page_links(0, width, height).unwrap();
        assert_eq!(larger[0].page, book.chapter_page_counts().unwrap()[0]);

        // A page without links, and fixed layouts, have none.
        assert!(book.page_links(one + 1, width, height).unwrap().is_empty());
        let pdf = Book::open_bytes(&rectangle_pdf(), "pdf").unwrap();
        assert!(pdf.page_links(0, width, height).unwrap().is_empty());
    }

    #[test]
    fn contents_resolve_to_pages_of_the_current_layout() {
        let mut book = Book::open_bytes(&toc_epub(true), "epub").unwrap();
        book.layout(300.0, 400.0, 12.0).unwrap();
        let contents = book.contents().unwrap();
        let titles: Vec<_> = contents
            .iter()
            .map(|e| (e.title.as_str(), e.depth))
            .collect();
        assert_eq!(
            titles,
            [("Chapter One", 0), ("Late Section", 1), ("Chapter Two", 0)],
            "whitespace collapsed, nesting kept, external link skipped"
        );
        let counts = book.chapter_page_counts().unwrap();
        assert_eq!(contents[0].page, 0);
        assert_eq!(
            contents[2].page, counts[0],
            "chapter two starts after chapter one"
        );
        assert!(contents[1].page > 0 && contents[1].page < counts[0]);

        // Another layout moves every entry with it.
        book.layout(300.0, 400.0, 20.0).unwrap();
        let larger = book.contents().unwrap();
        assert_eq!(larger[2].page, book.chapter_page_counts().unwrap()[0]);
        assert!(larger[2].page > contents[2].page);
    }

    #[test]
    fn contents_walk_is_bounded_in_depth_entries_and_visits() {
        let mut book =
            Book::open_bytes(&toc_epub_with(Some(deep_wide_ncx(3_000))), "epub").unwrap();
        book.layout(300.0, 400.0, 12.0).unwrap();
        let contents = book.contents().unwrap();
        assert_eq!(contents.len(), MAX_CONTENTS_ENTRIES, "entries capped");
        let depths: Vec<_> = contents.iter().take(7).map(|e| e.depth).collect();
        assert_eq!(
            depths,
            [0, 1, 2, 3, 4, 5, 0],
            "levels below the limit are not visited"
        );
        assert_eq!(contents[6].title, "Wide 1", "external links skipped");
        assert!(contents.iter().all(|e| e.depth <= MAX_CONTENTS_DEPTH));

        // The visit budget counts skipped entries too: 6 deep entries, then 20 wide ones of which
        // every other one is kept.
        let visited = book
            .contents_within(ContentsLimits {
                entries: MAX_CONTENTS_ENTRIES,
                visits: 26,
                depth: MAX_CONTENTS_DEPTH,
            })
            .unwrap();
        assert_eq!(visited.len(), 6 + 10);
        let shallow = book
            .contents_within(ContentsLimits {
                entries: 3,
                visits: usize::MAX,
                depth: 0,
            })
            .unwrap();
        let titles: Vec<_> = shallow.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, ["Level 0", "Wide 1", "Wide 3"]);
    }

    #[test]
    fn books_without_an_outline_get_spine_sections_and_fixed_layouts_none() {
        let mut book = Book::open_bytes(&toc_epub(false), "epub").unwrap();
        book.layout(300.0, 400.0, 12.0).unwrap();
        let counts = book.chapter_page_counts().unwrap();
        assert_eq!(
            book.contents().unwrap(),
            vec![
                ContentsEntry {
                    title: "Section 1".into(),
                    depth: 0,
                    page: 0
                },
                ContentsEntry {
                    title: "Section 2".into(),
                    depth: 0,
                    page: counts[0]
                },
            ]
        );
        let pdf = Book::open_bytes(&rectangle_pdf(), "application/pdf").unwrap();
        assert!(pdf.contents().unwrap().is_empty());
        assert_eq!(contents_title(" a\t b\u{7}c "), "a bc");
        assert_eq!(
            contents_title(&"x".repeat(400)).chars().count(),
            MAX_CONTENTS_TITLE_CHARS
        );
    }
}
