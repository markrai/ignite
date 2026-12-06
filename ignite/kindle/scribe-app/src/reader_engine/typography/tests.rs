use super::*;
use crate::reader_engine::Book;

fn managed() -> TextStyle {
    TextStyle {
        managed_margins: true,
        ..TextStyle::BOOK
    }
}

#[test]
fn book_style_adds_no_stylesheet_and_each_override_adds_one_rule() {
    assert_eq!(TextStyle::BOOK.user_css(), None);
    assert_eq!(TextStyle::default(), TextStyle::BOOK);
    let margins = managed().user_css().unwrap();
    assert!(margins.starts_with("@page{margin:0 !important}"));
    assert!(margins.contains("margin-left:0 !important"));

    let serif = TextStyle {
        font: FontFamily::Serif,
        ..TextStyle::BOOK
    }
    .user_css()
    .unwrap();
    assert!(serif.contains("*{font-family:serif !important}"));
    assert!(serif.contains("pre,code,kbd,samp,tt{font-family:monospace !important}"));
    let sans = TextStyle {
        font: FontFamily::Sans,
        ..TextStyle::BOOK
    }
    .user_css()
    .unwrap();
    assert!(sans.contains("font-family:sans-serif !important"));

    for (spacing, value) in [
        (LineSpacing::Tight, "1.2"),
        (LineSpacing::Normal, "1.45"),
        (LineSpacing::Loose, "1.75"),
    ] {
        let css = TextStyle {
            line_spacing: spacing,
            ..TextStyle::BOOK
        }
        .user_css()
        .unwrap();
        assert_eq!(css, format!("*{{line-height:{value} !important}}"));
        assert_eq!(spacing.label(), value);
    }
    for (align, value) in [(TextAlign::Left, "left"), (TextAlign::Justify, "justify")] {
        let css = TextStyle {
            align,
            ..TextStyle::BOOK
        }
        .user_css()
        .unwrap();
        assert_eq!(
            css,
            format!("p,li,dd,blockquote{{text-align:{value} !important}}")
        );
    }
    // Book styles off is a flag for MuPDF, not a rule.
    assert_eq!(
        TextStyle {
            book_styles: false,
            ..TextStyle::BOOK
        }
        .user_css(),
        None
    );
    for style in [
        FontFamily::ALL.len(),
        LineSpacing::ALL.len(),
        TextAlign::ALL.len(),
    ] {
        assert!(style >= 3);
    }
    assert!(!managed().user_css().unwrap().contains("hyphens"));
}

struct Ink {
    pages: u32,
    left: usize,
    right: usize,
}

fn ink(style: TextStyle) -> Ink {
    let paragraph = "<p class=\"x\">Lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor.</p>";
    let html = format!(
        "<html><head><style>p.x{{text-align:left;line-height:1;font-family:monospace}}</style></head><body>{}</body></html>",
        paragraph.repeat(30)
    );
    let mut book = Book::open_bytes(html.as_bytes(), "text/html").unwrap();
    book.set_style(&style).unwrap();
    book.layout(300.0, 400.0, 12.0).unwrap();
    let pages = book.page_count().unwrap();
    let page = book.render_page_gray(0, 300, 400).unwrap();
    let (w, h) = (page.width as usize, page.height as usize);
    let px = page.pixels();
    let (mut left, mut right) = (w, 0);
    for y in 0..h {
        for x in 0..w {
            if px[y * w + x] < 128 {
                left = left.min(x);
                right = right.max(x);
            }
        }
    }
    Ink { pages, left, right }
}

#[test]
fn overrides_win_over_publisher_rules_and_margins_become_ignites() {
    let book = ink(TextStyle::BOOK);
    let managed_ink = ink(managed());
    assert!(book.left > 20, "MuPDF's default page margin: {}", book.left);
    assert!(
        managed_ink.left <= 2,
        "Ignite supplies the margin: {}",
        managed_ink.left
    );

    let justified = ink(TextStyle {
        align: TextAlign::Justify,
        font: FontFamily::Serif,
        ..managed()
    });
    assert!(
        justified.right >= 296,
        "justified lines reach the edge: {}",
        justified.right
    );
    let loose = ink(TextStyle {
        line_spacing: LineSpacing::Loose,
        font: FontFamily::Serif,
        ..managed()
    });
    let tight = ink(TextStyle {
        line_spacing: LineSpacing::Tight,
        font: FontFamily::Serif,
        ..managed()
    });
    assert!(
        loose.pages > tight.pages,
        "{} vs {}",
        loose.pages,
        tight.pages
    );

    // Without the book's stylesheet its monospace rule no longer applies.
    let without = ink(TextStyle {
        book_styles: false,
        ..managed()
    });
    assert_ne!(without.pages, 0);
    assert!(without.right != managed_ink.right || without.pages != managed_ink.pages);
}

#[test]
fn fixed_layout_documents_ignore_styles() {
    let mut pdf = Book::open_bytes(
        &crate::reader_engine::tests::rectangle_pdf(),
        "application/pdf",
    )
    .unwrap();
    pdf.set_style(&TextStyle {
        font: FontFamily::Sans,
        ..managed()
    })
    .unwrap();
    assert_eq!(pdf.page_count().unwrap(), 1);
}
