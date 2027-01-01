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
/// More fonts than this in one list are a mistake.
const MAX_FAMILIES: usize = 100;

#[derive(Debug)]
pub struct Rule {
    pub selectors: Vec<Selector>,
    pub declarations: Declarations,
}

#[derive(Debug, Default)]
pub struct Declarations {
    pub normal: Vec<Declaration>,
    pub important: Vec<Declaration>,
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
    StyleSheetParser::new(&mut input, &mut RuleParser { room })
        .filter_map(std::result::Result::ok)
        .collect()
}

/// Parses the contents of a `style` attribute.
pub fn parse_declarations(css: &str) -> Declarations {
    let mut room = MAX_INLINE_PARTS;
    declarations(&mut Parser::new(css), &mut room)
}

fn declarations(input: &mut Parser, room: &mut usize) -> Declarations {
    let mut result = Declarations::default();
    for (declarations, important) in RuleBodyParser::new(input, &mut BodyParser).flatten() {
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
    result
}

struct RuleParser<'a> {
    room: &'a mut usize,
}

impl<'i> QualifiedRuleParser<'i> for RuleParser<'_> {
    type Prelude = Vec<Selector>;
    type QualifiedRule = Rule;
    type Error = ();

    fn parse_prelude(&mut self, input: &mut Parser<'i>) -> Result<Vec<Selector>> {
        selector::parse_list(input, self.room)
    }

    fn parse_block(
        &mut self,
        selectors: Vec<Selector>,
        _start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<Rule> {
        Ok(Rule {
            selectors,
            declarations: declarations(input, self.room),
        })
    }
}

/// At-rules such as `@media` are not supported yet and skipped as a whole.
impl AtRuleParser<'_> for RuleParser<'_> {
    type Prelude = ();
    type AtRule = Rule;
    type Error = ();
}

struct BodyParser;

/// The longhands that one written declaration expands to, and if it is `!important`.
type Expanded = (Vec<Declaration>, bool);

impl<'i> DeclarationParser<'i> for BodyParser {
    type Declaration = Expanded;
    type Error = ();

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
        _start: &ParserState,
    ) -> Result<Expanded> {
        let mut declarations = Vec::new();
        parse_property(&name.to_ascii_lowercase(), input, &mut declarations)?;
        let important = input.try_parse(parse_important).is_ok();
        Ok((declarations, important))
    }
}

impl AtRuleParser<'_> for BodyParser {
    type Prelude = ();
    type AtRule = Expanded;
    type Error = ();
}

impl QualifiedRuleParser<'_> for BodyParser {
    type Prelude = ();
    type QualifiedRule = Expanded;
    type Error = ();
}

impl RuleBodyItemParser<'_, Expanded, ()> for BodyParser {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        false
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
        "white-space" => vec![P::WhiteSpace],
        "list-style" | "list-style-type" => vec![P::ListStyle],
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
        Property::Margin(side) => Declaration::Margin(side, length_or(input, "auto", length)?),
        Property::Padding(side) => Declaration::Padding(side, positive_length(input)?),
        Property::BorderWidth(side) => Declaration::BorderWidth(side, border_width(input)?),
        Property::BorderStyle(side) => Declaration::BorderStyle(side, border_style(input)?),
        Property::BorderColor(side) => Declaration::BorderColor(side, color(input)?),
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
    let ident = input.expect_ident()?;
    Ok(match_ignore_ascii_case! { ident,
        "none" => Display::None,
        "list-item" => Display::ListItem,
        "inline" | "inline-block" | "inline-flex" | "inline-grid" | "inline-table" | "contents"
            => Display::Inline,
        // Flex, grid and table boxes are stacked until they have a layout of their own.
        "block" | "flow-root" | "flex" | "grid" | "table" | "table-row" | "table-cell"
        | "table-caption" | "table-row-group" | "table-header-group" | "table-footer-group"
            => Display::Block,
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
        if matches!(input.next(), Err(_) | Ok(Token::Delim('!'))) {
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
    let mut count = 0;
    let families = input.parse_comma_separated(|input| -> Result<FontFamily> {
        count += 1;
        if count > MAX_FAMILIES {
            return unexpected();
        }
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
    })?;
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
    positive_length(input).map(FontSize::Length)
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
                "none" | "overline" | "blink" | "solid" | "double" | "dotted" | "dashed" | "wavy"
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
