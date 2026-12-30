//! What one overlay frame shows, and how to repaint only what changed.
//!
//! A [`Scene`] describes a frame in physical pixels: a background fill, the
//! area selection or window highlight outline, the window-mode crosshair, and
//! the toolbar sprite.  [`damage`] lists the rectangles where two scenes can
//! differ and [`paint`] repaints a scene inside one such rectangle, so a
//! buffer showing an older scene is brought up to date without refilling the
//! whole (up to 2880×1800) canvas on every pointer motion.

use crate::editor::{self, Editor};
use crate::render;
use tiny_skia::Pixmap;

/// Half-open physical pixel rectangle `x0..x1 × y0..y1`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl Rect {
    pub const fn new(x0: usize, y0: usize, x1: usize, y1: usize) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub fn area(&self) -> usize {
        if self.is_empty() {
            0
        } else {
            (self.x1 - self.x0) * (self.y1 - self.y0)
        }
    }

    pub fn intersect(&self, other: &Rect) -> Rect {
        Rect {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    /// `self` minus `other`, as up to four disjoint rectangles.
    fn minus(&self, other: &Rect) -> Vec<Rect> {
        let i = self.intersect(other);
        if i.is_empty() {
            return vec![*self];
        }
        [
            Rect::new(self.x0, self.y0, self.x1, i.y0),
            Rect::new(self.x0, i.y1, self.x1, self.y1),
            Rect::new(self.x0, i.y0, i.x0, i.y1),
            Rect::new(i.x1, i.y0, self.x1, i.y1),
        ]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect()
    }
}

/// A filled rectangle with a solid border `thickness` pixels wide: the area
/// selection (cleared interior, 1 px border) or the window highlight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outline {
    pub rect: Rect,
    pub fill: u32,
    pub border: u32,
    pub thickness: usize,
}

impl Outline {
    /// The border as four (possibly overlapping) edge rectangles.
    fn edges(&self) -> [Rect; 4] {
        let Rect { x0, y0, x1, y1 } = self.rect;
        let t = self.thickness;
        [
            Rect::new(x0, y0, x1, (y0 + t).min(y1)),
            Rect::new(x0, y1.saturating_sub(t).max(y0), x1, y1),
            Rect::new(x0, y0, (x0 + t).min(x1), y1),
            Rect::new(x1.saturating_sub(t).max(x0), y0, x1, y1),
        ]
    }
}

/// The window-mode crosshair: one horizontal and one vertical line through
/// `(x, y)`, `radius` pixels each way and `thickness` pixels wide.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Crosshair {
    pub x: usize,
    pub y: usize,
    pub radius: usize,
    pub thickness: usize,
    pub color: u32,
}

impl Crosshair {
    fn lines(&self, width: usize, height: usize) -> [Rect; 2] {
        let t = self.thickness.max(1);
        let reach = self.radius.max(t - 1) + 1;
        let horizontal = if self.y < height {
            Rect::new(
                self.x.saturating_sub(self.radius),
                self.y,
                (self.x + reach).min(width),
                (self.y + t).min(height),
            )
        } else {
            Rect::new(0, 0, 0, 0)
        };
        let vertical = if self.x < width {
            Rect::new(
                self.x,
                self.y.saturating_sub(self.radius),
                (self.x + t).min(width),
                (self.y + reach).min(height),
            )
        } else {
            Rect::new(0, 0, 0, 0)
        };
        [horizontal, vertical]
    }

    fn bounds(&self, width: usize, height: usize) -> Rect {
        let screen = Rect::new(0, 0, width, height);
        let reach = self.radius.max(self.thickness.max(1) - 1) + 1;
        Rect::new(
            self.x.saturating_sub(self.radius),
            self.y.saturating_sub(self.radius),
            self.x + reach,
            self.y + reach,
        )
        .intersect(&screen)
    }
}

/// The crosshair guides: a horizontal line across the whole output at `y`
/// and a vertical one at `x`, through the pointer.  An axis is `None` when the
/// pointer is past this output's edge on it, so the guides of a pointer on
/// another monitor still cross this one where they line up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Guides {
    pub x: Option<usize>,
    pub y: Option<usize>,
    pub thickness: usize,
    pub color: u32,
}

impl Guides {
    /// The guides through a pointer at `local`, relative to an output of
    /// `size` in the same units, drawn at `scale` physical pixels per unit.
    /// `None` when the pointer is past the output on both axes.
    pub fn through(
        local: (f64, f64),
        size: (f64, f64),
        scale: f64,
        thickness: usize,
        color: u32,
    ) -> Option<Guides> {
        let axis = |at: f64, span: f64| {
            (0.0..span)
                .contains(&at)
                .then(|| (at * scale).floor() as usize)
        };
        let (x, y) = (axis(local.0, size.0), axis(local.1, size.1));
        (x.is_some() || y.is_some()).then_some(Guides {
            x,
            y,
            thickness,
            color,
        })
    }

    /// The horizontal and the vertical line, either possibly empty.
    fn lines(&self, width: usize, height: usize) -> [Rect; 2] {
        let t = self.thickness.max(1);
        let horizontal = self.y.filter(|&y| y < height).map_or(Rect::default(), |y| {
            Rect::new(0, y, width, (y + t).min(height))
        });
        let vertical = self.x.filter(|&x| x < width).map_or(Rect::default(), |x| {
            Rect::new(x, 0, (x + t).min(width), height)
        });
        [horizontal, vertical]
    }
}

/// The toolbar pixmap composited at `(ox, oy)`.  `generation` changes
/// whenever the pixmap is re-rendered, so two sprites compare equal only when
/// they draw the same pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sprite {
    pub ox: i32,
    pub oy: i32,
    pub width: usize,
    pub height: usize,
    pub generation: u64,
}

impl Sprite {
    fn bounds(&self, width: usize, height: usize) -> Rect {
        let clamp = |v: i64, max: usize| v.clamp(0, max as i64) as usize;
        Rect::new(
            clamp(self.ox as i64, width),
            clamp(self.oy as i64, height),
            clamp(self.ox as i64 + self.width as i64, width),
            clamp(self.oy as i64 + self.height as i64, height),
        )
    }
}

/// Where the annotation editor's crop sits on screen: `rect` in buffer
/// pixels shows the `crop` pixels its shapes are in.  `revision` is the
/// editor's, so two frames that show different shapes never compare equal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Annotations {
    pub rect: Rect,
    pub crop: (u32, u32),
    pub revision: u64,
}

/// Everything one overlay frame draws, in physical pixels, in paint order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scene {
    pub width: usize,
    pub height: usize,
    pub background: u32,
    pub selection: Option<Outline>,
    pub highlight: Option<Outline>,
    pub target: Option<Crosshair>,
    /// The crosshair guides (`g`), under the toolbar and the loupe.
    pub guides: Option<Guides>,
    /// The selection's size label, under the toolbar and the loupe.
    pub label: Option<Sprite>,
    pub toolbar: Option<Sprite>,
    /// The magnifier loupe, drawn over everything else.
    pub loupe: Option<Sprite>,
    /// The annotation editor's shapes, over the selection and under the
    /// label, the toolbar and the loupe.
    pub annotations: Option<Annotations>,
}

impl Scene {
    pub fn screen(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    /// The color the selected shape's frame is drawn in: the selection's.
    fn accent(&self) -> u32 {
        self.selection.map_or(0xff0a_84ff, |s| s.border)
    }
}

/// Above this many rectangles, or this share of the screen, one full repaint
/// is cheaper than many partial ones.
const MAX_DAMAGE_RECTS: usize = 64;
const MAX_DAMAGE_SHARE: f64 = 0.5;

/// The rectangles where a buffer showing `old` (or nothing) must be repainted
/// to show `new`.  Empty when the two frames look the same; the whole screen
/// when there is no previous frame or the background changed.
#[cfg(test)]
pub fn damage(old: Option<&Scene>, new: &Scene) -> Vec<Rect> {
    damage_with(old, new, None)
}

/// [`damage`], with the annotation `editor` the scenes show: a change of its
/// shapes damages only the pixels those shapes touched.
#[hotpath::measure]
pub fn damage_with(old: Option<&Scene>, new: &Scene, editor: Option<&Editor>) -> Vec<Rect> {
    let screen = new.screen();
    let Some(old) = old else {
        return vec![screen];
    };
    if old.width != new.width || old.height != new.height || old.background != new.background {
        return vec![screen];
    }
    let (w, h) = (new.width, new.height);
    let mut rects = Vec::new();
    outline_damage(old.selection, new.selection, &mut rects);
    outline_damage(old.highlight, new.highlight, &mut rects);
    if old.target != new.target {
        rects.extend(old.target.map(|t| t.bounds(w, h)));
        rects.extend(new.target.map(|t| t.bounds(w, h)));
    }
    guide_damage(old.guides, new.guides, w, h, &mut rects);
    if old.label != new.label {
        rects.extend(old.label.map(|s| s.bounds(w, h)));
        rects.extend(new.label.map(|s| s.bounds(w, h)));
    }
    if old.toolbar != new.toolbar {
        rects.extend(old.toolbar.map(|s| s.bounds(w, h)));
        rects.extend(new.toolbar.map(|s| s.bounds(w, h)));
    }
    if old.loupe != new.loupe {
        rects.extend(old.loupe.map(|s| s.bounds(w, h)));
        rects.extend(new.loupe.map(|s| s.bounds(w, h)));
    }
    annotation_damage(old.annotations, new.annotations, editor, &mut rects);

    let mut unique: Vec<Rect> = Vec::with_capacity(rects.len());
    for rect in rects.into_iter().map(|r| r.intersect(&screen)) {
        if !rect.is_empty() && !unique.contains(&rect) {
            unique.push(rect);
        }
    }
    let unique = coalesce(unique, MAX_DAMAGE_RECTS);
    let area: usize = unique.iter().map(Rect::area).sum();
    if area as f64 > screen.area() as f64 * MAX_DAMAGE_SHARE {
        return vec![screen];
    }
    unique
}

/// Rects merged into at most `max` that cover every one of `rects`: in
/// Z-order, so neighbours on screen are mostly neighbours in the list, the
/// adjacent pair whose union adds the fewest pixels merges first.
fn coalesce(mut rects: Vec<Rect>, max: usize) -> Vec<Rect> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let max = max.max(1);
    if rects.len() <= max {
        return rects;
    }
    rects.sort_by_key(|r| z_order((r.x0 + r.x1) / 2, (r.y0 + r.y1) / 2));
    let union = |a: &Rect, b: &Rect| {
        Rect::new(
            a.x0.min(b.x0),
            a.y0.min(b.y0),
            a.x1.max(b.x1),
            a.y1.max(b.y1),
        )
    };
    let cost = |a: &Rect, b: &Rect| union(a, b).area() as i64 - a.area() as i64 - b.area() as i64;
    let n = rects.len();
    // A list of the rects still standing, each with how often it grew, so
    // a pair queued before either side grew is skipped when it comes up.
    let mut next: Vec<usize> = (1..=n).collect();
    let mut prev: Vec<usize> = (0..n).map(|i| i.wrapping_sub(1)).collect();
    let mut grown = vec![0u32; n];
    let mut alive = vec![true; n];
    let mut heap: BinaryHeap<_> = (0..n - 1)
        .map(|i| Reverse((cost(&rects[i], &rects[i + 1]), i, 0u32, i + 1, 0u32)))
        .collect();
    let mut left = n;
    while left > max {
        let Some(Reverse((_, i, gi, j, gj))) = heap.pop() else {
            break;
        };
        if !alive[i] || !alive[j] || grown[i] != gi || grown[j] != gj {
            continue;
        }
        rects[i] = union(&rects[i], &rects[j]);
        grown[i] += 1;
        alive[j] = false;
        next[i] = next[j];
        if next[j] < n {
            prev[next[j]] = i;
        }
        left -= 1;
        let p = prev[i];
        if p < n {
            heap.push(Reverse((
                cost(&rects[p], &rects[i]),
                p,
                grown[p],
                i,
                grown[i],
            )));
        }
        let q = next[i];
        if q < n {
            heap.push(Reverse((
                cost(&rects[i], &rects[q]),
                i,
                grown[i],
                q,
                grown[q],
            )));
        }
    }
    rects
        .into_iter()
        .zip(alive)
        .filter_map(|(r, a)| a.then_some(r))
        .collect()
}

/// The Z-order (Morton) index of a point, at 16 px: close points get close
/// indices.
fn z_order(x: usize, y: usize) -> u64 {
    let spread = |v: usize| {
        let mut v = (v as u64 >> 4) & 0xffff;
        v = (v | (v << 8)) & 0x00ff_00ff;
        v = (v | (v << 4)) & 0x0f0f_0f0f;
        v = (v | (v << 2)) & 0x3333_3333;
        (v | (v << 1)) & 0x5555_5555
    };
    spread(x) | (spread(y) << 1)
}

/// Where an outline can look different between two frames.  For the same
/// style that is the symmetric difference of the two rectangles plus both
/// borders: inside both interiors the fill is unchanged, so moving or
/// resizing a large selection repaints thin strips, not its whole area.
fn outline_damage(old: Option<Outline>, new: Option<Outline>, rects: &mut Vec<Rect>) {
    match (old, new) {
        (Some(a), Some(b)) if a == b => {}
        (Some(a), Some(b))
            if a.fill == b.fill && a.border == b.border && a.thickness == b.thickness =>
        {
            rects.extend(a.rect.minus(&b.rect));
            rects.extend(b.rect.minus(&a.rect));
            rects.extend(a.edges());
            rects.extend(b.edges());
        }
        (a, b) => {
            rects.extend(a.map(|o| o.rect));
            rects.extend(b.map(|o| o.rect));
        }
    }
}

/// Where the annotations can look different between two frames: the
/// pixels the editor's changes since the old frame touched, when it still
/// knows them and the crop stayed put; else both crops whole.
fn annotation_damage(
    old: Option<Annotations>,
    new: Option<Annotations>,
    editor: Option<&Editor>,
    rects: &mut Vec<Rect>,
) {
    if old == new {
        return;
    }
    if let (Some(a), Some(b), Some(editor)) = (old, new, editor)
        && a.rect == b.rect
        && a.crop == b.crop
        && let Some(changed) = editor.damage_since(a.revision)
    {
        rects.extend(changed.into_iter().map(|r| editor::to_buffer(r, &b)));
        return;
    }
    rects.extend(old.map(|a| a.rect));
    rects.extend(new.map(|a| a.rect));
}

/// Where the guides can look different between two frames: a line that
/// moved is repainted where it was and where it is, one that stayed put in
/// the same style not at all.  Each line is one pixel row or column.
fn guide_damage(
    old: Option<Guides>,
    new: Option<Guides>,
    width: usize,
    height: usize,
    rects: &mut Vec<Rect>,
) {
    let lines = |g: Option<Guides>| g.map(|g| g.lines(width, height)).unwrap_or_default();
    let same_style = matches!((old, new), (Some(a), Some(b))
        if a.color == b.color && a.thickness == b.thickness);
    let (old_lines, new_lines) = (lines(old), lines(new));
    for (a, b) in old_lines.into_iter().zip(new_lines) {
        if !same_style || a != b {
            rects.push(a);
            rects.push(b);
        }
    }
}

/// Repaint `scene` inside `clip`: the background, then the outlines, the
/// crosshair, the guides, the size label, the toolbar and the loupe, exactly as
/// a full repaint would draw them there.  `toolbar`, `label` and `loupe` are
/// the pixmaps of those sprites.
#[hotpath::measure]
pub fn paint(
    pixels: &mut [u32],
    scene: &Scene,
    toolbar: Option<&Pixmap>,
    label: Option<&Pixmap>,
    loupe: Option<&Pixmap>,
    editor: Option<&Editor>,
    clip: Rect,
) {
    let (w, h) = (scene.width, scene.height);
    let clip = clip.intersect(&scene.screen());
    if clip.is_empty() {
        return;
    }
    fill(pixels, w, clip, scene.background);
    for outline in [scene.selection, scene.highlight].into_iter().flatten() {
        fill(pixels, w, outline.rect.intersect(&clip), outline.fill);
        for edge in outline.edges() {
            fill(pixels, w, edge.intersect(&clip), outline.border);
        }
    }
    if let Some(target) = scene.target {
        for line in target.lines(w, h) {
            fill(pixels, w, line.intersect(&clip), target.color);
        }
    }
    if let Some(guides) = scene.guides {
        for line in guides.lines(w, h) {
            fill(pixels, w, line.intersect(&clip), guides.color);
        }
    }
    if let (Some(annotations), Some(editor)) = (scene.annotations, editor) {
        editor.draw(pixels, w, h, &annotations, clip, scene.accent());
    }
    if let (Some(sprite), Some(pixmap)) = (scene.label, label) {
        render::blit_argb(pixels, w, h, pixmap, sprite.ox, sprite.oy, clip);
    }
    if let (Some(sprite), Some(pixmap)) = (scene.toolbar, toolbar) {
        render::blit_argb(pixels, w, h, pixmap, sprite.ox, sprite.oy, clip);
    }
    if let (Some(sprite), Some(pixmap)) = (scene.loupe, loupe) {
        render::blit_argb(pixels, w, h, pixmap, sprite.ox, sprite.oy, clip);
    }
}

fn fill(pixels: &mut [u32], width: usize, rect: Rect, color: u32) {
    if rect.is_empty() {
        return;
    }
    for y in rect.y0..rect.y1 {
        pixels[y * width + rect.x0..y * width + rect.x1].fill(color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 240;
    const H: usize = 160;
    const TINT: u32 = 0x8000_0000;
    const BORDER: u32 = 0xff0a_84ff;

    #[test]
    fn many_small_rects_merge_into_few_near_ones() {
        // Two rings of strips, as a growing ellipse damages over a few
        // motions between frames.
        let (w, h) = (3840usize, 2160usize);
        let mut rects = Vec::new();
        for r in [900.0f32, 906.0, 912.0] {
            for i in 0..120 {
                let t = i as f32 / 120.0 * std::f32::consts::TAU;
                let (x, y) = (1920.0 + r * t.cos(), 1080.0 + 0.9 * r * t.sin());
                let (x, y) = (x as usize, y as usize);
                rects.push(Rect::new(x - 20, y - 20, x + 20, y + 20));
            }
        }
        let merged = coalesce(rects.clone(), MAX_DAMAGE_RECTS);
        assert!(merged.len() <= MAX_DAMAGE_RECTS, "{} rects", merged.len());
        for r in &rects {
            assert!(
                merged
                    .iter()
                    .any(|m| m.x0 <= r.x0 && m.y0 <= r.y0 && m.x1 >= r.x1 && m.y1 >= r.y1),
                "{r:?} uncovered"
            );
        }
        let area: usize = merged.iter().map(Rect::area).sum();
        assert!(area < w * h / 4, "{area} of {}", w * h);
    }

    fn base() -> Scene {
        Scene {
            width: W,
            height: H,
            background: TINT,
            selection: None,
            highlight: None,
            target: None,
            guides: None,
            label: None,
            toolbar: None,
            loupe: None,
            annotations: None,
        }
    }

    fn guides(x: Option<usize>, y: Option<usize>) -> Option<Guides> {
        Some(Guides {
            x,
            y,
            thickness: 1,
            color: BORDER,
        })
    }

    fn selection(x0: usize, y0: usize, x1: usize, y1: usize) -> Option<Outline> {
        Some(Outline {
            rect: Rect::new(x0, y0, x1, y1),
            fill: 0,
            border: BORDER,
            thickness: 1,
        })
    }

    fn highlight(x0: usize, y0: usize, x1: usize, y1: usize) -> Option<Outline> {
        Some(Outline {
            rect: Rect::new(x0, y0, x1, y1),
            fill: 0x3010_2030,
            border: BORDER,
            thickness: 4,
        })
    }

    fn toolbar(ox: i32, generation: u64) -> Option<Sprite> {
        Some(Sprite {
            ox,
            oy: 120,
            width: 60,
            height: 30,
            generation,
        })
    }

    /// A translucent pixmap that differs per generation, so a stale toolbar
    /// left in the buffer shows up as wrong pixels.
    fn pixmap(generation: u64) -> Pixmap {
        let mut pixmap = Pixmap::new(60, 30).unwrap();
        for (i, px) in pixmap
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            let a = if i % 7 == 0 {
                0
            } else {
                96 + (generation as u8) * 40
            };
            let v = ((i as u64 * 13 + generation * 71) % (a as u64 + 1)) as u8;
            px.copy_from_slice(&[v, v / 2, v / 3, a]);
        }
        pixmap
    }

    /// An opaque loupe pixmap that differs per generation.
    fn loupe_pixmap(sprite: Sprite) -> Pixmap {
        let mut pixmap = Pixmap::new(sprite.width as u32, sprite.height as u32).unwrap();
        for (i, px) in pixmap
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            let v = ((i as u64 * 7 + sprite.generation * 31) % 256) as u8;
            px.copy_from_slice(&[v, 255 - v, v / 2, 255]);
        }
        pixmap
    }

    fn full(scene: &Scene) -> Vec<u32> {
        let mut pixels = vec![0xdead_beef; W * H];
        let pixmap = scene.toolbar.map(|s| pixmap(s.generation));
        let loupe = scene.loupe.map(loupe_pixmap);
        let label = scene.label.map(loupe_pixmap);
        paint(
            &mut pixels,
            scene,
            pixmap.as_ref(),
            label.as_ref(),
            loupe.as_ref(),
            None,
            scene.screen(),
        );
        pixels
    }

    fn update(pixels: &mut [u32], old: Option<&Scene>, new: &Scene) {
        let pixmap = new.toolbar.map(|s| pixmap(s.generation));
        let loupe = new.loupe.map(loupe_pixmap);
        let label = new.label.map(loupe_pixmap);
        for rect in damage(old, new) {
            paint(
                pixels,
                new,
                pixmap.as_ref(),
                label.as_ref(),
                loupe.as_ref(),
                None,
                rect,
            );
        }
    }

    fn scenes() -> Vec<Scene> {
        let clear = Scene {
            background: 0,
            ..base()
        };
        vec![
            base(),
            Scene {
                selection: selection(10, 10, 100, 80),
                ..base()
            },
            Scene {
                selection: selection(14, 8, 104, 78),
                ..base()
            },
            Scene {
                selection: selection(10, 10, 160, 120),
                toolbar: toolbar(90, 1),
                ..base()
            },
            Scene {
                selection: selection(60, 30, 61, 31),
                toolbar: toolbar(90, 2),
                ..base()
            },
            Scene {
                selection: selection(200, 150, 240, 160),
                toolbar: toolbar(-10, 2),
                ..base()
            },
            Scene {
                highlight: highlight(0, 0, 120, 100),
                toolbar: toolbar(90, 2),
                ..clear
            },
            Scene {
                highlight: highlight(100, 20, 240, 160),
                toolbar: toolbar(90, 2),
                ..clear
            },
            Scene {
                target: Some(Crosshair {
                    x: 5,
                    y: 150,
                    radius: 18,
                    thickness: 1,
                    color: BORDER,
                }),
                toolbar: toolbar(90, 3),
                ..clear
            },
            Scene {
                target: Some(Crosshair {
                    x: 230,
                    y: 3,
                    radius: 18,
                    thickness: 2,
                    color: BORDER,
                }),
                ..clear
            },
            Scene {
                selection: selection(10, 10, 100, 80),
                loupe: loupe(100, 80, 1),
                ..base()
            },
            Scene {
                selection: selection(10, 10, 110, 90),
                loupe: loupe(110, 90, 2),
                ..base()
            },
            Scene {
                toolbar: toolbar(90, 1),
                loupe: loupe(210, 140, 3),
                ..base()
            },
            Scene {
                selection: selection(10, 10, 100, 80),
                guides: guides(Some(100), Some(80)),
                toolbar: toolbar(90, 1),
                loupe: loupe(100, 80, 1),
                ..base()
            },
            Scene {
                selection: selection(10, 10, 110, 90),
                guides: guides(Some(110), Some(90)),
                toolbar: toolbar(90, 1),
                loupe: loupe(110, 90, 2),
                ..base()
            },
            Scene {
                selection: selection(10, 10, 100, 80),
                label: label(10, 86, 1),
                ..base()
            },
            Scene {
                selection: selection(14, 8, 104, 78),
                label: label(14, 84, 1),
                toolbar: toolbar(90, 1),
                ..base()
            },
            Scene {
                selection: selection(14, 8, 104, 78),
                label: label(14, 84, 2),
                loupe: loupe(30, 90, 1),
                ..base()
            },
            Scene {
                guides: guides(None, Some(30)),
                ..base()
            },
            Scene {
                guides: Some(Guides {
                    x: Some(239),
                    y: Some(159),
                    thickness: 2,
                    color: TINT,
                }),
                ..base()
            },
        ]
    }

    #[test]
    fn repainting_the_damage_matches_a_full_repaint() {
        let scenes = scenes();
        for old in &scenes {
            for new in &scenes {
                let mut pixels = full(old);
                update(&mut pixels, Some(old), new);
                assert!(
                    pixels == full(new),
                    "partial repaint differs\nold: {old:?}\nnew: {new:?}"
                );
            }
        }
    }

    #[test]
    fn a_buffer_two_frames_behind_catches_up_in_one_repaint() {
        // Double buffering: each buffer skips the frame the other one drew.
        let scenes = scenes();
        for window in scenes.windows(3) {
            let mut pixels = full(&window[0]);
            update(&mut pixels, Some(&window[0]), &window[2]);
            assert!(pixels == full(&window[2]), "{window:?}");
        }
    }

    #[test]
    fn a_fresh_buffer_is_painted_whole() {
        let scene = scenes()[3];
        assert_eq!(damage(None, &scene), vec![scene.screen()]);
    }

    #[test]
    fn an_unchanged_frame_has_no_damage() {
        for scene in scenes() {
            assert!(damage(Some(&scene), &scene).is_empty(), "{scene:?}");
        }
    }

    #[test]
    fn nudging_a_large_selection_repaints_only_its_edges() {
        let old = Scene {
            selection: selection(10, 10, 230, 150),
            toolbar: toolbar(90, 1),
            ..base()
        };
        let new = Scene {
            selection: selection(12, 11, 232, 151),
            ..old
        };
        let area: usize = damage(Some(&old), &new).iter().map(Rect::area).sum();
        assert!(area > 0);
        assert!(
            area * 10 < W * H,
            "damaged {area} of {} pixels for a 2 px move",
            W * H
        );
    }

    #[test]
    fn hovering_repaints_only_the_toolbar() {
        let old = Scene {
            toolbar: toolbar(90, 1),
            ..base()
        };
        let new = Scene {
            toolbar: toolbar(90, 2),
            ..old
        };
        assert_eq!(damage(Some(&old), &new), vec![Rect::new(90, 120, 150, 150)]);
    }

    fn loupe(ox: i32, oy: i32, generation: u64) -> Option<Sprite> {
        Some(Sprite {
            ox,
            oy,
            width: 40,
            height: 50,
            generation,
        })
    }

    #[test]
    fn moving_the_loupe_repaints_where_it_was_and_where_it_is() {
        let old = Scene {
            selection: selection(10, 10, 100, 80),
            loupe: loupe(100, 80, 1),
            ..base()
        };
        let new = Scene {
            loupe: loupe(110, 90, 2),
            ..old
        };
        let damage = damage(Some(&old), &new);
        assert!(damage.contains(&Rect::new(100, 80, 140, 130)), "{damage:?}");
        assert!(damage.contains(&Rect::new(110, 90, 150, 140)), "{damage:?}");
        assert_eq!(damage.len(), 2);
    }

    fn label(ox: i32, oy: i32, generation: u64) -> Option<Sprite> {
        Some(Sprite {
            ox,
            oy,
            width: 50,
            height: 20,
            generation,
        })
    }

    #[test]
    fn a_new_size_label_repaints_only_the_label() {
        let old = Scene {
            selection: selection(10, 10, 100, 80),
            label: label(10, 86, 1),
            ..base()
        };
        let new = Scene {
            label: label(10, 86, 2),
            ..old
        };
        assert_eq!(damage(Some(&old), &new), vec![Rect::new(10, 86, 60, 106)]);
    }

    #[test]
    fn moving_the_guides_repaints_only_the_old_and_new_lines() {
        let old = Scene {
            guides: guides(Some(40), Some(30)),
            ..base()
        };
        let new = Scene {
            guides: guides(Some(41), Some(32)),
            ..old
        };
        let mut damage = damage(Some(&old), &new);
        damage.sort_by_key(|r| (r.x0, r.y0, r.x1, r.y1));
        assert_eq!(
            damage,
            vec![
                Rect::new(0, 30, W, 31),
                Rect::new(0, 32, W, 33),
                Rect::new(40, 0, 41, H),
                Rect::new(41, 0, 42, H),
            ]
        );
    }

    #[test]
    fn a_guide_that_stays_put_is_not_repainted() {
        let old = Scene {
            guides: guides(Some(40), Some(30)),
            ..base()
        };
        let new = Scene {
            guides: guides(Some(57), Some(30)),
            ..old
        };
        let mut damage = damage(Some(&old), &new);
        damage.sort_by_key(|r| (r.x0, r.y0, r.x1, r.y1));
        assert_eq!(
            damage,
            vec![Rect::new(40, 0, 41, H), Rect::new(57, 0, 58, H)]
        );
    }

    #[test]
    fn guides_span_the_whole_output() {
        let scene = Scene {
            guides: guides(Some(40), Some(30)),
            ..base()
        };
        let pixels = full(&scene);
        assert!((0..W).all(|x| pixels[30 * W + x] == BORDER));
        assert!((0..H).all(|y| pixels[y * W + 40] == BORDER));
        assert_eq!(pixels[31 * W + 41], TINT);
    }

    #[test]
    fn guides_cross_every_output_the_pointer_lines_up_with() {
        // On the output: both lines, at the pointer's physical pixel.
        assert_eq!(
            Guides::through((10.6, 20.2), (100.0, 50.0), 2.0, 2, BORDER),
            Some(Guides {
                x: Some(21),
                y: Some(40),
                thickness: 2,
                color: BORDER,
            })
        );
        // On the monitor to the right at the same height: only the horizontal.
        assert_eq!(
            Guides::through((130.0, 20.0), (100.0, 50.0), 1.0, 1, BORDER),
            Some(Guides {
                x: None,
                y: Some(20),
                thickness: 1,
                color: BORDER,
            })
        );
        // Above the output: only the vertical.
        assert_eq!(
            Guides::through((5.0, -1.0), (100.0, 50.0), 1.0, 1, BORDER).map(|g| (g.x, g.y)),
            Some((Some(5), None))
        );
        // Diagonally off it: nothing.
        assert_eq!(
            Guides::through((100.0, 50.0), (100.0, 50.0), 1.0, 1, BORDER),
            None
        );
    }
}
