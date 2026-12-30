//! One screencopy frame, kept as the compositor wrote it.
//!
//! Copying the screen and converting it to RGBA are separate steps so the
//! open path can show the overlay between them: only the copy has to finish
//! before anything may appear on screen.  The overlay shows the copy itself,
//! as a [`FrozenFrame`], so the screen it draws over is the one captured.

use crate::redact::Backdrop;
use anyhow::{Context, Result};
use image::RgbaImage;
use libwayshot_xcap::{WayshotConnection, output::OutputInfo};
use rustix::fs::{MemfdFlags, memfd_create};
use std::fs::File;
use std::os::unix::fs::FileExt;
use wayland_client::protocol::wl_shm;

/// How a pixel's four bytes are ordered in memory.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PixelOrder {
    Rgba,
    Bgra,
}

impl PixelOrder {
    /// `None` for formats left to libwayshot.
    fn of(format: wl_shm::Format) -> Option<Self> {
        match format {
            wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => Some(Self::Rgba),
            wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => Some(Self::Bgra),
            _ => None,
        }
    }
}

/// A copied frame, still in the compositor's pixel format.
pub struct RawFrame {
    memory: File,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    order: PixelOrder,
}

/// A copied frame to show on screen as the compositor wrote it: the same
/// memory, shared rather than converted, ready to become a wl_shm buffer.
#[derive(Debug)]
pub struct FrozenFrame {
    /// Name of the output it was copied from.
    pub output: String,
    pub memory: File,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Always opaque: whatever the copy left in the alpha byte is not shown.
    pub format: wl_shm::Format,
}

impl FrozenFrame {
    /// Bytes the buffer spans in `memory`.
    pub fn byte_len(&self) -> usize {
        self.stride as usize * self.height as usize
    }

    /// Another handle to the same frame, for reading its pixels while the
    /// compositor shows it.
    pub fn try_clone(&self) -> Option<Self> {
        Some(Self {
            output: self.output.clone(),
            memory: self.memory.try_clone().ok()?,
            ..*self
        })
    }

    /// Fill `out`, at most 64 pixels, with the pixels `x0..x0 + out.len()` of
    /// row `y`, as `0xrrggbb`.
    pub fn read_row(&self, y: usize, x0: usize, out: &mut [u32]) -> std::io::Result<()> {
        let mut bytes = [0u8; 4 * 64];
        let bytes = bytes
            .get_mut(..out.len() * 4)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        self.read_into(y, x0, bytes, out)
    }

    /// The pixels of `(x, y, w, h)`, for the editor's redaction boxes, one
    /// read a row; a row that cannot be read is black.
    pub fn backdrop(&self, (x, y, w, h): (u32, u32, u32, u32)) -> Backdrop {
        let (w, h) = (
            w.min(self.width.saturating_sub(x)),
            h.min(self.height.saturating_sub(y)),
        );
        let mut pixels = vec![0u32; w as usize * h as usize];
        let mut bytes = vec![0u8; w as usize * 4];
        for (row, out) in pixels.chunks_exact_mut(w.max(1) as usize).enumerate() {
            let sy = y as usize + row;
            if self.read_into(sy, x as usize, &mut bytes, out).is_err() {
                out.fill(0);
            }
        }
        Backdrop {
            width: w,
            height: h,
            pixels,
        }
    }

    /// Read `out.len()` pixels of row `y` from `x0` through `bytes`, four
    /// bytes a pixel.
    fn read_into(
        &self,
        y: usize,
        x0: usize,
        bytes: &mut [u8],
        out: &mut [u32],
    ) -> std::io::Result<()> {
        let offset = y as u64 * u64::from(self.stride) + x0 as u64 * 4;
        self.memory.read_exact_at(bytes, offset)?;
        let rgba = self.format == wl_shm::Format::Xbgr8888;
        for (px, b) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *px = if rgba {
                u32::from_be_bytes([0, b[0], b[1], b[2]])
            } else {
                u32::from_be_bytes([0, b[2], b[1], b[0]])
            };
        }
        Ok(())
    }
}

/// wlr-screencopy's `overlay_cursor` argument: non-zero asks the compositor
/// to draw the pointer into the copy.
fn overlay_cursor(cursor: bool) -> i32 {
    i32::from(cursor)
}

impl RawFrame {
    /// Copy `output`, returning once the compositor has written the frame,
    /// with the pointer drawn in when `cursor` is set.  `None` when the copy
    /// fails or its format is not handled here.
    pub fn copy(conn: &WayshotConnection, output: &OutputInfo, cursor: bool) -> Option<Self> {
        let memory = File::from(memfd_create("crabture-frame", MemfdFlags::CLOEXEC).ok()?);
        // The frame's size is only announced inside the call below, so leave
        // room for padded rows.  Untouched pages take no memory.
        let size = output.physical_size;
        let capacity = (u64::from(size.width) + 64) * (u64::from(size.height) + 64) * 4;
        memory.set_len(capacity).ok()?;
        let (format, _buffer) = conn
            .capture_output_frame_shm_fd(overlay_cursor(cursor), &output.wl_output, &memory, None)
            .ok()?;
        if format.byte_size() > capacity || format.stride < format.size.width * 4 {
            return None;
        }
        Some(Self {
            memory,
            width: format.size.width,
            height: format.size.height,
            stride: format.stride,
            format: format.format,
            order: PixelOrder::of(format.format)?,
        })
    }

    /// The frame as copied, for `output`, to show under the overlay.  `None`
    /// when its memory cannot be shared.
    pub fn frozen(&self, output: &str) -> Option<FrozenFrame> {
        Some(FrozenFrame {
            output: output.into(),
            memory: self.memory.try_clone().ok()?,
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: opaque(self.format),
        })
    }

    pub fn to_rgba(&self) -> Result<RgbaImage> {
        let row = self.width as usize * 4;
        let mut pixels = vec![0; row * self.height as usize];
        if self.stride as usize == row {
            self.memory.read_exact_at(&mut pixels, 0)
        } else {
            pixels
                .chunks_exact_mut(row)
                .zip(0u64..)
                .try_for_each(|(line, y)| {
                    self.memory.read_exact_at(line, y * u64::from(self.stride))
                })
        }
        .context("failed to read the captured frame")?;
        if self.order == PixelOrder::Bgra {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        RgbaImage::from_raw(self.width, self.height, pixels).context("captured frame is too small")
    }
}

/// `format` with its alpha ignored: a copy's alpha is not meant to show
/// through, and some compositors leave it zero.
fn opaque(format: wl_shm::Format) -> wl_shm::Format {
    match format {
        wl_shm::Format::Argb8888 => wl_shm::Format::Xrgb8888,
        wl_shm::Format::Abgr8888 => wl_shm::Format::Xbgr8888,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(bytes: &[u8], width: u32, height: u32, stride: u32, order: PixelOrder) -> RawFrame {
        let memory = File::from(memfd_create("crabture-test", MemfdFlags::CLOEXEC).unwrap());
        memory.write_all_at(bytes, 0).unwrap();
        let format = match order {
            PixelOrder::Rgba => wl_shm::Format::Abgr8888,
            PixelOrder::Bgra => wl_shm::Format::Argb8888,
        };
        RawFrame {
            memory,
            width,
            height,
            stride,
            format,
            order,
        }
    }

    #[test]
    fn the_screencopy_request_carries_the_cursor_choice() {
        // wlr-screencopy's `overlay_cursor` argument.
        assert_eq!(overlay_cursor(false), 0);
        assert_eq!(overlay_cursor(true), 1);
    }

    #[test]
    fn the_frozen_frame_is_the_copy_shown_opaque() {
        let bytes = [
            3, 2, 1, 0, 6, 5, 4, 0, 9, 9, 9, 9, 7, 7, 7, 0, 8, 8, 8, 0, 9, 9, 9, 9,
        ];
        let raw = frame(&bytes, 2, 2, 12, PixelOrder::Bgra);
        let frozen = raw.frozen("DP-1").expect("a frozen frame");
        assert_eq!(frozen.output, "DP-1");
        assert_eq!((frozen.width, frozen.height, frozen.stride), (2, 2, 12));
        assert_eq!(frozen.byte_len(), bytes.len());
        // A zero alpha byte must not make the frozen screen see-through.
        assert_eq!(frozen.format, wl_shm::Format::Xrgb8888);
        // The very bytes the compositor wrote, not a converted copy.
        let mut shown = vec![0; bytes.len()];
        frozen.memory.read_exact_at(&mut shown, 0).unwrap();
        assert_eq!(shown, bytes);

        let rgba = frame(&bytes, 2, 2, 12, PixelOrder::Rgba);
        assert_eq!(
            rgba.frozen("DP-1").unwrap().format,
            wl_shm::Format::Xbgr8888
        );
    }

    #[test]
    fn a_backdrop_is_the_crop_of_the_frozen_frame() {
        // Two rows of three pixels, padded to a 16 byte stride.
        let bytes = [
            1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 99, 99, 99, 99, //
            10, 11, 12, 0, 13, 14, 15, 0, 16, 17, 18, 0, 99, 99, 99, 99,
        ];
        let frozen = frame(&bytes, 3, 2, 16, PixelOrder::Bgra)
            .frozen("DP-1")
            .unwrap();
        let backdrop = frozen.backdrop((1, 0, 2, 2));
        assert_eq!((backdrop.width, backdrop.height), (2, 2));
        assert_eq!(
            backdrop.region(0, 0, 2, 2),
            [0x060504, 0x090807, 0x0f0e0d, 0x121110]
        );
    }

    #[test]
    fn frozen_rows_are_read_as_rgb() {
        // Two rows of three pixels, padded to a 16 byte stride.
        let bytes = [
            1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 99, 99, 99, 99, //
            10, 11, 12, 0, 13, 14, 15, 0, 16, 17, 18, 0, 99, 99, 99, 99,
        ];
        let mut out = [0; 2];
        let bgra = frame(&bytes, 3, 2, 16, PixelOrder::Bgra)
            .frozen("DP-1")
            .unwrap();
        bgra.read_row(1, 1, &mut out).unwrap();
        assert_eq!(out, [0x0f0e0d, 0x121110]);
        let rgba = frame(&bytes, 3, 2, 16, PixelOrder::Rgba)
            .frozen("DP-1")
            .unwrap();
        rgba.try_clone().unwrap().read_row(0, 0, &mut out).unwrap();
        assert_eq!(out, [0x010203, 0x040506]);
    }

    #[test]
    fn bgra_frames_become_rgba() {
        let raw = frame(&[3, 2, 1, 255, 6, 5, 4, 128], 2, 1, 8, PixelOrder::Bgra);
        assert_eq!(
            raw.to_rgba().unwrap().into_raw(),
            [1, 2, 3, 255, 4, 5, 6, 128]
        );
    }

    #[test]
    fn row_padding_is_dropped() {
        let bytes = [1, 2, 3, 4, 9, 9, 9, 9, 5, 6, 7, 8, 9, 9, 9, 9];
        let raw = frame(&bytes, 1, 2, 8, PixelOrder::Rgba);
        assert_eq!(raw.to_rgba().unwrap().into_raw(), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn a_truncated_frame_is_an_error() {
        let raw = frame(&[1, 2, 3, 4], 1, 2, 4, PixelOrder::Rgba);
        assert!(raw.to_rgba().is_err());
    }

    #[test]
    fn only_eight_bit_rgb_orders_are_read_directly() {
        use wl_shm::Format;
        assert_eq!(PixelOrder::of(Format::Xrgb8888), Some(PixelOrder::Bgra));
        assert_eq!(PixelOrder::of(Format::Abgr8888), Some(PixelOrder::Rgba));
        assert_eq!(PixelOrder::of(Format::Xbgr2101010), None);
        assert_eq!(PixelOrder::of(Format::Bgr888), None);
    }
}
