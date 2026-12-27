//! One screencopy frame, kept as the compositor wrote it.
//!
//! Copying the screen and converting it to RGBA are separate steps so the
//! open path can show the overlay between them: only the copy has to finish
//! before anything may appear on screen.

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
    order: PixelOrder,
}

impl RawFrame {
    /// Copy `output`, returning once the compositor has written the frame.
    /// `None` when the copy fails or its format is not handled here.
    pub fn copy(conn: &WayshotConnection, output: &OutputInfo) -> Option<Self> {
        let memory = File::from(memfd_create("crabture-frame", MemfdFlags::CLOEXEC).ok()?);
        // The frame's size is only announced inside the call below, so leave
        // room for padded rows.  Untouched pages take no memory.
        let size = output.physical_size;
        let capacity = (u64::from(size.width) + 64) * (u64::from(size.height) + 64) * 4;
        memory.set_len(capacity).ok()?;
        let (format, _buffer) = conn
            .capture_output_frame_shm_fd(0, &output.wl_output, &memory, None)
            .ok()?;
        if format.byte_size() > capacity || format.stride < format.size.width * 4 {
            return None;
        }
        Some(Self {
            memory,
            width: format.size.width,
            height: format.size.height,
            stride: format.stride,
            order: PixelOrder::of(format.format)?,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(bytes: &[u8], width: u32, height: u32, stride: u32, order: PixelOrder) -> RawFrame {
        let memory = File::from(memfd_create("crabture-test", MemfdFlags::CLOEXEC).unwrap());
        memory.write_all_at(bytes, 0).unwrap();
        RawFrame {
            memory,
            width,
            height,
            stride,
            order,
        }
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
