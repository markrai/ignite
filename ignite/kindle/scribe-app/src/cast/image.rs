//! Page images for the TV: fit inside the receiver's box, then an 8-bit grayscale PNG.
//!
//! Runs on the cast worker thread, never on the UI thread. Only page content the caller hands in
//! is encoded (a rendered document page); nothing here reads the framebuffer.

use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::Compression;

/// A grayscale image, one byte per pixel, rows `stride` bytes apart.
pub struct Gray<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub pixels: &'a [u8],
}

impl Gray<'_> {
    fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.stride >= self.width as usize
            && self
                .stride
                .checked_mul(self.height as usize - 1)
                .and_then(|n| n.checked_add(self.width as usize))
                .is_some_and(|n| n <= self.pixels.len())
    }
}

/// The largest size of `width` × `height` inside the box, keeping the aspect ratio, never
/// enlarged.
pub fn fit(width: u32, height: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if width <= box_w && height <= box_h {
        return (width.max(1), height.max(1));
    }
    // Compare width/box_w and height/box_h without floating point.
    let (w, h) = if u64::from(width) * u64::from(box_h) >= u64::from(height) * u64::from(box_w) {
        (
            box_w,
            (u64::from(height) * u64::from(box_w) / u64::from(width)) as u32,
        )
    } else {
        (
            (u64::from(width) * u64::from(box_h) / u64::from(height)) as u32,
            box_h,
        )
    };
    (w.max(1), h.max(1))
}

/// Area-average downscale to `out_w` × `out_h` (box filter: sharp text, no ringing).
pub fn downscale(src: &Gray<'_>, out_w: u32, out_h: u32) -> Option<Vec<u8>> {
    if !src.valid() || out_w == 0 || out_h == 0 || out_w > src.width || out_h > src.height {
        return None;
    }
    let (sw, sh) = (src.width as usize, src.height as usize);
    let (ow, oh) = (out_w as usize, out_h as usize);
    let mut out = Vec::with_capacity(ow * oh);
    for oy in 0..oh {
        let y0 = oy * sh / oh;
        let y1 = ((oy + 1) * sh / oh).max(y0 + 1);
        for ox in 0..ow {
            let x0 = ox * sw / ow;
            let x1 = ((ox + 1) * sw / ow).max(x0 + 1);
            let mut sum = 0u32;
            for y in y0..y1 {
                let row = &src.pixels[y * src.stride..];
                sum += row[x0..x1].iter().map(|&p| u32::from(p)).sum::<u32>();
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.push(((sum + n / 2) / n) as u8);
        }
    }
    Some(out)
}

/// CRC-32 (IEEE, reflected), one table lookup per byte.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut crc = n as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[n] = crc;
        n += 1;
    }
    table
};

pub(crate) fn crc32(chunks: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for chunk in chunks {
        for &byte in *chunk {
            crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    !crc
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
}

/// An 8-bit grayscale PNG of tightly packed rows.
pub fn png_gray(width: u32, height: u32, rows: &[u8]) -> Option<Vec<u8>> {
    png(width, height, 1, rows)
}

/// An 8-bit RGB PNG of tightly packed rows (FT.4D.2d: colour pages for the TV). A frame with
/// no colour at all (every EPUB text spread, in either theme) is written as the equivalent 8-bit
/// grayscale PNG instead: the same pixels exactly, a third of the data to compress (FT.4D RC:
/// about 3x faster and half the size on real spreads).
pub fn png_rgb(width: u32, height: u32, rows: &[u8]) -> Option<Vec<u8>> {
    match colourless(rows) {
        Some(gray) => png(width, height, 1, &gray),
        None => png(width, height, 3, rows),
    }
}

/// The gray channel of RGB rows in which every pixel has R = G = B; `None` at the first
/// coloured pixel (or for a length that is not whole pixels).
fn colourless(rows: &[u8]) -> Option<Vec<u8>> {
    let (pixels, rest) = rows.as_chunks::<3>();
    if !rest.is_empty() {
        return None;
    }
    let mut gray = Vec::with_capacity(pixels.len());
    for &[r, g, b] in pixels {
        if r != g || g != b {
            return None;
        }
        gray.push(r);
    }
    Some(gray)
}

/// zlib level for TV pages (FT.4D RC benchmarks, `cast/tv/bench.rs`): level 2 is within about
/// 4% of level 3's size on text spreads at a fifth less time, and far faster than level 6.
const PNG_LEVEL: u32 = 2;

fn png(width: u32, height: u32, channels: usize, rows: &[u8]) -> Option<Vec<u8>> {
    let row_bytes = (width as usize).checked_mul(channels)?;
    if width == 0 || height == 0 || rows.len() != row_bytes.checked_mul(height as usize)? {
        return None;
    }
    let mut raw = Vec::with_capacity(rows.len() + height as usize);
    if channels == 1 {
        for row in rows.chunks_exact(row_bytes) {
            raw.push(0); // filter: none (sharp text on flat backgrounds compresses best as is)
            raw.extend_from_slice(row);
        }
    } else {
        // Sub filter: robust on colour content (photographs 20-28% smaller than unfiltered; flat
        // PDF pages within about 10%), at the cost of one subtraction per byte.
        for row in rows.chunks_exact(row_bytes) {
            raw.push(1);
            raw.extend_from_slice(&row[..channels]);
            raw.extend(
                row[channels..]
                    .iter()
                    .zip(row)
                    .map(|(&now, &left)| now.wrapping_sub(left)),
            );
        }
    }
    let mut z = ZlibEncoder::new(
        Vec::with_capacity(raw.len() / 8),
        Compression::new(PNG_LEVEL),
    );
    z.write_all(&raw).ok()?;
    drop(raw);
    let compressed = z.finish().ok()?;
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, if channels == 1 { 0 } else { 2 }, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &compressed);
    chunk(&mut png, b"IEND", &[]);
    Some(png)
}

/// Fits `src` inside the box and encodes it, refusing results over `max_body`.
pub fn encode_page(
    src: &Gray<'_>,
    box_w: u32,
    box_h: u32,
    max_body: usize,
) -> Option<(u32, u32, Vec<u8>)> {
    if !src.valid() {
        return None;
    }
    let (w, h) = fit(src.width, src.height, box_w, box_h);
    let rows = downscale(src, w, h)?;
    let png = png_gray(w, h, &rows)?;
    (png.len() <= max_body).then_some((w, h, png))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    #[test]
    fn fit_keeps_aspect_and_never_enlarges() {
        // Kindle Scribe portrait page into a 1080p box: fits the height.
        assert_eq!(fit(1860, 2480, 1920, 1080), (810, 1080));
        assert_eq!(fit(4000, 1000, 1920, 1080), (1920, 480));
        assert_eq!(fit(800, 600, 1920, 1080), (800, 600));
        assert_eq!(fit(10_000, 1, 1920, 1080), (1920, 1));
    }

    #[test]
    fn downscale_averages_areas_and_honours_stride() {
        // 4×2 with a 6-byte stride (2 padding bytes per row that must be ignored).
        let pixels = [0, 0, 255, 255, 9, 9, 0, 0, 255, 255, 9, 9];
        let src = Gray {
            width: 4,
            height: 2,
            stride: 6,
            pixels: &pixels,
        };
        assert_eq!(downscale(&src, 2, 1).unwrap(), vec![0, 255]);
        assert!(downscale(&src, 5, 1).is_none(), "never enlarges");
        let short = Gray {
            pixels: &pixels[..9],
            ..src
        };
        assert!(downscale(&short, 2, 1).is_none(), "short buffers refuse");
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[]), 0);
    }

    #[test]
    fn png_is_well_formed_and_decodes_to_the_rows() {
        let rows: Vec<u8> = (0..=255u8).cycle().take(37 * 5).collect();
        let png = png_gray(37, 5, &rows).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR: length 13, then the chunk CRC over type and data.
        assert_eq!(&png[8..16], b"\x00\x00\x00\x0dIHDR");
        let crc = u32::from_be_bytes(png[29..33].try_into().unwrap());
        assert_eq!(crc, crc32(&[&png[12..29]]));
        let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let mut raw = Vec::new();
        ZlibDecoder::new(&png[41..41 + idat_len])
            .read_to_end(&mut raw)
            .unwrap();
        let row_len = 1 + 37; // filter byte + pixels
        let unfiltered: Vec<u8> = raw
            .chunks_exact(row_len)
            .flat_map(|row| {
                assert_eq!(row[0], 0);
                row[1..].to_vec()
            })
            .collect();
        assert_eq!(unfiltered, rows);
        assert!(png.ends_with(b"\x00\x00\x00\x00IEND\xaeB`\x82"));
    }

    #[test]
    fn a_scribe_page_fits_the_receiver_limits() {
        let pixels = vec![200u8; 1860 * 2480];
        let src = Gray {
            width: 1860,
            height: 2480,
            stride: 1860,
            pixels: &pixels,
        };
        let (w, h, png) = encode_page(&src, 1920, 1080, 4 * 1024 * 1024).unwrap();
        assert_eq!((w, h), (810, 1080));
        assert!(png.len() < 64 * 1024, "a blank page compresses well");
        assert!(
            encode_page(&src, 1920, 1080, 16).is_none(),
            "max_body is enforced"
        );
    }

    #[test]
    fn colourless_rgb_frames_are_written_as_the_same_gray_pixels() {
        let (w, h) = (31u32, 7u32);
        let gray: Vec<u8> = (0..w * h).map(|i| (i * 37 % 256) as u8).collect();
        let rgb: Vec<u8> = gray.iter().flat_map(|&v| [v, v, v]).collect();
        let png = png_rgb(w, h, &rgb).unwrap();
        assert_eq!(png[25], 0, "colour type 0: grayscale");
        assert_eq!(png, png_gray(w, h, &gray).unwrap());
        // One coloured pixel anywhere keeps the frame RGB.
        let mut tinted = rgb.clone();
        let last = tinted.len() - 1;
        tinted[last] ^= 1;
        let png = png_rgb(w, h, &tinted).unwrap();
        assert_eq!(png[25], 2, "colour type 2: RGB");
        assert_eq!(colourless(&[1, 1]), None, "partial pixels are never gray");
    }
}
