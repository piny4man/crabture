//! The annotation editor: shapes drawn over the confirmed area, in the same
//! overlay, before the capture is copied or saved.
//!
//! Shapes live in crop pixels: the selection grid (the frozen frame's
//! physical pixels), relative to the selection's top-left corner.  The same
//! [`rasterize`] draws them on screen, through [`Editor::draw`], and onto the
//! captured crop, through [`export_annotated`], so what is copied or saved is
//! what the overlay showed.

use crate::appearance::ColorSet;
use crate::lettering;
use crate::redact;
pub use crate::redact::Backdrop;
use crate::render;
use crate::scene::{Annotations, Rect};
use crate::selection::KeyModifiers;
use crate::session::SessionCommand;
use smithay_client_toolkit::seat::keyboard::Keysym;
use std::cell::RefCell;
use std::ops::RangeInclusive;
use tiny_skia::{
    Color, FillRule, FilterQuality, LineCap, LineJoin, Mask, Paint, PathBuilder, Pattern, Pixmap,
    SpreadMode, Stroke, Transform,
};

/// The stroke a new editor starts with: opaque red (straight ARGB), 4 crop
/// pixels.
pub const DEFAULT_COLOR: u32 = 0xffff_3b30;
pub const DEFAULT_WIDTH: u32 = 4;

/// The stroke widths the mouse wheel and `[` / `]` move between.
pub const MIN_WIDTH: u32 = 1;
pub const MAX_WIDTH: u32 = 32;

/// The widths `w` cycles through.
pub const WIDTHS: [u32; 6] = [2, 4, 6, 8, 12, 16];

/// The colours after the theme's accent: red, yellow, green, blue, white
/// and black.  Also the palette when there is no appearance.
const FIXED_COLORS: [u32; 6] = [
    DEFAULT_COLOR,
    0xffff_cc00,
    0xff34_c759,
    0xff0a_84ff,
    0xffff_ffff,
    0xff00_0000,
];

/// The marker's opacity: a highlighter over text, not a bar across it.
const MARKER_ALPHA: u32 = 0x66;

/// Past this many damage entries the oldest half is dropped: a buffer that
/// last showed a revision before them is repainted whole.
const MAX_LOG: usize = 512;

/// How many buffer pixels wide the selected shape's frame is.
const FRAME_PX: usize = 2;

/// The longest side of one damage box along a stroke, in crop pixels: a
/// long diagonal stroke repaints a chain of small boxes, not its whole box.
const CHUNK: i32 = 24;

/// The most damage boxes one shape's stroke is split into: the overlay
/// repaints the whole screen past a few dozen boxes a frame, and a moved or
/// resized shape damages both where it was and where it is.
const MAX_DAMAGE_PIECES: usize = 32;

/// How strong the pixelate and blur boxes are, in crop pixels: the side of
/// one pixelate block and the radius of each of the blur's box passes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Strengths {
    pub pixelate: u32,
    pub blur: u32,
}

impl Default for Strengths {
    fn default() -> Self {
        Self {
            pixelate: 12,
            blur: 8,
        }
    }
}

impl Strengths {
    /// The strengths `style` can take; a spotlight has none.
    pub fn range(style: Redaction) -> RangeInclusive<u32> {
        match style {
            Redaction::Pixelate => 2..=48,
            Redaction::Blur => 1..=32,
            Redaction::Spotlight => 0..=0,
        }
    }

    /// The strength `style` is drawn at.
    pub fn get(self, style: Redaction) -> u32 {
        match style {
            Redaction::Pixelate => self.pixelate,
            Redaction::Blur => self.blur,
            Redaction::Spotlight => 0,
        }
    }

    /// `style` drawn at `strength`, kept within its range.
    pub fn set(&mut self, style: Redaction, strength: u32) {
        let range = Self::range(style);
        let strength = strength.clamp(*range.start(), *range.end());
        match style {
            Redaction::Pixelate => self.pixelate = strength,
            Redaction::Blur => self.blur = strength,
            Redaction::Spotlight => {}
        }
    }
}

/// How dark a spotlight makes everything outside its boxes: the alpha of
/// the black laid over it.
const SPOTLIGHT_DIM: u8 = 0x99;

/// Damage that repaints the whole crop, whatever its size: a spotlight
/// changes everything outside it.
const EVERYWHERE: Rect = Rect {
    x0: 0,
    y0: 0,
    x1: 1 << 20,
    y1: 1 << 20,
};

/// What a press in the editor draws.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tool {
    Arrow,
    Line,
    #[default]
    Rect,
    Ellipse,
    Pen,
    /// A wide translucent freehand stroke.
    Marker,
    /// A box of large blocks in place of what is under it.
    Pixelate,
    /// A box of what is under it, blurred.
    Blur,
    /// Boxes kept as they are, everything else dimmed.
    Spotlight,
    /// Lines of text, typed where the click was.
    Text,
    /// A numbered circle; each one the next number.
    Step,
}

impl Tool {
    pub const ALL: [Tool; 11] = [
        Tool::Arrow,
        Tool::Line,
        Tool::Rect,
        Tool::Ellipse,
        Tool::Pen,
        Tool::Marker,
        Tool::Text,
        Tool::Step,
        Tool::Pixelate,
        Tool::Blur,
        Tool::Spotlight,
    ];

    /// The key that picks it, a letter of its label: the first, but for
    /// the pixelate box, whose `p` the pen has.
    #[cfg(test)]
    pub fn key(self) -> char {
        match self {
            Tool::Pixelate => 'x',
            _ => self
                .label()
                .chars()
                .next()
                .unwrap_or(' ')
                .to_ascii_lowercase(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::Arrow => "Arrow",
            Tool::Line => "Line",
            Tool::Rect => "Rect",
            Tool::Ellipse => "Ellipse",
            Tool::Pen => "Pen",
            Tool::Marker => "Marker",
            Tool::Pixelate => "Pixelate",
            Tool::Blur => "Blur",
            Tool::Spotlight => "Spotlight",
            Tool::Text => "Text",
            Tool::Step => "Number",
        }
    }
}

/// What the next shape is drawn with.  Changing it leaves the drawn shapes
/// alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tools {
    pub tool: Tool,
    /// Rectangles and ellipses are filled rather than outlined.
    pub fill: bool,
    /// Straight-alpha ARGB.
    pub color: u32,
    /// The stroke width, in crop pixels.
    pub width: u32,
    /// What the next pixelate and blur boxes are drawn at.
    pub strengths: Strengths,
    /// Which of the pixelate and blur strengths the toolbar's slider sets,
    /// if any: the selected box's, else the current tool's.  Only
    /// [`Editor::tools`] fills it in.
    pub redaction: Option<Redaction>,
    /// The colours the swatch popover offers, while it is open.  Only
    /// [`Editor::tools`] fills it in.
    pub swatches: Option<Swatches>,
}

/// How many of the colours used last the editor keeps.
pub const RECENT_COLORS: usize = 5;

/// The most theme colours the swatch popover shows.
const MAX_THEME_COLORS: usize = 8;

/// The colours the swatch popover offers: the theme's, then those used
/// last, newest first.  Fixed arrays keep [`Tools`] `Copy`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Swatches {
    theme: [u32; MAX_THEME_COLORS],
    theme_len: usize,
    recent: [u32; RECENT_COLORS],
    recent_len: usize,
}

impl Swatches {
    pub fn new(theme: &[u32], recent: &[u32]) -> Self {
        let mut swatches = Self::default();
        for &color in theme.iter().take(MAX_THEME_COLORS) {
            swatches.theme[swatches.theme_len] = color;
            swatches.theme_len += 1;
        }
        for &color in recent.iter().take(RECENT_COLORS) {
            swatches.recent[swatches.recent_len] = color;
            swatches.recent_len += 1;
        }
        swatches
    }

    pub fn theme(&self) -> &[u32] {
        &self.theme[..self.theme_len]
    }

    pub fn recent(&self) -> &[u32] {
        &self.recent[..self.recent_len]
    }
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            tool: Tool::default(),
            fill: false,
            color: DEFAULT_COLOR,
            width: DEFAULT_WIDTH,
            strengths: Strengths::default(),
            redaction: None,
            swatches: None,
        }
    }
}

/// The colours `c` cycles through: the theme's accent, then fixed red,
/// yellow, green, blue, white and black, each once.
pub fn palette(colors: &ColorSet) -> Vec<u32> {
    let (r, g, b, _) = colors.accent;
    let mut palette = vec![u32::from_be_bytes([255, r, g, b])];
    for color in FIXED_COLORS {
        if !palette.contains(&color) {
            palette.push(color);
        }
    }
    palette
}

/// The geometry of a shape, in crop pixels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShapeKind {
    /// A rectangle with corners `(x0, y0)` and `(x1, y1)`, `x0 <= x1` and
    /// `y0 <= y1`.  An outline's stroke is centred on its edges.
    Rect {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        fill: bool,
    },
    /// The ellipse inscribed in a rectangle, ordered as for `Rect`.
    Ellipse {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        fill: bool,
    },
    Line {
        a: (i32, i32),
        b: (i32, i32),
    },
    /// A line from `a` with a head at `b`.
    Arrow {
        a: (i32, i32),
        b: (i32, i32),
    },
    /// A freehand stroke through `points`.
    Pen {
        points: Vec<(i32, i32)>,
    },
    /// A freehand stroke, drawn as the marker does.
    Marker {
        points: Vec<(i32, i32)>,
    },
    /// A box, ordered as for `Rect`, that redacts or spotlights what is
    /// under it.
    Redact {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        style: Redaction,
        /// The pixelate block or blur radius, in crop pixels; 0 for a
        /// spotlight.
        strength: u32,
    },
    /// Lines of `text`, one per `\n`, from the top left corner `at`; its
    /// stroke width sets the size, through [`text_px`].
    Text {
        at: (i32, i32),
        text: String,
    },
    /// A circle centred on `at`, [`step_radius`] across for its width,
    /// with its number in it: one more than the steps before it.
    Step {
        at: (i32, i32),
    },
}

/// The line height text of stroke `width` is written at, in crop pixels.
pub fn text_px(width: u32) -> f32 {
    12.0 + 3.0 * width as f32
}

/// The radius of a step of stroke `width`, in crop pixels.
pub fn step_radius(width: u32) -> i32 {
    10 + 2 * width as i32
}

/// The number each shape shows: the steps count up from 1, in order; every
/// other shape has none.
pub fn step_numbers(shapes: &[Shape]) -> Vec<Option<u32>> {
    let mut n = 0;
    shapes
        .iter()
        .map(|shape| {
            matches!(shape.kind, ShapeKind::Step { .. }).then(|| {
                n += 1;
                n
            })
        })
        .collect()
}

/// What a [`ShapeKind::Redact`] box does to the pixels under it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Redaction {
    /// Puts blocks of their mean colour in their place.
    Pixelate,
    /// Puts them blurred in their place.
    Blur,
    /// Keeps them, and dims everything outside every spotlight.
    Spotlight,
}

/// One annotation: its geometry, straight-alpha ARGB color and stroke width.
#[derive(Clone, Debug, Eq, PartialEq)]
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

/// The box between two corners, in any order.
fn ordered(a: (i32, i32), b: (i32, i32)) -> (i32, i32, i32, i32) {
    (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
}

/// The smallest box holding `points`, as `(x0, y0, x1, y1)`.
fn extent_of(points: &[(i32, i32)]) -> (i32, i32, i32, i32) {
    points.iter().fold(
        (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
        |(x0, y0, x1, y1), &(x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
    )
}

/// Boxes, each `m` past what it holds, that cover a stroke through
/// `points` whose paint stays within `m` of its line: a chain of boxes no
/// side of which is much over [`CHUNK`], or over what keeps the chain to
/// [`MAX_DAMAGE_PIECES`] boxes on a long stroke.
fn polyline_damage(points: &[(i32, i32)], m: i32) -> Vec<Rect> {
    let Some(&first) = points.first() else {
        return Vec::new();
    };
    // A box closes once a step would take it past `chunk`, so it holds
    // at least half a chunk of the stroke: twice the length over the
    // pieces keeps their count within the limit.
    let length: u64 = points
        .windows(2)
        .map(|s| {
            u64::from(
                (s[1].0 - s[0].0)
                    .unsigned_abs()
                    .max((s[1].1 - s[0].1).unsigned_abs()),
            )
        })
        .sum();
    let chunk = (CHUNK as u64).max((2 * length).div_ceil(MAX_DAMAGE_PIECES as u64 - 1)) as i32;
    let grown =
        |(x0, y0, x1, y1): (i32, i32, i32, i32)| rect_of((x0 - m, x1 + m), (y0 - m, y1 + m));
    let mut rects = Vec::new();
    let mut ext = (first.0, first.1, first.0, first.1);
    let mut last = first;
    for &p in &points[1..] {
        // Pieces no longer than CHUNK, so each fits in a box.
        let steps = ((p.0 - last.0).abs().max((p.1 - last.1).abs()) + chunk - 1) / chunk;
        let from = last;
        for i in 1..=steps.max(1) {
            let q = (
                from.0 + (p.0 - from.0) * i / steps.max(1),
                from.1 + (p.1 - from.1) * i / steps.max(1),
            );
            let wider = (
                ext.0.min(q.0),
                ext.1.min(q.1),
                ext.2.max(q.0),
                ext.3.max(q.1),
            );
            if wider.2 - wider.0 > chunk || wider.3 - wider.1 > chunk {
                rects.push(grown(ext));
                ext = ordered(last, q);
            } else {
                ext = wider;
            }
            last = q;
        }
    }
    rects.push(grown(ext));
    rects
}

/// The distance from `p` to the segment `a`–`b`.
fn segment_distance(p: (i32, i32), a: (i32, i32), b: (i32, i32)) -> f32 {
    let (px, py) = (p.0 as f32, p.1 as f32);
    let (ax, ay) = (a.0 as f32, a.1 as f32);
    let (dx, dy) = (b.0 as f32 - ax, b.1 as f32 - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    };
    ((px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2)).sqrt()
}

/// How far an arrow of stroke `width` reaches back from its tip.
fn head_length(width: u32) -> f32 {
    (4 * width).max(12) as f32
}

/// An arrow's head: its tip, and the two corners of its base.  `None` when
/// `a` and `b` are the same point.
fn arrow_head(a: (i32, i32), b: (i32, i32), width: u32) -> Option<[(f32, f32); 3]> {
    let (dx, dy) = ((b.0 - a.0) as f32, (b.1 - a.1) as f32);
    let len = (dx * dx + dy * dy).sqrt();
    if len == 0.0 {
        return None;
    }
    let head = head_length(width).min(len);
    let (ux, uy) = (dx / len, dy / len);
    let (bx, by) = (b.0 as f32 - ux * head, b.1 as f32 - uy * head);
    let half = head / 2.0;
    Some([
        (b.0 as f32, b.1 as f32),
        (bx - uy * half, by + ux * half),
        (bx + uy * half, by - ux * half),
    ])
}

/// The crop pixels an arrow's head can paint, antialiasing included.
fn head_bounds(a: (i32, i32), b: (i32, i32), width: u32) -> Option<Rect> {
    let head = arrow_head(a, b, width)?;
    let (x0, y0, x1, y1) = head.iter().fold(
        (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
        |(x0, y0, x1, y1), &(x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
    );
    Some(rect_of(
        (x0.floor() as i32 - 2, x1.ceil() as i32 + 2),
        (y0.floor() as i32 - 2, y1.ceil() as i32 + 2),
    ))
}

/// Points on the ellipse inscribed in a box, quadrant ends included, close
/// enough that each arc between two lies in their box and no piece is over
/// half a [`CHUNK`].
fn ellipse_points((x0, y0, x1, y1): (i32, i32, i32, i32)) -> Vec<(i32, i32)> {
    let (cx, cy) = ((x0 + x1) as f32 / 2.0, (y0 + y1) as f32 / 2.0);
    let (rx, ry) = ((x1 - x0) as f32 / 2.0, (y1 - y0) as f32 / 2.0);
    let quarter = rx.max(ry) * std::f32::consts::FRAC_PI_2;
    let per = ((quarter / (CHUNK as f32 / 2.0)).ceil() as usize).max(1);
    (0..=4 * per)
        .map(|i| {
            let t = i as f32 * std::f32::consts::FRAC_PI_2 / per as f32;
            (
                (cx + rx * t.cos()).round() as i32,
                (cy + ry * t.sin()).round() as i32,
            )
        })
        .collect()
}

impl Shape {
    /// A rectangle outline between two corners, in any order.
    pub fn rect(a: (i32, i32), b: (i32, i32), color: u32, width: u32) -> Shape {
        let (x0, y0, x1, y1) = ordered(a, b);
        Shape {
            kind: ShapeKind::Rect {
                x0,
                y0,
                x1,
                y1,
                fill: false,
            },
            color,
            width,
        }
    }

    /// The outline of the ellipse inscribed between two corners.
    pub fn ellipse(a: (i32, i32), b: (i32, i32), color: u32, width: u32) -> Shape {
        let (x0, y0, x1, y1) = ordered(a, b);
        Shape {
            kind: ShapeKind::Ellipse {
                x0,
                y0,
                x1,
                y1,
                fill: false,
            },
            color,
            width,
        }
    }

    pub fn line(a: (i32, i32), b: (i32, i32), color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Line { a, b },
            color,
            width,
        }
    }

    pub fn arrow(a: (i32, i32), b: (i32, i32), color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Arrow { a, b },
            color,
            width,
        }
    }

    pub fn pen(points: Vec<(i32, i32)>, color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Pen { points },
            color,
            width,
        }
    }

    /// A marker stroke picked with `color` and `width`: drawn translucent,
    /// three times as wide and at least 12 pixels.
    pub fn marker(points: Vec<(i32, i32)>, color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Marker { points },
            color: (color & 0x00ff_ffff) | MARKER_ALPHA << 24,
            width: (width * 3).max(12),
        }
    }

    /// `text` written from its top left corner `at`.
    pub fn text(at: (i32, i32), text: &str, color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Text {
                at,
                text: text.into(),
            },
            color,
            width,
        }
    }

    /// A numbered circle centred on `at`.
    pub fn step(at: (i32, i32), color: u32, width: u32) -> Shape {
        Shape {
            kind: ShapeKind::Step { at },
            color,
            width,
        }
    }

    fn layout(&self) -> Option<lettering::Layout> {
        match &self.kind {
            ShapeKind::Text { text, .. } => Some(lettering::layout(text, text_px(self.width))),
            _ => None,
        }
    }

    /// Where the caret goes in a text, after its last character.
    fn caret(&self) -> Option<Rect> {
        let ShapeKind::Text { at, .. } = self.kind else {
            return None;
        };
        let (x, top, bottom) = self.layout()?.caret;
        let x = at.0 + x.round() as i32;
        let (y0, y1) = (at.1 + top.floor() as i32, at.1 + bottom.ceil() as i32);
        Some(rect_of((x, x + 2), (y0, y1)).intersect(&self.bounds()))
    }

    /// A redaction or spotlight box with corners `a` and `b`, at the
    /// default strength.  It has no colour or stroke of its own.
    pub fn redact(a: (i32, i32), b: (i32, i32), style: Redaction) -> Shape {
        let (x0, y0, x1, y1) = ordered(a, b);
        Shape {
            kind: ShapeKind::Redact {
                x0,
                y0,
                x1,
                y1,
                style,
                strength: Strengths::default().get(style),
            },
            color: 0,
            width: 0,
        }
    }

    /// The same pixelate or blur box at `strength`, kept within its range;
    /// any other shape as it is.
    pub fn with_strength(mut self, strength: u32) -> Shape {
        if let ShapeKind::Redact {
            style, strength: s, ..
        } = &mut self.kind
        {
            let mut strengths = Strengths::default();
            strengths.set(*style, strength);
            *s = strengths.get(*style);
        }
        self
    }

    /// The pixelate block or blur radius of a redaction box.
    pub fn strength(&self) -> Option<u32> {
        match self.kind {
            ShapeKind::Redact { strength, .. } => Some(strength),
            _ => None,
        }
    }

    /// The same rectangle or ellipse, filled or outlined; any other shape
    /// as it is.
    pub fn filled(mut self, on: bool) -> Shape {
        if let ShapeKind::Rect { fill, .. } | ShapeKind::Ellipse { fill, .. } = &mut self.kind {
            *fill = on;
        }
        self
    }

    fn is_filled(&self) -> bool {
        matches!(
            self.kind,
            ShapeKind::Rect { fill: true, .. }
                | ShapeKind::Ellipse { fill: true, .. }
                | ShapeKind::Redact { .. }
        )
    }

    /// The box its geometry spans, stroke not included.
    fn extent(&self) -> (i32, i32, i32, i32) {
        match &self.kind {
            ShapeKind::Rect { x0, y0, x1, y1, .. }
            | ShapeKind::Ellipse { x0, y0, x1, y1, .. }
            | ShapeKind::Redact { x0, y0, x1, y1, .. } => (*x0, *y0, *x1, *y1),
            ShapeKind::Line { a, b } | ShapeKind::Arrow { a, b } => ordered(*a, *b),
            ShapeKind::Pen { points } | ShapeKind::Marker { points } => extent_of(points),
            ShapeKind::Text { at, .. } => {
                let Some(lettering::Layout {
                    extent: (x0, y0, x1, y1),
                    ..
                }) = self.layout()
                else {
                    return (at.0, at.1, at.0, at.1);
                };
                (
                    at.0 + x0.floor() as i32,
                    at.1 + y0.floor() as i32,
                    at.0 + x1.ceil() as i32,
                    at.1 + y1.ceil() as i32,
                )
            }
            ShapeKind::Step { at } => {
                let r = step_radius(self.width);
                (at.0 - r, at.1 - r, at.0 + r, at.1 + r)
            }
        }
    }

    /// How far past its geometry the shape can paint: half its stroke, and
    /// a pixel of antialiasing; one more where curves are approximated.
    fn margin(&self) -> i32 {
        let m = (self.width as i32 + 1) / 2 + 1;
        match self.kind {
            ShapeKind::Ellipse { .. } => m + 1,
            // Filled, its antialiasing and curves.
            ShapeKind::Text { .. } | ShapeKind::Step { .. } => 2,
            _ => m,
        }
    }

    /// Every crop pixel the shape can touch, its stroke and antialiasing
    /// included.  Negative coordinates are cut at 0.
    pub fn bounds(&self) -> Rect {
        let (x0, y0, x1, y1) = self.extent();
        let m = self.margin();
        let bounds = rect_of((x0 - m, x1 + m), (y0 - m, y1 + m));
        match self.kind {
            ShapeKind::Arrow { a, b } => match head_bounds(a, b, self.width) {
                Some(head) => Rect::new(
                    bounds.x0.min(head.x0),
                    bounds.y0.min(head.y0),
                    bounds.x1.max(head.x1),
                    bounds.y1.max(head.y1),
                ),
                None => bounds,
            },
            _ => bounds,
        }
    }

    /// The pixels to repaint where the shape appears or goes away: for
    /// outlines and strokes, strips along them rather than their whole box,
    /// so moving a large one repaints thin strips.
    pub fn damage(&self) -> Vec<Rect> {
        let m = self.margin();
        match &self.kind {
            ShapeKind::Redact {
                style: Redaction::Spotlight,
                ..
            } => vec![EVERYWHERE],
            _ if self.is_filled() => vec![self.bounds()],
            ShapeKind::Text { .. } | ShapeKind::Step { .. } => vec![self.bounds()],
            ShapeKind::Rect { x0, y0, x1, y1, .. } => {
                let (x0, y0, x1, y1) = (*x0, *y0, *x1, *y1);
                let (left, right) = (x0 - m, x1 + m);
                let (top, bottom) = (y0 - m, y1 + m);
                vec![
                    rect_of((left, right), (top, y0 + m)),
                    rect_of((left, right), (y1 - m, bottom)),
                    rect_of((left, x0 + m), (top, bottom)),
                    rect_of((x1 - m, right), (top, bottom)),
                ]
            }
            ShapeKind::Ellipse { .. } => {
                let (x0, y0, x1, y1) = self.extent();
                if x1 - x0 <= 2 * CHUNK && y1 - y0 <= 2 * CHUNK {
                    return vec![self.bounds()];
                }
                // A pixel more for the sampled points' rounding.
                polyline_damage(&ellipse_points(self.extent()), m + 1)
            }
            ShapeKind::Line { a, b } => polyline_damage(&[*a, *b], m),
            ShapeKind::Arrow { a, b } => {
                let mut rects = polyline_damage(&[*a, *b], m);
                rects.extend(head_bounds(*a, *b, self.width));
                rects
            }
            ShapeKind::Pen { points } | ShapeKind::Marker { points } => polyline_damage(points, m),
            ShapeKind::Redact { .. } => vec![self.bounds()],
        }
    }

    /// Whether `point` is on what the shape draws, within `tolerance`
    /// pixels: its stroke, or its inside when it is filled.
    pub fn hit(&self, (x, y): (i32, i32), tolerance: i32) -> bool {
        let t = tolerance + self.width as i32 / 2;
        let near_segments = |points: &[(i32, i32)]| match points {
            [only] => segment_distance((x, y), *only, *only) <= t as f32,
            _ => points
                .windows(2)
                .any(|s| segment_distance((x, y), s[0], s[1]) <= t as f32),
        };
        match &self.kind {
            ShapeKind::Rect {
                x0,
                y0,
                x1,
                y1,
                fill,
            } => {
                let (x0, y0, x1, y1) = (*x0, *y0, *x1, *y1);
                let within = |v: i32, lo: i32, hi: i32| v >= lo - t && v <= hi + t;
                if *fill {
                    return within(x, x0, x1) && within(y, y0, y1);
                }
                let near = |v: i32, edge: i32| (v - edge).abs() <= t;
                (within(y, y0, y1) && (near(x, x0) || near(x, x1)))
                    || (within(x, x0, x1) && (near(y, y0) || near(y, y1)))
            }
            ShapeKind::Ellipse {
                x0,
                y0,
                x1,
                y1,
                fill,
            } => {
                let (cx, cy) = ((x0 + x1) as f32 / 2.0, (y0 + y1) as f32 / 2.0);
                let (rx, ry) = ((x1 - x0) as f32 / 2.0, (y1 - y0) as f32 / 2.0);
                if rx < 1.0 || ry < 1.0 {
                    return near_segments(&[(*x0, *y0), (*x1, *y1)]);
                }
                let d = (((x as f32 - cx) / rx).powi(2) + ((y as f32 - cy) / ry).powi(2)).sqrt();
                let off = (d - 1.0) * rx.min(ry);
                if *fill {
                    off <= t as f32
                } else {
                    off.abs() <= t as f32
                }
            }
            ShapeKind::Line { a, b } | ShapeKind::Arrow { a, b } => near_segments(&[*a, *b]),
            ShapeKind::Pen { points } | ShapeKind::Marker { points } => near_segments(points),
            ShapeKind::Redact { x0, y0, x1, y1, .. } => {
                let within = |v: i32, lo: i32, hi: i32| v >= lo - t && v <= hi + t;
                within(x, *x0, *x1) && within(y, *y0, *y1)
            }
            ShapeKind::Text { .. } => {
                let (x0, y0, x1, y1) = self.extent();
                let t = tolerance;
                (x0 - t..=x1 + t).contains(&x) && (y0 - t..=y1 + t).contains(&y)
            }
            ShapeKind::Step { at } => {
                let (dx, dy) = ((x - at.0) as f32, (y - at.1) as f32);
                (dx * dx + dy * dy).sqrt() <= (step_radius(self.width) + tolerance) as f32
            }
        }
    }

    /// Where its handles sit when it is selected: the corners and the
    /// middles of the sides of a box or ellipse, the ends of a line or
    /// arrow.  A freehand stroke has none.
    pub fn handles(&self) -> Vec<(Handle, (i32, i32))> {
        match &self.kind {
            ShapeKind::Rect { .. } | ShapeKind::Ellipse { .. } | ShapeKind::Redact { .. } => {
                let (x0, y0, x1, y1) = self.extent();
                let at = |side: Option<bool>, lo: i32, hi: i32| match side {
                    Some(false) => lo,
                    Some(true) => hi,
                    None => (lo + hi) / 2,
                };
                let sides = [Some(false), None, Some(true)];
                sides
                    .into_iter()
                    .flat_map(|hy| sides.into_iter().map(move |hx| (hx, hy)))
                    .filter(|&(hx, hy)| hx.is_some() || hy.is_some())
                    .map(|(hx, hy)| (Handle::Side(hx, hy), (at(hx, x0, x1), at(hy, y0, y1))))
                    .collect()
            }
            ShapeKind::Line { a, b } | ShapeKind::Arrow { a, b } => {
                vec![(Handle::End(false), *a), (Handle::End(true), *b)]
            }
            ShapeKind::Pen { .. }
            | ShapeKind::Marker { .. }
            | ShapeKind::Text { .. }
            | ShapeKind::Step { .. } => Vec::new(),
        }
    }

    /// The shape with `handle` dragged to `point`.  With `constrain` a
    /// corner keeps the box square and an end snaps to 45°, both from the
    /// corner or end that stays put.
    fn resized(
        &self,
        handle: Handle,
        point: (i32, i32),
        constrain: bool,
        crop: (u32, u32),
    ) -> Shape {
        let (color, width) = (self.color, self.width);
        match (&self.kind, handle) {
            (
                ShapeKind::Rect { fill, .. } | ShapeKind::Ellipse { fill, .. },
                Handle::Side(hx, hy),
            ) => {
                let (x0, y0, x1, y1) = self.extent();
                let anchor = (
                    if hx == Some(false) { x1 } else { x0 },
                    if hy == Some(false) { y1 } else { y0 },
                );
                let point = match (hx, hy) {
                    (Some(_), Some(_)) if constrain => square(anchor, point, crop),
                    _ => point,
                };
                let far = (
                    if hx.is_some() { point.0 } else { x1 },
                    if hy.is_some() { point.1 } else { y1 },
                );
                let make = match self.kind {
                    ShapeKind::Rect { .. } => Shape::rect,
                    _ => Shape::ellipse,
                };
                make(anchor, far, color, width).filled(*fill)
            }
            (
                ShapeKind::Redact {
                    style, strength, ..
                },
                Handle::Side(hx, hy),
            ) => {
                let (x0, y0, x1, y1) = self.extent();
                let anchor = (
                    if hx == Some(false) { x1 } else { x0 },
                    if hy == Some(false) { y1 } else { y0 },
                );
                let point = match (hx, hy) {
                    (Some(_), Some(_)) if constrain => square(anchor, point, crop),
                    _ => point,
                };
                let far = (
                    if hx.is_some() { point.0 } else { x1 },
                    if hy.is_some() { point.1 } else { y1 },
                );
                Shape::redact(anchor, far, *style).with_strength(*strength)
            }
            (ShapeKind::Line { a, b } | ShapeKind::Arrow { a, b }, Handle::End(end)) => {
                let anchor = if end { *a } else { *b };
                let point = if constrain {
                    snap45(anchor, point, crop)
                } else {
                    point
                };
                let (a, b) = if end {
                    (anchor, point)
                } else {
                    (point, anchor)
                };
                match self.kind {
                    ShapeKind::Line { .. } => Shape::line(a, b, color, width),
                    _ => Shape::arrow(a, b, color, width),
                }
            }
            _ => self.clone(),
        }
    }

    /// Whether a press at `point` grabs the shape once it is selected:
    /// anywhere in its frame for a box, an ellipse or a freehand stroke,
    /// on its stroke for a line or an arrow.
    fn grabs(&self, point: (i32, i32), tolerance: i32) -> bool {
        match self.kind {
            ShapeKind::Line { .. } | ShapeKind::Arrow { .. } => self.hit(point, tolerance),
            _ => {
                let (x0, y0, x1, y1) = self.extent();
                let t = tolerance + self.width as i32 / 2;
                (x0 - t..=x1 + t).contains(&point.0) && (y0 - t..=y1 + t).contains(&point.1)
            }
        }
    }

    /// The shape moved by `(dx, dy)`.
    pub fn translated(&self, dx: i32, dy: i32) -> Shape {
        let at = |(x, y): (i32, i32)| (x + dx, y + dy);
        let kind = match &self.kind {
            ShapeKind::Rect {
                x0,
                y0,
                x1,
                y1,
                fill,
            } => ShapeKind::Rect {
                x0: x0 + dx,
                y0: y0 + dy,
                x1: x1 + dx,
                y1: y1 + dy,
                fill: *fill,
            },
            ShapeKind::Ellipse {
                x0,
                y0,
                x1,
                y1,
                fill,
            } => ShapeKind::Ellipse {
                x0: x0 + dx,
                y0: y0 + dy,
                x1: x1 + dx,
                y1: y1 + dy,
                fill: *fill,
            },
            ShapeKind::Line { a, b } => ShapeKind::Line {
                a: at(*a),
                b: at(*b),
            },
            ShapeKind::Arrow { a, b } => ShapeKind::Arrow {
                a: at(*a),
                b: at(*b),
            },
            ShapeKind::Pen { points } => ShapeKind::Pen {
                points: points.iter().copied().map(at).collect(),
            },
            ShapeKind::Marker { points } => ShapeKind::Marker {
                points: points.iter().copied().map(at).collect(),
            },
            ShapeKind::Redact {
                x0,
                y0,
                x1,
                y1,
                style,
                strength,
            } => ShapeKind::Redact {
                x0: x0 + dx,
                y0: y0 + dy,
                x1: x1 + dx,
                y1: y1 + dy,
                style: *style,
                strength: *strength,
            },
            ShapeKind::Text { at: a, text } => ShapeKind::Text {
                at: at(*a),
                text: text.clone(),
            },
            ShapeKind::Step { at: a } => ShapeKind::Step { at: at(*a) },
        };
        Shape {
            kind,
            color: self.color,
            width: self.width,
        }
    }

    /// How far the shape can move and stay inside a `crop` of this size.
    fn clamp_delta(&self, delta: (i32, i32), crop: (u32, u32)) -> (i32, i32) {
        let (x0, y0, x1, y1) = self.extent();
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

    /// Too small to see, or to grab again: dropped when its drag ends.
    fn is_degenerate(&self) -> bool {
        let (x0, y0, x1, y1) = self.extent();
        match &self.kind {
            ShapeKind::Rect { .. } | ShapeKind::Ellipse { .. } | ShapeKind::Redact { .. } => {
                x1 - x0 < 2 || y1 - y0 < 2
            }
            ShapeKind::Line { .. } | ShapeKind::Arrow { .. } => x1 - x0 < 3 && y1 - y0 < 3,
            ShapeKind::Pen { points } | ShapeKind::Marker { points } => {
                points.len() < 2 || (x1 - x0 < 2 && y1 - y0 < 2)
            }
            // An empty text is dropped when its typing ends instead.
            ShapeKind::Text { .. } | ShapeKind::Step { .. } => false,
        }
    }

    fn paint(&self) -> Paint<'static> {
        let [a, r, g, b] = self.color.to_be_bytes();
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(r, g, b, a));
        paint.anti_alias = true;
        paint
    }

    fn stroke(&self, cap: LineCap, join: LineJoin) -> Stroke {
        Stroke {
            width: self.width as f32,
            line_cap: cap,
            line_join: join,
            ..Default::default()
        }
    }

    /// Draw the shape onto `pixmap` through `transform`; a step shows
    /// `number`.
    fn draw_onto(&self, pixmap: &mut Pixmap, transform: Transform, number: u32) {
        let paint = self.paint();
        let polyline = |points: &[(i32, i32)]| {
            let (&first, rest) = points.split_first()?;
            let mut pb = PathBuilder::new();
            pb.move_to(first.0 as f32, first.1 as f32);
            if rest.is_empty() {
                pb.line_to(first.0 as f32, first.1 as f32);
            }
            for &(x, y) in rest {
                pb.line_to(x as f32, y as f32);
            }
            pb.finish()
        };
        match &self.kind {
            ShapeKind::Rect {
                x0,
                y0,
                x1,
                y1,
                fill,
            } => {
                let (x0, y0, x1, y1) = (*x0 as f32, *y0 as f32, *x1 as f32, *y1 as f32);
                let mut pb = PathBuilder::new();
                pb.move_to(x0, y0);
                pb.line_to(x1, y0);
                pb.line_to(x1, y1);
                pb.line_to(x0, y1);
                pb.close();
                let Some(path) = pb.finish() else { return };
                if *fill {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
                } else {
                    let stroke = self.stroke(LineCap::Butt, LineJoin::Miter);
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            ShapeKind::Ellipse {
                x0,
                y0,
                x1,
                y1,
                fill,
            } => {
                let Some(oval) =
                    tiny_skia::Rect::from_ltrb(*x0 as f32, *y0 as f32, *x1 as f32, *y1 as f32)
                else {
                    return;
                };
                let Some(path) = PathBuilder::from_oval(oval) else {
                    return;
                };
                if *fill {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
                } else {
                    let stroke = self.stroke(LineCap::Butt, LineJoin::Round);
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            ShapeKind::Line { a, b } => {
                if let Some(path) = polyline(&[*a, *b]) {
                    let stroke = self.stroke(LineCap::Round, LineJoin::Round);
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            ShapeKind::Arrow { a, b } => {
                let Some([tip, left, right]) = arrow_head(*a, *b, self.width) else {
                    return;
                };
                // The shaft ends halfway into the head, under it.
                let base = ((left.0 + right.0) / 2.0, (left.1 + right.1) / 2.0);
                let end = ((base.0 + tip.0) / 2.0, (base.1 + tip.1) / 2.0);
                let mut pb = PathBuilder::new();
                pb.move_to(a.0 as f32, a.1 as f32);
                pb.line_to(end.0, end.1);
                if let Some(path) = pb.finish() {
                    let stroke = self.stroke(LineCap::Round, LineJoin::Round);
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
                let mut pb = PathBuilder::new();
                pb.move_to(tip.0, tip.1);
                pb.line_to(left.0, left.1);
                pb.line_to(right.0, right.1);
                pb.close();
                if let Some(path) = pb.finish() {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
                }
            }
            ShapeKind::Pen { points } | ShapeKind::Marker { points } => {
                if let Some(path) = polyline(points) {
                    let stroke = self.stroke(LineCap::Round, LineJoin::Round);
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            // Drawn from what is under them, by `rasterize`.
            ShapeKind::Redact { .. } => {}
            ShapeKind::Text { at, .. } => {
                if let Some(layout) = self.layout() {
                    let origin = (at.0 as f32, at.1 as f32);
                    lettering::draw(&layout, origin, &paint, pixmap, transform);
                }
            }
            ShapeKind::Step { at } => {
                let r = step_radius(self.width) as f32;
                let (cx, cy) = (at.0 as f32, at.1 as f32);
                if let Some(circle) = PathBuilder::from_circle(cx, cy, r) {
                    pixmap.fill_path(&circle, &paint, FillRule::Winding, transform, None);
                }
                let digits = number.to_string();
                let mut layout = lettering::layout(&digits, r * 1.3);
                // Wide numbers shrink to fit.
                let fit = 1.3 * r / (layout.extent.2 - layout.extent.0).max(1.0);
                if fit < 1.0 {
                    layout = lettering::layout(&digits, r * 1.3 * fit);
                }
                let Some((x0, y0, x1, y1)) = layout.ink else {
                    return;
                };
                let origin = (cx - (x0 + x1) / 2.0, cy - (y0 + y1) / 2.0);
                let mut ink = Paint::default();
                ink.set_color(contrast(self.color));
                ink.anti_alias = true;
                lettering::draw(&layout, origin, &ink, pixmap, transform);
            }
        }
    }
}

/// Black on a light `color` (straight ARGB), white on a dark one.
fn contrast(color: u32) -> Color {
    let [_, r, g, b] = color.to_be_bytes();
    let luma = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    if luma > 150.0 {
        Color::BLACK
    } else {
        Color::WHITE
    }
}

/// The pixels under the shapes and what was last made of them: the
/// pixelated and blurred boxes, kept while their box stays put.
#[derive(Clone, Debug)]
pub struct Redactor {
    backdrop: Backdrop,
    /// Backdrop pixels per crop pixel on each axis.
    scale: (f32, f32),
    patches: Vec<(Patch, Pixmap)>,
}

/// The blur radius, in pixels of the shrunken box, that a wide blur is
/// made at: a box made smaller by `f` is blurred by `radius / f`, at least
/// this, wide enough that the blocks it was shrunk to don't show.
const BLUR_SHRINK_RADIUS: usize = 4;

/// A redacted box: its style and where it is, in backdrop pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Patch {
    style: Redaction,
    strength: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Redactor {
    /// Redaction from `backdrop`, `scale` of its pixels per crop pixel.
    pub fn new(backdrop: Backdrop, scale: (f32, f32)) -> Self {
        Self {
            backdrop,
            scale,
            patches: Vec::new(),
        }
    }

    /// The box `extent` in crop pixels as backdrop pixels, cut to it.
    fn patch_at(
        &self,
        style: Redaction,
        strength: u32,
        (x0, y0, x1, y1): (i32, i32, i32, i32),
    ) -> Option<Patch> {
        let (sx, sy) = self.scale;
        let axis = |lo: i32, hi: i32, s: f32, max: u32| {
            let lo = ((lo as f32 * s).floor().max(0.0) as u32).min(max);
            let hi = ((hi as f32 * s).ceil().max(0.0) as u32).min(max);
            (lo, hi.saturating_sub(lo))
        };
        let (x, w) = axis(x0, x1, sx, self.backdrop.width);
        let (y, h) = axis(y0, y1, sy, self.backdrop.height);
        (w > 0 && h > 0).then_some(Patch {
            style,
            strength,
            x,
            y,
            w,
            h,
        })
    }

    /// `patch`'s strength in backdrop pixels.
    fn backdrop_strength(&self, patch: Patch) -> usize {
        let s = self.scale.0.max(self.scale.1);
        (patch.strength as f32 * s).round() as usize
    }

    /// How many times smaller than `patch` its pixels are made: a
    /// pixelation its block, a blur as many as keep its radius at
    /// [`BLUR_SHRINK_RADIUS`] or more.
    fn shrinking(&self, patch: Patch) -> u32 {
        let strength = self.backdrop_strength(patch);
        match patch.style {
            Redaction::Blur => (strength / BLUR_SHRINK_RADIUS).max(1) as u32,
            _ => strength.max(1) as u32,
        }
    }

    /// The opaque pixels that take `patch`'s place, made again only when
    /// it is not one of the last ones made.
    fn pixmap<'u>(
        &mut self,
        patch: Patch,
        used: &'u mut Vec<(Patch, Pixmap)>,
    ) -> Option<&'u Pixmap> {
        let made = match self.patches.iter().position(|(p, _)| *p == patch) {
            Some(i) => self.patches.swap_remove(i).1,
            None => {
                let (w, h) = (patch.w as usize, patch.h as usize);
                let stride = self.backdrop.width as usize;
                let corner = patch.y as usize * stride + patch.x as usize;
                let region = &self.backdrop.pixels[corner..];
                let strength = self.backdrop_strength(patch);
                // Made `f` times smaller: a pixelation is its blocks; a blur
                // is blurred `f` times less, the same blur in the time its
                // smaller size takes.  Either is drawn back up to the box.
                let f = self.shrinking(patch) as usize;
                let (lw, lh) = (w.div_ceil(f), h.div_ceil(f));
                let mut pixels = redact::shrink(region, stride, w, h, f);
                if patch.style == Redaction::Blur {
                    let radius = (strength as f32 / f as f32).round().max(1.0) as usize;
                    pixels = redact::blur(&pixels, lw, lh, radius);
                }
                let mut pixmap = Pixmap::new(lw as u32, lh as u32)?;
                for (out, px) in pixmap
                    .data_mut()
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(pixels)
                {
                    let [_, r, g, b] = px.to_be_bytes();
                    *out = [r, g, b, 255];
                }
                pixmap
            }
        };
        used.push((patch, made));
        used.last().map(|(_, p)| p)
    }
}

/// Draw `small`, the opaque pixels of `patch` made `f` times smaller, over
/// `patch` on `pixmap` through `to`, which maps backdrop pixels onto it: a
/// blur smoothly, a pixelation block by block.
///
/// They are copied, being opaque, the box's pixels picked as tiny-skia
/// fills a rectangle without antialiasing: those whose centres it covers.
/// tiny-skia itself is left the rare transform that turns or skews.
fn draw_patch(pixmap: &mut Pixmap, small: &Pixmap, patch: Patch, f: u32, to: Transform) {
    let smooth = patch.style == Redaction::Blur;
    if to.kx != 0.0 || to.ky != 0.0 || to.sx <= 0.0 || to.sy <= 0.0 {
        let Some(rect) = tiny_skia::Rect::from_xywh(
            patch.x as f32,
            patch.y as f32,
            patch.w as f32,
            patch.h as f32,
        ) else {
            return;
        };
        let paint = Paint {
            shader: Pattern::new(
                small.as_ref(),
                SpreadMode::Pad,
                if smooth {
                    FilterQuality::Bilinear
                } else {
                    FilterQuality::Nearest
                },
                1.0,
                Transform::from_translate(patch.x as f32, patch.y as f32)
                    .pre_scale(f as f32, f as f32),
            ),
            anti_alias: false,
            ..Paint::default()
        };
        pixmap.fill_rect(rect, &paint, to, None);
        return;
    }
    let f = f as f32;
    // Along one axis: the first pixel the box covers, and for each pixel
    // from there the two of `small` it is made of and the second's weight
    // out of 256.
    let axis = |lo: u32, len: u32, s: f32, t: f32, max: u32, n: u32| {
        let edge = |b: u32| ((b as f32 * s + t - 0.5).ceil().max(0.0) as u32).min(max);
        let (d0, d1) = (edge(lo), edge(lo + len));
        let last = i64::from(n) - 1;
        let taps: Vec<(usize, usize, u32)> = (d0..d1)
            .map(|d| {
                let u = ((d as f32 + 0.5 - t) / s - lo as f32) / f;
                if smooth {
                    let u = u - 0.5;
                    let i = u.floor();
                    let w = ((u - i) * 256.0).round() as u32;
                    let i = i as i64;
                    (
                        i.clamp(0, last) as usize,
                        (i + 1).clamp(0, last) as usize,
                        w,
                    )
                } else {
                    let i = (u.floor() as i64).clamp(0, last) as usize;
                    (i, i, 0)
                }
            })
            .collect();
        (d0 as usize, taps)
    };
    let (lw, lh) = (small.width(), small.height());
    let (x0, cols) = axis(patch.x, patch.w, to.sx, to.tx, pixmap.width(), lw);
    let (y0, rows) = axis(patch.y, patch.h, to.sy, to.ty, pixmap.height(), lh);
    let (lw, width, n) = (lw as usize, pixmap.width() as usize, cols.len());
    let (Some(&(top, ..)), Some(&(_, bottom, _))) = (rows.first(), rows.last()) else {
        return;
    };
    // The rows of `small` the box shows, each mixed out to the box's width
    // first: what is left for each pixel is a mix of the two above and
    // below it, which runs straight along a row.
    let src = small.data().as_chunks::<4>().0;
    let mut wide = vec![0u8; (bottom + 1 - top) * n * 4];
    for (j, out) in (top..=bottom).zip(wide.chunks_exact_mut(n * 4)) {
        let row = &src[j * lw..][..lw];
        for (out, &(i0, i1, wx)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&cols) {
            let (a, b) = (row[i0], row[i1]);
            for c in 0..4 {
                let v = u32::from(a[c]) * (256 - wx) + u32::from(b[c]) * wx;
                out[c] = ((v + 128) >> 8) as u8;
            }
        }
    }
    let dst = pixmap.data_mut();
    for (dy, &(j0, j1, wy)) in rows.iter().enumerate() {
        let start = ((y0 + dy) * width + x0) * 4;
        let out = &mut dst[start..start + n * 4];
        let a = &wide[(j0 - top) * n * 4..][..n * 4];
        if wy == 0 || j0 == j1 {
            out.copy_from_slice(a);
            continue;
        }
        let b = &wide[(j1 - top) * n * 4..][..n * 4];
        let (wa, wb) = (256 - wy as u16, wy as u16);
        for ((out, &a), &b) in out.iter_mut().zip(a).zip(b) {
            *out = ((u16::from(a) * wa + u16::from(b) * wb + 128) >> 8) as u8;
        }
    }
}

/// Draw `shapes` onto `pixmap` through `transform`, which maps crop pixels
/// onto it.  The on-screen and the exported image are both drawn by this.
///
/// The pixelated and blurred boxes go first, opaque, made from `redactor`'s
/// pixels; black boxes stand in for them without one.  Then the spotlights
/// dim everything outside all of them, and the other shapes go on top.
pub fn rasterize(
    shapes: &[Shape],
    pixmap: &mut Pixmap,
    transform: Transform,
    mut redactor: Option<&mut Redactor>,
) {
    let mut used = Vec::new();
    let mut spotlights = Vec::new();
    for shape in shapes {
        let ShapeKind::Redact {
            style, strength, ..
        } = shape.kind
        else {
            continue;
        };
        let (x0, y0, x1, y1) = shape.extent();
        let Some(rect) = tiny_skia::Rect::from_ltrb(x0 as f32, y0 as f32, x1 as f32, y1 as f32)
        else {
            continue;
        };
        if style == Redaction::Spotlight {
            spotlights.push(rect);
            continue;
        }
        match redactor.as_deref_mut() {
            Some(r) => {
                let scale = r.scale;
                let Some(patch) = r.patch_at(style, strength, shape.extent()) else {
                    continue;
                };
                let Some(patch_pixmap) = r.pixmap(patch, &mut used) else {
                    continue;
                };
                let to = transform.pre_scale(1.0 / scale.0, 1.0 / scale.1);
                draw_patch(pixmap, patch_pixmap, patch, r.shrinking(patch), to);
            }
            None => {
                let mut paint = Paint::default();
                paint.set_color(Color::BLACK);
                pixmap.fill_rect(rect, &paint, transform, None);
            }
        }
    }
    if let Some(r) = redactor {
        r.patches = used;
    }
    if !spotlights.is_empty()
        && let Some(mut mask) = Mask::new(pixmap.width(), pixmap.height())
    {
        let mut pb = PathBuilder::new();
        for rect in &spotlights {
            pb.push_rect(*rect);
        }
        if let Some(path) = pb.finish() {
            mask.fill_path(&path, FillRule::Winding, true, transform);
        }
        mask.invert();
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(0, 0, 0, SPOTLIGHT_DIM));
        let whole =
            tiny_skia::Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32);
        if let Some(whole) = whole {
            pixmap.fill_rect(whole, &paint, Transform::identity(), Some(&mask));
        }
    }
    for (shape, number) in shapes.iter().zip(step_numbers(shapes)) {
        shape.draw_onto(pixmap, transform, number.unwrap_or(0));
    }
}

/// A Shift constraint: where the far end goes, from the start, the
/// pointer and the crop it stays in.
type Constraint = fn((i32, i32), (i32, i32), (u32, u32)) -> (i32, i32);

/// Shift on a rectangle or ellipse: the square corner from `start` toward
/// `point`, its side the longer of the two, cut to fit the `crop`.
pub fn square(start: (i32, i32), point: (i32, i32), crop: (u32, u32)) -> (i32, i32) {
    let (dx, dy) = (point.0 - start.0, point.1 - start.1);
    let room = |d: i32, at: i32, max: u32| if d < 0 { at } else { max as i32 - at };
    let side = dx
        .abs()
        .max(dy.abs())
        .min(room(dx, start.0, crop.0))
        .min(room(dy, start.1, crop.1))
        .max(0);
    let sign = |d: i32| if d < 0 { -1 } else { 1 };
    (start.0 + sign(dx) * side, start.1 + sign(dy) * side)
}

/// Shift on a line or arrow: `point` moved onto the nearest of the
/// horizontal, vertical and 45° lines through `start`, kept in the `crop`.
pub fn snap45(start: (i32, i32), point: (i32, i32), crop: (u32, u32)) -> (i32, i32) {
    let (dx, dy) = (point.0 - start.0, point.1 - start.1);
    let (adx, ady) = (dx.abs() as i64, dy.abs() as i64);
    // tan(22.5°) ≈ 0.4142: past it a line is nearer the diagonal.
    if ady * 10_000 <= adx * 4_142 {
        return (point.0, start.1);
    }
    if adx * 10_000 <= ady * 4_142 {
        return (start.0, point.1);
    }
    let room = |d: i32, at: i32, max: u32| if d < 0 { at } else { max as i32 - at };
    let d = ((adx + ady) / 2) as i32;
    let d = d
        .min(room(dx, start.0, crop.0))
        .min(room(dy, start.1, crop.1))
        .max(0);
    (start.0 + dx.signum() * d, start.1 + dy.signum() * d)
}

/// The commands the editor's toolbar row and keys give.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditCommand {
    /// Pick what the next press draws.
    Tool(Tool),
    /// Fill rectangles and ellipses, or go back to outlines.
    ToggleFill,
    NextColor,
    PrevColor,
    /// Draw in this straight-alpha ARGB colour, closing the swatch popover.
    SetColor(u32),
    /// Open the swatch popover, or close it.
    TogglePalette,
    /// Draw in the frozen colour under the pointer; with `copy`, its hex
    /// goes to the clipboard too, through [`Editor::take_copied`].
    Pick {
        copy: bool,
    },
    /// A pixel wider stroke, or narrower, within [`MIN_WIDTH`]..[`MAX_WIDTH`].
    Wider,
    Narrower,
    /// The next of [`WIDTHS`] past the current width, round to the first.
    CycleWidth,
    /// Set the strength of [`Tools::redaction`], and of the selected box
    /// when it is one of that style, kept within [`Strengths::range`].
    Strength(u32),
    Undo,
    Redo,
    /// Remove the selected shape.
    Delete,
    /// Leave the editor, dropping its shapes, to adjust the area again.
    Back,
    /// Add a character, or a line for `\n`, to the text being typed.
    Type(char),
    /// Remove the last character of the text being typed.
    Erase,
    /// Stop typing the text.
    FinishText,
}

/// The editor command a key gives: Ctrl+Z undoes, Ctrl+Y and Ctrl+Shift+Z
/// redo, Delete and BackSpace remove the selected shape and Escape leaves.
/// Without Ctrl, `a` `l` `r` `e` `p` `m` pick the arrow, line, rectangle,
/// ellipse, pen and marker, `t` `n` the text and numbered steps, `x` `b`
/// `s` the pixelate, blur and spotlight boxes, `f` toggles fill, `c` and Shift+C step the
/// colour, `i` picks it from the image and Shift+I copies its hex too, `[`
/// and `]` the width, and `w` cycles widths.
pub fn edit_key(keysym: Keysym, modifiers: KeyModifiers) -> Option<EditCommand> {
    let tool = |tool| Some(EditCommand::Tool(tool));
    match keysym {
        Keysym::z | Keysym::Z if modifiers.ctrl && modifiers.shift => Some(EditCommand::Redo),
        Keysym::z | Keysym::Z if modifiers.ctrl => Some(EditCommand::Undo),
        Keysym::y | Keysym::Y if modifiers.ctrl => Some(EditCommand::Redo),
        Keysym::Delete | Keysym::BackSpace => Some(EditCommand::Delete),
        Keysym::Escape => Some(EditCommand::Back),
        _ if modifiers.ctrl => None,
        Keysym::a | Keysym::A => tool(Tool::Arrow),
        Keysym::l | Keysym::L => tool(Tool::Line),
        Keysym::r | Keysym::R => tool(Tool::Rect),
        Keysym::e | Keysym::E => tool(Tool::Ellipse),
        Keysym::p | Keysym::P => tool(Tool::Pen),
        Keysym::m | Keysym::M => tool(Tool::Marker),
        Keysym::t | Keysym::T => tool(Tool::Text),
        Keysym::n | Keysym::N => tool(Tool::Step),
        Keysym::x | Keysym::X => tool(Tool::Pixelate),
        Keysym::b | Keysym::B => tool(Tool::Blur),
        Keysym::s | Keysym::S => tool(Tool::Spotlight),
        Keysym::f | Keysym::F => Some(EditCommand::ToggleFill),
        Keysym::C => Some(EditCommand::PrevColor),
        Keysym::c if modifiers.shift => Some(EditCommand::PrevColor),
        Keysym::c => Some(EditCommand::NextColor),
        Keysym::I => Some(EditCommand::Pick { copy: true }),
        Keysym::i => Some(EditCommand::Pick {
            copy: modifiers.shift,
        }),
        Keysym::w | Keysym::W => Some(EditCommand::CycleWidth),
        Keysym::bracketright => Some(EditCommand::Wider),
        Keysym::bracketleft => Some(EditCommand::Narrower),
        _ => None,
    }
}

/// What a key does while the editor is open: an editor command, Return
/// captures with the shapes, and `None` swallows every other key.  While a
/// text is `typing`, keys type into it instead: Return starts a line,
/// BackSpace erases, Escape finishes; only the undo and redo keys keep
/// their meaning.
pub fn session_key(
    keysym: Keysym,
    modifiers: KeyModifiers,
    typing: bool,
) -> Option<SessionCommand> {
    if keysym == Keysym::F3 {
        return Some(SessionCommand::Pin);
    }
    if typing {
        let command = match keysym {
            Keysym::z | Keysym::Z | Keysym::y | Keysym::Y if modifiers.ctrl => {
                edit_key(keysym, modifiers)?
            }
            _ if modifiers.ctrl || modifiers.alt => return None,
            Keysym::Return | Keysym::KP_Enter => EditCommand::Type('\n'),
            Keysym::BackSpace => EditCommand::Erase,
            Keysym::Escape => EditCommand::FinishText,
            _ => EditCommand::Type(keysym.key_char().filter(|c| !c.is_control())?),
        };
        return Some(SessionCommand::Edit(command));
    }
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
#[derive(Clone, Debug, Eq, PartialEq)]
enum Drag {
    /// Drawing the last shape, from `start`; the pointer is at `at`.
    Drawing { start: (i32, i32), at: (i32, i32) },
    /// Moving the selected shape, which was `original` when the pointer was
    /// pressed at `start`.
    Moving { original: Shape, start: (i32, i32) },
    /// Dragging `handle` of the selected shape, which was `original` when
    /// it was pressed; the pointer is at `at`.
    Resizing {
        original: Shape,
        handle: Handle,
        at: (i32, i32),
    },
}

/// What a handle on the selected shape's frame drags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Handle {
    /// A corner or the middle of a side of a box or ellipse: for each axis,
    /// the near (`false`) or far (`true`) side it moves, or none.
    Side(Option<bool>, Option<bool>),
    /// The start (`false`) or end (`true`) of a line or arrow.
    End(bool),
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
    tools: Tools,
    palette: Vec<u32>,
    /// Which of `palette` `tools.color` is.
    color_index: usize,
    /// Shift is held: squares, circles and 45° lines.
    constrain: bool,
    /// Bumped on every change that shows.
    revision: u64,
    /// The crop pixels each revision changed.
    log: Vec<(u64, Rect)>,
    /// Revisions up to this one are no longer in `log`.
    floor: u64,
    /// The shapes as last drawn on screen, kept for the next damage rect.
    layer: RefCell<Option<Layer>>,
    /// The frozen pixels of the crop, which redaction boxes are made from.
    redactor: RefCell<Option<Redactor>>,
    /// The box whose strength changed last and the revision that left,
    /// so that changes in a row are undone together.
    restrength: Option<(usize, u64)>,
    /// The strength slider follows the tool, picked after the selection,
    /// rather than the selected box.
    slider_follows_tool: bool,
    /// The text being typed, and what to undo to once it is done.
    typing: Option<(usize, Vec<Shape>)>,
    /// Where the pointer is, in crop pixels, as last told.
    pointer: Option<(i32, i32)>,
    /// The colours drawn with or picked last, newest first.
    recent: Vec<u32>,
    /// The swatch popover is open.
    palette_open: bool,
    /// A picked colour whose hex is to go to the clipboard.
    copied: Option<u32>,
}

/// Every shape rasterized onto the whole on-screen area of the crop.
#[derive(Clone, Debug)]
struct Layer {
    revision: u64,
    annotations: Annotations,
    pixmap: Pixmap,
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
            tools: Tools::default(),
            palette: FIXED_COLORS.to_vec(),
            color_index: 0,
            constrain: false,
            revision: 0,
            log: Vec::new(),
            floor: 0,
            layer: RefCell::new(None),
            redactor: RefCell::new(None),
            restrength: None,
            slider_follows_tool: true,
            typing: None,
            pointer: None,
            recent: Vec::with_capacity(RECENT_COLORS + 1),
            palette_open: false,
            copied: None,
        }
    }

    /// The editor making its redaction boxes from `backdrop`, the frozen
    /// pixels of its crop.
    pub fn with_backdrop(self, backdrop: Backdrop) -> Self {
        let (cw, ch) = (self.crop.0.max(1) as f32, self.crop.1.max(1) as f32);
        let scale = (backdrop.width as f32 / cw, backdrop.height as f32 / ch);
        *self.redactor.borrow_mut() = Some(Redactor::new(backdrop, scale));
        self
    }

    /// The frozen pixels the redaction boxes are made from, if any.
    #[cfg(test)]
    pub fn backdrop(&self) -> Option<Backdrop> {
        self.redactor.borrow().as_ref().map(|r| r.backdrop.clone())
    }

    /// The editor drawing its pixelate and blur boxes at `strengths`.
    pub fn with_strengths(mut self, strengths: Strengths) -> Self {
        let mut kept = Strengths::default();
        kept.set(Redaction::Pixelate, strengths.pixelate);
        kept.set(Redaction::Blur, strengths.blur);
        self.tools.strengths = kept;
        self
    }

    /// The editor drawing in the first of `palette`, cycling through it;
    /// an empty one keeps the default.
    pub fn with_palette(mut self, palette: Vec<u32>) -> Self {
        if let Some(&first) = palette.first() {
            self.palette = palette;
            self.color_index = 0;
            self.tools.color = first;
        }
        self
    }

    pub fn crop(&self) -> (u32, u32) {
        self.crop
    }

    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    /// What the next shape is drawn with.
    pub fn tools(&self) -> Tools {
        Tools {
            redaction: self.slider_style(),
            swatches: self
                .palette_open
                .then(|| Swatches::new(&self.palette, &self.recent)),
            ..self.tools
        }
    }

    /// The colours drawn with or picked last, newest first, at most
    /// [`RECENT_COLORS`].
    #[cfg(test)]
    pub fn recent_colors(&self) -> &[u32] {
        &self.recent
    }

    /// The pointer is at `point`, in crop pixels, pressed or not: where the
    /// eyedropper picks.
    pub fn hover(&mut self, point: (i32, i32)) {
        self.pointer = Some(point);
    }

    /// The colour a pick asked to copy, once.
    pub fn take_copied(&mut self) -> Option<u32> {
        self.copied.take()
    }

    /// `color` was used: it goes to the front of the recent colours.
    fn used(&mut self, color: u32) {
        self.recent.retain(|&c| c != color);
        self.recent.insert(0, color);
        self.recent.truncate(RECENT_COLORS);
    }

    /// The frozen colour under the pointer, opaque, if it is on the crop.
    fn color_under_pointer(&self) -> Option<u32> {
        let (x, y) = self.pointer?;
        let (cw, ch) = (self.crop.0 as i32, self.crop.1 as i32);
        if !(0..cw).contains(&x) || !(0..ch).contains(&y) {
            return None;
        }
        let redactor = self.redactor.borrow();
        let redactor = redactor.as_ref()?;
        let backdrop = &redactor.backdrop;
        let (sx, sy) = redactor.scale;
        let at = |v: i32, s: f32, len: u32| {
            (((v as f32 + 0.5) * s) as u32).min(len.saturating_sub(1)) as usize
        };
        let bx = at(x, sx, backdrop.width);
        let by = at(y, sy, backdrop.height);
        let pixel = backdrop.pixels.get(by * backdrop.width as usize + bx)?;
        Some(0xff00_0000 | (pixel & 0x00ff_ffff))
    }

    /// Draw in `color`; `c` steps on from it when it is in the palette.
    fn set_color(&mut self, color: u32) {
        self.tools.color = color;
        if let Some(index) = self.palette.iter().position(|&c| c == color) {
            self.color_index = index;
        }
    }

    /// The style the strength slider sets, of the tool and the selected
    /// box whichever came last; none when neither is a pixelate or blur.
    fn slider_style(&self) -> Option<Redaction> {
        let tool = match self.tools.tool {
            Tool::Pixelate => Some(Redaction::Pixelate),
            Tool::Blur => Some(Redaction::Blur),
            _ => None,
        };
        let selected = match self.selected.and_then(|i| self.shapes.get(i)) {
            Some(Shape {
                kind: ShapeKind::Redact { style, .. },
                ..
            }) if *style != Redaction::Spotlight => Some(*style),
            _ => None,
        };
        if self.slider_follows_tool {
            tool.or(selected)
        } else {
            selected.or(tool)
        }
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

    /// Keys type into a text.
    pub fn is_typing(&self) -> bool {
        self.typing.is_some()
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

    /// The shape the current tool draws from `start` to `point`, Shift
    /// applied.
    fn new_shape(&self, start: (i32, i32), point: (i32, i32)) -> Shape {
        let Tools {
            tool,
            fill,
            color,
            width,
            ..
        } = self.tools;
        let constrain = |f: Constraint| {
            if self.constrain {
                f(start, point, self.crop)
            } else {
                point
            }
        };
        let stroke = || {
            if start == point {
                vec![start]
            } else {
                vec![start, point]
            }
        };
        match tool {
            Tool::Rect => Shape::rect(start, constrain(square), color, width).filled(fill),
            Tool::Ellipse => Shape::ellipse(start, constrain(square), color, width).filled(fill),
            Tool::Line => Shape::line(start, constrain(snap45), color, width),
            Tool::Arrow => Shape::arrow(start, constrain(snap45), color, width),
            Tool::Pen => Shape::pen(stroke(), color, width),
            Tool::Marker => Shape::marker(stroke(), color, width),
            Tool::Pixelate | Tool::Blur => {
                let style = if tool == Tool::Pixelate {
                    Redaction::Pixelate
                } else {
                    Redaction::Blur
                };
                Shape::redact(start, constrain(square), style)
                    .with_strength(self.tools.strengths.get(style))
            }
            Tool::Spotlight => Shape::redact(start, constrain(square), Redaction::Spotlight),
            Tool::Text => Shape::text(start, "", color, width),
            Tool::Step => Shape::step(start, color, width),
        }
    }

    /// The handle of the selected shape nearest `point`, within the grab
    /// tolerance.
    fn handle_at(&self, point: (i32, i32)) -> Option<Handle> {
        let shape = self.shapes.get(self.selected?)?;
        shape
            .handles()
            .into_iter()
            .map(|(handle, (x, y))| (handle, (x - point.0).abs().max((y - point.1).abs())))
            .filter(|&(_, d)| d <= self.tolerance)
            .min_by_key(|&(_, d)| d)
            .map(|(handle, _)| handle)
    }

    /// The selected shape's frame and handles, in crop pixels, kept on its
    /// bounds: what to repaint when it is selected, moved or let go.
    fn frame_damage(&self, shape: &Shape) -> Vec<Rect> {
        let b = shape.bounds();
        let edge = |x0: usize, y0: usize, x1: usize, y1: usize| Rect::new(x0, y0, x1, y1);
        let mut rects = vec![
            edge(b.x0, b.y0, b.x1, b.y0 + 1),
            edge(b.x0, b.y1.saturating_sub(1), b.x1, b.y1),
            edge(b.x0, b.y0, b.x0 + 1, b.y1),
            edge(b.x1.saturating_sub(1), b.y0, b.x1, b.y1),
        ];
        rects.extend(
            shape
                .handles()
                .into_iter()
                .map(|(_, p)| self.handle_rect(shape, p)),
        );
        rects
    }

    /// The square drawn for a handle at `point`, kept on the shape's bounds.
    fn handle_rect(&self, shape: &Shape, (x, y): (i32, i32)) -> Rect {
        let r = (self.tolerance / 2).max(2);
        let c = |v: i32| v.max(0) as usize;
        Rect::new(c(x - r), c(y - r), c(x + r + 1), c(y + r + 1)).intersect(&shape.bounds())
    }

    /// A press at `point`: drag a handle of the selected shape, grab the
    /// selected shape or the one under the pointer to move it, or else start
    /// drawing a new one there.
    pub fn press(&mut self, point: (i32, i32)) {
        if self.drag.is_some() {
            self.cancel_drag();
        }
        self.finish_text();
        self.pointer = Some(point);
        let point = self.clamp_point(point);
        self.pending = Some(self.shapes.clone());
        if let (Some(index), Some(handle)) = (self.selected, self.handle_at(point)) {
            self.drag = Some(Drag::Resizing {
                original: self.shapes[index].clone(),
                handle,
                at: point,
            });
            return;
        }
        let selected = self
            .selected
            .filter(|&i| self.shapes[i].grabs(point, self.tolerance));
        match selected.or_else(|| self.shape_at(point)) {
            Some(index) => {
                self.select(Some(index));
                self.drag = Some(Drag::Moving {
                    original: self.shapes[index].clone(),
                    start: point,
                });
            }
            None => {
                self.select(None);
                let shape = self.new_shape(point, point);
                self.changed(shape.damage());
                self.shapes.push(shape);
                self.drag = Some(Drag::Drawing {
                    start: point,
                    at: point,
                });
            }
        }
    }

    /// The pointer moved to `point` while pressed.
    pub fn motion(&mut self, point: (i32, i32)) {
        self.pointer = Some(point);
        let point = self.clamp_point(point);
        let (index, shape) = match &mut self.drag {
            None => return,
            Some(Drag::Drawing { start, at }) => {
                *at = point;
                let start = *start;
                let index = self.shapes.len() - 1;
                let last = &mut self.shapes[index];
                let margin = last.margin();
                if let ShapeKind::Pen { points } | ShapeKind::Marker { points } = &mut last.kind {
                    // A freehand stroke grows by the new piece only.
                    let Some(&prev) = points.last() else {
                        return;
                    };
                    if prev != point {
                        points.push(point);
                        self.changed(polyline_damage(&[prev, point], margin));
                    }
                    return;
                }
                (index, self.new_shape(start, point))
            }
            Some(Drag::Moving { original, start }) => {
                let Some(index) = self.selected else {
                    return;
                };
                let delta = (point.0 - start.0, point.1 - start.1);
                let (dx, dy) = original.clamp_delta(delta, self.crop);
                (index, original.translated(dx, dy))
            }
            Some(Drag::Resizing {
                original,
                handle,
                at,
            }) => {
                let Some(index) = self.selected else {
                    return;
                };
                *at = point;
                (
                    index,
                    original.resized(*handle, point, self.constrain, self.crop),
                )
            }
        };
        if self.shapes[index] != shape {
            let old = std::mem::replace(&mut self.shapes[index], shape);
            let mut rects = old.damage();
            rects.extend(self.shapes[index].damage());
            if self.selected == Some(index) {
                rects.extend(self.frame_damage(&old));
                rects.extend(self.frame_damage(&self.shapes[index]));
            }
            self.changed(rects);
        }
    }

    /// Shift went down or up: the shape being drawn follows at once.
    pub fn set_constrain(&mut self, on: bool) {
        if self.constrain == on {
            return;
        }
        self.constrain = on;
        if let Some(Drag::Drawing { at, .. } | Drag::Resizing { at, .. }) = self.drag {
            self.motion(at);
        }
    }

    /// The press ended at `point`.  A shape too small to see is dropped; a
    /// shape that did not move leaves no step to undo.  A new box, ellipse,
    /// line or arrow stays selected, to move or resize at once; a freehand
    /// stroke does not, so the next one can start on top of it.
    pub fn release(&mut self, point: (i32, i32)) {
        self.motion(point);
        let (Some(drag), Some(before)) = (self.drag.take(), self.pending.take()) else {
            return;
        };
        if let (
            Drag::Drawing { .. },
            Some(Shape {
                kind: ShapeKind::Text { .. },
                ..
            }),
        ) = (&drag, self.shapes.last())
        {
            // A step to undo once it is typed.
            let index = self.shapes.len() - 1;
            self.select(Some(index));
            self.typing = Some((index, before));
            return;
        }
        let keep = match drag {
            Drag::Drawing { .. } => match self.shapes.last() {
                Some(shape) if shape.is_degenerate() => {
                    let damage = shape.damage();
                    self.shapes.pop();
                    self.changed(damage);
                    false
                }
                Some(shape) => {
                    let color =
                        (!matches!(shape.kind, ShapeKind::Redact { .. })).then_some(shape.color);
                    if !matches!(
                        shape.kind,
                        ShapeKind::Pen { .. } | ShapeKind::Marker { .. } | ShapeKind::Step { .. }
                    ) {
                        self.select(Some(self.shapes.len() - 1));
                    }
                    if let Some(color) = color {
                        self.used(color);
                    }
                    true
                }
                None => true,
            },
            Drag::Moving { .. } | Drag::Resizing { .. } => before != self.shapes,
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

    /// Carry out a command.  `true` when it changed anything: the shapes,
    /// or what the next one is drawn with.
    pub fn apply(&mut self, command: EditCommand) -> bool {
        let before = self.tools;
        let was_open = self.palette_open;
        match command {
            EditCommand::Undo => return self.undo(),
            EditCommand::Redo => return self.redo(),
            EditCommand::Delete => return self.delete_selected(),
            EditCommand::Back => {
                // An open popover closes first.
                return std::mem::take(&mut self.palette_open);
            }
            EditCommand::TogglePalette => {
                self.palette_open = !self.palette_open;
                return true;
            }
            EditCommand::SetColor(color) => {
                self.palette_open = false;
                self.set_color(color);
            }
            EditCommand::Pick { copy } => {
                let Some(color) = self.color_under_pointer() else {
                    return false;
                };
                self.palette_open = false;
                self.set_color(color);
                self.used(color);
                if copy {
                    self.copied = Some(color);
                }
            }
            EditCommand::Type(ch) => {
                return self.edit_text(|text| {
                    text.push(ch);
                    true
                });
            }
            EditCommand::Erase => return self.edit_text(|text| text.pop().is_some()),
            EditCommand::FinishText => return self.finish_text(),
            EditCommand::Tool(tool) => {
                self.finish_text();
                self.tools.tool = tool;
                self.slider_follows_tool = true;
            }
            EditCommand::ToggleFill => self.tools.fill = !self.tools.fill,
            EditCommand::NextColor | EditCommand::PrevColor => {
                let n = self.palette.len();
                let step = if command == EditCommand::NextColor {
                    1
                } else {
                    n - 1
                };
                self.color_index = (self.color_index + step) % n;
                self.tools.color = self.palette[self.color_index];
            }
            EditCommand::Wider => self.tools.width = (self.tools.width + 1).min(MAX_WIDTH),
            EditCommand::Narrower => {
                self.tools.width = self.tools.width.saturating_sub(1).max(MIN_WIDTH)
            }
            EditCommand::CycleWidth => {
                self.tools.width = WIDTHS
                    .into_iter()
                    .find(|&w| w > self.tools.width)
                    .unwrap_or(WIDTHS[0]);
            }
            EditCommand::Strength(strength) => {
                let Some(style) = self.slider_style() else {
                    return false;
                };
                self.tools.strengths.set(style, strength);
                let changed = self.restrength_selected(style, self.tools.strengths.get(style));
                return changed || self.tools != before;
            }
        }
        // The text being typed takes the new colour and size.
        if let Some((index, _)) = self.typing {
            let (color, width) = (self.tools.color, self.tools.width);
            let shape = &self.shapes[index];
            if (shape.color, shape.width) != (color, width) {
                let old = shape.clone();
                self.shapes[index].color = color;
                self.shapes[index].width = width;
                let damage: Vec<Rect> = old
                    .damage()
                    .into_iter()
                    .chain(self.shapes[index].damage())
                    .collect();
                self.changed(damage);
            }
        }
        self.tools != before || self.palette_open != was_open || self.copied.is_some()
    }

    /// Change the text being typed with `edit`, which tells whether it did.
    fn edit_text(&mut self, edit: impl FnOnce(&mut String) -> bool) -> bool {
        let Some((index, _)) = self.typing else {
            return false;
        };
        let old = self.shapes[index].clone();
        let ShapeKind::Text { text, .. } = &mut self.shapes[index].kind else {
            return false;
        };
        if !edit(text) {
            return false;
        }
        let damage: Vec<Rect> = old
            .damage()
            .into_iter()
            .chain(self.shapes[index].damage())
            .collect();
        self.changed(damage);
        true
    }

    /// Stop typing: the text is a step to undo, or gone if it is empty.
    /// `false` when no text was being typed.
    fn finish_text(&mut self) -> bool {
        let Some((index, before)) = self.typing.take() else {
            return false;
        };
        self.select(None);
        let empty =
            matches!(&self.shapes[index].kind, ShapeKind::Text { text, .. } if text.is_empty());
        // The caret goes.
        let damage = self.shapes[index].damage();
        if empty {
            self.shapes.remove(index);
        } else {
            self.undo.push(before);
            self.redo.clear();
        }
        self.changed(damage);
        true
    }

    pub fn undo(&mut self) -> bool {
        self.cancel_drag();
        self.finish_text();
        let Some(shapes) = self.undo.pop() else {
            return false;
        };
        let current = self.replace(shapes);
        self.redo.push(current);
        true
    }

    pub fn redo(&mut self) -> bool {
        self.cancel_drag();
        self.finish_text();
        let Some(shapes) = self.redo.pop() else {
            return false;
        };
        let current = self.replace(shapes);
        self.undo.push(current);
        true
    }

    pub fn delete_selected(&mut self) -> bool {
        self.cancel_drag();
        if let Some((_, before)) = self.typing.take() {
            self.replace(before);
            return true;
        }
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
        // Past the first change the steps can show other numbers.
        let mut renumbered = false;
        for i in 0..len {
            let (a, b) = (old.get(i), self.shapes.get(i));
            let is_step = |s: &Shape| matches!(s.kind, ShapeKind::Step { .. });
            if a != b || (renumbered && (a.is_some_and(is_step) || b.is_some_and(is_step))) {
                renumbered = true;
                rects.extend(a.into_iter().chain(b).flat_map(Shape::damage));
            }
        }
        self.changed(rects);
        old
    }

    /// Draw the selected box at `strength`, when it is a `style` box at
    /// another.  Changes in a row make one step to undo.
    fn restrength_selected(&mut self, style: Redaction, strength: u32) -> bool {
        let Some(index) = self.selected else {
            return false;
        };
        let shape = &self.shapes[index];
        let ShapeKind::Redact { style: s, .. } = shape.kind else {
            return false;
        };
        if s != style || shape.strength() == Some(strength) {
            return false;
        }
        // Nothing else has shown since the last change to this box.
        if self.restrength != Some((index, self.revision)) {
            self.undo.push(self.shapes.clone());
            self.redo.clear();
        }
        let new = shape.clone().with_strength(strength);
        let damage: Vec<Rect> = shape.damage().into_iter().chain(new.damage()).collect();
        self.shapes[index] = new;
        self.changed(damage);
        self.restrength = Some((index, self.revision));
        true
    }

    fn select(&mut self, index: Option<usize>) {
        if self.selected == index {
            return;
        }
        self.slider_follows_tool = false;
        // The frame goes round the shape's bounds.
        let frames = [self.selected, index]
            .into_iter()
            .flatten()
            .filter_map(|i| self.shapes.get(i))
            .flat_map(|shape| self.frame_damage(shape))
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

    /// The shapes rasterized for `annotations`, redrawn only when they or
    /// the area changed.  The layer covers the crop's whole area, as the
    /// export does: tiny-skia clips a path that crosses its pixmap's edge,
    /// which moves its antialiasing, so any other layer would not match.
    fn layer_for<'a>(
        &self,
        layer: &'a mut Option<Layer>,
        annotations: &Annotations,
    ) -> Option<&'a Layer> {
        let fresh = layer
            .as_ref()
            .is_some_and(|l| l.revision == self.revision && l.annotations == *annotations);
        if !fresh {
            let Rect { x0, y0, x1, y1 } = annotations.rect;
            let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
            let mut pixmap = match layer.take() {
                Some(l) if (l.pixmap.width(), l.pixmap.height()) == (w, h) => {
                    let mut pixmap = l.pixmap;
                    pixmap.fill(tiny_skia::Color::TRANSPARENT);
                    pixmap
                }
                _ => Pixmap::new(w, h)?,
            };
            let (sx, sy) = scale_of(annotations);
            rasterize(
                &self.shapes,
                &mut pixmap,
                Transform::from_scale(sx, sy),
                self.redactor.borrow_mut().as_mut(),
            );
            *layer = Some(Layer {
                revision: self.revision,
                annotations: *annotations,
                pixmap,
            });
        }
        layer.as_ref()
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
        if !self.shapes.is_empty() {
            let mut layer = self.layer.borrow_mut();
            let layer = self.layer_for(&mut layer, annotations);
            if let Some(layer) = layer {
                let a = annotations.rect;
                render::blit_argb(
                    pixels,
                    width,
                    height,
                    &layer.pixmap,
                    a.x0 as i32,
                    a.y0 as i32,
                    region,
                );
            }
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
            let caret = self.typing.as_ref().and(shape.caret());
            let caret = caret.map(|caret| to_buffer(caret, annotations).intersect(&region));
            if let Some(caret) = caret.filter(|caret| !caret.is_empty()) {
                for y in caret.y0..caret.y1 {
                    pixels[y * width + caret.x0..y * width + caret.x1].fill(accent);
                }
            }
            for (_, point) in shape.handles() {
                let square = self.handle_rect(shape, point);
                if square.is_empty() {
                    continue;
                }
                let square = to_buffer(square, annotations).intersect(&region);
                if square.is_empty() {
                    continue;
                }
                for y in square.y0..square.y1 {
                    pixels[y * width + square.x0..y * width + square.x1].fill(accent);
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
    // Redaction comes from the captured pixels themselves.
    let mut redactor = shapes
        .iter()
        .any(|s| matches!(s.kind, ShapeKind::Redact { .. }))
        .then(|| {
            let pixels = image
                .pixels()
                .map(|p| u32::from_be_bytes([0, p[0], p[1], p[2]]))
                .collect();
            let backdrop = Backdrop {
                width: w,
                height: h,
                pixels,
            };
            Redactor::new(backdrop, scale)
        });
    rasterize(
        shapes,
        &mut layer,
        Transform::from_scale(scale.0, scale.1),
        redactor.as_mut(),
    );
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

    #[test]
    fn each_tool_is_picked_by_a_letter_of_its_label() {
        for tool in Tool::ALL {
            let letter = tool.key();
            assert!(
                tool.label().to_ascii_lowercase().contains(letter),
                "{tool:?}"
            );
            let key = Keysym::new(letter as u32);
            assert_eq!(
                edit_key(key, KeyModifiers::default()),
                Some(EditCommand::Tool(tool)),
                "{tool:?}"
            );
        }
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
                y1: 40,
                fill: false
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
        rasterize(&[shape], &mut pixmap, Transform::identity(), None);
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
        editor.press((10, 25));
        assert_eq!(editor.selected(), Some(0));
        editor.motion((30, 35));
        editor.release((40, 45));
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
    fn a_drawn_box_line_or_text_stays_selected_and_a_stroke_or_step_does_not() {
        for tool in Tool::ALL {
            let mut editor = editor();
            editor.apply(EditCommand::Tool(tool));
            draw(&mut editor, (50, 50), (150, 120));
            // A step is placed by a click, so it is not held either.
            let freehand = matches!(tool, Tool::Pen | Tool::Marker | Tool::Step);
            assert_eq!(editor.selected(), (!freehand).then_some(0), "{tool:?}");
        }
    }

    #[test]
    fn a_press_inside_the_selected_shape_moves_it() {
        let mut editor = editor();
        draw(&mut editor, (10, 10), (100, 80));
        editor.press((55, 45));
        editor.release((75, 55));
        assert_eq!(editor.shapes(), &[Shape::rect((30, 20), (120, 90), RED, 4)]);
        // A click on nothing lets go of it; inside a box that is not
        // selected, a press draws a new one.
        editor.press((300, 250));
        editor.release((300, 250));
        assert_eq!(editor.selected(), None);
        editor.press((75, 55));
        editor.release((95, 65));
        assert_eq!(editor.shapes().len(), 2);
    }

    #[test]
    fn a_selected_stroke_is_grabbed_anywhere_in_its_frame() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Pen));
        draw(&mut editor, (10, 10), (100, 100));
        let stroke = editor.shapes()[0].clone();
        editor.press((55, 55));
        editor.release((55, 55));
        assert_eq!(editor.selected(), Some(0));
        editor.press((90, 20));
        editor.release((100, 30));
        assert_eq!(editor.shapes(), &[stroke.translated(10, 10)]);
    }

    #[test]
    fn the_selected_box_resizes_from_its_handles() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Ellipse));
        draw(&mut editor, (10, 10), (100, 80));
        // A corner.
        editor.press((100, 80));
        editor.release((150, 120));
        assert_eq!(
            editor.shapes()[0],
            Shape::ellipse((10, 10), (150, 120), RED, 4)
        );
        // The middle of a side moves that side only.
        editor.press((10, 65));
        editor.release((40, 0));
        assert_eq!(
            editor.shapes()[0],
            Shape::ellipse((40, 10), (150, 120), RED, 4)
        );
        // Past the other side it turns over.
        editor.press((40, 10));
        editor.release((200, 150));
        assert_eq!(
            editor.shapes()[0],
            Shape::ellipse((150, 120), (200, 150), RED, 4)
        );
        assert_eq!(editor.selected(), Some(0));
        // Shift keeps a corner square.
        editor.press((200, 150));
        editor.set_constrain(true);
        editor.release((260, 170));
        assert_eq!(
            editor.shapes()[0],
            Shape::ellipse((150, 120), (260, 230), RED, 4)
        );
        // Each resize is one step.
        for _ in 0..4 {
            assert!(editor.undo());
        }
        assert_eq!(
            editor.shapes()[0],
            Shape::ellipse((10, 10), (100, 80), RED, 4)
        );
    }

    #[test]
    fn a_selected_line_moves_each_end_on_its_own() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Arrow));
        draw(&mut editor, (20, 20), (200, 100));
        editor.press((200, 100));
        editor.release((250, 150));
        assert_eq!(
            editor.shapes()[0],
            Shape::arrow((20, 20), (250, 150), RED, 4)
        );
        editor.press((20, 20));
        editor.release((0, 0));
        assert_eq!(editor.shapes()[0], Shape::arrow((0, 0), (250, 150), RED, 4));
        // The middle of it still moves it whole.
        editor.press((125, 75));
        editor.release((135, 75));
        assert_eq!(
            editor.shapes()[0],
            Shape::arrow((10, 0), (260, 150), RED, 4)
        );
    }

    #[test]
    fn moving_or_resizing_the_selected_shape_repaints_its_frame_and_handles() {
        let (w, h) = (400usize, 300usize);
        let accent = 0xff0a_84ff;
        let annotations = |editor: &Editor| Annotations {
            rect: Rect::new(0, 0, w, h),
            crop: (w as u32, h as u32),
            revision: editor.revision(),
        };
        let full = |editor: &Editor| {
            let mut px = vec![0u32; w * h];
            let a = annotations(editor);
            editor.draw(&mut px, w, h, &a, a.rect, accent);
            px
        };
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Ellipse));
        draw(&mut editor, (50, 50), (250, 200));
        for (from, to) in [((150, 125), (190, 150)), ((290, 225), (330, 280))] {
            let mut px = full(&editor);
            let rev = editor.revision();
            editor.press(from);
            editor.motion(to);
            let a = annotations(&editor);
            for rect in editor.damage_since(rev).unwrap() {
                let rect = to_buffer(rect, &a);
                for y in rect.y0..rect.y1 {
                    px[y * w + rect.x0..y * w + rect.x1].fill(0);
                }
                editor.draw(&mut px, w, h, &a, rect, accent);
            }
            let want = full(&editor);
            let stale = (0..w * h).filter(|&i| px[i] != want[i]).count();
            assert_eq!(stale, 0, "{from:?} -> {to:?}");
            editor.release(to);
        }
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
        let shift = KeyModifiers {
            shift: true,
            ..none
        };
        for (key, tool) in [
            (Keysym::a, Tool::Arrow),
            (Keysym::l, Tool::Line),
            (Keysym::r, Tool::Rect),
            (Keysym::R, Tool::Rect),
            (Keysym::e, Tool::Ellipse),
            (Keysym::p, Tool::Pen),
            (Keysym::m, Tool::Marker),
            (Keysym::x, Tool::Pixelate),
            (Keysym::b, Tool::Blur),
            (Keysym::B, Tool::Blur),
            (Keysym::s, Tool::Spotlight),
        ] {
            assert_eq!(
                edit_key(key, none),
                Some(EditCommand::Tool(tool)),
                "{key:?}"
            );
        }
        assert_eq!(edit_key(Keysym::f, none), Some(EditCommand::ToggleFill));
        assert_eq!(edit_key(Keysym::c, none), Some(EditCommand::NextColor));
        assert_eq!(edit_key(Keysym::C, shift), Some(EditCommand::PrevColor));
        assert_eq!(edit_key(Keysym::w, none), Some(EditCommand::CycleWidth));
        assert_eq!(
            edit_key(Keysym::bracketright, none),
            Some(EditCommand::Wider)
        );
        assert_eq!(
            edit_key(Keysym::bracketleft, none),
            Some(EditCommand::Narrower)
        );
        assert_eq!(edit_key(Keysym::a, ctrl), None);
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
        editor.press((10, 25));
        let grabbed = editor.revision();
        editor.motion((20, 25));
        let moved = Shape::rect((20, 10), (110, 80), RED, 4);
        let damage = editor.damage_since(grabbed).unwrap();
        for band in first.damage().into_iter().chain(moved.damage()) {
            assert!(damage.contains(&band), "{band:?} missing");
        }
        editor.release((20, 25));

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
            Shape::rect((40, 2), (55, 12), 0xff00_80ff, 2).filled(true),
            Shape::ellipse((2, 20), (30, 38), 0xffff_cc00, 3),
            Shape::ellipse((35, 25), (58, 39), 0xc0ff_ffff, 1).filled(true),
            Shape::line((0, 39), (59, 0), 0xff00_0000, 2),
            Shape::arrow((5, 35), (50, 8), 0xffff_ffff, 2),
            Shape::pen(vec![(3, 3), (12, 20), (25, 6), (44, 33)], 0xff80_00ff, 3),
            Shape::marker(vec![(0, 18), (30, 22), (60, 18)], 0xffff_ff00, 3),
            Shape::text((3, 2), "Ab\ncd", 0xff00_80ff, 3),
            Shape::step((45, 25), RED, 2),
            Shape::step((20, 32), 0xffff_ffff, 1),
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

    /// A frozen screen with no two neighbours alike and no smooth run a
    /// blur could leave as it was.
    fn noisy(w: u32, h: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(w, h, |x, y| {
            let mut v = (y * w + x) ^ 0x9e37_79b9;
            v = v.wrapping_mul(0x85eb_ca6b);
            v ^= v >> 13;
            v = v.wrapping_mul(0xc2b2_ae35);
            v ^= v >> 16;
            let [_, r, g, b] = v.to_be_bytes();
            image::Rgba([r, g, b, 255])
        })
    }

    #[test]
    fn an_exported_redaction_keeps_none_of_the_pixels_it_covers() {
        for style in [Redaction::Pixelate, Redaction::Blur] {
            for scale in [1, 2] {
                let frame = noisy(80 * scale, 60 * scale);
                let mut image = frame.clone();
                let shape = Shape::redact((10, 8), (35, 25), style);
                let s = scale as f32;
                export_annotated(&mut image, &[shape], (s, s));
                for y in 0..60 * scale {
                    for x in 0..80 * scale {
                        let inside = (10 * scale..35 * scale).contains(&x)
                            && (8 * scale..25 * scale).contains(&y);
                        let kept = image.get_pixel(x, y) == frame.get_pixel(x, y);
                        assert_eq!(kept, !inside, "{style:?} ×{scale} at ({x}, {y})");
                    }
                }
            }
        }
    }

    #[test]
    fn a_spotlight_dims_everything_outside_its_boxes() {
        let grey = image::Rgba([200, 200, 200, 255]);
        let mut image = image::RgbaImage::from_pixel(80, 60, grey);
        let shapes = [
            Shape::redact((10, 10), (30, 30), Redaction::Spotlight),
            Shape::redact((20, 20), (50, 40), Redaction::Spotlight),
            // Drawn over the dimming, not dimmed by it.
            Shape::rect((60, 5), (75, 15), 0xff00_ff00, 2).filled(true),
        ];
        export_annotated(&mut image, &shapes, (1.0, 1.0));
        for at in [(15, 15), (25, 25), (45, 35)] {
            assert_eq!(*image.get_pixel(at.0, at.1), grey, "{at:?}");
        }
        for at in [(5, 5), (70, 50), (45, 15)] {
            let [r, g, b, _] = image.get_pixel(at.0, at.1).0;
            assert!(r < 120 && r == g && g == b, "{at:?}: {r} {g} {b}");
        }
        assert_eq!(image.get_pixel(67, 10).0, [0, 255, 0, 255]);
    }

    #[test]
    fn a_spotlight_repaints_the_whole_crop() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Spotlight));
        let revision = editor.revision();
        draw(&mut editor, (10, 10), (60, 40));
        let damage = editor.damage_since(revision).unwrap();
        assert!(inside(&damage, (0, 0)) && inside(&damage, (399, 299)));
    }

    #[test]
    fn redactions_on_screen_equal_the_export() {
        let frame = noisy(120, 90);
        let crop = image::imageops::crop_imm(&frame, 20, 30, 60, 40).to_image();
        let backdrop = Backdrop {
            width: 60,
            height: 40,
            pixels: crop
                .pixels()
                .map(|p| u32::from_be_bytes([0, p[0], p[1], p[2]]))
                .collect(),
        };
        let mut editor = Editor::new((60, 40), 6).with_backdrop(backdrop);
        editor.shapes.extend([
            Shape::redact((2, 2), (30, 20), Redaction::Pixelate),
            Shape::redact((28, 15), (58, 38), Redaction::Blur),
            Shape::redact((5, 5), (40, 35), Redaction::Spotlight),
            Shape::rect((10, 25), (50, 35), RED, 3),
        ]);
        let crop_rect = Rect::new(20, 30, 80, 70);
        let annotations = Annotations {
            rect: crop_rect,
            crop: (60, 40),
            revision: editor.revision(),
        };
        let mut overlay = vec![0u32; 120 * 90];
        editor.draw(
            &mut overlay,
            120,
            90,
            &annotations,
            Rect::new(0, 0, 120, 90),
            0,
        );
        let mut exported = crop.clone();
        export_annotated(&mut exported, editor.shapes(), (1.0, 1.0));
        for y in 0..40 {
            for x in 0..60 {
                let under = frame.get_pixel(20 + x, 30 + y).0;
                let over = overlay[(30 + y as usize) * 120 + 20 + x as usize];
                let [_, r, g, b] =
                    render::blend_over(over, [under[0], under[1], under[2]]).to_be_bytes();
                assert_eq!(exported.get_pixel(x, y).0, [r, g, b, 255], "({x}, {y})");
            }
        }
    }

    /// A redactor over `w` × `h` noise at 1:1.
    fn noisy_redactor(w: u32, h: u32) -> Redactor {
        let backdrop = Backdrop {
            width: w,
            height: h,
            pixels: (0..w * h)
                .map(|i| i.wrapping_mul(2_654_435_761) & 0xff_ffff)
                .collect(),
        };
        Redactor::new(backdrop, (1.0, 1.0))
    }

    #[test]
    fn a_wide_blur_is_made_at_a_fraction_of_its_size() {
        let mut redactor = noisy_redactor(400, 300);
        let size = |redactor: &mut Redactor, strength| {
            let patch = redactor
                .patch_at(Redaction::Blur, strength, (0, 0, 400, 300))
                .unwrap();
            let mut used = Vec::new();
            let pixmap = redactor.pixmap(patch, &mut used).unwrap();
            (pixmap.width(), pixmap.height())
        };
        // A narrow one is made whole, a wide one a quarter of its radius
        // smaller each way: the blur takes as long as its pixels.
        assert_eq!(size(&mut redactor, 4), (400, 300));
        assert_eq!(size(&mut redactor, 32), (50, 38));
    }

    #[test]
    #[ignore = "times a screen-sized blur against its budget; run with --release"]
    fn a_screen_sized_blur_fits_its_budget() {
        let (w, h) = (3840, 2160);
        let mut redactor = noisy_redactor(w, h);
        let mut pixmap = Pixmap::new(w, h).unwrap();
        let start = std::time::Instant::now();
        for strength in 25..=32 {
            let shape = Shape::redact((0, 0), (w as i32, h as i32), Redaction::Blur)
                .with_strength(strength);
            rasterize(
                &[shape],
                &mut pixmap,
                Transform::identity(),
                Some(&mut redactor),
            );
        }
        let each = start.elapsed() / 8;
        eprintln!("{w}×{h} blur: {each:?}");
        assert!(
            each <= std::time::Duration::from_millis(25),
            "took {each:?}"
        );
    }

    #[test]
    fn a_repaint_clear_of_the_caret_leaves_it_alone() {
        let (w, h) = (400usize, 300usize);
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((50, 60));
        editor.release((50, 60));
        type_text(&mut editor, "Hi");
        let a = Annotations {
            rect: Rect::new(0, 0, w, h),
            crop: (w as u32, h as u32),
            revision: editor.revision(),
        };
        let mut px = vec![0u32; w * h];
        // Overlaps the text's frame, not its caret.
        let clip = Rect::new(0, 0, 52, 300);
        editor.draw(&mut px, w, h, &a, clip, 0xff0a_84ff);
        assert!(px.iter().enumerate().all(|(i, &p)| p == 0 || i % w < 52));
    }

    #[test]
    #[ignore = "times keystrokes into a text against their budget; run with --release"]
    fn a_keystroke_into_a_text_fits_its_budget() {
        let (w, h) = (3840usize, 2160usize);
        let mut editor = Editor::new((w as u32, h as u32), 6);
        for i in 0..20 {
            let at = (100 + 150 * i, 200);
            draw(&mut editor, at, (at.0 + 120, at.1 + 400));
        }
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((200, 900));
        editor.release((200, 900));
        let mut px = vec![0u32; w * h];
        let mut times = Vec::new();
        for c in "The quick brown fox jumps over the lazy dog\nand types on".chars() {
            let rev = editor.revision();
            let start = std::time::Instant::now();
            editor.apply(EditCommand::Type(c));
            let a = Annotations {
                rect: Rect::new(0, 0, w, h),
                crop: (w as u32, h as u32),
                revision: editor.revision(),
            };
            for rect in editor.damage_since(rev).unwrap() {
                editor.draw(&mut px, w, h, &a, to_buffer(rect, &a), 0xff0a_84ff);
            }
            times.push(start.elapsed());
        }
        times.sort();
        let p95 = times[times.len() * 95 / 100];
        eprintln!("{w}×{h} keystroke p95: {p95:?}");
        assert!(p95 <= std::time::Duration::from_millis(16), "took {p95:?}");
    }

    #[test]
    fn without_a_backdrop_a_redaction_shows_opaque() {
        let editor = {
            let mut e = Editor::new((60, 40), 6);
            e.shapes
                .push(Shape::redact((2, 2), (30, 20), Redaction::Blur));
            e
        };
        let annotations = Annotations {
            rect: Rect::new(0, 0, 60, 40),
            crop: (60, 40),
            revision: editor.revision(),
        };
        let mut overlay = vec![0u32; 60 * 40];
        editor.draw(
            &mut overlay,
            60,
            40,
            &annotations,
            Rect::new(0, 0, 60, 40),
            0,
        );
        assert_eq!(overlay[10 * 60 + 10] >> 24, 0xff);
    }

    #[test]
    fn a_redaction_box_moves_and_resizes_like_a_rect() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Pixelate));
        draw(&mut editor, (10, 10), (60, 40));
        assert_eq!(
            editor.shapes(),
            [Shape::redact((10, 10), (60, 40), Redaction::Pixelate)]
        );
        // Grabbed anywhere inside, as it covers what it hides.
        assert_eq!(editor.shape_at((35, 25)), Some(0));
        editor.press((35, 25));
        editor.release((45, 30));
        assert_eq!(
            editor.shapes(),
            [Shape::redact((20, 15), (70, 45), Redaction::Pixelate)]
        );
        editor.press((70, 45));
        editor.release((90, 60));
        assert_eq!(
            editor.shapes(),
            [Shape::redact((20, 15), (90, 60), Redaction::Pixelate)]
        );
    }

    #[test]
    fn a_redaction_box_is_drawn_at_its_tools_strength() {
        let mut editor = editor().with_strengths(Strengths {
            pixelate: 20,
            blur: 3,
        });
        editor.apply(EditCommand::Tool(Tool::Pixelate));
        assert_eq!(editor.tools().redaction, Some(Redaction::Pixelate));
        draw(&mut editor, (10, 10), (60, 40));
        editor.apply(EditCommand::Tool(Tool::Blur));
        assert_eq!(editor.tools().redaction, Some(Redaction::Blur));
        editor.apply(EditCommand::Strength(5));
        draw(&mut editor, (100, 100), (160, 140));
        let strengths: Vec<_> = editor.shapes().iter().map(Shape::strength).collect();
        // The pixelate box was not selected when the blur's strength changed.
        assert_eq!(strengths, [Some(20), Some(5)]);
        assert_eq!(editor.tools().strengths.blur, 5);
    }

    #[test]
    fn strength_is_kept_within_its_range() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Blur));
        editor.apply(EditCommand::Strength(999));
        assert_eq!(
            editor.tools().strengths.blur,
            *Strengths::range(Redaction::Blur).end()
        );
        editor.apply(EditCommand::Tool(Tool::Pixelate));
        editor.apply(EditCommand::Strength(0));
        assert_eq!(
            editor.tools().strengths.pixelate,
            *Strengths::range(Redaction::Pixelate).start()
        );
        let shape = Shape::redact((0, 0), (5, 5), Redaction::Spotlight).with_strength(9);
        assert_eq!(shape.strength(), Some(0));
    }

    #[test]
    fn strength_changes_the_selected_box_in_one_undo_step() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Blur));
        draw(&mut editor, (10, 10), (60, 40));
        assert_eq!(editor.selected(), Some(0));
        let revision = editor.revision();
        for strength in [12, 16, 20] {
            assert!(editor.apply(EditCommand::Strength(strength)));
        }
        assert_eq!(editor.shapes()[0].strength(), Some(20));
        // Its box is repainted.
        let damage = editor.damage_since(revision).unwrap();
        assert!(inside(&damage, (35, 25)));
        // Setting it again changes nothing.
        assert!(!editor.apply(EditCommand::Strength(20)));
        assert!(editor.undo());
        assert_eq!(
            editor.shapes()[0].strength(),
            Some(Strengths::default().blur)
        );
        assert!(editor.undo());
        assert!(editor.shapes().is_empty());
    }

    #[test]
    fn selecting_a_box_points_the_slider_at_its_style() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Pixelate));
        draw(&mut editor, (10, 10), (60, 40));
        editor.apply(EditCommand::Tool(Tool::Blur));
        draw(&mut editor, (100, 100), (160, 140));
        assert_eq!(editor.tools().redaction, Some(Redaction::Blur));
        editor.press((35, 25));
        editor.release((35, 25));
        assert_eq!(editor.selected(), Some(0));
        assert_eq!(editor.tools().redaction, Some(Redaction::Pixelate));
        editor.apply(EditCommand::Strength(30));
        assert_eq!(editor.shapes()[0].strength(), Some(30));
        assert_eq!(
            editor.shapes()[1].strength(),
            Some(Strengths::default().blur)
        );
    }

    #[test]
    fn the_slider_is_offered_only_for_a_blur_or_pixelate() {
        let mut editor = editor();
        // Drawing a rectangle there is nothing for it to set.
        assert_eq!(editor.tools().redaction, None);
        assert!(!editor.apply(EditCommand::Strength(20)));
        assert_eq!(editor.tools().strengths, Strengths::default());
        editor.apply(EditCommand::Tool(Tool::Spotlight));
        assert_eq!(editor.tools().redaction, None);
        editor.apply(EditCommand::Tool(Tool::Pixelate));
        assert_eq!(editor.tools().redaction, Some(Redaction::Pixelate));
        editor.apply(EditCommand::Tool(Tool::Blur));
        assert_eq!(editor.tools().redaction, Some(Redaction::Blur));
        // A selected blur box keeps it whatever the tool.
        draw(&mut editor, (10, 10), (60, 40));
        editor.apply(EditCommand::Tool(Tool::Rect));
        assert_eq!(editor.selected(), Some(0));
        assert_eq!(editor.tools().redaction, Some(Redaction::Blur));
        // And it goes with the selection.
        editor.press((300, 300));
        editor.release((300, 300));
        assert_eq!(editor.selected(), None);
        assert_eq!(editor.tools().redaction, None);
    }

    #[test]
    fn a_stronger_redaction_exports_differently() {
        for style in [Redaction::Pixelate, Redaction::Blur] {
            let frame = noisy(80, 60);
            let export = |strength| {
                let mut image = frame.clone();
                let shape = Shape::redact((10, 8), (60, 50), style).with_strength(strength);
                export_annotated(&mut image, &[shape], (1.0, 1.0));
                image
            };
            assert_ne!(export(2), export(20), "{style:?}");
        }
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
            session_key(Keysym::z, ctrl, false),
            Some(SessionCommand::Edit(EditCommand::Undo))
        );
        assert_eq!(
            session_key(Keysym::Escape, none, false),
            Some(SessionCommand::Edit(EditCommand::Back))
        );
        assert_eq!(
            session_key(Keysym::Return, none, false),
            Some(SessionCommand::Capture)
        );
        assert_eq!(session_key(Keysym::space, none, false), None);
        // F3 pins the annotated capture, even while typing.
        assert_eq!(
            session_key(Keysym::F3, none, false),
            Some(SessionCommand::Pin)
        );
        assert_eq!(
            session_key(Keysym::F3, none, true),
            Some(SessionCommand::Pin)
        );
        assert_eq!(
            session_key(Keysym::e, none, false),
            Some(SessionCommand::Edit(EditCommand::Tool(Tool::Ellipse)))
        );
        assert_eq!(session_key(Keysym::q, none, false), None);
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

    /// Every pixel `shapes` paint on a `w` × `h` canvas.
    fn painted(shapes: &[Shape], w: u32, h: u32) -> Vec<(usize, usize, u8)> {
        let mut pixmap = Pixmap::new(w, h).unwrap();
        rasterize(shapes, &mut pixmap, Transform::identity(), None);
        pixmap
            .pixels()
            .iter()
            .enumerate()
            .filter(|(_, px)| px.alpha() > 0)
            .map(|(i, px)| (i % w as usize, i / w as usize, px.alpha()))
            .collect()
    }

    fn inside(rects: &[Rect], (x, y): (usize, usize)) -> bool {
        rects
            .iter()
            .any(|r| (r.x0..r.x1).contains(&x) && (r.y0..r.y1).contains(&y))
    }

    fn one_of_each() -> Vec<Shape> {
        vec![
            Shape::rect((10, 10), (50, 40), RED, 3),
            Shape::rect((60, 10), (100, 40), RED, 3).filled(true),
            Shape::ellipse((10, 50), (50, 85), RED, 3),
            Shape::ellipse((60, 50), (110, 85), RED, 2).filled(true),
            Shape::line((5, 5), (115, 60), RED, 5),
            Shape::arrow((110, 85), (20, 20), RED, 3),
            Shape::pen(
                vec![(5, 80), (30, 60), (31, 61), (70, 88), (115, 5)],
                RED,
                4,
            ),
            Shape::marker(vec![(10, 30), (60, 32), (110, 30)], RED, 4),
        ]
    }

    #[test]
    fn every_tool_draws_inside_its_damage_and_bounds() {
        for shape in one_of_each() {
            let px = painted(std::slice::from_ref(&shape), 120, 90);
            assert!(px.len() > 20, "{:?} drew {} pixels", shape.kind, px.len());
            let damage = shape.damage();
            let bounds = [shape.bounds()];
            for &(x, y, _) in &px {
                assert!(
                    inside(&damage, (x, y)),
                    "{:?}: ({x}, {y}) undamaged",
                    shape.kind
                );
                assert!(
                    inside(&bounds, (x, y)),
                    "{:?}: ({x}, {y}) out of bounds",
                    shape.kind
                );
            }
        }
    }

    #[test]
    fn long_strokes_damage_strips_not_their_whole_box() {
        let shapes = [
            Shape::ellipse((10, 10), (390, 290), RED, 4),
            Shape::line((0, 0), (400, 300), RED, 4),
            Shape::pen(vec![(0, 0), (400, 300), (0, 300)], RED, 4),
        ];
        for shape in shapes {
            let area: usize = shape.damage().iter().map(Rect::area).sum();
            assert!(
                area < shape.bounds().area() / 2,
                "{:?}: {area} of {}",
                shape.kind,
                shape.bounds().area()
            );
            let damage = shape.damage();
            for (x, y, _) in painted(std::slice::from_ref(&shape), 400, 300) {
                assert!(inside(&damage, (x, y)), "{:?}: ({x}, {y})", shape.kind);
            }
        }
    }

    #[test]
    fn big_shapes_damage_a_bounded_number_of_strips() {
        // A frame that damages more than the overlay's limit repaints the
        // whole screen, so a big shape's damage must stay a few strips.
        let (w, h) = (2000, 1500);
        let zigzag: Vec<(i32, i32)> = (0..200)
            .map(|i| (i * 10, if i % 2 == 0 { 20 } else { 1480 }))
            .collect();
        let shapes = [
            Shape::ellipse((10, 10), (1990, 1490), RED, 4),
            Shape::ellipse((300, 400), (1300, 1000), RED, 4),
            Shape::line((0, 0), (2000, 1500), RED, 4),
            Shape::arrow((1990, 1490), (5, 5), RED, 6),
            Shape::pen(zigzag.clone(), RED, 4),
            Shape::marker(zigzag, RED, 8),
        ];
        for shape in shapes {
            let damage = shape.damage();
            assert!(
                damage.len() <= MAX_DAMAGE_PIECES + 1,
                "{:?}: {} rects",
                shape.kind,
                damage.len()
            );
            for (x, y, _) in painted(std::slice::from_ref(&shape), w, h) {
                assert!(inside(&damage, (x, y)), "{:?}: ({x}, {y})", shape.kind);
            }
        }
        let mid = Shape::ellipse((300, 400), (1300, 1000), RED, 4);
        let area: usize = mid.damage().iter().map(Rect::area).sum();
        assert!(area < (w * h / 8) as usize, "{area}");
    }

    #[test]
    fn fill_paints_the_inside_of_rects_and_ellipses() {
        let at = |shape: Shape, p: (usize, usize)| {
            painted(&[shape], 120, 90)
                .iter()
                .any(|&(x, y, _)| (x, y) == p)
        };
        assert!(!at(Shape::rect((10, 10), (50, 40), RED, 3), (30, 25)));
        assert!(at(
            Shape::rect((10, 10), (50, 40), RED, 3).filled(true),
            (30, 25)
        ));
        assert!(!at(Shape::ellipse((10, 10), (50, 40), RED, 3), (30, 25)));
        assert!(at(
            Shape::ellipse((10, 10), (50, 40), RED, 3).filled(true),
            (30, 25)
        ));
        // An ellipse leaves its box's corners alone.
        assert!(!at(
            Shape::ellipse((10, 10), (50, 40), RED, 3).filled(true),
            (12, 12)
        ));
        // Fill means nothing to a line.
        assert_eq!(
            Shape::line((1, 1), (9, 9), RED, 2).filled(true),
            Shape::line((1, 1), (9, 9), RED, 2)
        );
    }

    #[test]
    fn an_arrow_has_a_head_where_it_ends() {
        let arrow = painted(&[Shape::arrow((10, 45), (110, 45), RED, 3)], 120, 90);
        let line = painted(&[Shape::line((10, 45), (110, 45), RED, 3)], 120, 90);
        let near_tip = |px: &[(usize, usize, u8)]| px.iter().any(|&(x, y, _)| x == 99 && y == 49);
        assert!(near_tip(&arrow));
        assert!(!near_tip(&line));
        // No head at the tail.
        assert!(!arrow.iter().any(|&(x, y, _)| x == 14 && y == 50));
    }

    #[test]
    fn the_marker_is_a_wide_translucent_stroke() {
        let marker = Shape::marker(vec![(10, 45), (110, 45)], RED, 4);
        assert!(marker.width > 4);
        let alpha = (marker.color >> 24) as u8;
        assert!(alpha > 0 && alpha < 160, "{alpha:#x}");
        assert_eq!(marker.color & 0x00ff_ffff, RED & 0x00ff_ffff);
        let px = painted(&[marker], 120, 90);
        assert!(px.iter().all(|&(_, _, a)| a <= alpha));
        assert!(px.iter().any(|&(x, y, _)| (x, y) == (60, 45 + 5)));
    }

    #[test]
    fn shift_makes_squares() {
        let crop = (400, 300);
        assert_eq!(square((10, 10), (50, 30), crop), (50, 50));
        assert_eq!(square((100, 100), (60, 130), crop), (60, 140));
        assert_eq!(square((100, 100), (100, 100), crop), (100, 100));
        // Kept inside the crop: the side shrinks to the room there is.
        assert_eq!(square((10, 10), (50, 300), (400, 100)), (100, 100));
        assert_eq!(square((390, 10), (100, 50), crop), (100, 300));
    }

    #[test]
    fn shift_snaps_lines_to_45_degrees() {
        let crop = (400, 300);
        assert_eq!(snap45((10, 10), (100, 14), crop), (100, 10));
        assert_eq!(snap45((10, 10), (12, 90), crop), (10, 90));
        assert_eq!(snap45((10, 10), (60, 50), crop), (55, 55));
        assert_eq!(snap45((100, 100), (60, 140), crop), (60, 140));
        assert_eq!(snap45((100, 100), (130, 50), crop), (140, 60));
        // A diagonal stops at the crop's edge.
        assert_eq!(snap45((10, 10), (200, 95), (400, 100)), (100, 100));
    }

    #[test]
    fn holding_shift_constrains_the_shape_being_drawn() {
        let mut editor = editor();
        editor.press((10, 10));
        editor.motion((50, 30));
        editor.set_constrain(true);
        assert_eq!(editor.shapes()[0], Shape::rect((10, 10), (50, 50), RED, 4));
        editor.set_constrain(false);
        assert_eq!(editor.shapes()[0], Shape::rect((10, 10), (50, 30), RED, 4));
        editor.release((50, 30));

        editor.apply(EditCommand::Tool(Tool::Line));
        editor.set_constrain(true);
        editor.press((100, 100));
        editor.release((200, 108));
        assert_eq!(
            editor.shapes()[1],
            Shape::line((100, 100), (200, 100), RED, 4)
        );
    }

    #[test]
    fn the_pen_follows_the_pointer_and_damages_each_new_piece() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Pen));
        editor.press((10, 10));
        editor.motion((20, 15));
        editor.motion((20, 15));
        editor.motion((200, 150));
        let before = editor.revision();
        editor.motion((205, 150));
        let damage = editor.damage_since(before).unwrap();
        let area: usize = damage.iter().map(Rect::area).sum();
        assert!(area < 400, "{area}");
        editor.release((205, 150));
        assert_eq!(
            editor.shapes()[0].kind,
            ShapeKind::Pen {
                points: vec![(10, 10), (20, 15), (200, 150), (205, 150)]
            }
        );
        // Moving it moves every point.
        editor.press((110, 82));
        editor.release((120, 92));
        assert_eq!(
            editor.shapes()[0].kind,
            ShapeKind::Pen {
                points: vec![(20, 20), (30, 25), (210, 160), (215, 160)]
            }
        );
        assert!(editor.can_undo());
    }

    #[test]
    fn each_tool_is_hit_on_what_it_draws() {
        let line = Shape::line((10, 10), (110, 10), RED, 2);
        assert!(line.hit((60, 14), 4));
        assert!(!line.hit((60, 30), 4));
        assert!(!line.hit((130, 10), 4));
        let ellipse = Shape::ellipse((10, 10), (110, 70), RED, 2);
        assert!(ellipse.hit((110, 40), 4));
        assert!(ellipse.hit((60, 12), 4));
        assert!(!ellipse.hit((60, 40), 4));
        assert!(!ellipse.hit((14, 14), 4));
        assert!(ellipse.clone().filled(true).hit((60, 40), 4));
        assert!(
            Shape::rect((10, 10), (110, 70), RED, 2)
                .filled(true)
                .hit((60, 40), 4)
        );
        let pen = Shape::pen(vec![(10, 10), (50, 50), (90, 10)], RED, 2);
        assert!(pen.hit((70, 31), 4));
        assert!(!pen.hit((50, 20), 4));
        let arrow = Shape::arrow((10, 10), (110, 10), RED, 2);
        assert!(arrow.hit((105, 10), 4));
    }

    #[test]
    fn tool_settings_shape_the_next_drawing() {
        let mut editor = editor().with_palette(vec![RED, 0xff00_ff00]);
        assert_eq!(editor.tools().tool, Tool::Rect);
        assert!(editor.apply(EditCommand::Tool(Tool::Ellipse)));
        assert!(editor.apply(EditCommand::ToggleFill));
        assert!(editor.apply(EditCommand::NextColor));
        assert_eq!(editor.tools().color, 0xff00_ff00);
        assert!(editor.apply(EditCommand::Wider));
        assert_eq!(editor.tools().width, DEFAULT_WIDTH + 1);
        draw(&mut editor, (10, 10), (60, 40));
        assert_eq!(
            editor.shapes()[0],
            Shape::ellipse((10, 10), (60, 40), 0xff00_ff00, 5).filled(true)
        );
        // Colours wrap both ways.
        editor.apply(EditCommand::NextColor);
        assert_eq!(editor.tools().color, RED);
        editor.apply(EditCommand::PrevColor);
        assert_eq!(editor.tools().color, 0xff00_ff00);
        // The width stays in range.
        for _ in 0..100 {
            editor.apply(EditCommand::Narrower);
        }
        assert_eq!(editor.tools().width, MIN_WIDTH);
        for _ in 0..100 {
            editor.apply(EditCommand::Wider);
        }
        assert_eq!(editor.tools().width, MAX_WIDTH);
        assert!(!editor.apply(EditCommand::Wider));
        // Cycling goes to the next preset up, then round.
        editor.apply(EditCommand::CycleWidth);
        assert_eq!(editor.tools().width, WIDTHS[0]);
        editor.apply(EditCommand::CycleWidth);
        assert_eq!(editor.tools().width, WIDTHS[1]);
        // Settings leave the shapes alone.
        assert_eq!(editor.shapes()[0].width, 5);
    }

    #[test]
    fn the_palette_starts_with_the_theme_accent() {
        let colors = crate::appearance::ColorSet::built_in();
        let palette = palette(&colors);
        let (r, g, b, _) = colors.accent;
        assert_eq!(palette[0], u32::from_be_bytes([255, r, g, b]));
        assert!(palette.contains(&DEFAULT_COLOR));
        for (i, c) in palette.iter().enumerate() {
            assert_eq!(c >> 24, 0xff);
            assert!(!palette[i + 1..].contains(c), "{c:#x} twice");
        }
        let editor = Editor::new((10, 10), 1).with_palette(palette.clone());
        assert_eq!(editor.tools().color, palette[0]);
        // No palette leaves the default.
        let editor = Editor::new((10, 10), 1).with_palette(Vec::new());
        assert_eq!(editor.tools().color, DEFAULT_COLOR);
    }

    /// Type `text` into the editor, a key at a time.
    fn type_text(editor: &mut Editor, text: &str) {
        for ch in text.chars() {
            assert!(editor.apply(EditCommand::Type(ch)), "{ch:?}");
        }
    }

    #[test]
    fn keys_type_into_the_text_being_written() {
        let none = KeyModifiers::default();
        let ctrl = KeyModifiers { ctrl: true, ..none };
        let shift = KeyModifiers {
            shift: true,
            ..none
        };
        let typing = |key, modifiers| session_key(key, modifiers, true);
        let edit = |command| Some(SessionCommand::Edit(command));
        // Letters type, rather than pick a tool.
        assert_eq!(typing(Keysym::a, none), edit(EditCommand::Type('a')));
        assert_eq!(typing(Keysym::A, shift), edit(EditCommand::Type('A')));
        assert_eq!(typing(Keysym::_1, none), edit(EditCommand::Type('1')));
        assert_eq!(typing(Keysym::space, none), edit(EditCommand::Type(' ')));
        assert_eq!(
            typing(Keysym::bracketleft, none),
            edit(EditCommand::Type('['))
        );
        // Return starts a new line rather than capturing; Escape finishes.
        assert_eq!(typing(Keysym::Return, none), edit(EditCommand::Type('\n')));
        assert_eq!(typing(Keysym::BackSpace, none), edit(EditCommand::Erase));
        assert_eq!(typing(Keysym::Escape, none), edit(EditCommand::FinishText));
        // The history keys still work; other keys do nothing.
        assert_eq!(typing(Keysym::z, ctrl), edit(EditCommand::Undo));
        assert_eq!(typing(Keysym::a, ctrl), None);
        assert_eq!(typing(Keysym::Left, none), None);
        // Not typing, the same keys do what they always did.
        assert_eq!(
            session_key(Keysym::t, none, false),
            edit(EditCommand::Tool(Tool::Text))
        );
        assert_eq!(
            session_key(Keysym::n, none, false),
            edit(EditCommand::Tool(Tool::Step))
        );
        assert_eq!(
            session_key(Keysym::Return, none, false),
            Some(SessionCommand::Capture)
        );
    }

    #[test]
    fn a_click_with_the_text_tool_starts_typing_there() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        assert!(!editor.is_typing());
        editor.press((50, 60));
        editor.release((50, 60));
        assert!(editor.is_typing());
        type_text(&mut editor, "Hi");
        assert_eq!(
            editor.shapes()[0].kind,
            ShapeKind::Text {
                at: (50, 60),
                text: "Hi".into()
            }
        );
        assert_eq!(editor.shapes()[0].color, RED);
        assert!(editor.apply(EditCommand::Erase));
        assert!(editor.apply(EditCommand::FinishText));
        assert!(!editor.is_typing());
        assert_eq!(
            editor.shapes()[0].kind,
            ShapeKind::Text {
                at: (50, 60),
                text: "H".into()
            }
        );
        // Not typing, the text keys do nothing.
        assert!(!editor.apply(EditCommand::Type('x')));
        assert!(!editor.apply(EditCommand::Erase));
    }

    #[test]
    fn text_bounds_grow_with_its_characters_lines_and_size() {
        let bounds = |text: &str, width| Shape::text((10, 20), text, RED, width).bounds();
        let one = bounds("a", DEFAULT_WIDTH);
        let more = bounds("abcd", DEFAULT_WIDTH);
        assert!(more.x1 > one.x1);
        assert_eq!((more.y0, more.y1), (one.y0, one.y1));
        // Each line adds a line's height, and the widest line sets the width.
        let two = bounds("abcd\na", DEFAULT_WIDTH);
        let line = (one.y1 - one.y0) as f32;
        let grown = (two.y1 - two.y0) as f32;
        assert!(grown > line * 1.6 && grown < line * 2.4, "{line} {grown}");
        assert_eq!(two.x1, more.x1);
        // The top left corner is where it was placed.
        assert!(one.x0 <= 10 && one.x0 >= 7 && one.y0 <= 20 && one.y0 >= 17);
        // A wider stroke writes larger.
        let big = bounds("a", DEFAULT_WIDTH * 4);
        assert!(big.y1 - big.y0 > 2 * (one.y1 - one.y0));
        // Even with nothing typed it has a line's height, for the caret.
        let empty = bounds("", DEFAULT_WIDTH);
        assert_eq!(empty.y1 - empty.y0, one.y1 - one.y0);
    }

    #[test]
    fn a_typed_text_is_one_undo_step_and_an_empty_one_is_dropped() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((20, 20));
        editor.release((20, 20));
        type_text(&mut editor, "one\ntwo");
        editor.apply(EditCommand::FinishText);
        assert_eq!(editor.shapes().len(), 1);
        assert!(editor.undo());
        assert!(editor.shapes().is_empty());
        assert!(!editor.can_undo());
        assert!(editor.redo());
        assert_eq!(editor.shapes().len(), 1);
        // Placed, left empty: gone, with nothing to undo.
        let mut editor = self::editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((20, 20));
        editor.release((20, 20));
        assert_eq!(editor.shapes().len(), 1);
        editor.apply(EditCommand::FinishText);
        assert!(editor.shapes().is_empty());
        assert!(!editor.can_undo());
    }

    #[test]
    fn a_click_elsewhere_finishes_the_text_and_starts_another() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((20, 20));
        editor.release((20, 20));
        type_text(&mut editor, "first");
        editor.press((200, 200));
        editor.release((200, 200));
        assert!(editor.is_typing());
        type_text(&mut editor, "second");
        editor.apply(EditCommand::FinishText);
        assert_eq!(editor.shapes().len(), 2);
        // Each text is its own step.
        assert!(editor.undo());
        assert_eq!(editor.shapes().len(), 1);
        // Undo while typing drops the text being typed, and only it.
        editor.press((100, 250));
        editor.release((100, 250));
        type_text(&mut editor, "third");
        assert!(editor.undo());
        assert!(!editor.is_typing());
        assert_eq!(editor.shapes().len(), 1);
    }

    #[test]
    fn the_wheel_resizes_the_text_being_typed() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((20, 20));
        editor.release((20, 20));
        type_text(&mut editor, "Hi");
        let before = editor.shapes()[0].bounds();
        let revision = editor.revision();
        for _ in 0..4 {
            assert!(editor.apply(EditCommand::Wider));
        }
        assert_eq!(editor.shapes()[0].width, DEFAULT_WIDTH + 4);
        let after = editor.shapes()[0].bounds();
        assert!(after.y1 - after.y0 > before.y1 - before.y0);
        // What it covered and covers now are repainted.
        let damage = editor.damage_since(revision).unwrap();
        for rect in [before, after] {
            assert!(
                damage.iter().any(|d| d.intersect(&rect) == rect),
                "{rect:?}"
            );
        }
    }

    #[test]
    fn typing_repaints_the_text() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Text));
        editor.press((20, 20));
        editor.release((20, 20));
        type_text(&mut editor, "ab");
        let revision = editor.revision();
        type_text(&mut editor, "cdef");
        let bounds = editor.shapes()[0].bounds();
        let damage = editor.damage_since(revision).unwrap();
        assert!(damage.iter().any(|d| d.intersect(&bounds) == bounds));
    }

    #[test]
    fn each_click_places_the_next_step_and_a_delete_renumbers() {
        let mut editor = editor();
        editor.apply(EditCommand::Tool(Tool::Step));
        for x in [40, 120, 200] {
            editor.press((x, 50));
            editor.release((x, 50));
        }
        // A rectangle between them does not count.
        editor.apply(EditCommand::Tool(Tool::Rect));
        draw(&mut editor, (10, 150), (60, 200));
        editor.apply(EditCommand::Tool(Tool::Step));
        editor.press((300, 50));
        editor.release((300, 50));
        assert_eq!(
            step_numbers(editor.shapes()),
            [Some(1), Some(2), Some(3), None, Some(4)]
        );
        assert_eq!(editor.shapes()[0].kind, ShapeKind::Step { at: (40, 50) });
        // Delete the second: the ones after it move up one.
        editor.press((120, 50));
        editor.release((120, 50));
        assert_eq!(editor.selected(), Some(1));
        let revision = editor.revision();
        assert!(editor.delete_selected());
        assert_eq!(
            step_numbers(editor.shapes()),
            [Some(1), Some(2), None, Some(3)]
        );
        // The renumbered steps are repainted.
        let damage = editor.damage_since(revision).unwrap();
        for index in [1, 3] {
            let bounds = editor.shapes()[index].bounds();
            assert!(
                damage.iter().any(|d| d.intersect(&bounds) == bounds),
                "{index}"
            );
        }
        assert!(editor.undo());
        assert_eq!(step_numbers(editor.shapes()).iter().flatten().count(), 4);
    }

    #[test]
    fn a_step_is_a_circle_hit_inside_it() {
        let step = Shape::step((100, 100), RED, DEFAULT_WIDTH);
        let r = step_radius(DEFAULT_WIDTH);
        assert!(step.hit((100, 100), 0));
        assert!(step.hit((100 + r - 1, 100), 0));
        assert!(!step.hit((100 + r + 4, 100 + r + 4), 0));
        let b = step.bounds();
        assert!(b.x0 as i32 <= 100 - r && b.x1 as i32 >= 100 + r);
        assert!(step_radius(DEFAULT_WIDTH * 2) > r);
    }

    #[test]
    fn text_and_steps_draw_inside_their_bounds() {
        for shape in [
            Shape::text((10, 10), "Wg\nQ!", RED, 8),
            Shape::step((60, 60), RED, 8),
        ] {
            let mut pixmap = Pixmap::new(160, 160).unwrap();
            rasterize(
                std::slice::from_ref(&shape),
                &mut pixmap,
                Transform::identity(),
                None,
            );
            let b = shape.bounds();
            let mut inside = 0;
            for (i, px) in pixmap.pixels().iter().enumerate() {
                if px.alpha() == 0 {
                    continue;
                }
                let (x, y) = (i % 160, i / 160);
                assert!(
                    (b.x0..b.x1).contains(&x) && (b.y0..b.y1).contains(&y),
                    "{shape:?} paints ({x}, {y}) outside {b:?}"
                );
                inside += 1;
            }
            assert!(inside > 50, "{shape:?}");
        }
    }

    #[test]
    fn a_steps_number_shows_in_a_contrasting_colour() {
        for color in [RED, 0xffff_ffff, 0xff00_0000, 0xffff_cc00] {
            let mut pixmap = Pixmap::new(80, 80).unwrap();
            let step = Shape::step((40, 40), color, 8);
            rasterize(&[step], &mut pixmap, Transform::identity(), None);
            let [_, r, g, b] = color.to_be_bytes();
            let fill = (r, g, b);
            // Some pixels near the middle are not the circle's colour.
            let centre = pixmap.pixel(40, 40).unwrap().demultiply();
            let off = (32..48)
                .flat_map(|y| (32..48).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let p = pixmap.pixel(x, y).unwrap().demultiply();
                    let d = |a: u8, b: u8| a.abs_diff(b) as u32;
                    d(p.red(), fill.0) + d(p.green(), fill.1) + d(p.blue(), fill.2) > 200
                })
                .count();
            assert!(off > 10, "{color:08x}: {off} {centre:?}");
        }
    }
    /// A 4×2 crop whose backdrop is twice as fine, each pixel its own colour.
    fn picking_editor() -> Editor {
        let (w, h) = (8u32, 4u32);
        let pixels = (0..w * h).map(|i| 0x0010_2000 + i).collect();
        Editor::new((4, 2), 6).with_backdrop(Backdrop {
            width: w,
            height: h,
            pixels,
        })
    }

    #[test]
    fn the_eyedropper_picks_the_frozen_pixel_under_the_pointer() {
        let mut editor = picking_editor();
        editor.hover((2, 1));
        assert!(editor.apply(EditCommand::Pick { copy: false }));
        // Crop (2, 1) covers backdrop (4..6, 2..4); its centre is (5, 3).
        assert_eq!(
            editor.tools().color,
            0xff00_0000 | (0x0010_2000 + 3 * 8 + 5)
        );
        assert_eq!(editor.take_copied(), None);
    }

    #[test]
    fn shift_eyedropper_also_hands_over_the_hex_once() {
        let mut editor = picking_editor();
        editor.hover((0, 0));
        assert!(editor.apply(EditCommand::Pick { copy: true }));
        assert_eq!(editor.take_copied(), Some(0xff10_2009));
        assert_eq!(editor.take_copied(), None);
    }

    #[test]
    fn the_eyedropper_needs_the_pointer_on_the_crop_and_a_backdrop() {
        let mut editor = picking_editor();
        let before = editor.tools().color;
        assert!(
            !editor.apply(EditCommand::Pick { copy: true }),
            "no pointer yet"
        );
        editor.hover((4, 1));
        assert!(
            !editor.apply(EditCommand::Pick { copy: true }),
            "off the crop"
        );
        let mut bare = Editor::new((4, 2), 6);
        bare.hover((1, 1));
        assert!(!bare.apply(EditCommand::Pick { copy: false }));
        assert_eq!(editor.tools().color, before);
        assert_eq!(editor.take_copied(), None);
    }

    #[test]
    fn the_i_keys_pick_and_copy() {
        let none = KeyModifiers::default();
        let shift = KeyModifiers {
            shift: true,
            ..none
        };
        assert_eq!(
            edit_key(Keysym::i, none),
            Some(EditCommand::Pick { copy: false })
        );
        assert_eq!(
            edit_key(Keysym::I, shift),
            Some(EditCommand::Pick { copy: true })
        );
        assert_eq!(
            edit_key(Keysym::i, shift),
            Some(EditCommand::Pick { copy: true })
        );
    }

    #[test]
    fn recent_colours_keep_the_last_five_used_newest_first() {
        let mut editor = Editor::new((400, 100), 6);
        assert_eq!(editor.recent_colors(), &[] as &[u32]);
        let colours = [0xff00_0001, 0xff00_0002, 0xff00_0003, 0xff00_0004];
        for (i, &c) in colours
            .iter()
            .chain(&[0xff00_0002, 0xff00_0005, 0xff00_0006])
            .enumerate()
        {
            editor.apply(EditCommand::SetColor(c));
            let x = 10 + 50 * i as i32;
            draw(&mut editor, (x, 5), (x + 5, 50));
        }
        assert_eq!(
            editor.recent_colors(),
            &[
                0xff00_0006,
                0xff00_0005,
                0xff00_0002,
                0xff00_0004,
                0xff00_0003
            ]
        );
    }

    #[test]
    fn a_colour_counts_as_used_once_drawn_with_or_picked() {
        let mut editor = picking_editor();
        editor.apply(EditCommand::SetColor(0xff12_3456));
        assert_eq!(editor.recent_colors(), &[] as &[u32], "set, not used yet");
        editor.hover((0, 0));
        editor.apply(EditCommand::Pick { copy: false });
        assert_eq!(editor.recent_colors(), &[0xff10_2009]);
    }

    #[test]
    fn the_swatch_popover_opens_closes_and_shows_theme_and_recent_colours() {
        let mut editor = Editor::new((100, 100), 6).with_palette(vec![0xff11_1111, 0xff22_2222]);
        assert_eq!(editor.tools().swatches, None);
        assert!(editor.apply(EditCommand::TogglePalette));
        let swatches = editor.tools().swatches.expect("open");
        assert_eq!(swatches.theme(), vec![0xff11_1111, 0xff22_2222]);
        assert_eq!(swatches.recent(), Vec::<u32>::new());
        // Picking a colour closes it, and `c` steps on from that colour.
        assert!(editor.apply(EditCommand::SetColor(0xff22_2222)));
        assert_eq!(editor.tools().swatches, None);
        editor.apply(EditCommand::NextColor);
        assert_eq!(editor.tools().color, 0xff11_1111);
        // Back closes an open popover, and only then leaves.
        editor.apply(EditCommand::TogglePalette);
        assert!(editor.apply(EditCommand::Back));
        assert_eq!(editor.tools().swatches, None);
        assert!(!editor.apply(EditCommand::Back));
    }
}
