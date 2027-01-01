//! Wayland layer-shell overlay for interactive area selection.
//!
//! Uses smithay-client-toolkit to create a fullscreen overlay surface on the
//! `Overlay` layer.  A semi-transparent dark tint covers the screen; the
//! selected rectangle is shown as a clear (transparent) area with a white
//! border so the user can see the content underneath.  In the screenshot HUD
//! that content is the frozen frame the capture copied, shown on a subsurface
//! under the overlay, so what the user selects is what gets saved.
//! Pointer click-drag selects the area; Escape or right-click cancels.
//!
//! The geometry and command helpers are shared with the X11 overlay in
//! [`crate::x11`].

use crate::appearance::{Appearance, ColorSet, FontKey};
use crate::editor::{self, Editor};
use crate::frame::FrozenFrame;
use crate::loupe;
use crate::open::{CaptureDone, OpenGate, WindowRect};
use crate::perf::{self, InputKind, InputProbe, OpenProbe};
use crate::render;
use crate::scene::{self, Annotations, Crosshair, Guides, Outline, Rect, Scene, Sprite};
use crate::selection::{self, KeyEffect, KeyModifiers, LastRegion, SizeEntry};
use crate::session::{
    AreaSelection, CaptureMode, FullScreenSelection, GraphicalPreferences, SessionCommand,
    WindowSelection,
};
use anyhow::{Context, Result};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_subcompositor,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            AxisScroll, PointerEvent, PointerEventKind, PointerHandler,
            cursor_shape::CursorShapeManager,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure, SurfaceKind,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
    subcompositor::SubcompositorState,
};
use std::time::Instant;
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{
        wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_shm_pool, wl_subsurface,
        wl_surface,
    },
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};

/// Selection area: fully transparent so desktop shows through.
pub(crate) const CLEAR_PIXEL: u32 = 0x0000_0000;

/// A rectangle in logical surface coordinates: (x, y, width, height).
pub type SelectionRect = (u32, u32, u32, u32);

/// Result of the overlay: an optional selection rectangle, the surface
/// dimensions `(width, height)`, and the name of the output the overlay was on.
pub type OverlayResult = (Option<SelectionRect>, (u32, u32), Option<String>);

pub fn selection_rect_from_drag(start: (f64, f64), current: (f64, f64)) -> SelectionRect {
    let x1 = start.0.min(current.0).round() as u32;
    let y1 = start.1.min(current.1).round() as u32;
    let x2 = start.0.max(current.0).round() as u32;
    let y2 = start.1.max(current.1).round() as u32;

    (x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResizeHandle {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AreaDrag {
    Drawing,
    Moving {
        original: SelectionRect,
        pointer_start: (i32, i32),
    },
    Resizing {
        original: SelectionRect,
        handle: ResizeHandle,
    },
}

pub(crate) const MIN_SELECTION_SIZE: u32 = 8;
const HANDLE_HIT_SIZE: i32 = 10;

pub(crate) fn clamp_selection_rect(rect: SelectionRect, surface_size: (u32, u32)) -> SelectionRect {
    let (surface_w, surface_h) = surface_size;
    let w = rect.2.max(MIN_SELECTION_SIZE).min(surface_w.max(1));
    let h = rect.3.max(MIN_SELECTION_SIZE).min(surface_h.max(1));
    let x = rect.0.min(surface_w.saturating_sub(w));
    let y = rect.1.min(surface_h.saturating_sub(h));

    (x, y, w, h)
}

#[hotpath::measure]
pub(crate) fn move_selection_rect(
    rect: SelectionRect,
    delta: (i32, i32),
    surface_size: (u32, u32),
) -> SelectionRect {
    let x = (rect.0 as i32 + delta.0).clamp(0, surface_size.0.saturating_sub(rect.2) as i32) as u32;
    let y = (rect.1 as i32 + delta.1).clamp(0, surface_size.1.saturating_sub(rect.3) as i32) as u32;

    (x, y, rect.2, rect.3)
}

#[hotpath::measure]
pub(crate) fn resize_selection_rect(
    rect: SelectionRect,
    handle: ResizeHandle,
    pointer: (i32, i32),
    surface_size: (u32, u32),
) -> SelectionRect {
    let left = rect.0 as i32;
    let top = rect.1 as i32;
    let right = rect.0 as i32 + rect.2 as i32;
    let bottom = rect.1 as i32 + rect.3 as i32;
    let min = MIN_SELECTION_SIZE as i32;

    let mut new_left = left;
    let mut new_top = top;
    let mut new_right = right;
    let mut new_bottom = bottom;

    match handle {
        ResizeHandle::North => new_top = pointer.1.clamp(0, bottom - min),
        ResizeHandle::South => new_bottom = pointer.1.clamp(top + min, surface_size.1 as i32),
        ResizeHandle::East => new_right = pointer.0.clamp(left + min, surface_size.0 as i32),
        ResizeHandle::West => new_left = pointer.0.clamp(0, right - min),
        ResizeHandle::NorthEast => {
            new_top = pointer.1.clamp(0, bottom - min);
            new_right = pointer.0.clamp(left + min, surface_size.0 as i32);
        }
        ResizeHandle::NorthWest => {
            new_top = pointer.1.clamp(0, bottom - min);
            new_left = pointer.0.clamp(0, right - min);
        }
        ResizeHandle::SouthEast => {
            new_bottom = pointer.1.clamp(top + min, surface_size.1 as i32);
            new_right = pointer.0.clamp(left + min, surface_size.0 as i32);
        }
        ResizeHandle::SouthWest => {
            new_bottom = pointer.1.clamp(top + min, surface_size.1 as i32);
            new_left = pointer.0.clamp(0, right - min);
        }
    }

    clamp_selection_rect(
        (
            new_left as u32,
            new_top as u32,
            (new_right - new_left) as u32,
            (new_bottom - new_top) as u32,
        ),
        surface_size,
    )
}

pub(crate) fn hit_resize_handle(rect: SelectionRect, point: (i32, i32)) -> Option<ResizeHandle> {
    let left = rect.0 as i32;
    let top = rect.1 as i32;
    let right = rect.0 as i32 + rect.2 as i32;
    let bottom = rect.1 as i32 + rect.3 as i32;
    let near = |value: i32, target: i32| (value - target).abs() <= HANDLE_HIT_SIZE;
    let inside_x = point.0 >= left - HANDLE_HIT_SIZE && point.0 <= right + HANDLE_HIT_SIZE;
    let inside_y = point.1 >= top - HANDLE_HIT_SIZE && point.1 <= bottom + HANDLE_HIT_SIZE;

    match (
        near(point.0, left),
        near(point.0, right),
        near(point.1, top),
        near(point.1, bottom),
    ) {
        (true, _, true, _) => Some(ResizeHandle::NorthWest),
        (_, true, true, _) => Some(ResizeHandle::NorthEast),
        (true, _, _, true) => Some(ResizeHandle::SouthWest),
        (_, true, _, true) => Some(ResizeHandle::SouthEast),
        (_, _, true, _) if inside_x => Some(ResizeHandle::North),
        (_, _, _, true) if inside_x => Some(ResizeHandle::South),
        (true, _, _, _) if inside_y => Some(ResizeHandle::West),
        (_, true, _, _) if inside_y => Some(ResizeHandle::East),
        _ => None,
    }
}

pub(crate) fn point_in_rect(rect: SelectionRect, point: (i32, i32)) -> bool {
    point.0 >= rect.0 as i32
        && point.0 <= (rect.0 + rect.2) as i32
        && point.1 >= rect.1 as i32
        && point.1 <= (rect.1 + rect.3) as i32
}

fn capture_area_command(
    rect: SelectionRect,
    surface_size: (u32, u32),
    output_name: Option<String>,
    preferences: GraphicalPreferences,
) -> SessionCommand {
    SessionCommand::CaptureArea(
        AreaSelection {
            rect,
            surface_size,
            output_name,
            annotations: Vec::new(),
        },
        preferences,
    )
}

fn capture_full_screen_command(
    output_name: Option<String>,
    preferences: GraphicalPreferences,
) -> SessionCommand {
    SessionCommand::CaptureFullScreen(FullScreenSelection { output_name }, preferences)
}

/// The command that ends an area drag on mouse release in quick mode, or
/// `None` to keep the selection for the toolbar: quick mode is off, or
/// `keep_flow` (Ctrl held on release) asks to adjust it first.
pub(crate) fn quick_area_command(
    rect: SelectionRect,
    surface_size: (u32, u32),
    output_name: Option<String>,
    preferences: GraphicalPreferences,
    keep_flow: bool,
) -> Option<SessionCommand> {
    preferences
        .quick_release(keep_flow)
        .map(|preferences| capture_area_command(rect, surface_size, output_name, preferences))
}

/// The preferences a window click captures with: quick mode's output, unless
/// `keep_flow` keeps the toolbar's.
pub(crate) fn window_click_preferences(
    preferences: GraphicalPreferences,
    keep_flow: bool,
) -> GraphicalPreferences {
    let Some(quick) = preferences.quick_release(keep_flow) else {
        return preferences;
    };
    // The click finishes a quick capture: time it to the clipboard.
    crate::perf::mark_release(std::time::Instant::now());
    quick
}

pub(crate) fn capture_window_command(
    point: (u32, u32),
    surface_size: (u32, u32),
    output_name: Option<String>,
    preferences: GraphicalPreferences,
) -> SessionCommand {
    SessionCommand::CaptureWindow(
        WindowSelection {
            point,
            surface_size,
            output_name,
        },
        preferences,
    )
}

pub(crate) fn mode_selection_command(
    mode: CaptureMode,
    output_name: Option<String>,
    preferences: GraphicalPreferences,
) -> SessionCommand {
    let preferences = GraphicalPreferences {
        mode,
        ..preferences
    };

    match mode {
        CaptureMode::Area | CaptureMode::Window => SessionCommand::SetMode(mode),
        CaptureMode::FullScreen => capture_full_screen_command(output_name, preferences),
    }
}

pub(crate) fn confirmed_capture_command(
    preferences: GraphicalPreferences,
    selection: Option<SelectionRect>,
    window_target: Option<(u32, u32)>,
    surface_size: (u32, u32),
    output_name: Option<String>,
) -> SessionCommand {
    match preferences.mode {
        CaptureMode::Area => selection.map_or(SessionCommand::Capture, |rect| {
            capture_area_command(rect, surface_size, output_name, preferences)
        }),
        CaptureMode::Window => window_target.map_or(SessionCommand::Capture, |point| {
            capture_window_command(point, surface_size, output_name, preferences)
        }),
        CaptureMode::FullScreen => capture_full_screen_command(output_name, preferences),
    }
}

pub(crate) fn shortcut_session_command(
    keysym: Keysym,
    output_name: Option<String>,
    preferences: GraphicalPreferences,
) -> Option<SessionCommand> {
    match keysym {
        Keysym::a | Keysym::A => Some(mode_selection_command(
            CaptureMode::Area,
            output_name,
            preferences,
        )),
        Keysym::w | Keysym::W => Some(mode_selection_command(
            CaptureMode::Window,
            output_name,
            preferences,
        )),
        Keysym::f | Keysym::F => Some(mode_selection_command(
            CaptureMode::FullScreen,
            output_name,
            preferences,
        )),
        Keysym::o | Keysym::O => Some(SessionCommand::SetOutput(preferences.output.next())),
        Keysym::l | Keysym::L => Some(SessionCommand::SetLocation(preferences.location.next())),
        Keysym::p | Keysym::P => Some(SessionCommand::SetFormat(preferences.format.next())),
        Keysym::c | Keysym::C => Some(SessionCommand::SetCursor(!preferences.cursor)),
        Keysym::g | Keysym::G => Some(SessionCommand::SetGuides(!preferences.guides)),
        Keysym::F3 => Some(SessionCommand::Pin),
        _ => None,
    }
}

/// Run the fullscreen overlay and return `(selection, (surface_w, surface_h), output_name)`.
/// `selection` is `Some((x, y, w, h))` in logical surface coordinates, or
/// `None` if cancelled.  `output_name` identifies which monitor the overlay
/// appeared on (e.g. `"eDP-1"`).
///
/// As in [`run_screenshot_hud`], `start_capture` starts the freeze capture
/// that opens `gate`, once the surfaces are set up, and the overlay shows the
/// frames it copied.  A Shift drag keeps the ratio of `last_region`, the
/// area captured last, or draws a square without one.
#[hotpath::measure]
pub fn run_selection_overlay(
    appearance: Appearance,
    gate: OpenGate,
    last_region: Option<LastRegion>,
    start_capture: impl FnOnce(),
) -> Result<OverlayResult> {
    let state = run_legacy_overlay(appearance, gate, start_capture, false, last_region)?;
    Ok(if state.cancelled {
        (None, (0, 0), None)
    } else {
        state.selection_result.unwrap_or((None, (0, 0), None))
    })
}

/// Run the `--pick-color` overlay over the frozen screen, with only the
/// loupe on it, and return the color picked, or `None` when cancelled.
///
/// `start_capture` and `gate` work as in [`run_selection_overlay`].
#[hotpath::measure]
pub fn run_pick_overlay(
    appearance: Appearance,
    gate: OpenGate,
    start_capture: impl FnOnce(),
) -> Result<Option<String>> {
    let state = run_legacy_overlay(appearance, gate, start_capture, true, None)?;
    Ok(state.picked.filter(|_| !state.cancelled))
}

/// The selection and pick overlays: what they end with is in the state.
fn run_legacy_overlay(
    appearance: Appearance,
    gate: OpenGate,
    start_capture: impl FnOnce(),
    picking: bool,
    last_region: Option<LastRegion>,
) -> Result<OverlayState> {
    let (surface, namespace) = if picking {
        ("pick", "crabture-pick")
    } else {
        ("select", "crabture-select")
    };
    let (conn, globals, mut event_queue) = hotpath::measure_block!("select::connect", {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland")?;
        let (globals, event_queue) =
            registry_queue_init(&conn).context("failed to initialise Wayland registry")?;
        (conn, globals, event_queue)
    });
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor not available")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell not available")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm not available")?;

    // Optional: cursor shape protocol (not all compositors support it).
    let cursor_shape_manager = CursorShapeManager::bind(&globals, &qh).ok();

    let perf = PerfState::new(&globals, &qh, surface, false);
    let frozen_globals = FrozenGlobals::bind(&globals, &compositor, &qh);

    let mut state = OverlayState {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        compositor,
        layer_shell,
        keyboard: None,
        pointer: None,
        cursor_shape_manager,
        cursor_shape_device: None,
        overlays: Vec::new(),
        active_surface: None,
        window_rects: Vec::new(),
        gate,
        frozen_globals,
        opening: true,
        hud_active: false,
        preferences: GraphicalPreferences::default(),
        frame_cursor: false,
        appearance,
        hud_result: None,
        selection_result: None,
        picking,
        picked: None,
        perf,
        modifiers: KeyModifiers::default(),
        size_entry: SizeEntry::default(),
        last_region,
        editor: None,
        sliding: None,
        wheel: 0.0,
        exit: false,
        cancelled: false,
    };

    // Output geometry isn't available synchronously: pump the queue once so the
    // registry/xdg-output events populate OutputState before we place surfaces.
    hotpath::measure_block!(
        "select::roundtrip",
        event_queue
            .roundtrip(&mut state)
            .context("Wayland roundtrip error")?
    );
    state.create_overlays(&qh, namespace);
    hotpath::measure_block!(
        "select::configure",
        event_queue
            .roundtrip(&mut state)
            .context("Wayland roundtrip error")?
    );
    start_capture();
    state.open(&qh);

    loop {
        event_queue
            .blocking_dispatch(&mut state)
            .context("Wayland dispatch error")?;
        if state.exit {
            break;
        }
    }

    state.teardown(&conn);
    event_queue.roundtrip(&mut state).ok();

    Ok(state)
}

/// Run the screenshot HUD and return the session command it ended with, and
/// its preferences as they stood then.  With
/// `measure`, the HUD cancels itself once its first frame with content has
/// been presented (the `--measure` open benchmark).
///
/// `start_capture` starts the freeze capture that opens `gate`.  It is called
/// once the surfaces are set up, because the compositor answers nothing while
/// it copies the screen, and that time is better spent painting.
///
/// `last_region`, the area captured last, is what `r` brings back and whose
/// ratio a Shift drag keeps.
#[hotpath::measure]
pub fn run_screenshot_hud(
    default_preferences: GraphicalPreferences,
    gate: OpenGate,
    appearance: Appearance,
    last_region: Option<LastRegion>,
    measure: bool,
    start_capture: impl FnOnce(),
) -> Result<(SessionCommand, GraphicalPreferences)> {
    let (conn, globals, mut event_queue) = hotpath::measure_block!("hud::connect", {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland")?;
        let (globals, event_queue) =
            registry_queue_init(&conn).context("failed to initialise Wayland registry")?;
        (conn, globals, event_queue)
    });
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor not available")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell not available")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm not available")?;
    let cursor_shape_manager = CursorShapeManager::bind(&globals, &qh).ok();
    let perf = PerfState::new(&globals, &qh, "hud", measure);
    let frozen_globals = FrozenGlobals::bind(&globals, &compositor, &qh);

    let mut state = OverlayState {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        compositor,
        layer_shell,
        keyboard: None,
        pointer: None,
        cursor_shape_manager,
        cursor_shape_device: None,
        overlays: Vec::new(),
        active_surface: None,
        window_rects: Vec::new(),
        gate,
        frozen_globals,
        opening: true,
        hud_active: true,
        preferences: default_preferences,
        frame_cursor: default_preferences.cursor,
        appearance,
        hud_result: None,
        selection_result: None,
        picking: false,
        picked: None,
        perf,
        modifiers: KeyModifiers::default(),
        size_entry: SizeEntry::default(),
        last_region,
        editor: None,
        sliding: None,
        wheel: 0.0,
        exit: false,
        cancelled: false,
    };

    // Output geometry isn't available synchronously: pump the queue once so the
    // registry/xdg-output events populate OutputState before we place surfaces.
    hotpath::measure_block!(
        "hud::roundtrip",
        event_queue
            .roundtrip(&mut state)
            .context("Wayland roundtrip error")?
    );
    state.create_overlays(&qh, "crabture-hud");
    // Learn the surface sizes before the capture keeps the compositor busy.
    // An overlay configured later than this draws from `configure` as usual.
    hotpath::measure_block!(
        "hud::configure",
        event_queue
            .roundtrip(&mut state)
            .context("Wayland roundtrip error")?
    );
    start_capture();
    state.open(&qh);

    while !state.exit {
        event_queue
            .blocking_dispatch(&mut state)
            .context("Wayland dispatch error")?;
    }

    let result = if state.cancelled {
        SessionCommand::Cancel
    } else {
        state.hud_result.clone().unwrap_or(SessionCommand::Cancel)
    };
    state.teardown(&conn);
    event_queue.roundtrip(&mut state).ok();
    Ok((result, state.preferences))
}

fn teardown_layer_surface(conn: &Connection, layer: &LayerSurface) {
    if let SurfaceKind::Wlr(layer_surface) = layer.kind() {
        layer_surface.destroy();
    }
    layer.wl_surface().destroy();
    conn.flush().ok();
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// `CRABTURE_PERF` / `--measure` bookkeeping.  The overlay holds `None` when
/// both are off, so it then behaves exactly as without the probe.
struct PerfState {
    /// Surface label in sample lines: `hud` or `select`.
    surface: &'static str,
    /// Print samples (`CRABTURE_PERF`).  `--measure` alone only needs the open
    /// probe to know when to exit.
    emit: bool,
    /// Cancel the session once content has been presented (`--measure`).
    measure: bool,
    /// Presentation-time feedback; `None` falls back to frame callbacks.
    presentation: Option<WpPresentation>,
    input: InputProbe,
    open: OpenProbe,
}

/// What a committed frame waits to have timed when it is presented.
#[derive(Clone, Copy, Debug)]
struct FrameSample {
    /// The input this frame answers, with when it arrived.
    input: Option<(InputKind, Instant)>,
    /// Whether this frame drew the overlay's content (see [`OpenProbe`]).
    content: bool,
    /// Whether the open probe was still waiting when this frame was committed.
    open: bool,
}

impl FrameSample {
    /// Fold a newer commit into this one when both wait on the same frame
    /// callback: the newer frame is the one presented, and it answers the
    /// older input too.
    fn merge(self, newer: Self) -> Self {
        Self {
            input: self.input.or(newer.input),
            content: self.content || newer.content,
            open: self.open || newer.open,
        }
    }
}

impl PerfState {
    fn new(
        globals: &GlobalList,
        qh: &QueueHandle<OverlayState>,
        surface: &'static str,
        measure: bool,
    ) -> Option<Self> {
        let emit = perf::enabled();
        if !emit && !measure {
            return None;
        }
        Some(Self {
            surface,
            emit,
            measure,
            presentation: globals.bind(qh, 1..=1, ()).ok(),
            input: InputProbe::default(),
            open: OpenProbe::default(),
        })
    }

    fn report(&self, metric: &str, elapsed: std::time::Duration) {
        if self.emit {
            perf::emit(metric, self.surface, elapsed);
        }
    }

    /// Record an input whose effect should show in the next changed frame.
    fn input(&mut self, kind: InputKind) {
        if let Some((expired, age)) = self.input.input(kind, Instant::now()) {
            self.report(expired.unanswered_metric(), age);
        }
    }

    /// A frame is being committed: the sample it carries to presentation, or
    /// `None` when nothing waits on it.
    fn commit(&mut self, changed: bool, content: bool) -> Option<FrameSample> {
        let input = if changed { self.input.take() } else { None };
        let open = !self.open.done();
        (input.is_some() || open).then_some(FrameSample {
            input,
            content,
            open,
        })
    }

    /// A frame carrying `sample` was presented at `at`.  Returns `true` when
    /// `--measure` is done.
    fn presented(&mut self, sample: FrameSample, at: Instant) -> bool {
        if let Some((kind, since)) = sample.input {
            self.report(kind.metric(), at.saturating_duration_since(since));
        }
        if sample.open {
            let since_start = at.saturating_duration_since(perf::start());
            let samples = self.open.presented(sample.content, since_start);
            if let Some(elapsed) = samples.first_present {
                self.report("first-present", elapsed);
            }
            if let Some(elapsed) = samples.first_content_present {
                self.report("first-content-present", elapsed);
            }
        }
        self.measure && self.open.done()
    }
}

/// The legacy overlay's backdrop: dimmed for `--select`, clear for
/// `--pick-color`, so the colors seen are the colors picked.
/// Whole wheel notches in `vertical`, up positive, with the part of a notch
/// left over kept in `accumulated` for the next event.  A notch is 120
/// high-resolution units, else one discrete step, else 10 pixels of a
/// touchpad's travel.
pub(crate) fn wheel_steps(accumulated: &mut f64, vertical: AxisScroll) -> i32 {
    let notches = if vertical.value120 != 0 {
        f64::from(vertical.value120) / 120.0
    } else if vertical.discrete != 0 {
        f64::from(vertical.discrete)
    } else {
        vertical.absolute / 10.0
    };
    // Wayland's axis grows downward.
    *accumulated -= notches;
    let steps = accumulated.trunc();
    *accumulated -= steps;
    steps as i32
}

fn legacy_background(picking: bool, colors: &ColorSet) -> u32 {
    if picking { CLEAR_PIXEL } else { colors.overlay }
}

/// What the annotation editor puts on one overlay's frame.
#[derive(Clone, Copy, Default)]
struct Editing<'a> {
    /// The editor is open, on any overlay: the toolbar is its row, showing
    /// these tools.
    toolbar: Option<editor::Tools>,
    /// The editor, when it is open on this overlay's area.
    editor: Option<&'a Editor>,
}

impl<'a> Editing<'a> {
    fn of(editor: &'a Option<(usize, Editor)>, idx: usize) -> Self {
        Editing {
            toolbar: editor.as_ref().map(|(_, editor)| editor.tools()),
            editor: editor
                .as_ref()
                .filter(|(editing, _)| *editing == idx)
                .map(|(_, editor)| editor),
        }
    }
}

/// A toolbar pixmap together with the inputs it was rendered for, so we can
/// reuse it across frames and only re-rasterize when something actually
/// affecting the toolbar changes.
struct ToolbarCache {
    prefs: GraphicalPreferences,
    colors: ColorSet,
    font_key: FontKey,
    scale: usize,
    hovered: Option<usize>,
    /// The editor's tools, when this is its row.
    editing: Option<editor::Tools>,
    lw: usize,
    lh: usize,
    /// Where the toolbar sits, out of the way of the selection.
    dock: render::Dock,
    pixmap: tiny_skia::Pixmap,
    ox: i32,
    oy: i32,
    /// Distinguishes this rendering from earlier ones in [`Sprite`]s.
    generation: u64,
}

/// The rendered loupe and what it shows, so pointer motion within one frame
/// pixel only moves it instead of sampling and drawing it again.
struct LoupeCache {
    label: loupe::Label,
    scale: usize,
    pixmap: tiny_skia::Pixmap,
    /// Distinguishes this rendering from earlier ones in [`Sprite`]s.
    generation: u64,
}

/// The size label as last drawn.
struct LabelCache {
    text: String,
    scale: usize,
    pixmap: tiny_skia::Pixmap,
    generation: u64,
}

/// A persistent wl_shm buffer and the frame it currently shows.
struct FrameBuffer {
    buffer: Buffer,
    size: (usize, usize),
    /// `None` until first painted.
    scene: Option<Scene>,
}

/// Buffers kept per overlay: one shown, one being drawn, and one spare for a
/// compositor that holds on to the previous buffer a little longer.
const MAX_BUFFERS: usize = 3;

/// Pool bytes for two `pw`×`ph` ARGB buffers, so double buffering never
/// grows (and remaps) the pool mid-session.
fn pool_size(pw: usize, ph: usize) -> usize {
    pw * ph * 4 * 2
}

/// Per-monitor overlay surface and its selection state.  One of these is
/// created for every Wayland output so the capture UI spans all monitors and
/// the user can select on any of them — not just the focused one.
struct OutputOverlay {
    layer: LayerSurface,
    /// Per-output shm pool: each surface draws its own buffer at its own
    /// physical resolution (logical × scale), so mixed-DPI setups stay crisp.
    pool: SlotPool,

    surface_w: u32,
    surface_h: u32,
    /// HiDPI buffer scale (integer).  The wl_shm buffer is allocated at
    /// `surface_size * buffer_scale` physical pixels and tagged with
    /// `set_buffer_scale` so the compositor renders it crisply.
    buffer_scale: i32,

    selecting: bool,
    /// `--pick-color`: a press picks the color, it draws no selection.
    picking: bool,
    /// The physical grid `start`, `current`, `selection` and `area_drag` are
    /// in: see [`selection_grid`].  Steps of the arrow keys are its pixels.
    grid: (u32, u32),
    /// The size being typed, shown in the label while it is on this output.
    typing: Option<SizeEntry>,
    label_cache: Option<LabelCache>,
    /// Bumped whenever the size label is drawn again.
    label_generation: u64,
    start: Option<(f64, f64)>,
    current: Option<(f64, f64)>,
    selection: Option<(u32, u32, u32, u32)>,
    area_drag: Option<AreaDrag>,
    window_target: Option<(u32, u32)>,
    /// Index of the toolbar button under the pointer, for hover styling.
    hovered_button: Option<usize>,
    /// Whether the frozen screen under this surface has the pointer drawn in.
    frame_cursor: bool,
    /// Cached rendered toolbar pixmap, rebuilt only when its inputs change
    /// (prefs / scale / hover / surface size).  Window-target and area-drag
    /// motion redraw the canvas every frame but must not re-rasterize the
    /// toolbar's SVG icons and text each time.
    toolbar_cache: Option<ToolbarCache>,
    /// Bumped whenever the toolbar is re-rasterized.
    toolbar_generation: u64,
    /// Where the toolbar was last drawn: it stays there until a selection
    /// reaches it.
    toolbar_dock: render::Dock,
    /// Persistent frame buffers, reused while the size stays the same.
    buffers: Vec<FrameBuffer>,
    /// The last committed frame, for surface damage.
    committed: Option<Scene>,
    /// Logical position of this output, used to translate the surface-local
    /// pointer into the global coordinate space `window_rects` live in.
    /// Seeded from `OutputInfo::logical_position`.
    output_origin: (i32, i32),
    /// The hovered window in surface-local logical coordinates, highlighted in
    /// window mode.  `None` when the pointer is over empty space or the toolbar.
    highlighted_window: Option<(i32, i32, u32, u32)>,
    /// Name of the output this overlay is on (e.g. "eDP-1", "HDMI-A-1").
    output_name: Option<String>,
    /// The frozen frame shown under this overlay, once the capture is done.
    frozen: Option<FrozenLayer>,
    /// The pointer on this surface, logical; `None` while it is elsewhere.
    pointer: Option<(f64, f64)>,
    /// The pointer on any output, global logical, for the crosshair guides.
    guide_point: Option<(f64, f64)>,
    /// The frozen frame's pixels, read by the loupe.
    pixels: Option<FrozenFrame>,
    /// Whether the magnifier loupe follows the pointer (`m` toggles it).
    show_loupe: bool,
    loupe_cache: Option<LoupeCache>,
    /// Bumped whenever the loupe is drawn again.
    loupe_generation: u64,

    /// True when this surface changed and needs a redraw.
    dirty: bool,
    /// True when we've requested a frame callback and are waiting for it.
    frame_pending: bool,
    first_configure: bool,

    /// What the last committed frame showed (probe only).
    last_frame: Option<FrameKey>,
    /// Probe sample timed by the next frame callback, when the compositor
    /// has no presentation-time feedback.
    pending_sample: Option<FrameSample>,
}

struct OverlayState {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    /// Kept so we can lazily create a fallback surface if no outputs resolve.
    compositor: CompositorState,
    layer_shell: LayerShell,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    cursor_shape_manager: Option<CursorShapeManager>,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,

    /// One overlay surface per monitor.
    overlays: Vec<OutputOverlay>,
    /// The surface the pointer is currently over.  The macOS-style toolbar
    /// renders on this output, and keyboard capture / full-screen act on it.
    active_surface: Option<wl_surface::WlSurface>,

    /// On-screen windows as global logical rectangles, ordered like the
    /// capture's window selection, used to highlight the hovered window in
    /// window mode.  Empty when window enumeration was unavailable, and
    /// until the open gate hands the background enumeration over.
    window_rects: Vec<WindowRect>,
    /// Holds the first buffer commit until the freeze capture has returned.
    gate: OpenGate,
    /// What shows the frozen frames under the HUD; `None` in the legacy
    /// overlay, or when the compositor has no subsurfaces.
    frozen_globals: Option<FrozenGlobals>,
    /// Until [`open`](Self::open) has run: first configures only record sizes.
    opening: bool,

    hud_active: bool,
    preferences: GraphicalPreferences,
    /// Whether the frozen screen has the pointer drawn in: the cursor
    /// preference the HUD opened with, as the capture ran with it.
    frame_cursor: bool,
    appearance: Appearance,
    /// Result of the HUD session (capture command or cancel).
    hud_result: Option<SessionCommand>,
    /// Result of the legacy `--select` overlay: the completed selection, its
    /// output's surface size, and that output's name.
    selection_result: Option<OverlayResult>,
    /// `--pick-color`: the legacy overlay picks a color instead of an area.
    picking: bool,
    /// The color `--pick-color` ended with.
    picked: Option<String>,
    perf: Option<PerfState>,
    /// The modifiers held, read by the arrow keys.
    modifiers: KeyModifiers,
    /// The exact size being typed for the selection.
    size_entry: SizeEntry,
    /// The area captured last: `r` brings it back, and a Shift drag keeps
    /// its ratio.
    last_region: Option<LastRegion>,
    /// The annotation editor, open on the area selected on that overlay.
    editor: Option<(usize, Editor)>,
    /// The output whose strength slider the left button is dragging.
    sliding: Option<usize>,
    /// Wheel travel not yet a whole notch, in notches.
    wheel: f64,
    exit: bool,
    cancelled: bool,
}

impl OverlayState {
    /// Create one layer-shell overlay surface per Wayland output so the capture
    /// UI spans every monitor.  Falls back to a single compositor-placed surface
    /// when no outputs are known (degrading to the old single-monitor behavior).
    #[hotpath::measure(impl_type = "OverlayState")]
    fn create_overlays(&mut self, qh: &QueueHandle<Self>, namespace: &str) {
        let outputs: Vec<wl_output::WlOutput> = self.output_state.outputs().collect();
        if outputs.is_empty() {
            self.push_overlay(qh, namespace, None);
        } else {
            for output in outputs {
                self.push_overlay(qh, namespace, Some(output));
            }
        }
        // Seed the active surface to the first overlay so the toolbar has a home
        // before the pointer enters any monitor.
        self.active_surface = self.overlays.first().map(|o| o.layer.wl_surface().clone());
    }

    fn push_overlay(
        &mut self,
        qh: &QueueHandle<Self>,
        namespace: &str,
        output: Option<wl_output::WlOutput>,
    ) {
        let pool = match hotpath::measure_block!(
            "SlotPool::new (surface)",
            SlotPool::new(1024, &self.shm)
        ) {
            Ok(p) => p,
            Err(_) => return,
        };
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some(namespace),
            output.as_ref(),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.set_size(0, 0);
        layer.commit();

        // Seed geometry from the output's advertised info; refined later by
        // surface_enter / configure / scale_factor_changed.
        let (output_name, output_origin, buffer_scale) = output
            .as_ref()
            .and_then(|o| self.output_state.info(o))
            .map(|info| {
                (
                    info.name,
                    info.logical_position.unwrap_or((0, 0)),
                    info.scale_factor.max(1),
                )
            })
            .unwrap_or((None, (0, 0), 1));

        self.overlays.push(OutputOverlay {
            layer,
            pool,
            surface_w: 0,
            surface_h: 0,
            buffer_scale,
            selecting: false,
            picking: self.picking,
            grid: (0, 0),
            typing: None,
            label_cache: None,
            label_generation: 0,
            start: None,
            current: None,
            selection: None,
            area_drag: None,
            window_target: None,
            hovered_button: None,
            frame_cursor: self.frame_cursor,
            toolbar_cache: None,
            toolbar_generation: 0,
            toolbar_dock: render::Dock::Bottom,
            buffers: Vec::new(),
            committed: None,
            output_origin,
            highlighted_window: None,
            output_name,
            frozen: None,
            dirty: false,
            frame_pending: false,
            first_configure: true,
            last_frame: None,
            pending_sample: None,
            pointer: None,
            guide_point: None,
            pixels: None,
            show_loupe: true,
            loupe_cache: None,
            loupe_generation: 0,
        });
    }

    fn teardown(&self, conn: &Connection) {
        for ov in &self.overlays {
            if let Some(frozen) = &ov.frozen {
                frozen.destroy();
            }
            teardown_layer_surface(conn, &ov.layer);
        }
    }

    /// Index of the overlay owning `surface`, if any.
    fn index_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.overlays
            .iter()
            .position(|o| o.layer.wl_surface() == surface)
    }

    /// Index of the overlay owning `layer`, if any.
    fn index_for_layer(&self, layer: &LayerSurface) -> Option<usize> {
        self.overlays
            .iter()
            .position(|o| o.layer.wl_surface() == layer.wl_surface())
    }

    /// Index of the overlay the pointer is currently over (the active output).
    fn active_index(&self) -> Option<usize> {
        let surface = self.active_surface.as_ref()?;
        self.index_for_surface(surface)
    }

    /// The overlay the selection keys act on: the one with a selection, else
    /// the one under the pointer.
    fn keyed_index(&self) -> Option<usize> {
        self.overlays
            .iter()
            .position(|ov| ov.selection.is_some())
            .or_else(|| self.active_index())
    }

    /// Arrows, Shift/Alt+arrows and a typed `WxH` act on the Area selection.
    /// Returns whether the key was taken.
    fn selection_key(&mut self, keysym: Keysym) -> bool {
        if self.preferences.mode != CaptureMode::Area {
            return false;
        }
        let Some(idx) = self.keyed_index() else {
            return false;
        };
        if self.overlays[idx].selecting {
            return false;
        }
        let modifiers = self.modifiers;
        let ov = &mut self.overlays[idx];
        let effect = selection::selection_key(
            &mut self.size_entry,
            keysym,
            modifiers,
            ov.selection,
            ov.grid,
        );
        match effect {
            KeyEffect::Unhandled => return false,
            KeyEffect::Typed => {}
            KeyEffect::Select(rect) => {
                ov.selection = Some(rect);
                ov.start = None;
                ov.current = None;
            }
        }
        let typing = self.size_entry.is_active().then_some(self.size_entry);
        for (other, ov) in self.overlays.iter_mut().enumerate() {
            ov.typing = if other == idx { typing } else { None };
        }
        self.perf_input(InputKind::Key);
        true
    }

    /// `r`: bring back the area captured last, on its output, in place of any
    /// selection.  Returns whether it did; not when that output is gone.
    fn restore_last_region(&mut self) -> bool {
        let Some(last) = &self.last_region else {
            return false;
        };
        if self.overlays.iter().any(|ov| ov.selecting) {
            return false;
        }
        // An output not configured yet has no grid to put the region on.
        let outputs = self.overlays.iter().map(|ov| {
            let configured = ov.grid.0 > 0 && ov.grid.1 > 0;
            let name = ov.output_name.as_deref().filter(|_| configured);
            (name.unwrap_or_default(), ov.grid)
        });
        let Some((idx, rect)) = selection::restore_target(last, outputs) else {
            return false;
        };
        self.size_entry.clear();
        for ov in &mut self.overlays {
            ov.typing = None;
            ov.selection = None;
            ov.start = None;
            ov.current = None;
            ov.area_drag = None;
        }
        self.overlays[idx].selection = Some(rect);
        true
    }

    /// `e`: open the editor on the confirmed area, when there is one.
    /// Returns whether it opened.
    fn open_editor(&mut self) -> bool {
        if self.editor.is_some() || self.preferences.mode != CaptureMode::Area {
            return false;
        }
        let Some((idx, crop)) =
            self.overlays.iter().enumerate().find_map(|(idx, ov)| {
                editor_crop(ov.selection, ov.selecting).map(|crop| (idx, crop))
            })
        else {
            return false;
        };
        self.size_entry.clear();
        for ov in &mut self.overlays {
            ov.typing = None;
            // The hover was on the other row.
            ov.hovered_button = None;
        }
        let ov = &self.overlays[idx];
        let tolerance = editor_tolerance(ov.grid.0, ov.surface_w);
        let palette = editor::palette(&self.appearance.colors);
        let mut editor = Editor::new(crop, tolerance)
            .with_palette(palette)
            .with_strengths(self.appearance.redaction);
        // The frame and the selection share the grid of physical pixels.
        if let (Some(pixels), Some(selection)) = (&ov.pixels, ov.selection) {
            editor = editor.with_backdrop(pixels.backdrop(selection));
        }
        self.editor = Some((idx, editor));
        true
    }

    /// A surface-local logical point on overlay `idx` in the open editor's
    /// crop pixels.  A drag may carry on onto another output: its point is
    /// taken through the outputs' global positions.
    fn editor_point(&self, idx: usize, point: (f64, f64)) -> Option<(i32, i32)> {
        let (editing, _) = self.editor.as_ref()?;
        let ov = &self.overlays[*editing];
        let from = self.overlays.get(idx)?.output_origin;
        let local = (
            point.0 + f64::from(from.0 - ov.output_origin.0),
            point.1 + f64::from(from.1 - ov.output_origin.1),
        );
        Some(crop_point(ov.grid_point(local), ov.selection?))
    }

    /// `--pick-color`: end with the color under the active loupe, if it shows.
    fn pick_color(&mut self) {
        let preferences = self.preferences;
        if let Some(color) = self
            .active_index()
            .and_then(|idx| self.overlays[idx].loupe_color(preferences, false))
        {
            self.picked = Some(color);
            self.exit = true;
        }
    }

    /// Name of the active output (the monitor the pointer is on).
    fn active_output_name(&self) -> Option<String> {
        self.active_index()
            .and_then(|i| self.overlays[i].output_name.clone())
    }

    /// Show the first frame on every configured overlay.  All of them are
    /// painted before the first waits on the gate, so once the capture is done
    /// only commits are left and no monitor waits for another one's paint.
    #[hotpath::measure(impl_type = "OverlayState")]
    fn open(&mut self, qh: &QueueHandle<Self>) {
        self.opening = false;
        let active = self.active_index();
        let configured: Vec<usize> = (0..self.overlays.len())
            .filter(|&idx| self.overlays[idx].surface_w > 0 && self.overlays[idx].surface_h > 0)
            .collect();
        for &idx in &configured {
            let ov = &mut self.overlays[idx];
            ov.first_configure = false;
            // The buffer remembers this frame; `redraw` finds it up to date.
            ov.paint(
                &self.shm,
                self.preferences,
                &self.appearance,
                self.hud_active,
                active == Some(idx),
                Editing::default(),
            );
        }
        for idx in configured {
            self.redraw(idx, qh);
        }
    }

    /// Redraw a single overlay surface.  Splits the shared, read-only session
    /// state (`shm`, prefs, window rects, active flag) out as disjoint borrows
    /// so the per-output drawing can take `&mut self.overlays[idx]`.
    fn redraw(&mut self, idx: usize, qh: &QueueHandle<Self>) {
        let is_active = self.active_index() == Some(idx);
        let shm = &self.shm;
        let preferences = self.preferences;
        let appearance = &self.appearance;
        let hud_active = self.hud_active;
        let perf = self.perf.as_mut();
        let frozen = self.frozen_globals.as_ref();
        let editing = Editing::of(&self.editor, idx);
        if let Some(ov) = self.overlays.get_mut(idx) {
            ov.draw(
                qh,
                shm,
                &mut self.gate,
                frozen,
                preferences,
                appearance,
                hud_active,
                is_active,
                editing,
                perf,
            );
        }
        if let Some(rects) = self.gate.take_window_rects() {
            self.window_rects = rects;
        }
        if self.gate.failed() {
            // The capture failed: exit without ever showing the overlay; the
            // caller reports the capture error.
            self.cancelled = true;
            self.exit = true;
        }
    }

    /// What overlay `idx` would draw now, for the probe's visible-change rule.
    fn frame_key(&self, idx: usize) -> FrameKey {
        let is_active = self.active_index() == Some(idx);
        self.overlays[idx].frame_key(self.preferences, self.hud_active, is_active)
    }

    /// Record an input for the probe (no-op when it is off).
    fn perf_input(&mut self, kind: InputKind) {
        if let Some(perf) = &mut self.perf {
            perf.input(kind);
        }
    }

    /// A frame carrying `sample` was presented.
    fn perf_presented(&mut self, sample: FrameSample) {
        let at = Instant::now();
        if let Some(perf) = &mut self.perf
            && perf.presented(sample, at)
        {
            self.cancelled = true;
            self.exit = true;
        }
    }

    /// The compositor dropped a frame carrying `sample` for a newer commit.  An
    /// input it carried is answered by that newer frame but no longer timed;
    /// an open still waiting gets another frame so `--measure` cannot stall.
    fn perf_discarded(&mut self, sample: FrameSample, qh: &QueueHandle<Self>) {
        if !sample.open || self.perf.as_ref().is_none_or(|p| p.open.done()) {
            return;
        }
        if let Some(idx) = self.active_index() {
            if self.overlays[idx].frame_pending {
                self.overlays[idx].dirty = true;
            } else {
                self.redraw(idx, qh);
            }
        }
    }

    /// Redraw every overlay surface (used when a preference that affects all
    /// monitors — mode, output, format, location — changes).
    fn redraw_all(&mut self, qh: &QueueHandle<Self>) {
        for idx in 0..self.overlays.len() {
            self.redraw(idx, qh);
        }
    }

    fn activate_mode(&mut self, mode: CaptureMode, qh: &QueueHandle<Self>) {
        match mode_selection_command(mode, self.active_output_name(), self.preferences) {
            SessionCommand::SetMode(mode) => {
                self.preferences.mode = mode;
                self.redraw_all(qh);
            }
            command @ SessionCommand::CaptureFullScreen(_, _) => {
                self.hud_result = Some(command);
                self.exit = true;
            }
            _ => unreachable!("mode selection only emits mode or full-screen capture commands"),
        }
    }

    /// Hands a key to the editor, which types it into a text being written.
    fn editor_key(&mut self, keysym: Keysym, qh: &QueueHandle<Self>) {
        let typing = self.editor.as_ref().is_some_and(|(_, e)| e.is_typing());
        if let Some(command) = editor::session_key(keysym, self.modifiers, typing) {
            self.perf_input(InputKind::Key);
            self.apply_hud_command(command, qh);
        }
    }

    fn apply_hud_command(&mut self, command: SessionCommand, qh: &QueueHandle<Self>) {
        match command {
            SessionCommand::Annotate => {
                if self.open_editor() {
                    self.redraw_all(qh);
                }
            }
            SessionCommand::Edit(editor::EditCommand::Back) => {
                // An open swatch popover closes first.
                if let Some((_, editor)) = &mut self.editor
                    && editor.apply(editor::EditCommand::Back)
                {
                    self.redraw_all(qh);
                } else if self.editor.take().is_some() {
                    for ov in &mut self.overlays {
                        ov.hovered_button = None;
                    }
                    self.redraw_all(qh);
                }
            }
            SessionCommand::Edit(command) => {
                // The toolbar may be on another output than the shapes.
                if let Some((_, editor)) = &mut self.editor
                    && editor.apply(command)
                {
                    if let Some(color) = editor.take_copied() {
                        crate::copy_picked_color(color);
                    }
                    self.redraw_all(qh);
                }
            }
            SessionCommand::SetMode(mode) => {
                self.activate_mode(mode, qh);
            }
            SessionCommand::SetOutput(output) => {
                self.preferences.output = output;
                self.redraw_all(qh);
            }
            SessionCommand::SetFormat(format) => {
                self.preferences.format = format;
                self.redraw_all(qh);
            }
            SessionCommand::SetLocation(location) => {
                self.preferences.location = location;
                self.redraw_all(qh);
            }
            SessionCommand::SetCursor(cursor) => {
                self.preferences.cursor = cursor;
                self.redraw_all(qh);
            }
            SessionCommand::SetGuides(guides) => {
                self.preferences.guides = guides;
                self.redraw_all(qh);
            }
            SessionCommand::Capture => {
                self.hud_result = Some(self.capture_or_error_command());
                self.exit = true;
            }
            SessionCommand::Pin => {
                let command = self.capture_or_error_command().pinned();
                // Nothing chosen yet: nothing to pin.
                if command != SessionCommand::Capture {
                    self.hud_result = Some(command);
                    self.exit = true;
                }
            }
            SessionCommand::Cancel => {
                self.cancelled = true;
                self.exit = true;
            }
            SessionCommand::CaptureArea(_, _)
            | SessionCommand::CaptureWindow(_, _)
            | SessionCommand::CaptureFullScreen(_, _)
            | SessionCommand::CopyColor(_) => {
                self.hud_result = Some(command);
                self.exit = true;
            }
        }
    }

    /// Build the capture command from the active overlay's selection / target.
    /// The capture a drawn release on overlay `idx` finishes at once in
    /// quick mode, unless Ctrl is held to keep adjusting.
    fn quick_command(&self, idx: usize) -> Option<SessionCommand> {
        let ov = &self.overlays[idx];
        quick_area_command(
            ov.selection?,
            ov.grid,
            ov.output_name.clone(),
            self.preferences,
            self.modifiers.ctrl,
        )
    }

    fn capture_or_error_command(&self) -> SessionCommand {
        let editor = self.editor.as_ref().map(|(_, editor)| editor);
        editor::annotate(self.unannotated_capture_command(), editor)
    }

    /// The capture command, without the editor's shapes: from the overlay
    /// the editor is open on, else the active one.
    fn unannotated_capture_command(&self) -> SessionCommand {
        let Some(idx) = self
            .editor
            .as_ref()
            .map(|(idx, _)| *idx)
            .or_else(|| self.active_index())
        else {
            return SessionCommand::Capture;
        };
        let ov = &self.overlays[idx];
        confirmed_capture_command(
            self.preferences,
            ov.selection,
            ov.window_target,
            if self.preferences.mode == CaptureMode::Area {
                ov.grid
            } else {
                (ov.surface_w, ov.surface_h)
            },
            ov.output_name.clone(),
        )
    }
}

impl OutputOverlay {
    /// Recompute which toolbar button is under the pointer.  Returns `true`
    /// when the hovered button changed so the caller can trigger a redraw.
    fn update_hover(
        &mut self,
        lx: f64,
        ly: f64,
        preferences: GraphicalPreferences,
        appearance: &Appearance,
        editing: Option<editor::Tools>,
    ) -> bool {
        let layout = self.toolbar_layout(preferences, appearance, editing);
        let hovered = render::button_at(&layout, lx, ly);
        if hovered != self.hovered_button {
            self.hovered_button = hovered;
            true
        } else {
            false
        }
    }

    /// The toolbar on this surface, in logical pixels: the editor's row while
    /// the editor is open, else the HUD's.
    fn toolbar_layout(
        &self,
        preferences: GraphicalPreferences,
        appearance: &Appearance,
        editing: Option<editor::Tools>,
    ) -> Vec<render::ToolButton> {
        self.docked_toolbar(preferences, appearance, editing).0
    }

    /// The toolbar moved out of the way of the area selection, and where it
    /// went.
    fn docked_toolbar(
        &self,
        preferences: GraphicalPreferences,
        appearance: &Appearance,
        editing: Option<editor::Tools>,
    ) -> (Vec<render::ToolButton>, render::Dock) {
        let (lw, lh) = (self.surface_w as usize, self.surface_h as usize);
        let row = if let Some(tools) = editing {
            render::editor_toolbar_layout(lw, lh, appearance, tools)
        } else {
            render::toolbar_layout(lw, lh, preferences, self.frame_cursor, appearance)
        };
        render::dock(
            row,
            lw,
            lh,
            self.logical_selection(preferences),
            self.toolbar_dock,
        )
    }

    /// The selection as drawn in Area mode, in logical surface pixels.
    fn logical_selection(&self, preferences: GraphicalPreferences) -> Option<(f32, f32, f32, f32)> {
        toolbar_avoid(
            preferences.mode,
            drawn_selection_rect(self.start, self.current, self.selection),
            self.grid,
            (self.surface_w, self.surface_h),
        )
    }

    /// Recompute which window the pointer is over (window mode).  The pointer is
    /// suppressed while over the toolbar so we never highlight a window behind
    /// it.  Returns `true` when the highlight changed.
    fn update_window_highlight(
        &mut self,
        lx: f64,
        ly: f64,
        window_rects: &[(i32, i32, u32, u32)],
    ) -> bool {
        let highlight = if self.hovered_button.is_some() {
            None
        } else {
            window_rect_at_point(window_rects, self.output_origin, (lx, ly))
        };
        if highlight != self.highlighted_window {
            self.highlighted_window = highlight;
            true
        } else {
            false
        }
    }

    /// Follow the selection grid to the frozen frame once it arrives, or to a
    /// new buffer size, rescaling what is already selected.
    fn sync_grid(&mut self) {
        let grid = selection_grid(
            self.pixels.as_ref().map(|p| (p.width, p.height)),
            (self.surface_w, self.surface_h),
            self.buffer_scale,
        );
        let old = self.grid;
        if grid == old {
            return;
        }
        self.grid = grid;
        if old.0 == 0 || old.1 == 0 {
            return;
        }
        let point = |p: Option<(f64, f64)>| p.map(|p| selection::map_point(p, old, grid));
        self.start = point(self.start);
        self.current = point(self.current);
        self.selection = self.selection.map(|r| selection::map_rect(r, old, grid));
        self.area_drag = match self.area_drag {
            Some(AreaDrag::Moving {
                original,
                pointer_start,
            }) => {
                let (x, y) = selection::map_point(
                    (f64::from(pointer_start.0), f64::from(pointer_start.1)),
                    old,
                    grid,
                );
                Some(AreaDrag::Moving {
                    original: selection::map_rect(original, old, grid),
                    pointer_start: (x.round() as i32, y.round() as i32),
                })
            }
            Some(AreaDrag::Resizing { original, handle }) => Some(AreaDrag::Resizing {
                original: selection::map_rect(original, old, grid),
                handle,
            }),
            drag => drag,
        };
    }

    /// A surface-local logical point on the selection grid.
    fn grid_point(&self, point: (f64, f64)) -> (f64, f64) {
        selection::map_point(point, (self.surface_w, self.surface_h), self.grid)
    }

    /// The selection as drawn, in buffer pixels.
    fn buffer_selection(&self) -> Option<SelectionRect> {
        let s = self.buffer_scale.max(1) as u32;
        let buffer = (self.surface_w * s, self.surface_h * s);
        drawn_selection_rect(self.start, self.current, self.selection)
            .map(|rect| selection::map_rect(rect, self.grid, buffer))
    }

    /// The resize handle of the selection under a logical `point`.  Handles
    /// are hit in logical pixels, so they are as easy to grab at any scale.
    fn handle_at(&self, rect: SelectionRect, point: (f64, f64)) -> Option<ResizeHandle> {
        let logical = selection::map_rect(rect, self.grid, (self.surface_w, self.surface_h));
        hit_resize_handle(logical, (point.0.round() as i32, point.1.round() as i32))
    }

    /// The size label by the drawn selection, in buffer pixels, drawn again
    /// only when its text or scale changed.
    fn label_sprite(&mut self, appearance: &Appearance, screen: (usize, usize)) -> Option<Sprite> {
        let rect = drawn_selection_rect(self.start, self.current, self.selection);
        let text = selection::label_text(self.typing.as_ref().map(SizeEntry::text), rect)?;
        let scale = self.buffer_scale.max(1) as usize;
        let hit = self
            .label_cache
            .as_ref()
            .is_some_and(|c| c.text == text && c.scale == scale);
        if !hit {
            let pixmap = selection::draw_label(&text, scale as f64, appearance);
            self.label_generation += 1;
            self.label_cache = Some(LabelCache {
                text,
                scale,
                pixmap,
                generation: self.label_generation,
            });
        }
        let cache = self.label_cache.as_ref()?;
        let size = (
            cache.pixmap.width() as usize,
            cache.pixmap.height() as usize,
        );
        let anchor = self.buffer_selection().unwrap_or_else(|| {
            let (lx, ly) = self.pointer.unwrap_or_default();
            let s = scale as f64;
            ((lx * s).max(0.0) as u32, (ly * s).max(0.0) as u32, 0, 0)
        });
        let (ox, oy) = selection::place_label(anchor, size, screen, scale as f64);
        Some(Sprite {
            ox,
            oy,
            width: size.0,
            height: size.1,
            generation: cache.generation,
        })
    }

    /// The crosshair guides this overlay draws now, if any.
    fn guides(
        &self,
        preferences: GraphicalPreferences,
        hud_active: bool,
        color: u32,
    ) -> Option<Guides> {
        output_guides(
            self.guide_point,
            self.output_origin,
            (self.surface_w, self.surface_h),
            self.buffer_scale,
            hud_active.then_some(preferences),
            color,
        )
    }

    /// What this overlay draws with the given session state.
    fn frame_key(
        &self,
        preferences: GraphicalPreferences,
        hud_active: bool,
        is_active: bool,
    ) -> FrameKey {
        let scale = self.buffer_scale.max(1);
        FrameKey {
            size: (self.surface_w, self.surface_h, scale),
            hud: hud_active.then_some(preferences),
            selection: self.buffer_selection(),
            typing: self.typing,
            window_highlight: self.highlighted_window,
            window_target: self.window_target,
            toolbar: (hud_active && is_active).then_some(self.hovered_button),
            loupe: self.loupe_label(preferences, hud_active),
            guides: self.guides(preferences, hud_active, 0).map(|g| (g.x, g.y)),
        }
        .visible()
    }

    /// What the loupe shows now, or `None` while it is hidden: toggled off,
    /// no frozen frame yet, no pointer here, outside area selection, or over
    /// the toolbar it would cover.
    fn loupe_label(
        &self,
        preferences: GraphicalPreferences,
        hud_active: bool,
    ) -> Option<loupe::Label> {
        if !self.show_loupe || (hud_active && preferences.mode != CaptureMode::Area) {
            return None;
        }
        let pixels = self.pixels.as_ref()?;
        let (lx, ly) = self.pointer?;
        if hud_active && let Some(c) = &self.toolbar_cache {
            let scale = self.buffer_scale.max(1) as f64;
            let (px, py) = (lx * scale, ly * scale);
            let (x0, y0) = (c.ox as f64, c.oy as f64);
            if px >= x0
                && py >= y0
                && px < x0 + c.pixmap.width() as f64
                && py < y0 + c.pixmap.height() as f64
            {
                return None;
            }
        }
        let surface = (self.surface_w, self.surface_h);
        let frame = (pixels.width, pixels.height);
        let at = frame_pixel((lx, ly), surface, frame)?;
        let selection = drawn_selection_rect(self.start, self.current, self.selection)
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .map(|rect| frame_size(rect, self.grid, frame));
        Some(loupe::Label {
            at,
            selection,
            copy_hint: hud_active,
        })
    }

    /// The color under the loupe's center, as `#rrggbb`.
    fn loupe_color(&self, preferences: GraphicalPreferences, hud_active: bool) -> Option<String> {
        let label = self.loupe_label(preferences, hud_active)?;
        let mut px = [0u32; 1];
        self.pixels
            .as_ref()?
            .read_row(label.at.1, label.at.0, &mut px)
            .ok()?;
        Some(loupe::hex(px[0]))
    }

    /// The loupe sprite for `label` near the pointer on a `screen`-sized
    /// buffer, drawing the loupe again only when what it shows changed.
    fn loupe_sprite(
        &mut self,
        label: loupe::Label,
        scale: usize,
        appearance: &Appearance,
        screen: (usize, usize),
    ) -> Option<Sprite> {
        let (lx, ly) = self.pointer?;
        let hit = self
            .loupe_cache
            .as_ref()
            .is_some_and(|c| c.label == label && c.scale == scale);
        if !hit {
            let pixels = self.pixels.as_ref()?;
            let (fw, fh) = (pixels.width as usize, pixels.height as usize);
            let sample = loupe::sample(fw, fh, label.at, |y, x0, out| {
                if pixels.read_row(y, x0, out).is_err() {
                    out.fill(0);
                }
            });
            let pixmap = loupe::draw_loupe(&sample, &label, scale as f64, appearance);
            self.loupe_generation += 1;
            self.loupe_cache = Some(LoupeCache {
                label,
                scale,
                pixmap,
                generation: self.loupe_generation,
            });
        }
        let cache = self.loupe_cache.as_ref()?;
        let size = (
            cache.pixmap.width() as usize,
            cache.pixmap.height() as usize,
        );
        let s = scale as f64;
        let pointer = ((lx * s).max(0.0) as usize, (ly * s).max(0.0) as usize);
        let (ox, oy) = loupe::place(pointer, size, screen, s);
        Some(Sprite {
            ox,
            oy,
            width: size.0,
            height: size.1,
            generation: cache.generation,
        })
    }

    /// Paint the current frame into a free buffer without showing it.  Returns
    /// the buffer's index and what it now shows.
    #[hotpath::measure(impl_type = "OutputOverlay")]
    fn paint(
        &mut self,
        shm: &Shm,
        preferences: GraphicalPreferences,
        appearance: &Appearance,
        hud_active: bool,
        is_active: bool,
        editing: Editing,
    ) -> Option<(usize, Scene)> {
        let scale = self.buffer_scale.max(1) as usize;
        let lw = self.surface_w as usize;
        let lh = self.surface_h as usize;
        if lw == 0 || lh == 0 {
            return None;
        }

        // Allocate the buffer at physical resolution (logical × scale) so the
        // compositor renders it crisply on HiDPI outputs.
        let pw = lw * scale;
        let ph = lh * scale;

        let needed = pool_size(pw, ph);
        if self.pool.len() < needed {
            match hotpath::measure_block!("SlotPool::new (draw)", SlotPool::new(needed, shm)) {
                Ok(p) => {
                    self.pool = p;
                    self.buffers.clear();
                }
                Err(_) => return None,
            }
        }

        let mut scene = if hud_active {
            self.hud_scene(lw, lh, scale, preferences, appearance, is_active, editing)
        } else {
            Scene {
                width: pw,
                height: ph,
                background: legacy_background(self.picking, &appearance.colors),
                selection: selection_outline(
                    None,
                    None,
                    self.buffer_selection(),
                    pw,
                    ph,
                    scale,
                    appearance.colors.selection_border,
                ),
                highlight: None,
                target: None,
                guides: None,
                label: None,
                toolbar: None,
                loupe: None,
                annotations: None,
            }
        };
        // The editor shows its shapes, not the size or the loupe.
        let editor = editing.editor;
        if editor.is_none() {
            if !self.picking && (!hud_active || preferences.mode == CaptureMode::Area) {
                scene.label = self.label_sprite(appearance, (pw, ph));
            }
            scene.loupe = self
                .loupe_label(preferences, hud_active)
                .and_then(|label| self.loupe_sprite(label, scale, appearance, (pw, ph)));
        }

        // Repaint a released buffer only where it differs from this frame.
        // Buffers persist across frames and remember what they show, so with
        // the compositor holding the previous one, the other is at most two
        // frames behind and catches up with thin strips, not a full refill.
        let slot = self.free_buffer(pw, ph)?;
        let frame = &mut self.buffers[slot];
        let canvas = frame.buffer.canvas(&mut self.pool)?;
        // Safety: canvas is aligned and sized as wl_shm buffer (4-byte pixels).
        let pixels: &mut [u32] =
            unsafe { std::slice::from_raw_parts_mut(canvas.as_mut_ptr() as *mut u32, pw * ph) };
        let toolbar = self
            .toolbar_cache
            .as_ref()
            .filter(|_| scene.toolbar.is_some())
            .map(|c| &c.pixmap);
        let label = self
            .label_cache
            .as_ref()
            .filter(|_| scene.label.is_some())
            .map(|c| &c.pixmap);
        let loupe = self
            .loupe_cache
            .as_ref()
            .filter(|_| scene.loupe.is_some())
            .map(|c| &c.pixmap);
        for rect in scene::damage_with(frame.scene.as_ref(), &scene, editor) {
            scene::paint(pixels, &scene, toolbar, label, loupe, editor, rect);
        }
        frame.scene = Some(scene);
        Some((slot, scene))
    }

    #[allow(clippy::too_many_arguments)]
    #[hotpath::measure(impl_type = "OutputOverlay")]
    fn draw(
        &mut self,
        qh: &QueueHandle<OverlayState>,
        shm: &Shm,
        gate: &mut OpenGate,
        frozen: Option<&FrozenGlobals>,
        preferences: GraphicalPreferences,
        appearance: &Appearance,
        hud_active: bool,
        is_active: bool,
        editing: Editing,
        perf: Option<&mut PerfState>,
    ) {
        let Some((slot, scene)) =
            self.paint(shm, preferences, appearance, hud_active, is_active, editing)
        else {
            return;
        };

        // Everything above overlapped the freeze capture; showing the frame
        // must wait for it, or the overlay could appear in the screenshot.
        let Some(captured) = gate.wait() else {
            return;
        };

        let surface = self.layer.wl_surface().clone();
        let surface = &surface;
        // The frozen frame's subsurface goes under the first frame shown; its
        // buffer follows once that frame is out (see `FrozenLayer::reveal`).
        if let (Some(globals), Some(name)) = (frozen, &self.output_name)
            && self.committed.is_none()
            && self.frozen.is_none()
            && let Some(frame) = gate.take_frozen(name)
        {
            // The loupe reads the frame this frame was painted without.
            self.pixels = frame.try_clone();
            self.sync_grid();
            if self.pixels.is_some() && self.pointer.is_some() {
                self.dirty = true;
            }
            self.frozen = FrozenLayer::show(
                globals,
                shm.wl_shm(),
                surface,
                frame,
                (self.surface_w, self.surface_h),
                qh,
            );
        }
        surface.set_buffer_scale(self.buffer_scale.max(1));
        // Damage only what changed since the last committed frame.  A frame
        // that looks the same is still committed (it may answer a frame
        // callback or a discarded open frame), damaged whole as before.
        let mut damage = scene::damage_with(self.committed.as_ref(), &scene, editing.editor);
        if damage.is_empty() {
            damage.push(scene.screen());
        }
        for rect in damage {
            surface.damage_buffer(
                rect.x0 as i32,
                rect.y0 as i32,
                (rect.x1 - rect.x0) as i32,
                (rect.y1 - rect.y0) as i32,
            );
        }
        self.committed = Some(scene);

        attach_after_capture(&self.buffers[slot].buffer, surface, captured);

        // Throttle redraws to the compositor's frame clock: always request a
        // callback for the next frame so motion-driven redraws (HUD hover,
        // window crosshair, area drag) coalesce into one repaint per frame.
        // Without this the HUD path — where `selecting` is never set — redrew
        // and committed on every pointer-motion event, flooding the Wayland
        // connection until the compositor dropped it (Broken pipe) and lagging
        // badly.  The frame handler only redraws when `dirty`, so requesting a
        // callback unconditionally is self-terminating once motion stops.
        self.layer
            .wl_surface()
            .frame(qh, self.layer.wl_surface().clone());
        self.frame_pending = true;

        if let Some(perf) = perf {
            let key = self.frame_key(preferences, hud_active, is_active);
            let changed = self.last_frame.replace(key) != Some(key);
            // Only the active output composites the HUD toolbar; the legacy
            // overlay has no toolbar, so any of its frames is content.
            let content = !hud_active || is_active;
            if let Some(sample) = perf.commit(changed, content) {
                match &perf.presentation {
                    Some(presentation) => {
                        presentation.feedback(self.layer.wl_surface(), qh, sample);
                    }
                    None => {
                        self.pending_sample = Some(match self.pending_sample.take() {
                            Some(older) => older.merge(sample),
                            None => sample,
                        });
                    }
                }
            }
        }

        self.layer.commit();
    }

    /// Index of a `pw`×`ph` buffer the compositor has released, creating one
    /// when every buffer is still in use.  A new buffer shows nothing yet, so
    /// its first frame is painted whole.
    fn free_buffer(&mut self, pw: usize, ph: usize) -> Option<usize> {
        self.buffers.retain(|b| b.size == (pw, ph));
        if let Some(idx) = self
            .buffers
            .iter()
            .position(|b| b.buffer.canvas(&mut self.pool).is_some())
        {
            return Some(idx);
        }
        if self.buffers.len() >= MAX_BUFFERS {
            // Dropping a buffer the compositor still holds destroys it once
            // released; its slot then returns to the pool.
            self.buffers.remove(0);
        }
        let (buffer, _) = self
            .pool
            .create_buffer(
                pw as i32,
                ph as i32,
                pw as i32 * 4,
                wl_shm::Format::Argb8888,
            )
            .ok()?;
        self.buffers.push(FrameBuffer {
            buffer,
            size: (pw, ph),
            scene: None,
        });
        Some(self.buffers.len() - 1)
    }

    /// Describe the HUD frame: the mode's canvas, then the toolbar on the
    /// active output, re-rasterizing the toolbar only when its inputs change.
    #[allow(clippy::too_many_arguments)]
    #[hotpath::measure(impl_type = "OutputOverlay")]
    fn hud_scene(
        &mut self,
        lw: usize,
        lh: usize,
        scale: usize,
        preferences: GraphicalPreferences,
        appearance: &Appearance,
        is_active: bool,
        editing: Editing,
    ) -> Scene {
        let pw = lw * scale;
        let ph = lh * scale;
        let colors = appearance.colors;
        let mut scene = Scene {
            width: pw,
            height: ph,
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
        if preferences.mode == CaptureMode::Area {
            scene.background = colors.overlay;
            scene.selection = selection_outline(
                None,
                None,
                self.buffer_selection(),
                pw,
                ph,
                scale,
                colors.selection_border,
            );
            if let (Some(editor), Some(rect)) = (editing.editor, self.buffer_selection()) {
                let (x, y, w, h) = rect;
                let (x, y) = (x as usize, y as usize);
                scene.annotations = Some(Annotations {
                    rect: Rect::new(x, y, x + w as usize, y + h as usize),
                    crop: editor.crop(),
                    revision: editor.revision(),
                });
            } else {
                scene.guides = self.guides(preferences, true, colors.selection_border);
            }
        } else if preferences.mode == CaptureMode::Window {
            if let Some(rect) = self.highlighted_window {
                scene.highlight = window_highlight_outline(
                    rect,
                    pw,
                    ph,
                    scale,
                    colors.highlight_fill,
                    colors.highlight_border,
                );
            } else if let Some(point) = self.window_target {
                scene.target = Some(window_target_crosshair(
                    (point.0 as usize * scale, point.1 as usize * scale),
                    scale,
                    colors.selection_border,
                ));
            }
        }

        // Only the active output (the monitor the pointer is on) composites the
        // macOS-style toolbar, so it follows the cursor across displays.
        if !is_active {
            return scene;
        }

        // Rasterizing the toolbar (SVG icons + anti-aliased text) is
        // comparatively expensive, so cache the rendered pixmap and only
        // rebuild when an input that affects the toolbar changes — never on
        // plain window-target / area-drag motion.  Layout is in logical
        // coordinates so it stays in sync with the pointer hit-test; the
        // renderer scales it to the physical buffer resolution.
        // Laying out is cheap next to rasterizing: it says where the toolbar
        // goes, which a selection moving under it changes.
        let (layout, dock) = self.docked_toolbar(preferences, appearance, editing.toolbar);
        self.toolbar_dock = dock;
        let cache_hit = self.toolbar_cache.as_ref().is_some_and(|c| {
            c.prefs == preferences
                && c.colors == colors
                && c.font_key == *appearance.font_key()
                && c.scale == scale
                && c.hovered == self.hovered_button
                && c.editing == editing.toolbar
                && c.lw == lw
                && c.lh == lh
                && c.dock == dock
        });
        if !cache_hit {
            self.toolbar_generation += 1;
            let generation = self.toolbar_generation;
            self.toolbar_cache = render::render_toolbar(
                &layout,
                preferences,
                appearance,
                scale,
                self.hovered_button,
            )
            .map(|(pixmap, ox, oy)| ToolbarCache {
                prefs: preferences,
                colors,
                font_key: appearance.font_key().clone(),
                scale,
                hovered: self.hovered_button,
                editing: editing.toolbar,
                lw,
                lh,
                dock,
                pixmap,
                ox,
                oy,
                generation,
            });
        }
        scene.toolbar = self.toolbar_cache.as_ref().map(|c| Sprite {
            ox: c.ox,
            oy: c.oy,
            width: c.pixmap.width() as usize,
            height: c.pixmap.height() as usize,
            generation: c.generation,
        });
        scene
    }
}

/// Attach an overlay buffer.  Requires the [`CaptureDone`] proof from the open
/// gate, so no overlay content can be committed before the freeze capture
/// has returned.
fn attach_after_capture(buffer: &Buffer, surface: &wl_surface::WlSurface, _: CaptureDone) {
    buffer.attach_to(surface).expect("buffer attach");
}

/// The globals that show a frozen frame under the HUD.
struct FrozenGlobals {
    subcompositor: SubcompositorState,
    /// Maps a frame's physical pixels onto the logical surface at any scale.
    viewporter: Option<WpViewporter>,
}

impl FrozenGlobals {
    fn bind(
        globals: &GlobalList,
        compositor: &CompositorState,
        qh: &QueueHandle<OverlayState>,
    ) -> Option<Self> {
        let subcompositor =
            SubcompositorState::bind(compositor.wl_compositor().clone(), globals, qh).ok()?;
        Some(Self {
            subcompositor,
            viewporter: globals.bind(qh, 1..=1, ()).ok(),
        })
    }
}

/// How a frozen frame covers its overlay surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrozenFit {
    /// Scaled by a viewport to this logical size.
    Viewport(i32, i32),
    /// Shown at this integer buffer scale.
    Scale(i32),
}

/// How a `frame` of physical pixels covers a `surface` of logical size, or
/// `None` when it cannot cover it exactly (a rotated output, or a fractional
/// scale without a viewporter): that overlay then tints the live screen.
fn frozen_fit(frame: (u32, u32), surface: (u32, u32), viewporter: bool) -> Option<FrozenFit> {
    let (fw, fh) = (u64::from(frame.0), u64::from(frame.1));
    let (sw, sh) = (u64::from(surface.0), u64::from(surface.1));
    if fw == 0 || fh == 0 || sw == 0 || sh == 0 {
        return None;
    }
    // Whole scales first: no resampling, and no viewport to set.
    if fw % sw == 0 && fh % sh == 0 && fw / sw == fh / sh {
        return i32::try_from(fw / sw).ok().map(FrozenFit::Scale);
    }
    // Same shape, to within rounding of the logical size.
    let (a, b) = (fw * sh, fh * sw);
    if viewporter && a.abs_diff(b) * 100 <= a.max(b) {
        return Some(FrozenFit::Viewport(surface.0 as i32, surface.1 as i32));
    }
    None
}

/// The frozen frame of one output, shown on a subsurface under its overlay.
/// The compositor reads the capture's own memory: nothing is copied.
struct FrozenLayer {
    /// Whether the frame is attached yet.
    shown: bool,
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    viewport: Option<WpViewport>,
    buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
}

/// User data of the frozen frame's pool and buffer.
struct FrozenData;

impl FrozenLayer {
    /// Place a subsurface for `frame` under `parent`, taking effect with the
    /// parent's next commit.  `None` when the frame does not fit the surface.
    fn show(
        globals: &FrozenGlobals,
        shm: &wl_shm::WlShm,
        parent: &wl_surface::WlSurface,
        frame: FrozenFrame,
        surface_size: (u32, u32),
        qh: &QueueHandle<OverlayState>,
    ) -> Option<Self> {
        use std::os::fd::AsFd;

        let fit = frozen_fit(
            (frame.width, frame.height),
            surface_size,
            globals.viewporter.is_some(),
        )?;
        let len = i32::try_from(frame.byte_len()).ok()?;
        let pool = shm.create_pool(frame.memory.as_fd(), len, qh, FrozenData);
        let buffer = pool.create_buffer(
            0,
            frame.width as i32,
            frame.height as i32,
            frame.stride as i32,
            frame.format,
            qh,
            FrozenData,
        );
        let (subsurface, surface) = globals.subcompositor.create_subsurface(parent.clone(), qh);
        subsurface.place_below(parent);
        let viewport = match fit {
            FrozenFit::Viewport(width, height) => {
                let viewporter = globals.viewporter.as_ref()?;
                let viewport = viewporter.get_viewport(&surface, qh, ());
                viewport.set_destination(width, height);
                Some(viewport)
            }
            FrozenFit::Scale(scale) => {
                surface.set_buffer_scale(scale);
                None
            }
        };
        subsurface.set_desync();
        surface.commit();
        Some(Self {
            shown: false,
            surface,
            subsurface,
            viewport,
            buffer,
            pool,
        })
    }

    /// Show the frame, once the overlay's first frame is out.  Shown with that
    /// frame instead, the compositor's import of the extra buffer cost the
    /// first present a refresh about half the time; for that one refresh the
    /// overlay tints the live screen, as it did before.  The subsurface is
    /// desynchronized, so this needs no commit of the overlay.
    fn reveal(&mut self) {
        if !self.shown {
            self.shown = true;
            self.surface.attach(Some(&self.buffer), 0, 0);
            self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            self.surface.commit();
        }
    }

    fn destroy(&self) {
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        self.subsurface.destroy();
        self.surface.destroy();
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// What one overlay frame shows, for the `CRABTURE_PERF` probe: only a frame
/// whose key differs from the last committed one answers a pending input.
/// Build it from the raw overlay state, then call [`FrameKey::visible`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FrameKey {
    /// Logical surface size and buffer scale.
    size: (u32, u32, i32),
    /// HUD preferences; `None` for the legacy `--select` overlay.
    hud: Option<GraphicalPreferences>,
    /// The selection rectangle as drawn, in physical pixels.
    selection: Option<SelectionRect>,
    /// The size being typed into the label.
    typing: Option<SizeEntry>,
    window_highlight: Option<(i32, i32, u32, u32)>,
    window_target: Option<(u32, u32)>,
    /// `Some(hovered button)` when this output composites the toolbar.
    toolbar: Option<Option<usize>>,
    /// What the loupe shows, already `None` where it is hidden.
    loupe: Option<loupe::Label>,
    /// Where the crosshair guides cross, physical; `None` where they are off.
    guides: Option<(Option<usize>, Option<usize>)>,
}

impl FrameKey {
    /// Drop every field this frame does not draw, so two keys compare equal
    /// exactly when their frames look the same.
    fn visible(self) -> Self {
        let mode = self.hud.map(|prefs| prefs.mode);
        let draws_selection = matches!(mode, None | Some(CaptureMode::Area));
        let window_mode = mode == Some(CaptureMode::Window);
        let window_highlight = self.window_highlight.filter(|_| window_mode);
        Self {
            selection: self
                .selection
                .filter(|&(_, _, w, h)| draws_selection && w > 0 && h > 0),
            typing: self.typing.filter(|_| draws_selection),
            window_highlight,
            // The crosshair is drawn only when no window is highlighted.
            window_target: self
                .window_target
                .filter(|_| window_mode && window_highlight.is_none()),
            toolbar: self.toolbar.filter(|_| self.hud.is_some()),
            ..self
        }
    }
}

/// The guides an output draws for a pointer at global logical `point`: only
/// in the HUD's area mode with the guides preference on.  `origin` and `size`
/// are the output's logical position and surface size.
pub(crate) fn output_guides(
    point: Option<(f64, f64)>,
    origin: (i32, i32),
    size: (u32, u32),
    scale: i32,
    preferences: Option<GraphicalPreferences>,
    color: u32,
) -> Option<Guides> {
    let preferences = preferences?;
    if !preferences.guides || preferences.mode != CaptureMode::Area {
        return None;
    }
    let (x, y) = point?;
    let scale = scale.max(1);
    Guides::through(
        (x - f64::from(origin.0), y - f64::from(origin.1)),
        (f64::from(size.0), f64::from(size.1)),
        f64::from(scale),
        scale as usize,
        color,
    )
}

/// How far from a shape's stroke a press still grabs it, in logical pixels.
const GRAB_TOLERANCE: f64 = 8.0;

/// The editor's grab tolerance in grid pixels, for a `grid_w`-wide grid on a
/// `surface_w`-wide surface: as easy to grab at any scale.
fn editor_tolerance(grid_w: u32, surface_w: u32) -> i32 {
    if surface_w == 0 {
        return GRAB_TOLERANCE as i32;
    }
    (GRAB_TOLERANCE * f64::from(grid_w) / f64::from(surface_w)).round() as i32
}

/// A point on the selection grid in the crop pixels of the `selection` the
/// editor is open on.
fn crop_point(point: (f64, f64), selection: SelectionRect) -> (i32, i32) {
    (
        point.0.round() as i32 - selection.0 as i32,
        point.1.round() as i32 - selection.1 as i32,
    )
}

/// The crop size the editor opens on: a confirmed area, not being dragged.
fn editor_crop(selection: Option<SelectionRect>, selecting: bool) -> Option<(u32, u32)> {
    let (_, _, w, h) = selection.filter(|r| !selecting && r.2 > 0 && r.3 > 0)?;
    Some((w, h))
}

/// The selection rectangle `draw_selection` paints: the in-progress drag when
/// there is one, else the committed selection.  All inputs are physical.
pub(crate) fn drawn_selection_rect(
    start: Option<(f64, f64)>,
    current: Option<(f64, f64)>,
    selection: Option<SelectionRect>,
) -> Option<SelectionRect> {
    if let (Some(start), Some(cur)) = (start, current) {
        Some(selection_rect_from_drag(start, cur))
    } else {
        selection
    }
}

/// What the toolbar keeps clear of: in Area mode, the drawn selection on the
/// selection `grid`, as logical `(x, y, w, h)` on a `surface`-sized output.
fn toolbar_avoid(
    mode: CaptureMode,
    drawn: Option<SelectionRect>,
    grid: (u32, u32),
    surface: (u32, u32),
) -> Option<(f32, f32, f32, f32)> {
    if mode != CaptureMode::Area {
        return None;
    }
    let (x, y, w, h) = selection::map_rect(drawn?, grid, surface);
    Some((x as f32, y as f32, w as f32, h as f32))
}

/// The frame pixel under a logical `pointer` on a `surface`-sized output
/// whose frozen frame is `frame` pixels; `None` while either is empty.
fn frame_pixel(
    pointer: (f64, f64),
    surface: (u32, u32),
    frame: (u32, u32),
) -> Option<(usize, usize)> {
    let (lw, lh) = surface;
    let (fw, fh) = frame;
    if lw == 0 || lh == 0 || fw == 0 || fh == 0 {
        return None;
    }
    let axis = |p: f64, l: u32, f: u32| {
        ((p.max(0.0) * f as f64 / l as f64).floor() as usize).min(f as usize - 1)
    };
    Some((axis(pointer.0, lw, fw), axis(pointer.1, lh, fh)))
}

/// The grid an output's selection lives on, in physical pixels: its frozen
/// frame, which is what the capture crops, else its buffer.
fn selection_grid(frame: Option<(u32, u32)>, surface: (u32, u32), scale: i32) -> (u32, u32) {
    match frame {
        Some((w, h)) if w > 0 && h > 0 => (w, h),
        _ => {
            let s = scale.max(1) as u32;
            (surface.0 * s, surface.1 * s)
        }
    }
}

/// A logical selection's size in frame pixels (see [`frame_pixel`]).
fn frame_size(rect: SelectionRect, surface: (u32, u32), frame: (u32, u32)) -> (usize, usize) {
    let (_, _, w, h) = rect;
    let axis = |len: u32, l: u32, f: u32| {
        if l == 0 {
            0
        } else {
            (len as f64 * f as f64 / l as f64).round() as usize
        }
    };
    (axis(w, surface.0, frame.0), axis(h, surface.1, frame.1))
}

/// The area selection as drawn into a `w`×`h` buffer: a cleared interior with
/// a 1 logical px border.  All inputs are physical.
pub(crate) fn selection_outline(
    start: Option<(f64, f64)>,
    current: Option<(f64, f64)>,
    selection: Option<SelectionRect>,
    w: usize,
    h: usize,
    scale: usize,
    border: u32,
) -> Option<Outline> {
    let (x, y, width, height) = drawn_selection_rect(start, current, selection)?;
    let rect = Rect::new(
        (x as usize).min(w.saturating_sub(1)),
        (y as usize).min(h.saturating_sub(1)),
        (x as usize + width as usize).min(w),
        (y as usize + height as usize).min(h),
    );
    (!rect.is_empty()).then_some(Outline {
        rect,
        fill: CLEAR_PIXEL,
        border,
        thickness: scale.max(1),
    })
}

/// The hovered window's tint and border.  `rect` is in surface-local logical
/// coordinates (its origin may be negative if the window extends off the
/// output's top/left); it is scaled to physical pixels and clamped to the
/// `w`×`h` buffer.
pub(crate) fn window_highlight_outline(
    rect: (i32, i32, u32, u32),
    w: usize,
    h: usize,
    scale: usize,
    fill: u32,
    border: u32,
) -> Option<Outline> {
    let s = scale as i32;
    let clamp = |v: i32, max: usize| v.clamp(0, max as i32) as usize;
    let rect = Rect::new(
        clamp(rect.0 * s, w),
        clamp(rect.1 * s, h),
        clamp((rect.0 + rect.2 as i32) * s, w),
        clamp((rect.1 + rect.3 as i32) * s, h),
    );
    (!rect.is_empty()).then_some(Outline {
        rect,
        fill,
        border,
        thickness: scale.max(1) * 2,
    })
}

/// The window-mode crosshair at a physical `point`.
pub(crate) fn window_target_crosshair(
    point: (usize, usize),
    scale: usize,
    color: u32,
) -> Crosshair {
    Crosshair {
        x: point.0,
        y: point.1,
        radius: 18 * scale,
        thickness: scale.max(1),
        color,
    }
}

/// Find the window under a surface-local logical `point` and return it in
/// surface-local logical coordinates.  `window_rects` are global logical rects
/// in capture-selection order; `origin` is the overlay output's logical
/// position.  Mirrors the capture's "first window containing the point" rule so
/// the highlight matches what will be captured.
pub(crate) fn window_rect_at_point(
    window_rects: &[(i32, i32, u32, u32)],
    origin: (i32, i32),
    point: (f64, f64),
) -> Option<(i32, i32, u32, u32)> {
    let gx = origin.0 + point.0.round() as i32;
    let gy = origin.1 + point.1.round() as i32;
    window_rects
        .iter()
        .copied()
        .find(|(x, y, w, h)| {
            *w > 0 && *h > 0 && gx >= *x && gy >= *y && gx < x + *w as i32 && gy < y + *h as i32
        })
        .map(|(x, y, w, h)| (x - origin.0, y - origin.1, w, h))
}

// ---------------------------------------------------------------------------
// Handler impls
// ---------------------------------------------------------------------------

impl CompositorHandler for OverlayState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let scale = new_factor.max(1);
        if let Some(idx) = self.index_for_surface(surface)
            && scale != self.overlays[idx].buffer_scale
        {
            self.overlays[idx].buffer_scale = scale;
            self.overlays[idx].sync_grid();
            // Reallocate the buffer at the new physical resolution and redraw.
            self.redraw(idx, qh);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if let Some(idx) = self.index_for_surface(surface) {
            self.overlays[idx].frame_pending = false;
            if let Some(frozen) = &mut self.overlays[idx].frozen {
                frozen.reveal();
            }
            if let Some(sample) = self.overlays[idx].pending_sample.take() {
                self.perf_presented(sample);
            }
            if self.overlays[idx].dirty {
                self.overlays[idx].dirty = false;
                self.redraw(idx, qh);
            }
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        // Refine the overlay's output identity/geometry from the output it
        // actually landed on, and seed the buffer scale from the reported scale
        // factor as a first-frame fallback (a later `scale_factor_changed`
        // event will correct it if it differs).
        let Some(idx) = self.index_for_surface(surface) else {
            return;
        };
        if let Some(info) = self.output_state.info(output) {
            self.overlays[idx].output_name = info.name;
            // Translate window rects (global logical) into this output's local
            // space when highlighting the hovered window.
            self.overlays[idx].output_origin = info.logical_position.unwrap_or((0, 0));
            let scale = info.scale_factor.max(1);
            if scale != self.overlays[idx].buffer_scale {
                self.overlays[idx].buffer_scale = scale;
                self.overlays[idx].sync_grid();
                self.redraw(idx, qh);
            }
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for OverlayState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for OverlayState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.cancelled = true;
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(idx) = self.index_for_layer(layer) else {
            return;
        };

        let first = {
            let shm = &self.shm;
            let ov = &mut self.overlays[idx];
            if configure.new_size.0 > 0 {
                ov.surface_w = configure.new_size.0;
            }
            if configure.new_size.1 > 0 {
                ov.surface_h = configure.new_size.1;
            }
            ov.sync_grid();

            // Allocate pool now that we know the surface size.  Size it for the
            // physical-resolution buffer (logical × scale, squared).
            let scale = ov.buffer_scale.max(1) as usize;
            let needed = pool_size(ov.surface_w as usize * scale, ov.surface_h as usize * scale);
            if ov.pool.len() < needed
                && let Ok(p) =
                    hotpath::measure_block!("SlotPool::new (configure)", SlotPool::new(needed, shm))
            {
                ov.pool = p;
                ov.buffers.clear();
            }

            ov.first_configure
        };

        if first && !self.opening {
            self.overlays[idx].first_configure = false;
            self.redraw(idx, qh);
        }
    }
}

impl SeatHandler for OverlayState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            let keyboard = self
                .seat_state
                .get_keyboard(qh, &seat, None)
                .expect("failed to get keyboard");
            self.keyboard = Some(keyboard);
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let pointer = self
                .seat_state
                .get_pointer(qh, &seat)
                .expect("failed to get pointer");
            // Create a cursor shape device so we can set a crosshair cursor.
            if let Some(ref mgr) = self.cursor_shape_manager {
                self.cursor_shape_device = Some(mgr.get_shape_device(&pointer, qh));
            }
            self.pointer = Some(pointer);
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kb) = self.keyboard.take()
        {
            kb.release();
        }
        if capability == Capability::Pointer
            && let Some(ptr) = self.pointer.take()
        {
            ptr.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for OverlayState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _keysyms: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if self.picking {
            // `m` cannot hide the loupe: it is all there is to pick with.
            match loupe::pick_key(event.keysym) {
                Some(loupe::PickKey::Pick) => self.pick_color(),
                Some(loupe::PickKey::Cancel) => {
                    self.cancelled = true;
                    self.exit = true;
                }
                None => {}
            }
            return;
        }
        if self.hud_active && self.editor.is_some() {
            self.editor_key(event.keysym, qh);
            return;
        }
        if matches!(event.keysym, Keysym::m | Keysym::M) {
            if self.hud_active {
                self.perf_input(InputKind::Key);
            }
            let show = !self.overlays.iter().all(|ov| ov.show_loupe);
            for ov in &mut self.overlays {
                ov.show_loupe = show;
            }
            self.redraw_all(qh);
            return;
        }
        if !self.hud_active {
            if event.keysym == Keysym::Escape {
                self.cancelled = true;
                self.exit = true;
            }
            return;
        }
        if self.selection_key(event.keysym) {
            self.redraw_all(qh);
            return;
        }

        match event.keysym {
            Keysym::Escape => {
                self.cancelled = true;
                self.exit = true;
            }
            Keysym::Return => {
                self.hud_result = Some(self.capture_or_error_command());
                self.exit = true;
            }
            Keysym::r | Keysym::R if self.preferences.mode == CaptureMode::Area => {
                if self.restore_last_region() {
                    self.perf_input(InputKind::Key);
                    self.redraw_all(qh);
                }
            }
            Keysym::e | Keysym::E if self.preferences.mode == CaptureMode::Area => {
                self.perf_input(InputKind::Key);
                self.apply_hud_command(SessionCommand::Annotate, qh);
            }
            Keysym::x | Keysym::X => {
                let preferences = self.preferences;
                if let Some(color) = self
                    .active_index()
                    .and_then(|idx| self.overlays[idx].loupe_color(preferences, true))
                {
                    self.hud_result = Some(SessionCommand::CopyColor(color));
                    self.exit = true;
                }
            }
            Keysym::space if self.preferences.mode == CaptureMode::Area => {
                self.perf_input(InputKind::Key);
                self.preferences.mode = CaptureMode::Window;
                self.size_entry.clear();
                for ov in &mut self.overlays {
                    ov.typing = None;
                    ov.selection = None;
                    ov.start = None;
                    ov.current = None;
                    ov.area_drag = None;
                }
                self.redraw_all(qh);
            }
            _ => {
                if let Some(command) = shortcut_session_command(
                    event.keysym,
                    self.active_output_name(),
                    self.preferences,
                ) {
                    self.perf_input(InputKind::Key);
                    self.apply_hud_command(command, qh);
                }
            }
        }
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        // Keys repeat while a text is typed; otherwise only the arrows
        // repeat: they nudge the selection.
        if !self.hud_active {
            return;
        }
        if self.editor.as_ref().is_some_and(|(_, e)| e.is_typing()) {
            self.editor_key(event.keysym, qh);
        } else if selection::is_arrow(event.keysym) && self.selection_key(event.keysym) {
            self.redraw_all(qh);
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
        self.modifiers = KeyModifiers {
            shift: modifiers.shift,
            alt: modifiers.alt,
            ctrl: modifiers.ctrl,
        };
        // Shift squares or snaps the shape being drawn.
        if let Some((idx, editor)) = &mut self.editor {
            let revision = editor.revision();
            editor.set_constrain(modifiers.shift);
            if editor.revision() != revision {
                let idx = *idx;
                self.redraw(idx, qh);
            }
        }
    }
}

impl PointerHandler for OverlayState {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        // Deferred (frame-throttled) redraw targets.  Motion on one surface
        // can move the guides on every other one.
        let mut pending_redraw = vec![false; self.overlays.len()];

        for event in events {
            // Route each event to the overlay owning the surface it occurred on.
            let Some(idx) = self.index_for_surface(&event.surface) else {
                continue;
            };

            let lx = event.position.0;
            let ly = event.position.1;

            // Probe: a motion counts as an input only when it changes what
            // its overlay draws, judged by comparing frame keys around it.
            let motion_before = (self.perf.is_some()
                && matches!(event.kind, PointerEventKind::Motion { .. }))
            .then(|| (self.frame_key(idx), self.overlays[idx].selecting));

            // The loupe follows the pointer: redraw when what it shows moves.
            let loupe_before = self.overlays[idx].loupe_label(self.preferences, self.hud_active);
            if matches!(
                event.kind,
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. }
            ) {
                self.overlays[idx].pointer = Some((lx, ly));
                // The guides cross every output: move them on all of them.
                let origin = self.overlays[idx].output_origin;
                let global = (lx + f64::from(origin.0), ly + f64::from(origin.1));
                let (preferences, hud_active) = (self.preferences, self.hud_active);
                for (other, ov) in self.overlays.iter_mut().enumerate() {
                    let before = ov.guides(preferences, hud_active, 0);
                    ov.guide_point = Some(global);
                    if ov.guides(preferences, hud_active, 0) != before {
                        pending_redraw[other] = true;
                    }
                }
                // Where the eyedropper picks.
                if let Some(point) = self.editor_point(idx, (lx, ly))
                    && let Some((_, editor)) = &mut self.editor
                {
                    editor.hover(point);
                }
            }

            match event.kind {
                PointerEventKind::Leave { .. } => {
                    self.overlays[idx].pointer = None;
                    if loupe_before.is_some() {
                        self.redraw(idx, qh);
                    }
                }
                PointerEventKind::Enter { serial } => {
                    // Set crosshair cursor when entering the overlay surface.
                    if let Some(ref device) = self.cursor_shape_device {
                        device.set_shape(serial, Shape::Crosshair);
                    }
                    // The toolbar lives on the monitor the pointer is over, so
                    // make this surface active and repaint the old + new homes
                    // so the toolbar relocates to the cursor's display.
                    let prev = self.active_index();
                    if prev != Some(idx) {
                        self.active_surface = Some(event.surface.clone());
                        if let Some(p) = prev {
                            self.redraw(p, qh);
                        }
                        self.redraw(idx, qh);
                    }
                }
                PointerEventKind::Press { button, .. } => {
                    if self.hud_active {
                        let mode = self.preferences.mode;
                        if button == 0x110 {
                            let layout = self.overlays[idx].toolbar_layout(
                                self.preferences,
                                &self.appearance,
                                self.editor.as_ref().map(|(_, e)| e.tools()),
                            );
                            if let Some(command) = render::command_at(&layout, lx, ly) {
                                if matches!(
                                    command,
                                    SessionCommand::Edit(editor::EditCommand::Strength(_))
                                ) {
                                    self.sliding = Some(idx);
                                }
                                self.perf_input(InputKind::HudPress);
                                self.apply_hud_command(command, qh);
                                return;
                            }
                            if self.editor.is_some() {
                                // The editor draws on its own output only.
                                if let Some(point) = self.editor_point(idx, (lx, ly))
                                    && let Some((editing, editor)) = &mut self.editor
                                    && *editing == idx
                                {
                                    editor.press(point);
                                    self.perf_input(InputKind::HudPress);
                                    self.redraw(idx, qh);
                                }
                                return;
                            }
                            if mode == CaptureMode::Area {
                                {
                                    let ov = &mut self.overlays[idx];
                                    let (gx, gy) = ov.grid_point((lx, ly));
                                    let point = (gx.round() as i32, gy.round() as i32);
                                    ov.area_drag = if let Some(rect) = ov.selection {
                                        if let Some(handle) = ov.handle_at(rect, (lx, ly)) {
                                            Some(AreaDrag::Resizing {
                                                original: rect,
                                                handle,
                                            })
                                        } else if point_in_rect(rect, point) {
                                            Some(AreaDrag::Moving {
                                                original: rect,
                                                pointer_start: point,
                                            })
                                        } else {
                                            ov.selection = None;
                                            ov.start = Some((gx, gy));
                                            ov.current = Some((gx, gy));
                                            Some(AreaDrag::Drawing)
                                        }
                                    } else {
                                        ov.start = Some((gx, gy));
                                        ov.current = Some((gx, gy));
                                        Some(AreaDrag::Drawing)
                                    };
                                    ov.selecting = true;
                                }
                                self.redraw(idx, qh);
                            } else if mode == CaptureMode::Window {
                                let point = (lx.round() as u32, ly.round() as u32);
                                let surface_size =
                                    (self.overlays[idx].surface_w, self.overlays[idx].surface_h);
                                let output_name = self.overlays[idx].output_name.clone();
                                self.overlays[idx].window_target = Some(point);
                                self.hud_result = Some(capture_window_command(
                                    point,
                                    surface_size,
                                    output_name,
                                    window_click_preferences(self.preferences, self.modifiers.ctrl),
                                ));
                                self.exit = true;
                            }
                        }
                        if button == 0x111 {
                            self.cancelled = true;
                            self.exit = true;
                        }
                        return;
                    }

                    if self.picking {
                        if button == 0x110 {
                            self.active_surface = Some(event.surface.clone());
                            self.pick_color();
                        } else if button == 0x111 {
                            self.cancelled = true;
                            self.exit = true;
                        }
                        return;
                    }
                    if button == 0x110 {
                        self.active_surface = Some(event.surface.clone());
                        let ov = &mut self.overlays[idx];
                        let point = ov.grid_point((lx, ly));
                        ov.start = Some(point);
                        ov.current = Some(point);
                        ov.area_drag = Some(AreaDrag::Drawing);
                        ov.selecting = true;
                        pending_redraw[idx] = true;
                    }
                    if button == 0x111 {
                        self.cancelled = true;
                        self.exit = true;
                        return;
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if button == 0x110 && self.sliding.take().is_some() {
                        continue;
                    }
                    if button == 0x110 && self.editor.as_ref().is_some_and(|(_, e)| e.is_dragging())
                    {
                        let point = self.editor_point(idx, (lx, ly));
                        if let Some((editing, editor)) = &mut self.editor {
                            match point {
                                Some(point) => editor.release(point),
                                None => editor.cancel_drag(),
                            }
                            pending_redraw[*editing] = true;
                        }
                        continue;
                    }
                    if button == 0x110 && self.overlays[idx].selecting {
                        let drew = matches!(self.overlays[idx].area_drag, Some(AreaDrag::Drawing));
                        {
                            let ov = &mut self.overlays[idx];
                            if drew && let (Some((sx, sy)), Some((cx, cy))) = (ov.start, ov.current)
                            {
                                let rect = clamp_selection_rect(
                                    selection_rect_from_drag((sx, sy), (cx, cy)),
                                    ov.grid,
                                );
                                ov.selection = Some(rect);
                                ov.start = None;
                                ov.current = None;
                            }
                            ov.selecting = false;
                            ov.area_drag = None;
                        }
                        if !self.hud_active {
                            // Legacy `--select`: return the completed selection
                            // along with this output's size and identity.
                            let ov = &self.overlays[idx];
                            let result = (ov.selection, ov.grid, ov.output_name.clone());
                            self.selection_result = Some(result);
                            self.exit = true;
                        } else if let Some(command) =
                            drew.then(|| self.quick_command(idx)).flatten()
                        {
                            crate::perf::mark_release(std::time::Instant::now());
                            self.hud_result = Some(command);
                            self.exit = true;
                        } else {
                            self.redraw(idx, qh);
                        }
                        return;
                    }
                }
                PointerEventKind::Motion { .. } if self.sliding.is_some() => {
                    // The press grabbed the pointer: it stays on this output.
                    if self.sliding == Some(idx) {
                        let layout = self.overlays[idx].toolbar_layout(
                            self.preferences,
                            &self.appearance,
                            self.editor.as_ref().map(|(_, e)| e.tools()),
                        );
                        if let Some(command) = render::slider_command(&layout, lx) {
                            self.apply_hud_command(command, qh);
                        }
                    }
                }
                PointerEventKind::Motion { .. }
                    if self.editor.as_ref().is_some_and(|(_, e)| e.is_dragging()) =>
                {
                    if let Some(point) = self.editor_point(idx, (lx, ly))
                        && let Some((editing, editor)) = &mut self.editor
                    {
                        let before = editor.revision();
                        editor.motion(point);
                        if editor.revision() != before {
                            pending_redraw[*editing] = true;
                        }
                    }
                }
                PointerEventKind::Motion { .. } if self.overlays[idx].selecting => {
                    let ratio = self
                        .modifiers
                        .shift
                        .then(|| selection::locked_ratio(self.last_region.as_ref()));
                    let ov = &mut self.overlays[idx];
                    let surface_size = ov.grid;
                    let (lx, ly) = ov.grid_point((lx, ly));
                    match ov.area_drag {
                        Some(AreaDrag::Drawing) => {
                            ov.current = Some(match (ratio, ov.start) {
                                (Some(ratio), Some(start)) => {
                                    selection::lock_aspect(start, (lx, ly), ratio, surface_size)
                                }
                                _ => (lx, ly),
                            });
                        }
                        Some(AreaDrag::Moving {
                            original,
                            pointer_start,
                        }) => {
                            ov.selection = Some(move_selection_rect(
                                original,
                                (
                                    lx.round() as i32 - pointer_start.0,
                                    ly.round() as i32 - pointer_start.1,
                                ),
                                surface_size,
                            ));
                        }
                        Some(AreaDrag::Resizing { original, handle }) => {
                            ov.selection = Some(resize_selection_rect(
                                original,
                                handle,
                                (lx.round() as i32, ly.round() as i32),
                                surface_size,
                            ));
                        }
                        None => {}
                    }
                    pending_redraw[idx] = true;
                }
                PointerEventKind::Axis { vertical, .. } if self.editor.is_some() => {
                    // The wheel sets the editor's stroke width.
                    let steps = wheel_steps(&mut self.wheel, vertical);
                    let command = if steps > 0 {
                        editor::EditCommand::Wider
                    } else {
                        editor::EditCommand::Narrower
                    };
                    let mut changed = false;
                    if let Some((_, editor)) = &mut self.editor {
                        for _ in 0..steps.unsigned_abs() {
                            changed |= editor.apply(command);
                        }
                    }
                    if changed {
                        // The width chip is on the toolbar's output.
                        pending_redraw.fill(true);
                    }
                }
                PointerEventKind::Motion { .. } if self.hud_active => {
                    let preferences = self.preferences;
                    let mut changed = false;
                    let editing = self.editor.as_ref().map(|(_, e)| e.tools());
                    if self.overlays[idx].update_hover(
                        lx,
                        ly,
                        preferences,
                        &self.appearance,
                        editing,
                    ) {
                        changed = true;
                    }
                    if preferences.mode == CaptureMode::Window {
                        let window_rects = &self.window_rects;
                        let ov = &mut self.overlays[idx];
                        ov.window_target = Some((lx.round() as u32, ly.round() as u32));
                        ov.update_window_highlight(lx, ly, window_rects);
                        changed = true;
                    }
                    if changed {
                        pending_redraw[idx] = true;
                    }
                }
                _ => {}
            }

            if matches!(event.kind, PointerEventKind::Motion { .. })
                && self.overlays[idx].loupe_label(self.preferences, self.hud_active) != loupe_before
            {
                pending_redraw[idx] = true;
            }

            if let Some((before, selecting)) = motion_before {
                let after = self.frame_key(idx);
                if after != before {
                    let kind = if selecting && self.hud_active {
                        InputKind::AreaDrag
                    } else if selecting {
                        InputKind::SelectDrag
                    } else if after.toolbar != before.toolbar {
                        InputKind::HudHover
                    } else if after.loupe != before.loupe {
                        InputKind::LoupeMotion
                    } else if after.guides != before.guides {
                        InputKind::GuideMotion
                    } else {
                        InputKind::WindowHighlight
                    };
                    self.perf_input(kind);
                }
            }
        }

        for idx in (0..self.overlays.len()).filter(|&idx| pending_redraw[idx]) {
            self.overlays[idx].dirty = true;
            if !self.overlays[idx].frame_pending {
                self.overlays[idx].dirty = false;
                self.redraw(idx, qh);
            }
        }
    }
}

impl Dispatch<WpPresentation, ()> for OverlayState {
    fn event(
        _: &mut Self,
        _: &WpPresentation,
        _: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpPresentationFeedback, FrameSample> for OverlayState {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        sample: &FrameSample,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Stamped on arrival: the event's own timestamp is in the
        // compositor's clock, which `Instant` cannot be built from.
        match event {
            wp_presentation_feedback::Event::Presented { .. } => state.perf_presented(*sample),
            wp_presentation_feedback::Event::Discarded => state.perf_discarded(*sample, qh),
            _ => {}
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, FrozenData> for OverlayState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &FrozenData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, FrozenData> for OverlayState {
    // The frozen frame stays attached until teardown: its release is moot.
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &FrozenData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for OverlayState {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for OverlayState {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: wp_viewport::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl ShmHandler for OverlayState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

// ---------------------------------------------------------------------------
// Delegate macros
// ---------------------------------------------------------------------------

delegate_compositor!(OverlayState);
delegate_output!(OverlayState);
delegate_shm!(OverlayState);
delegate_subcompositor!(OverlayState);
delegate_seat!(OverlayState);
delegate_keyboard!(OverlayState);
delegate_pointer!(OverlayState);
delegate_layer!(OverlayState);
delegate_registry!(OverlayState);

impl ProvidesRegistryState for OverlayState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wheel_steps_the_stroke_width_a_notch_at_a_time() {
        let mut acc = 0.0;
        let notch = |value120, discrete, absolute| AxisScroll {
            value120,
            discrete,
            absolute,
            ..AxisScroll::default()
        };
        // Up is wider, down narrower: a notch is 120 high-resolution units.
        assert_eq!(wheel_steps(&mut acc, notch(-120, -1, -15.0)), 1);
        assert_eq!(wheel_steps(&mut acc, notch(240, 2, 30.0)), -2);
        // Half notches add up to one.
        assert_eq!(wheel_steps(&mut acc, notch(60, 0, 7.5)), 0);
        assert_eq!(wheel_steps(&mut acc, notch(60, 0, 7.5)), -1);
        // Older compositors send steps only, touchpads pixels only.
        assert_eq!(wheel_steps(&mut acc, notch(0, -1, -15.0)), 1);
        assert_eq!(wheel_steps(&mut acc, notch(0, 0, -25.0)), 2);
        assert_eq!(wheel_steps(&mut acc, notch(0, 0, -4.0)), 0);
        assert_eq!(wheel_steps(&mut acc, notch(0, 0, 0.0)), 0);
    }

    fn quick(quick: crate::session::QuickMode) -> GraphicalPreferences {
        GraphicalPreferences {
            output: OutputDestination::CopyAndSave,
            quick,
            ..GraphicalPreferences::default()
        }
    }

    #[test]
    fn a_quick_release_captures_the_area_with_quick_output() {
        use crate::session::QuickMode;
        let preferences = quick(QuickMode::Copy);
        assert_eq!(
            quick_area_command(
                (10, 20, 30, 40),
                (2880, 1800),
                Some("eDP-1".to_string()),
                preferences,
                false
            ),
            Some(SessionCommand::CaptureArea(
                AreaSelection {
                    rect: (10, 20, 30, 40),
                    surface_size: (2880, 1800),
                    output_name: Some("eDP-1".to_string()),
                    annotations: Vec::new(),
                },
                GraphicalPreferences {
                    output: OutputDestination::Clipboard,
                    ..preferences
                },
            ))
        );
        // Ctrl on release, or quick mode off, keeps the selection.
        let rect = (10, 20, 30, 40);
        assert_eq!(
            quick_area_command(rect, (2880, 1800), None, preferences, true),
            None
        );
        assert_eq!(
            quick_area_command(rect, (2880, 1800), None, quick(QuickMode::Off), false),
            None
        );
    }

    #[test]
    fn a_quick_window_click_uses_quick_output() {
        use crate::session::QuickMode;
        let save = quick(QuickMode::Save);
        assert_eq!(
            window_click_preferences(save, false).output,
            OutputDestination::Save
        );
        assert_eq!(
            window_click_preferences(save, true).output,
            OutputDestination::CopyAndSave
        );
        assert_eq!(
            window_click_preferences(quick(QuickMode::Off), false).output,
            OutputDestination::CopyAndSave
        );
    }
    use crate::session::{OutputDestination, SaveLocationChoice};

    #[test]
    fn the_selection_grid_is_the_frozen_frame_else_the_buffer() {
        assert_eq!(
            selection_grid(Some((1920, 1080)), (1280, 720), 2),
            (1920, 1080)
        );
        assert_eq!(selection_grid(None, (1280, 720), 2), (2560, 1440));
        assert_eq!(selection_grid(Some((0, 0)), (1280, 720), 0), (1280, 720));
    }

    #[test]
    fn a_frozen_frame_covers_its_surface_exactly() {
        // A viewport maps any scale, fractional included.
        assert_eq!(
            frozen_fit((2880, 1800), (1920, 1200), true),
            Some(FrozenFit::Viewport(1920, 1200))
        );
        // Without one, only a whole scale fits.
        assert_eq!(
            frozen_fit((3840, 2160), (1920, 1080), false),
            Some(FrozenFit::Scale(2))
        );
        assert_eq!(
            frozen_fit((1920, 1080), (1920, 1080), false),
            Some(FrozenFit::Scale(1))
        );
        assert_eq!(frozen_fit((2880, 1800), (1920, 1200), false), None);
        // A rotated output's frame is sideways: the live screen it is.
        assert_eq!(frozen_fit((1920, 1080), (1080, 1920), true), None);
        assert_eq!(frozen_fit((0, 0), (1920, 1080), true), None);
        assert_eq!(frozen_fit((1920, 1080), (0, 0), true), None);
    }

    #[test]
    fn the_loupe_reads_the_frame_pixel_under_the_pointer() {
        // A 2× output: each logical pixel is two frame pixels.
        assert_eq!(
            frame_pixel((10.5, 20.9), (1440, 900), (2880, 1800)),
            Some((21, 41))
        );
        // A fractional 1.5× output.
        assert_eq!(
            frame_pixel((100.0, 10.0), (1440, 900), (2160, 1350)),
            Some((150, 15))
        );
        // The far edges and beyond stay on the frame.
        assert_eq!(
            frame_pixel((1440.0, 900.0), (1440, 900), (2880, 1800)),
            Some((2879, 1799))
        );
        assert_eq!(
            frame_pixel((-3.0, -1.0), (1440, 900), (2880, 1800)),
            Some((0, 0))
        );
        assert_eq!(frame_pixel((1.0, 1.0), (0, 900), (2880, 1800)), None);
        assert_eq!(frame_pixel((1.0, 1.0), (1440, 900), (0, 0)), None);
        assert_eq!(
            frame_size((10, 10, 101, 40), (1440, 900), (2160, 1350)),
            (152, 60)
        );
    }

    #[test]
    fn a_typed_size_changes_only_what_area_mode_draws() {
        let mut entry = SizeEntry::default();
        entry.key(Keysym::_1);
        let area = hud_key(CaptureMode::Area);
        let typed = FrameKey {
            typing: Some(entry),
            ..area
        };
        assert_ne!(area.visible(), typed.visible());

        let window = hud_key(CaptureMode::Window);
        let typed = FrameKey {
            typing: Some(entry),
            ..window
        };
        assert_eq!(window.visible(), typed.visible());
    }

    fn hud_key(mode: CaptureMode) -> FrameKey {
        FrameKey {
            size: (800, 600, 2),
            hud: Some(GraphicalPreferences {
                mode,
                ..GraphicalPreferences::default()
            }),
            selection: Some((10, 10, 40, 40)),
            typing: None,
            window_highlight: Some((0, 0, 100, 100)),
            window_target: Some((5, 5)),
            toolbar: Some(None),
            loupe: None,
            guides: None,
        }
    }

    #[test]
    fn guides_reach_every_output_the_pointer_lines_up_with() {
        let guides = GraphicalPreferences {
            guides: true,
            ..GraphicalPreferences::default()
        };
        let on = Some(guides);
        let line = |x, y, thickness| {
            Some(Guides {
                x,
                y,
                thickness,
                color: 7,
            })
        };
        // A 2× laptop at the origin, a 1× monitor to its right, lower down.
        let laptop = |point| output_guides(point, (0, 0), (1280, 800), 2, on, 7);
        let monitor = |point| output_guides(point, (1280, 400), (1920, 1080), 1, on, 7);

        let on_laptop = Some((100.5, 600.0));
        assert_eq!(laptop(on_laptop), line(Some(201), Some(1200), 2));
        assert_eq!(monitor(on_laptop), line(None, Some(200), 1));
        // Above the monitor's top edge only the laptop gets a horizontal line.
        let high = Some((1500.0, 100.0));
        assert_eq!(laptop(high), line(None, Some(200), 2));
        assert_eq!(monitor(high), line(Some(220), None, 1));
        assert_eq!(laptop(None), None);

        // Off, outside area mode, and in `--select`: nothing.
        let off = GraphicalPreferences::default();
        let window = GraphicalPreferences {
            mode: CaptureMode::Window,
            ..guides
        };
        for preferences in [Some(off), Some(window), None] {
            assert_eq!(
                output_guides(on_laptop, (0, 0), (1280, 800), 2, preferences, 7),
                None
            );
        }
    }

    #[test]
    fn frame_key_ignores_what_area_mode_does_not_draw() {
        let key = hud_key(CaptureMode::Area);
        let moved = FrameKey {
            window_highlight: Some((1, 1, 100, 100)),
            window_target: Some((6, 6)),
            ..key
        };
        assert_eq!(key.visible(), moved.visible());

        // A press before any drag has a zero-area rect, which draws nothing.
        let pressed = FrameKey {
            selection: Some((30, 30, 0, 0)),
            ..key
        };
        let cleared = FrameKey {
            selection: None,
            ..key
        };
        assert_eq!(pressed.visible(), cleared.visible());

        let resized = FrameKey {
            selection: Some((10, 10, 41, 40)),
            ..key
        };
        assert_ne!(key.visible(), resized.visible());
    }

    #[test]
    fn frame_key_window_mode_draws_the_target_only_without_a_highlight() {
        let key = hud_key(CaptureMode::Window);
        let other_selection = FrameKey {
            selection: None,
            ..key
        };
        assert_eq!(key.visible(), other_selection.visible());

        let moved_target = FrameKey {
            window_target: Some((7, 7)),
            ..key
        };
        assert_eq!(key.visible(), moved_target.visible());

        let no_highlight = FrameKey {
            window_highlight: None,
            ..key
        };
        let no_highlight_moved = FrameKey {
            window_target: Some((7, 7)),
            ..no_highlight
        };
        assert_ne!(no_highlight.visible(), no_highlight_moved.visible());

        let new_highlight = FrameKey {
            window_highlight: Some((50, 0, 100, 100)),
            ..key
        };
        assert_ne!(key.visible(), new_highlight.visible());
    }

    #[test]
    fn frame_key_full_screen_mode_draws_only_the_toolbar() {
        let key = hud_key(CaptureMode::FullScreen);
        let bare = FrameKey {
            selection: None,
            window_highlight: None,
            window_target: None,
            ..key
        };
        assert_eq!(key.visible(), bare.visible());

        let hovered = FrameKey {
            toolbar: Some(Some(2)),
            ..key
        };
        assert_ne!(key.visible(), hovered.visible());
    }

    #[test]
    fn frame_key_legacy_select_draws_only_the_selection() {
        let key = FrameKey {
            hud: None,
            toolbar: None,
            ..hud_key(CaptureMode::Area)
        };
        let moved = FrameKey {
            window_highlight: None,
            window_target: Some((9, 9)),
            ..key
        };
        assert_eq!(key.visible(), moved.visible());
    }

    #[test]
    fn drawn_selection_prefers_the_drag_in_progress() {
        assert_eq!(
            drawn_selection_rect(Some((30.0, 30.0)), Some((10.0, 20.0)), Some((0, 0, 5, 5))),
            Some((10, 20, 20, 10))
        );
        assert_eq!(
            drawn_selection_rect(None, None, Some((0, 0, 5, 5))),
            Some((0, 0, 5, 5))
        );
    }

    #[test]
    fn normalizes_selection_drag_from_any_direction() {
        assert_eq!(
            selection_rect_from_drag((100.0, 80.0), (20.0, 30.0)),
            (20, 30, 80, 50)
        );
        assert_eq!(
            selection_rect_from_drag((20.0, 30.0), (100.0, 80.0)),
            (20, 30, 80, 50)
        );
    }

    #[test]
    fn full_screen_command_carries_output_identity() {
        let preferences = GraphicalPreferences {
            mode: CaptureMode::FullScreen,
            ..GraphicalPreferences::default()
        };

        assert_eq!(
            capture_full_screen_command(Some("eDP-1".to_string()), preferences),
            SessionCommand::CaptureFullScreen(
                FullScreenSelection {
                    output_name: Some("eDP-1".to_string()),
                },
                preferences
            )
        );
    }

    #[test]
    fn window_command_carries_target_point() {
        let preferences = GraphicalPreferences {
            mode: CaptureMode::Window,
            ..GraphicalPreferences::default()
        };

        assert_eq!(
            capture_window_command(
                (120, 80),
                (800, 600),
                Some("eDP-1".to_string()),
                preferences
            ),
            SessionCommand::CaptureWindow(
                WindowSelection {
                    point: (120, 80),
                    surface_size: (800, 600),
                    output_name: Some("eDP-1".to_string()),
                },
                preferences
            )
        );
    }

    #[test]
    fn full_screen_mode_selection_captures_immediately() {
        let preferences = GraphicalPreferences {
            output: OutputDestination::Save,
            format: crate::session::GraphicalFormat::Jpg,
            location: SaveLocationChoice::CurrentDirectory,
            mode: CaptureMode::Area,
            cursor: true,
            guides: false,
            quick: crate::session::QuickMode::Off,
        };
        let expected_preferences = GraphicalPreferences {
            mode: CaptureMode::FullScreen,
            ..preferences
        };

        assert_eq!(
            mode_selection_command(
                CaptureMode::FullScreen,
                Some("eDP-1".to_string()),
                preferences,
            ),
            SessionCommand::CaptureFullScreen(
                FullScreenSelection {
                    output_name: Some("eDP-1".to_string()),
                },
                expected_preferences,
            )
        );
    }

    #[test]
    fn area_and_window_mode_selection_still_changes_mode() {
        let preferences = GraphicalPreferences::default();

        assert_eq!(
            mode_selection_command(CaptureMode::Area, Some("eDP-1".to_string()), preferences),
            SessionCommand::SetMode(CaptureMode::Area)
        );
        assert_eq!(
            mode_selection_command(CaptureMode::Window, Some("eDP-1".to_string()), preferences),
            SessionCommand::SetMode(CaptureMode::Window)
        );
    }

    #[test]
    fn keyboard_shortcuts_share_toolbar_commands() {
        let preferences = GraphicalPreferences {
            output: OutputDestination::Save,
            format: crate::session::GraphicalFormat::Jpg,
            location: SaveLocationChoice::CurrentDirectory,
            mode: CaptureMode::Area,
            cursor: false,
            guides: false,
            quick: crate::session::QuickMode::Off,
        };

        assert_eq!(
            shortcut_session_command(Keysym::c, None, preferences),
            Some(SessionCommand::SetCursor(true))
        );
        assert_eq!(
            shortcut_session_command(Keysym::g, None, preferences),
            Some(SessionCommand::SetGuides(true))
        );
        assert_eq!(
            shortcut_session_command(Keysym::a, Some("eDP-1".to_string()), preferences),
            Some(SessionCommand::SetMode(CaptureMode::Area))
        );
        assert_eq!(
            shortcut_session_command(Keysym::w, Some("eDP-1".to_string()), preferences),
            Some(SessionCommand::SetMode(CaptureMode::Window))
        );
        assert_eq!(
            shortcut_session_command(Keysym::f, Some("eDP-1".to_string()), preferences),
            Some(SessionCommand::CaptureFullScreen(
                FullScreenSelection {
                    output_name: Some("eDP-1".to_string()),
                },
                GraphicalPreferences {
                    mode: CaptureMode::FullScreen,
                    ..preferences
                },
            ))
        );
        assert_eq!(
            shortcut_session_command(Keysym::o, None, preferences),
            Some(SessionCommand::SetOutput(OutputDestination::CopyAndSave))
        );
        assert_eq!(
            shortcut_session_command(Keysym::F3, None, preferences),
            Some(SessionCommand::Pin)
        );
    }

    #[test]
    fn confirm_command_is_consistent_across_modes() {
        let preferences = GraphicalPreferences::default();

        assert_eq!(
            confirmed_capture_command(
                preferences,
                Some((10, 20, 30, 40)),
                None,
                (800, 600),
                Some("eDP-1".to_string())
            ),
            SessionCommand::CaptureArea(
                AreaSelection {
                    rect: (10, 20, 30, 40),
                    surface_size: (800, 600),
                    output_name: Some("eDP-1".to_string()),
                    annotations: Vec::new(),
                },
                preferences,
            )
        );

        let preferences = GraphicalPreferences {
            mode: CaptureMode::Window,
            ..preferences
        };
        assert_eq!(
            confirmed_capture_command(
                preferences,
                None,
                Some((120, 80)),
                (800, 600),
                Some("eDP-1".to_string())
            ),
            SessionCommand::CaptureWindow(
                WindowSelection {
                    point: (120, 80),
                    surface_size: (800, 600),
                    output_name: Some("eDP-1".to_string()),
                },
                preferences,
            )
        );

        let preferences = GraphicalPreferences {
            mode: CaptureMode::FullScreen,
            ..preferences
        };
        assert_eq!(
            confirmed_capture_command(preferences, None, None, (800, 600), None),
            SessionCommand::CaptureFullScreen(
                FullScreenSelection { output_name: None },
                preferences
            )
        );
    }

    #[test]
    fn the_color_picker_does_not_dim_the_frozen_screen() {
        let colors = ColorSet::built_in();
        assert_eq!(legacy_background(false, &colors), colors.overlay);
        assert_eq!(legacy_background(true, &colors), CLEAR_PIXEL);
    }

    #[test]
    fn built_in_appearance_matches_legacy_overlay_pixels() {
        let colors = ColorSet::built_in();
        assert_eq!(colors.overlay, 0x9900_0000);
        assert_eq!(colors.selection_border, 0xFFFF_FFFF);
        assert_eq!(colors.highlight_fill, 0x3802_1D38);
        assert_eq!(colors.highlight_border, 0xFF0A_84FF);
    }

    /// A full repaint of a window-mode frame (clear background).
    fn painted(
        w: usize,
        h: usize,
        highlight: Option<Outline>,
        target: Option<Crosshair>,
    ) -> Vec<u32> {
        let scene = Scene {
            width: w,
            height: h,
            background: CLEAR_PIXEL,
            selection: None,
            highlight,
            target,
            guides: None,
            label: None,
            toolbar: None,
            loupe: None,
            annotations: None,
        };
        let mut pixels = vec![0xdead_beef; w * h];
        scene::paint(&mut pixels, &scene, None, None, None, None, scene.screen());
        pixels
    }

    #[test]
    fn selection_outline_matches_the_drawn_drag() {
        // The in-progress drag wins over the committed selection, and the
        // rect is clamped into the buffer.
        let outline = selection_outline(
            Some((30.0, 30.0)),
            Some((10.0, 20.0)),
            Some((0, 0, 5, 5)),
            25,
            25,
            1,
            1,
        )
        .unwrap();
        assert_eq!(outline.rect, Rect::new(10, 20, 25, 25));
        assert_eq!((outline.fill, outline.thickness), (CLEAR_PIXEL, 1));
        assert_eq!(
            selection_outline(None, None, Some((3, 3, 0, 4)), 25, 25, 1, 1),
            None
        );
        assert_eq!(selection_outline(None, None, None, 25, 25, 1, 1), None);
    }

    #[test]
    fn selection_border_is_one_logical_pixel_at_every_scale() {
        for scale in [1, 2, 3] {
            let outline =
                selection_outline(None, None, Some((10, 10, 40, 40)), 100, 100, scale, 1).unwrap();
            assert_eq!(outline.thickness, scale, "scale {scale}");
        }
    }

    #[test]
    fn window_target_lines_are_one_logical_pixel_thick() {
        let border = ColorSet::built_in().selection_border;
        let pixels = painted(
            40,
            40,
            None,
            Some(window_target_crosshair((20, 20), 2, border)),
        );
        // At scale 2 both arms cover the two physical rows/columns of the
        // logical pixel at (10, 10).
        assert_eq!(pixels[21 * 40 + 5], border);
        assert_eq!(pixels[5 * 40 + 21], border);
        assert_ne!(pixels[22 * 40 + 5], border);
        assert_ne!(pixels[5 * 40 + 22], border);
    }

    #[test]
    fn draws_window_target_marker() {
        let border = ColorSet::built_in().selection_border;

        let pixels = painted(
            20,
            20,
            None,
            Some(window_target_crosshair((10, 10), 1, border)),
        );

        assert_eq!(pixels[10 * 20 + 10], border);
        assert_eq!(pixels[10 * 20], border);
        assert_eq!(pixels[10], border);
    }

    #[test]
    fn draws_scaled_window_target_marker() {
        // At scale 2 the marker is drawn in a physical-resolution buffer.
        let border = ColorSet::built_in().selection_border;
        let pixels = painted(
            40,
            40,
            None,
            Some(window_target_crosshair((20, 20), 2, border)),
        );

        // Centre crosshair lands at the scaled point.
        assert_eq!(pixels[20 * 40 + 20], border);
        // The crosshair arms reach 18*scale=36 pixels out, clamped to the
        // buffer edges without overflowing.
        assert_eq!(pixels[20 * 40], border);
        assert_eq!(pixels[20 * 40 + 39], border);
    }

    #[test]
    fn highlights_the_first_window_containing_the_point() {
        // Two overlapping windows; the first in order wins, mirroring capture.
        let rects = [(0, 0, 200, 150), (50, 50, 200, 150)];
        assert_eq!(
            window_rect_at_point(&rects, (0, 0), (60.0, 60.0)),
            Some((0, 0, 200, 150)),
        );
        // A point only inside the second window selects it.
        assert_eq!(
            window_rect_at_point(&rects, (0, 0), (220.0, 160.0)),
            Some((50, 50, 200, 150)),
        );
        // Empty space highlights nothing.
        assert_eq!(window_rect_at_point(&rects, (0, 0), (400.0, 400.0)), None);
    }

    #[test]
    fn highlight_hit_test_maps_through_output_origin() {
        // The overlay's output sits at logical (1920, 0); a window at global
        // (2000, 100) is hit by the surface-local point (80, 100) and returned
        // in surface-local coordinates.
        let rects = [(2000, 100, 300, 200)];
        assert_eq!(
            window_rect_at_point(&rects, (1920, 0), (100.0, 150.0)),
            Some((80, 100, 300, 200)),
        );
        // The same surface point on a single-output desktop (origin 0,0) misses.
        assert_eq!(window_rect_at_point(&rects, (0, 0), (100.0, 150.0)), None);
    }

    #[test]
    fn draws_window_highlight_fill_and_border() {
        let colors = ColorSet::built_in();
        let highlight = window_highlight_outline(
            (10, 10, 20, 20),
            40,
            40,
            1,
            colors.highlight_fill,
            colors.highlight_border,
        );
        let pixels = painted(40, 40, highlight, None);

        // Interior is the translucent fill.
        assert_eq!(pixels[20 * 40 + 20], colors.highlight_fill);
        // The top-left corner of the rect is on the solid border.
        assert_eq!(pixels[10 * 40 + 10], colors.highlight_border);
        // Outside the rect stays untouched.
        assert_eq!(pixels[5 * 40 + 5], CLEAR_PIXEL);
    }

    #[test]
    fn window_highlight_clips_to_buffer_bounds() {
        // A window extending past the top/left of the output (negative origin)
        // and beyond the right/bottom is clipped without panicking.
        let colors = ColorSet::built_in();
        let highlight = window_highlight_outline(
            (-10, -10, 40, 40),
            20,
            20,
            1,
            colors.highlight_fill,
            colors.highlight_border,
        );
        let pixels = painted(20, 20, highlight, None);

        // The visible portion is filled (border within the first rows/cols).
        assert_eq!(pixels[0], colors.highlight_border);
        assert_eq!(pixels[10 * 20 + 10], colors.highlight_fill);
    }

    #[test]
    fn rounds_selection_drag_to_logical_pixels() {
        assert_eq!(
            selection_rect_from_drag((10.4, 20.5), (25.6, 30.4)),
            (10, 21, 16, 9)
        );
    }

    #[test]
    fn moves_selection_within_surface_bounds() {
        assert_eq!(
            move_selection_rect((20, 30, 80, 50), (15, -10), (200, 120)),
            (35, 20, 80, 50)
        );
        assert_eq!(
            move_selection_rect((20, 30, 80, 50), (-50, 100), (200, 120)),
            (0, 70, 80, 50)
        );
    }

    #[test]
    fn resizes_selection_from_edges_and_corners() {
        assert_eq!(
            resize_selection_rect(
                (20, 30, 80, 50),
                ResizeHandle::SouthEast,
                (140, 100),
                (200, 120)
            ),
            (20, 30, 120, 70)
        );
        assert_eq!(
            resize_selection_rect((20, 30, 80, 50), ResizeHandle::West, (10, 99), (200, 120)),
            (10, 30, 90, 50)
        );
    }

    #[test]
    fn resize_enforces_minimum_size_and_surface_bounds() {
        assert_eq!(
            resize_selection_rect(
                (20, 30, 80, 50),
                ResizeHandle::NorthWest,
                (99, 79),
                (200, 120)
            ),
            (92, 72, 8, 8)
        );
        assert_eq!(
            resize_selection_rect(
                (20, 30, 80, 50),
                ResizeHandle::SouthEast,
                (300, 200),
                (120, 90)
            ),
            (20, 30, 100, 60)
        );
    }

    #[test]
    fn hit_testing_prioritizes_handles_over_move_region() {
        let rect = (20, 30, 80, 50);

        assert_eq!(
            hit_resize_handle(rect, (20, 30)),
            Some(ResizeHandle::NorthWest)
        );
        assert_eq!(
            hit_resize_handle(rect, (100, 80)),
            Some(ResizeHandle::SouthEast)
        );
        assert_eq!(hit_resize_handle(rect, (60, 30)), Some(ResizeHandle::North));
        assert_eq!(hit_resize_handle(rect, (60, 55)), None);
        assert!(point_in_rect(rect, (60, 55)));
    }

    #[test]
    fn capture_command_uses_final_edited_rectangle() {
        let preferences = GraphicalPreferences::default();

        assert_eq!(
            capture_area_command(
                (35, 20, 80, 50),
                (200, 120),
                Some("eDP-1".to_string()),
                preferences,
            ),
            SessionCommand::CaptureArea(
                AreaSelection {
                    rect: (35, 20, 80, 50),
                    surface_size: (200, 120),
                    output_name: Some("eDP-1".to_string()),
                    annotations: Vec::new(),
                },
                preferences,
            )
        );
    }

    #[test]
    fn the_grab_tolerance_is_eight_logical_pixels_on_the_grid() {
        assert_eq!(editor_tolerance(1920, 1920), 8);
        assert_eq!(editor_tolerance(3840, 1920), 16);
        assert_eq!(editor_tolerance(2880, 1920), 12);
        assert_eq!(editor_tolerance(0, 0), 8);
    }

    #[test]
    fn the_toolbar_keeps_clear_of_the_area_selection_in_logical_pixels() {
        // A frozen frame twice the surface: the grid is physical.
        let drawn = Some((200, 1000, 800, 100));
        assert_eq!(
            toolbar_avoid(CaptureMode::Area, drawn, (3840, 2160), (1920, 1080)),
            Some((100.0, 500.0, 400.0, 50.0))
        );
        assert_eq!(
            toolbar_avoid(CaptureMode::Window, drawn, (3840, 2160), (1920, 1080)),
            None
        );
        assert_eq!(
            toolbar_avoid(CaptureMode::Area, None, (3840, 2160), (1920, 1080)),
            None
        );
    }

    #[test]
    fn editor_points_are_relative_to_the_selection() {
        assert_eq!(crop_point((110.4, 52.6), (100, 40, 300, 200)), (10, 13));
        assert_eq!(crop_point((90.0, 30.0), (100, 40, 300, 200)), (-10, -10));
    }

    #[test]
    fn the_editor_opens_only_on_a_confirmed_area() {
        assert_eq!(
            editor_crop(Some((10, 10, 300, 200)), false),
            Some((300, 200))
        );
        assert_eq!(editor_crop(Some((10, 10, 300, 200)), true), None);
        assert_eq!(editor_crop(Some((10, 10, 0, 200)), false), None);
        assert_eq!(editor_crop(None, false), None);
    }
}

/// The opt-in `hotpath` build profiles the overlay's open and feedback paths.
///
/// Compiled only with `--features hotpath`: drives everything that runs
/// without a compositor (appearance and font resolution, toolbar layout and
/// rasterisation, canvas drawing, selection math, the area crop) under a
/// profiling guard and checks the report names each phase, so an
/// instrumentation attribute lost in a refactor fails here instead of
/// silently thinning the next profiling run.  The Wayland-bound spans
/// (`OutputOverlay::draw`, `run_*`, capture) are checked by a live `--measure`
/// run; see docs/hotpath-profiling.md.
#[cfg(all(test, feature = "hotpath"))]
mod hotpath_profile {
    use super::*;
    use crate::{LogicalOutput, OutputSnapshot};

    #[test]
    fn the_report_names_every_offscreen_phase() {
        let dir = std::env::temp_dir().join(format!("crabture-hotpath-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join("report.json");
        let config = dir.join("appearance.toml");
        // A missing font path and an unknown family walk the whole fallback
        // chain: path, fontconfig, bundled font.
        std::fs::write(
            &config,
            "[font]\nfamily = \"Crabture Missing Family\"\npath = \"/nonexistent/font.ttf\"\n",
        )
        .unwrap();

        let guard = hotpath::HotpathGuardBuilder::new("hotpath_profile")
            .format(hotpath::Format::Json)
            .output_path(&report)
            .functions_limit(0)
            .build();

        let appearance = crate::appearance::load_from_path(&config, None).appearance;
        let _ = Appearance::bundled();

        let (lw, lh, scale) = (320usize, 200usize, 2usize);
        let (pw, ph) = (lw * scale, lh * scale);
        let mut pixels = vec![0u32; pw * ph];
        let prefs = GraphicalPreferences::default();
        let layout = render::toolbar_layout(lw, lh, prefs, false, &appearance);
        let toolbar = render::render_toolbar(&layout, prefs, &appearance, scale, Some(0));
        let before = Scene {
            width: pw,
            height: ph,
            background: 0x9900_0000,
            selection: selection_outline(
                Some((10.0, 10.0)),
                Some((120.0, 90.0)),
                None,
                pw,
                ph,
                scale,
                0xffff_ffff,
            ),
            highlight: window_highlight_outline((5, 5, 50, 40), pw, ph, scale, 1, 2),
            target: None,
            guides: None,
            label: None,
            toolbar: toolbar.as_ref().map(|(pixmap, ox, oy)| Sprite {
                ox: *ox,
                oy: *oy,
                width: pixmap.width() as usize,
                height: pixmap.height() as usize,
                generation: 1,
            }),
            loupe: None,
            annotations: None,
        };
        let after = Scene {
            selection: selection_outline(
                None,
                None,
                Some((14, 12, 110, 80)),
                pw,
                ph,
                scale,
                0xffff_ffff,
            ),
            ..before
        };
        let pixmap = toolbar.as_ref().map(|(pixmap, _, _)| pixmap);
        for (old, new) in [(None, &before), (Some(&before), &after)] {
            for rect in scene::damage(old, new) {
                scene::paint(&mut pixels, new, pixmap, None, None, None, rect);
            }
        }

        let rect = move_selection_rect((10, 10, 40, 40), (5, -3), (lw as u32, lh as u32));
        let rect = resize_selection_rect(
            rect,
            ResizeHandle::SouthEast,
            (90, 80),
            (lw as u32, lh as u32),
        );
        let rect = selection::arrow_selection_rect(
            rect,
            Keysym::Right,
            KeyModifiers::default(),
            (lw as u32, lh as u32),
        )
        .unwrap();
        let _ = selection::draw_label("80×70", scale as f64, &appearance);
        let snapshot = OutputSnapshot {
            logical: LogicalOutput {
                name: "eDP-1".to_string(),
                x: 0,
                y: 0,
                width: lw as u32,
                height: lh as u32,
            },
            image: image::RgbaImage::new(pw as u32, ph as u32),
        };
        crate::selected_area_image(
            &[snapshot],
            &AreaSelection {
                rect,
                surface_size: (lw as u32, lh as u32),
                output_name: Some("eDP-1".to_string()),
                annotations: Vec::new(),
            },
        )
        .unwrap();
        drop(guard);

        let json = std::fs::read_to_string(&report).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        for name in [
            "load_from_path",
            "load_optional_theme",
            "load_font",
            "font_from_path",
            "fc_match_family",
            "bundled_font",
            "toolbar_layout",
            "render_toolbar",
            "render_button",
            "draw_text",
            "rasterize_icon",
            "blit_argb",
            "damage",
            "paint",
            "move_selection_rect",
            "resize_selection_rect",
            "arrow_selection_rect",
            "draw_label",
            "selected_area_image",
        ] {
            assert!(json.contains(name), "{name} missing from report:\n{json}");
        }
    }
}
