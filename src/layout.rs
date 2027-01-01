//! Works out where every box and glyph goes.
//!
//! Blocks are stacked from top to bottom. The text between two block boundaries
//! is one paragraph, wrapped to the width of the block it is in.
//!
//! Shaping text is by far the most expensive step of showing a page, and most of
//! a long page is never looked at. So layout stops below what is visible, and
//! picks up from there when needed.

use std::collections::HashSet;
use std::ops::Range;

use cosmic_text::{
    Align, Attrs, Buffer, CacheKey, CacheKeyFlags, Color, Family, LayoutGlyph, Metrics, Shaping,
    Weight, Wrap, fontdb,
};
use html5ever::{LocalName, local_name};

use crate::css::{self, Display, FontFamily, ListStyle, Side, TextAlign, TextDecoration};
use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::fonts::Fonts;
use crate::images::{self, Image, Images, Sizing};
use crate::style::{self, ImageAlign, Length, Style, Styles};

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
const ZERO_WIDTH_SPACE: char = '\u{200B}';

/// Stands in for an image between text. This is what Unicode has it for.
const IMAGE: char = '\u{FFFC}';
/// Font size of [`IMAGE`]: too small to see, because the space for the image is
/// added as letter spacing.
const IMAGE_FONT_SIZE: f32 = 0.01;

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
    /// Background of the inline elements around the text.
    background: Option<Color>,
    /// Set if this is not text but an image.
    image: Option<InlineImage>,
}

impl Span {
    /// Whether both are text in the same style.
    fn looks_like(&self, other: &Self, styles: &Styles) -> bool {
        self.image.is_none()
            && other.image.is_none()
            && std::ptr::eq(styles.get(self.element), styles.get(other.element))
            && self.background == other.background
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
        let enter = self.open(node);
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

    /// Returns whether the children of `node` should be laid out.
    fn open(&mut self, node: NodeId) -> bool {
        let element = match &self.dom.node(node).data {
            NodeData::Document => return true,
            NodeData::Comment => return false,
            NodeData::Text(text) => {
                let parent = self.dom.node(node).parent;
                self.push_text(parent.expect("text has a parent"), text);
                return false;
            }
            NodeData::Element(element) => element,
        };
        let style = self.styles.get(node);
        if style.display != Display::None && element.name.local == local_name!("br") {
            self.push_newline();
            self.end_span(node);
            if self.layout.position.text.len() > MAX_PIECE {
                self.lay_out_paragraph();
            }
            return false;
        }
        if style.display != Display::None && element.name.local == local_name!("img") {
            self.open_image(node, element, style);
            return false;
        }
        match style.display {
            Display::None => false,
            display if display.is_inline() => true,
            _ => {
                self.open_block(node, element, style, None);
                true
            }
        }
    }

    fn open_image(&mut self, node: NodeId, element: &Element, style: &Style) {
        let is_tiny = |name: &LocalName| {
            let side = element.attribute(name).and_then(style::dimension);
            matches!(side, Some(css::Length::Px(..=1.0)))
        };
        if is_tiny(&local_name!("width")) && is_tiny(&local_name!("height")) {
            return; // Only there to see who reads the page.
        }

        let is_block = style.display.is_block();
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
            self.push_text(node, text);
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
            self.layout.images.push(ImageBox {
                node,
                left,
                top,
                width,
                height,
                sizing,
            });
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
        let border = |side| border_width(style, side, scale);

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
        let edge = border_width(style, Side::Bottom, scale)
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

    /// The background and borders that `node` has, as the side they are on.
    fn decorations(&self, node: NodeId, style: &Style) -> impl Iterator<Item = Option<Side>> {
        let background = (style.background_color.a() > 0
            && self.layout.position.canvas != Some(node))
        .then_some(None);
        let borders = Side::ALL
            .into_iter()
            .filter(|&side| style.border_width(side) > 0.0)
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
            let mut rect = whole;
            if let Some(side) = side {
                let width = border_width(style, side, self.layout.position.scale) as i32;
                rect.color = style.border_color(side);
                match side {
                    Side::Top => rect.bottom = rect.top + width,
                    Side::Right => rect.left = rect.right - width,
                    Side::Bottom => rect.top = rect.bottom - width,
                    Side::Left => rect.right = rect.left + width,
                }
            }
            self.layout.rects[first + i] = rect;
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
        }
        self.layout.height
    }

    /// Adds text that is directly in `element`.
    fn push_text(&mut self, element: NodeId, text: &str) {
        let style = self.styles.get(element);
        if style.font_size == 0.0 {
            return;
        }

        for c in text.chars() {
            let position = &mut self.layout.position;
            let length = position.text.len();
            if length > 2 * MAX_PARAGRAPH || (length > MAX_PARAGRAPH && position.pending_space) {
                self.end_span(element);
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
                    self.end_span(element);
                    self.lay_out_paragraph();
                }
            } else if c.is_ascii_whitespace() && style.white_space.collapses_spaces() {
                let at_start = position.text.is_empty() || position.text.ends_with('\n');
                if !at_start && !position.pending_space {
                    position.text.push(' ');
                    position.pending_space = true;
                }
            } else {
                position.text.push(c);
                position.pending_space = false;
            }
        }
        self.end_span(element);
    }

    fn push_newline(&mut self) {
        let position = &mut self.layout.position;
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
        let position = &mut self.layout.position;
        position.text.push(IMAGE);
        position.pending_space = false;
        position.spans.push(Span {
            end: position.text.len(),
            content: position.content..position.content + 1,
            element,
            background: None,
            image: Some(image),
        });
    }

    /// Marks the text since the previous span as being directly in `element`.
    fn end_span(&mut self, element: NodeId) {
        let block = self.block().node;
        let Position { text, spans, .. } = &self.layout.position;
        let (start, end) = (spans.last().map_or(0, |span| span.end), text.len());
        if start == end {
            return;
        }

        let mut background = None;
        let mut node = element;
        while node != block && background.is_none() {
            let color = self.styles.get(node).background_color;
            background = (color.a() > 0).then_some(color);
            let parent = self.dom.node(node).parent;
            node = parent.expect("blocks contain their text");
        }

        let position = &mut self.layout.position;
        let before = position.content;
        position.content += without_spaces(&position.text[start..end]);
        let span = Span {
            end,
            content: before..position.content,
            element,
            background,
            image: None,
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
                image: None,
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
                None => attributes(styles.get(span.element), scale),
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
                let baseline = baseline - style.raise * scale;
                let ends_line = glyphs.as_ptr_range().end == line.glyphs.as_ptr_range().end;
                let line_text = ends_line.then_some(line.text);
                self.decorate(style, span.background, glyphs, line_text, x, baseline);
                for glyph in glyphs {
                    self.push_glyph(glyph, first_run, style.color, x, baseline);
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

/// In whole device pixels, and never so thin that it disappears.
fn border_width(style: &Style, side: Side, scale: f32) -> f32 {
    let width = style.border_width(side);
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
