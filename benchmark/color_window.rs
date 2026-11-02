//! Color target resources; connection ownership and event dispatch stay with the caller.

use smithay_client_toolkit::{
    reexports::protocols::wp::viewporter::client::wp_viewport,
    shell::{
        WaylandSurface,
        xdg::window::{Window, WindowConfigure},
    },
    shm::{
        Shm,
        slot::{Buffer, SlotPool},
    },
};
use std::io;
use wayland_client::protocol::wl_shm;

const DEFAULT_SIZE: (u32, u32) = (640, 360);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Red,
    Black,
}

/// A solid color window, driven on the caller's Wayland event thread.
/// Does not connect, dispatch events, run timers, or access KVM hardware.
pub struct ColorWindow {
    window: Window,
    viewport: wp_viewport::WpViewport,
    _pool: SlotPool,
    red: Buffer,
    black: Buffer,
    size: (u32, u32),
    configured: bool,
    redraw: bool,
    closed: bool,
    color: Color,
}

impl ColorWindow {
    /// Adopt a window and viewport created on the caller's connection.
    pub fn new(window: Window, viewport: wp_viewport::WpViewport, shm: &Shm) -> io::Result<Self> {
        // Permanently immutable images allow reattachment without repainting or
        // waiting for release. Memory use stays fixed during color changes/resizes.
        let mut pool = SlotPool::new(8, shm).map_err(io::Error::other)?;
        let red = create_color(&mut pool, 0x00ff_0000)?;
        let black = create_color(&mut pool, 0)?;
        let target = Self {
            window,
            viewport,
            _pool: pool,
            red,
            black,
            size: DEFAULT_SIZE,
            configured: false,
            redraw: false,
            closed: false,
            color: Color::Red,
        };
        // xdg-shell requires an empty commit before the initial configure.
        target.window.commit();
        Ok(target)
    }

    pub fn color(&self) -> Color {
        self.color
    }

    /// Select the next color. Multiple selections before submission coalesce.
    /// Safe before the first configure; submission waits until the window is ready.
    pub fn set_color(&mut self, color: Color) {
        if self.color != color {
            self.color = color;
            self.redraw = true;
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Forward the window's close event from the caller's dispatch state.
    pub fn request_close(&mut self, window: &Window) {
        if window == &self.window {
            self.closed = true;
        }
    }

    /// Forward the window's configure event from the caller's dispatch state.
    pub fn configure(&mut self, window: &Window, configure: WindowConfigure) {
        if window != &self.window {
            return;
        }
        self.size.0 = configure
            .new_size
            .0
            .map_or(self.size.0, |value| value.get());
        self.size.1 = configure
            .new_size
            .1
            .map_or(self.size.1, |value| value.get());
        self.configured = true;
        self.redraw = true;
    }

    /// Submit a pending update, returning whether a commit was made.
    /// A successful submission is not proof of presentation or a presentation timestamp.
    pub fn submit_pending(&mut self) -> io::Result<bool> {
        if !self.configured || !self.redraw || self.closed {
            return Ok(false);
        }
        let width = i32::try_from(self.size.0).map_err(io::Error::other)?;
        let height = i32::try_from(self.size.1).map_err(io::Error::other)?;
        self.viewport.set_destination(width, height);
        let buffer = match self.color {
            Color::Red => &self.red,
            Color::Black => &self.black,
        };
        // SlotPool's attach_to forbids reattaching active buffers. These buffers
        // are never mutated, so attaching their safe Wayland handles is sufficient.
        self.window
            .wl_surface()
            .attach(Some(buffer.wl_buffer()), 0, 0);
        self.window.wl_surface().damage(0, 0, width, height);
        self.window.commit();
        log::debug!(
            "Submitted {:?} target (not a presentation timestamp)",
            self.color
        );
        self.redraw = false;
        Ok(true)
    }
}

impl Drop for ColorWindow {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

fn create_color(pool: &mut SlotPool, color: u32) -> io::Result<Buffer> {
    let (buffer, canvas) = pool
        .create_buffer(1, 1, 4, wl_shm::Format::Xrgb8888)
        .map_err(io::Error::other)?;
    paint_color(canvas, color)?;
    Ok(buffer)
}

fn paint_color(canvas: &mut [u8], color: u32) -> io::Result<()> {
    // SlotPool can return an aligned allocation larger than the 1x1 image.
    let pixel = canvas.first_chunk_mut::<4>().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Color buffer is smaller than one pixel",
        )
    })?;
    *pixel = color.to_ne_bytes();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::paint_color;
    use std::io;

    #[test]
    fn paints_one_pixel_in_exact_and_padded_allocations() {
        for length in [4, 64] {
            let mut canvas = vec![0xa5; length];
            paint_color(&mut canvas, 0x00ff_0000).unwrap();
            assert_eq!(&canvas[..4], &0x00ff_0000_u32.to_ne_bytes());
            assert!(canvas[4..].iter().all(|byte| *byte == 0xa5));
            paint_color(&mut canvas, 0).unwrap();
            assert_eq!(&canvas[..4], &[0; 4]);
        }
    }

    #[test]
    fn rejects_short_allocations_without_panicking_or_writing() {
        for length in 0..4 {
            let mut canvas = vec![0xa5; length];
            assert_eq!(
                paint_color(&mut canvas, 0).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(canvas.iter().all(|byte| *byte == 0xa5));
        }
    }
}
