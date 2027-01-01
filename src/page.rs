//! A page from its address to what layout needs.
//!
//! This does not know about windows, so that it can be used for anything that
//! shows pages.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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
/// For all images in memory together. A 4K screen has half as many.
const MAX_IMAGE_PIXELS: u64 = 16_000_000;
/// How far outside the window images are loaded and kept, in window heights.
const LOAD_DISTANCE: f32 = 1.0;
const KEEP_DISTANCE: f32 = 2.0;
/// Plain text is split into nodes of about this size, because layout stops
/// between nodes.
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
    /// Images that are being loaded.
    pending: HashSet<NodeId>,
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
            pending: HashSet::new(),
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
        let server = match self.url.host_str() {
            Some(host) if self.url.scheme() == "https" => host.to_owned(),
            Some(host) => format!("{}://{host}", self.url.scheme()),
            None => String::new(),
        };
        // These can change the order that the rest is shown in.
        let is_visible = |c: &char| {
            !matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
                && !c.is_control()
        };
        let title = self.dom.title();
        match title.map(|title| title.chars().filter(is_visible).collect::<String>()) {
            Some(title) if server.is_empty() => title,
            Some(title) => format!("{server} — {title}"),
            None if server.is_empty() => "batbut".into(),
            None => server,
        }
    }

    pub fn handle(&mut self, event: Event, fonts: &Fonts) -> Change {
        match event {
            Event::Document(result) => {
                self.set_document(result);
                self.load_stylesheets();
                self.finish_styles(fonts)
            }
            Event::Stylesheet(node, css) => {
                self.sheets.extend(css.map(|css| (node, css)));
                self.missing_sheets = self.missing_sheets.saturating_sub(1);
                self.finish_styles(fonts)
            }
            Event::Image(nodes, decoded) => {
                let decoded = decoded.map(|Decoded { size, bitmap }| (size, Arc::new(bitmap)));
                for &node in &nodes {
                    self.pending.remove(&node);
                    let image = match &decoded {
                        Some((size, bitmap)) => Image::Loaded {
                            size: *size,
                            bitmap: Some(bitmap.clone()),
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
        let base = find(&self.dom, |element| {
            element.name.local == local_name!("base")
        })
        .and_then(|element| self.url.join(element.attribute(&local_name!("href"))?).ok());
        self.base = base.unwrap_or_else(|| self.url.clone());
    }

    fn load_stylesheets(&mut self) {
        let Some(origin) = &self.origin else { return };
        let mut next = Some(Dom::DOCUMENT);
        while let Some(node) = next {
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
            next = self.dom.next(node, true);
        }
    }

    /// Waits for all stylesheets, because showing the page without them first
    /// would mean doing everything twice.
    fn finish_styles(&mut self, fonts: &Fonts) -> Change {
        if self.missing_sheets > 0 {
            return Change::Nothing;
        }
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
                self.loader.deliver(Event::Image(vec![image.node], None));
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
        let end = rest[start..]
            .find('\n')
            .map_or(rest.len(), |end| start + end + 1);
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

/// The first element that fits.
fn find(dom: &Dom, fits: impl Fn(&Element) -> bool) -> Option<&Element> {
    let mut next = Some(Dom::DOCUMENT);
    while let Some(node) = next {
        if let NodeData::Element(element) = &dom.node(node).data
            && fits(element)
        {
            return Some(element);
        }
        next = dom.next(node, true);
    }
    None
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
