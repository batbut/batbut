//! Parses stylesheets into rules and typed declarations.
//!
//! Anything that is not understood is skipped the way CSS asks for: an unknown
//! property or value drops that declaration, an unknown selector drops the rule.

use std::rc::Rc;

use cosmic_text::Color;
use cssparser::color::{parse_hash_color, parse_named_color};
use cssparser::{
    AtRuleParser, CowRcStr, DeclarationParser, ParseError, Parser, ParserState,
    QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, StyleSheetParser, Token,
    match_ignore_ascii_case, parse_important,
};

use crate::selector::{self, Selector};

pub(crate) type Result<T> = std::result::Result<T, ParseError<()>>;

/// How many conditions and declarations all stylesheets of a page can have
/// together. That is several MB of normal CSS, but one of them can also be written
/// in 2 bytes, and then takes a hundred times as much in memory.
pub const MAX_PARTS: usize = 500_000;
/// The same for a `style` attribute, which is not kept.
const MAX_INLINE_PARTS: usize = 10_000;
/// How deep blocks such as `@layer` and `@supports` can be inside each other.
const MAX_DEPTH: u32 = 16;
/// More fonts than this in one list are a mistake.
const MAX_FAMILIES: usize = 100;

#[derive(Debug)]
pub struct Rule {
    /// Shared with the rules inside of it.
    pub selectors: Rc<Vec<Selector>>,
    pub declarations: Declarations,
}

#[derive(Debug, Default)]
pub struct Declarations {
    pub normal: Vec<Declaration>,
    pub important: Vec<Declaration>,
    /// Whether they are in an `@layer`. All others beat them, except for those that
    /// are important, where it is the other way around.
    pub is_layered: bool,
}

/// A longhand property with a value as written, before inheritance.
#[derive(Clone, Debug, PartialEq)]
pub enum Declaration {
    /// `inherit`, `initial` or `unset`.
    Wide(Property, Wide),
    Display(Display),
    Color(Color),
    /// `None` is `currentColor`.
    BackgroundColor(Option<Color>),
    FontFamily(Rc<[FontFamily]>),
    FontSize(FontSize),
    Italic(bool),
    FontWeight(FontWeight),
    LineHeight(LineHeight<Length>),
    TextAlign(TextAlign),
    TextDecoration(TextDecoration),
    VerticalAlign(VerticalAlign),
    /// Whether it is only an empty place.
    Hidden(bool),
    WhiteSpace(WhiteSpace),
    ListStyle(ListStyle),
    /// `None` is `auto`.
    Margin(Side, Option<Length>),
    Padding(Side, Length),
    BorderWidth(Side, Length),
    /// Whether the border is drawn at all; every line style is drawn solid.
    BorderStyle(Side, bool),
    /// `None` is `currentColor`.
    BorderColor(Side, Option<Color>),
    /// `None` is `auto`.
    /// Whether it is taken out of the lines and blocks around it.
    Position(bool),
    /// Whether it floats to one side. It is not moved there yet.
    Float(bool),
    /// Whether flex boxes are below each other.
    Column(bool),
    /// Whether there is a margin of some size. The one from before stays.
    UnclearMargin(Side, bool),
    Width(Option<Length>),
    /// `None` is `none`.
    MaxWidth(Option<Length>),
    /// `None` is `auto`.
    Height(Option<Length>),
    /// `None` is `none`.
    MaxHeight(Option<Length>),
    /// Whether `width` includes padding and border.
    BorderBox(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Property {
    Display,
    Position,
    Float,
    FlexDirection,
    Color,
    BackgroundColor,
    FontFamily,
    FontSize,
    FontStyle,
    FontWeight,
    LineHeight,
    TextAlign,
    TextDecoration,
    VerticalAlign,
    Visibility,
    WhiteSpace,
    ListStyle,
    Margin(Side),
    Padding(Side),
    BorderWidth(Side),
    BorderStyle(Side),
    BorderColor(Side),
    Width,
    MaxWidth,
    Height,
    MaxHeight,
    BoxSizing,
}

impl Declaration {
    /// How much it counts towards [`MAX_PARTS`], and as work each time it is used.
    pub fn parts(&self) -> usize {
        match self {
            // Each font is looked up by its name.
            Self::FontFamily(families) => families.iter().map(FontFamily::parts).sum(),
            _ => 1,
        }
    }
}

impl Property {
    pub fn is_inherited(self) -> bool {
        matches!(
            self,
            Self::Color
                | Self::FontFamily
                | Self::FontSize
                | Self::FontStyle
                | Self::FontWeight
                | Self::LineHeight
                | Self::TextAlign
                | Self::Visibility
                | Self::WhiteSpace
                | Self::ListStyle
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wide {
    Inherit,
    Initial,
    Unset,
    /// As if the page had said nothing.
    Revert,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Top,
    Right,
    Bottom,
    Left,
}

impl Side {
    pub const ALL: [Self; 4] = [Self::Top, Self::Right, Self::Bottom, Self::Left];
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Px(f32),
    Em(f32),
    Rem(f32),
    /// 1.0 is 100%.
    Percent(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    /// Like `Inline`, until they have a layout of their own.
    InlineBlock,
    InlineFlex,
    /// Like `Block`, until tables, flex boxes and grids have a layout of their own.
    TableCell,
    Flex,
    Block,
    ListItem,
    Inline,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FontFamily {
    Serif,
    SansSerif,
    Monospace,
    Named(Rc<str>),
}

impl FontFamily {
    fn parts(&self) -> usize {
        match self {
            Self::Named(name) => 1 + name.len() / selector::BYTES_PER_STEP,
            _ => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FontSize {
    /// A name such as `medium`, in pixels.
    Keyword(f32),
    Length(Length),
    /// Relative to the parent.
    Scale(f32),
    /// Written in a way that is not supported, such as with `calc()`.
    Unclear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontWeight {
    Absolute(u16),
    Bolder,
    Lighter,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LineHeight<L> {
    Normal,
    /// Relative to the font size of each element that inherits it.
    Factor(f32),
    Length(L),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Start,
    Left,
    Right,
    Center,
    Justify,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextDecoration {
    pub underline: bool,
    pub line_through: bool,
    pub overline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VerticalAlign {
    Baseline,
    Sub,
    Super,
    Middle,
    Top,
    Bottom,
    /// Above the baseline.
    Length(Length),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhiteSpace {
    Normal,
    NoWrap,
    Pre,
    PreWrap,
    PreLine,
}

impl WhiteSpace {
    pub fn collapses_spaces(self) -> bool {
        matches!(self, Self::Normal | Self::NoWrap | Self::PreLine)
    }

    pub fn keeps_newlines(self) -> bool {
        matches!(self, Self::Pre | Self::PreWrap | Self::PreLine)
    }

    pub fn wraps(self) -> bool {
        !matches!(self, Self::NoWrap | Self::Pre)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListStyle {
    None,
    Disc,
    Circle,
    Square,
    Decimal,
    LowerAlpha,
    UpperAlpha,
    LowerRoman,
    UpperRoman,
}

/// Parses rules with at most `room` parts, and lowers that by how many there are.
/// Once there is no room, all rules are invalid.
pub fn parse_stylesheet(css: &str, room: &mut usize) -> Vec<Rule> {
    let mut input = Parser::new(css);
    let parser = RuleParser {
        room,
        is_layered: false,
        depth: 0,
        parent: None,
    };
    rules(&mut input, parser)
}

fn rules(input: &mut Parser, mut parser: RuleParser) -> Vec<Rule> {
    let items = StyleSheetParser::new(input, &mut parser).flatten();
    let rules = items.map(|item| match item {
        Item::Rules(rules) => rules,
        Item::Declarations(..) => Vec::new(),
    });
    rules.flatten().collect()
}

/// Parses the contents of a `style` attribute.
pub fn parse_declarations(css: &str) -> Declarations {
    let mut room = MAX_INLINE_PARTS;
    let mut parser = RuleParser {
        room: &mut room,
        is_layered: false,
        // Only declarations can be in there.
        depth: MAX_DEPTH,
        parent: None,
    };
    body(&mut Parser::new(css), &mut parser).0
}

/// Parses what is between the braces of a rule: its declarations, and the rules
/// inside of it.
fn body(input: &mut Parser, parser: &mut RuleParser) -> (Declarations, Vec<Rule>) {
    let mut result = Declarations {
        is_layered: parser.is_layered,
        ..Declarations::default()
    };
    let mut rules = Vec::new();
    let mut items = RuleBodyParser::new(input, parser);
    while let Some(item) = items.next() {
        let (declarations, important) = match item {
            Ok(Item::Declarations(declarations, important)) => (declarations, important),
            Ok(Item::Rules(inside)) => {
                rules.extend(inside);
                continue;
            }
            Err(_) => continue,
        };
        let room = &mut *items.parser.room;
        let parts: usize = declarations.iter().map(Declaration::parts).sum();
        if parts > *room {
            *room = 0;
            break;
        }
        *room -= parts;
        if important {
            result.important.extend(declarations);
        } else {
            result.normal.extend(declarations);
        }
    }
    (result, rules)
}

/// Something in a stylesheet or a rule.
enum Item {
    /// What one written declaration expands to, and whether it is `!important`.
    Declarations(Vec<Declaration>, bool),
    Rules(Vec<Rule>),
}

struct RuleParser<'a> {
    room: &'a mut usize,
    is_layered: bool,
    depth: u32,
    /// The selectors of the rule around this one.
    parent: Option<Rc<Vec<Selector>>>,
}

impl RuleParser<'_> {
    /// Parses what is inside of a block for `selectors`.
    fn block(
        &mut self,
        selectors: Rc<Vec<Selector>>,
        is_layered: bool,
        input: &mut Parser,
    ) -> Vec<Rule> {
        let mut parser = RuleParser {
            room: self.room,
            is_layered,
            depth: self.depth + 1,
            parent: Some(selectors.clone()),
        };
        let (declarations, rules) = body(input, &mut parser);
        let mut all = vec![Rule {
            selectors,
            declarations,
        }];
        all.extend(rules);
        all
    }
}

impl<'i> QualifiedRuleParser<'i> for RuleParser<'_> {
    type Prelude = Vec<Selector>;
    type QualifiedRule = Item;
    type Error = ();

    fn parse_prelude(&mut self, input: &mut Parser<'i>) -> Result<Vec<Selector>> {
        match &self.parent {
            _ if self.depth >= MAX_DEPTH => unexpected(),
            Some(parent) => selector::parse_nested_list(input, self.room, parent),
            None => selector::parse_list(input, self.room),
        }
    }

    fn parse_block(
        &mut self,
        selectors: Vec<Selector>,
        _start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<Item> {
        let rules = self.block(Rc::new(selectors), self.is_layered, input);
        Ok(Item::Rules(rules))
    }
}

/// Reads the rules in blocks that always apply. Those that depend on the size of the
/// window are not supported yet and skipped as a whole, like all other at-rules.
impl<'i> AtRuleParser<'i> for RuleParser<'_> {
    /// Whether it is an `@layer`.
    type Prelude = bool;
    type AtRule = Item;
    type Error = ();

    fn parse_prelude(&mut self, name: CowRcStr<'i>, input: &mut Parser<'i>) -> Result<bool> {
        let (is_layer, applies) = match_ignore_ascii_case! { &name,
            "layer" => {
                selector::skip(input);
                (true, true)
            },
            "media" => (false, is_for_screens(input)?),
            "supports" => (false, is_supported(input, 0)?),
            _ => (false, false),
        };
        match applies && self.depth < MAX_DEPTH {
            true => Ok(is_layer),
            false => unexpected(),
        }
    }

    fn parse_block(
        &mut self,
        is_layer: bool,
        _start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<Item> {
        let is_layered = self.is_layered || is_layer;
        if let Some(parent) = self.parent.clone() {
            // Each of these blocks is another rule for all of them.
            let room = self.room.checked_sub(parent.len());
            *self.room = room.unwrap_or(0);
            if room.is_none() {
                return unexpected();
            }
            return Ok(Item::Rules(self.block(parent, is_layered, input)));
        }
        let parser = RuleParser {
            room: self.room,
            is_layered,
            depth: self.depth + 1,
            parent: None,
        };
        Ok(Item::Rules(rules(input, parser)))
    }
}

/// Whether a `media` attribute allows the use on all screens.
pub fn applies_to_screens(media: &str) -> bool {
    is_for_screens(&mut Parser::new(media)).unwrap_or(false)
}

/// Whether a list of media queries has one for all screens, whatever their size.
fn is_for_screens(input: &mut Parser) -> Result<bool> {
    if input.is_exhausted() {
        return Ok(true);
    }
    let queries = input.parse_comma_separated(|input| -> Result<bool> {
        let word = |input: &mut Parser| input.expect_ident().map(|word| word.to_ascii_lowercase());
        let mut kind = input.try_parse(word).unwrap_or_default();
        let is_not = kind == "not";
        if is_not || kind == "only" {
            kind = input.try_parse(word).unwrap_or_default();
        }
        // Anything after that is a condition.
        let is_all = input.is_exhausted();
        selector::skip(input);
        Ok(is_all
            && match &*kind {
                "all" | "screen" => !is_not,
                "print" | "speech" => is_not,
                _ => false,
            })
    })?;
    Ok(queries.contains(&true))
}

/// Whether browsers that people use know what an `@supports` asks for. Most pages
/// ask before they use something that is not new anymore, so what does not work here
/// is skipped one by one.
fn is_supported(input: &mut Parser, depth: u32) -> Result<bool> {
    let is_not = input.try_parse(|input| input.expect_ident_matching("not"));
    let mut result = is_part_supported(input, depth)? != is_not.is_ok();
    while let Ok(word) = input.try_parse(|input| input.expect_ident().cloned()) {
        let next = is_part_supported(input, depth)?;
        result = match_ignore_ascii_case! { &word,
            "and" => result && next,
            "or" => result || next,
            _ => return unexpected(),
        };
    }
    input.expect_exhausted()?;
    Ok(result)
}

fn is_part_supported(input: &mut Parser, depth: u32) -> Result<bool> {
    if depth >= MAX_DEPTH {
        return unexpected();
    }
    match input.next()?.clone() {
        Token::ParenthesisBlock => input.parse_nested_block(|input| {
            let declaration = input.try_parse(|input| -> Result<bool> {
                let name = input.expect_ident()?.to_ascii_lowercase();
                input.expect_colon()?;
                let value = input.try_parse(|input| input.expect_ident().cloned());
                let value = value.map_or(String::new(), |value| value.to_ascii_lowercase());
                let others = ["-moz-", "-ms-", "-o-", "-apple-", "-webkit-touch-callout"];
                let is_other = |text: &str| others.iter().any(|other| text.starts_with(other));
                Ok(!is_other(&name) && !is_other(&value))
            });
            match declaration {
                Ok(is_known) => {
                    selector::skip(input);
                    Ok(is_known)
                }
                Err(_) => is_supported(input, depth + 1),
            }
        }),
        Token::Function(name) => input.parse_nested_block(|input| {
            let is_selector = name.eq_ignore_ascii_case("selector");
            let list = input.try_parse(|input| selector::parse_list(input, &mut 100));
            selector::skip(input);
            Ok(is_selector && list.is_ok())
        }),
        _ => unexpected(),
    }
}

impl Display {
    /// Whether it starts on a line of its own.
    pub fn is_block(self) -> bool {
        !self.is_inline() && self != Self::None
    }

    pub fn is_inline(self) -> bool {
        matches!(self, Self::Inline | Self::InlineBlock | Self::InlineFlex)
    }

    /// Whether what is inside of it are boxes next to each other.
    pub fn is_flex(self) -> bool {
        matches!(self, Self::Flex | Self::InlineFlex)
    }
}

impl<'i> DeclarationParser<'i> for RuleParser<'_> {
    type Declaration = Item;
    type Error = ();

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
        _start: &ParserState,
    ) -> Result<Item> {
        let mut declarations = Vec::new();
        parse_property(&name.to_ascii_lowercase(), input, &mut declarations)?;
        let important = input.try_parse(parse_important).is_ok();
        Ok(Item::Declarations(declarations, important))
    }
}

impl RuleBodyItemParser<'_, Item, ()> for RuleParser<'_> {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        self.parent.is_some()
    }
}

fn unexpected<T>() -> Result<T> {
    Err(ParseError::unexpected_token())
}

fn keyword<T: Clone>(input: &mut Parser, table: &[(&str, T)]) -> Result<T> {
    let ident = input.expect_ident()?;
    match table
        .iter()
        .find(|(name, _)| ident.eq_ignore_ascii_case(name))
    {
        Some((_, value)) => Ok(value.clone()),
        None => unexpected(),
    }
}

/// The longhands that `name` sets. For shorthands that take one value per side,
/// this is the order in which the values are written.
fn longhands(name: &str) -> Vec<Property> {
    use Property as P;

    fn sides(name: &str) -> &'static [Side] {
        match name {
            "top" | "block-start" => &[Side::Top],
            "right" | "inline-end" => &[Side::Right],
            "bottom" | "block-end" => &[Side::Bottom],
            "left" | "inline-start" => &[Side::Left],
            "block" => &[Side::Top, Side::Bottom],
            "inline" => &[Side::Left, Side::Right],
            _ => &[],
        }
    }
    let each =
        |sides: &[Side], property: fn(Side) -> P| sides.iter().copied().map(property).collect();

    match name {
        "display" => vec![P::Display],
        "color" => vec![P::Color],
        "background" | "background-color" => vec![P::BackgroundColor],
        "font" => vec![
            P::FontStyle,
            P::FontWeight,
            P::FontSize,
            P::LineHeight,
            P::FontFamily,
        ],
        "font-family" => vec![P::FontFamily],
        "font-size" => vec![P::FontSize],
        "font-style" => vec![P::FontStyle],
        "font-weight" => vec![P::FontWeight],
        "line-height" => vec![P::LineHeight],
        "text-align" => vec![P::TextAlign],
        "text-decoration" | "text-decoration-line" => vec![P::TextDecoration],
        "vertical-align" => vec![P::VerticalAlign],
        "visibility" => vec![P::Visibility],
        "white-space" => vec![P::WhiteSpace],
        "list-style" | "list-style-type" => vec![P::ListStyle],
        "position" => vec![P::Position],
        "float" => vec![P::Float],
        "flex-direction" | "flex-flow" => vec![P::FlexDirection],
        "width" => vec![P::Width],
        "max-width" => vec![P::MaxWidth],
        "height" => vec![P::Height],
        "max-height" => vec![P::MaxHeight],
        "box-sizing" => vec![P::BoxSizing],
        "margin" => each(&Side::ALL, P::Margin),
        "padding" => each(&Side::ALL, P::Padding),
        "border-width" => each(&Side::ALL, P::BorderWidth),
        "border-style" => each(&Side::ALL, P::BorderStyle),
        "border-color" => each(&Side::ALL, P::BorderColor),
        _ => {
            if let Some(side) = name.strip_prefix("margin-") {
                each(sides(side), P::Margin)
            } else if let Some(side) = name.strip_prefix("padding-") {
                each(sides(side), P::Padding)
            } else if let Some(rest) = name.strip_prefix("border-") {
                if let Some(side) = rest.strip_suffix("-width") {
                    each(sides(side), P::BorderWidth)
                } else if let Some(side) = rest.strip_suffix("-style") {
                    each(sides(side), P::BorderStyle)
                } else if let Some(side) = rest.strip_suffix("-color") {
                    each(sides(side), P::BorderColor)
                } else {
                    border_longhands(sides(rest))
                }
            } else if name == "border" {
                border_longhands(&Side::ALL)
            } else {
                Vec::new()
            }
        }
    }
}

fn border_longhands(sides: &[Side]) -> Vec<Property> {
    sides
        .iter()
        .flat_map(|&side| {
            [
                Property::BorderWidth(side),
                Property::BorderStyle(side),
                Property::BorderColor(side),
            ]
        })
        .collect()
}

fn parse_property(name: &str, input: &mut Parser, out: &mut Vec<Declaration>) -> Result<()> {
    let properties = longhands(name);
    if properties.is_empty() {
        return unexpected();
    }

    let wide = [
        ("inherit", Wide::Inherit),
        ("initial", Wide::Initial),
        ("unset", Wide::Unset),
        ("revert", Wide::Revert),
        ("revert-layer", Wide::Revert),
    ];
    if let Ok(wide) = input.try_parse(|input| keyword(input, &wide)) {
        out.extend(properties.iter().map(|&p| Declaration::Wide(p, wide)));
        return Ok(());
    }

    match (name, &properties[..]) {
        ("background", _) => out.push(Declaration::BackgroundColor(background(input))),
        ("font", _) => font(input, out)?,
        (_, [Property::BorderWidth(_), Property::BorderStyle(_), ..]) => {
            border(&properties, input, out)?;
        }
        _ => per_side(&properties, input, out)?,
    }
    Ok(())
}

/// Parses up to one value for each of `properties`, as in `margin: 1px 2px`.
fn per_side(properties: &[Property], input: &mut Parser, out: &mut Vec<Declaration>) -> Result<()> {
    let mut starts = vec![input.state()];
    longhand(properties[0], input)?;
    while starts.len() < properties.len() {
        let start = input.state();
        if input
            .try_parse(|input| longhand(properties[starts.len()], input))
            .is_err()
        {
            break;
        }
        starts.push(start);
    }
    let end = input.state();

    for (i, &property) in properties.iter().enumerate() {
        // A missing left is the same as right; anything else missing is the
        // same as the opposite side, which comes down to the first value.
        let source = match i {
            _ if i < starts.len() => i,
            3 if starts.len() > 1 => 1,
            _ => 0,
        };
        input.reset(&starts[source]);
        out.push(longhand(property, input)?);
    }
    input.reset(&end);
    Ok(())
}

fn longhand(property: Property, input: &mut Parser) -> Result<Declaration> {
    Ok(match property {
        Property::Display => Declaration::Display(display(input)?),
        Property::Color => match color(input)? {
            Some(color) => Declaration::Color(color),
            None => Declaration::Wide(Property::Color, Wide::Inherit),
        },
        Property::BackgroundColor => Declaration::BackgroundColor(color(input)?),
        Property::FontFamily => Declaration::FontFamily(font_family(input)?),
        Property::FontSize => Declaration::FontSize(font_size(input)?),
        Property::FontStyle => Declaration::Italic(font_style(input)?),
        Property::FontWeight => Declaration::FontWeight(font_weight(input)?),
        Property::LineHeight => Declaration::LineHeight(line_height(input)?),
        Property::TextAlign => Declaration::TextAlign(keyword(
            input,
            &[
                ("start", TextAlign::Start),
                ("left", TextAlign::Left),
                ("right", TextAlign::Right),
                ("end", TextAlign::Right),
                ("center", TextAlign::Center),
                ("justify", TextAlign::Justify),
            ],
        )?),
        Property::TextDecoration => Declaration::TextDecoration(text_decoration(input)?),
        Property::VerticalAlign => Declaration::VerticalAlign(vertical_align(input)?),
        Property::Visibility => Declaration::Hidden(keyword(
            input,
            &[("visible", false), ("hidden", true), ("collapse", true)],
        )?),
        Property::WhiteSpace => Declaration::WhiteSpace(keyword(
            input,
            &[
                ("normal", WhiteSpace::Normal),
                ("nowrap", WhiteSpace::NoWrap),
                ("pre", WhiteSpace::Pre),
                ("pre-wrap", WhiteSpace::PreWrap),
                ("break-spaces", WhiteSpace::PreWrap),
                ("pre-line", WhiteSpace::PreLine),
            ],
        )?),
        Property::ListStyle => Declaration::ListStyle(list_style(input)?),
        Property::Margin(side) => match input.try_parse(|input| length_or(input, "auto", length)) {
            Ok(length) => Declaration::Margin(side, length),
            Err(_) => Declaration::UnclearMargin(side, unclear_margin(input)?),
        },
        Property::Padding(side) => Declaration::Padding(side, positive_length(input)?),
        Property::BorderWidth(side) => Declaration::BorderWidth(side, border_width(input)?),
        Property::BorderStyle(side) => Declaration::BorderStyle(side, border_style(input)?),
        Property::BorderColor(side) => Declaration::BorderColor(side, color(input)?),
        Property::Position => Declaration::Position(position(input)?),
        Property::Float => Declaration::Float(float(input)?),
        Property::FlexDirection => Declaration::Column(flex_direction(input)?),
        Property::Width => Declaration::Width(length_or(input, "auto", positive_length)?),
        Property::MaxWidth => Declaration::MaxWidth(length_or(input, "none", positive_length)?),
        Property::Height => Declaration::Height(length_or(input, "auto", positive_length)?),
        Property::MaxHeight => Declaration::MaxHeight(length_or(input, "none", positive_length)?),
        Property::BoxSizing => Declaration::BorderBox(keyword(
            input,
            &[("content-box", false), ("border-box", true)],
        )?),
    })
}

fn length(input: &mut Parser) -> Result<Length> {
    Ok(match input.next()? {
        Token::Dimension { value, unit, .. } => {
            let value = *value;
            match_ignore_ascii_case! { unit,
                "px" => Length::Px(value),
                "em" => Length::Em(value),
                "rem" => Length::Rem(value),
                "pt" => Length::Px(value * 96.0 / 72.0),
                "in" => Length::Px(value * 96.0),
                "cm" => Length::Px(value * 96.0 / 2.54),
                "mm" => Length::Px(value * 96.0 / 25.4),
                // The usual stand-in when the font's own measure is not known.
                "ch" | "ex" => Length::Em(value * 0.5),
                _ => return unexpected(),
            }
        }
        Token::Percentage { unit_value, .. } => Length::Percent(*unit_value),
        Token::Number { value: 0.0, .. } => Length::Px(0.0),
        _ => return unexpected(),
    })
}

fn positive_length(input: &mut Parser) -> Result<Length> {
    let length = length(input)?;
    let (Length::Px(value) | Length::Em(value) | Length::Rem(value) | Length::Percent(value)) =
        length;
    if value >= 0.0 {
        Ok(length)
    } else {
        unexpected()
    }
}

/// `None` if the value is the keyword `none`.
fn length_or(
    input: &mut Parser,
    none: &str,
    parse: fn(&mut Parser) -> Result<Length>,
) -> Result<Option<Length>> {
    if input
        .try_parse(|input| input.expect_ident_matching(none))
        .is_ok()
    {
        return Ok(None);
    }
    parse(input).map(Some)
}

fn vertical_align(input: &mut Parser) -> Result<VerticalAlign> {
    if let Ok(length) = input.try_parse(length) {
        return Ok(VerticalAlign::Length(length));
    }
    keyword(
        input,
        &[
            ("baseline", VerticalAlign::Baseline),
            ("sub", VerticalAlign::Sub),
            ("super", VerticalAlign::Super),
            ("middle", VerticalAlign::Middle),
            ("top", VerticalAlign::Top),
            ("text-top", VerticalAlign::Top),
            ("bottom", VerticalAlign::Bottom),
            ("text-bottom", VerticalAlign::Bottom),
        ],
    )
}

fn display(input: &mut Parser) -> Result<Display> {
    let first = input.expect_ident()?.clone();
    // The long way to write most of them, as in `inline flow-root`.
    if let Ok(inside) = input.try_parse(|input| input.expect_ident().cloned()) {
        let is_inline = first.eq_ignore_ascii_case("inline");
        if !is_inline && !first.eq_ignore_ascii_case("block") {
            return unexpected();
        }
        return Ok(match_ignore_ascii_case! { &inside,
            "flow" => if is_inline { Display::Inline } else { Display::Block },
            "flow-root" | "table" => if is_inline { Display::InlineBlock } else { Display::Block },
            "flex" | "grid" => if is_inline { Display::InlineFlex } else { Display::Flex },
            _ => return unexpected(),
        });
    }
    Ok(match_ignore_ascii_case! { &first,
        "none" => Display::None,
        "list-item" => Display::ListItem,
        "inline" | "contents" => Display::Inline,
        "inline-block" | "inline-table" => Display::InlineBlock,
        "inline-flex" | "inline-grid" | "-webkit-inline-flex" | "-webkit-inline-box" => {
            Display::InlineFlex
        },
        // Flex, grid and table boxes are stacked until they have a layout of their own.
        "flex" | "grid" | "-webkit-flex" | "-webkit-box" => Display::Flex,
        "block" | "flow-root" | "table" | "table-row" | "table-caption"
        | "table-row-group" | "table-header-group" | "table-footer-group" => Display::Block,
        "table-cell" => Display::TableCell,
        _ => return unexpected(),
    })
}

/// Whether the element leaves its place to the others. Elements are not moved yet.
fn position(input: &mut Parser) -> Result<bool> {
    let ident = input.expect_ident()?;
    Ok(match_ignore_ascii_case! { ident,
        "absolute" | "fixed" => true,
        "static" | "relative" | "sticky" => false,
        _ => return unexpected(),
    })
}

fn flex_direction(input: &mut Parser) -> Result<bool> {
    let mut is_column = false;
    let mut any = false;
    while let Ok(ident) = input.try_parse(|input| input.expect_ident().cloned()) {
        match_ignore_ascii_case! { &ident,
            "column" | "column-reverse" => is_column = true,
            "row" | "row-reverse" | "wrap" | "nowrap" | "wrap-reverse" => {},
            _ => return unexpected(),
        }
        any = true;
    }
    if any { Ok(is_column) } else { unexpected() }
}

fn float(input: &mut Parser) -> Result<bool> {
    let ident = input.expect_ident()?;
    Ok(match_ignore_ascii_case! { ident,
        "left" | "right" | "inline-start" | "inline-end" => true,
        "none" => false,
        _ => return unexpected(),
    })
}

/// `None` is `currentColor`.
fn color(input: &mut Parser) -> Result<Option<Color>> {
    let opaque = |(r, g, b)| Some(Color::rgb(r, g, b));
    match input.next()?.clone() {
        Token::Hash(value) | Token::IDHash(value) => match parse_hash_color(value.as_bytes()) {
            Ok((r, g, b, alpha)) => Ok(Some(Color::rgba(r, g, b, unit_to_byte(alpha)))),
            Err(()) => unexpected(),
        },
        Token::Ident(name) => match_ignore_ascii_case! { &name,
            "currentcolor" => Ok(None),
            "transparent" => Ok(Some(Color::rgba(0, 0, 0, 0))),
            _ => parse_named_color(&name).map_or_else(|()| unexpected(), |rgb| Ok(opaque(rgb))),
        },
        Token::Function(name) => {
            let hsl = match_ignore_ascii_case! { &name,
                "rgb" | "rgba" => false,
                "hsl" | "hsla" => true,
                _ => return unexpected(),
            };
            input
                .parse_nested_block(|input| color_function(input, hsl))
                .map(Some)
        }
        _ => unexpected(),
    }
}

/// Accepts both `rgb(1, 2, 3, 0.5)` and `rgb(1 2 3 / 50%)`.
fn color_function(input: &mut Parser, hsl: bool) -> Result<Color> {
    let mut parts = [0.0, 0.0, 0.0, 1.0];
    for (i, part) in parts.iter_mut().enumerate() {
        if i > 0 {
            let separated = input
                .try_parse(|input| match input.next()? {
                    Token::Comma | Token::Delim('/') => Ok(()),
                    _ => unexpected(),
                })
                .is_ok();
            if i == 3 && !separated {
                break;
            }
        }
        *part = match input.next()? {
            Token::Percentage { unit_value, .. } => *unit_value,
            // Alpha and hue are plain numbers; red, green and blue go up to 255.
            Token::Number { value, .. } if i == 3 => *value,
            Token::Number { value, .. } if hsl && i == 0 => *value / 360.0,
            Token::Number { value, .. } if hsl => *value / 100.0,
            Token::Number { value, .. } => *value / 255.0,
            Token::Dimension { value, unit, .. }
                if hsl && i == 0 && unit.eq_ignore_ascii_case("deg") =>
            {
                *value / 360.0
            }
            _ => return unexpected(),
        };
    }

    let [a, b, c, alpha] = parts;
    let [r, g, b] = if hsl { hsl_to_rgb(a, b, c) } else { [a, b, c] };
    Ok(Color::rgba(
        unit_to_byte(r),
        unit_to_byte(g),
        unit_to_byte(b),
        unit_to_byte(alpha),
    ))
}

fn unit_to_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn hsl_to_rgb(hue: f32, saturation: f32, lightness: f32) -> [f32; 3] {
    let amplitude = saturation.clamp(0.0, 1.0) * lightness.min(1.0 - lightness);
    [0.0, 8.0, 4.0].map(|n: f32| {
        let k = (n + hue.rem_euclid(1.0) * 12.0) % 12.0;
        lightness - amplitude * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    })
}

/// Finds the color in a `background` shorthand; images are not supported yet.
fn background(input: &mut Parser) -> Option<Color> {
    let mut result = Some(Color::rgba(0, 0, 0, 0));
    loop {
        if let Ok(color) = input.try_parse(color) {
            result = color;
            continue;
        }
        let start = input.state();
        // A block is never part of a value. What comes after it is not read, because
        // that would happen again for every rule in there.
        if matches!(
            input.next(),
            Err(_) | Ok(Token::Delim('!') | Token::CurlyBracketBlock)
        ) {
            input.reset(&start);
            return result;
        }
    }
}

fn font(input: &mut Parser, out: &mut Vec<Declaration>) -> Result<()> {
    let mut italic = false;
    let mut weight = FontWeight::Absolute(400);
    loop {
        if input
            .try_parse(|input| keyword(input, &[("normal", ()), ("small-caps", ())]))
            .is_ok()
        {
            continue;
        }
        if let Ok(value) = input.try_parse(font_style) {
            italic = value;
        } else if let Ok(value) = input.try_parse(font_weight) {
            weight = value;
        } else {
            break;
        }
    }
    let size = font_size(input)?;
    let line_height = if input.try_parse(|input| input.expect_delim('/')).is_ok() {
        line_height(input)?
    } else {
        LineHeight::Normal
    };
    let family = font_family(input)?;
    out.extend([
        Declaration::Italic(italic),
        Declaration::FontWeight(weight),
        Declaration::FontSize(size),
        Declaration::LineHeight(line_height),
        Declaration::FontFamily(family),
    ]);
    Ok(())
}

fn font_family(input: &mut Parser) -> Result<Rc<[FontFamily]>> {
    let family = |input: &mut Parser| -> Result<FontFamily> {
        if let Ok(name) = input.try_parse(Parser::expect_string_cloned) {
            return Ok(FontFamily::Named((&*name).into()));
        }
        let mut name = input.expect_ident()?.to_string();
        while let Ok(word) = input.try_parse(Parser::expect_ident_cloned) {
            name.push(' ');
            name.push_str(&word);
        }
        Ok(match_ignore_ascii_case! { &name,
            "serif" | "ui-serif" => FontFamily::Serif,
            "sans-serif" | "ui-sans-serif" | "system-ui" => FontFamily::SansSerif,
            "monospace" | "ui-monospace" => FontFamily::Monospace,
            _ => FontFamily::Named((&*name).into()),
        })
    };
    // `parse_comma_separated` reads on after a mistake, like `background` would.
    let mut families = vec![family(input)?];
    while input.try_parse(Parser::expect_comma).is_ok() {
        if families.len() == MAX_FAMILIES {
            return unexpected();
        }
        families.push(family(input)?);
    }
    Ok(families.into())
}

fn font_size(input: &mut Parser) -> Result<FontSize> {
    let px = FontSize::Keyword;
    let keywords = [
        ("xx-small", px(9.0)),
        ("x-small", px(10.0)),
        ("small", px(13.0)),
        ("medium", px(16.0)),
        ("large", px(18.0)),
        ("x-large", px(24.0)),
        ("xx-large", px(32.0)),
        ("xxx-large", px(48.0)),
        ("smaller", FontSize::Scale(1.0 / 1.2)),
        ("larger", FontSize::Scale(1.2)),
    ];
    if let Ok(size) = input.try_parse(|input| keyword(input, &keywords)) {
        return Ok(size);
    }
    if let Ok(length) = input.try_parse(positive_length) {
        return Ok(FontSize::Length(length));
    }
    match input.next()? {
        Token::Dimension { value, .. } if *value > 0.0 => Ok(FontSize::Unclear),
        Token::Function(_) => {
            input.parse_nested_block(|input| {
                selector::skip(input);
                Ok(())
            })?;
            Ok(FontSize::Unclear)
        }
        _ => unexpected(),
    }
}

/// A margin in a way that is not supported, such as with `var()`. Returns whether
/// there probably is one: some only pull things closer together.
fn unclear_margin(input: &mut Parser) -> Result<bool> {
    let Token::Function(_) = input.next()? else {
        return unexpected();
    };
    input.parse_nested_block(|input| {
        let mut is_positive = true;
        while let Ok(token) = input.next() {
            is_positive &= !matches!(
                token,
                Token::Delim('-')
                    | Token::Number { value: ..0.0, .. }
                    | Token::Dimension { value: ..0.0, .. }
            );
        }
        Ok(is_positive)
    })
}

fn font_style(input: &mut Parser) -> Result<bool> {
    keyword(
        input,
        &[("normal", false), ("italic", true), ("oblique", true)],
    )
}

fn font_weight(input: &mut Parser) -> Result<FontWeight> {
    match input.next()? {
        Token::Number { value, .. } if (1.0..=1000.0).contains(value) => {
            Ok(FontWeight::Absolute(*value as u16))
        }
        Token::Ident(name) => Ok(match_ignore_ascii_case! { name,
            "normal" => FontWeight::Absolute(400),
            "bold" => FontWeight::Absolute(700),
            "bolder" => FontWeight::Bolder,
            "lighter" => FontWeight::Lighter,
            _ => return unexpected(),
        }),
        _ => unexpected(),
    }
}

fn line_height(input: &mut Parser) -> Result<LineHeight<Length>> {
    if input
        .try_parse(|input| input.expect_ident_matching("normal"))
        .is_ok()
    {
        return Ok(LineHeight::Normal);
    }
    match input.try_parse(Parser::expect_number) {
        Ok(factor) if factor >= 0.0 => Ok(LineHeight::Factor(factor)),
        Ok(_) => unexpected(),
        Err(_) => positive_length(input).map(LineHeight::Length),
    }
}

/// Also accepts the color, style and thickness of the line, which are ignored.
fn text_decoration(input: &mut Parser) -> Result<TextDecoration> {
    let mut result = TextDecoration::default();
    let mut any = false;
    loop {
        let ident = input.try_parse(|input| {
            let ident = input.expect_ident()?;
            match_ignore_ascii_case! { ident,
                "underline" => result.underline = true,
                "line-through" => result.line_through = true,
                "overline" => result.overline = true,
                "none" | "blink" | "solid" | "double" | "dotted" | "dashed" | "wavy"
                | "auto" | "from-font" => {},
                _ => return unexpected(),
            }
            Ok(())
        });
        if ident.is_err() && input.try_parse(color).is_err() && input.try_parse(length).is_err() {
            return if any { Ok(result) } else { unexpected() };
        }
        any = true;
    }
}

/// Also accepts the position and image of a `list-style` shorthand, which are ignored.
fn list_style(input: &mut Parser) -> Result<ListStyle> {
    let types = [
        ("none", ListStyle::None),
        ("disc", ListStyle::Disc),
        ("circle", ListStyle::Circle),
        ("square", ListStyle::Square),
        ("decimal", ListStyle::Decimal),
        ("lower-alpha", ListStyle::LowerAlpha),
        ("lower-latin", ListStyle::LowerAlpha),
        ("upper-alpha", ListStyle::UpperAlpha),
        ("upper-latin", ListStyle::UpperAlpha),
        ("lower-roman", ListStyle::LowerRoman),
        ("upper-roman", ListStyle::UpperRoman),
    ];
    let mut result = None;
    let mut any = false;
    loop {
        if let Ok(style) = input.try_parse(|input| keyword(input, &types)) {
            result = Some(style);
        } else if input
            .try_parse(|input| keyword(input, &[("inside", ()), ("outside", ())]))
            .is_err()
            && input.try_parse(Parser::expect_url).is_err()
        {
            break;
        }
        any = true;
    }
    if any {
        Ok(result.unwrap_or(ListStyle::Disc))
    } else {
        unexpected()
    }
}

fn border_width(input: &mut Parser) -> Result<Length> {
    let keywords = [
        ("thin", Length::Px(1.0)),
        ("medium", Length::Px(3.0)),
        ("thick", Length::Px(5.0)),
    ];
    if let Ok(width) = input.try_parse(|input| keyword(input, &keywords)) {
        return Ok(width);
    }
    positive_length(input)
}

fn border_style(input: &mut Parser) -> Result<bool> {
    let ident = input.expect_ident()?;
    Ok(match_ignore_ascii_case! { ident,
        "none" | "hidden" => false,
        "solid" | "dotted" | "dashed" | "double" | "groove" | "ridge" | "inset" | "outset" => true,
        _ => return unexpected(),
    })
}

/// Parses width, style and color in any order, for all sides in `properties`.
fn border(properties: &[Property], input: &mut Parser, out: &mut Vec<Declaration>) -> Result<()> {
    let (mut width, mut style, mut line_color) = (None, None, None);
    loop {
        if width.is_none()
            && let Ok(value) = input.try_parse(border_width)
        {
            width = Some(value);
        } else if style.is_none()
            && let Ok(value) = input.try_parse(border_style)
        {
            style = Some(value);
        } else if line_color.is_none()
            && let Ok(value) = input.try_parse(color)
        {
            line_color = Some(value);
        } else {
            break;
        }
    }
    if width.is_none() && style.is_none() && line_color.is_none() {
        return unexpected();
    }
    out.extend(properties.iter().map(|&property| match property {
        Property::BorderWidth(side) => {
            Declaration::BorderWidth(side, width.unwrap_or(Length::Px(3.0)))
        }
        Property::BorderStyle(side) => Declaration::BorderStyle(side, style.unwrap_or(false)),
        Property::BorderColor(side) => Declaration::BorderColor(side, line_color.flatten()),
        other => unreachable!("{other:?} is not part of a border"),
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(css: &str) -> Vec<Declaration> {
        parse_declarations(css).normal
    }

    #[test]
    fn side_shorthands_repeat_missing_values() {
        let margins = |css| {
            let mut sides = Vec::new();
            for declaration in parse(css) {
                match declaration {
                    Declaration::Margin(_, Some(Length::Px(value))) => sides.push(value),
                    other => panic!("{other:?}"),
                }
            }
            sides
        };
        assert_eq!(margins("margin: 1px"), [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(margins("margin: 1px 2px"), [1.0, 2.0, 1.0, 2.0]);
        assert_eq!(margins("margin: 1px 2px 3px"), [1.0, 2.0, 3.0, 2.0]);
        assert_eq!(margins("margin: 1px 2px 3px 4px"), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(margins("margin-inline: 1px 2px"), [1.0, 2.0]);
    }

    #[test]
    fn invalid_declarations_are_skipped() {
        let css = "margin: 1px 2px 3px 4px 5px; color: nope; padding: -1px; \
            unknown: 1; width: 3; display: none; font-size";
        assert_eq!(parse(css), [Declaration::Display(Display::None)]);
    }

    #[test]
    fn important_is_kept_apart() {
        let declarations = parse_declarations("background: url(a.png) red !important; width: auto");
        let red = Some(Color::rgb(255, 0, 0));
        assert_eq!(declarations.important, [Declaration::BackgroundColor(red)]);
        assert_eq!(declarations.normal, [Declaration::Width(None)]);
    }

    #[test]
    fn colors() {
        let color = |css: &str| match &parse(&format!("color: {css}"))[..] {
            [Declaration::Color(color)] => color.as_rgba(),
            other => panic!("{css}: {other:?}"),
        };
        assert_eq!(color("#f80"), [255, 136, 0, 255]);
        assert_eq!(color("RebeccaPurple"), [102, 51, 153, 255]);
        assert_eq!(color("rgb(1, 2, 3)"), [1, 2, 3, 255]);
        assert_eq!(color("rgb(100% 0% 0% / 50%)"), [255, 0, 0, 128]);
        assert_eq!(color("hsl(120, 100%, 25%)"), [0, 128, 0, 255]);
        assert_eq!(color("hsla(240deg 100% 50% / 0)"), [0, 0, 255, 0]);
    }

    #[test]
    fn border_shorthand_takes_any_order() {
        let red = Some(Color::rgb(255, 0, 0));
        assert_eq!(
            parse("border-left: solid red 2px"),
            [
                Declaration::BorderWidth(Side::Left, Length::Px(2.0)),
                Declaration::BorderStyle(Side::Left, true),
                Declaration::BorderColor(Side::Left, red),
            ]
        );
        assert_eq!(parse("border: 0").len(), 12);
    }

    #[test]
    fn font_shorthand() {
        assert_eq!(
            parse("font: italic bold 12px/1.5 Open Sans, 'X Y', serif"),
            [
                Declaration::Italic(true),
                Declaration::FontWeight(FontWeight::Absolute(700)),
                Declaration::FontSize(FontSize::Length(Length::Px(12.0))),
                Declaration::LineHeight(LineHeight::Factor(1.5)),
                Declaration::FontFamily(
                    [
                        FontFamily::Named("Open Sans".into()),
                        FontFamily::Named("X Y".into()),
                        FontFamily::Serif,
                    ]
                    .into()
                ),
            ]
        );
    }

    #[test]
    fn bad_rules_do_not_affect_others() {
        let rules = parse_stylesheet(
            "@import 'x.css'; a:unknown { color: red } @media print { b { color: red } } \
             } c { color: red } /* open */ d { color: red",
            &mut MAX_PARTS.clone(),
        );
        // The stray `}` makes `} c` an invalid selector.
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].declarations.normal.len(), 1);
    }

    #[test]
    fn rules_stop_when_there_are_too_many() {
        let mut room = 20;
        let mut count = |css| {
            let rules = parse_stylesheet(css, &mut room);
            let blocks = rules.iter().map(|rule| &rule.declarations.normal);
            (rules.len(), blocks.map(Vec::len).sum::<usize>(), room)
        };
        assert_eq!(count("a{} b.c{margin:0}"), (2, 4, 13));
        // All selectors count, and every font in a list.
        assert_eq!(count("a:is(b, .c), *{}"), (1, 0, 8));
        assert_eq!(count("a{font-family:b,c,d}"), (1, 1, 4));
        // What does not fit is left out, and so is everything after it.
        assert_eq!(count("a{margin:0} b{}"), (1, 0, 0));
        assert_eq!(count("a{}"), (0, 0, 0));

        let many = "margin:0;".repeat(MAX_INLINE_PARTS);
        assert_eq!(parse_declarations(&many).normal.len(), MAX_INLINE_PARTS);
        let list = |count| format!("font-family:{}", vec!["a"; count].join(","));
        assert_eq!(parse_declarations(&list(MAX_FAMILIES)).normal.len(), 1);
        assert_eq!(parse_declarations(&list(MAX_FAMILIES + 1)).normal.len(), 0);
        let long = parse_declarations(&format!("font-family:{}", "a".repeat(6400)));
        assert_eq!(long.normal[0].parts(), 101);
    }
}
