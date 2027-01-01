//! Draws a [`Layout`] into a pixel buffer.

use cosmic_text::{Color, SwashCache, SwashImage};

use crate::fonts::Fonts;
use crate::images::{Bitmap, Image, Images};
use crate::layout::{ImageBox, Layout, MAX_POSITION, Rect, pixel};

pub(crate) const WHITE: u32 = 0x00FF_FFFF;

/// In CSS pixels.
const SCROLLBAR_WIDTH: f32 = 6.0;
const SCROLLBAR_MIN_HEIGHT: f32 = 24.0;
const SCROLLBAR_COLOR: Color = Color::rgba(128, 128, 128, 160);

/// Images of this many glyphs are kept for the next time, which is plenty for
/// a screen full of text and normally takes at most a few megabytes.
const MAX_GLYPH_IMAGES: usize = 4096;
/// For pages with very large text. One glyph can take a megabyte.
const MAX_GLYPH_BYTES: usize = 16 << 20;

/// How often the whole window can be painted over, for boxes, images and text
/// each. Pages need a few layers, unless they try to keep us busy.
const MAX_LAYERS: usize = 50;
/// What a glyph counts for at least, in pixels, because finding its image takes
/// time as well.
const MIN_GLYPH_AREA: usize = 64;

/// Paints what is visible after scrolling down `scroll` pixels over all of
/// `pixels`: rows of `width` pixels, each `0x00RRGGBB`.
pub fn paint(
    layout: &Layout,
    images: &Images,
    fonts: &mut Fonts,
    glyph_images: &mut SwashCache,
    pixels: &mut [u32],
    width: u32,
    scroll: u32,
) {
    if glyph_images.image_cache.len() > MAX_GLYPH_IMAGES {
        glyph_images.image_cache.clear();
    }
    let most = MAX_LAYERS * pixels.len();
    let scroll = scroll.min(MAX_POSITION as u32) as i32;
    pixels.fill(blend(WHITE, layout.background));
    let mut painted = 0;
    for rect in &layout.rects {
        painted += fill(
            pixels,
            width,
            &Rect {
                top: rect.top - scroll,
                bottom: rect.bottom - scroll,
                ..*rect
            },
        );
        if painted >= most {
            break;
        }
    }

    let width = width as usize;
    let height = pixels.len() / width;
    let (top, bottom) = (scroll as f32, scroll as f32 + height as f32);
    let mut painted = 0;
    for place in &layout.images {
        if place.top < bottom
            && place.top + place.height > top
            && let Some(Image::Loaded {
                bitmap: Some(bitmap),
                ..
            }) = images.get(place.node)
        {
            painted += draw(pixels, width, place, scroll, bitmap);
            if painted >= most {
                break;
            }
        }
    }

    let size = |image: &Option<SwashImage>| {
        let data = image.as_ref().map_or(0, |image| image.data.len());
        size_of_val(image) + data
    };
    let mut bytes: usize = glyph_images.image_cache.values().map(size).sum();
    let mut painted = 0;
    'text: for run in layout.runs.iter().filter(|r| r.is_between(top, bottom)) {
        let area = (run.size * run.size) as usize;
        let area = area.min(pixels.len()).max(MIN_GLYPH_AREA);
        for &glyph in layout.glyphs(run) {
            // Parts of a glyph can be to the left of where it starts.
            if glyph.x - 2.0 * run.size >= width as f32 || glyph.x < -MAX_POSITION {
                continue;
            }
            if painted >= most {
                break 'text;
            }
            painted += area;
            let count = glyph_images.image_cache.len();
            let (key, left, baseline) = run.image(glyph);
            glyph_images.with_pixels(fonts.system(), key, run.color, |x, y, color| {
                // Negative positions wrap to huge ones, so one check covers both edges.
                let (x, y) = ((left + x) as usize, (baseline - scroll + y) as usize);
                if x < width && y < height {
                    let pixel = &mut pixels[y * width + x];
                    *pixel = blend(*pixel, fade(color, run.color.a()));
                }
            });
            if glyph_images.image_cache.len() > count {
                bytes += glyph_images.image_cache.get(&key).map_or(0, size);
                if bytes > MAX_GLYPH_BYTES {
                    glyph_images.image_cache.clear();
                    bytes = 0;
                }
            }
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

/// Returns the number of pixels that were painted.
fn fill(pixels: &mut [u32], width: u32, rect: &Rect) -> usize {
    let clamp = |value: i32| value.clamp(0, width as i32) as usize;
    let columns = clamp(rect.left)..clamp(rect.right);
    if columns.is_empty() {
        return 0;
    }
    let height = pixels.len() / width as usize;
    let clamp = |value: i32| (value.max(0) as usize).min(height);
    let rows = clamp(rect.top)..clamp(rect.bottom);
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
    columns.len() * rows.len()
}

/// Draws `bitmap`, stretched to the size of `place` if it has another. Returns
/// the number of pixels that were painted.
fn draw(pixels: &mut [u32], width: usize, place: &ImageBox, scroll: i32, bitmap: &Bitmap) -> usize {
    let left = pixel(place.left);
    let top = pixel(place.top) - scroll;
    // At least one pixel, so that no division below is by zero.
    let columns = pixel(place.width).max(1);
    let rows = pixel(place.height).max(1);
    if bitmap.width == 0 || bitmap.height == 0 {
        return 0;
    }
    let is_same_size = (bitmap.width, bitmap.height) == (columns as u32, rows as u32);

    let height = (pixels.len() / width) as i32;
    let visible = left.max(0)..left.saturating_add(columns).min(width as i32);
    if visible.is_empty() {
        return 0;
    }
    let samples: Vec<Sample> = if is_same_size {
        Vec::new()
    } else {
        let sample = |x| Sample::new(x - left, columns, bitmap.width);
        visible.clone().map(sample).collect()
    };
    let visible_rows = top.max(0)..top.saturating_add(rows).min(height);
    for y in visible_rows.clone() {
        let start = y as usize * width;
        let target = &mut pixels[start + visible.start as usize..start + visible.end as usize];
        if is_same_size {
            let start = (y - top) as usize * bitmap.width as usize;
            let source = &bitmap.pixels[start + (visible.start - left) as usize..];
            if bitmap.opaque {
                for (pixel, source) in target.iter_mut().zip(source) {
                    *pixel = source & 0x00FF_FFFF;
                }
            } else {
                for (pixel, &source) in target.iter_mut().zip(source) {
                    *pixel = over(*pixel, source);
                }
            }
        } else {
            let y = Sample::new(y - top, rows, bitmap.height);
            for (&x, pixel) in samples.iter().zip(target) {
                *pixel = over(*pixel, bitmap.sample(x, y));
            }
        }
    }
    visible.len() * visible_rows.len()
}

/// Two neighboring source pixels, and how much of the second one to use.
#[derive(Clone, Copy)]
struct Sample {
    first: u32,
    second: u32,
    /// Out of 256.
    part: u32,
}

impl Sample {
    /// For pixel `position` out of `size`, from a source of `source_size` pixels.
    fn new(position: i32, size: i32, source_size: u32) -> Self {
        // Pixel centers lie on top of each other.
        let center = (i64::from(position) * 2 + 1) * i64::from(source_size) * 128;
        let position = (center / i64::from(size) - 128).max(0) as u32;
        let first = (position / 256).min(source_size - 1);
        Self {
            first,
            second: (first + 1).min(source_size - 1),
            part: position % 256,
        }
    }
}

impl Bitmap {
    fn sample(&self, x: Sample, y: Sample) -> u32 {
        let pixel = |x, y| self.pixels[y as usize * self.width as usize + x as usize];
        let row = |y| mix(pixel(x.first, y), pixel(x.second, y), x.part);
        mix(row(y.first), row(y.second), y.part)
    }
}

/// Two channels at a time: `part` out of 256 of `b`, the rest of `a`.
fn mix(a: u32, b: u32, part: u32) -> u32 {
    let channels = |shift: u32| {
        let (a, b) = ((a >> shift) & 0x00FF_00FF, (b >> shift) & 0x00FF_00FF);
        ((a * (256 - part) + b * part + 0x0080_0080) >> 8) & 0x00FF_00FF
    };
    channels(0) | channels(8) << 8
}

/// Puts a color that is multiplied by its alpha on top of an opaque one.
fn over(below: u32, above: u32) -> u32 {
    let rest = 256 - (above >> 24) - (above >> 31);
    (above & 0x00FF_FFFF) + (mix(0, below, rest) & 0x00FF_FFFF)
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
