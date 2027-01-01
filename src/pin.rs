//! Pinned screenshots: a capture kept on top of the screen in a small
//! window of its own, to move, zoom, copy or save until it is closed.
//!
//! This module holds what both front ends share: the request a capture
//! hands to the pin host, the pin's zoom and drag state, its keys, and the
//! pixels it shows.  The Wayland host lives in `pin_wayland`, the X11 one
//! in `x11::pin`.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use smithay_client_toolkit::seat::keyboard::Keysym;

use crate::selection::KeyModifiers;

/// The zoom levels `+` and `-` step through.
pub const ZOOM_STEPS: [f64; 11] = [
    0.25,
    1.0 / 3.0,
    0.5,
    2.0 / 3.0,
    1.0,
    1.5,
    2.0,
    3.0,
    4.0,
    6.0,
    8.0,
];

/// Two left presses this close in time close the pin.
pub const DOUBLE_CLICK_MS: u32 = 400;

/// ... and this close in logical pixels.
const DOUBLE_CLICK_SLOP: f64 = 4.0;

const MAGIC: &[u8; 8] = b"CRABPIN1";

/// Where a pin first shows: over the pixels it was captured from.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    /// The output it was captured on, by name.
    pub output: Option<String>,
    /// That output's top-left corner on the whole desktop, in logical
    /// pixels: X11 places windows on the root, not on an output.
    pub origin: (i32, i32),
    /// Its top-left corner, in the output's logical pixels.
    pub x: i32,
    pub y: i32,
    /// Image pixels per logical pixel (the output's scale).
    pub ratio: f64,
}

/// A capture to pin, as the capturing process hands it to the pin host.
#[derive(Clone, Debug, PartialEq)]
pub struct PinRequest {
    pub placement: Placement,
    pub image: image::RgbaImage,
    /// When the pin was asked for, on the monotonic clock, to time how
    /// long it takes to show.
    pub requested_at: Option<Duration>,
}

impl PinRequest {
    pub fn encode(&self) -> Vec<u8> {
        let name = self.placement.output.as_deref().unwrap_or("").as_bytes();
        let name = &name[..name.len().min(usize::from(u16::MAX))];
        let raw = self.image.as_raw();
        let mut bytes = Vec::with_capacity(MAGIC.len() + 46 + name.len() + raw.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.image.width().to_le_bytes());
        bytes.extend_from_slice(&self.image.height().to_le_bytes());
        bytes.extend_from_slice(&self.placement.origin.0.to_le_bytes());
        bytes.extend_from_slice(&self.placement.origin.1.to_le_bytes());
        bytes.extend_from_slice(&self.placement.x.to_le_bytes());
        bytes.extend_from_slice(&self.placement.y.to_le_bytes());
        bytes.extend_from_slice(&self.placement.ratio.to_le_bytes());
        let at = self.requested_at.map_or(0, |d| d.as_nanos() as u64);
        bytes.extend_from_slice(&at.to_le_bytes());
        bytes.push(u8::from(self.placement.output.is_some()));
        bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(raw);
        bytes
    }

    pub fn decode(mut bytes: Vec<u8>) -> Result<Self> {
        let mut at = 0;
        let mut take = |n: usize| -> Result<&[u8]> {
            let Some(part) = bytes.get(at..at + n) else {
                bail!("pin request is truncated");
            };
            at += n;
            Ok(part)
        };
        if take(MAGIC.len())? != MAGIC {
            bail!("not a pin request");
        }
        let u32_of = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
        let width = u32_of(take(4)?);
        let height = u32_of(take(4)?);
        let origin = (u32_of(take(4)?) as i32, u32_of(take(4)?) as i32);
        let x = u32_of(take(4)?) as i32;
        let y = u32_of(take(4)?) as i32;
        let ratio = f64::from_le_bytes(take(8)?.try_into().unwrap());
        let requested = u64::from_le_bytes(take(8)?.try_into().unwrap());
        let named = take(1)?[0] != 0;
        let len = usize::from(u16::from_le_bytes(take(2)?.try_into().unwrap()));
        let name = String::from_utf8_lossy(take(len)?).into_owned();
        let pixels = (width as usize) * (height as usize) * 4;
        take(pixels)?;
        let start = at - pixels;
        if bytes.len() != at {
            bail!("pin request has trailing bytes");
        }
        if !(ratio.is_finite() && ratio > 0.0) {
            bail!("pin request has no scale");
        }
        bytes.drain(..start);
        let Some(image) = image::RgbaImage::from_raw(width, height, bytes) else {
            bail!("pin request image does not fit its size");
        };
        Ok(Self {
            placement: Placement {
                output: named.then_some(name),
                origin,
                x,
                y,
                ratio,
            },
            image,
            requested_at: (requested != 0).then(|| Duration::from_nanos(requested)),
        })
    }
}

/// What a key or the wheel asks of a pin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinCommand {
    Close,
    Copy,
    Save,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

/// The pin's keys: Escape closes it, Ctrl+C copies it, Ctrl+S saves it,
/// `+` and `-` zoom and `0` goes back to its real size.
pub fn pin_key(keysym: Keysym, modifiers: KeyModifiers) -> Option<PinCommand> {
    match keysym {
        Keysym::Escape => Some(PinCommand::Close),
        Keysym::c | Keysym::C if modifiers.ctrl => Some(PinCommand::Copy),
        Keysym::s | Keysym::S if modifiers.ctrl => Some(PinCommand::Save),
        _ if modifiers.ctrl || modifiers.alt => None,
        Keysym::plus | Keysym::equal | Keysym::KP_Add => Some(PinCommand::ZoomIn),
        Keysym::minus | Keysym::underscore | Keysym::KP_Subtract => Some(PinCommand::ZoomOut),
        Keysym::_0 | Keysym::KP_0 => Some(PinCommand::ZoomReset),
        _ => None,
    }
}

/// A pointer button, as the pin tells them apart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Button {
    Left,
    Middle,
    Other,
}

/// What a press on the pin does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Press {
    /// Starts moving it.
    Drag,
    /// Closes it: a double-click or a middle click.
    Close,
    Nothing,
}

/// One pinned capture: its size, zoom and place, and the drag moving it.
///
/// Positions are in the output's logical pixels; `local` points are
/// relative to the pin's top-left corner.
#[derive(Clone, Debug, PartialEq)]
pub struct Pin {
    image: (u32, u32),
    ratio: f64,
    zoom: f64,
    position: (f64, f64),
    /// Where the pointer took hold of the pin, while it is being moved.
    drag: Option<(f64, f64)>,
    last_click: Option<(u32, (f64, f64))>,
}

impl Pin {
    /// A pin showing an `image`-sized capture, framed so that the capture
    /// sits exactly over the pixels it came from.
    pub fn new(image: (u32, u32), placement: &Placement) -> Self {
        let mut pin = Self {
            image: (image.0.max(1), image.1.max(1)),
            ratio: placement.ratio,
            zoom: 1.0,
            position: (0.0, 0.0),
            drag: None,
            last_click: None,
        };
        let inset = f64::from(pin.border()) / pin.ratio;
        pin.position = (
            f64::from(placement.x) - inset,
            f64::from(placement.y) - inset,
        );
        pin
    }

    #[cfg(test)]
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// The frame's width in image pixels: one logical pixel, rounded up.
    pub fn border(&self) -> u32 {
        (self.ratio.ceil() as u32).max(1)
    }

    /// The framed capture's size in image pixels.
    pub fn buffer_size(&self) -> (u32, u32) {
        let b = 2 * self.border();
        (self.image.0 + b, self.image.1 + b)
    }

    /// The pin's size on screen, in logical pixels.
    pub fn size(&self) -> (u32, u32) {
        let (w, h) = self.buffer_size();
        let side = |n: u32| ((f64::from(n) / self.ratio * self.zoom).round() as u32).max(1);
        (side(w), side(h))
    }

    /// Its top-left corner on the output, in logical pixels.
    pub fn position(&self) -> (i32, i32) {
        (
            self.position.0.round() as i32,
            self.position.1.round() as i32,
        )
    }

    /// Its middle, relative to its corner: where keyboard zoom centres.
    pub fn center(&self) -> (f64, f64) {
        let (w, h) = self.size();
        (f64::from(w) / 2.0, f64::from(h) / 2.0)
    }

    /// Zoom in, out or back to 1:1, keeping the pixel under `anchor` where
    /// it is.  False when the zoom is already at that end.
    pub fn zoom_by(&mut self, command: PinCommand, anchor: (f64, f64)) -> bool {
        let next = match command {
            PinCommand::ZoomIn => ZOOM_STEPS.iter().copied().find(|&z| z > self.zoom + 1e-9),
            PinCommand::ZoomOut => ZOOM_STEPS
                .iter()
                .rev()
                .copied()
                .find(|&z| z < self.zoom - 1e-9),
            PinCommand::ZoomReset => Some(1.0),
            _ => None,
        };
        let Some(zoom) = next.filter(|&z| (z - self.zoom).abs() > 1e-9) else {
            return false;
        };
        let keep = 1.0 - zoom / self.zoom;
        self.position.0 += anchor.0 * keep;
        self.position.1 += anchor.1 * keep;
        self.zoom = zoom;
        true
    }

    /// A press at `local`, `time` milliseconds into the pointer's clock.
    pub fn press(&mut self, button: Button, local: (f64, f64), time: u32) -> Press {
        match button {
            Button::Middle => Press::Close,
            Button::Other => Press::Nothing,
            Button::Left => {
                let double = self.last_click.is_some_and(|(then, at)| {
                    time.wrapping_sub(then) <= DOUBLE_CLICK_MS
                        && (at.0 - local.0).abs() <= DOUBLE_CLICK_SLOP
                        && (at.1 - local.1).abs() <= DOUBLE_CLICK_SLOP
                });
                if double {
                    self.last_click = None;
                    self.drag = None;
                    return Press::Close;
                }
                self.last_click = Some((time, local));
                self.drag = Some(local);
                Press::Drag
            }
        }
    }

    /// The pointer moved to `local`: while dragging, the pin follows it.
    /// True when the pin moved.
    pub fn motion(&mut self, local: (f64, f64)) -> bool {
        let Some(grip) = self.drag else {
            return false;
        };
        let before = self.position();
        self.position.0 += local.0 - grip.0;
        self.position.1 += local.1 - grip.1;
        self.position() != before
    }

    pub fn release(&mut self) {
        self.drag = None;
    }

    #[cfg(test)]
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Write `image` framed by `border` pixels of `frame` (0xAARRGGBB) into
/// `out` as little-endian ARGB8888, premultiplied, the layout both
/// `wl_shm` and 32-bit X11 images use.
pub fn write_framed(image: &image::RgbaImage, border: u32, frame: u32, out: &mut [u8]) {
    let (w, h) = (image.width(), image.height());
    let stride = (w + 2 * border) as usize * 4;
    let rows = (h + 2 * border) as usize;
    debug_assert_eq!(out.len(), stride * rows);
    let frame = premultiplied(frame).to_le_bytes();
    for (y, row) in out.chunks_exact_mut(stride).enumerate() {
        let inside = y >= border as usize && y < (border + h) as usize;
        if !inside {
            for px in row.as_chunks_mut::<4>().0 {
                *px = frame;
            }
            continue;
        }
        let b = border as usize * 4;
        let (left, rest) = row.split_at_mut(b);
        let (middle, right) = rest.split_at_mut(w as usize * 4);
        let sides = left.as_chunks_mut::<4>().0.iter_mut();
        for px in sides.chain(right.as_chunks_mut::<4>().0) {
            *px = frame;
        }
        let src_y = (y - border as usize) as u32;
        let src = &image.as_raw()[(src_y * w) as usize * 4..][..w as usize * 4];
        for (dst, &[r, g, b, a]) in middle
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0)
        {
            *dst = premultiplied(u32::from_be_bytes([a, r, g, b])).to_le_bytes();
        }
    }
}

/// The capture inside a buffer [`write_framed`] wrote, back as RGBA.
pub fn read_framed(buffer: &[u8], image: (u32, u32), border: u32) -> image::RgbaImage {
    let (w, h) = image;
    let stride = (w + 2 * border) as usize * 4;
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        let row =
            &buffer[(y + border) as usize * stride..][border as usize * 4..][..w as usize * 4];
        for &[b, g, r, a] in row.as_chunks::<4>().0 {
            let un = |c: u8| match a {
                0 => 0,
                255 => c,
                a => ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8,
            };
            out.extend_from_slice(&[un(r), un(g), un(b), a]);
        }
    }
    image::RgbaImage::from_raw(w, h, out).expect("the size matches the pixels")
}

fn premultiplied(argb: u32) -> u32 {
    let a = argb >> 24;
    if a == 255 {
        return argb;
    }
    let scale = |shift: u32| ((((argb >> shift) & 0xff) * a + 127) / 255) << shift;
    (a << 24) | scale(16) | scale(8) | scale(0)
}

/// Rows `rows` of `src` (`size`, 4 bytes a pixel) scaled to `to` by the
/// nearest pixel, appended to `out`.  The X11 pin draws its zoomed frame
/// a strip at a time with this, so a zoom never holds a whole scaled copy.
pub fn scale_rows(
    src: &[u8],
    size: (u32, u32),
    to: (u32, u32),
    rows: std::ops::Range<u32>,
    out: &mut Vec<u8>,
) {
    let (sw, sh) = size;
    let (dw, dh) = (to.0.max(1), to.1.max(1));
    let columns: Vec<usize> = (0..dw)
        .map(|x| ((u64::from(x) * u64::from(sw) / u64::from(dw)) as usize).min(sw as usize - 1) * 4)
        .collect();
    for y in rows {
        let sy = ((u64::from(y) * u64::from(sh) / u64::from(dh)) as usize).min(sh as usize - 1);
        let row = &src[sy * sw as usize * 4..][..sw as usize * 4];
        for &x in &columns {
            out.extend_from_slice(&row[x..x + 4]);
        }
    }
}

// ---------------------------------------------------------------------------
// Handing captures to the pin host
// ---------------------------------------------------------------------------

/// The host's socket for the desktop named by `wayland` (`WAYLAND_DISPLAY`)
/// or `display` (`DISPLAY`): one host a desktop, whatever its pins.
pub fn socket_name(wayland: Option<&str>, display: Option<&str>) -> String {
    let tag = match (wayland, display) {
        (Some(name), _) if name.starts_with("wayland-") => name.to_owned(),
        (Some(name), _) if !name.is_empty() => format!("wayland-{name}"),
        (_, Some(name)) if !name.is_empty() => format!("x11-{name}"),
        _ => return "crabture-pin.sock".into(),
    };
    let tag: String = tag
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '_' => c,
            _ => '_',
        })
        .collect();
    format!("crabture-pin-{tag}.sock")
}

/// One pin host's door: captures knock with the path of a request file.
pub struct Inbox {
    listener: UnixListener,
    path: PathBuf,
    open: bool,
}

impl Inbox {
    /// Take the socket at `path`.  `None` when another host is answering
    /// there; a socket left by a host that died is replaced.
    pub fn bind(path: &Path) -> Result<Option<Self>> {
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                if UnixStream::connect(path).is_ok() {
                    return Ok(None);
                }
                std::fs::remove_file(path).ok();
                UnixListener::bind(path).context("could not open the pin socket")?
            }
            Err(err) => return Err(err).context("could not open the pin socket"),
        };
        listener.set_nonblocking(true)?;
        Ok(Some(Self {
            listener,
            path: path.to_path_buf(),
            open: true,
        }))
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    /// Every request waiting at the door, read, acknowledged and deleted.
    pub fn take(&self) -> Vec<PinRequest> {
        let mut taken = Vec::new();
        while let Ok((stream, _)) = self.listener.accept() {
            if let Some(request) = answer(stream) {
                taken.push(request);
            }
        }
        taken
    }

    /// Stop answering: the socket goes, so a capture from now on starts a
    /// host of its own.  What already knocked can still be taken.
    pub fn close(&mut self) {
        if std::mem::take(&mut self.open) {
            std::fs::remove_file(&self.path).ok();
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.close();
    }
}

/// Knock at the host on `socket` with the request file at `request`.
/// True once the host has taken it.
pub fn deliver(socket: &Path, request: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;

    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let mut line = request.as_os_str().as_bytes().to_vec();
    line.push(b'\n');
    if stream.write_all(&line).is_err() || stream.set_read_timeout(Some(ANSWER_WAIT)).is_err() {
        return false;
    }
    let mut ack = [0];
    matches!(stream.read(&mut ack), Ok(1)) && ack == *ACK
}

/// How long either end waits for the other.
const ANSWER_WAIT: Duration = Duration::from_secs(1);

const ACK: &[u8; 1] = b"1";

/// Whether `path` names a request a capture wrote: the host deletes what it
/// takes, so it takes nothing else.
fn is_request_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("crabture-pin-") && name.ends_with(".req"))
}

/// Read one knock: the request it names, acknowledged and deleted.
fn answer(stream: UnixStream) -> Option<PinRequest> {
    use std::os::unix::ffi::OsStrExt;

    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(ANSWER_WAIT)).ok()?;
    let mut reader = BufReader::new(&stream);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).ok()?;
    let path = Path::new(std::ffi::OsStr::from_bytes(line.strip_suffix(b"\n")?));
    if !is_request_file(path) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    std::fs::remove_file(path).ok();
    let request = PinRequest::decode(bytes).ok()?;
    (&stream).write_all(ACK).ok()?;
    Some(request)
}

/// Where the host's socket and the requests live: the user's own runtime
/// directory, which nobody else can open.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

fn socket_path() -> PathBuf {
    let var = |name| std::env::var(name).ok();
    runtime_dir().join(socket_name(
        var("WAYLAND_DISPLAY").as_deref(),
        var("DISPLAY").as_deref(),
    ))
}

/// Now, on the clock every process on the machine shares.
pub fn monotonic() -> Duration {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// Pin `request`: hand it to the host already showing pins on this
/// desktop, or start one in the background.
pub fn send(request: &PinRequest) -> Result<()> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);

    let file = runtime_dir().join(format!(
        "crabture-pin-{}-{}.req",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&file, request.encode()).context("could not hand the capture to a pin")?;
    if deliver(&socket_path(), &file) {
        return Ok(());
    }
    let stderr = if crate::perf::enabled() {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    };
    std::process::Command::new(std::env::current_exe().context("could not find own executable")?)
        .arg("--__pin-host")
        .arg(&file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .spawn()
        .context("could not start the pin host")?;
    Ok(())
}

/// The pin host (`--__pin-host`): shows the capture in `first`, then every
/// other one handed over, until the last pin closes.
pub fn host(first: &Path) -> Result<()> {
    let socket = socket_path();
    let inbox = match Inbox::bind(&socket) {
        Ok(Some(inbox)) => Some(inbox),
        // A host started at the same moment won the socket.
        Ok(None) if deliver(&socket, first) => return Ok(()),
        // Pins still show without a socket: later captures start a host.
        _ => None,
    };
    let bytes = std::fs::read(first).context("could not read the capture to pin")?;
    std::fs::remove_file(first).ok();
    let request = PinRequest::decode(bytes)?;
    if crate::detect_backend()? == crate::Backend::X11 {
        crate::x11::pin::run(request, inbox)
    } else {
        crate::pin_wayland::run(request, inbox)
    }
}

/// Ctrl+C on a pin.
pub fn copy(image: &image::RgbaImage) {
    match crate::copy_to_clipboard(image) {
        Ok(()) => crate::notify("Screenshot copied", "Image copied to clipboard"),
        Err(err) => eprintln!("crabture: could not copy the pin: {err:#}"),
    }
}

/// Ctrl+S on a pin: saved where and how a capture would be.
pub fn save(image: &image::RgbaImage) {
    let preferences = crate::load_graphical_preferences().unwrap_or_default();
    let dir = crate::graphical_save_dir(preferences.location);
    std::fs::create_dir_all(&dir).ok();
    match crate::save_to_file(image, &dir, preferences.format.as_str()) {
        Ok(path) => {
            crate::notify("Screenshot saved", &format!("Saved to {}", path.display()));
            crate::spawn_after_save(&path);
        }
        Err(err) => eprintln!("crabture: could not save the pin: {err:#}"),
    }
}

/// Report how long the pin took to show, with `CRABTURE_PERF` set.
pub fn presented(requested_at: Option<Duration>, surface: &str) {
    if let Some(at) = requested_at
        && crate::perf::enabled()
    {
        crate::perf::emit("pin-to-present", surface, monotonic().saturating_sub(at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placement(ratio: f64) -> Placement {
        Placement {
            output: Some("DP-1".into()),
            origin: (1920, 0),
            x: 100,
            y: 50,
            ratio,
        }
    }

    fn image(w: u32, h: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([x as u8, y as u8, 7, 255]))
    }

    #[test]
    fn a_pin_request_survives_the_trip_to_the_host() {
        let request = PinRequest {
            placement: placement(1.5),
            image: image(3, 2),
            requested_at: Some(Duration::from_nanos(123_456_789)),
        };
        assert_eq!(PinRequest::decode(request.encode()).unwrap(), request);

        let unnamed = PinRequest {
            placement: Placement {
                output: None,
                origin: (-1280, -40),
                x: -20,
                y: 0,
                ratio: 1.0,
            },
            image: image(1, 1),
            requested_at: None,
        };
        assert_eq!(PinRequest::decode(unnamed.encode()).unwrap(), unnamed);
    }

    #[test]
    fn a_damaged_pin_request_is_refused() {
        let request = PinRequest {
            placement: placement(1.0),
            image: image(2, 2),
            requested_at: None,
        };
        let mut bytes = request.encode();
        bytes.pop();
        assert!(PinRequest::decode(bytes).is_err());
        let mut bytes = request.encode();
        bytes.push(0);
        assert!(PinRequest::decode(bytes).is_err());
        assert!(PinRequest::decode(b"CRABCLIP".to_vec()).is_err());
    }

    #[test]
    fn a_new_pin_covers_the_pixels_it_was_captured_from() {
        let pin = Pin::new((200, 100), &placement(2.0));
        // A 2-pixel frame at scale 2 is one logical pixel outside the capture.
        assert_eq!(pin.border(), 2);
        assert_eq!(pin.buffer_size(), (204, 104));
        assert_eq!(pin.size(), (102, 52));
        assert_eq!(pin.position(), (99, 49));
        assert_eq!(pin.zoom(), 1.0);

        let fractional = Pin::new((150, 150), &placement(1.5));
        assert_eq!(fractional.border(), 2);
        assert_eq!(fractional.size(), (103, 103));
    }

    #[test]
    fn zooming_steps_and_keeps_the_pixel_under_the_pointer() {
        let mut pin = Pin::new((100, 100), &placement(1.0));
        let before = pin.position();
        assert!(pin.zoom_by(PinCommand::ZoomIn, (10.0, 20.0)));
        assert_eq!(pin.zoom(), 1.5);
        assert_eq!(pin.size(), (153, 153));
        // The pixel 10, 20 into the pin stays under the pointer.
        assert_eq!(pin.position(), (before.0 - 5, before.1 - 10));

        assert!(pin.zoom_by(PinCommand::ZoomReset, (15.0, 30.0)));
        assert_eq!(pin.zoom(), 1.0);
        assert_eq!(pin.position(), before);
        assert!(!pin.zoom_by(PinCommand::ZoomReset, (0.0, 0.0)));

        for _ in 0..4 {
            pin.zoom_by(PinCommand::ZoomOut, (0.0, 0.0));
        }
        assert_eq!(pin.zoom(), 0.25);
        assert!(!pin.zoom_by(PinCommand::ZoomOut, (0.0, 0.0)));
        while pin.zoom_by(PinCommand::ZoomIn, (0.0, 0.0)) {}
        assert_eq!(pin.zoom(), 8.0);
        assert_eq!(pin.position(), before);
    }

    #[test]
    fn dragging_moves_the_pin_with_the_pointer() {
        let mut pin = Pin::new((100, 100), &placement(1.0));
        let start = pin.position();
        assert!(!pin.motion((50.0, 50.0)));
        assert_eq!(pin.press(Button::Left, (10.0, 10.0), 1000), Press::Drag);
        assert!(pin.is_dragging());
        // The pointer is now 20 right and 5 down of where it took hold.
        assert!(pin.motion((30.0, 15.0)));
        assert_eq!(pin.position(), (start.0 + 20, start.1 + 5));
        // The pin moved under the pointer: the same spot is now local 10, 10.
        assert!(!pin.motion((10.0, 10.0)));
        pin.release();
        assert!(!pin.is_dragging());
        assert!(!pin.motion((90.0, 90.0)));
    }

    #[test]
    fn a_double_click_or_a_middle_click_closes_the_pin() {
        let mut pin = Pin::new((100, 100), &placement(1.0));
        assert_eq!(pin.press(Button::Left, (10.0, 10.0), 1000), Press::Drag);
        pin.release();
        assert_eq!(pin.press(Button::Left, (12.0, 11.0), 1300), Press::Close);

        // Too slow, or too far apart, is two drags.
        assert_eq!(pin.press(Button::Left, (10.0, 10.0), 2000), Press::Drag);
        assert_eq!(pin.press(Button::Left, (10.0, 10.0), 2500), Press::Drag);
        assert_eq!(pin.press(Button::Left, (30.0, 10.0), 2600), Press::Drag);

        assert_eq!(pin.press(Button::Middle, (0.0, 0.0), 9000), Press::Close);
        assert_eq!(pin.press(Button::Other, (0.0, 0.0), 9100), Press::Nothing);
    }

    #[test]
    fn the_pin_keys_close_copy_save_and_zoom() {
        let none = KeyModifiers::default();
        let ctrl = KeyModifiers { ctrl: true, ..none };
        assert_eq!(pin_key(Keysym::Escape, none), Some(PinCommand::Close));
        assert_eq!(pin_key(Keysym::c, ctrl), Some(PinCommand::Copy));
        assert_eq!(pin_key(Keysym::s, ctrl), Some(PinCommand::Save));
        assert_eq!(pin_key(Keysym::c, none), None);
        assert_eq!(pin_key(Keysym::plus, none), Some(PinCommand::ZoomIn));
        assert_eq!(pin_key(Keysym::equal, none), Some(PinCommand::ZoomIn));
        assert_eq!(pin_key(Keysym::KP_Add, none), Some(PinCommand::ZoomIn));
        assert_eq!(pin_key(Keysym::minus, none), Some(PinCommand::ZoomOut));
        assert_eq!(pin_key(Keysym::_0, none), Some(PinCommand::ZoomReset));
        assert_eq!(pin_key(Keysym::_0, ctrl), None);
    }

    #[test]
    fn the_frame_surrounds_the_capture_and_reads_back_without_it() {
        let mut img = image(3, 2);
        img.put_pixel(1, 1, image::Rgba([200, 100, 50, 128]));
        let border = 2;
        let mut buffer = vec![0; 7 * 6 * 4];
        write_framed(&img, border, 0xff11_2233, &mut buffer);
        let px = |x: usize, y: usize| {
            u32::from_le_bytes(buffer[(y * 7 + x) * 4..][..4].try_into().unwrap())
        };
        assert_eq!(px(0, 0), 0xff11_2233);
        assert_eq!(px(1, 3), 0xff11_2233);
        assert_eq!(px(6, 5), 0xff11_2233);
        // The capture's 0, 0 is RGB 0, 0, 7.
        assert_eq!(px(2, 2), 0xff00_0007);
        // Translucent pixels are premultiplied.
        assert_eq!(px(3, 3), 0x8064_3219);

        let back = read_framed(&buffer, (3, 2), border);
        assert_eq!(back.get_pixel(0, 0), img.get_pixel(0, 0));
        assert_eq!(back.get_pixel(2, 1), img.get_pixel(2, 1));
        let [r, g, b, a] = back.get_pixel(1, 1).0;
        assert_eq!(a, 128);
        for (got, want) in [(r, 200u8), (g, 100), (b, 50)] {
            assert!(got.abs_diff(want) <= 1, "{got} vs {want}");
        }
    }

    #[test]
    fn scaling_picks_the_nearest_pixel_a_strip_at_a_time() {
        // A 2x2 source of four distinct pixels.
        let src: Vec<u8> = (0..4u8).flat_map(|i| [i, i, i, 255]).collect();
        let mut up = Vec::new();
        scale_rows(&src, (2, 2), (4, 4), 0..4, &mut up);
        let at = |buf: &[u8], w: usize, x: usize, y: usize| buf[(y * w + x) * 4];
        assert_eq!(at(&up, 4, 0, 0), 0);
        assert_eq!(at(&up, 4, 1, 1), 0);
        assert_eq!(at(&up, 4, 2, 0), 1);
        assert_eq!(at(&up, 4, 3, 3), 3);
        assert_eq!(at(&up, 4, 0, 2), 2);

        let mut strip = Vec::new();
        scale_rows(&src, (2, 2), (4, 4), 2..3, &mut strip);
        assert_eq!(strip, up[2 * 16..3 * 16]);

        let mut down = Vec::new();
        scale_rows(&src, (2, 2), (1, 1), 0..1, &mut down);
        assert_eq!(down, [0, 0, 0, 255]);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crabture-pin-test-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn each_desktop_has_its_own_pin_host() {
        assert_eq!(
            socket_name(Some("wayland-1"), Some(":0")),
            "crabture-pin-wayland-1.sock"
        );
        assert_eq!(
            socket_name(None, Some(":0.0")),
            "crabture-pin-x11-_0.0.sock"
        );
        assert_eq!(
            socket_name(Some("/run/user/1000/wayland-0"), None),
            "crabture-pin-wayland-_run_user_1000_wayland-0.sock"
        );
        assert_eq!(socket_name(None, None), "crabture-pin.sock");
    }

    #[test]
    fn a_running_host_takes_a_capture_handed_to_it() {
        let dir = scratch("deliver");
        let socket = dir.join("pin.sock");
        let inbox = Inbox::bind(&socket).unwrap().expect("nobody else is there");
        let request = PinRequest {
            placement: placement(1.0),
            image: image(2, 2),
            requested_at: None,
        };
        let file = dir.join("crabture-pin-1.req");
        std::fs::write(&file, request.encode()).unwrap();

        let knock = {
            let (socket, file) = (socket.clone(), file.clone());
            std::thread::spawn(move || deliver(&socket, &file))
        };
        let mut taken = Vec::new();
        while taken.is_empty() {
            taken = inbox.take();
        }
        assert!(knock.join().unwrap());
        assert_eq!(taken, [request]);
        assert!(!file.exists(), "the host deletes what it took");
        // A second host finds this one answering.
        assert!(Inbox::bind(&socket).unwrap().is_none());
    }

    #[test]
    fn a_closed_or_dead_host_takes_nothing() {
        let dir = scratch("dead");
        let socket = dir.join("pin.sock");
        let file = dir.join("crabture-pin-2.req");
        std::fs::write(&file, b"whatever").unwrap();
        assert!(!deliver(&socket, &file), "no host at all");

        let mut inbox = Inbox::bind(&socket).unwrap().unwrap();
        inbox.close();
        assert!(!socket.exists());
        assert!(!deliver(&socket, &file));
        assert!(file.exists(), "the request waits for the next host");

        // A socket whose host died is taken over.
        let stale = UnixListener::bind(&socket).unwrap();
        drop(stale);
        assert!(socket.exists());
        assert!(Inbox::bind(&socket).unwrap().is_some());
    }

    #[test]
    fn the_host_only_takes_pin_requests() {
        let dir = scratch("other");
        let socket = dir.join("pin.sock");
        let inbox = Inbox::bind(&socket).unwrap().unwrap();
        let other = dir.join("notes.txt");
        std::fs::write(&other, b"keep me").unwrap();
        let knock = {
            let (socket, other) = (socket.clone(), other.clone());
            std::thread::spawn(move || deliver(&socket, &other))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(inbox.take().is_empty());
        assert!(!knock.join().unwrap());
        assert!(other.exists());
    }
}
