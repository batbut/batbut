//! Draws a [`Layout`] into a pixel buffer.

use cosmic_text::{Color, FontSystem, SwashCache};

use crate::layout::{Layout, Rect};

const WHITE: u32 = 0x00FF_FFFF;

/// Paints the top of the document over all of `pixels`: rows of `width` pixels,
/// each `0x00RRGGBB`. Lines below the buffer are skipped.
pub fn paint(
    layout: &Layout,
    fonts: &mut FontSystem,
    glyph_images: &mut SwashCache,
    pixels: &mut [u32],
    width: u32,
) {
    pixels.fill(blend(WHITE, layout.background));
    for rect in &layout.rects {
        fill(pixels, width, rect);
    }

    let width = width as usize;
    let height = pixels.len() / width;
    for line in layout.lines.iter().take_while(|l| l.top < height as f32) {
        for run in layout.runs(line) {
            for &glyph in layout.glyphs(run) {
                let (key, left, baseline) = run.image(glyph);
                glyph_images.with_pixels(fonts, key, run.color, |x, y, color| {
                    // Negative positions wrap to huge ones, so one check covers both edges.
                    let (x, y) = ((left + x) as usize, (baseline + y) as usize);
                    if x < width && y < height {
                        let pixel = &mut pixels[y * width + x];
                        *pixel = blend(*pixel, fade(color, run.color.a()));
                    }
                });
            }
        }
    }
}

fn fill(pixels: &mut [u32], width: u32, rect: &Rect) {
    let clamp = |value: i32| value.clamp(0, width as i32) as usize;
    let columns = clamp(rect.left)..clamp(rect.right);
    if columns.is_empty() {
        return;
    }
    let rows = rect.top.max(0) as usize..rect.bottom.max(0) as usize;
    for row in pixels
        .chunks_exact_mut(width as usize)
        .take(rows.end)
        .skip(rows.start)
    {
        let row = &mut row[columns.clone()];
        if rect.color.a() == 255 {
            row.fill(blend(0, rect.color));
        } else {
            for pixel in row {
                *pixel = blend(*pixel, rect.color);
            }
        }
    }
}

/// Glyph images only know how much of a pixel they cover.
fn fade(color: Color, alpha: u8) -> Color {
    if alpha == 255 {
        return color;
    }
    let alpha = u16::from(color.a()) * u16::from(alpha) / 255;
    Color::rgba(color.r(), color.g(), color.b(), alpha as u8)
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
        assert_eq!(blend(WHITE, Color::rgba(0, 0, 0, 255)), 0);
        assert_eq!(blend(0x0012_3456, Color::rgba(0, 0, 0, 0)), 0x0012_3456);
        assert_eq!(blend(WHITE, Color::rgba(255, 0, 0, 128)), 0x00FF_7F7F);
    }

    #[test]
    fn fill_clips_to_the_buffer() {
        let mut pixels = [0; 9];
        let mut fill = |left, top, right, bottom| {
            let color = Color::rgb(0, 0, 1);
            let rect = Rect {
                left,
                top,
                right,
                bottom,
                color,
            };
            pixels.fill(0);
            super::fill(&mut pixels, 3, &rect);
            pixels
        };
        assert_eq!(fill(1, 1, 2, 2), [0, 0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(fill(-5, -5, 50, 50), [1; 9]);
        assert_eq!(fill(2, 2, 1, 1), [0; 9]);
        assert_eq!(fill(5, 0, 9, 3), [0; 9]);
    }
}
