//! Works out where every glyph goes.
//!
//! Blocks are stacked from top to bottom. The text between two block boundaries
//! is one paragraph, wrapped to the width of the block it is in.

use std::ops::Range;

use cosmic_text::{Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, Weight, Wrap};
use html5ever::local_name;

use crate::dom::{Dom, NodeData, NodeId};
use crate::style::{Display, Style};

/// Line height relative to the font size.
const LINE_HEIGHT: f32 = 1.2;

/// A laid out document, in device pixels. Only what painting needs is kept;
/// the much larger shaping results are dropped line by line.
#[derive(Debug, Default)]
pub struct Layout {
    pub height: f32,
    /// From top to bottom.
    pub lines: Vec<Line>,
    glyphs: Vec<Glyph>,
}

#[derive(Debug)]
pub struct Line {
    pub top: f32,
    glyphs: Range<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Glyph {
    /// Which glyph to draw, in which font and size.
    pub key: CacheKey,
    pub x: i32,
    /// Position of the baseline.
    pub y: i32,
}

impl Layout {
    pub fn glyphs(&self, line: &Line) -> &[Glyph] {
        &self.glyphs[line.glyphs.start as usize..line.glyphs.end as usize]
    }
}

/// Lays out `dom` for a viewport of `width` device pixels, with `scale` device
/// pixels per CSS pixel.
pub fn layout(dom: &Dom, fonts: &mut FontSystem, width: u32, scale: f32) -> Layout {
    let mut buffer = Buffer::new_empty(Metrics::new(1.0, 1.0));
    buffer.set_wrap(Wrap::Word);
    let mut flow = Flow {
        fonts,
        buffer,
        scale,
        blocks: vec![Block {
            node: Dom::DOCUMENT,
            style: Style::INITIAL,
            x: 0.0,
            width: width as f32,
        }],
        text: String::new(),
        margin: 0.0,
        layout: Layout::default(),
    };

    // A loop rather than recursion: nesting depth is up to the page, and must
    // not be able to overflow the stack.
    let mut node = Dom::DOCUMENT;
    'document: loop {
        let enter = flow.open(dom, node);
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

    flow.layout.height += flow.margin;
    flow.layout.lines.shrink_to_fit();
    flow.layout.glyphs.shrink_to_fit();
    flow.layout
}

struct Flow<'a> {
    fonts: &'a mut FontSystem,
    buffer: Buffer,
    scale: f32,
    /// The blocks around the current position, innermost last.
    blocks: Vec<Block>,
    /// Text seen since the last block boundary, with whitespace collapsed.
    text: String,
    /// Space owed before the next line. Margins that meet share it: the largest wins.
    margin: f32,
    layout: Layout,
}

struct Block {
    node: NodeId,
    style: Style,
    x: f32,
    width: f32,
}

impl Flow<'_> {
    fn block(&self) -> &Block {
        self.blocks.last().expect("the document is never closed")
    }

    /// Returns whether the children of `node` should be laid out.
    fn open(&mut self, dom: &Dom, node: NodeId) -> bool {
        let element = match &dom.node(node).data {
            NodeData::Document => return true,
            NodeData::Comment => return false,
            NodeData::Text(text) => {
                self.push_text(text);
                return false;
            }
            NodeData::Element(element) => element,
        };
        if element.name.local == local_name!("br") {
            self.push_line_break();
            return false;
        }

        let parent = self.block();
        let style = Style::of(element, &parent.style);
        match style.display {
            Display::None => false,
            Display::Inline => true,
            Display::Block => {
                let left = style.margin_left * self.scale;
                let right = style.margin_right * self.scale;
                let block = Block {
                    node,
                    style,
                    x: parent.x + left,
                    width: (parent.width - left - right).max(0.0),
                };
                self.finish_paragraph();
                self.add_margin(style.margin_block);
                self.blocks.push(block);
                true
            }
        }
    }

    fn close(&mut self, node: NodeId) {
        if self.block().node != node {
            return;
        }
        self.finish_paragraph();
        if node != Dom::DOCUMENT {
            let margin = self.block().style.margin_block;
            self.add_margin(margin);
            self.blocks.pop();
        }
    }

    fn add_margin(&mut self, margin: f32) {
        self.margin = self.margin.max(margin * self.scale);
    }

    fn push_text(&mut self, text: &str) {
        for c in text.chars() {
            if !c.is_ascii_whitespace() {
                self.text.push(c);
            } else if !self.text.is_empty() && !self.text.ends_with([' ', '\n']) {
                self.text.push(' ');
            }
        }
    }

    fn push_line_break(&mut self) {
        if self.text.ends_with(' ') {
            self.text.pop();
        }
        self.text.push('\n');
    }

    fn finish_paragraph(&mut self) {
        if self.text.ends_with(' ') {
            self.text.pop();
        }
        if self.text.is_empty() {
            return;
        }
        // A line break at the very end does not start another line.
        if self.text.ends_with('\n') {
            self.text.pop();
        }

        let &Block {
            style, x, width, ..
        } = self.blocks.last().expect("the document is never closed");
        let font_size = style.font_size * self.scale;
        let weight = if style.bold {
            Weight::BOLD
        } else {
            Weight::NORMAL
        };
        self.buffer.set_metrics_and_size(
            Metrics::new(font_size, font_size * LINE_HEIGHT),
            Some(width),
            None,
        );
        self.buffer.set_text(
            &self.text,
            &Attrs::new().family(Family::Serif).weight(weight),
            Shaping::Advanced,
            None,
        );
        self.buffer.shape_until_scroll(self.fonts, false);
        self.text.clear();

        let top = self.layout.height + std::mem::take(&mut self.margin);
        for run in self.buffer.layout_runs() {
            let start = self.layout.glyphs.len() as u32;
            self.layout.glyphs.extend(run.glyphs.iter().map(|glyph| {
                let glyph = glyph.physical((x, top + run.line_y), 1.0);
                Glyph {
                    key: glyph.cache_key,
                    x: glyph.x,
                    y: glyph.y,
                }
            }));
            self.layout.lines.push(Line {
                top: top + run.line_top,
                glyphs: start..self.layout.glyphs.len() as u32,
            });
            self.layout.height = top + run.line_top + run.line_height;
        }
    }
}
