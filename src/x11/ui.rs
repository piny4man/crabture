//! The X11 overlay's state: what each monitor shows and how input changes it.
//!
//! Nothing here talks to the X server, so it can be tested without one.  All
//! coordinates are physical pixels; only the toolbar is laid out in logical
//! pixels (physical divided by the integer UI scale), like on Wayland.

use crate::appearance::Appearance;
use crate::editor::{self, Backdrop, EditCommand, Editor};
use crate::loupe;
use crate::open::WindowRect;
use crate::overlay::{
    AreaDrag, CLEAR_PIXEL, OverlayResult, SelectionRect, capture_window_command,
    clamp_selection_rect, confirmed_capture_command, drawn_selection_rect, hit_resize_handle,
    mode_selection_command, move_selection_rect, point_in_rect, quick_area_command,
    resize_selection_rect, selection_outline, selection_rect_from_drag, shortcut_session_command,
    window_click_preferences, window_highlight_outline, window_rect_at_point,
    window_target_crosshair,
};
use crate::render;
use crate::scene::{Annotations, Guides, Outline, Rect, Scene, Sprite};
use crate::selection::{self, KeyEffect, KeyModifiers, LastRegion, SizeEntry};
use crate::session::{CaptureMode, GraphicalPreferences, SessionCommand};
use image::RgbaImage;
use smithay_client_toolkit::seat::keyboard::Keysym;
use tiny_skia::Pixmap;

const LEFT_BUTTON: u8 = 1;
const RIGHT_BUTTON: u8 = 3;
/// The core protocol's wheel: buttons 4 and 5 are a step up and down.
const WHEEL_UP: u8 = 4;
const WHEEL_DOWN: u8 = 5;

/// How near a stroke a click grabs it, in logical pixels.
const GRAB_TOLERANCE: i32 = 8;

/// What the overlay is open for.
#[derive(Clone, Copy, Debug)]
pub enum Purpose {
    /// The screenshot HUD, with its toolbar and capture modes.
    Hud(GraphicalPreferences),
    /// `--select`: one drag picks an area.
    Select,
    /// `--pick-color`: one click picks the color under the loupe.
    Pick,
}

/// How the overlay ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Cancelled,
    Command(SessionCommand),
    Selected(OverlayResult),
    /// The `#rrggbb` picked with `--pick-color`.
    Picked(String),
}

/// The overlay on one monitor.
struct Panel {
    name: String,
    origin: (i32, i32),
    size: (u32, u32),
    start: Option<(f64, f64)>,
    current: Option<(f64, f64)>,
    selection: Option<SelectionRect>,
    area_drag: Option<AreaDrag>,
    hovered_button: Option<usize>,
    highlighted_window: Option<WindowRect>,
    window_target: Option<(u32, u32)>,
    /// Where the toolbar was last drawn: it stays there until a selection
    /// reaches it.
    dock: render::Dock,
}

impl Panel {
    fn contains(&self, (x, y): (i32, i32)) -> bool {
        x >= self.origin.0
            && y >= self.origin.1
            && x < self.origin.0 + self.size.0 as i32
            && y < self.origin.1 + self.size.1 as i32
    }

    /// A root window position relative to this monitor, kept on it so a drag
    /// that leaves the monitor stops at its edge.
    fn local(&self, (x, y): (i32, i32)) -> (i32, i32) {
        (
            (x - self.origin.0).clamp(0, self.size.0 as i32),
            (y - self.origin.1).clamp(0, self.size.1 as i32),
        )
    }

    fn clear_pointer(&mut self) {
        self.hovered_button = None;
        self.highlighted_window = None;
        self.window_target = None;
    }

    fn clear_selection(&mut self) {
        self.start = None;
        self.current = None;
        self.selection = None;
        self.area_drag = None;
    }
}

/// The toolbar as last rendered, with the inputs it was rendered for.
struct Toolbar {
    key: (
        GraphicalPreferences,
        (u32, u32),
        Option<usize>,
        Option<editor::Tools>,
        render::Dock,
    ),
    pixmap: Pixmap,
    sprite: Sprite,
}

/// The size label as last drawn, with its text.
struct SizeLabel {
    text: String,
    pixmap: Pixmap,
    generation: u64,
}

/// The loupe as last drawn, with what it shows.
struct Loupe {
    label: loupe::Label,
    pixmap: Pixmap,
    generation: u64,
}

pub struct Ui<'a> {
    purpose: Purpose,
    appearance: Appearance,
    scale: usize,
    panels: Vec<Panel>,
    /// The monitor the pointer is on; it shows the toolbar.
    active: usize,
    /// Last pointer position on the root window.
    pointer: (i32, i32),
    /// Global window rectangles, topmost first.
    window_rects: Vec<WindowRect>,
    toolbar: Option<Toolbar>,
    toolbar_generation: u64,
    outcome: Option<Outcome>,
    /// Whether the frozen screen on show has the pointer drawn in.
    frame_cursor: bool,
    /// Each monitor's frozen screen, read by the loupe; empty for none.
    frames: Vec<&'a RgbaImage>,
    /// Whether the magnifier loupe follows the pointer (`m` toggles it).
    show_loupe: bool,
    loupe: Option<Loupe>,
    loupe_generation: u64,
    /// The modifiers held, read by the arrow keys.
    modifiers: KeyModifiers,
    /// The exact size being typed.
    size_entry: SizeEntry,
    label: Option<SizeLabel>,
    label_generation: u64,
    /// The area captured last, which `r` brings back and whose ratio a Shift
    /// drag keeps.
    last_region: Option<LastRegion>,
    /// The annotation editor, open on the area selected on that monitor.
    editor: Option<(usize, Editor)>,
    /// The monitor whose strength slider the left button is dragging.
    sliding: Option<usize>,
}

impl<'a> Ui<'a> {
    /// `monitors` are `(name, origin, size)`; there must be at least one.
    pub fn new(
        purpose: Purpose,
        appearance: Appearance,
        scale: usize,
        monitors: impl IntoIterator<Item = (String, (i32, i32), (u32, u32))>,
        window_rects: Vec<WindowRect>,
        pointer: (i32, i32),
    ) -> Self {
        let panels = monitors
            .into_iter()
            .map(|(name, origin, size)| Panel {
                name,
                origin,
                size,
                start: None,
                current: None,
                selection: None,
                area_drag: None,
                hovered_button: None,
                highlighted_window: None,
                window_target: None,
                dock: render::Dock::Bottom,
            })
            .collect();
        let frame_cursor = matches!(purpose, Purpose::Hud(p) if p.cursor);
        let mut ui = Self {
            frame_cursor,
            purpose,
            appearance,
            scale: scale.max(1),
            panels,
            active: 0,
            pointer,
            window_rects,
            toolbar: None,
            toolbar_generation: 0,
            outcome: None,
            frames: Vec::new(),
            show_loupe: true,
            loupe: None,
            loupe_generation: 0,
            modifiers: KeyModifiers::default(),
            size_entry: SizeEntry::default(),
            label: None,
            label_generation: 0,
            last_region: None,
            editor: None,
            sliding: None,
        };
        ui.pointer_moved(pointer);
        ui
    }

    /// Let the loupe read each monitor's frozen screen, in monitor order.
    pub fn with_frames(mut self, frames: Vec<&'a RgbaImage>) -> Self {
        self.frames = frames;
        self
    }

    /// Remember the area captured last, for `r` and the Shift drag.
    pub fn with_last_region(mut self, last_region: Option<LastRegion>) -> Self {
        self.last_region = last_region;
        self
    }

    /// The annotation editor open on monitor `idx`, if any.
    pub fn editor(&self, idx: usize) -> Option<&Editor> {
        self.editor
            .as_ref()
            .filter(|(i, _)| *i == idx)
            .map(|(_, editor)| editor)
    }

    /// `e`: open the editor on the confirmed area, when there is one and it
    /// is not being dragged.
    fn open_editor(&mut self) {
        if self.editor.is_some()
            || self
                .preferences()
                .is_none_or(|p| p.mode != CaptureMode::Area)
        {
            return;
        }
        let Some(idx) = self
            .panels
            .iter()
            .position(|p| p.selection.is_some() && p.area_drag.is_none())
        else {
            return;
        };
        let Some((x, y, w, h)) = self.panels[idx].selection.filter(|r| r.2 > 0 && r.3 > 0) else {
            return;
        };
        self.size_entry.clear();
        let tolerance = GRAB_TOLERANCE * self.scale as i32;
        let mut editor = Editor::new((w, h), tolerance)
            .with_palette(editor::palette(&self.appearance.colors))
            .with_strengths(self.appearance.redaction);
        if let Some(frame) = self.frames.get(idx) {
            let (fw, fh) = frame.dimensions();
            if x + w <= fw && y + h <= fh {
                editor = editor.with_backdrop(Backdrop::read(w, h, |row, x0, out| {
                    for (i, px) in out.iter_mut().enumerate() {
                        *px = rgb(frame, x as usize + x0 + i, y as usize + row);
                    }
                }));
            }
        }
        self.editor = Some((idx, editor));
    }

    /// A root position in the open editor's crop pixels.
    fn editor_point(&self, root: (i32, i32)) -> Option<(i32, i32)> {
        let (idx, _) = self.editor.as_ref()?;
        let panel = &self.panels[*idx];
        let (x, y, _, _) = panel.selection?;
        let (px, py) = panel.local(root);
        Some((px - x as i32, py - y as i32))
    }

    pub fn outcome(&self) -> Option<&Outcome> {
        self.outcome.as_ref()
    }

    pub fn into_outcome(self) -> Outcome {
        self.outcome.unwrap_or(Outcome::Cancelled)
    }

    pub fn cancel(&mut self) {
        self.outcome = Some(Outcome::Cancelled);
    }

    /// The name this overlay's latency samples are reported under.
    pub fn surface(&self) -> &'static str {
        match self.purpose {
            Purpose::Hud(_) => "hud",
            Purpose::Select => "select",
            Purpose::Pick => "pick",
        }
    }

    /// The toolbar's preferences as they stand, or `None` for `--select`.
    pub fn preferences(&self) -> Option<GraphicalPreferences> {
        match self.purpose {
            Purpose::Hud(preferences) => Some(preferences),
            Purpose::Select | Purpose::Pick => None,
        }
    }

    fn active_name(&self) -> Option<String> {
        self.panels.get(self.active).map(|p| p.name.clone())
    }

    /// The toolbar button at a monitor-local physical position.
    fn button_at(&self, idx: usize, (x, y): (i32, i32)) -> Option<(usize, SessionCommand)> {
        let preferences = self.preferences()?;
        let layout = self.layout(idx, preferences);
        let scale = self.scale as f64;
        let (x, y) = (f64::from(x) / scale, f64::from(y) / scale);
        Some((
            render::button_at(&layout, x, y)?,
            render::command_at(&layout, x, y)?,
        ))
    }

    /// The strength the slider on monitor `idx` takes with the pointer at
    /// the monitor-local physical `x`.
    fn slider_command(&self, idx: usize, x: i32) -> Option<SessionCommand> {
        let layout = self.layout(idx, self.preferences()?);
        render::slider_command(&layout, f64::from(x) / self.scale as f64)
    }

    fn layout(&self, idx: usize, preferences: GraphicalPreferences) -> Vec<render::ToolButton> {
        self.docked_layout(idx, preferences).0
    }

    /// The toolbar on monitor `idx`, moved out of the way of its selection,
    /// and where it went.
    fn docked_layout(
        &self,
        idx: usize,
        preferences: GraphicalPreferences,
    ) -> (Vec<render::ToolButton>, render::Dock) {
        let panel = &self.panels[idx];
        let (w, h) = (
            panel.size.0 as usize / self.scale,
            panel.size.1 as usize / self.scale,
        );
        let row = if let Some((_, editor)) = &self.editor {
            render::editor_toolbar_layout(w, h, &self.appearance, editor.tools())
        } else {
            render::toolbar_layout(w, h, preferences, self.frame_cursor, &self.appearance)
        };
        // The selection is in physical pixels; the toolbar in logical ones.
        let avoid = (preferences.mode == CaptureMode::Area)
            .then(|| drawn_selection_rect(panel.start, panel.current, panel.selection))
            .flatten()
            .map(|(x, y, rw, rh)| {
                let s = self.scale as f32;
                (x as f32 / s, y as f32 / s, rw as f32 / s, rh as f32 / s)
            });
        render::dock(row, w, h, avoid, panel.dock)
    }

    pub fn pointer_moved(&mut self, root: (i32, i32)) {
        self.pointer = root;
        if self.panels.is_empty() {
            return;
        }
        if let Some(idx) = self.sliding {
            let x = self.panels[idx].local(root).0;
            // Straight to the editor: `apply` would come back here.
            if let Some(SessionCommand::Edit(command)) = self.slider_command(idx, x)
                && let Some((_, editor)) = &mut self.editor
            {
                editor.apply(command);
            }
            return;
        }
        // Where the eyedropper picks.
        if let Some(point) = self.editor_point(root)
            && let Some((_, editor)) = &mut self.editor
        {
            editor.hover(point);
        }
        if self.editor.as_ref().is_some_and(|(_, e)| e.is_dragging()) {
            if let Some(point) = self.editor_point(root)
                && let Some((_, editor)) = &mut self.editor
            {
                editor.motion(point);
            }
            return;
        }
        // A drag stays on the monitor it started on.
        if self.panels[self.active].area_drag.is_some() {
            self.drag_to(root);
            return;
        }
        if let Some(idx) = self.panels.iter().position(|p| p.contains(root))
            && idx != self.active
        {
            self.panels[self.active].clear_pointer();
            self.active = idx;
        }
        let Some(preferences) = self.preferences() else {
            return;
        };
        let idx = self.active;
        let point = self.panels[idx].local(root);
        let hovered = self.button_at(idx, point).map(|(button, _)| button);
        let panel = &mut self.panels[idx];
        panel.clear_pointer();
        panel.hovered_button = hovered;
        if preferences.mode == CaptureMode::Window {
            panel.window_target = Some((point.0 as u32, point.1 as u32));
            if hovered.is_none() {
                panel.highlighted_window = window_rect_at_point(
                    &self.window_rects,
                    panel.origin,
                    (f64::from(point.0), f64::from(point.1)),
                );
            }
        }
    }

    fn drag_to(&mut self, root: (i32, i32)) {
        let ratio = self
            .modifiers
            .shift
            .then(|| selection::locked_ratio(self.last_region.as_ref()));
        let panel = &mut self.panels[self.active];
        let point = panel.local(root);
        match panel.area_drag {
            Some(AreaDrag::Drawing) => {
                let point = (f64::from(point.0), f64::from(point.1));
                panel.current = Some(match (ratio, panel.start) {
                    (Some(ratio), Some(start)) => {
                        selection::lock_aspect(start, point, ratio, panel.size)
                    }
                    _ => point,
                });
            }
            Some(AreaDrag::Moving {
                original,
                pointer_start,
            }) => {
                let delta = (point.0 - pointer_start.0, point.1 - pointer_start.1);
                panel.selection = Some(move_selection_rect(original, delta, panel.size));
            }
            Some(AreaDrag::Resizing { original, handle }) => {
                panel.selection = Some(resize_selection_rect(original, handle, point, panel.size));
            }
            None => {}
        }
    }

    pub fn button_pressed(&mut self, button: u8, root: (i32, i32)) {
        self.pointer_moved(root);
        if button == RIGHT_BUTTON {
            self.cancel();
        }
        // In the editor the wheel sets the stroke width.
        if let (WHEEL_UP | WHEEL_DOWN, Some(_)) = (button, &self.editor) {
            let command = if button == WHEEL_UP {
                EditCommand::Wider
            } else {
                EditCommand::Narrower
            };
            return self.apply(SessionCommand::Edit(command));
        }
        if button != LEFT_BUTTON || self.panels.is_empty() {
            return;
        }
        if matches!(self.purpose, Purpose::Pick) {
            return self.pick();
        }
        let idx = self.active;
        let point = self.panels[idx].local(root);
        if let Some((_, command)) = self.button_at(idx, point) {
            if matches!(command, SessionCommand::Edit(EditCommand::Strength(_))) {
                self.sliding = Some(idx);
            }
            self.apply(command);
            return;
        }
        if let Some((editing, _)) = self.editor {
            // Only the monitor with the area takes presses: they draw or
            // grab a shape, kept inside the area.
            if editing == idx
                && let Some(point) = self.editor_point(root)
                && let Some((_, editor)) = &mut self.editor
            {
                editor.press(point);
            }
            return;
        }
        match self.preferences() {
            Some(preferences) if preferences.mode == CaptureMode::Window => {
                let panel = &self.panels[idx];
                self.outcome = Some(Outcome::Command(capture_window_command(
                    (point.0 as u32, point.1 as u32),
                    panel.size,
                    Some(panel.name.clone()),
                    window_click_preferences(preferences, self.modifiers.ctrl),
                )));
            }
            Some(preferences) if preferences.mode != CaptureMode::Area => {}
            _ => self.start_drag(point),
        }
    }

    fn start_drag(&mut self, point: (i32, i32)) {
        let panel = &mut self.panels[self.active];
        if let Some(rect) = panel.selection {
            let edit = hit_resize_handle(rect, point)
                .map(|handle| AreaDrag::Resizing {
                    original: rect,
                    handle,
                })
                .or_else(|| {
                    point_in_rect(rect, point).then_some(AreaDrag::Moving {
                        original: rect,
                        pointer_start: point,
                    })
                });
            if edit.is_some() {
                panel.area_drag = edit;
                return;
            }
        }
        // One area is captured, so a new one replaces it on every monitor.
        for panel in &mut self.panels {
            panel.clear_selection();
        }
        let panel = &mut self.panels[self.active];
        let start = (f64::from(point.0), f64::from(point.1));
        panel.start = Some(start);
        panel.current = Some(start);
        panel.area_drag = Some(AreaDrag::Drawing);
    }

    pub fn button_released(&mut self, button: u8, root: (i32, i32)) {
        if button == LEFT_BUTTON && self.sliding.take().is_some() {
            return self.pointer_moved(root);
        }
        if button == LEFT_BUTTON
            && let Some(point) = self.editor_point(root)
            && let Some((_, editor)) = &mut self.editor
        {
            editor.release(point);
            return self.pointer_moved(root);
        }
        if button != LEFT_BUTTON
            || self
                .panels
                .get(self.active)
                .is_none_or(|p| p.area_drag.is_none())
        {
            return;
        }
        self.drag_to(root);
        let panel = &mut self.panels[self.active];
        if let (Some(start), Some(current)) = (panel.start.take(), panel.current.take()) {
            panel.selection = Some(clamp_selection_rect(
                selection_rect_from_drag(start, current),
                panel.size,
            ));
        }
        let drew = matches!(panel.area_drag.take(), Some(AreaDrag::Drawing));
        if matches!(self.purpose, Purpose::Select) {
            self.outcome = Some(Outcome::Selected((
                panel.selection,
                panel.size,
                Some(panel.name.clone()),
            )));
            return;
        }
        if drew && let Some(command) = self.quick_command() {
            crate::perf::mark_release(std::time::Instant::now());
            self.outcome = Some(Outcome::Command(command));
            return;
        }
        // The pointer may have ended up on another monitor.
        self.pointer_moved(root);
    }

    /// The capture a release finishes at once in quick mode, unless Ctrl is
    /// held to keep adjusting.
    fn quick_command(&self) -> Option<SessionCommand> {
        let panel = &self.panels[self.active];
        quick_area_command(
            panel.selection?,
            panel.size,
            Some(panel.name.clone()),
            self.preferences()?,
            self.modifiers.ctrl,
        )
    }

    /// The modifiers held for the next key press.
    pub fn set_modifiers(&mut self, modifiers: KeyModifiers) {
        self.modifiers = modifiers;
        // Shift squares or snaps the shape being drawn.
        if let Some((_, editor)) = &mut self.editor {
            editor.set_constrain(modifiers.shift);
        }
    }

    /// The monitor the selection keys act on: the one with the selection,
    /// else the one under the pointer.
    fn keyed_panel(&self) -> usize {
        self.panels
            .iter()
            .position(|p| p.selection.is_some())
            .unwrap_or(self.active)
    }

    /// Arrows and a typed size, in area mode of the HUD.  `true` when the key
    /// was theirs.
    fn selection_key(&mut self, keysym: Keysym) -> bool {
        if self
            .preferences()
            .is_none_or(|p| p.mode != CaptureMode::Area)
        {
            return false;
        }
        let idx = self.keyed_panel();
        let Some(panel) = self.panels.get_mut(idx) else {
            return false;
        };
        if panel.area_drag.is_some() {
            return false;
        }
        match selection::selection_key(
            &mut self.size_entry,
            keysym,
            self.modifiers,
            panel.selection,
            panel.size,
        ) {
            KeyEffect::Unhandled => false,
            KeyEffect::Typed => true,
            KeyEffect::Select(rect) => {
                panel.selection = Some(rect);
                true
            }
        }
    }

    /// Whether a held key repeats: every key while a text is typed, otherwise
    /// only the arrows, which nudge the selection.
    pub fn repeats(&self, keysym: Keysym) -> bool {
        selection::is_arrow(keysym) || self.editor.as_ref().is_some_and(|(_, e)| e.is_typing())
    }

    pub fn key_pressed(&mut self, keysym: Keysym) {
        if matches!(self.purpose, Purpose::Pick) {
            match loupe::pick_key(keysym) {
                Some(loupe::PickKey::Pick) => self.pick(),
                Some(loupe::PickKey::Cancel) => self.cancel(),
                None => {}
            }
            return;
        }
        if let Some((_, editor)) = &self.editor {
            if let Some(command) = editor::session_key(keysym, self.modifiers, editor.is_typing()) {
                self.apply(command);
            }
            return;
        }
        if self.selection_key(keysym) {
            return;
        }
        match keysym {
            Keysym::Escape => return self.cancel(),
            Keysym::m | Keysym::M => {
                self.show_loupe = !self.show_loupe;
                return;
            }
            _ => {}
        }
        let Some(preferences) = self.preferences() else {
            return;
        };
        match keysym {
            Keysym::Return => self.apply(SessionCommand::Capture),
            Keysym::r | Keysym::R if preferences.mode == CaptureMode::Area => {
                self.restore_last_region();
            }
            Keysym::e | Keysym::E if preferences.mode == CaptureMode::Area => {
                self.apply(SessionCommand::Annotate);
            }
            Keysym::x | Keysym::X => {
                if let Some(color) = self.loupe_color() {
                    self.apply(SessionCommand::CopyColor(color));
                }
            }
            Keysym::space if preferences.mode == CaptureMode::Area => {
                for panel in &mut self.panels {
                    panel.clear_selection();
                }
                self.apply(SessionCommand::SetMode(CaptureMode::Window));
            }
            _ => {
                if let Some(command) =
                    shortcut_session_command(keysym, self.active_name(), preferences)
                {
                    self.apply(command);
                }
            }
        }
    }

    /// `r`: bring back the area captured last, on its monitor, in place of
    /// any selection.  Nothing happens when that monitor is gone.
    fn restore_last_region(&mut self) {
        let Some(last) = &self.last_region else {
            return;
        };
        let outputs = self.panels.iter().map(|p| (p.name.as_str(), p.size));
        let Some((idx, rect)) = selection::restore_target(last, outputs) else {
            return;
        };
        self.size_entry.clear();
        for panel in &mut self.panels {
            panel.clear_selection();
        }
        self.panels[idx].selection = Some(rect);
    }

    fn apply(&mut self, command: SessionCommand) {
        match command {
            SessionCommand::Annotate => self.open_editor(),
            SessionCommand::Edit(EditCommand::Back) => {
                // An open swatch popover closes first.
                if !self
                    .editor
                    .as_mut()
                    .is_some_and(|(_, e)| e.apply(EditCommand::Back))
                {
                    self.editor = None;
                }
            }
            SessionCommand::Edit(command) => {
                if let Some((_, editor)) = &mut self.editor {
                    editor.apply(command);
                    if let Some(color) = editor.take_copied() {
                        crate::copy_picked_color(color);
                    }
                }
            }
            command => return self.apply_session(command),
        }
        self.pointer_moved(self.pointer);
    }

    fn apply_session(&mut self, command: SessionCommand) {
        let active_name = self.active_name();
        let Purpose::Hud(preferences) = &mut self.purpose else {
            return;
        };
        match command {
            SessionCommand::SetMode(mode) => {
                match mode_selection_command(mode, active_name, *preferences) {
                    SessionCommand::SetMode(mode) => preferences.mode = mode,
                    command => self.outcome = Some(Outcome::Command(command)),
                }
            }
            SessionCommand::SetOutput(output) => preferences.output = output,
            SessionCommand::SetFormat(format) => preferences.format = format,
            SessionCommand::SetLocation(location) => preferences.location = location,
            SessionCommand::SetCursor(cursor) => preferences.cursor = cursor,
            SessionCommand::SetGuides(guides) => preferences.guides = guides,
            SessionCommand::Cancel => self.outcome = Some(Outcome::Cancelled),
            // `apply` takes the editor commands before they get here.
            SessionCommand::Annotate | SessionCommand::Edit(_) => {}
            command @ SessionCommand::CopyColor(_) => {
                self.outcome = Some(Outcome::Command(command));
            }
            SessionCommand::Capture | SessionCommand::Pin => {
                let pin = command == SessionCommand::Pin;
                // The pointer may have left the monitor with the selection.
                let selected = (preferences.mode == CaptureMode::Area)
                    .then(|| self.panels.iter().find(|p| p.selection.is_some()))
                    .flatten();
                let command = selected.or(self.panels.get(self.active)).map_or(
                    SessionCommand::Capture,
                    |panel| {
                        confirmed_capture_command(
                            *preferences,
                            panel.selection,
                            panel.window_target,
                            panel.size,
                            Some(panel.name.clone()),
                        )
                    },
                );
                let command = editor::annotate(command, self.editor.as_ref().map(|(_, e)| e));
                if !pin {
                    self.outcome = Some(Outcome::Command(command));
                } else if command != SessionCommand::Capture {
                    // Nothing chosen yet: nothing to pin.
                    self.outcome = Some(Outcome::Command(command.pinned()));
                }
            }
            SessionCommand::CaptureArea(_, _)
            | SessionCommand::CaptureWindow(_, _)
            | SessionCommand::CaptureFullScreen(_, _) => {
                self.outcome = Some(Outcome::Command(command));
            }
        }
        // The toolbar or the mode may have changed under a still pointer.
        self.pointer_moved(self.pointer);
    }

    /// What monitor `idx` shows now.
    pub fn scene(&mut self, idx: usize) -> Scene {
        let colors = self.appearance.colors;
        let scale = self.scale;
        let panel = &self.panels[idx];
        let (w, h) = (panel.size.0 as usize, panel.size.1 as usize);
        let mut scene = Scene {
            width: w,
            height: h,
            background: CLEAR_PIXEL,
            selection: None,
            highlight: None,
            target: None,
            guides: None,
            label: None,
            toolbar: None,
            loupe: None,
            annotations: None,
        };
        let mode = self.preferences().map_or(CaptureMode::Area, |p| p.mode);
        if mode == CaptureMode::Area {
            // `--pick-color` leaves the screen undimmed: the colors seen are
            // the colors picked.
            if !matches!(self.purpose, Purpose::Pick) {
                scene.background = colors.overlay;
            }
            scene.selection = selection_outline(
                panel.start,
                panel.current,
                panel.selection,
                w,
                h,
                scale,
                colors.selection_border,
            );
            if let (Some(editor), Some((x, y, w, h))) = (self.editor(idx), panel.selection) {
                let (x, y) = (x as usize, y as usize);
                scene.annotations = Some(Annotations {
                    rect: Rect::new(x, y, x + w as usize, y + h as usize),
                    crop: editor.crop(),
                    revision: editor.revision(),
                });
            } else if self.preferences().is_some_and(|p| p.guides) {
                // Unclamped: past the monitor's edge the line is left out.
                let (x, y) = (
                    self.pointer.0 - panel.origin.0,
                    self.pointer.1 - panel.origin.1,
                );
                scene.guides = Guides::through(
                    (f64::from(x), f64::from(y)),
                    (f64::from(panel.size.0), f64::from(panel.size.1)),
                    1.0,
                    scale,
                    colors.selection_border,
                );
            }
        } else if mode == CaptureMode::Window {
            if let Some(rect) = panel.highlighted_window {
                // The rectangle is physical already; only the border scales.
                scene.highlight = window_highlight_outline(
                    rect,
                    w,
                    h,
                    1,
                    colors.highlight_fill,
                    colors.highlight_border,
                )
                .map(|outline| Outline {
                    thickness: 2 * scale,
                    ..outline
                });
            } else if let Some((x, y)) = panel.window_target {
                scene.target = Some(window_target_crosshair(
                    (x as usize, y as usize),
                    scale,
                    colors.selection_border,
                ));
            }
        }
        if idx == self.active {
            scene.toolbar = self.render_toolbar();
        }
        if self.editor.is_none() {
            scene.label = self.render_label(idx);
            scene.loupe = self.render_loupe(idx);
        }
        scene
    }

    /// The size label on monitor `idx`: by its drawn selection, showing the
    /// size being typed or else the live size.
    fn render_label(&mut self, idx: usize) -> Option<Sprite> {
        if self
            .preferences()
            .is_some_and(|p| p.mode != CaptureMode::Area)
            || matches!(self.purpose, Purpose::Pick)
        {
            return None;
        }
        let typing = (self.size_entry.is_active() && idx == self.keyed_panel())
            .then(|| self.size_entry.text());
        let panel = &self.panels[idx];
        let rect = drawn_selection_rect(panel.start, panel.current, panel.selection);
        let text = selection::label_text(typing, rect)?;
        let scale = self.scale as f64;
        if self.label.as_ref().is_none_or(|l| l.text != text) {
            self.label_generation += 1;
            self.label = Some(SizeLabel {
                pixmap: selection::draw_label(&text, scale, &self.appearance),
                text,
                generation: self.label_generation,
            });
        }
        let label = self.label.as_ref()?;
        let size = (
            label.pixmap.width() as usize,
            label.pixmap.height() as usize,
        );
        let panel = &self.panels[idx];
        let anchor = rect.unwrap_or_else(|| {
            let (x, y) = panel.local(self.pointer);
            (x.max(0) as u32, y.max(0) as u32, 0, 0)
        });
        let screen = (panel.size.0 as usize, panel.size.1 as usize);
        let (ox, oy) = selection::place_label(anchor, size, screen, scale);
        Some(Sprite {
            ox,
            oy,
            width: size.0,
            height: size.1,
            generation: label.generation,
        })
    }

    /// The pixmap of the size label in the last [`Ui::scene`] that had one.
    pub fn label_pixmap(&self) -> Option<&Pixmap> {
        self.label.as_ref().map(|l| &l.pixmap)
    }

    /// What the loupe on monitor `idx` shows, or `None` while it is hidden:
    /// toggled off, the pointer elsewhere or over the toolbar, outside area
    /// selection, or no frozen screen to read.
    fn loupe_label(&self, idx: usize) -> Option<loupe::Label> {
        let mode = self.preferences().map(|p| p.mode);
        if !self.show_loupe || idx != self.active || mode.is_some_and(|m| m != CaptureMode::Area) {
            return None;
        }
        let frame = self.frames.get(idx)?;
        let panel = &self.panels[idx];
        if panel.area_drag.is_none() && !panel.contains(self.pointer) {
            return None;
        }
        let (x, y) = panel.local(self.pointer);
        if mode.is_some()
            && let Some(toolbar) = &self.toolbar
        {
            let s = toolbar.sprite;
            if x >= s.ox && y >= s.oy && x < s.ox + s.width as i32 && y < s.oy + s.height as i32 {
                return None;
            }
        }
        let (fw, fh) = frame.dimensions();
        if fw == 0 || fh == 0 {
            return None;
        }
        let at = (
            (x.max(0) as usize).min(fw as usize - 1),
            (y.max(0) as usize).min(fh as usize - 1),
        );
        let selection = drawn_selection_rect(panel.start, panel.current, panel.selection)
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .map(|(_, _, w, h)| (w as usize, h as usize));
        Some(loupe::Label {
            at,
            selection,
            copy_hint: mode.is_some(),
        })
    }

    /// `--pick-color`: end with the color under the loupe, if it shows.
    fn pick(&mut self) {
        if let Some(color) = self.loupe_color() {
            self.outcome = Some(Outcome::Picked(color));
        }
    }

    /// The color under the active loupe's center, as `#rrggbb`.
    fn loupe_color(&self) -> Option<String> {
        let label = self.loupe_label(self.active)?;
        let frame = self.frames.get(self.active)?;
        Some(loupe::hex(rgb(frame, label.at.0, label.at.1)))
    }

    /// The loupe sprite on monitor `idx`, drawn again only when what it
    /// shows changed.
    fn render_loupe(&mut self, idx: usize) -> Option<Sprite> {
        let label = self.loupe_label(idx)?;
        let frame = *self.frames.get(idx)?;
        let scale = self.scale as f64;
        if self.loupe.as_ref().is_none_or(|l| l.label != label) {
            let (fw, fh) = frame.dimensions();
            let sample = loupe::sample(fw as usize, fh as usize, label.at, |y, x0, out| {
                for (i, px) in out.iter_mut().enumerate() {
                    *px = rgb(frame, x0 + i, y);
                }
            });
            self.loupe_generation += 1;
            self.loupe = Some(Loupe {
                label,
                pixmap: loupe::draw_loupe(&sample, &label, scale, &self.appearance),
                generation: self.loupe_generation,
            });
        }
        let loupe = self.loupe.as_ref()?;
        let size = (
            loupe.pixmap.width() as usize,
            loupe.pixmap.height() as usize,
        );
        let panel = &self.panels[idx];
        let (x, y) = panel.local(self.pointer);
        let screen = (panel.size.0 as usize, panel.size.1 as usize);
        let (ox, oy) = loupe::place((x.max(0) as usize, y.max(0) as usize), size, screen, scale);
        Some(Sprite {
            ox,
            oy,
            width: size.0,
            height: size.1,
            generation: loupe.generation,
        })
    }

    /// The pixmap of the loupe in the last [`Ui::scene`] that had one.
    pub fn loupe_pixmap(&self) -> Option<&Pixmap> {
        self.loupe.as_ref().map(|l| &l.pixmap)
    }

    /// The pixmap of the toolbar in the last [`Ui::scene`] that had one.
    pub fn toolbar_pixmap(&self) -> Option<&Pixmap> {
        self.toolbar.as_ref().map(|t| &t.pixmap)
    }

    /// The active monitor's toolbar, re-rendered only when its inputs changed.
    fn render_toolbar(&mut self) -> Option<Sprite> {
        let preferences = self.preferences()?;
        let panel = &self.panels[self.active];
        let hovered = panel.hovered_button;
        let tools = self.editor.as_ref().map(|(_, e)| e.tools());
        let (layout, dock) = self.docked_layout(self.active, preferences);
        let key = (preferences, panel.size, hovered, tools, dock);
        self.panels[self.active].dock = dock;
        if self.toolbar.as_ref().is_none_or(|t| t.key != key) {
            self.toolbar_generation += 1;
            let generation = self.toolbar_generation;
            self.toolbar =
                render::render_toolbar(&layout, preferences, &self.appearance, self.scale, hovered)
                    .map(|(pixmap, ox, oy)| Toolbar {
                        key,
                        sprite: Sprite {
                            ox,
                            oy,
                            width: pixmap.width() as usize,
                            height: pixmap.height() as usize,
                            generation,
                        },
                        pixmap,
                    });
        }
        self.toolbar.as_ref().map(|t| t.sprite)
    }
}

/// The pixel at `(x, y)` of a frozen screen as `0xrrggbb`.
fn rgb(frame: &RgbaImage, x: usize, y: usize) -> u32 {
    let [r, g, b, _] = frame.get_pixel(x as u32, y as u32).0;
    u32::from_be_bytes([0, r, g, b])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::{self, Shape};
    use crate::session::{AreaSelection, FullScreenSelection, WindowSelection};

    fn prefs(mode: CaptureMode) -> GraphicalPreferences {
        GraphicalPreferences {
            mode,
            ..GraphicalPreferences::default()
        }
    }

    /// Two 1000×800 monitors side by side, with a window on each.
    fn ui(purpose: Purpose) -> Ui<'static> {
        Ui::new(
            purpose,
            Appearance::bundled(),
            1,
            [
                ("DP-1".to_string(), (0, 0), (1000, 800)),
                ("DP-2".to_string(), (1000, 0), (1000, 800)),
            ],
            vec![(1100, 50, 300, 200), (100, 50, 300, 200)],
            (10, 10),
        )
    }

    /// A frozen 1000×800 monitor, black but for one colored pixel.
    fn frame(at: (u32, u32), rgb: [u8; 3]) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(1000, 800, image::Rgba([0, 0, 0, 255]));
        image.put_pixel(at.0, at.1, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
        image
    }

    #[test]
    fn m_hides_and_shows_the_loupe() {
        let (left, right) = (frame((0, 0), [0; 3]), frame((0, 0), [0; 3]));
        for purpose in [Purpose::Hud(prefs(CaptureMode::Area)), Purpose::Select] {
            let mut ui = ui(purpose).with_frames(vec![&left, &right]);
            ui.pointer_moved((300, 300));
            assert!(ui.scene(0).loupe.is_some());
            assert!(ui.loupe_pixmap().is_some());
            // It follows the pointer to the other monitor.
            ui.pointer_moved((1300, 300));
            assert!(ui.scene(0).loupe.is_none());
            assert!(ui.scene(1).loupe.is_some());
            ui.key_pressed(Keysym::m);
            assert!(ui.scene(1).loupe.is_none());
            ui.key_pressed(Keysym::M);
            assert!(ui.scene(1).loupe.is_some());
        }
    }

    #[test]
    fn the_loupe_shows_only_while_selecting_an_area() {
        let (left, right) = (frame((0, 0), [0; 3]), frame((0, 0), [0; 3]));
        let mut window =
            ui(Purpose::Hud(prefs(CaptureMode::Window))).with_frames(vec![&left, &right]);
        window.pointer_moved((300, 300));
        assert!(window.scene(0).loupe.is_none());
        // Nor without a frozen screen to read.
        let mut ui = ui_area();
        ui.pointer_moved((300, 300));
        assert!(ui.scene(0).loupe.is_none());
    }

    #[test]
    fn g_draws_guides_through_the_pointer_on_every_monitor() {
        let mut ui = ui_area();
        ui.pointer_moved((1300, 200));
        assert_eq!(ui.scene(0).guides, None);
        ui.key_pressed(Keysym::g);
        let border = Appearance::bundled().colors.selection_border;
        let line = |x, y| {
            Some(Guides {
                x,
                y,
                thickness: 1,
                color: border,
            })
        };
        // The monitor beside the pointer gets only the horizontal line.
        assert_eq!(ui.scene(0).guides, line(None, Some(200)));
        assert_eq!(ui.scene(1).guides, line(Some(300), Some(200)));
        ui.pointer_moved((400, 500));
        assert_eq!(ui.scene(0).guides, line(Some(400), Some(500)));
        assert_eq!(ui.scene(1).guides, line(None, Some(500)));
        ui.key_pressed(Keysym::G);
        assert_eq!(ui.scene(0).guides, None);
    }

    #[test]
    fn guides_show_only_while_selecting_an_area() {
        let mut window = ui(Purpose::Hud(GraphicalPreferences {
            guides: true,
            ..prefs(CaptureMode::Window)
        }));
        window.pointer_moved((300, 300));
        assert_eq!(window.scene(0).guides, None);
    }

    fn ui_area() -> Ui<'static> {
        ui(Purpose::Hud(prefs(CaptureMode::Area)))
    }

    #[test]
    fn x_copies_the_color_under_the_pointer() {
        let left = frame((0, 0), [0; 3]);
        let right = frame((300, 200), [0x12, 0xab, 0xef]);
        let mut hud = ui_area().with_frames(vec![&left, &right]);
        hud.pointer_moved((1300, 200));
        hud.key_pressed(Keysym::x);
        assert_eq!(
            hud.into_outcome(),
            Outcome::Command(SessionCommand::CopyColor("#12abef".to_string()))
        );

        // `--select` has no clipboard copy.
        let mut select = ui(Purpose::Select).with_frames(vec![&left, &right]);
        select.pointer_moved((1300, 200));
        select.key_pressed(Keysym::x);
        assert_eq!(select.outcome(), None);
    }

    #[test]
    fn pick_takes_the_color_on_click_x_or_enter() {
        let left = frame((0, 0), [0; 3]);
        let right = frame((300, 200), [0x12, 0xab, 0xef]);
        let picked = Outcome::Picked("#12abef".to_string());

        let mut by_click = ui(Purpose::Pick).with_frames(vec![&left, &right]);
        by_click.button_pressed(LEFT_BUTTON, (1300, 200));
        assert_eq!(by_click.outcome(), Some(&picked));

        for key in [Keysym::x, Keysym::Return] {
            let mut by_key = ui(Purpose::Pick).with_frames(vec![&left, &right]);
            by_key.pointer_moved((1300, 200));
            // `m` cannot hide the loupe: it is all there is to pick with.
            by_key.key_pressed(Keysym::m);
            let label = by_key.loupe_label(1).expect("the loupe shows");
            assert!(!label.copy_hint, "the color is printed, not only copied");
            by_key.key_pressed(key);
            assert_eq!(by_key.outcome(), Some(&picked), "{key:?}");
        }

        let mut cancel = ui(Purpose::Pick).with_frames(vec![&left, &right]);
        cancel.pointer_moved((1300, 200));
        cancel.key_pressed(Keysym::Escape);
        assert_eq!(cancel.outcome(), Some(&Outcome::Cancelled));

        // The frozen screen is not dimmed: the colors seen are the colors picked.
        let mut shown = ui(Purpose::Pick).with_frames(vec![&left, &right]);
        shown.pointer_moved((1300, 200));
        let scene = shown.scene(1);
        assert_eq!(scene.background, CLEAR_PIXEL);
        assert!(scene.selection.is_none() && scene.toolbar.is_none());
        assert!(scene.loupe.is_some());

        // A drag selects nothing: the press already picked.
        let mut drag_ui = ui(Purpose::Pick).with_frames(vec![&left, &right]);
        drag(&mut drag_ui, (1100, 100), (1300, 250));
        assert!(matches!(drag_ui.outcome(), Some(Outcome::Picked(_))));
    }

    fn drag(ui: &mut Ui, from: (i32, i32), to: (i32, i32)) {
        ui.button_pressed(LEFT_BUTTON, from);
        ui.pointer_moved(to);
        ui.button_released(LEFT_BUTTON, to);
    }

    #[test]
    fn select_returns_the_dragged_area_on_its_monitor() {
        let mut ui = ui(Purpose::Select);
        drag(&mut ui, (1100, 100), (1300, 250));
        assert_eq!(
            ui.into_outcome(),
            Outcome::Selected((
                Some((100, 100, 200, 150)),
                (1000, 800),
                Some("DP-2".to_string())
            ))
        );
    }

    #[test]
    fn a_drag_stops_at_the_edge_of_its_monitor() {
        let mut ui = ui(Purpose::Select);
        drag(&mut ui, (900, 700), (1500, 750));
        assert_eq!(
            ui.into_outcome(),
            Outcome::Selected((
                Some((900, 700, 100, 50)),
                (1000, 800),
                Some("DP-1".to_string())
            ))
        );
    }

    #[test]
    fn return_captures_a_selection_left_on_another_monitor() {
        let preferences = prefs(CaptureMode::Area);
        let mut ui = ui(Purpose::Hud(preferences));
        drag(&mut ui, (200, 100), (300, 200));
        // Only the newest selection counts, and the drag ends on DP-1.
        drag(&mut ui, (1200, 100), (900, 300));
        assert_eq!(ui.active_name().as_deref(), Some("DP-1"));
        assert!(ui.panels[0].selection.is_none());
        ui.key_pressed(Keysym::Return);
        assert_eq!(
            ui.into_outcome(),
            Outcome::Command(confirmed_capture_command(
                preferences,
                Some((0, 100, 200, 200)),
                None,
                (1000, 800),
                Some("DP-2".to_string()),
            ))
        );
    }

    #[test]
    fn select_ignores_hud_shortcuts() {
        let mut ui = ui(Purpose::Select);
        ui.key_pressed(Keysym::f);
        ui.key_pressed(Keysym::Return);
        assert_eq!(ui.outcome(), None);
        assert_eq!(ui.scene(0).toolbar, None);
    }

    #[test]
    fn escape_and_right_click_cancel() {
        for purpose in [Purpose::Select, Purpose::Hud(prefs(CaptureMode::Area))] {
            let mut by_key = ui(purpose);
            by_key.key_pressed(Keysym::Escape);
            assert_eq!(by_key.outcome(), Some(&Outcome::Cancelled));

            let mut by_click = ui(purpose);
            by_click.button_pressed(RIGHT_BUTTON, (10, 10));
            assert_eq!(by_click.outcome(), Some(&Outcome::Cancelled));
        }
    }

    #[test]
    fn return_captures_the_selection_after_moving_it() {
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        drag(&mut ui, (100, 100), (300, 300));
        assert_eq!(ui.outcome(), None);
        drag(&mut ui, (200, 200), (250, 210));
        ui.key_pressed(Keysym::Return);
        assert_eq!(
            ui.into_outcome(),
            Outcome::Command(SessionCommand::CaptureArea(
                AreaSelection {
                    rect: (150, 110, 200, 200),
                    surface_size: (1000, 800),
                    output_name: Some("DP-1".to_string()),
                    annotations: Vec::new(),
                },
                prefs(CaptureMode::Area),
            ))
        );
    }

    #[test]
    fn space_switches_to_window_mode_under_a_still_pointer() {
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        drag(&mut ui, (500, 100), (600, 200));
        ui.pointer_moved((1150, 100));
        ui.key_pressed(Keysym::space);

        assert_eq!(ui.scene(0).selection, None);
        let highlight = ui.scene(1).highlight.expect("window under the pointer");
        assert_eq!(highlight.rect, crate::scene::Rect::new(100, 50, 400, 250));

        ui.button_pressed(LEFT_BUTTON, (1150, 100));
        assert_eq!(
            ui.into_outcome(),
            Outcome::Command(SessionCommand::CaptureWindow(
                WindowSelection {
                    point: (150, 100),
                    surface_size: (1000, 800),
                    output_name: Some("DP-2".to_string()),
                },
                prefs(CaptureMode::Window),
            ))
        );
    }

    #[test]
    fn full_screen_shortcut_captures_the_monitor_under_the_pointer() {
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        ui.pointer_moved((1500, 400));
        ui.key_pressed(Keysym::f);
        assert_eq!(
            ui.into_outcome(),
            Outcome::Command(SessionCommand::CaptureFullScreen(
                FullScreenSelection {
                    output_name: Some("DP-2".to_string()),
                },
                prefs(CaptureMode::FullScreen),
            ))
        );
    }

    #[test]
    fn the_toolbar_follows_the_pointer_to_its_monitor() {
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        assert!(ui.scene(0).toolbar.is_some());
        assert_eq!(ui.scene(1).toolbar, None);
        ui.pointer_moved((1500, 100));
        assert_eq!(ui.scene(0).toolbar, None);
        assert!(ui.scene(1).toolbar.is_some());
    }

    #[test]
    fn the_toolbar_moves_to_the_top_out_of_the_way_of_a_low_selection() {
        let preferences = prefs(CaptureMode::Area);
        let mut ui = ui_area();
        let bottom = ui.scene(0).toolbar.expect("a toolbar").oy;
        drag(&mut ui, (300, 500), (700, 780));
        let row = render::toolbar_layout(1000, 800, preferences, false, &Appearance::bundled());
        let (layout, at) = render::dock(
            row,
            1000,
            800,
            Some((300.0, 500.0, 400.0, 280.0)),
            render::Dock::Bottom,
        );
        assert_eq!(at, render::Dock::Top);
        let toolbar = ui.scene(0).toolbar.expect("a toolbar");
        assert!(toolbar.oy < bottom, "the toolbar stayed at the bottom");
        let window = layout
            .iter()
            .find(|b| b.command == SessionCommand::SetMode(CaptureMode::Window))
            .expect("a window mode button");
        let (x, y, w, h) = window.rect;
        ui.button_pressed(LEFT_BUTTON, ((x + w / 2.0) as i32, (y + h / 2.0) as i32));
        assert_eq!(ui.preferences().map(|p| p.mode), Some(CaptureMode::Window));
    }

    #[test]
    fn the_toolbar_stays_at_the_top_until_a_selection_reaches_it() {
        let mut ui = ui_area();
        let bottom = ui.scene(0).toolbar.expect("a toolbar").oy;
        drag(&mut ui, (300, 500), (700, 780));
        let top = ui.scene(0).toolbar.expect("a toolbar").oy;
        assert!(top < bottom, "the toolbar stayed at the bottom");
        // A new selection clear of both: the toolbar does not jump back.
        drag(&mut ui, (300, 250), (600, 450));
        assert_eq!(ui.scene(0).toolbar.expect("a toolbar").oy, top);
        // One reaching the top sends it back down.
        drag(&mut ui, (300, 20), (600, 300));
        assert_eq!(ui.scene(0).toolbar.expect("a toolbar").oy, bottom);
    }

    #[test]
    fn toolbar_buttons_are_hit_in_physical_pixels_at_scale_two() {
        let preferences = prefs(CaptureMode::Area);
        let mut ui = Ui::new(
            Purpose::Hud(preferences),
            Appearance::bundled(),
            2,
            [("DP-1".to_string(), (0, 0), (2400, 1600))],
            Vec::new(),
            (0, 0),
        );
        let layout = render::toolbar_layout(1200, 800, preferences, false, &Appearance::bundled());
        let cancel = layout
            .iter()
            .find(|b| b.command == SessionCommand::Cancel)
            .expect("a cancel button");
        let (x, y, w, h) = cancel.rect;
        ui.button_pressed(LEFT_BUTTON, ((2.0 * x + w) as i32, (2.0 * y + h) as i32));
        assert_eq!(ui.outcome(), Some(&Outcome::Cancelled));
    }

    fn selection_on(ui: &Ui, idx: usize) -> Option<SelectionRect> {
        ui.panels[idx].selection
    }

    #[test]
    fn arrows_nudge_the_selection_and_shift_steps_ten() {
        let mut ui = ui_area();
        drag(&mut ui, (100, 100), (300, 250));
        ui.key_pressed(Keysym::Right);
        ui.key_pressed(Keysym::Down);
        assert_eq!(selection_on(&ui, 0), Some((101, 101, 200, 150)));
        ui.set_modifiers(KeyModifiers {
            shift: true,
            alt: false,
            ctrl: false,
        });
        ui.key_pressed(Keysym::Left);
        assert_eq!(selection_on(&ui, 0), Some((91, 101, 200, 150)));
        assert_eq!(ui.outcome(), None);
    }

    #[test]
    fn alt_arrows_resize_from_the_bottom_right_corner() {
        let mut ui = ui_area();
        drag(&mut ui, (100, 100), (300, 250));
        ui.set_modifiers(KeyModifiers {
            shift: false,
            alt: true,
            ctrl: false,
        });
        ui.key_pressed(Keysym::Right);
        ui.key_pressed(Keysym::Up);
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 201, 149)));
    }

    #[test]
    fn arrows_move_a_selection_left_on_another_monitor() {
        let mut ui = ui_area();
        drag(&mut ui, (1100, 100), (1300, 250));
        ui.pointer_moved((500, 500));
        ui.key_pressed(Keysym::Right);
        assert_eq!(selection_on(&ui, 1), Some((101, 100, 200, 150)));
        assert_eq!(selection_on(&ui, 0), None);
    }

    #[test]
    fn typing_a_size_resizes_the_selection_and_enter_then_captures() {
        let mut ui = ui_area();
        drag(&mut ui, (100, 100), (300, 250));
        for key in [Keysym::_6, Keysym::_4, Keysym::_0, Keysym::x, Keysym::_4] {
            ui.key_pressed(key);
        }
        // While typing, x does not copy a color and the label shows the text.
        assert_eq!(ui.outcome(), None);
        assert!(ui.scene(0).label.is_some());
        ui.key_pressed(Keysym::_8);
        ui.key_pressed(Keysym::_0);
        ui.key_pressed(Keysym::Return);
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 640, 480)));
        assert_eq!(ui.outcome(), None);
        ui.key_pressed(Keysym::Return);
        assert!(matches!(
            ui.outcome(),
            Some(Outcome::Command(SessionCommand::CaptureArea(..)))
        ));
    }

    #[test]
    fn a_typed_size_without_a_selection_is_centered_on_the_active_monitor() {
        let mut ui = ui_area();
        ui.pointer_moved((1500, 400));
        for key in [
            Keysym::_2,
            Keysym::_0,
            Keysym::_0,
            Keysym::x,
            Keysym::_1,
            Keysym::_0,
            Keysym::_0,
        ] {
            ui.key_pressed(key);
        }
        ui.key_pressed(Keysym::KP_Enter);
        assert_eq!(selection_on(&ui, 1), Some((400, 350, 200, 100)));
    }

    #[test]
    fn escape_cancels_only_the_typing() {
        let mut ui = ui_area();
        drag(&mut ui, (100, 100), (300, 250));
        ui.key_pressed(Keysym::_5);
        ui.key_pressed(Keysym::Escape);
        assert_eq!(ui.outcome(), None);
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 200, 150)));
        ui.key_pressed(Keysym::Escape);
        assert_eq!(ui.outcome(), Some(&Outcome::Cancelled));
    }

    #[test]
    fn the_size_label_shows_by_a_drawn_selection() {
        let mut ui = ui_area();
        assert_eq!(ui.scene(0).label, None);
        drag(&mut ui, (100, 100), (300, 250));
        let label = ui.scene(0).label.expect("a size label");
        assert!(ui.label_pixmap().is_some());
        // Below the selection, a gap away.
        assert_eq!((label.ox, label.oy), (100, 256));
        assert_eq!(ui.scene(1).label, None);
        // A new size draws a new label.
        ui.key_pressed(Keysym::Right);
        ui.set_modifiers(KeyModifiers {
            shift: false,
            alt: true,
            ctrl: false,
        });
        ui.key_pressed(Keysym::Right);
        assert_ne!(
            ui.scene(0).label.map(|l| l.generation),
            Some(label.generation)
        );
    }

    #[test]
    fn select_shows_the_label_but_ignores_selection_keys() {
        let mut ui = ui(Purpose::Select);
        ui.button_pressed(LEFT_BUTTON, (100, 100));
        ui.pointer_moved((300, 250));
        assert!(ui.scene(0).label.is_some());
        ui.key_pressed(Keysym::_5);
        ui.key_pressed(Keysym::Right);
        assert_eq!(ui.outcome(), None);
    }

    /// A region saved on a 500×400 grid: half of the monitors' 1000×800.
    fn last(output: &str) -> LastRegion {
        LastRegion {
            output: output.to_string(),
            rect: (100, 100, 200, 100),
            surface: (500, 400),
        }
    }

    const SHIFT: KeyModifiers = KeyModifiers {
        shift: true,
        alt: false,
        ctrl: false,
    };

    #[test]
    fn r_brings_back_the_last_region_on_its_monitor() {
        let mut ui = ui_area().with_last_region(Some(last("DP-2")));
        drag(&mut ui, (100, 100), (300, 250));
        ui.key_pressed(Keysym::r);
        assert_eq!(selection_on(&ui, 0), None);
        assert_eq!(selection_on(&ui, 1), Some((200, 200, 400, 200)));
        assert_eq!(ui.outcome(), None);
    }

    #[test]
    fn r_leaves_the_selection_when_the_last_monitor_is_gone() {
        let mut ui = ui_area().with_last_region(Some(last("HDMI-A-1")));
        drag(&mut ui, (100, 100), (300, 250));
        ui.key_pressed(Keysym::r);
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 200, 150)));
        assert_eq!(selection_on(&ui, 1), None);
    }

    #[test]
    fn r_is_only_for_area_mode() {
        let mut ui =
            ui(Purpose::Hud(prefs(CaptureMode::Window))).with_last_region(Some(last("DP-1")));
        ui.key_pressed(Keysym::r);
        assert_eq!(selection_on(&ui, 0), None);
    }

    const CTRL: KeyModifiers = KeyModifiers {
        shift: false,
        alt: false,
        ctrl: true,
    };

    fn quick_hud(mode: CaptureMode, quick: crate::session::QuickMode) -> Ui<'static> {
        ui(Purpose::Hud(GraphicalPreferences {
            output: crate::session::OutputDestination::Save,
            quick,
            ..prefs(mode)
        }))
    }

    #[test]
    fn a_quick_release_captures_the_area_at_once() {
        use crate::session::{OutputDestination, QuickMode};
        let mut ui = quick_hud(CaptureMode::Area, QuickMode::Copy);
        drag(&mut ui, (1100, 100), (1300, 250));
        assert_eq!(
            ui.into_outcome(),
            Outcome::Command(SessionCommand::CaptureArea(
                AreaSelection {
                    rect: (100, 100, 200, 150),
                    surface_size: (1000, 800),
                    output_name: Some("DP-2".to_string()),
                    annotations: Vec::new(),
                },
                GraphicalPreferences {
                    output: OutputDestination::Clipboard,
                    quick: QuickMode::Copy,
                    ..prefs(CaptureMode::Area)
                },
            ))
        );
    }

    #[test]
    fn ctrl_on_release_keeps_the_selection_to_adjust() {
        let mut ui = quick_hud(CaptureMode::Area, crate::session::QuickMode::Copy);
        ui.set_modifiers(CTRL);
        drag(&mut ui, (100, 100), (300, 250));
        assert_eq!(ui.outcome(), None);
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 200, 150)));
    }

    #[test]
    fn quick_mode_off_keeps_the_selection() {
        let mut ui = quick_hud(CaptureMode::Area, crate::session::QuickMode::Off);
        drag(&mut ui, (100, 100), (300, 250));
        assert_eq!(ui.outcome(), None);
    }

    #[test]
    fn moving_a_selection_in_quick_mode_does_not_capture() {
        let mut ui = quick_hud(CaptureMode::Area, crate::session::QuickMode::Copy)
            .with_last_region(Some(last("DP-1")));
        ui.key_pressed(Keysym::r);
        drag(&mut ui, (300, 300), (350, 320));
        assert_eq!(ui.outcome(), None);
        assert_eq!(selection_on(&ui, 0), Some((250, 220, 400, 200)));
    }

    #[test]
    fn a_quick_window_click_uses_quick_output() {
        use crate::session::{OutputDestination, QuickMode};
        let mut ui = quick_hud(CaptureMode::Window, QuickMode::Save);
        ui.set_modifiers(KeyModifiers::default());
        ui.button_pressed(LEFT_BUTTON, (1150, 100));
        let Outcome::Command(SessionCommand::CaptureWindow(_, preferences)) = ui.into_outcome()
        else {
            panic!("a window click captures");
        };
        assert_eq!(preferences.output, OutputDestination::Save);

        let mut ui = quick_hud(CaptureMode::Window, QuickMode::Copy);
        ui.set_modifiers(CTRL);
        ui.button_pressed(LEFT_BUTTON, (1150, 100));
        let Outcome::Command(SessionCommand::CaptureWindow(_, preferences)) = ui.into_outcome()
        else {
            panic!("a window click captures");
        };
        assert_eq!(preferences.output, OutputDestination::Save);
    }

    #[test]
    fn a_shift_drag_draws_a_square() {
        let mut ui = ui_area();
        ui.set_modifiers(SHIFT);
        drag(&mut ui, (100, 100), (300, 150));
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 200, 200)));
    }

    #[test]
    fn a_shift_drag_keeps_the_last_region_ratio() {
        let mut ui = ui_area().with_last_region(Some(last("DP-2")));
        ui.set_modifiers(SHIFT);
        drag(&mut ui, (100, 100), (300, 110));
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 200, 100)));
    }

    #[test]
    fn a_shift_drag_locks_the_select_overlay_too() {
        let mut ui = ui(Purpose::Select);
        ui.set_modifiers(SHIFT);
        drag(&mut ui, (100, 100), (150, 300));
        assert_eq!(
            ui.into_outcome(),
            Outcome::Selected((
                Some((100, 100, 200, 200)),
                (1000, 800),
                Some("DP-1".to_string())
            ))
        );
    }

    /// The HUD in area mode with (100, 100, 300, 200) selected on DP-1.
    fn annotating() -> Ui<'static> {
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        drag(&mut ui, (100, 100), (400, 300));
        ui.key_pressed(Keysym::e);
        assert!(ui.editor(0).is_some(), "e opens the editor");
        ui
    }

    #[test]
    fn the_editor_opens_at_the_appearance_redaction_strengths() {
        let strengths = editor::Strengths {
            pixelate: 20,
            blur: 3,
        };
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        ui.appearance.redaction = strengths;
        drag(&mut ui, (100, 100), (400, 300));
        ui.key_pressed(Keysym::e);
        assert_eq!(ui.editor(0).unwrap().tools().strengths, strengths);
    }

    #[test]
    fn dragging_the_strength_slider_sets_the_strength_until_release() {
        let mut ui = annotating();
        // Drawing rectangles there is no slider; the blur tool brings it.
        let has_slider = |ui: &Ui| {
            ui.layout(0, ui.preferences().unwrap())
                .iter()
                .any(|b| matches!(b.command, SessionCommand::Edit(EditCommand::Strength(_))))
        };
        assert!(!has_slider(&ui));
        ui.key_pressed(Keysym::b);
        assert!(has_slider(&ui));
        let layout = ui.layout(0, ui.preferences().unwrap());
        let slider = layout
            .iter()
            .find(|b| matches!(b.command, SessionCommand::Edit(EditCommand::Strength(_))))
            .expect("the editor row has a strength slider");
        let (x, y, w, h) = slider.rect;
        let (left, mid_y) = (x as i32 + 1, (y + h / 2.0) as i32);
        let blur = |ui: &Ui| ui.editor(0).unwrap().tools().strengths.blur;
        // A press at the track's left end is the weakest blur.
        ui.button_pressed(LEFT_BUTTON, (left, mid_y));
        assert_eq!(blur(&ui), 1);
        assert!(
            ui.editor(0).unwrap().shapes().is_empty(),
            "it draws nothing"
        );
        // The drag follows the pointer, off the button and past the end.
        ui.pointer_moved(((x + w) as i32 + 200, mid_y - 300));
        assert_eq!(blur(&ui), 32);
        ui.button_released(LEFT_BUTTON, ((x + w) as i32 + 200, mid_y - 300));
        // Once released, moving does nothing to it.
        ui.pointer_moved((left, mid_y));
        assert_eq!(blur(&ui), 32);
        assert!(ui.editor(0).unwrap().shapes().is_empty());
    }

    /// The editor's first colour: the theme's accent.
    fn first_color() -> u32 {
        editor::palette(&Appearance::bundled().colors)[0]
    }

    fn red_rect(a: (i32, i32), b: (i32, i32)) -> Shape {
        Shape::rect(a, b, first_color(), editor::DEFAULT_WIDTH)
    }

    #[test]
    fn the_wheel_shift_and_tool_keys_shape_the_next_drawing() {
        let mut ui = annotating();
        // Wheel up widens the stroke, down narrows it.
        for _ in 0..3 {
            ui.button_pressed(4, (200, 200));
        }
        ui.button_pressed(5, (200, 200));
        let tools = ui.editor(0).unwrap().tools();
        assert_eq!(tools.width, editor::DEFAULT_WIDTH + 2);
        assert_eq!(tools.color, first_color());
        assert!(ui.editor(0).unwrap().shapes().is_empty());
        // `e` picks the ellipse, Shift makes it a circle.
        ui.key_pressed(Keysym::e);
        ui.set_modifiers(KeyModifiers {
            shift: true,
            ..KeyModifiers::default()
        });
        drag(&mut ui, (150, 150), (250, 180));
        assert_eq!(
            ui.editor(0).unwrap().shapes(),
            [Shape::ellipse(
                (50, 50),
                (150, 150),
                first_color(),
                editor::DEFAULT_WIDTH + 2
            )]
        );
        // The toolbar follows the tool: a new tool redraws it.
        ui.scene(0);
        let before = ui.toolbar_pixmap().cloned().expect("a toolbar");
        ui.key_pressed(Keysym::a);
        ui.scene(0);
        assert_ne!(ui.toolbar_pixmap(), Some(&before));
    }

    #[test]
    fn e_opens_the_editor_only_on_a_confirmed_area() {
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area)));
        ui.key_pressed(Keysym::e);
        assert!(ui.editor(0).is_none());
        let ui = annotating();
        assert!(ui.editor(1).is_none());
        assert_eq!(ui.editor(0).map(Editor::crop), Some((300, 200)));
    }

    #[test]
    fn a_drag_in_the_editor_draws_and_return_captures_with_it() {
        let mut ui = annotating();
        drag(&mut ui, (150, 150), (250, 200));
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 300, 200)));
        ui.key_pressed(Keysym::Return);
        assert_eq!(
            ui.into_outcome(),
            Outcome::Command(SessionCommand::CaptureArea(
                AreaSelection {
                    rect: (100, 100, 300, 200),
                    surface_size: (1000, 800),
                    output_name: Some("DP-1".to_string()),
                    annotations: vec![red_rect((50, 50), (150, 100))],
                },
                prefs(CaptureMode::Area),
            ))
        );
    }

    #[test]
    fn editor_keys_undo_redo_and_delete() {
        let mut ui = annotating();
        drag(&mut ui, (150, 150), (250, 200));
        ui.set_modifiers(KeyModifiers {
            ctrl: true,
            ..KeyModifiers::default()
        });
        ui.key_pressed(Keysym::z);
        assert!(ui.editor(0).unwrap().shapes().is_empty());
        ui.key_pressed(Keysym::y);
        assert_eq!(ui.editor(0).unwrap().shapes().len(), 1);
        ui.set_modifiers(KeyModifiers::default());
        // Click the stroke to select it, then delete it.
        ui.button_pressed(LEFT_BUTTON, (150, 170));
        ui.button_released(LEFT_BUTTON, (150, 170));
        ui.key_pressed(Keysym::Delete);
        assert!(ui.editor(0).unwrap().shapes().is_empty());
        assert_eq!(ui.outcome(), None);
    }

    #[test]
    fn the_editor_redacts_from_the_frozen_crop() {
        let (left, right) = (frame((150, 120), [10, 20, 30]), frame((0, 0), [0; 3]));
        let mut ui = ui(Purpose::Hud(prefs(CaptureMode::Area))).with_frames(vec![&left, &right]);
        drag(&mut ui, (100, 100), (400, 300));
        ui.key_pressed(Keysym::e);
        let backdrop = ui.editor(0).unwrap().backdrop().expect("a backdrop");
        assert_eq!((backdrop.width, backdrop.height), (300, 200));
        assert_eq!(backdrop.at(50, 20), 0x0a141e);
        assert_eq!(backdrop.at(0, 0), 0);
    }

    #[test]
    fn escape_leaves_the_editor_and_keeps_the_area() {
        let mut ui = annotating();
        drag(&mut ui, (150, 150), (250, 200));
        ui.key_pressed(Keysym::Escape);
        assert_eq!(ui.outcome(), None);
        assert!(ui.editor(0).is_none());
        assert_eq!(selection_on(&ui, 0), Some((100, 100, 300, 200)));
        // Without the editor, a drag inside the area moves it again.
        drag(&mut ui, (200, 200), (210, 200));
        assert_eq!(selection_on(&ui, 0), Some((110, 100, 300, 200)));
    }

    #[test]
    fn the_editor_scene_shows_the_shapes_and_its_own_toolbar() {
        let mut ui = annotating();
        drag(&mut ui, (150, 150), (250, 200));
        let scene = ui.scene(0);
        let annotations = scene.annotations.expect("the editor draws on the area");
        assert_eq!(
            annotations.rect,
            crate::scene::Rect::new(100, 100, 400, 300)
        );
        assert_eq!(annotations.crop, (300, 200));
        assert!(scene.label.is_none() && scene.loupe.is_none());
        assert!(ui.scene(1).annotations.is_none());
        // The toolbar is the editor's row: its Done button captures.
        let tools = ui.editor(0).unwrap().tools();
        let layout = render::editor_toolbar_layout(1000, 800, &Appearance::bundled(), tools);
        let done = layout
            .iter()
            .find(|b| b.command == SessionCommand::Capture)
            .unwrap();
        let (x, y, w, h) = done.rect;
        let at = ((x + w / 2.0) as i32, (y + h / 2.0) as i32);
        ui.button_pressed(LEFT_BUTTON, at);
        assert!(matches!(
            ui.outcome(),
            Some(Outcome::Command(SessionCommand::CaptureArea(selection, _)))
                if selection.annotations.len() == 1
        ));
    }
}
