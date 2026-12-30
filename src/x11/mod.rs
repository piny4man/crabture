//! The overlay on an X11 server.
//!
//! X11 has no layer-shell, and transparent windows need a compositing manager
//! that may not be running.  So every monitor gets an override-redirect window
//! that shows the monitor's frozen screenshot with the overlay blended on top.
//! The screenshots are taken before any window is mapped, and the captured
//! image is cropped from the same screenshots.
//!
//! The pointer and the keyboard are grabbed on the root window, so input
//! arrives in root coordinates no matter which window it is over.

mod ui;

pub use ui::{Outcome, Purpose};

use crate::appearance::Appearance;
use crate::open::WindowRect;
use crate::perf;
use crate::scene::{self, Rect, Scene};
use crate::selection::{self, KeyModifiers, LastRegion};
use crate::session::GraphicalPreferences;
use crate::{LogicalOutput, OutputSnapshot};
use anyhow::{Context, Result, bail};
use smithay_client_toolkit::seat::keyboard::Keysym;
use std::borrow::Cow;
use std::thread;
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;
use ui::Ui;
use x11rb::connection::Connection as _;
use x11rb::image::{BitsPerPixel, Image, ImageOrder, PixelLayout, ScanlinePad};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, Cursor,
    EventMask, Gcontext, GrabMode, GrabStatus, KeyButMask, MapState, Screen, StackMode, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

/// The standard cursor font's crosshair; its mask is the next glyph.
const CROSSHAIR_GLYPH: u16 = 34;

/// A window manager holds the keyboard until the hotkey that started crabture
/// is released, so keep asking for it this long.
const GRAB_TIMEOUT: Duration = Duration::from_secs(2);
const GRAB_RETRY: Duration = Duration::from_millis(10);

pub struct X11 {
    conn: RustConnection,
    screen: Screen,
    layout: PixelLayout,
}

/// Name, origin and size of a monitor, in root window pixels.
type Monitor = (String, (i32, i32), (u32, u32));

impl X11 {
    pub fn connect() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("failed to connect to the X server")?;
        let screen = conn.setup().roots[screen].clone();
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == screen.root_visual)
            .context("the X server does not describe its root visual")?;
        let layout = PixelLayout::from_visual_type(*visual)
            .context("the X server's root visual is not true color")?;
        Ok(Self {
            conn,
            screen,
            layout,
        })
    }

    /// Copy every monitor at physical resolution, with the pointer drawn in
    /// when `cursor` is set and the server can show it.
    #[hotpath::measure(impl_type = "X11")]
    pub fn capture_outputs(&self, cursor: bool) -> Result<Vec<OutputSnapshot>> {
        let cursor = if cursor { self.cursor_picture() } else { None };
        self.monitors()?
            .into_iter()
            .map(|(name, (x, y), (width, height))| {
                let (image, _) = Image::get(
                    &self.conn,
                    self.screen.root,
                    x as i16,
                    y as i16,
                    width as u16,
                    height as u16,
                )
                .with_context(|| format!("failed to capture monitor {name}"))?;
                let image =
                    image.convert(ScanlinePad::Pad32, BitsPerPixel::B32, ImageOrder::LsbFirst);
                let mut image = decode_image(image.data(), self.layout, width, height)?;
                if let Some(cursor) = &cursor {
                    draw_cursor(&mut image, (x, y), cursor);
                }
                Ok(OutputSnapshot {
                    logical: LogicalOutput {
                        name,
                        x,
                        y,
                        width,
                        height,
                    },
                    image,
                })
            })
            .collect()
    }

    /// The pointer's current image, placed in root coordinates.  `None` when
    /// the server has no XFixes, so the capture goes on without it.
    fn cursor_picture(&self) -> Option<CursorPicture> {
        // XFixes answers nothing before its version is asked.
        self.conn.xfixes_query_version(4, 0).ok()?.reply().ok()?;
        let reply = self.conn.xfixes_get_cursor_image().ok()?.reply().ok()?;
        Some(CursorPicture {
            origin: (
                i32::from(reply.x) - i32::from(reply.xhot),
                i32::from(reply.y) - i32::from(reply.yhot),
            ),
            size: (u32::from(reply.width), u32::from(reply.height)),
            pixels: reply.cursor_image,
        })
    }

    /// The active monitors, clipped to the root window.  Mirrored monitors
    /// show the same pixels, so only the first of them is listed.
    fn monitors(&self) -> Result<Vec<Monitor>> {
        let root = self.conn.get_geometry(self.screen.root)?.reply()?;
        let root_size = (i32::from(root.width), i32::from(root.height));
        let mut monitors: Vec<Monitor> = Vec::new();
        // RandR 1.5 may be missing; the whole root window still works then.
        if let Ok(reply) = self
            .conn
            .randr_get_monitors(self.screen.root, true)?
            .reply()
        {
            for info in reply.monitors {
                let Some((origin, size)) = clip_monitor(
                    (i32::from(info.x), i32::from(info.y)),
                    (i32::from(info.width), i32::from(info.height)),
                    root_size,
                ) else {
                    continue;
                };
                if monitors.iter().any(|(_, o, s)| (*o, *s) == (origin, size)) {
                    continue;
                }
                let name = self.conn.get_atom_name(info.name)?.reply()?.name;
                let name = String::from_utf8_lossy(&name).into_owned();
                monitors.push((name, origin, size));
            }
        }
        if monitors.is_empty() {
            let size = (u32::from(root.width), u32::from(root.height));
            monitors.push(("screen".to_string(), (0, 0), size));
        }
        Ok(monitors)
    }

    /// Visible windows in root coordinates, topmost first.  Best-effort: a
    /// window that disappears meanwhile is left out.
    #[hotpath::measure(impl_type = "X11")]
    pub fn window_rects(&self) -> Vec<WindowRect> {
        self.stacked_windows()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|window| self.visible_rect(window).ok().flatten())
            .collect()
    }

    /// The window manager's windows, or the root's children without one.
    fn stacked_windows(&self) -> Result<Vec<Window>> {
        let mut windows = self.cardinals(
            self.screen.root,
            "_NET_CLIENT_LIST_STACKING",
            AtomEnum::WINDOW,
        )?;
        if windows.is_empty() {
            windows = self.conn.query_tree(self.screen.root)?.reply()?.children;
        }
        windows.reverse();
        Ok(windows)
    }

    fn visible_rect(&self, window: Window) -> Result<Option<WindowRect>> {
        let attributes = self.conn.get_window_attributes(window)?;
        let geometry = self.conn.get_geometry(window)?;
        let origin = self
            .conn
            .translate_coordinates(window, self.screen.root, 0, 0)?;
        let attributes = attributes.reply()?;
        if attributes.map_state != MapState::VIEWABLE
            || attributes.class != WindowClass::INPUT_OUTPUT
            || attributes.override_redirect
        {
            return Ok(None);
        }
        // Some window managers keep minimized windows, or windows on other
        // desktops, mapped.
        let hidden = self.atom("_NET_WM_STATE_HIDDEN")?;
        if self
            .cardinals(window, "_NET_WM_STATE", AtomEnum::ATOM)?
            .contains(&hidden)
        {
            return Ok(None);
        }
        let desktop = self.cardinals(window, "_NET_WM_DESKTOP", AtomEnum::CARDINAL)?;
        let current =
            self.cardinals(self.screen.root, "_NET_CURRENT_DESKTOP", AtomEnum::CARDINAL)?;
        if !on_current_desktop(desktop.first().copied(), current.first().copied()) {
            return Ok(None);
        }
        let (geometry, origin) = (geometry.reply()?, origin.reply()?);
        Ok(Some((
            i32::from(origin.dst_x),
            i32::from(origin.dst_y),
            u32::from(geometry.width),
            u32::from(geometry.height),
        )))
    }

    fn atom(&self, name: &str) -> Result<Atom> {
        Ok(self.conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    }

    /// A property holding 32-bit values; empty when it is not set.
    fn cardinals(&self, window: Window, name: &str, kind: AtomEnum) -> Result<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, window, self.atom(name)?, kind, 0, u32::MAX / 4)?
            .reply()?;
        Ok(reply.value32().map(Iterator::collect).unwrap_or_default())
    }

    /// The integer UI scale from the `Xft.dpi` resource.
    fn ui_scale(&self) -> usize {
        self.conn
            .get_property(
                false,
                self.screen.root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                0,
                u32::MAX / 4,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map_or(1, |reply| {
                scale_from_resources(&String::from_utf8_lossy(&reply.value))
            })
    }

    /// Show the overlay over `snapshots` until the user finishes.  With
    /// `measure` it cancels itself once it is on screen.  `last_region` is the
    /// area captured last, for `r` and the Shift drag.
    pub fn run_overlay(
        &self,
        purpose: Purpose,
        appearance: Appearance,
        snapshots: &[OutputSnapshot],
        window_rects: Vec<WindowRect>,
        last_region: Option<LastRegion>,
        measure: bool,
    ) -> Result<(Outcome, Option<GraphicalPreferences>)> {
        let pointer = self.conn.query_pointer(self.screen.root)?.reply()?;
        let mut ui = Ui::new(
            purpose,
            appearance,
            self.ui_scale(),
            snapshots.iter().map(|snapshot| {
                let output = &snapshot.logical;
                (
                    output.name.clone(),
                    (output.x, output.y),
                    (output.width, output.height),
                )
            }),
            window_rects,
            (i32::from(pointer.root_x), i32::from(pointer.root_y)),
        )
        .with_frames(snapshots.iter().map(|snapshot| &snapshot.image).collect())
        .with_last_region(last_region);
        let keyboard = Keyboard::load(&self.conn)?;
        let mut windows = snapshots
            .iter()
            .map(|snapshot| OverlayWindow::create(self, snapshot))
            .collect::<Result<Vec<_>>>()?;
        // Grab first: an overlay that cannot be cancelled must not show up.
        self.grab_input()?;
        for window in &windows {
            self.conn.map_window(window.window)?;
        }
        let result = self.run_events(&mut ui, &mut windows, &keyboard, measure);
        // Give the screen and the input back before the image is saved; if
        // this fails, the server does it when the connection closes.
        self.release(&windows).ok();
        result?;
        let shown = ui.preferences();
        Ok((ui.into_outcome(), shown))
    }

    fn run_events(
        &self,
        ui: &mut Ui,
        windows: &mut [OverlayWindow],
        keyboard: &Keyboard,
        measure: bool,
    ) -> Result<()> {
        self.repaint(ui, windows)?;
        if measure || perf::enabled() {
            // The server has drawn the frame once it answers a request.
            self.conn.get_input_focus()?.reply()?;
            if perf::enabled() {
                let surface = ui.surface();
                let elapsed = Instant::now().saturating_duration_since(perf::start());
                perf::emit("first-present", surface, elapsed);
                perf::emit("first-content-present", surface, elapsed);
            }
            if measure {
                ui.cancel();
            }
        }
        // An auto-repeating key sends a release and a press at the same time.
        let mut released = None;
        while ui.outcome().is_none() {
            self.conn.flush()?;
            let mut next = Some(self.conn.wait_for_event()?);
            // Handle everything that is queued before painting once.
            while let Some(event) = next {
                match event {
                    Event::MotionNotify(e) => {
                        ui.pointer_moved((i32::from(e.root_x), i32::from(e.root_y)));
                    }
                    Event::ButtonPress(e) => {
                        ui.set_modifiers(key_modifiers(u16::from(e.state)));
                        ui.button_pressed(e.detail, (i32::from(e.root_x), i32::from(e.root_y)));
                    }
                    Event::ButtonRelease(e) => {
                        ui.set_modifiers(key_modifiers(u16::from(e.state)));
                        ui.button_released(e.detail, (i32::from(e.root_x), i32::from(e.root_y)));
                    }
                    Event::KeyPress(e) => {
                        let state = u16::from(e.state);
                        let keysym = keyboard.keysym(e.detail, state);
                        // Only the arrows repeat: they nudge the selection.
                        if released != Some((e.detail, e.time)) || selection::is_arrow(keysym) {
                            ui.set_modifiers(key_modifiers(state));
                            ui.key_pressed(keysym);
                        }
                    }
                    Event::KeyRelease(e) => released = Some((e.detail, e.time)),
                    Event::Expose(e) => {
                        if let Some(window) = windows.iter().find(|w| w.window == e.window) {
                            let (x, y) = (usize::from(e.x), usize::from(e.y));
                            let (w, h) = (usize::from(e.width), usize::from(e.height));
                            window.put(self, Rect::new(x, y, x + w, y + h))?;
                        }
                    }
                    Event::Error(e) => bail!("the X server reported an error: {e:?}"),
                    _ => {}
                }
                if ui.outcome().is_some() {
                    return Ok(());
                }
                next = self.conn.poll_for_event()?;
            }
            self.repaint(ui, windows)?;
        }
        Ok(())
    }

    fn repaint(&self, ui: &mut Ui, windows: &mut [OverlayWindow]) -> Result<()> {
        for (idx, window) in windows.iter_mut().enumerate() {
            let scene = ui.scene(idx);
            let toolbar = scene.toolbar.and_then(|_| ui.toolbar_pixmap());
            let label = scene.label.and_then(|_| ui.label_pixmap());
            let loupe = scene.loupe.and_then(|_| ui.loupe_pixmap());
            window.show(self, scene, toolbar, label, loupe)?;
        }
        Ok(())
    }

    fn grab_input(&self) -> Result<()> {
        let root = self.screen.root;
        let cursor = self.crosshair_cursor()?;
        let events =
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        retry_grab("pointer", || {
            Ok(self
                .conn
                .grab_pointer(
                    false,
                    root,
                    events,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    cursor,
                    x11rb::CURRENT_TIME,
                )?
                .reply()?
                .status)
        })?;
        retry_grab("keyboard", || {
            Ok(self
                .conn
                .grab_keyboard(
                    false,
                    root,
                    x11rb::CURRENT_TIME,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .reply()?
                .status)
        })
    }

    fn crosshair_cursor(&self) -> Result<Cursor> {
        let font = self.conn.generate_id()?;
        let cursor = self.conn.generate_id()?;
        self.conn.open_font(font, b"cursor")?;
        let created = self.conn.create_glyph_cursor(
            cursor,
            font,
            font,
            CROSSHAIR_GLYPH,
            CROSSHAIR_GLYPH + 1,
            0,
            0,
            0,
            u16::MAX,
            u16::MAX,
            u16::MAX,
        )?;
        // A server without the cursor font keeps its current cursor.
        let cursor = created.check().map_or(x11rb::NONE, |()| cursor);
        Ok(cursor)
    }

    fn release(&self, windows: &[OverlayWindow]) -> Result<()> {
        for window in windows {
            self.conn.destroy_window(window.window)?;
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
        self.conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
        self.conn.get_input_focus()?.reply()?;
        Ok(())
    }
}

/// The window covering one monitor, and what it shows.
struct OverlayWindow<'a> {
    window: Window,
    gc: Gcontext,
    frozen: &'a image::RgbaImage,
    /// The overlay alone, as premultiplied ARGB.
    overlay: Vec<u32>,
    scene: Option<Scene>,
}

impl<'a> OverlayWindow<'a> {
    fn create(x11: &X11, snapshot: &'a OutputSnapshot) -> Result<Self> {
        let output = &snapshot.logical;
        let window = x11.conn.generate_id()?;
        // No background, so mapping it does not flash before the first frame.
        x11.conn.create_window(
            x11.screen.root_depth,
            window,
            x11.screen.root,
            output.x as i16,
            output.y as i16,
            output.width as u16,
            output.height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            x11.screen.root_visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE),
        )?;
        x11.conn.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )?;
        let gc = x11.conn.generate_id()?;
        x11.conn
            .create_gc(gc, window, &CreateGCAux::new().graphics_exposures(0))?;
        Ok(Self {
            window,
            gc,
            frozen: &snapshot.image,
            overlay: vec![0; output.width as usize * output.height as usize],
            scene: None,
        })
    }

    /// Bring the window up to date with `scene`, sending only what changed.
    fn show(
        &mut self,
        x11: &X11,
        scene: Scene,
        toolbar: Option<&Pixmap>,
        label: Option<&Pixmap>,
        loupe: Option<&Pixmap>,
    ) -> Result<()> {
        for rect in scene::damage(self.scene.as_ref(), &scene) {
            scene::paint(&mut self.overlay, &scene, toolbar, label, loupe, rect);
            self.put(x11, rect)?;
        }
        self.scene = Some(scene);
        Ok(())
    }

    fn put(&self, x11: &X11, rect: Rect) -> Result<()> {
        let (width, height) = self.frozen.dimensions();
        let rect = rect.intersect(&Rect::new(0, 0, width as usize, height as usize));
        if rect.is_empty() {
            return Ok(());
        }
        let data = composite(self.frozen, &self.overlay, rect, x11.layout);
        let image = Image::new(
            (rect.x1 - rect.x0) as u16,
            (rect.y1 - rect.y0) as u16,
            ScanlinePad::Pad32,
            x11.screen.root_depth,
            BitsPerPixel::B32,
            ImageOrder::LsbFirst,
            Cow::Owned(data),
        )?;
        image.put(
            &x11.conn,
            self.window,
            self.gc,
            rect.x0 as i16,
            rect.y0 as i16,
        )?;
        Ok(())
    }
}

/// The server's core keyboard mapping.
struct Keyboard {
    min_keycode: u8,
    per_keycode: usize,
    keysyms: Vec<u32>,
}

impl Keyboard {
    fn load(conn: &RustConnection) -> Result<Self> {
        let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
        let reply = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        Ok(Self {
            min_keycode: min,
            per_keycode: usize::from(reply.keysyms_per_keycode),
            keysyms: reply.keysyms,
        })
    }

    /// The keysym of a key under the modifiers in `state`: bit 0 is Shift and
    /// bits 13 and 14 are the XKB layout group.  A level the key does not have
    /// falls back to the unshifted one, then to the first layout.
    fn keysym(&self, keycode: u8, state: u16) -> Keysym {
        let Some(row) = keycode
            .checked_sub(self.min_keycode)
            .map(|key| usize::from(key) * self.per_keycode)
            .and_then(|start| self.keysyms.get(start..start + self.per_keycode))
        else {
            return Keysym::NoSymbol;
        };
        let shift = usize::from(state & 1);
        let group = usize::from(state >> 13 & 3) * 2;
        [group + shift, group, shift, 0]
            .into_iter()
            .filter_map(|column| row.get(column).copied())
            .find(|&keysym| keysym != 0)
            .map_or(Keysym::NoSymbol, Keysym::new)
    }
}

fn retry_grab(device: &str, grab: impl Fn() -> Result<GrabStatus>) -> Result<()> {
    let deadline = Instant::now() + GRAB_TIMEOUT;
    loop {
        let status = grab()?;
        if status == GrabStatus::SUCCESS {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("could not grab the {device}; another program is holding it");
        }
        thread::sleep(GRAB_RETRY);
    }
}

/// The part of a monitor that is on the root window, if any.
fn clip_monitor(
    origin: (i32, i32),
    size: (i32, i32),
    root: (i32, i32),
) -> Option<((i32, i32), (u32, u32))> {
    let (x0, y0) = (origin.0.max(0), origin.1.max(0));
    let x1 = (origin.0 + size.0).min(root.0);
    let y1 = (origin.1 + size.1).min(root.1);
    (x1 > x0 && y1 > y0).then(|| ((x0, y0), ((x1 - x0) as u32, (y1 - y0) as u32)))
}

/// Whether a window is on the desktop being shown.  Unknown counts as yes, and
/// `u32::MAX` means the window is on every desktop.
fn on_current_desktop(window: Option<u32>, current: Option<u32>) -> bool {
    match (window, current) {
        (Some(window), Some(current)) => window == current || window == u32::MAX,
        _ => true,
    }
}

/// The integer UI scale for the `Xft.dpi` entry of an X resource database.
fn scale_from_resources(resources: &str) -> usize {
    resources
        .lines()
        .find_map(|line| line.strip_prefix("Xft.dpi:")?.trim().parse::<f64>().ok())
        .map_or(1, |dpi| (dpi / 96.0).round().clamp(1.0, 4.0) as usize)
}

/// Whether pixels are plain `0x00RRGGBB`, as on nearly every server.
fn is_rgb888(layout: PixelLayout) -> bool {
    layout.encode((u16::MAX, 0, 0)) == 0x00ff_0000
        && layout.encode((0, u16::MAX, 0)) == 0x0000_ff00
        && layout.encode((0, 0, u16::MAX)) == 0x0000_00ff
}

/// Convert little-endian 32-bit pixels to opaque RGBA.
fn decode_image(
    data: &[u8],
    layout: PixelLayout,
    width: u32,
    height: u32,
) -> Result<image::RgbaImage> {
    let rgb888 = is_rgb888(layout);
    let mut rgba = Vec::with_capacity(data.len());
    for pixel in data.as_chunks::<4>().0 {
        if rgb888 {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], u8::MAX]);
        } else {
            let pixel = u32::from_le_bytes(*pixel);
            let (r, g, b) = layout.decode(pixel);
            rgba.extend_from_slice(&[(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8, u8::MAX]);
        }
    }
    image::RgbaImage::from_raw(width, height, rgba).context("the X server sent a short image")
}

/// Blend the premultiplied ARGB `overlay` over the frozen screen inside `clip`,
/// as little-endian 32-bit pixels of the server's `layout`.
#[hotpath::measure]
fn composite(
    frozen: &image::RgbaImage,
    overlay: &[u32],
    clip: Rect,
    layout: PixelLayout,
) -> Vec<u8> {
    let rgb888 = is_rgb888(layout);
    let width = frozen.width() as usize;
    let mut out = Vec::with_capacity(clip.area() * 4);
    for y in clip.y0..clip.y1 {
        let row = y * width + clip.x0..y * width + clip.x1;
        let (under, _) = frozen.as_raw()[row.start * 4..row.end * 4].as_chunks::<4>();
        for (over, under) in overlay[row].iter().zip(under) {
            let [_, r, g, b] = blend(*over, [under[0], under[1], under[2]]).to_be_bytes();
            let pixel = if rgb888 {
                u32::from_be_bytes([0, r, g, b])
            } else {
                let wide = |channel: u8| u16::from(channel) * 257;
                layout.encode((wide(r), wide(g), wide(b)))
            };
            out.extend_from_slice(&pixel.to_le_bytes());
        }
    }
    out
}

/// The pointer as XFixes shows it: premultiplied ARGB rows of `size`, whose
/// top-left pixel is at `origin` in root coordinates.
struct CursorPicture {
    origin: (i32, i32),
    size: (u32, u32),
    pixels: Vec<u32>,
}

/// Blend `cursor` onto the snapshot of the monitor at `monitor` (its root
/// origin).  Whatever part of it lies off the monitor is dropped.
fn draw_cursor(image: &mut image::RgbaImage, monitor: (i32, i32), cursor: &CursorPicture) {
    let (width, height) = cursor.size;
    for (i, &over) in cursor
        .pixels
        .iter()
        .enumerate()
        .take((width * height) as usize)
    {
        let (cx, cy) = (i as u32 % width, i as u32 / width);
        let x = cursor.origin.0 + cx as i32 - monitor.0;
        let y = cursor.origin.1 + cy as i32 - monitor.1;
        let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
            continue;
        };
        if x >= image.width() || y >= image.height() || over >> 24 == 0 {
            continue;
        }
        let under = image.get_pixel_mut(x, y);
        let [_, r, g, b] = blend(over, [under[0], under[1], under[2]]).to_be_bytes();
        *under = image::Rgba([r, g, b, u8::MAX]);
    }
}

/// One premultiplied ARGB pixel over an opaque RGB one, as `0x00RRGGBB`.
fn blend(over: u32, under: [u8; 3]) -> u32 {
    let [alpha, r, g, b] = over.to_be_bytes();
    let keep = 255 - u32::from(alpha);
    let mix = |over: u8, under: u8| {
        (u32::from(over) + (u32::from(under) * keep + 127) / 255).min(255) as u8
    };
    u32::from_be_bytes([0, mix(r, under[0]), mix(g, under[1]), mix(b, under[2])])
}

/// The modifiers an X event's state holds.
fn key_modifiers(state: u16) -> KeyModifiers {
    KeyModifiers {
        shift: state & u16::from(KeyButMask::SHIFT) != 0,
        alt: state & u16::from(KeyButMask::MOD1) != 0,
        ctrl: state & u16::from(KeyButMask::CONTROL) != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::image::ColorComponent;

    fn layout(red: u32, green: u32, blue: u32) -> PixelLayout {
        let component = |mask| ColorComponent::from_mask(mask).unwrap();
        PixelLayout::new(component(red), component(green), component(blue))
    }

    fn rgb888() -> PixelLayout {
        layout(0x00ff_0000, 0x0000_ff00, 0x0000_00ff)
    }

    #[test]
    fn blends_the_overlay_over_the_frozen_screen() {
        assert_eq!(blend(0x0000_0000, [10, 20, 30]), 0x000a_141e);
        assert_eq!(blend(0xff11_2233, [10, 20, 30]), 0x0011_2233);
        // 60% black leaves 40% of the screen.
        assert_eq!(blend(0x9900_0000, [255, 100, 0]), 0x0066_2800);
    }

    #[test]
    fn the_cursor_is_drawn_where_the_pointer_is_on_each_monitor() {
        let grey = image::Rgba([10, 20, 30, 255]);
        // A 2x2 cursor whose top-left pixel is opaque red and the rest clear,
        // at root (99, 0): it hangs one pixel off the monitor's left edge.
        let cursor = CursorPicture {
            origin: (99, 0),
            size: (2, 2),
            pixels: vec![0x0000_0000, 0xffff_0000, 0x0000_0000, 0x8000_0080],
        };
        let mut screen = image::RgbaImage::from_pixel(3, 2, grey);
        draw_cursor(&mut screen, (100, 0), &cursor);
        assert_eq!(screen.get_pixel(0, 0), &image::Rgba([255, 0, 0, 255]));
        // Half-transparent blue over grey.
        assert_eq!(screen.get_pixel(0, 1), &image::Rgba([5, 10, 143, 255]));
        assert_eq!(screen.get_pixel(1, 0), &grey);
        assert_eq!(screen.get_pixel(2, 1), &grey);

        // A monitor the pointer is not on is left alone.
        let mut other = image::RgbaImage::from_pixel(3, 2, grey);
        draw_cursor(&mut other, (0, 0), &cursor);
        assert!(other.pixels().all(|p| *p == grey));
    }

    #[test]
    fn composites_only_the_clip() {
        let frozen =
            image::RgbaImage::from_fn(3, 2, |x, y| image::Rgba([x as u8 + 1, y as u8 + 1, 9, 255]));
        let mut overlay = vec![0u32; 6];
        overlay[4] = 0xffaa_bbcc;
        assert_eq!(
            composite(&frozen, &overlay, Rect::new(1, 1, 3, 2), rgb888()),
            [0xcc, 0xbb, 0xaa, 0, 9, 2, 3, 0]
        );
    }

    #[test]
    fn screen_pixels_survive_the_round_trip_in_any_layout() {
        let bgr = layout(0x0000_00ff, 0x0000_ff00, 0x00ff_0000);
        let deep = layout(0x3ff0_0000, 0x000f_fc00, 0x0000_03ff);
        let frozen =
            image::RgbaImage::from_fn(2, 1, |x, _| image::Rgba([200, 100 + x as u8, 3, 255]));
        for layout in [rgb888(), bgr, deep] {
            let data = composite(&frozen, &[0, 0], Rect::new(0, 0, 2, 1), layout);
            assert_eq!(decode_image(&data, layout, 2, 1).unwrap(), frozen);
        }
        assert!(decode_image(&[0; 4], rgb888(), 2, 1).is_err());
    }

    #[test]
    fn keycodes_map_through_shift_and_layout_group() {
        let (a, big_a) = (Keysym::a.raw(), Keysym::A.raw());
        let (cyrillic, big_cyrillic) = (Keysym::Cyrillic_ef.raw(), Keysym::Cyrillic_EF.raw());
        let keyboard = Keyboard {
            min_keycode: 8,
            per_keycode: 4,
            keysyms: vec![
                Keysym::Escape.raw(),
                0,
                0,
                0,
                a,
                big_a,
                cyrillic,
                big_cyrillic,
            ],
        };
        assert_eq!(keyboard.keysym(9, 0), Keysym::a);
        assert_eq!(keyboard.keysym(9, 1), Keysym::A);
        assert_eq!(keyboard.keysym(9, 1 << 13), Keysym::Cyrillic_ef);
        assert_eq!(keyboard.keysym(9, 1 << 13 | 1), Keysym::Cyrillic_EF);
        // Escape has one level, whatever is held.
        assert_eq!(keyboard.keysym(8, 1 << 13 | 1), Keysym::Escape);
        assert_eq!(keyboard.keysym(7, 0), Keysym::NoSymbol);
        assert_eq!(keyboard.keysym(200, 0), Keysym::NoSymbol);
    }

    #[test]
    fn reads_the_ui_scale_from_xft_dpi() {
        assert_eq!(scale_from_resources(""), 1);
        assert_eq!(
            scale_from_resources("Xcursor.size:\t24\nXft.dpi:\t192\n"),
            2
        );
        assert_eq!(scale_from_resources("Xft.dpi: 120"), 1);
        assert_eq!(scale_from_resources("Xft.dpi: 48"), 1);
        assert_eq!(scale_from_resources("Xft.dpi: big"), 1);
    }

    #[test]
    fn monitors_are_clipped_to_the_root_window() {
        let root = (1920, 1080);
        assert_eq!(
            clip_monitor((0, 0), (1920, 1080), root),
            Some(((0, 0), (1920, 1080)))
        );
        assert_eq!(
            clip_monitor((1000, 0), (1920, 1080), root),
            Some(((1000, 0), (920, 1080)))
        );
        assert_eq!(clip_monitor((1920, 0), (1920, 1080), root), None);
    }

    #[test]
    fn windows_on_other_desktops_are_not_visible() {
        assert!(on_current_desktop(Some(1), Some(1)));
        assert!(on_current_desktop(Some(u32::MAX), Some(1)));
        assert!(on_current_desktop(None, Some(1)));
        assert!(!on_current_desktop(Some(0), Some(1)));
    }
}
