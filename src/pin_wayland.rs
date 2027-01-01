//! The pin host on Wayland: each pin is a small layer surface on the
//! overlay layer, so it stays above every window, placed by its margins
//! from the output's top-left corner.
//!
//! The framed capture is written once into shared memory and never
//! redrawn: zoom only changes the size a viewport shows it at, and a move
//! only changes the margins.  Copy and Save read the pixels back from the
//! same memory, so a pin holds one copy of its capture.

use std::time::Duration;

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags, poll};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            PointerEvent, PointerEventKind, PointerHandler, cursor_shape::CursorShapeManager,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    backend::WaylandError,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};

use crate::pin::{self, Button, Inbox, Pin, PinCommand, PinRequest, Press};
use crate::selection::KeyModifiers;

const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;

/// Show `first`, then every pin the inbox hands over, until none is left.
pub fn run(first: PinRequest, mut inbox: Option<Inbox>) -> Result<()> {
    let conn = Connection::connect_to_env().context("failed to connect to Wayland")?;
    let (globals, mut queue) =
        registry_queue_init(&conn).context("failed to initialise Wayland registry")?;
    let qh = queue.handle();

    let frame = crate::load_runtime_appearance().colors.accent;
    let mut host = Host {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh).context("wl_compositor not available")?,
        layer_shell: LayerShell::bind(&globals, &qh).context("wlr-layer-shell not available")?,
        shm: Shm::bind(&globals, &qh).context("wl_shm not available")?,
        viewporter: globals.bind(&qh, 1..=1, ()).ok(),
        cursor_shape_manager: CursorShapeManager::bind(&globals, &qh).ok(),
        cursor: None,
        keyboard: None,
        pointer: None,
        modifiers: KeyModifiers::default(),
        focus: None,
        hover: None,
        wheel: 0.0,
        frame: u32::from_be_bytes([frame.3, frame.0, frame.1, frame.2]) | 0xff00_0000,
        pins: Vec::new(),
    };
    // The outputs' names arrive with the registry: place the pin after.
    queue
        .roundtrip(&mut host)
        .context("Wayland roundtrip error")?;
    host.show(first, &qh)?;

    loop {
        queue
            .dispatch_pending(&mut host)
            .context("Wayland dispatch error")?;
        if host.pins.is_empty() {
            // Stop answering before the last look, so a capture that
            // knocks later starts a host of its own instead of waiting.
            let Some(door) = inbox.as_mut() else { break };
            door.close();
            let late = door.take();
            inbox = None;
            if late.is_empty() {
                break;
            }
            for request in late {
                host.show(request, &qh)?;
            }
            continue;
        }
        queue.flush().context("Wayland flush error")?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let (wayland, knocked) = {
            let display = guard.connection_fd();
            let mut fds = vec![PollFd::new(&display, PollFlags::IN)];
            let door = inbox.as_ref().map(Inbox::fd);
            if let Some(door) = &door {
                fds.push(PollFd::new(door, PollFlags::IN));
            }
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(err).context("could not wait for the pins' events"),
            }
            let ready = |fd: &PollFd| !fd.revents().is_empty();
            (ready(&fds[0]), fds.get(1).is_some_and(ready))
        };
        if wayland {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err).context("Wayland read error"),
            }
        } else {
            drop(guard);
        }
        if knocked && let Some(door) = &inbox {
            for request in door.take() {
                host.show(request, &qh)?;
            }
        }
    }
    Ok(())
}

struct Host {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    /// Without one the pin shows at one image pixel a logical pixel and
    /// does not zoom.
    viewporter: Option<WpViewporter>,
    cursor_shape_manager: Option<CursorShapeManager>,
    cursor: Option<WpCursorShapeDeviceV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    modifiers: KeyModifiers,
    /// The pin the keyboard is on.
    focus: Option<wl_surface::WlSurface>,
    /// The pin the pointer is over, and where on it.
    hover: Option<(wl_surface::WlSurface, (f64, f64))>,
    wheel: f64,
    /// The frame's colour, 0xAARRGGBB.
    frame: u32,
    pins: Vec<Shown>,
}

/// A pin on screen.
struct Shown {
    pin: Pin,
    image: (u32, u32),
    layer: LayerSurface,
    pool: SlotPool,
    buffer: Buffer,
    viewport: Option<WpViewport>,
    shown: bool,
    requested_at: Option<Duration>,
}

impl Shown {
    fn surface(&self) -> &wl_surface::WlSurface {
        self.layer.wl_surface()
    }

    /// Its size on screen: the zoomed size, or the buffer's own without a
    /// viewport.
    fn size(&self) -> (u32, u32) {
        if self.viewport.is_some() {
            self.pin.size()
        } else {
            self.pin.buffer_size()
        }
    }

    /// Send its size and place; they apply with the next commit.
    fn place(&self) {
        let (w, h) = self.size();
        let (x, y) = self.pin.position();
        self.layer.set_size(w, h);
        self.layer.set_margin(y, 0, 0, x);
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(w as i32, h as i32);
        }
    }

    fn capture(&mut self) -> image::RgbaImage {
        let (w, h) = self.pin.buffer_size();
        let bytes = &self.pool.raw_data_mut(&self.buffer.slot())[..(w * h * 4) as usize];
        pin::read_framed(bytes, self.image, self.pin.border())
    }
}

impl Host {
    fn show(&mut self, request: PinRequest, qh: &QueueHandle<Self>) -> Result<()> {
        let PinRequest {
            placement,
            image,
            requested_at,
        } = request;
        let output = self.output_state.outputs().find(|output| {
            self.output_state
                .info(output)
                .is_some_and(|info| info.name.is_some() && info.name == placement.output)
        });
        let pin = Pin::new(image.dimensions(), &placement);
        let (w, h) = pin.buffer_size();
        let len = (w * h * 4) as usize;
        let mut pool = SlotPool::new(len.next_multiple_of(64), &self.shm)
            .context("could not share the pin's pixels")?;
        let (buffer, canvas) = pool
            .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
            .context("could not share the pin's pixels")?;
        pin::write_framed(&image, pin.border(), self.frame, &mut canvas[..len]);
        let dimensions = image.dimensions();
        // The pixels live in the shared memory from here on.
        drop(image);

        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("crabture-pin"),
            output.as_ref(),
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        // Measure the margins from the output's edge, not from the panels.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), qh, ()));
        let shown = Shown {
            pin,
            image: dimensions,
            layer,
            pool,
            buffer,
            viewport,
            shown: false,
            requested_at,
        };
        shown.place();
        shown.layer.commit();
        self.pins.push(shown);
        Ok(())
    }

    fn index(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.pins
            .iter()
            .position(|shown| shown.surface() == surface)
    }

    fn close(&mut self, idx: usize) {
        let shown = self.pins.remove(idx);
        if self.focus.as_ref() == Some(shown.surface()) {
            self.focus = None;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|(s, _)| s == shown.surface())
        {
            self.hover = None;
        }
        if let Some(viewport) = &shown.viewport {
            viewport.destroy();
        }
    }

    fn command(&mut self, idx: usize, command: PinCommand, anchor: Option<(f64, f64)>) {
        match command {
            PinCommand::Close => self.close(idx),
            PinCommand::Copy => pin::copy(&self.pins[idx].capture()),
            PinCommand::Save => pin::save(&self.pins[idx].capture()),
            PinCommand::ZoomIn | PinCommand::ZoomOut | PinCommand::ZoomReset => {
                let shown = &mut self.pins[idx];
                if shown.viewport.is_none() {
                    return;
                }
                let anchor = anchor.unwrap_or_else(|| shown.pin.center());
                if shown.pin.zoom_by(command, anchor) {
                    shown.place();
                    shown.layer.commit();
                }
            }
        }
    }

    fn set_cursor(&self, serial: u32, shape: Shape) {
        if let Some(device) = &self.cursor {
            device.set_shape(serial, shape);
        }
    }
}

impl CompositorHandler for Host {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(idx) = self.index(surface) {
            pin::presented(self.pins[idx].requested_at.take(), "wayland");
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Host {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Host {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(idx) = self.index(layer.wl_surface()) {
            self.close(idx);
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(idx) = self.index(layer.wl_surface()) else {
            return;
        };
        let shown = &mut self.pins[idx];
        if std::mem::replace(&mut shown.shown, true) {
            return;
        }
        let (w, h) = shown.pin.buffer_size();
        let surface = shown.surface().clone();
        if shown.buffer.attach_to(&surface).is_err() {
            return;
        }
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if shown.requested_at.is_some() {
            surface.frame(qh, surface.clone());
        }
        surface.commit();
    }
}

impl SeatHandler for Host {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(pointer) = self.seat_state.get_pointer(qh, &seat)
        {
            self.cursor = self
                .cursor_shape_manager
                .as_ref()
                .map(|manager| manager.get_shape_device(&pointer, qh));
            self.pointer = Some(pointer);
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
        }
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            self.cursor = None;
            pointer.release();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for Host {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.focus = Some(surface.clone());
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if self.focus.as_ref() == Some(surface) {
            self.focus = None;
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let Some(idx) = self.focus.as_ref().and_then(|surface| self.index(surface)) else {
            return;
        };
        if let Some(command) = pin::pin_key(event.keysym, self.modifiers) {
            self.command(idx, command, None);
        }
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.modifiers = KeyModifiers {
            shift: modifiers.shift,
            alt: modifiers.alt,
            ctrl: modifiers.ctrl,
        };
    }
}

impl PointerHandler for Host {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let Some(idx) = self.index(&event.surface) else {
                continue;
            };
            let local = event.position;
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    self.hover = Some((event.surface.clone(), local));
                    self.set_cursor(serial, Shape::Grab);
                }
                PointerEventKind::Leave { .. } => {
                    self.hover = None;
                    // A drag that left the pin ends: no release comes.
                    self.pins[idx].pin.release();
                }
                PointerEventKind::Motion { .. } => {
                    self.hover = Some((event.surface.clone(), local));
                    let shown = &mut self.pins[idx];
                    if shown.pin.motion(local) {
                        shown.place();
                        shown.layer.commit();
                    }
                }
                PointerEventKind::Press {
                    button,
                    time,
                    serial,
                } => {
                    let button = match button {
                        BTN_LEFT => Button::Left,
                        BTN_MIDDLE => Button::Middle,
                        _ => Button::Other,
                    };
                    match self.pins[idx].pin.press(button, local, time) {
                        Press::Drag => self.set_cursor(serial, Shape::Grabbing),
                        Press::Close => self.close(idx),
                        Press::Nothing => {}
                    }
                }
                PointerEventKind::Release { button, serial, .. } => {
                    if button == BTN_LEFT {
                        self.pins[idx].pin.release();
                        self.set_cursor(serial, Shape::Grab);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = crate::overlay::wheel_steps(&mut self.wheel, vertical);
                    let command = if steps > 0 {
                        PinCommand::ZoomIn
                    } else {
                        PinCommand::ZoomOut
                    };
                    for _ in 0..steps.unsigned_abs() {
                        self.command(idx, command, Some(local));
                    }
                }
            }
        }
    }
}

impl Dispatch<WpViewporter, ()> for Host {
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

impl Dispatch<WpViewport, ()> for Host {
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

impl ShmHandler for Host {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(Host);
delegate_output!(Host);
delegate_shm!(Host);
delegate_seat!(Host);
delegate_keyboard!(Host);
delegate_pointer!(Host);
delegate_layer!(Host);
delegate_registry!(Host);

impl ProvidesRegistryState for Host {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}
