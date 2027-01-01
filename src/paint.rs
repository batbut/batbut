//! Draws a [`Layout`] into a pixel buffer.

use cosmic_text::{Color, FontSystem, SwashCache};

use crate::layout::Layout;

const BACKGROUND: u32 = 0x00FF_FFFF;
const TEXT: Color = Color::rgb(0, 0, 0);

/// Paints the top of the document over all of `pixels`: rows of `width` pixels,
/// each `0x00RRGGBB`. Lines below the buffer are skipped.
pub fn paint(
    layout: &Layout,
    fonts: &mut FontSystem,
    glyph_images: &mut SwashCache,
    pixels: &mut [u32],
    width: u32,
) {
    pixels.fill(BACKGROUND);
    let width = width as usize;
    let height = pixels.len() / width;

    for line in layout.lines.iter().take_while(|l| l.top < height as f32) {
        for glyph in layout.glyphs(line) {
            glyph_images.with_pixels(fonts, glyph.key, TEXT, |x, y, color| {
                // Negative positions wrap to huge ones, so one check covers both edges.
                let (x, y) = ((glyph.x + x) as usize, (glyph.y + y) as usize);
                if x < width && y < height {
                    let pixel = &mut pixels[y * width + x];
                    *pixel = blend(*pixel, color);
                }
            });
        }
    }
}

fn blend(below: u32, above: Color) -> u32 {
    let alpha = u32::from(above.a());
    let channel = |shift: u32, above: u8| {
        let below = (below >> shift) & 0xFF;
        ((u32::from(above) * alpha + below * (255 - alpha) + 127) / 255) << shift
    };
    channel(16, above.r()) | channel(8, above.g()) | channel(0, above.b())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_mixes_by_alpha() {
        assert_eq!(blend(0x00FF_FFFF, Color::rgba(0, 0, 0, 255)), 0);
        assert_eq!(blend(0x0012_3456, Color::rgba(0, 0, 0, 0)), 0x0012_3456);
        assert_eq!(blend(0x00FF_FFFF, Color::rgba(255, 0, 0, 128)), 0x00FF_7F7F);
    }
}
