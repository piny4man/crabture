use anyhow::{Context, Result, anyhow, bail};
use arboard::{Clipboard, ImageData};
use clap::Parser;
use dialoguer::{Input, Select, theme::ColorfulTheme};
use notify_rust::Notification;
use std::os::unix::process::CommandExt;
use std::{
    borrow::Cow,
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::OnceLock,
    thread::{self, sleep},
    time::Duration,
};
use time::OffsetDateTime;
use xcap::{Monitor, Window};

mod after;
mod appearance;
mod clipboard;
mod editor;
mod frame;
mod history;
mod lettering;
mod loupe;
mod open;
mod overlay;
mod perf;
mod pin;
mod pin_wayland;
mod redact;
mod render;
mod scene;
mod selection;
mod session;
mod x11;

use frame::{FrozenFrame, RawFrame};
use libwayshot_xcap::{WayshotConnection, output::OutputInfo};
use open::{CaptureSignal, OpenGate};
use selection::LastRegion;
use session::{
    AreaSelection, CaptureSession, FullScreenSelection, GraphicalFormat, GraphicalPreferences,
    OutputDestination, QuickMode, SaveLocationChoice, SessionCommand, SessionOutcome,
    WindowSelection,
};
use x11::{Outcome, Purpose, X11};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Standalone screenshot tool — no external dependencies required",
    long_about = "Standalone screenshot tool — no external dependencies required\n\nRun without arguments to open the graphical screenshot UI. Explicit direct-capture commands such as --instant, --monitor, --select, and --region remain available for automation. Use --menu for the legacy terminal menu."
)]
struct Cli {
    /// Take immediate full-screen shot (no UI)
    #[arg(long)]
    instant: bool,

    /// Capture a specific monitor by index (1-based)
    #[arg(long)]
    monitor: Option<usize>,

    /// Fast immediate area capture with cursor
    #[arg(long)]
    select: bool,

    /// Capture a region by coordinates: x,y,WxH (e.g. 100,200,800x600)
    #[arg(long)]
    region: Option<String>,

    /// Capture the area captured last again, on the same monitor
    #[arg(long)]
    last_region: bool,

    /// Screenshot directory (default: XDG_SCREENSHOTS_DIR or ~/Pictures)
    dir: Option<PathBuf>,

    /// Image format: png or jpg
    #[arg(long, default_value = "png")]
    format: String,

    /// Copy to clipboard instead of saving to file
    #[arg(long)]
    copy: bool,

    /// List available monitors and exit
    #[arg(long)]
    list_monitors: bool,

    /// Show the legacy terminal menu instead of the graphical screenshot UI
    #[arg(long)]
    menu: bool,

    /// Pick a color from the frozen screen: print it as #rrggbb and copy it
    #[arg(long)]
    pick_color: bool,

    /// With --pick-color: only print the color, do not copy it
    #[arg(long, requires = "pick_color")]
    no_copy: bool,

    /// Internal: daemon mode for clipboard persistence (do not use directly)
    #[arg(long = "__clipboard-daemon", hide = true)]
    clipboard_daemon: Option<PathBuf>,

    /// Internal: the file a copied capture stands for (do not use directly)
    #[arg(long = "__clipboard-file", hide = true, requires = "clipboard_daemon")]
    clipboard_file: Option<PathBuf>,

    /// List the last captures, newest first.  With an entry number, print
    /// that capture's file; with --copy as well, copy it again
    #[arg(long)]
    history: bool,

    /// Internal: the process that shows pinned captures (do not use directly)
    #[arg(long = "__pin-host", hide = true)]
    pin_host: Option<PathBuf>,

    /// Internal: runs the `after=` command for a saved file (do not use directly)
    #[arg(long = "__after-save", hide = true)]
    after_save: Option<PathBuf>,

    /// Profiling: open the graphical UI, exit once it is on screen, and
    /// capture nothing. See docs/hotpath-profiling.md.
    #[arg(long, hide = true)]
    measure: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CliIntent {
    Internal,
    ListMonitors,
    History,
    LegacyMenu,
    PickColor,
    DirectCapture,
    GraphicalDefault,
    Measure,
}

#[derive(Clone, Debug)]
enum CaptureKind {
    Primary,
    Monitor(usize),
    Region { x: u32, y: u32, w: u32, h: u32 },
    Selection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SaveHow {
    Copy,
    Save,
    CopyAndSave,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PhysicalCrop {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClipboardDaemonCommand {
    exe: PathBuf,
    image_path: PathBuf,
    /// The file the copy stands for, when it is already on disk.
    file: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct WindowCandidate {
    id: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    minimized: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LogicalOutput {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// A frozen, physical-resolution screenshot of a single output, tagged with the
/// output's logical region so logical selections can be mapped to physical
/// crops.  Captured once before the overlay is shown so the overlay can never
/// appear in the result.
#[derive(Clone, Debug)]
struct OutputSnapshot {
    logical: LogicalOutput,
    image: image::RgbaImage,
}

/// An output whose contents have been copied but maybe not converted yet.
struct CopiedOutput {
    logical: LogicalOutput,
    pixels: CopiedPixels,
}

enum CopiedPixels {
    Raw(RawFrame),
    Converted(image::RgbaImage),
}

impl CopiedOutput {
    #[hotpath::measure(impl_type = "CopiedOutput")]
    fn to_snapshot(&self) -> Result<OutputSnapshot> {
        Ok(OutputSnapshot {
            logical: self.logical.clone(),
            image: match &self.pixels {
                CopiedPixels::Raw(frame) => frame.to_rgba()?,
                CopiedPixels::Converted(image) => image.clone(),
            },
        })
    }
}

const CLIPBOARD_IMAGE_MAGIC: &[u8; 8] = b"CBTRGBA1";
const CLIPBOARD_IMAGE_HEADER_LEN: usize = 16;
const CLIPBOARD_TEXT_MAGIC: &[u8; 8] = b"CBTTEXT1";

impl ClipboardDaemonCommand {
    fn args(&self) -> Vec<&OsStr> {
        let mut args = vec![
            OsStr::new("--__clipboard-daemon"),
            self.image_path.as_os_str(),
        ];
        if let Some(file) = &self.file {
            args.extend([OsStr::new("--__clipboard-file"), file.as_os_str()]);
        }
        args
    }
}

fn main() -> Result<()> {
    perf::mark_start();
    let cli = Cli::parse();
    let intent = cli_intent(&cli);

    // Internal clipboard daemon mode: read image from temp file and serve it
    // on the clipboard until another application overwrites it.
    if let Some(ref path) = cli.clipboard_daemon {
        return clipboard_daemon(path, cli.clipboard_file.as_deref());
    }
    if let Some(ref path) = cli.pin_host {
        return pin::host(path);
    }
    if let Some(ref path) = cli.after_save {
        run_after_save(path);
        return Ok(());
    }

    if matches!(intent, CliIntent::ListMonitors) {
        // Prefer libwayshot for accurate physical resolution on Wayland.
        if let Ok(conn) = WayshotConnection::new() {
            let outputs = conn.get_all_outputs();
            for (i, o) in outputs.iter().enumerate() {
                let name = &o.name;
                let phys = o.physical_size;
                let log = o.logical_region.inner.size;
                let scale = phys.height as f64 / log.height as f64;
                println!(
                    "  Monitor {}: {} ({}x{} physical, {}x{} logical, scale {:.2})",
                    i + 1,
                    name,
                    phys.width,
                    phys.height,
                    log.width,
                    log.height,
                    scale
                );
            }
        } else {
            let monitors = Monitor::all().context("failed to enumerate monitors")?;
            for (i, m) in monitors.iter().enumerate() {
                let name = m.name().unwrap_or_else(|_| "unknown".into());
                let w = m.width().unwrap_or(0);
                let h = m.height().unwrap_or(0);
                let scale = m.scale_factor().unwrap_or(1.0);
                println!(
                    "  Monitor {}: {} ({}x{}, scale {:.2})",
                    i + 1,
                    name,
                    w,
                    h,
                    scale
                );
            }
        }
        return Ok(());
    }
    if matches!(intent, CliIntent::History) {
        return run_history(cli.dir.as_deref(), cli.copy);
    }

    let shot_dir = cli
        .dir
        .or_else(xdg_screenshots_dir)
        .unwrap_or_else(|| home().join("Pictures"));
    fs::create_dir_all(&shot_dir).ok();

    let how = if cli.copy {
        SaveHow::Copy
    } else {
        SaveHow::Save
    };

    match intent {
        CliIntent::GraphicalDefault => {
            let _profile = profile_scope("crabture::hud");
            return run_graphical_screenshot_ui(false);
        }
        CliIntent::Measure => {
            let _profile = profile_scope("crabture::hud");
            return run_graphical_screenshot_ui(true);
        }
        CliIntent::LegacyMenu => return run_interactive(&shot_dir, &cli.format),
        CliIntent::PickColor => {
            let _profile = profile_scope("crabture::pick");
            let color = pick_color()?;
            return finish_pick(
                &color,
                !cli.no_copy,
                &mut std::io::stdout().lock(),
                |color| {
                    copy_text_to_clipboard(color)?;
                    notify("Color copied", color);
                    Ok(())
                },
            );
        }
        CliIntent::Internal
        | CliIntent::ListMonitors
        | CliIntent::History
        | CliIntent::DirectCapture => {}
    }

    if cli.select {
        let _profile = profile_scope("crabture::select");
        let img = select_area()?;
        return save_screenshot(&img, how, &shot_dir, &cli.format);
    }

    if cli.last_region {
        let _profile = profile_scope("crabture::last_region");
        let img = capture_last_region()?;
        return save_screenshot(&img, how, &shot_dir, &cli.format);
    }

    if let Some(ref region) = cli.region {
        let kind = parse_region(region)?;
        let img = capture(kind)?;
        return save_screenshot(&img, how, &shot_dir, &cli.format);
    }

    if cli.instant || cli.monitor.is_some() {
        let kind = match cli.monitor {
            Some(n) => CaptureKind::Monitor(n.saturating_sub(1)),
            None => CaptureKind::Primary,
        };
        let img = capture(kind)?;
        return save_screenshot(&img, how, &shot_dir, &cli.format);
    }

    let _profile = profile_scope("crabture::hud");
    run_graphical_screenshot_ui(false)
}

// `#[hotpath::main]` would install this per annotated function; the overlay
// paths have their own profiling scopes, so it is declared once here instead.
#[cfg(feature = "hotpath-alloc")]
#[global_allocator]
static ALLOCATOR: hotpath::CountingAllocator = hotpath::CountingAllocator::new();

/// Start a hotpath profiling scope: the report is written when the returned
/// guard drops.  Only the overlay paths open one, so the clipboard daemon and
/// `--list-monitors` never print a report.  A no-op without the `hotpath`
/// feature.
fn profile_scope(caller: &'static str) -> hotpath::HotpathGuard {
    hotpath::HotpathGuardBuilder::new(caller)
        .percentiles(&[50.0, 95.0, 99.0])
        .build()
}

fn cli_intent(cli: &Cli) -> CliIntent {
    if cli.clipboard_daemon.is_some() || cli.pin_host.is_some() || cli.after_save.is_some() {
        return CliIntent::Internal;
    }
    if cli.measure {
        return CliIntent::Measure;
    }
    if cli.list_monitors {
        return CliIntent::ListMonitors;
    }
    if cli.history {
        return CliIntent::History;
    }
    if cli.menu {
        return CliIntent::LegacyMenu;
    }
    if cli.pick_color {
        return CliIntent::PickColor;
    }
    if cli.select || cli.last_region || cli.region.is_some() || cli.instant || cli.monitor.is_some()
    {
        return CliIntent::DirectCapture;
    }
    CliIntent::GraphicalDefault
}

/// The display server the overlay runs on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Backend {
    Wayland,
    X11,
}

/// Pick the overlay's display server.  Wayland wins when its compositor
/// answers, because X11 windows only see part of a Wayland session.  A Wayland
/// variable left over in an X11 session does not count.
fn choose_backend(wayland: impl FnOnce() -> bool, display: Option<&OsStr>) -> Result<Backend> {
    if wayland() {
        Ok(Backend::Wayland)
    } else if display.is_some_and(|display| !display.is_empty()) {
        Ok(Backend::X11)
    } else {
        bail!(
            "no graphical session found: no Wayland compositor answers and DISPLAY is not set; \
             use --instant, --monitor, or --region to capture without the UI"
        )
    }
}

fn detect_backend() -> Result<Backend> {
    choose_backend(
        || {
            // WAYLAND_SOCKET is an open connection that can be used only once,
            // so leave it to the overlay.
            env::var_os("WAYLAND_SOCKET").is_some()
                || wayland_client::Connection::connect_to_env().is_ok()
        },
        env::var_os("DISPLAY").as_deref(),
    )
}

/// Run the graphical screenshot UI.  With `measure` (the hidden `--measure`
/// flag) the full open path runs, then the HUD cancels itself once it is on
/// screen, so nothing is captured, saved, or copied.
fn run_graphical_screenshot_ui(measure: bool) -> Result<()> {
    if detect_backend()? == Backend::X11 {
        return run_x11_screenshot_ui(measure).context("graphical UI failed");
    }

    // Freeze every output at physical resolution *before* showing the overlay.
    // This guarantees the toolbar can never appear in a capture (the leak fix),
    // and lets window/area captures crop from a physical-resolution source
    // instead of re-capturing at logical resolution.  The HUD starts the
    // capture once its surfaces exist and paints while it runs; the gate holds
    // the overlay's first commit until every output has been copied.
    let (mut gate, signal) = OpenGate::new();

    // Enumerate on-screen windows (global logical rects, in capture-selection
    // order) so the overlay can highlight the window the pointer is over in
    // window mode.  Best-effort: an empty list just means no highlight.
    gate.set_window_rects(thread::spawn(enumerate_window_rects));

    let preferences = load_graphical_preferences().unwrap_or_default();
    let appearance = load_runtime_appearance();
    let mut session = CaptureSession::with_preferences(preferences);

    let mut capture = None;
    let last_region = load_last_region();
    let hud = overlay::run_screenshot_hud(
        session.preferences(),
        gate,
        appearance,
        last_region,
        measure,
        || {
            // Without a finished copy the signal is dropped, which counts as
            // a failed capture.
            capture = Some(thread::spawn(move || {
                let mut signal = Some(signal);
                capture_all_outputs(preferences.cursor, |frozen| {
                    if let Some(signal) = signal.take() {
                        signal.finish(Some(frozen));
                    }
                })
            }));
        },
    );
    let Some(capture) = capture else {
        // The HUD failed before it could start the capture.
        hud.context("graphical UI failed")?;
        bail!("the graphical UI never started the screen capture");
    };
    // A failed capture closes the HUD before it shows; report that first.
    let snapshots = capture
        .join()
        .map_err(|_| anyhow!("screen capture panicked"))??;
    let (command, shown) = hud.context("graphical UI failed")?;
    remember_toggles(preferences, shown);

    finish_graphical_session(
        &mut session,
        command,
        Some(shown),
        &snapshots,
        |selection| selected_window_image(&snapshots, selection),
    )
}

/// The graphical UI on X11.  The overlay shows the frozen screen itself, so
/// the capture comes first instead of running alongside the setup.
fn run_x11_screenshot_ui(measure: bool) -> Result<()> {
    let x11 = X11::connect()?;
    let preferences = load_graphical_preferences().unwrap_or_default();
    let snapshots = x11.capture_outputs(preferences.cursor)?;
    let window_rects = x11.window_rects();
    let mut session = CaptureSession::with_preferences(preferences);
    let (outcome, shown) = x11.run_overlay(
        Purpose::Hud(session.preferences()),
        load_runtime_appearance(),
        &snapshots,
        window_rects.clone(),
        load_last_region(),
        measure,
    )?;
    if let Some(shown) = shown {
        remember_toggles(preferences, shown);
    }
    let Outcome::Command(command) = outcome else {
        return Ok(());
    };
    finish_graphical_session(&mut session, command, shown, &snapshots, |selection| {
        x11_window_image(&snapshots, &window_rects, selection)
    })
}

/// The preferences to store after a capture: the capture's, except for the
/// output the toolbar showed, which a quick capture overrode for itself only.
fn stored_preferences(
    captured: GraphicalPreferences,
    shown: Option<GraphicalPreferences>,
) -> GraphicalPreferences {
    let stored = shown.map_or(captured, |shown| GraphicalPreferences {
        output: shown.output,
        ..captured
    });
    // A pin is for one capture only.
    if stored.output == OutputDestination::Pin {
        return GraphicalPreferences {
            output: OutputDestination::default(),
            ..stored
        };
    }
    stored
}

/// Store the cursor and guides choices the toolbar made, whatever it did
/// next.  A capture stores every preference again afterwards.
fn remember_toggles(loaded: GraphicalPreferences, shown: GraphicalPreferences) {
    if let Some(preferences) = toggle_change(loaded, shown) {
        save_graphical_preferences(&preferences).ok();
    }
}

/// Carry out the HUD's final command on the frozen screen.
fn finish_graphical_session(
    session: &mut CaptureSession,
    command: SessionCommand,
    shown: Option<GraphicalPreferences>,
    snapshots: &[OutputSnapshot],
    window_image: impl FnOnce(&WindowSelection) -> Result<image::RgbaImage>,
) -> Result<()> {
    match session.handle(command) {
        SessionOutcome::Continue => Ok(()),
        SessionOutcome::Cancelled => Ok(()),
        SessionOutcome::CaptureArea(selection, preferences) => {
            save_graphical_preferences(&stored_preferences(preferences, shown)).ok();
            let img = selected_area_image(snapshots, &selection)?;
            remember_last_region(&selection);
            if preferences.output == OutputDestination::Pin {
                let corner = (selection.rect.0, selection.rect.1);
                return pin_capture(img, snapshots, selection.output_name.as_deref(), |output| {
                    Some(pin_spot(corner, selection.surface_size, output))
                });
            }
            save_graphical_capture(&img, preferences)
        }
        SessionOutcome::CaptureWindow(selection, preferences) => {
            save_graphical_preferences(&stored_preferences(preferences, shown)).ok();
            let img = window_image(&selection)?;
            if preferences.output == OutputDestination::Pin {
                return pin_capture(img, snapshots, selection.output_name.as_deref(), |_| None);
            }
            save_graphical_capture(&img, preferences)
        }
        SessionOutcome::CaptureFullScreen(selection, preferences) => {
            save_graphical_preferences(&stored_preferences(preferences, shown)).ok();
            let img = selected_full_screen_image(snapshots, &selection)?;
            if preferences.output == OutputDestination::Pin {
                let output = selection.output_name.as_deref();
                return pin_capture(img.clone(), snapshots, output, |_| Some((0.0, 0.0)));
            }
            save_graphical_capture(img, preferences)
        }
        SessionOutcome::CopyColor(color) => {
            copy_text_to_clipboard(&color)?;
            notify("Color copied", &color);
            Ok(())
        }
        SessionOutcome::Unsupported(message) => bail!(message),
    }
}

fn save_graphical_capture(img: &image::RgbaImage, preferences: GraphicalPreferences) -> Result<()> {
    let shot_dir = graphical_save_dir(preferences.location);
    fs::create_dir_all(&shot_dir).ok();
    let (how, format) = graphical_save_plan(preferences);
    save_screenshot(img, how, &shot_dir, format)
}

/// Where a pin of an `image`-sized capture from `output` first shows: at
/// `spot`, the capture's corner in the output's logical pixels, or in the
/// middle of the output.  `snapshot` is the output's size in pixels.
fn pin_placement(
    output: &LogicalOutput,
    snapshot: (u32, u32),
    image: (u32, u32),
    spot: Option<(f64, f64)>,
) -> pin::Placement {
    let ratio = if output.width > 0 {
        f64::from(snapshot.0) / f64::from(output.width)
    } else {
        1.0
    };
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        1.0
    };
    let (x, y) = spot.unwrap_or_else(|| {
        let centre = |side: u32, n: u32| (f64::from(side) - f64::from(n) / ratio) / 2.0;
        (
            centre(output.width, image.0).max(0.0),
            centre(output.height, image.1).max(0.0),
        )
    });
    pin::Placement {
        output: Some(output.name.clone()),
        origin: (output.x, output.y),
        x: x.round() as i32,
        y: y.round() as i32,
        ratio,
    }
}

/// The corner of an area captured at `corner` on an overlay surface of
/// `surface` pixels, in the logical pixels of `output`.
fn pin_spot(corner: (u32, u32), surface: (u32, u32), output: &LogicalOutput) -> (f64, f64) {
    let axis = |at: u32, surface: u32, logical: u32| {
        if surface == 0 || logical == 0 {
            f64::from(at)
        } else {
            f64::from(at) * f64::from(logical) / f64::from(surface)
        }
    };
    (
        axis(corner.0, surface.0, output.width),
        axis(corner.1, surface.1, output.height),
    )
}

/// Hand `image` to the pin host, placed on the output named `output`.
/// `spot` gives its corner on that output from the overlay's surface
/// pixels; `None` centres it.
fn pin_capture(
    image: image::RgbaImage,
    snapshots: &[OutputSnapshot],
    output: Option<&str>,
    spot: impl FnOnce(&LogicalOutput) -> Option<(f64, f64)>,
) -> Result<()> {
    let snapshot = output
        .and_then(|name| snapshots.iter().find(|snap| snap.logical.name == name))
        .or_else(|| snapshots.first())
        .context("no monitors found")?;
    let placement = pin_placement(
        &snapshot.logical,
        snapshot.image.dimensions(),
        image.dimensions(),
        spot(&snapshot.logical),
    );
    pin::send(&pin::PinRequest {
        placement,
        image,
        requested_at: Some(pin::monotonic()),
    })
}

fn graphical_save_plan(preferences: GraphicalPreferences) -> (SaveHow, &'static str) {
    (
        graphical_save_how(preferences.output),
        preferences.format.as_str(),
    )
}

fn graphical_save_how(output: OutputDestination) -> SaveHow {
    match output {
        OutputDestination::Clipboard => SaveHow::Copy,
        OutputDestination::Save => SaveHow::Save,
        OutputDestination::CopyAndSave => SaveHow::CopyAndSave,
        // `save_graphical_capture` hands pins over before it gets here.
        OutputDestination::Pin => SaveHow::Copy,
    }
}

fn graphical_save_dir(location: SaveLocationChoice) -> PathBuf {
    match location {
        SaveLocationChoice::Screenshots => {
            xdg_screenshots_dir().unwrap_or_else(|| home().join("Pictures"))
        }
        SaveLocationChoice::CurrentDirectory => {
            env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        }
    }
}

#[hotpath::measure]
fn load_runtime_appearance() -> appearance::Appearance {
    let loaded = appearance::load_from_default_path();
    for warning in loaded.warnings {
        eprintln!("crabture: {warning}");
    }
    loaded.appearance
}

fn preferences_path() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("crabture")
        .join("preferences")
}

/// The area captured last, kept apart from the preferences so a crabture
/// that does not know it still reads them.
fn last_region_path() -> PathBuf {
    preferences_path().with_file_name("last_region")
}

#[hotpath::measure]
fn load_last_region() -> Option<LastRegion> {
    LastRegion::parse(&fs::read_to_string(last_region_path()).ok()?)
}

/// Keep an area capture for `r` and `--last-region`.  Best effort: a capture
/// does not fail because its area could not be stored.
fn remember_last_region(selection: &AreaSelection) {
    let Some(last) = LastRegion::from_selection(selection) else {
        return;
    };
    let path = last_region_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).ok();
    }
    fs::write(path, last.serialize()).ok();
}

#[hotpath::measure]
fn load_graphical_preferences() -> Option<GraphicalPreferences> {
    parse_graphical_preferences(&fs::read_to_string(preferences_path()).ok()?)
}

fn save_graphical_preferences(preferences: &GraphicalPreferences) -> Result<()> {
    let path = preferences_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("failed to create preferences directory")?;
    }
    let previous = fs::read_to_string(&path).unwrap_or_default();
    fs::write(path, preferences_file(preferences, &previous)).context("failed to write preferences")
}

fn serialize_graphical_preferences(preferences: &GraphicalPreferences) -> String {
    format!(
        "output={}\nformat={}\nlocation={}\nmode={}\ncursor={}\nguides={}\nquick={}\n",
        preferences.output.as_str(),
        preferences.format.as_str(),
        preferences.location.as_str(),
        match preferences.mode {
            session::CaptureMode::Area => "area",
            session::CaptureMode::Window => "window",
            session::CaptureMode::FullScreen => "full_screen",
        },
        preferences.cursor,
        preferences.guides,
        preferences.quick.as_str(),
    )
}

/// The `after=` command in a preferences file, if it has a non-blank one.
fn after_command(contents: &str) -> Option<String> {
    hand_written(contents, "after")
}

/// The preferences file for `preferences`, keeping the hand-written lines of
/// the `previous` one.
fn preferences_file(preferences: &GraphicalPreferences, previous: &str) -> String {
    let mut contents = serialize_graphical_preferences(preferences);
    for key in HAND_WRITTEN_KEYS {
        if let Some(value) = hand_written(previous, key) {
            contents.push_str(&format!("{key}={value}\n"));
        }
    }
    contents
}

/// `history=` in a preferences file: how many captures the history keeps.
fn history_limit(contents: &str) -> usize {
    hand_written(contents, "history")
        .and_then(|value| value.parse().ok())
        .unwrap_or(history::DEFAULT_KEEP)
}

/// `file_name=` in a preferences file: the template saved files are named by.
fn file_name_template(contents: &str) -> String {
    hand_written(contents, "file_name").unwrap_or_else(|| history::DEFAULT_TEMPLATE.to_owned())
}

/// Keys that only a person writes in the preferences file: the toolbar
/// never sets them, and keeps them when it rewrites the file.
const HAND_WRITTEN_KEYS: [&str; 3] = ["after", "history", "file_name"];

/// The last non-blank value of `key` in a preferences file.
fn hand_written(contents: &str, key: &str) -> Option<String> {
    contents
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(found, _)| found.trim() == key)
        .map(|(_, value)| value.trim())
        .next_back()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn parse_graphical_preferences(contents: &str) -> Option<GraphicalPreferences> {
    let mut preferences = GraphicalPreferences::default();

    for line in contents.lines() {
        let (key, value) = line.split_once('=')?;
        match key.trim() {
            "output" => preferences.output = OutputDestination::from_str(value.trim())?,
            "format" => preferences.format = GraphicalFormat::from_str(value.trim())?,
            "location" => preferences.location = SaveLocationChoice::from_str(value.trim())?,
            "mode" => {
                preferences.mode = match value.trim() {
                    "area" => session::CaptureMode::Area,
                    "window" => session::CaptureMode::Window,
                    "full_screen" => session::CaptureMode::FullScreen,
                    _ => return None,
                }
            }
            "cursor" => preferences.cursor = value.trim().parse().ok()?,
            "guides" => preferences.guides = value.trim().parse().ok()?,
            "quick" => preferences.quick = QuickMode::from_str(value.trim())?,
            // Hand-written, and read on their own by `hand_written`.
            "after" | "history" | "file_name" => {}
            _ => return None,
        }
    }

    Some(preferences)
}

/// The preferences to store when the toolbar closed without a capture: the
/// cursor and guides choices only matter in a later session, so they are kept
/// even then.  `None` when neither changed.
fn toggle_change(
    loaded: GraphicalPreferences,
    shown: GraphicalPreferences,
) -> Option<GraphicalPreferences> {
    (shown.cursor != loaded.cursor || shown.guides != loaded.guides).then_some(
        GraphicalPreferences {
            cursor: shown.cursor,
            guides: shown.guides,
            ..loaded
        },
    )
}

fn run_interactive(shot_dir: &Path, format: &str) -> Result<()> {
    let theme = ColorfulTheme::default();

    // 1. Timing
    let timing = Select::with_theme(&theme)
        .with_prompt("When to take screenshot")
        .items(&["Immediate", "Delayed"])
        .default(0)
        .interact()
        .context("selection cancelled")?;

    let delay: u64 = if timing == 1 {
        let delays = ["5s", "10s", "20s", "30s", "60s"];
        let d = Select::with_theme(&theme)
            .with_prompt("Choose delay")
            .items(&delays)
            .default(0)
            .interact()
            .context("selection cancelled")?;
        [5, 10, 20, 30, 60][d]
    } else {
        0
    };

    // 2. Capture target
    let monitors = Monitor::all().context("failed to enumerate monitors")?;
    let mut target_labels: Vec<String> = vec![
        "Primary monitor".into(),
        "Select area (cursor)".into(),
        "Region (coordinates)".into(),
    ];
    for (i, m) in monitors.iter().enumerate() {
        let name = m.name().unwrap_or_else(|_| "unknown".into());
        let w = m.width().unwrap_or(0);
        let h = m.height().unwrap_or(0);
        let scale = m.scale_factor().unwrap_or(1.0);
        target_labels.push(format!(
            "Monitor {}: {} ({}x{}, scale {:.2})",
            i + 1,
            name,
            w,
            h,
            scale
        ));
    }

    let target = Select::with_theme(&theme)
        .with_prompt("Capture target")
        .items(&target_labels)
        .default(0)
        .interact()
        .context("selection cancelled")?;

    let kind = match target {
        0 => CaptureKind::Primary,
        1 => CaptureKind::Selection,
        2 => {
            let region_str: String = Input::with_theme(&theme)
                .with_prompt("Region (x,y,WxH)")
                .interact_text()
                .context("input cancelled")?;
            parse_region(&region_str)?
        }
        n => CaptureKind::Monitor(n - 3),
    };

    // 3. Save method
    let how_idx = Select::with_theme(&theme)
        .with_prompt("Save method")
        .items(&["Copy to clipboard", "Save to file", "Copy & Save"])
        .default(2)
        .interact()
        .context("selection cancelled")?;

    let how = match how_idx {
        0 => SaveHow::Copy,
        1 => SaveHow::Save,
        _ => SaveHow::CopyAndSave,
    };

    let img = after_countdown(delay, countdown, || match kind {
        CaptureKind::Selection => select_area(),
        other => capture(other),
    })?;
    save_screenshot(&img, how, shot_dir, format)
}

/// Capture the primary screen at full physical resolution using wlroots
/// screencopy (via libwayshot-xcap).  Falls back to xcap if unavailable.
#[hotpath::measure]
fn capture_fullscreen() -> Result<image::RgbaImage> {
    // Try wlroots screencopy first — returns full physical resolution.
    if let Ok(conn) = WayshotConnection::new() {
        let outputs = conn.get_all_outputs();
        if let Some(output) = outputs.first()
            && let Ok(img) = conn.screenshot_single_output(output, false)
        {
            return Ok(img.into_rgba8());
        }
    }
    // Fall back to xcap (may be cropped on fractional scaling).
    let monitors = Monitor::all().context("failed to enumerate monitors")?;
    let monitor = monitors.into_iter().next().context("no monitors found")?;
    monitor.capture_image().context("failed to capture screen")
}

/// Capture every monitor individually, returning a snapshot per output tagged
/// with its logical region.  Each screenshot is at the monitor's native
/// physical resolution.  `copied` runs as soon as the screen contents are
/// safely copied, before the slower conversion to RGBA: from then on, whatever
/// appears on screen cannot end up in the snapshots.  It does not run when the
/// capture fails.  With `cursor` the compositor draws the pointer into the
/// copies; the xcap fallback cannot.
#[hotpath::measure]
fn capture_all_outputs(
    cursor: bool,
    mut copied: impl FnMut(Vec<FrozenFrame>),
) -> Result<Vec<OutputSnapshot>> {
    // Try wlroots screencopy first — accurate physical resolution per output.
    if let Ok(conn) = WayshotConnection::new() {
        let frames = copy_all(
            conn.get_all_outputs(),
            |output| copy_output(&conn, output, cursor),
            |copies| copied(frozen_frames(copies)),
        );
        if !frames.is_empty() {
            return map_concurrently(&frames, CopiedOutput::to_snapshot)
                .into_iter()
                .collect();
        }
    }

    // Fall back to xcap.  On X11 the captured image is at logical resolution, so
    // recording the image dimensions as the logical size keeps window/area crop
    // math identity-scaled.
    let monitors = Monitor::all().context("failed to enumerate monitors")?;
    let mut shots = Vec::with_capacity(monitors.len());
    for m in &monitors {
        let name = m.name().unwrap_or_else(|_| "unknown".into());
        let image = m.capture_image().context("failed to capture monitor")?;
        shots.push(OutputSnapshot {
            logical: LogicalOutput {
                name,
                x: m.x().unwrap_or(0),
                y: m.y().unwrap_or(0),
                width: image.width(),
                height: image.height(),
            },
            image,
        });
    }
    if shots.is_empty() {
        bail!("no monitors found");
    }
    copied(Vec::new());
    Ok(shots)
}

/// The copies the overlay can show as they are.  An output libwayshot had to
/// convert has none; its overlay tints the live screen instead.
fn frozen_frames(copies: &[CopiedOutput]) -> Vec<FrozenFrame> {
    copies
        .iter()
        .filter_map(|copy| match &copy.pixels {
            CopiedPixels::Raw(frame) => frame.frozen(&copy.logical.name),
            CopiedPixels::Converted(_) => None,
        })
        .collect()
}

/// Screencopy one output, or `None` when the compositor refuses it.  Returns
/// once the compositor has written the frame.
#[hotpath::measure]
fn copy_output(
    conn: &WayshotConnection,
    output: &OutputInfo,
    cursor: bool,
) -> Option<CopiedOutput> {
    let region = output.logical_region.inner;
    let logical = LogicalOutput {
        name: output.name.clone(),
        x: region.position.x,
        y: region.position.y,
        width: region.size.width,
        height: region.size.height,
    };
    let pixels = match RawFrame::copy(conn, output, cursor) {
        Some(frame) => CopiedPixels::Raw(frame),
        // libwayshot knows more formats, but converts before it returns.
        None => CopiedPixels::Converted(
            conn.screenshot_single_output(output, cursor)
                .ok()?
                .into_rgba8(),
        ),
    };
    Some(CopiedOutput { logical, pixels })
}

/// Copy every item at once and call `copied` with the copies when the last
/// one is done, or not at all when none succeeded.
fn copy_all<T: Sync, C: Send>(
    items: &[T],
    copy: impl Fn(&T) -> Option<C> + Sync,
    copied: impl FnOnce(&[C]),
) -> Vec<C> {
    let copies: Vec<_> = map_concurrently(items, copy)
        .into_iter()
        .flatten()
        .collect();
    if !copies.is_empty() {
        copied(&copies);
    }
    copies
}

/// Run `f` on every item at once, returning the results in item order.
fn map_concurrently<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let f = &f;
    thread::scope(|scope| {
        let handles: Vec<_> = items
            .iter()
            .map(|item| scope.spawn(move || f(item)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e))
            })
            .collect()
    })
}

/// Wait out a `delay` with `countdown`, then `capture`: the screen is frozen
/// when the countdown ends, not when it starts.
fn after_countdown<T>(delay: u64, countdown: impl FnOnce(u64), capture: impl FnOnce() -> T) -> T {
    if delay > 0 {
        countdown(delay);
    }
    capture()
}

/// Print a picked color for scripts and, with `copy`, hand it to `copy_to`.
fn finish_pick(
    color: &str,
    copy: bool,
    out: &mut impl std::io::Write,
    copy_to: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    writeln!(out, "{color}").context("failed to print the color")?;
    out.flush().context("failed to print the color")?;
    if copy {
        copy_to(color)?;
    }
    Ok(())
}

fn select_area() -> Result<image::RgbaImage> {
    if detect_backend()? == Backend::X11 {
        return select_x11_area();
    }
    let appearance = load_runtime_appearance();
    let cursor = load_graphical_preferences().unwrap_or_default().cursor;
    let last_region = load_last_region();
    select_frozen(
        |gate, start| overlay::run_selection_overlay(appearance, gate, last_region, start),
        move |signal| {
            let mut signal = Some(signal);
            capture_all_outputs(cursor, |frozen| {
                if let Some(signal) = signal.take() {
                    signal.finish(Some(frozen));
                }
            })
        },
    )
}

/// Run a `--select` overlay over the frozen screen and crop its selection
/// from it.  Like the HUD, the overlay starts `capture` once its surfaces
/// exist and shows the frames it copied; the gate holds its first commit
/// until then, so it never appears in the snapshots.
fn select_frozen(
    overlay: impl FnOnce(OpenGate, &mut dyn FnMut()) -> Result<overlay::OverlayResult>,
    capture: impl FnOnce(CaptureSignal) -> Result<Vec<OutputSnapshot>> + Send + 'static,
) -> Result<image::RgbaImage> {
    let (snapshots, result) = run_frozen("area selection failed", overlay, capture)?;
    selection_image(&snapshots, result)
}

/// Run an overlay over the frozen screen and return the snapshots with what
/// it ended with.  The overlay starts `capture` once its surfaces exist and
/// shows the frames it copied; the gate holds its first commit until then.
fn run_frozen<T>(
    failed: &'static str,
    overlay: impl FnOnce(OpenGate, &mut dyn FnMut()) -> Result<T>,
    capture: impl FnOnce(CaptureSignal) -> Result<Vec<OutputSnapshot>> + Send + 'static,
) -> Result<(Vec<OutputSnapshot>, T)> {
    let (gate, signal) = OpenGate::new();
    let mut start = Some((signal, capture));
    let mut running = None;
    let result = overlay(gate, &mut || {
        if let Some((signal, capture)) = start.take() {
            // Without a finished copy the signal is dropped, which counts as
            // a failed capture.
            running = Some(thread::spawn(move || capture(signal)));
        }
    });
    let Some(running) = running else {
        result.context(failed)?;
        bail!("the overlay never started the screen capture");
    };
    // A failed capture closes the overlay before it shows; report that first.
    let snapshots = running
        .join()
        .map_err(|_| anyhow!("screen capture panicked"))??;
    Ok((snapshots, result.context(failed)?))
}

/// `--pick-color`: freeze the screen, show only the loupe over it, and
/// return the color picked under its center.  The frozen screen never has
/// the pointer drawn in, so it cannot be what gets picked.
fn pick_color() -> Result<String> {
    if detect_backend()? == Backend::X11 {
        let x11 = X11::connect()?;
        let snapshots = x11.capture_outputs(false)?;
        let (outcome, _) = x11.run_overlay(
            Purpose::Pick,
            load_runtime_appearance(),
            &snapshots,
            Vec::new(),
            None,
            false,
        )?;
        return match outcome {
            Outcome::Picked(color) => Ok(color),
            Outcome::Cancelled | Outcome::Command(_) | Outcome::Selected(_) => {
                bail!("color pick cancelled")
            }
        };
    }
    let appearance = load_runtime_appearance();
    let (_, picked) = run_frozen(
        "color pick failed",
        |gate, start| overlay::run_pick_overlay(appearance, gate, start),
        move |signal| {
            let mut signal = Some(signal);
            capture_all_outputs(false, |frozen| {
                if let Some(signal) = signal.take() {
                    signal.finish(Some(frozen));
                }
            })
        },
    )?;
    picked.ok_or_else(|| anyhow!("color pick cancelled"))
}

fn select_x11_area() -> Result<image::RgbaImage> {
    let x11 = X11::connect()?;
    let snapshots = x11.capture_outputs(load_graphical_preferences().unwrap_or_default().cursor)?;
    let (outcome, _) = x11.run_overlay(
        Purpose::Select,
        load_runtime_appearance(),
        &snapshots,
        Vec::new(),
        load_last_region(),
        false,
    )?;
    match outcome {
        Outcome::Selected(result) => selection_image(&snapshots, result),
        Outcome::Cancelled | Outcome::Command(_) | Outcome::Picked(_) => {
            bail!("selection cancelled")
        }
    }
}

/// Crop what a `--select` overlay returned out of the frozen screen.
fn selection_image(
    snapshots: &[OutputSnapshot],
    (selection, surface_size, output_name): overlay::OverlayResult,
) -> Result<image::RgbaImage> {
    let rect = selection.context("selection cancelled")?;
    let selection = AreaSelection {
        rect,
        surface_size,
        output_name,
        annotations: Vec::new(),
    };
    let img = selected_area_image(snapshots, &selection)?;
    remember_last_region(&selection);
    Ok(img)
}

/// Crop the last region out of the frozen screen, on the output it was
/// captured on.  Unlike a fresh selection it never falls back to another
/// output: the area would mean something else there.
#[hotpath::measure]
fn last_region_image(snapshots: &[OutputSnapshot], last: &LastRegion) -> Result<image::RgbaImage> {
    if !snapshots
        .iter()
        .any(|snap| snap.logical.name == last.output)
    {
        bail!(
            "the last region was on output {}, which is not connected now",
            last.output
        );
    }
    selected_area_image(
        snapshots,
        &AreaSelection {
            rect: last.rect,
            surface_size: last.surface,
            output_name: Some(last.output.clone()),
            annotations: Vec::new(),
        },
    )
}

/// `--last-region`: freeze the screen and crop the area captured last out of
/// it, with no overlay.
fn capture_last_region() -> Result<image::RgbaImage> {
    let last = load_last_region()
        .context("no last region yet: capture an area with the HUD or --select first")?;
    let cursor = load_graphical_preferences().unwrap_or_default().cursor;
    let snapshots = if detect_backend()? == Backend::X11 {
        X11::connect()?.capture_outputs(cursor)?
    } else {
        capture_all_outputs(cursor, |_| {})?
    };
    last_region_image(&snapshots, &last)
}

#[hotpath::measure]
fn selected_area_image(
    snapshots: &[OutputSnapshot],
    selection: &AreaSelection,
) -> Result<image::RgbaImage> {
    let (sx, sy, sw, sh) = selection.rect;
    if sw < 2 || sh < 2 {
        bail!("selection too small");
    }
    if snapshots.is_empty() {
        bail!("no monitors found");
    }

    // Pick the snapshot that matches the output the overlay was on.
    // Fall back to the first snapshot if no match (shouldn't happen).
    let screenshot = if let Some(ref target) = selection.output_name {
        snapshots
            .iter()
            .find(|snap| snap.logical.name == *target)
            .map_or(&snapshots[0].image, |snap| &snap.image)
    } else {
        &snapshots[0].image
    };

    let crop = map_selection_to_physical_crop(
        (sx, sy, sw, sh),
        selection.surface_size,
        (screenshot.width(), screenshot.height()),
    );

    let mut img = image::imageops::crop_imm(screenshot, crop.x, crop.y, crop.w, crop.h).to_image();
    // The shapes are in the selection's pixels; the crop may be denser.
    let scale = (crop.w as f32 / sw as f32, crop.h as f32 / sh as f32);
    editor::export_annotated(&mut img, &selection.annotations, scale);
    Ok(img)
}

#[hotpath::measure]
fn selected_full_screen_image<'a>(
    snapshots: &'a [OutputSnapshot],
    selection: &FullScreenSelection,
) -> Result<&'a image::RgbaImage> {
    if snapshots.is_empty() {
        bail!("no monitors found");
    }

    if let Some(ref target) = selection.output_name
        && let Some(snap) = snapshots.iter().find(|snap| snap.logical.name == *target)
    {
        return Ok(&snap.image);
    }

    Ok(&snapshots[0].image)
}

#[hotpath::measure]
fn selected_window_image(
    snapshots: &[OutputSnapshot],
    selection: &WindowSelection,
) -> Result<image::RgbaImage> {
    let hyprland_target_points = wayland_window_target_points(selection);

    if let Some(img) =
        selected_hyprland_window_image(snapshots, selection, &hyprland_target_points)?
    {
        return Ok(img);
    }

    let target_points = window_target_points(selection)?;

    let windows = Window::all().context(
        "true window capture is unavailable on this desktop; try Area or Full Screen capture",
    )?;

    let mut candidates = Vec::with_capacity(windows.len());
    for window in windows {
        candidates.push((
            WindowCandidate {
                id: window.id().unwrap_or_default(),
                x: window.x().context("failed to read window position")?,
                y: window.y().context("failed to read window position")?,
                width: window.width().context("failed to read window size")?,
                height: window.height().context("failed to read window size")?,
                minimized: window.is_minimized().unwrap_or(false),
            },
            window,
        ));
    }

    if let Some((candidate, window)) = target_points.iter().find_map(|point| {
        candidates
            .iter()
            .find(|(candidate, _)| window_candidate_contains_point(candidate, *point))
    }) {
        let label = window_label(window.app_name().ok(), window.title().ok());
        // Crop the window out of the frozen physical-resolution snapshot rather
        // than re-capturing through xcap (which yields a logical-resolution,
        // half-size image on Wayland and could include the torn-down overlay).
        return crop_window_from_snapshots(snapshots, candidate)
            .with_context(|| format!("failed to capture selected window{label}"));
    }

    bail!("no capturable window found at the selected point; try clicking inside the window")
}

/// Crop the window the X11 overlay highlighted at the selected point out of the
/// frozen screen.  `window_rects` is the list the overlay hit-tested.
fn x11_window_image(
    snapshots: &[OutputSnapshot],
    window_rects: &[open::WindowRect],
    selection: &WindowSelection,
) -> Result<image::RgbaImage> {
    let origin = snapshots
        .iter()
        .map(|snap| &snap.logical)
        .find(|output| Some(&output.name) == selection.output_name.as_ref())
        .map_or((0, 0), |output| (output.x, output.y));
    let point = (f64::from(selection.point.0), f64::from(selection.point.1));
    let (x, y, width, height) = overlay::window_rect_at_point(window_rects, origin, point)
        .context("no window found at the selected point; try clicking inside the window")?;
    crop_logical_rect_from_snapshots(snapshots, (origin.0 + x, origin.1 + y, width, height))
        .context("the selected window is outside the captured displays")
}

fn selected_hyprland_window_image(
    snapshots: &[OutputSnapshot],
    selection: &WindowSelection,
    target_points: &[(i32, i32)],
) -> Result<Option<image::RgbaImage>> {
    let Some(client) = selected_hyprland_client(target_points, selection.output_name.as_deref())?
    else {
        return Ok(None);
    };

    let capture_rect = expand_logical_rect(
        (client.x, client.y, client.width, client.height),
        hyprland_border_size().unwrap_or(0),
    );

    Ok(crop_logical_rect_from_snapshots(snapshots, capture_rect))
}

/// Crop a window (given by its logical bounds) out of the frozen snapshots,
/// erroring if the window is not within any captured display.
fn crop_window_from_snapshots(
    snapshots: &[OutputSnapshot],
    candidate: &WindowCandidate,
) -> Result<image::RgbaImage> {
    let rect = (candidate.x, candidate.y, candidate.width, candidate.height);
    crop_logical_rect_from_snapshots(snapshots, rect)
        .context("selected window is not within a captured display")
}

/// Map a logical rectangle to the snapshot that contains it and crop the
/// matching physical-resolution region.  Returns `None` when no snapshot
/// overlaps the rectangle.
fn crop_logical_rect_from_snapshots(
    snapshots: &[OutputSnapshot],
    rect: (i32, i32, u32, u32),
) -> Option<image::RgbaImage> {
    let logical_outputs = snapshots
        .iter()
        .map(|snap| snap.logical.clone())
        .collect::<Vec<_>>();
    let output = output_for_logical_rect(&logical_outputs, rect)?;
    let capture_rect = clamp_logical_rect_to_output(rect, output)?;
    let snapshot = snapshots
        .iter()
        .find(|snap| snap.logical.name == output.name)?;

    let relative_rect = (
        (capture_rect.0 - output.x).max(0) as u32,
        (capture_rect.1 - output.y).max(0) as u32,
        capture_rect.2,
        capture_rect.3,
    );
    let crop = map_selection_to_physical_crop(
        relative_rect,
        (output.width, output.height),
        (snapshot.image.width(), snapshot.image.height()),
    );

    Some(image::imageops::crop_imm(&snapshot.image, crop.x, crop.y, crop.w, crop.h).to_image())
}

fn hyprland_border_size() -> Option<u32> {
    static CACHED: OnceLock<Option<u32>> = OnceLock::new();
    *CACHED.get_or_init(fetch_hyprland_border_size)
}

fn fetch_hyprland_border_size() -> Option<u32> {
    let output = Command::new("hyprctl")
        .args(["-j", "getoption", "general:border_size"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    parse_hyprland_border_size(&value)
}

fn parse_hyprland_border_size(value: &serde_json::Value) -> Option<u32> {
    let border_size = value.get("int")?.as_i64()?;
    border_size.try_into().ok()
}

fn expand_logical_rect(rect: (i32, i32, u32, u32), amount: u32) -> (i32, i32, u32, u32) {
    if amount == 0 {
        return rect;
    }

    let amount_i32 = i32::try_from(amount).unwrap_or(i32::MAX);
    (
        rect.0.saturating_sub(amount_i32),
        rect.1.saturating_sub(amount_i32),
        rect.2.saturating_add(amount.saturating_mul(2)),
        rect.3.saturating_add(amount.saturating_mul(2)),
    )
}

fn clamp_logical_rect_to_output(
    rect: (i32, i32, u32, u32),
    output: &LogicalOutput,
) -> Option<(i32, i32, u32, u32)> {
    let (x, y, width, height) = rect;
    let left = x.max(output.x);
    let top = y.max(output.y);
    let right = logical_rect_end(x, width).min(logical_rect_end(output.x, output.width));
    let bottom = logical_rect_end(y, height).min(logical_rect_end(output.y, output.height));

    let width = u32::try_from(right - left).ok()?;
    let height = u32::try_from(bottom - top).ok()?;
    (width > 0 && height > 0).then_some((left, top, width, height))
}

fn logical_rect_end(start: i32, size: u32) -> i32 {
    start.saturating_add(i32::try_from(size).unwrap_or(i32::MAX))
}

fn selected_hyprland_client(
    target_points: &[(i32, i32)],
    target_output_name: Option<&str>,
) -> Result<Option<WindowCandidate>> {
    let is_hyprland = env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || env::var("XDG_CURRENT_DESKTOP").is_ok_and(|value| value == "Hyprland");
    if !is_hyprland {
        return Ok(None);
    }

    let output = Command::new("hyprctl")
        .args(["-j", "clients"])
        .output()
        .context("failed to query Hyprland clients")?;
    if !output.status.success() {
        return Ok(None);
    }

    let clients: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("failed to parse Hyprland clients JSON")?;
    let active_workspace_ids =
        hyprland_active_workspace_ids(target_output_name).unwrap_or_default();
    let candidates = hyprland_window_candidates(&clients, &active_workspace_ids);
    Ok(selected_window_candidate(&candidates, target_points).cloned())
}

fn hyprland_active_workspace_ids(target_output_name: Option<&str>) -> Result<Vec<i64>> {
    let output = Command::new("hyprctl")
        .args(["-j", "monitors"])
        .output()
        .context("failed to query Hyprland monitors")?;
    if !output.status.success() {
        return Ok(Vec::new());
    }

    let monitors: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("failed to parse Hyprland monitors JSON")?;
    Ok(parse_hyprland_active_workspace_ids(
        &monitors,
        target_output_name,
    ))
}

fn parse_hyprland_active_workspace_ids(
    monitors: &serde_json::Value,
    target_output_name: Option<&str>,
) -> Vec<i64> {
    let Some(monitors) = monitors.as_array() else {
        return Vec::new();
    };

    monitors
        .iter()
        .filter(|monitor| {
            target_output_name.is_none_or(|target| {
                monitor
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| name == target)
            })
        })
        .filter_map(|monitor| monitor.get("activeWorkspace")?.get("id")?.as_i64())
        .collect()
}

fn hyprland_window_candidates(
    clients: &serde_json::Value,
    active_workspace_ids: &[i64],
) -> Vec<WindowCandidate> {
    let Some(clients) = clients.as_array() else {
        return Vec::new();
    };

    let mut candidates = clients
        .iter()
        .enumerate()
        .filter_map(|(index, client)| {
            let mapped = client.get("mapped").and_then(serde_json::Value::as_bool)?;
            let hidden = client
                .get("hidden")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let visible = client
                .get("visible")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            if !mapped || hidden || !visible {
                return None;
            }

            let pinned = client
                .get("pinned")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let workspace_id = client
                .get("workspace")
                .and_then(|workspace| workspace.get("id"))
                .and_then(serde_json::Value::as_i64);
            if !pinned
                && !active_workspace_ids.is_empty()
                && workspace_id.is_none_or(|id| !active_workspace_ids.contains(&id))
            {
                return None;
            }

            let at = client.get("at")?.as_array()?;
            let size = client.get("size")?.as_array()?;
            let x = at.first()?.as_i64()? as i32;
            let y = at.get(1)?.as_i64()? as i32;
            let width = size.first()?.as_u64()?.try_into().ok()?;
            let height = size.get(1)?.as_u64()?.try_into().ok()?;
            let focus_history_id = client
                .get("focusHistoryID")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(index as i64);

            Some((
                focus_history_id,
                WindowCandidate {
                    id: index.try_into().unwrap_or_default(),
                    x,
                    y,
                    width,
                    height,
                    minimized: false,
                },
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(focus_history_id, _)| *focus_history_id);
    candidates
        .into_iter()
        .map(|(_, candidate)| candidate)
        .collect()
}

fn output_for_logical_rect(
    outputs: &[LogicalOutput],
    rect: (i32, i32, u32, u32),
) -> Option<&LogicalOutput> {
    let output = outputs
        .iter()
        .max_by_key(|output| logical_overlap_area(output, rect))?;
    (logical_overlap_area(output, rect) > 0).then_some(output)
}

fn logical_overlap_area(output: &LogicalOutput, rect: (i32, i32, u32, u32)) -> i32 {
    let (x, y, width, height) = rect;
    let left = x.max(output.x);
    let top = y.max(output.y);
    let right = logical_rect_end(x, width).min(logical_rect_end(output.x, output.width));
    let bottom = logical_rect_end(y, height).min(logical_rect_end(output.y, output.height));

    (right - left).max(0) * (bottom - top).max(0)
}

fn window_target_points(selection: &WindowSelection) -> Result<Vec<(i32, i32)>> {
    let mut points = wayland_window_target_points(selection);
    if let Some(point) = map_window_target_to_xcap_monitor(selection)? {
        points.push(point);
    }

    points.dedup();
    Ok(points)
}

fn wayland_window_target_points(selection: &WindowSelection) -> Vec<(i32, i32)> {
    let mut points = Vec::new();
    if let Some(point) = map_window_target_to_wayland_output(selection) {
        points.push(point);
    }
    points.push((selection.point.0 as i32, selection.point.1 as i32));
    points.dedup();
    points
}

fn map_window_target_to_wayland_output(selection: &WindowSelection) -> Option<(i32, i32)> {
    let target_output = selection.output_name.as_ref()?;
    let conn = WayshotConnection::new().ok()?;
    let output = conn
        .get_all_outputs()
        .iter()
        .find(|output| output.name == *target_output)?;
    let region = output.logical_region.inner;

    Some(map_window_target_to_monitor_bounds(
        selection.point,
        selection.surface_size,
        (
            region.position.x,
            region.position.y,
            region.size.width,
            region.size.height,
        ),
    ))
}

fn map_window_target_to_xcap_monitor(selection: &WindowSelection) -> Result<Option<(i32, i32)>> {
    let Some(ref target_output) = selection.output_name else {
        return Ok(None);
    };

    let monitors = Monitor::all().context("failed to enumerate monitors for window targeting")?;
    let Some(monitor) = monitors
        .iter()
        .find(|monitor| monitor.name().is_ok_and(|name| name == *target_output))
    else {
        return Ok(None);
    };

    let monitor_x = monitor.x().context("failed to read monitor x position")?;
    let monitor_y = monitor.y().context("failed to read monitor y position")?;
    let monitor_w = monitor.width().context("failed to read monitor width")?;
    let monitor_h = monitor.height().context("failed to read monitor height")?;
    Ok(Some(map_window_target_to_monitor_bounds(
        selection.point,
        selection.surface_size,
        (monitor_x, monitor_y, monitor_w, monitor_h),
    )))
}

fn window_candidate_contains_point(candidate: &WindowCandidate, point: (i32, i32)) -> bool {
    !candidate.minimized
        && candidate.width > 0
        && candidate.height > 0
        && point.0 >= candidate.x
        && point.1 >= candidate.y
        && point.0 < candidate.x + candidate.width as i32
        && point.1 < candidate.y + candidate.height as i32
}

fn selected_window_candidate<'a>(
    candidates: &'a [WindowCandidate],
    points: &[(i32, i32)],
) -> Option<&'a WindowCandidate> {
    points.iter().find_map(|point| {
        candidates
            .iter()
            .find(|candidate| window_candidate_contains_point(candidate, *point))
    })
}

/// Enumerate on-screen windows as global logical rectangles, ordered so the
/// first rectangle containing a point is the one a window capture there would
/// select.  Mirrors the capture-time selection (Hyprland clients sorted by
/// focus history, else `xcap` window order) so the overlay highlight matches
/// what will actually be captured.  Returns an empty list when window
/// enumeration is unavailable, so the highlight simply degrades to nothing.
#[hotpath::measure]
fn enumerate_window_rects() -> Vec<(i32, i32, u32, u32)> {
    if let Some(rects) = hyprland_window_rects() {
        return rects;
    }
    generic_window_rects()
}

fn hyprland_window_rects() -> Option<Vec<(i32, i32, u32, u32)>> {
    let is_hyprland = env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || env::var("XDG_CURRENT_DESKTOP").is_ok_and(|value| value == "Hyprland");
    if !is_hyprland {
        return None;
    }

    let output = Command::new("hyprctl")
        .args(["-j", "clients"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let clients: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    // Highlight is purely spatial, so include every monitor's active workspace
    // (target_output_name = None); windows off the overlay's output fall
    // outside it and are never hovered.
    let active_workspace_ids = hyprland_active_workspace_ids(None).unwrap_or_default();
    let candidates = hyprland_window_candidates(&clients, &active_workspace_ids);
    Some(
        candidates
            .into_iter()
            .map(|c| (c.x, c.y, c.width, c.height))
            .collect(),
    )
}

fn generic_window_rects() -> Vec<(i32, i32, u32, u32)> {
    let Ok(windows) = Window::all() else {
        return Vec::new();
    };
    windows
        .into_iter()
        .filter_map(|window| {
            if window.is_minimized().unwrap_or(false) {
                return None;
            }
            Some((
                window.x().ok()?,
                window.y().ok()?,
                window.width().ok()?,
                window.height().ok()?,
            ))
        })
        .collect()
}

fn window_label(app_name: Option<String>, title: Option<String>) -> String {
    match (app_name, title) {
        (Some(app), Some(title)) if !app.is_empty() && !title.is_empty() => {
            format!(" ({app}: {title})")
        }
        (Some(app), _) if !app.is_empty() => format!(" ({app})"),
        (_, Some(title)) if !title.is_empty() => format!(" ({title})"),
        _ => String::new(),
    }
}

fn map_window_target_to_monitor_bounds(
    point: (u32, u32),
    surface_size: (u32, u32),
    monitor: (i32, i32, u32, u32),
) -> (i32, i32) {
    let (monitor_x, monitor_y, monitor_w, monitor_h) = monitor;
    let surface_w = surface_size.0.max(1);
    let surface_h = surface_size.1.max(1);
    let x = (f64::from(point.0) * f64::from(monitor_w) / f64::from(surface_w)).round() as i32;
    let y = (f64::from(point.1) * f64::from(monitor_h) / f64::from(surface_h)).round() as i32;

    (monitor_x + x, monitor_y + y)
}

fn map_selection_to_physical_crop(
    selection: overlay::SelectionRect,
    surface_size: (u32, u32),
    image_size: (u32, u32),
) -> PhysicalCrop {
    let (sx, sy, sw, sh) = selection;
    let (img_w, img_h) = image_size;
    let surf_w = if surface_size.0 > 0 {
        surface_size.0
    } else {
        img_w
    };
    let surf_h = if surface_size.1 > 0 {
        surface_size.1
    } else {
        img_h
    };

    let scale_x = f64::from(img_w) / f64::from(surf_w);
    let scale_y = f64::from(img_h) / f64::from(surf_h);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "coordinates are non-negative and bounded by surface dimensions"
    )]
    let x = (f64::from(sx) * scale_x).round() as u32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "coordinates are non-negative and bounded by surface dimensions"
    )]
    let y = (f64::from(sy) * scale_y).round() as u32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "coordinates are non-negative and bounded by surface dimensions"
    )]
    let w = (f64::from(sw) * scale_x).round() as u32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "coordinates are non-negative and bounded by surface dimensions"
    )]
    let h = (f64::from(sh) * scale_y).round() as u32;

    let x = x.min(img_w.saturating_sub(1));
    let y = y.min(img_h.saturating_sub(1));

    PhysicalCrop {
        x,
        y,
        w: w.min(img_w - x),
        h: h.min(img_h - y),
    }
}

fn parse_region(s: &str) -> Result<CaptureKind> {
    // Format: x,y,WxH  e.g. "100,200,800x600"
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 3 {
        bail!("region format must be x,y,WxH (e.g. 100,200,800x600)");
    }
    let x: u32 = parts[0].parse().context("invalid x coordinate")?;
    let y: u32 = parts[1].parse().context("invalid y coordinate")?;
    let wh: Vec<&str> = parts[2].split('x').collect();
    if wh.len() != 2 {
        bail!("region size must be WxH (e.g. 800x600)");
    }
    let w: u32 = wh[0].parse().context("invalid width")?;
    let h: u32 = wh[1].parse().context("invalid height")?;
    Ok(CaptureKind::Region { x, y, w, h })
}

fn capture(kind: CaptureKind) -> Result<image::RgbaImage> {
    match kind {
        CaptureKind::Primary => capture_fullscreen(),
        CaptureKind::Monitor(idx) => {
            // Try libwayshot first for correct resolution.
            if let Ok(conn) = WayshotConnection::new() {
                let outputs = conn.get_all_outputs();
                if let Some(output) = outputs.get(idx)
                    && let Ok(img) = conn.screenshot_single_output(output, false)
                {
                    return Ok(img.into_rgba8());
                }
            }
            // Fall back to xcap.
            let monitors = Monitor::all().context("failed to enumerate monitors")?;
            monitors
                .into_iter()
                .nth(idx)
                .context("monitor index out of range")?
                .capture_image()
                .context("failed to capture monitor")
        }
        CaptureKind::Region { x, y, w, h } => {
            // Capture full screen at physical resolution, then crop.
            let img = capture_fullscreen()?;
            let x = x.min(img.width().saturating_sub(1));
            let y = y.min(img.height().saturating_sub(1));
            let w = w.min(img.width() - x);
            let h = h.min(img.height() - y);
            Ok(image::imageops::crop_imm(&img, x, y, w, h).to_image())
        }
        CaptureKind::Selection => select_area(),
    }
}

fn save_screenshot(
    img: &image::RgbaImage,
    how: SaveHow,
    shot_dir: &Path,
    format: &str,
) -> Result<()> {
    match how {
        SaveHow::Copy => {
            copy_to_clipboard(img)?;
            perf::clipboard_set();
            notify("Screenshot copied", "Image copied to clipboard");
        }
        SaveHow::Save => {
            let path = save_to_file(img, shot_dir, format)?;
            notify("Screenshot saved", &format!("Saved to {}", path.display()));
            spawn_after_save(&path);
        }
        SaveHow::CopyAndSave => {
            // The clipboard comes first, pointing at the file about to be
            // written, so the copy is as quick as a copy alone.
            let preferences = fs::read_to_string(preferences_path()).unwrap_or_default();
            let taken = history::now_millis();
            let path = new_save_path(shot_dir, format, &preferences);
            copy_image(img, Some(&path))?;
            perf::clipboard_set();
            write_image(img, &path, format)?;
            keep_in_history(&path, &preferences, taken);
            notify(
                "Screenshot saved & copied",
                &format!("Saved to {}", path.display()),
            );
            spawn_after_save(&path);
        }
    }
    Ok(())
}

fn copy_to_clipboard(img: &image::RgbaImage) -> Result<()> {
    copy_image(img, None)
}

/// Copy `img`, offered as a PNG and as `file`.  Without a file the daemon
/// keeps the copy in the history, or in a file of its own with the history
/// off.
fn copy_image(img: &image::RgbaImage, file: Option<&Path>) -> Result<()> {
    // On Wayland/X11 the clipboard is "owned" by the setting process.  When
    // that process exits the content is lost.  To work around this we:
    //   1. Write raw RGBA image data to a temp file.
    //   2. Spawn a detached child of ourselves with `--__clipboard-daemon <path>`
    //      that reads the file, puts it on the clipboard, and blocks (`.wait()`)
    //      until something else is copied.
    //   3. The parent returns immediately.
    let tmp = env::temp_dir().join(format!("crabture_clip_{}.rgba", process::id()));
    write_clipboard_image(&tmp, img)?;
    spawn_clipboard_daemon(tmp, file.map(Path::to_path_buf))
}

/// Copy `text` the same way as an image: the daemon keeps it on the clipboard.
fn copy_text_to_clipboard(text: &str) -> Result<()> {
    let tmp = env::temp_dir().join(format!("crabture_clip_{}.txt", process::id()));
    write_clipboard_text(&tmp, text)?;
    spawn_clipboard_daemon(tmp, None)
}

/// Shift+I in the editor: the picked colour's hex goes to the clipboard
/// while the editor stays open.  A failure is only reported: the pick
/// itself has been made.
fn copy_picked_color(color: u32) {
    if let Err(err) = copy_text_to_clipboard(&loupe::hex(color)) {
        eprintln!("crabture: could not copy {}: {err:#}", loupe::hex(color));
    }
}

/// Start the `after=` command for the file saved at `path`, if there is one,
/// in a detached process: the capture is already saved and copied, so this
/// process can exit at once.  A failure to start is only reported.
fn spawn_after_save(path: &Path) {
    let configured = fs::read_to_string(preferences_path())
        .ok()
        .and_then(|contents| after_command(&contents));
    if configured.is_none() {
        return;
    }
    let started = env::current_exe().and_then(|exe| {
        process::Command::new(exe)
            .arg("--__after-save")
            .arg(path)
            .stdin(process::Stdio::null())
            .stdout(process::Stdio::null())
            .stderr(process::Stdio::null())
            .process_group(0)
            .spawn()
    });
    if let Err(err) = started {
        eprintln!("crabture: could not start the after-save command: {err}");
    }
}

/// `--__after-save <file>`: run the `after=` command for `file`, copy a URL
/// it prints, and report what happened.
fn run_after_save(file: &Path) {
    let Some(template) = fs::read_to_string(preferences_path())
        .ok()
        .and_then(|contents| after_command(&contents))
    else {
        return;
    };
    match after::run(&after::command_line(&template, file), after::TIMEOUT) {
        after::Outcome::Url(url) => match copy_text_to_clipboard(&url) {
            Ok(()) => notify("Link copied", &url),
            Err(err) => notify(
                "After-save command",
                &format!("Could not copy {url}: {err:#}"),
            ),
        },
        after::Outcome::Done => {}
        after::Outcome::Failed(reason) => notify("After-save command failed", &reason),
        after::Outcome::TimedOut => notify(
            "After-save command timed out",
            &format!("Stopped after {} seconds", after::TIMEOUT.as_secs()),
        ),
    }
}

fn spawn_clipboard_daemon(tmp: PathBuf, file: Option<PathBuf>) -> Result<()> {
    let command = ClipboardDaemonCommand {
        file,
        ..clipboard_daemon_command(
            env::current_exe().context("could not find own executable")?,
            tmp,
        )
    };

    process::Command::new(&command.exe)
        .args(command.args())
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .spawn()
        .context("failed to spawn clipboard daemon")?;

    Ok(())
}

fn clipboard_daemon_command(exe: PathBuf, image_path: PathBuf) -> ClipboardDaemonCommand {
    ClipboardDaemonCommand {
        exe,
        image_path,
        file: None,
    }
}

fn write_clipboard_image(path: &Path, img: &image::RgbaImage) -> Result<()> {
    let raw = img.as_raw();
    let mut bytes = Vec::with_capacity(CLIPBOARD_IMAGE_HEADER_LEN + raw.len());
    bytes.extend_from_slice(CLIPBOARD_IMAGE_MAGIC);
    bytes.extend_from_slice(&img.width().to_le_bytes());
    bytes.extend_from_slice(&img.height().to_le_bytes());
    bytes.extend_from_slice(raw);

    fs::write(path, bytes).context("failed to write clipboard temp file")
}

fn write_clipboard_text(path: &Path, text: &str) -> Result<()> {
    let mut bytes = Vec::with_capacity(CLIPBOARD_TEXT_MAGIC.len() + text.len());
    bytes.extend_from_slice(CLIPBOARD_TEXT_MAGIC);
    bytes.extend_from_slice(text.as_bytes());
    fs::write(path, bytes).context("failed to write clipboard temp file")
}

/// The text in a clipboard temp file, or `None` when it holds an image.
fn read_clipboard_text(path: &Path) -> Result<Option<String>> {
    let bytes = fs::read(path).context("clipboard daemon: failed to read clipboard data")?;
    match bytes.strip_prefix(CLIPBOARD_TEXT_MAGIC) {
        Some(text) => String::from_utf8(text.to_vec())
            .map(Some)
            .context("clipboard daemon: clipboard text is not UTF-8"),
        None => Ok(None),
    }
}

fn read_clipboard_image(path: &Path) -> Result<image::RgbaImage> {
    let bytes = fs::read(path).context("clipboard daemon: failed to read image data")?;
    if bytes.len() < CLIPBOARD_IMAGE_HEADER_LEN
        || &bytes[..CLIPBOARD_IMAGE_MAGIC.len()] != CLIPBOARD_IMAGE_MAGIC
    {
        bail!("clipboard daemon: clipboard image data is corrupt");
    }

    let width = u32::from_le_bytes(
        bytes[8..12]
            .try_into()
            .expect("clipboard width header has fixed length"),
    );
    let height = u32::from_le_bytes(
        bytes[12..16]
            .try_into()
            .expect("clipboard height header has fixed length"),
    );
    let pixel_bytes = usize::try_from(
        u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            .context("clipboard daemon: image dimensions are too large")?,
    )
    .context("clipboard daemon: image data is too large")?;
    let expected_len = CLIPBOARD_IMAGE_HEADER_LEN
        .checked_add(pixel_bytes)
        .context("clipboard daemon: image data is too large")?;
    if bytes.len() != expected_len {
        bail!("clipboard daemon: clipboard image data has an invalid length");
    }

    image::RgbaImage::from_raw(width, height, bytes[CLIPBOARD_IMAGE_HEADER_LEN..].to_vec())
        .context("clipboard daemon: failed to decode image data")
}

/// Runs in the background child process: reads the image from `path`, places it
/// on the clipboard, and blocks until another app overwrites it.  An image is
/// offered as a PNG and as `file`, or, without one, as a file the daemon keeps.
fn clipboard_daemon(path: &Path, file: Option<&Path>) -> Result<()> {
    use arboard::SetExtLinux;

    if let Some(text) = read_clipboard_text(path)? {
        fs::remove_file(path).ok();
        let mut clipboard = Clipboard::new().context("failed to open clipboard")?;
        return clipboard
            .set()
            .wait()
            .text(text)
            .context("failed to set clipboard text");
    }
    let img = read_clipboard_image(path)?;

    // Clean up the temp file now that we have the data in memory.
    fs::remove_file(path).ok();

    // The file copy needs a PNG anyway, and a fast one is ready sooner.
    let png = encode_png(&img, image::codecs::png::CompressionType::Fast)?;
    let (file, own) = match file {
        Some(file) => (Some(file.to_path_buf()), None),
        None => {
            let kept = keep_copy(&png);
            (kept.0.clone(), kept.1)
        }
    };
    let offers = match &file {
        Some(file) => clipboard::offers(png, file),
        None => vec![(clipboard::PNG, png)],
    };
    let served = serve_clipboard(&offers);
    if let Some(own) = own {
        fs::remove_file(own).ok();
    }
    if served.is_ok() {
        return Ok(());
    }

    // Neither display server took the offers: the image alone, as before.
    let mut clipboard = Clipboard::new().context("failed to open clipboard")?;
    let data = ImageData {
        width: img.width() as usize,
        height: img.height() as usize,
        bytes: Cow::Borrowed(img.as_raw()),
    };
    clipboard
        .set()
        .wait()
        .image(data)
        .context("failed to set clipboard image")
}

/// Keep a copied capture on disk so the clipboard can offer it as a file: in
/// the history, or, with the history off, in a file of the daemon's own that
/// goes when the copy does (the second value).
fn keep_copy(png: &[u8]) -> (Option<PathBuf>, Option<PathBuf>) {
    let preferences = fs::read_to_string(preferences_path()).unwrap_or_default();
    let keep = history_limit(&preferences);
    if keep > 0 {
        let kept = history::record_bytes(&history::dir(), png, "png", keep, history::now_millis());
        if kept.is_some() {
            return (kept, None);
        }
    }
    let own = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join(format!("crabture_copy_{}.png", process::id()));
    match fs::write(&own, png) {
        Ok(()) => (Some(own.clone()), Some(own)),
        Err(_) => (None, None),
    }
}

/// Serve `offers` on the clipboard until something else is copied: through
/// the Wayland data-control protocol, or as the X11 CLIPBOARD owner where
/// the compositor has no such protocol or there is no Wayland at all.
fn serve_clipboard(offers: &[(&str, Vec<u8>)]) -> Result<()> {
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

        let sources = offers
            .iter()
            .map(|(mime, bytes)| MimeSource {
                source: Source::Bytes(bytes.clone().into_boxed_slice()),
                mime_type: MimeType::Specific((*mime).to_owned()),
            })
            .collect();
        let mut options = Options::new();
        options.foreground(true);
        match options.copy_multi(sources) {
            Ok(()) => return Ok(()),
            Err(err) if env::var_os("DISPLAY").is_none() => {
                return Err(err).context("failed to set the Wayland clipboard");
            }
            Err(_) => {}
        }
    }
    x11::clipboard::serve(offers)
}

/// Save `img` in `shot_dir`, named by the `file_name=` template, and keep it
/// in the history.
fn save_to_file(img: &image::RgbaImage, shot_dir: &Path, format: &str) -> Result<PathBuf> {
    let preferences = fs::read_to_string(preferences_path()).unwrap_or_default();
    let taken = history::now_millis();
    let path = new_save_path(shot_dir, format, &preferences);
    write_image(img, &path, format)?;
    keep_in_history(&path, &preferences, taken);
    Ok(path)
}

/// Where a capture saved now in `shot_dir` goes, by the `file_name=`
/// template in `preferences`.
fn new_save_path(shot_dir: &Path, format: &str, preferences: &str) -> PathBuf {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let stem = history::render(&file_name_template(preferences), now);
    history::unique_path(shot_dir, &stem, extension(format))
}

fn extension(format: &str) -> &'static str {
    if format.eq_ignore_ascii_case("jpg") || format.eq_ignore_ascii_case("jpeg") {
        "jpg"
    } else {
        "png"
    }
}

fn write_image(img: &image::RgbaImage, path: &Path, format: &str) -> Result<()> {
    let file = fs::File::create(path).context("failed to save screenshot")?;
    let mut writer = std::io::BufWriter::new(file);
    if extension(format) == "jpg" {
        write_jpeg(&mut writer, img)?;
    } else {
        // Fast is ~4x quicker than Default on a 2880x1800 capture (35 ms vs
        // 153 ms) for a file about a third larger: the save is on the path
        // the user waits on, so speed wins.
        std::io::Write::write_all(
            &mut writer,
            &encode_png(img, image::codecs::png::CompressionType::Fast)?,
        )
        .context("failed to save screenshot")?;
    }
    std::io::Write::flush(&mut writer).context("failed to save screenshot")
}

/// Encode `img` as a PNG.
#[hotpath::measure]
fn encode_png(
    img: &image::RgbaImage,
    compression: image::codecs::png::CompressionType,
) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new_with_quality(
        &mut png,
        compression,
        image::codecs::png::FilterType::Adaptive,
    );
    image::ImageEncoder::write_image(
        encoder,
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgba8,
    )
    .context("failed to encode screenshot as PNG")?;
    Ok(png)
}

/// Keep the file saved at `path`, captured at `taken`, in the history.  A
/// hard link, so this adds no copy to the save; best effort.
fn keep_in_history(path: &Path, preferences: &str, taken: u128) {
    let keep = history_limit(preferences);
    history::record_file(&history::dir(), path, keep, taken);
}

/// `--history`: list the captures, print one's file, or copy one again.
fn run_history(entry: Option<&Path>, copy: bool) -> Result<()> {
    let entries = history::entries(&history::dir());
    let Some(entry) = entry else {
        if copy {
            bail!("--history --copy needs an entry number, such as `crabture --history --copy 1`");
        }
        print!("{}", history_listing(&entries, local_offset()));
        return Ok(());
    };
    let picked = pick_history_entry(&entries, &entry.to_string_lossy())?;
    if !copy {
        println!("{}", picked.path.display());
        return Ok(());
    }
    let img = image::open(&picked.path)
        .with_context(|| format!("could not read {}", picked.path.display()))?
        .into_rgba8();
    copy_image(&img, Some(&picked.path))?;
    notify(
        "Screenshot copied",
        &format!("{} copied again", picked.path.display()),
    );
    Ok(())
}

fn local_offset() -> time::UtcOffset {
    time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC)
}

/// The `--history` listing: one capture a line, numbered from the newest.
fn history_listing(entries: &[history::Entry], offset: time::UtcOffset) -> String {
    if entries.is_empty() {
        return "No captures in the history yet.\n".to_owned();
    }
    let mut listing = String::new();
    for (number, entry) in entries.iter().enumerate() {
        let when = i128::try_from(entry.millis)
            .ok()
            .and_then(|millis| OffsetDateTime::from_unix_timestamp_nanos(millis * 1_000_000).ok())
            .map(|at| at.to_offset(offset));
        let when = when.map_or_else(
            || "????-??-?? ??:??:??".to_owned(),
            |at| {
                format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                    at.year(),
                    at.month() as u8,
                    at.day(),
                    at.hour(),
                    at.minute(),
                    at.second()
                )
            },
        );
        listing.push_str(&format!(
            "{:>3}  {when}  {}\n",
            number + 1,
            entry.path.display()
        ));
    }
    listing
}

/// The entry `number` (counted from 1, the newest) names.
fn pick_history_entry<'a>(
    entries: &'a [history::Entry],
    number: &str,
) -> Result<&'a history::Entry> {
    if entries.is_empty() {
        bail!("the history is empty");
    }
    number
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|at| entries.get(at))
        .with_context(|| {
            format!(
                "no capture {number} in the history: pick 1 to {}, as `crabture --history` lists them",
                entries.len()
            )
        })
}

/// Encode an RGBA image as a high-quality JPEG (quality 92).  The `image`
/// crate's default `save()` path encodes at quality 75, which is visibly soft;
/// 92 keeps screenshots crisp while staying well within JPEG's size budget.
fn write_jpeg<W: std::io::Write>(writer: W, img: &image::RgbaImage) -> Result<()> {
    let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(writer, 92);
    image::ImageEncoder::write_image(
        encoder,
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .context("failed to encode screenshot as JPEG")
}

fn countdown(mut secs: u64) {
    if secs > 10 {
        notify("Taking screenshot", &format!("in {secs} seconds"));
        sleep(Duration::from_secs(secs - 10));
        secs = 10;
    }
    while secs > 0 {
        notify("Taking screenshot", &format!("in {secs} seconds"));
        sleep(Duration::from_secs(1));
        secs -= 1;
    }
}

fn notify(title: &str, body: &str) {
    Notification::new()
        .summary(title)
        .body(body)
        .timeout(notify_rust::Timeout::Milliseconds(2000))
        .show()
        .ok();
}

fn home() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".into()))
}

fn xdg_screenshots_dir() -> Option<PathBuf> {
    if let Ok(path) = env::var("XDG_SCREENSHOTS_DIR") {
        return Some(PathBuf::from(
            path.replace("$HOME", &home().to_string_lossy()),
        ));
    }
    let path = home().join(".config/user-dirs.dirs");
    if let Ok(s) = fs::read_to_string(path) {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("XDG_SCREENSHOTS_DIR=") {
                let raw = rest.trim().trim_matches('"').to_string();
                return Some(PathBuf::from(
                    raw.replace("$HOME", &home().to_string_lossy()),
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// Build an `OutputSnapshot` from a logical origin and a physical image.
    /// The logical size defaults to the image dimensions (1× scale) so callers
    /// that don't care about HiDPI scaling stay terse.
    fn snapshot(name: &str, x: i32, y: i32, image: image::RgbaImage) -> OutputSnapshot {
        OutputSnapshot {
            logical: LogicalOutput {
                name: name.to_string(),
                x,
                y,
                width: image.width(),
                height: image.height(),
            },
            image,
        }
    }

    #[test]
    fn the_area_capture_carries_its_annotations() {
        // A 2× output: the 30×10 area is 60×20 pixels in the frozen frame.
        let black = image::RgbaImage::from_pixel(200, 100, image::Rgba([0, 0, 0, 255]));
        let snapshots = [snapshot("DP-1", 0, 0, black)];
        let blue = 0xff00_00ff;
        let selection = AreaSelection {
            rect: (10, 10, 30, 10),
            surface_size: (100, 50),
            output_name: Some("DP-1".to_string()),
            annotations: vec![editor::Shape::rect((2, 2), (20, 8), blue, 2)],
        };
        let img = selected_area_image(&snapshots, &selection).unwrap();
        assert_eq!(img.dimensions(), (60, 20));
        assert_eq!(img.get_pixel(4, 10).0, [0, 0, 255, 255], "left edge");
        assert_eq!(img.get_pixel(40, 10).0, [0, 0, 255, 255], "right edge");
        assert_eq!(img.get_pixel(20, 10).0, [0, 0, 0, 255], "inside");
    }

    fn frozen(output: &str) -> FrozenFrame {
        use rustix::fs::{MemfdFlags, memfd_create};
        FrozenFrame {
            output: output.into(),
            memory: std::fs::File::from(
                memfd_create("crabture-test", MemfdFlags::CLOEXEC).unwrap(),
            ),
            width: 1,
            height: 1,
            stride: 4,
            format: wayland_client::protocol::wl_shm::Format::Xrgb8888,
        }
    }

    #[test]
    fn select_shows_and_crops_the_frozen_screen() {
        let frozen_shade = image::Rgba([7, 0, 0, 255]);
        let image = select_frozen(
            |mut gate, start| {
                start();
                assert!(gate.wait().is_some(), "the capture finished");
                assert!(
                    gate.take_frozen("DP-1").is_some(),
                    "the overlay shows the copied frame"
                );
                Ok((Some((10, 10, 20, 20)), (100, 100), Some("DP-1".into())))
            },
            move |signal| {
                signal.finish(Some(vec![frozen("DP-1")]));
                Ok(vec![snapshot(
                    "DP-1",
                    0,
                    0,
                    image::RgbaImage::from_pixel(100, 100, frozen_shade),
                )])
            },
        )
        .unwrap();
        assert_eq!(image.dimensions(), (20, 20));
        assert_eq!(*image.get_pixel(0, 0), frozen_shade);
    }

    #[test]
    fn select_reports_a_failed_capture_before_the_overlay() {
        let error = select_frozen(
            |mut gate, start| {
                start();
                assert!(gate.wait().is_none(), "a failed capture never opens");
                Ok((None, (0, 0), None))
            },
            |signal| {
                signal.finish(None);
                bail!("screencopy refused")
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "screencopy refused");
    }

    #[test]
    fn a_delayed_capture_freezes_when_the_countdown_ends() {
        let order = std::cell::RefCell::new(Vec::new());
        let shot = after_countdown(
            5,
            |secs| order.borrow_mut().push(format!("countdown {secs}")),
            || {
                order.borrow_mut().push("capture".to_string());
                42
            },
        );
        assert_eq!(shot, 42);
        assert_eq!(*order.borrow(), ["countdown 5", "capture"]);

        order.borrow_mut().clear();
        after_countdown(
            0,
            |_| panic!("no delay, no countdown"),
            || {
                order.borrow_mut().push("capture".to_string());
            },
        );
        assert_eq!(*order.borrow(), ["capture"]);
    }

    #[test]
    fn an_x11_session_gets_the_x11_overlay() {
        let display = Some(OsStr::new(":0"));
        assert_eq!(choose_backend(|| false, display).unwrap(), Backend::X11);
        assert_eq!(choose_backend(|| true, display).unwrap(), Backend::Wayland);
        assert_eq!(choose_backend(|| true, None).unwrap(), Backend::Wayland);
    }

    #[test]
    fn without_a_display_server_the_error_names_both() {
        for display in [None, Some(OsStr::new(""))] {
            let error = choose_backend(|| false, display).unwrap_err().to_string();
            assert!(error.contains("Wayland"), "{error}");
            assert!(error.contains("DISPLAY"), "{error}");
        }
    }

    #[test]
    fn x11_window_capture_uses_the_clicked_monitor() {
        let snapshot = |name: &str, x: i32, shade: u8| OutputSnapshot {
            logical: LogicalOutput {
                name: name.to_string(),
                x,
                y: 0,
                width: 100,
                height: 80,
            },
            image: image::RgbaImage::from_pixel(100, 80, image::Rgba([shade, 0, 0, 255])),
        };
        let snapshots = [snapshot("DP-1", 0, 1), snapshot("DP-2", 100, 2)];
        // Both windows are at the same place relative to their monitor.
        let rects = [(10, 10, 30, 20), (110, 10, 40, 25)];
        let mut selection = WindowSelection {
            point: (15, 15),
            surface_size: (100, 80),
            output_name: Some("DP-2".to_string()),
        };

        let image = x11_window_image(&snapshots, &rects, &selection).unwrap();
        assert_eq!(image.dimensions(), (40, 25));
        assert_eq!(image.get_pixel(0, 0).0[0], 2);

        selection.point = (90, 70);
        assert!(x11_window_image(&snapshots, &rects, &selection).is_err());
    }

    #[test]
    fn copy_all_reports_only_after_the_last_copy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let done = AtomicUsize::new(0);
        let mut seen = None;
        let copies = copy_all(
            &[30, 0, 10],
            |&ms| {
                sleep(Duration::from_millis(ms));
                done.fetch_add(1, Ordering::SeqCst);
                (ms != 0).then_some(ms)
            },
            |copies| seen = Some((done.load(Ordering::SeqCst), copies.to_vec())),
        );
        assert_eq!(copies, [30, 10], "a refused output is skipped");
        assert_eq!(seen, Some((3, vec![30, 10])), "the copies are handed over");
    }

    #[test]
    fn copy_all_stays_silent_when_every_copy_fails() {
        let mut called = false;
        let copies = copy_all(&[1, 2], |_| None::<u8>, |_| called = true);
        assert!(copies.is_empty());
        assert!(!called, "the overlay must stay hidden for the fallback");
    }

    #[test]
    fn map_concurrently_overlaps_items_and_keeps_their_order() {
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;

        // Each item waits until both have started, which only happens when
        // they overlap; run one by one, the first times out.
        let started = (Mutex::new(0), Condvar::new());
        let results = map_concurrently(&[1, 2], |item| {
            let (count, changed) = &started;
            let mut count = count.lock().unwrap();
            *count += 1;
            changed.notify_all();
            let (_count, wait) = changed
                .wait_timeout_while(count, Duration::from_secs(5), |count| *count < 2)
                .unwrap();
            (*item, !wait.timed_out())
        });

        assert_eq!(results, [(1, true), (2, true)]);
    }

    #[test]
    fn no_arguments_launch_graphical_default() {
        let cli = Cli::try_parse_from(["crabture"]).expect("valid cli");

        assert_eq!(cli_intent(&cli), CliIntent::GraphicalDefault);
    }

    #[test]
    fn measure_opens_the_graphical_ui_without_advertising_itself() {
        let cli = Cli::try_parse_from(["crabture", "--measure"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::Measure);

        // A benchmark run never captures, even when combined with capture flags.
        let cli = Cli::try_parse_from(["crabture", "--measure", "--instant"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::Measure);

        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("--measure"));
    }

    #[test]
    fn pick_color_is_its_own_command() {
        let cli = Cli::try_parse_from(["crabture", "--pick-color"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::PickColor);
        assert!(!cli.no_copy);

        let cli =
            Cli::try_parse_from(["crabture", "--pick-color", "--no-copy"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::PickColor);
        assert!(cli.no_copy);

        // `--no-copy` means nothing on its own.
        assert!(Cli::try_parse_from(["crabture", "--no-copy"]).is_err());

        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("--pick-color"));
        assert!(help.contains("--no-copy"));
    }

    #[test]
    fn a_picked_color_is_printed_and_copied_unless_told_not_to() {
        let mut copied = Vec::new();
        let mut out = Vec::new();
        finish_pick("#12abef", true, &mut out, |color| {
            copied.push(color.to_string());
            Ok(())
        })
        .expect("pick finishes");
        assert_eq!(String::from_utf8(out).unwrap(), "#12abef\n");
        assert_eq!(copied, ["#12abef"]);

        let mut out = Vec::new();
        finish_pick("#000000", false, &mut out, |_| panic!("--no-copy copied"))
            .expect("pick finishes");
        assert_eq!(String::from_utf8(out).unwrap(), "#000000\n");
    }

    #[test]
    fn explicit_direct_capture_flags_remain_direct() {
        let cli = Cli::try_parse_from(["crabture", "--instant"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::DirectCapture);

        let cli = Cli::try_parse_from(["crabture", "--select"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::DirectCapture);

        let cli = Cli::try_parse_from(["crabture", "--region", "1,2,3x4"]).expect("valid cli");
        assert_eq!(cli_intent(&cli), CliIntent::DirectCapture);
    }

    #[test]
    fn select_help_documents_fast_immediate_capture_path() {
        let help = Cli::command().render_long_help().to_string();

        assert!(help.contains("Fast immediate area capture with cursor"));
    }

    #[test]
    fn cli_help_documents_graphical_default_and_direct_capture_commands() {
        let help = Cli::command().render_long_help().to_string();

        assert!(help.contains("Run without arguments to open the graphical screenshot UI"));
        assert!(help.contains("--menu"));
        assert!(help.contains("--instant"));
        assert!(help.contains("--select"));
        assert!(help.contains("--region"));
        assert!(help.contains("--monitor"));
    }

    #[test]
    fn cancel_has_no_capture_side_effect_intent() {
        let mut session = CaptureSession::default();

        assert_eq!(
            session.handle(SessionCommand::Cancel),
            SessionOutcome::Cancelled
        );
    }

    #[test]
    fn graphical_full_screen_capture_selects_named_output() {
        let first = image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 0, 0, 255]));
        let second = image::RgbaImage::from_pixel(3, 3, image::Rgba([2, 0, 0, 255]));
        let screenshots = vec![
            snapshot("HDMI-A-1", 0, 0, first),
            snapshot("eDP-1", 1920, 0, second),
        ];

        let selected = selected_full_screen_image(
            &screenshots,
            &FullScreenSelection {
                output_name: Some("eDP-1".to_string()),
            },
        )
        .expect("selects target output");

        assert_eq!(selected.dimensions(), (3, 3));
    }

    #[test]
    fn graphical_full_screen_capture_falls_back_to_first_output() {
        let first = image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 0, 0, 255]));
        let second = image::RgbaImage::from_pixel(3, 3, image::Rgba([2, 0, 0, 255]));
        let screenshots = vec![
            snapshot("HDMI-A-1", 0, 0, first),
            snapshot("eDP-1", 1920, 0, second),
        ];

        let selected = selected_full_screen_image(
            &screenshots,
            &FullScreenSelection {
                output_name: Some("unknown".to_string()),
            },
        )
        .expect("falls back to first output");

        assert_eq!(selected.dimensions(), (2, 2));
    }

    #[test]
    fn window_crop_selects_output_by_logical_containment() {
        // Two side-by-side 1× outputs.
        let left = image::RgbaImage::from_pixel(100, 100, image::Rgba([1, 0, 0, 255]));
        let right = image::RgbaImage::from_pixel(100, 100, image::Rgba([2, 0, 0, 255]));
        let snapshots = vec![
            snapshot("HDMI-A-1", 0, 0, left),
            snapshot("eDP-1", 100, 0, right),
        ];

        // Window fully inside the right output at logical (110, 20) size 30×40.
        let cropped = crop_logical_rect_from_snapshots(&snapshots, (110, 20, 30, 40))
            .expect("window overlaps a captured output");

        assert_eq!(cropped.dimensions(), (30, 40));
        // It cropped from the right output (red channel 2), not the left.
        assert_eq!(cropped.get_pixel(0, 0).0[0], 2);
    }

    #[test]
    fn window_crop_maps_logical_rect_to_physical_on_hidpi() {
        // A single 2× output: 100×100 logical, 200×200 physical.
        let physical = image::RgbaImage::from_pixel(200, 200, image::Rgba([3, 0, 0, 255]));
        let snapshots = vec![OutputSnapshot {
            logical: LogicalOutput {
                name: "eDP-1".to_string(),
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            image: physical,
        }];

        // Logical window (10, 10) size 20×20 → physical (20, 20) size 40×40.
        let cropped = crop_logical_rect_from_snapshots(&snapshots, (10, 10, 20, 20))
            .expect("window overlaps the output");

        assert_eq!(cropped.dimensions(), (40, 40));
    }

    #[test]
    fn window_crop_returns_none_when_outside_all_outputs() {
        let only = image::RgbaImage::from_pixel(100, 100, image::Rgba([1, 0, 0, 255]));
        let snapshots = vec![snapshot("eDP-1", 0, 0, only)];

        // Window far off to the right of the only output.
        assert!(crop_logical_rect_from_snapshots(&snapshots, (500, 500, 20, 20)).is_none());
    }

    #[test]
    fn jpeg_encoder_uses_high_quality() {
        // High-frequency content so quality differences are pronounced.
        let img = image::RgbaImage::from_fn(64, 64, |x, y| {
            let v = ((x * 7 + y * 13) % 256) as u8;
            image::Rgba([v, v.wrapping_mul(3), v.wrapping_add(90), 255])
        });

        let mut high = Vec::new();
        write_jpeg(&mut high, &img).expect("encodes jpeg");

        // Compare against the image crate's default-quality (75) encoder.
        let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
        let mut default = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new(&mut default);
        image::ImageEncoder::write_image(
            encoder,
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .expect("encodes default jpeg");

        // Valid JPEG magic bytes.
        assert_eq!(&high[..2], &[0xFF, 0xD8]);
        // Quality 92 retains more detail, so the file is larger than quality 75.
        assert!(
            high.len() > default.len(),
            "quality 92 ({}) should be larger than default 75 ({})",
            high.len(),
            default.len()
        );
        // And it round-trips back to the original dimensions.
        let decoded = image::load_from_memory(&high).expect("decodes jpeg");
        assert_eq!((decoded.width(), decoded.height()), (64, 64));
    }

    #[test]
    fn graphical_window_capture_reports_helpful_feedback() {
        let mut session = CaptureSession::default();
        session.handle(SessionCommand::SetMode(crate::session::CaptureMode::Window));

        assert_eq!(
            session.handle(SessionCommand::Capture),
            SessionOutcome::Unsupported(
                "Click a window before capturing, or switch to Area/Full Screen if window capture is unavailable."
                    .to_string()
            )
        );
    }

    #[test]
    fn maps_window_target_to_output_physical_coordinates() {
        assert_eq!(
            map_window_target_to_monitor_bounds((400, 225), (800, 450), (1920, 0, 1200, 675)),
            (2520, 338)
        );
    }

    #[test]
    fn window_target_selection_ignores_minimized_or_empty_windows() {
        let target = (60, 60);

        assert!(!window_candidate_contains_point(
            &WindowCandidate {
                id: 1,
                x: 10,
                y: 10,
                width: 100,
                height: 100,
                minimized: true,
            },
            target
        ));
        assert!(!window_candidate_contains_point(
            &WindowCandidate {
                id: 2,
                x: 10,
                y: 10,
                width: 0,
                height: 100,
                minimized: false,
            },
            target
        ));
        assert!(window_candidate_contains_point(
            &WindowCandidate {
                id: 3,
                x: 10,
                y: 10,
                width: 100,
                height: 100,
                minimized: false,
            },
            target
        ));
    }

    #[test]
    fn successful_window_backend_selection_uses_target_point() {
        let candidates = [
            WindowCandidate {
                id: 2,
                x: 50,
                y: 50,
                width: 100,
                height: 100,
                minimized: false,
            },
            WindowCandidate {
                id: 1,
                x: 0,
                y: 0,
                width: 500,
                height: 500,
                minimized: false,
            },
        ];

        assert_eq!(
            selected_window_candidate(&candidates, &[(75, 75)]),
            Some(&candidates[0])
        );
        assert_eq!(
            selected_window_candidate(&candidates, &[(200, 200)]),
            Some(&candidates[1])
        );
        assert_eq!(selected_window_candidate(&candidates, &[(600, 600)]), None);
    }

    #[test]
    fn window_target_selection_tries_coordinate_fallbacks_in_order() {
        let candidates = [
            WindowCandidate {
                id: 1,
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                minimized: false,
            },
            WindowCandidate {
                id: 2,
                x: 500,
                y: 100,
                width: 200,
                height: 200,
                minimized: false,
            },
        ];

        assert_eq!(
            selected_window_candidate(&candidates, &[(300, 300), (550, 150)]),
            Some(&candidates[1])
        );
    }

    #[test]
    fn parses_visible_hyprland_clients_as_window_candidates() {
        let clients = serde_json::json!([
            {
                "mapped": true,
                "hidden": false,
                "visible": true,
                "workspace": { "id": 3 },
                "focusHistoryID": 1,
                "at": [8, 47],
                "size": [1066, 1295]
            },
            {
                "mapped": true,
                "hidden": true,
                "visible": false,
                "workspace": { "id": 3 },
                "at": [0, 0],
                "size": [100, 100]
            }
        ]);

        assert_eq!(
            hyprland_window_candidates(&clients, &[3]),
            vec![WindowCandidate {
                id: 0,
                x: 8,
                y: 47,
                width: 1066,
                height: 1295,
                minimized: false,
            }]
        );
    }

    #[test]
    fn hyprland_window_candidates_ignore_inactive_workspaces() {
        let clients = serde_json::json!([
            {
                "mapped": true,
                "hidden": false,
                "visible": true,
                "workspace": { "id": 2 },
                "at": [0, 0],
                "size": [2160, 1350]
            },
            {
                "mapped": true,
                "hidden": false,
                "visible": true,
                "workspace": { "id": 3 },
                "at": [1086, 47],
                "size": [1066, 1295]
            }
        ]);

        assert_eq!(
            hyprland_window_candidates(&clients, &[3]),
            vec![WindowCandidate {
                id: 1,
                x: 1086,
                y: 47,
                width: 1066,
                height: 1295,
                minimized: false,
            }]
        );
    }

    #[test]
    fn hyprland_pinned_windows_are_candidates_on_every_workspace() {
        let clients = serde_json::json!([
            {
                "mapped": true,
                "hidden": false,
                "visible": true,
                "pinned": true,
                "workspace": { "id": 2 },
                "at": [20, 30],
                "size": [200, 100]
            }
        ]);

        assert_eq!(
            hyprland_window_candidates(&clients, &[3]),
            vec![WindowCandidate {
                id: 0,
                x: 20,
                y: 30,
                width: 200,
                height: 100,
                minimized: false,
            }]
        );
    }

    #[test]
    fn parses_active_hyprland_workspace_for_target_output() {
        let monitors = serde_json::json!([
            {
                "name": "eDP-1",
                "activeWorkspace": { "id": 3 }
            },
            {
                "name": "HDMI-A-1",
                "activeWorkspace": { "id": 9 }
            }
        ]);

        assert_eq!(
            parse_hyprland_active_workspace_ids(&monitors, Some("eDP-1")),
            vec![3]
        );
        assert_eq!(
            parse_hyprland_active_workspace_ids(&monitors, None),
            vec![3, 9]
        );
    }

    #[test]
    fn selects_output_with_largest_window_overlap() {
        let outputs = [
            LogicalOutput {
                name: "eDP-1".to_string(),
                x: 0,
                y: 0,
                width: 1200,
                height: 800,
            },
            LogicalOutput {
                name: "HDMI-A-1".to_string(),
                x: 1200,
                y: 0,
                width: 1200,
                height: 800,
            },
        ];

        assert_eq!(
            output_for_logical_rect(&outputs, (1100, 100, 400, 400)).map(|output| &output.name),
            Some(&"HDMI-A-1".to_string())
        );
        assert_eq!(
            output_for_logical_rect(&outputs, (3000, 100, 400, 400)),
            None
        );
    }

    #[test]
    fn window_capture_error_labels_selected_window() {
        assert_eq!(
            window_label(Some("Terminal".to_string()), Some("cargo test".to_string())),
            " (Terminal: cargo test)"
        );
        assert_eq!(window_label(None, None), "");
    }

    #[test]
    fn expands_hyprland_window_capture_for_configured_border() {
        assert_eq!(
            expand_logical_rect((100, 200, 640, 480), 2),
            (98, 198, 644, 484)
        );
        assert_eq!(
            expand_logical_rect((100, 200, 640, 480), 0),
            (100, 200, 640, 480)
        );
    }

    #[test]
    fn clamps_hyprland_window_capture_to_output_bounds() {
        let output = LogicalOutput {
            name: "eDP-1".to_string(),
            x: 0,
            y: 0,
            width: 1200,
            height: 800,
        };

        assert_eq!(
            clamp_logical_rect_to_output((-2, 10, 102, 50), &output),
            Some((0, 10, 100, 50))
        );
        assert_eq!(
            clamp_logical_rect_to_output((1400, 10, 100, 50), &output),
            None
        );
    }

    #[test]
    fn parses_hyprland_border_size_option() {
        let value = serde_json::json!({ "int": 3 });
        let disabled = serde_json::json!({ "int": 0 });
        let invalid = serde_json::json!({ "int": -1 });

        assert_eq!(parse_hyprland_border_size(&value), Some(3));
        assert_eq!(parse_hyprland_border_size(&disabled), Some(0));
        assert_eq!(parse_hyprland_border_size(&invalid), None);
    }

    #[test]
    fn graphical_area_capture_defaults_to_clipboard_output() {
        assert_eq!(
            GraphicalPreferences::default().output,
            OutputDestination::Clipboard
        );
        assert_eq!(GraphicalPreferences::default().format, GraphicalFormat::Png);
        assert_eq!(
            GraphicalPreferences::default().location,
            SaveLocationChoice::Screenshots
        );
    }

    #[test]
    fn graphical_output_preferences_map_every_output_and_format_to_save_pipeline() {
        let cases = [
            (OutputDestination::Clipboard, SaveHow::Copy),
            (OutputDestination::Save, SaveHow::Save),
            (OutputDestination::CopyAndSave, SaveHow::CopyAndSave),
        ];

        for (output, how) in cases {
            for format in [GraphicalFormat::Png, GraphicalFormat::Jpg] {
                let preferences = GraphicalPreferences {
                    output,
                    format,
                    location: SaveLocationChoice::Screenshots,
                    mode: crate::session::CaptureMode::Area,
                    cursor: false,
                    guides: false,
                    quick: QuickMode::Off,
                };

                assert_eq!(graphical_save_plan(preferences), (how, format.as_str()));
            }
        }
    }

    #[test]
    fn graphical_preferences_round_trip_to_disk_format() {
        let preferences = GraphicalPreferences {
            output: OutputDestination::CopyAndSave,
            format: GraphicalFormat::Jpg,
            location: SaveLocationChoice::CurrentDirectory,
            mode: crate::session::CaptureMode::Window,
            cursor: true,
            guides: true,
            quick: QuickMode::Save,
        };

        assert_eq!(
            parse_graphical_preferences(&serialize_graphical_preferences(&preferences)),
            Some(preferences)
        );
    }

    #[test]
    fn the_after_command_is_read_and_kept_when_preferences_are_rewritten() {
        let hand_edited = format!(
            "{}after = curl -s -F file=@{{file}} https://0x0.st \n",
            serialize_graphical_preferences(&GraphicalPreferences::default())
        );
        assert_eq!(
            parse_graphical_preferences(&hand_edited),
            Some(GraphicalPreferences::default())
        );
        let after = after_command(&hand_edited);
        assert_eq!(
            after.as_deref(),
            Some("curl -s -F file=@{file} https://0x0.st")
        );

        let changed = GraphicalPreferences {
            output: OutputDestination::Save,
            ..GraphicalPreferences::default()
        };
        let rewritten = preferences_file(&changed, &hand_edited);
        assert_eq!(parse_graphical_preferences(&rewritten), Some(changed));
        assert_eq!(after_command(&rewritten), after);
    }

    #[test]
    fn history_and_file_name_are_read_and_kept_when_preferences_are_rewritten() {
        let hand_edited = format!(
            "{}history = 3\nfile_name = shot_%H%M \n",
            serialize_graphical_preferences(&GraphicalPreferences::default())
        );
        assert_eq!(
            parse_graphical_preferences(&hand_edited),
            Some(GraphicalPreferences::default())
        );
        assert_eq!(history_limit(&hand_edited), 3);
        assert_eq!(file_name_template(&hand_edited), "shot_%H%M");

        let rewritten = preferences_file(&GraphicalPreferences::default(), &hand_edited);
        assert_eq!(history_limit(&rewritten), 3);
        assert_eq!(file_name_template(&rewritten), "shot_%H%M");
    }

    #[test]
    fn history_and_file_name_fall_back_to_their_defaults() {
        let plain = serialize_graphical_preferences(&GraphicalPreferences::default());
        assert_eq!(history_limit(&plain), history::DEFAULT_KEEP);
        assert_eq!(
            history_limit(&format!("{plain}history=lots\n")),
            history::DEFAULT_KEEP
        );
        assert_eq!(history_limit(&format!("{plain}history=0\n")), 0);
        assert_eq!(file_name_template(&plain), history::DEFAULT_TEMPLATE);
        assert_eq!(
            file_name_template(&format!("{plain}file_name=  \n")),
            history::DEFAULT_TEMPLATE
        );
    }

    #[test]
    fn no_or_a_blank_after_line_means_no_after_command() {
        let plain = serialize_graphical_preferences(&GraphicalPreferences::default());
        assert_eq!(after_command(&plain), None);
        assert_eq!(after_command(&format!("{plain}after=  \n")), None);
        assert_eq!(
            preferences_file(&GraphicalPreferences::default(), &plain),
            plain
        );
    }

    #[test]
    fn the_cursor_preference_is_stored_and_defaults_to_hidden() {
        let shown = GraphicalPreferences {
            cursor: true,
            ..GraphicalPreferences::default()
        };
        assert!(serialize_graphical_preferences(&shown).contains("cursor=true\n"));
        assert_eq!(
            parse_graphical_preferences(
                "output=clipboard\nformat=png\nlocation=screenshots\nmode=area\ncursor=false\n"
            ),
            Some(GraphicalPreferences::default())
        );
        // Files written before the option keep working, with the cursor hidden.
        assert_eq!(
            parse_graphical_preferences(
                "output=clipboard\nformat=png\nlocation=screenshots\nmode=area\n"
            ),
            Some(GraphicalPreferences::default())
        );
        assert_eq!(
            parse_graphical_preferences(
                "output=clipboard\nformat=png\nlocation=screenshots\nmode=area\ncursor=maybe\n"
            ),
            None
        );
    }

    #[test]
    fn the_guides_preference_is_stored_and_defaults_to_off() {
        let shown = GraphicalPreferences {
            guides: true,
            ..GraphicalPreferences::default()
        };
        assert!(serialize_graphical_preferences(&shown).contains("guides=true\n"));
        assert_eq!(
            parse_graphical_preferences(&serialize_graphical_preferences(&shown)),
            Some(shown)
        );
        // Files written before the option keep working, with the guides off.
        assert_eq!(
            parse_graphical_preferences(
                "output=clipboard\nformat=png\nlocation=screenshots\nmode=area\ncursor=false\n"
            ),
            Some(GraphicalPreferences::default())
        );
    }

    #[test]
    fn the_quick_preference_is_stored_and_defaults_to_off() {
        let shown = GraphicalPreferences {
            quick: QuickMode::Copy,
            ..GraphicalPreferences::default()
        };
        assert!(serialize_graphical_preferences(&shown).contains("quick=copy\n"));
        assert_eq!(
            parse_graphical_preferences(&serialize_graphical_preferences(&shown)),
            Some(shown)
        );
        // Files written before the option keep working, with quick mode off.
        assert_eq!(
            parse_graphical_preferences(
                "output=clipboard\nformat=png\nlocation=screenshots\nmode=area\ncursor=false\nguides=false\n"
            ),
            Some(GraphicalPreferences::default())
        );
        assert_eq!(
            parse_graphical_preferences(
                "output=clipboard\nformat=png\nlocation=screenshots\nmode=area\nquick=fast\n"
            ),
            None
        );
    }

    #[test]
    fn a_quick_capture_keeps_the_toolbar_output_for_next_time() {
        let shown = GraphicalPreferences {
            output: OutputDestination::CopyAndSave,
            quick: QuickMode::Copy,
            ..GraphicalPreferences::default()
        };
        let captured = shown.quick_release(false).unwrap();
        assert_eq!(stored_preferences(captured, Some(shown)), shown);
        // Without the toolbar's state, the capture's own preferences are kept.
        assert_eq!(stored_preferences(captured, None), captured);
    }

    #[test]
    fn a_pin_is_never_stored_as_the_output() {
        let shown = GraphicalPreferences {
            output: OutputDestination::Save,
            ..GraphicalPreferences::default()
        };
        let pinned = GraphicalPreferences {
            output: OutputDestination::Pin,
            ..shown
        };
        assert_eq!(stored_preferences(pinned, Some(shown)), shown);
        assert_eq!(
            stored_preferences(pinned, None).output,
            OutputDestination::default()
        );
    }

    #[test]
    fn a_pin_shows_over_the_spot_it_was_captured_from() {
        let output = LogicalOutput {
            name: "DP-1".into(),
            x: 1920,
            y: 0,
            width: 1280,
            height: 800,
        };
        // A scale-2 output: 2560x1600 pixels for 1280x800 logical.
        let at = pin_placement(&output, (2560, 1600), (400, 200), Some((100.0, 50.0)));
        assert_eq!(
            at,
            pin::Placement {
                output: Some("DP-1".into()),
                origin: (1920, 0),
                x: 100,
                y: 50,
                ratio: 2.0,
            }
        );
        // With no spot, it is centred on the output.
        let centred = pin_placement(&output, (2560, 1600), (400, 200), None);
        assert_eq!((centred.x, centred.y), (540, 350));
    }

    #[test]
    fn an_area_pin_starts_at_the_area_corner_in_logical_pixels() {
        let output = LogicalOutput {
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
        };
        // The overlay drew on a 2560x1600 surface for this output.
        assert_eq!(pin_spot((200, 100), (2560, 1600), &output), (100.0, 50.0));
        // A surface the size of the output maps one to one.
        assert_eq!(pin_spot((200, 100), (1280, 800), &output), (200.0, 100.0));
        // A surface that reports no size leaves the corner as it is.
        assert_eq!(pin_spot((200, 100), (0, 0), &output), (200.0, 100.0));
    }

    #[test]
    fn a_guides_toggle_is_kept_even_when_the_hud_is_cancelled() {
        let loaded = GraphicalPreferences::default();
        let shown = GraphicalPreferences {
            guides: true,
            mode: crate::session::CaptureMode::Window,
            ..loaded
        };
        assert_eq!(
            toggle_change(loaded, shown),
            Some(GraphicalPreferences {
                guides: true,
                ..loaded
            })
        );
    }

    #[test]
    fn a_cursor_toggle_is_kept_even_when_the_hud_is_cancelled() {
        let loaded = GraphicalPreferences {
            format: GraphicalFormat::Jpg,
            ..GraphicalPreferences::default()
        };
        // Only the cursor choice outlives a cancel, not the other toggles.
        let shown = GraphicalPreferences {
            cursor: true,
            output: OutputDestination::Save,
            ..loaded
        };
        assert_eq!(
            toggle_change(loaded, shown),
            Some(GraphicalPreferences {
                cursor: true,
                ..loaded
            })
        );
        assert_eq!(toggle_change(loaded, loaded), None);
    }

    #[test]
    fn corrupt_or_stale_graphical_preferences_do_not_parse() {
        assert_eq!(parse_graphical_preferences("not preferences"), None);
        assert_eq!(
            parse_graphical_preferences(
                "output=stale\nformat=png\nlocation=screenshots\nmode=area\n"
            ),
            None
        );
    }

    #[test]
    fn appearance_fields_are_not_stored_in_capture_preferences() {
        let serialized = serialize_graphical_preferences(&GraphicalPreferences::default());
        assert!(!serialized.contains("theme"));
        assert!(!serialized.contains("font"));
        assert!(!serialized.contains("appearance"));
        assert_eq!(
            parse_graphical_preferences(
                "theme_file=swatches.toml\noutput=clipboard\nformat=png\nlocation=screenshots\nmode=area\n"
            ),
            None
        );
    }

    #[test]
    fn clipboard_output_uses_background_daemon_for_persistence() {
        let command = clipboard_daemon_command(
            PathBuf::from("/usr/bin/crabture"),
            PathBuf::from("/tmp/crabture_clip_123.png"),
        );

        assert_eq!(command.exe, PathBuf::from("/usr/bin/crabture"));
        assert_eq!(
            command.image_path,
            PathBuf::from("/tmp/crabture_clip_123.png")
        );
        assert_eq!(
            command.args(),
            [
                OsStr::new("--__clipboard-daemon"),
                OsStr::new("/tmp/crabture_clip_123.png")
            ]
        );
    }

    fn history_of(millis: &[u128]) -> Vec<history::Entry> {
        millis
            .iter()
            .map(|millis| history::Entry {
                path: PathBuf::from(format!("/state/history/{millis:013}.png")),
                millis: *millis,
            })
            .collect()
    }

    #[test]
    fn the_history_listing_numbers_captures_from_the_newest() {
        // 2027-01-01 10:00:00 and 09:30:05 UTC.
        let entries = history_of(&[1_798_797_600_000, 1_798_795_805_000]);
        assert_eq!(
            history_listing(&entries, time::UtcOffset::from_hms(1, 0, 0).unwrap()),
            concat!(
                "  1  2027-01-01 11:00:00  /state/history/1798797600000.png\n",
                "  2  2027-01-01 10:30:05  /state/history/1798795805000.png\n",
            )
        );
        assert_eq!(
            history_listing(&[], time::UtcOffset::UTC),
            "No captures in the history yet.\n"
        );
    }

    #[test]
    fn a_history_entry_is_picked_by_its_number() {
        let entries = history_of(&[3, 2, 1]);
        assert_eq!(pick_history_entry(&entries, "1").unwrap().millis, 3);
        assert_eq!(pick_history_entry(&entries, "3").unwrap().millis, 1);
        for wrong in ["0", "4", "last"] {
            let err = pick_history_entry(&entries, wrong).unwrap_err().to_string();
            assert!(err.contains("1 to 3"), "{wrong}: {err}");
        }
        assert!(
            pick_history_entry(&[], "1")
                .unwrap_err()
                .to_string()
                .contains("empty")
        );
    }

    #[test]
    fn a_saved_capture_is_copied_as_the_file_it_was_saved_to() {
        let command = ClipboardDaemonCommand {
            file: Some(PathBuf::from("/home/me/Pictures/shot.png")),
            ..clipboard_daemon_command(
                PathBuf::from("/usr/bin/crabture"),
                PathBuf::from("/tmp/crabture_clip_123.rgba"),
            )
        };
        assert_eq!(
            command.args(),
            [
                OsStr::new("--__clipboard-daemon"),
                OsStr::new("/tmp/crabture_clip_123.rgba"),
                OsStr::new("--__clipboard-file"),
                OsStr::new("/home/me/Pictures/shot.png"),
            ]
        );
    }

    #[test]
    fn clipboard_temp_image_round_trips_raw_rgba_data() {
        let path = env::temp_dir().join(format!("crabture_clip_test_{}.rgba", process::id()));
        let img = image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 128, 255, 255])
            .expect("test image dimensions match pixel data");

        write_clipboard_image(&path, &img).expect("write clipboard image");
        let decoded = read_clipboard_image(&path).expect("read clipboard image");
        fs::remove_file(&path).ok();

        assert_eq!(decoded, img);
    }

    #[test]
    fn clipboard_temp_text_round_trips_and_is_told_from_an_image() {
        let dir = env::temp_dir();
        let text = dir.join(format!("crabture_clip_test_{}.txt", process::id()));
        let image = dir.join(format!("crabture_clip_test_{}.img", process::id()));
        write_clipboard_text(&text, "#ab12cd").expect("write clipboard text");
        let img = image::RgbaImage::from_raw(1, 1, vec![1, 2, 3, 255]).unwrap();
        write_clipboard_image(&image, &img).expect("write clipboard image");
        let read = read_clipboard_text(&text).expect("read clipboard text");
        let not_text = read_clipboard_text(&image).expect("read clipboard image");
        fs::remove_file(&text).ok();
        fs::remove_file(&image).ok();

        assert_eq!(read.as_deref(), Some("#ab12cd"));
        assert_eq!(not_text, None);
    }

    #[test]
    fn maps_logical_selection_to_fractional_scaled_physical_crop() {
        let crop = map_selection_to_physical_crop((10, 20, 100, 50), (800, 450), (1200, 675));

        assert_eq!(
            crop,
            PhysicalCrop {
                x: 15,
                y: 30,
                w: 150,
                h: 75,
            }
        );
    }

    #[test]
    fn maps_selection_to_physical_crop_with_bounds_clamping() {
        let crop = map_selection_to_physical_crop((790, 440, 30, 30), (800, 450), (1200, 675));

        assert_eq!(
            crop,
            PhysicalCrop {
                x: 1185,
                y: 660,
                w: 15,
                h: 15,
            }
        );
    }

    #[test]
    fn cancellation_keeps_session_from_requesting_output() {
        let mut session = CaptureSession::default();

        assert_ne!(
            session.handle(SessionCommand::Cancel),
            SessionOutcome::CaptureArea(
                AreaSelection {
                    rect: (1, 1, 2, 2),
                    surface_size: (10, 10),
                    output_name: None,
                    annotations: Vec::new(),
                },
                GraphicalPreferences::default()
            )
        );
    }

    fn last_region_on(output: &str) -> LastRegion {
        LastRegion {
            output: output.to_string(),
            rect: (10, 20, 30, 40),
            surface: (100, 100),
        }
    }

    #[test]
    fn last_region_flag_is_a_direct_capture() {
        let cli = Cli::try_parse_from(["crabture", "--last-region", "--copy"]).expect("valid cli");
        assert!(cli.last_region && cli.copy);
        assert_eq!(cli_intent(&cli), CliIntent::DirectCapture);
    }

    #[test]
    fn the_last_region_is_cropped_from_its_own_output() {
        let mut second = image::RgbaImage::from_pixel(200, 200, image::Rgba([0, 0, 0, 255]));
        // The region on a 2x output: its top-left pixel is at (20, 40).
        second.put_pixel(20, 40, image::Rgba([255, 0, 0, 255]));
        let snapshots = vec![
            snapshot("eDP-1", 0, 0, image::RgbaImage::new(100, 100)),
            snapshot("DP-1", 100, 0, second),
        ];
        let img = last_region_image(&snapshots, &last_region_on("DP-1")).expect("cropped");
        assert_eq!(img.dimensions(), (60, 80));
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn the_last_region_fails_when_its_output_is_gone() {
        let snapshots = vec![snapshot("eDP-1", 0, 0, image::RgbaImage::new(100, 100))];
        let err = last_region_image(&snapshots, &last_region_on("DP-1"))
            .expect_err("no fallback to another output");
        assert!(err.to_string().contains("DP-1"), "{err}");
    }
}
