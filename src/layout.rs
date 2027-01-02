//! Works out where every box and glyph goes.
//!
//! Blocks are stacked from top to bottom. The text between two block boundaries
//! is one paragraph, wrapped to the width of the block it is in.
//!
//! Shaping text is by far the most expensive step of showing a page, and most of
//! a long page is never looked at. So layout stops below what is visible, and
//! picks up from there when needed.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use cosmic_text::{
    Align, Attrs, Buffer, CacheKey, CacheKeyFlags, Color, Family, LayoutGlyph, Metrics, Shaping,
    Weight, Wrap, fontdb,
};
use html5ever::{LocalName, local_name, ns};
use unicode_width::UnicodeWidthChar;

use crate::css::{self, Display, FontFamily, ListStyle, Side, TextAlign, TextDecoration};
use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::fonts::Fonts;
use crate::forms;
use crate::images::{self, Image, Images, Sizing};
use crate::style::{self, ImageAlign, Length, Style, Styles};
use crate::text;

/// Text that keeps its line breaks is laid out in pieces of about this many
/// bytes, because shaping results take a hundred times the memory of the text.
const MAX_PIECE: usize = 4096;
/// Other paragraphs longer than this also continue in a new one, at a space if
/// there is one.
const MAX_PARAGRAPH: usize = 64 << 10;
/// Number of characters other than ASCII in a row. The text library takes time
/// by the square of this if the first font lacks them.
const MAX_WORD: usize = 1000;
/// An image after this many pieces of text and images starts a new paragraph.
/// Only pages that try to keep us busy have so many in one.
const MAX_SPANS: usize = 10_000;
/// For all checkpoints together, since each has a copy of the blocks around it.
const MAX_SAVED_BLOCKS: usize = 1 << 16;
/// Nothing is drawn further from the top of the page than this many pixels.
pub(crate) const MAX_POSITION: f32 = 1e9;
/// A line can end here.
const ZERO_WIDTH_SPACE: char = '\u{200B}';
/// A line can neither end before nor after this.
const WORD_JOINER: char = '\u{2060}';
const NO_BREAK_SPACE: char = '\u{A0}';

/// Stands in for an image between text. This is what Unicode has it for.
const IMAGE: char = '\u{FFFC}';
/// Font size of [`IMAGE`]: too small to see, because the space for the image is
/// added as letter spacing.
const IMAGE_FONT_SIZE: f32 = 0.01;

/// The most characters of a form control that are drawn in a line. What is in it can
/// be as long as the page.
const MAX_COLUMNS: usize = 100;
/// The same for the lines of a `<textarea>`.
const MAX_ROWS: usize = 100;
/// The most options of a `<select>` that are drawn, if several can be chosen.
const MAX_CHOSEN: usize = 10;
/// How many characters of a password can be counted.
const MAX_DOTS: usize = 20;
/// How wide a character is taken to be, before anything is known about the font. This
/// and everything below is in ems.
const COLUMN: f32 = 0.5;
/// Between the text of a control and its right edge. On the left there is a space.
const EDGE: f32 = 0.3;
/// The color of the borders of form controls, if the page does not say.
const CONTROL_BORDER: Color = Color::rgb(128, 128, 128);
/// Lines with boxes in them are at least this high.
const BOX_LINE: f32 = 1.5;

/// Everything that determines what a page looks like, apart from the window.
#[derive(Clone, Copy)]
pub struct Content<'a> {
    pub dom: &'a Dom,
    pub styles: &'a Styles,
    pub images: &'a Images,
}

/// A document laid out from the top down to some point, in device pixels. Only
/// what painting needs is kept; the much larger shaping results are dropped
/// paragraph by paragraph.
#[derive(Debug)]
pub struct Layout {
    /// Of the part that is laid out.
    pub height: f32,
    /// Color behind everything, also where there is no content.
    pub background: Color,
    /// Backgrounds, borders and text decorations, in painting order.
    pub rects: Vec<Rect>,
    /// From top to bottom.
    pub lines: Vec<Line>,
    pub runs: Vec<Run>,
    glyphs: Vec<Glyph>,
    pub images: Vec<ImageBox>,
    /// Where each paragraph starts. The first one is the top of the page.
    paragraphs: Vec<Place>,
    position: Position,
    /// Where to continue from when the size of an image becomes known.
    checkpoints: Vec<Checkpoint>,
}

/// The place of an image on the page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageBox {
    pub node: NodeId,
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
    pub sizing: Sizing,
}

/// A place on the page that does not depend on its width or the size of images.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    paragraph: usize,
    /// How far into the paragraph. 1.0 is the start of the next one.
    part: f32,
    /// What starts at or below this place, as [`Place::content`], and how far
    /// below. This is exact, but only for a layout with the same `size`.
    next: u32,
    distance: f32,
    size: (f32, f32),
}

/// Where a paragraph or line starts.
#[derive(Clone, Copy, Debug)]
struct Place {
    top: f32,
    /// How much of the page comes before it; see [`Position::content`].
    content: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub color: Color,
}

impl Rect {
    const EMPTY: Self = Self {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
        color: Color::rgba(0, 0, 0, 0),
    };
}

/// A line of text, or the marker of a list item.
#[derive(Debug)]
pub struct Line {
    pub top: f32,
    /// See [`Place::content`].
    content: u32,
    runs: Range<u32>,
}

/// Glyphs in a line that only differ in shape and horizontal position.
#[derive(Clone, Debug)]
pub struct Run {
    pub color: Color,
    font: fontdb::ID,
    pub size: f32,
    weight: Weight,
    flags: CacheKeyFlags,
    pub baseline: f32,
    glyphs: Range<u32>,
}

/// Pages can have millions of these, so everything that can be shared is in [`Run`].
#[derive(Clone, Copy, Debug)]
pub struct Glyph {
    id: u16,
    pub x: f32,
}

const _: () = assert!(size_of::<Glyph>() == 8);

impl Layout {
    pub fn runs(&self, line: &Line) -> &[Run] {
        &self.runs[line.runs.start as usize..line.runs.end as usize]
    }

    pub fn glyphs(&self, run: &Run) -> &[Glyph] {
        &self.glyphs[run.glyphs.start as usize..run.glyphs.end as usize]
    }
}

impl Run {
    /// Whether any of it can be between `top` and `bottom`. Glyphs can be far
    /// taller than their line, so this looks at the font size instead.
    pub fn is_between(&self, top: f32, bottom: f32) -> bool {
        self.baseline + self.size > top && self.baseline - 2.0 * self.size < bottom
    }

    /// Which image to draw for a glyph, and at which pixel.
    pub fn image(&self, glyph: Glyph) -> (CacheKey, i32, i32) {
        let position = (glyph.x, self.baseline);
        CacheKey::new(
            self.font,
            glyph.id,
            self.size,
            position,
            self.weight,
            self.flags,
        )
    }
}

/// Lays out all of `content` for a viewport of `width` device pixels, with
/// `scale` device pixels per CSS pixel.
pub fn layout(content: Content, fonts: &mut Fonts, width: u32, scale: f32) -> Layout {
    let mut layout = Layout::new(content, width, scale);
    layout.extend_to(content, fonts, f32::INFINITY);
    layout
}

impl Layout {
    /// A layout that still has to be extended to show anything.
    pub fn new(content: Content, width: u32, scale: f32) -> Self {
        let canvas = canvas(content.dom, content.styles);
        Self {
            height: 0.0,
            background: canvas.map_or(Color::rgba(0, 0, 0, 0), |node| {
                content.styles.get(node).background_color
            }),
            rects: Vec::new(),
            lines: Vec::new(),
            runs: Vec::new(),
            glyphs: Vec::new(),
            images: Vec::new(),
            paragraphs: vec![Place {
                top: 0.0,
                content: 0,
            }],
            checkpoints: Vec::new(),
            position: Position {
                next: Some(Dom::DOCUMENT),
                scale,
                canvas,
                blocks: vec![Block {
                    node: Dom::DOCUMENT,
                    outer: (0.0, width as f32),
                    x: 0.0,
                    width: width as f32,
                    top: Some(0.0),
                    rects: 0..0,
                    next_ordinal: 1,
                    marker: None,
                }],
                text: String::new(),
                spans: Vec::new(),
                pending_space: false,
                skips_space: false,
                button: None,
                wanted: None,
                word: 0,
                content: 0,
                margin: Margin::default(),
            },
        }
    }

    /// Lays out everything above `bottom`, unless that is already done. `content`
    /// must stay the same, except for images: see [`Self::rewind`].
    pub fn extend_to(&mut self, content: Content, fonts: &mut Fonts, bottom: f32) {
        self.extend_while(content, fonts, |layout| layout.height < bottom);
    }

    /// Goes back to before the images at `nodes`, because more is known about them
    /// now. Returns whether that was needed: they may not have been reached yet, or
    /// have their final size already.
    pub fn rewind(&mut self, nodes: &HashSet<NodeId>) -> bool {
        let is_before =
            |checkpoint: &Checkpoint| checkpoint.waiting.iter().any(|node| nodes.contains(node));
        let Some(index) = self.checkpoints.iter().position(is_before) else {
            return false;
        };
        self.checkpoints.truncate(index + 1);
        let checkpoint = self.checkpoints.pop().expect("it was just found");
        self.height = checkpoint.height;
        self.rects.truncate(checkpoint.rects);
        self.lines.truncate(checkpoint.lines);
        self.runs.truncate(checkpoint.runs);
        self.glyphs.truncate(checkpoint.glyphs);
        self.images.truncate(checkpoint.images);
        self.paragraphs.truncate(checkpoint.paragraphs);
        self.position = checkpoint.position;
        // Blocks that had no content yet may turn out to be empty this time.
        for block in self.position.blocks.iter().filter(|b| b.top.is_none()) {
            self.rects[block.rects.clone()].fill(Rect::EMPTY);
        }
        true
    }

    /// Returns where `anchor` is, after laying out everything above it.
    pub fn find(&mut self, content: Content, fonts: &mut Fonts, anchor: Anchor) -> f32 {
        if anchor.size != self.size() {
            self.extend_while(content, fonts, |layout| {
                layout.paragraphs.len() <= anchor.paragraph + 1
            });
            let paragraph = self.paragraph(anchor.paragraph);
            return paragraph.start + anchor.part * (paragraph.end - paragraph.start);
        }
        self.extend_while(content, fonts, |layout| {
            layout.position.content <= anchor.next || !layout.position.text.is_empty()
        });
        // An image can wrap the text differently, or take its line along if it fails.
        let places = self.places();
        let next = places.min_by_key(|place| place.content.abs_diff(anchor.next));
        next.map_or(0.0, |next| next.top) - anchor.distance
    }

    /// How far from the top `node` is, after laying out everything above it. For one
    /// that cannot be seen, that is where it would be. `None` if it is not on the page.
    pub fn top_of(&mut self, content: Content, fonts: &mut Fonts, node: NodeId) -> Option<f32> {
        // Layout gets to everything but what is inside of hidden elements and controls.
        // Numbers of nodes would be no help: text that the parser moved in front of a
        // table has a higher one than the table.
        let (mut stop, mut around) = (node, node);
        while let Some(parent) = content.dom.node(around).parent {
            if !enters(content, parent) {
                stop = parent;
            }
            around = parent;
        }
        if around != Dom::DOCUMENT {
            return None;
        }
        self.extend_while(content, fonts, |layout| layout.position.next != Some(stop));

        let before = self.position.content;
        let is_block = match &content.dom.node(stop).data {
            NodeData::Element(element) => {
                // Blocks in a button that is part of a line are part of it, too.
                let is_block = content.styles.get(stop).display.is_block();
                (is_block && self.position.button.is_none())
                    || (is_closed_control(element) && &*element.name.local == "textarea")
            }
            _ => false,
        };
        if is_block && !self.is_complete() {
            // Its margin can be large, and is only known together with those in it.
            let depth = self.position.blocks.len();
            self.position.wanted = Some((stop, None));
            let top = |layout: &Self| layout.position.wanted.and_then(|(_, top)| top);
            self.extend_while(content, fonts, |layout| {
                let position = &layout.position;
                let is_open = position.next == Some(stop) || position.blocks.len() > depth;
                is_open && top(layout).is_none()
            });
            let top = top(self);
            self.position.wanted = None;
            if top.is_some() {
                return top;
            }
        }

        // Where the text in front of it ends up is only known once the whole paragraph
        // is laid out. Until then, `before` is what tells its lines apart.
        let place = if is_block || self.position.text.is_empty() {
            self.extend_while(content, fonts, |layout| {
                let last = layout.paragraphs.last();
                last.is_none_or(|place| place.content < before)
            });
            let below = self.places().filter(|place| place.content >= before);
            below.min_by_key(|place| place.content)
        } else {
            self.extend_while(content, fonts, |layout| {
                layout.position.content <= before || !layout.position.text.is_empty()
            });
            let above = self.places().filter(|place| place.content <= before);
            above.max_by_key(|place| place.content)
        };
        Some(place.map_or(self.height, |place| place.top))
    }

    /// What to remember to get back to `top` in a layout with another width, or
    /// after [`Self::rewind`].
    pub fn anchor(&self, top: f32) -> Anchor {
        // Infinite on the way to the end.
        let top = if top.is_finite() { top } else { self.height };
        let above = self.paragraphs.iter().take_while(|start| start.top <= top);
        let index = above.count().max(1) - 1;
        let paragraph = self.paragraph(index);
        let height = (paragraph.end - paragraph.start).max(1.0);
        let below = self.places().filter(|place| place.top >= top);
        let next = below
            .min_by(|a, b| a.top.total_cmp(&b.top))
            .unwrap_or(self.paragraphs[index]);
        Anchor {
            paragraph: index,
            part: (top - paragraph.start) / height,
            next: next.content,
            distance: next.top - top,
            size: self.size(),
        }
    }

    /// The width and scale that this was made for.
    fn size(&self) -> (f32, f32) {
        (self.position.blocks[0].width, self.position.scale)
    }

    fn places(&self) -> impl Iterator<Item = Place> {
        let lines = self.lines.iter().map(|line| Place {
            top: line.top,
            content: line.content,
        });
        self.paragraphs.iter().copied().chain(lines)
    }

    /// From where to where a paragraph goes, including the space after it.
    fn paragraph(&self, index: usize) -> Range<f32> {
        let start = |index: usize| self.paragraphs.get(index).map(|start| start.top);
        start(index).unwrap_or(self.height)..start(index + 1).unwrap_or(self.height)
    }

    pub fn is_complete(&self) -> bool {
        self.position.next.is_none()
    }

    /// The height of the whole document. The part that is not laid out yet is
    /// taken to be like the part that is.
    pub fn estimated_height(&self, dom: &Dom) -> f32 {
        match self.position.next {
            // Nodes are numbered in the order they appear.
            Some(next) => self.height * dom.len() as f32 / next.index().max(1) as f32,
            None => self.height,
        }
    }

    fn extend_while(
        &mut self,
        content: Content,
        fonts: &mut Fonts,
        wanted: impl Fn(&Self) -> bool,
    ) {
        if self.is_complete() || !wanted(self) {
            return;
        }
        let mut flow = Flow {
            dom: content.dom,
            styles: content.styles,
            images: content.images,
            fonts,
            buffer: Buffer::new_empty(Metrics::new(1.0, 1.0)),
            layout: self,
        };
        while let Some(node) = flow.layout.position.next
            && wanted(flow.layout)
        {
            flow.step(node);
        }
        flow.show_open_blocks();

        if self.is_complete() {
            self.height += std::mem::take(&mut self.position.margin).size();
            self.rects.shrink_to_fit();
            self.lines.shrink_to_fit();
            self.runs.shrink_to_fit();
            self.glyphs.shrink_to_fit();
            self.images.shrink_to_fit();
            self.paragraphs.shrink_to_fit();
        }
    }
}

/// The element whose background covers the whole window: `<html>` if it has
/// one, otherwise `<body>`.
fn canvas(dom: &Dom, styles: &Styles) -> Option<NodeId> {
    let children = |node| {
        std::iter::successors(dom.node(node).first_child, |&child| {
            dom.node(child).next_sibling
        })
    };
    let is_element = |&node: &NodeId| matches!(dom.node(node).data, NodeData::Element(_));
    let has_background = |&node: &NodeId| styles.get(node).background_color.a() > 0;

    let html = children(Dom::DOCUMENT).find(is_element)?;
    Some(html).filter(has_background).or_else(|| {
        children(html).filter(is_element).find(|&node| {
            matches!(&dom.node(node).data, NodeData::Element(element)
                if element.name.local == local_name!("body"))
                && has_background(&node)
        })
    })
}

/// Layout in progress.
struct Flow<'a> {
    dom: &'a Dom,
    styles: &'a Styles,
    images: &'a Images,
    fonts: &'a mut Fonts,
    buffer: Buffer,
    layout: &'a mut Layout,
}

/// How far layout was just before an image, by length of each list.
#[derive(Debug)]
struct Checkpoint {
    /// Images of unknown size: the one to continue from, and others behind it.
    waiting: Vec<NodeId>,
    /// Number of blocks in this checkpoint and those before it.
    saved_blocks: usize,
    height: f32,
    rects: usize,
    lines: usize,
    runs: usize,
    glyphs: usize,
    images: usize,
    paragraphs: usize,
    position: Position,
}

/// How far layout got, and what it needs to continue.
#[derive(Clone, Debug)]
struct Position {
    /// `None` once everything is laid out.
    next: Option<NodeId>,
    scale: f32,
    canvas: Option<NodeId>,
    /// The blocks around the current position, innermost last.
    blocks: Vec<Block>,
    /// Text seen since the last block boundary.
    text: String,
    spans: Vec<Span>,
    /// Whether `text` ends with a space that goes away at the end of a line.
    pending_space: bool,
    /// Whether spaces are left out, because what is before them has room behind it.
    skips_space: bool,
    /// The `<button>` that `text` ends in, if that is part of a line.
    button: Option<NodeId>,
    /// The block that [`Layout::top_of`] is looking for, and its top once that is known.
    wanted: Option<(NodeId, Option<f32>)>,
    /// Number of characters other than ASCII since the last space.
    word: usize,
    /// How much of the page comes before the end of `spans`: bytes of text without
    /// spaces, and one for every block and image. Images also count for the text
    /// that stands in for them, and can take the spaces around them along when they
    /// fail. So this does not depend on which of them are there.
    content: u32,
    /// Space owed before the next content.
    margin: Margin,
}

#[derive(Clone, Debug)]
struct Block {
    node: NodeId,
    /// Left edge and width including padding and border.
    outer: (f32, f32),
    /// Left edge and width of the content.
    x: f32,
    width: f32,
    /// Top edge. Unknown until there is content, because the margins of
    /// everything before that end up above this block.
    top: Option<f32>,
    /// Where this block's background and borders go in the list of rects.
    rects: Range<usize>,
    /// Number of the next list item in here.
    next_ordinal: i32,
    /// Shown next to the first line.
    marker: Option<String>,
}

/// Part of a paragraph in one style. It starts where the one before it ends.
#[derive(Clone, Debug)]
struct Span {
    end: usize,
    /// How much of the page comes before its start and end, as [`Place::content`].
    content: Range<u32>,
    /// An element with the style of this text.
    element: NodeId,
    /// Background of the inline elements around the text, up to the frame.
    background: Option<Color>,
    frame: Option<Frame>,
    /// Set if this is not text but an image.
    image: Option<InlineImage>,
    /// Set if this is not text from the page but what stands for a form control.
    part: Option<Part>,
}

/// Form controls are drawn as text, in one or more of these.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Part {
    /// Space behind each character, in ems.
    room: f32,
    /// Whether this is what to type, and not what is there.
    is_hint: bool,
    shape: Option<Shape>,
}

/// What a form control in a line is drawn in, together with everything around it that
/// has the same one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    control: NodeId,
    shape: Shape,
    background: Option<Color>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// With the borders that CSS gives it, if any.
    Field,
    /// A box to tick, which always has a border.
    Mark,
}

impl Shape {
    /// How far it goes above and below the baseline, in ems.
    fn extent(self) -> (f32, f32) {
        match self {
            Self::Field => (1.0, 0.35),
            Self::Mark => (0.85, 0.2),
        }
    }
}

impl Span {
    /// Whether both are text in the same style.
    fn looks_like(&self, other: &Self, styles: &Styles) -> bool {
        self.image.is_none()
            && other.image.is_none()
            && self.part.is_none()
            && other.part.is_none()
            && std::ptr::eq(styles.get(self.element), styles.get(other.element))
            && self.background == other.background
            && self.frame == other.frame
    }
}

#[derive(Clone, Copy, Debug)]
struct InlineImage {
    sizing: Sizing,
    width: f32,
    height: f32,
    /// In the order of [`Side::ALL`].
    margin: [f32; 4],
}

/// Margins that touch overlap instead of adding up.
#[derive(Clone, Debug, Default)]
struct Margin {
    positive: f32,
    negative: f32,
}

impl Margin {
    fn add(&mut self, margin: f32) {
        self.positive = self.positive.max(margin);
        self.negative = self.negative.min(margin);
    }

    fn size(&self) -> f32 {
        self.positive + self.negative
    }
}

impl<'a> Flow<'a> {
    fn block(&mut self) -> &mut Block {
        let blocks = &mut self.layout.position.blocks;
        blocks.last_mut().expect("the document stays open")
    }

    /// Lays out `node`, and ends everything that ends with it.
    fn step(&mut self, mut node: NodeId) {
        self.open(node);
        let content = Content {
            dom: self.dom,
            styles: self.styles,
            images: self.images,
        };
        let enter = enters(content, node);
        // A loop rather than recursion: nesting depth is up to the page, and must
        // not be able to overflow the stack.
        self.layout.position.next = self.dom.node(node).first_child.filter(|_| enter);
        while self.layout.position.next.is_none() {
            self.close(node);
            self.layout.position.next = self.dom.node(node).next_sibling;
            match self.dom.node(node).parent {
                Some(parent) => node = parent,
                None => break,
            }
        }
    }

    /// Lets the background and borders of blocks that are still open reach down
    /// to where layout stopped.
    fn show_open_blocks(&mut self) {
        for i in 0..self.layout.position.blocks.len() {
            if self.layout.position.blocks[i].top.is_some() {
                self.fill_rects(i);
            }
        }
    }

    /// Starts to lay out `node`. Its children follow if [`enters`] says so.
    fn open(&mut self, node: NodeId) {
        let element = match &self.dom.node(node).data {
            NodeData::Document | NodeData::Comment => return,
            NodeData::Text(text) => {
                let parent = self.dom.node(node).parent;
                self.push_text(parent.expect("text has a parent"), text, None);
                return;
            }
            NodeData::Element(element) => element,
        };
        let style = self.styles.get(node);
        if self.styles.is_missing(node) {
            return;
        }
        let is_inline = self.is_inline(style);
        if element.name.local == local_name!("br") {
            self.push_newline();
            self.end_span(node, None);
            if self.layout.position.text.len() > MAX_PIECE {
                self.lay_out_paragraph();
            }
        } else if element.name.local == local_name!("img") {
            self.open_image(node, element, style);
        } else if is_closed_control(element) {
            self.open_control(node, element, style);
        } else if !is_inline {
            self.open_block(node, element, style, None);
        } else if self.layout.position.button.is_some() {
            if style.display.is_block() {
                self.separate(node);
            }
        } else if element.name.ns == ns!(html) && element.name.local == local_name!("button") {
            self.open_button(node);
        }
    }

    /// Whether an element with this style is part of a line. What is in a button always
    /// is, if the button itself is.
    fn is_inline(&self, style: &Style) -> bool {
        style.display.is_inline() || self.layout.position.button.is_some()
    }

    fn open_image(&mut self, node: NodeId, element: &Element, style: &Style) {
        let is_tiny = |name: &LocalName| {
            let side = element.attribute(name).and_then(style::dimension);
            matches!(side, Some(css::Length::Px(..=1.0)))
        };
        if is_tiny(&local_name!("width")) && is_tiny(&local_name!("height")) {
            return; // Only there to see who reads the page.
        }

        let is_block = !self.is_inline(style);
        let text = element.attribute(&local_name!("alt")).unwrap_or_default();
        let text = &text[..text.floor_char_boundary(MAX_PIECE)];
        let content = 1 + text.len() as u32;
        if images::source(self.dom, node).is_none()
            || matches!(self.images.get(node), Some(Image::Failed))
        {
            if is_block {
                self.open_block(node, element, style, None);
            }
            let end = self.layout.position.content + content;
            self.push_text(node, text, None);
            self.layout.position.content = end;
            return;
        }

        if !is_block && self.layout.position.spans.len() >= MAX_SPANS {
            self.finish_paragraph();
        }
        let available = self.block().width;
        let sizing = sizing(element, style, available, self.layout.position.scale);
        let size = self.images.size(node);
        if size.is_none() && sizing.needs_image() {
            self.add_checkpoint(node);
        }
        let (width, height) = sizing.fit(size);
        if is_block {
            self.open_block(node, element, style, Some(width));
            let top = self.commit_margin();
            let left = self.block().x;
            self.layout.paragraphs.push(Place {
                top,
                content: self.layout.position.content,
            });
            if !style.is_hidden {
                self.layout.images.push(ImageBox {
                    node,
                    left,
                    top,
                    width,
                    height,
                    sizing,
                });
            }
            self.layout.height += height;
        } else {
            let scale = self.layout.position.scale;
            let image = InlineImage {
                sizing,
                width,
                height,
                margin: style.margin.map(|margin| match margin {
                    Some(Length::Px(px)) => px * scale,
                    Some(Length::Percent(part)) => part * available,
                    None => 0.0,
                }),
            };
            self.push_image(node, image);
        }
        self.layout.position.content += content;
    }

    fn add_checkpoint(&mut self, image: NodeId) {
        let layout = &mut *self.layout;
        let mut saved_blocks = layout.position.blocks.len();
        if let Some(last) = layout.checkpoints.last_mut() {
            saved_blocks += last.saved_blocks;
            // The whole paragraph has to be laid out again anyway.
            let in_same_paragraph = last.paragraphs == layout.paragraphs.len();
            if in_same_paragraph || saved_blocks > MAX_SAVED_BLOCKS {
                last.waiting.push(image);
                return;
            }
        }
        layout.checkpoints.push(Checkpoint {
            waiting: vec![image],
            saved_blocks,
            height: layout.height,
            rects: layout.rects.len(),
            lines: layout.lines.len(),
            runs: layout.runs.len(),
            glyphs: layout.glyphs.len(),
            images: layout.images.len(),
            paragraphs: layout.paragraphs.len(),
            position: layout.position.clone(),
        });
    }

    /// Starts a block. `width` is that of its content if something other than CSS
    /// decides on it.
    fn open_block(&mut self, node: NodeId, element: &Element, style: &Style, width: Option<f32>) {
        self.finish_paragraph();
        self.layout.position.content += 1;

        let scale = self.layout.position.scale;
        // Parents are painted before their children, so the place for this
        // block's rects is taken now and filled in once its height is known.
        let first = self.layout.rects.len();
        let rects = first..first + self.decorations(node, style).count();
        self.layout.rects.resize(rects.end, Rect::EMPTY);
        let parent = self.block();
        let resolve = |length| match length {
            Length::Px(px) => px * scale,
            Length::Percent(part) => part * parent.width,
        };
        let [margin_top, margin_right, _, margin_left] =
            style.margin.map(|margin| margin.map_or(0.0, resolve));
        let [padding_top, padding_right, _, padding_left] = style.padding.map(resolve);
        let is_control = is_control(element);
        let border = |side| border_width(is_control, style, side, scale);

        let edges = border(Side::Left) + padding_left + padding_right + border(Side::Right);
        let available = parent.width - margin_left - margin_right - edges;
        let content_width = |length| {
            let width = resolve(length);
            if style.border_box {
                (width - edges).max(0.0)
            } else {
                width
            }
        };
        let is_sized = width.is_some();
        let mut width = width.or(style.width.map(content_width));
        if let Some(max) = style.max_width.map(content_width)
            && !is_sized
            && width.unwrap_or(available) > max
        {
            width = Some(max);
        }

        // Space left over by a fixed width goes to the margins that are `auto`.
        let mut left = parent.x + margin_left;
        if let Some(width) = width {
            let spare = (available - width).max(0.0);
            match (
                style.margin[Side::Left as usize],
                style.margin[Side::Right as usize],
            ) {
                (None, None) => left += spare / 2.0,
                (None, Some(_)) => left += spare,
                _ => {}
            }
        }
        let width = width.unwrap_or(available).max(0.0);

        let marker = (style.display == Display::ListItem)
            .then(|| {
                let value = element
                    .attribute(&local_name!("value"))
                    .and_then(|value| value.trim().parse().ok());
                let ordinal = value.unwrap_or(parent.next_ordinal);
                parent.next_ordinal = ordinal.saturating_add(1);
                marker(style.list_style, ordinal)
            })
            .flatten();
        let start = element
            .attribute(&local_name!("start"))
            .and_then(|start| start.trim().parse().ok());

        let block = Block {
            node,
            outer: (left, width + edges),
            x: left + border(Side::Left) + padding_left,
            width,
            top: None,
            rects,
            next_ordinal: start.unwrap_or(1),
            marker,
        };
        self.layout.position.blocks.push(block);

        self.layout.position.margin.add(margin_top);
        let edge = border(Side::Top) + padding_top;
        if edge > 0.0 {
            self.commit_margin();
            self.layout.height += edge;
        }
    }

    fn close(&mut self, node: NodeId) {
        if let Some(button) = self.layout.position.button {
            if button == node {
                self.close_button(node);
            } else if matches!(self.dom.node(node).data, NodeData::Element(_))
                && self.styles.get(node).display.is_block()
            {
                self.separate(node);
            }
        }
        if self.block().node != node {
            return;
        }
        self.finish_paragraph();
        if node == Dom::DOCUMENT {
            return;
        }
        if self.block().marker.is_some() {
            // An empty list item is as high as one line.
            self.lay_out_paragraph();
        }

        let style = self.styles.get(node);
        let scale = self.layout.position.scale;
        let blocks = &self.layout.position.blocks;
        let containing_width = blocks[blocks.len() - 2].width;
        let resolve = |length| match length {
            Length::Px(px) => px * scale,
            Length::Percent(part) => part * containing_width,
        };
        let edge = border_width(self.is_control(node), style, Side::Bottom, scale)
            + resolve(style.padding[Side::Bottom as usize]);
        if edge > 0.0 {
            self.commit_margin();
            self.layout.height += edge;
        }

        if self.block().top.is_some() {
            self.fill_rects(self.layout.position.blocks.len() - 1);
        }
        self.layout.position.blocks.pop();
        let margin = style.margin[Side::Bottom as usize].map_or(0.0, resolve);
        self.layout.position.margin.add(margin);
    }

    fn is_control(&self, node: NodeId) -> bool {
        matches!(&self.dom.node(node).data, NodeData::Element(element) if is_control(element))
    }

    /// The background and borders that `node` has, as the side they are on.
    fn decorations(&self, node: NodeId, style: &Style) -> impl Iterator<Item = Option<Side>> {
        let background = (style.background_color.a() > 0
            && !style.is_hidden
            && self.layout.position.canvas != Some(node))
        .then_some(None);
        let is_control = self.is_control(node);
        let borders = Side::ALL
            .into_iter()
            .filter(|_| !style.is_hidden)
            .filter(move |&side| border_width(is_control, style, side, 1.0) > 0.0)
            .map(Some);
        background.into_iter().chain(borders)
    }

    /// Places the background and borders of the block at `index`, which has a top.
    fn fill_rects(&mut self, index: usize) {
        let block = &self.layout.position.blocks[index];
        let style = self.styles.get(block.node);
        let first = block.rects.start;
        let whole = Rect {
            left: pixel(block.outer.0),
            top: pixel(block.top.unwrap_or_default()),
            right: pixel(block.outer.0 + block.outer.1),
            bottom: pixel(self.layout.height),
            color: style.background_color,
        };
        let sides: Vec<_> = self.decorations(block.node, style).collect();
        for (i, side) in sides.into_iter().enumerate() {
            self.layout.rects[first + i] = match side {
                Some(side) => {
                    let scale = self.layout.position.scale;
                    let width = border_width(self.is_control(block.node), style, side, scale);
                    border(whole, side, width as i32, style)
                }
                None => whole,
            };
        }
    }

    /// Adds the margin collected so far, because content follows that it cannot
    /// collapse through. Returns where that content starts.
    fn commit_margin(&mut self) -> f32 {
        let position = &mut self.layout.position;
        self.layout.height += std::mem::take(&mut position.margin).size();
        for block in position.blocks.iter_mut().rev() {
            if block.top.is_some() {
                break;
            }
            block.top = Some(self.layout.height);
            if let Some((node, top)) = &mut position.wanted
                && *node == block.node
            {
                *top = block.top;
            }
        }
        self.layout.height
    }

    /// Adds text that is directly in `element`, or the `part` of a control.
    fn push_text(&mut self, element: NodeId, text: &str, part: Option<Part>) {
        let style = self.styles.get(element);
        if style.font_size == 0.0 {
            return;
        }

        for c in text.chars() {
            let position = &mut self.layout.position;
            let length = position.text.len();
            if length > 2 * MAX_PARAGRAPH || (length > MAX_PARAGRAPH && position.pending_space) {
                self.end_span(element, part);
                self.finish_paragraph();
            }
            let position = &mut self.layout.position;
            position.word = if c.is_whitespace() {
                0
            } else {
                position.word + usize::from(!c.is_ascii())
            };
            if position.word > MAX_WORD {
                position.text.push(ZERO_WIDTH_SPACE);
                position.word = 0;
            }
            if c == '\n' && style.white_space.keeps_newlines() {
                self.push_newline();
                if self.layout.position.text.len() > MAX_PIECE {
                    self.end_span(element, part);
                    self.lay_out_paragraph();
                }
            } else if c.is_ascii_whitespace() && style.white_space.collapses_spaces() {
                let at_start = position.text.is_empty()
                    || position.text.ends_with('\n')
                    || position.skips_space;
                if !at_start && !position.pending_space {
                    position.text.push(' ');
                    position.pending_space = true;
                }
            } else {
                position.text.push(c);
                position.pending_space = false;
                position.skips_space = false;
            }
        }
        self.end_span(element, part);
    }

    fn push_newline(&mut self) {
        let position = &mut self.layout.position;
        position.skips_space = false;
        if std::mem::take(&mut position.pending_space) {
            position.text.pop();
            // The line break takes the place of a space that was counted already.
            if let Some(last) = position.spans.last_mut()
                && last.end > position.text.len()
            {
                position.content += 1;
                last.content.end += 1;
            }
        }
        position.text.push('\n');
    }

    fn push_image(&mut self, element: NodeId, image: InlineImage) {
        let frame = self.frame(element, None);
        let position = &mut self.layout.position;
        position.text.push(IMAGE);
        position.pending_space = false;
        position.skips_space = false;
        position.spans.push(Span {
            end: position.text.len(),
            content: position.content..position.content + 1,
            element,
            background: None,
            frame,
            image: Some(image),
            part: None,
        });
    }

    /// Draws a form control by what its attributes say, because that is where the state
    /// of a form is kept. What is inside of it is not part of the page.
    fn open_control(&mut self, node: NodeId, element: &Element, style: &Style) {
        let is_tiny = |side| matches!(side, Some(Length::Px(..=1.0)));
        if style.font_size == 0.0 || (is_tiny(style.width) && is_tiny(style.height)) {
            return; // Pages hide them like this to draw their own.
        }
        let kind = match &*element.name.local {
            "textarea" => return self.open_text_area(node, element, style),
            "select" => "select",
            _ => input_kind(element),
        };
        let attribute = |name: LocalName| element.attribute(&name).unwrap_or_default();
        let value = element.attribute(&local_name!("value"));
        let mut is_hint = false;
        let text: Cow<str> = match kind {
            "hidden" => return,
            "checkbox" | "radio" => {
                let is_on = element.attribute(&local_name!("checked")).is_some();
                return self.push_mark(node, kind == "radio", is_on);
            }
            "select" => (chosen_option(self.dom, node, element) + "\u{A0}▼").into(),
            "submit" => value.unwrap_or("Submit").into(),
            "reset" => value.unwrap_or("Reset").into(),
            "button" => value.unwrap_or_default().into(),
            "file" => "Choose file".into(),
            "image" => match attribute(local_name!("alt")) {
                "" => "Submit".into(),
                text => text.into(),
            },
            _ => match value.unwrap_or_default() {
                "" => {
                    is_hint = true;
                    attribute(local_name!("placeholder")).into()
                }
                value if kind == "password" => {
                    "•".repeat(value.chars().take(MAX_DOTS).count()).into()
                }
                value => value.into(),
            },
        };

        // Fields are as wide as the page says, and others as wide as their text.
        let scale = self.layout.position.scale;
        let em = style.font_size * scale;
        let available = self.block().width;
        let resolve = |length| match length {
            Length::Px(px) => px * scale,
            Length::Percent(part) => part * available,
        };
        let is_field = matches!(kind, "text" | "password");
        let size = number(element, &local_name!("size"), 20, MAX_COLUMNS);
        let default = if is_field { size } else { 0 };
        let width = style.width.map(resolve);
        let mut least = width.map_or(default, |width| columns(width, em));
        let mut most = if is_field || width.is_some() {
            least
        } else {
            MAX_COLUMNS
        };
        if let Some(max) = style.max_width.map(resolve) {
            most = most.min(columns(max, em));
            least = least.min(most);
        }

        let is_inline = self.is_inline(style);
        if !is_inline {
            let (_, used) = one_line(&text, most);
            let wanted = (used.max(least) as f32 * COLUMN + 2.0 * EDGE) * em;
            let width = style.width.is_none().then(|| wanted.min(available));
            self.open_block(node, element, style, width);
            (least, most) = (0, columns(self.block().width, em));
        }
        self.allow_break(node);
        let (text, used) = one_line(&text, most);
        let text = format!("{NO_BREAK_SPACE}{text}");
        let part = Part {
            room: 0.0,
            is_hint,
            // A block already has all of this.
            shape: is_inline.then_some(Shape::Field),
        };
        self.push_part(node, &text, part);
        let room = least.saturating_sub(used) as f32 * COLUMN + EDGE;
        self.push_part(node, "\u{2060}", Part { room, ..part });
    }

    /// A box to tick, or one of several where only one can be chosen. The characters for
    /// these are not in every font, and hard to tell apart when they are small.
    fn push_mark(&mut self, node: NodeId, is_round: bool, is_on: bool) {
        self.allow_break(node);
        let plain = Part::default();
        let boxed = Part {
            shape: Some(Shape::Mark),
            ..plain
        };
        match (is_round, is_on) {
            (true, true) => self.push_part(node, "(•)", plain),
            (true, false) => self.push_part(node, "(\u{A0}\u{A0})", plain),
            (false, true) => self.push_part(node, "\u{A0}√", boxed),
            (false, false) => self.push_part(node, "\u{A0}", boxed),
        }
        if !is_round {
            // As wide as with the character.
            let room = if is_on { EDGE } else { EDGE + 0.6 };
            self.push_part(node, "\u{2060}", Part { room, ..boxed });
        }
        // What it is for usually comes next, sometimes without a space.
        let parent = self.dom.node(node).parent.expect("it is in a block");
        self.push_part(
            parent,
            "\u{2060}",
            Part {
                room: EDGE,
                ..plain
            },
        );
        self.layout.position.skips_space = true;
    }

    fn open_text_area(&mut self, node: NodeId, element: &Element, style: &Style) {
        let scale = self.layout.position.scale;
        let em = style.font_size * scale;
        let size = number(element, &local_name!("cols"), 20, MAX_COLUMNS);
        let wanted = (size as f32 * COLUMN * em).min(self.block().width);
        let width = style.width.is_none().then_some(wanted);
        // It is a block of its own, even in a button.
        let button = self.layout.position.button.take();
        self.open_block(node, element, style, width);
        let top = self.commit_margin();
        let block = self.block();
        if block.x - block.outer.0 < 2.0 * scale {
            // The text would touch the border.
            block.x += EDGE / 2.0 * em;
            block.width = (block.width - EDGE * em).max(0.0);
        }

        let line_height = (style.line_height() * scale).max(1.0);
        let height = match style.height {
            Some(Length::Px(px)) => px * scale,
            _ => number(element, &local_name!("rows"), 2, MAX_ROWS) as f32 * line_height,
        };
        let rows = ((height / line_height) as usize).clamp(1, MAX_ROWS);
        let value = start_of_text(self.dom, node);
        let is_hint = value.is_empty();
        let text = if is_hint {
            let hint = element.attribute(&local_name!("placeholder"));
            hint.unwrap_or_default()
        } else {
            &value
        };
        let shown = first_rows(text, rows, columns(self.block().width, em));
        let part = Some(Part {
            is_hint,
            ..Part::default()
        });
        self.push_text(node, shown, part);
        if shown.len() < text.len() {
            self.push_text(node, "…", part);
        }
        self.finish_paragraph();
        self.layout.height = self.layout.height.max(top + height);
        self.layout.position.button = button;
    }

    /// Starts a button that is part of a line. Everything in it gets the same frame.
    fn open_button(&mut self, node: NodeId) {
        self.allow_break(node);
        self.layout.position.button = Some(node);
        self.push_part(node, "\u{A0}", Part::default());
        self.layout.position.skips_space = true;
    }

    fn close_button(&mut self, node: NodeId) {
        let position = &mut self.layout.position;
        let room = if std::mem::take(&mut position.pending_space) {
            0.0 // That is the space on this side.
        } else {
            EDGE
        };
        if !position.text.is_empty() {
            let part = Part {
                room,
                ..Part::default()
            };
            self.push_part(node, "\u{2060}", part);
        }
        self.layout.position.button = None;
    }

    /// Lets a line end in front of a control, like in front of an image.
    fn allow_break(&mut self, node: NodeId) {
        let position = &self.layout.position;
        if position.spans.len() >= MAX_SPANS || position.text.len() > MAX_PARAGRAPH {
            self.finish_paragraph();
        }
        let text = &mut self.layout.position.text;
        if text.ends_with(|c: char| !c.is_whitespace()) {
            text.push(ZERO_WIDTH_SPACE);
            self.layout.position.word = 0;
            let parent = self.dom.node(node).parent;
            self.end_span(parent.expect("it is in the same block"), None);
        }
    }

    /// Adds a part of the control `node`. `text` must not have any spaces that go away.
    fn push_part(&mut self, node: NodeId, text: &str, part: Part) {
        let position = &mut self.layout.position;
        position.text.push_str(text);
        position.pending_space = false;
        position.skips_space = false;
        self.end_span(node, Some(part));
    }

    /// Adds a space where a block starts or ends that is part of a line.
    fn separate(&mut self, node: NodeId) {
        let position = &mut self.layout.position;
        let at_start = position.text.is_empty() || position.text.ends_with('\n');
        if !at_start && !position.pending_space && !position.skips_space {
            position.text.push(' ');
            position.pending_space = true;
            self.end_span(node, None);
        }
    }

    /// Marks the text since the previous span as being directly in `element`, or as
    /// the `part` of a control.
    fn end_span(&mut self, element: NodeId, part: Option<Part>) {
        let block = self.block().node;
        let Position { text, spans, .. } = &self.layout.position;
        let (start, end) = (spans.last().map_or(0, |span| span.end), text.len());
        if start == end {
            return;
        }

        let frame = self.frame(element, part.and_then(|part| part.shape));
        let end_of_background = frame.map_or(block, |frame| frame.control);
        let background = self.background(element, end_of_background);

        let position = &mut self.layout.position;
        let before = position.content;
        position.content += without_spaces(&position.text[start..end]);
        let span = Span {
            end,
            content: before..position.content,
            element,
            background,
            frame,
            image: None,
            part,
        };
        match position.spans.last_mut() {
            // An image that failed may be in between.
            Some(last) if last.content.end == before && last.looks_like(&span, self.styles) => {
                last.end = end;
                last.content.end = span.content.end;
            }
            _ => position.spans.push(span),
        }
    }

    /// The background of the elements from `node` up to, but not including, `end`.
    fn background(&self, mut node: NodeId, end: NodeId) -> Option<Color> {
        while node != end {
            let style = self.styles.get(node);
            if style.background_color.a() > 0 && !style.is_hidden {
                return Some(style.background_color);
            }
            let parent = self.dom.node(node).parent;
            node = parent.expect("blocks contain their text");
        }
        None
    }

    /// The frame for something in `element`, which has one itself if it has a `shape`.
    fn frame(&mut self, element: NodeId, shape: Option<Shape>) -> Option<Frame> {
        let button = || Some((self.layout.position.button?, Shape::Field));
        let (control, shape) = shape.map(|shape| (element, shape)).or_else(button)?;
        let block = self.block().node;
        Some(Frame {
            control,
            shape,
            background: self.background(control, block),
        })
    }

    fn finish_paragraph(&mut self) {
        let position = &mut self.layout.position;
        if std::mem::take(&mut position.pending_space) {
            position.text.pop();
        }
        if !position.text.is_empty() {
            self.lay_out_paragraph();
        }
    }

    fn lay_out_paragraph(&mut self) {
        let top = self.commit_margin();
        let Position { spans, content, .. } = &self.layout.position;
        let content = spans.first().map_or(*content, |span| span.content.start);
        self.layout.paragraphs.push(Place { top, content });
        let scale = self.layout.position.scale;
        let &mut Block { node, x, width, .. } = self.block();
        let style = self.styles.get(node);

        self.buffer
            .set_metrics_and_size(metrics(style, scale), Some(width), None);
        self.buffer.set_wrap(if style.white_space.wraps() {
            Wrap::Word
        } else {
            Wrap::None
        });
        let align = match style.text_align {
            TextAlign::Start => None,
            TextAlign::Left => Some(Align::Left),
            TextAlign::Right => Some(Align::Right),
            TextAlign::Center => Some(Align::Center),
            TextAlign::Justify => Some(Align::Justified),
        };
        let Position { text, spans, .. } = &self.layout.position;
        shape(
            &mut self.buffer,
            self.fonts,
            self.styles,
            style,
            (text, spans),
            align,
            scale,
        );

        let first_baseline = self.buffer.layout_runs().next().map(|run| run.line_y);
        if let Some(baseline) = first_baseline {
            self.place_markers(Place { top, content }, top + baseline);
        }
        let spans = std::mem::take(&mut self.layout.position.spans);
        let text = std::mem::take(&mut self.layout.position.text);
        let (start, rich_text) = (Place { top, content }, (&*text, &*spans));
        self.layout
            .place(&self.buffer, self.styles, rich_text, x, start, scale);
    }

    /// Puts the markers of list items that start here to the left of their first line.
    fn place_markers(&mut self, start: Place, baseline: f32) {
        let scale = self.layout.position.scale;
        for i in 0..self.layout.position.blocks.len() {
            let block = &mut self.layout.position.blocks[i];
            let Some(marker) = block.marker.take() else {
                continue;
            };
            let (element, x) = (block.node, block.x);
            let style = self.styles.get(element);
            let spans = [Span {
                end: marker.len(),
                content: start.content..start.content,
                element,
                background: None,
                frame: None,
                image: None,
                part: None,
            }];
            let mut buffer = Buffer::new_empty(metrics(style, scale));
            shape(
                &mut buffer,
                self.fonts,
                self.styles,
                style,
                (&marker, &spans),
                None,
                scale,
            );
            let Some(run) = buffer.layout_runs().next() else {
                continue;
            };
            let gap = style.font_size * scale * 0.5;
            let x = x - gap - run.line_w;
            let height = self.layout.height;
            self.layout.place(
                &buffer,
                self.styles,
                (&marker, &spans),
                x,
                Place {
                    top: baseline - run.line_y,
                    ..start
                },
                scale,
            );
            self.layout.height = height;
            if let Some(line) = self.layout.lines.last_mut() {
                // Keeps the lines sorted even if the marker is taller than the text.
                line.top = start.top;
            }
        }
    }
}

/// Whether the children of `node` are laid out, too.
fn enters(content: Content, node: NodeId) -> bool {
    match &content.dom.node(node).data {
        NodeData::Document => true,
        NodeData::Element(element) => {
            let name = &element.name.local;
            !content.styles.is_missing(node)
                && ![local_name!("br"), local_name!("img")].contains(name)
                && !is_closed_control(element)
        }
        _ => false,
    }
}

fn is_control(element: &Element) -> bool {
    let is_button = element.name.ns == ns!(html) && element.name.local == local_name!("button");
    is_button || is_closed_control(element)
}

/// Whether this is a form control that is drawn without looking at its children.
fn is_closed_control(element: &Element) -> bool {
    let names = [
        local_name!("input"),
        local_name!("select"),
        local_name!("textarea"),
    ];
    element.name.ns == ns!(html) && names.contains(&element.name.local)
}

/// The type of an `<input>`, or `text` for all that are drawn like that.
fn input_kind(element: &Element) -> &'static str {
    let kind = element.attribute(&local_name!("type")).unwrap_or_default();
    let kinds = [
        "button", "checkbox", "file", "hidden", "image", "password", "radio", "reset", "submit",
    ];
    let known = kinds
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(kind));
    known.unwrap_or("text")
}

/// An attribute that is a number of characters or lines.
fn number(element: &Element, name: &LocalName, default: usize, most: usize) -> usize {
    let number = element.attribute(name).and_then(|n| n.trim().parse().ok());
    number.filter(|&n| n > 0).map_or(default, |n| most.min(n))
}

/// How many characters fit in a control of this width.
fn columns(width: f32, em: f32) -> usize {
    (((width / em - 2.0 * EDGE) / COLUMN) as usize).clamp(1, MAX_COLUMNS)
}

/// The start of the text in `node`, which can be as long as the page.
fn start_of_text(dom: &Dom, node: NodeId) -> String {
    let mut text = String::new();
    let mut next = dom.next_inside(node, node, true);
    while let Some(id) = next.filter(|_| text.len() < MAX_PIECE) {
        if let NodeData::Text(part) = &dom.node(id).data {
            text.push_str(&part[..part.floor_char_boundary(MAX_PIECE)]);
        }
        next = dom.next_inside(node, id, true);
    }
    text
}

/// What a `<select>` shows: the option that is chosen, or the first one. If several can
/// be chosen, it is all of these.
fn chosen_option(dom: &Dom, select: NodeId, element: &Element) -> String {
    let options = forms::options(dom, select);
    let chosen = forms::chosen(element, &options);
    let names = chosen.into_iter().take(MAX_CHOSEN).map(|place| {
        let name = options[place].name(dom);
        let name = &name[..name.floor_char_boundary(MAX_PIECE)];
        let words: Vec<&str> = name.split_whitespace().collect();
        words.join(" ")
    });
    names.collect::<Vec<_>>().join(", ")
}

/// The start of `text` in a form that always stays in one line, and how many columns it
/// takes. That is at most `most`.
fn one_line(text: &str, most: usize) -> (String, usize) {
    let start = &text[..text.floor_char_boundary(MAX_PIECE)];
    let visible = text::visible(start);
    let width = |c: char| c.width().unwrap_or(0);
    let is_cut = start.len() < text.len() || visible.chars().map(width).sum::<usize>() > most;
    let most = if is_cut { most.saturating_sub(1) } else { most };

    let (mut line, mut used) = (String::new(), 0);
    for c in visible.chars() {
        if used + width(c) > most {
            break;
        }
        used += width(c);
        line.push(if c == ' ' { NO_BREAK_SPACE } else { c });
        // Otherwise a line could end after a hyphen, for example.
        if c.is_ascii_punctuation() {
            line.push(WORD_JOINER);
        }
    }
    if is_cut {
        line.push('…');
        used += 1;
    }
    (line, used)
}

/// As much of `text` as fits in that many rows, if it is about as wide as most text.
fn first_rows(text: &str, rows: usize, columns: usize) -> &str {
    let (mut row, mut used) = (1, 0);
    for (i, c) in text.char_indices() {
        let width = c.width().unwrap_or(0);
        if c == '\n' {
            (row, used) = (row + 1, 0);
        } else if used + width > columns {
            (row, used) = (row + 1, width);
        } else {
            used += width;
        }
        if row > rows {
            return &text[..i];
        }
    }
    text
}

/// Number of bytes in `text` other than spaces.
fn without_spaces(text: &str) -> u32 {
    text.bytes().filter(|&byte| byte != b' ').count() as u32
}

/// Fills `buffer` with text made of `spans`, in a block with `style`.
fn shape(
    buffer: &mut Buffer,
    fonts: &mut Fonts,
    styles: &Styles,
    style: &Style,
    (text, spans): (&str, &[Span]),
    align: Option<Align>,
    scale: f32,
) {
    fonts.prepare(&style.font_family);
    for span in spans {
        fonts.prepare(&styles.get(span.element).font_family);
    }
    if spans.iter().any(|span| span.image.is_some()) {
        fonts.prepare(&FontFamily::Serif);
    }
    loop {
        let mut start = 0;
        let rich_text = spans.iter().enumerate().map(|(i, span)| {
            // Spaces at the end may have been removed after the span was made.
            let end = span.end.min(text.len());
            let text = &text[start.min(end)..end];
            start = end;
            let attributes = match &span.image {
                Some(image) => image_attributes(image),
                None => span_attributes(span, styles.get(span.element), scale),
            };
            (text, attributes.metadata(i))
        });
        buffer.set_rich_text(
            rich_text,
            &attributes(style, scale),
            Shaping::Advanced,
            align,
        );
        buffer.shape_until_scroll(fonts.system(), false);

        // Glyph 0 is the box that fonts show for characters they lack.
        let missing = buffer.layout_runs().flat_map(|line| {
            let is_missing =
                |glyph: &&LayoutGlyph| glyph.glyph_id == 0 && spans[glyph.metadata].image.is_none();
            let missing = line.glyphs.iter().filter(is_missing);
            missing.flat_map(move |glyph| line.text[glyph.start..glyph.end].chars())
        });
        if !fonts.add_fallbacks(missing) {
            break;
        }
    }
}

impl Layout {
    /// Adds the lines in `buffer` with their top left corner at `x` and `start`.
    fn place(
        &mut self,
        buffer: &Buffer,
        styles: &Styles,
        (text, spans): (&str, &[Span]),
        x: f32,
        start: Place,
        scale: f32,
    ) {
        // Where the text library's current line starts in `text`, and which of
        // `spans` the current one of ours starts in. `content` is what comes before
        // the byte `counted`.
        let (mut line_index, mut line_start) = (0, 0);
        let (mut span_index, mut counted, mut content) = (0, 0, start.content);
        // Lines with images in them are higher than the text library thinks.
        let mut top = start.top;
        for line in buffer.layout_runs() {
            for before in &buffer.lines[line_index..line.line_i] {
                line_start += before.text().len() + before.ending().as_str().len();
            }
            line_index = line.line_i;
            let first = line.glyphs.iter().map(|glyph| glyph.start).min();
            let index = line_start + first.unwrap_or(0);
            while span_index + 1 < spans.len() && spans[span_index].end <= index {
                counted = spans[span_index].end;
                span_index += 1;
                content = spans[span_index].content.start;
            }
            content += text.get(counted..index).map_or(0, without_spaces);
            counted = counted.max(index);

            let first_run = self.runs.len();
            let images = line.glyphs.iter().filter_map(|glyph| {
                let span = &spans[glyph.metadata];
                Some((glyph, span.element, span.image.as_ref()?))
            });
            let text_above = line.line_y - line.line_top;
            let text_below = line.line_height - text_above;
            let (mut above, mut below) = (text_above, text_below);
            for (_, element, image) in images.clone() {
                let style = styles.get(element);
                let extent = image.extent(style, scale, text_above, text_below);
                above = above.max(extent.0);
                below = below.max(extent.1);
            }
            top += above - text_above;

            let baseline = top + line.line_y;
            for (glyph, element, image) in images {
                let style = styles.get(element);
                if style.is_hidden {
                    continue;
                }
                let (above, _) = image.extent(style, scale, text_above, text_below);
                self.images.push(ImageBox {
                    node: element,
                    left: x + glyph.x + image.margin[Side::Left as usize],
                    top: baseline - above + image.margin[Side::Top as usize],
                    width: image.width,
                    height: image.height,
                    sizing: image.sizing,
                });
            }

            let has_same_frame = |a: &LayoutGlyph, b: &LayoutGlyph| {
                spans[a.metadata].frame == spans[b.metadata].frame
            };
            for glyphs in line.glyphs.chunk_by(has_same_frame) {
                if let Some(frame) = spans[glyphs[0].metadata].frame {
                    let extents = glyphs.iter().filter_map(|glyph| {
                        let span = &spans[glyph.metadata];
                        let style = styles.get(span.element);
                        let image = span.image.as_ref()?;
                        Some(image.extent(style, scale, text_above, text_below))
                    });
                    let style = styles.get(frame.control);
                    if style.is_hidden {
                        continue;
                    }
                    self.add_frame(frame, style, glyphs, extents, (x, baseline), scale);
                }
            }

            // Text around an image that failed is drawn as if that was never there.
            let belong_together = |a: &LayoutGlyph, b: &LayoutGlyph| {
                let (a, b) = (a.metadata, b.metadata);
                a == b || (a.abs_diff(b) == 1 && spans[a].looks_like(&spans[b], styles))
            };
            for glyphs in line.glyphs.chunk_by(belong_together) {
                let span = &spans[glyphs[0].metadata];
                if span.image.is_some() {
                    continue;
                }
                let style = styles.get(span.element);
                if style.is_hidden {
                    continue;
                }
                let baseline = baseline - style.raise * scale;
                let ends_line = glyphs.as_ptr_range().end == line.glyphs.as_ptr_range().end;
                let line_text = ends_line.then_some(line.text);
                if span.part.is_none_or(|part| part.shape.is_none()) {
                    self.decorate(style, span.background, glyphs, line_text, x, baseline);
                }
                let color = match span.part {
                    Some(Part { is_hint: true, .. }) => faint(style.color),
                    _ => style.color,
                };
                for glyph in glyphs {
                    self.push_glyph(glyph, first_run, color, x, baseline);
                }
            }
            self.lines.push(Line {
                top: baseline - above,
                content,
                runs: first_run as u32..self.runs.len() as u32,
            });
            self.height = baseline + below;
            top += below - text_below;
        }
    }

    fn push_glyph(
        &mut self,
        glyph: &LayoutGlyph,
        first_run: usize,
        color: Color,
        x: f32,
        baseline: f32,
    ) {
        let index = self.glyphs.len() as u32;
        let run = Run {
            color,
            font: glyph.font_id,
            size: glyph.font_size,
            weight: glyph.font_weight,
            flags: glyph.cache_key_flags,
            // Whole pixels, so that horizontal strokes stay sharp.
            baseline: (baseline + glyph.y - glyph.font_size * glyph.y_offset).trunc(),
            glyphs: index..index + 1,
        };
        self.glyphs.push(Glyph {
            id: glyph.glyph_id,
            x: x + glyph.x + glyph.font_size * glyph.x_offset,
        });
        match self.runs[first_run..].last_mut() {
            Some(last) if last.continues_with(&run) => last.glyphs.end += 1,
            _ => self.runs.push(run),
        }
    }

    /// Adds the box around a form control in a line of text. `images` is how far those in
    /// it go above and below the baseline.
    fn add_frame(
        &mut self,
        frame: Frame,
        style: &Style,
        glyphs: &[LayoutGlyph],
        images: impl Iterator<Item = (f32, f32)>,
        (x, baseline): (f32, f32),
        scale: f32,
    ) {
        let left = glyphs.iter().map(|g| g.x).fold(f32::INFINITY, f32::min);
        let right = glyphs.iter().map(|g| g.x + g.w).fold(0.0, f32::max);
        let size = glyphs.iter().map(|g| g.font_size).fold(0.0, f32::max);
        let (above, below) = frame.shape.extent();
        let (above, below) = images.fold((above * size, below * size), |a, b| {
            (a.0.max(b.0), a.1.max(b.1))
        });
        let top = pixel(baseline - above);
        let whole = Rect {
            left: pixel(x + left),
            top,
            right: pixel(x + right),
            bottom: top + pixel(above + below).max(1),
            color: frame.background.unwrap_or(Rect::EMPTY.color),
        };
        if frame.background.is_some() {
            self.rects.push(whole);
        }
        for side in Side::ALL {
            let width = border_width(true, style, side, scale);
            let width = match frame.shape {
                Shape::Mark => width.max(scale.floor()),
                Shape::Field => width,
            };
            // Thicker ones would cover the text.
            let width = width.min((size / 8.0).max(1.0)) as i32;
            if width > 0 {
                self.rects.push(border(whole, side, width, style));
            }
        }
    }

    /// Adds the background and lines that belong to some of the text in a line.
    /// `line_text` is set if these glyphs are the last ones in it.
    fn decorate(
        &mut self,
        style: &Style,
        background: Option<Color>,
        glyphs: &[LayoutGlyph],
        line_text: Option<&str>,
        x: f32,
        baseline: f32,
    ) {
        let TextDecoration {
            underline,
            line_through,
            overline,
        } = style.text_decoration;
        if background.is_none() && !underline && !line_through && !overline {
            return;
        }
        // The space at which a line was wrapped is not visible.
        let is_space = |glyph: &LayoutGlyph| {
            line_text.is_some_and(|text| text[glyph.start..glyph.end].trim().is_empty())
        };
        let visible = glyphs
            .iter()
            .rposition(|glyph| !is_space(glyph))
            .map_or(&[][..], |last| &glyphs[..=last]);
        let left = visible.iter().map(|g| g.x).fold(f32::INFINITY, f32::min);
        let right = visible.iter().map(|g| g.x + g.w).fold(0.0, f32::max);
        if left >= right {
            return;
        }

        let size = glyphs[0].font_size;
        let mut add = |top: f32, height: f32, color| {
            let top = pixel(baseline + size * top);
            self.rects.push(Rect {
                left: pixel(x + left),
                top,
                right: pixel(x + right),
                bottom: top + pixel(size * height).max(1),
                color,
            });
        };
        // Proportions that suit most fonts.
        if let Some(background) = background {
            add(-0.9, 1.15, background);
        }
        if underline {
            add(0.1, 0.06, style.color);
        }
        if line_through {
            add(-0.28, 0.06, style.color);
        }
        if overline {
            add(-0.9, 0.06, style.color);
        }
    }
}

impl InlineImage {
    /// How far the image with its margins goes above and below the baseline, in
    /// a line where text goes `text_above` and `text_below` it.
    fn extent(&self, style: &Style, scale: f32, text_above: f32, text_below: f32) -> (f32, f32) {
        let [margin_top, _, margin_bottom, _] = self.margin;
        let height = margin_top + self.height + margin_bottom;
        let above = match style.image_align {
            ImageAlign::Baseline => height + style.raise * scale,
            // Lowercase letters are about half an em high.
            ImageAlign::Middle => height / 2.0 + 0.25 * style.font_size * scale,
            ImageAlign::Top => text_above,
            ImageAlign::Bottom => height - text_below,
        };
        (above, height - above)
    }
}

impl Run {
    fn continues_with(&self, next: &Self) -> bool {
        self.color == next.color
            && self.font == next.font
            && self.size == next.size
            && self.weight == next.weight
            && self.flags == next.flags
            && self.baseline == next.baseline
    }
}

/// What decides the size of an image, inside a block that is `available` wide.
fn sizing(element: &Element, style: &Style, available: f32, scale: f32) -> Sizing {
    let horizontal = |length| match length {
        Length::Px(px) => px * scale,
        Length::Percent(part) => part * available,
    };
    // Percentages are of the height of the block, which depends on the image.
    let vertical = |length| match length {
        Length::Px(px) => Some(px * scale),
        Length::Percent(_) => None,
    };
    let pixels = |attribute: &str| match style::dimension(attribute)? {
        css::Length::Px(px) => Some(px),
        _ => None,
    };
    let width = element.attribute(&local_name!("width")).and_then(pixels);
    let height = element.attribute(&local_name!("height")).and_then(pixels);
    Sizing {
        width: style.width.map(horizontal),
        height: style.height.and_then(vertical),
        max_width: style.max_width.map(horizontal),
        max_height: style.max_height.and_then(vertical),
        ratio: width
            .zip(height)
            .map(|(width, height)| width / height)
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0),
        scale,
    }
}

/// The nearest whole pixel. Extreme sizes can add up to more than an `i32` holds,
/// so this keeps enough room to add and subtract.
pub(crate) fn pixel(position: f32) -> i32 {
    position.round().clamp(-MAX_POSITION, MAX_POSITION) as i32
}

/// The border on one `side` of the box `whole`.
fn border(whole: Rect, side: Side, width: i32, style: &Style) -> Rect {
    let color = if style.border_width(side) > 0.0 {
        style.border_color(side)
    } else {
        let without_style = style.border_without_style(side);
        without_style
            .and_then(|(_, color)| color)
            .unwrap_or(CONTROL_BORDER)
    };
    let mut rect = Rect { color, ..whole };
    match side {
        Side::Top => rect.bottom = rect.top + width,
        Side::Right => rect.left = rect.right - width,
        Side::Bottom => rect.top = rect.bottom - width,
        Side::Left => rect.right = rect.left + width,
    }
    rect
}

/// For text that is only a hint. It works on dark backgrounds, too.
fn faint(color: Color) -> Color {
    let alpha = u16::from(color.a()) * 3 / 5;
    Color::rgba(color.r(), color.g(), color.b(), alpha as u8)
}

/// In whole device pixels, and never so thin that it disappears. Form controls have a
/// border even without a style for it, as long as the page does not remove that: `none`
/// also sets the width back to what it is for everything else.
fn border_width(is_control: bool, style: &Style, side: Side, scale: f32) -> f32 {
    let width = match style.border_without_style(side) {
        Some((width, _)) if is_control => width,
        _ => style.border_width(side),
    };
    if width > 0.0 {
        (width * scale).floor().max(1.0)
    } else {
        0.0
    }
}

fn metrics(style: &Style, scale: f32) -> Metrics {
    // Zero is valid in CSS, but not for the text library.
    let line_height = (style.line_height() * scale).max(0.01);
    Metrics::new((style.font_size * scale).max(0.01), line_height)
}

fn attributes(style: &Style, scale: f32) -> Attrs<'_> {
    Attrs::new()
        .family(match &style.font_family {
            FontFamily::Serif => Family::Serif,
            FontFamily::SansSerif => Family::SansSerif,
            FontFamily::Monospace => Family::Monospace,
            FontFamily::Named(name) => Family::Name(name),
        })
        .weight(Weight(style.font_weight))
        .style(if style.italic {
            cosmic_text::Style::Italic
        } else {
            cosmic_text::Style::Normal
        })
        .metrics(metrics(style, scale))
}

/// The same with what form controls need.
fn span_attributes<'a>(span: &Span, style: &'a Style, scale: f32) -> Attrs<'a> {
    let mut attributes = attributes(style, scale);
    if let Some(part) = span.part {
        attributes = attributes.letter_spacing(part.room);
    }
    if span.frame.is_none() {
        return attributes;
    }
    let Metrics {
        font_size,
        line_height,
    } = metrics(style, scale);
    attributes.metrics(Metrics::new(
        font_size,
        line_height.max(BOX_LINE * font_size),
    ))
}

/// Makes the placeholder of an image as wide as the image.
fn image_attributes(image: &InlineImage) -> Attrs<'static> {
    let [_, right, _, left] = image.margin;
    let width = left + image.width + right;
    Attrs::new()
        .family(Family::Serif)
        .metrics(Metrics::new(IMAGE_FONT_SIZE, IMAGE_FONT_SIZE))
        .letter_spacing(width.max(0.0) / IMAGE_FONT_SIZE)
}

/// The text next to a list item, if any.
pub(crate) fn marker(style: ListStyle, ordinal: i32) -> Option<String> {
    let number = match style {
        ListStyle::None => return None,
        ListStyle::Disc => return Some("•".into()),
        ListStyle::Circle => return Some("◦".into()),
        ListStyle::Square => return Some("▪".into()),
        ListStyle::Decimal => None,
        ListStyle::LowerAlpha => alphabetic(ordinal),
        ListStyle::UpperAlpha => alphabetic(ordinal).map(|text| text.to_uppercase()),
        ListStyle::LowerRoman => roman(ordinal),
        ListStyle::UpperRoman => roman(ordinal).map(|text| text.to_uppercase()),
    };
    // Numbers that a system cannot express are written in decimal.
    Some(format!(
        "{}.",
        number.unwrap_or_else(|| ordinal.to_string())
    ))
}

/// a, b, …, z, aa, ab, …
fn alphabetic(ordinal: i32) -> Option<String> {
    let mut rest = u32::try_from(ordinal).ok().filter(|&n| n > 0)?;
    let mut letters = Vec::new();
    while rest > 0 {
        rest -= 1;
        letters.push(char::from(b'a' + (rest % 26) as u8));
        rest /= 26;
    }
    Some(letters.iter().rev().collect())
}

fn roman(ordinal: i32) -> Option<String> {
    const NUMERALS: [(i32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    if !(1..4000).contains(&ordinal) {
        return None;
    }
    let mut rest = ordinal;
    let mut text = String::new();
    for (value, numeral) in NUMERALS {
        while rest >= value {
            text.push_str(numeral);
            rest -= value;
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers() {
        let marker = |style, ordinal| marker(style, ordinal).unwrap();
        assert_eq!(marker(ListStyle::Decimal, -3), "-3.");
        assert_eq!(marker(ListStyle::LowerAlpha, 1), "a.");
        assert_eq!(marker(ListStyle::UpperAlpha, 28), "AB.");
        assert_eq!(marker(ListStyle::LowerAlpha, 0), "0.");
        assert_eq!(marker(ListStyle::LowerRoman, 1994), "mcmxciv.");
        assert_eq!(marker(ListStyle::UpperRoman, 4000), "4000.");
    }

    /// Lays out all of `html` in the font Ahem.
    fn lay_out(html: &str) -> Layout {
        let mut db = fontdb::Database::new();
        db.load_font_data(include_bytes!("../tests/fonts/Ahem.ttf").to_vec());
        db.set_serif_family("Ahem");
        let mut fonts = Fonts::new("en-US".into(), db);
        let dom = crate::html::parse(html.as_bytes()).unwrap();
        let content = Content {
            dom: &dom,
            styles: &Styles::new(&dom, &std::collections::HashMap::new(), &fonts),
            images: &Images::default(),
        };
        layout(content, &mut fonts, 800, 1.0)
    }

    #[test]
    fn many_images_in_one_paragraph_take_little_memory() {
        let layout = lay_out(&"<img src=a>".repeat(2000));
        assert_eq!(layout.images.len(), 2000);
        let spans = layout.checkpoints.iter().map(|c| c.position.spans.len());
        let spans: usize = spans.sum();
        assert!(spans <= 2000, "{spans}");
    }

    #[test]
    fn many_images_in_deep_blocks_take_little_memory() {
        let html = "<div>".repeat(500) + &"<p><img src=a>".repeat(500);
        let layout = lay_out(&html);
        assert_eq!(layout.images.len(), 500);
        let blocks = layout.checkpoints.iter().map(|c| c.position.blocks.len());
        let blocks: usize = blocks.sum();
        assert!(blocks <= 1 << 16, "{blocks}");
    }

    #[test]
    fn paragraphs_with_too_many_images_are_split() {
        let count = MAX_SPANS + 10;
        let layout = lay_out(&"<img src=a width=9 height=9>".repeat(count));
        assert_eq!(layout.images.len(), count);
        // The first one is the top of the page.
        assert_eq!(layout.paragraphs.len(), 3);
    }
}
