use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use std::io;
use wayland_client::protocol::wl_shm;

const MAX_BUFFER_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    width: i32,
    height: i32,
    stride: i32,
    bytes: usize,
}

impl Layout {
    fn new(size: (u32, u32), scale: i32) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid or overflowing window buffer size",
            )
        };
        if scale <= 0 || size.0 == 0 || size.1 == 0 {
            return Err(invalid());
        }
        let width = i32::try_from(size.0)
            .ok()
            .and_then(|width| width.checked_mul(scale))
            .ok_or_else(invalid)?;
        let height = i32::try_from(size.1)
            .ok()
            .and_then(|height| height.checked_mul(scale))
            .ok_or_else(invalid)?;
        let stride = width.checked_mul(4).ok_or_else(invalid)?;
        let bytes = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(invalid)?;
        if bytes > MAX_BUFFER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "UI surface exceeds the 64 MiB buffer limit",
            ));
        }
        Ok(Self {
            width,
            height,
            stride,
            bytes,
        })
    }
}

pub(super) struct SurfaceBuffer {
    // Keep the SHM mapping with its buffer until the compositor releases it.
    pool: SlotPool,
    buffer: Buffer,
    layout: Layout,
}

impl SurfaceBuffer {
    pub(super) fn new(
        shm: &Shm,
        size: (u32, u32),
        scale: i32,
        format: wl_shm::Format,
    ) -> io::Result<Self> {
        let layout = Layout::new(size, scale)?;
        let mut pool = SlotPool::new(layout.bytes, shm).map_err(io::Error::other)?;
        let (buffer, _) = pool
            .create_buffer(layout.width, layout.height, layout.stride, format)
            .map_err(io::Error::other)?;
        Ok(Self {
            pool,
            buffer,
            layout,
        })
    }

    pub(super) fn matches(&self, size: (u32, u32), scale: i32) -> io::Result<bool> {
        Ok(self.layout == Layout::new(size, scale)?)
    }

    pub(super) fn released(&self) -> bool {
        !self.buffer.slot().has_active_buffers()
    }

    pub(super) fn paint(
        &mut self,
        paint: impl FnOnce(&mut [[u8; 4]], (i32, i32)),
    ) -> io::Result<()> {
        // Ownership moves between worker and UI. Only released buffers are sent
        // to the worker; no other owner can attach this buffer while it paints.
        let canvas = self
            .buffer
            .canvas(&mut self.pool)
            .ok_or_else(|| io::Error::other("UI buffer is still in use"))?;
        paint(
            canvas.as_chunks_mut::<4>().0,
            (self.layout.width, self.layout.height),
        );
        Ok(())
    }

    pub(super) fn attach(
        &self,
        surface: &wayland_client::protocol::wl_surface::WlSurface,
    ) -> io::Result<()> {
        self.buffer.attach_to(surface).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::{Layout, MAX_BUFFER_BYTES};
    use std::io;

    #[test]
    fn physical_layout_accounts_for_output_scale_and_pixel_stride() {
        assert_eq!(
            Layout::new((640, 360), 2).unwrap(),
            Layout {
                width: 1280,
                height: 720,
                stride: 5120,
                bytes: 3_686_400,
            }
        );
    }

    #[test]
    fn rejects_invalid_dimensions_overflow_and_excessive_memory_before_allocation() {
        for (size, scale) in [
            ((0, 10), 1),
            ((10, 0), 1),
            ((10, 10), 0),
            ((10, 10), -1),
            ((u32::MAX, 1), 1),
            ((1, u32::MAX), 1),
            ((2, 1), i32::MAX),
            ((i32::MAX as u32, 1), 1),
            ((8192, 8192), 1),
        ] {
            assert_eq!(
                Layout::new(size, scale).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            Layout::new((4096, 4096), 1).unwrap().bytes,
            MAX_BUFFER_BYTES
        );
    }
}
