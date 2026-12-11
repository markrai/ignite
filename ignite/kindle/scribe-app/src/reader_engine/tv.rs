//! Television-native rendering from the document itself (FT.4D.2d, experimental casting only).
//!
//! The TV is not shown the Kindle's grayscale page. A separate [`Book`] (its own MuPDF document,
//! never the one the Kindle reader lays out) is rendered here in RGB:
//!
//! - fixed layouts (PDF, CBZ): the original page, colours untouched and never inverted, fitted
//!   whole into the TV's safe area;
//! - reflowable EPUB: laid out for the TV as two landscape columns, styled with the Kindle's
//!   effective theme, and mapped to the Kindle's position through layout-independent text
//!   offsets ([`TextSpan`]), never page numbers.

use mupdf::text_page::{TextBlockType, TextPageFlags};
use mupdf::{Colorspace, Device, IRect, Matrix, Pixmap, Rect};

use super::{Book, ReaderError};

/// Set while a TV renderer follows an EPUB (FT.4D.2d): the reader worker then attaches the
/// displayed page's [`TextSpan`] to each rendered page. Off, nothing extra is computed.
pub static CAST_SPANS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Largest TV canvas side accepted (the protocol's limit is 1920 x 1080).
pub const MAX_TV_SIDE: u32 = 1920;

/// Packed 8-bit RGB, rows `width * 3` bytes apart.
pub struct Rgb {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// The text a reflowable page shows, as units of its chapter (see `location::TextAnchor`):
/// `start..end`, the same in every layout of the same book.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSpan {
    pub chapter: u32,
    pub start: u32,
    pub end: u32,
}

impl TextSpan {
    /// Position ordering across chapters: `(chapter, offset)`.
    pub fn starts_before(&self, chapter: u32, offset: u32) -> bool {
        (self.chapter, self.start) < (chapter, offset)
    }

    /// True when the two spans share text. An empty span (a page without units, such as a
    /// blank page) shares its position with a span that contains it.
    pub fn overlaps(&self, other: &TextSpan) -> bool {
        if self.chapter != other.chapter {
            return false;
        }
        let (a, b) = (self.start, self.end.max(self.start + 1));
        let (c, d) = (other.start, other.end.max(other.start + 1));
        a < d && c < b
    }
}

fn check_box(w: u32, h: u32) -> Result<(), ReaderError> {
    if w == 0 || h == 0 || w > MAX_TV_SIDE || h > MAX_TV_SIDE {
        return Err(ReaderError(format!("TV canvas {w}x{h} out of range")));
    }
    Ok(())
}

fn page_index(index: u32) -> Result<i32, ReaderError> {
    i32::try_from(index).map_err(|_| ReaderError("page index too large".into()))
}

/// An RGB canvas filled with `bg`.
pub fn canvas(width: u32, height: u32, bg: [u8; 3]) -> Result<Pixmap, ReaderError> {
    check_box(width, height)?;
    let mut pixmap = Pixmap::new_with_w_h(
        &Colorspace::device_rgb(),
        width as i32,
        height as i32,
        false,
    )?;
    if pixmap.n() != 3 || pixmap.stride() != width as isize * 3 {
        return Err(ReaderError("RGB canvas has unexpected geometry".into()));
    }
    for px in pixmap.samples_mut().as_chunks_mut::<3>().0 {
        px.copy_from_slice(&bg);
    }
    Ok(pixmap)
}

/// The canvas's pixels as packed RGB.
pub fn into_rgb(pixmap: &Pixmap) -> Result<Rgb, ReaderError> {
    let (width, height) = (pixmap.width(), pixmap.height());
    if pixmap.n() != 3 || pixmap.alpha() || pixmap.stride() != width as isize * 3 {
        return Err(ReaderError("RGB canvas has unexpected geometry".into()));
    }
    Ok(Rgb {
        width,
        height,
        data: pixmap.samples().to_vec(),
    })
}

impl Book {
    /// Applies a complete user stylesheet to this document only (MuPDF styles each document
    /// separately; the Kindle reader's own document is unaffected).
    pub fn set_style_css(&mut self, book_styles: bool, css: &str) -> Result<(), ReaderError> {
        Ok(self.doc.style(book_styles, Some(css))?)
    }

    /// Fixed layouts: page `index` whole, as large as fits in `box_w` x `box_h` (enlarged when
    /// smaller), aspect ratio kept, in the document's own colours on white.
    pub fn render_fit_rgb(&self, index: u32, box_w: u32, box_h: u32) -> Result<Rgb, ReaderError> {
        check_box(box_w, box_h)?;
        let page = self.doc.load_page(page_index(index)?)?;
        let bounds = page.bounds()?;
        let (pw, ph) = (bounds.x1 - bounds.x0, bounds.y1 - bounds.y0);
        if !(pw.is_finite() && ph.is_finite() && pw > 0.0 && ph > 0.0) {
            return Err(ReaderError("page has no area".into()));
        }
        let scale = (box_w as f32 / pw).min(box_h as f32 / ph);
        let width = ((pw * scale).floor() as u32).clamp(1, box_w);
        let height = ((ph * scale).floor() as u32).clamp(1, box_h);
        let pixmap = canvas(width, height, [255, 255, 255])?;
        {
            let device = Device::from_pixmap(&pixmap)?;
            let ctm = Matrix::new(
                scale,
                0.0,
                0.0,
                scale,
                -bounds.x0 * scale,
                -bounds.y0 * scale,
            );
            page.run(&device, &ctm)?;
        }
        into_rgb(&pixmap)
    }

    /// Draws reflowable page `index` onto `canvas` at `(x, y)`, `scale` pixels per layout point,
    /// clipped to `clip` so nothing reaches outside its column.
    pub fn draw_page_rgb(
        &self,
        index: u32,
        canvas: &Pixmap,
        x: f32,
        y: f32,
        scale: f32,
        clip: IRect,
    ) -> Result<(), ReaderError> {
        let page = self.doc.load_page(page_index(index)?)?;
        let bounds = page.bounds()?;
        let device = Device::from_pixmap_with_clip(canvas, clip)?;
        let ctm = Matrix::new(
            scale,
            0.0,
            0.0,
            scale,
            x - bounds.x0 * scale,
            y - bounds.y0 * scale,
        );
        page.run(&device, &ctm)?;
        Ok(())
    }

    /// The horizontal extent of everything on page `index` (text and images), in layout points
    /// relative to the page's left edge. `None` for an empty page.
    pub fn content_extent_x(&self, index: u32) -> Result<Option<(f32, f32)>, ReaderError> {
        let page = self.doc.load_page(page_index(index)?)?;
        let left = page.bounds()?.x0;
        let text = page.to_text_page(TextPageFlags::PRESERVE_IMAGES)?;
        let mut extent: Option<(f32, f32)> = None;
        for block in text.blocks() {
            if !matches!(block.r#type(), TextBlockType::Text | TextBlockType::Image) {
                continue;
            }
            let mut add = |r: Rect| {
                if r.x1 > r.x0 && r.x0.is_finite() && r.x1.is_finite() {
                    extent = Some(match extent {
                        Some((a, b)) => (a.min(r.x0 - left), b.max(r.x1 - left)),
                        None => (r.x0 - left, r.x1 - left),
                    });
                }
            };
            if block.r#type() == TextBlockType::Image {
                add(block.bounds());
            } else {
                for line in block.lines() {
                    add(line.bounds());
                }
            }
        }
        Ok(extent)
    }

    /// Unit offsets of each page start in `chapter`, followed by the chapter's total: the table
    /// that turns a [`TextSpan`] into a page of this layout (one text pass over the chapter).
    pub fn chapter_unit_starts(&self, chapter: u32) -> Result<Vec<u32>, ReaderError> {
        let counts = self.chapter_page_counts()?;
        let Some(&pages) = counts.get(chapter as usize) else {
            return Err(ReaderError(format!("chapter {chapter} is missing")));
        };
        let first: u32 = counts[..chapter as usize].iter().sum();
        let mut starts = Vec::with_capacity(pages as usize + 1);
        let mut seen = 0u32;
        for page in first..first + pages {
            starts.push(seen);
            let units = u32::try_from(self.page_units(page)?.len())
                .map_err(|_| ReaderError("page too long".into()))?;
            seen = seen.saturating_add(units);
        }
        starts.push(seen);
        Ok(starts)
    }
}

/// The span of page `page_in_chapter` from a [`Book::chapter_unit_starts`] table.
pub fn span_from(chapter: u32, starts: &[u32], page_in_chapter: u32) -> Option<TextSpan> {
    let i = page_in_chapter as usize;
    Some(TextSpan {
        chapter,
        start: *starts.get(i)?,
        end: *starts.get(i + 1)?,
    })
}

/// The page of a chapter (from its starts table) that holds unit `offset`: the last page starting
/// at or before it. An offset at or past the end is the chapter's last page.
pub fn page_holding(starts: &[u32], offset: u32) -> u32 {
    let pages = starts.len().saturating_sub(1);
    if pages == 0 {
        return 0;
    }
    let holding = starts[..pages]
        .partition_point(|&start| start <= offset)
        .saturating_sub(1);
    holding as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_overlap_only_where_they_share_text() {
        let a = TextSpan {
            chapter: 1,
            start: 10,
            end: 20,
        };
        assert!(a.overlaps(&TextSpan {
            chapter: 1,
            start: 19,
            end: 30
        }));
        assert!(!a.overlaps(&TextSpan {
            chapter: 1,
            start: 20,
            end: 30
        }));
        assert!(!a.overlaps(&TextSpan {
            chapter: 2,
            start: 10,
            end: 20
        }));
        // A blank page sits at a position.
        assert!(a.overlaps(&TextSpan {
            chapter: 1,
            start: 15,
            end: 15
        }));
        assert!(!a.overlaps(&TextSpan {
            chapter: 1,
            start: 20,
            end: 20
        }));
        assert!(a.starts_before(1, 11) && !a.starts_before(1, 10) && a.starts_before(2, 0));
    }

    #[test]
    fn pages_hold_their_offsets() {
        let starts = [0, 100, 250, 250, 400];
        assert_eq!(page_holding(&starts, 0), 0);
        assert_eq!(page_holding(&starts, 99), 0);
        assert_eq!(page_holding(&starts, 100), 1);
        // An empty page (250..250) holds nothing: 250 belongs to the page after it.
        assert_eq!(page_holding(&starts, 250), 3);
        assert_eq!(page_holding(&starts, 399), 3);
        assert_eq!(page_holding(&starts, 10_000), 3);
        assert_eq!(page_holding(&[0], 5), 0);
        assert_eq!(
            span_from(4, &starts, 1),
            Some(TextSpan {
                chapter: 4,
                start: 100,
                end: 250
            })
        );
        assert_eq!(span_from(4, &starts, 4), None);
    }
}
