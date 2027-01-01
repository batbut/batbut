//! Draws a [`Layout`] into a pixel buffer.

use cosmic_text::{Color, SwashCache};

use crate::fonts::Fonts;
use crate::layout::{Layout, Rect};

const WHITE: u32 = 0x00FF_FFFF;

/// In CSS pixels.
const SCROLLBAR_WIDTH: f32 = 6.0;
const SCROLLBAR_MIN_HEIGHT: f32 = 24.0;
const SCROLLBAR_COLOR: Color = Color::rgba(128, 128, 128, 160);

/// Images of this many glyphs are kept for the next time, which is plenty for
/// a screen full of text and takes at most a few megabytes.
const MAX_GLYPH_IMAGES: usize = 4096;

/// Paints what is visible after scrolling down `scroll` pixels over all of
/// `pixels`: rows of `width` pixels, each `0x00RRGGBB`.
pub fn paint(
    layout: &Layout,
    fonts: &mut Fonts,
    glyph_images: &mut SwashCache,
    pixels: &mut [u32],
    width: u32,
    scroll: u32,
) {
    if glyph_images.image_cache.len() > MAX_GLYPH_IMAGES {
        glyph_images.image_cache.clear();
    }
    let scroll = scroll as i32;
    pixels.fill(blend(WHITE, layout.background));
    for rect in &layout.rects {
        fill(
            pixels,
            width,
            &Rect {
                top: rect.top - scroll,
                bottom: rect.bottom - scroll,
                ..*rect
            },
        );
    }

    let width = width as usize;
    let height = pixels.len() / width;
    let (top, bottom) = (scroll as f32, scroll as f32 + height as f32);
    for run in layout.runs.iter().filter(|r| r.is_between(top, bottom)) {
        for &glyph in layout.glyphs(run) {
            let (key, left, baseline) = run.image(glyph);
            glyph_images.with_pixels(fonts.system(), key, run.color, |x, y, color| {
                // Negative positions wrap to huge ones, so one check covers both edges.
                let (x, y) = ((left + x) as usize, (baseline - scroll + y) as usize);
                if x < width && y < height {
                    let pixel = &mut pixels[y * width + x];
                    *pixel = blend(*pixel, fade(color, run.color.a()));
                }
            });
        }
    }
}

/// Shows on the right edge which part of a page of `page_height` is visible.
pub fn paint_scrollbar(pixels: &mut [u32], width: u32, scroll: u32, page_height: f32, scale: f32) {
    let height = pixels.len() as f32 / width as f32;
    if page_height <= height {
        return;
    }
    let length = (height * height / page_height).max(SCROLLBAR_MIN_HEIGHT * scale);
    let part = scroll as f32 / (page_height - height);
    let top = (height - length).max(0.0) * part.min(1.0);
    let thumb = Rect {
        left: width as i32 - (SCROLLBAR_WIDTH * scale) as i32,
        top: top as i32,
        right: width as i32,
        bottom: (top + length) as i32,
        color: SCROLLBAR_COLOR,
    };
    fill(pixels, width, &thumb);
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
