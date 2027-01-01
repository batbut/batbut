//! A page from its address to what layout needs.
//!
//! This does not know about windows, so that it can be used for anything that
//! shows pages.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use html5ever::{LocalName, local_name, ns};
use url::Url;

use crate::decode::{self, Decoded};
use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::fonts::Fonts;
use crate::html;
use crate::images::{self, Image, Images, Sizing};
use crate::layout::{Content, ImageBox, Layout};
use crate::loader::{Event, Job, Loader};
use crate::net::{Error, Origin, Response};
use crate::style::{self, Styles};
use crate::text;

/// Pages have a handful of stylesheets. This is for those that try to keep us busy.
const MAX_STYLESHEETS: usize = 64;
/// For the text of all of them together, in bytes.
const MAX_STYLESHEET_TEXT: usize = 8 << 20;
/// How long to wait for all of them together. Enough for a slow connection.
const MAX_STYLESHEET_TIME: Duration = Duration::from_secs(20);
/// For all images in memory together. A 4K screen has half as many.
const MAX_IMAGE_PIXELS: u64 = 16_000_000;
/// How far outside the window images are loaded and kept, in window heights.
const LOAD_DISTANCE: f32 = 1.0;
const KEEP_DISTANCE: f32 = 2.0;
/// Plain text is split into nodes of this size, or up to twice that to end with
/// a line, because layout stops between nodes.
const TEXT_PIECE: usize = 4096;

pub struct Page {
    loader: Loader,
    url: Url,
    /// Set once the document is there.
    origin: Option<Origin>,
    /// What addresses on the page are relative to.
    base: Url,
    dom: Dom,
    /// Set once all stylesheets are there.
    styles: Option<Styles>,
    images: Images,
    /// Stylesheets from other files, by the `<link>` they are for.
    sheets: HashMap<NodeId, String>,
    missing_sheets: usize,
    /// When to go on without those that are still missing.
    sheets_deadline: Instant,
    /// Images that are being loaded.
    pending: HashSet<NodeId>,
    /// How many pixels came in since [`Self::update_images`] last made room.
    new_pixels: u64,
    /// What each image was last loaded for. Without this, a server that sends
    /// another image each time could keep us loading.
    loaded_for: HashMap<NodeId, [Option<u32>; 6]>,
}

/// What an event changed.
#[derive(Debug, PartialEq)]
pub enum Change {
    Nothing,
    /// There is content now.
    Content,
    /// More is known about these images; see [`Layout::rewind`].
    Images(Vec<NodeId>),
}

impl Page {
    /// Starts loading a page. It is empty until the events from `loader` have
    /// gone through [`Self::handle`].
    pub fn open(url: Url, loader: Loader) -> Self {
        loader.load(Job::Document(url.clone()));
        Self {
            loader,
            base: url.clone(),
            url,
            origin: None,
            dom: Dom::default(),
            styles: None,
            images: Images::default(),
            sheets: HashMap::new(),
            missing_sheets: 0,
            sheets_deadline: Instant::now(),
            pending: HashSet::new(),
            new_pixels: 0,
            loaded_for: HashMap::new(),
        }
    }

    /// `None` as long as there is nothing to show.
    pub fn content(&self) -> Option<Content<'_>> {
        Some(Content {
            dom: &self.dom,
            styles: self.styles.as_ref()?,
            images: &self.images,
        })
    }

    /// Where the page is from and what it is called. The server comes first, so
    /// that a page cannot pretend to be from another one.
    pub fn title(&self) -> String {
        let scheme = self.url.scheme();
        let source = match self.url.host_str() {
            Some(host) if scheme == "https" => host.to_owned(),
            Some(host) => format!("{scheme}://{host}"),
            // Nothing that could also be the name of a server.
            None => {
                let path = self.url.to_file_path().unwrap_or_default();
                let name = path.file_name().unwrap_or_default();
                format!("{scheme}: {}", name.display())
            }
        };
        let title = match self.dom.title() {
            Some(title) => format!("{source} — {title}"),
            None => source,
        };
        // These can change the order that the rest is shown in.
        let is_visible = |c: &char| {
            !matches!(c, '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
                && !c.is_control()
        };
        title.chars().filter(is_visible).collect()
    }

    pub fn handle(&mut self, event: Event, fonts: &Fonts) -> Change {
        match event {
            Event::Document(result) => {
                self.set_document(result);
                self.load_stylesheets();
                self.finish_styles(fonts)
            }
            // The page is already shown without it.
            Event::Stylesheet(..) if self.styles.is_some() => Change::Nothing,
            Event::Stylesheet(node, css) => {
                let total: usize = self.sheets.values().map(String::len).sum();
                let css = css.filter(|css| total + css.len() <= MAX_STYLESHEET_TEXT);
                self.sheets.extend(css.map(|css| (node, css)));
                self.missing_sheets = self.missing_sheets.saturating_sub(1);
                self.finish_styles(fonts)
            }
            Event::Image(nodes, decoded, _) => {
                let decoded = decoded.map(|Decoded { size, bitmap }| {
                    self.new_pixels += bitmap.pixels.len() as u64;
                    // Nothing makes room while the window is minimized. What does
                    // not fit is loaded again when it is needed.
                    let fits = self.new_pixels <= MAX_IMAGE_PIXELS;
                    (size, fits.then(|| Arc::new(bitmap)))
                });
                for &node in &nodes {
                    self.pending.remove(&node);
                    let image = match &decoded {
                        Some((size, bitmap)) => Image::Loaded {
                            size: *size,
                            bitmap: bitmap.clone(),
                        },
                        None => Image::Failed,
                    };
                    self.images.insert(node, image);
                }
                Change::Images(nodes)
            }
        }
    }

    fn set_document(&mut self, result: Result<Response, Error>) {
        self.dom = match result {
            Ok(response) => {
                self.url = response.url.clone();
                self.origin = Some(Origin {
                    url: response.url.clone(),
                    is_local: response.is_local,
                });
                parse(&response).unwrap_or_else(|reason| error_page(&self.url, &reason))
            }
            Err(error) => error_page(&self.url, &error.to_string()),
        };
        let base = self.dom.page_nodes().find_map(|node| {
            let NodeData::Element(element) = &self.dom.node(node).data else {
                return None;
            };
            let is_base = element.name.ns == ns!(html) && element.name.local == local_name!("base");
            element.attribute(&local_name!("href")).filter(|_| is_base)
        });
        let base = base.and_then(|address| self.url.join(address).ok());
        self.base = base.unwrap_or_else(|| self.url.clone());
    }

    fn load_stylesheets(&mut self) {
        let Some(origin) = &self.origin else { return };
        self.sheets_deadline = Instant::now() + MAX_STYLESHEET_TIME;
        for node in self.dom.page_nodes() {
            if let NodeData::Element(element) = &self.dom.node(node).data
                && let Some(address) = stylesheet(element)
                && let Ok(url) = self.base.join(address)
                && self.missing_sheets < MAX_STYLESHEETS
            {
                self.missing_sheets += 1;
                self.loader.load(Job::Stylesheet {
                    node,
                    url,
                    page: origin.clone(),
                });
            }
        }
    }

    /// Waits for all stylesheets, because showing the page without them first
    /// would mean doing everything twice. But not forever: the first one that
    /// arrives or fails after the deadline is the last one.
    fn finish_styles(&mut self, fonts: &Fonts) -> Change {
        if self.missing_sheets > 0 && Instant::now() < self.sheets_deadline {
            return Change::Nothing;
        }
        self.missing_sheets = 0;
        self.loader.drop_stylesheets();
        // The text is not needed anymore after this.
        let sheets = std::mem::take(&mut self.sheets);
        self.styles = Some(Styles::new(&self.dom, &sheets, fonts));
        Change::Content
    }

    /// Loads the images in and near the part of `layout` that is visible, and
    /// forgets what those far away look like.
    pub fn update_images(&mut self, layout: &Layout, top: f32, height: f32) {
        let distance = |image: &ImageBox| {
            let above = top - (image.top + image.height);
            let below = image.top - (top + height);
            above.max(below).max(0.0) / height
        };
        // What is visible comes first, in case there is too much.
        let mut images: Vec<(f32, &ImageBox)> = layout
            .images
            .iter()
            .map(|image| (distance(image), image))
            .filter(|(distance, _)| *distance <= KEEP_DISTANCE)
            .collect();
        images.sort_by(|(a, _), (b, _)| a.total_cmp(b));

        self.new_pixels = 0;
        let mut budget = MAX_IMAGE_PIXELS;
        let mut kept = HashSet::new();
        let mut missing = Vec::new();
        for (distance, image) in images {
            let size = self.images.size(image.node).unwrap_or((u32::MAX, u32::MAX));
            let (width, height) = decode::target(size, (image.width, image.height));
            let pixels = u64::from(width) * u64::from(height);
            if pixels > budget {
                continue;
            }
            budget -= pixels;
            kept.insert(image.node);
            if distance <= LOAD_DISTANCE && self.is_missing(image) {
                missing.push(image);
            }
        }

        for image in &layout.images {
            if !kept.contains(&image.node) {
                self.images.forget_bitmap(image.node);
            }
        }
        for node in self.loader.drop_images(|node| kept.contains(node)) {
            self.pending.remove(&node);
        }
        self.load_images(missing);
    }

    /// Releases all bitmaps. [`Self::update_images`] gets them back.
    pub fn forget_images(&mut self) {
        self.images.forget_bitmaps();
    }

    /// Whether `image` is not there, or was made for a smaller size.
    fn is_missing(&self, image: &ImageBox) -> bool {
        match self.images.get(image.node) {
            None => true,
            Some(Image::Failed) => false,
            Some(Image::Loaded { bitmap: None, .. }) => true,
            Some(Image::Loaded {
                size,
                bitmap: Some(bitmap),
            }) => {
                let (width, height) = decode::target(*size, (image.width, image.height));
                // A few pixels do not matter.
                let is_smaller =
                    bitmap.width < width - width / 16 || bitmap.height < height - height / 16;
                is_smaller && self.loaded_for.get(&image.node) != Some(&image.sizing.bits())
            }
        }
    }

    fn load_images(&mut self, images: Vec<&ImageBox>) {
        // The same icon may be in hundreds of places.
        let mut places: HashMap<_, usize> = HashMap::new();
        let mut jobs: Vec<(Url, Sizing, Vec<NodeId>)> = Vec::new();
        for image in images {
            if !self.pending.insert(image.node) {
                continue;
            }
            self.loaded_for.insert(image.node, image.sizing.bits());
            let address = images::source(&self.dom, image.node).unwrap_or_default();
            let Ok(url) = self.base.join(address) else {
                self.loader
                    .deliver(Event::Image(vec![image.node], None, None));
                continue;
            };
            let key = (url.clone(), image.sizing.bits());
            let place = *places.entry(key).or_insert(jobs.len());
            match jobs.get_mut(place) {
                Some((_, _, nodes)) => nodes.push(image.node),
                None => jobs.push((url, image.sizing, vec![image.node])),
            }
        }

        let Some(origin) = &self.origin else { return };
        for (url, sizing, nodes) in jobs {
            self.loader.load(Job::Image {
                again: nodes.iter().any(|&node| self.images.get(node).is_some()),
                nodes,
                url,
                page: origin.clone(),
                sizing,
            });
        }
    }
}

/// Turns any kind of file into a document, or says why that is not possible.
fn parse(response: &Response) -> Result<Dom, String> {
    let kind = &*response.content_type;
    let is_data = ["json", "xml", "javascript"]
        .iter()
        .any(|name| kind.starts_with("application/") && kind.ends_with(name));
    match kind {
        "text/html" | "application/xhtml+xml" => Ok(parse_html(&text::decode_html(response))),
        _ if kind.starts_with("image/") => Ok(image_page(&response.url)),
        _ if kind.starts_with("text/") || is_data => Ok(text_page(response)),
        "" => Ok(guess(response)),
        _ => Err(format!("batbut cannot show files of type {kind}")),
    }
}

/// For files that come without a type.
fn guess(response: &Response) -> Dom {
    if decode::is_image(&response.body) {
        image_page(&response.url)
    } else if response.body.trim_ascii_start().starts_with(b"<") {
        parse_html(&text::decode_html(response))
    } else {
        text_page(response)
    }
}

fn parse_html(html: &[u8]) -> Dom {
    html::parse(html).expect("reading from memory cannot fail")
}

fn image_page(url: &Url) -> Dom {
    let url = escape(url.as_str());
    let style = "display: block; max-width: 100%; margin: auto";
    let html = format!("<title>{url}</title><img src=\"{url}\" alt=\"{url}\" style='{style}'>");
    parse_html(html.as_bytes())
}

fn text_page(response: &Response) -> Dom {
    let url = escape(response.url.as_str());
    let html = format!("<title>{url}</title><pre style='white-space: pre-wrap'>");
    let mut dom = parse_html(html.as_bytes());
    let mut pre = Dom::DOCUMENT;
    while let Some(child) = dom.node(pre).last_child {
        pre = child;
    }

    let text = text::decode_plain(response);
    let mut rest = &*String::from_utf8_lossy(&text);
    while !rest.is_empty() {
        let start = rest.floor_char_boundary(TEXT_PIECE);
        let most = rest.floor_char_boundary(2 * TEXT_PIECE);
        let end = rest[start..most]
            .find('\n')
            .map_or(most, |end| start + end + 1);
        let piece = dom.create(NodeData::Text(rest[..end].into()));
        dom.append(pre, piece);
        rest = &rest[end..];
    }
    dom
}

fn error_page(url: &Url, reason: &str) -> Dom {
    let (url, reason) = (escape(url.as_str()), escape(reason));
    let html = format!(
        "<body style='max-width: 40em; margin: 3em auto; font-family: sans-serif'>\
         <h1>This page cannot be shown</h1><p>{url}<p>{reason}."
    );
    parse_html(html.as_bytes())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

/// The address of the stylesheet that `element` links to, if it is used.
fn stylesheet(element: &Element) -> Option<&str> {
    let is_link = element.name.ns == ns!(html) && element.name.local == local_name!("link");
    let rel = element.attribute(&local_name!("rel"))?;
    let has = |wanted| {
        rel.split_ascii_whitespace()
            .any(|word| word.eq_ignore_ascii_case(wanted))
    };
    let disabled = element.attribute(&LocalName::from("disabled")).is_some();
    let is_used = is_link
        && has("stylesheet")
        && !has("alternate")
        && !disabled
        && style::applies_to_screen(element);
    element
        .attribute(&local_name!("href"))
        .filter(|href| is_used && !href.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::Display;
    use crate::images::Bitmap;
    use crate::net::Client;
    use cosmic_text::fontdb;

    fn page(html: &str) -> (Page, Fonts) {
        let url = Url::parse("data:text/html,").unwrap();
        let loader = Loader::new(Client::new("test", None), |_| {});
        let mut page = Page::open(url, loader);
        page.dom = parse_html(html.as_bytes());
        (page, Fonts::new("en-US".into(), fontdb::Database::new()))
    }

    #[test]
    fn stylesheets_share_one_limit() {
        let (mut page, fonts) = page("");
        // One more than arrive, so that they are all kept.
        page.missing_sheets = 6;
        page.sheets_deadline = Instant::now() + MAX_STYLESHEET_TIME;
        for _ in 0..5 {
            let node = page.dom.create(NodeData::Comment);
            let css = Some(" ".repeat(4 << 20));
            page.handle(Event::Stylesheet(node, css), &fonts);
        }
        let total: usize = page.sheets.values().map(String::len).sum();
        assert_eq!(total, MAX_STYLESHEET_TEXT);
    }

    #[test]
    fn images_do_not_pile_up_while_nothing_is_drawn() {
        let (mut page, fonts) = page("");
        page.finish_styles(&fonts);
        let load = |page: &mut Page| {
            let node = page.dom.create(NodeData::Comment);
            let bitmap = Bitmap {
                width: 3000,
                height: 2000,
                pixels: vec![0; 6_000_000].into(),
                opaque: true,
            };
            let size = (3000, 2000);
            let image = Event::Image(vec![node], Some(Decoded { size, bitmap }), None);
            page.handle(image, &fonts);
            assert_eq!(page.images.size(node), Some(size));
            let image = page.images.get(node);
            matches!(image, Some(Image::Loaded { bitmap, .. }) if bitmap.is_some())
        };
        // As in a window that is minimized.
        let kept = [(); 4].map(|()| load(&mut page));
        assert_eq!(kept, [true, true, false, false]);
        // Drawing makes room again.
        let layout = Layout::new(page.content().unwrap(), 800, 1.0);
        page.update_images(&layout, 0.0, 600.0);
        assert!(load(&mut page));
    }

    #[test]
    fn late_stylesheets_do_not_hold_up_the_page() {
        let (mut page, fonts) = page("<link><link><link><p>x");
        let links: Vec<NodeId> = page
            .dom
            .page_nodes()
            .filter(|&node| {
                matches!(&page.dom.node(node).data, NodeData::Element(element)
                    if element.name.local == local_name!("link"))
            })
            .collect();
        let sheet = |index: usize, css: &str| Event::Stylesheet(links[index], Some(css.into()));
        let display = |page: &Page| {
            let paragraph = page.dom.page_nodes().last().unwrap();
            let paragraph = page.dom.node(paragraph).parent.unwrap();
            page.styles.as_ref().unwrap().get(paragraph).display
        };

        page.missing_sheets = 3;
        page.sheets_deadline = Instant::now() + MAX_STYLESHEET_TIME;
        let css = "p { display: inline }";
        assert_eq!(page.handle(sheet(0, css), &fonts), Change::Nothing);
        assert!(page.content().is_none());
        page.sheets_deadline = Instant::now();
        assert_eq!(page.handle(sheet(1, ""), &fonts), Change::Content);
        assert_eq!(display(&page), Display::Inline);
        // The last one is too late to change anything.
        let css = "p { display: list-item }";
        assert_eq!(page.handle(sheet(2, css), &fonts), Change::Nothing);
        assert_eq!(display(&page), Display::Inline);
    }
}
