//! Pictures for testing video code at the sizes and rates people use:
//! detail that moves, noise as from a camera, and in each its number, which
//! can be read back after any codec. A flat or small picture costs an
//! encoder, a network and a copy next to nothing, and hides what is too slow.
//!
//! ```
//! use test_picture::{Clip, Format, number};
//! let clip = Clip::new(1280, 720, Format::Rgba);
//! let mut picture = Vec::new();
//! clip.draw(41, false, &mut picture);
//! assert_eq!(number(&picture, 1280, 720, Format::Rgba), Some(41));
//! ```

/// How a picture's samples lie in memory, without padding between lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Four bytes a pixel, the last one opaque alpha.
    Rgba,
    /// As [`Rgba`](Self::Rgba), blue first.
    Bgra,
    /// 4:2:2, BT.709 at video range.
    Uyvy,
}

impl Format {
    pub fn bytes_per_pixel(self) -> usize {
        if self == Self::Uyvy { 2 } else { 4 }
    }
}

/// Different pictures in a clip. It plays them forward and backward, so it
/// moves on without a cut.
const PICTURES: usize = 24;
/// The number is a row of this many black and white blocks along the top:
/// 16 bits of the number, and 8 to tell a damaged one.
const BLOCKS: usize = 24;
/// The side of the pattern the pictures are cut from.
const SIDE: usize = 1024;

/// The pictures of one size, made once: drawing one is a copy.
pub struct Clip {
    width: usize,
    height: usize,
    format: Format,
    pictures: Vec<Vec<u8>>,
}

impl Clip {
    /// # Panics
    /// For an odd width, or a picture too small to hold its number.
    pub fn new(width: usize, height: usize, format: Format) -> Self {
        assert!(
            width % 2 == 0 && width >= BLOCKS * 4 && height >= 32,
            "{width}x{height} holds no number"
        );
        let pattern = pattern();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let made = std::sync::Mutex::new(vec![Vec::new(); PICTURES]);
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8);
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n >= PICTURES {
                            return;
                        }
                        let picture = scene(&pattern, width, height, format, n);
                        made.lock().unwrap()[n] = picture;
                    }
                });
            }
        });
        Self {
            width,
            height,
            format,
            pictures: made.into_inner().unwrap(),
        }
    }

    /// Draws picture `n`, whose low 16 bits [`number`] reads. With `flash`
    /// all but the number is white: what a tone starts with in a lip-sync
    /// test.
    pub fn draw(&self, n: u64, flash: bool, into: &mut Vec<u8>) {
        into.clear();
        if flash {
            let white: &[u8] = if self.format == Format::Uyvy {
                &[128, 235]
            } else {
                &[255]
            };
            into.extend(
                white
                    .iter()
                    .cycle()
                    .take(self.width * self.height * self.format.bytes_per_pixel()),
            );
        } else {
            let turn = 2 * PICTURES - 2;
            let at = (n % turn as u64) as usize;
            into.extend_from_slice(&self.pictures[at.min(turn - at)]);
        }
        let code = code(n as u16);
        let (block, tall) = blocks(self.width, self.height);
        let line = self.width * self.format.bytes_per_pixel();
        let mut row = Vec::with_capacity(line);
        for x in 0..self.width {
            let on = x / block < BLOCKS && code >> (BLOCKS - 1 - x / block) & 1 == 1;
            match self.format {
                Format::Uyvy => row.extend([128, if on { 235 } else { 16 }]),
                _ => row.extend([
                    if on { 255 } else { 0 },
                    if on { 255 } else { 0 },
                    if on { 255 } else { 0 },
                    255,
                ]),
            }
        }
        for y in 0..tall {
            into[y * line..][..line].copy_from_slice(&row);
        }
    }
}

/// The number in a picture (its low 16 bits), or none if it can't be read.
/// The picture may be scaled, and may have been through a codec.
pub fn number(data: &[u8], width: usize, height: usize, format: Format) -> Option<u16> {
    // The green sample, or the luma one.
    let bytes = format.bytes_per_pixel();
    luma_number(width, height, |x, y| {
        data.get((y * width + x) * bytes + 1).copied()
    })
}

/// As [`number`], from the luma (or any one channel) of each pixel.
pub fn luma_number(
    width: usize,
    height: usize,
    luma: impl Fn(usize, usize) -> Option<u8>,
) -> Option<u16> {
    let (block, tall) = blocks(width, height);
    if block < 2 || tall < 2 {
        return None;
    }
    let mut code = 0u32;
    for b in 0..BLOCKS {
        // The middle half of the block, clear of what a codec does to edges.
        let (mut sum, mut count) = (0u32, 0u32);
        for y in tall / 4..(tall * 3).div_ceil(4) {
            for x in b * block + block / 4..b * block + (block * 3).div_ceil(4) {
                sum += u32::from(luma(x, y)?);
                count += 1;
            }
        }
        code = code << 1 | u32::from(sum / count > 127);
    }
    let n = (code >> 8) as u16;
    (self::code(n) == code).then_some(n)
}

/// A block's width and height in pixels.
fn blocks(width: usize, height: usize) -> (usize, usize) {
    (width / BLOCKS, (height / 27).max(8))
}

/// `n` with its check. No number is all black or all white.
fn code(n: u16) -> u32 {
    let mut crc = 0x5Au8;
    for byte in n.to_be_bytes() {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                crc << 1 ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    u32::from(n) << 8 | u32::from(crc)
}

fn random(state: &mut u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state
}

/// Structure of every size from the whole picture to single pixels, as
/// photographs have. It wraps around.
fn pattern() -> Vec<u8> {
    let mut sum = vec![0f32; SIDE * SIDE];
    let mut state = 0x2545_F491;
    let (mut cell, mut weight) = (SIDE / 4, 1.0f32);
    while cell >= 1 {
        let n = SIDE / cell;
        let points: Vec<f32> = (0..n * n)
            .map(|_| random(&mut state) as f32 / u32::MAX as f32 - 0.5)
            .collect();
        for y in 0..SIDE {
            let (y0, fy) = (y / cell, (y % cell) as f32 / cell as f32);
            for x in 0..SIDE {
                let (x0, fx) = (x / cell, (x % cell) as f32 / cell as f32);
                let at = |x: usize, y: usize| points[y % n * n + x % n];
                let top = at(x0, y0) * (1.0 - fx) + at(x0 + 1, y0) * fx;
                let low = at(x0, y0 + 1) * (1.0 - fx) + at(x0 + 1, y0 + 1) * fx;
                sum[y * SIDE + x] += (top * (1.0 - fy) + low * fy) * weight;
            }
        }
        cell /= 2;
        weight *= 0.62;
    }
    sum.into_iter()
        .map(|v| (128.0 + v * 170.0).clamp(0.0, 255.0) as u8)
        .collect()
}

/// Picture `n`: a background that moves one way, in front of it stripes with
/// hard edges that move the other way, and noise.
fn scene(pattern: &[u8], width: usize, height: usize, format: Format, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height * format.bytes_per_pixel());
    let mut state = 0x9E37_79B9 ^ (n as u32 + 1).wrapping_mul(0x0100_0193);
    // Of the width: about a second and a half from edge to edge.
    let step = (width / 90).max(1);
    let at = |x: usize, y: usize| i32::from(pattern[y % SIDE * SIDE + x % SIDE]);
    let mut half = (0, 0); // the first pixel's chroma of a pair
    for y in 0..height {
        for x in 0..width {
            let (bx, by) = (x + n * step, y + n * step / 3);
            let (fx, fy) = (x + SIDE * 8 - n * step / 2, y);
            let (mut r, mut g, mut b) = (at(bx, by), at(bx + 311, by + 97), at(bx + 613, by + 541));
            if (fx + fy / 2) % (width / 5) < width / 24 {
                let v = at(fx * 2, fy * 2);
                (r, g, b) = (240 - v / 4, v, 40 + v / 3);
            }
            let noise = random(&mut state);
            r = (r + (noise & 15) as i32 - 8).clamp(0, 255);
            g = (g + (noise >> 8 & 15) as i32 - 8).clamp(0, 255);
            b = (b + (noise >> 16 & 15) as i32 - 8).clamp(0, 255);
            match format {
                Format::Rgba => out.extend([r as u8, g as u8, b as u8, 255]),
                Format::Bgra => out.extend([b as u8, g as u8, r as u8, 255]),
                Format::Uyvy => {
                    let luma = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
                    let (u, v) = (-26 * r - 86 * g + 112 * b, 112 * r - 102 * g - 10 * b);
                    if x % 2 == 0 {
                        half = (u, v);
                        out.extend([0, luma as u8]);
                    } else {
                        let first = out.len() - 2;
                        out[first] = (128 + ((half.0 + u + 256) >> 9)) as u8;
                        out.extend([(128 + ((half.1 + v + 256) >> 9)) as u8, luma as u8]);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_number_comes_back_from_each_format_and_size() {
        for format in [Format::Rgba, Format::Bgra, Format::Uyvy] {
            for (w, h) in [(1920, 1080), (1080, 1920), (3840, 2160), (640, 360)] {
                let clip = Clip::new(w, h, format);
                let mut p = Vec::new();
                for n in [0u64, 1, 23, 24, 47, 1000, 65_535, 65_536 + 7] {
                    for flash in [false, true] {
                        clip.draw(n, flash, &mut p);
                        assert_eq!(p.len(), w * h * format.bytes_per_pixel());
                        assert_eq!(
                            number(&p, w, h, format),
                            Some(n as u16),
                            "{format:?} {w}x{h}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_damaged_number_is_none() {
        let clip = Clip::new(640, 360, Format::Rgba);
        let mut p = Vec::new();
        clip.draw(1234, false, &mut p);
        let block = 640 / BLOCKS;
        for y in 0..13 {
            for x in 3 * block..4 * block {
                let px = &mut p[(y * 640 + x) * 4..][..3];
                px.iter_mut().for_each(|v| *v = 255 - *v);
            }
        }
        assert_eq!(number(&p, 640, 360, Format::Rgba), None);
        assert_eq!(
            number(&vec![0; 640 * 360 * 4], 640, 360, Format::Rgba),
            None
        );
        assert_eq!(
            number(&vec![255; 640 * 360 * 4], 640, 360, Format::Rgba),
            None
        );
    }

    /// Consecutive pictures differ almost everywhere, also where the clip
    /// turns around: nothing in them is still.
    #[test]
    fn all_of_it_moves() {
        let clip = Clip::new(640, 360, Format::Rgba);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for n in 0..50 {
            clip.draw(n, false, &mut a);
            clip.draw(n + 1, false, &mut b);
            let same = a.chunks(4).zip(b.chunks(4)).filter(|(a, b)| a == b).count();
            assert!(same < 640 * 360 / 12, "{same} pixels stay from {n}");
        }
    }
}
