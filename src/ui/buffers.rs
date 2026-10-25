use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use std::io;
use wayland_client::protocol::wl_shm;

const MAX_BUFFERS: usize = 2;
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

struct SurfaceBuffer {
    // Keep the SHM mapping with its buffer until the compositor releases it.
    pool: SlotPool,
    buffer: Buffer,
    layout: Layout,
}

impl SurfaceBuffer {
    fn new(shm: &Shm, layout: Layout, format: wl_shm::Format) -> io::Result<Self> {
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
}

pub(super) struct SurfaceBuffers {
    buffers: Vec<SurfaceBuffer>,
    format: wl_shm::Format,
}

impl SurfaceBuffers {
    pub(super) fn new(format: wl_shm::Format) -> Self {
        Self {
            buffers: Vec::new(),
            format,
        }
    }

    /// Paint a released buffer, deferring if both buffers are in use. Do not
    /// attach yet: the caller first prepares every surface in the same commit.
    pub(super) fn prepare(
        &mut self,
        shm: &Shm,
        size: (u32, u32),
        scale: i32,
        paint: impl FnOnce(&mut [[u8; 4]], (i32, i32)),
    ) -> io::Result<Option<&Buffer>> {
        let layout = Layout::new(size, scale)?;
        let reusable = self
            .buffers
            .iter()
            .position(|entry| !entry.buffer.slot().has_active_buffers());
        let index = match reusable {
            Some(index) if self.buffers[index].layout == layout => index,
            _ => {
                if let Some(index) = reusable {
                    self.buffers.swap_remove(index);
                } else if self.buffers.len() == MAX_BUFFERS {
                    return Ok(None);
                }
                self.buffers
                    .push(SurfaceBuffer::new(shm, layout, self.format)?);
                self.buffers.len() - 1
            }
        };
        let entry = &mut self.buffers[index];
        let canvas = entry
            .buffer
            .canvas(&mut entry.pool)
            .ok_or_else(|| io::Error::other("Released UI buffer has no writable canvas"))?;
        paint(canvas.as_chunks_mut::<4>().0, (layout.width, layout.height));
        Ok(Some(&entry.buffer))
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
