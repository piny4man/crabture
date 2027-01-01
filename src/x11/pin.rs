//! The pin host on an X11 server: each pin is a small undecorated window
//! that asks the window manager to keep it above the others.
//!
//! A managed window, not an override-redirect one, so the window manager
//! gives it the keyboard when it is clicked.  The framed capture is kept
//! in the layout the server draws, and a zoomed pin is scaled a strip at
//! a time as it is drawn.

use std::borrow::Cow;
use std::collections::HashMap;
use std::os::fd::AsFd;

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags, poll};
use x11rb::connection::Connection as _;
use x11rb::image::{BitsPerPixel, Image, ImageOrder, ScanlinePad};
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, EventMask, Gcontext, InputFocus, PropMode, StackMode, Window, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use super::{Keyboard, X11, is_rgb888, key_modifiers};
use crate::pin::{self, Button, Inbox, Pin, PinCommand, PinRequest, Press};

/// Rows drawn a request at a time when the pin is zoomed.
const STRIP_ROWS: u32 = 64;

/// Show `first`, then every pin the inbox hands over, until none is left.
pub fn run(first: PinRequest, mut inbox: Option<Inbox>) -> Result<()> {
    let x11 = X11::connect()?;
    let frame = crate::load_runtime_appearance().colors.accent;
    let mut host = Host {
        atoms: Atoms::intern(&x11)?,
        keyboard: Keyboard::load(&x11.conn)?,
        frame: u32::from_be_bytes([0xff, frame.0, frame.1, frame.2]),
        pins: HashMap::new(),
        x11,
    };
    host.show(first)?;

    loop {
        while let Some(event) = host.x11.conn.poll_for_event()? {
            host.handle(event)?;
        }
        host.x11.conn.flush()?;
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
                host.show(request)?;
            }
            continue;
        }
        let knocked = {
            let display = host.x11.conn.stream().as_fd();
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
            fds.get(1).is_some_and(|fd| !fd.revents().is_empty())
        };
        if knocked && let Some(door) = &inbox {
            for request in door.take() {
                host.show(request)?;
            }
        }
    }
    Ok(())
}

struct Atoms {
    protocols: u32,
    delete_window: u32,
    state: u32,
    above: u32,
    skip_taskbar: u32,
    skip_pager: u32,
    window_type: u32,
    utility: u32,
    motif_hints: u32,
}

impl Atoms {
    fn intern(x11: &X11) -> Result<Self> {
        Ok(Self {
            protocols: x11.atom("WM_PROTOCOLS")?,
            delete_window: x11.atom("WM_DELETE_WINDOW")?,
            state: x11.atom("_NET_WM_STATE")?,
            above: x11.atom("_NET_WM_STATE_ABOVE")?,
            skip_taskbar: x11.atom("_NET_WM_STATE_SKIP_TASKBAR")?,
            skip_pager: x11.atom("_NET_WM_STATE_SKIP_PAGER")?,
            window_type: x11.atom("_NET_WM_WINDOW_TYPE")?,
            utility: x11.atom("_NET_WM_WINDOW_TYPE_UTILITY")?,
            motif_hints: x11.atom("_MOTIF_WM_HINTS")?,
        })
    }
}

struct Host {
    x11: X11,
    atoms: Atoms,
    keyboard: Keyboard,
    /// The frame's colour, 0xAARRGGBB.
    frame: u32,
    pins: HashMap<Window, Shown>,
}

/// A pin on screen.
struct Shown {
    pin: Pin,
    image: (u32, u32),
    /// The output's corner on the root window.
    origin: (i32, i32),
    gc: Gcontext,
    /// The framed capture, premultiplied ARGB8888: what Copy and Save read.
    framed: Vec<u8>,
    requested_at: Option<std::time::Duration>,
}

impl Shown {
    /// Where it sits on the root window.
    fn root_position(&self) -> (i32, i32) {
        let (x, y) = self.pin.position();
        (self.origin.0 + x, self.origin.1 + y)
    }

    /// A point on the root window, relative to the pin's corner.
    fn local(&self, root: (i16, i16)) -> (f64, f64) {
        let (x, y) = self.root_position();
        (
            f64::from(i32::from(root.0) - x),
            f64::from(i32::from(root.1) - y),
        )
    }

    fn capture(&self) -> image::RgbaImage {
        pin::read_framed(&self.framed, self.image, self.pin.border())
    }
}

impl Host {
    fn show(&mut self, request: PinRequest) -> Result<()> {
        let PinRequest {
            placement,
            image,
            requested_at,
        } = request;
        let pin = Pin::new(image.dimensions(), &placement);
        let (bw, bh) = pin.buffer_size();
        let mut framed = vec![0; (bw * bh * 4) as usize];
        pin::write_framed(&image, pin.border(), self.frame, &mut framed);
        let dimensions = image.dimensions();
        drop(image);

        let conn = &self.x11.conn;
        let screen = &self.x11.screen;
        let window = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let shown = Shown {
            pin,
            image: dimensions,
            origin: placement.origin,
            gc,
            framed,
            requested_at,
        };
        let (x, y) = shown.root_position();
        let (w, h) = shown.pin.size();
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().background_pixel(0).event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        )?;
        conn.create_gc(gc, window, &CreateGCAux::new())?;

        let atoms = &self.atoms;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.protocols,
            AtomEnum::ATOM,
            &[atoms.delete_window],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.state,
            AtomEnum::ATOM,
            &[atoms.above, atoms.skip_taskbar, atoms.skip_pager],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.window_type,
            AtomEnum::ATOM,
            &[atoms.utility],
        )?;
        // Flags: decorations given; decorations: none.
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.motif_hints,
            atoms.motif_hints,
            &[2, 0, 0, 0, 0],
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"crabture-pin\0crabture\0",
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"crabture pin",
        )?;
        // Ask the window manager to keep it where it was captured.
        let mut hints = WmSizeHints::new();
        hints.position = Some((WmSizeHintsSpecification::UserSpecified, x, y));
        hints.size = Some((WmSizeHintsSpecification::UserSpecified, w as i32, h as i32));
        hints.set_normal_hints(conn, window)?;
        conn.map_window(window)?;
        self.pins.insert(window, shown);
        Ok(())
    }

    fn close(&mut self, window: Window) -> Result<()> {
        if let Some(shown) = self.pins.remove(&window) {
            self.x11.conn.free_gc(shown.gc)?;
            self.x11.conn.destroy_window(window)?;
        }
        Ok(())
    }

    /// Draw the whole pin, scaled to its zoom.
    fn draw(&mut self, window: Window) -> Result<()> {
        let Some(shown) = self.pins.get_mut(&window) else {
            return Ok(());
        };
        let x11 = &self.x11;
        let size = shown.pin.buffer_size();
        let to = shown.pin.size();
        let rgb = is_rgb888(x11.layout);
        let mut strip = Vec::new();
        let mut top = 0;
        while top < to.1 {
            let rows = top..(top + STRIP_ROWS).min(to.1);
            strip.clear();
            pin::scale_rows(&shown.framed, size, to, rows.clone(), &mut strip);
            if !rgb {
                for px in strip.as_chunks_mut::<4>().0 {
                    let [b, g, r, _] = *px;
                    let wide = |c: u8| u16::from(c) * 257;
                    *px = x11.layout.encode((wide(r), wide(g), wide(b))).to_le_bytes();
                }
            }
            let image = Image::new(
                to.0 as u16,
                rows.len() as u16,
                ScanlinePad::Pad32,
                x11.screen.root_depth,
                BitsPerPixel::B32,
                ImageOrder::LsbFirst,
                Cow::Borrowed(&strip),
            )?;
            image.put(&x11.conn, window, shown.gc, 0, top as i16)?;
            top = rows.end;
        }
        pin::presented(shown.requested_at.take(), "x11");
        Ok(())
    }

    /// Send the pin's place and size to the server.
    fn place(&self, window: Window) -> Result<()> {
        let Some(shown) = self.pins.get(&window) else {
            return Ok(());
        };
        let (x, y) = shown.root_position();
        let (w, h) = shown.pin.size();
        self.x11.conn.configure_window(
            window,
            &ConfigureWindowAux::new().x(x).y(y).width(w).height(h),
        )?;
        Ok(())
    }

    fn command(
        &mut self,
        window: Window,
        command: PinCommand,
        anchor: Option<(f64, f64)>,
    ) -> Result<()> {
        let Some(shown) = self.pins.get_mut(&window) else {
            return Ok(());
        };
        match command {
            PinCommand::Close => self.close(window)?,
            PinCommand::Copy => pin::copy(&shown.capture()),
            PinCommand::Save => pin::save(&shown.capture()),
            PinCommand::ZoomIn | PinCommand::ZoomOut | PinCommand::ZoomReset => {
                let anchor = anchor.unwrap_or_else(|| shown.pin.center());
                if shown.pin.zoom_by(command, anchor) {
                    self.place(window)?;
                    // A pin that only shrinks gets no Expose.
                    self.draw(window)?;
                }
            }
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Expose(event) if event.count == 0 => self.draw(event.window)?,
            Event::ButtonPress(event) => {
                let Some(shown) = self.pins.get_mut(&event.event) else {
                    return Ok(());
                };
                let local = shown.local((event.root_x, event.root_y));
                let button = match event.detail {
                    1 => Button::Left,
                    2 => Button::Middle,
                    4 | 5 => {
                        let command = if event.detail == 4 {
                            PinCommand::ZoomIn
                        } else {
                            PinCommand::ZoomOut
                        };
                        return self.command(event.event, command, Some(local));
                    }
                    _ => Button::Other,
                };
                match shown.pin.press(button, local, event.time) {
                    Press::Drag => {
                        let conn = &self.x11.conn;
                        conn.set_input_focus(InputFocus::PARENT, event.event, event.time)?;
                        conn.configure_window(
                            event.event,
                            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                        )?;
                    }
                    Press::Close => self.close(event.event)?,
                    Press::Nothing => {}
                }
            }
            Event::MotionNotify(event) => {
                let Some(shown) = self.pins.get_mut(&event.event) else {
                    return Ok(());
                };
                let local = shown.local((event.root_x, event.root_y));
                if shown.pin.motion(local) {
                    self.place(event.event)?;
                }
            }
            Event::ButtonRelease(event) if event.detail == 1 => {
                if let Some(shown) = self.pins.get_mut(&event.event) {
                    shown.pin.release();
                }
            }
            Event::KeyPress(event) => {
                let keysym = self.keyboard.keysym(event.detail, event.state.into());
                if let Some(command) = pin::pin_key(keysym, key_modifiers(event.state.into())) {
                    self.command(event.event, command, None)?;
                }
            }
            Event::ClientMessage(event) => self.client_message(event)?,
            Event::MappingNotify(_) => self.keyboard = Keyboard::load(&self.x11.conn)?,
            Event::DestroyNotify(event) => {
                self.pins.remove(&event.window);
            }
            _ => {}
        }
        Ok(())
    }

    fn client_message(&mut self, event: ClientMessageEvent) -> Result<()> {
        if event.type_ == self.atoms.protocols
            && event.format == 32
            && event.data.as_data32()[0] == self.atoms.delete_window
        {
            self.close(event.window)?;
        }
        Ok(())
    }
}
