//! Fixed-layout (PDF, CBZ) page framing (FT.4B).
//!
//! A fixed-layout page is scaled by its [`PageFit`] and zoom step, optionally cropped to its
//! content, and shown through a screen-sized window: the [`Frame`] says how, the [`Placement`] of
//! a render says where the window ended up. Rendering never allocates more than the window, so
//! zooming in does not grow page images beyond one screen.
//!
//! Page turns walk the window through the page in reading order before moving to the next page:
//! rows left to right (or right to left for manga), top to bottom, with a little overlap. When the
//! whole page fits there is nothing to walk and a turn changes the page, as before.

use serde::{Deserialize, Serialize};

/// How the page is scaled before zooming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageFit {
    /// The whole page fits the screen.
    #[default]
    Page,
    /// The page width fills the screen; tall pages scroll down in steps.
    Width,
}

impl PageFit {
    pub fn label(self) -> &'static str {
        match self {
            Self::Page => "FIT PAGE",
            Self::Width => "FIT WIDTH",
        }
    }
}

/// Reading order of a page's rows (and of the page-turn taps): comics left to right, manga right
/// to left. Pages always advance in document order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingDirection {
    #[default]
    LeftToRight,
    RightToLeft,
}

impl ReadingDirection {
    pub fn label(self) -> &'static str {
        match self {
            Self::LeftToRight => "L TO R",
            Self::RightToLeft => "R TO L",
        }
    }

    pub fn is_rtl(self) -> bool {
        self == Self::RightToLeft
    }
}

/// Zoom steps, in percent of the fitted size. Bounded: the largest window is still one screen.
pub const ZOOM_STEPS: [u16; 4] = [100, 150, 200, 300];

/// Where the window sits on the scaled page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pan {
    /// The first window in reading order (top, left or right edge by direction).
    Start,
    /// The last window in reading order.
    End,
    /// A window origin in scaled-page pixels (clamped to the page).
    At { x: u32, y: u32 },
}

/// How a fixed-layout page is framed on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub fit: PageFit,
    /// Index into [`ZOOM_STEPS`].
    pub zoom: u8,
    /// Crop the page to its content (blank margins trimmed).
    pub crop: bool,
    pub direction: ReadingDirection,
    pub pan: Pan,
}

impl Frame {
    /// The whole page fitted to the screen: what the reader always showed before FT.4B, and what
    /// reflowable (EPUB) pages use.
    pub const FIT: Self = Self {
        fit: PageFit::Page,
        zoom: 0,
        crop: false,
        direction: ReadingDirection::LeftToRight,
        pan: Pan::Start,
    };

    pub fn zoom_percent(self) -> u16 {
        ZOOM_STEPS[usize::from(self.zoom).min(ZOOM_STEPS.len() - 1)]
    }

    pub fn can_zoom_in(self) -> bool {
        usize::from(self.zoom) + 1 < ZOOM_STEPS.len()
    }

    pub fn can_zoom_out(self) -> bool {
        self.zoom > 0
    }

    /// True when the page is simply fitted: the plain whole-page render applies.
    pub fn is_plain(self) -> bool {
        self.fit == PageFit::Page && self.zoom_percent() == 100 && !self.crop
    }

    /// True when `other` scales the page identically (only the window may differ).
    pub fn same_scale(self, other: Self) -> bool {
        self.fit == other.fit
            && self.zoom_percent() == other.zoom_percent()
            && self.crop == other.crop
    }

    /// This frame with the window at `pan`.
    pub fn at(self, pan: Pan) -> Self {
        Self { pan, ..self }
    }
}

impl Default for Frame {
    fn default() -> Self {
        Self::FIT
    }
}

/// The window a render produced: `width` x `height` pixels at (`x`, `y`) of a page scaled to
/// `virtual_width` x `virtual_height`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub virtual_width: u32,
    pub virtual_height: u32,
}

impl Placement {
    /// A whole page rendered at `width` x `height`.
    pub fn whole(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
            virtual_width: width,
            virtual_height: height,
        }
    }

    pub fn max_x(&self) -> u32 {
        self.virtual_width.saturating_sub(self.width)
    }

    pub fn max_y(&self) -> u32 {
        self.virtual_height.saturating_sub(self.height)
    }

    /// True when part of the page lies outside the window.
    pub fn pans(&self) -> bool {
        self.max_x() > 0 || self.max_y() > 0
    }

    /// The window origin `pan` selects on a page of this geometry.
    pub fn resolve(&self, pan: Pan, direction: ReadingDirection) -> (u32, u32) {
        let (max_x, max_y) = (self.max_x(), self.max_y());
        let rtl = direction.is_rtl();
        match pan {
            Pan::Start => (if rtl { max_x } else { 0 }, 0),
            Pan::End => (if rtl { 0 } else { max_x }, max_y),
            Pan::At { x, y } => (x.min(max_x), y.min(max_y)),
        }
    }
}

/// The result of a page turn on a framed page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Move the window on the same page.
    Pan(Pan),
    /// Leave the page: forward opens the next page at its start, backward the previous one at
    /// its end.
    Page { forward: bool },
}

/// Overlap kept between consecutive windows, in tenths of the window.
const STEP_TENTHS: u32 = 9;

/// The next window in reading order (or the page boundary) from `pan` on a page whose geometry
/// `geometry` describes.
pub fn step(geometry: &Placement, pan: Pan, direction: ReadingDirection, forward: bool) -> Step {
    let (x, y) = geometry.resolve(pan, direction);
    let (max_x, max_y) = (geometry.max_x(), geometry.max_y());
    let sx = (geometry.width * STEP_TENTHS / 10).max(1);
    let sy = (geometry.height * STEP_TENTHS / 10).max(1);
    // Along a row, "ahead" is rightwards for LTR and leftwards for RTL.
    let ahead = forward != direction.is_rtl();
    let row_start = if direction.is_rtl() { max_x } else { 0 };
    let row_end = if direction.is_rtl() { 0 } else { max_x };
    let at = |x, y| Step::Pan(Pan::At { x, y });
    if ahead && x < max_x {
        return at((x + sx).min(max_x), y);
    }
    if !ahead && x > 0 {
        return at(x.saturating_sub(sx), y);
    }
    if forward && y < max_y {
        return at(row_start, (y + sy).min(max_y));
    }
    if !forward && y > 0 {
        return at(row_end, y.saturating_sub(sy));
    }
    Step::Page { forward }
}

#[cfg(test)]
mod tests;
