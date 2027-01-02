//! Makes a picture of a page without a window.
//!
//! It is painted in bands and written row by row, so that even a picture of a whole page
//! never takes more memory than a small one before it is packed.

use std::collections::HashSet;
use std::io::Write;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use cosmic_text::SwashCache;

use crate::dom::NodeId;
use crate::fonts::Fonts;
use crate::images::{Image, Images};
use crate::layout::{Content, ImageBox, Layout};
use crate::loader::Event;
use crate::page::{Change, Page};
use crate::paint;

/// The highest and widest pictures, in pixels. Few programs can use larger ones.
pub const MAX_HEIGHT: u32 = 10_000;
pub const MAX_WIDTH: u32 = 4096;
/// How long to wait for all images together. Those that are still missing are left out.
const MAX_TIME: Duration = Duration::from_secs(20);
/// Images often arrive together, and each can mean that the page has to be laid out
/// again. So this waits until none came for a moment, but not for long.
const QUIET_TIME: Duration = Duration::from_millis(30);
const MAX_GATHERING: Duration = Duration::from_millis(500);
/// How many rows are painted at a time.
const BAND: u32 = 1000;
/// How much is packed at a time, in bytes.
const CHUNK: usize = 64 << 10;

/// What part of a page to draw.
#[derive(Clone, Copy, Debug)]
pub struct View {
    pub width: u32,
    pub height: u32,
    /// From the top, in pixels.
    pub scroll: u32,
    /// Everything from top to bottom, up to [`MAX_HEIGHT`], instead of `height` from
    /// `scroll`.
    pub is_full: bool,
}

/// A picture of a page.
#[derive(Debug)]
pub struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Where it really starts: the end of the page can come first.
    pub scroll: u32,
    /// Of the whole page. If the picture does not reach its end, this is an estimate.
    pub page_height: u32,
    /// Images that did not arrive in time or failed.
    pub lost_images: usize,
}

/// Draws `page`, which has content, after loading the images that can be seen. Images
/// above them are loaded as well if the page does not say how large they are, because
/// `scroll` would mean another place each time without that.
pub fn shoot(
    page: &mut Page,
    events: &Receiver<Event>,
    fonts: &mut Fonts,
    view: &View,
) -> Result<Shot, String> {
    draw(page, events, fonts, view, None, MAX_TIME)
}

/// Like [`shoot`], but starts at `node` instead of at `scroll`, wherever that is once the
/// images above it are there.
pub fn shoot_at(
    page: &mut Page,
    events: &Receiver<Event>,
    fonts: &mut Fonts,
    view: &View,
    node: NodeId,
) -> Result<Shot, String> {
    draw(page, events, fonts, view, Some(node), MAX_TIME)
}

/// How far from the top `node` is, as far as that is known without the images that were
/// not loaded yet. For one that cannot be seen, that is where it would be. `None` if it is
/// not on the page.
pub fn top_of(page: &Page, fonts: &mut Fonts, node: NodeId, width: u32) -> Option<u32> {
    let content = page.content()?;
    let mut layout = Layout::new(content, width.clamp(1, MAX_WIDTH), 1.0);
    let top = layout.top_of(content, fonts, node)?;
    Some(top as u32)
}

fn draw(
    page: &mut Page,
    events: &Receiver<Event>,
    fonts: &mut Fonts,
    view: &View,
    node: Option<NodeId>,
    max_time: Duration,
) -> Result<Shot, String> {
    let deadline = Instant::now() + max_time;
    let width = view.width.clamp(1, MAX_WIDTH);
    let content = page.content().ok_or("the page is not loaded")?;
    let mut layout = Layout::new(content, width, 1.0);
    // Images that were in the picture at some point. Broken ones are text afterwards.
    let mut seen = HashSet::new();
    let (scroll, height) = loop {
        let content = page.content().expect("it does not go away");
        let (scroll, height) = if view.is_full {
            layout.extend_to(content, fonts, MAX_HEIGHT as f32);
            (0, (layout.height.ceil() as u32).clamp(1, MAX_HEIGHT))
        } else {
            let height = view.height.clamp(1, MAX_HEIGHT);
            let top = match node {
                Some(node) => {
                    // From the start, because images move it. Until they are there, many
                    // things are in the same place, so that says nothing about the next.
                    layout = Layout::new(content, width, 1.0);
                    let top = layout.top_of(content, fonts, node);
                    top.ok_or("this is not on the page")?
                }
                None => view.scroll as f32,
            };
            layout.extend_to(content, fonts, top + height as f32);
            let most = (layout.height.ceil() as u32).saturating_sub(height);
            ((top as u32).min(most), height)
        };
        let (top, bottom) = (scroll as f32, scroll as f32 + height as f32);
        let visible = layout
            .images
            .iter()
            .filter(|image| is_visible(image, top, bottom));
        seen.extend(visible.map(|image| image.node));
        let is_waiting = page.load_for_picture(&layout, top, height as f32);
        let arrived = is_waiting.then(|| gather(page, events, fonts, deadline));
        let Some(arrived) = arrived.flatten() else {
            break (scroll, height);
        };
        layout.rewind(&arrived);
    };

    let content = page.content().expect("it does not go away");
    let png = encode(content, &layout, fonts, (width, height), scroll)
        .map_err(|error| format!("the picture cannot be written: {error}"))?;
    Ok(Shot {
        png,
        width,
        height,
        scroll,
        page_height: layout.estimated_height(content.dom).ceil() as u32,
        lost_images: lost_images(content.images, &layout, &seen, scroll, height),
    })
}

/// Waits for images, and returns where they belong. `None` if there is no time left.
fn gather(
    page: &mut Page,
    events: &Receiver<Event>,
    fonts: &Fonts,
    deadline: Instant,
) -> Option<HashSet<NodeId>> {
    let mut arrived = HashSet::new();
    let mut until = deadline;
    while page.is_loading_images() {
        let mut left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break; // Even if more is there: a page could go on like that.
        }
        if !arrived.is_empty() {
            left = left.min(QUIET_TIME);
        }
        match events.recv_timeout(left) {
            Ok(event) => {
                if let Change::Images(nodes) = page.handle(event, fonts) {
                    if arrived.is_empty() {
                        until = deadline.min(Instant::now() + MAX_GATHERING);
                    }
                    arrived.extend(nodes);
                }
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
        }
    }
    (!arrived.is_empty()).then_some(arrived)
}

fn is_visible(image: &ImageBox, top: f32, bottom: f32) -> bool {
    image.top < bottom && image.top + image.height.max(1.0) > top
}

/// How many images are missing in the picture. Of those that became text it is not known
/// whether that is still in it.
fn lost_images(
    images: &Images,
    layout: &Layout,
    seen: &HashSet<NodeId>,
    scroll: u32,
    height: u32,
) -> usize {
    let (top, bottom) = (scroll as f32, scroll as f32 + height as f32);
    let is_there = |node| {
        matches!(
            images.get(node),
            Some(Image::Loaded {
                bitmap: Some(_),
                ..
            })
        )
    };
    let visible = layout
        .images
        .iter()
        .filter(|image| is_visible(image, top, bottom))
        .map(|image| image.node);
    let mut lost: HashSet<NodeId> = visible.filter(|&node| !is_there(node)).collect();
    let has_failed = |node: &&NodeId| matches!(images.get(**node), Some(Image::Failed));
    lost.extend(seen.iter().filter(has_failed));
    lost.len()
}

/// Paints the part of `layout` below `scroll`, and packs it as a PNG.
fn encode(
    content: Content,
    layout: &Layout,
    fonts: &mut Fonts,
    (width, height): (u32, u32),
    scroll: u32,
) -> Result<Vec<u8>, png::EncodingError> {
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    // Text on a plain background. Filters make that larger, and the usual level takes
    // longer without making it smaller.
    encoder.set_filter(png::Filter::NoFilter);
    encoder.set_deflate_compression(png::DeflateCompression::Level(3));
    let mut writer = encoder.write_header()?;
    let mut rows = writer.stream_writer_with_size(CHUNK)?;

    let mut glyph_images = SwashCache::new();
    let mut pixels = vec![0; (width * height.min(BAND)) as usize];
    let mut row = Vec::with_capacity(3 * width as usize);
    for top in (0..height).step_by(BAND as usize) {
        pixels.truncate((width * (height - top).min(BAND)) as usize);
        paint::paint(
            layout,
            content.images,
            fonts,
            &mut glyph_images,
            &mut pixels,
            width,
            scroll.saturating_add(top),
        );
        for pixels in pixels.chunks_exact(width as usize) {
            row.clear();
            row.extend(pixels.iter().flat_map(|pixel| {
                let [_, red, green, blue] = pixel.to_be_bytes();
                [red, green, blue]
            }));
            rows.write_all(&row)?;
        }
    }
    rows.finish()?;
    writer.finish()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::channel;
    use std::thread;

    use cosmic_text::fontdb;
    use url::Url;

    use super::*;
    use crate::loader::Loader;
    use crate::net::Client;

    /// Serves a page, and images that start but never end.
    fn endless(page: &'static str) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/", listener.local_addr().unwrap());
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut request = [0; 4096];
                    let length = stream.read(&mut request).unwrap_or(0);
                    if request[..length].starts_with(b"GET / ") {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n";
                        let _ = write!(stream, "{head}Connection: close\r\n\r\n{page}");
                        return;
                    }
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n\r\n");
                    while stream.write_all(b"x").is_ok() {
                        thread::sleep(Duration::from_millis(50));
                    }
                });
            }
        });
        Url::parse(&address).unwrap()
    }

    #[test]
    fn endless_images_are_left_out_after_a_while() {
        let url = endless("<img src=a width=9 height=9><p>text<p><img src=b>");
        let (sender, events) = channel();
        let deliver = move |event| drop(sender.send(event));
        let mut page = Page::open(url, Loader::new(Client::new("test", None), deliver));
        let mut db = fontdb::Database::new();
        db.load_font_data(include_bytes!("../tests/fonts/Ahem.ttf").to_vec());
        db.set_serif_family("Ahem");
        let mut fonts = Fonts::new("en-US".into(), db);
        while page.content().is_none() {
            let event = events.recv_timeout(Duration::from_secs(20)).unwrap();
            page.handle(event, &fonts);
        }

        let view = View {
            width: 100,
            height: 100,
            scroll: 0,
            is_full: false,
        };
        let start = Instant::now();
        let max_time = Duration::from_millis(300);
        let shot = draw(&mut page, &events, &mut fonts, &view, None, max_time).unwrap();
        assert_eq!((shot.width, shot.height, shot.lost_images), (100, 100, 2));
        let time = start.elapsed();
        assert!(
            time >= max_time && time < Duration::from_secs(10),
            "{time:?}"
        );
    }
}
