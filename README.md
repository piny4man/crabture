# crabture

Standalone Linux screenshot tool written in Rust. No external dependencies required — works on both X11 and Wayland.

[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue.svg)](LICENSE)
[![CI](https://github.com/piny4man/crabture/actions/workflows/ci.yml/badge.svg)](https://github.com/piny4man/crabture/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/crabture.svg)](https://crates.io/crates/crabture)

## Features

- **Graphical screenshot UI** — default overlay with area, window, and full-screen modes
- **Full-screen capture** — instant screenshot of primary or any monitor
- **Region capture** — specify exact coordinates (`x,y,WxH`)
- **Interactive area selection** — click and drag with visual overlay feedback
- **Annotations** — draw arrows, lines, rectangles, ellipses, pen strokes and highlighter marks on the selected area before it is copied or saved
- **Pin to screen** — float a capture above every window, to move, zoom, copy or save later
- **After-save command** — run your own command on every saved capture, such as an upload, and get the link it prints on the clipboard
- **Interactive TUI** — optional guided menu for timing, target, and save method
- **Multi-monitor support** — list and capture any connected monitor
- **Clipboard support** — copy screenshots directly to the clipboard, as an image and as the file, so file managers and chat apps can paste it too
- **Capture history** — the last 10 captures are kept, to list or copy again with `crabture --history`
- **File name template** — name saved captures with a strftime template
- **Delayed capture** — configurable countdown (5/10/20/30/60 seconds)
- **Desktop notifications** — status feedback via system notifications
- **Multiple formats** — save as PNG or JPG
- **XDG-compliant** — respects `XDG_SCREENSHOTS_DIR`, falls back to `~/Pictures`

## What You Can Do

Crabture can capture screenshots in three main ways:

- Open the graphical overlay and choose an area, window, or full screen target.
- Run direct commands for scripts, keybindings, launchers, and automation.
- Use the legacy terminal menu if you prefer a step-by-step TUI.

By default, graphical captures copy the image to your clipboard. You can switch the graphical UI to save files or copy plus save, and those choices are remembered between runs.

Optional shared [Swatches](https://crates.io/crates/swatches) themes live in a separate appearance file so capture preferences cannot overwrite them. See [Appearance](#appearance).

## Installation

### From crates.io

```sh
cargo install crabture --locked
```

`--locked` installs against the dependency versions tested in `Cargo.lock`. It is
recommended because `cargo install` otherwise re-resolves dependencies to their
newest versions, which can pull in a release that fails to build.

### From source

```sh
git clone https://github.com/piny4man/crabture.git
cd crabture
cargo build --release
# binary at target/release/crabture
```

### Build dependencies

These are only needed when **building from source**. Prebuilt binaries from the
[releases page](https://github.com/piny4man/crabture/releases) have no extra
runtime dependencies.

#### Debian / Ubuntu

```sh
sudo apt-get install -y \
  libclang-dev libwayland-dev libpipewire-0.3-dev libegl-dev \
  libgbm-dev libdrm-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev
```

#### Arch Linux

```sh
sudo pacman -S clang libxcb wayland pipewire
```

## Usage

Most users should start here:

```sh
crabture
```

That opens the graphical overlay. Choose `AREA`, `WINDOW`, or `SCREEN`, then capture the target. Use `Escape`, right-click, or `CANCEL` to leave without changing files or the clipboard.

### Common Tasks

| Want to... | Run |
| --- | --- |
| Open the graphical screenshot UI | `crabture` |
| Capture the full primary screen immediately | `crabture --instant` |
| Capture monitor 2 immediately | `crabture --monitor 2` |
| Draw a fast area selection directly | `crabture --select` |
| Capture the last area again and copy it | `crabture --last-region --copy` |
| Pick a color from the screen, print and copy it | `crabture --pick-color` |
| Pick a color and only print it | `crabture --pick-color --no-copy` |
| Capture exact coordinates | `crabture --region 100,200,800x600` |
| Copy instead of saving from a direct command | `crabture --instant --copy` |
| Save JPG files | `crabture --instant --format jpg` |
| Save direct captures to a directory | `crabture --instant ~/screenshots` |
| List monitor names, sizes, and scale | `crabture --list-monitors` |
| List recent captures, newest first | `crabture --history` |
| Copy the last capture again | `crabture --history --copy 1` |
| Open the legacy terminal menu | `crabture --menu` |

### Command Examples

```sh
# Graphical screenshot UI (default)
crabture

# Legacy interactive TUI
crabture --menu

# Instant full-screen screenshot
crabture --instant

# Capture a specific monitor (1-based index)
crabture --monitor 2

# Interactive area selection
crabture --select

# The area captured last, again, with no overlay
crabture --last-region --copy

# Pick a color: prints #rrggbb, copies it, and notifies
crabture --pick-color

# Pick a color for a script, without touching the clipboard
color=$(crabture --pick-color --no-copy)

# Capture a region by coordinates
crabture --region 100,200,800x600

# Copy to clipboard instead of saving
crabture --instant --copy

# Save as JPG to a specific directory
crabture --instant --format jpg ~/screenshots

# List available monitors
crabture --list-monitors

# Recent captures; print the path of the second one; copy the last one again
crabture --history
crabture --history 2
crabture --history --copy 1
```

Running `crabture` with no arguments opens the graphical overlay. The graphical UI copies captures to the clipboard by default, remembers output preferences, and supports area, window, and full-screen capture. Direct commands such as `--instant`, `--monitor`, `--select`, and `--region` remain available for scripts and automation.

Direct capture commands save files by default. Add `--copy` to copy instead. If you pass a directory path, direct captures save there; otherwise crabture uses `XDG_SCREENSHOTS_DIR` or falls back to `~/Pictures`.

## Graphical Controls

- `AREA`: Draw a rectangle, edit it, then capture the final selection.
- `WINDOW`: Target a window where the platform supports it. If true window capture is unavailable, use area or full-screen capture.
- `SCREEN`: Capture the current display immediately.
- `COPY`, `SAVE`, `COPY+SAVE`: Choose whether graphical captures copy, save, or do both.
- `SCREENSHOTS`, `THIS FOLDER`: Choose where saved graphical captures are written (`THIS FOLDER` is the directory crabture was started from).
- `›` on the Output, Format, and Location buttons: clicking cycles to the next value.
- `PNG`, `JPG`: Choose the saved image format.
- `A`: Area mode. Drag to draw a selection, adjust it, then press `Enter` or click `CAPTURE`. Hold `Shift` while drawing to lock the aspect ratio: square, or the ratio of the last area captured. `Shift` works in `--select` too.
- Quick mode: set `quick=copy` or `quick=save` in the preferences file (`quick=off` is the default) and releasing the drag captures the area at once, with no toolbar step, copying or saving as that line says. A window click in window mode uses that output too. Hold `Ctrl` while releasing to keep the selection and adjust it as usual. Moving or resizing a selection never captures. The toolbar's own output choice stays saved for normal captures.
- `R`: In area mode, bring back the last area captured, on the monitor it was on. It is mapped over if that monitor's resolution changed, and nothing happens if the monitor is not connected. `--last-region` captures it with no overlay and fails when the monitor is gone.
- `E` or `ANNOTATE`: In area mode, with an area selected, open the editor on it, in the same overlay. Drag inside the area to draw with the current tool: `A` arrow, `L` line, `R` rectangle (the default), `E` ellipse, `P` pen, `M` marker (a translucent highlighter). `T` writes text: click where it goes and type; `Enter` starts a new line, `Backspace` erases, and `Escape` or a click elsewhere finishes it (an empty text is dropped). While typing, every key goes into the text except `Ctrl+Z` and `Ctrl+Y`, and the mouse wheel sets the text size. `N` places numbered steps: each click puts the next number (1, 2, 3…) in a circle, and deleting a step renumbers the ones after it. To hide what is under a box, `X` pixelates it, `B` blurs it and `S` spotlights it (everything outside the spotlight boxes is dimmed). The pixelate and blur boxes are made from the captured pixels themselves, so the saved image holds none of the pixels they cover. While the pixelate or blur tool is picked, or a pixelate or blur box is selected, a strength slider appears next to them. It sets how coarse the pixelate blocks are or how wide the blur is: drag it, or click along it. With a box selected, the slider changes that box too, as one undo step. `F` toggles fill on rectangles and ellipses. Hold `Shift` for lines and arrows at 45° steps, squares and circles. `C` and `Shift+C` cycle the colour, from the appearance's accent followed by red, yellow, green, blue, white and black. Clicking the colour swatch on the toolbar opens a popover above it with those colours and the last 5 colours you drew with or picked; click one to use it, or press `Escape` to close it. `I` is the eyedropper: it picks the colour of the captured pixel under the pointer and draws with it. `Shift+I` also copies that colour's hex (`#rrggbb`) to the clipboard. The mouse wheel, `]` and `[` set the stroke width, and `W` steps through the preset widths. A new rectangle, ellipse, line, arrow or text stays selected; click any shape's stroke to select it. Drag anywhere inside the selected shape's frame to move it (a line or an arrow by its stroke), drag its handles to resize it — the corners and side middles of a rectangle or ellipse, the ends of a line or an arrow, with `Shift` for squares and 45° — and press `Delete` or `Backspace` to remove it. Clicking an empty spot lets go of it. `Ctrl+Z` undoes; `Ctrl+Y` or `Ctrl+Shift+Z` redoes. `Enter` or `DONE` captures the area with the shapes drawn in: copy, save and the other outputs all use the annotated image. `Escape` or `BACK` leaves the editor and drops its shapes, so you can adjust the area again. The editor's toolbar row replaces the main one while it is open.
- `W`: Window mode. Move over or click a window target; click captures the selected target.
- `Space`: Switches from area mode to window mode.
- Arrow keys: Move the area selection 1 pixel; with `Shift`, 10 pixels. `Alt`+arrows resize it from the bottom-right corner. Steps are physical pixels of the captured image, so on a scaled (HiDPI) monitor one step is one pixel of the screenshot. Holding a key repeats it.
- Exact size: type digits, `x`, digits (for example `1280x720`), then `Enter` to resize the selection, keeping its top-left corner, or center a new one on the monitor. `Escape` cancels only the typing. Sizes are physical pixels too.
- Size label: a `W×H` label next to the area selection shows its size in physical pixels, or the size being typed. `--select` shows it too, but takes no keys.
- `F`: Full-screen mode. Captures the current display immediately.
- `O`: Cycle output between clipboard, save, and copy plus save.
- `L`: Cycle save location between screenshots directory and current directory.
- `P`: Toggle PNG/JPG format.
- `C` or the `CURSOR` button: Toggle whether the pointer is drawn into captures (off by default). The frame on screen was already captured, so the change applies from the next time crabture opens; the button shows `ON NEXT SHOT` or `OFF NEXT SHOT` until then. The choice is saved even if you cancel, and `--select` uses it too.
- Loupe: while selecting an area (and in `--select`), a magnifier next to the pointer shows the 15×15 pixels around it at 8×, with a pixel grid, the pixel under the pointer marked, its position, and the selection size. It reads the frozen frame, so it shows exactly what will be captured, and hides over the toolbar.
- `M`: Show or hide the loupe for the rest of the session.
- `G`: Toggle crosshair guides: a full-width and a full-height line through the pointer while selecting an area, on every monitor the pointer lines up with. The choice is saved, even if you cancel.
- `X`: Copy the color under the loupe's center to the clipboard as `#rrggbb` and close.
- `F3` or `PIN`: Capture the current target and pin it to the screen instead of copying or saving it. In the editor, `F3` pins the annotated area. See [Pins](#pins).
- `Enter`: Confirm the current mode's target.
- `Escape`, right-click, or `CANCEL`: Exit without writing files or changing the clipboard.

`crabture --pick-color` freezes the screen and shows only the loupe, over an undimmed screen without the pointer drawn in. Click, `X`, or `Enter` picks the color under the loupe's center: crabture prints it to stdout as `#rrggbb`, copies it, and sends a "Color copied" notification. With `--no-copy` it only prints. `Escape` or right-click cancels with a nonzero exit status and prints nothing.

## Pins

A pin is a capture floating above every window, framed in the appearance's accent colour. An area pin first shows exactly over the pixels it came from, a full-screen pin over its monitor, and a window pin in the middle of the window's monitor.

- Drag it to move it.
- The mouse wheel zooms in and out around the pointer; `+`, `-` zoom around its middle and `0` goes back to its real size (25% to 800%).
- `Ctrl+C` copies the capture and `Ctrl+S` saves it, where and how a capture would be saved.
- `Escape`, a double-click or a middle click closes it.

Every pin on a desktop lives in one background process, which exits when the last pin closes. A pin is for one capture only: the toolbar's output choice is not changed by it. On Wayland a pin is a layer-shell surface on the overlay layer and stays on the monitor it was captured on; zooming needs `wp_viewporter`. On X11 it is an undecorated window that asks the window manager to keep it above the others.

## After-save command

Add an `after=` line to the preferences file (`$XDG_CONFIG_HOME/crabture/preferences`, typically `~/.config/crabture/preferences`) and crabture runs it with `sh` each time it saves a capture: from the toolbar, a direct command such as `--instant`, or `Ctrl+S` on a pin. Copying alone runs nothing. `{file}` stands for the saved file, already quoted for the shell, so do not quote it again:

```sh
after=curl -s -F file=@{file} https://0x0.st
```

- If the command prints a URL (the first `http://` or `https://` one in its output), crabture copies the URL in place of the image and the notification shows it.
- The command runs on its own once the capture is saved and copied, so crabture closes as fast as without it. It is stopped after 60 seconds.
- A command that fails or runs out of time shows a notification with its first line of error output or its exit code. Nothing else is reported.
- crabture keeps the `after=` line when it rewrites the preferences file. Remove the line to stop running the command.

## Copy, file names and history

A copied capture is offered as `image/png`, as a `text/uri-list` and as `x-special/gnome-copied-files`: image editors and browsers paste the image, file managers paste a file, and chat apps attach it. The file is the saved capture when it was saved too, or else its entry in the history.

Saved captures are named from the `file_name=` line of the preferences file, a strftime template without the extension. The default is `crabture_%Y-%m-%d_%H-%M-%S` (crabture versions before 0.21 used `screenshot_YYYYMMDD_HHMMSS`). `%Y`, `%y`, `%m`, `%d`, `%H`, `%M`, `%S`, `%j` and `%%` are filled in, other `%` sequences are kept as written, and a `/` becomes `-`. A name that is taken gets `_2`, `_3`… before the extension.

```sh
file_name=shot_%Y%m%d-%H%M%S
history=20
```

crabture keeps the last `history=` captures (10 by default, `0` turns the history off) in `$XDG_STATE_HOME/crabture/history` (typically `~/.local/state/crabture/history`). A saved capture is hard-linked there, so it takes no more space, unless the history is on another file system. Editing the saved file in place therefore changes its history entry too. `crabture --history` lists the entries, numbered from the newest; `crabture --history N` prints the path of entry `N`, and `crabture --history --copy N` copies it again. crabture keeps the `file_name=` and `history=` lines when it rewrites the preferences file.

## Platform Notes

- Wayland wlroots compositors use `libwayshot-xcap` for physical-resolution monitor capture and overlay exclusion. Hyprland window capture uses compositor window metadata when available.
- X11 sessions get the same graphical UI and `--select`, drawn over a frozen copy of the screen, so no compositing manager is needed. crabture uses X11 when no Wayland compositor answers and `DISPLAY` is set. Window capture crops the frozen screen, so anything covering the window is included.
- Direct commands on X11 and non-wlroots compositors capture through `xcap`. If window capture is unavailable, use area or full-screen capture instead.
- Fractional scaling is handled by mapping logical overlay coordinates to physical screenshots; verify scaled and multi-monitor setups with `--list-monitors` if targeting looks unexpected.
- Clipboard output is preserved after the UI exits by a short-lived background clipboard owner process.

## Manual Verification Notes

- Wayland: verify area, window, and full-screen capture on the active compositor; confirm the overlay/HUD is absent from saved and copied images.
- X11: verify area, window, and full-screen capture in the graphical UI, `--select`, and the direct capture commands; confirm the keyboard and pointer work normally after the overlay closes.
- Scaling: verify area crops on 1x, integer-scaled, and fractional-scaled displays.
- Multi-monitor: verify `SCREEN`/`F` captures the intended output and `--list-monitors` reports usable monitor identities.
- Clipboard: verify copied images remain pasteable after the main `crabture` process exits, and that a file manager (Nautilus, Dolphin or Thunar) pastes a copied capture as a file, on both Wayland and X11.
- History: with `history=2`, take three captures and confirm `crabture --history` lists the last two, and that `crabture --history --copy 1` pastes the newest.
- Pins: on both Wayland and X11, at 1x and scaled, pin an area, a window and a full screen, and confirm the area pin covers its pixels exactly. Drag, zoom with the wheel and the keys, copy, save and close each pin (`Escape`, double-click, middle click), with several pins open at once.
- After-save command: with an `after=` command that uploads and prints a URL, save from the toolbar, `--instant` and a pin, and confirm the URL is on the clipboard after the overlay closes. With a failing and a slow command (`sleep 90`), confirm the failure and timeout notifications.
- Annotations: on both Wayland and X11, at 1x and scaled, draw with each tool (with and without `Shift` and fill, at several colours and widths), move and resize them by their frames and handles, delete, undo and redo shapes, then confirm the copied or saved image shows them exactly where the overlay did.

## Appearance

Graphical colors and font are resolved once when the overlay opens. Edit `$XDG_CONFIG_HOME/crabture/appearance.toml` (typically `~/.config/crabture/appearance.toml`) and reopen crabture to apply changes. Capture output/mode/format/location/cursor/guides/quick stay in `$XDG_CONFIG_HOME/crabture/preferences` and are never rewritten by appearance loading. The last area captured, with its monitor's name, is kept next to it in `last_region`.

Without that file, crabture keeps the built-in dark toolbar palette and bundled Roboto Medium. An explicit `[appearance] theme_file` opts into a Swatches v1 theme. Relative paths resolve against the appearance file's directory; `~/` expands to `$HOME`.

| Shared role | Crabture mapping |
| --- | --- |
| `colors.background` | Toolbar panel RGB (native panel alpha kept) |
| `colors.foreground` | Inactive toolbar text/icon RGB (role alpha kept); selection border |
| `colors.accent` | Capture action fill, window-highlight border/fill |
| `colors.muted` | Secondary labels and shortcut hints |
| `colors.selection_background` | Active mode fill; hover wash |
| `colors.selection_foreground` | Active mode labels, shortcuts, and icons |
| `font.family` | Loaded via `fc-match` after an explicit `[font] path`; bundled Roboto if missing |

Capture label and hint colors are not a shared role. Crabture picks black or white from the accent's luminance so the action stays readable when `accent` and the selection pair differ. Without a theme or color overrides, the built-in dark toolbar is kept explicitly and does not go through that mapping.

Explicit `[colors]` / `[font]` fields always win, even when they equal an old default. Overlay dimming, radii, and spacing stay application-owned. A missing or invalid `theme_file` prints a warning to stderr and is ignored; crabture still opens and keeps valid overrides. Unknown keys in `appearance.toml` reject that file and fall back to the built-in appearance.

An optional `[redaction]` table sets the editor's starting strengths, in pixels at 1× scale: `pixelate` (2–48, default 12) is the side of a pixelate block and `blur` (1–32, default 8) is the blur radius. The toolbar slider changes them for that session only. Values out of range are clamped, with a warning on stderr.

```toml
[appearance]
theme_file = "~/themes/swatches.toml"

# Optional per-app overrides:
# [colors]
# accent = "#80D4FF"
# [font]
# family = "JetBrainsMono Nerd Font Mono"
# path = "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf"
```

The same resolved font is used for toolbar measurement, drawing, and pointer hit-testing.

## Architecture Notes

- Capture intent flows through session commands for area, window, and full-screen targets before output handling, keeping capture selection separate from clipboard/file delivery.
- Preferences are version-tolerant key/value data with safe defaults so stale configuration cannot prevent launch.
- Appearance is loaded from a separate TOML file so saving capture preferences cannot clobber theme settings.
- Markup and screen recording are intentionally future work. They should extend the session command/capture-result model rather than being coupled to the current still-image overlay paths.

## Profiling

Opt-in `hotpath` / `hotpath-alloc` cargo features report per-function timing and allocations, and `CRABTURE_PERF=1` prints open and input-to-present latencies, and `pin-to-present` from the pin action to the pin on screen. See [docs/hotpath-profiling.md](docs/hotpath-profiling.md) and the measured [findings](docs/hotpath-findings.md).

## License

GPL-3.0 — see [LICENSE](LICENSE) for details.
