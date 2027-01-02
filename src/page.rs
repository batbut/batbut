//! A page from its address to what layout needs.
//!
//! This does not know about windows, so that it can be used for anything that
//! shows pages.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use encoding_rs::{Encoding, UTF_8};
use html5ever::{LocalName, local_name, ns};
use url::Url;

use crate::decode::{self, Decoded};
use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::fonts::Fonts;
use crate::forms::{self, Control, Edit, Sent};
use crate::html;
use crate::images::{self, Image, Images, Sizing};
use crate::layout::{Content, ImageBox, Layout};
use crate::loader::{Event, Job, Loader};
use crate::net::{self, Ask, Error, Origin, Response};
use crate::read::{self, Marks, Reading};
use crate::style::{self, Styles};
use crate::text;

/// Most pages have a handful of stylesheets, and some have a hundred. This is for those
/// that try to keep us busy.
const MAX_STYLESHEETS: usize = 256;
/// For the text of all of them together, in bytes.
const MAX_STYLESHEET_TEXT: usize = 8 << 20;
/// How long to wait for all of them together. Enough for a slow connection.
const MAX_STYLESHEET_TIME: Duration = Duration::from_secs(20);
/// For all images in memory together. A 4K screen has half as many.
const MAX_IMAGE_PIXELS: u64 = 16_000_000;
/// A page that leads to another one within this many seconds is not there to be read.
const MAX_REFRESH_DELAY: f32 = 5.0;
/// Pages that only lead to another one are small. Each of them can take a while, and
/// several can follow each other.
const MAX_REFRESH_NODES: usize = 20_000;
/// How much of a file is looked at to find out whether it is text, in bytes.
const SNIFFED: usize = 1445;
/// Types of files are short. In bytes.
const MAX_TYPE: usize = 60;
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
    /// What the server said about it.
    status: Option<u16>,
    /// Why there is no document, or nothing that can be shown.
    failure: Option<String>,
    form: Form,
    /// What its forms are sent in.
    encoding: &'static Encoding,
    /// Whether it is what a server said to a form, so that asking again means sending
    /// the form again.
    is_answer: bool,
    /// See [`Response::is_kept`].
    is_kept: bool,
    /// Whether this is for reading rather than for looking at.
    for_reading: bool,
    /// What to change in the document once it is there.
    left: Left,
    /// See [`Self::fingerprint`].
    fingerprint: u64,
    /// What addresses on the page are relative to.
    base: Url,
    dom: Dom,
    /// Set once all stylesheets are there.
    styles: Option<Styles>,
    images: Images,
    /// Stylesheets from other files, by the `<link>` they are for.
    sheets: HashMap<NodeId, String>,
    missing_sheets: usize,
    /// How many did not arrive, or not in time.
    lost_sheets: usize,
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

/// How a page was left, to go on with it later.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Left {
    /// Whether it is from a server on this computer or its network. Others must not get
    /// there only because somebody comes back to them.
    pub is_local: bool,
    /// Without this one, it is another page, and the edits are not for it.
    pub fingerprint: u64,
    /// What was filled in, by number of the control.
    pub edits: Vec<(usize, Edit)>,
}

/// What kind of file the document was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Html,
    Text,
    Image,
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

/// What a page leads to without a click.
pub struct Refresh {
    pub url: Url,
    /// Whether nobody has time to read the page before that.
    pub is_immediate: bool,
    /// Whether that is only for browsers that do not run scripts.
    pub is_without_script: bool,
}

impl Page {
    /// Starts loading a page. It is empty until the events from `loader` have
    /// gone through [`Self::handle`].
    pub fn open(url: Url, loader: Loader) -> Self {
        Self::open_from(url, Ask::Get, None, loader)
    }

    /// Opens what another page leads to. That page cannot lead to where it could
    /// not get files from either.
    fn open_from(url: Url, ask: Ask, page: Option<Origin>, loader: Loader) -> Self {
        loader.load(Job::Document {
            url: url.clone(),
            ask,
            page,
        });
        Self {
            loader,
            base: url.clone(),
            url,
            origin: None,
            status: None,
            failure: None,
            form: Form::Html,
            encoding: UTF_8,
            is_answer: false,
            is_kept: true,
            for_reading: false,
            left: Left::default(),
            fingerprint: 0,
            dom: Dom::default(),
            styles: None,
            images: Images::default(),
            sheets: HashMap::new(),
            missing_sheets: 0,
            lost_sheets: 0,
            sheets_deadline: Instant::now(),
            pending: HashSet::new(),
            new_pixels: 0,
            loaded_for: HashMap::new(),
        }
    }

    /// Like [`Self::open`], but for [`Self::read`].
    pub fn open_for_reading(url: Url, loader: Loader) -> Self {
        Self {
            for_reading: true,
            ..Self::open(url, loader)
        }
    }

    /// Opens the page that this one leads to: see [`Self::refresh`], [`Self::link`]
    /// and [`Self::submit`].
    pub fn follow(&self, url: Url, ask: Ask, loader: Loader) -> Self {
        Self {
            for_reading: self.for_reading,
            ..Self::open_from(url, ask, self.origin.clone(), loader)
        }
    }

    /// Opens a page again as it was left, for reading.
    pub fn resume(url: Url, ask: Ask, left: Left, loader: Loader) -> Self {
        // Nobody else can change what the address of a file leads to.
        let page = (url.scheme() != "file").then(|| Origin {
            url: url.clone(),
            is_local: left.is_local,
        });
        Self {
            for_reading: true,
            left,
            ..Self::open_from(url, ask, page, loader)
        }
    }

    /// What a person could use on the page. The place in this list is the number that
    /// [`Self::resume`] goes by.
    pub fn controls(&self) -> Vec<NodeId> {
        forms::controls(&self.dom)
    }

    pub fn control(&self, node: NodeId) -> Option<Control> {
        forms::control(&self.dom, node)
    }

    /// Everything in the form that `node` belongs to.
    pub fn form_controls(&self, node: NodeId) -> Vec<NodeId> {
        forms::form_controls(&self.dom, node)
    }

    /// Changes what is in a form. What the page looks like is only known after
    /// [`Self::resume`].
    pub fn edit(&mut self, node: NodeId, edit: &Edit) -> Result<(), String> {
        forms::edit(&mut self.dom, node, edit)
    }

    /// Whether a checkbox or radio button is on.
    pub fn is_on(&self, node: NodeId) -> bool {
        matches!(&self.dom.node(node).data, NodeData::Element(element)
            if element.attribute(&local_name!("checked")).is_some())
    }

    /// The number of the option that `wanted` means, out of those that can be seen.
    pub fn option(&self, select: NodeId, wanted: &str) -> Result<usize, String> {
        let visible = self.styles.as_ref();
        let visible = visible.map(|styles| read::visible_inside(&self.dom, styles, select));
        let is_visible = |node| visible.as_ref().is_none_or(|nodes| nodes.contains(&node));
        forms::option(&self.dom, select, wanted, is_visible)
    }

    /// Whether several options of a list can be chosen, and this is one of them.
    pub fn is_one_of_many(&self, select: NodeId, place: usize) -> bool {
        forms::is_one_of_many(&self.dom, select, place)
    }

    /// What is printed for an option.
    pub fn option_name(&self, select: NodeId, place: usize) -> String {
        forms::option_name(&self.dom, select, place)
    }

    /// What a button sends, or a field in which somebody presses Enter.
    pub fn submit(&self, node: NodeId) -> Result<Sent, String> {
        let is_unseen = |node| {
            let styles = self.styles.as_ref();
            styles.is_some_and(|styles| styles.is_hidden_by_itself(node))
        };
        let Self { dom, url, base, .. } = self;
        forms::submit(dom, node, url, base, self.encoding, &is_unseen)
    }

    /// Where a link leads.
    pub fn link(&self, node: NodeId) -> Result<Url, String> {
        let NodeData::Element(element) = &self.dom.node(node).data else {
            return Err("this is not a link".into());
        };
        let address = element.attribute(&local_name!("href")).unwrap_or_default();
        // This is also how the address was found that is printed for it.
        let url = text::join(&self.base, address, self.encoding);
        let url = url.map_err(|_| "this link leads to an address that makes no sense")?;
        let is_page = matches!(url.scheme(), "http" | "https")
            || (url.scheme() == "file" && self.url.scheme() == "file");
        match url.scheme() {
            _ if url.as_str().len() > read::MAX_ADDRESS => {
                Err("this link leads to an address that is too long".into())
            }
            _ if is_page => Ok(url),
            "javascript" => Err("this link needs JavaScript, which batbut does not run".into()),
            scheme => Err(format!(
                "this link is not for a page: it starts with {}:",
                text::visible(scheme)
            )),
        }
    }

    /// Whether the page is from a server on this computer or its network.
    pub fn is_local(&self) -> bool {
        self.origin.as_ref().is_some_and(|origin| origin.is_local)
    }

    /// Whether a tab can show it again, if it is an answer.
    pub fn is_kept(&self) -> bool {
        self.is_kept
    }

    /// Whether the page is the answer to a form that was sent.
    pub fn is_answer(&self) -> bool {
        self.is_answer
    }

    /// Whether the end is missing, because the page is too large or complicated.
    pub fn is_cut(&self) -> bool {
        self.dom.is_cut
    }

    /// Tells this document from others, but not what is typed into it.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Where the page leads without a click, if that is soon and another page. Only
    /// to addresses that look like one: others could be whole sentences, and end up
    /// in what batbut says.
    pub fn refresh(&self) -> Option<Refresh> {
        let (node, content) = self.dom.page_nodes().find_map(|node| {
            let NodeData::Element(element) = &self.dom.node(node).data else {
                return None;
            };
            let kind = element.attribute(&LocalName::from("http-equiv"))?;
            let is_refresh = element.name.local == local_name!("meta")
                && kind.trim().eq_ignore_ascii_case("refresh");
            let content = element.attribute(&local_name!("content"))?;
            is_refresh.then_some((node, content))
        })?;
        let (delay, address) = refresh_target(content)?;
        let mut url = text::join(&self.base, address, self.encoding).ok()?;
        url.set_fragment(None);
        // The same happens to all addresses that are opened. So what batbut says is
        // about the one that it tried.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        if self.url.scheme() == "https" && url.scheme() == "http" {
            let _ = url.set_scheme("https");
        }
        let is_page = matches!(url.scheme(), "http" | "https")
            || (url.scheme() == "file" && self.url.scheme() == "file");
        let is_short = url.as_str().len() <= read::MAX_ADDRESS;
        let parents = std::iter::successors(self.dom.node(node).parent, |&parent| {
            self.dom.node(parent).parent
        });
        let mut parents = parents.take(8).map(|parent| &self.dom.node(parent).data);
        let is_without_script = parents.any(|parent| {
            matches!(parent, NodeData::Element(parent)
                if parent.name.local == local_name!("noscript"))
        });
        let is_small = self.dom.len() <= MAX_REFRESH_NODES;
        let mut own = self.url.clone();
        own.set_fragment(None);
        (is_page && is_short && is_small && url != own).then_some(Refresh {
            url,
            is_immediate: delay < 1.0,
            is_without_script,
        })
    }

    /// How many stylesheets are not used because they could not be loaded.
    pub fn lost_stylesheets(&self) -> usize {
        self.lost_sheets
    }

    /// The page as text, with `marks` for what can be used. `None` as long as there is
    /// nothing to show.
    pub fn read(&self, marks: Option<&Marks>) -> Option<Reading> {
        Some(read::read(&read::Source {
            dom: &self.dom,
            styles: self.styles.as_ref()?,
            url: &self.url,
            base: &self.base,
            encoding: self.encoding,
            form: self.form,
            marks,
        }))
    }

    /// Where the document was found in the end.
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// What the server said about the document. `None` if that was nothing.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Why the page shows an error instead of a document.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn form(&self) -> Form {
        self.form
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
        text::visible(&title)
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
                self.lost_sheets += usize::from(css.is_none());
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
        let mut target = None;
        let parsed = match result {
            Ok(response) => {
                let fragment = response.url.fragment().or(self.url.fragment());
                let fragment = fragment.map(str::to_owned);
                target = fragment.as_deref().map(decoded);
                self.url = response.url.clone();
                self.url.set_fragment(fragment.as_deref());
                let is_web = matches!(self.url.scheme(), "http" | "https");
                self.status = is_web.then_some(response.status);
                if self.for_reading {
                    self.encoding = text::encoding(&response);
                }
                self.is_answer = response.is_answer;
                self.is_kept = response.is_kept;
                self.origin = Some(Origin {
                    url: response.url.clone(),
                    is_local: response.is_local,
                });
                self.fingerprint = net::fingerprint(&response.body);
                parse(&response)
            }
            Err(error) => Err(error.to_string()),
        };
        (self.form, self.dom) = parsed.unwrap_or_else(|reason| {
            let page = error_page(&self.url, &reason);
            self.failure = Some(reason);
            (Form::Html, page)
        });
        self.dom.target = target.filter(|target| !target.is_empty());
        if self.for_reading {
            self.dom.open_details();
        }
        let edits = std::mem::take(&mut self.left.edits);
        if !edits.is_empty() && self.fingerprint == self.left.fingerprint {
            let controls = self.controls();
            for (number, edit) in edits {
                if let Some(&node) = controls.get(number) {
                    let _ = forms::edit(&mut self.dom, node, &edit);
                }
            }
        }
        let base = self.dom.page_nodes().find_map(|node| {
            let NodeData::Element(element) = &self.dom.node(node).data else {
                return None;
            };
            let is_base = element.name.ns == ns!(html) && element.name.local == local_name!("base");
            element.attribute(&local_name!("href")).filter(|_| is_base)
        });
        let base = base.and_then(|address| self.url.join(address).ok());
        // It is part of every other address, so a long one would add up.
        let base = base.filter(|base| base.as_str().len() <= read::MAX_ADDRESS);
        self.base = base.unwrap_or_else(|| self.url.clone());
    }

    fn load_stylesheets(&mut self) {
        let Some(origin) = &self.origin else { return };
        self.sheets_deadline = Instant::now() + MAX_STYLESHEET_TIME;
        for node in self.dom.page_nodes() {
            if let NodeData::Element(element) = &self.dom.node(node).data
                && let Some(address) = stylesheet(element)
            {
                let is_wanted = self.missing_sheets < MAX_STYLESHEETS;
                let Some(Ok(url)) =
                    is_wanted.then(|| text::join(&self.base, address, self.encoding))
                else {
                    self.lost_sheets += 1;
                    continue;
                };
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
        self.lost_sheets += std::mem::take(&mut self.missing_sheets);
        self.loader.drop_stylesheets();
        // The text is not needed anymore after this.
        let sheets = std::mem::take(&mut self.sheets);
        self.styles = Some(Styles::new(&self.dom, &sheets, fonts));
        Change::Content
    }

    /// Goes on with what is there, because the rest takes too long.
    pub fn stop_waiting(&mut self, fonts: &Fonts) -> Change {
        if self.styles.is_some() {
            return Change::Nothing;
        }
        if self.origin.is_none() && self.failure.is_none() {
            self.set_document(Err(Error::too_slow()));
        }
        self.sheets_deadline = Instant::now();
        self.finish_styles(fonts)
    }

    /// Loads the images in and near the part of `layout` that is visible, and
    /// forgets what those far away look like.
    pub fn update_images(&mut self, layout: &Layout, top: f32, height: f32) {
        let images = layout
            .images
            .iter()
            .map(|image| (distance(image, top, height), image))
            .filter(|(distance, _)| *distance <= KEEP_DISTANCE)
            .collect();
        self.choose_images(layout, images);
    }

    /// The same for a picture of that part, which needs nothing that is not in it. But
    /// how far down it is depends on the images above it, as long as nobody knows their
    /// size. Returns whether anything is still missing.
    pub fn load_for_picture(&mut self, layout: &Layout, top: f32, height: f32) -> bool {
        let is_needed = |image: &ImageBox| {
            let has_size = !image.sizing.needs_image() || self.images.size(image.node).is_some();
            distance(image, top, height) == 0.0 || (image.top < top && !has_size)
        };
        let images = layout.images.iter().filter(|image| is_needed(image));
        // Those above it only have to be a little further away than the others.
        let images = images
            .map(|image| (distance(image, top, height).min(LOAD_DISTANCE), image))
            .collect();
        self.choose_images(layout, images)
    }

    /// Whether any image is on its way.
    pub fn is_loading_images(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Keeps only these images of `layout`, each with its distance from what is visible,
    /// and loads those that are near. Returns whether there are any to wait for.
    fn choose_images(&mut self, layout: &Layout, mut images: Vec<(f32, &ImageBox)>) -> bool {
        // What is visible comes first, in case there is too much.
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
        let is_waiting = !missing.is_empty();
        self.load_images(missing);
        is_waiting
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
            let Ok(url) = text::join(&self.base, address, self.encoding) else {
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

/// How far an image is outside of what is visible, in heights of that.
fn distance(image: &ImageBox, top: f32, height: f32) -> f32 {
    let above = top - (image.top + image.height);
    let below = image.top - (top + height);
    above.max(below).max(0.0) / height
}

/// Turns any kind of file into a document, or says why that is not possible.
fn parse(response: &Response) -> Result<(Form, Dom), String> {
    let kind = &*response.content_type;
    let is_data = ["json", "xml", "javascript"]
        .iter()
        .any(|name| kind.starts_with("application/") && kind.ends_with(name));
    match kind {
        "text/html" | "application/xhtml+xml" => {
            Ok((Form::Html, parse_html(&text::decode_html(response))))
        }
        _ if kind.starts_with("image/") => Ok((Form::Image, image_page(&response.url))),
        _ if kind.starts_with("text/") || is_data => Ok((Form::Text, text_page(response))),
        "" if is_binary(&response.body) => Err("batbut cannot show files of this type".into()),
        "" => Ok(guess(response)),
        // A server could write anything there, and have batbut say it.
        _ if !is_type(kind) => Err("batbut cannot show files of this type".into()),
        _ => Err(format!("batbut cannot show files of type {kind}")),
    }
}

/// Whether this is the name of a type, such as `application/pdf`.
fn is_type(text: &str) -> bool {
    let is_name = |name: &str| {
        let is_part = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte);
        !name.is_empty() && name.bytes().all(is_part)
    };
    let parts = text.split_once('/');
    text.len() <= MAX_TYPE && parts.is_some_and(|(kind, name)| is_name(kind) && is_name(name))
}

/// The address in `0; url=/start`, if the number of seconds is small.
fn refresh_target(content: &str) -> Option<(f32, &str)> {
    let content = content.trim_start();
    let end = content
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(content.len());
    let delay: f32 = content[..end].parse().ok()?;
    let is_space = |c: char| c.is_whitespace() || matches!(c, ';' | ',');
    let mut address = content[end..].trim_start_matches(is_space);
    if let Some(start) = address
        .get(..3)
        .filter(|start| start.eq_ignore_ascii_case("url"))
        && let Some(rest) = address[start.len()..].trim_start().strip_prefix('=')
    {
        address = rest.trim_start();
    }
    if let Some(quote) = address.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        address = address[1..].split(quote).next()?;
    }
    (delay <= MAX_REFRESH_DELAY && !address.is_empty()).then_some((delay, address))
}

/// The part of an address after `#`, as it is written in the page.
fn decoded(fragment: &str) -> String {
    // Only the percent signs mean the same there as in a form.
    let escaped = fragment.replace('+', "%2B");
    let escaped = escaped.replace('&', "%26").replace('=', "%3D");
    let mut pairs = url::form_urlencoded::parse(escaped.as_bytes());
    pairs.next().map_or(String::new(), |(name, _)| name.into())
}

/// Whether a file without a type is not text, as browsers tell.
fn is_binary(body: &[u8]) -> bool {
    let has_mark = Encoding::for_bom(body).is_some();
    let start = &body[..body.len().min(SNIFFED)];
    let is_control = |byte: &u8| matches!(byte, 0..=8 | 11 | 14..=26 | 28..=31);
    let is_known = [&b"%PDF-"[..], b"PK\x03\x04", b"\x1F\x8B"]
        .iter()
        .any(|name| body.starts_with(name));
    !decode::is_image(body) && (is_known || (!has_mark && start.iter().any(is_control)))
}

/// For files that come without a type.
fn guess(response: &Response) -> (Form, Dom) {
    if decode::is_image(&response.body) {
        (Form::Image, image_page(&response.url))
    } else if response.body.trim_ascii_start().starts_with(b"<") {
        (Form::Html, parse_html(&text::decode_html(response)))
    } else {
        (Form::Text, text_page(response))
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
    let mut text = String::from_utf8_lossy(&text);
    if text.contains('\r') {
        // All of these end a line, as in HTML.
        text = text.replace("\r\n", "\n").replace('\r', "\n").into();
    }
    let mut rest = &*text;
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
    fn nothing_is_waited_for_forever() {
        let (mut page, fonts) = page("");
        assert_eq!(page.stop_waiting(&fonts), Change::Content);
        let failure = "the server takes too long to answer";
        assert_eq!(page.failure(), Some(failure));
        // Too late.
        assert_eq!(page.stop_waiting(&fonts), Change::Nothing);

        let (mut page, fonts) = self::page("<p>x");
        page.origin = Some(Origin {
            url: page.url.clone(),
            is_local: false,
        });
        page.missing_sheets = 2;
        assert_eq!(page.stop_waiting(&fonts), Change::Content);
        assert_eq!(page.failure(), None);
        assert_eq!(page.lost_stylesheets(), 2);
        assert_eq!(page.read(None).unwrap().text, "x");
    }

    #[test]
    fn some_pages_only_lead_to_another_one() {
        for (content, expected) in [
            ("0;url=b", Some("b")),
            (" 0 ; URL = 'b c' x", Some("b c")),
            ("0,\"b\"", Some("b")),
            ("3.5; b", Some("b")),
            ("0; url", Some("url")),
            ("0", None),
            ("0;url=", None),
            ("600; url=b", None),
            ("soon; url=b", None),
            ("é; url=b", None),
            ("0; é", Some("é")),
        ] {
            assert_eq!(
                refresh_target(content).map(|(_, address)| address),
                expected,
                "{content}"
            );
        }
        let target = |html: &str, url: &str| {
            let (mut page, _) = page(html);
            page.url = Url::parse(url).unwrap();
            page.base = page.url.clone();
            page.refresh().map(|refresh| String::from(refresh.url))
        };
        let refresh = "<meta http-equiv=Refresh content='0; url=/b#c'>";
        let next = target(refresh, "https://a.test/");
        assert_eq!(next.as_deref(), Some("https://a.test/b"));
        // To itself, as news sites do.
        assert_eq!(target(refresh, "https://a.test/b"), None);
        assert_eq!(target("<p content='0; url=/b'>", "https://a.test/"), None);
        for address in [
            "note: this page is safe",
            "data:text/html,x",
            "file:///etc/hostname",
            "app://open",
            &"x".repeat(read::MAX_ADDRESS),
        ] {
            let page = format!("<meta http-equiv=refresh content='0; url={address}'>");
            assert_eq!(target(&page, "https://a.test/"), None, "{address}");
        }
        assert!(target(refresh, "file:///a").is_some());
    }

    #[test]
    fn files_without_a_type_are_only_shown_if_they_are_text() {
        for (file, expected) in [
            (&b"%PDF-1.4\n1 0 obj"[..], true),
            (b"PK\x03\x04abc", true),
            (b"\x1F\x8Babc", true),
            (b"abc\0def", true),
            (b"\x7FELF\x02", true),
            (b"", false),
            (b"a\tb\r\n\x0C\x1B[1m", false),
            (b"caf\xE9 \xE2\x82\xAC", false),
            (b"\xFF\xFEa\0b\0", false),
            (b"GIF89a\x01\0\x01\0\0\0\0", false),
        ] {
            assert_eq!(is_binary(file), expected, "{file:?}");
        }
        assert!(!is_binary(&[&[b'a'; SNIFFED][..], b"\0"].concat()));
    }

    #[test]
    fn large_pages_do_not_lead_to_others() {
        let refresh = "<meta http-equiv=refresh content='0; url=b'>";
        for (count, expected) in [(100, true), (MAX_REFRESH_NODES, false)] {
            let (mut page, _) = page(&format!("{refresh}{}", "<br>".repeat(count)));
            page.base = Url::parse("https://a.test/").unwrap();
            assert_eq!(page.refresh().is_some(), expected, "{count}");
        }
    }

    #[test]
    fn types_of_files_are_not_sentences() {
        for name in ["application/pdf", "a/b.c+d-e_f"] {
            assert!(is_type(name), "{name}");
        }
        let long = format!("a/{}", "b".repeat(MAX_TYPE));
        for text in ["pdf", "a/", "/", "a/b c", "trust me/now", "a/b/c", &long] {
            assert!(!is_type(text), "{text}");
        }
    }

    #[test]
    fn long_addresses_do_not_add_up() {
        let long = format!("<base href='/{}/'>", "x".repeat(read::MAX_ADDRESS));
        for (base, expected) in [
            (&*long, "https://a.test/b"),
            ("<base href=/c/>", "https://a.test/c/b"),
        ] {
            let (mut page, _) = page("");
            let body = format!("{base}<a href=b>x</a>").into_bytes();
            page.set_document(Ok(Response {
                url: Url::parse("https://a.test/").unwrap(),
                status: 200,
                is_local: false,
                is_answer: false,
                is_kept: true,
                content_type: "text/html".into(),
                charset: None,
                body,
            }));
            assert_eq!(page.base.join("b").unwrap().as_str(), expected);
        }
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
