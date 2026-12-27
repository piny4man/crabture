//! The X11 overlay's state: what each monitor shows and how input changes it.
//!
//! Nothing here talks to the X server, so it can be tested without one.  All
//! coordinates are physical pixels; only the toolbar is laid out in logical
//! pixels (physical divided by the integer UI scale), like on Wayland.

use crate::appearance::Appearance;
use crate::open::WindowRect;
use crate::overlay::{
    AreaDrag, CLEAR_PIXEL, OverlayResult, SelectionRect, capture_window_command,
    clamp_selection_rect, confirmed_capture_command, hit_resize_handle, mode_selection_command,
    move_selection_rect, point_in_rect, resize_selection_rect, selection_outline,
    selection_rect_from_drag, shortcut_session_command, window_highlight_outline,
    window_rect_at_point, window_target_crosshair,
};
use crate::render;
use crate::scene::{Outline, Scene, Sprite};
use crate::session::{CaptureMode, GraphicalPreferences, SessionCommand};
use smithay_client_toolkit::seat::keyboard::Keysym;
use tiny_skia::Pixmap;

const LEFT_BUTTON: u8 = 1;
const RIGHT_BUTTON: u8 = 3;

/// What the overlay is open for.
#[derive(Clone, Copy, Debug)]
pub enum Purpose {
    /// The screenshot HUD, with its toolbar and capture modes.
    Hud(GraphicalPreferences),
    /// `--select`: one drag picks an area.
    Select,
}

/// How the overlay ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Cancelled,
    Command(SessionCommand),
    Selected(OverlayResult),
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
    key: (GraphicalPreferences, (u32, u32), Option<usize>),
    pixmap: Pixmap,
    sprite: Sprite,
}

pub struct Ui {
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
}

impl Ui {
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
        };
        ui.pointer_moved(pointer);
        ui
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
        }
    }

    /// The toolbar's preferences as they stand, or `None` for `--select`.
    pub fn preferences(&self) -> Option<GraphicalPreferences> {
        match self.purpose {
            Purpose::Hud(preferences) => Some(preferences),
            Purpose::Select => None,
        }
    }

    fn active_name(&self) -> Option<String> {
        self.panels.get(self.active).map(|p| p.name.clone())
    }

    /// The toolbar button at a monitor-local physical position.
    fn button_at(&self, idx: usize, (x, y): (i32, i32)) -> Option<(usize, SessionCommand)> {
        let preferences = self.preferences()?;
        let mut layout = self.layout(idx, preferences);
        let scale = self.scale as f64;
        let hit = render::button_at(&layout, f64::from(x) / scale, f64::from(y) / scale)?;
        Some((hit, layout.swap_remove(hit).command))
    }

    fn layout(&self, idx: usize, preferences: GraphicalPreferences) -> Vec<render::ToolButton> {
        let (w, h) = self.panels[idx].size;
        render::toolbar_layout(
            w as usize / self.scale,
            h as usize / self.scale,
            preferences,
            self.frame_cursor,
            &self.appearance,
        )
    }

    pub fn pointer_moved(&mut self, root: (i32, i32)) {
        self.pointer = root;
        if self.panels.is_empty() {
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
        let panel = &mut self.panels[self.active];
        let point = panel.local(root);
        match panel.area_drag {
            Some(AreaDrag::Drawing) => {
                panel.current = Some((f64::from(point.0), f64::from(point.1)));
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
        if button != LEFT_BUTTON || self.panels.is_empty() {
            return;
        }
        let idx = self.active;
        let point = self.panels[idx].local(root);
        if let Some((_, command)) = self.button_at(idx, point) {
            self.apply(command);
            return;
        }
        match self.preferences() {
            Some(preferences) if preferences.mode == CaptureMode::Window => {
                let panel = &self.panels[idx];
                self.outcome = Some(Outcome::Command(capture_window_command(
                    (point.0 as u32, point.1 as u32),
                    panel.size,
                    Some(panel.name.clone()),
                    preferences,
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
        panel.area_drag = None;
        if matches!(self.purpose, Purpose::Select) {
            self.outcome = Some(Outcome::Selected((
                panel.selection,
                panel.size,
                Some(panel.name.clone()),
            )));
            return;
        }
        // The pointer may have ended up on another monitor.
        self.pointer_moved(root);
    }

    pub fn key_pressed(&mut self, keysym: Keysym) {
        if keysym == Keysym::Escape {
            self.cancel();
            return;
        }
        let Some(preferences) = self.preferences() else {
            return;
        };
        match keysym {
            Keysym::Return => self.apply(SessionCommand::Capture),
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

    fn apply(&mut self, command: SessionCommand) {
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
            SessionCommand::Cancel => self.outcome = Some(Outcome::Cancelled),
            SessionCommand::Capture => {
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
                self.outcome = Some(Outcome::Command(command));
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
            toolbar: None,
        };
        let mode = self.preferences().map_or(CaptureMode::Area, |p| p.mode);
        if mode == CaptureMode::Area {
            scene.background = colors.overlay;
            scene.selection = selection_outline(
                panel.start,
                panel.current,
                panel.selection,
                w,
                h,
                scale,
                colors.selection_border,
            );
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
        scene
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
        let key = (preferences, panel.size, hovered);
        if self.toolbar.as_ref().is_none_or(|t| t.key != key) {
            let layout = self.layout(self.active, preferences);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AreaSelection, FullScreenSelection, WindowSelection};

    fn prefs(mode: CaptureMode) -> GraphicalPreferences {
        GraphicalPreferences {
            mode,
            ..GraphicalPreferences::default()
        }
    }

    /// Two 1000×800 monitors side by side, with a window on each.
    fn ui(purpose: Purpose) -> Ui {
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
}
