//! Works out where every box and glyph goes.
//!
//! Blocks are stacked from top to bottom. The text between two block boundaries
//! is one paragraph, wrapped to the width of the block it is in.

use std::ops::Range;

use cosmic_text::{
    Align, Attrs, Buffer, CacheKey, CacheKeyFlags, Color, Family, FontSystem, LayoutGlyph, Metrics,
    Shaping, Weight, Wrap, fontdb,
};
use html5ever::local_name;

use crate::css::{Display, FontFamily, ListStyle, Side, TextAlign, TextDecoration};
use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::style::{Length, Style, Styles};

/// A laid out document, in device pixels. Only what painting needs is kept;
/// the much larger shaping results are dropped paragraph by paragraph.
#[derive(Debug)]
pub struct Layout {
    pub height: f32,
    /// Color behind everything, also where there is no content.
    pub background: Color,
    /// Backgrounds, borders and text decorations, in painting order.
    pub rects: Vec<Rect>,
    /// From top to bottom.
    pub lines: Vec<Line>,
    runs: Vec<Run>,
    glyphs: Vec<Glyph>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub color: Color,
}

/// A line of text, or the marker of a list item.
#[derive(Debug)]
pub struct Line {
    pub top: f32,
    runs: Range<u32>,
}

/// Glyphs in a line that only differ in shape and horizontal position.
#[derive(Clone, Debug)]
pub struct Run {
    pub color: Color,
    font: fontdb::ID,
    size: f32,
    weight: Weight,
    flags: CacheKeyFlags,
    baseline: f32,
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

/// Lays out `dom` for a viewport of `width` device pixels, with `scale` device
/// pixels per CSS pixel.
pub fn layout(
    dom: &Dom,
    styles: &Styles,
    fonts: &mut FontSystem,
    width: u32,
    scale: f32,
) -> Layout {
    let initial = Style::INITIAL;
    let canvas = canvas(dom, styles);
    let mut flow = Flow {
        dom,
        styles,
        fonts,
        buffer: Buffer::new_empty(Metrics::new(1.0, 1.0)),
        scale,
        canvas,
        blocks: vec![Block {
            node: Dom::DOCUMENT,
            style: &initial,
            outer: (0.0, width as f32),
            x: 0.0,
            width: width as f32,
            top: Some(0.0),
            rects: 0,
            next_ordinal: 1,
            marker: None,
        }],
        text: String::new(),
        spans: Vec::new(),
        pending_space: false,
        margin: Margin::default(),
        layout: Layout {
            height: 0.0,
            background: canvas.map_or(Color::rgba(0, 0, 0, 0), |node| {
                styles.get(node).background_color
            }),
            rects: Vec::new(),
            lines: Vec::new(),
            runs: Vec::new(),
            glyphs: Vec::new(),
        },
    };

    // A loop rather than recursion: nesting depth is up to the page, and must
    // not be able to overflow the stack.
    let mut node = Dom::DOCUMENT;
    'document: loop {
        let enter = flow.open(node);
        if let Some(child) = dom.node(node).first_child.filter(|_| enter) {
            node = child;
            continue;
        }
        loop {
            flow.close(node);
            if let Some(next) = dom.node(node).next_sibling {
                node = next;
                break;
            }
            match dom.node(node).parent {
                Some(parent) => node = parent,
                None => break 'document,
            }
        }
    }

    let mut layout = flow.layout;
    layout.height += flow.margin.size();
    layout.rects.shrink_to_fit();
    layout.lines.shrink_to_fit();
    layout.runs.shrink_to_fit();
    layout.glyphs.shrink_to_fit();
    layout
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

struct Flow<'a> {
    dom: &'a Dom,
    styles: &'a Styles,
    fonts: &'a mut FontSystem,
    buffer: Buffer,
    scale: f32,
    canvas: Option<NodeId>,
    /// The blocks around the current position, innermost last.
    blocks: Vec<Block<'a>>,
    /// Text seen since the last block boundary.
    text: String,
    spans: Vec<Span<'a>>,
    /// Whether `text` ends with a space that goes away at the end of a line.
    pending_space: bool,
    /// Space owed before the next content.
    margin: Margin,
    layout: Layout,
}

struct Block<'a> {
    node: NodeId,
    style: &'a Style,
    /// Left edge and width including padding and border.
    outer: (f32, f32),
    /// Left edge and width of the content.
    x: f32,
    width: f32,
    /// Top edge. Unknown until there is content, because the margins of
    /// everything before that end up above this block.
    top: Option<f32>,
    /// Where this block's background and borders go in the list of rects.
    rects: usize,
    /// Number of the next list item in here.
    next_ordinal: i32,
    /// Shown next to the first line.
    marker: Option<String>,
}

/// Part of a paragraph in one style. It starts where the one before it ends.
struct Span<'a> {
    end: usize,
    style: &'a Style,
    /// Background of the inline elements around the text.
    background: Option<Color>,
}

/// Margins that touch overlap instead of adding up.
#[derive(Default)]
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
    fn block(&mut self) -> &mut Block<'a> {
        self.blocks.last_mut().expect("the document stays open")
    }

    /// Returns whether the children of `node` should be laid out.
    fn open(&mut self, node: NodeId) -> bool {
        let element = match &self.dom.node(node).data {
            NodeData::Document => return true,
            NodeData::Comment => return false,
            NodeData::Text(text) => {
                self.push_text(node, text);
                return false;
            }
            NodeData::Element(element) => element,
        };
        let style = self.styles.get(node);
        if style.display != Display::None && element.name.local == local_name!("br") {
            self.push_line_break(style);
            return false;
        }
        match style.display {
            Display::None => false,
            Display::Inline => true,
            Display::Block | Display::ListItem => {
                self.open_block(node, element, style);
                true
            }
        }
    }

    fn open_block(&mut self, node: NodeId, element: &Element, style: &'a Style) {
        self.finish_paragraph();

        let scale = self.scale;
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
        let mut width = style.width.map(content_width);
        if let Some(max) = style.max_width.map(content_width)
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
            style,
            outer: (left, width + edges),
            x: left + border(Side::Left) + padding_left,
            width,
            top: None,
            rects: self.layout.rects.len(),
            next_ordinal: start.unwrap_or(1),
            marker,
        };
        self.blocks.push(block);

        // Parents are painted before their children, so the place for this
        // block's rects is taken now and filled in once its height is known.
        let count = self.decorations(node, style).count();
        self.layout.rects.extend(std::iter::repeat_n(
            Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
                color: Color::rgba(0, 0, 0, 0),
            },
            count,
        ));

        self.margin.add(margin_top);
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

        let style = self.block().style;
        let containing_width = self.blocks[self.blocks.len() - 2].width;
        let scale = self.scale;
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

        let block = self.blocks.pop().expect("checked above");
        if let Some(top) = block.top {
            self.fill_rects(&block, top);
        }
        self.margin
            .add(style.margin[Side::Bottom as usize].map_or(0.0, resolve));
    }

    /// The background and borders that `node` has, as the side they are on.
    fn decorations(&self, node: NodeId, style: &'a Style) -> impl Iterator<Item = Option<Side>> {
        let background =
            (style.background_color.a() > 0 && self.canvas != Some(node)).then_some(None);
        let borders = Side::ALL
            .into_iter()
            .filter(|&side| style.border_width(side) > 0.0)
            .map(Some);
        background.into_iter().chain(borders)
    }

    fn fill_rects(&mut self, block: &Block<'a>, top: f32) {
        let style = block.style;
        let whole = Rect {
            left: block.outer.0.round() as i32,
            top: top.round() as i32,
            right: (block.outer.0 + block.outer.1).round() as i32,
            bottom: self.layout.height.round() as i32,
            color: style.background_color,
        };
        let sides: Vec<_> = self.decorations(block.node, style).collect();
        for (i, side) in sides.into_iter().enumerate() {
            let mut rect = whole;
            if let Some(side) = side {
                let width = border_width(style, side, self.scale) as i32;
                rect.color = style.border_color(side);
                match side {
                    Side::Top => rect.bottom = rect.top + width,
                    Side::Right => rect.left = rect.right - width,
                    Side::Bottom => rect.top = rect.bottom - width,
                    Side::Left => rect.right = rect.left + width,
                }
            }
            self.layout.rects[block.rects + i] = rect;
        }
    }

    /// Adds the margin collected so far, because content follows that it cannot
    /// collapse through. Returns where that content starts.
    fn commit_margin(&mut self) -> f32 {
        self.layout.height += std::mem::take(&mut self.margin).size();
        for block in self.blocks.iter_mut().rev() {
            if block.top.is_some() {
                break;
            }
            block.top = Some(self.layout.height);
        }
        self.layout.height
    }

    fn push_text(&mut self, node: NodeId, text: &str) {
        let parent = self.dom.node(node).parent.expect("text has a parent");
        let style = self.styles.get(parent);
        if style.font_size == 0.0 {
            return;
        }

        for c in text.chars() {
            if c == '\n' && style.white_space.keeps_newlines() {
                self.push_newline();
            } else if c.is_ascii_whitespace() && style.white_space.collapses_spaces() {
                let at_start = self.text.is_empty() || self.text.ends_with('\n');
                if !at_start && !self.pending_space {
                    self.text.push(' ');
                    self.pending_space = true;
                }
            } else {
                self.text.push(c);
                self.pending_space = false;
            }
        }
        self.end_span(style, parent);
    }

    fn push_line_break(&mut self, style: &'a Style) {
        self.push_newline();
        let block = self.block().node;
        self.end_span(style, block);
    }

    fn push_newline(&mut self) {
        if std::mem::take(&mut self.pending_space) {
            self.text.pop();
        }
        self.text.push('\n');
    }

    /// Marks the text since the previous span as being in `style`. `parent` is
    /// the element the text is in.
    fn end_span(&mut self, style: &'a Style, parent: NodeId) {
        let end = self.text.len();
        if end == self.spans.last().map_or(0, |span| span.end) {
            return;
        }

        let block = self.block().node;
        let mut background = None;
        let mut node = parent;
        while node != block && background.is_none() {
            let color = self.styles.get(node).background_color;
            background = (color.a() > 0).then_some(color);
            node = self
                .dom
                .node(node)
                .parent
                .expect("blocks contain their text");
        }

        match self.spans.last_mut() {
            Some(last) if std::ptr::eq(last.style, style) && last.background == background => {
                last.end = end;
            }
            _ => self.spans.push(Span {
                end,
                style,
                background,
            }),
        }
    }

    fn finish_paragraph(&mut self) {
        if std::mem::take(&mut self.pending_space) {
            self.text.pop();
        }
        if !self.text.is_empty() {
            self.lay_out_paragraph();
        }
    }

    fn lay_out_paragraph(&mut self) {
        // A line break at the very end does not start another line.
        if self.text.ends_with('\n') {
            self.text.pop();
        }
        let top = self.commit_margin();
        let scale = self.scale;
        let &mut Block {
            style, x, width, ..
        } = self.block();

        self.buffer
            .set_metrics_and_size(metrics(style, scale), Some(width), None);
        self.buffer.set_wrap(if style.white_space.wraps() {
            Wrap::Word
        } else {
            Wrap::None
        });
        let mut start = 0;
        let spans = self.spans.iter().enumerate().map(|(i, span)| {
            // Spaces at the end may have been removed after the span was made.
            let end = span.end.min(self.text.len());
            let text = &self.text[start.min(end)..end];
            start = end;
            (text, attributes(span.style, scale).metadata(i))
        });
        self.buffer.set_rich_text(
            spans,
            &attributes(style, scale),
            Shaping::Advanced,
            match style.text_align {
                TextAlign::Start => None,
                TextAlign::Left => Some(Align::Left),
                TextAlign::Right => Some(Align::Right),
                TextAlign::Center => Some(Align::Center),
                TextAlign::Justify => Some(Align::Justified),
            },
        );
        self.buffer.shape_until_scroll(self.fonts, false);

        let first_baseline = self.buffer.layout_runs().next().map(|run| run.line_y);
        if let Some(baseline) = first_baseline {
            self.place_markers(top, top + baseline);
        }
        self.layout.place(&self.buffer, &self.spans, x, top, scale);
        self.text.clear();
        self.spans.clear();
    }

    /// Puts the markers of list items that start here to the left of their first line.
    fn place_markers(&mut self, top: f32, baseline: f32) {
        for block in &mut self.blocks {
            let Some(marker) = block.marker.take() else {
                continue;
            };
            let style = block.style;
            let mut buffer = Buffer::new_empty(metrics(style, self.scale));
            buffer.set_text(
                &marker,
                &attributes(style, self.scale),
                Shaping::Advanced,
                None,
            );
            buffer.shape_until_scroll(self.fonts, false);
            let Some(run) = buffer.layout_runs().next() else {
                continue;
            };
            let gap = style.font_size * self.scale * 0.5;
            let x = block.x - gap - run.line_w;
            let span = Span {
                end: marker.len(),
                style,
                background: None,
            };
            let height = self.layout.height;
            self.layout
                .place(&buffer, &[span], x, baseline - run.line_y, self.scale);
            self.layout.height = height;
            if let Some(line) = self.layout.lines.last_mut() {
                // Keeps the lines sorted even if the marker is taller than the text.
                line.top = top;
            }
        }
    }
}

impl Layout {
    /// Adds the lines in `buffer` with their top left corner at `x` and `top`.
    fn place(&mut self, buffer: &Buffer, spans: &[Span], x: f32, top: f32, scale: f32) {
        for line in buffer.layout_runs() {
            let first_run = self.runs.len();
            let baseline = top + line.line_y;
            for glyphs in line.glyphs.chunk_by(|a, b| a.metadata == b.metadata) {
                let span = &spans[glyphs[0].metadata];
                let baseline = baseline - span.style.raise * scale;
                let ends_line = glyphs.as_ptr_range().end == line.glyphs.as_ptr_range().end;
                self.decorate(span, glyphs, ends_line.then_some(line.text), x, baseline);
                for glyph in glyphs {
                    self.push_glyph(glyph, first_run, span.style.color, x, baseline);
                }
            }
            self.lines.push(Line {
                top: top + line.line_top,
                runs: first_run as u32..self.runs.len() as u32,
            });
            self.height = top + line.line_top + line.line_height;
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
        span: &Span,
        glyphs: &[LayoutGlyph],
        line_text: Option<&str>,
        x: f32,
        baseline: f32,
    ) {
        let TextDecoration {
            underline,
            line_through,
        } = span.style.text_decoration;
        if span.background.is_none() && !underline && !line_through {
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
            let top = (baseline + size * top).round() as i32;
            self.rects.push(Rect {
                left: (x + left).round() as i32,
                top,
                right: (x + right).round() as i32,
                bottom: top + (size * height).round().max(1.0) as i32,
                color,
            });
        };
        // Proportions that suit most fonts.
        if let Some(background) = span.background {
            add(-0.9, 1.15, background);
        }
        if underline {
            add(0.1, 0.06, span.style.color);
        }
        if line_through {
            add(-0.28, 0.06, span.style.color);
        }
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

/// The text next to a list item, if any.
fn marker(style: ListStyle, ordinal: i32) -> Option<String> {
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
}
