//! FT.4D RC encoder investigation (ignored tests; run explicitly).
//!
//! `dump_corpus` renders real TV frames from `IGNITE_TV_FIXTURES` into `IGNITE_BENCH_DIR` as raw
//! RGB (`name_WxH.rgb`). `encode_bench` reads that directory (so it also runs on the Kindle
//! without the books) and times every candidate encoding: PNG filters and zlib levels, the
//! grayscale form of colourless frames, CRC implementations, MuPDF's own PNG writer, and the
//! custom baseline JPEG against MuPDF's bundled IJG libjpeg, with sizes and PSNR.

use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use mupdf::{Colorspace, Pixmap};

use super::tests::decode;
use super::*;

fn bench_dir() -> Option<PathBuf> {
    std::env::var_os("IGNITE_BENCH_DIR").map(PathBuf::from)
}

fn tv_screen() -> TvScreen {
    TvScreen::safe(1920, 1080, true, 4 << 20)
}

#[test]
#[ignore = "investigation: needs IGNITE_TV_FIXTURES and IGNITE_BENCH_DIR"]
fn dump_corpus() {
    let (Some(fixtures), Some(out)) = (
        std::env::var_os("IGNITE_TV_FIXTURES").map(PathBuf::from),
        bench_dir(),
    ) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let write = |name: &str, rgb: &Rgb| {
        let path = out.join(format!("{name}_{}x{}.rgb", rgb.width, rgb.height));
        std::fs::write(&path, &rgb.data).unwrap();
        println!("wrote {}", path.display());
    };
    let style = crate::reader_engine::app::preferences::ReadingPreferences::default()
        .page_layout(1638, 2274)
        .style;
    for (name, file, spreads) in [
        ("frankenstein", "Frankenstein.epub", &[12usize, 40][..]),
        ("warpeace", "War & Peace.epub", &[30, 400][..]),
    ] {
        for dark in [true, false] {
            let meta = TvBook {
                path: fixtures.join(file),
                title: name.into(),
                reflowable: true,
                style,
                kindle_em: 20.0,
                theme: ThemeSource::Fixed { dark },
            };
            let state = open(meta, tv_screen()).unwrap();
            for &spread in spreads {
                let rgb = state.render_spread(spread).unwrap();
                let theme = if dark { "dark" } else { "light" };
                write(&format!("epub-{name}-s{spread}-{theme}"), &rgb);
            }
        }
    }
    for (name, file, pages) in [
        (
            "comic",
            "Absolute Superman 026 (2027) (Digital).cbz",
            &[0u32, 2, 9][..],
        ),
        ("pdf", "LittleCMS 2.19 API (PDF test).pdf", &[0, 5][..]),
    ] {
        let book = Book::open_path(fixtures.join(file)).unwrap();
        let screen = tv_screen();
        for &page in pages {
            let rgb = book
                .render_fit_rgb(page, screen.width, screen.height)
                .unwrap();
            write(&format!("{name}-p{page}"), &rgb);
        }
    }
}

struct Frame {
    name: String,
    rgb: Rgb,
}

fn corpus() -> Vec<Frame> {
    let Some(dir) = bench_dir() else {
        return Vec::new();
    };
    let mut frames = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "rgb"))
        .collect();
    entries.sort();
    for path in entries {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let (name, dims) = stem.rsplit_once('_').unwrap();
        let (w, h) = dims.split_once('x').unwrap();
        let (width, height): (u32, u32) = (w.parse().unwrap(), h.parse().unwrap());
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), (width * height * 3) as usize, "{stem}");
        frames.push(Frame {
            name: name.to_owned(),
            rgb: Rgb {
                width,
                height,
                data,
            },
        });
    }
    frames
}

/// Median wall time of `runs` calls, in milliseconds, and the last result.
fn time<T>(runs: usize, mut f: impl FnMut() -> T) -> (f64, T) {
    let mut times = Vec::with_capacity(runs);
    let mut last = None;
    for _ in 0..runs {
        let t = Instant::now();
        last = Some(f());
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    (times[runs / 2], last.unwrap())
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = (
        (p - i16::from(a)).abs(),
        (p - i16::from(b)).abs(),
        (p - i16::from(c)).abs(),
    );
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// One PNG-filtered row (filter type 0..=4) of `row` above `prev` (zeros for the first row).
fn filter_row(kind: u8, row: &[u8], prev: &[u8], bpp: usize, out: &mut Vec<u8>) {
    out.push(kind);
    for i in 0..row.len() {
        let a = if i >= bpp { row[i - bpp] } else { 0 };
        let b = prev[i];
        let c = if i >= bpp { prev[i - bpp] } else { 0 };
        let pred = match kind {
            0 => 0,
            1 => a,
            2 => b,
            3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
            _ => paeth(a, b, c),
        };
        out.push(row[i].wrapping_sub(pred));
    }
}

/// Filtered scanlines; `kind` 5 picks per row the filter with the smallest sum of absolute
/// signed residuals (the libpng heuristic).
fn filtered(data: &[u8], width: usize, height: usize, bpp: usize, kind: u8) -> Vec<u8> {
    let stride = width * bpp;
    let zero = vec![0u8; stride];
    let mut out = Vec::with_capacity((stride + 1) * height);
    let mut trial = Vec::with_capacity(stride + 1);
    for y in 0..height {
        let row = &data[y * stride..(y + 1) * stride];
        let prev = if y == 0 {
            &zero[..]
        } else {
            &data[(y - 1) * stride..y * stride]
        };
        if kind < 5 {
            filter_row(kind, row, prev, bpp, &mut out);
            continue;
        }
        let mut best = (u64::MAX, 0u8);
        for k in 0..5 {
            trial.clear();
            filter_row(k, row, prev, bpp, &mut trial);
            let score: u64 = trial[1..]
                .iter()
                .map(|&v| u64::from((v as i8).unsigned_abs()))
                .sum();
            if score < best.0 {
                best = (score, k);
            }
        }
        filter_row(best.1, row, prev, bpp, &mut out);
    }
    out
}

fn zlib(raw: &[u8], level: u32) -> Vec<u8> {
    let mut z = ZlibEncoder::new(Vec::with_capacity(raw.len() / 8), Compression::new(level));
    z.write_all(raw).unwrap();
    z.finish().unwrap()
}

fn gray_of(rgb: &Rgb) -> Option<Vec<u8>> {
    let px = rgb.data.as_chunks::<3>().0;
    px.iter()
        .all(|p| p[0] == p[1] && p[1] == p[2])
        .then(|| px.iter().map(|p| p[0]).collect())
}

fn crc_bitwise(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn crc_table(data: &[u8]) -> u32 {
    crate::cast::image::crc32(&[data])
}

fn psnr(a: &Rgb, b: &Rgb) -> f64 {
    let se: f64 = a
        .data
        .iter()
        .zip(&b.data)
        .map(|(&x, &y)| {
            let d = f64::from(x) - f64::from(y);
            d * d
        })
        .sum();
    let mse = se / a.data.len() as f64;
    if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

fn pixmap_of(rgb: &Rgb) -> Pixmap {
    let mut pixmap = Pixmap::new_with_w_h(
        &Colorspace::device_rgb(),
        rgb.width as i32,
        rgb.height as i32,
        false,
    )
    .unwrap();
    pixmap.samples_mut().copy_from_slice(&rgb.data);
    pixmap
}

#[test]
#[ignore = "investigation: needs IGNITE_BENCH_DIR"]
fn encode_bench() {
    let runs: usize = std::env::var("IGNITE_BENCH_RUNS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(3);
    let full = std::env::var_os("IGNITE_BENCH_FULL").is_some();
    for frame in corpus() {
        let rgb = &frame.rgb;
        let (w, h) = (rgb.width as usize, rgb.height as usize);
        println!("== {} {}x{}", frame.name, w, h);
        let (gray_ms, gray) = time(runs, || gray_of(rgb));
        println!("gray_check ms={gray_ms:.1} colourless={}", gray.is_some());
        let levels: &[u32] = if full {
            &[1, 2, 3, 4, 6, 9]
        } else {
            &[1, 2, 3, 6]
        };
        let filters: &[u8] = if full {
            &[0, 1, 2, 3, 4, 5]
        } else {
            &[0, 1, 2, 4, 5]
        };
        let forms: Vec<(&str, &[u8], usize)> = match &gray {
            Some(g) => vec![("rgb", &rgb.data[..], 3), ("gray", &g[..], 1)],
            None => vec![("rgb", &rgb.data[..], 3)],
        };
        for (form, data, bpp) in &forms {
            for &filter in filters {
                let (filter_ms, raw) = time(runs, || filtered(data, w, h, *bpp, filter));
                for &level in levels {
                    let (z_ms, z) = time(runs, || zlib(&raw, level));
                    println!(
                        "png form={form} filter={filter} level={level} filter_ms={filter_ms:.1} zlib_ms={z_ms:.1} total_ms={:.1} bytes={}",
                        filter_ms + z_ms,
                        z.len()
                    );
                }
            }
        }
        // The shipped encoder end to end (filter, zlib, CRC, chunks).
        let (ms, png) = time(runs, || {
            crate::cast::image::png_rgb(rgb.width, rgb.height, &rgb.data).unwrap()
        });
        println!("png shipped ms={ms:.1} bytes={}", png.len());
        let (bit_ms, a) = time(runs, || crc_bitwise(&png));
        let (tab_ms, b) = time(runs, || crc_table(&png));
        assert_eq!(a, b);
        println!(
            "crc bytes={} bitwise_ms={bit_ms:.2} table_ms={tab_ms:.2}",
            png.len()
        );
        let pixmap = pixmap_of(rgb);
        let (ms, mu) = time(runs, || {
            let mut v = Vec::new();
            pixmap.write_to(&mut v, mupdf::ImageFormat::PNG).unwrap();
            v
        });
        println!("png mupdf ms={ms:.1} bytes={}", mu.len());
        for quality in [75u8, 80, 85, 90] {
            let (ours_ms, ours) = time(runs, || {
                crate::cast::jpeg::encode_rgb(rgb.width, rgb.height, &rgb.data, quality).unwrap()
            });
            let (ijg_ms, ijg) = time(runs, || {
                let mut v = Vec::new();
                std::io::Read::read_to_end(&mut pixmap.to_jpeg(quality).unwrap(), &mut v).unwrap();
                v
            });
            let back = |bytes: Vec<u8>| {
                decode(
                    &Encoded {
                        format: ImageFormat::Jpeg,
                        bytes,
                    },
                    rgb.width,
                    rgb.height,
                )
            };
            let (ours_len, ijg_len) = (ours.len(), ijg.len());
            let (p_ours, p_ijg) = (psnr(rgb, &back(ours)), psnr(rgb, &back(ijg)));
            println!(
                "jpeg q={quality} ours_ms={ours_ms:.1} ours_bytes={ours_len} ours_psnr={p_ours:.2} ijg_ms={ijg_ms:.1} ijg_bytes={ijg_len} ijg_psnr={p_ijg:.2}"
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

/// FT.4D RC: what the process keeps after a TV renderer stops (run alone, `--test-threads=1`).
#[test]
#[ignore = "investigation: needs IGNITE_TV_FIXTURES"]
fn memory_reclaim() {
    let Some(fixtures) = std::env::var_os("IGNITE_TV_FIXTURES").map(PathBuf::from) else {
        return;
    };
    let style = crate::reader_engine::app::preferences::ReadingPreferences::default()
        .page_layout(1638, 2274)
        .style;
    for (file, reflowable, pages) in [
        ("War & Peace.epub", true, 6u32),
        ("Absolute Superman 026 (2027) (Digital).cbz", false, 6),
    ] {
        for round in 0..3 {
            let before = rss_kb();
            let renderer = TvRenderer::start(
                TvBook {
                    path: fixtures.join(file),
                    title: "bench".into(),
                    reflowable,
                    style,
                    kindle_em: 20.0,
                    theme: ThemeSource::Fixed { dark: true },
                },
                tv_screen(),
            )
            .unwrap();
            let mut frames = 0;
            let mut peak = 0;
            for page in 0..pages {
                renderer.show(
                    KindleView {
                        page: if reflowable { page * 40 } else { page * 4 },
                        total: 10_000,
                        rtl: false,
                        // An EPUB view carries its text position: a few chapters apart.
                        span: reflowable.then_some(TextSpan {
                            chapter: 2 + page * 3,
                            start: 0,
                            end: 1,
                        }),
                    },
                    false,
                );
                let end = Instant::now() + std::time::Duration::from_secs(20);
                while Instant::now() < end {
                    match renderer.poll() {
                        Some(TvOut::Frame(_)) => {
                            frames += 1;
                            break;
                        }
                        Some(TvOut::Failed(e)) => panic!("{e}"),
                        _ => std::thread::sleep(std::time::Duration::from_millis(5)),
                    }
                }
                peak = peak.max(rss_kb());
            }
            let casting = rss_kb();
            renderer.join();
            // The render thread trims as it ends (FT.4D RC): nothing is left to reclaim here.
            let stopped = rss_kb();
            let t = Instant::now();
            // SAFETY: malloc_trim only returns free memory to the system.
            unsafe { libc::malloc_trim(0) };
            let trim_ms = t.elapsed().as_secs_f64() * 1000.0;
            let trimmed = rss_kb();
            println!("{file} round={round} extra_trim_ms={trim_ms:.2}");
            println!(
                "{file} round={round} frames={frames} rss_kib before={before} peak={peak} casting={casting} stopped={stopped} trimmed={trimmed} retained_after_stop={} retained_after_trim={}",
                stopped as i64 - before as i64,
                trimmed as i64 - before as i64
            );
        }
    }
}
