use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ReaderPaths;
use crate::reader_engine::session::PageLayout;

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontSize {
    Small,
    #[default]
    Normal,
    Large,
    ExtraLarge,
}

impl FontSize {
    pub const ALL: [Self; 4] = [Self::Small, Self::Normal, Self::Large, Self::ExtraLarge];

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "SMALL",
            Self::Normal => "NORMAL",
            Self::Large => "LARGE",
            Self::ExtraLarge => "XL",
        }
    }

    fn em(self) -> f32 {
        match self {
            Self::Small => 10.0,
            Self::Normal => 12.0,
            Self::Large => 16.0,
            Self::ExtraLarge => 20.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Margins {
    #[default]
    Default,
    Medium,
    Wide,
}

impl Margins {
    pub const ALL: [Self; 3] = [Self::Default, Self::Medium, Self::Wide];

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "DEFAULT",
            Self::Medium => "MEDIUM",
            Self::Wide => "WIDE",
        }
    }

    pub fn percent(self) -> u32 {
        match self {
            Self::Default => 0,
            Self::Medium => 4,
            Self::Wide => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadingPreferences {
    pub font: FontSize,
    pub margins: Margins,
    /// Draw CBZ pages (and their covers) as negatives. For a panel whose system-wide colour
    /// inversion (Kindle Dark Mode) would otherwise show comic artwork as a negative.
    /// Absent in records written before the option existed, which keep it off.
    #[serde(default)]
    pub invert_comics: bool,
}

impl ReadingPreferences {
    /// The preferences that apply to `name`: typography for EPUB, comic inversion for CBZ.
    pub fn for_book(self, name: &Path) -> Self {
        if has_extension(name, "epub") {
            Self {
                invert_comics: false,
                ..self
            }
        } else if has_extension(name, "cbz") {
            Self {
                invert_comics: self.invert_comics,
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }

    /// True when rendered pages of `name` are drawn inverted.
    pub fn inverts_pages(self, name: &Path) -> bool {
        self.for_book(name).invert_comics
    }

    pub fn layout(self) -> PageLayout {
        let factor = (100 - 2 * self.margins.percent()) as f32 / 100.0;
        PageLayout {
            width: 550.0 * factor,
            height: 720.0 * factor,
            em: self.font.em(),
        }
    }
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
