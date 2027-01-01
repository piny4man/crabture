//! macOS-style toolbar renderer.
//!
//! Builds the floating screenshot toolbar as a small anti-aliased pixmap using
//! pure-Rust crates: `tiny-skia` for shapes, `resvg`/`usvg` for the SVG mode
//! icons, and `ab_glyph` for crisp text.  The toolbar is laid out in *logical*
//! coordinates (so pointer hit-testing stays scale-independent) and rasterised
//! at `logical × scale` physical pixels for HiDPI sharpness.
//!
//! The produced pixmap is premultiplied **RGBA**; [`blit_argb`] composites it
//! onto the overlay's premultiplied **ARGB8888-LE** (BGRA byte order) wl_shm
//! canvas.

use crate::appearance::Appearance;
use crate::editor::{EditCommand, Redaction, Strengths, Swatches, Tool, Tools};
use crate::scene::Rect;
use crate::session::SessionCommand;
use crate::session::{CaptureMode, GraphicalPreferences, OutputDestination, SaveLocationChoice};
use ab_glyph::{Font, FontVec, ScaleFont, point};
use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, PremultipliedColorU8, Transform,
};

// ---------------------------------------------------------------------------
// Geometry (logical units; multiplied by `scale` at render time)
// ---------------------------------------------------------------------------

const BTN_H: f32 = 38.0;
const PANEL_PAD_X: f32 = 8.0;
const PANEL_PAD_Y: f32 = 7.0;
/// The room between the toolbar and the edge of the output it docks to.
const EDGE_MARGIN: f32 = 28.0;
const BTN_GAP: f32 = 5.0;
const GROUP_GAP: f32 = 16.0;
const BTN_PAD_X: f32 = 12.0;
const ICON: f32 = 18.0;
const ICON_GAP: f32 = 8.0;
const LABEL_PX: f32 = 15.0;
const CAT_PX: f32 = 13.5;
const VAL_PX: f32 = 14.5;
const SHORT_PX: f32 = 11.5;
const CAT_VAL_GAP: f32 = 6.0;
const VAL_CUE_GAP: f32 = 6.0;
const CUE_W: f32 = 7.0;
const CUE_ARM_W: f32 = 4.0;
const CUE_H: f32 = 8.0;
const CUE_STROKE: f32 = 1.6;
const SHORT_GAP: f32 = 8.0;
const HINT_GAP: f32 = 7.0;
const RETURN_W: f32 = 11.0;
const RETURN_H: f32 = 8.0;
const RETURN_HEAD: f32 = 3.0;
const RETURN_STROKE: f32 = 1.4;
const BTN_RADIUS: f32 = 9.0;
const PANEL_RADIUS: f32 = 13.0;

const AREA_SVG: &[u8] = include_bytes!("../assets/area.svg");
const WINDOW_SVG: &[u8] = include_bytes!("../assets/window.svg");
const FULLSCREEN_SVG: &[u8] = include_bytes!("../assets/fullscreen.svg");

// ---------------------------------------------------------------------------
// Layout model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Icon {
    Area,
    Window,
    FullScreen,
}

#[derive(Clone, Debug)]
enum ToolKind {
    Mode {
        icon: Icon,
        label: &'static str,
        shortcut: char,
        mode: CaptureMode,
    },
    Chip {
        category: &'static str,
        value: String,
        shortcut: char,
    },
    Action {
        label: &'static str,
        hint: Hint,
        accent: bool,
    },
    /// An editor tool, by its label (its key is the first letter), on the
    /// selected pill when it is the one drawing.
    Tool { label: &'static str, active: bool },
    /// The editor's stroke colour, as a dot.
    Swatch { color: u32, shortcut: char },
    /// A colour of the swatch popover, on the selected pill when it is the
    /// one drawing.
    Colour { color: u32, active: bool },
    /// The strength of the redaction style it names, from `min` to `max`
    /// along a track that starts `track.0` into the button and is `track.1`
    /// wide.
    Slider {
        label: &'static str,
        value: u32,
        min: u32,
        max: u32,
        track: (f32, f32),
    },
}

/// The key hint drawn after an action label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hint {
    /// A key name drawn as text (e.g. `esc`).
    Key(&'static str),
    /// The Return key, drawn as a vector ↵: common UI fonts (including the
    /// bundled Roboto) have no U+23CE glyph.
    Return,
    /// No hint: the label alone, where the row has no room for one.
    None,
}

/// A laid-out toolbar button.  `rect` is in logical surface coordinates so the
/// pointer hit-test is independent of the HiDPI buffer scale; `command` is the
/// `SessionCommand` to dispatch when it is clicked.
#[derive(Clone, Debug)]
pub struct ToolButton {
    pub rect: (f32, f32, f32, f32),
    pub command: SessionCommand,
    kind: ToolKind,
    group: u8,
}

/// Measure the advance width of `text` at the given pixel size.
pub(crate) fn text_width(font: &FontVec, text: &str, px: f32) -> f32 {
    let scaled = font.as_scaled(px);
    text.chars()
        .map(|c| scaled.h_advance(scaled.glyph_id(c)))
        .sum()
}

fn output_value(output: OutputDestination) -> &'static str {
    match output {
        OutputDestination::Clipboard => "Copy",
        OutputDestination::Save => "Save",
        OutputDestination::CopyAndSave => "Copy + Save",
        OutputDestination::Pin => "Pin",
    }
}

fn location_value(location: SaveLocationChoice) -> &'static str {
    match location {
        SaveLocationChoice::Screenshots => "Screenshots",
        SaveLocationChoice::CurrentDirectory => "This folder",
    }
}

/// The Cursor chip's value.  The screen on show was frozen with the cursor
/// choice it was opened with, so a change says it waits for the next shot.
fn cursor_value(cursor: bool, frame_cursor: bool) -> &'static str {
    match (cursor, cursor == frame_cursor) {
        (true, true) => "On",
        (false, true) => "Off",
        (true, false) => "On next shot",
        (false, false) => "Off next shot",
    }
}

fn mode_width(font: &FontVec, label: &str, shortcut: char) -> f32 {
    BTN_PAD_X
        + ICON
        + ICON_GAP
        + text_width(font, label, LABEL_PX)
        + SHORT_GAP
        + text_width(font, &shortcut.to_string(), SHORT_PX)
        + BTN_PAD_X
}

fn chip_width(font: &FontVec, category: &str, value: &str, shortcut: char) -> f32 {
    BTN_PAD_X
        + text_width(font, category, CAT_PX)
        + CAT_VAL_GAP
        + text_width(font, value, VAL_PX)
        + VAL_CUE_GAP
        + CUE_W
        + SHORT_GAP
        + text_width(font, &shortcut.to_string(), SHORT_PX)
        + BTN_PAD_X
}

/// A tool shows its label alone: its key is the label's first letter.
fn tool_width(font: &FontVec, label: &str) -> f32 {
    BTN_PAD_X + text_width(font, label, LABEL_PX) + BTN_PAD_X
}

/// The diameter of the colour dot on the editor's Color button.
const SWATCH_DOT: f32 = 14.0;

/// The strength slider's track length, its height and its knob's diameter.
const TRACK_W: f32 = 88.0;
const TRACK_H: f32 = 4.0;
const KNOB: f32 = 12.0;

/// The label the strength slider shows for `style`.
fn redaction_label(style: Redaction) -> &'static str {
    match style {
        Redaction::Pixelate => "Pixelate",
        Redaction::Blur => "Blur",
        Redaction::Spotlight => "Spotlight",
    }
}

/// The strength slider for `style` at `strengths`: wide enough for either
/// style's label and its widest value, so dragging it moves nothing else.
fn slider_spec(font: &FontVec, style: Redaction, strengths: Strengths) -> Spec {
    let label_w = [Redaction::Pixelate, Redaction::Blur]
        .map(|s| text_width(font, redaction_label(s), CAT_PX))
        .into_iter()
        .fold(0.0, f32::max);
    let value_w = text_width(font, "48 px", VAL_PX);
    let track_x = BTN_PAD_X + label_w + CAT_VAL_GAP + KNOB / 2.0;
    let w = track_x + TRACK_W + KNOB / 2.0 + CAT_VAL_GAP + value_w + BTN_PAD_X;
    let range = Strengths::range(style);
    let value = strengths.get(style);
    (
        ToolKind::Slider {
            label: redaction_label(style),
            value,
            min: *range.start(),
            max: *range.end(),
            track: (track_x, TRACK_W),
        },
        w,
        1,
        SessionCommand::Edit(EditCommand::Strength(value)),
    )
}

fn swatch_width(font: &FontVec, shortcut: char) -> f32 {
    BTN_PAD_X
        + SWATCH_DOT
        + SHORT_GAP
        + text_width(font, &shortcut.to_string(), SHORT_PX)
        + BTN_PAD_X
}

fn hint_width(font: &FontVec, hint: Hint) -> f32 {
    match hint {
        Hint::Key(key) => text_width(font, key, SHORT_PX),
        Hint::Return => RETURN_W,
        Hint::None => 0.0,
    }
}

fn action_width(font: &FontVec, label: &str, hint: Hint) -> f32 {
    let hint = match hint {
        Hint::None => 0.0,
        hint => HINT_GAP + hint_width(font, hint),
    };
    BTN_PAD_X + text_width(font, label, LABEL_PX) + hint + BTN_PAD_X
}

/// Build the toolbar layout in logical surface coordinates.  `frame_cursor`
/// says whether the frozen screen on show has the pointer drawn in.
#[hotpath::measure]
pub fn toolbar_layout(
    surface_w: usize,
    surface_h: usize,
    prefs: GraphicalPreferences,
    frame_cursor: bool,
    appearance: &Appearance,
) -> Vec<ToolButton> {
    if surface_w == 0 || surface_h == 0 {
        return Vec::new();
    }

    let font = appearance.font();
    let output_val = output_value(prefs.output).to_string();
    let format_val = prefs.format.as_str().to_ascii_uppercase();
    let location_val = location_value(prefs.location).to_string();
    let cursor_val = cursor_value(prefs.cursor, frame_cursor).to_string();

    let mode = |icon, label, shortcut, mode| {
        let w = mode_width(font, label, shortcut);
        let kind = ToolKind::Mode {
            icon,
            label,
            shortcut,
            mode,
        };
        (kind, w, 0, SessionCommand::SetMode(mode))
    };
    let chip = |category, value: String, shortcut, command| {
        let w = chip_width(font, category, &value, shortcut);
        let kind = ToolKind::Chip {
            category,
            value,
            shortcut,
        };
        (kind, w, 1, command)
    };
    let mut specs = vec![
        mode(Icon::Area, "Area", 'A', CaptureMode::Area),
        mode(Icon::Window, "Window", 'W', CaptureMode::Window),
        mode(Icon::FullScreen, "Screen", 'F', CaptureMode::FullScreen),
        chip(
            "Output",
            output_val,
            'O',
            SessionCommand::SetOutput(prefs.output.next()),
        ),
        chip(
            "Format",
            format_val,
            'P',
            SessionCommand::SetFormat(prefs.format.next()),
        ),
        chip(
            "Location",
            location_val,
            'L',
            SessionCommand::SetLocation(prefs.location.next()),
        ),
        chip(
            "Cursor",
            cursor_val,
            'C',
            SessionCommand::SetCursor(!prefs.cursor),
        ),
    ];
    // Annotating needs an area to draw on.
    if prefs.mode == CaptureMode::Area {
        specs.push(action(
            font,
            "Annotate",
            Hint::Key("e"),
            false,
            SessionCommand::Annotate,
        ));
    }
    specs.push(action(
        font,
        "Pin",
        Hint::Key("f3"),
        false,
        SessionCommand::Pin,
    ));
    specs.push(action(
        font,
        "Capture",
        Hint::Return,
        true,
        SessionCommand::Capture,
    ));
    specs.push(action(
        font,
        "Cancel",
        Hint::Key("esc"),
        false,
        SessionCommand::Cancel,
    ));
    place(specs, surface_w, surface_h)
}

/// One button before it is placed: what it shows, its width, its group (a
/// wider gap and a separator come between groups) and what it does.
type Spec = (ToolKind, f32, u8, SessionCommand);

fn action(
    font: &FontVec,
    label: &'static str,
    hint: Hint,
    accent: bool,
    command: SessionCommand,
) -> Spec {
    let w = action_width(font, label, hint);
    (
        ToolKind::Action {
            label,
            hint,
            accent,
        },
        w,
        2,
        command,
    )
}

/// The annotation editor's toolbar row, in place of the main one while the
/// editor is open: its tools, what they draw with, the history and the way
/// out.  `tools` marks the current tool and fills in the settings.
#[hotpath::measure]
pub fn editor_toolbar_layout(
    surface_w: usize,
    surface_h: usize,
    appearance: &Appearance,
    tools: Tools,
) -> Vec<ToolButton> {
    if surface_w == 0 || surface_h == 0 {
        return Vec::new();
    }
    let font = appearance.font();
    let mut specs: Vec<Spec> = Tool::ALL
        .iter()
        .map(|&tool| {
            let label = tool.label();
            (
                ToolKind::Tool {
                    label,
                    active: tool == tools.tool,
                },
                tool_width(font, label),
                // The redaction boxes are a group of their own.
                u8::from(matches!(
                    tool,
                    Tool::Pixelate | Tool::Blur | Tool::Spotlight
                )),
                SessionCommand::Edit(EditCommand::Tool(tool)),
            )
        })
        .collect();
    if let Some(style) = tools.redaction {
        specs.push(slider_spec(font, style, tools.strengths));
    }
    let chip = |category, value: String, shortcut, command| {
        let w = chip_width(font, category, &value, shortcut);
        let kind = ToolKind::Chip {
            category,
            value,
            shortcut,
        };
        (kind, w, 2, SessionCommand::Edit(command))
    };
    specs.push((
        ToolKind::Swatch {
            color: tools.color,
            shortcut: 'C',
        },
        swatch_width(font, 'C'),
        2,
        SessionCommand::Edit(EditCommand::TogglePalette),
    ));
    let fill = if tools.fill { "On" } else { "Off" };
    specs.push(chip("Fill", fill.into(), 'F', EditCommand::ToggleFill));
    let width = format!("{} px", tools.width);
    specs.push(chip("Width", width, 'W', EditCommand::CycleWidth));
    // Their keys, Ctrl+Z, Ctrl+Y and Delete, go without saying.
    let edit = |label, command| {
        let (kind, w, _, command) = action(
            font,
            label,
            Hint::None,
            false,
            SessionCommand::Edit(command),
        );
        (kind, w, 3, command)
    };
    specs.push(edit("Undo", EditCommand::Undo));
    specs.push(edit("Redo", EditCommand::Redo));
    specs.push(edit("Delete", EditCommand::Delete));
    let pin = action(font, "Pin", Hint::Key("f3"), false, SessionCommand::Pin);
    let done = action(font, "Done", Hint::Return, true, SessionCommand::Capture);
    let back = action(
        font,
        "Back",
        Hint::Key("esc"),
        false,
        SessionCommand::Edit(EditCommand::Back),
    );
    specs.extend([pin, done, back].map(|(kind, w, _, command)| (kind, w, 4, command)));
    let row = place(specs, surface_w, surface_h);
    match tools.swatches {
        Some(swatches) => with_popover(row, &swatches, tools.color, surface_w, surface_h),
        None => row,
    }
}

/// `row` with the swatch popover's colours on a row of their own above it,
/// ahead of its buttons: the theme's, then those used last.
fn with_popover(
    row: Vec<ToolButton>,
    swatches: &Swatches,
    current: u32,
    surface_w: usize,
    surface_h: usize,
) -> Vec<ToolButton> {
    let colour = |group| {
        move |&color: &u32| {
            (
                ToolKind::Colour {
                    color,
                    active: color == current,
                },
                BTN_H,
                group,
                SessionCommand::Edit(EditCommand::SetColor(color)),
            )
        }
    };
    let specs: Vec<Spec> = swatches
        .theme()
        .iter()
        .map(colour(5))
        .chain(swatches.recent().iter().map(colour(6)))
        .collect();
    let mut popover = place(specs, surface_w, surface_h);
    let top = row.iter().map(|b| b.rect.1).fold(f32::MAX, f32::min);
    let bottom = popover
        .iter()
        .map(|b| b.rect.1 + b.rect.3)
        .fold(f32::MIN, f32::max);
    let lift = bottom - (top - GROUP_GAP);
    for button in &mut popover {
        button.rect.1 -= lift;
    }
    popover.extend(row);
    popover
}

/// Lay `specs` out left to right, centred along the bottom of the surface.
/// A row too wide for the surface wraps onto more, stacked up from the
/// bottom and each centred: between groups where it can, else between the
/// buttons of a group too wide for a row of its own.
fn place(specs: Vec<Spec>, surface_w: usize, surface_h: usize) -> Vec<ToolButton> {
    let gap = |a: u8, b: u8| if a == b { BTN_GAP } else { GROUP_GAP };
    let room = surface_w as f32 - 2.0 * (EDGE_MARGIN + PANEL_PAD_X);
    let rows = wrap(&specs, room);

    let width = |row: &[Spec]| {
        row.iter().map(|s| s.1).sum::<f32>()
            + row.windows(2).map(|p| gap(p[0].2, p[1].2)).sum::<f32>()
    };
    // Rows split between groups leave room for a separator between them.
    let row_gaps: Vec<f32> = rows
        .windows(2)
        .map(|p| gap(p[0].last().map_or(0, |s| s.2), p[1][0].2))
        .collect();
    let height = rows.len() as f32 * BTN_H + row_gaps.iter().sum::<f32>();
    let panel_bottom = surface_h as f32 - EDGE_MARGIN;
    let mut y = panel_bottom - PANEL_PAD_Y - height;

    let mut buttons = Vec::with_capacity(specs.len());
    for (r, row) in rows.iter().enumerate() {
        let mut x = ((surface_w as f32 - width(row)) / 2.0).max(PANEL_PAD_X + 2.0);
        for (i, (kind, w, group, command)) in row.iter().cloned().enumerate() {
            buttons.push(ToolButton {
                rect: (x, y, w, BTN_H),
                command,
                kind,
                group,
            });
            x += w;
            if let Some(next) = row.get(i + 1) {
                x += gap(group, next.2);
            }
        }
        y += BTN_H + row_gaps.get(r).copied().unwrap_or(0.0);
    }
    buttons
}

/// `specs` split into rows at most `room` wide: a group goes on the row
/// with the one before it when it fits, else starts a row; one wider than a
/// row of its own splits between its buttons.  A button wider than `room`
/// still gets a row.
fn wrap(specs: &[Spec], room: f32) -> Vec<Vec<Spec>> {
    let mut rows: Vec<Vec<Spec>> = vec![Vec::new()];
    let mut used = 0.0;
    for group in specs.chunk_by(|a, b| a.2 == b.2) {
        let span =
            group.iter().map(|s| s.1).sum::<f32>() + BTN_GAP * group.len().saturating_sub(1) as f32;
        let row = rows.last_mut().expect("a row");
        if !row.is_empty() && used + GROUP_GAP + span > room {
            rows.push(Vec::new());
            used = 0.0;
        }
        for spec in group {
            let row = rows.last_mut().expect("a row");
            let gap = match row.last() {
                None => 0.0,
                Some(last) if last.2 == spec.2 => BTN_GAP,
                Some(_) => GROUP_GAP,
            };
            if !row.is_empty() && used + gap + spec.1 > room {
                rows.push(vec![spec.clone()]);
                used = spec.1;
            } else {
                row.push(spec.clone());
                used += gap + spec.1;
            }
        }
    }
    rows
}

/// Where the toolbar sits on its output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dock {
    /// A row along the bottom: the toolbar's own place.
    #[default]
    Bottom,
    /// A row along the top.
    Top,
    /// A column down the right edge.
    Right,
    /// A column down the left edge.
    Left,
}

/// The room kept between the toolbar and the selection it gets out of the
/// way of: nearer than this, the selection's edge is hard to see.
const CLEARANCE: f32 = 12.0;

/// Move `layout`, a row along the bottom as the layouts build it, to a
/// place that keeps clear of `avoid`, a logical `(x, y, w, h)`.  It stays
/// `at`, where it was, while that is clear, so a selection that moves away
/// again does not make it jump back; else it takes the first clear place of
/// the bottom, the top, then a column down the right or the left edge.  With
/// no place clear, it stays where it was.
#[hotpath::measure]
pub fn dock(
    layout: Vec<ToolButton>,
    surface_w: usize,
    surface_h: usize,
    avoid: Option<(f32, f32, f32, f32)>,
    at: Dock,
) -> (Vec<ToolButton>, Dock) {
    if layout.is_empty() {
        return (layout, Dock::Bottom);
    }
    let (w, h) = (surface_w as f32, surface_h as f32);
    let place = |dock: Dock| match dock {
        Dock::Bottom => Some(layout.clone()),
        Dock::Top => Some(row_at(&layout, EDGE_MARGIN + PANEL_PAD_Y)),
        side => column_at(&layout, side, w, h),
    };
    let keep_clear = avoid.map(|(ax, ay, aw, ah)| {
        (
            ax - CLEARANCE,
            ay - CLEARANCE,
            aw + 2.0 * CLEARANCE,
            ah + 2.0 * CLEARANCE,
        )
    });
    let clear =
        |buttons: &[ToolButton]| keep_clear.is_none_or(|k| !overlap(panel_rect(buttons), k));
    let others = [Dock::Bottom, Dock::Top, Dock::Right, Dock::Left]
        .into_iter()
        .filter(|&d| d != at);
    for dock in std::iter::once(at).chain(others) {
        if let Some(buttons) = place(dock)
            && clear(&buttons)
        {
            return (buttons, dock);
        }
    }
    match place(at) {
        Some(buttons) => (buttons, at),
        None => (layout, Dock::Bottom),
    }
}

/// The rows of `layout` moved up or down together so the top one's buttons
/// start at `btn_y`.
fn row_at(layout: &[ToolButton], btn_y: f32) -> Vec<ToolButton> {
    let top = layout.iter().map(|b| b.rect.1).fold(f32::MAX, f32::min);
    layout
        .iter()
        .map(|b| ToolButton {
            rect: (b.rect.0, b.rect.1 - top + btn_y, b.rect.2, b.rect.3),
            ..b.clone()
        })
        .collect()
}

/// `layout` stacked into one column on the `side` edge, centred down it,
/// every button as wide as the widest.  `None` when it is too tall to fit.
fn column_at(
    layout: &[ToolButton],
    side: Dock,
    surface_w: f32,
    surface_h: f32,
) -> Option<Vec<ToolButton>> {
    let gap = |a: u8, b: u8| if a == b { BTN_GAP } else { GROUP_GAP };
    let width = layout.iter().map(|b| b.rect.2).fold(0.0, f32::max);
    let total = layout.iter().map(|b| b.rect.3).sum::<f32>()
        + layout
            .windows(2)
            .map(|p| gap(p[0].group, p[1].group))
            .sum::<f32>();
    let top = (surface_h - total) / 2.0;
    if top < PANEL_PAD_Y || total + 2.0 * PANEL_PAD_Y > surface_h {
        return None;
    }
    let x = match side {
        Dock::Left => EDGE_MARGIN + PANEL_PAD_X,
        _ => surface_w - EDGE_MARGIN - PANEL_PAD_X - width,
    };
    let mut y = top;
    let mut column = Vec::with_capacity(layout.len());
    for (i, b) in layout.iter().enumerate() {
        column.push(ToolButton {
            rect: (x, y, width, b.rect.3),
            ..b.clone()
        });
        y += b.rect.3;
        if let Some(next) = layout.get(i + 1) {
            y += gap(b.group, next.group);
        }
    }
    Some(column)
}

/// The panel drawn around `layout`, in logical `(x, y, w, h)`: the bounds of
/// its buttons plus the panel's padding.
fn panel_rect(layout: &[ToolButton]) -> (f32, f32, f32, f32) {
    let (x0, y0, x1, y1) = layout.iter().fold(
        (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
        |(x0, y0, x1, y1), b| {
            let (x, y, w, h) = b.rect;
            (x0.min(x), y0.min(y), x1.max(x + w), y1.max(y + h))
        },
    );
    (
        x0 - PANEL_PAD_X,
        y0 - PANEL_PAD_Y,
        x1 - x0 + 2.0 * PANEL_PAD_X,
        y1 - y0 + 2.0 * PANEL_PAD_Y,
    )
}

fn overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

/// Return the index of the button containing the logical point, if any.
pub fn button_at(layout: &[ToolButton], x: f64, y: f64) -> Option<usize> {
    let (x, y) = (x as f32, y as f32);
    layout.iter().position(|b| {
        let (bx, by, bw, bh) = b.rect;
        x >= bx && x < bx + bw && y >= by && y < by + bh
    })
}

/// What a click at the logical point does: the strength under it on the
/// slider, else the command of the button it is on.
pub fn command_at(layout: &[ToolButton], x: f64, y: f64) -> Option<SessionCommand> {
    let button = &layout[button_at(layout, x, y)?];
    Some(strength_at(button, x).unwrap_or_else(|| button.command.clone()))
}

/// The strength the slider would take with the pointer at logical `x`,
/// held at either end past the track: for a drag that began on it.
pub fn slider_command(layout: &[ToolButton], x: f64) -> Option<SessionCommand> {
    layout.iter().find_map(|b| strength_at(b, x))
}

fn strength_at(button: &ToolButton, x: f64) -> Option<SessionCommand> {
    let ToolKind::Slider {
        min, max, track, ..
    } = button.kind
    else {
        return None;
    };
    let t = ((x as f32 - button.rect.0 - track.0) / track.1).clamp(0.0, 1.0);
    let value = min + (t * (max - min) as f32).round() as u32;
    Some(SessionCommand::Edit(EditCommand::Strength(value)))
}

// ---------------------------------------------------------------------------
// Rasterisation
// ---------------------------------------------------------------------------

fn color(c: (u8, u8, u8, u8)) -> Color {
    Color::from_rgba8(c.0, c.1, c.2, c.3)
}

fn solid_paint(c: (u8, u8, u8, u8)) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color(c));
    p.anti_alias = true;
    p
}

fn round_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = r * 0.5523;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_round_rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: (u8, u8, u8, u8)) {
    if let Some(path) = round_rect_path(x, y, w, h, r) {
        pm.fill_path(
            &path,
            &solid_paint(c),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

/// How much of the pixel span `[p, p + 1)` lies in `[from, to)`.
fn span_coverage(p: f32, from: f32, to: f32) -> f32 {
    ((p + 1.0).min(to) - p.max(from)).clamp(0.0, 1.0)
}

/// [`fill_round_rect`] onto pixels still clear, as a panel's background is:
/// each row's middle is one span of a single colour, and only the pixels
/// of the edges and corners are worked out one by one.  Much quicker than
/// filling the path, which matters for a panel across a 4K screen.
#[allow(clippy::too_many_arguments)]
fn fill_panel(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: (u8, u8, u8, u8)) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let (pw, ph) = (pm.width() as i64, pm.height() as i64);
    let a = f32::from(c.3) / 255.0;
    let shade = |cov: f32| {
        let k = a * cov;
        let channel = |v: u8| (f32::from(v) * k + 0.5) as u8;
        PremultipliedColorU8::from_rgba(
            channel(c.0),
            channel(c.1),
            channel(c.2),
            (255.0 * k + 0.5) as u8,
        )
        .expect("premultiplied")
    };
    let solid = shade(1.0);
    let coverage = |px: f32, py: f32, cy: f32| {
        let cx = span_coverage(px, x, x + w);
        let (mx, my) = (px + 0.5, py + 0.5);
        let dx = mx - mx.clamp(x + r, x + w - r);
        let dy = my - my.clamp(y + r, y + h - r);
        let corner = if dx != 0.0 && dy != 0.0 {
            (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0)
        } else {
            1.0
        };
        (cx * cy).min(corner)
    };
    let row_from = (y.floor() as i64).max(0);
    let row_to = ((y + h).ceil() as i64).min(ph);
    let col_from = (x.floor() as i64).max(0);
    let col_to = ((x + w).ceil() as i64).min(pw);
    // The columns whose pixels lie wholly between the corners.
    let mid_from = ((x + r).ceil() as i64).clamp(col_from, col_to);
    let mid_to = ((x + w - r).floor() as i64).clamp(mid_from, col_to);
    let width = pw as usize;
    let pixels = pm.pixels_mut();
    for row in row_from..row_to {
        let py = row as f32;
        let cy = span_coverage(py, y, y + h);
        let line = &mut pixels[row as usize * width..][..width];
        for col in (col_from..mid_from).chain(mid_to..col_to) {
            let cov = coverage(col as f32, py, cy);
            if cov > 0.0 {
                line[col as usize] = shade(cov);
            }
        }
        if mid_from < mid_to {
            let cov = coverage(mid_from as f32, py, cy);
            let fill = if cov >= 1.0 { solid } else { shade(cov) };
            line[mid_from as usize..mid_to as usize].fill(fill);
        }
    }
}

fn fill_rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, c: (u8, u8, u8, u8)) {
    if let Some(rect) = tiny_skia::Rect::from_xywh(x, y, w, h) {
        pm.fill_rect(rect, &solid_paint(c), Transform::identity(), None);
    }
}

/// Draw the chip's "click for the next value" cue — a right chevron (›), since
/// clicking cycles rather than opening a menu — in the `CUE_W`-wide slot
/// starting at `x`, vertically centred on `cy` (physical pixels).
fn draw_cycle_cue(pm: &mut Pixmap, x: f32, cy: f32, scale: f32, c: (u8, u8, u8, u8)) {
    let left = x + (CUE_W - CUE_ARM_W) / 2.0 * scale;
    let half_h = CUE_H / 2.0 * scale;
    let mut pb = PathBuilder::new();
    pb.move_to(left, cy - half_h);
    pb.line_to(left + CUE_ARM_W * scale, cy);
    pb.line_to(left, cy + half_h);
    if let Some(path) = pb.finish() {
        let stroke = tiny_skia::Stroke {
            width: CUE_STROKE * scale,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &solid_paint(c), &stroke, Transform::identity(), None);
    }
}

/// Draw a Return-key arrow (↵) in the `RETURN_W`-wide slot starting at `x`,
/// vertically centred on `cy` (physical pixels).
fn draw_return_arrow(pm: &mut Pixmap, x: f32, cy: f32, scale: f32, c: (u8, u8, u8, u8)) {
    let pad = RETURN_STROKE / 2.0 * scale;
    let (left, right) = (x + pad, x + RETURN_W * scale - pad);
    let top = cy - RETURN_H / 2.0 * scale;
    let base = cy + RETURN_H / 2.0 * scale - RETURN_HEAD * scale;
    let head = RETURN_HEAD * scale;
    let mut pb = PathBuilder::new();
    pb.move_to(right, top);
    pb.line_to(right, base);
    pb.line_to(left, base);
    pb.move_to(left + head, base - head);
    pb.line_to(left, base);
    pb.line_to(left + head, base + head);
    if let Some(path) = pb.finish() {
        let stroke = tiny_skia::Stroke {
            width: RETURN_STROKE * scale,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &solid_paint(c), &stroke, Transform::identity(), None);
    }
}

/// Blend a straight (non-premultiplied) colour with coverage `a` onto a
/// premultiplied-RGBA pixmap pixel.
fn blend_px(data: &mut [u8], idx: usize, r: u8, g: u8, b: u8, a: u8) {
    let o = idx * 4;
    if o + 3 >= data.len() {
        return;
    }
    let inv = (255 - a) as u32;
    let sr = (r as u32 * a as u32 + 127) / 255;
    let sg = (g as u32 * a as u32 + 127) / 255;
    let sb = (b as u32 * a as u32 + 127) / 255;
    data[o] = (sr + (data[o] as u32 * inv + 127) / 255).min(255) as u8;
    data[o + 1] = (sg + (data[o + 1] as u32 * inv + 127) / 255).min(255) as u8;
    data[o + 2] = (sb + (data[o + 2] as u32 * inv + 127) / 255).min(255) as u8;
    data[o + 3] = (a as u32 + (data[o + 3] as u32 * inv + 127) / 255).min(255) as u8;
}

/// Draw `text` with its left edge at `x` and baseline at `baseline`.
#[hotpath::measure]
pub(crate) fn draw_text(
    pm: &mut Pixmap,
    font: &FontVec,
    x: f32,
    baseline: f32,
    text: &str,
    px: f32,
    c: (u8, u8, u8, u8),
) {
    let f = font;
    let scaled = f.as_scaled(px);
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let data = pm.data_mut();
    let mut caret = x;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let advance = scaled.h_advance(id);
        let glyph = id.with_scale_and_position(px, point(caret, baseline));
        if let Some(outline) = f.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            outline.draw(|gx, gy, cov| {
                let dx = bounds.min.x as i32 + gx as i32;
                let dy = bounds.min.y as i32 + gy as i32;
                if dx < 0 || dy < 0 || dx >= pw || dy >= ph {
                    return;
                }
                let alpha = (cov * c.3 as f32).round() as u32;
                if alpha == 0 {
                    return;
                }
                blend_px(
                    data,
                    (dy * pw + dx) as usize,
                    c.0,
                    c.1,
                    c.2,
                    alpha.min(255) as u8,
                );
            });
        }
        caret += advance;
    }
}

fn icon_bytes(icon: Icon) -> &'static [u8] {
    match icon {
        Icon::Area => AREA_SVG,
        Icon::Window => WINDOW_SVG,
        Icon::FullScreen => FULLSCREEN_SVG,
    }
}

/// Rasterise a mode icon to a square pixmap of `px` physical pixels.
#[hotpath::measure]
fn rasterize_icon(icon: Icon, px: u32, rgb: (u8, u8, u8)) -> Option<Pixmap> {
    if px == 0 {
        return None;
    }
    let fill = format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2);
    let svg = String::from_utf8_lossy(icon_bytes(icon)).replace("currentColor", &fill);
    let tree = usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default()).ok()?;
    let mut pm = Pixmap::new(px, px)?;
    let size = tree.size();
    let s = (px as f32 / size.width()).min(px as f32 / size.height());
    resvg::render(&tree, Transform::from_scale(s, s), &mut pm.as_mut());
    Some(pm)
}

/// Render the toolbar into a small premultiplied-RGBA pixmap.
///
/// Returns the pixmap plus the physical `(offset_x, offset_y)` at which it
/// should be blitted onto the overlay canvas, or `None` if the layout is empty
/// or allocation fails.
#[hotpath::measure]
pub fn render_toolbar(
    layout: &[ToolButton],
    prefs: GraphicalPreferences,
    appearance: &Appearance,
    scale: usize,
    hovered: Option<usize>,
) -> Option<(Pixmap, i32, i32)> {
    let scale = scale.max(1) as f32;
    if layout.is_empty() {
        return None;
    }
    let (panel_x, panel_y, panel_w, panel_h) = panel_rect(layout);

    let phys_w = (panel_w * scale).ceil() as u32;
    let phys_h = (panel_h * scale).ceil() as u32;
    let mut pm = Pixmap::new(phys_w.max(1), phys_h.max(1))?;

    // Map a logical surface coordinate into this pixmap's physical space.
    let ox = panel_x;
    let oy = panel_y;
    let lx = |v: f32| (v - ox) * scale;
    let ly = |v: f32| (v - oy) * scale;

    let colors = &appearance.colors;

    // Panel background + hairline border: the swatch popover's colours on a
    // panel of their own, apart from the rest.
    let popover = layout
        .iter()
        .take_while(|b| matches!(b.kind, ToolKind::Colour { .. }))
        .count();
    let (colours, rest) = layout.split_at(popover);
    for block in [colours, rest] {
        if block.is_empty() {
            continue;
        }
        let (x, y, w, h) = panel_rect(block);
        fill_panel(
            &mut pm,
            lx(x),
            ly(y),
            w * scale,
            h * scale,
            PANEL_RADIUS * scale,
            colors.panel_fill,
        );
        if let Some(path) = round_rect_path(
            lx(x) + 0.5 * scale,
            ly(y) + 0.5 * scale,
            w * scale - scale,
            h * scale - scale,
            PANEL_RADIUS * scale,
        ) {
            let stroke = tiny_skia::Stroke {
                width: scale,
                ..Default::default()
            };
            pm.stroke_path(
                &path,
                &solid_paint(colors.panel_border),
                &stroke,
                Transform::identity(),
                None,
            );
        }
    }

    // Group separators (at the midpoint of each group-boundary gap): upright
    // between the buttons of a row, across the panel between rows and
    // between the buttons of a column.
    for (i, pair) in layout.windows(2).enumerate() {
        // The two panels need no line between them.
        if pair[0].group != pair[1].group && i + 1 != popover {
            let (a, b) = (pair[0].rect, pair[1].rect);
            if a.1 == b.1 {
                let sep_x = lx((a.0 + a.2 + b.0) / 2.0);
                let top = ly(a.1 + 6.0);
                let bot = ly(a.1 + BTN_H - 6.0);
                fill_rect(
                    &mut pm,
                    sep_x,
                    top,
                    scale.max(1.0),
                    bot - top,
                    colors.separator,
                );
            } else {
                let sep_y = ly((a.1 + a.3 + b.1) / 2.0);
                let left = lx(panel_x + PANEL_PAD_X + 6.0);
                let right = lx(panel_x + panel_w - PANEL_PAD_X - 6.0);
                fill_rect(
                    &mut pm,
                    left,
                    sep_y,
                    right - left,
                    scale.max(1.0),
                    colors.separator,
                );
            }
        }
    }

    for (i, button) in layout.iter().enumerate() {
        let (bx, by, bw, bh) = button.rect;
        let hovered = hovered == Some(i);
        render_button(
            &mut pm,
            button,
            prefs,
            appearance,
            scale,
            hovered,
            lx(bx),
            ly(by),
            bw * scale,
            bh * scale,
        );
    }

    Some((
        pm,
        (panel_x * scale).round() as i32,
        (panel_y * scale).round() as i32,
    ))
}

#[allow(clippy::too_many_arguments)]
#[hotpath::measure]
fn render_button(
    pm: &mut Pixmap,
    button: &ToolButton,
    prefs: GraphicalPreferences,
    appearance: &Appearance,
    scale: f32,
    hovered: bool,
    px: f32,
    py: f32,
    pw: f32,
    ph: f32,
) {
    let colors = &appearance.colors;
    let font = appearance.font();
    // Background: selection pill for the active mode, accent for Capture, hover
    // wash otherwise.
    let active_mode = match button.kind {
        ToolKind::Mode { mode, .. } => mode == prefs.mode,
        ToolKind::Tool { active, .. } | ToolKind::Colour { active, .. } => active,
        _ => false,
    };
    let accent_action = matches!(button.kind, ToolKind::Action { accent: true, .. });
    if active_mode {
        fill_round_rect(pm, px, py, pw, ph, BTN_RADIUS * scale, colors.selected);
    } else if accent_action {
        fill_round_rect(pm, px, py, pw, ph, BTN_RADIUS * scale, colors.accent);
    } else if hovered {
        fill_round_rect(pm, px, py, pw, ph, BTN_RADIUS * scale, colors.hover);
    }

    // Baseline: vertically centre text within the button.
    let label_scaled = font.as_scaled(LABEL_PX * scale);
    let baseline = py + ph / 2.0 + (label_scaled.ascent() + label_scaled.descent()) / 2.0;

    match &button.kind {
        ToolKind::Mode {
            icon,
            label,
            shortcut,
            ..
        } => {
            let icon_px = (ICON * scale).round() as u32;
            let icon_y = py + (ph - ICON * scale) / 2.0;
            let icon_x = px + BTN_PAD_X * scale;
            let (icon_rgb, label_color, short_color) = if active_mode {
                (
                    colors.selected_icon,
                    colors.selected_label,
                    colors.selected_label,
                )
            } else {
                (colors.icon, colors.text, colors.text_muted)
            };
            if let Some(icon_pm) = rasterize_icon(*icon, icon_px, icon_rgb) {
                let opacity = if active_mode { 1.0 } else { 0.82 };
                pm.draw_pixmap(
                    icon_x.round() as i32,
                    icon_y.round() as i32,
                    icon_pm.as_ref(),
                    &PixmapPaint {
                        opacity,
                        quality: tiny_skia::FilterQuality::Bilinear,
                        ..Default::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
            let label_x = icon_x + ICON * scale + ICON_GAP * scale;
            draw_text(
                pm,
                font,
                label_x,
                baseline,
                label,
                LABEL_PX * scale,
                label_color,
            );
            let label_w = text_width(font, label, LABEL_PX) * scale;
            let short_x = label_x + label_w + SHORT_GAP * scale;
            draw_text(
                pm,
                font,
                short_x,
                baseline,
                &shortcut.to_string(),
                SHORT_PX * scale,
                short_color,
            );
        }
        ToolKind::Chip {
            category,
            value,
            shortcut,
        } => {
            let cat_x = px + BTN_PAD_X * scale;
            draw_text(
                pm,
                font,
                cat_x,
                baseline,
                category,
                CAT_PX * scale,
                colors.text_muted,
            );
            let cat_w = text_width(font, category, CAT_PX) * scale;
            let val_x = cat_x + cat_w + CAT_VAL_GAP * scale;
            draw_text(
                pm,
                font,
                val_x,
                baseline,
                value,
                VAL_PX * scale,
                colors.text,
            );
            let val_w = text_width(font, value, VAL_PX) * scale;
            let cue_x = val_x + val_w + VAL_CUE_GAP * scale;
            draw_cycle_cue(pm, cue_x, py + ph / 2.0, scale, colors.text_muted);
            let short_x = cue_x + CUE_W * scale + SHORT_GAP * scale;
            draw_text(
                pm,
                font,
                short_x,
                baseline,
                &shortcut.to_string(),
                SHORT_PX * scale,
                colors.text_muted,
            );
        }
        ToolKind::Tool { label, .. } => {
            let label_color = if active_mode {
                colors.selected_label
            } else {
                colors.text
            };
            draw_text(
                pm,
                font,
                px + BTN_PAD_X * scale,
                baseline,
                label,
                LABEL_PX * scale,
                label_color,
            );
        }
        ToolKind::Slider {
            label,
            value,
            min,
            max,
            track,
        } => {
            draw_text(
                pm,
                font,
                px + BTN_PAD_X * scale,
                baseline,
                label,
                CAT_PX * scale,
                colors.text_muted,
            );
            let (tx, tw) = (px + track.0 * scale, track.1 * scale);
            let cy = py + ph / 2.0;
            let th = TRACK_H * scale;
            let (r, g, b, a) = colors.text_muted;
            fill_round_rect(pm, tx, cy - th / 2.0, tw, th, th / 2.0, (r, g, b, a / 2));
            let t = if max > min {
                (value - min) as f32 / (max - min) as f32
            } else {
                0.0
            };
            let knob_x = tx + t * tw;
            fill_round_rect(
                pm,
                tx,
                cy - th / 2.0,
                knob_x - tx,
                th,
                th / 2.0,
                colors.accent,
            );
            let d = KNOB * scale;
            fill_round_rect(
                pm,
                knob_x - d / 2.0,
                cy - d / 2.0,
                d,
                d,
                d / 2.0,
                colors.text,
            );
            draw_text(
                pm,
                font,
                tx + tw + (KNOB / 2.0 + CAT_VAL_GAP) * scale,
                baseline,
                &format!("{value} px"),
                VAL_PX * scale,
                colors.text,
            );
        }
        ToolKind::Colour { color, .. } => {
            let d = SWATCH_DOT * scale;
            let (dot_x, dot_y) = (px + (pw - d) / 2.0, py + (ph - d) / 2.0);
            let [a, r, g, b] = color.to_be_bytes();
            fill_round_rect(pm, dot_x, dot_y, d, d, d / 2.0, colors.text_muted);
            let inset = scale.max(1.0);
            fill_round_rect(
                pm,
                dot_x + inset,
                dot_y + inset,
                d - 2.0 * inset,
                d - 2.0 * inset,
                d / 2.0 - inset,
                (r, g, b, a),
            );
        }
        ToolKind::Swatch { color, shortcut } => {
            let dot_x = px + BTN_PAD_X * scale;
            let d = SWATCH_DOT * scale;
            let dot_y = py + (ph - d) / 2.0;
            let [a, r, g, b] = color.to_be_bytes();
            // A ring in the text colour keeps a dark or light dot visible.
            fill_round_rect(pm, dot_x, dot_y, d, d, d / 2.0, colors.text_muted);
            let inset = scale.max(1.0);
            fill_round_rect(
                pm,
                dot_x + inset,
                dot_y + inset,
                d - 2.0 * inset,
                d - 2.0 * inset,
                d / 2.0 - inset,
                (r, g, b, a),
            );
            draw_text(
                pm,
                font,
                dot_x + d + SHORT_GAP * scale,
                baseline,
                &shortcut.to_string(),
                SHORT_PX * scale,
                colors.text_muted,
            );
        }
        ToolKind::Action {
            label,
            hint,
            accent,
        } => {
            let label_x = px + BTN_PAD_X * scale;
            let label_color = if *accent {
                colors.accent_label
            } else {
                colors.text
            };
            draw_text(
                pm,
                font,
                label_x,
                baseline,
                label,
                LABEL_PX * scale,
                label_color,
            );
            let label_w = text_width(font, label, LABEL_PX) * scale;
            let hint_x = label_x + label_w + HINT_GAP * scale;
            let hint_color = if *accent {
                colors.accent_hint
            } else {
                colors.text_muted
            };
            match hint {
                Hint::Key(key) => draw_text(
                    pm,
                    font,
                    hint_x,
                    baseline,
                    key,
                    SHORT_PX * scale,
                    hint_color,
                ),
                Hint::Return => draw_return_arrow(pm, hint_x, py + ph / 2.0, scale, hint_color),
                Hint::None => {}
            }
        }
    }
}

/// Source-over composite a premultiplied-RGBA pixmap onto a premultiplied
/// ARGB8888-LE (BGRA byte order) canvas stored as packed `u32`s, touching
/// only the canvas pixels inside `clip`.
#[hotpath::measure]
pub fn blit_argb(
    dst: &mut [u32],
    dst_w: usize,
    dst_h: usize,
    src: &Pixmap,
    ox: i32,
    oy: i32,
    clip: Rect,
) {
    let sw = src.width() as i64;
    let sh = src.height() as i64;
    let data = src.data();
    let (ox, oy) = (ox as i64, oy as i64);
    let x0 = (clip.x0 as i64).max(ox).max(0);
    let y0 = (clip.y0 as i64).max(oy).max(0);
    let x1 = (clip.x1.min(dst_w) as i64).min(ox + sw);
    let y1 = (clip.y1.min(dst_h) as i64).min(oy + sh);
    for dy in y0..y1 {
        let sy = dy - oy;
        for dx in x0..x1 {
            let sx = dx - ox;
            let so = ((sy * sw + sx) * 4) as usize;
            let (sr, sg, sb, sa) = (data[so], data[so + 1], data[so + 2], data[so + 3]);
            if sa == 0 {
                continue;
            }
            let di = dy as usize * dst_w + dx as usize;
            if sa == 255 {
                dst[di] = pack_argb(sa, sr, sg, sb);
                continue;
            }
            // Composite over the existing premultiplied destination pixel.
            let d = dst[di];
            let (da, dr, dg, db) = unpack_argb(d);
            let inv = (255 - sa) as u32;
            let out = |s: u8, d: u8| (s as u32 + (d as u32 * inv + 127) / 255).min(255) as u8;
            dst[di] = pack_argb(out(sa, da), out(sr, dr), out(sg, dg), out(sb, db));
        }
    }
}

/// A premultiplied ARGB pixel over an opaque `under` RGB, as `0x00rrggbb`:
/// how the X11 overlay shows the frozen screen, and how annotations are
/// exported onto the crop, so both give the same pixels.
pub fn blend_over(over: u32, under: [u8; 3]) -> u32 {
    let [alpha, r, g, b] = over.to_be_bytes();
    let keep = 255 - u32::from(alpha);
    let mix = |over: u8, under: u8| {
        (u32::from(over) + (u32::from(under) * keep + 127) / 255).min(255) as u8
    };
    u32::from_be_bytes([0, mix(r, under[0]), mix(g, under[1]), mix(b, under[2])])
}

#[inline]
fn pack_argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

#[inline]
fn unpack_argb(p: u32) -> (u8, u8, u8, u8) {
    ((p >> 24) as u8, (p >> 16) as u8, (p >> 8) as u8, p as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs() -> GraphicalPreferences {
        GraphicalPreferences::default()
    }

    fn appearance() -> Appearance {
        Appearance::bundled()
    }

    #[test]
    fn packs_argb_little_endian() {
        assert_eq!(pack_argb(0x99, 0x11, 0x22, 0x33), 0x99_11_22_33);
        assert_eq!(unpack_argb(0x99_11_22_33), (0x99, 0x11, 0x22, 0x33));
    }

    #[test]
    fn opaque_source_overwrites_destination() {
        let mut pm = Pixmap::new(1, 1).unwrap();
        // White, fully opaque (premultiplied RGBA).
        pm.fill(Color::from_rgba8(255, 255, 255, 255));
        let mut dst = vec![0u32; 1];
        blit_argb(&mut dst, 1, 1, &pm, 0, 0, Rect::new(0, 0, 1, 1));
        assert_eq!(dst[0], pack_argb(255, 255, 255, 255));
    }

    #[test]
    fn transparent_source_leaves_destination() {
        let pm = Pixmap::new(1, 1).unwrap(); // transparent by default
        let mut dst = vec![pack_argb(255, 10, 20, 30); 1];
        blit_argb(&mut dst, 1, 1, &pm, 0, 0, Rect::new(0, 0, 1, 1));
        assert_eq!(dst[0], pack_argb(255, 10, 20, 30));
    }

    #[test]
    fn blit_clips_to_destination_bounds() {
        let mut pm = Pixmap::new(2, 2).unwrap();
        pm.fill(Color::from_rgba8(255, 255, 255, 255));
        let mut dst = vec![0u32; 1];
        // Offsetting fully off-canvas must not panic and must not write.
        blit_argb(&mut dst, 1, 1, &pm, 5, 5, Rect::new(0, 0, 1, 1));
        assert_eq!(dst[0], 0);
    }

    #[test]
    fn layout_emits_expected_commands_in_order() {
        let layout = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        assert_eq!(layout.len(), 11);
        assert_eq!(
            layout[0].command,
            SessionCommand::SetMode(CaptureMode::Area)
        );
        assert_eq!(
            layout[1].command,
            SessionCommand::SetMode(CaptureMode::Window)
        );
        assert_eq!(
            layout[2].command,
            SessionCommand::SetMode(CaptureMode::FullScreen)
        );
        assert_eq!(layout[6].command, SessionCommand::SetCursor(true));
        assert_eq!(layout[7].command, SessionCommand::Annotate);
        assert_eq!(layout[8].command, SessionCommand::Pin);
        assert_eq!(layout[9].command, SessionCommand::Capture);
        assert_eq!(layout[10].command, SessionCommand::Cancel);
    }

    #[test]
    fn annotate_is_offered_only_in_area_mode() {
        let window = GraphicalPreferences {
            mode: CaptureMode::Window,
            ..prefs()
        };
        let layout = toolbar_layout(1920, 1080, window, false, &appearance());
        assert_eq!(layout.len(), 10);
        assert!(layout.iter().all(|b| b.command != SessionCommand::Annotate));
        // Any capture can be pinned.
        assert!(layout.iter().any(|b| b.command == SessionCommand::Pin));
    }

    /// The editor row at `tools`, and its strength slider.
    fn slider(tools: crate::editor::Tools) -> (Vec<ToolButton>, ToolButton) {
        let layout = editor_toolbar_layout(1920, 1080, &appearance(), tools);
        let slider = layout
            .iter()
            .find(|b| matches!(b.kind, ToolKind::Slider { .. }))
            .cloned()
            .expect("a strength slider");
        (layout, slider)
    }

    #[test]
    fn the_strength_slider_runs_from_its_styles_weakest_to_strongest() {
        use crate::editor::{EditCommand, Redaction, Tools};
        let tools = Tools {
            redaction: Some(Redaction::Pixelate),
            ..Tools::default()
        };
        let (layout, button) = slider(tools);
        let (x, y, w, h) = button.rect;
        let at = |x: f32| slider_command(&layout, f64::from(x));
        let strength = |n| Some(SessionCommand::Edit(EditCommand::Strength(n)));
        // Past either end of the track it holds at the end.
        assert_eq!(at(x), strength(2));
        assert_eq!(at(x - 100.0), strength(2));
        assert_eq!(at(x + w), strength(48));
        assert_eq!(at(x + w + 100.0), strength(48));
        // A click sets the strength under the pointer.
        let mid = command_at(&layout, f64::from(x + w / 2.0), f64::from(y + h / 2.0));
        let Some(SessionCommand::Edit(EditCommand::Strength(n))) = mid else {
            panic!("a click on the slider sets the strength, got {mid:?}");
        };
        assert!((2..48).contains(&n), "{n} is between the ends");
        // Elsewhere a click is the button's own command.
        let first = &layout[0];
        assert_eq!(
            command_at(
                &layout,
                f64::from(first.rect.0 + 1.0),
                f64::from(first.rect.1 + 1.0)
            ),
            Some(first.command.clone())
        );
        // A row without a slider has nothing to drag.
        assert_eq!(slider_command(&layout[..1], f64::from(x)), None);
    }

    #[test]
    fn the_strength_slider_keeps_its_width_whatever_it_shows() {
        use crate::editor::{Redaction, Strengths, Tools};
        let width = |redaction, pixelate, blur| {
            slider(Tools {
                redaction: Some(redaction),
                strengths: Strengths { pixelate, blur },
                ..Tools::default()
            })
            .1
            .rect
            .2
        };
        let w = width(Redaction::Blur, 2, 1);
        assert_eq!(width(Redaction::Blur, 2, 32), w);
        assert_eq!(width(Redaction::Pixelate, 48, 1), w);
        assert_eq!(width(Redaction::Pixelate, 2, 1), w);
    }

    #[test]
    fn the_strength_slider_follows_the_redaction_tools() {
        use crate::editor::{EditCommand, Redaction, Tool, Tools};
        let (layout, button) = slider(Tools {
            tool: Tool::Blur,
            redaction: Some(Redaction::Blur),
            ..Tools::default()
        });
        // It sits with the redaction tools, after Spotlight.
        let at = layout.iter().position(|b| b.rect == button.rect).unwrap();
        assert_eq!(
            layout[at - 1].command,
            SessionCommand::Edit(EditCommand::Tool(Tool::Spotlight))
        );
        assert_eq!(button.group, 1);
        assert!(matches!(
            button.kind,
            ToolKind::Slider { label: "Blur", .. }
        ));
        // With nothing to set there is none.
        let none = editor_toolbar_layout(1920, 1080, &appearance(), Tools::default());
        assert!(
            none.iter()
                .all(|b| !matches!(b.kind, ToolKind::Slider { .. })),
            "{none:?}"
        );
    }

    #[test]
    fn the_editor_row_has_its_tools_settings_history_and_done() {
        use crate::editor::{EditCommand, Tool, Tools};
        let tools = Tools {
            tool: Tool::Ellipse,
            fill: true,
            color: 0xff34_c759,
            width: 6,
            ..Tools::default()
        };
        let layout = editor_toolbar_layout(1920, 1080, &appearance(), tools);
        let commands: Vec<_> = layout.iter().map(|b| b.command.clone()).collect();
        let mut expected: Vec<_> = Tool::ALL
            .iter()
            .map(|&t| SessionCommand::Edit(EditCommand::Tool(t)))
            .collect();
        // Drawing ellipses there is no strength to set.
        expected.extend([
            SessionCommand::Edit(EditCommand::TogglePalette),
            SessionCommand::Edit(EditCommand::ToggleFill),
            SessionCommand::Edit(EditCommand::CycleWidth),
            SessionCommand::Edit(EditCommand::Undo),
            SessionCommand::Edit(EditCommand::Redo),
            SessionCommand::Edit(EditCommand::Delete),
            SessionCommand::Pin,
            SessionCommand::Capture,
            SessionCommand::Edit(EditCommand::Back),
        ]);
        assert_eq!(commands, expected);
        let groups: Vec<_> = layout.iter().map(|b| b.group).collect();
        assert_eq!(
            groups,
            [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4]
        );
        // Laid out left to right with a wider gap between groups.
        let gap = |i: usize| layout[i + 1].rect.0 - (layout[i].rect.0 + layout[i].rect.2);
        assert_eq!(gap(0), BTN_GAP);
        assert_eq!(gap(7), GROUP_GAP);
        assert_eq!(gap(10), GROUP_GAP);
        assert_eq!(gap(13), GROUP_GAP);
        assert_eq!(gap(16), GROUP_GAP);
        // Only the current tool is active; the settings show what is set.
        let active: Vec<_> = layout
            .iter()
            .filter(|b| matches!(b.kind, ToolKind::Tool { active: true, .. }))
            .map(|b| b.command.clone())
            .collect();
        assert_eq!(
            active,
            [SessionCommand::Edit(EditCommand::Tool(Tool::Ellipse))]
        );
        assert!(matches!(
            layout[11].kind,
            ToolKind::Swatch {
                color: 0xff34_c759,
                ..
            }
        ));
        let value = |i: usize| match &layout[i].kind {
            ToolKind::Chip { value, .. } => value.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(value(12), "On");
        assert_eq!(value(13), "6 px");
        assert!(render_toolbar(&layout, prefs(), &appearance(), 1, None).is_some());
        // It fits a 1280 px wide screen.
        let narrow = editor_toolbar_layout(1280, 800, &appearance(), tools);
        let last = narrow.last().unwrap().rect;
        assert!(
            narrow[0].rect.0 > 0.0 && last.0 + last.2 < 1280.0,
            "{last:?}"
        );
    }

    #[test]
    fn a_panel_fills_as_its_rounded_path_does() {
        let c = (32, 32, 36, 236);
        for (x, y, w, h, r) in [
            (0.0, 0.0, 300.0, 90.0, 24.0),
            (3.5, 2.25, 120.6, 40.3, 12.0),
            (10.0, 10.0, 30.0, 30.0, 40.0),
        ] {
            let mut path = Pixmap::new(320, 100).unwrap();
            let mut fast = path.clone();
            fill_round_rect(&mut path, x, y, w, h, r, c);
            fill_panel(&mut fast, x, y, w, h, r, c);
            let worst = path
                .pixels()
                .iter()
                .zip(fast.pixels())
                .map(|(a, b)| a.alpha().abs_diff(b.alpha()))
                .max()
                .unwrap();
            assert!(worst <= 48, "{worst} at {x} {y} {w} {h} {r}");
            let alpha = |pm: &Pixmap| {
                pm.pixels()
                    .iter()
                    .map(|p| u64::from(p.alpha()))
                    .sum::<u64>()
            };
            let (a, b) = (alpha(&path), alpha(&fast));
            assert!(a.abs_diff(b) * 100 < a, "{a} vs {b}");
        }
    }

    /// The editor row with the swatch popover open on `theme` and `recent`.
    fn popover(color: u32, theme: &[u32], recent: &[u32]) -> Vec<ToolButton> {
        use crate::editor::{Swatches, Tools};
        let tools = Tools {
            color,
            swatches: Some(Swatches::new(theme, recent)),
            ..Tools::default()
        };
        editor_toolbar_layout(1920, 1080, &appearance(), tools)
    }

    #[test]
    fn the_swatch_popover_offers_the_theme_then_the_recent_colours() {
        use crate::editor::EditCommand;
        let (a, b, c) = (0xffff_3b30, 0xff0a_84ff, 0xff12_3456);
        let layout = popover(b, &[a, b], &[c]);
        let colours: Vec<_> = layout
            .iter()
            .take_while(|b| matches!(b.kind, ToolKind::Colour { .. }))
            .collect();
        let commands: Vec<_> = colours.iter().map(|b| b.command.clone()).collect();
        let set = |c| SessionCommand::Edit(EditCommand::SetColor(c));
        assert_eq!(commands, [set(a), set(b), set(c)]);
        // The recent colours are a group of their own.
        let groups: Vec<_> = colours.iter().map(|b| b.group).collect();
        assert_eq!(groups[0], groups[1]);
        assert_ne!(groups[1], groups[2]);
        // Only the colour drawing is marked.
        let active: Vec<_> = colours
            .iter()
            .map(|b| matches!(b.kind, ToolKind::Colour { active: true, .. }))
            .collect();
        assert_eq!(active, [false, true, false]);
        // A row of its own above the toolbar, on the surface.
        let rest = &layout[colours.len()..];
        let top = rest.iter().map(|b| b.rect.1).fold(f32::MAX, f32::min);
        let y = colours[0].rect.1;
        assert!(colours.iter().all(|b| b.rect.1 == y && y + b.rect.3 < top));
        assert!(y > 0.0 && colours[0].rect.0 > 0.0);
        // The rest of the row is as it was.
        let closed = editor_toolbar_layout(
            1920,
            1080,
            &appearance(),
            crate::editor::Tools {
                color: b,
                ..crate::editor::Tools::default()
            },
        );
        assert_eq!(rest.len(), closed.len());
        // With nothing used yet only the theme shows.
        assert_eq!(
            popover(a, &[a, b], &[])
                .iter()
                .filter(|b| matches!(b.kind, ToolKind::Colour { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn the_swatch_popover_draws_each_colour() {
        let (a, c) = (0xffff_3b30, 0xff12_3456);
        let layout = popover(a, &[a], &[c]);
        let (pm, ox, oy) = render_toolbar(&layout, prefs(), &appearance(), 1, None).unwrap();
        for (button, colour) in layout.iter().zip([a, c]) {
            let (x, y, w, h) = button.rect;
            let (px, py) = ((x + w / 2.0) as i32 - ox, (y + h / 2.0) as i32 - oy);
            let p = pm.pixel(px as u32, py as u32).unwrap();
            let [_, r, g, b] = colour.to_be_bytes();
            assert_eq!((p.red(), p.green(), p.blue()), (r, g, b), "{colour:08x}");
        }
    }

    #[test]
    #[ignore = "a budget: run with --release -- --ignored"]
    fn opening_the_swatch_popover_fits_its_budget() {
        let theme = [
            0xff0a_84ff,
            0xffff_3b30,
            0xffff_cc00,
            0xff34_c759,
            0xffff_ffff,
            0xff00_0000,
        ];
        let recent = [
            0xff12_3456,
            0xff65_4321,
            0xff11_2233,
            0xff44_5566,
            0xff77_8899,
        ];
        let appearance = appearance();
        let mut times = Vec::new();
        for _ in 0..200 {
            let start = std::time::Instant::now();
            let tools = crate::editor::Tools {
                swatches: std::env::var("CLOSED")
                    .is_err()
                    .then(|| crate::editor::Swatches::new(&theme, &recent)),
                ..crate::editor::Tools::default()
            };
            let layout = editor_toolbar_layout(3840, 2160, &appearance, tools);
            let mid = start.elapsed();
            let toolbar = render_toolbar(&layout, prefs(), &appearance, 2, None);
            if std::env::var("SPLIT").is_ok() {
                eprintln!("layout {mid:?}");
            }
            times.push(start.elapsed());
            assert!(toolbar.is_some());
        }
        times.sort();
        let p95 = times[times.len() * 95 / 100];
        eprintln!("swatch popover p95: {p95:?}");
        assert!(p95 <= std::time::Duration::from_millis(2), "took {p95:?}");
    }

    fn cursor_chip(prefs: GraphicalPreferences, frame_cursor: bool) -> (String, SessionCommand) {
        let layout = toolbar_layout(1920, 1080, prefs, frame_cursor, &appearance());
        layout
            .into_iter()
            .find_map(|b| match b.kind {
                ToolKind::Chip {
                    category: "Cursor",
                    value,
                    shortcut: 'C',
                } => Some((value, b.command)),
                _ => None,
            })
            .expect("a Cursor chip")
    }

    #[test]
    fn the_cursor_chip_toggles_and_says_when_a_change_waits_for_the_next_shot() {
        let hidden = prefs();
        let shown = GraphicalPreferences {
            cursor: true,
            ..prefs()
        };
        assert_eq!(
            cursor_chip(hidden, false),
            ("Off".to_string(), SessionCommand::SetCursor(true))
        );
        assert_eq!(
            cursor_chip(shown, true),
            ("On".to_string(), SessionCommand::SetCursor(false))
        );
        // The screen on show was frozen with the old choice.
        assert_eq!(cursor_chip(shown, false).0, "On next shot");
        assert_eq!(cursor_chip(hidden, true).0, "Off next shot");
    }

    #[test]
    fn mode_and_location_labels_name_what_they_capture_and_where() {
        let layout = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        let labels: Vec<&str> = layout
            .iter()
            .filter_map(|b| match b.kind {
                ToolKind::Mode { label, .. } => Some(label),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["Area", "Window", "Screen"]);
        assert_eq!(
            location_value(SaveLocationChoice::CurrentDirectory),
            "This folder"
        );
    }

    /// Painted (alpha > 127) pixels of `pm` as `(x, y)`.
    fn painted(pm: &Pixmap) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for y in 0..pm.height() {
            for x in 0..pm.width() {
                if rgba_at(pm, x, y).3 > 127 {
                    out.push((x, y));
                }
            }
        }
        out
    }

    #[test]
    fn cycle_cue_is_a_right_chevron_that_scales() {
        for scale in [1.0_f32, 2.0, 4.0] {
            let size = (CUE_W * scale * 3.0).ceil() as u32;
            let mut pm = Pixmap::new(size, size).unwrap();
            let cy = size as f32 / 2.0;
            draw_cycle_cue(&mut pm, CUE_W * scale, cy, scale, (255, 255, 255, 255));
            let px = painted(&pm);
            assert!(!px.is_empty(), "scale {scale}");
            let (min_x, max_x) = (
                px.iter().map(|p| p.0).min().unwrap(),
                px.iter().map(|p| p.0).max().unwrap(),
            );
            let (min_y, max_y) = (
                px.iter().map(|p| p.1).min().unwrap(),
                px.iter().map(|p| p.1).max().unwrap(),
            );
            // Taller than wide, and sized in logical units.
            assert!(max_y - min_y > max_x - min_x, "scale {scale}: {px:?}");
            assert!((max_y - min_y + 1) as f32 >= 6.0 * scale, "scale {scale}");
            // The tip (rightmost pixels) sits on the centre line...
            let tip: Vec<u32> = px.iter().filter(|p| p.0 == max_x).map(|p| p.1).collect();
            assert!(
                tip.iter()
                    .all(|&y| (y as f32 + 0.5 - cy).abs() <= 1.5 * scale)
            );
            // ...and the open left side has nothing on it.
            assert!(
                !px.iter()
                    .any(|&(x, y)| x == min_x && (y as f32 + 0.5 - cy).abs() < scale)
            );
        }
    }

    #[test]
    fn text_sizes_are_large_enough_to_read() {
        assert_eq!(
            [LABEL_PX, VAL_PX, CAT_PX, SHORT_PX],
            [15.0, 14.5, 13.5, 11.5]
        );
        // Every role still fits inside a button with room to spare.
        const _: () = assert!(LABEL_PX * 1.5 < BTN_H);
    }

    #[test]
    fn bundled_font_has_no_return_symbol_glyph() {
        let font = appearance();
        assert_eq!(font.font().glyph_id('\u{23ce}').0, 0);
        assert_ne!(font.font().glyph_id('e').0, 0);
    }

    #[test]
    fn capture_hint_draws_a_return_arrow_with_the_bundled_font() {
        let appearance = appearance();
        let p = prefs();
        let layout = toolbar_layout(1920, 1080, p, false, &appearance);
        let capture = layout
            .iter()
            .position(|b| b.command == SessionCommand::Capture)
            .unwrap();
        let scale = 2.0;
        let (pm, _, _) = render_toolbar(&layout, p, &appearance, 2, None).unwrap();
        let first = &layout[0];
        let (ox, oy) = (first.rect.0 - PANEL_PAD_X, first.rect.1 - PANEL_PAD_Y);
        let (bx, by, bw, bh) = layout[capture].rect;
        let label_end =
            bx + BTN_PAD_X + text_width(appearance.font(), "Capture", LABEL_PX) + HINT_GAP / 2.0;
        let x0 = ((label_end - ox) * scale) as u32;
        let x1 = ((bx + bw - ox) * scale) as u32;
        let (y0, y1) = (((by - oy) * scale) as u32, ((by + bh - oy) * scale) as u32);
        // Count light hint pixels on the accent pill to the right of the label.
        let lit = (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let (r, g, b, _) = rgba_at(&pm, x, y);
                r > 150 && g > 180 && b > 230
            })
            .count();
        assert!(lit as f32 >= 12.0 * scale, "only {lit} hint pixels");
    }

    fn docked(avoid: Option<(f32, f32, f32, f32)>) -> (Vec<ToolButton>, Dock) {
        let row = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        dock(row, 1920, 1080, avoid, Dock::Bottom)
    }

    /// The toolbar docked from `at`, as `(where, panel)`.
    fn docked_from(at: Dock, avoid: Option<(f32, f32, f32, f32)>) -> (Dock, (f32, f32, f32, f32)) {
        let row = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        let (layout, at) = dock(row, 1920, 1080, avoid, at);
        (at, panel_rect(&layout))
    }

    #[test]
    fn a_moved_toolbar_stays_put_once_the_selection_clears_it() {
        // Clear of the bottom again, but the top is clear too: no jump back.
        let (at, panel) = docked_from(Dock::Top, Some((200.0, 300.0, 600.0, 300.0)));
        assert_eq!(at, Dock::Top);
        assert_eq!(panel.1, EDGE_MARGIN);
        let (at, _) = docked_from(Dock::Top, None);
        assert_eq!(at, Dock::Top);
        let (at, panel) = docked_from(Dock::Right, Some((200.0, 300.0, 600.0, 300.0)));
        assert_eq!(at, Dock::Right);
        assert!(panel.0 > 1920.0 / 2.0);
        let (at, _) = docked_from(Dock::Left, None);
        assert_eq!(at, Dock::Left);
    }

    #[test]
    fn a_moved_toolbar_moves_again_when_a_selection_reaches_it() {
        // At the top, a selection up there sends it back to the bottom.
        let (at, _) = docked_from(Dock::Top, Some((700.0, 40.0, 400.0, 300.0)));
        assert_eq!(at, Dock::Bottom);
        // On the right, a tall selection there sends it to the left.
        let (at, _) = docked_from(Dock::Right, Some((900.0, 0.0, 1020.0, 1080.0)));
        assert_eq!(at, Dock::Left);
        // With nowhere clear it stays where it is rather than jump.
        let (at, _) = docked_from(Dock::Top, Some((0.0, 0.0, 1920.0, 1080.0)));
        assert_eq!(at, Dock::Top);
    }

    #[test]
    fn the_toolbar_stays_at_the_bottom_clear_of_the_selection() {
        let row = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        let (layout, at) = docked(Some((200.0, 100.0, 600.0, 400.0)));
        assert_eq!(at, Dock::Bottom);
        let rects = |l: &[ToolButton]| l.iter().map(|b| b.rect).collect::<Vec<_>>();
        assert_eq!(rects(&layout), rects(&row));
        let (_, at) = docked(None);
        assert_eq!(at, Dock::Bottom);
    }

    #[test]
    fn a_selection_near_the_bottom_sends_the_toolbar_to_the_top() {
        let row = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        // Ends a few pixels above the bar: too near to leave it there.
        let bar_top = panel_rect(&row).1;
        let avoid = (700.0, 500.0, 400.0, bar_top - 504.0);
        let (layout, at) = docked(Some(avoid));
        assert_eq!(at, Dock::Top);
        let panel = panel_rect(&layout);
        assert_eq!(panel.1, EDGE_MARGIN);
        assert!(!overlap(panel, avoid));
        // Still a row, in the same order, at the same x.
        for (moved, b) in layout.iter().zip(&row) {
            assert_eq!(moved.command, b.command);
            assert_eq!(moved.rect.0, b.rect.0);
        }
    }

    #[test]
    fn a_tall_selection_sends_the_toolbar_to_a_side_column() {
        // Top to bottom down the middle-left: neither row is clear.
        let avoid = (300.0, 0.0, 900.0, 1080.0);
        let (layout, at) = docked(Some(avoid));
        assert_eq!(at, Dock::Right);
        let panel = panel_rect(&layout);
        assert!(!overlap(panel, avoid));
        assert!(panel.0 + panel.2 <= 1920.0 && panel.1 >= 0.0 && panel.1 + panel.3 <= 1080.0);
        // One column, top to bottom, every button as wide as the widest.
        let x = layout[0].rect.0;
        let w = layout[0].rect.2;
        for pair in layout.windows(2) {
            assert_eq!(pair[1].rect.0, x);
            assert_eq!(pair[1].rect.2, w);
            assert!(pair[1].rect.1 >= pair[0].rect.1 + pair[0].rect.3);
        }
        for (i, b) in layout.iter().enumerate() {
            let (cx, cy) = (b.rect.0 + b.rect.2 / 2.0, b.rect.1 + b.rect.3 / 2.0);
            assert_eq!(button_at(&layout, cx.into(), cy.into()), Some(i));
        }
    }

    #[test]
    fn a_tall_selection_on_the_right_sends_the_toolbar_left() {
        let avoid = (900.0, 0.0, 1020.0, 1080.0);
        let (layout, at) = docked(Some(avoid));
        assert_eq!(at, Dock::Left);
        assert!(!overlap(panel_rect(&layout), avoid));
    }

    #[test]
    fn a_selection_over_everything_leaves_the_toolbar_at_the_bottom() {
        let (_, at) = docked(Some((0.0, 0.0, 1920.0, 1080.0)));
        assert_eq!(at, Dock::Bottom);
    }

    /// The distinct rows of `layout`, top first, as their button y.
    fn rows(layout: &[ToolButton]) -> Vec<f32> {
        let mut ys: Vec<f32> = layout.iter().map(|b| b.rect.1).collect();
        ys.sort_by(f32::total_cmp);
        ys.dedup();
        ys
    }

    /// Every button of `layout` is on a `w`-wide output, none overlap, and
    /// they read left to right, top to bottom, in their order.
    fn assert_fits(layout: &[ToolButton], w: f32) {
        let panel = panel_rect(layout);
        assert!(
            panel.0 >= 0.0 && panel.0 + panel.2 <= w,
            "panel {panel:?} off a {w} px output"
        );
        for pair in layout.windows(2) {
            let (a, b) = (pair[0].rect, pair[1].rect);
            assert!(!overlap(a, b), "{a:?} overlaps {b:?}");
            assert!(
                b.1 > a.1 || (b.1 == a.1 && b.0 > a.0),
                "{:?} comes before {:?}",
                pair[1].command,
                pair[0].command
            );
        }
    }

    #[test]
    fn a_row_too_wide_for_the_output_wraps_onto_more_rows() {
        let wide = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        assert_eq!(rows(&wide).len(), 1);
        let layout = toolbar_layout(1000, 800, prefs(), false, &appearance());
        assert_eq!(layout.len(), wide.len());
        assert!(rows(&layout).len() > 1, "still one row on a narrow output");
        assert_fits(&layout, 1000.0);
        // The bottom row sits where the single row does.
        let panel = panel_rect(&layout);
        assert_eq!(panel.1 + panel.3, 800.0 - EDGE_MARGIN);
        // Rows break between groups: no group is split across two.
        for pair in layout.windows(2) {
            if pair[0].rect.1 != pair[1].rect.1 {
                assert_ne!(pair[0].group, pair[1].group);
            }
        }
        let cancel = layout
            .iter()
            .position(|b| b.command == SessionCommand::Cancel)
            .expect("a cancel button");
        let (x, y, w, h) = layout[cancel].rect;
        assert_eq!(
            button_at(&layout, f64::from(x + w / 2.0), f64::from(y + h / 2.0)),
            Some(cancel)
        );
    }

    #[test]
    fn a_group_too_wide_for_a_row_breaks_between_its_buttons() {
        let layout = toolbar_layout(420, 900, prefs(), false, &appearance());
        assert_fits(&layout, 420.0);
        let editor = editor_toolbar_layout(360, 900, &appearance(), Tools::default());
        assert!(rows(&editor).len() > 1);
        assert_fits(&editor, 360.0);
    }

    #[test]
    fn a_wrapped_toolbar_docks_at_the_top_in_one_piece() {
        let row = toolbar_layout(1000, 800, prefs(), false, &appearance());
        let below = panel_rect(&row);
        let (layout, at) = dock(
            row.clone(),
            1000,
            800,
            Some((100.0, 300.0, 800.0, 480.0)),
            Dock::Bottom,
        );
        assert_eq!(at, Dock::Top);
        let panel = panel_rect(&layout);
        assert_eq!(panel.1, EDGE_MARGIN);
        assert_eq!(panel.3, below.3);
        assert_eq!(rows(&layout).len(), rows(&row).len());
        assert_fits(&layout, 1000.0);
    }

    #[test]
    fn a_wrapped_toolbar_renders_its_rows() {
        let layout = toolbar_layout(1000, 800, prefs(), false, &appearance());
        let (pixmap, _, oy) =
            render_toolbar(&layout, prefs(), &appearance(), 1, None).expect("a toolbar");
        assert!(pixmap.width() <= 1000);
        assert!(pixmap.height() as f32 > BTN_H + 2.0 * PANEL_PAD_Y);
        assert_eq!(oy, panel_rect(&layout).1.round() as i32);
    }

    #[test]
    fn a_column_too_tall_for_the_output_is_not_used() {
        let row = toolbar_layout(1920, 300, prefs(), false, &appearance());
        let (_, at) = dock(
            row,
            1920,
            300,
            Some((300.0, 0.0, 900.0, 300.0)),
            Dock::Bottom,
        );
        assert_eq!(at, Dock::Bottom);
    }

    #[test]
    fn a_side_column_renders_tall_and_narrow() {
        let (layout, at) = docked(Some((300.0, 0.0, 900.0, 1080.0)));
        assert_eq!(at, Dock::Right);
        let (pm, ox, oy) = render_toolbar(&layout, prefs(), &appearance(), 1, None).unwrap();
        let panel = panel_rect(&layout);
        assert_eq!((ox, oy), (panel.0.round() as i32, panel.1.round() as i32));
        assert_eq!(pm.width(), panel.2.ceil() as u32);
        assert_eq!(pm.height(), panel.3.ceil() as u32);
        assert!(pm.height() > pm.width());
    }

    #[test]
    fn layout_is_empty_for_zero_sized_surface() {
        assert!(toolbar_layout(0, 0, prefs(), false, &appearance()).is_empty());
    }

    #[test]
    fn buttons_are_left_to_right_and_non_overlapping() {
        let layout = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        for pair in layout.windows(2) {
            let a_right = pair[0].rect.0 + pair[0].rect.2;
            assert!(pair[1].rect.0 >= a_right, "buttons must not overlap");
        }
    }

    #[test]
    fn button_at_hits_each_button_center() {
        let layout = toolbar_layout(1920, 1080, prefs(), false, &appearance());
        for (i, b) in layout.iter().enumerate() {
            let cx = (b.rect.0 + b.rect.2 / 2.0) as f64;
            let cy = (b.rect.1 + b.rect.3 / 2.0) as f64;
            assert_eq!(button_at(&layout, cx, cy), Some(i));
        }
        assert_eq!(button_at(&layout, 0.0, 0.0), None);
    }

    #[test]
    fn render_toolbar_produces_non_empty_pixmap_for_every_prefs() {
        use crate::session::GraphicalFormat;
        let outputs = [
            OutputDestination::Clipboard,
            OutputDestination::Save,
            OutputDestination::CopyAndSave,
        ];
        let formats = [GraphicalFormat::Png, GraphicalFormat::Jpg];
        let locations = [
            SaveLocationChoice::Screenshots,
            SaveLocationChoice::CurrentDirectory,
        ];
        let modes = [
            CaptureMode::Area,
            CaptureMode::Window,
            CaptureMode::FullScreen,
        ];
        for &output in &outputs {
            for &format in &formats {
                for &location in &locations {
                    for &mode in &modes {
                        let p = GraphicalPreferences {
                            output,
                            format,
                            location,
                            mode,
                            cursor: mode == CaptureMode::Window,
                            guides: mode == CaptureMode::Area,
                            quick: crate::session::QuickMode::Off,
                        };
                        let appearance = appearance();
                        let layout = toolbar_layout(1920, 1080, p, false, &appearance);
                        let (pm, ox, oy) =
                            render_toolbar(&layout, p, &appearance, 2, None).unwrap();
                        assert!(pm.width() > 0 && pm.height() > 0);
                        assert!(ox >= 0 && oy >= 0);
                        // Some pixels must be painted (panel is opaque-ish).
                        assert!(pm.data().iter().any(|&b| b != 0));
                    }
                }
            }
        }
    }

    #[test]
    fn render_toolbar_scales_pixmap_with_buffer_scale() {
        let appearance = appearance();
        let layout = toolbar_layout(1920, 1080, prefs(), false, &appearance);
        let (p1, _, _) = render_toolbar(&layout, prefs(), &appearance, 1, None).unwrap();
        let (p2, _, _) = render_toolbar(&layout, prefs(), &appearance, 2, None).unwrap();
        // Doubling the scale roughly doubles each dimension.
        assert!(p2.width() >= p1.width() * 2 - 2);
        assert!(p2.height() >= p1.height() * 2 - 2);
    }

    fn rgba_at(pm: &Pixmap, x: u32, y: u32) -> (u8, u8, u8, u8) {
        let i = ((y * pm.width() + x) * 4) as usize;
        let d = pm.data();
        (d[i], d[i + 1], d[i + 2], d[i + 3])
    }

    fn button_fill_px(layout: &[ToolButton], index: usize, scale: f32) -> (u32, u32) {
        let first = &layout[0];
        let ox = first.rect.0 - PANEL_PAD_X;
        let oy = first.rect.1 - PANEL_PAD_Y;
        let (bx, by, bw, _) = layout[index].rect;
        (
            ((bx + bw / 2.0 - ox) * scale).round() as u32,
            ((by + 5.0 - oy) * scale).round() as u32,
        )
    }

    fn button_has_color_near(
        pm: &Pixmap,
        layout: &[ToolButton],
        index: usize,
        scale: f32,
        target: (u8, u8, u8),
        rival: (u8, u8, u8),
    ) -> bool {
        let first = &layout[0];
        let ox = first.rect.0 - PANEL_PAD_X;
        let oy = first.rect.1 - PANEL_PAD_Y;
        let (bx, by, bw, bh) = layout[index].rect;
        let x0 = ((bx - ox + 4.0) * scale).floor().max(0.0) as u32;
        let y0 = ((by - oy + 4.0) * scale).floor().max(0.0) as u32;
        let x1 = ((bx + bw - ox - 4.0) * scale).ceil().min(pm.width() as f32) as u32;
        let y1 = ((by + bh - oy - 4.0) * scale)
            .ceil()
            .min(pm.height() as f32) as u32;
        let dist = |a: (u8, u8, u8), b: (u8, u8, u8)| {
            let dr = i32::from(a.0) - i32::from(b.0);
            let dg = i32::from(a.1) - i32::from(b.1);
            let db = i32::from(a.2) - i32::from(b.2);
            dr * dr + dg * dg + db * db
        };
        for y in y0..y1 {
            for x in x0..x1 {
                let (r, g, b, a) = rgba_at(pm, x, y);
                if a == 0 {
                    continue;
                }
                if dist((r, g, b), target) < dist((r, g, b), rival) {
                    return true;
                }
            }
        }
        false
    }

    fn contrast_theme_appearance() -> Appearance {
        let dir = std::env::temp_dir().join(format!(
            "crabture-render-contrast-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("theme.toml"),
            r##"
version = 1

[colors]
background = "#000000"
foreground = "#FF0000"
accent = "#00FF00"
muted = "#AAAAAA"
selection_background = "#0000FF"
selection_foreground = "#FFFF00"

[font]
family = "Roboto"
"##,
        )
        .unwrap();
        let appearance = crate::appearance::resolve_from_toml(
            "[appearance]\ntheme_file = \"theme.toml\"\n",
            Some(&dir),
            None,
        )
        .unwrap()
        .appearance;
        let _ = std::fs::remove_dir_all(dir);
        appearance
    }

    #[test]
    fn themed_appearance_changes_toolbar_pixels() {
        let dir =
            std::env::temp_dir().join(format!("crabture-render-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("theme.toml"),
            r##"
version = 1

[colors]
background = "#10253F"
foreground = "#EAF3FF"
accent = "#80D4FF"
muted = "#A4B8CF"
selection_background = "#244A70"
selection_foreground = "#FFFFFF"

[font]
family = "JetBrainsMono Nerd Font Mono"
"##,
        )
        .unwrap();
        let themed = crate::appearance::resolve_from_toml(
            "[appearance]\ntheme_file = \"theme.toml\"\n",
            Some(&dir),
            None,
        )
        .unwrap()
        .appearance;
        let default = appearance();
        let default_layout = toolbar_layout(1920, 1080, prefs(), false, &default);
        let themed_layout = toolbar_layout(1920, 1080, prefs(), false, &themed);
        let (pm_default, _, _) =
            render_toolbar(&default_layout, prefs(), &default, 1, None).unwrap();
        let (pm_themed, _, _) = render_toolbar(&themed_layout, prefs(), &themed, 1, None).unwrap();
        assert_ne!(pm_default.data(), pm_themed.data());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn built_in_active_mode_and_capture_keep_legacy_blue_pills() {
        let appearance = appearance();
        let p = prefs();
        let layout = toolbar_layout(1920, 1080, p, false, &appearance);
        let capture = layout
            .iter()
            .position(|b| b.command == SessionCommand::Capture)
            .unwrap();
        let (pm, _, _) = render_toolbar(&layout, p, &appearance, 1, None).unwrap();
        let (ax, ay) = button_fill_px(&layout, 0, 1.0);
        let (cx, cy) = button_fill_px(&layout, capture, 1.0);
        assert_eq!(rgba_at(&pm, ax, ay), (10, 132, 255, 255));
        assert_eq!(rgba_at(&pm, cx, cy), (10, 132, 255, 255));
        assert!(button_has_color_near(
            &pm,
            &layout,
            0,
            1.0,
            (255, 255, 255),
            (10, 132, 255)
        ));
        assert!(button_has_color_near(
            &pm,
            &layout,
            capture,
            1.0,
            (255, 255, 255),
            (10, 132, 255)
        ));
    }

    #[test]
    fn active_mode_uses_selection_pair_and_capture_uses_on_accent() {
        let appearance = contrast_theme_appearance();
        let p = prefs();
        let layout = toolbar_layout(1920, 1080, p, false, &appearance);
        let capture = layout
            .iter()
            .position(|b| b.command == SessionCommand::Capture)
            .unwrap();
        let inactive = layout
            .iter()
            .position(|b| matches!(b.command, SessionCommand::SetMode(CaptureMode::Window)))
            .unwrap();
        let (pm, _, _) = render_toolbar(&layout, p, &appearance, 1, None).unwrap();
        let scale = 1.0;

        let (ax, ay) = button_fill_px(&layout, 0, scale);
        assert_eq!(rgba_at(&pm, ax, ay), (0, 0, 255, 255));
        assert!(button_has_color_near(
            &pm,
            &layout,
            0,
            scale,
            (255, 255, 0),
            (0, 0, 255)
        ));

        let (cx, cy) = button_fill_px(&layout, capture, scale);
        assert_eq!(rgba_at(&pm, cx, cy), (0, 255, 0, 255));
        assert!(button_has_color_near(
            &pm,
            &layout,
            capture,
            scale,
            (0, 0, 0),
            (0, 255, 0)
        ));

        let (ix, iy) = button_fill_px(&layout, inactive, scale);
        assert_eq!(rgba_at(&pm, ix, iy), (0, 0, 0, 236));
        // No selection blue or accent green anywhere on the inactive button
        // (its red text and grey hints are neither).
        assert!(!button_has_dominant_channel(
            &pm, &layout, inactive, scale, 2
        ));
        assert!(!button_has_dominant_channel(
            &pm, &layout, inactive, scale, 1
        ));
    }

    /// Whether any pixel of button `index` is clearly tinted towards RGB
    /// `channel` (0 = red, 1 = green, 2 = blue).
    fn button_has_dominant_channel(
        pm: &Pixmap,
        layout: &[ToolButton],
        index: usize,
        scale: f32,
        channel: usize,
    ) -> bool {
        let first = &layout[0];
        let ox = first.rect.0 - PANEL_PAD_X;
        let oy = first.rect.1 - PANEL_PAD_Y;
        let (bx, by, bw, bh) = layout[index].rect;
        let x0 = ((bx - ox) * scale).floor().max(0.0) as u32;
        let y0 = ((by - oy) * scale).floor().max(0.0) as u32;
        let x1 = ((bx + bw - ox) * scale).ceil().min(pm.width() as f32) as u32;
        let y1 = ((by + bh - oy) * scale).ceil().min(pm.height() as f32) as u32;
        (y0..y1).any(|y| {
            (x0..x1).any(|x| {
                let (r, g, b, _) = rgba_at(pm, x, y);
                let c = [i32::from(r), i32::from(g), i32::from(b)];
                (0..3).all(|o| o == channel || c[channel] > c[o] + 64)
            })
        })
    }

    fn sample_theme_appearance() -> Appearance {
        let dir = std::env::temp_dir().join(format!(
            "crabture-render-sample-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("theme.toml"),
            r##"
version = 1

[colors]
background = "#10253F"
foreground = "#EAF3FF"
accent = "#80D4FF"
muted = "#A4B8CF"
selection_background = "#244A70"
selection_foreground = "#FFFFFF"

[font]
family = "Roboto"
"##,
        )
        .unwrap();
        let appearance = crate::appearance::resolve_from_toml(
            "[appearance]\ntheme_file = \"theme.toml\"\n",
            Some(&dir),
            None,
        )
        .unwrap()
        .appearance;
        let _ = std::fs::remove_dir_all(dir);
        appearance
    }

    /// Toolbar snapshots for docs/ui-readability-audit.md, written to
    /// `$CRABTURE_SNAPSHOT_DIR` (default `target/ui-snapshots`).  Each frame is
    /// composited over a mid-grey backdrop standing in for a dimmed desktop.
    #[test]
    #[ignore = "writes PNG snapshots for the UI readability audit"]
    fn write_ui_snapshots() {
        let out = std::env::var_os("CRABTURE_SNAPSHOT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ui-snapshots")
            });
        std::fs::create_dir_all(&out).unwrap();
        let with = |mode, output| GraphicalPreferences {
            mode,
            output,
            ..prefs()
        };
        let states = [
            (
                "area",
                with(CaptureMode::Area, OutputDestination::Clipboard),
                None,
            ),
            (
                "window",
                with(CaptureMode::Window, OutputDestination::Clipboard),
                None,
            ),
            (
                "screen",
                with(CaptureMode::FullScreen, OutputDestination::Clipboard),
                None,
            ),
            (
                "save",
                with(CaptureMode::Area, OutputDestination::Save),
                None,
            ),
            (
                "copy-save",
                with(CaptureMode::Area, OutputDestination::CopyAndSave),
                None,
            ),
            (
                "hover-window",
                with(CaptureMode::Area, OutputDestination::Clipboard),
                Some(1),
            ),
        ];
        for (palette, appearance) in [
            ("builtin", appearance()),
            ("swatches", sample_theme_appearance()),
        ] {
            for scale in [1, 2] {
                for (state, p, hovered) in states {
                    let layout = toolbar_layout(1920, 1080, p, false, &appearance);
                    let (bar, _, _) =
                        render_toolbar(&layout, p, &appearance, scale, hovered).unwrap();
                    let pad = 12 * scale as u32;
                    let mut frame =
                        Pixmap::new(bar.width() + 2 * pad, bar.height() + 2 * pad).unwrap();
                    frame.fill(Color::from_rgba8(70, 70, 74, 255));
                    frame.draw_pixmap(
                        pad as i32,
                        pad as i32,
                        bar.as_ref(),
                        &PixmapPaint::default(),
                        Transform::identity(),
                        None,
                    );
                    frame
                        .save_png(out.join(format!("{palette}-{scale}x-{state}.png")))
                        .unwrap();
                }
            }
        }
    }

    #[test]
    fn themed_hover_wash_is_visibly_distinct_from_the_panel() {
        let appearance = sample_theme_appearance();
        let p = prefs();
        let layout = toolbar_layout(1920, 1080, p, false, &appearance);
        let window = 1;
        let (plain, _, _) = render_toolbar(&layout, p, &appearance, 1, None).unwrap();
        let (hovered, _, _) = render_toolbar(&layout, p, &appearance, 1, Some(window)).unwrap();
        let (x, y) = button_fill_px(&layout, window, 1.0);
        let (a, b) = (rgba_at(&plain, x, y), rgba_at(&hovered, x, y));
        let delta = i32::from(a.0).abs_diff(i32::from(b.0))
            + i32::from(a.1).abs_diff(i32::from(b.1))
            + i32::from(a.2).abs_diff(i32::from(b.2));
        assert!(delta >= 40, "hover {b:?} vs panel {a:?}");
    }

    #[test]
    fn hover_wash_skips_selected_and_capture_and_redraws_inactive() {
        let appearance = contrast_theme_appearance();
        let p = prefs();
        let layout = toolbar_layout(1920, 1080, p, false, &appearance);
        let capture = layout
            .iter()
            .position(|b| b.command == SessionCommand::Capture)
            .unwrap();
        let inactive = layout
            .iter()
            .position(|b| matches!(b.command, SessionCommand::SetMode(CaptureMode::Window)))
            .unwrap();
        let (plain, _, _) = render_toolbar(&layout, p, &appearance, 1, None).unwrap();
        let (hovered_inactive, _, _) =
            render_toolbar(&layout, p, &appearance, 1, Some(inactive)).unwrap();
        let (hovered_selected, _, _) = render_toolbar(&layout, p, &appearance, 1, Some(0)).unwrap();
        let (hovered_capture, _, _) =
            render_toolbar(&layout, p, &appearance, 1, Some(capture)).unwrap();

        assert_ne!(plain.data(), hovered_inactive.data());
        assert_eq!(plain.data(), hovered_selected.data());
        assert_eq!(plain.data(), hovered_capture.data());

        let (ix, iy) = button_fill_px(&layout, inactive, 1.0);
        assert_ne!(rgba_at(&hovered_inactive, ix, iy), rgba_at(&plain, ix, iy));
        let (ax, ay) = button_fill_px(&layout, 0, 1.0);
        assert_eq!(rgba_at(&hovered_inactive, ax, ay), (0, 0, 255, 255));
        let (cx, cy) = button_fill_px(&layout, capture, 1.0);
        assert_eq!(rgba_at(&hovered_inactive, cx, cy), (0, 255, 0, 255));
    }

    #[test]
    fn hit_testing_uses_the_same_font_as_layout() {
        let appearance = appearance();
        let layout = toolbar_layout(1920, 1080, prefs(), false, &appearance);
        for (i, button) in layout.iter().enumerate() {
            let cx = (button.rect.0 + button.rect.2 / 2.0) as f64;
            let cy = (button.rect.1 + button.rect.3 / 2.0) as f64;
            assert_eq!(button_at(&layout, cx, cy), Some(i));
        }
        let (pm, _, _) = render_toolbar(&layout, prefs(), &appearance, 2, None).unwrap();
        assert!(pm.width() > 0 && pm.height() > 0);
    }
}
