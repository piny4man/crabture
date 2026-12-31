//! Text for the editor's text and step shapes, laid out with the bundled
//! font and filled as paths, so that it scales with the rest of the shapes
//! and the export matches the screen.
//!
//! Each glyph's outline is turned into a path once, in font units, and kept:
//! any size draws from it through a transform.

use crate::appearance::BUNDLED_FONT_BYTES;
use ab_glyph::{Font, FontRef, GlyphId, OutlineCurve, PxScale, ScaleFont};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use tiny_skia::{FillRule, Paint, Path, PathBuilder, Pixmap, Transform};

fn font() -> &'static FontRef<'static> {
    static FONT: OnceLock<FontRef<'static>> = OnceLock::new();
    FONT.get_or_init(|| FontRef::try_from_slice(BUNDLED_FONT_BYTES).expect("bundled font parses"))
}

thread_local! {
    /// Glyph outlines as paths in font units, y up; `None` for a blank one.
    static PATHS: RefCell<HashMap<GlyphId, Option<Path>>> = RefCell::new(HashMap::new());
}

/// Run `f` on the path of glyph `id`, made on first use.
fn with_path<R>(id: GlyphId, f: impl FnOnce(Option<&Path>) -> R) -> R {
    PATHS.with(|paths| {
        let mut paths = paths.borrow_mut();
        let path = paths.entry(id).or_insert_with(|| glyph_path(id));
        f(path.as_ref())
    })
}

fn glyph_path(id: GlyphId) -> Option<Path> {
    let outline = font().outline(id)?;
    let mut pb = PathBuilder::new();
    let mut last = None;
    for curve in &outline.curves {
        let (start, end) = match curve {
            OutlineCurve::Line(a, b) | OutlineCurve::Quad(a, _, b) => (*a, *b),
            OutlineCurve::Cubic(a, _, _, b) => (*a, *b),
        };
        if last != Some(start) {
            if last.is_some() {
                pb.close();
            }
            pb.move_to(start.x, start.y);
        }
        match curve {
            OutlineCurve::Line(_, b) => pb.line_to(b.x, b.y),
            OutlineCurve::Quad(_, c, b) => pb.quad_to(c.x, c.y, b.x, b.y),
            OutlineCurve::Cubic(_, c, d, b) => pb.cubic_to(c.x, c.y, d.x, d.y, b.x, b.y),
        }
        last = Some(end);
    }
    if last.is_some() {
        pb.close();
    }
    pb.finish()
}

/// A box as `(x0, y0, x1, y1)`.
pub type Extent = (f32, f32, f32, f32);

/// Text laid out from its top left corner, y down.
#[derive(Clone, Debug)]
pub struct Layout {
    /// Each glyph and where its origin goes: pen x and baseline y.
    glyphs: Vec<(GlyphId, f32, f32)>,
    /// Font units to pixels, across and down.
    scale: (f32, f32),
    /// Its lines' boxes and every glyph's outline.
    pub extent: Extent,
    /// The glyph outlines only; `None` when nothing shows.
    pub ink: Option<Extent>,
    /// Where the caret goes after the last character: its x, top and bottom.
    pub caret: (f32, f32, f32),
}

/// `text` laid out in lines `px` pixels high, one per `\n`.  Even empty, it
/// has one line.
pub fn layout(text: &str, px: f32) -> Layout {
    let font = font();
    let scaled = font.as_scaled(PxScale::from(px));
    let (ascent, descent, gap) = (scaled.ascent(), scaled.descent(), scaled.line_gap());
    let height = ascent - descent;
    let scale = (scaled.h_scale_factor(), scaled.v_scale_factor());
    let mut glyphs = Vec::new();
    let mut ink: Option<Extent> = None;
    let (mut width, mut lines) = (0.0f32, 0);
    let mut caret = (0.0, 0.0, height);
    for (i, line) in text.split('\n').enumerate() {
        lines = i + 1;
        let top = i as f32 * (height + gap);
        let baseline = top + ascent;
        let mut pen = 0.0;
        let mut prev = None;
        for ch in line.chars() {
            let id = font.glyph_id(ch);
            if let Some(prev) = prev {
                pen += scaled.kern(prev, id);
            }
            let bounds = with_path(id, |path| path.map(Path::bounds));
            if let Some(b) = bounds {
                let glyph = (
                    pen + b.left() * scale.0,
                    baseline - b.bottom() * scale.1,
                    pen + b.right() * scale.0,
                    baseline - b.top() * scale.1,
                );
                ink = Some(match ink {
                    Some(e) => union(e, glyph),
                    None => glyph,
                });
            }
            glyphs.push((id, pen, baseline));
            pen += scaled.h_advance(id);
            prev = Some(id);
        }
        width = width.max(pen);
        caret = (pen, top, top + height);
    }
    let boxes = (0.0, 0.0, width, lines as f32 * (height + gap) - gap);
    Layout {
        glyphs,
        scale,
        extent: ink.map_or(boxes, |ink| union(boxes, ink)),
        ink,
        caret,
    }
}

fn union(a: Extent, b: Extent) -> Extent {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

/// Fill `layout`'s glyphs with `paint`, its top left at `origin`, through
/// `transform`.
pub fn draw(
    layout: &Layout,
    origin: (f32, f32),
    paint: &Paint,
    pixmap: &mut Pixmap,
    transform: Transform,
) {
    let (sx, sy) = layout.scale;
    for &(id, x, baseline) in &layout.glyphs {
        let to = transform
            .pre_translate(origin.0 + x, origin.1 + baseline)
            .pre_scale(sx, -sy);
        with_path(id, |path| {
            if let Some(path) = path {
                pixmap.fill_path(path, paint, FillRule::Winding, to, None);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glyph_path_is_made_once_and_kept() {
        let id = font().glyph_id('Q');
        PATHS.with(|p| p.borrow_mut().remove(&id));
        layout("QQQ", 20.0);
        layout("Q", 60.0);
        PATHS.with(|p| {
            let paths = p.borrow();
            assert!(paths.get(&id).is_some_and(Option::is_some));
        });
        // A space has no outline.
        let space = font().glyph_id(' ');
        assert!(with_path(space, |p| p.is_none()));
    }
}
