//! FT.4D.2d: TV-native rendering. Real MuPDF documents built here (no device, no LAN).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::*;
use crate::cast::image::png_rgb;
use crate::reader_engine::app::preferences::{FontSize, Margins, ReadingPreferences};
use crate::reader_engine::session::PageLayout;
use crate::reader_engine::tv::Rgb;

// ------------------------------------------------------------------------------- fixtures

pub(crate) fn temp(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ignite-tv-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A zip archive of stored (uncompressed) entries.
fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let offset = out.len() as u32;
        let header = |sig: u32, central: bool| {
            let mut h = sig.to_le_bytes().to_vec();
            if central {
                h.extend_from_slice(&20u16.to_le_bytes());
            }
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            if central {
                h.extend_from_slice(&[0; 8]);
                h.extend_from_slice(&0u32.to_le_bytes()[..2]);
                h.extend_from_slice(&offset.to_le_bytes());
            }
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend(header(0x0201_4b50, true));
        central.extend_from_slice(name.as_bytes());
    }
    let start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A `w` x `h` colour image: red top-left, green top-right, blue bottom-left, white
/// bottom-right quadrants, as binary PPM.
fn quadrants(w: u32, h: u32) -> Vec<u8> {
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for y in 0..h {
        for x in 0..w {
            out.extend_from_slice(match (x < w / 2, y < h / 2) {
                (true, true) => &[230, 20, 20],
                (false, true) => &[20, 200, 40],
                (true, false) => &[30, 40, 220],
                (false, false) => &[255, 255, 255],
            });
        }
    }
    out
}

pub(crate) fn cbz(dir: &Path, name: &str, pages: u32) -> PathBuf {
    let images: Vec<(String, Vec<u8>)> = (0..pages)
        .map(|p| (format!("{p:03}.ppm"), quadrants(600 + p * 2, 900)))
        .collect();
    let entries: Vec<(&str, &[u8])> = images
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let path = dir.join(name);
    std::fs::write(&path, stored_zip(&entries)).unwrap();
    path
}

/// A one-page 300 x 200 pt PDF: a red rectangle on the left, blue on the right.
fn colour_pdf(dir: &Path) -> PathBuf {
    let content = "1 0 0 rg 20 20 120 160 re f 0 0 1 rg 160 20 120 160 re f";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R >>".to_string(),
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
    let path = dir.join("colour.pdf");
    std::fs::write(&path, out).unwrap();
    path
}

const WORDS: &[&str] = &[
    "amber", "basalt", "cedar", "dune", "ember", "fjord", "glacier", "harbor", "indigo", "juniper",
    "kestrel", "lagoon", "meadow", "nimbus", "obsidian", "prairie", "quartz", "river", "sierra",
    "tundra", "umber", "valley", "willow", "xenon", "yarrow", "zephyr",
];

fn paragraph(chapter: usize, index: usize) -> String {
    let mut words = vec![format!("Chapter{chapter}"), format!("paragraph{index}:")];
    for k in 0..48 {
        words.push(WORDS[(chapter * 7 + index * 3 + k * 5) % WORDS.len()].to_string());
        if k % 8 == 7 {
            words.push(format!("c{chapter}p{index}w{k}"));
        }
    }
    words.join(" ") + "."
}

/// An EPUB of `chapters` (paragraph counts), with a colour image in chapter 1 and, when
/// `long_lines`, an unbreakable 400-character token and a long preformatted line in chapter 0.
pub(crate) fn epub(dir: &Path, chapters: &[usize], long_lines: bool) -> PathBuf {
    let red = png_rgb(40, 40, &[230u8, 20, 20].repeat(1600)).unwrap();
    let bodies: Vec<String> = chapters
        .iter()
        .enumerate()
        .map(|(c, &n)| {
            let mut body = format!("<h1>Title{c}</h1>\n");
            if c == 0 && long_lines {
                body.push_str(&format!("<p>{}</p>\n", "unbreakable".repeat(36)));
                body.push_str(&format!(
                    "<pre>{}</pre>\n",
                    (0..30).map(|i| format!("code{i:02}")).collect::<Vec<_>>().join("_")
                ));
            }
            if c == 1 {
                body.push_str("<p><img src=\"red.png\" alt=\"red\"/></p>\n");
            }
            for p in 0..n {
                body.push_str(&format!("<p>{}</p>\n", paragraph(c, p)));
            }
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title></head><body>\n{body}</body></html>"
            )
        })
        .collect();
    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let manifest: String = (0..bodies.len())
        .map(|i| {
            format!(r#"<item id="c{i}" href="c{i}.xhtml" media-type="application/xhtml+xml"/>"#)
        })
        .collect::<String>()
        + r#"<item id="img" href="red.png" media-type="image/png"/>"#;
    let spine: String = (0..bodies.len())
        .map(|i| format!(r#"<itemref idref="c{i}"/>"#))
        .collect();
    let package = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="bookid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="bookid">ignite-tv-test</dc:identifier><dc:title>TV</dc:title><dc:language>en</dc:language></metadata>
<manifest>{manifest}</manifest><spine>{spine}</spine></package>"#
    );
    let names: Vec<String> = (0..bodies.len())
        .map(|i| format!("OEBPS/c{i}.xhtml"))
        .collect();
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", package.as_bytes()),
        ("OEBPS/red.png", &red),
    ];
    for (name, body) in names.iter().zip(&bodies) {
        entries.push((name, body.as_bytes()));
    }
    let path = dir.join("book.epub");
    std::fs::write(&path, stored_zip(&entries)).unwrap();
    path
}

pub(crate) fn screen() -> TvScreen {
    TvScreen::safe(1920, 1080, true, 4 << 20)
}

fn kindle_prefs() -> ReadingPreferences {
    ReadingPreferences {
        font: FontSize::ExtraLarge,
        margins: Margins::Default,
        ..ReadingPreferences::default()
    }
}

/// The Kindle reader's layout of `path` on a Kindle Scribe (its text box, its typography).
pub(crate) fn kindle_book(path: &Path) -> (Book, PageLayout) {
    let prefs = kindle_prefs();
    let layout = prefs.page_layout(1638, 2274);
    let mut book = Book::open_path(path).unwrap();
    book.set_style(&layout.style).unwrap();
    book.layout(layout.width, layout.height, layout.em).unwrap();
    (book, layout)
}

pub(crate) fn kindle_span(book: &Book, page: u32) -> TextSpan {
    let (chapter, in_chapter) = book.location_of_page(page).unwrap();
    let starts = book.chapter_unit_starts(chapter).unwrap();
    span_from(chapter, &starts, in_chapter).unwrap()
}

pub(crate) fn tv_book(path: &Path, reflowable: bool, dark: bool) -> TvBook {
    let prefs = kindle_prefs();
    TvBook {
        path: path.to_path_buf(),
        title: "Test".into(),
        reflowable,
        style: prefs.text_style(),
        kindle_em: prefs.font.em(),
        theme: ThemeSource::Fixed { dark },
    }
}

pub(crate) fn view(page: u32, total: u32, span: Option<TextSpan>) -> KindleView {
    KindleView {
        page,
        total,
        rtl: false,
        span,
    }
}

/// Decodes an encoded frame with MuPDF (an independent decoder) into RGB.
pub(crate) fn decode(encoded: &Encoded, width: u32, height: u32) -> Rgb {
    let magic = match encoded.format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
    };
    let image = Book::open_bytes(&encoded.bytes, magic).unwrap();
    let rgb = image.render_fit_rgb(0, width, height).unwrap();
    assert_eq!((rgb.width, rgb.height), (width, height), "decoded size");
    rgb
}

fn px(rgb: &Rgb, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * rgb.width + x) * 3) as usize;
    [rgb.data[i], rgb.data[i + 1], rgb.data[i + 2]]
}

fn near(a: [u8; 3], b: [u8; 3], tolerance: i32) -> bool {
    a.iter()
        .zip(b)
        .all(|(&x, y)| (i32::from(x) - i32::from(y)).abs() <= tolerance)
}

fn wait_frame(renderer: &TvRenderer) -> OutboundPage {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match renderer.poll() {
            Some(TvOut::Frame(page)) => return page,
            Some(TvOut::Failed(error)) => panic!("render failed: {error}"),
            Some(TvOut::KindleStep(_)) => {}
            None => {
                assert!(Instant::now() < end, "no frame");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

// ------------------------------------------------------------------------------- encoders

#[test]
fn jpeg_and_rgb_png_decode_back_to_their_colours() {
    let (w, h) = (96u32, 64u32);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            rgb.extend_from_slice(match (x < w / 2, y < h / 2) {
                (true, true) => &[230, 20, 20],
                (false, true) => &[20, 200, 40],
                (true, false) => &[30, 40, 220],
                (false, false) => &[250, 250, 250],
            });
        }
    }
    let source = Rgb {
        width: w,
        height: h,
        data: rgb,
    };
    for format in [ImageFormat::Jpeg, ImageFormat::Png] {
        let bytes = match format {
            ImageFormat::Jpeg => jpeg::encode_rgb(w, h, &source.data, 85).unwrap(),
            ImageFormat::Png => png_rgb(w, h, &source.data).unwrap(),
        };
        let back = decode(&Encoded { format, bytes }, w, h);
        let tolerance = if format == ImageFormat::Png { 0 } else { 24 };
        for (x, y) in [(10, 10), (80, 10), (10, 50), (80, 50), (30, 20), (70, 45)] {
            assert!(
                near(px(&back, x, y), px(&source, x, y), tolerance),
                "{format:?} at {x},{y}: {:?} vs {:?}",
                px(&back, x, y),
                px(&source, x, y)
            );
        }
    }
}

#[test]
fn safe_area_allows_for_overscan() {
    let s = screen();
    assert_eq!((s.width, s.height), (1784, 1004));
    let c = Columns::for_screen(&s);
    assert!(c.side >= 80 && c.top >= 45 && c.gutter >= 100);
    assert_eq!(
        c.x(1) + c.width + c.side,
        s.width - (s.width - 2 * c.side - c.gutter) % 2
    );
}

// ------------------------------------------------------------------------------- fixed layouts

#[test]
fn colour_comics_reach_the_tv_in_colour_uninverted_and_whole() {
    let dir = temp("cbz");
    let path = cbz(&dir, "comic.cbz", 3);
    let renderer = TvRenderer::start(tv_book(&path, false, true), screen()).unwrap();
    renderer.show(view(1, 3, None), false);
    let frame = wait_frame(&renderer);
    let encoded = frame.encoded.as_ref().expect("encoded for the TV");
    assert_eq!(encoded.format, ImageFormat::Jpeg, "artwork goes as JPEG");
    assert!(frame.gray.is_empty(), "no grayscale copy");
    // 602 x 900 portrait page fitted whole into 1784 x 1004: full height, aspect kept.
    assert_eq!(frame.height, 1004);
    assert_eq!(frame.width, 602 * 1004 / 900);
    assert_eq!(frame.page, 1);
    let rgb = decode(encoded, frame.width, frame.height);
    let (w, h) = (frame.width, frame.height);
    // The artwork's own colours: never grayscale, never inverted (Kindle comic inversion and
    // the Kindle's dark mode are display settings of the Kindle only).
    assert!(near(px(&rgb, w / 4, h / 4), [230, 20, 20], 30), "red");
    assert!(near(px(&rgb, 3 * w / 4, h / 4), [20, 200, 40], 30), "green");
    assert!(near(px(&rgb, w / 4, 3 * h / 4), [30, 40, 220], 30), "blue");
    assert!(
        near(px(&rgb, 3 * w / 4, 3 * h / 4), [255, 255, 255], 12),
        "white"
    );
    renderer.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pdf_pages_keep_their_colours_and_aspect() {
    let dir = temp("pdf");
    let path = colour_pdf(&dir);
    let renderer = TvRenderer::start(tv_book(&path, false, false), screen()).unwrap();
    renderer.show(view(0, 1, None), false);
    let frame = wait_frame(&renderer);
    let encoded = frame.encoded.as_ref().unwrap();
    assert_eq!(
        encoded.format,
        ImageFormat::Png,
        "vector pages stay lossless"
    );
    // 300 x 200 pt (3:2) into 1784 x 1004: height-limited.
    assert_eq!((frame.width, frame.height), (1506, 1004));
    let rgb = decode(encoded, frame.width, frame.height);
    assert!(
        near(px(&rgb, 400, 500), [255, 0, 0], 4),
        "{:?}",
        px(&rgb, 400, 500)
    );
    assert!(near(px(&rgb, 1100, 500), [0, 0, 255], 4));
    assert!(near(px(&rgb, 10, 10), [255, 255, 255], 4));
    renderer.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn manga_direction_reaches_the_tv_and_pages_follow_the_kindle() {
    let dir = temp("manga");
    let path = cbz(&dir, "manga.cbz", 4);
    let renderer = TvRenderer::start(tv_book(&path, false, false), screen()).unwrap();
    for page in [0, 1, 2, 1] {
        renderer.show(
            KindleView {
                rtl: true,
                ..view(page, 4, None)
            },
            false,
        );
        let frame = wait_frame(&renderer);
        assert!(frame.rtl);
        assert_eq!(frame.page, page);
        // Each page is its own image (pages differ in width by 2 px).
        assert_eq!(frame.width, (600 + page * 2) * 1004 / 900);
    }
    // A remote step on a fixed layout is not the TV's: the Kindle turns, as before.
    assert!(!renderer.is_reflowable());
    renderer.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_page_is_rendered_only_when_it_changes() {
    let dir = temp("once");
    let path = cbz(&dir, "comic.cbz", 2);
    let renderer = TvRenderer::start(tv_book(&path, false, false), screen()).unwrap();
    renderer.show(view(0, 2, None), false);
    let _ = wait_frame(&renderer);
    renderer.show(view(0, 2, None), false);
    renderer.show(view(0, 2, None), false);
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        renderer.poll().is_none(),
        "the same page is not rendered again"
    );
    // The TV lost its picture (new session, Kindle display regained): the same page goes out.
    renderer.show(view(0, 2, None), true);
    assert_eq!(wait_frame(&renderer).page, 0);
    renderer.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_book_that_cannot_open_fails_without_a_grayscale_stand_in() {
    let dir = temp("missing");
    let renderer =
        TvRenderer::start(tv_book(&dir.join("absent.cbz"), false, false), screen()).unwrap();
    renderer.show(view(0, 1, None), false);
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match renderer.poll() {
            Some(TvOut::Failed(_)) => break,
            Some(TvOut::Frame(_)) => panic!("no frame without the document"),
            _ => {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    // Nothing drains steps now: beyond the bound they are refused, never queued without limit.
    let accepted = (0..MAX_STEPS * 3).filter(|_| renderer.step(1)).count();
    assert_eq!(accepted, MAX_STEPS);
    renderer.join();
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------------------- EPUB

fn epub_state(path: &Path, dark: bool) -> State {
    open(tv_book(path, true, dark), screen()).unwrap()
}

#[test]
fn epub_spreads_are_landscape_and_take_the_kindle_theme() {
    let dir = temp("theme");
    let path = epub(&dir, &[6, 4, 3], false);
    let (kindle, _) = kindle_book(&path);
    for dark in [true, false] {
        let mut state = epub_state(&path, dark);
        let mut asks = Vec::new();
        state
            .advance(
                Some(view(0, 9, Some(kindle_span(&kindle, 0)))),
                VecDeque::new(),
                &mut asks,
            )
            .unwrap();
        let frame = state.render_if_changed().unwrap().expect("first frame");
        assert_eq!(
            (frame.width, frame.height),
            (1784, 1004),
            "landscape safe area"
        );
        let rgb = decode(frame.encoded.as_ref().unwrap(), 1784, 1004);
        let (fg, bg) = theme_colours(dark);
        let columns = Columns::for_screen(&screen());
        // Margins are background; the columns hold text in the theme's foreground.
        for (x, y) in [(5, 5), (columns.side / 2, 500), (892, 500), (1780, 1000)] {
            assert_eq!(px(&rgb, x, y), bg, "margin at {x},{y} (dark={dark})");
        }
        let ink = (columns.top..columns.top + columns.height)
            .flat_map(|y| (columns.x(0)..columns.x(0) + columns.width).map(move |x| (x, y)))
            .filter(|&(x, y)| near(px(&rgb, x, y), fg, 40))
            .count();
        assert!(ink > 2000, "text in the left column (dark={dark}): {ink}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn images_keep_their_colours_in_dark_mode() {
    let dir = temp("image");
    let path = epub(&dir, &[1, 2], false);
    let (kindle, _) = kindle_book(&path);
    let mut state = epub_state(&path, true);
    // The first page of chapter 1 holds the red image.
    let page = (0..kindle.page_count().unwrap())
        .find(|&p| kindle.location_of_page(p).unwrap().0 == 1)
        .unwrap();
    let mut asks = Vec::new();
    state
        .advance(
            Some(view(page, 9, Some(kindle_span(&kindle, page)))),
            VecDeque::new(),
            &mut asks,
        )
        .unwrap();
    let frame = state.render_if_changed().unwrap().unwrap();
    let rgb = decode(frame.encoded.as_ref().unwrap(), 1784, 1004);
    let red = (0..rgb.height)
        .flat_map(|y| (0..rgb.width).map(move |x| (x, y)))
        .filter(|&(x, y)| near(px(&rgb, x, y), [230, 20, 20], 30))
        .count();
    assert!(red > 400, "the image keeps its red on the dark page: {red}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn long_words_and_preformatted_lines_are_never_cut() {
    let dir = temp("long");
    let path = epub(&dir, &[3, 2], true);
    let state = epub_state(&path, false);
    let column_pt = Columns::for_screen(&screen()).width as f32 / TV_PX_PER_PT;
    let reflow = state.reflow.as_ref().unwrap();
    let pages: u32 = reflow.spreads.iter().map(|s| s.pages).sum();
    let mut widest = 0f32;
    for page in 0..pages {
        if let Some((left, right)) = state.book.content_extent_x(page).unwrap() {
            assert!(
                left >= -0.5,
                "page {page} starts left of its column: {left}"
            );
            widest = widest.max(right);
            // Anything still wider than the column would be drawn smaller, never cut.
        }
    }
    assert!(
        widest <= column_pt + 0.5,
        "the long token was broken: {widest} vs {column_pt}"
    );
    // And the spread with the long lines keeps every margin clear.
    let rgb = state.render_spread(0).unwrap();
    let c = Columns::for_screen(&screen());
    let clear = |x0: u32, x1: u32| {
        (0..rgb.height).all(|y| (x0..x1).all(|x| px(&rgb, x, y) == [255, 255, 255]))
    };
    assert!(clear(0, c.side - c.side / 2), "left margin");
    assert!(
        clear(rgb.width - (c.side - c.side / 2), rgb.width),
        "right margin"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_kindle_document_is_never_relaid_out_by_the_tv() {
    let dir = temp("independent");
    let path = epub(&dir, &[8, 5], false);
    let (kindle, _) = kindle_book(&path);
    let before = kindle.chapter_page_counts().unwrap();
    let pixels_before = kindle
        .render_page_gray(1, 1638, 2274)
        .unwrap()
        .pixels()
        .to_vec();
    let mut state = epub_state(&path, true);
    state.dark = false;
    state.refresh_theme(true).unwrap(); // restyle and relayout the TV's copy
    assert_eq!(kindle.chapter_page_counts().unwrap(), before);
    assert_eq!(
        kindle.render_page_gray(1, 1638, 2274).unwrap().pixels(),
        &pixels_before[..]
    );
    assert_ne!(
        state.book.chapter_page_counts().unwrap(),
        before,
        "the TV paginates for itself"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Simulates the reader loop: the Kindle turns when the TV asks, and reports its new page.
struct Loop {
    kindle: Book,
    total: u32,
    page: u32,
    state: State,
    turns: Vec<i8>,
}

impl Loop {
    fn new(path: &Path) -> Self {
        let (kindle, _) = kindle_book(path);
        let total = kindle.page_count().unwrap();
        let mut state = epub_state(path, false);
        let mut asks = Vec::new();
        state
            .advance(
                Some(view(0, total, Some(kindle_span(&kindle, 0)))),
                VecDeque::new(),
                &mut asks,
            )
            .unwrap();
        assert!(asks.is_empty());
        Self {
            kindle,
            total,
            page: 0,
            state,
            turns: Vec::new(),
        }
    }

    fn kindle_view(&self) -> KindleView {
        view(
            self.page,
            self.total,
            Some(kindle_span(&self.kindle, self.page)),
        )
    }

    fn settle(&mut self, mut asks: Vec<i8>) {
        while let Some(step) = asks.pop() {
            self.turns.push(step);
            self.page = (self.page as i64 + i64::from(step)).clamp(0, self.total as i64 - 1) as u32;
            let v = self.kindle_view();
            self.state
                .advance(Some(v), VecDeque::new(), &mut asks)
                .unwrap();
            assert!(self.turns.len() < 10_000);
        }
    }

    fn remote(&mut self, step: i8) {
        let mut asks = Vec::new();
        self.state
            .advance(None, VecDeque::from([step]), &mut asks)
            .unwrap();
        self.settle(asks);
    }

    fn kindle_turn(&mut self, step: i8) {
        self.page = (self.page as i64 + i64::from(step)).clamp(0, self.total as i64 - 1) as u32;
        let mut asks = Vec::new();
        let v = self.kindle_view();
        self.state
            .advance(Some(v), VecDeque::new(), &mut asks)
            .unwrap();
        assert!(asks.is_empty(), "following the Kindle never turns it");
    }

    fn tv_span(&mut self) -> TextSpan {
        let current = self.state.current.unwrap();
        let book = &self.state.book;
        self.state
            .reflow
            .as_mut()
            .unwrap()
            .span(book, current)
            .unwrap()
    }
}

#[test]
fn remote_reading_walks_every_spread_once_and_the_kindle_follows_by_text() {
    let dir = temp("remote");
    let path = epub(&dir, &[12, 3, 9, 1, 7], false);
    let mut l = Loop::new(&path);
    let spreads = l.state.reflow.as_ref().unwrap().spreads.len();
    assert!(spreads > 6, "{spreads}");
    let mut seen = vec![l.state.current.unwrap()];
    let mut text = vec![l.tv_span()];
    for _ in 0..spreads + 3 {
        l.remote(1);
        let at = l.state.current.unwrap();
        if at != *seen.last().unwrap() {
            seen.push(at);
            text.push(l.tv_span());
        }
        // The Kindle's page holds the start of what the TV shows (positions by text, not pages).
        let tv = l.tv_span();
        let kspan = kindle_span(&l.kindle, l.page);
        assert!(
            tv.chapter == kspan.chapter
                && kspan.start <= tv.start
                && (tv.start < kspan.end || kspan.start == kspan.end),
            "Kindle page {} {kspan:?} does not hold TV start {tv:?}",
            l.page
        );
        assert!(l.state.chase.is_none(), "the chase settled");
    }
    // Every spread once, in order: nothing skipped, nothing repeated.
    assert_eq!(seen, (0..spreads).collect::<Vec<_>>());
    // And the text is continuous: each spread starts where the previous one ended, or a
    // chapter starts.
    for pair in text.windows(2) {
        assert!(
            (pair[1].chapter == pair[0].chapter && pair[1].start == pair[0].end)
                || (pair[1].chapter == pair[0].chapter + 1 && pair[1].start == 0),
            "{:?} -> {:?}",
            pair[0],
            pair[1]
        );
    }
    // The Kindle only ever moved forward, one page at a time, and ends on the page holding the
    // start of the TV's last spread (whose text runs on to the Kindle's last page).
    assert!(l.turns.iter().all(|&t| t == 1));
    let last = l.tv_span();
    let final_kindle = kindle_span(&l.kindle, l.total - 1);
    assert!(last.chapter == final_kindle.chapter && last.end == final_kindle.end);
    // Back again to the start.
    for _ in 0..spreads + 3 {
        l.remote(-1);
    }
    assert_eq!(l.state.current, Some(0));
    assert_eq!(l.page, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn kindle_reading_keeps_the_tv_on_the_text_it_shows() {
    let dir = temp("kindle");
    let path = epub(&dir, &[12, 3, 9, 1, 7], false);
    let mut l = Loop::new(&path);
    let mut last = 0;
    for _ in 0..l.total + 2 {
        l.kindle_turn(1);
        let tv = l.tv_span();
        let kspan = kindle_span(&l.kindle, l.page);
        assert!(
            tv.overlaps(&kspan),
            "TV {tv:?} shares nothing with Kindle {kspan:?}"
        );
        let at = l.state.current.unwrap();
        assert!(
            at >= last,
            "the TV never goes back while the Kindle reads on"
        );
        last = at;
    }
    assert_eq!(last, l.state.reflow.as_ref().unwrap().spreads.len() - 1);
    // A jump on the Kindle (contents, go to page) moves the TV with it.
    l.page = 0;
    let v = l.kindle_view();
    let mut asks = Vec::new();
    l.state
        .advance(Some(v), VecDeque::new(), &mut asks)
        .unwrap();
    assert_eq!(l.state.current, Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_kindle_that_does_not_turn_is_asked_again_only_after_a_wait() {
    let dir = temp("stuck");
    let path = epub(&dir, &[12, 6], false);
    let mut l = Loop::new(&path);
    // Walk the TV until it needs the Kindle to turn, but never deliver the Kindle's new page.
    let mut asked = Vec::new();
    for _ in 0..6 {
        let mut asks = Vec::new();
        l.state
            .advance(None, VecDeque::from([1]), &mut asks)
            .unwrap();
        asked.extend(asks);
    }
    assert_eq!(asked, [1], "one outstanding turn at a time");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_kindle_follows_the_tv_through_the_renderer_thread() {
    let dir = temp("thread");
    let path = epub(&dir, &[10, 4], false);
    let (kindle, _) = kindle_book(&path);
    let total = kindle.page_count().unwrap();
    let renderer = TvRenderer::start(tv_book(&path, true, false), screen()).unwrap();
    assert!(renderer.is_reflowable());
    renderer.show(view(0, total, Some(kindle_span(&kindle, 0))), false);
    let first = wait_frame(&renderer);
    assert_eq!(first.page, 0);
    let mut page = 0;
    let mut frames = 1;
    for _ in 0..4 {
        assert!(renderer.step(1));
        let end = Instant::now() + Duration::from_secs(20);
        // Wait for the frame of the next spread, turning the Kindle when asked.
        loop {
            match renderer.poll() {
                Some(TvOut::KindleStep(step)) => {
                    assert_eq!(step, 1);
                    page += 1;
                    renderer.show(view(page, total, Some(kindle_span(&kindle, page))), false);
                }
                Some(TvOut::Frame(frame)) => {
                    frames += 1;
                    assert_eq!(frame.page, frames - 1);
                    break;
                }
                Some(TvOut::Failed(e)) => panic!("{e}"),
                None => {
                    assert!(Instant::now() < end);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    renderer.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn css_carries_the_kindle_typography_and_the_theme() {
    let style = kindle_prefs().text_style();
    let light = tv_css(&style, false);
    let dark = tv_css(&style, true);
    assert!(light.contains("overflow-wrap:break-word") && light.contains("@page{margin:0"));
    assert!(!light.contains("#ffffff"));
    assert!(dark.contains("color:#ffffff"));
    assert!((tv_em_px(9.0) - 27.85).abs() < 0.01);
    assert_eq!(tv_em_px(30.0), 41.5);
    assert_eq!(tv_em_px(100.0), 42.0);
}

#[test]
fn the_reader_worker_reports_page_text_only_while_asked() {
    use crate::reader_engine::worker::{Command, ReaderWorker, Reply};
    let dir = temp("worker");
    let path = epub(&dir, &[9, 4], false);
    let (kindle, layout) = kindle_book(&path);
    let mut worker = ReaderWorker::start().unwrap();
    let wait = |worker: &mut ReaderWorker| {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(reply) = worker.try_response().unwrap() {
                return reply;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    worker
        .try_submit(Command::Open {
            path: path.clone(),
            store_root: dir.join("positions"),
            layout,
        })
        .unwrap();
    assert!(matches!(wait(&mut worker), Ok(Reply::Opened { .. })));
    crate::reader_engine::tv::CAST_SPANS.store(true, std::sync::atomic::Ordering::Relaxed);
    for page in [0u32, 1, 3] {
        worker.request_page(page, 1638, 2274).unwrap();
        let pixels = match wait(&mut worker) {
            Ok(Reply::PageFinished { result: Ok(p), .. }) => p,
            other => panic!("{other:?}"),
        };
        // The Kindle's own layout, the same spans a fresh copy of the book computes.
        assert_eq!(pixels.span, Some(kindle_span(&kindle, page)), "page {page}");
    }
    drop(worker);
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------------------- examples
// FT.4D.2d investigation and before/after examples on real books (ignored: run explicitly with
// IGNITE_TV_FIXTURES and IGNITE_TV_OUT set, ideally with --release for timings).

mod examples {
    use super::*;
    use crate::reader_engine::app::display::Viewport;
    use kindle_platform::FbGeometry;

    fn dirs() -> Option<(PathBuf, PathBuf)> {
        let fixtures = std::env::var_os("IGNITE_TV_FIXTURES")?;
        let out = std::env::var_os("IGNITE_TV_OUT")?;
        Some((fixtures.into(), out.into()))
    }

    fn scribe() -> FbGeometry {
        FbGeometry {
            xres: 1860,
            yres: 2480,
            xres_virtual: 1860,
            yres_virtual: 2480,
            xoffset: 0,
            yoffset: 0,
            bits_per_pixel: 8,
            line_length: 1860,
            smem_len: 1860 * 2480,
        }
    }

    /// The user's reading preferences on the test Kindle (FT.4D.2c): Extra Large, default margins.
    fn kindle_preferences() -> ReadingPreferences {
        ReadingPreferences {
            font: FontSize::ExtraLarge,
            margins: Margins::Default,
            ..ReadingPreferences::default()
        }
    }

    /// The FT.4D.2c path: the Kindle's grayscale page, fitted into 1920x1080 as a gray PNG.
    #[test]
    #[ignore = "investigation: needs IGNITE_TV_FIXTURES and IGNITE_TV_OUT"]
    fn before_kindle_page_as_sent_to_the_tv() {
        let Some((fixtures, out)) = dirs() else {
            return;
        };
        std::fs::create_dir_all(&out).unwrap();
        let prefs = kindle_preferences();
        let (box_w, box_h) = Viewport::immersive(&scribe(), prefs.margins)
            .unwrap()
            .render_box();
        println!("kindle text box {box_w}x{box_h}");
        for (name, file, pages) in [
            ("frankenstein", "Frankenstein.epub", &[3u32, 10, 40][..]),
            ("warpeace", "War & Peace.epub", &[5, 60][..]),
        ] {
            let mut book = Book::open_path(fixtures.join(file)).unwrap();
            let layout = prefs.page_layout(box_w, box_h);
            book.set_style(&layout.style).unwrap();
            book.layout(layout.width, layout.height, layout.em).unwrap();
            for &page in pages {
                let gray = book.render_page_gray(page, box_w, box_h).unwrap();
                println!("{name} p{page}: rendered {}x{}", gray.width, gray.height);
                let src = crate::cast::image::Gray {
                    width: gray.width,
                    height: gray.height,
                    stride: gray.width as usize,
                    pixels: gray.pixels(),
                };
                let (w, h, png) =
                    crate::cast::image::encode_page(&src, 1920, 1080, 4 << 20).unwrap();
                println!("{name} p{page}: tv image {w}x{h} {} bytes", png.len());
                std::fs::write(out.join(format!("before-{name}-p{page}.png")), png).unwrap();
                // Ink in the outermost columns of the rendered page means text reaches the edge.
                let edge = |x: u32| {
                    (0..gray.height)
                        .filter(|&y| gray.pixels()[(y * gray.width + x) as usize] < 128)
                        .count()
                };
                println!(
                    "{name} p{page}: dark px in col0={} col1={} last={} last-1={}",
                    edge(0),
                    edge(1),
                    edge(gray.width - 1),
                    edge(gray.width - 2)
                );
            }
        }
    }

    fn rss_kb() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
            })
            .unwrap_or(0)
    }

    fn save(out: &Path, name: &str, frame: &OutboundPage) {
        let e = frame.encoded.as_ref().unwrap();
        let ext = if e.format == ImageFormat::Png {
            "png"
        } else {
            "jpg"
        };
        std::fs::write(out.join(format!("{name}.{ext}")), &e.bytes).unwrap();
    }

    /// FT.4D.2d: what the TV now receives for the same books, with timings and memory.
    #[test]
    #[ignore = "examples: needs IGNITE_TV_FIXTURES and IGNITE_TV_OUT"]
    fn after_tv_native_pages() {
        let Some((fixtures, out)) = dirs() else {
            return;
        };
        std::fs::create_dir_all(&out).unwrap();
        let prefs = kindle_preferences();
        let (box_w, box_h) = Viewport::immersive(&scribe(), prefs.margins)
            .unwrap()
            .render_box();
        let layout = prefs.page_layout(box_w, box_h);
        for (name, file, pages) in [
            ("frankenstein", "Frankenstein.epub", &[3u32, 10, 40][..]),
            ("warpeace", "War & Peace.epub", &[5, 60][..]),
        ] {
            let path = fixtures.join(file);
            let mut kindle = Book::open_path(&path).unwrap();
            kindle.set_style(&layout.style).unwrap();
            kindle
                .layout(layout.width, layout.height, layout.em)
                .unwrap();
            let total = kindle.page_count().unwrap();
            for dark in [true, false] {
                let rss0 = rss_kb();
                let started = Instant::now();
                let meta = TvBook {
                    path: path.clone(),
                    title: name.into(),
                    reflowable: true,
                    style: layout.style,
                    kindle_em: prefs.font.em(),
                    theme: ThemeSource::Fixed { dark },
                };
                let mut state = open(meta, screen()).unwrap();
                println!(
                    "{name} dark={dark}: TV open+layout {} ms, RSS +{} KiB, spreads {} (Kindle pages {total})",
                    started.elapsed().as_millis(),
                    rss_kb().saturating_sub(rss0),
                    state.reflow.as_ref().unwrap().spreads.len()
                );
                for &page in pages {
                    let t = Instant::now();
                    let (chapter, _) = kindle.location_of_page(page).unwrap();
                    let span = kindle_span(&kindle, page);
                    let span_ms = t.elapsed().as_millis();
                    let mut asks = Vec::new();
                    state
                        .advance(
                            Some(view(page, total, Some(span))),
                            VecDeque::new(),
                            &mut asks,
                        )
                        .unwrap();
                    let t = Instant::now();
                    let frame = state.render_if_changed().unwrap().unwrap();
                    let tv = {
                        let current = state.current.unwrap();
                        let book = &state.book;
                        state.reflow.as_mut().unwrap().span(book, current).unwrap()
                    };
                    println!(
                        "{name} p{page} dark={dark}: kindle span {span:?} (chapter {chapter} table {span_ms} ms) -> TV spread {} {tv:?} overlaps={} frame {} ms {} bytes",
                        state.current.unwrap(),
                        tv.overlaps(&span),
                        t.elapsed().as_millis(),
                        frame.encoded.as_ref().unwrap().bytes.len()
                    );
                    save(
                        &out,
                        &format!(
                            "after-{name}-p{page}-{}",
                            if dark { "dark" } else { "light" }
                        ),
                        &frame,
                    );
                }
            }
        }
        for (name, file, page) in [
            (
                "superman",
                "Absolute Superman 026 (2027) (Digital).cbz",
                2u32,
            ),
            (
                "superman-cover",
                "Absolute Superman 026 (2027) (Digital).cbz",
                0,
            ),
            ("littlecms", "LittleCMS 2.19 API (PDF test).pdf", 0),
            ("littlecms-p5", "LittleCMS 2.19 API (PDF test).pdf", 5),
        ] {
            let path = fixtures.join(file);
            let rss0 = rss_kb();
            let mut state = open(
                TvBook {
                    path: path.clone(),
                    title: name.into(),
                    reflowable: false,
                    style: layout.style,
                    kindle_em: prefs.font.em(),
                    theme: ThemeSource::Fixed { dark: true },
                },
                screen(),
            )
            .unwrap();
            let mut asks = Vec::new();
            state
                .advance(Some(view(page, 99, None)), VecDeque::new(), &mut asks)
                .unwrap();
            let t = Instant::now();
            let frame = state.render_if_changed().unwrap().unwrap();
            println!(
                "{name} p{page}: {}x{} {:?} {} bytes, {} ms, RSS +{} KiB",
                frame.width,
                frame.height,
                frame.encoded.as_ref().unwrap().format,
                frame.encoded.as_ref().unwrap().bytes.len(),
                t.elapsed().as_millis(),
                rss_kb().saturating_sub(rss0)
            );
            save(&out, &format!("after-{name}"), &frame);
            // Before: the Kindle's gray page, as FT.4D.2c sent it.
            let book = Book::open_path(&path).unwrap();
            let gray = book.render_page_gray(page, 1860, 2480).unwrap();
            let src = crate::cast::image::Gray {
                width: gray.width,
                height: gray.height,
                stride: gray.width as usize,
                pixels: gray.pixels(),
            };
            let (_, _, png) = crate::cast::image::encode_page(&src, 1920, 1080, 4 << 20).unwrap();
            std::fs::write(out.join(format!("before-{name}.png")), png).unwrap();
        }
    }
}
