# Hotpath findings

Baseline for [hotpath profiling](hotpath-profiling.md), measured on
`feat/hotpath-profiling` before any fix. Fixes land in follow-up PRs; each
finding below names what to change and the evidence for it.

## Setup

- Piny4Evo on AC, Hyprland 0.56.2 with `wp_presentation` v2; one output,
  eDP-1 2880×1800 at scale 1.5 (1920×1200 logical, 120 Hz, 8.3 ms per
  refresh); the shared Forge theme, which sets a font family.
- Open: `crabture --measure`, release build, one throwaway open, then
  three interleaved rounds of 10 cold (2 s idle) and 10 warm opens per power
  profile, so n = 30 per cell. Three `hotpath-alloc` reports per profile.
- Feedback: guided manual HUD and `--select` sessions per profile, interleaved,
  with at least 30 samples per metric. `hyprctl dispatch movecursor` produces no
  `wl_pointer.motion` on the overlay (checked with `WAYLAND_DEBUG`), so hover
  and window highlight could not be scripted and were done by hand too.
- Targets (NUKE-109): p95 < 50 ms for open and feedback; balanced ≤ 20 % slower
  than performance, reported next to the absolute bound balanced p95 ≤
  performance p95 + 10 ms.

## Results

### Open (`first-content-present`, process start → first presented HUD frame)

| | performance median / p95 | balanced median / p95 | balanced vs performance (p95) |
| --- | --- | --- | --- |
| cold | 85.4 / 102.0 ms | 91.9 / 100.9 ms | −1 % / −1.1 ms |
| warm | 85.8 / 94.2 ms | 93.1 / 102.2 ms | +8 % / +8.0 ms |

With one output `first-present` equals `first-content-present`. The legacy
`--select` overlay opened in 78–79 ms (n = 1 per profile, from the drag
sessions).

**Open misses the 50 ms target by about 2×.** Balanced is within both bounds.

### Feedback (`*-input-to-present`)

| Metric | performance n / median / p95 | balanced n / median / p95 | balanced vs performance (p95) |
| --- | --- | --- | --- |
| area drag | 222 / 20.9 / 21.3 ms | 198 / 20.8 / 21.4 ms | +0 % / +0.1 ms |
| `--select` drag | 315 / 19.6 / 22.0 ms | 388 / 19.1 / 22.3 ms | +1 % / +0.3 ms |
| window highlight | 64 / 20.0 / 23.0 ms | 141 / 19.7 / 22.9 ms | −0 % / −0.1 ms |
| HUD hover | 75 / 18.1 / 21.6 ms | 86 / 20.5 / 25.7 ms | +19 % / +4.1 ms |
| HUD press | 36 / 14.9 / 21.6 ms | 36 / 15.8 / 20.9 ms | −3 % / −0.6 ms |
| key | 68 / 15.0 / 19.0 ms | 33 / 16.5 / 20.2 ms | +7 % / +1.3 ms |

No `*-input-unanswered` samples. **Every feedback metric meets the 50 ms
target, and balanced is within both bounds** (hover is the closest, at +19 %).

### Where the open goes (hotpath, median of 3 reports per profile)

| Span | performance | balanced | Notes |
| --- | --- | --- | --- |
| whole HUD run (`crabture::hud`) | 96.6 ms | 101.9 ms | |
| `run_screenshot_hud` | 43.4 ms | 39.1 ms | connect 2.0, roundtrip 1.7, first `draw` 20.0, the rest is waiting for configure and presentation |
| `capture_all_outputs` | 29.7 ms | 35.9 ms | 19.9 MB allocated: the freeze screencopy |
| `OutputOverlay::draw` / `draw_hud` | 20.0 ms | 19.4 ms | one full-resolution frame; `render_toolbar` 1.7–1.9 ms, `blit_argb` 0.7 ms of it |
| `load_runtime_appearance` | 10.5 ms | 11.5 ms | `fc_match_family` 9.4 / 10.9 ms, `font_from_path` 1.1–1.4 ms (2.4 MB) |
| `enumerate_window_rects` | 7.6 ms | 8.8 ms | spawns `hyprctl -j clients` |

All of these run one after another on the main thread.

## Findings, ranked

1. **Every HUD frame is a full physical-resolution repaint (~20 ms)** (NUKE-116).
   `OutputOverlay::draw` fills all 2880×1800 pixels, redraws the selection or
   highlight, and blits the toolbar on every frame. That frame happens on the
   open and on every pointer motion that changes the frame. At 120 Hz the
   frame takes about 2.5 refreshes, which matches the ~20 ms feedback
   medians: drags and hover update at roughly 45 fps, not 120. It is also
   about 20 ms of the open. *Fix:* repaint only what changed. Damage the old
   and new selection, highlight, and toolbar rectangles; keep the tinted
   background in a reused buffer instead of refilling it; and double-buffer
   the `SlotPool` so a frame does not wait for the compositor to release the
   previous buffer. *Expected:* draw well under one refresh (< 8 ms), feedback
   close to one or two refreshes, and about 15 ms off the open.

   *Result (NUKE-116):* `src/scene.rs` describes each frame as a `Scene`;
   `scene::damage` lists the rectangles that differ from what a buffer
   shows, and `scene::paint` repaints only those. Each overlay keeps up to
   three persistent buffers that remember their scene, and the surface is
   damaged per rectangle. In one manual session per side (balanced profile,
   same gestures), `OutputOverlay::draw` dropped from p50 5.26 ms / p95
   6.22 ms (920 frames) to p50 0.25 ms / p95 0.89 ms (760 frames). Only
   toolbar re-rasterizing (`render_toolbar`, ~3.4 ms on hover changes) still
   costs whole milliseconds. `area-drag-input-to-present` p95 went from 29.1
   to 25.0 ms. The median stays near 21 ms, which suggests the remaining
   feedback latency is the compositor's frame scheduling, not the repaint.

2. **The open is fully serial: capture, window list, appearance, then
   Wayland** (NUKE-117). `capture_all_outputs` (~30 ms) must finish before the overlay
   is mapped, so the toolbar never appears in a capture. Nothing else has to
   wait for it, though: `enumerate_window_rects` (~8 ms), appearance and font
   loading (~10.5 ms), the Wayland connect and roundtrip (~4 ms), and the
   toolbar layout and rasterisation could all run alongside it. *Fix:* start
   the capture first and do the rest on another thread (or overlap Wayland
   setup), committing the first overlay buffer only after the capture
   returns. *Expected:* the open approaches max(capture, setup) + first
   draw + present, roughly 20 ms off it.

   *Result (NUKE-117):* the capture and `enumerate_window_rects` run on
   background threads while the main thread loads the appearance, connects,
   configures the surfaces and paints the first frame. `src/open.rs`'s
   `OpenGate` holds the first commit until the capture returns: attaching a
   buffer takes a `CaptureDone` proof only `OpenGate::wait` hands out, and a
   failed capture closes the HUD unshown. Interleaved A/B against `main`
   (already with NUKE-116), 30 cold + 30 warm `--measure` opens per cell, on
   battery (so absolute numbers sit above the AC baseline), median / p95:

   | | `main` | branch | p95 drop |
   |---|---|---|---|
   | performance cold | 85.4 / 93.9 ms | 59.8 / 61.0 ms | 32.9 ms |
   | performance warm | 85.7 / 94.1 ms | 60.3 / 60.9 ms | 33.2 ms |
   | balanced cold | 147.1 / 151.1 ms | 97.1 / 104.5 ms | 46.6 ms |
   | balanced warm | 140.2 / 149.1 ms | 98.4 / 99.5 ms | 49.6 ms |

   The window list is still read by spawning `hyprctl -j clients`; it is now
   off the critical path, so the optional IPC-socket read was left out.

3. **`fc-match` is spawned on every open (9–11 ms)** (NUKE-118). The shared theme always
   sets a font family, so `load_font` resolves it through
   `fc-match -f %{file}` on every open, even though the answer only changes
   when fonts are installed or removed. *Fix:* cache the resolved path
   (keyed by the family, and invalidated when the fontconfig cache changes),
   or use the configured `[font] path`. Hyprburst does the same in
   `$XDG_CACHE_HOME/hyprburst/fonts`. *Expected:* about 9 ms off the open
   whenever a theme or family is set.

   *Result (NUKE-118):* `appearance::resolve_family` caches the family's
   path in `$XDG_CACHE_HOME/crabture/font`, keyed by the family and the
   mtimes of the user and system fontconfig caches; a missing, stale or
   corrupt entry, or a cached file that no longer exists, runs `fc-match`
   again. An explicit `[font] path` is still tried first. With a warm cache
   `fc_match_family` is gone from the open report and
   `load_runtime_appearance` takes 1.4–2.5 ms (was ~10.5 ms). Interleaved A/B
   against `main` (with NUKE-117), 30 + 30 `--measure` opens per cell, on AC,
   median / p95:

   | | `main` | branch | p95 drop |
   |---|---|---|---|
   | performance cold | 60.1 / 66.5 ms | 60.0 / 60.5 ms | 6.0 ms |
   | performance warm | 60.4 / 69.0 ms | 52.2 / 52.6 ms | 16.4 ms |
   | balanced cold | 65.1 / 97.4 ms | 58.4 / 97.7 ms | −0.3 ms |
   | balanced warm | 68.3 / 98.9 ms | 51.5 / 82.6 ms | 16.3 ms |

   Since NUKE-117 the appearance loads alongside the ~30 ms capture, so the
   saving only shortens the open when it moves the first frame to an earlier
   refresh: opens land on ~8.3 ms (120 Hz) steps (52, 60, 68 ms). The
   balanced cold p95 is set by one slow round (~96 ms) that hit `main` and
   the branch alike.

4. **Window enumeration spawns `hyprctl` (~8 ms)** (optional part of NUKE-117). It is covered by
   finding 2 if run concurrently. Otherwise, reading the window list from
   Hyprland's IPC socket directly (`$XDG_RUNTIME_DIR/hypr/<sig>/.socket.sock`,
   `j/clients`) avoids the process spawn.

Together, findings 1–3 are estimated to bring the open from ~100 ms p95 to
about 50 ms. The freeze capture and one present wait (~8 ms at 120 Hz)
remain the floor. These are projections from the spans above, not
measurements. Each fix PR should re-run the cold/warm `--measure` batches
and the feedback sessions.

## Two outputs (2026-12-27)

Re-measured on 0.4.1 in the performance profile on AC, with an external
2560×1440 143.9 Hz monitor next to eDP-1. The numbers above are for eDP-1 alone,
so the two sets are not directly comparable.

Crabture does not stay in the background, so the open that matters is the cold
one: `--measure` after at least 2 s of idle.

1. **Capturing outputs concurrently does not shorten a cold open.** Screencopying
   every output at once instead of one after another took a warm open from
   77.7 / 86.2 to 69.2 / 77.9 ms (median / p95, n = 30 per side), but a cold one
   only from 76.2 / 84.4 to 75.9 / 84.5 ms (n = 21).

2. **HUD setup queued behind the capture.** Hyprland answers no other request
   while it does a cold screencopy. In `WAYLAND_DEBUG` timelines (8 cold opens per
   side) a shorter capture only moved the overlay's configure from 19 to 34 ms,
   and the first commit stayed at 52–55 ms. Three things then held it back:
   painting started late, each output was painted and committed before the next
   one, and the gate also waited for the conversion to RGBA.

   *Fix:* the HUD creates its surfaces and learns their sizes first, then starts
   the concurrent capture and paints every output while the compositor is busy.
   The gate opens once every frame is copied (`src/frame.rs`); the conversion
   runs behind the visible overlay. Interleaved cold opens,
   `first-content-present`:

   | | n | median / p95 |
   | --- | --- | --- |
   | `main` | 29 | 76.9 / 91.0 ms |
   | branch | 30 | 65.5 / 72.1 ms |

   (One `main` open printed no sample.) **Still above the 50 ms target.** In the
   one timeline read in detail, the commits followed the last copy within ~3 ms,
   at ~45 ms, and the frame was presented ~22 ms later, so most of what is left
   is the compositor's copy and presentation. Single-output opens and the
   balanced profile were not measured.

   *Leak check:* a temporary build compared each frozen snapshot with a
   screenshot taken before the HUD existed. Over 10 cold opens eDP-1 differed in
   at most 0.64 % of its pixels and the external monitor in none; a leaked
   overlay would dim the whole screen.

3. **The first paint is mostly page faults.** `scene::paint` totals ~27 ms per
   open, 18 ms of it the first fill of eDP-1 (measured before the fix above, which
   overlaps it with the capture). In a standalone test, filling a
   fresh 2880×1800 shared buffer took 9.8 ms and 5063 page faults; refilling it
   took 1.0 ms. Not fixed: candidates are pre-faulting the buffers on another
   thread, or a single-pixel buffer scaled by `wp_viewporter` for the
   plain tint.

## Frozen frame under the HUD (NUKE-318, 2026-12-27)

The Wayland HUD now shows the frozen frame on a subsurface under the tint, from
the screencopy's own memory (no copy). eDP-1 alone, 2880×1800 at scale 1.5,
interleaved cold `--measure` opens, `first-content-present`, n = 20 per row:

| | median / p95 |
| --- | --- |
| `main` | 47.2 / 49.3 ms |
| frame attached with the first commit | 50.8 / 59.2 ms |
| frame attached on the first frame callback | 47.8 / 49.9 ms |

Attached with the first commit, the compositor's import of the extra 20 MB
buffer often cost the first present a refresh (8.3 ms). The subsurface is
therefore placed with the first commit but desynchronized, and its buffer is
attached once that frame is out: for one refresh the HUD tints the live
screen, as before.

## Frozen frame under `--select` (NUKE-319, 2026-12-27)

`--select` now uses the HUD's open path. The screencopy runs alongside the
overlay's configure roundtrip and the frozen frame goes on a subsurface.
Before, it captured every output first and only then opened a live
overlay. `--measure` is HUD-only, so each open was started with
`CRABTURE_PERF=1 crabture --select` and cancelled with `wtype -k Escape` once
`first-content-present` was printed. eDP-1 alone, 2880×1800 at scale 1.5,
interleaved cold opens, n = 20 per row:

| | median / p95 |
| --- | --- |
| `main` (capture, then overlay) | 68.5 / 74.0 ms |
| frozen open path | 45.4 / 56.1 ms |

The hotpath report (one profiled open each) shows where the time went. On
`main`, `capture_all_outputs` (21 ms) runs before `run_selection_overlay`.
On the branch it is off the open path: the overlay waits 2 ms in
`OpenGate::wait`. The NUKE-319 budget is p95 ≤ 85 ms. Drag feedback
(`select-drag-input-to-present`) was not measured: injecting pointer drags
needs `ydotoold`. The drag repaints only the overlay surface; the frozen
subsurface is desynchronized and never committed again.

## Cursor in the frozen frame (NUKE-320, 2026-12-27)

`cursor=true` asks the compositor to draw the pointer into the screencopy
(`overlay_cursor = 1`); there is no second capture and no client-side
compositing on Wayland. The hotpath build opened the HUD with `--measure`,
and each open was cancelled with `wtype -k Escape` after
`first-content-present`. Runs alternated `cursor=false` and `cursor=true` in
the preferences file. eDP-1 alone, 2880×1800 at scale 1.5, n = 40 per row,
`crabture::capture_all_outputs` time per open:

| | median / p95 |
| --- | --- |
| `cursor=false` | 46.0 / 50.3 ms |
| `cursor=true` | 44.3 / 48.0 ms |

Turning the cursor on did not add time. The p95 difference (−2.3 ms) is in
the noise of Hyprland's screencopy, whose run-to-run spread is about 17 ms.
The budget was a p95 change of at most 1 ms. Strictly, the measured gap is
larger than that, but it goes the other way, so the option costs nothing
measurable. The X11 cursor path is measured in the X11 baseline below.

## X11 open baseline (NUKE-321, 2026-12-29)

There is no Xvfb or Xephyr on this machine, so the X11 backend ran on a
rootful nested Xwayland server (`Xwayland :7 -geometry 2880x1800`) with
`WAYLAND_DISPLAY` unset and no window manager. The hotpath build was opened
with `CRABTURE_PERF=1 crabture --measure`. On X11, `--measure` cancels the
HUD by itself once the first frame is drawn, so no key had to be injected.
One 2880×1800 screen, 24-bit; runs alternated `cursor=false` and `cursor=true`,
n = 20 per row:

| | open to first content, median / p95 | `X11::capture_outputs`, median / p95 |
| --- | --- | --- |
| `cursor=false` | 20.9 / 22.2 ms | 7.8 / 8.6 ms |
| `cursor=true` | 21.2 / 23.1 ms | 8.2 / 9.5 ms |

- The XFixes cursor image and its blend add 0.4 ms at the median and 0.9 ms
  at p95. That is inside NUKE-320's 1 ms budget.
- In one profiled open (21.6 ms), most of the time goes to:
  - `capture_outputs`, the root `GetImage`: 9.2 ms
  - `x11::composite`, which blends the overlay into the frozen image: 6.7 ms
  - `scene::paint`: 1.2 ms
  - the toolbar: 0.75 ms
  - `window_rects`: 0.08 ms
- Under Wayland on the same panel, the HUD opens in about 45 ms. The X11
  number is lower because the image is a plain `GetImage` from a nested
  server with nothing else running, not a compositor screencopy. Treat it as
  a baseline for X11 changes, not as a Wayland vs X11 comparison.
- Still unmeasured: a real X server with a window manager, several RandR
  monitors, and `Xft.dpi` scaling.

## Magnifier loupe (NUKE-322, 2026-12-29)

The loupe is drawn by `loupe::draw_loupe` and cached by its label (pointer
pixel, selection size, copy hint), so it is only redrawn when one of those
changes. Budget: `draw_loupe` ≤ 2 ms per frame, pointer feedback p95 ≤ 25 ms.

X11, on the nested `Xwayland :7 -geometry 2880x1800` server, HUD in area
mode, 200 `xdotool mousemove` steps 10 ms apart, 3 sessions per row
(n ≈ 193–201 repaints per session):

| | `draw_loupe` p50 / p95 | `scene::paint` p50 / p95 | `x11::composite` p50 / p95 |
| --- | --- | --- | --- |
| scale 1 | 85–86 / 102–107 µs | 62 / 84–93 µs | 108–113 / 153–165 µs |
| scale 2 (`Xft.dpi: 192`) | 84–92 / 101–119 µs | 61–63 / 73–89 µs | 107–111 / 148–170 µs |

- `draw_loupe` costs about 0.1 ms at p95, about 5% of its budget. Scale 2
  doubles the sprite's side but the 225 cells dominate, so the cost barely
  moves.
- With the loupe hidden (`m`), motion changes nothing on screen, and a
  session repaints only 2–9 times.
- Still unmeasured: Wayland `loupe-motion-input-to-present`. Scripting pointer
  motion there needs `ydotoold`, which moves the real pointer. Measure it by
  hand with `CRABTURE_PERF=1` in area mode while moving the mouse.

## Terminal color picker (NUKE-339, 2026-12-29)

`crabture --pick-color` reuses the `--select` frozen-frame overlay with only
the loupe on it. Budget: open to first content no worse than `--select`,
`draw_loupe` ≤ 2 ms, pointer feedback p95 ≤ 25 ms.

X11, on the nested `Xwayland :7 -geometry 2880x1800` server, scale 1, with
`cursor=false` so `--select` freezes the same frame as the picker (which
never draws the pointer in). Each open was cancelled with `Escape` after
0.5 s (`--measure` cancels by itself), with 0.6 s between runs, n = 20 per
row, interleaved:

| | open to first content, median / p95 |
| --- | --- |
| `--select` | 24.1 / 72.7 ms |
| `--pick-color --no-copy` | 23.4 / 92.9 ms |
| `--measure` (HUD) | 23.6 / 108.5 ms |

- The picker opens as fast as `--select`. The p95 tails come from the nested
  server under the live compositor, not from the code: in those runs
  `X11::capture_outputs` (the root `GetImage`) took about 30 ms instead of
  8 ms, in every mode.
- A first pass with no pause between runs put the picker and the HUD at about
  130 ms. Each started right after the previous instance closed, while the
  nested server was still repainting. Keep a pause between runs when you
  compare X11 opens.
- Loupe in pick mode: 200 `xdotool mousemove` steps 10 ms apart, 4 sessions,
  201 loupe draws each. `draw_loupe` p50 72–74 µs, p95 87–97 µs.
  `scene::paint` p95 71–87 µs, `x11::composite` p95 148–157 µs. Without the
  `X copy` hint the label is shorter, so the draw costs a little less than in
  the HUD.
- `Enter` printed exactly `#000000\n` (the nested root is black) and exited
  0. `Escape` printed nothing and exited 1.
- Still unmeasured: Wayland `pick` open and `loupe-motion-input-to-present`.
  Measure them by hand with
  `CRABTURE_PERF=1 crabture --pick-color --no-copy`, moving the mouse.

## Crosshair guides (NUKE-323, 2026-12-29)

`g` draws a full-width and a full-height line through the pointer in the
HUD's area mode, on every output, one logical pixel thick. `scene::damage`
repaints only the old and new lines when they move. Budget: the guides add
≤ 1 ms to the draw, pointer feedback p95 ≤ 25 ms.

X11, on the nested `Xwayland :7 -geometry 2880x1800` server, scale 1, area
mode with the loupe hidden (`m`), so the guides are the only thing that
moves. 200 `xdotool mousemove` steps 10 ms apart, 5 sessions per row,
interleaved:

| | `scene::paint` n / p50 / p95 | `x11::composite` n / p50 / p95 | `scene::damage` p50 / p95 |
| --- | --- | --- | --- |
| guides off | 2 / – / – | 3 / – / – | 0.86–0.99 / 1.7–2.4 µs |
| guides on | 652 / 1.3–1.6 / 11.8–15.8 µs | 653 / 6.9–7.2 / 24.5–29.0 µs | 1.17–1.39 / 2.3–2.6 µs |

- With the guides on, each move repaints about 3 rects (the old and new
  1 px lines; a line that did not move is skipped). A frame costs about
  4 × (16 + 29) µs ≈ 0.2 ms at p95, about a fifth of the budget.
- With the guides off and the loupe hidden, motion changes nothing: the two
  repaints are the first frame and the toolbar.
- Comparing the guides' scenes adds about 0.3 µs to `scene::damage`.
- Still unmeasured: Wayland `guide-motion-input-to-present`. Measure it by
  hand with `CRABTURE_PERF=1` in area mode, guides on and loupe off, moving
  the mouse across monitors.

## Probe notes

- Present time is when the `wp_presentation_feedback.presented` event is
  dispatched, not the compositor's timestamp in it, which is in a different
  clock. Feedback samples therefore include the client's event-dispatch
  latency, which is what the user sees anyway.
- A click or key within 50 ms of a pending hover folds into that hover sample.
  This is the probe's burst rule, and it is why one session with clicks right
  after hovering recorded few `hud-press` samples. Measure presses with the
  pointer at rest.
- The open is measured from the first statement of `main`, so process exec and
  dynamic linking (a few ms) come on top of it.
