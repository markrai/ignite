use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ReaderPaths;
use crate::reader_engine::fixed::Frame;
pub use crate::reader_engine::fixed::{PageFit, ReadingDirection};
use crate::reader_engine::session::PageLayout;
use crate::reader_engine::typography::TextStyle;
pub use crate::reader_engine::typography::{FontFamily, LineSpacing, TextAlign};

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 1024;

/// Panel pixels per layout point in the immersive reader. A Kindle Scribe (1860 x 2480) shows a
/// 12 pt setting at 39 px: the scale of the pre-FT.4A reader, whose 550 x 720 pt page filled the
/// 2350 px below its 130 px bar (3.26 px/pt), so every size keeps its physical size.
pub const READER_PX_PER_PT: f32 = 3.25;

/// EPUB base font size. Serialized names of the original four sizes are unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontSize {
    Tiny,
    Small,
    #[default]
    Normal,
    Medium,
    Large,
    ExtraLarge,
    Huge,
    Giant,
}

impl FontSize {
    pub const ALL: [Self; 8] = [
        Self::Tiny,
        Self::Small,
        Self::Normal,
        Self::Medium,
        Self::Large,
        Self::ExtraLarge,
        Self::Huge,
        Self::Giant,
    ];

    /// The size in points, which is also its label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Tiny => "9",
            Self::Small => "10",
            Self::Normal => "12",
            Self::Medium => "14",
            Self::Large => "16",
            Self::ExtraLarge => "20",
            Self::Huge => "24",
            Self::Giant => "30",
        }
    }

    pub fn em(self) -> f32 {
        match self {
            Self::Tiny => 9.0,
            Self::Small => 10.0,
            Self::Normal => 12.0,
            Self::Medium => 14.0,
            Self::Large => 16.0,
            Self::ExtraLarge => 20.0,
            Self::Huge => 24.0,
            Self::Giant => 30.0,
        }
    }
}

/// Outer page margins of the immersive EPUB reader. Serialized names of the original three
/// presets are unchanged; their widths were redefined in FT.4A because Ignite now supplies the
/// whole outer margin (MuPDF's own font-relative page margins are disabled).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Margins {
    Narrow,
    #[default]
    Default,
    Medium,
    Wide,
}

impl Margins {
    pub const ALL: [Self; 4] = [Self::Narrow, Self::Default, Self::Medium, Self::Wide];

    pub fn label(self) -> &'static str {
        match self {
            Self::Narrow => "NARROW",
            Self::Default => "NORMAL",
            Self::Medium => "WIDE",
            Self::Wide => "WIDEST",
        }
    }

    /// Side margin as thousandths of the panel width.
    pub fn side_permille(self) -> u32 {
        match self {
            Self::Narrow => 30,
            Self::Default => 60,
            Self::Medium => 90,
            Self::Wide => 120,
        }
    }
}

fn book_styles_default() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadingPreferences {
    pub font: FontSize,
    pub margins: Margins,
    /// Draw CBZ pages (and their covers) as negatives. For a panel whose system-wide colour
    /// inversion (Kindle Dark Mode) would otherwise show comic artwork as a negative.
    /// Absent in records written before the option existed, which keep it off.
    #[serde(default)]
    pub invert_comics: bool,
    /// EPUB typography (FT.4A). Absent in older records, which keep the book's own choices.
    #[serde(default)]
    pub family: FontFamily,
    #[serde(default)]
    pub line_spacing: LineSpacing,
    #[serde(default)]
    pub align: TextAlign,
    /// Keep the book's stylesheets (publisher CSS).
    #[serde(default = "book_styles_default")]
    pub book_styles: bool,
    /// Fixed-layout (PDF, CBZ) framing (FT.4B). Absent in older records: whole pages, uncropped,
    /// left to right, as before.
    #[serde(default)]
    pub fit: PageFit,
    #[serde(default)]
    pub crop: bool,
    #[serde(default)]
    pub direction: ReadingDirection,
}

impl Default for ReadingPreferences {
    fn default() -> Self {
        Self {
            font: FontSize::default(),
            margins: Margins::default(),
            invert_comics: false,
            family: FontFamily::default(),
            line_spacing: LineSpacing::default(),
            align: TextAlign::default(),
            book_styles: true,
            fit: PageFit::default(),
            crop: false,
            direction: ReadingDirection::default(),
        }
    }
}

impl ReadingPreferences {
    /// The preferences that apply to `name`: typography for EPUB; framing for PDF and CBZ, and
    /// comic inversion for CBZ only.
    pub fn for_book(self, name: &Path) -> Self {
        if has_extension(name, "epub") {
            Self {
                invert_comics: false,
                fit: PageFit::default(),
                crop: false,
                direction: ReadingDirection::default(),
                ..self
            }
        } else {
            Self {
                invert_comics: self.invert_comics && is_comic(name),
                fit: self.fit,
                crop: self.crop,
                direction: self.direction,
                ..Self::default()
            }
        }
    }

    /// The frame a fixed-layout book opens with (whole page view, start of the first window).
    pub fn frame(self) -> Frame {
        Frame {
            fit: self.fit,
            crop: self.crop,
            direction: self.direction,
            ..Frame::FIT
        }
    }

    /// True for image archives, whose pages comic inversion applies to.
    pub fn is_comic_book(name: &Path) -> bool {
        is_comic(name)
    }

    /// True when rendered pages of `name` are drawn inverted.
    pub fn inverts_pages(self, name: &Path) -> bool {
        self.for_book(name).invert_comics
    }

    /// True for books shown in the immersive EPUB reader (typography applies).
    pub fn is_reflowable_book(name: &Path) -> bool {
        has_extension(name, "epub")
    }

    /// The EPUB text style these preferences select. Ignite manages the outer margins.
    pub fn text_style(self) -> TextStyle {
        TextStyle {
            font: self.family,
            line_spacing: self.line_spacing,
            align: self.align,
            book_styles: self.book_styles,
            managed_margins: true,
        }
    }

    /// The layout that fills a `width` x `height` pixel text area at [`READER_PX_PER_PT`], so a
    /// rendered page uses the whole area instead of being letterboxed.
    pub fn page_layout(self, width: u32, height: u32) -> PageLayout {
        PageLayout {
            width: width.max(1) as f32 / READER_PX_PER_PT,
            height: height.max(1) as f32 / READER_PX_PER_PT,
            em: self.font.em(),
            style: self.text_style(),
        }
    }
}

fn is_comic(name: &Path) -> bool {
    has_extension(name, "cbz")
}

fn has_extension(name: &Path, wanted: &str) -> bool {
    name.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(wanted))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    preferences: ReadingPreferences,
}

fn require_regular(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => Ok(true),
        Ok(_) => Err("unsafe reading preferences file".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub fn load(paths: &ReaderPaths) -> Result<ReadingPreferences, String> {
    let path = paths.preferences_path()?;
    if !require_regular(&path)? {
        return Ok(ReadingPreferences::default());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|error| error.to_string())?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("reading preferences exceed size limit".into());
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if record.version != VERSION {
        return Err("unsupported reading preferences version".into());
    }
    Ok(record.preferences)
}

pub fn save(paths: &ReaderPaths, preferences: ReadingPreferences) -> Result<(), String> {
    let path = paths.preferences_path()?;
    require_regular(&path)?;
    let pending = path.with_file_name("reading-preferences-v1.tmp");
    if require_regular(&pending)? {
        fs::remove_file(&pending).map_err(|error| error.to_string())?;
    }
    let bytes = serde_json::to_vec(&Record {
        version: VERSION,
        preferences,
    })
    .map_err(|error| error.to_string())?;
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

#[cfg(test)]
mod tests;
