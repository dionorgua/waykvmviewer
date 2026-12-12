//! Shaping and rasterization independent of Wayland surface ownership.

use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Wrap};
use std::io;

pub(super) const PADDING: u32 = 8;
pub(super) const LINE_HEIGHT: u32 = 24;
const FONT_SIZE: f32 = 16.0;
const PANEL_COLOR: u32 = 0xb400_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Text,
    Dimmed,
    Good,
    Attention,
    Unavailable,
    /// Not implemented, or information the hardware does not provide.
    Unsupported,
}

impl Tone {
    pub(super) fn color_name(self) -> &'static str {
        match self {
            Self::Text => "white",
            Self::Dimmed => "dark gray",
            Self::Good => "green",
            Self::Attention => "yellow",
            Self::Unavailable => "red",
            Self::Unsupported => "gray",
        }
    }

    pub(super) fn color(self) -> Color {
        match self {
            Self::Text => Color::rgb(235, 235, 235),
            Self::Dimmed => Color::rgb(96, 96, 96),
            Self::Good => Color::rgb(100, 230, 130),
            Self::Attention => Color::rgb(255, 210, 90),
            Self::Unavailable => Color::rgb(255, 110, 110),
            Self::Unsupported => Color::rgb(145, 145, 145),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Span {
    text: String,
    tone: Tone,
}

impl Span {
    pub(super) fn text(text: impl Into<String>) -> Self {
        Self::colored(text, Tone::Text)
    }

    pub(super) fn colored(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }

    /// Pad or clip controlled, single-cell monospace labels to a fixed width.
    pub(super) fn field(text: &str, width: usize, tone: Tone) -> Self {
        Self {
            text: format!("{text:<width$.width$}"),
            tone,
        }
    }

    /// Columns in the controlled, single-cell monospace labels used by OSD.
    pub(super) fn columns(&self) -> usize {
        self.text.chars().count()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextAlignment {
    Left,
    CenterBoth,
}

/// Owned rendering input. Font state and shaped buffers stay on the worker.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct TextContent {
    pub(super) lines: Vec<Vec<Span>>,
    pub(super) alignment: TextAlignment,
    pub(super) double_size: bool,
}

impl TextContent {
    pub(super) fn new(
        lines: impl IntoIterator<Item = Vec<Span>>,
        alignment: TextAlignment,
    ) -> Self {
        Self {
            lines: lines.into_iter().filter(|line| !line.is_empty()).collect(),
            alignment,
            double_size: false,
        }
    }
}

pub(super) struct TextBlock {
    lines: Vec<Buffer>,
    alignment: TextAlignment,
    metrics: Metrics,
}

impl TextBlock {
    pub(super) fn height(&self) -> u32 {
        self.lines.len() as u32 * self.metrics.line_height as u32 + 2 * PADDING
    }

    pub(super) fn double_size(mut self) -> Self {
        self.metrics = self.metrics.scale(2.0);
        self
    }
}

/// One font database and glyph cache shared by the menu and status panels.
pub(super) struct TextRenderer {
    fonts: FontSystem,
    cache: SwashCache,
}

impl TextRenderer {
    pub(super) fn new() -> io::Result<Self> {
        let fonts = FontSystem::new();
        if !fonts.db().faces().any(|face| face.monospaced) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No monospace system font found; install a TrueType or OpenType monospace font for UI text",
            ));
        }
        Ok(Self {
            fonts,
            cache: SwashCache::new(),
        })
    }

    pub(super) fn block(
        &mut self,
        text: impl IntoIterator<Item = Vec<Span>>,
        alignment: TextAlignment,
    ) -> TextBlock {
        let metrics = Metrics::new(FONT_SIZE, LINE_HEIGHT as f32);
        let lines = text
            .into_iter()
            .filter(|spans| !spans.is_empty())
            .map(|spans| {
                let mut buffer = Buffer::new(&mut self.fonts, metrics);
                buffer.set_wrap(Wrap::None);
                let attrs = Attrs::new().family(Family::Monospace);
                buffer.set_rich_text(
                    spans
                        .iter()
                        .map(|span| (span.text.as_str(), attrs.clone().color(span.tone.color()))),
                    &attrs,
                    Shaping::Advanced,
                    None,
                );
                buffer
            })
            .collect();
        TextBlock {
            lines,
            alignment,
            metrics,
        }
    }

    /// Lay out complete, unwrapped lines at physical output resolution.
    /// Return their maximum logical width for sizing the panel.
    pub(super) fn width(&mut self, block: &mut TextBlock, scale: i32) -> u32 {
        let mut width = 0.0_f32;
        let metrics = block.metrics.scale(scale as f32);
        for line in &mut block.lines {
            line.set_metrics_and_size(metrics, None, Some(metrics.line_height));
            line.shape_until_scroll(&mut self.fonts, false);
            for run in line.layout_runs() {
                width = width.max(run.line_w);
            }
        }
        (width.ceil() as u32).div_ceil(scale as u32)
    }

    pub(super) fn paint(
        &mut self,
        block: &mut TextBlock,
        pixels: &mut [[u8; 4]],
        size: (i32, i32),
        scale: i32,
    ) {
        pixels.fill(PANEL_COLOR.to_ne_bytes());
        let line_height = block.metrics.line_height as i32 * scale;
        let y_start = match block.alignment {
            TextAlignment::CenterBoth => (size.1 - block.lines.len() as i32 * line_height) / 2,
            _ => PADDING as i32 * scale,
        };
        for (index, line) in block.lines.iter_mut().enumerate() {
            let width = line
                .layout_runs()
                .map(|run| run.line_w)
                .fold(0.0_f32, f32::max);
            let x_offset = match block.alignment {
                TextAlignment::Left => PADDING as i32 * scale,
                TextAlignment::CenterBoth => ((size.0 as f32 - width) / 2.0).round() as i32,
            };
            let y_offset = y_start + index as i32 * line_height;
            line.draw(
                &mut self.fonts,
                &mut self.cache,
                Tone::Text.color(),
                |x, y, w, h, color| {
                    blend_rectangle(pixels, size, (x + x_offset, y + y_offset, w, h), color);
                },
            );
        }
    }

    pub(super) fn layout_title(&mut self, title: &str, height: u32, scale: i32) -> (u32, Buffer) {
        let font_size = 13.0;
        let line_height = height as f32;
        let metrics = Metrics::new(font_size, line_height).scale(scale as f32);
        let mut buffer = Buffer::new(&mut self.fonts, metrics);
        buffer.set_wrap(Wrap::None);
        let attrs = Attrs::new().family(Family::SansSerif);
        buffer.set_text(title, &attrs, Shaping::Advanced, None);
        buffer.set_metrics_and_size(metrics, None, Some(metrics.line_height));
        buffer.shape_until_scroll(&mut self.fonts, false);
        let mut width = 0.0_f32;
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
        }
        let logical_width = (width.ceil() as u32).div_ceil(scale as u32);
        (logical_width, buffer)
    }

    pub(super) fn paint_title(
        &mut self,
        buffer: &mut Buffer,
        pixels: &mut [[u8; 4]],
        size: (i32, i32),
    ) {
        pixels.fill([0, 0, 0, 0]);
        buffer.draw(
            &mut self.fonts,
            &mut self.cache,
            Color::rgb(220, 220, 220),
            |x, y, w, h, color| {
                blend_rectangle(pixels, size, (x, y, w, h), color);
            },
        );
    }
}

fn blend_rectangle(
    pixels: &mut [[u8; 4]],
    size: (i32, i32),
    rect: (i32, i32, u32, u32),
    color: Color,
) {
    let (x, y, width, height) = rect;
    let right = x.saturating_add_unsigned(width).clamp(0, size.0);
    let bottom = y.saturating_add_unsigned(height).clamp(0, size.1);
    for row in y.clamp(0, size.1)..bottom {
        for column in x.clamp(0, size.0)..right {
            blend_over(
                &mut pixels[row as usize * size.0 as usize + column as usize],
                color,
            );
        }
    }
}

fn blend_over(pixel: &mut [u8; 4], color: Color) {
    // cosmic-text gives straight RGBA; wl_shm ARGB8888 requires native-endian
    // premultiplied channels. Include glyph coverage in the resulting alpha.
    let [r, g, b, a] = color.as_rgba().map(u32::from);
    let old = u32::from_ne_bytes(*pixel);
    let channel =
        |shift: u32, source: u32| (source * a + ((old >> shift) & 255) * (255 - a) + 127) / 255;
    let alpha = a + ((old >> 24) * (255 - a) + 127) / 255;
    *pixel =
        (alpha << 24 | channel(16, r) << 16 | channel(8, g) << 8 | channel(0, b)).to_ne_bytes();
}

#[cfg(test)]
mod tests {
    use super::{Span, Tone, blend_over, blend_rectangle};
    use cosmic_text::Color;

    #[test]
    fn changing_input_mode_does_not_shift_the_following_section() {
        for label in ["[ABS]", "[REL]"] {
            let row = format!(
                "{} | [CAPS] [NUM] [SCR]",
                Span::field(label, 5, Tone::Text).text
            );
            assert_eq!(row.find('|'), Some(6));
        }
    }

    #[test]
    fn overlong_fields_are_clipped_without_splitting_utf8() {
        assert_eq!(
            Span::field("longer than its field", 6, Tone::Text).text,
            "longer"
        );
        assert_eq!(Span::field("ééé", 2, Tone::Text).text, "éé");
    }

    #[test]
    fn glyph_coverage_is_composited_into_premultiplied_native_argb() {
        let mut transparent = 0_u32.to_ne_bytes();
        blend_over(&mut transparent, Color::rgba(128, 64, 32, 128));
        assert_eq!(u32::from_ne_bytes(transparent), 0x8040_2010);
        let mut blue = 0xff00_00ff_u32.to_ne_bytes();
        blend_over(&mut blue, Color::rgba(255, 0, 0, 128));
        assert_eq!(u32::from_ne_bytes(blue), 0xff80_007f);
        blend_over(&mut blue, Color::rgba(0, 255, 0, 0));
        assert_eq!(u32::from_ne_bytes(blue), 0xff80_007f);
    }

    #[test]
    fn partially_visible_glyphs_are_clipped_on_all_edges() {
        let mut pixels = [[0; 4]; 4];
        blend_rectangle(
            &mut pixels,
            (2, 2),
            (-1, -1, 2, 2),
            Color::rgb(255, 255, 255),
        );
        assert_eq!(
            pixels,
            [0xffff_ffff_u32.to_ne_bytes(), [0; 4], [0; 4], [0; 4]]
        );
        blend_rectangle(
            &mut pixels,
            (2, 2),
            (1, 1, u32::MAX, u32::MAX),
            Color::rgb(255, 0, 0),
        );
        assert_eq!(u32::from_ne_bytes(pixels[3]), 0xffff_0000);
        assert_eq!(pixels[1], [0; 4]);
        assert_eq!(pixels[2], [0; 4]);
    }

    #[test]
    fn test_title_rendering() {
        let mut renderer = super::TextRenderer::new().unwrap();
        let (width, mut buffer) = renderer.layout_title("waykvmviewer", 24, 1);
        assert!(width > 20);
        let mut pixels = vec![[0u8; 4]; (width as usize + 4) * 24];
        renderer.paint_title(&mut buffer, &mut pixels, ((width + 4) as i32, 24));
        let non_zero = pixels.iter().filter(|p| **p != [0, 0, 0, 0]).count();
        assert!(non_zero > 0, "No pixels drawn!");
    }
}
