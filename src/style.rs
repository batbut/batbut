//! Works out the style of every element: which rules apply, in which order,
//! and what is inherited.
//!
//! Most elements on a page look like many others. Elements with the same parent
//! style and the same rules share one [`Style`], so a page needs a 4-byte id per
//! node and only a few dozen styles.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use cosmic_text::Color;
use html5ever::{LocalName, local_name, ns};

use crate::css::{
    self, Declaration, Declarations, Display, FontFamily, FontSize, FontWeight, LineHeight,
    ListStyle, Property, Side, TextAlign, TextDecoration, VerticalAlign, WhiteSpace, Wide,
};
use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::fonts::Fonts;
use crate::selector::{Key, Matcher, Selector};

/// Keeps a page from asking for glyphs that take gigabytes to draw.
const MAX_FONT_SIZE: f32 = 1000.0;
/// Monospace fonts look large next to others, so browsers show them at 13 instead
/// of 16 pixels. That stops as soon as a page sets a font size of its own.
const MONOSPACE_SCALE: f32 = 13.0 / 16.0;
/// Far beyond any real page, but small enough for exact pixel arithmetic.
pub(crate) const MAX_LENGTH: f32 = 1_000_000.0;
/// How much work it counts as if a rule applies to an element, because it has to
/// be sorted and remembered then.
const MATCH_WORK: usize = 10;

/// The values that layout and painting use. Lengths are in CSS pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub display: Display,
    /// Whether it has `position: absolute` or `fixed`.
    pub is_absolute: bool,
    pub floats: bool,
    /// Whether flex boxes in it are below each other.
    pub is_column: bool,
    /// On which sides there is a margin of unknown size.
    pub has_unclear_margin: [bool; 4],
    pub color: Color,
    pub background_color: Color,
    pub font_family: FontFamily,
    pub font_size: f32,
    /// Whether the font size is the default one or relative to it.
    default_size: bool,
    pub font_weight: u16,
    pub italic: bool,
    pub line_height: LineHeight<f32>,
    pub text_align: TextAlign,
    /// Includes the decoration of the elements around this one.
    pub text_decoration: TextDecoration,
    /// How far text is raised above the line it is in, for `<sup>` and `<sub>`.
    pub raise: f32,
    /// Where an image goes in the line it is in.
    pub image_align: ImageAlign,
    /// Whether it is only an empty place. What is inside can still be visible.
    pub is_hidden: bool,
    pub white_space: WhiteSpace,
    pub list_style: ListStyle,
    /// `None` is `auto`. In the order of [`Side::ALL`], like everything per side.
    pub margin: [Option<Length>; 4],
    pub padding: [Length; 4],
    pub border: [Border; 4],
    pub width: Option<Length>,
    pub max_width: Option<Length>,
    /// Only used for images.
    pub height: Option<Length>,
    pub max_height: Option<Length>,
    /// Whether `width` and `max_width` include padding and border.
    pub border_box: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Px(f32),
    /// Of the width of the containing block. 1.0 is 100%.
    Percent(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageAlign {
    Baseline,
    Middle,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Border {
    width: f32,
    visible: bool,
    /// `None` is the text color.
    color: Option<Color>,
}

const TRANSPARENT: Color = Color::rgba(0, 0, 0, 0);

impl Style {
    /// What the root of the document inherits from.
    pub const INITIAL: Self = Self {
        display: Display::Inline,
        is_absolute: false,
        floats: false,
        is_column: false,
        has_unclear_margin: [false; 4],
        color: Color::rgb(0, 0, 0),
        background_color: TRANSPARENT,
        font_family: FontFamily::Serif,
        font_size: 16.0,
        default_size: true,
        font_weight: 400,
        italic: false,
        line_height: LineHeight::Normal,
        text_align: TextAlign::Start,
        text_decoration: TextDecoration {
            underline: false,
            line_through: false,
            overline: false,
        },
        raise: 0.0,
        image_align: ImageAlign::Baseline,
        is_hidden: false,
        white_space: WhiteSpace::Normal,
        list_style: ListStyle::Disc,
        margin: [Some(Length::Px(0.0)); 4],
        padding: [Length::Px(0.0); 4],
        border: [Border {
            width: 3.0,
            visible: false,
            color: None,
        }; 4],
        width: None,
        max_width: None,
        height: None,
        max_height: None,
        border_box: false,
    };

    pub fn border_width(&self, side: Side) -> f32 {
        let border = &self.border[side as usize];
        if border.visible { border.width } else { 0.0 }
    }

    pub fn border_color(&self, side: Side) -> Color {
        self.border[side as usize].color.unwrap_or(self.color)
    }

    /// The width and color of a border that has no style, so that it is none. `None` if it
    /// has one, or if its width was not set or went back to what it is at first.
    pub fn border_without_style(&self, side: Side) -> Option<(f32, Option<Color>)> {
        let border = &self.border[side as usize];
        let is_set = border.width != Self::INITIAL.border[side as usize].width;
        (!border.visible && is_set).then_some((border.width, border.color))
    }

    /// The distance between lines of text in this style.
    pub fn line_height(&self) -> f32 {
        match self.line_height {
            LineHeight::Normal => self.font_size * 1.2,
            LineHeight::Factor(factor) => self.font_size * factor,
            LineHeight::Length(length) => length,
        }
    }

    /// A style with only the inherited properties of `parent`.
    fn inheriting(parent: &Self) -> Self {
        Self {
            color: parent.color,
            font_family: parent.font_family.clone(),
            font_size: parent.font_size,
            default_size: parent.default_size,
            font_weight: parent.font_weight,
            italic: parent.italic,
            line_height: parent.line_height,
            text_align: parent.text_align,
            is_hidden: parent.is_hidden,
            white_space: parent.white_space,
            list_style: parent.list_style,
            ..Self::INITIAL
        }
    }

    fn copy(&mut self, property: Property, from: &Self) {
        match property {
            Property::Display => self.display = from.display,
            Property::Position => self.is_absolute = from.is_absolute,
            Property::Float => self.floats = from.floats,
            Property::FlexDirection => self.is_column = from.is_column,
            Property::Color => self.color = from.color,
            Property::BackgroundColor => self.background_color = from.background_color,
            Property::FontFamily => self.font_family = from.font_family.clone(),
            Property::FontSize => {
                self.font_size = from.font_size;
                self.default_size = from.default_size;
            }
            Property::FontStyle => self.italic = from.italic,
            Property::FontWeight => self.font_weight = from.font_weight,
            Property::LineHeight => self.line_height = from.line_height,
            Property::TextAlign => self.text_align = from.text_align,
            Property::TextDecoration => self.text_decoration = from.text_decoration,
            Property::VerticalAlign => {
                self.raise = from.raise;
                self.image_align = from.image_align;
            }
            Property::Visibility => self.is_hidden = from.is_hidden,
            Property::WhiteSpace => self.white_space = from.white_space,
            Property::ListStyle => self.list_style = from.list_style,
            Property::Margin(side) => {
                let side = side as usize;
                self.margin[side] = from.margin[side];
                self.has_unclear_margin[side] = from.has_unclear_margin[side];
            }
            Property::Padding(side) => self.padding[side as usize] = from.padding[side as usize],
            Property::BorderWidth(side) => {
                self.border[side as usize].width = from.border[side as usize].width;
            }
            Property::BorderStyle(side) => {
                self.border[side as usize].visible = from.border[side as usize].visible;
            }
            Property::BorderColor(side) => {
                self.border[side as usize].color = from.border[side as usize].color;
            }
            Property::Width => self.width = from.width,
            Property::MaxWidth => self.max_width = from.max_width,
            Property::Height => self.height = from.height,
            Property::MaxHeight => self.max_height = from.max_height,
            Property::BoxSizing => self.border_box = from.border_box,
        }
    }
}

/// The style of every element in a document.
#[derive(Debug)]
pub struct Styles {
    /// For every node, its place in `styles`.
    ids: Vec<u32>,
    styles: Vec<Style>,
    /// Hidden elements that have something visible in them.
    with_visible: HashSet<NodeId>,
}

impl Styles {
    /// Applies the built-in stylesheet, `sheets` by the `<link>` they are for,
    /// every `<style>` and all `style` attributes.
    pub fn new(dom: &Dom, sheets: &HashMap<NodeId, String>, fonts: &Fonts) -> Self {
        let mut cascade = Cascade::new(dom, sheets, fonts);
        let mut ids = vec![0; dom.len()];
        let mut with_visible = HashSet::new();
        let mut next = Some(Dom::DOCUMENT);
        while let Some(node) = next {
            let mut visible = true;
            if let NodeData::Element(element) = &dom.node(node).data {
                let parent = dom.node(node).parent.expect("elements have a parent");
                let mut id = cascade.style(node, element, ids[parent.index()]);
                // Some pages hide everything until their script runs, and show it then.
                let is_page = dom
                    .node(parent)
                    .parent
                    .is_none_or(|node| node == Dom::DOCUMENT);
                if is_page && cascade.styles[id as usize].is_hidden {
                    let style = cascade.styles[id as usize].clone();
                    id = cascade.styles.len() as u32;
                    cascade.styles.push(Style {
                        is_hidden: false,
                        ..style
                    });
                }
                ids[node.index()] = id;
                visible = cascade.styles[id as usize].display != Display::None;
                if visible && !cascade.styles[id as usize].is_hidden {
                    let is_hidden =
                        |&node: &NodeId| cascade.styles[ids[node.index()] as usize].is_hidden;
                    let mut above = Some(parent).filter(is_hidden);
                    // For those that are known already, everything above them is, too.
                    while let Some(node) = above.filter(|&node| with_visible.insert(node)) {
                        above = dom.node(node).parent.filter(is_hidden);
                    }
                }
            }
            next = dom.next(node, visible);
        }
        Self {
            ids,
            styles: cascade.styles,
            with_visible,
        }
    }

    /// The style of an element. Not meaningful inside `display: none`.
    pub fn get(&self, node: NodeId) -> &Style {
        &self.styles[self.ids[node.index()] as usize]
    }

    /// Whether `node` and everything in it has `visibility: hidden`.
    pub fn is_invisible(&self, node: NodeId) -> bool {
        self.get(node).is_hidden && !self.with_visible.contains(&node)
    }

    /// Whether an element hides what is in it, apart from what is visible again.
    pub fn is_hidden_by_itself(&self, node: NodeId) -> bool {
        self.get(node).display == Display::None || self.is_invisible(node)
    }

    /// Whether `node` is not there for a person, and takes up no room either.
    pub fn is_missing(&self, node: NodeId) -> bool {
        let style = self.get(node);
        style.display == Display::None || (style.is_absolute && self.is_invisible(node))
    }

    /// How many different styles the document uses.
    pub fn distinct(&self) -> usize {
        self.styles.len()
    }
}

struct Cascade<'a> {
    matcher: Matcher<'a>,
    fonts: &'a Fonts,
    /// Font families looked up so far, `None` if not installed.
    families: HashMap<FontFamily, Option<FontFamily>>,
    rules: RuleSet,
    styles: Vec<Style>,
    /// Finds a style by its parent style followed by the blocks that apply to it.
    shared: HashMap<Vec<u32>, u32>,
    /// Font size of the root element, once known.
    rem: Option<f32>,
}

impl<'a> Cascade<'a> {
    fn new(dom: &'a Dom, sheets: &HashMap<NodeId, String>, fonts: &'a Fonts) -> Self {
        let mut room = css::MAX_PARTS;
        let mut rules = RuleSet::default();
        let built_in = css::parse_stylesheet(include_str!("ua.css"), &mut room);
        rules.add(built_in, false);

        for node in dom.page_nodes() {
            if let Some(css) = sheets.get(&node) {
                rules.add(css::parse_stylesheet(css, &mut room), true);
            } else if let NodeData::Element(element) = &dom.node(node).data
                && element.name.ns == ns!(html)
                && element.name.local == local_name!("style")
                && applies_to_screen(element)
            {
                rules.add(css::parse_stylesheet(&dom.text(node), &mut room), true);
            }
        }

        Self {
            matcher: Matcher::new(dom),
            fonts,
            families: HashMap::new(),
            rules,
            styles: vec![Style::INITIAL],
            shared: HashMap::new(),
            rem: None,
        }
    }

    fn style(&mut self, node: NodeId, element: &Element, parent: u32) -> u32 {
        let mut key = self.rules.matching(&mut self.matcher, node, element);
        key.insert(0, parent);

        let inline = element.attribute(&local_name!("style"));
        // The same attribute can be on many elements, if a tag is never closed.
        self.matcher.work(inline.map_or(0, attribute_work));
        let inline = inline
            .filter(|_| !self.matcher.is_exhausted())
            .map(css::parse_declarations);
        let hints = size_hints(element);
        let is_shared = inline.is_none() && hints.is_none();
        if is_shared && let Some(&id) = self.shared.get(&key) {
            return id;
        }

        let rules = key[1..]
            .iter()
            .map(|&block| &self.rules.blocks[block as usize]);
        let blocks: Vec<&Declarations> = hints.iter().chain(rules).chain(&inline).collect();
        let built_in = key[1..]
            .iter()
            .filter(|&&block| block < self.rules.built_in);
        let built_in = hints.iter().count() + built_in.count();
        for block in &blocks {
            let declarations = block.normal.iter().chain(&block.important);
            self.matcher
                .work(declarations.map(Declaration::parts).sum());
        }
        let style = compute(
            &self.styles[parent as usize],
            &blocks,
            built_in,
            self.rem,
            &mut |families| {
                families.iter().find_map(|family| {
                    if let Some(found) = self.families.get(family) {
                        return found.clone();
                    }
                    let found = self.fonts.find(family);
                    self.families.insert(family.clone(), found.clone());
                    found
                })
            },
        );
        if self.rem.is_none() {
            self.rem = Some(style.font_size);
        }

        let id = self.styles.len() as u32;
        self.styles.push(style);
        if is_shared {
            self.shared.insert(key, id);
        }
        id
    }
}

/// The `width` and `height` attributes of an image, which any CSS overrides.
fn size_hints(element: &Element) -> Option<Declarations> {
    if element.name.local != local_name!("img") {
        return None;
    }
    let width = element.attribute(&local_name!("width")).and_then(dimension);
    let height = element
        .attribute(&local_name!("height"))
        .and_then(dimension);
    let width = width.map(|width| Declaration::Width(Some(width)));
    let height = height.map(|height| Declaration::Height(Some(height)));
    let normal: Vec<_> = width.into_iter().chain(height).collect();
    (!normal.is_empty()).then_some(Declarations {
        normal,
        ..Declarations::default()
    })
}

/// Parses an attribute such as `100`, `100px` or `50%`.
pub(crate) fn dimension(value: &str) -> Option<css::Length> {
    let value = value.trim_ascii_start();
    let end = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let number: f32 = value[..end].parse().ok()?;
    Some(if value[end..].starts_with('%') {
        css::Length::Percent(number / 100.0)
    } else {
        css::Length::Px(number)
    })
}

/// How much work it is to read an attribute that has to be read from start to end.
/// This is enough for the largest documents, if they do not repeat it.
fn attribute_work(value: &str) -> usize {
    8 * value.len()
}

/// Whether the `media` attribute, if any, allows use on a screen.
pub(crate) fn applies_to_screen(element: &Element) -> bool {
    let media = element.attribute(&local_name!("media")).unwrap_or_default();
    css::applies_to_screens(media)
}

/// Applies `blocks`, least important first, on top of what `parent` passes on.
/// The first `built_in` of them are not from the page. `rem` is unknown only for the
/// root element itself.
fn compute(
    parent: &Style,
    blocks: &[&Declarations],
    built_in: usize,
    rem: Option<f32>,
    find_family: &mut dyn FnMut(&[FontFamily]) -> Option<FontFamily>,
) -> Style {
    let important = |is_layered| {
        let blocks = blocks
            .iter()
            .filter(move |block| block.is_layered == is_layered);
        blocks.flat_map(|block| &block.important)
    };
    let declarations = || {
        let normal = blocks.iter().flat_map(|block| &block.normal);
        normal.chain(important(false)).chain(important(true))
    };
    let initial = Style::INITIAL;
    let reverts =
        |declaration: &Declaration| matches!(declaration, Declaration::Wide(_, Wide::Revert));
    let reverted = declarations().any(reverts).then(|| {
        compute(
            parent,
            &blocks[..built_in],
            built_in,
            rem,
            &mut *find_family,
        )
    });
    let source = |property: Property, wide| match wide {
        Wide::Inherit => parent,
        Wide::Unset if property.is_inherited() => parent,
        Wide::Revert => reverted.as_ref().unwrap_or(&initial),
        Wide::Initial | Wide::Unset => &initial,
    };
    let mut style = Style::inheriting(parent);

    // Everything else can be relative to the font size, so that comes first.
    for declaration in declarations() {
        match declaration {
            &Declaration::FontSize(size) => {
                (style.font_size, style.default_size) = match size {
                    FontSize::Keyword(size) => (size, true),
                    FontSize::Scale(scale) => (parent.font_size * scale, parent.default_size),
                    FontSize::Length(css::Length::Percent(part)) => {
                        (parent.font_size * part, parent.default_size)
                    }
                    FontSize::Length(css::Length::Em(value)) => {
                        (parent.font_size * value, parent.default_size)
                    }
                    // The usual reason to make the text around it too small to see
                    // is to close gaps.
                    FontSize::Unclear if style.font_size <= 1.0 => {
                        (rem.unwrap_or(Style::INITIAL.font_size), false)
                    }
                    FontSize::Unclear => (style.font_size, style.default_size),
                    FontSize::Length(length) => {
                        let rem = rem.unwrap_or(Style::INITIAL.font_size);
                        (px(length, parent.font_size, rem), false)
                    }
                };
            }
            &Declaration::Wide(property @ (Property::FontSize | Property::FontFamily), wide) => {
                style.copy(property, source(property, wide))
            }
            Declaration::FontFamily(families) => {
                if let Some(family) = find_family(families) {
                    style.font_family = family;
                }
            }
            _ => {}
        }
    }
    if style.default_size {
        let is_monospace = |style: &Style| style.font_family == FontFamily::Monospace;
        match (is_monospace(parent), is_monospace(&style)) {
            (false, true) => style.font_size *= MONOSPACE_SCALE,
            (true, false) => style.font_size /= MONOSPACE_SCALE,
            _ => {}
        }
    }
    style.font_size = style.font_size.clamp(0.0, MAX_FONT_SIZE);

    let em = style.font_size;
    let rem = rem.unwrap_or(em);
    let length = |length: css::Length| match length {
        css::Length::Percent(part) => Length::Percent(part.clamp(-MAX_LENGTH, MAX_LENGTH)),
        length => Length::Px(px(length, em, rem)),
    };
    for declaration in declarations() {
        match declaration {
            Declaration::FontSize(_)
            | Declaration::FontFamily(_)
            | Declaration::Wide(Property::FontSize | Property::FontFamily, _) => {}
            &Declaration::Wide(property, wide) => style.copy(property, source(property, wide)),
            &Declaration::Display(display) => style.display = display,
            &Declaration::Color(color) => style.color = color,
            // `color` may still change, so `currentColor` has to wait.
            Declaration::BackgroundColor(_) => {}
            &Declaration::Italic(italic) => style.italic = italic,
            &Declaration::FontWeight(weight) => {
                style.font_weight = match weight {
                    FontWeight::Absolute(weight) => weight,
                    FontWeight::Bolder => match parent.font_weight {
                        ..350 => 400,
                        350..550 => 700,
                        weight => weight.max(900),
                    },
                    FontWeight::Lighter => match parent.font_weight {
                        ..550 => parent.font_weight.min(100),
                        550..750 => 400,
                        _ => 700,
                    },
                };
            }
            &Declaration::LineHeight(height) => {
                style.line_height = match height {
                    LineHeight::Normal => LineHeight::Normal,
                    LineHeight::Factor(factor) => LineHeight::Factor(factor.min(MAX_LENGTH)),
                    LineHeight::Length(css::Length::Percent(part)) => {
                        LineHeight::Length((em * part).min(MAX_LENGTH))
                    }
                    LineHeight::Length(length) => LineHeight::Length(px(length, em, rem)),
                };
            }
            &Declaration::TextAlign(align) => style.text_align = align,
            &Declaration::TextDecoration(decoration) => style.text_decoration = decoration,
            &Declaration::VerticalAlign(align) => {
                style.image_align = match align {
                    VerticalAlign::Middle => ImageAlign::Middle,
                    VerticalAlign::Top => ImageAlign::Top,
                    VerticalAlign::Bottom => ImageAlign::Bottom,
                    _ => ImageAlign::Baseline,
                };
                style.raise = match align {
                    VerticalAlign::Super => parent.font_size / 3.0,
                    VerticalAlign::Sub => parent.font_size / -5.0,
                    // Of the line height, which may still change.
                    VerticalAlign::Length(css::Length::Percent(part)) => 1.2 * em * part,
                    VerticalAlign::Length(length) => px(length, em, rem),
                    _ => 0.0,
                };
            }
            &Declaration::Hidden(is_hidden) => style.is_hidden = is_hidden,
            &Declaration::WhiteSpace(white_space) => style.white_space = white_space,
            &Declaration::ListStyle(list_style) => style.list_style = list_style,
            &Declaration::Margin(side, margin) => {
                style.margin[side as usize] = margin.map(length);
                style.has_unclear_margin[side as usize] = false;
            }
            &Declaration::Padding(side, padding) => style.padding[side as usize] = length(padding),
            &Declaration::BorderWidth(side, width) => {
                style.border[side as usize].width = px(width, em, rem);
            }
            &Declaration::BorderStyle(side, visible) => {
                style.border[side as usize].visible = visible;
            }
            &Declaration::BorderColor(side, color) => style.border[side as usize].color = color,
            &Declaration::Position(is_absolute) => style.is_absolute = is_absolute,
            &Declaration::Float(floats) => style.floats = floats,
            &Declaration::Column(is_column) => style.is_column = is_column,
            &Declaration::UnclearMargin(side, is_unclear) => {
                style.has_unclear_margin[side as usize] = is_unclear;
            }
            &Declaration::Width(width) => style.width = width.map(length),
            &Declaration::MaxWidth(width) => style.max_width = width.map(length),
            &Declaration::Height(height) => style.height = height.map(length),
            &Declaration::MaxHeight(height) => style.max_height = height.map(length),
            &Declaration::BorderBox(border_box) => style.border_box = border_box,
        }
    }
    for declaration in declarations() {
        match declaration {
            Declaration::BackgroundColor(color) => {
                style.background_color = color.unwrap_or(style.color);
            }
            &Declaration::Wide(property @ Property::BackgroundColor, wide) => {
                style.copy(property, source(property, wide));
            }
            _ => {}
        }
    }

    // These are not inherited, but still affect the text of everything inside.
    style.text_decoration.underline |= parent.text_decoration.underline;
    style.text_decoration.line_through |= parent.text_decoration.line_through;
    style.text_decoration.overline |= parent.text_decoration.overline;
    style.raise += parent.raise;
    style
}

/// Converts anything but a percentage, which callers handle first.
fn px(length: css::Length, em: f32, rem: f32) -> f32 {
    let px = match length {
        css::Length::Px(value) => value,
        css::Length::Em(value) => value * em,
        css::Length::Rem(value) => value * rem,
        css::Length::Percent(_) => 0.0,
    };
    px.clamp(-MAX_LENGTH, MAX_LENGTH)
}

/// All rules of a page, grouped by what they need to match. Looking only at the
/// groups an element is in saves trying every rule on every element.
#[derive(Default)]
struct RuleSet {
    blocks: Vec<Declarations>,
    /// How many of them are not from the page.
    built_in: u32,
    entries: Vec<Entry>,
    by_id: HashMap<Box<str>, Vec<u32>>,
    by_class: HashMap<Box<str>, Vec<u32>>,
    by_tag: HashMap<LocalName, Vec<u32>>,
    other: Vec<u32>,
}

/// Where a rule is from. Later ones beat those before them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    BuiltIn,
    /// The page, in an `@layer`. The order of the layers does not count yet.
    Layer,
    Page,
}

/// One selector of a rule.
struct Entry {
    selectors: Rc<Vec<Selector>>,
    /// Its place among them.
    selector: u32,
    origin: Origin,
    block: u32,
}

impl Entry {
    fn selector(&self) -> &Selector {
        &self.selectors[self.selector as usize]
    }
}

impl RuleSet {
    fn add(&mut self, rules: Vec<css::Rule>, from_page: bool) {
        for rule in rules {
            let block = self.blocks.len() as u32;
            let origin = match (from_page, rule.declarations.is_layered) {
                (false, _) => Origin::BuiltIn,
                (true, true) => Origin::Layer,
                (true, false) => Origin::Page,
            };
            self.blocks.push(rule.declarations);
            for (place, selector) in rule.selectors.iter().enumerate() {
                if selector.is_never {
                    continue;
                }
                let entry = self.entries.len() as u32;
                match selector.key() {
                    Key::Id(id) => self.by_id.entry(id.into()).or_default(),
                    Key::Class(class) => self.by_class.entry(class.into()).or_default(),
                    Key::Tag(tag) => self.by_tag.entry(tag.clone()).or_default(),
                    Key::Any => &mut self.other,
                }
                .push(entry);
                self.entries.push(Entry {
                    selectors: rule.selectors.clone(),
                    selector: place as u32,
                    origin,
                    block,
                });
            }
        }
        if !from_page {
            self.built_in = self.blocks.len() as u32;
        }
    }

    /// The blocks that apply to an element, least important first. Only those of
    /// the built-in stylesheet once the page took too much work.
    fn matching(&self, matcher: &mut Matcher, node: NodeId, element: &Element) -> Vec<u32> {
        let id = element
            .attribute(&local_name!("id"))
            .and_then(|id| self.by_id.get(id));
        // Each of them is looked up, and the same long list can be on many elements.
        for name in [local_name!("id"), local_name!("class")] {
            matcher.work(element.attribute(&name).map_or(0, attribute_work));
        }
        let classes = (!matcher.is_exhausted()).then(|| element.classes());
        let classes = classes
            .into_iter()
            .flatten()
            .filter_map(|class| self.by_class.get(class));
        let tag = self.by_tag.get(&element.name.local);

        let groups = id.into_iter().chain(classes).chain(tag);
        let mut matching = Vec::new();
        for group in groups.chain([&self.other]) {
            for &index in group {
                let entry = &self.entries[index as usize];
                // The built-in ones come first.
                if entry.origin > Origin::BuiltIn && matcher.is_exhausted() {
                    break;
                }
                if entry.selector().matches(matcher, node) {
                    matcher.work(MATCH_WORK);
                    let order = (entry.origin, entry.selector().specificity, index);
                    matching.push((order, entry.block));
                }
            }
        }
        // A rule can match in several ways, as in `p, .a, p:first-child`. Only the
        // most important one counts.
        matching.sort_unstable_by_key(|&(order, block)| (block, Reverse(order)));
        matching.dedup_by_key(|&mut (_, block)| block);
        matching.sort_unstable();
        matching.into_iter().map(|(_, block)| block).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html;
    use cosmic_text::fontdb;

    fn styles(page: &str) -> (Dom, Styles) {
        let fonts = Fonts::new("en-US".into(), fontdb::Database::new());
        let dom = html::parse(page.as_bytes()).unwrap();
        let styles = Styles::new(&dom, &HashMap::new(), &fonts);
        (dom, styles)
    }

    /// The style of the element with id `x`.
    fn style(page: &str) -> Style {
        let (dom, styles) = styles(page);
        let mut next = Some(Dom::DOCUMENT);
        while let Some(node) = next {
            if let NodeData::Element(element) = &dom.node(node).data
                && element.attribute(&local_name!("id")) == Some("x")
            {
                return styles.get(node).clone();
            }
            next = dom.next(node, true);
        }
        panic!("no #x in {page}");
    }

    fn color(page: &str) -> [u8; 4] {
        style(page).color.as_rgba()
    }

    const RED: [u8; 4] = [255, 0, 0, 255];

    #[test]
    fn more_specific_rules_win_then_later_ones() {
        assert_eq!(
            color("<style>.a{color:red} p{color:blue}</style><p class=a id=x>"),
            RED
        );
        assert_eq!(
            color("<style>p{color:blue} p{color:red}</style><p id=x>"),
            RED
        );
        assert_eq!(
            color("<style>#x{color:blue}</style><p id=x style='color:red'>"),
            RED
        );
    }

    #[test]
    fn important_beats_everything_else() {
        let page = "<style>p{color:red!important} #x{color:blue}</style>\
            <p id=x style='color:green'>";
        assert_eq!(color(page), RED);
    }

    #[test]
    fn page_rules_beat_the_built_in_stylesheet() {
        // `a:link` is more specific than `a`, but built in.
        assert_eq!(color("<style>a{color:red}</style><a href=x id=x>"), RED);
    }

    #[test]
    fn inheritance() {
        let page = "<div style='color:red; margin:5px; border:1px solid'><p><b id=x>";
        let style = style(page);
        assert_eq!(style.color.as_rgba(), RED);
        assert_eq!(style.margin[0], Some(Length::Px(0.0)));
        assert_eq!(style.border_width(Side::Top), 0.0);
        assert_eq!(style.font_weight, 700);
    }

    #[test]
    fn wide_keywords() {
        let page = |css| format!("<div style='color:red; margin:5px'><p id=x style='{css}'>");
        assert_eq!(
            style(&page("margin: inherit")).margin[1],
            Some(Length::Px(5.0))
        );
        assert_eq!(color(&page("color: initial")), [0, 0, 0, 255]);
        assert_eq!(color(&page("color: unset")), RED);
        assert_eq!(style(&page("display: unset")).display, Display::Inline);
    }

    #[test]
    fn relative_units() {
        let page = "<style>html{font-size:10px} div{font-size:2em}</style>\
            <div><p id=x style='font-size:150%; padding:2em 1rem 10% 3px; line-height:1.5'>";
        let style = style(page);
        assert_eq!(style.font_size, 30.0);
        assert_eq!(
            style.padding,
            [
                Length::Px(60.0),
                Length::Px(10.0),
                Length::Percent(0.1),
                Length::Px(3.0)
            ]
        );
        assert_eq!(style.line_height(), 45.0);
    }

    #[test]
    fn current_color_uses_the_final_color() {
        let page = "<p id=x style='background:currentColor; border:1px solid; color:red'>";
        let style = style(page);
        assert_eq!(style.background_color.as_rgba(), RED);
        assert_eq!(style.border_color(Side::Left).as_rgba(), RED);
    }

    #[test]
    fn monospace_is_smaller_unless_the_page_sets_a_size() {
        let size = |page| style(page).font_size;
        assert_eq!(size("<code id=x>"), 13.0);
        assert_eq!(size("<pre><code id=x>"), 13.0);
        assert_eq!(size("<h1><code id=x>"), 26.0);
        assert_eq!(size("<pre><p id=x style='font-family:serif'>"), 16.0);
        assert_eq!(size("<body style='font-size:16px'><code id=x>"), 16.0);
        assert_eq!(size("<code id=x style='font-size:14px'>"), 14.0);
    }

    #[test]
    fn missing_fonts_fall_through_to_the_next() {
        let style = style("<p id=x style='font-family: Nope, \"No way\", monospace, serif'>");
        assert_eq!(style.font_family, FontFamily::Monospace);
    }

    #[test]
    fn similar_elements_share_a_style() {
        let page = format!("<ul>{}</ul>", "<li class=a>text <b>bold</b>".repeat(1000));
        let (_, styles) = styles(&page);
        // Initial, html, head, body, ul, li and b.
        assert_eq!(styles.distinct(), 7);
    }

    #[test]
    fn only_built_in_rules_are_left_after_too_much_work() {
        let html = "<style>p{color:red; display:inline} b{color:red}</style><p><b>x";
        let dom = html::parse(html.as_bytes()).unwrap();
        let fonts = Fonts::new("en-US".into(), fontdb::Database::new());
        let sheets = HashMap::new();
        let style = |is_exhausted, name| {
            let mut cascade = Cascade::new(&dom, &sheets, &fonts);
            if is_exhausted {
                cascade.matcher.exhaust();
            }
            let (node, element) = dom
                .page_nodes()
                .find_map(|node| match &dom.node(node).data {
                    NodeData::Element(element) if &*element.name.local == name => {
                        Some((node, element))
                    }
                    _ => None,
                })
                .unwrap();
            let id = cascade.style(node, element, 0);
            cascade.styles[id as usize].clone()
        };
        assert_eq!(style(false, "p").color.as_rgba(), RED);
        assert_eq!(style(false, "p").display, Display::Inline);
        assert_eq!(style(true, "p").color, Style::INITIAL.color);
        assert_eq!(style(true, "p").display, Display::Block);
        assert_eq!(style(true, "b").font_weight, 700);
        // The contents of a stylesheet are never shown.
        assert_eq!(style(true, "style").display, Display::None);
    }

    #[test]
    fn looking_for_fonts_is_work() {
        let fonts = Fonts::new("en-US".into(), fontdb::Database::new());
        let work = |family: &str| {
            let html = format!("<style>p{{font-family:{family}}}</style><p>");
            let dom = html::parse(html.as_bytes()).unwrap();
            let mut cascade = Cascade::new(&dom, &HashMap::new(), &fonts);
            let node = dom.page_nodes().last().unwrap();
            let NodeData::Element(element) = &dom.node(node).data else {
                panic!("the last node is not <p>");
            };
            cascade.style(node, element, 0);
            cascade.matcher.work_done()
        };
        assert_eq!(work(&["a"; 50].join(",")), work("a") + 49);
        assert_eq!(work(&"a".repeat(6400)), work("a") + 100);
    }

    #[test]
    fn long_stylesheets_are_read_to_the_end() {
        let css = "b { margin: 0 } ".repeat(5000) + "p { color: red }";
        assert_eq!(color(&format!("<style>{css}</style><p id=x>")), RED);
    }

    #[test]
    fn blocks_that_always_apply_are_read() {
        let color = |css: &str| {
            let style = style(&format!("<style>{css}</style><p id=x class=a>"));
            (style.color.r(), style.color.b())
        };
        let rule = "p { color: #f00 }";
        for (block, applies) in [
            ("@layer", true),
            ("@layer a.b", true),
            ("@layer a; @layer a", true),
            ("@media all", true),
            ("@media only screen", true),
            ("@media print, SCREEN", true),
            ("@media not print", true),
            ("@media", true),
            ("@media print", false),
            ("@media not all", false),
            ("@media screen and (min-width: 1px)", false),
            ("@media (min-width: 1px)", false),
            (
                "@supports (display: grid) and (not (-moz-appearance: none))",
                true,
            ),
            ("@supports (--a: b) or (-ms-ime-align: auto)", true),
            ("@supports not (display: grid)", false),
            ("@supports selector(a > b)", true),
            ("@supports selector(:unknown)", false),
            ("@supports font-tech(a)", false),
            ("@supports ((((display: flex))))", true),
            ("@supports display: flex", false),
            ("@container (width > 1px)", false),
            ("@layer { @media all { @supports (a: b)", true),
        ] {
            let end = "}".repeat(block.matches('{').count());
            let css = format!("{block} {{ {rule} }} {end} b {{ color: blue }}");
            assert_eq!(color(&css).0 == 255, applies, "{block}");
        }
        // What is not in a layer is more important, whatever comes last.
        let css = "p { color: #00f } @layer { .a { color: #f00 } }";
        assert_eq!(color(css), (0, 255));
        let css = "@layer { .a { color: #f00 } p { color: #00f } }";
        assert_eq!(color(css), (255, 0));
        for deep in ["@layer{", "@supports (", "@supports (a:b){"] {
            let css = deep.repeat(50_000) + rule;
            assert_eq!(color(&css), (0, 0));
        }
    }

    #[test]
    fn rules_inside_of_others_are_read() {
        let body = "<div class=a id=i><p id=x class=b></div>";
        for (css, applies) in [
            (".a { p { color: #f00 } }", true),
            (".a { .b { color: #f00 } }", true),
            (".a { > p { color: #f00 } }", true),
            (".a { > .c { color: #f00 } }", false),
            (".b { .a & { color: #f00 } }", true),
            (".b { &.a { color: #f00 } }", false),
            (".c, .b { &:first-child { color: #f00 } }", true),
            (".a { .c, & .b { color: #f00 } }", true),
            (".a { & { p { color: #f00 } } }", true),
            (".b { @media screen { color: #f00 } }", true),
            (".b { @media print { color: #f00 } }", false),
            (".b { @supports (a: b) { & { color: #f00 } } }", true),
            (".a { @layer { .b { color: #f00 } } }", true),
            (".b { &:hover { top: 0 } color: #f00 }", true),
            (".b { &:hover { color: #f00 } }", false),
            (".b { *zoom: 1; color: #f00 }", true),
            (".b { a:hover { top: 0 } color: #f00; b { } }", true),
            ("& { .b { color: #f00 } }", true),
            // As important as the most important one around it.
            ("#i, .c { p { color: #f00 } } .a .b { color: #00f }", true),
        ] {
            let style = style(&format!("<style>{css}</style>{body}"));
            assert_eq!(style.color.r() == 255, applies, "{css}");
        }
        for deep in ["a{", "a,b{", "&{", "@media all{"] {
            let css = deep.repeat(50_000);
            style(&format!("<style>{css}</style>{body}"));
        }
        // Every level doubles the number of ways to match.
        let css = "p, p {".repeat(15) + "&, & { color: #f00 }";
        style(&format!("<style>{css}</style><p id=x>"));
        let many = format!("<style>{css}</style>{}", "<p id=x>".repeat(1000));
        style(&many);
    }

    #[test]
    fn the_address_can_point_to_an_element() {
        let page = "<style>p:target { color: #f00 } p:not(:target) { color: #00f }</style>\
            <p id=x>";
        for (target, red) in [(Some("x"), 255), (Some("y"), 0), (None, 0)] {
            let mut dom = html::parse(page.as_bytes()).unwrap();
            dom.target = target.map(str::to_owned);
            let fonts = Fonts::new("en-US".into(), fontdb::Database::new());
            let styles = Styles::new(&dom, &HashMap::new(), &fonts);
            let node = dom.page_nodes().last().unwrap();
            assert_eq!(styles.get(node).color.r(), red, "{target:?}");
        }
    }

    #[test]
    fn values_that_are_not_supported_do_not_hide_text() {
        let size = |css: &str| {
            let page = format!("<div style='font-size: 0'><p id=x style='{css}'>");
            style(&page).font_size
        };
        for css in ["font-size: clamp(1rem, 2vw, 2rem)", "font-size: 2vw"] {
            assert_eq!(size(css), 16.0, "{css}");
        }
        assert_eq!(size("font-size: 0vw"), 0.0);
        assert_eq!(size(""), 0.0);
        let margins = |css: &str| {
            let style = style(&format!("<p id=x style='margin: 1px; {css}'>"));
            (style.margin[0], style.has_unclear_margin)
        };
        let old = Some(Length::Px(1.0));
        assert_eq!(margins("margin: var(--a)"), (old, [true; 4]));
        let css = "margin: 0 calc(-1 * var(--a)) 0 calc(var(--a) * 2)";
        let sides = [false, false, false, true];
        assert_eq!(margins(css), (Some(Length::Px(0.0)), sides));
        assert_eq!(margins("margin: var(--a); margin: 2px").1, [false; 4]);
    }

    #[test]
    fn a_page_can_go_back_to_the_built_in_style() {
        let display = |css: &str| style(&format!("<style>{css}</style><p id=x class=a>")).display;
        let hidden = "p { display: none }";
        for value in ["revert", "revert-layer", "-webkit-box", "block flow"] {
            let css = format!("{hidden} .a {{ display: {value} }}");
            assert!(display(&css).is_block(), "{value}");
        }
        for css in [
            "@layer { p { display: none !important } } p { display: block !important }",
            "p { display: none !important } @layer { p { display: block } }",
        ] {
            assert_eq!(display(css), Display::None, "{css}");
        }
    }

    #[test]
    fn media_attributes_are_read_like_media_rules() {
        for (media, applies) in [
            ("screen, projection", true),
            ("ONLY screen", true),
            ("not print", true),
            (" ", true),
            ("print", false),
            ("(min-width: 1px)", false),
        ] {
            let page = format!("<style media='{media}'>p {{ color: #f00 }}</style><p id=x>");
            assert_eq!(style(&page).color.r() == 255, applies, "{media}");
        }
    }

    #[test]
    fn rules_inside_of_others_do_not_add_up() {
        let start = std::time::Instant::now();
        let many = vec!["a"; 10_000].join(",");
        for css in [
            // Each of these is about all the ones around it.
            format!("a{{{}color:red{}", "&&&&&&&&&&{".repeat(12), "}".repeat(13)),
            format!(
                "{}{{{}}}",
                vec!["a:hover"; 100_000].join(","),
                "b{}".repeat(3000)
            ),
            format!("{many}{{{}}}", "@media{color:red}".repeat(8000)),
            format!("{many}{{{}}}", "&{color:red}".repeat(8000)),
            // And these can be read again and again.
            format!("p{{{}!x}}", "background:a{}".repeat(20_000)),
            format!("p{{{}!x}}", "font:1px a{}".repeat(20_000)),
            format!("p{{{}}}", "font-family:a{}".repeat(20_000)),
        ] {
            let dom = crate::html::parse(format!("<style>{css}</style><p>x").as_bytes()).unwrap();
            let sheets = HashMap::new();
            let _ = Styles::new(&dom, &sheets, &Fonts::none());
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn long_attributes_on_many_elements_end() {
        for attribute in [
            format!("style='{}'", "a:b;".repeat(100_000)),
            format!("class='{}'", "a ".repeat(200_000)),
            format!("id='{}'", "a".repeat(400_000)),
        ] {
            let page = format!("<p><b {attribute}>{}", "<p>x".repeat(3000));
            let start = std::time::Instant::now();
            let (_, styles) = styles(&page);
            assert!(styles.distinct() > 0);
            assert!(start.elapsed() < std::time::Duration::from_secs(20));
        }
    }

    #[test]
    fn rules_that_match_twice_count_once() {
        let many = "p, .a, ".repeat(5000);
        let names = "a, ".repeat(20_000);
        let page = format!(
            "<style>{many} .a {{ font-family: {names} serif; color: red }} p {{ color: blue }}\
             .a {{ font-size: 9px }}</style><p id=x class='a a a'>"
        );
        let start = std::time::Instant::now();
        let style = style(&page);
        // 10 000 times 20 000 names would take minutes.
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!((style.font_size, style.color), (9.0, Color::rgb(255, 0, 0)));
    }

    #[test]
    fn styles_inside_media_queries_and_for_print_are_ignored() {
        let page = "<style>p{color:red} @media print{p{color:blue}}</style>\
            <style media=print>p{color:blue}</style><p id=x>";
        assert_eq!(color(page), RED);
    }
}
