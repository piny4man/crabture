//! The magnifier loupe shown next to the pointer while selecting.
//!
//! It samples [`CELLS`]×[`CELLS`] physical pixels of the frozen frame around
//! the pointer and draws them [`ZOOM`] times larger, with a grid, a marker on
//! the center pixel and a label giving the pointer position, the selection
//! size and the center color.  Both backends share it: they only differ in
//! where the frozen pixels come from.

use crate::appearance::Appearance;
use crate::render;
use smithay_client_toolkit::seat::keyboard::Keysym;
use tiny_skia::Pixmap;

/// Pixels sampled along each side; odd, so one of them is the center.
pub const CELLS: usize = 15;
/// How many times larger each sampled pixel is drawn, in logical pixels.
pub const ZOOM: usize = 8;
const HALF: usize = CELLS / 2;

/// Logical gap between the pointer and the loupe.
const OFFSET: f64 = 24.0;
const BORDER: f64 = 2.0;
const LABEL_PX: f32 = 12.5;
const LABEL_LINE: f64 = 17.0;
const LABEL_PAD: f64 = 6.0;
/// Shown where the sampled square leaves the screen.
const OUTSIDE: u32 = 0x1c1c1c;

/// The pixels around one point, as `0xrrggbb`, row by row.  `None` where the
/// square reaches past the screen edge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sample {
    cells: [Option<u32>; CELLS * CELLS],
}

impl Sample {
    pub fn cell(&self, col: usize, row: usize) -> Option<u32> {
        self.cells[row * CELLS + col]
    }

    /// The pixel under the pointer; always on screen for a pointer inside it.
    pub fn center(&self) -> Option<u32> {
        self.cell(HALF, HALF)
    }
}

/// Sample the square centered on `at` of a `width`×`height` screen.
/// `read_row(y, x0, out)` fills `out` with the pixels `x0..x0 + out.len()` of
/// row `y`, as `0xrrggbb`; it is only asked for pixels on the screen.
pub fn sample(
    width: usize,
    height: usize,
    at: (usize, usize),
    mut read_row: impl FnMut(usize, usize, &mut [u32]),
) -> Sample {
    let mut cells = [None; CELLS * CELLS];
    let (cx, cy) = at;
    // Columns of the square that land on the screen.
    let first_col = HALF.saturating_sub(cx);
    let last_col = CELLS.min((width + HALF).saturating_sub(cx));
    if first_col < last_col {
        let x0 = cx + first_col - HALF;
        let mut row = [0u32; CELLS];
        for r in 0..CELLS {
            let Some(y) = (cy + r).checked_sub(HALF).filter(|y| *y < height) else {
                continue;
            };
            let out = &mut row[..last_col - first_col];
            read_row(y, x0, out);
            for (c, px) in (first_col..last_col).zip(out.iter()) {
                cells[r * CELLS + c] = Some(px & 0xff_ffff);
            }
        }
    }
    Sample { cells }
}

/// `0xrrggbb` as `#rrggbb`, the form copied to the clipboard.
pub fn hex(rgb: u32) -> String {
    format!("#{:06x}", rgb & 0xff_ffff)
}

/// What the loupe shows besides the pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Label {
    /// The sampled center, in physical pixels of the output.
    pub at: (usize, usize),
    /// The selection being dragged, in physical pixels.
    pub selection: Option<(usize, usize)>,
    /// Whether `x` copies the color here (the HUD, not `--select`).
    pub copy_hint: bool,
}

/// The loupe's size in physical pixels at `scale`.
pub fn size(scale: f64) -> (usize, usize) {
    let grid = grid_px(scale);
    let border = px(BORDER, scale);
    let label = px(2.0 * LABEL_LINE + 2.0 * LABEL_PAD, scale);
    (grid + 2 * border, grid + 2 * border + label)
}

/// Where to put a `size` loupe for a pointer at `pointer` (physical pixels)
/// on a `screen`: below and to the right, flipped to the other side of the
/// pointer when it would leave the screen.
pub fn place(
    pointer: (usize, usize),
    size: (usize, usize),
    screen: (usize, usize),
    scale: f64,
) -> (i32, i32) {
    let gap = px(OFFSET, scale);
    let axis = |p: usize, len: usize, max: usize| -> i32 {
        if p + gap + len <= max {
            (p + gap) as i32
        } else if p >= gap + len {
            (p - gap - len) as i32
        } else {
            max.saturating_sub(len) as i32
        }
    };
    (
        axis(pointer.0, size.0, screen.0),
        axis(pointer.1, size.1, screen.1),
    )
}

fn px(logical: f64, scale: f64) -> usize {
    (logical * scale).round().max(1.0) as usize
}

fn grid_px(scale: f64) -> usize {
    CELLS * px(ZOOM as f64, scale)
}

/// Draw the loupe for `sample` at `scale`, premultiplied RGBA.
#[hotpath::measure]
pub fn draw_loupe(sample: &Sample, label: &Label, scale: f64, appearance: &Appearance) -> Pixmap {
    let (w, h) = size(scale);
    let mut pm = Pixmap::new(w as u32, h as u32).expect("loupe size is not zero");
    let cell = px(ZOOM as f64, scale);
    let border = px(BORDER, scale);
    let grid = grid_px(scale);
    let colors = &appearance.colors;

    let data = pm.data_mut();
    let mut put = |x: usize, y: usize, rgb: u32| {
        let o = (y * w + x) * 4;
        data[o..o + 4].copy_from_slice(&[(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255]);
    };
    // Frame around the grid.
    let frame = rgb_of(colors.panel_border);
    for y in 0..grid + 2 * border {
        for x in 0..w {
            put(x, y, frame);
        }
    }
    // Cells, with a 1 px grid line on their top and left edges.
    for row in 0..CELLS {
        for col in 0..CELLS {
            let rgb = sample.cell(col, row).unwrap_or(OUTSIDE);
            let line = grid_line(rgb);
            let (x0, y0) = (border + col * cell, border + row * cell);
            for dy in 0..cell {
                for dx in 0..cell {
                    let edge = cell > 3 && (dx == 0 || dy == 0);
                    put(x0 + dx, y0 + dy, if edge { line } else { rgb });
                }
            }
        }
    }
    // The center cell, outlined in a color that stands out from it.
    let center = sample.center().unwrap_or(OUTSIDE);
    let mark = if luminance(center) > 140 {
        0x000000
    } else {
        0xffffff
    };
    let t = border.max(1);
    let (x0, y0) = (border + HALF * cell, border + HALF * cell);
    for dy in 0..cell {
        for dx in 0..cell {
            if dx < t || dy < t || dx >= cell - t || dy >= cell - t {
                put(x0 + dx, y0 + dy, mark);
            }
        }
    }

    // Label panel under the grid.
    let top = grid + 2 * border;
    let fill = colors.panel_fill;
    let data = pm.data_mut();
    let a = fill.3 as u32;
    let premul = |c: u8| ((c as u32 * a + 127) / 255) as u8;
    for y in top..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            data[o..o + 4].copy_from_slice(&[
                premul(fill.0),
                premul(fill.1),
                premul(fill.2),
                fill.3,
            ]);
        }
    }
    let font = appearance.font();
    let text_px = LABEL_PX * scale as f32;
    let pad = (LABEL_PAD * scale) as f32;
    let line = (LABEL_LINE * scale) as f32;
    let mut first = format!("{}, {}", label.at.0, label.at.1);
    if let Some((sw, sh)) = label.selection {
        first.push_str(&format!("   {sw}×{sh}"));
    }
    let baseline = top as f32 + pad + line * 0.8;
    render::draw_text(&mut pm, font, pad, baseline, &first, text_px, colors.text);
    let color = hex(center);
    let second = if label.copy_hint {
        format!("X copy {color}")
    } else {
        color
    };
    render::draw_text(
        &mut pm,
        font,
        pad,
        baseline + line,
        &second,
        text_px,
        colors.text_muted,
    );
    pm
}

fn rgb_of(c: (u8, u8, u8, u8)) -> u32 {
    (c.0 as u32) << 16 | (c.1 as u32) << 8 | c.2 as u32
}

fn luminance(rgb: u32) -> u32 {
    let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
    (r * 299 + g * 587 + b * 114) / 1000
}

/// A grid line over a cell: darker on light pixels, lighter on dark ones.
fn grid_line(rgb: u32) -> u32 {
    let shift = |c: u32| {
        if luminance(rgb) > 60 {
            c * 3 / 4
        } else {
            c + (255 - c) / 5
        }
    };
    shift((rgb >> 16) & 0xff) << 16 | shift((rgb >> 8) & 0xff) << 8 | shift(rgb & 0xff)
}

/// What a key does in `--pick-color`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PickKey {
    /// Take the color under the loupe's center.
    Pick,
    Cancel,
}

/// The `--pick-color` meaning of `keysym`, if it has one.
pub fn pick_key(keysym: Keysym) -> Option<PickKey> {
    match keysym {
        Keysym::Return | Keysym::KP_Enter | Keysym::x | Keysym::X => Some(PickKey::Pick),
        Keysym::Escape => Some(PickKey::Cancel),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen where each pixel encodes its own position.
    fn pixel(x: usize, y: usize) -> u32 {
        ((x as u32) << 12) | y as u32
    }

    fn sample_at(width: usize, height: usize, at: (usize, usize)) -> Sample {
        sample(width, height, at, |y, x0, out| {
            assert!(y < height && x0 + out.len() <= width, "read off screen");
            for (i, px) in out.iter_mut().enumerate() {
                *px = pixel(x0 + i, y);
            }
        })
    }

    #[test]
    fn sampling_the_top_left_corner_leaves_the_off_screen_cells_empty() {
        let s = sample_at(40, 30, (0, 0));
        assert_eq!(s.center(), Some(pixel(0, 0)));
        assert_eq!(s.cell(HALF + 1, HALF), Some(pixel(1, 0)));
        assert_eq!(s.cell(CELLS - 1, CELLS - 1), Some(pixel(HALF, HALF)));
        for i in 0..CELLS {
            assert_eq!(s.cell(HALF - 1, i), None, "col {i}");
            assert_eq!(s.cell(i, HALF - 1), None, "row {i}");
        }
    }

    #[test]
    fn sampling_the_bottom_right_corner_leaves_the_off_screen_cells_empty() {
        let s = sample_at(40, 30, (39, 29));
        assert_eq!(s.center(), Some(pixel(39, 29)));
        assert_eq!(s.cell(0, 0), Some(pixel(39 - HALF, 29 - HALF)));
        for i in 0..CELLS {
            assert_eq!(s.cell(HALF + 1, i), None, "col {i}");
            assert_eq!(s.cell(i, HALF + 1), None, "row {i}");
        }
    }

    #[test]
    fn a_screen_smaller_than_the_loupe_is_sampled_whole() {
        let s = sample_at(3, 2, (1, 1));
        let filled = (0..CELLS * CELLS)
            .filter(|i| s.cell(i % CELLS, i / CELLS).is_some())
            .count();
        assert_eq!(filled, 6);
        assert_eq!(s.cell(HALF - 1, HALF - 1), Some(pixel(0, 0)));
        assert_eq!(s.cell(HALF + 1, HALF), Some(pixel(2, 1)));
    }

    #[test]
    fn colors_are_copied_as_lowercase_hex() {
        assert_eq!(hex(0x00ab_12cd), "#ab12cd");
        assert_eq!(hex(0x0000_0001), "#000001");
        assert_eq!(hex(0xff00_ff00), "#00ff00");
    }

    #[test]
    fn the_loupe_flips_to_stay_on_screen() {
        let size = (100, 120);
        let screen = (1000, 800);
        assert_eq!(place((10, 10), size, screen, 1.0), (34, 34));
        assert_eq!(place((990, 790), size, screen, 1.0), (866, 646));
        assert_eq!(place((10, 790), size, screen, 2.0), (58, 622));
    }

    #[test]
    fn the_loupe_marks_the_center_pixel() {
        let s = sample_at(40, 30, (20, 15));
        let label = Label {
            at: (20, 15),
            selection: Some((12, 34)),
            copy_hint: true,
        };
        let pm = draw_loupe(&s, &label, 1.0, &Appearance::bundled());
        assert_eq!((pm.width() as usize, pm.height() as usize), size(1.0));
        let cell = ZOOM;
        let border = BORDER as usize;
        let at = |x: usize, y: usize| {
            let o = (y * pm.width() as usize + x) * 4;
            let d = &pm.data()[o..o + 4];
            (d[0] as u32) << 16 | (d[1] as u32) << 8 | d[2] as u32
        };
        // Inside a neighbour cell: the sampled color.
        let (nx, ny) = (
            border + (HALF + 1) * cell + cell / 2,
            border + HALF * cell + cell / 2,
        );
        assert_eq!(at(nx, ny), pixel(21, 15));
        // On the center cell's edge: the marker, not the sampled color.
        let (cx, cy) = (border + HALF * cell, border + HALF * cell + cell / 2);
        assert_ne!(at(cx, cy), pixel(20, 15));
    }

    #[test]
    fn enter_and_x_pick_and_escape_cancels() {
        for key in [Keysym::Return, Keysym::KP_Enter, Keysym::x, Keysym::X] {
            assert_eq!(pick_key(key), Some(PickKey::Pick), "{key:?}");
        }
        assert_eq!(pick_key(Keysym::Escape), Some(PickKey::Cancel));
        // Nothing else, `m` included: hiding the loupe would leave nothing to pick.
        for key in [Keysym::m, Keysym::c, Keysym::space] {
            assert_eq!(pick_key(key), None, "{key:?}");
        }
    }
}
