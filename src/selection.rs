//! Keyboard editing of the area selection, shared by both backends: arrow
//! nudges, Alt+arrow resizing and a typed exact size.  Everything here works
//! in the selection's own units, which are physical pixels of the output on
//! both backends, so one step is one pixel of the captured image.

use crate::appearance::Appearance;
use crate::overlay::{
    MIN_SELECTION_SIZE, SelectionRect, clamp_selection_rect, move_selection_rect,
};
use crate::render;
use crate::session::AreaSelection;
use smithay_client_toolkit::seat::keyboard::Keysym;
use tiny_skia::Pixmap;

/// How far one arrow press moves or resizes, and with Shift held.
const STEP: i32 = 1;
const SHIFT_STEP: i32 = 10;

/// The longest size text kept, enough for `99999x99999`.
const MAX_SIZE_TEXT: usize = 11;

/// The modifiers the selection keys look at.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KeyModifiers {
    pub shift: bool,
    pub alt: bool,
    /// Held on mouse release: keep the normal flow in quick mode.
    pub ctrl: bool,
}

/// Whether `keysym` is an arrow key, which auto-repeats while held.
pub(crate) fn is_arrow(keysym: Keysym) -> bool {
    arrow(keysym).is_some()
}

/// The unit direction of an arrow key, or `None` for any other key.
fn arrow(keysym: Keysym) -> Option<(i32, i32)> {
    match keysym {
        Keysym::Left | Keysym::KP_Left => Some((-1, 0)),
        Keysym::Right | Keysym::KP_Right => Some((1, 0)),
        Keysym::Up | Keysym::KP_Up => Some((0, -1)),
        Keysym::Down | Keysym::KP_Down => Some((0, 1)),
        _ => None,
    }
}

/// The selection after an arrow press: moved by one pixel (ten with Shift),
/// or, with Alt, resized from its bottom-right corner.  It stays on the
/// output and never gets smaller than the minimum selection.  `None` when
/// `keysym` is not an arrow.
#[hotpath::measure]
pub(crate) fn arrow_selection_rect(
    rect: SelectionRect,
    keysym: Keysym,
    modifiers: KeyModifiers,
    surface_size: (u32, u32),
) -> Option<SelectionRect> {
    let (dx, dy) = arrow(keysym)?;
    let step = if modifiers.shift { SHIFT_STEP } else { STEP };
    let delta = (dx * step, dy * step);
    if !modifiers.alt {
        return Some(move_selection_rect(rect, delta, surface_size));
    }
    let (x, y, w, h) = rect;
    let min = MIN_SELECTION_SIZE as i64;
    let side = |len: u32, d: i32, at: u32, span: u32| {
        let room = (span.saturating_sub(at) as i64).max(min);
        (len as i64 + d as i64).clamp(min, room) as u32
    };
    Some((
        x,
        y,
        side(w, delta.0, x, surface_size.0),
        side(h, delta.1, y, surface_size.1),
    ))
}

/// A typed `WxH` size: two positive numbers around one `x`.
pub(crate) fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
            .filter(|&n| n > 0)
    };
    Some((number(w)?, number(h)?))
}

/// The selection given an exact `size`: the current one keeps its top-left
/// corner, and with none the size is centered on the output.  A size that
/// does not fit is cut to the output, one under the minimum grows to it.
pub(crate) fn sized_selection_rect(
    rect: Option<SelectionRect>,
    size: (u32, u32),
    surface_size: (u32, u32),
) -> SelectionRect {
    let (w, h) = size;
    let (x, y) = rect.map_or_else(
        || {
            let w = w.min(surface_size.0);
            let h = h.min(surface_size.1);
            ((surface_size.0 - w) / 2, (surface_size.1 - h) / 2)
        },
        |(x, y, _, _)| (x, y),
    );
    clamp_selection_rect((x, y, w, h), surface_size)
}

/// What a key did to the size being typed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SizeKey {
    /// Not typing, and the key does not start it: handle it as usual.
    Ignored,
    /// The key went into the size (or was swallowed while typing).
    Editing,
    /// The typing ended without a size: Esc, or Backspace on the last char.
    Cancelled,
    /// Enter on a valid size.
    Apply((u32, u32)),
}

/// The exact size being typed, digits `x` digits; empty while not typing.
/// ASCII in a fixed buffer, so a frame key can hold it by value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SizeEntry {
    bytes: [u8; MAX_SIZE_TEXT],
    len: usize,
}

impl SizeEntry {
    pub(crate) fn is_active(&self) -> bool {
        self.len > 0
    }

    pub(crate) fn text(&self) -> &str {
        // Only ASCII digits and `x` are ever pushed.
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Feed one key press.  A digit starts the typing; while it is on, every
    /// key belongs to it so a letter cannot switch modes mid-size.
    pub(crate) fn key(&mut self, keysym: Keysym) -> SizeKey {
        let digit = keysym.key_char().filter(char::is_ascii_digit);
        if !self.is_active() {
            return match digit {
                Some(d) => {
                    self.push(d);
                    SizeKey::Editing
                }
                None => SizeKey::Ignored,
            };
        }
        match keysym {
            Keysym::Escape => {
                self.clear();
                SizeKey::Cancelled
            }
            Keysym::Return | Keysym::KP_Enter => match parse_size(self.text()) {
                Some(size) => {
                    self.clear();
                    SizeKey::Apply(size)
                }
                None => SizeKey::Editing,
            },
            Keysym::BackSpace => {
                self.len = self.len.saturating_sub(1);
                if self.is_active() {
                    SizeKey::Editing
                } else {
                    SizeKey::Cancelled
                }
            }
            Keysym::x | Keysym::X | Keysym::KP_Multiply | Keysym::asterisk => {
                if !self.text().contains('x') {
                    self.push('x');
                }
                SizeKey::Editing
            }
            _ => {
                if let Some(d) = digit {
                    self.push(d);
                }
                SizeKey::Editing
            }
        }
    }

    fn push(&mut self, ch: char) {
        if self.len < MAX_SIZE_TEXT && ch.is_ascii() {
            self.bytes[self.len] = ch as u8;
            self.len += 1;
        }
    }
}

/// What a key did to the selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyEffect {
    /// Not a selection key: handle it as usual.
    Unhandled,
    /// Taken by the size being typed; the selection is unchanged.
    Typed,
    /// The selection is now this.
    Select(SelectionRect),
}

/// One key press against the selection `rect` on a `surface_size` grid: a
/// typed size first, then the arrows.
pub(crate) fn selection_key(
    entry: &mut SizeEntry,
    keysym: Keysym,
    modifiers: KeyModifiers,
    rect: Option<SelectionRect>,
    surface_size: (u32, u32),
) -> KeyEffect {
    match entry.key(keysym) {
        SizeKey::Editing | SizeKey::Cancelled => KeyEffect::Typed,
        SizeKey::Apply(size) => KeyEffect::Select(sized_selection_rect(rect, size, surface_size)),
        SizeKey::Ignored => rect
            .and_then(|rect| arrow_selection_rect(rect, keysym, modifiers, surface_size))
            .map_or(KeyEffect::Unhandled, KeyEffect::Select),
    }
}

/// `point` in a space of `from` units mapped to one of `to` units.  An empty
/// `from` leaves it as it is.
pub(crate) fn map_point(point: (f64, f64), from: (u32, u32), to: (u32, u32)) -> (f64, f64) {
    let axis = |v: f64, from: u32, to: u32| {
        if from == 0 {
            v
        } else {
            v * f64::from(to) / f64::from(from)
        }
    };
    (axis(point.0, from.0, to.0), axis(point.1, from.1, to.1))
}

/// `rect` in a space of `from` units mapped to one of `to` units, each edge
/// rounded to the nearest unit.  An empty `from` leaves it as it is.
pub(crate) fn map_rect(rect: SelectionRect, from: (u32, u32), to: (u32, u32)) -> SelectionRect {
    let (x, y, w, h) = rect;
    let edge = |v: u32, from: u32, to: u32| {
        if from == 0 {
            v
        } else {
            (f64::from(v) * f64::from(to) / f64::from(from)).round() as u32
        }
    };
    let (x0, x1) = (edge(x, from.0, to.0), edge(x + w, from.0, to.0));
    let (y0, y1) = (edge(y, from.1, to.1), edge(y + h, from.1, to.1));
    (x0, y0, x1 - x0, y1 - y0)
}

/// The last area captured, kept between runs so `r` in the HUD and
/// `--last-region` can take it again.  `rect` is on the output's `surface`
/// grid as it stood then; a different grid now gets it mapped over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LastRegion {
    pub output: String,
    pub rect: SelectionRect,
    pub surface: (u32, u32),
}

impl LastRegion {
    /// The region of an area capture, if it names its output and is not empty.
    pub(crate) fn from_selection(selection: &AreaSelection) -> Option<Self> {
        let (_, _, w, h) = selection.rect;
        let output = selection
            .output_name
            .clone()
            .filter(|name| !name.is_empty())?;
        (w > 0 && h > 0).then_some(Self {
            output,
            rect: selection.rect,
            surface: selection.surface_size,
        })
    }

    /// The `last_region` file's text.
    pub(crate) fn serialize(&self) -> String {
        let (x, y, w, h) = self.rect;
        let (sw, sh) = self.surface;
        format!(
            "output={}\nrect={x},{y},{w},{h}\nsurface={sw},{sh}\n",
            self.output
        )
    }

    /// Read what [`serialize`](Self::serialize) wrote; `None` on anything else.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let numbers = |value: &str| {
            value
                .split(',')
                .map(|n| n.trim().parse::<u32>().ok())
                .collect::<Option<Vec<_>>>()
        };
        let (mut output, mut rect, mut surface) = (None, None, None);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let (key, value) = line.split_once('=')?;
            match key.trim() {
                "output" => output = Some(value.trim().to_string()).filter(|o| !o.is_empty()),
                "rect" => match numbers(value)?[..] {
                    [x, y, w, h] if w > 0 && h > 0 => rect = Some((x, y, w, h)),
                    _ => return None,
                },
                "surface" => match numbers(value)?[..] {
                    [w, h] if w > 0 && h > 0 => surface = Some((w, h)),
                    _ => return None,
                },
                _ => return None,
            }
        }
        Some(Self {
            output: output?,
            rect: rect?,
            surface: surface?,
        })
    }

    /// The region on its output's `grid` now: mapped over when the grid
    /// changed, and kept on it.
    pub(crate) fn restore(&self, grid: (u32, u32)) -> SelectionRect {
        let rect = if grid == self.surface {
            self.rect
        } else {
            map_rect(self.rect, self.surface, grid)
        };
        clamp_selection_rect(rect, grid)
    }

    /// Width over height.
    pub(crate) fn ratio(&self) -> f64 {
        let (_, _, w, h) = self.rect;
        f64::from(w.max(1)) / f64::from(h.max(1))
    }
}

/// Where `r` puts the last region: the index of the output named like it,
/// among `outputs` as `(name, grid)`, and the region there.  `None` when that
/// output is gone.
pub(crate) fn restore_target<'a>(
    last: &LastRegion,
    outputs: impl IntoIterator<Item = (&'a str, (u32, u32))>,
) -> Option<(usize, SelectionRect)> {
    outputs
        .into_iter()
        .enumerate()
        .find(|(_, (name, _))| *name == last.output)
        .map(|(idx, (_, grid))| (idx, last.restore(grid)))
}

/// The ratio a Shift drag keeps: the last region's, else square.
pub(crate) fn locked_ratio(last: Option<&LastRegion>) -> f64 {
    last.map_or(1.0, LastRegion::ratio)
}

/// `current` moved so the drag from `start` keeps `ratio` (width over
/// height): as large as the pointer asks on either axis, going the way the
/// pointer went, and shrunk to stay on the `grid`.
pub(crate) fn lock_aspect(
    start: (f64, f64),
    current: (f64, f64),
    ratio: f64,
    grid: (u32, u32),
) -> (f64, f64) {
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    };
    let (dx, dy) = (current.0 - start.0, current.1 - start.1);
    let (sign_x, sign_y) = (
        if dx < 0.0 { -1.0 } else { 1.0 },
        if dy < 0.0 { -1.0 } else { 1.0 },
    );
    // Room from the start to the grid edge the drag goes towards.
    let room_x = if sign_x < 0.0 {
        start.0
    } else {
        f64::from(grid.0) - start.0
    }
    .max(0.0);
    let room_y = if sign_y < 0.0 {
        start.1
    } else {
        f64::from(grid.1) - start.1
    }
    .max(0.0);
    let mut w = dx.abs().max(dy.abs() * ratio);
    let mut h = w / ratio;
    if w > room_x {
        w = room_x;
        h = w / ratio;
    }
    if h > room_y {
        h = room_y;
        w = h * ratio;
    }
    (start.0 + sign_x * w, start.1 + sign_y * h)
}

/// Gap between the selection and its size label, and the label's padding,
/// in logical pixels.
const LABEL_GAP: f64 = 6.0;
const LABEL_PAD: f64 = 6.0;
const LABEL_VPAD: f64 = 4.0;
const LABEL_PX: f32 = 12.5;
const LABEL_LINE: f64 = 17.0;

/// What the size label by the selection reads: the size being typed, with a
/// caret, or else the selection's size.  `None` when there is nothing to show.
pub(crate) fn label_text(typing: Option<&str>, rect: Option<SelectionRect>) -> Option<String> {
    match typing {
        Some(text) => Some(format!("{}_", text.replace('x', "×"))),
        None => rect
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .map(|(_, _, w, h)| format!("{w}×{h}")),
    }
}

/// Where a `size` label goes for a selection `rect` on a `screen`, all in
/// buffer pixels: under its bottom-left corner, above it when there is no
/// room below, and inside its top-left corner when there is none either.
pub(crate) fn place_label(
    rect: SelectionRect,
    size: (usize, usize),
    screen: (usize, usize),
    scale: f64,
) -> (i32, i32) {
    let gap = px(LABEL_GAP, scale);
    let (x, y, h) = (rect.0 as usize, rect.1 as usize, rect.3 as usize);
    let max_x = screen.0.saturating_sub(size.0);
    let max_y = screen.1.saturating_sub(size.1);
    let (lx, ly) = if y + h + gap + size.1 <= screen.1 {
        (x, y + h + gap)
    } else if y >= gap + size.1 {
        (x, y - gap - size.1)
    } else {
        (x + gap, y + gap)
    };
    (lx.min(max_x) as i32, ly.min(max_y) as i32)
}

fn px(logical: f64, scale: f64) -> usize {
    (logical * scale).round().max(1.0) as usize
}

/// The size label for `text` at `scale`, premultiplied RGBA: the text on the
/// panel fill the toolbar and the loupe use.
#[hotpath::measure]
pub(crate) fn draw_label(text: &str, scale: f64, appearance: &Appearance) -> Pixmap {
    let font = appearance.font();
    let colors = &appearance.colors;
    let text_px = LABEL_PX * scale as f32;
    let pad = px(LABEL_PAD, scale);
    let vpad = px(LABEL_VPAD, scale);
    let line = px(LABEL_LINE, scale);
    let w = render::text_width(font, text, text_px).ceil() as usize + 2 * pad;
    let h = line + 2 * vpad;
    let mut pm = Pixmap::new(w as u32, h as u32).expect("label size is not zero");
    let fill = colors.panel_fill;
    let a = u32::from(fill.3);
    let premul = |c: u8| ((u32::from(c) * a + 127) / 255) as u8;
    let pixel = [premul(fill.0), premul(fill.1), premul(fill.2), fill.3];
    pm.data_mut().as_chunks_mut::<4>().0.fill(pixel);
    let baseline = vpad as f32 + line as f32 * 0.8;
    render::draw_text(
        &mut pm,
        font,
        pad as f32,
        baseline,
        text,
        text_px,
        colors.text,
    );
    pm
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: (u32, u32) = (1920, 1080);
    const NONE: KeyModifiers = KeyModifiers {
        shift: false,
        alt: false,
        ctrl: false,
    };
    const SHIFT: KeyModifiers = KeyModifiers {
        shift: true,
        alt: false,
        ctrl: false,
    };
    const ALT: KeyModifiers = KeyModifiers {
        shift: false,
        alt: true,
        ctrl: false,
    };
    const ALT_SHIFT: KeyModifiers = KeyModifiers {
        shift: true,
        alt: true,
        ctrl: false,
    };

    fn press(rect: SelectionRect, key: Keysym, modifiers: KeyModifiers) -> Option<SelectionRect> {
        arrow_selection_rect(rect, key, modifiers, OUTPUT)
    }

    #[test]
    fn arrows_move_the_selection_one_pixel_and_ten_with_shift() {
        let rect = (100, 100, 200, 150);
        assert_eq!(press(rect, Keysym::Right, NONE), Some((101, 100, 200, 150)));
        assert_eq!(press(rect, Keysym::Left, NONE), Some((99, 100, 200, 150)));
        assert_eq!(press(rect, Keysym::Down, NONE), Some((100, 101, 200, 150)));
        assert_eq!(press(rect, Keysym::Up, NONE), Some((100, 99, 200, 150)));
        assert_eq!(
            press(rect, Keysym::Right, SHIFT),
            Some((110, 100, 200, 150))
        );
        assert_eq!(press(rect, Keysym::Up, SHIFT), Some((100, 90, 200, 150)));
    }

    #[test]
    fn arrows_stop_the_selection_at_the_output_edges() {
        assert_eq!(
            press((3, 0, 200, 150), Keysym::Left, SHIFT),
            Some((0, 0, 200, 150))
        );
        assert_eq!(
            press((0, 0, 200, 150), Keysym::Up, NONE),
            Some((0, 0, 200, 150))
        );
        assert_eq!(
            press((1715, 925, 200, 150), Keysym::Right, SHIFT),
            Some((1720, 925, 200, 150))
        );
        assert_eq!(
            press((1720, 930, 200, 150), Keysym::Down, NONE),
            Some((1720, 930, 200, 150))
        );
    }

    #[test]
    fn alt_arrows_resize_from_the_bottom_right_corner() {
        let rect = (100, 100, 200, 150);
        assert_eq!(press(rect, Keysym::Right, ALT), Some((100, 100, 201, 150)));
        assert_eq!(press(rect, Keysym::Left, ALT), Some((100, 100, 199, 150)));
        assert_eq!(press(rect, Keysym::Down, ALT), Some((100, 100, 200, 151)));
        assert_eq!(
            press(rect, Keysym::Up, ALT_SHIFT),
            Some((100, 100, 200, 140))
        );
    }

    #[test]
    fn alt_arrows_keep_the_minimum_size_and_the_output() {
        let min = MIN_SELECTION_SIZE;
        assert_eq!(
            press((100, 100, min + 3, 50), Keysym::Left, ALT_SHIFT),
            Some((100, 100, min, 50))
        );
        assert_eq!(
            press((100, 100, 50, min), Keysym::Up, ALT),
            Some((100, 100, 50, min))
        );
        assert_eq!(
            press((1700, 100, 215, 50), Keysym::Right, ALT_SHIFT),
            Some((1700, 100, 220, 50))
        );
        assert_eq!(
            press((100, 1000, 50, 80), Keysym::Down, ALT),
            Some((100, 1000, 50, 80))
        );
    }

    #[test]
    fn other_keys_leave_the_selection_to_the_shortcuts() {
        assert_eq!(press((1, 1, 50, 50), Keysym::a, NONE), None);
        assert_eq!(press((1, 1, 50, 50), Keysym::Return, ALT), None);
    }

    #[test]
    fn a_typed_size_is_two_positive_numbers_around_an_x() {
        assert_eq!(parse_size("1280x720"), Some((1280, 720)));
        assert_eq!(parse_size("8x8"), Some((8, 8)));
        assert_eq!(parse_size("1280"), None);
        assert_eq!(parse_size("1280x"), None);
        assert_eq!(parse_size("x720"), None);
        assert_eq!(parse_size("0x720"), None);
        assert_eq!(parse_size("12x34x5"), None);
        assert_eq!(parse_size(""), None);
    }

    fn type_keys(entry: &mut SizeEntry, keys: &[Keysym]) -> Vec<SizeKey> {
        keys.iter().map(|&key| entry.key(key)).collect()
    }

    #[test]
    fn typing_digits_x_digits_and_enter_applies_the_size() {
        let mut entry = SizeEntry::default();
        let keys = [
            Keysym::_1,
            Keysym::_2,
            Keysym::_8,
            Keysym::_0,
            Keysym::x,
            Keysym::KP_7,
            Keysym::_2,
            Keysym::_0,
        ];
        assert!(
            type_keys(&mut entry, &keys)
                .iter()
                .all(|&k| k == SizeKey::Editing)
        );
        assert!(entry.is_active());
        assert_eq!(entry.text(), "1280x720");
        assert_eq!(entry.key(Keysym::Return), SizeKey::Apply((1280, 720)));
        assert!(!entry.is_active());
    }

    #[test]
    fn keys_do_not_start_typing_unless_they_are_digits() {
        let mut entry = SizeEntry::default();
        for key in [
            Keysym::x,
            Keysym::a,
            Keysym::Return,
            Keysym::Escape,
            Keysym::BackSpace,
        ] {
            assert_eq!(entry.key(key), SizeKey::Ignored);
        }
        assert!(!entry.is_active());
    }

    #[test]
    fn escape_cancels_only_the_typing() {
        let mut entry = SizeEntry::default();
        type_keys(&mut entry, &[Keysym::_6, Keysym::_4, Keysym::x]);
        assert_eq!(entry.key(Keysym::Escape), SizeKey::Cancelled);
        assert!(!entry.is_active());
        assert_eq!(entry.key(Keysym::Escape), SizeKey::Ignored);
    }

    #[test]
    fn backspace_edits_and_ends_the_typing_when_empty() {
        let mut entry = SizeEntry::default();
        type_keys(&mut entry, &[Keysym::_6, Keysym::x, Keysym::_9]);
        assert_eq!(entry.key(Keysym::BackSpace), SizeKey::Editing);
        assert_eq!(entry.text(), "6x");
        assert_eq!(entry.key(Keysym::BackSpace), SizeKey::Editing);
        assert_eq!(entry.key(Keysym::BackSpace), SizeKey::Cancelled);
        assert!(!entry.is_active());
    }

    #[test]
    fn typing_swallows_other_keys_and_a_second_x() {
        let mut entry = SizeEntry::default();
        type_keys(&mut entry, &[Keysym::_6, Keysym::x, Keysym::x, Keysym::f]);
        assert_eq!(entry.text(), "6x");
        assert_eq!(entry.key(Keysym::Return), SizeKey::Editing, "6x is no size");
        assert!(entry.is_active());
    }

    #[test]
    fn typing_stops_at_a_sane_length() {
        let mut entry = SizeEntry::default();
        for _ in 0..30 {
            entry.key(Keysym::_9);
        }
        assert_eq!(entry.text().len(), MAX_SIZE_TEXT);
    }

    #[test]
    fn a_typed_size_keeps_the_selection_top_left_corner() {
        assert_eq!(
            sized_selection_rect(Some((100, 50, 20, 20)), (1280, 720), OUTPUT),
            (100, 50, 1280, 720)
        );
    }

    #[test]
    fn a_typed_size_that_does_not_fit_stays_on_the_output() {
        assert_eq!(
            sized_selection_rect(Some((1000, 500, 20, 20)), (1280, 720), OUTPUT),
            (640, 360, 1280, 720)
        );
        assert_eq!(
            sized_selection_rect(Some((10, 10, 20, 20)), (4000, 3000), OUTPUT),
            (0, 0, 1920, 1080)
        );
        assert_eq!(
            sized_selection_rect(Some((10, 10, 20, 20)), (2, 2), OUTPUT),
            (10, 10, MIN_SELECTION_SIZE, MIN_SELECTION_SIZE)
        );
    }

    #[test]
    fn a_typed_size_without_a_selection_is_centered() {
        assert_eq!(
            sized_selection_rect(None, (1280, 720), OUTPUT),
            (320, 180, 1280, 720)
        );
    }

    /// A 1280×720 logical output at 150 %: a 1920×1080 frozen frame, drawn
    /// into a 2× buffer of 2560×1440.
    const LOGICAL: (u32, u32) = (1280, 720);
    const FRAME: (u32, u32) = (1920, 1080);
    const BUFFER: (u32, u32) = (2560, 1440);

    #[test]
    fn the_pointer_maps_to_physical_pixels_at_a_fractional_scale() {
        assert_eq!(map_point((100.0, 50.0), LOGICAL, FRAME), (150.0, 75.0));
        assert_eq!(map_point((0.5, 719.5), LOGICAL, FRAME), (0.75, 1079.25));
        assert_eq!(map_point((3.0, 4.0), (0, 0), FRAME), (3.0, 4.0));
    }

    #[test]
    fn a_physical_selection_maps_to_the_buffer_it_is_drawn_into() {
        assert_eq!(
            map_rect((150, 75, 300, 150), FRAME, BUFFER),
            (200, 100, 400, 200)
        );
        assert_eq!(
            map_rect((1, 1, 1919, 1079), FRAME, BUFFER),
            (1, 1, 2559, 1439)
        );
        assert_eq!(map_rect((5, 6, 7, 8), FRAME, FRAME), (5, 6, 7, 8));
        assert_eq!(map_rect((5, 6, 7, 8), (0, 0), BUFFER), (5, 6, 7, 8));
    }

    #[test]
    fn a_selection_rescales_when_the_frame_arrives() {
        // A selection made on a 2× grid before the 1.5× frame showed up.
        assert_eq!(
            map_rect((200, 100, 400, 200), BUFFER, FRAME),
            (150, 75, 300, 150)
        );
    }

    #[test]
    fn the_label_shows_the_typed_size_or_the_selection_size() {
        assert_eq!(label_text(Some("1280x7"), None).as_deref(), Some("1280×7_"));
        assert_eq!(
            label_text(Some("64"), Some((0, 0, 9, 9))).as_deref(),
            Some("64_")
        );
        assert_eq!(
            label_text(None, Some((4, 5, 1280, 720))).as_deref(),
            Some("1280×720")
        );
        assert_eq!(label_text(None, Some((4, 5, 0, 720))), None);
        assert_eq!(label_text(None, None), None);
    }

    #[test]
    fn the_label_sits_under_the_selection_or_where_it_fits() {
        let label = (80, 24);
        let screen = (1920, 1080);
        assert_eq!(
            place_label((100, 100, 200, 100), label, screen, 1.0),
            (100, 206)
        );
        assert_eq!(
            place_label((100, 1000, 200, 70), label, screen, 1.0),
            (100, 970)
        );
        assert_eq!(place_label((0, 0, 1920, 1080), label, screen, 1.0), (6, 6));
        assert_eq!(
            place_label((1900, 100, 20, 20), label, screen, 1.0),
            (1840, 126)
        );
        assert_eq!(
            place_label((100, 100, 200, 100), label, screen, 2.0),
            (100, 212)
        );
    }

    #[test]
    fn selection_keys_type_a_size_then_nudge() {
        let mut entry = SizeEntry::default();
        let rect = Some((10, 10, 100, 50));
        let none = KeyModifiers::default();
        let key = |entry: &mut SizeEntry, k| selection_key(entry, k, none, rect, (1000, 800));
        assert_eq!(key(&mut entry, Keysym::_3), KeyEffect::Typed);
        // While typing an arrow is swallowed, not a nudge.
        assert_eq!(key(&mut entry, Keysym::Right), KeyEffect::Typed);
        key(&mut entry, Keysym::_0);
        key(&mut entry, Keysym::x);
        key(&mut entry, Keysym::_2);
        assert_eq!(key(&mut entry, Keysym::_0), KeyEffect::Typed);
        assert_eq!(
            key(&mut entry, Keysym::Return),
            KeyEffect::Select((10, 10, 30, 20))
        );
        assert_eq!(
            key(&mut entry, Keysym::Right),
            KeyEffect::Select((11, 10, 100, 50))
        );
        // Enter and Esc are not the selection's while not typing.
        assert_eq!(key(&mut entry, Keysym::Return), KeyEffect::Unhandled);
        assert_eq!(key(&mut entry, Keysym::Escape), KeyEffect::Unhandled);
        // No selection to nudge.
        assert_eq!(
            selection_key(&mut entry, Keysym::Left, none, None, (1000, 800)),
            KeyEffect::Unhandled
        );
    }

    fn near(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6
    }

    fn region() -> LastRegion {
        LastRegion {
            output: "DP-1".to_string(),
            rect: (100, 50, 400, 300),
            surface: (1920, 1080),
        }
    }

    #[test]
    fn the_last_region_round_trips_through_its_file() {
        let last = region();
        assert_eq!(LastRegion::parse(&last.serialize()), Some(last));
    }

    #[test]
    fn a_broken_last_region_file_is_ignored() {
        assert_eq!(LastRegion::parse(""), None);
        assert_eq!(
            LastRegion::parse("output=DP-1\nrect=1,2,3\nsurface=10,10\n"),
            None
        );
        assert_eq!(
            LastRegion::parse("output=\nrect=1,2,3,4\nsurface=10,10\n"),
            None
        );
        assert_eq!(
            LastRegion::parse("output=DP-1\nrect=1,2,0,4\nsurface=10,10\n"),
            None
        );
        assert_eq!(LastRegion::parse("output=DP-1\nrect=1,2,3,4\n"), None);
    }

    #[test]
    fn an_area_capture_is_kept_only_with_its_output() {
        let selection = AreaSelection {
            rect: (100, 50, 400, 300),
            surface_size: (1920, 1080),
            output_name: Some("DP-1".to_string()),
            annotations: Vec::new(),
        };
        assert_eq!(LastRegion::from_selection(&selection), Some(region()));
        let unnamed = AreaSelection {
            output_name: None,
            ..selection.clone()
        };
        assert_eq!(LastRegion::from_selection(&unnamed), None);
        let empty = AreaSelection {
            rect: (100, 50, 0, 300),
            ..selection
        };
        assert_eq!(LastRegion::from_selection(&empty), None);
    }

    #[test]
    fn the_last_region_comes_back_where_it_was() {
        assert_eq!(region().restore((1920, 1080)), (100, 50, 400, 300));
    }

    #[test]
    fn the_last_region_follows_a_different_scale() {
        // The output now has twice the pixels: the region covers the same part.
        assert_eq!(region().restore((3840, 2160)), (200, 100, 800, 600));
        // And half: it shrinks with it.
        assert_eq!(region().restore((960, 540)), (50, 25, 200, 150));
    }

    #[test]
    fn the_last_region_stays_on_a_smaller_output() {
        let last = LastRegion {
            rect: (1600, 900, 300, 150),
            ..region()
        };
        // Same grid scale but a broken record past the edge: kept on it.
        let wide = LastRegion {
            surface: (1000, 1000),
            rect: (900, 900, 300, 300),
            ..region()
        };
        let (x, y, w, h) = wide.restore((1000, 1000));
        assert!(x + w <= 1000 && y + h <= 1000, "{:?}", (x, y, w, h));
        assert_eq!(last.restore((1920, 1080)), (1600, 900, 300, 150));
    }

    #[test]
    fn r_finds_the_output_of_the_last_region() {
        let outputs = [("eDP-1", (2880, 1800)), ("DP-1", (3840, 2160))];
        assert_eq!(
            restore_target(&region(), outputs),
            Some((1, (200, 100, 800, 600)))
        );
    }

    #[test]
    fn r_does_nothing_when_the_output_is_gone() {
        let outputs = [("eDP-1", (2880, 1800)), ("HDMI-A-1", (1920, 1080))];
        assert_eq!(restore_target(&region(), outputs), None);
    }

    #[test]
    fn shift_locks_a_square_by_default() {
        assert_eq!(locked_ratio(None), 1.0);
        let grid = (1000, 800);
        // The larger axis wins.
        assert!(near(
            lock_aspect((100.0, 100.0), (300.0, 150.0), 1.0, grid),
            (300.0, 300.0)
        ));
        assert!(near(
            lock_aspect((100.0, 100.0), (150.0, 400.0), 1.0, grid),
            (400.0, 400.0)
        ));
        // It goes the way the pointer went.
        assert!(near(
            lock_aspect((500.0, 500.0), (400.0, 450.0), 1.0, grid),
            (400.0, 400.0)
        ));
        assert!(near(
            lock_aspect((500.0, 500.0), (600.0, 300.0), 1.0, grid),
            (700.0, 300.0)
        ));
    }

    #[test]
    fn shift_locks_the_ratio_of_the_last_region() {
        let ratio = locked_ratio(Some(&region()));
        assert!((ratio - 4.0 / 3.0).abs() < 1e-9);
        let end = lock_aspect((0.0, 0.0), (400.0, 10.0), ratio, (1000, 800));
        assert!(near(end, (400.0, 300.0)), "{end:?}");
        let end = lock_aspect((0.0, 0.0), (10.0, 300.0), ratio, (1000, 800));
        assert!(near(end, (400.0, 300.0)), "{end:?}");
    }

    #[test]
    fn a_locked_drag_stays_on_the_output() {
        // A square from near the right edge is as large as fits.
        let end = lock_aspect((900.0, 100.0), (990.0, 700.0), 1.0, (1000, 800));
        assert!(near(end, (1000.0, 200.0)), "{end:?}");
        let ratio = 2.0;
        let end = lock_aspect((100.0, 700.0), (900.0, 790.0), ratio, (1000, 800));
        assert!(near(end, (300.0, 800.0)), "{end:?}");
    }
}
