//! EPUB typography (FT.4A): the style half of a [`PageLayout`](super::session::PageLayout).
//!
//! A [`TextStyle`] becomes a user stylesheet applied with MuPDF's per-document styling, after the
//! book's own stylesheets. Overrides use `!important`, so they win over publisher rules of any
//! specificity. `Book` values add no rule, leaving the publisher's choice in place.
//!
//! Nothing here changes the text MuPDF extracts: font family, line height, alignment and outer
//! margins move glyphs but add or remove no characters, so reading positions (counted in
//! non-whitespace units, see `location`) restore exactly across every combination. Hyphenation is
//! deliberately never requested.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontFamily {
    /// The book's own fonts.
    #[default]
    Book,
    /// MuPDF's serif face (Times, from the built-in base-14 set).
    Serif,
    /// MuPDF's sans-serif face (Helvetica, from the built-in base-14 set).
    Sans,
}

impl FontFamily {
    pub const ALL: [Self; 3] = [Self::Book, Self::Serif, Self::Sans];

    pub fn label(self) -> &'static str {
        match self {
            Self::Book => "BOOK",
            Self::Serif => "SERIF",
            Self::Sans => "SANS",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineSpacing {
    /// The book's own line height.
    #[default]
    Book,
    Tight,
    Normal,
    Loose,
}

impl LineSpacing {
    pub const ALL: [Self; 4] = [Self::Book, Self::Tight, Self::Normal, Self::Loose];

    pub fn label(self) -> &'static str {
        match self {
            Self::Book => "BOOK",
            Self::Tight => "1.2",
            Self::Normal => "1.45",
            Self::Loose => "1.75",
        }
    }

    fn css(self) -> Option<&'static str> {
        match self {
            Self::Book => None,
            Self::Tight => Some("1.2"),
            Self::Normal => Some("1.45"),
            Self::Loose => Some("1.75"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    /// The book's own alignment.
    #[default]
    Book,
    Left,
    Justify,
}

impl TextAlign {
    pub const ALL: [Self; 3] = [Self::Book, Self::Left, Self::Justify];

    pub fn label(self) -> &'static str {
        match self {
            Self::Book => "BOOK",
            Self::Left => "LEFT",
            Self::Justify => "JUSTIFY",
        }
    }
}

/// How a reflowable document is styled before layout. Fixed-layout documents ignore it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextStyle {
    pub font: FontFamily,
    pub line_spacing: LineSpacing,
    pub align: TextAlign,
    /// Keep the book's stylesheets. When false only MuPDF's defaults and these overrides apply.
    pub book_styles: bool,
    /// Ignite supplies the outer page margins (the immersive reader): MuPDF's default `@page`
    /// margins (3em by 2em, which grow with the font size) and the book's left and right body
    /// margins and padding are zeroed.
    pub managed_margins: bool,
}

impl TextStyle {
    /// The book exactly as MuPDF styles it, with no user stylesheet (the pre-FT.4A rendering).
    pub const BOOK: Self = Self {
        font: FontFamily::Book,
        line_spacing: LineSpacing::Book,
        align: TextAlign::Book,
        book_styles: true,
        managed_margins: false,
    };

    /// The user stylesheet, or `None` when nothing is overridden.
    pub fn user_css(&self) -> Option<String> {
        let mut css = String::new();
        if self.managed_margins {
            css.push_str(
                "@page{margin:0 !important}\
                 body{margin-left:0 !important;margin-right:0 !important;\
                 padding-left:0 !important;padding-right:0 !important}",
            );
        }
        let family = match self.font {
            FontFamily::Book => None,
            FontFamily::Serif => Some("serif"),
            FontFamily::Sans => Some("sans-serif"),
        };
        if let Some(family) = family {
            css.push_str(&format!("*{{font-family:{family} !important}}"));
            // Code keeps a fixed-width face; the element selector outranks `*`.
            css.push_str("pre,code,kbd,samp,tt{font-family:monospace !important}");
        }
        if let Some(height) = self.line_spacing.css() {
            css.push_str(&format!("*{{line-height:{height} !important}}"));
        }
        let align = match self.align {
            TextAlign::Book => None,
            TextAlign::Left => Some("left"),
            TextAlign::Justify => Some("justify"),
        };
        if let Some(align) = align {
            // Body text only: headings and deliberately centred blocks keep their alignment.
            css.push_str(&format!(
                "p,li,dd,blockquote{{text-align:{align} !important}}"
            ));
        }
        (!css.is_empty()).then_some(css)
    }
}

impl Default for TextStyle {
    fn default() -> Self {
        Self::BOOK
    }
}

#[cfg(test)]
mod tests;
