//! A small baseline JPEG encoder for TV pages (FT.4D.2d): colour artwork (comics, scanned PDFs)
//! is far smaller as JPEG than as PNG, and the receiver accepts both.
//!
//! Baseline sequential JFIF, YCbCr with 4:2:0 chroma, the standard (ITU-T T.81 Annex K) quantiser
//! and Huffman tables scaled by the IJG quality formula. Pure Rust, no allocation beyond the
//! output and one row band of converted samples. Runs only on the TV render thread.

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LUMA_Q: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const CHROMA_Q: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMA_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALUES: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

/// Largest image side this encoder accepts (the protocol's limit is 1920).
const MAX_SIDE: u32 = 4096;

struct Huffman {
    /// (code, length) per symbol.
    codes: [(u16, u8); 256],
}

impl Huffman {
    fn new(bits: &[u8; 16], values: &[u8]) -> Self {
        let mut codes = [(0u16, 0u8); 256];
        let mut code = 0u16;
        let mut k = 0;
        for (i, &count) in bits.iter().enumerate() {
            for _ in 0..count {
                codes[values[k] as usize] = (code, i as u8 + 1);
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        Self { codes }
    }
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    used: u8,
}

impl BitWriter {
    fn put(&mut self, code: u16, len: u8) {
        self.acc = (self.acc << len) | u32::from(code & ((1u32 << len) - 1) as u16);
        self.used += len;
        while self.used >= 8 {
            let byte = (self.acc >> (self.used - 8)) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0); // byte stuffing
            }
            self.used -= 8;
        }
        self.acc &= (1u32 << self.used) - 1;
    }

    fn flush(&mut self) {
        if self.used > 0 {
            let pad = 8 - self.used;
            self.put((1u16 << pad) - 1, pad);
        }
    }
}

fn scaled(table: &[u8; 64], quality: u8) -> [u8; 64] {
    let q = u32::from(quality.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut out = [0u8; 64];
    for (o, &t) in out.iter_mut().zip(table) {
        *o = ((u32::from(t) * scale + 50) / 100).clamp(1, 255) as u8;
    }
    out
}

/// `T[u][x] = C(u)/2 * cos((2x+1)uπ/16)`: a separable forward DCT is `T · f · Tᵀ`.
fn dct_table() -> [[f32; 8]; 8] {
    let mut t = [[0f32; 8]; 8];
    for (u, row) in t.iter_mut().enumerate() {
        let c = if u == 0 {
            std::f32::consts::FRAC_1_SQRT_2
        } else {
            1.0
        };
        for (x, v) in row.iter_mut().enumerate() {
            *v = 0.5 * c * (((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0).cos();
        }
    }
    t
}

struct Encoder {
    bits: BitWriter,
    t: [[f32; 8]; 8],
    dc: [i32; 3],
}

impl Encoder {
    fn magnitude(v: i32) -> (u8, u16) {
        let size = (32 - v.unsigned_abs().leading_zeros()) as u8;
        let bits = if v < 0 { v + (1 << size) - 1 } else { v };
        (size, bits as u16)
    }

    /// Transforms, quantises and entropy-codes one level-shifted 8x8 block.
    fn block(&mut self, f: &[f32; 64], q: &[u8; 64], comp: usize, dc: &Huffman, ac: &Huffman) {
        let t = &self.t;
        let mut tmp = [0f32; 64];
        for u in 0..8 {
            for x in 0..8 {
                let mut s = 0.0;
                for y in 0..8 {
                    s += t[u][y] * f[y * 8 + x];
                }
                tmp[u * 8 + x] = s;
            }
        }
        let mut coef = [0i32; 64];
        for u in 0..8 {
            for v in 0..8 {
                let mut s = 0.0;
                for x in 0..8 {
                    s += tmp[u * 8 + x] * t[v][x];
                }
                coef[u * 8 + v] = (s / f32::from(q[u * 8 + v])).round() as i32;
            }
        }
        let diff = coef[0] - self.dc[comp];
        self.dc[comp] = coef[0];
        let (size, bits) = Self::magnitude(diff);
        let (code, len) = dc.codes[size as usize];
        self.bits.put(code, len);
        if size > 0 {
            self.bits.put(bits, size);
        }
        let mut run = 0u8;
        for &k in &ZIGZAG[1..] {
            let v = coef[k];
            if v == 0 {
                run += 1;
                continue;
            }
            while run >= 16 {
                let (code, len) = ac.codes[0xF0];
                self.bits.put(code, len);
                run -= 16;
            }
            let (size, bits) = Self::magnitude(v);
            let (code, len) = ac.codes[((run << 4) | size) as usize];
            self.bits.put(code, len);
            self.bits.put(bits, size);
            run = 0;
        }
        if run > 0 {
            let (code, len) = ac.codes[0x00];
            self.bits.put(code, len);
        }
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

fn dht(out: &mut Vec<u8>, class_id: u8, bits: &[u8; 16], values: &[u8]) {
    let mut body = vec![class_id];
    body.extend_from_slice(bits);
    body.extend_from_slice(values);
    segment(out, 0xC4, &body);
}

/// Encodes tightly packed 8-bit RGB as a baseline JFIF. `None` for bad geometry.
pub fn encode_rgb(width: u32, height: u32, rgb: &[u8], quality: u8) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    if rgb.len() != w * h * 3 {
        return None;
    }
    let lq = scaled(&LUMA_Q, quality);
    let cq = scaled(&CHROMA_Q, quality);
    let mut out = Vec::with_capacity(w * h / 4);
    out.extend_from_slice(&[0xFF, 0xD8]);
    segment(&mut out, 0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    let mut dqt = vec![0u8];
    dqt.extend(ZIGZAG.iter().map(|&k| lq[k]));
    dqt.push(1);
    dqt.extend(ZIGZAG.iter().map(|&k| cq[k]));
    segment(&mut out, 0xDB, &dqt);
    let mut sof = vec![8];
    sof.extend_from_slice(&(height as u16).to_be_bytes());
    sof.extend_from_slice(&(width as u16).to_be_bytes());
    sof.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    segment(&mut out, 0xC0, &sof);
    dht(&mut out, 0x00, &DC_LUMA_BITS, &DC_VALUES);
    dht(&mut out, 0x10, &AC_LUMA_BITS, &AC_LUMA_VALUES);
    dht(&mut out, 0x01, &DC_CHROMA_BITS, &DC_VALUES);
    dht(&mut out, 0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALUES);
    segment(&mut out, 0xDA, &[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let dc_l = Huffman::new(&DC_LUMA_BITS, &DC_VALUES);
    let ac_l = Huffman::new(&AC_LUMA_BITS, &AC_LUMA_VALUES);
    let dc_c = Huffman::new(&DC_CHROMA_BITS, &DC_VALUES);
    let ac_c = Huffman::new(&AC_CHROMA_BITS, &AC_CHROMA_VALUES);
    let mut enc = Encoder {
        bits: BitWriter {
            out,
            acc: 0,
            used: 0,
        },
        t: dct_table(),
        dc: [0; 3],
    };
    // One 16-row band of Y, Cb, Cr at a time (edge pixels replicated into the padding).
    let padded_w = w.div_ceil(16) * 16;
    let mut ys = vec![0f32; padded_w * 16];
    let mut cbs = vec![0f32; padded_w * 16];
    let mut crs = vec![0f32; padded_w * 16];
    for band in (0..h).step_by(16) {
        for dy in 0..16 {
            let sy = (band + dy).min(h - 1);
            for x in 0..padded_w {
                let i = (sy * w + x.min(w - 1)) * 3;
                let (r, g, b) = (
                    f32::from(rgb[i]),
                    f32::from(rgb[i + 1]),
                    f32::from(rgb[i + 2]),
                );
                let o = dy * padded_w + x;
                ys[o] = 0.299 * r + 0.587 * g + 0.114 * b - 128.0;
                cbs[o] = -0.168_736 * r - 0.331_264 * g + 0.5 * b;
                crs[o] = 0.5 * r - 0.418_688 * g - 0.081_312 * b;
            }
        }
        for mx in (0..padded_w).step_by(16) {
            let mut f = [0f32; 64];
            for (by, bx) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
                for y in 0..8 {
                    for x in 0..8 {
                        f[y * 8 + x] = ys[(by + y) * padded_w + mx + bx + x];
                    }
                }
                enc.block(&f, &lq, 0, &dc_l, &ac_l);
            }
            for (comp, plane) in [(1, &cbs), (2, &crs)] {
                for y in 0..8 {
                    for x in 0..8 {
                        let o = (2 * y) * padded_w + mx + 2 * x;
                        f[y * 8 + x] = (plane[o]
                            + plane[o + 1]
                            + plane[o + padded_w]
                            + plane[o + padded_w + 1])
                            / 4.0;
                    }
                }
                enc.block(&f, &cq, comp, &dc_c, &ac_c);
            }
        }
    }
    enc.bits.flush();
    let mut out = enc.bits.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_the_standard_ones() {
        assert_eq!(AC_LUMA_BITS.iter().map(|&b| b as usize).sum::<usize>(), 162);
        assert_eq!(
            AC_CHROMA_BITS.iter().map(|&b| b as usize).sum::<usize>(),
            162
        );
        assert_eq!(DC_LUMA_BITS.iter().map(|&b| b as usize).sum::<usize>(), 12);
        assert_eq!(
            DC_CHROMA_BITS.iter().map(|&b| b as usize).sum::<usize>(),
            12
        );
        let mut seen = [false; 64];
        for &k in &ZIGZAG {
            assert!(!seen[k]);
            seen[k] = true;
        }
        assert_eq!(scaled(&LUMA_Q, 50), LUMA_Q);
        assert!(scaled(&LUMA_Q, 100).iter().all(|&q| q == 1));
    }

    #[test]
    fn rejects_bad_geometry() {
        assert!(encode_rgb(0, 4, &[], 85).is_none());
        assert!(encode_rgb(2, 2, &[0; 11], 85).is_none());
        assert!(encode_rgb(5000, 1, &vec![0; 15000], 85).is_none());
    }

    #[test]
    fn markers_frame_the_stream() {
        let rgb: Vec<u8> = (0..37 * 23 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let jpg = encode_rgb(37, 23, &rgb, 85).unwrap();
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]);
        // Entropy-coded data never contains a bare marker.
        let sos = jpg.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        let data = &jpg[sos + 14..jpg.len() - 2];
        for pair in data.windows(2) {
            if pair[0] == 0xFF {
                assert_eq!(pair[1], 0, "unstuffed 0xFF in scan data");
            }
        }
    }
}
