//! The annotation editor: shapes drawn over the confirmed area, in the same
//! overlay, before the capture is copied or saved.
//!
//! Shapes live in crop pixels: the selection grid (the frozen frame's
//! physical pixels), relative to the selection's top-left corner.  The same
//! [`rasterize`] draws them on screen, through [`Editor::draw`], and onto the
//! captured crop, through [`export_annotated`], so what is copied or saved is
//! what the overlay showed.

use crate::render;
use crate::scene::{Annotations, Rect};
use crate::selection::KeyModifiers;
use crate::session::SessionCommand;
use smithay_client_toolkit::seat::keyboard::Keysym;
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, Stroke, Transform};

/// The rectangle tool's stroke: opaque red (straight ARGB), 4 crop pixels.
pub const DEFAULT_COLOR: u32 = 0xffff_3b30;
pub const DEFAULT_WIDTH: u32 = 4;

/// Past this many damage entries the oldest half is dropped: a buffer that
/// last showed a revision before them is repainted whole.
const MAX_LOG: usize = 512;

/// How many buffer pixels wide the selected shape's frame is.
const FRAME_PX: usize = 2;

/// The geometry of a shape, in crop pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShapeKind {
    /// A rectangle outline with corners `(x0, y0)` and `(x1, y1)`, `x0 <= x1`
    /// and `y0 <= y1`.  The stroke is centred on its edges.
    Rect { x0: i32, y0: i32, x1: i32, y1: i32 },
}

/// One annotation: its geometry, straight-alpha ARGB color and stroke width.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shape {
    pub kind: ShapeKind,
    pub color: u32,
    pub width: u32,
}

/// `lo..hi` cut at 0, as a pixel span.
fn span(lo: i32, hi: i32) -> (usize, usize) {
    (lo.max(0) as usize, hi.max(0) as usize)
}

fn rect_of(x: (i32, i32), y: (i32, i32)) -> Rect {
    let ((x0, x1), (y0, y1)) = (span(x.0, x.1), span(y.0, y.1));
    Rect::new(x0, y0, x1, y1)
}

impl Shape {
    /// A rectangle between two corners, in any order.
    pub fn rect(a: (i32, i32), b: (i32, i32), color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Rect {
                x0: a.0.min(b.0),
                y0: a.1.min(b.1),
                x1: a.0.max(b.0),
                y1: a.1.max(b.1),
            },
            color,
            width,
        }
    }

    /// How far past its geometry the shape can paint: half its stroke, and
    /// a pixel of antialiasing.
    fn margin(&self) -> i32 {
        (self.width as i32 + 1) / 2 + 1
    }

    /// Every crop pixel the shape can touch, its stroke and antialiasing
    /// included.  Negative coordinates are cut at 0.
    pub fn bounds(&self) -> Rect {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        let m = self.margin();
        rect_of((x0 - m, x1 + m), (y0 - m, y1 + m))
    }

    /// The pixels to repaint where the shape appears or goes away: for a
    /// rectangle outline, four bands along its edges rather than its whole
    /// box, so moving a large one repaints thin strips.
    pub fn damage(&self) -> Vec<Rect> {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        let m = self.margin();
        let (left, right) = (x0 - m, x1 + m);
        let (top, bottom) = (y0 - m, y1 + m);
        vec![
            rect_of((left, right), (top, y0 + m)),
            rect_of((left, right), (y1 - m, bottom)),
            rect_of((left, x0 + m), (top, bottom)),
            rect_of((x1 - m, right), (top, bottom)),
        ]
    }

    /// Whether `point` is on the shape's stroke, within `tolerance` pixels.
    pub fn hit(&self, (x, y): (i32, i32), tolerance: i32) -> bool {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        let t = tolerance + self.width as i32 / 2;
        let within = |v: i32, lo: i32, hi: i32| v >= lo - t && v <= hi + t;
        let near = |v: i32, edge: i32| (v - edge).abs() <= t;
        (within(y, y0, y1) && (near(x, x0) || near(x, x1)))
            || (within(x, x0, x1) && (near(y, y0) || near(y, y1)))
    }

    /// The shape moved by `(dx, dy)`.
    pub fn translated(&self, dx: i32, dy: i32) -> Shape {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        Shape {
            kind: ShapeKind::Rect {
                x0: x0 + dx,
                y0: y0 + dy,
                x1: x1 + dx,
                y1: y1 + dy,
            },
            ..*self
        }
    }

    /// How far the shape can move and stay inside a `crop` of this size.
    fn clamp_delta(&self, delta: (i32, i32), crop: (u32, u32)) -> (i32, i32) {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        let axis = |d: i32, lo: i32, hi: i32, max: u32| {
            let max = max as i32;
            if hi - lo > max {
                -lo
            } else {
                d.clamp(-lo, max - hi)
            }
        };
        (axis(delta.0, x0, x1, crop.0), axis(delta.1, y0, y1, crop.1))
    }

    fn is_degenerate(&self) -> bool {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        x1 - x0 < 2 || y1 - y0 < 2
    }

    fn path(&self) -> Option<tiny_skia::Path> {
        let ShapeKind::Rect { x0, y0, x1, y1 } = self.kind;
        let (x0, y0, x1, y1) = (x0 as f32, y0 as f32, x1 as f32, y1 as f32);
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y0);
        pb.line_to(x1, y1);
        pb.line_to(x0, y1);
        pb.close();
        pb.finish()
    }
}

/// Draw `shapes` onto `pixmap` through `transform`, which maps crop pixels
/// onto it.  The on-screen and the exported image are both drawn by this.
pub fn rasterize(shapes: &[Shape], pixmap: &mut Pixmap, transform: Transform) {
    for shape in shapes {
        let Some(path) = shape.path() else {
            continue;
        };
        let [a, r, g, b] = shape.color.to_be_bytes();
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(r, g, b, a));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: shape.width as f32,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, transform, None);
    }
}

/// The commands the editor's toolbar row and keys give.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditCommand {
    /// Pick the rectangle tool (the only one so far).
    Rect,
    Undo,
    Redo,
    /// Remove the selected shape.
    Delete,
    /// Leave the editor, dropping its shapes, to adjust the area again.
    Back,
}

/// The editor command a key gives: Ctrl+Z undoes, Ctrl+Y and Ctrl+Shift+Z
/// redo, Delete and BackSpace remove the selected shape, `r` picks the
/// rectangle tool and Escape leaves.
pub fn edit_key(keysym: Keysym, modifiers: KeyModifiers) -> Option<EditCommand> {
    match keysym {
        Keysym::z | Keysym::Z if modifiers.ctrl && modifiers.shift => Some(EditCommand::Redo),
        Keysym::z | Keysym::Z if modifiers.ctrl => Some(EditCommand::Undo),
        Keysym::y | Keysym::Y if modifiers.ctrl => Some(EditCommand::Redo),
        Keysym::Delete | Keysym::BackSpace => Some(EditCommand::Delete),
        Keysym::Escape => Some(EditCommand::Back),
        Keysym::r | Keysym::R if !modifiers.ctrl => Some(EditCommand::Rect),
        _ => None,
    }
}

/// What a key does while the editor is open: an editor command, Return
/// captures with the shapes, and `None` swallows every other key.
pub fn session_key(keysym: Keysym, modifiers: KeyModifiers) -> Option<SessionCommand> {
    match edit_key(keysym, modifiers) {
        Some(command) => Some(SessionCommand::Edit(command)),
        None => (keysym == Keysym::Return).then_some(SessionCommand::Capture),
    }
}

/// `command` with the editor's shapes drawn onto it, when it captures the
/// area the editor is open on.
pub fn annotate(mut command: SessionCommand, editor: Option<&Editor>) -> SessionCommand {
    if let (SessionCommand::CaptureArea(selection, _), Some(editor)) = (&mut command, editor) {
        selection.annotations = editor.shapes().to_vec();
    }
    command
}

/// What a pointer drag in the editor is doing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Drag {
    /// Drawing the last shape, from `start`.
    Drawing { start: (i32, i32) },
    /// Moving the selected shape, which was `original` when the pointer was
    /// pressed at `start`.
    Moving { original: Shape, start: (i32, i32) },
}

/// The shapes on one confirmed area, with their undo and redo history.
#[derive(Clone, Debug)]
pub struct Editor {
    crop: (u32, u32),
    shapes: Vec<Shape>,
    undo: Vec<Vec<Shape>>,
    redo: Vec<Vec<Shape>>,
    /// What to undo to once the drag in progress ends.
    pending: Option<Vec<Shape>>,
    selected: Option<usize>,
    drag: Option<Drag>,
    /// How near the pointer must be to a stroke to grab it, in crop pixels.
    tolerance: i32,
    color: u32,
    width: u32,
    /// Bumped on every change that shows.
    revision: u64,
    /// The crop pixels each revision changed.
    log: Vec<(u64, Rect)>,
    /// Revisions up to this one are no longer in `log`.
    floor: u64,
}

impl Editor {
    /// An empty editor on a crop of `crop` pixels.  A stroke is grabbed
    /// within `tolerance` crop pixels.
    pub fn new(crop: (u32, u32), tolerance: i32) -> Self {
        Self {
            crop,
            shapes: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            pending: None,
            selected: None,
            drag: None,
            tolerance: tolerance.max(1),
            color: DEFAULT_COLOR,
            width: DEFAULT_WIDTH,
            revision: 0,
            log: Vec::new(),
            floor: 0,
        }
    }

    pub fn crop(&self) -> (u32, u32) {
        self.crop
    }

    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    #[cfg(test)]
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    #[cfg(test)]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    #[cfg(test)]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// The topmost shape whose stroke is under `point`.
    pub fn shape_at(&self, point: (i32, i32)) -> Option<usize> {
        self.shapes
            .iter()
            .rposition(|shape| shape.hit(point, self.tolerance))
    }

    fn clamp_point(&self, (x, y): (i32, i32)) -> (i32, i32) {
        (
            x.clamp(0, self.crop.0 as i32),
            y.clamp(0, self.crop.1 as i32),
        )
    }

    /// A press at `point`: grab the shape under it to move it, or else start
    /// drawing a new one there.
    pub fn press(&mut self, point: (i32, i32)) {
        if self.drag.is_some() {
            self.cancel_drag();
        }
        let point = self.clamp_point(point);
        self.pending = Some(self.shapes.clone());
        match self.shape_at(point) {
            Some(index) => {
                self.select(Some(index));
                self.drag = Some(Drag::Moving {
                    original: self.shapes[index],
                    start: point,
                });
            }
            None => {
                self.select(None);
                let shape = Shape::rect(point, point, self.color, self.width);
                self.shapes.push(shape);
                self.changed(shape.damage());
                self.drag = Some(Drag::Drawing { start: point });
            }
        }
    }

    /// The pointer moved to `point` while pressed.
    pub fn motion(&mut self, point: (i32, i32)) {
        let point = self.clamp_point(point);
        let (index, shape) = match self.drag {
            None => return,
            Some(Drag::Drawing { start }) => (
                self.shapes.len() - 1,
                Shape::rect(start, point, self.color, self.width),
            ),
            Some(Drag::Moving { original, start }) => {
                let Some(index) = self.selected else {
                    return;
                };
                let delta = (point.0 - start.0, point.1 - start.1);
                let (dx, dy) = original.clamp_delta(delta, self.crop);
                (index, original.translated(dx, dy))
            }
        };
        let old = std::mem::replace(&mut self.shapes[index], shape);
        if old != shape {
            self.changed(old.damage().into_iter().chain(shape.damage()));
        }
    }

    /// The press ended at `point`.  A shape too small to see is dropped; a
    /// shape that did not move leaves no step to undo.
    pub fn release(&mut self, point: (i32, i32)) {
        self.motion(point);
        let (Some(drag), Some(before)) = (self.drag.take(), self.pending.take()) else {
            return;
        };
        let keep = match drag {
            Drag::Drawing { .. } => match self.shapes.last() {
                Some(shape) if shape.is_degenerate() => {
                    let shape = *shape;
                    self.shapes.pop();
                    self.changed(shape.damage());
                    false
                }
                _ => true,
            },
            Drag::Moving { .. } => before != self.shapes,
        };
        if keep {
            self.undo.push(before);
            self.redo.clear();
        }
    }

    /// Drop the drag in progress, as if it had not started.
    pub fn cancel_drag(&mut self) {
        self.drag = None;
        if let Some(before) = self.pending.take() {
            self.replace(before);
        }
    }

    /// Carry out a command.  `true` when it changed anything.
    pub fn apply(&mut self, command: EditCommand) -> bool {
        match command {
            EditCommand::Undo => self.undo(),
            EditCommand::Redo => self.redo(),
            EditCommand::Delete => self.delete_selected(),
            EditCommand::Rect | EditCommand::Back => false,
        }
    }

    pub fn undo(&mut self) -> bool {
        self.cancel_drag();
        let Some(shapes) = self.undo.pop() else {
            return false;
        };
        let current = self.replace(shapes);
        self.redo.push(current);
        true
    }

    pub fn redo(&mut self) -> bool {
        self.cancel_drag();
        let Some(shapes) = self.redo.pop() else {
            return false;
        };
        let current = self.replace(shapes);
        self.undo.push(current);
        true
    }

    pub fn delete_selected(&mut self) -> bool {
        self.cancel_drag();
        let Some(index) = self.selected else {
            return false;
        };
        let mut shapes = self.shapes.clone();
        shapes.remove(index);
        let current = self.replace(shapes);
        self.undo.push(current);
        self.redo.clear();
        true
    }

    /// Show `shapes` in place of the current ones, which it returns, with
    /// nothing selected.
    fn replace(&mut self, shapes: Vec<Shape>) -> Vec<Shape> {
        self.select(None);
        let old = std::mem::replace(&mut self.shapes, shapes);
        let len = old.len().max(self.shapes.len());
        let mut rects = Vec::new();
        for i in 0..len {
            let (a, b) = (old.get(i), self.shapes.get(i));
            if a != b {
                rects.extend(a.into_iter().chain(b).flat_map(Shape::damage));
            }
        }
        self.changed(rects);
        old
    }

    fn select(&mut self, index: Option<usize>) {
        if self.selected == index {
            return;
        }
        let frames = [self.selected, index]
            .into_iter()
            .flatten()
            .filter_map(|i| self.shapes.get(i))
            .flat_map(Shape::damage)
            .collect::<Vec<_>>();
        self.selected = index;
        self.changed(frames);
    }

    /// The crop pixels changed since `revision`, or `None` when that is too
    /// far back to tell: repaint everything then.
    pub fn damage_since(&self, revision: u64) -> Option<Vec<Rect>> {
        if revision < self.floor {
            return None;
        }
        let start = self.log.partition_point(|&(r, _)| r <= revision);
        let mut rects: Vec<Rect> = Vec::new();
        for &(_, rect) in &self.log[start..] {
            if !rect.is_empty() && !rects.contains(&rect) {
                rects.push(rect);
            }
        }
        Some(rects)
    }

    /// Draw the shapes and the selected shape's frame into the `width` ×
    /// `height` premultiplied ARGB `pixels`, inside `clip`, where
    /// `annotations` puts the crop.
    #[hotpath::measure(label = "editor_draw")]
    pub fn draw(
        &self,
        pixels: &mut [u32],
        width: usize,
        height: usize,
        annotations: &Annotations,
        clip: Rect,
        accent: u32,
    ) {
        let region = clip
            .intersect(&annotations.rect)
            .intersect(&Rect::new(0, 0, width, height));
        if region.is_empty() {
            return;
        }
        let shown: Vec<Shape> = self
            .shapes
            .iter()
            .filter(|s| {
                !to_buffer(s.bounds(), annotations)
                    .intersect(&region)
                    .is_empty()
            })
            .copied()
            .collect();
        if !shown.is_empty()
            && let Some(mut pixmap) = Pixmap::new(
                (region.x1 - region.x0) as u32,
                (region.y1 - region.y0) as u32,
            )
        {
            let (sx, sy) = scale_of(annotations);
            let transform = Transform::from_translate(
                annotations.rect.x0 as f32 - region.x0 as f32,
                annotations.rect.y0 as f32 - region.y0 as f32,
            )
            .pre_scale(sx, sy);
            rasterize(&shown, &mut pixmap, transform);
            render::blit_argb(
                pixels,
                width,
                height,
                &pixmap,
                region.x0 as i32,
                region.y0 as i32,
                region,
            );
        }
        if let Some(shape) = self.selected.and_then(|i| self.shapes.get(i)) {
            let frame = to_buffer(shape.bounds(), annotations);
            let Rect { x0, y0, x1, y1 } = frame;
            let t = FRAME_PX;
            for edge in [
                Rect::new(x0, y0, x1, (y0 + t).min(y1)),
                Rect::new(x0, y1.saturating_sub(t).max(y0), x1, y1),
                Rect::new(x0, y0, (x0 + t).min(x1), y1),
                Rect::new(x1.saturating_sub(t).max(x0), y0, x1, y1),
            ] {
                let edge = edge.intersect(&region);
                if edge.is_empty() {
                    continue;
                }
                for y in edge.y0..edge.y1 {
                    pixels[y * width + edge.x0..y * width + edge.x1].fill(accent);
                }
            }
        }
    }

    fn changed(&mut self, rects: impl IntoIterator<Item = Rect>) {
        self.revision += 1;
        let revision = self.revision;
        self.log
            .extend(rects.into_iter().map(|rect| (revision, rect)));
        if self.log.len() > MAX_LOG {
            let drop = self.log.len() / 2;
            self.floor = self.log[drop - 1].0;
            self.log.drain(..drop);
        }
    }
}

/// Buffer pixels per crop pixel on each axis.
fn scale_of(annotations: &Annotations) -> (f32, f32) {
    let Rect { x0, y0, x1, y1 } = annotations.rect;
    let (cw, ch) = annotations.crop;
    (
        (x1 - x0) as f32 / cw.max(1) as f32,
        (y1 - y0) as f32 / ch.max(1) as f32,
    )
}

/// Crop pixels `rect` in the buffer pixels `annotations` maps the crop to,
/// grown by one pixel for antialiasing and kept on the crop.
pub fn to_buffer(rect: Rect, annotations: &Annotations) -> Rect {
    let a = annotations.rect;
    let (cw, ch) = (
        annotations.crop.0.max(1) as usize,
        annotations.crop.1.max(1) as usize,
    );
    let (bw, bh) = (a.x1 - a.x0, a.y1 - a.y0);
    let floor = |v: usize, b: usize, c: usize| v * b / c;
    let ceil = |v: usize, b: usize, c: usize| (v * b).div_ceil(c);
    Rect::new(
        (a.x0 + floor(rect.x0, bw, cw)).saturating_sub(1),
        (a.y0 + floor(rect.y0, bh, ch)).saturating_sub(1),
        a.x0 + ceil(rect.x1, bw, cw) + 1,
        a.y0 + ceil(rect.y1, bh, ch) + 1,
    )
    .intersect(&a)
}

/// Draw `shapes` onto the captured crop `image`, `scale` image pixels per
/// crop pixel on each axis, exactly as the overlay composited them.
#[hotpath::measure]
pub fn export_annotated(image: &mut image::RgbaImage, shapes: &[Shape], scale: (f32, f32)) {
    if shapes.is_empty() {
        return;
    }
    let (w, h) = image.dimensions();
    let Some(mut layer) = Pixmap::new(w, h) else {
        return;
    };
    rasterize(shapes, &mut layer, Transform::from_scale(scale.0, scale.1));
    let out = image.as_mut();
    for (i, &[r, g, b, a]) in layer.data().as_chunks::<4>().0.iter().enumerate() {
        if a == 0 {
            continue;
        }
        let o = &mut out[i * 4..i * 4 + 4];
        let over = u32::from_be_bytes([a, r, g, b]);
        let [_, r, g, b] = render::blend_over(over, [o[0], o[1], o[2]]).to_be_bytes();
        o.copy_from_slice(&[r, g, b, 255]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render;
    use crate::scene::{self, Outline, Scene};

    const RED: u32 = DEFAULT_COLOR;

    fn editor() -> Editor {
        Editor::new((400, 300), 6)
    }

    /// Draw a rectangle from `a` to `b`.
    fn draw(editor: &mut Editor, a: (i32, i32), b: (i32, i32)) {
        editor.press(a);
        editor.motion(((a.0 + b.0) / 2, (a.1 + b.1) / 2));
        editor.release(b);
    }

    #[test]
    fn a_rect_is_normalized_and_bounds_cover_its_stroke() {
        let shape = Shape::rect((50, 40), (10, 20), RED, 4);
        assert_eq!(
            shape.kind,
            ShapeKind::Rect {
                x0: 10,
                y0: 20,
                x1: 50,
                y1: 40
            }
        );
        // Half the 4 px stroke plus a pixel of antialiasing each way.
        assert_eq!(shape.bounds(), Rect::new(7, 17, 53, 43));
        let at_edge = Shape::rect((0, 0), (5, 5), RED, 4);
        assert_eq!(at_edge.bounds(), Rect::new(0, 0, 8, 8));
    }

    #[test]
    fn rect_damage_is_its_edge_bands_inside_its_bounds() {
        let shape = Shape::rect((10, 20), (110, 220), RED, 4);
        let bounds = shape.bounds();
        let damage = shape.damage();
        assert_eq!(damage.len(), 4);
        for rect in &damage {
            assert_eq!(rect.intersect(&bounds), *rect);
        }
        let area: usize = damage.iter().map(Rect::area).sum();
        assert!(area < bounds.area() / 4, "{area} of {}", bounds.area());
        // Every pixel the stroke paints lies in a band.
        let mut pixmap = Pixmap::new(200, 300).unwrap();
        rasterize(&[shape], &mut pixmap, Transform::identity());
        for (i, px) in pixmap.pixels().iter().enumerate() {
            if px.alpha() > 0 {
                let (x, y) = (i % 200, i / 200);
                assert!(
                    damage
                        .iter()
                        .any(|r| (r.x0..r.x1).contains(&x) && (r.y0..r.y1).contains(&y)),
                    "({x}, {y}) is painted outside the damage"
                );
            }
        }
    }

    #[test]
    fn a_click_hits_the_stroke_not_the_inside() {
        let shape = Shape::rect((10, 10), (110, 90), RED, 4);
        assert!(shape.hit((10, 50), 6));
        assert!(shape.hit((60, 95), 6));
        assert!(shape.hit((115, 10), 6));
        assert!(!shape.hit((60, 50), 6));
        assert!(!shape.hit((130, 50), 6));
    }

    #[test]
    fn the_topmost_shape_under_the_pointer_is_picked() {
        let mut editor = editor();
        draw(&mut editor, (10, 10), (100, 100));
        draw(&mut editor, (200, 200), (10, 10));
        assert_eq!(editor.shape_at((10, 50)), Some(1));
        assert_eq!(editor.shape_at((100, 50)), Some(0));
        assert_eq!(editor.shape_at((50, 50)), None);
    }

    #[test]
    fn drawing_adds_a_shape_and_undo_redo_walk_the_history() {
        let mut editor = editor();
        assert!(!editor.can_undo());
        draw(&mut editor, (10, 10), (100, 80));
        draw(&mut editor, (150, 150), (250, 200));
        assert_eq!(editor.shapes().len(), 2);
        assert!(editor.undo());
        assert_eq!(editor.shapes(), &[Shape::rect((10, 10), (100, 80), RED, 4)]);
        assert!(editor.undo());
        assert!(editor.shapes().is_empty());
        assert!(!editor.undo());
        assert!(editor.redo());
        assert!(editor.redo());
        assert_eq!(editor.shapes().len(), 2);
        assert!(!editor.redo());
        // A new step forgets what could be redone.
        editor.undo();
        draw(&mut editor, (300, 10), (390, 90));
        assert!(!editor.can_redo());
        assert_eq!(
            editor.shapes()[1],
            Shape::rect((300, 10), (390, 90), RED, 4)
        );
    }

    #[test]
    fn a_click_without_a_drag_draws_nothing_and_leaves_no_step() {
        let mut editor = editor();
        editor.press((50, 50));
        editor.release((51, 50));
        assert!(editor.shapes().is_empty());
        assert!(!editor.can_undo());
    }

    #[test]
    fn a_shape_is_selected_moved_and_deleted() {
        let mut editor = editor();
        draw(&mut editor, (10, 10), (100, 80));
        editor.press((10, 40));
        assert_eq!(editor.selected(), Some(0));
        editor.motion((30, 50));
        editor.release((40, 60));
        assert_eq!(
            editor.shapes()[0],
            Shape::rect((40, 30), (130, 100), RED, 4)
        );
        // The move stays inside the crop.
        editor.press((40, 50));
        editor.release((1000, 1000));
        assert_eq!(
            editor.shapes()[0],
            Shape::rect((310, 230), (400, 300), RED, 4)
        );
        assert!(editor.undo());
        assert!(editor.undo());
        assert_eq!(editor.shapes()[0], Shape::rect((10, 10), (100, 80), RED, 4));
        assert!(editor.redo());
        // Delete removes the selected shape, and undo brings it back.
        editor.press((40, 50));
        editor.release((40, 50));
        assert!(editor.apply(EditCommand::Delete));
        assert!(editor.shapes().is_empty());
        assert_eq!(editor.selected(), None);
        assert!(!editor.apply(EditCommand::Delete));
        assert!(editor.apply(EditCommand::Undo));
        assert_eq!(editor.shapes().len(), 1);
    }

    #[test]
    fn grabbing_a_shape_without_moving_it_leaves_no_step() {
        let mut editor = editor();
        draw(&mut editor, (10, 10), (100, 80));
        editor.press((10, 40));
        editor.release((10, 40));
        editor.undo();
        assert!(editor.shapes().is_empty());
    }

    #[test]
    fn a_cancelled_drag_puts_everything_back() {
        let mut editor = editor();
        draw(&mut editor, (10, 10), (100, 80));
        editor.press((200, 200));
        editor.motion((300, 280));
        editor.cancel_drag();
        assert_eq!(editor.shapes().len(), 1);
        editor.press((10, 40));
        editor.motion((50, 50));
        editor.cancel_drag();
        assert_eq!(editor.shapes()[0], Shape::rect((10, 10), (100, 80), RED, 4));
        editor.undo();
        assert!(editor.shapes().is_empty());
    }

    #[test]
    fn keys_map_to_edit_commands() {
        let none = KeyModifiers::default();
        let ctrl = KeyModifiers { ctrl: true, ..none };
        let ctrl_shift = KeyModifiers {
            shift: true,
            ..ctrl
        };
        assert_eq!(edit_key(Keysym::z, ctrl), Some(EditCommand::Undo));
        assert_eq!(edit_key(Keysym::y, ctrl), Some(EditCommand::Redo));
        assert_eq!(edit_key(Keysym::Z, ctrl_shift), Some(EditCommand::Redo));
        assert_eq!(edit_key(Keysym::z, ctrl_shift), Some(EditCommand::Redo));
        assert_eq!(edit_key(Keysym::Delete, none), Some(EditCommand::Delete));
        assert_eq!(edit_key(Keysym::BackSpace, none), Some(EditCommand::Delete));
        assert_eq!(edit_key(Keysym::Escape, none), Some(EditCommand::Back));
        assert_eq!(edit_key(Keysym::r, none), Some(EditCommand::Rect));
        assert_eq!(edit_key(Keysym::z, none), None);
    }

    #[test]
    fn each_change_damages_the_shapes_it_touched() {
        let mut editor = editor();
        let start = editor.revision();
        draw(&mut editor, (10, 10), (100, 80));
        let first = Shape::rect((10, 10), (100, 80), RED, 4);
        let damage = editor.damage_since(start).unwrap();
        for band in first.damage() {
            assert!(damage.contains(&band));
        }
        let drawn = editor.revision();
        assert!(drawn > start);
        assert_eq!(editor.damage_since(drawn), Some(Vec::new()));

        // Moving damages where the shape was and where it is.
        editor.press((10, 40));
        let grabbed = editor.revision();
        editor.motion((20, 40));
        let moved = Shape::rect((20, 10), (110, 80), RED, 4);
        let damage = editor.damage_since(grabbed).unwrap();
        for band in first.damage().into_iter().chain(moved.damage()) {
            assert!(damage.contains(&band), "{band:?} missing");
        }
        editor.release((20, 40));

        // Undo damages what it took back.
        let before = editor.revision();
        editor.undo();
        let damage = editor.damage_since(before).unwrap();
        for band in moved.damage() {
            assert!(damage.contains(&band));
        }
        // Nothing else draws outside the shapes' bounds.
        let union = moved.bounds();
        let all = first.bounds();
        for rect in damage {
            assert!(
                rect.intersect(&union) == rect || rect.intersect(&all) == rect,
                "{rect:?}"
            );
        }
    }

    #[test]
    fn a_revision_too_far_back_asks_for_a_full_repaint() {
        let mut editor = editor();
        let start = editor.revision();
        for i in 0..200 {
            editor.press((10, 10));
            editor.motion((20 + i % 50, 20 + i % 40));
            editor.cancel_drag();
        }
        assert_eq!(editor.damage_since(start), None);
        assert!(editor.damage_since(editor.revision()).is_some());
    }

    #[test]
    fn crop_damage_maps_onto_the_buffer() {
        // A 400×300 crop shown at half size from (100, 50).
        let annotations = Annotations {
            rect: Rect::new(100, 50, 300, 200),
            crop: (400, 300),
            revision: 0,
        };
        assert_eq!(
            to_buffer(Rect::new(10, 20, 30, 41), &annotations),
            Rect::new(104, 59, 116, 72)
        );
        // Kept on the crop.
        assert_eq!(
            to_buffer(Rect::new(0, 0, 400, 300), &annotations),
            annotations.rect
        );
    }

    /// The frozen screen, a gradient, and a 60×40 crop of it at (20, 30).
    fn frozen() -> image::RgbaImage {
        image::RgbaImage::from_fn(120, 90, |x, y| {
            image::Rgba([(x * 2) as u8, (y * 2) as u8, 90, 255])
        })
    }

    #[test]
    fn exported_pixels_equal_the_pixels_on_screen() {
        let shapes = [
            Shape::rect((5, 5), (40, 30), RED, 4),
            Shape::rect((20, 10), (58, 38), 0x8020_c0ff, 3),
            Shape::rect((-10, 12), (30, 50), 0xff00_ff00, 2),
        ];
        let mut editor = Editor::new((60, 40), 6);
        editor.shapes.extend(shapes);
        let crop_rect = Rect::new(20, 30, 80, 70);
        let annotations = Annotations {
            rect: crop_rect,
            crop: (60, 40),
            revision: editor.revision(),
        };
        let scene = Scene {
            width: 120,
            height: 90,
            background: 0x8000_0000,
            selection: Some(Outline {
                rect: crop_rect,
                fill: 0,
                border: 0,
                thickness: 1,
            }),
            highlight: None,
            target: None,
            guides: None,
            label: None,
            toolbar: None,
            loupe: None,
            annotations: Some(annotations),
        };
        // On screen: the overlay painted in pieces, as damage would, then
        // composited over the frozen screen.
        let mut overlay = vec![0u32; 120 * 90];
        for clip in [
            Rect::new(0, 0, 120, 45),
            Rect::new(0, 45, 50, 90),
            Rect::new(50, 45, 120, 90),
        ] {
            scene::paint(&mut overlay, &scene, None, None, None, Some(&editor), clip);
        }
        let frame = frozen();
        let mut exported = image::imageops::crop_imm(&frame, 20, 30, 60, 40).to_image();
        export_annotated(&mut exported, editor.shapes(), (1.0, 1.0));
        let mut differs = 0;
        for y in 0..40 {
            for x in 0..60 {
                let under = frame.get_pixel(20 + x, 30 + y).0;
                let over = overlay[(30 + y as usize) * 120 + 20 + x as usize];
                let [_, r, g, b] =
                    render::blend_over(over, [under[0], under[1], under[2]]).to_be_bytes();
                if exported.get_pixel(x, y).0 != [r, g, b, 255] {
                    differs += 1;
                }
            }
        }
        assert_eq!(differs, 0);
        // And the shapes did draw.
        assert_ne!(
            exported,
            image::imageops::crop_imm(&frame, 20, 30, 60, 40).to_image()
        );
    }

    #[test]
    fn export_scales_shapes_onto_a_larger_image() {
        let shape = Shape::rect((10, 10), (30, 20), 0xff00_00ff, 2);
        let mut image = image::RgbaImage::from_pixel(80, 60, image::Rgba([0, 0, 0, 255]));
        export_annotated(&mut image, &[shape], (2.0, 2.0));
        assert_eq!(image.get_pixel(20, 30).0, [0, 0, 255, 255]);
        assert_eq!(image.get_pixel(40, 30).0, [0, 0, 0, 255]);
        assert_eq!(image.get_pixel(60, 30).0, [0, 0, 255, 255]);
    }

    #[test]
    fn editor_keys_become_session_commands_and_the_rest_are_swallowed() {
        let ctrl = KeyModifiers {
            ctrl: true,
            ..KeyModifiers::default()
        };
        let none = KeyModifiers::default();
        assert_eq!(
            session_key(Keysym::z, ctrl),
            Some(SessionCommand::Edit(EditCommand::Undo))
        );
        assert_eq!(
            session_key(Keysym::Escape, none),
            Some(SessionCommand::Edit(EditCommand::Back))
        );
        assert_eq!(
            session_key(Keysym::Return, none),
            Some(SessionCommand::Capture)
        );
        assert_eq!(session_key(Keysym::space, none), None);
        assert_eq!(session_key(Keysym::e, none), None);
    }

    #[test]
    fn an_area_capture_takes_the_editors_shapes() {
        use crate::session::{AreaSelection, GraphicalPreferences};
        let mut editor = editor();
        draw(&mut editor, (10, 10), (60, 40));
        let area = SessionCommand::CaptureArea(
            AreaSelection {
                rect: (0, 0, 400, 300),
                surface_size: (800, 600),
                output_name: None,
                annotations: Vec::new(),
            },
            GraphicalPreferences::default(),
        );
        match annotate(area.clone(), Some(&editor)) {
            SessionCommand::CaptureArea(selection, _) => {
                assert_eq!(selection.annotations, editor.shapes());
            }
            other => panic!("not an area capture: {other:?}"),
        }
        assert_eq!(annotate(area.clone(), None), area);
        assert_eq!(
            annotate(SessionCommand::Cancel, Some(&editor)),
            SessionCommand::Cancel
        );
    }
}
