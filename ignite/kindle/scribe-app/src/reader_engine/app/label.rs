//! Book titles, authors and file names on screen (FT.4C).
//!
//! Ignite's UI font is a 5x7 bitmap covering ASCII and a few symbols. Book metadata is often not
//! ASCII. Text the bitmap font can show (after folding typographic punctuation) is drawn with it,
//! keeping the library visually consistent with the rest of Ignite. Other text is drawn with the
//! Source Sans 3 face Ignite already embeds for notebook text (`text_paint::primary_face`,
//! rasterised by `fontdue`), which covers Latin, Greek and Cyrillic. Characters that face lacks
//! (for example CJK) still show as replacement marks. No font file or dependency is added.

use crate::text_paint::primary_face;
use crate::ui_gfx::{fit_text, has_glyph, text_width, Canvas, Rect, GLYPH_H};

use super::reader_ui::display_text;

/// True when every character of `text` has a bitmap glyph.
pub fn bitmap_can_show(text: &str) -> bool {
    text.chars().all(|ch| ch == ' ' || has_glyph(ch))
}

/// Pixel size of the outline face that matches bitmap text of `scale` (similar cap height).
fn outline_px(scale: u32) -> f32 {
    (GLYPH_H * scale) as f32 * 1.4
}

/// Horizontal alignment inside the target rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
}

/// Draws one line of `text`, vertically centred in `rect`, cut with "..." to fit its width.
/// Returns the width drawn.
pub fn draw_line(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    scale: u32,
    text: &str,
    ink: u8,
    align: Align,
) -> u32 {
    let text = display_text(text);
    if bitmap_can_show(&text) {
        let shown = fit_text(&text, scale, rect.w);
        let width = text_width(&shown, scale);
        let x = match align {
            Align::Left => rect.x,
            Align::Center => rect.x + rect.w.saturating_sub(width) / 2,
        };
        let y = rect.y + rect.h.saturating_sub(GLYPH_H * scale) / 2;
        canvas.text(x, y, scale, &shown, ink);
        return width;
    }
    draw_outline(canvas, rect, outline_px(scale), &text, ink, align)
}

/// The characters of `text` that fit `width` at `px`, with "..." when cut, and their width.
fn fit_outline(text: &str, px: f32, width: u32) -> (Vec<char>, f32) {
    let font = primary_face();
    let advance = |ch: char| font.metrics(ch, px).advance_width;
    let total: f32 = text.chars().map(advance).sum();
    if total <= width as f32 {
        return (text.chars().collect(), total);
    }
    let ellipsis = 3.0 * advance('.');
    let mut kept = Vec::new();
    let mut used = 0.0;
    for ch in text.chars() {
        let next = advance(ch);
        if used + next + ellipsis > width as f32 {
            break;
        }
        kept.push(ch);
        used += next;
    }
    while kept.last() == Some(&' ') {
        used -= advance(' ');
        kept.pop();
    }
    kept.extend(['.', '.', '.']);
    (kept, used + ellipsis)
}

fn draw_outline(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    px: f32,
    text: &str,
    ink: u8,
    align: Align,
) -> u32 {
    let font = primary_face();
    let (chars, width) = fit_outline(text, px, rect.w);
    let (ascent, descent) = font
        .horizontal_line_metrics(px)
        .map_or((px * 0.8, -px * 0.2), |m| (m.ascent, m.descent));
    let line = ascent - descent;
    let top = rect.y as f32 + (rect.h as f32 - line).max(0.0) / 2.0;
    let baseline = top + ascent;
    let mut pen = match align {
        Align::Left => rect.x as f32,
        Align::Center => rect.x as f32 + (rect.w as f32 - width).max(0.0) / 2.0,
    };
    for ch in chars {
        let (metrics, coverage) = font.rasterize(ch, px);
        let left = (pen + metrics.xmin as f32).round() as i64;
        let glyph_top = (baseline - (metrics.height as f32 + metrics.ymin as f32)).round() as i64;
        for (row, line) in coverage.chunks(metrics.width.max(1)).enumerate() {
            for (column, &alpha) in line.iter().enumerate() {
                if alpha == 0 {
                    continue;
                }
                let (x, y) = (left + column as i64, glyph_top + row as i64);
                if x < i64::from(rect.x)
                    || y < i64::from(rect.y)
                    || x >= i64::from(rect.right())
                    || y >= i64::from(rect.bottom())
                {
                    continue;
                }
                let value = 255 - u32::from(alpha) * (255 - u32::from(ink)) / 255;
                canvas.darken(x as u32, y as u32, value as u8);
            }
        }
        pen += metrics.advance_width;
    }
    width.ceil() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_gfx::{BLACK, WHITE};
    use kindle_platform::FbGeometry;

    fn geo() -> FbGeometry {
        FbGeometry {
            xres: 400,
            yres: 100,
            xres_virtual: 400,
            yres_virtual: 100,
            xoffset: 0,
            yoffset: 0,
            bits_per_pixel: 8,
            line_length: 400,
            smem_len: 400 * 100,
        }
    }

    fn ink_in(fb: &[u8], rect: Rect) -> usize {
        (rect.y..rect.bottom())
            .flat_map(|y| (rect.x..rect.right()).map(move |x| (x, y)))
            .filter(|(x, y)| fb[(*y * 400 + *x) as usize] < 0x80)
            .count()
    }

    #[test]
    fn ascii_uses_the_bitmap_font_and_other_scripts_the_embedded_face() {
        assert!(bitmap_can_show("Pride and Prejudice (1813)"));
        assert!(!bitmap_can_show("Les Misérables"));
        assert!(!bitmap_can_show("Война и мир"));
        let geo = geo();
        let rect = Rect::new(10, 10, 380, 40);
        for text in ["Les Misérables", "Война и мир", "Ὀδύσσεια", "Plain"] {
            let mut fb = vec![WHITE; geo.smem_len as usize];
            let mut canvas = Canvas::new(&mut fb, &geo).unwrap();
            let width = draw_line(&mut canvas, rect, 3, text, BLACK, Align::Left);
            assert!(width > 0 && width <= rect.w, "{text}: {width}");
            assert!(ink_in(&fb, rect) > 50, "{text} is drawn");
            let outside = fb.len() - (rect.w * rect.h) as usize;
            let dark_outside = fb
                .iter()
                .enumerate()
                .filter(|(i, v)| {
                    let (x, y) = ((*i % 400) as u32, (*i / 400) as u32);
                    **v != WHITE && !rect.contains(x, y)
                })
                .count();
            assert_eq!(
                dark_outside, 0,
                "{text} stays inside its rectangle ({outside})"
            );
        }
    }

    #[test]
    fn long_titles_are_cut_with_an_ellipsis_to_fit() {
        let long = "Élégie ".repeat(40);
        let (chars, width) = fit_outline(&long, 20.0, 200);
        assert!(width <= 200.0);
        assert!(chars.ends_with(&['.', '.', '.']));
        let (whole, _) = fit_outline("Été", 20.0, 200);
        assert_eq!(whole, ['É', 't', 'é']);
    }
}
