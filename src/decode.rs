//! Turns image files into bitmaps of the size they are shown at.
//!
//! Files come from pages that are not trusted. The decoders are written in safe
//! Rust, and there are limits on everything a small file could make large. Rows
//! are shrunk as they are decoded, so that a photo shown as a thumbnail never
//! takes the memory of the full photo.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::images::Bitmap;

/// Width times height in the file. Enough for the cameras of most phones.
const MAX_PIXELS: u64 = 64_000_000;
/// The most that JPEG and GIF can have. Keeps the sums of [`Shrinker`] small.
const MAX_SIDE: u32 = u16::MAX as u32;
/// For files that cannot be decoded row by row.
const MAX_MEMORY: u64 = 64 << 20;
/// Larger bitmaps are made smaller and stretched when drawn.
pub(crate) const MAX_BITMAP_PIXELS: f32 = 4_000_000.0;
/// In bytes, for decoding a JPEG in a smaller size, which cannot be done row by
/// row. Each pixel takes two bytes per color, and one more in the result.
const MAX_SCALED_JPEG: usize = 16 << 20;
const SCALED_JPEG_MEMORY: usize = 9;
/// What the decoder puts where a file ended early.
const MISSING_JPEG: u8 = 128;
/// Photos rarely have more than 15, and each takes time.
const MAX_JPEG_SCANS: usize = 50;

type Size = (u32, u32);

#[derive(Debug, PartialEq)]
pub struct Decoded {
    /// Width and height in the file.
    pub size: Size,
    pub bitmap: Bitmap,
}

/// Decodes the first picture in `file`. `fit` gets its size and returns the one
/// to show it at; bitmaps are never larger than the picture itself. `None` if
/// the file is broken, too large, or of an unknown kind.
pub fn decode(file: &[u8], fit: impl Fn(Size) -> (f32, f32)) -> Option<Decoded> {
    let decoder = decoder(file)?;
    let target = |size: Size| target(size, fit(size));
    // The decoders should never panic, but a page must not be able to find out.
    catch_unwind(AssertUnwindSafe(|| decoder(file, &target)))
        .ok()
        .flatten()
}

type Decoder = fn(&[u8], &dyn Fn(Size) -> Size) -> Option<Decoded>;

/// Goes by the file itself, because servers are often wrong about its type.
fn decoder(file: &[u8]) -> Option<Decoder> {
    if file.starts_with(b"\xFF\xD8") {
        Some(jpeg)
    } else if file.starts_with(b"\x89PNG") {
        Some(png)
    } else if file.starts_with(b"GIF") {
        Some(gif)
    } else if file.starts_with(b"RIFF") && file.get(8..12) == Some(b"WEBP") {
        Some(webp)
    } else {
        None
    }
}

pub fn is_image(file: &[u8]) -> bool {
    decoder(file).is_some()
}

/// Rounds the size a picture is shown at to what its bitmap should have.
pub(crate) fn target((width, height): Size, (shown_width, shown_height): (f32, f32)) -> Size {
    let pixels = shown_width * shown_height;
    let shrink = (MAX_BITMAP_PIXELS / pixels).sqrt().min(1.0);
    let side = |shown: f32, size: u32| ((shown * shrink).round() as u32).clamp(1, size);
    (side(shown_width, width), side(shown_height, height))
}

/// Checks the size in a file before anything that large is allocated.
fn checked(width: impl Into<u32>, height: impl Into<u32>, memory_per_pixel: u64) -> Option<Size> {
    let (width, height) = (width.into(), height.into());
    let pixels = u64::from(width) * u64::from(height);
    let allowed = pixels > 0
        && width.max(height) <= MAX_SIDE
        && pixels <= MAX_PIXELS
        && pixels * memory_per_pixel <= MAX_MEMORY;
    allowed.then_some((width, height))
}

fn jpeg(file: &[u8], target: &dyn Fn(Size) -> Size) -> Option<Decoded> {
    let options = DecoderOptions::new_safe()
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        .jpeg_set_max_scans(MAX_JPEG_SCANS)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(file), options);
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.info().map(|info| (info.width, info.height))?;
    let size = checked(width, height, 0)?;
    if decoder.buffers_all_coefficients()? {
        // Two bytes for each value of each color.
        let planes = decoder.raw_output().layout()?;
        let values: u64 = planes.iter().map(|plane| plane.byte_size as u64).sum();
        if 2 * values > MAX_MEMORY {
            return None;
        }
    }
    let target = target(size);

    // Leaving out detail while decoding is much cheaper than averaging it away
    // afterwards. What is left is still at least 2.5 times as large, because the
    // edges of its pixels are not where those of the bitmap are.
    let shrink = (size.0 / target.0).min(size.1 / target.1);
    if let Some(scale) = jpeg_scale(shrink)
        && let Some((width, height)) = decoder.scaled_dimensions(scale)
        && width * height * SCALED_JPEG_MEMORY <= MAX_SCALED_JPEG
    {
        let mut pixels = vec![0; 3 * width * height];
        // May fail if the file was cut off, or make everything that is missing gray.
        // Going row by row shows what is there.
        if decoder.decode_scaled_into(scale, &mut pixels).is_ok()
            && pixels.iter().any(|&sample| sample != MISSING_JPEG)
        {
            let mut shrinker = Shrinker::new(size, target);
            shrinker.step = scale.denominator() as u32;
            for row in pixels.chunks_exact(3 * width) {
                shrinker.push(row.as_chunks::<3>().0.iter().map(|p| rgb(p)));
            }
            let bitmap = shrinker.finish()?;
            return Some(Decoded { size, bitmap });
        }
    }

    let mut shrinker = Shrinker::new(size, target);
    let mut row = vec![0; 3 * size.0 as usize];
    let mut rows = decoder.scanline_output();
    while let Ok(zune_jpeg::ScanlineReadStatus::RowsProcessed { rows: 1 }) =
        rows.read_scanlines(&mut row, 3 * size.0 as usize)
    {
        shrinker.push(row.as_chunks::<3>().0.iter().map(|p| rgb(p)));
    }
    let bitmap = shrinker.finish()?;
    Some(Decoded { size, bitmap })
}

fn jpeg_scale(shrink: u32) -> Option<zune_jpeg::JpegScale> {
    use zune_jpeg::JpegScale;
    match shrink {
        0..5 => None,
        5..10 => Some(JpegScale::Half),
        10..20 => Some(JpegScale::Quarter),
        20.. => Some(JpegScale::Eighth),
    }
}

fn png(file: &[u8], target: &dyn Fn(Size) -> Size) -> Option<Decoded> {
    let limits = png::Limits {
        bytes: MAX_MEMORY as usize,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(file), limits);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let interlaced = info.interlaced;
    let size = checked(info.width, info.height, if interlaced { 4 } else { 0 })?;
    let pixel = match reader.output_color_type().0 {
        png::ColorType::Grayscale => |p: &[u8]| [p[0], p[0], p[0], 255],
        png::ColorType::GrayscaleAlpha => |p: &[u8]| [p[0], p[0], p[0], p[1]],
        png::ColorType::Rgb | png::ColorType::Indexed => rgb,
        png::ColorType::Rgba => |p: &[u8]| [p[0], p[1], p[2], p[3]],
    };
    let samples = reader.output_color_type().0.samples();

    let mut shrinker = Shrinker::new(size, target(size));
    if interlaced {
        let mut pixels = vec![0; reader.output_buffer_size()?];
        // What is there of a file that was cut off is better than nothing.
        if reader.next_frame(&mut pixels).is_err() && pixels.iter().all(|&sample| sample == 0) {
            return None;
        }
        for row in pixels.chunks_exact(samples * size.0 as usize) {
            shrinker.push(row.chunks_exact(samples).map(pixel));
        }
    } else {
        while let Ok(Some(row)) = reader.next_row() {
            shrinker.push(row.data().chunks_exact(samples).map(pixel));
        }
    }
    let bitmap = shrinker.finish()?;
    Some(Decoded { size, bitmap })
}

/// Only the first frame: animations keep the CPU busy for as long as they are
/// on screen.
fn gif(file: &[u8], target: &dyn Fn(Size) -> Size) -> Option<Decoded> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        std::num::NonZeroU64::new(MAX_MEMORY).expect("it is not zero"),
    ));
    let mut decoder = options.read_info(file).ok()?;
    let size = checked(decoder.width(), decoder.height(), 1)?;
    let global_palette = decoder.global_palette().map(<[u8]>::to_vec);
    let frame = decoder.read_next_frame().ok()??;
    let palette = frame.palette.as_ref().or(global_palette.as_ref())?;
    let color = |index: u8| {
        let start = 3 * usize::from(index);
        match palette.get(start..start + 3) {
            Some(color) if frame.transparent != Some(index) => rgb(color),
            _ => [0; 4],
        }
    };

    let mut shrinker = Shrinker::new(size, target(size));
    let (left, width) = (usize::from(frame.left), usize::from(frame.width));
    for y in 0..size.1 as usize {
        // The frame may cover only a part of the picture, or stick out of it.
        let row = y
            .checked_sub(usize::from(frame.top))
            .and_then(|y| frame.buffer.chunks_exact(width.max(1)).nth(y))
            .unwrap_or_default();
        let pixels = std::iter::repeat_n([0; 4], left)
            .chain(row.iter().map(|&index| color(index)))
            .chain(std::iter::repeat([0; 4]));
        shrinker.push(pixels.take(size.0 as usize));
    }
    let bitmap = shrinker.finish()?;
    Some(Decoded { size, bitmap })
}

fn webp(file: &[u8], target: &dyn Fn(Size) -> Size) -> Option<Decoded> {
    // Of the two kinds of WebP, this is what the hungrier one takes.
    const MEMORY_PER_PIXEL: u64 = 7;
    let (width, height) = webp_frame_size(file);
    checked(width.max(1), height.max(1), MEMORY_PER_PIXEL)?;

    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(file)).ok()?;
    let (width, height) = decoder.dimensions();
    let size = checked(width, height, MEMORY_PER_PIXEL)?;
    let samples = if decoder.has_alpha() { 4 } else { 3 };
    let mut pixels = vec![0; decoder.output_buffer_size()?];
    decoder.read_image(&mut pixels).ok()?;

    let mut shrinker = Shrinker::new(size, target(size));
    for row in pixels.chunks_exact(samples * size.0 as usize) {
        shrinker.push(row.chunks_exact(samples).map(|p| match *p {
            [r, g, b, a] => [r, g, b, a],
            _ => rgb(p),
        }));
    }
    let bitmap = shrinker.finish()?;
    Some(Decoded { size, bitmap })
}

/// The largest sides of any lossy frame, zero if there is none. The decoder
/// allocates memory for one before it compares it with the size of the whole
/// picture, and the rest of the file decides which one that is.
fn webp_frame_size(file: &[u8]) -> Size {
    let mut largest = (0, 0);
    let mut look_at = |data: &[u8]| {
        // 3 bytes of flags, 3 of signature, then 14 bits for each side. The
        // decoder does not always look at the name, so that is no help here.
        if let Some(&[0x9D, 0x01, 0x2A, a, b, c, d]) = data.get(3..10) {
            largest.0 = largest
                .0
                .max(u32::from(u16::from_le_bytes([a, b]) & 0x3FFF));
            largest.1 = largest
                .1
                .max(u32::from(u16::from_le_bytes([c, d]) & 0x3FFF));
        }
    };
    let mut rest = file.get(12..).unwrap_or_default();
    while let Some((name, data, next)) = webp_chunk(rest) {
        look_at(data);
        if name == b"ANMF" {
            // A frame of an animation has chunks of its own: transparency, if it
            // has that, and colors.
            let mut rest = data.get(16..).unwrap_or_default();
            for _ in 0..2 {
                if let Some((_, data, next)) = webp_chunk(rest) {
                    look_at(data);
                    rest = next;
                }
            }
        }
        rest = next;
    }
    largest
}

/// The name of the first chunk, everything from its contents on, and everything
/// after it.
fn webp_chunk(file: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let (header, data) = file.split_at_checked(8)?;
    let length = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
    let next = data.get(length..).unwrap_or_default();
    Some((
        &header[..4],
        data,
        next.get(length % 2..).unwrap_or_default(),
    ))
}

fn rgb(pixel: &[u8]) -> [u8; 4] {
    [pixel[0], pixel[1], pixel[2], 255]
}

/// Averages all source pixels under each target pixel, one row at a time.
struct Shrinker {
    source: Size,
    target: Size,
    /// How many columns and rows of the source each pushed one stands for. The
    /// last ones may stand for less.
    step: u32,
    /// Sums over the columns of one source row, for each target column.
    row: Vec<[u32; 4]>,
    /// Sums over the source rows in the current target row.
    sums: Vec<[u64; 4]>,
    /// How much of the current target row has been covered. A whole one is as
    /// much as the height of the source.
    covered: u32,
    /// Rows of the source that were not pushed yet.
    rows_left: u32,
    pixels: Vec<u32>,
    opaque: bool,
}

impl Shrinker {
    /// `target` must not be larger than `source` in any direction.
    fn new(source: Size, target: Size) -> Self {
        let width = target.0 as usize;
        Self {
            source,
            target,
            step: 1,
            row: vec![[0; 4]; width],
            sums: vec![[0; 4]; width],
            covered: 0,
            rows_left: source.1,
            pixels: Vec::with_capacity(width * target.1 as usize),
            opaque: true,
        }
    }

    /// Takes one source row as red, green, blue and alpha.
    fn push(&mut self, pixels: impl Iterator<Item = [u8; 4]>) {
        let (width, target_width) = (self.source.0, self.target.0);
        self.row.fill([0; 4]);
        let mut column = 0;
        let mut covered = 0;
        let mut left = width;
        for [r, g, b, a] in pixels {
            let part = target_width * self.step.min(left);
            left = left.saturating_sub(self.step);
            self.opaque &= a == 255;
            // Without this, the color of invisible pixels would shine through.
            let multiply = |c: u8| (u32::from(c) * u32::from(a) + 127) / 255;
            let pixel = [multiply(r), multiply(g), multiply(b), u32::from(a)];
            let mut add = |column: usize, part: u32| {
                if let Some(sums) = self.row.get_mut(column) {
                    for (sum, value) in sums.iter_mut().zip(pixel) {
                        *sum += value * part;
                    }
                }
            };
            covered += part;
            if covered < width {
                add(column, part);
            } else {
                covered -= width;
                add(column, part - covered);
                column += 1;
                add(column, covered);
            }
        }

        let (height, target_height) = (self.source.1, self.target.1);
        let part = target_height * self.step.min(self.rows_left);
        self.rows_left = self.rows_left.saturating_sub(self.step);
        self.covered += part;
        if self.covered < height {
            self.add_row(part);
        } else {
            self.covered -= height;
            self.add_row(part - self.covered);
            self.finish_row();
            self.add_row(self.covered);
        }
    }

    fn add_row(&mut self, part: u32) {
        if part > 0 {
            for (sums, row) in self.sums.iter_mut().zip(&self.row) {
                for (sum, &value) in sums.iter_mut().zip(row) {
                    *sum += u64::from(value) * u64::from(part);
                }
            }
        }
    }

    fn finish_row(&mut self) {
        let pixels = u64::from(self.source.0) * u64::from(self.source.1);
        for sums in &mut self.sums {
            let [r, g, b, a] = std::mem::take(sums).map(|sum| ((sum + pixels / 2) / pixels) as u32);
            self.pixels.push(a << 24 | r << 16 | g << 8 | b);
        }
    }

    /// Rows that never came stay transparent. `None` if there is nothing else.
    fn finish(mut self) -> Option<Bitmap> {
        if self.pixels.is_empty() {
            return None;
        }
        let (width, height) = self.target;
        let count = width as usize * height as usize;
        let opaque = self.opaque && self.pixels.len() >= count;
        self.pixels.resize(count, 0);
        Some(Bitmap {
            width,
            height,
            pixels: self.pixels.into(),
            opaque,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHOTO: &[u8] = include_bytes!("../tests/images/photo.jpg");
    const PROGRESSIVE: &[u8] = include_bytes!("../tests/images/progressive.jpg");
    const LOSSLESS: &[u8] = include_bytes!("../tests/images/lossless.webp");
    const LOSSY: &[u8] = include_bytes!("../tests/images/lossy.webp");
    const TRANSPARENT: &[u8] = include_bytes!("../tests/images/transparent.webp");
    const ANIMATED: &[u8] = include_bytes!("../tests/images/animated.webp");

    /// Decodes at the size in the file.
    fn full(file: &[u8]) -> Option<Decoded> {
        decode(file, |(width, height)| (width as f32, height as f32))
    }

    fn encode_png(size: Size, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, size.0, size.1);
        encoder.set_color(color);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
        writer.finish().unwrap();
        file
    }

    /// A GIF with one frame that may have another size than the whole.
    fn encode_gif(size: (u16, u16), frame: gif::Frame) -> Vec<u8> {
        let mut file = Vec::new();
        let palette = [255, 0, 0, 0, 0, 255];
        let mut encoder = gif::Encoder::new(&mut file, size.0, size.1, &palette).unwrap();
        encoder.write_frame(&frame).unwrap();
        drop(encoder);
        file
    }

    /// The largest difference between any two colors, and the average one.
    fn difference(a: &Bitmap, b: &Bitmap) -> (u8, f64) {
        assert_eq!((a.width, a.height), (b.width, b.height));
        let bytes = |bitmap: &Bitmap| -> Vec<u8> {
            bitmap.pixels.iter().flat_map(|p| p.to_le_bytes()).collect()
        };
        let (a, b) = (bytes(a), bytes(b));
        let differences = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b));
        let sum: f64 = differences.clone().map(f64::from).sum();
        (differences.max().unwrap(), sum / a.len() as f64)
    }

    #[test]
    fn all_formats_show_the_same_picture() {
        let lossless = full(LOSSLESS).unwrap();
        assert_eq!(lossless.size, (102, 70));
        assert!(lossless.bitmap.opaque);

        let pixels = lossless.bitmap.pixels.iter();
        let rgb: Vec<u8> = pixels
            .flat_map(|pixel| [(pixel >> 16) as u8, (pixel >> 8) as u8, *pixel as u8])
            .collect();
        let png = encode_png(lossless.size, png::ColorType::Rgb, &rgb);
        assert_eq!(full(&png).unwrap(), lossless);

        for file in [PHOTO, PROGRESSIVE, LOSSY] {
            let (_, average) = difference(&full(file).unwrap().bitmap, &lossless.bitmap);
            assert!(average < 5.0, "{average}");
        }
        // The first frame of an animation.
        let animated = full(ANIMATED).unwrap();
        assert_eq!(animated.size, (40, 30));
        assert!(animated.bitmap.pixels.iter().any(|&pixel| pixel != 0));
    }

    #[test]
    fn smaller_sizes_look_the_same_however_they_are_made() {
        // Each of these leaves out another part of the detail while decoding.
        for shrink in [2.0, 5.5, 11.0, 22.0] {
            let small = |(width, height): Size| (width as f32 / shrink, height as f32 / shrink);
            let expected = decode(LOSSLESS, small).unwrap();
            for file in [PHOTO, PROGRESSIVE] {
                let photo = decode(file, small).unwrap();
                assert_eq!(photo.size, (102, 70));
                let (_, average) = difference(&photo.bitmap, &expected.bitmap);
                assert!(average < 5.0, "{shrink}: {average}");
            }
        }
    }

    #[test]
    fn shrinking_takes_the_average() {
        let shrink = |source: Size, target: Size, rows: &[&[[u8; 4]]]| {
            let mut shrinker = Shrinker::new(source, target);
            for row in rows {
                shrinker.push(row.iter().copied());
            }
            shrinker.finish().unwrap()
        };
        let gray = |value| [value, value, value, 255];
        let bitmap = shrink((3, 1), (2, 1), &[&[gray(0), gray(90), gray(240)]]);
        // Half of the middle pixel belongs to each side.
        assert_eq!(*bitmap.pixels, [0xFF1E_1E1E, 0xFFBE_BEBE]);
        assert!(bitmap.opaque);

        let rows: [&[_]; 2] = [&[[255, 0, 0, 255]], &[[0, 255, 0, 0]]];
        let bitmap = shrink((1, 2), (1, 1), &rows);
        // Nothing is left of the green, because it cannot be seen.
        assert_eq!(*bitmap.pixels, [0x8080_0000]);
        assert!(!bitmap.opaque);
        // The second row never came.
        let bitmap = shrink((1, 2), (1, 2), &rows[..1]);
        assert_eq!(*bitmap.pixels, [0xFFFF_0000, 0]);
        assert!(!bitmap.opaque);
    }

    #[test]
    fn colors_never_exceed_alpha() {
        let size = (37, 23);
        let pixels: Vec<u8> = (0..size.0 * size.1 * 4)
            .map(|i| (i * 89 % 256) as u8)
            .collect();
        let png = encode_png(size, png::ColorType::Rgba, &pixels);
        for side in 1..23 {
            let bitmap = decode(&png, |_| (side as f32, side as f32)).unwrap().bitmap;
            for pixel in &bitmap.pixels {
                let [b, g, r, a] = pixel.to_le_bytes();
                assert!(r <= a && g <= a && b <= a, "{pixel:x}");
            }
        }
    }

    #[test]
    fn transparency_is_kept() {
        let bitmap = full(TRANSPARENT).unwrap().bitmap;
        assert!(!bitmap.opaque);
        assert!(bitmap.pixels.contains(&0));
        assert!(bitmap.pixels.iter().any(|pixel| pixel >> 24 == 255));

        let gray = encode_png((2, 1), png::ColorType::GrayscaleAlpha, &[255, 128, 9, 255]);
        assert_eq!(
            *full(&gray).unwrap().bitmap.pixels,
            [0x8080_8080, 0xFF09_0909]
        );
    }

    #[test]
    fn gif_frames_can_be_anywhere() {
        let frame = |left, top, transparent| gif::Frame {
            left,
            top,
            width: 2,
            height: 1,
            transparent,
            buffer: vec![0, 1].into(),
            ..gif::Frame::default()
        };
        let pixels = |frame| full(&encode_gif((3, 2), frame)).map(|it| it.bitmap.pixels.to_vec());
        let (red, blue) = (0xFFFF_0000, 0xFF00_00FF);
        assert_eq!(pixels(frame(1, 1, None)).unwrap(), [0, 0, 0, 0, red, blue]);
        assert_eq!(pixels(frame(0, 0, Some(1))).unwrap(), [red, 0, 0, 0, 0, 0]);
        // Partly or completely outside.
        assert_eq!(pixels(frame(2, 0, None)).unwrap(), [0, 0, red, 0, 0, 0]);
        assert_eq!(pixels(frame(9, 9, None)).unwrap(), [0; 6]);
    }

    #[test]
    fn large_images_are_made_smaller() {
        let size = (5000, 2000);
        let png = encode_png(size, png::ColorType::Grayscale, &vec![7; 10_000_000]);
        let decoded = full(&png).unwrap();
        assert_eq!(decoded.size, size);
        assert!(decoded.bitmap.pixels.len() <= 4_010_000);
        assert_eq!(decoded.bitmap.pixels[0], 0xFF07_0707);
        // A small one is not made larger.
        let png = encode_png((1, 1), png::ColorType::Grayscale, &[7]);
        let decoded = decode(&png, |_| (1e9, f32::INFINITY)).unwrap();
        assert_eq!(decoded.bitmap.pixels.len(), 1);
    }

    #[test]
    fn files_cannot_ask_for_too_much_memory() {
        // Small files that claim to be huge.
        let mut jpeg = PHOTO.to_vec();
        let start = jpeg
            .windows(2)
            .position(|marker| marker == [0xFF, 0xC0])
            .unwrap();
        jpeg[start + 5..start + 9].fill(0xFF);
        assert_eq!(full(&jpeg), None);
        // With a height of zero, the real one comes later.
        jpeg[start + 5..start + 7].fill(0);
        assert_eq!(full(&jpeg), None);

        let mut png = encode_png((1, 1), png::ColorType::Grayscale, &[0]);
        png[16..24].copy_from_slice(&[0, 1, 0, 0, 0, 1, 0, 0]);
        let crc = png_crc(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(full(&png), None);

        let wide = encode_png((70_000, 1), png::ColorType::Grayscale, &[255; 70_000]);
        assert_eq!(full(&wide), None);

        let gif = encode_gif(
            (u16::MAX, u16::MAX),
            gif::Frame::from_palette_pixels(1, 1, vec![0], vec![0, 0, 0], None),
        );
        assert_eq!(full(&gif), None);

        // The largest frame there is, in a picture of a single pixel.
        let mut webp = b"RIFF\x40\0\0\0WEBPVP8X\x0A\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec();
        webp.extend(b"VP8 \x0A\0\0\0\x10\0\0\x9D\x01\x2A\xFF\x3F\xFF\x3F");
        assert_eq!(webp_frame_size(&webp), (16383, 16383));
        assert_eq!(full(&webp), None);
    }

    #[test]
    fn webp_frames_cannot_hide_their_size() {
        fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let length = data.len() as u32;
            [name, &length.to_le_bytes()[..], data].concat()
        }
        let frame = |[a, b]: [u8; 2]| [0x10, 0, 0, 0x9D, 0x01, 0x2A, a, b, a, b];
        let (small, large) = (frame([1, 0]), frame([0xFF, 0x3F]));
        let in_animation =
            |chunks: &[Vec<u8>]| chunk(b"ANMF", &[&[0; 16], &*chunks.concat()].concat());
        let color = |frame| chunk(b"VP8 ", frame);
        let alpha = chunk(b"ALPH", &[0; 4]);

        // The decoder takes the first frame of an animation, and the one outside
        // of it otherwise.
        for is_animated in [0, 2] {
            let header = [is_animated, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            for chunks in [
                [color(&small), in_animation(&[color(&large)])],
                [in_animation(&[color(&small)]), color(&large)],
                [color(&small), in_animation(&[alpha.clone(), color(&large)])],
                // After transparency, any name will do.
                [
                    color(&small),
                    in_animation(&[alpha.clone(), chunk(b"XXXX", &large)]),
                ],
            ] {
                let mut file = b"RIFF\xFF\0\0\0WEBP".to_vec();
                file.extend(chunk(b"VP8X", &header));
                file.extend(chunk(b"ANIM", &[0; 6]));
                file.extend(chunks.concat());
                assert_eq!(webp_frame_size(&file), (16383, 16383));
                assert_eq!(full(&file), None);
            }
        }
        assert_eq!(webp_frame_size(LOSSY), (102, 70));
        assert_eq!(webp_frame_size(LOSSLESS), (0, 0));
    }

    #[test]
    fn files_without_any_rows_are_broken() {
        let mut png = encode_png((20, 20), png::ColorType::Rgb, &[200; 1200]);
        // Only 4 bytes of the pixels are there.
        assert_eq!(full(&png[..45]), None);
        png[28] = 1; // Interlaced.
        let crc = png_crc(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(full(&png[..45]), None);

        let header = 314;
        assert_eq!(full(&PHOTO[..header]), None);
        assert_eq!(full(&PHOTO[..800]), None);
        assert!(full(&PHOTO[..1100]).is_some());
        // Also in a size that leaves out detail while decoding.
        assert_eq!(decode(&PHOTO[..header], |_| (10.0, 7.0)), None);
        assert!(decode(PHOTO, |_| (10.0, 7.0)).is_some());
    }

    fn png_crc(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
            })
        })
    }

    #[test]
    fn broken_files_do_no_harm() {
        let png = encode_png((20, 20), png::ColorType::Rgb, &[200; 1200]);
        let gif = encode_gif((9, 9), gif::Frame::from_indexed_pixels(9, 9, [1; 81], None));
        for file in [
            PHOTO,
            PROGRESSIVE,
            LOSSLESS,
            LOSSY,
            TRANSPARENT,
            ANIMATED,
            &png,
            &gif,
        ] {
            // Cut off anywhere.
            for length in (0..file.len()).step_by(file.len() / 40 + 1) {
                full(&file[..length]);
            }
            // With any part replaced.
            for position in (0..file.len()).step_by(file.len() / 100 + 1) {
                let mut file = file.to_vec();
                for value in [0, 0x55, 0xFF] {
                    file[position] = value;
                    decode(&file, |_| (30.0, 20.0));
                }
            }
        }
        assert_eq!(full(b""), None);
        assert_eq!(full(b"<svg/>"), None);
    }

    #[test]
    fn files_that_were_cut_off_show_what_is_there() {
        let whole = full(PHOTO).unwrap().bitmap;
        let part = full(&PHOTO[..PHOTO.len() / 2]).unwrap().bitmap;
        let row = whole.width as usize;
        assert_eq!(part.pixels[..10 * row], whole.pixels[..10 * row]);
        // Also in a size that usually leaves out detail while decoding.
        let small = |_| (50.0, 30.0);
        assert!(decode(&PHOTO[..PHOTO.len() / 2], small).is_some());
    }
}
