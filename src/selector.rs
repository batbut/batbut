//! Parses CSS selectors and matches them against the document.

use cssparser::{ParseError, Parser, Token, match_ignore_ascii_case, parse_nth};
use html5ever::{LocalName, local_name};

use crate::css::Result;
use crate::dom::{Dom, Element, NodeData, NodeId};

/// Keeps matching, which is recursive, from going too deep.
const MAX_COMPOUNDS: usize = 256;

#[derive(Debug)]
pub struct Selector {
    /// From right to left, the order in which they are matched.
    compounds: Vec<Compound>,
    /// Ids, classes and tags, in 10 bits each.
    pub specificity: u32,
}

/// Conditions on a single element, such as `a.external`.
#[derive(Debug)]
struct Compound {
    parts: Vec<Part>,
    /// How this element relates to the one matched by the next compound.
    combinator: Option<Combinator>,
}

#[derive(Clone, Copy, Debug)]
enum Combinator {
    Descendant,
    Child,
    NextSibling,
    LaterSibling,
}

#[derive(Debug)]
enum Part {
    Tag(LocalName),
    Id(Box<str>),
    Class(Box<str>),
    Attribute(LocalName, AttributeTest, Box<str>),
    Root,
    Empty,
    Link,
    Nth(Nth),
    Only {
        of_type: bool,
    },
    Is(Vec<Selector>),
    Not(Vec<Selector>),
    /// Valid, but never true here: pseudo-elements and states like `:hover`.
    Never,
}

#[derive(Clone, Copy, Debug)]
enum AttributeTest {
    Exists,
    Equals,
    Word,
    /// Equal, or followed by a `-`.
    Dash,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Clone, Copy, Debug)]
struct Nth {
    step: i32,
    offset: i32,
    from_end: bool,
    of_type: bool,
}

/// The most selective part of a selector, to look up candidates quickly.
pub enum Key<'a> {
    Id(&'a str),
    Class(&'a str),
    Tag(&'a LocalName),
    Any,
}

pub fn parse_list(input: &mut Parser) -> Result<Vec<Selector>> {
    input.parse_comma_separated(parse_selector)
}

fn parse_selector(input: &mut Parser) -> Result<Selector> {
    let mut compounds: Vec<Compound> = Vec::new();
    let mut combinator = None;
    loop {
        input.skip_whitespace();
        compounds.push(Compound {
            parts: parse_compound(input)?,
            combinator,
        });
        if compounds.len() > MAX_COMPOUNDS {
            return Err(ParseError::unexpected_token());
        }

        let space = input
            .try_parse(|input| input.expect_whitespace().map(|_| ()))
            .is_ok();
        if input.is_exhausted() {
            break;
        }
        let explicit = input.try_parse(|input| match input.next()? {
            Token::Delim('>') => Ok(Combinator::Child),
            Token::Delim('+') => Ok(Combinator::NextSibling),
            Token::Delim('~') => Ok(Combinator::LaterSibling),
            _ => Err(ParseError::<()>::unexpected_token()),
        });
        combinator = Some(match explicit {
            Ok(combinator) => combinator,
            Err(_) if space => Combinator::Descendant,
            Err(error) => return Err(error),
        });
    }

    let specificity = compounds
        .iter()
        .flat_map(|compound| &compound.parts)
        .map(Part::specificity)
        .fold(0, add_specificity);
    compounds.reverse();
    Ok(Selector {
        compounds,
        specificity,
    })
}

fn parse_compound(input: &mut Parser) -> Result<Vec<Part>> {
    let mut parts = Vec::new();
    let mut any = false;
    loop {
        let start = input.state();
        let token = match input.next_including_whitespace() {
            Ok(token) => token.clone(),
            Err(_) => break,
        };
        match token {
            Token::Ident(name) if !any => {
                parts.push(Part::Tag(name.to_ascii_lowercase().into()));
            }
            Token::Delim('*') if !any => {}
            Token::IDHash(name) => parts.push(Part::Id((&*name).into())),
            Token::Delim('.') => match input.next_including_whitespace()? {
                Token::Ident(name) => parts.push(Part::Class((&**name).into())),
                _ => return Err(ParseError::unexpected_token()),
            },
            Token::SquareBracketBlock => parts.push(input.parse_nested_block(parse_attribute)?),
            Token::Colon => parts.push(parse_pseudo(input)?),
            _ => {
                input.reset(&start);
                break;
            }
        }
        any = true;
    }
    if any {
        Ok(parts)
    } else {
        Err(ParseError::unexpected_token())
    }
}

fn parse_attribute(input: &mut Parser) -> Result<Part> {
    let name = LocalName::from(input.expect_ident()?.to_ascii_lowercase());
    if input.is_exhausted() {
        return Ok(Part::Attribute(name, AttributeTest::Exists, "".into()));
    }
    let test = match input.next()? {
        Token::Delim('=') => AttributeTest::Equals,
        Token::IncludeMatch => AttributeTest::Word,
        Token::DashMatch => AttributeTest::Dash,
        Token::PrefixMatch => AttributeTest::Prefix,
        Token::SuffixMatch => AttributeTest::Suffix,
        Token::SubstringMatch => AttributeTest::Substring,
        _ => return Err(ParseError::unexpected_token()),
    };
    let value = (&**input.expect_ident_or_string()?).into();
    Ok(Part::Attribute(name, test, value))
}

/// Parses what follows the first colon.
fn parse_pseudo(input: &mut Parser) -> Result<Part> {
    let nth = |step, offset, from_end, of_type| {
        Part::Nth(Nth {
            step,
            offset,
            from_end,
            of_type,
        })
    };
    match input.next_including_whitespace()?.clone() {
        // A pseudo-element, such as `::before`.
        Token::Colon => match input.next_including_whitespace()? {
            Token::Ident(_) => Ok(Part::Never),
            _ => Err(ParseError::unexpected_token()),
        },
        Token::Ident(name) => Ok(match_ignore_ascii_case! { &name,
            "root" => Part::Root,
            "empty" => Part::Empty,
            "link" | "any-link" => Part::Link,
            "first-child" => nth(0, 1, false, false),
            "last-child" => nth(0, 1, true, false),
            "first-of-type" => nth(0, 1, false, true),
            "last-of-type" => nth(0, 1, true, true),
            "only-child" => Part::Only { of_type: false },
            "only-of-type" => Part::Only { of_type: true },
            "hover" | "active" | "focus" | "focus-within" | "focus-visible" | "visited" | "target"
            | "checked" | "disabled" | "enabled" | "before" | "after" | "first-line"
            | "first-letter" => Part::Never,
            _ => return Err(ParseError::unexpected_token()),
        }),
        Token::Function(name) => input.parse_nested_block(|input| {
            let (from_end, of_type) = match_ignore_ascii_case! { &name,
                "nth-child" => (false, false),
                "nth-last-child" => (true, false),
                "nth-of-type" => (false, true),
                "nth-last-of-type" => (true, true),
                "is" => return parse_list(input).map(Part::Is),
                "where" => return parse_list(input).map(|mut list| {
                    list.iter_mut().for_each(|selector| selector.specificity = 0);
                    Part::Is(list)
                }),
                "not" => return parse_list(input).map(Part::Not),
                _ => return Err(ParseError::unexpected_token()),
            };
            let (step, offset) = parse_nth(input)?;
            Ok(nth(step, offset, from_end, of_type))
        }),
        _ => Err(ParseError::unexpected_token()),
    }
}

const ID: u32 = 1 << 20;
const CLASS: u32 = 1 << 10;
const TAG: u32 = 1;

/// Adds each of the three counts separately, without letting one overflow into the next.
fn add_specificity(a: u32, b: u32) -> u32 {
    [ID, CLASS, TAG]
        .iter()
        .map(|unit| ((a / unit % 1024) + (b / unit % 1024)).min(1023) * unit)
        .sum()
}

impl Selector {
    pub fn key(&self) -> Key<'_> {
        let parts = &self.compounds[0].parts;
        let find = |key: fn(&Part) -> Option<Key<'_>>| parts.iter().find_map(key);
        find(|part| match part {
            Part::Id(id) => Some(Key::Id(id)),
            _ => None,
        })
        .or_else(|| {
            find(|part| match part {
                Part::Class(class) => Some(Key::Class(class)),
                _ => None,
            })
        })
        .or_else(|| {
            find(|part| match part {
                Part::Tag(tag) => Some(Key::Tag(tag)),
                _ => None,
            })
        })
        .unwrap_or(Key::Any)
    }

    pub fn matches(&self, dom: &Dom, node: NodeId) -> bool {
        matches!(self.match_from(0, dom, node), Outcome::Match)
    }

    fn match_from(&self, index: usize, dom: &Dom, node: NodeId) -> Outcome {
        let compound = &self.compounds[index];
        if !compound.parts.iter().all(|part| part.matches(dom, node)) {
            return Outcome::TryNext;
        }
        let rest = |node| self.match_from(index + 1, dom, node);
        match compound.combinator {
            None => Outcome::Match,
            Some(Combinator::Child) => parent_element(dom, node).map_or(Outcome::Fail, rest),
            Some(Combinator::NextSibling) => {
                previous_element(dom, node).map_or(Outcome::TryNext, rest)
            }
            Some(Combinator::Descendant) => {
                let mut ancestor = parent_element(dom, node);
                while let Some(node) = ancestor {
                    match rest(node) {
                        Outcome::TryNext => ancestor = parent_element(dom, node),
                        outcome => return outcome,
                    }
                }
                Outcome::Fail
            }
            Some(Combinator::LaterSibling) => {
                let mut sibling = previous_element(dom, node);
                while let Some(node) = sibling {
                    match rest(node) {
                        Outcome::TryNext => sibling = previous_element(dom, node),
                        outcome => return outcome,
                    }
                }
                Outcome::TryNext
            }
        }
    }
}

enum Outcome {
    Match,
    /// Not with this element, but another ancestor or sibling could work.
    TryNext,
    /// The ancestors ran out, so starting from one higher up is pointless. Without
    /// this, `div div div div p` takes exponential time in nested `<div>`s.
    Fail,
}

impl Part {
    fn specificity(&self) -> u32 {
        match self {
            Self::Id(_) => ID,
            Self::Tag(_) => TAG,
            Self::Is(list) | Self::Not(list) => {
                list.iter().map(|s| s.specificity).max().unwrap_or(0)
            }
            _ => CLASS,
        }
    }

    fn matches(&self, dom: &Dom, node: NodeId) -> bool {
        let Some(element) = element(dom, node) else {
            return false;
        };
        match self {
            Self::Tag(name) => element.name.local == *name,
            Self::Id(id) => element.attribute(&local_name!("id")) == Some(id),
            Self::Class(class) => element.classes().any(|name| name == &**class),
            Self::Attribute(name, test, expected) => element
                .attribute(name)
                .is_some_and(|value| test.matches(value, expected)),
            Self::Root => dom.node(node).parent == Some(Dom::DOCUMENT),
            Self::Empty => dom.node(node).first_child.is_none(),
            Self::Link => {
                element.name.local == local_name!("a")
                    && element.attribute(&local_name!("href")).is_some()
            }
            Self::Nth(nth) => nth.matches(dom, node, element),
            &Self::Only { of_type } => [false, true].into_iter().all(|from_end| {
                let first = Nth {
                    step: 0,
                    offset: 1,
                    from_end,
                    of_type,
                };
                first.matches(dom, node, element)
            }),
            Self::Is(list) => list.iter().any(|selector| selector.matches(dom, node)),
            Self::Not(list) => !list.iter().any(|selector| selector.matches(dom, node)),
            Self::Never => false,
        }
    }
}

impl AttributeTest {
    fn matches(self, value: &str, expected: &str) -> bool {
        match self {
            Self::Exists => true,
            Self::Equals => value == expected,
            Self::Word => value.split_ascii_whitespace().any(|word| word == expected),
            Self::Dash => value
                .strip_prefix(expected)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-')),
            // An empty string never matches these, even though it is a substring.
            _ if expected.is_empty() => false,
            Self::Prefix => value.starts_with(expected),
            Self::Suffix => value.ends_with(expected),
            Self::Substring => value.contains(expected),
        }
    }
}

impl Nth {
    fn matches(self, dom: &Dom, node: NodeId, element: &Element) -> bool {
        let mut position: i32 = 1;
        let mut sibling = node;
        loop {
            let node = dom.node(sibling);
            let next = if self.from_end {
                node.next_sibling
            } else {
                node.previous_sibling
            };
            match next {
                Some(next) => sibling = next,
                None => break,
            }
            if let NodeData::Element(other) = &dom.node(sibling).data
                && (!self.of_type || other.name == element.name)
            {
                position += 1;
            }
        }
        let distance = position - self.offset;
        match self.step {
            0 => distance == 0,
            step => distance % step == 0 && distance / step >= 0,
        }
    }
}

fn element(dom: &Dom, node: NodeId) -> Option<&Element> {
    match &dom.node(node).data {
        NodeData::Element(element) => Some(element),
        _ => None,
    }
}

fn parent_element(dom: &Dom, node: NodeId) -> Option<NodeId> {
    dom.node(node)
        .parent
        .filter(|&parent| parent != Dom::DOCUMENT)
}

fn previous_element(dom: &Dom, node: NodeId) -> Option<NodeId> {
    let mut sibling = dom.node(node).previous_sibling;
    while let Some(node) = sibling {
        if element(dom, node).is_some() {
            return sibling;
        }
        sibling = dom.node(node).previous_sibling;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html;

    const PAGE: &str = "<div id=top class='a b'>\
        <p title='one two' lang=en-US>1</p>text<p class=b>2</p><!-- c --><a href=x>3</a>\
        <section><p>4</p></section></div>";

    fn parse(selector: &str) -> Option<Selector> {
        let mut input = Parser::new(selector);
        let mut list = input.parse_entirely(parse_list).ok()?;
        assert_eq!(list.len(), 1);
        list.pop()
    }

    /// The text of every `<p>` and `<a>` in the page that matches.
    fn matching(selector: &str) -> String {
        let dom = html::parse(PAGE.as_bytes()).unwrap();
        let selector = parse(selector).unwrap_or_else(|| panic!("invalid: {selector}"));
        let mut result = String::new();
        let mut node = Some(Dom::DOCUMENT);
        while let Some(id) = node {
            if let NodeData::Text(text) = &dom.node(id).data
                && let Some(parent) = dom.node(id).parent
                && element(&dom, parent).unwrap().name.local != local_name!("div")
                && selector.matches(&dom, parent)
            {
                result.push_str(text);
            }
            node = dom.next(id, true);
        }
        result
    }

    #[test]
    fn simple_selectors() {
        assert_eq!(matching("p"), "124");
        assert_eq!(matching("P.b"), "2");
        assert_eq!(matching("*"), "1234");
        assert_eq!(matching("a:link"), "3");
        assert_eq!(matching("p:hover"), "");
        assert_eq!(matching("p::before"), "");
    }

    #[test]
    fn combinators() {
        assert_eq!(matching("#top p"), "124");
        assert_eq!(matching("#top > p"), "12");
        assert_eq!(matching("p + p"), "2");
        assert_eq!(matching("p ~ a"), "3");
        assert_eq!(matching("body .a>section p"), "4");
        assert_eq!(matching("section section p"), "");
    }

    #[test]
    fn attributes() {
        assert_eq!(matching("[title]"), "1");
        assert_eq!(matching("[title~=two]"), "1");
        assert_eq!(matching("[title=two]"), "");
        assert_eq!(matching("[lang|=en]"), "1");
        assert_eq!(matching("[title^='one'][title$=two][title*='e t']"), "1");
        assert_eq!(matching("[title*='']"), "");
    }

    #[test]
    fn structural_pseudo_classes() {
        assert_eq!(matching("p:first-child"), "14");
        assert_eq!(matching("p:nth-child(2)"), "2");
        assert_eq!(matching(":nth-child(odd)"), "134");
        assert_eq!(matching("p:nth-last-of-type(1)"), "24");
        assert_eq!(matching("p:only-child"), "4");
        assert_eq!(matching("p:not(.b, :only-child)"), "1");
        assert_eq!(matching(":is(section, .c) > p"), "4");
        assert_eq!(matching("p:nth-child(-n+1)"), "14");
    }

    #[test]
    fn invalid_selectors_are_rejected() {
        for selector in [
            "", "p >", "> p", "p..b", "p . b", ":unknown", "p[", "#1", "p !",
        ] {
            assert!(parse(selector).is_none(), "{selector}");
        }
    }

    #[test]
    fn specificity_counts_ids_classes_and_tags() {
        let specificity = |selector| parse(selector).unwrap().specificity;
        assert_eq!(specificity("#a .b[c]:hover d e"), ID + 3 * CLASS + 2 * TAG);
        assert_eq!(specificity(":not(#a, b)"), ID);
        assert_eq!(specificity(":where(#a) b"), TAG);
        assert_eq!(specificity("p:only-child"), CLASS + TAG);
    }

    #[test]
    fn nested_descendants_do_not_take_exponential_time() {
        let page = "<div>".repeat(200) + "<p>x";
        let dom = html::parse(page.as_bytes()).unwrap();
        let selector = parse(&("section ".to_string() + &"div ".repeat(40) + "p")).unwrap();
        let mut node = Some(Dom::DOCUMENT);
        while let Some(id) = node {
            assert!(!selector.matches(&dom, id));
            node = dom.next(id, true);
        }
    }
}
