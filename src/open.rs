//! Ordering for the HUD open path.
//!
//! The window enumeration runs on a background thread while the main thread
//! loads the appearance and sets up the Wayland surfaces; the freeze capture
//! then runs on another while the main thread paints.  The overlay must not
//! show anything until every output has been copied, or the toolbar could end
//! up in the screenshot.  [`OpenGate`]
//! enforces that: attaching an overlay buffer takes a [`CaptureDone`] proof,
//! and the only way to get one is [`OpenGate::wait`].  The capture also hands
//! the gate the copied frames, which the overlay shows under its tint.

use crate::frame::FrozenFrame;
use std::sync::mpsc;
use std::thread::JoinHandle;

/// A window as a global logical rectangle.
pub type WindowRect = (i32, i32, u32, u32);

/// Proof that the freeze capture has copied the screen.  Only
/// [`OpenGate::wait`] creates one.
#[derive(Clone, Copy, Debug)]
pub struct CaptureDone(());

/// Reports the end of the freeze capture to its [`OpenGate`].  Dropping it
/// without [`finish`](Self::finish) (e.g. the capture thread panicked) counts
/// as a failed capture.
pub struct CaptureSignal(mpsc::Sender<Option<Vec<FrozenFrame>>>);

impl CaptureSignal {
    /// Report the end of the capture: the copied frames, or `None` when it
    /// failed.
    pub fn finish(self, frozen: Option<Vec<FrozenFrame>>) {
        let _ = self.0.send(frozen);
    }
}

enum Capture {
    Pending(mpsc::Receiver<Option<Vec<FrozenFrame>>>),
    /// The frames not yet handed to an overlay.
    Done(Vec<FrozenFrame>),
    Failed,
}

enum WindowRects {
    Pending(JoinHandle<Vec<WindowRect>>),
    Ready(Vec<WindowRect>),
    Taken,
}

/// Holds the overlay's first commit until the open path's background work
/// has finished.
pub struct OpenGate {
    capture: Capture,
    window_rects: WindowRects,
}

impl OpenGate {
    /// A gate that opens once the returned signal finishes.
    pub fn new() -> (Self, CaptureSignal) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                capture: Capture::Pending(rx),
                window_rects: WindowRects::Ready(Vec::new()),
            },
            CaptureSignal(tx),
        )
    }

    /// A gate with no capture to wait for (the legacy `--select` overlay).
    pub fn open(window_rects: Vec<WindowRect>) -> Self {
        Self {
            capture: Capture::Done(Vec::new()),
            window_rects: WindowRects::Ready(window_rects),
        }
    }

    /// Hand the gate the window enumeration running in the background; it is
    /// joined when the gate opens.
    pub fn set_window_rects(&mut self, handle: JoinHandle<Vec<WindowRect>>) {
        self.window_rects = WindowRects::Pending(handle);
    }

    /// Block until the capture has returned.  `None` when it failed; the
    /// overlay must then exit without showing anything.
    #[hotpath::measure(impl_type = "OpenGate")]
    pub fn wait(&mut self) -> Option<CaptureDone> {
        if let Capture::Pending(rx) = &self.capture {
            self.capture = match rx.recv() {
                Ok(Some(frozen)) => Capture::Done(frozen),
                Ok(None) | Err(_) => Capture::Failed,
            };
        }
        if !matches!(self.capture, Capture::Done(_)) {
            return None;
        }
        if let WindowRects::Pending(_) = self.window_rects {
            let WindowRects::Pending(handle) =
                std::mem::replace(&mut self.window_rects, WindowRects::Taken)
            else {
                unreachable!()
            };
            // Best-effort, like the enumeration itself: no windows, no highlight.
            self.window_rects = WindowRects::Ready(handle.join().unwrap_or_default());
        }
        Some(CaptureDone(()))
    }

    /// True once [`wait`](Self::wait) has seen the capture fail.
    pub fn failed(&self) -> bool {
        matches!(self.capture, Capture::Failed)
    }

    /// The frame copied from `output`, once, after the gate has opened.
    pub fn take_frozen(&mut self, output: &str) -> Option<FrozenFrame> {
        let Capture::Done(frames) = &mut self.capture else {
            return None;
        };
        let index = frames.iter().position(|frame| frame.output == output)?;
        Some(frames.swap_remove(index))
    }

    /// The enumerated windows, once, after the gate has opened.
    pub fn take_window_rects(&mut self) -> Option<Vec<WindowRect>> {
        if !matches!(self.capture, Capture::Done(_))
            || matches!(self.window_rects, WindowRects::Pending(_))
        {
            return None;
        }
        match std::mem::replace(&mut self.window_rects, WindowRects::Taken) {
            WindowRects::Ready(rects) => Some(rects),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn wait_blocks_until_the_capture_returns() {
        let (mut gate, signal) = OpenGate::new();
        let start = Instant::now();
        let capture = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            signal.finish(Some(Vec::new()));
        });
        assert!(gate.wait().is_some());
        assert!(start.elapsed() >= Duration::from_millis(60));
        assert!(!gate.failed());
        capture.join().unwrap();
        // Later frames do not wait again.
        assert!(gate.wait().is_some());
    }

    #[test]
    fn a_failed_capture_never_opens_the_gate() {
        let (mut gate, signal) = OpenGate::new();
        signal.finish(None);
        assert!(gate.wait().is_none());
        assert!(gate.failed());
        assert!(gate.wait().is_none());
    }

    #[test]
    fn a_capture_thread_that_dies_counts_as_failed() {
        let (mut gate, signal) = OpenGate::new();
        drop(signal);
        assert!(gate.wait().is_none());
        assert!(gate.failed());
    }

    #[test]
    fn window_rects_are_handed_over_once_the_gate_opens() {
        let (mut gate, signal) = OpenGate::new();
        gate.set_window_rects(thread::spawn(|| vec![(1, 2, 3, 4)]));
        assert_eq!(gate.take_window_rects(), None, "not before the gate opens");
        signal.finish(Some(Vec::new()));
        gate.wait().unwrap();
        assert_eq!(gate.take_window_rects(), Some(vec![(1, 2, 3, 4)]));
        assert_eq!(gate.take_window_rects(), None);
    }

    fn frozen(output: &str) -> FrozenFrame {
        use rustix::fs::{MemfdFlags, memfd_create};
        FrozenFrame {
            output: output.into(),
            memory: memfd_create("crabture-test", MemfdFlags::CLOEXEC)
                .unwrap()
                .into(),
            width: 1,
            height: 1,
            stride: 4,
            format: wayland_client::protocol::wl_shm::Format::Xrgb8888,
        }
    }

    #[test]
    fn frozen_frames_are_handed_over_once_the_gate_opens() {
        let (mut gate, signal) = OpenGate::new();
        let take = |gate: &mut OpenGate, output| gate.take_frozen(output).map(|f| f.output);
        assert_eq!(take(&mut gate, "DP-1"), None, "not before the gate opens");
        signal.finish(Some(vec![frozen("DP-1"), frozen("HDMI-A-1")]));
        gate.wait().unwrap();
        assert_eq!(take(&mut gate, "HDMI-A-1").as_deref(), Some("HDMI-A-1"));
        assert_eq!(take(&mut gate, "DP-1").as_deref(), Some("DP-1"));
        assert_eq!(take(&mut gate, "DP-1"), None, "each frame is shown once");
        assert_eq!(take(&mut gate, "eDP-1"), None);
    }

    #[test]
    fn an_open_gate_does_not_wait() {
        let mut gate = OpenGate::open(vec![(0, 0, 10, 10)]);
        assert!(gate.wait().is_some());
        assert_eq!(gate.take_window_rects(), Some(vec![(0, 0, 10, 10)]));
    }
}
