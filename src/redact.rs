//! Redaction: what the pixelate and blur boxes put in place of the pixels
//! under them.  Both are computed from the frozen pixels themselves, so the
//! box holds new pixels and none of the ones it hides.
//!
//! Pixels are `0xrrggbb`, row by row.

/// The pixels under the shapes, `0xrrggbb`, `width` × `height`, row by row.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Backdrop {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Backdrop {
    /// A `width` × `height` backdrop read row by row, at most 64 pixels at
    /// a time, through `read_row(y, x0, out)`.
    pub fn read(
        width: u32,
        height: u32,
        mut read_row: impl FnMut(usize, usize, &mut [u32]),
    ) -> Self {
        let (w, h) = (width as usize, height as usize);
        let mut pixels = vec![0u32; w * h];
        for (y, row) in pixels.chunks_exact_mut(w.max(1)).enumerate().take(h) {
            for (i, chunk) in row.chunks_mut(64).enumerate() {
                read_row(y, i * 64, chunk);
            }
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    /// The pixel at `(x, y)`, as `0xrrggbb`.
    #[cfg(test)]
    pub fn at(&self, x: u32, y: u32) -> u32 {
        self.pixels[(y * self.width + x) as usize]
    }

    /// The `w` × `h` pixels with their top-left at `(x, y)`, which must lie
    /// inside.
    #[cfg(test)]
    pub fn region(&self, x: u32, y: u32, w: u32, h: u32) -> Vec<u32> {
        let stride = self.width as usize;
        (y as usize..(y + h) as usize)
            .flat_map(|row| {
                let start = row * stride + x as usize;
                self.pixels[start..start + w as usize].iter().copied()
            })
            .collect()
    }
}

fn channels(px: u32) -> [u32; 3] {
    [(px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff]
}

fn pack([r, g, b]: [u32; 3]) -> u32 {
    (r << 16) | (g << 8) | b
}

/// `pixels`, `w` × `h`, in square blocks of `block` pixels from the
/// top-left, each the rounded mean of the pixels it covers.  The blocks on
/// the right and bottom edges are cut to fit.  The editor draws [`shrink`]'s
/// blocks up itself; this is what that comes to.
#[cfg(test)]
pub fn pixelate(pixels: &[u32], w: usize, h: usize, block: usize) -> Vec<u32> {
    let block = block.max(1);
    let means = shrink(pixels, w, w, h, block);
    let lw = w.div_ceil(block);
    let mut out = vec![0u32; w * h];
    for (y, row) in out.chunks_exact_mut(w.max(1)).enumerate() {
        let means = &means[y / block * lw..];
        for (run, &mean) in row.chunks_mut(block).zip(means) {
            run.fill(mean);
        }
    }
    out
}

/// `pixels`, `w` × `h` in rows `stride` apart, made `block` times smaller:
/// one pixel for each of [`pixelate`]'s blocks, the rounded mean of the
/// pixels it covers, `ceil(w / block)` × `ceil(h / block)` in all.
#[hotpath::measure(label = "redact_shrink")]
pub fn shrink(pixels: &[u32], stride: usize, w: usize, h: usize, block: usize) -> Vec<u32> {
    let block = block.max(1);
    let lw = w.div_ceil(block);
    let mut out = Vec::with_capacity(lw * h.div_ceil(block));
    // One row of blocks at a time, summed a pixel row at a time.
    let mut sums = vec![[0u32; 3]; lw];
    for by in (0..h).step_by(block) {
        let y1 = (by + block).min(h);
        sums.fill([0; 3]);
        for y in by..y1 {
            let row = &pixels[y * stride..][..w];
            for (sum, run) in sums.iter_mut().zip(row.chunks(block)) {
                for &px in run {
                    for (s, c) in sum.iter_mut().zip(channels(px)) {
                        *s += c;
                    }
                }
            }
        }
        for (bx, sum) in sums.iter().enumerate() {
            let cols = (bx * block + block).min(w) - bx * block;
            let n = ((y1 - by) * cols) as u32;
            out.push(pack(sum.map(|s| (s + n / 2) / n)));
        }
    }
    out
}

/// How many box blurs make the blur: three come close to a Gaussian.
const BLUR_PASSES: usize = 3;

/// The widest box radius [`blur`] uses, wider than any it is asked for.
const MAX_BLUR_RADIUS: usize = 63;

/// The rounded mean of a channel summed over an odd `n` pixels, with a
/// 16-bit high multiply, which even the baseline x86-64 vector unit has.
/// Within one of the exact mean, and exact for `n` equal pixels while `n`
/// stays under 128.
#[derive(Clone, Copy)]
struct Mean {
    half: u16,
    inverse: u16,
}

impl Mean {
    fn of(n: u16) -> Self {
        Self {
            half: n / 2,
            inverse: 65536u32.div_ceil(u32::from(n)).min(65535) as u16,
        }
    }

    fn rounded(self, sum: u16) -> u8 {
        ((u32::from(sum + self.half) * u32::from(self.inverse)) >> 16) as u8
    }
}

/// The side of the square tiles a transpose goes through, to stay in cache.
const TILE: usize = 32;

/// `src`, `w` × `h`, transposed into `dst`, `h` × `w`, in tiles that stay
/// in cache.
fn transpose(src: &[u8], dst: &mut [u8], w: usize, h: usize) {
    for y0 in (0..h).step_by(TILE) {
        for x0 in (0..w).step_by(TILE) {
            for y in y0..(y0 + TILE).min(h) {
                for x in x0..(x0 + TILE).min(w) {
                    dst[x * h + y] = src[y * w + x];
                }
            }
        }
    }
}

/// One box blur of radius `r` down each column of the `w` × `h` channel
/// `src`, edges clamped, into `dst`: a running sum per column, so every
/// read and write goes along a row.
fn box_pass_columns(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, sums: &mut [u16]) {
    let mean = Mean::of((2 * r + 1) as u16);
    let last = h as isize - 1;
    let row = |y: isize| &src[y.clamp(0, last) as usize * w..][..w];
    sums.fill(0);
    for y in -(r as isize)..=(r as isize) {
        for (s, &c) in sums.iter_mut().zip(row(y)) {
            *s += u16::from(c);
        }
    }
    for (y, out) in dst.chunks_exact_mut(w).enumerate() {
        let y = y as isize;
        let (add, sub) = (row(y + r as isize + 1), row(y - r as isize));
        for (((px, s), &a), &d) in out.iter_mut().zip(sums.iter_mut()).zip(add).zip(sub) {
            *px = mean.rounded(*s);
            *s = *s + u16::from(a) - u16::from(d);
        }
    }
}

/// `pixels`, `w` × `h`, blurred: [`BLUR_PASSES`] box blurs of radius `r`
/// (at most [`MAX_BLUR_RADIUS`]) each way, edges clamped, one channel at a
/// time.  Only the pixels inside are read.
#[hotpath::measure(label = "redact_blur")]
pub fn blur(pixels: &[u32], w: usize, h: usize, r: usize) -> Vec<u32> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let r = r.min(MAX_BLUR_RADIUS);
    // Box blurs along the two axes commute, so every pass can be a running
    // sum down the columns, reading and writing whole rows: the channels
    // are split out transposed, blurred down their columns (across the
    // image's rows), turned back and blurred down the image's columns.
    let mut planes = [16, 8, 0].map(|_| vec![0u8; w * h]);
    for y0 in (0..h).step_by(TILE) {
        for x0 in (0..w).step_by(TILE) {
            for y in y0..(y0 + TILE).min(h) {
                for x in x0..(x0 + TILE).min(w) {
                    let px = pixels[y * w + x];
                    for (plane, shift) in planes.iter_mut().zip([16, 8, 0]) {
                        plane[x * h + y] = (px >> shift) as u8;
                    }
                }
            }
        }
    }
    let mut scratch = vec![0u8; w * h];
    let mut sums = vec![0u16; w.max(h)];
    let mut passes = |plane: &mut Vec<u8>, scratch: &mut Vec<u8>, w: usize, h: usize| {
        for _ in 0..BLUR_PASSES {
            box_pass_columns(plane, scratch, w, h, r, &mut sums[..w]);
            std::mem::swap(plane, scratch);
        }
    };
    for plane in &mut planes {
        passes(plane, &mut scratch, h, w);
        transpose(plane, &mut scratch, h, w);
        std::mem::swap(plane, &mut scratch);
        passes(plane, &mut scratch, w, h);
    }
    let [red, green, blue] = &planes;
    red.iter()
        .zip(green)
        .zip(blue)
        .map(|((&r, &g), &b)| pack([r, g, b].map(u32::from)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pattern with no two neighbours alike and no smooth run a blur
    /// could leave as it was.
    fn noise(w: usize, h: usize) -> Vec<u32> {
        (0..w * h)
            .map(|i| {
                let mut x = i as u32 ^ 0x9e37_79b9;
                x = x.wrapping_mul(0x85eb_ca6b);
                x ^= x >> 13;
                x = x.wrapping_mul(0xc2b2_ae35);
                (x ^ (x >> 16)) & 0xff_ffff
            })
            .collect()
    }

    #[test]
    fn each_block_is_the_rounded_mean_of_its_pixels() {
        // 5 × 3 in blocks of 2: three columns of blocks, two rows, the last
        // ones cut to one pixel.
        let px = |v: u32| pack([v, 255 - v, v / 2]);
        let src: Vec<u32> = (0..15).map(|i| px(i * 10)).collect();
        let out = pixelate(&src, 5, 3, 2);
        let mean = |idx: &[usize]| {
            let n = idx.len() as u32;
            let mut sum = [0u32; 3];
            for &i in idx {
                for (s, c) in sum.iter_mut().zip(channels(src[i])) {
                    *s += c;
                }
            }
            pack(sum.map(|s| (s + n / 2) / n))
        };
        let blocks: [(&[usize], &[usize]); 6] = [
            (&[0, 1, 5, 6], &[0, 1, 5, 6]),
            (&[2, 3, 7, 8], &[2, 3, 7, 8]),
            (&[4, 9], &[4, 9]),
            (&[10, 11], &[10, 11]),
            (&[12, 13], &[12, 13]),
            (&[14], &[14]),
        ];
        for (members, cover) in blocks {
            for &i in cover {
                assert_eq!(out[i], mean(members), "pixel {i}");
            }
        }
    }

    #[test]
    fn a_pixelated_region_keeps_none_of_its_pixels() {
        let (w, h) = (40, 30);
        let src = noise(w, h);
        let out = pixelate(&src, w, h, 8);
        assert!(src.iter().zip(&out).all(|(a, b)| a != b));
    }

    #[test]
    fn a_blurred_region_keeps_none_of_its_pixels() {
        let (w, h) = (40, 30);
        let src = noise(w, h);
        let out = blur(&src, w, h, 6);
        assert_eq!(out.len(), src.len());
        assert!(src.iter().zip(&out).all(|(a, b)| a != b));
    }

    #[test]
    fn a_flat_region_stays_flat_under_a_blur() {
        let src = vec![0x12_3456; 20 * 10];
        assert_eq!(blur(&src, 20, 10, 4), src);
    }

    #[test]
    fn a_backdrop_reads_its_rows_in_chunks() {
        let b = Backdrop::read(70, 2, |y, x0, out| {
            for (i, px) in out.iter_mut().enumerate() {
                *px = (y * 1000 + x0 + i) as u32;
            }
        });
        assert_eq!(b.pixels[69], 69);
        assert_eq!(b.pixels[70 + 65], 1065);
        assert_eq!(b.region(64, 1, 3, 1), vec![1064, 1065, 1066]);
    }

    #[test]
    fn shrinking_keeps_one_mean_for_each_block() {
        let (w, h) = (7, 5);
        let src = noise(w, h);
        let pixelated = pixelate(&src, w, h, 3);
        // Blocks of 3: three columns, the last of one pixel; two rows.
        let small = shrink(&src, w, w, h, 3);
        assert_eq!(small.len(), 3 * 2);
        for (i, &px) in small.iter().enumerate() {
            let (bx, by) = (i % 3 * 3, i / 3 * 3);
            assert_eq!(px, pixelated[by * w + bx], "block {i}");
        }
        assert_eq!(shrink(&src, w, w, h, 1), src);
        // A box inside a wider image is read row by row from it.
        let inner = shrink(&src[w + 2..], w, 4, 3, 2);
        let cut: Vec<u32> = (1..4)
            .flat_map(|y| src[y * w + 2..y * w + 6].to_vec())
            .collect();
        assert_eq!(inner, shrink(&cut, 4, 4, 3, 2));
    }

    #[test]
    #[ignore = "times the redaction filters against their budgets; run with --release"]
    fn redaction_filters_fit_their_budgets() {
        let pixels: Vec<u32> = (0..1000 * 1000u32)
            .map(|i| i.wrapping_mul(2654435761) & 0xffffff)
            .collect();
        let time = |f: &dyn Fn() -> Vec<u32>| {
            let start = std::time::Instant::now();
            for _ in 0..10 {
                std::hint::black_box(f());
            }
            start.elapsed() / 10
        };
        let blur = time(&|| blur(&pixels, 1000, 1000, 16));
        let pixelate = time(&|| shrink(&pixels, 1000, 1000, 1000, 24));
        eprintln!("1000×1000: blur {blur:?}, pixelate {pixelate:?}");
        assert!(
            blur <= std::time::Duration::from_millis(8),
            "blur took {blur:?}"
        );
        assert!(
            pixelate <= std::time::Duration::from_millis(8),
            "pixelate took {pixelate:?}"
        );
    }
}
