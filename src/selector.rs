//! Parses CSS selectors and matches them against the document.

use std::collections::HashMap;

use cssparser::{ParseError, Parser, Token, match_ignore_ascii_case, parse_nth};
use html5ever::{LocalName, QualName, local_name};

use crate::css::Result;
use crate::dom::{Dom, Element, NodeData, NodeId};

/// Keeps matching, which is recursive, from going too deep.
const MAX_DEPTH: usize = 256;
/// Limits how long a page can keep us busy with finding the rules for all of its
/// elements. An article of 1 MB with 9000 rules takes 4 million steps.
const MAX_WORK: usize = 100_000_000;
/// How many bytes of text can be looked through in one step.
pub(crate) const BYTES_PER_STEP: usize = 64;
/// The same for finding an attribute among the others of an element.
const ATTRIBUTES_PER_STEP: usize = 16;

#[derive(Debug)]
pub struct Selector {
    /// From right to left, the order in which they are matched.
    compounds: Vec<Compound>,
    /// Ids, classes and tags, in 10 bits each.
    pub specificity: u32,
    /// How deep matching can go, with the selectors inside this one.
    depth: u32,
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

/// A document to match selectors against, and what was found out about it while
/// doing that.
pub struct Matcher<'a> {
    pub dom: &'a Dom,
    /// The position of every element among its siblings, for each way to count
    /// them. Filled in for all siblings at once, and zero until then.
    positions: [Vec<u32>; 4],
    work_left: usize,
}

/// The most selective part of a selector, to look up candidates quickly.
pub enum Key<'a> {
    Id(&'a str),
    Class(&'a str),
    Tag(&'a LocalName),
    Any,
}

/// Parses selectors with at most `room` conditions, and lowers that by how many
/// there are.
pub fn parse_list(input: &mut Parser, room: &mut usize) -> Result<Vec<Selector>> {
    input.parse_comma_separated(|input| parse_selector(input, room))
}

fn parse_selector(input: &mut Parser, room: &mut usize) -> Result<Selector> {
    // Most have only one, so more room than that would be a waste.
    let mut compounds: Vec<Compound> = Vec::with_capacity(1);
    let mut combinator = None;
    loop {
        input.skip_whitespace();
        compounds.push(Compound {
            parts: parse_compound(input, room)?,
            combinator,
        });
        if compounds.len() > MAX_DEPTH {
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

    let parts = || compounds.iter().flat_map(|compound| &compound.parts);
    let specificity = parts().map(Part::specificity).fold(0, add_specificity);
    let inside = parts().flat_map(Part::selectors).map(|inner| inner.depth);
    let depth = compounds.len() as u32 + inside.max().unwrap_or(0);
    if depth > MAX_DEPTH as u32 {
        return Err(ParseError::unexpected_token());
    }
    compounds.reverse();
    Ok(Selector {
        compounds,
        specificity,
        depth,
    })
}

fn parse_compound(input: &mut Parser, room: &mut usize) -> Result<Vec<Part>> {
    let mut parts = Vec::with_capacity(1);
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
            Token::Colon => parts.push(parse_pseudo(input, room)?),
            _ => {
                input.reset(&start);
                break;
            }
        }
        *room = room
            .checked_sub(1)
            .ok_or_else(ParseError::unexpected_token)?;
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
fn parse_pseudo(input: &mut Parser, room: &mut usize) -> Result<Part> {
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
                "is" => return parse_list(input, room).map(Part::Is),
                "where" => return parse_list(input, room).map(|mut list| {
                    list.iter_mut().for_each(|selector| selector.specificity = 0);
                    Part::Is(list)
                }),
                "not" => return parse_list(input, room).map(Part::Not),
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

    pub fn matches(&self, matcher: &mut Matcher, node: NodeId) -> bool {
        matches!(self.match_from(0, matcher, node), Outcome::Match)
    }

    fn match_from(&self, index: usize, matcher: &mut Matcher, node: NodeId) -> Outcome {
        if index > 0 && matcher.is_exhausted() {
            return Outcome::Fail;
        }
        let compound = &self.compounds[index];
        let parts = &compound.parts;
        let failed = parts.iter().position(|part| !part.matches(matcher, node));
        matcher.work(1 + failed.unwrap_or(parts.len()));
        if failed.is_some() {
            return Outcome::TryNext;
        }
        let dom = matcher.dom;
        let rest = |matcher: &mut Matcher, node| self.match_from(index + 1, matcher, node);
        match compound.combinator {
            None => Outcome::Match,
            Some(Combinator::Child) => {
                parent_element(dom, node).map_or(Outcome::Fail, |node| rest(matcher, node))
            }
            Some(Combinator::NextSibling) => matcher
                .previous_element(node)
                .map_or(Outcome::TryNext, |node| rest(matcher, node)),
            Some(Combinator::Descendant) => {
                let mut ancestor = parent_element(dom, node);
                while let Some(node) = ancestor {
                    match rest(matcher, node) {
                        Outcome::TryNext | Outcome::TryAncestor => {
                            ancestor = parent_element(dom, node);
                        }
                        outcome => return outcome,
                    }
                }
                Outcome::Fail
            }
            Some(Combinator::LaterSibling) => {
                let mut sibling = matcher.previous_element(node);
                while let Some(node) = sibling {
                    match rest(matcher, node) {
                        Outcome::TryNext => sibling = matcher.previous_element(node),
                        outcome => return outcome,
                    }
                }
                Outcome::TryAncestor
            }
        }
    }
}

impl<'a> Matcher<'a> {
    pub fn new(dom: &'a Dom) -> Self {
        Self {
            dom,
            positions: Default::default(),
            work_left: MAX_WORK,
        }
    }

    pub fn work(&mut self, steps: usize) {
        self.work_left = self.work_left.saturating_sub(steps);
    }

    /// Whether the page took so much work that only the simplest selectors still
    /// match.
    pub fn is_exhausted(&self) -> bool {
        self.work_left == 0
    }

    #[cfg(test)]
    pub fn exhaust(&mut self) {
        self.work_left = 0;
    }

    #[cfg(test)]
    pub fn work_done(&self) -> usize {
        MAX_WORK - self.work_left
    }

    fn previous_element(&mut self, node: NodeId) -> Option<NodeId> {
        let mut sibling = self.dom.node(node).previous_sibling;
        while let Some(node) = sibling {
            self.work(1);
            if element(self.dom, node).is_some() {
                return sibling;
            }
            sibling = self.dom.node(node).previous_sibling;
        }
        None
    }

    fn attribute(&mut self, element: &'a Element, name: &LocalName) -> Option<&'a str> {
        self.work(element.attributes.len() / ATTRIBUTES_PER_STEP);
        let value = element.attribute(name)?;
        self.work(value.len() / BYTES_PER_STEP);
        Some(value)
    }

    /// The position of an element among its siblings, or among those with the
    /// same name. The first one is 1.
    fn position(&mut self, node: NodeId, from_end: bool, of_type: bool) -> u32 {
        let dom = self.dom;
        let positions = &mut self.positions[2 * usize::from(from_end) + usize::from(of_type)];
        positions.resize(dom.len(), 0);
        if positions[node.index()] > 0 {
            return positions[node.index()];
        }

        // Counting again for each sibling would take time by the square of how
        // many there are.
        let parent = dom.node(node).parent.expect("elements have a parent");
        let mut sibling = if from_end {
            dom.node(parent).last_child
        } else {
            dom.node(parent).first_child
        };
        let mut count = 0;
        let mut counts: HashMap<&QualName, u32> = HashMap::new();
        let mut steps = 0;
        while let Some(id) = sibling {
            if let Some(element) = element(dom, id) {
                let count = if of_type {
                    counts.entry(&element.name).or_default()
                } else {
                    &mut count
                };
                *count += 1;
                positions[id.index()] = *count;
            }
            sibling = if from_end {
                dom.node(id).previous_sibling
            } else {
                dom.node(id).next_sibling
            };
            steps += 1;
        }
        let position = positions[node.index()];
        self.work(steps);
        position
    }
}

enum Outcome {
    Match,
    /// Not with this element, but another ancestor or sibling could work.
    TryNext,
    /// The siblings ran out, so only another ancestor could work. Without this,
    /// `p ~ p ~ p ~ p` takes time by the fourth power of how many there are.
    TryAncestor,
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

    /// The selectors inside this one.
    fn selectors(&self) -> &[Selector] {
        match self {
            Self::Is(list) | Self::Not(list) => list,
            _ => &[],
        }
    }

    fn matches(&self, matcher: &mut Matcher, node: NodeId) -> bool {
        let dom = matcher.dom;
        let Some(element) = element(dom, node) else {
            return false;
        };
        match self {
            Self::Tag(name) => element.name.local == *name,
            Self::Id(id) => matcher.attribute(element, &local_name!("id")) == Some(id),
            Self::Class(class) => matcher
                .attribute(element, &local_name!("class"))
                .is_some_and(|value| AttributeTest::Word.matches(value, class)),
            Self::Attribute(name, test, expected) => matcher
                .attribute(element, name)
                .is_some_and(|value| test.matches(value, expected)),
            Self::Root => dom.node(node).parent == Some(Dom::DOCUMENT),
            Self::Empty => dom.node(node).first_child.is_none(),
            Self::Link => {
                element.name.local == local_name!("a")
                    && matcher.attribute(element, &local_name!("href")).is_some()
            }
            Self::Nth(nth) => nth.matches(matcher.position(node, nth.from_end, nth.of_type)),
            &Self::Only { of_type } => [false, true]
                .into_iter()
                .all(|from_end| matcher.position(node, from_end, of_type) == 1),
            Self::Is(list) => list.iter().any(|selector| selector.matches(matcher, node)),
            Self::Not(list) => !list.iter().any(|selector| selector.matches(matcher, node)),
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
    fn matches(self, position: u32) -> bool {
        let distance = i64::from(position) - i64::from(self.offset);
        match i64::from(self.step) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html;

    const PAGE: &str = "<div id=top class='a b'>\
        <p title='one two' lang=en-US>1</p>text<p class=b>2</p><!-- c --><a href=x>3</a>\
        <section><p>4</p></section></div>";

    fn parse(selector: &str) -> Option<Selector> {
        let mut input = Parser::new(selector);
        let mut room = usize::MAX;
        let list = input.parse_entirely(|input| parse_list(input, &mut room));
        let mut list = list.ok()?;
        assert_eq!(list.len(), 1);
        list.pop()
    }

    /// The text of every `<p>` and `<a>` in the page that matches.
    fn matching(selector: &str) -> String {
        let dom = html::parse(PAGE.as_bytes()).unwrap();
        let selector = parse(selector).unwrap_or_else(|| panic!("invalid: {selector}"));
        let mut matcher = Matcher::new(&dom);
        let mut result = String::new();
        let mut node = Some(Dom::DOCUMENT);
        while let Some(id) = node {
            if let NodeData::Text(text) = &dom.node(id).data
                && let Some(parent) = dom.node(id).parent
                && element(&dom, parent).unwrap().name.local != local_name!("div")
                && selector.matches(&mut matcher, parent)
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
        assert_eq!(matching("a ~ p"), "");
        assert_eq!(matching("p ~ p ~ section > p"), "4");
        // No sibling of the section works, but one of an element around it does.
        assert_eq!(matching("head ~ body p"), "124");
        assert_eq!(matching("head ~ * p"), "124");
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
        assert_eq!(matching("p:nth-of-type(2)"), "2");
        assert_eq!(matching(":nth-last-child(2)"), "3");
        assert_eq!(matching("p:nth-child(n-2147483648)"), "124");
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

    /// Tries a selector on every node. Returns how often it matches and how much
    /// work that was.
    fn count(page: &str, selector: &str) -> (usize, usize) {
        let dom = html::parse(page.as_bytes()).unwrap();
        let selector = parse(selector).unwrap();
        let mut matcher = Matcher::new(&dom);
        let nodes = dom.page_nodes();
        let count = nodes
            .filter(|&node| selector.matches(&mut matcher, node))
            .count();
        (count, matcher.work_done())
    }

    #[test]
    fn siblings_are_not_counted_for_each_of_them() {
        let page = "<p>".repeat(1000);
        for selector in [
            "p:nth-child(2)",
            "p:nth-last-of-type(2)",
            "p:nth-child(n+1000)",
        ] {
            let (matches, work) = count(&page, selector);
            assert_eq!(matches, 1, "{selector}");
            assert!(work < 5000, "{selector}: {work}");
        }
        assert_eq!(count(&page, "p:nth-child(even)").0, 500);
    }

    #[test]
    fn several_siblings_do_not_take_polynomial_time() {
        let (matches, work) = count(&"<p>".repeat(100), "a ~ p ~ p ~ p ~ p");
        assert_eq!(matches, 0);
        assert!(work < 100_000, "{work}");
    }

    #[test]
    fn matching_stops_when_it_takes_too_much_work() {
        let dom = html::parse("<p><b>x".as_bytes()).unwrap();
        let bold = dom.page_nodes().nth(5).unwrap();
        let mut matcher = Matcher::new(&dom);
        let matches =
            |selector, matcher: &mut Matcher| parse(selector).unwrap().matches(matcher, bold);
        assert!(matches("p b", &mut matcher));
        matcher.exhaust();
        assert!(!matches("p b", &mut matcher));
        assert!(matches("b", &mut matcher));
    }

    #[test]
    fn long_attributes_take_more_work() {
        let page = |length| format!("<p class='{}'>", "a ".repeat(length));
        let work = |length| count(&page(length), "p.b").1;
        assert!(work(100_000) > work(1) + 1000);

        // So do many of them, for every condition that looks for one.
        let many: String = (0..2000).map(|i| format!(" a{i}")).collect();
        for selector in ["p[x]", "p.x", "p#x", "a:link"] {
            let tag = &selector[..1];
            let (_, work) = count(&format!("<{tag}{many}>"), selector);
            assert!(work > 100, "{selector}: {work}");
        }
    }

    #[test]
    fn every_condition_is_work() {
        for condition in ["[x]", ".a", "#b", ":first-child", ":empty"] {
            let selector = format!("p{}.c", condition.repeat(1000));
            let (matches, work) = count("<p x class=a id=b>", &selector);
            assert_eq!(matches, 0);
            assert!(work > 1000, "{condition}: {work}");
        }
    }

    #[test]
    fn nested_lists_do_not_overflow_the_stack() {
        let nested = |levels| {
            (0..levels).fold("p".to_string(), |inner, _| {
                format!("p:is({inner}){}", " + p".repeat(99))
            })
        };
        assert!(parse(&nested(2)).is_some());
        assert!(parse(&nested(3)).is_none());
    }

    #[test]
    fn nested_descendants_do_not_take_exponential_time() {
        let page = "<div>".repeat(200) + "<p>x";
        let dom = html::parse(page.as_bytes()).unwrap();
        let selector = parse(&("section ".to_string() + &"div ".repeat(40) + "p")).unwrap();
        let mut matcher = Matcher::new(&dom);
        for node in dom.page_nodes() {
            assert!(!selector.matches(&mut matcher, node));
        }
    }
}
