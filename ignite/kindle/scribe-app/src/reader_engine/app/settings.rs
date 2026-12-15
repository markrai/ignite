//! Reading settings panel shared by the Books library and the immersive reader (FT.4A).
//!
//! A full-screen modal that edits a draft of [`ReadingPreferences`]: CANCEL discards it, RESET
//! restores defaults in the draft, APPLY hands the draft to the caller, which persists it (and,
//! in the reader, re-lays out the open book). Geometry follows the library's header and footer
//! bars so both screens look the same.

use kindle_platform::FbGeometry;

use super::preferences::{
    FontFamily, FontSize, LineSpacing, Margins, ReadingPreferences, TextAlign,
};
use crate::ui_gfx::{scale_to_fit, Canvas, Rect, UiPoint, BLACK, GRAY, WHITE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsAction {
    Cancel,
    Apply,
    Reset,
    Font(FontSize),
    Family(FontFamily),
    Spacing(LineSpacing),
    Align(TextAlign),
    Margins(Margins),
    BookStyles(bool),
    InvertComics(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsOutcome {
    /// The draft changed (or nothing happened); repaint the panel.
    Edited,
    /// Close the panel without changes.
    Cancel,
    /// Persist these preferences, then close the panel.
    Apply(ReadingPreferences),
}

/// Option rows, top to bottom. The last panel row holds a note.
const ROWS: usize = 8;
const ROW_LABELS: [&str; 7] = [
    "FONT SIZE",
    "FONT",
    "LINE SPACING",
    "ALIGNMENT",
    "MARGINS",
    "BOOK STYLES",
    "INVERT COMICS",
];

pub struct SettingsLayout {
    pub cancel: Rect,
    pub title: Rect,
    pub apply: Rect,
    pub reset: Rect,
    margin: u32,
    width: u32,
    top: u32,
    row_height: u32,
    unit: u32,
}

impl SettingsLayout {
    pub fn new(geo: &FbGeometry) -> Result<Self, String> {
        if geo.xres < 240 || geo.yres < 480 {
            return Err("settings viewport too small".into());
        }
        let margin = geo.xres / 32;
        let width = geo.xres - 2 * margin;
        let bar = geo.yres / 14;
        let third = width / 3;
        let footer = geo.yres - margin - bar;
        let top = margin + bar + margin / 2;
        let row_height = (footer.saturating_sub(top + margin / 2) / ROWS as u32).max(1);
        Ok(Self {
            cancel: Rect::new(margin, margin, third, bar),
            title: Rect::new(margin + third, margin, third, bar),
            apply: Rect::new(margin + 2 * third, margin, width - 2 * third, bar),
            reset: Rect::new(margin + third, footer, third, bar),
            margin,
            width,
            top,
            row_height,
            unit: (geo.xres / 220).clamp(1, 8),
        })
    }

    fn row(&self, row: usize) -> Rect {
        Rect::new(
            self.margin,
            self.top + row as u32 * self.row_height,
            self.width,
            self.row_height.saturating_sub(8).max(1),
        )
    }

    fn label(&self, row: usize) -> Rect {
        let band = self.row(row);
        Rect::new(band.x, band.y, band.w * 34 / 100, band.h)
    }

    fn options(&self, row: usize, count: usize) -> Vec<Rect> {
        let band = self.row(row);
        let left = band.x + band.w * 34 / 100;
        let width = band.right() - left;
        let each = width / count as u32;
        (0..count as u32)
            .map(|index| {
                let w = if index + 1 == count as u32 {
                    width - each * index
                } else {
                    each
                };
                Rect::new(left + each * index, band.y, w, band.h)
            })
            .collect()
    }

    /// Every hit target with its action and label.
    pub fn controls(&self) -> Vec<(Rect, SettingsAction, &'static str)> {
        let mut out = vec![
            (self.cancel, SettingsAction::Cancel, "CANCEL"),
            (self.apply, SettingsAction::Apply, "APPLY"),
            (self.reset, SettingsAction::Reset, "RESET"),
        ];
        let mut push = |row: usize, items: Vec<(SettingsAction, &'static str)>| {
            for (rect, (action, label)) in self.options(row, items.len()).into_iter().zip(items) {
                out.push((rect, action, label));
            }
        };
        push(
            0,
            FontSize::ALL
                .map(|v| (SettingsAction::Font(v), v.label()))
                .to_vec(),
        );
        push(
            1,
            FontFamily::ALL
                .map(|v| (SettingsAction::Family(v), v.label()))
                .to_vec(),
        );
        push(
            2,
            LineSpacing::ALL
                .map(|v| (SettingsAction::Spacing(v), v.label()))
                .to_vec(),
        );
        push(
            3,
            TextAlign::ALL
                .map(|v| (SettingsAction::Align(v), v.label()))
                .to_vec(),
        );
        push(
            4,
            Margins::ALL
                .map(|v| (SettingsAction::Margins(v), v.label()))
                .to_vec(),
        );
        push(
            5,
            vec![
                (SettingsAction::BookStyles(false), "OFF"),
                (SettingsAction::BookStyles(true), "ON"),
            ],
        );
        push(
            6,
            vec![
                (SettingsAction::InvertComics(false), "OFF"),
                (SettingsAction::InvertComics(true), "ON"),
            ],
        );
        out
    }
}

pub struct SettingsPanel {
    draft: ReadingPreferences,
    error: bool,
}

impl SettingsPanel {
    pub fn new(current: ReadingPreferences) -> Self {
        Self {
            draft: current,
            error: false,
        }
    }

    pub fn draft(&self) -> ReadingPreferences {
        self.draft
    }

    /// Marks the last APPLY as failed (shown on the panel, which stays open).
    pub fn set_error(&mut self, error: bool) {
        self.error = error;
    }

    pub fn hit(&self, geo: &FbGeometry, p: UiPoint) -> Option<SettingsAction> {
        let layout = SettingsLayout::new(geo).ok()?;
        layout
            .controls()
            .into_iter()
            .find_map(|(rect, action, _)| rect.contains(p.x, p.y).then_some(action))
    }

    pub fn apply(&mut self, action: SettingsAction) -> SettingsOutcome {
        let draft = &mut self.draft;
        match action {
            SettingsAction::Cancel => return SettingsOutcome::Cancel,
            SettingsAction::Apply => return SettingsOutcome::Apply(*draft),
            SettingsAction::Reset => *draft = ReadingPreferences::default(),
            SettingsAction::Font(value) => draft.font = value,
            SettingsAction::Family(value) => draft.family = value,
            SettingsAction::Spacing(value) => draft.line_spacing = value,
            SettingsAction::Align(value) => draft.align = value,
            SettingsAction::Margins(value) => draft.margins = value,
            SettingsAction::BookStyles(value) => draft.book_styles = value,
            SettingsAction::InvertComics(value) => draft.invert_comics = value,
        }
        SettingsOutcome::Edited
    }

    fn selected(&self, action: SettingsAction) -> bool {
        let d = &self.draft;
        match action {
            SettingsAction::Font(v) => d.font == v,
            SettingsAction::Family(v) => d.family == v,
            SettingsAction::Spacing(v) => d.line_spacing == v,
            SettingsAction::Align(v) => d.align == v,
            SettingsAction::Margins(v) => d.margins == v,
            SettingsAction::BookStyles(v) => d.book_styles == v,
            SettingsAction::InvertComics(v) => d.invert_comics == v,
            SettingsAction::Cancel | SettingsAction::Apply | SettingsAction::Reset => false,
        }
    }

    /// Paints the whole panel (it covers the screen).
    pub fn paint(&self, canvas: &mut Canvas<'_>, geo: &FbGeometry) -> Result<(), String> {
        let layout = SettingsLayout::new(geo)?;
        let unit = layout.unit;
        canvas.fill_all(WHITE);
        canvas.text_centered(layout.title, unit, "SETTINGS", BLACK);
        for (row, label) in ROW_LABELS.iter().enumerate() {
            let rect = layout.label(row);
            let scale = scale_to_fit(label, unit.saturating_sub(2).max(1), 2, rect.w);
            canvas.text_centered(rect, scale, label, BLACK);
        }
        for (rect, action, label) in layout.controls() {
            let selected = self.selected(action);
            canvas.frame(rect.inset(2), 2, BLACK);
            if selected {
                canvas.fill(rect.inset(5), BLACK);
            }
            let inner = rect.inset(8);
            let scale = scale_to_fit(label, unit.saturating_sub(2).max(1), 2, inner.w);
            canvas.text_centered(inner, scale, label, if selected { WHITE } else { BLACK });
        }
        let note = if self.error {
            "Settings were not saved"
        } else {
            "Typography applies to EPUB books"
        };
        let ink = if self.error { BLACK } else { GRAY };
        let rect = layout.row(ROWS - 1);
        let scale = scale_to_fit(note, unit.saturating_sub(3).max(1), 2, rect.w);
        canvas.text_centered(rect, scale, note, ink);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
