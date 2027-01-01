//! Parses CSS selectors and matches them against the document.

use std::collections::HashMap;
use std::rc::Rc;

use cssparser::{ParseError, Parser, Token, match_ignore_ascii_case, parse_nth};
use html5ever::{LocalName, QualName, local_name, ns};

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
    /// Whether there is anything in it that batbut cannot tell, see [`Part::Unsure`].
    is_unsure: bool,
    /// Whether it is for something that cannot be on a page that was just opened,
    /// such as what the mouse points to.
    pub is_never: bool,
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
    Attribute {
        name: LocalName,
        test: AttributeTest,
        value: Box<str>,
        ignore_case: bool,
    },
    Root,
    Empty,
    Link,
    /// Not a custom element.
    Defined,
    State(State),
    Nth(Nth),
    Only {
        of_type: bool,
    },
    Is(Vec<Selector>),
    /// `&`, which is like `:is()` with the selectors of the rule around this one.
    Parent(Rc<Vec<Selector>>),
    Not(Vec<Selector>),
    /// Valid, but never true here: pseudo-elements and states like `:hover`.
    Never,
    /// Valid, but batbut cannot tell, so it does not match. Inside `:not()` that
    /// would hide things that are there to be seen, so such rules are left out.
    Unsure,
}

/// What an element is like before anyone has used the page.
#[derive(Clone, Copy, Debug)]
enum State {
    Open,
    Checked,
    Disabled,
    Enabled,
    Required,
    Optional,
    PlaceholderShown,
    /// It is what the address points to.
    Target,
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

/// What selectors are parsed in.
struct Scope<'a> {
    /// How many conditions there can still be.
    room: &'a mut usize,
    /// What `&` stands for, in a rule inside of another one.
    parent: Option<&'a Rc<Vec<Selector>>>,
    has_parent: bool,
}

impl Scope<'_> {
    /// Takes `parts` from the room that is left. All parents are looked at each time
    /// that a rule refers to them.
    fn pay(&mut self, parts: usize) -> Result<()> {
        let room = self.room.checked_sub(parts);
        *self.room = room.unwrap_or(0);
        room.map(|_| ()).ok_or_else(ParseError::unexpected_token)
    }
}

/// Parses selectors with at most `room` conditions, and lowers that by how many
/// there are.
pub fn parse_list(input: &mut Parser, room: &mut usize) -> Result<Vec<Selector>> {
    let mut scope = Scope {
        room,
        parent: None,
        has_parent: false,
    };
    parse_all(input, &mut scope)
}

/// The same for a rule inside of one for `parent`. What does not say where that is,
/// is somewhere inside of it.
pub fn parse_nested_list(
    input: &mut Parser,
    room: &mut usize,
    parent: &Rc<Vec<Selector>>,
) -> Result<Vec<Selector>> {
    let mut scope = Scope {
        room,
        parent: Some(parent),
        has_parent: false,
    };
    input.parse_comma_separated(|input| {
        scope.has_parent = false;
        parse_selector(input, &mut scope, true)
    })
}

fn parse_all(input: &mut Parser, scope: &mut Scope) -> Result<Vec<Selector>> {
    input.parse_comma_separated(|input| parse_selector(input, scope, false))
}

/// Like [`parse_list`], but goes on with the others if it does not know a selector.
fn parse_known(input: &mut Parser, scope: &mut Scope) -> Result<Vec<Selector>> {
    input.parse_comma_separated(|input| {
        let known = input.try_parse(|input| -> Result<Selector> {
            let selector = parse_selector(input, scope, false)?;
            input.expect_exhausted()?;
            Ok(selector)
        });
        Ok(known.unwrap_or_else(|_: ParseError<()>| {
            skip(input);
            Selector {
                compounds: vec![Compound {
                    parts: vec![Part::Unsure],
                    combinator: None,
                }],
                specificity: 0,
                depth: 1,
                is_unsure: true,
                is_never: false,
            }
        }))
    })
}

pub(crate) fn skip(input: &mut Parser) {
    while input.next().is_ok() {}
}

fn parse_selector(input: &mut Parser, scope: &mut Scope, is_nested: bool) -> Result<Selector> {
    // Most have only one, so more room than that would be a waste.
    let mut compounds: Vec<Compound> = Vec::with_capacity(1);
    let mut combinator = None;
    let mut leads = false;
    if let Some(parent) = scope.parent.filter(|_| is_nested) {
        scope.pay(parent.len())?;
        input.skip_whitespace();
        let explicit = input.try_parse(parse_combinator).ok();
        leads = explicit.is_some();
        combinator = Some(explicit.unwrap_or(Combinator::Descendant));
        compounds.push(Compound {
            parts: vec![Part::Parent(parent.clone())],
            combinator: None,
        });
    }
    loop {
        input.skip_whitespace();
        compounds.push(Compound {
            parts: parse_compound(input, scope)?,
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
        let explicit = input.try_parse(parse_combinator);
        combinator = Some(match explicit {
            Ok(combinator) => combinator,
            Err(_) if space => Combinator::Descendant,
            Err(error) => return Err(error),
        });
    }

    if is_nested && scope.has_parent && !leads {
        // It says itself where the parent is.
        compounds.remove(0);
        compounds[0].combinator = None;
    }

    let parts = || compounds.iter().flat_map(|compound| &compound.parts);
    let specificity = parts().map(Part::specificity).fold(0, add_specificity);
    let inside = parts().flat_map(Part::selectors).map(|inner| inner.depth);
    let depth = compounds.len() as u32 + inside.max().unwrap_or(0);
    if depth > MAX_DEPTH as u32 {
        return Err(ParseError::unexpected_token());
    }
    let is_unsure = parts().any(|part| match part {
        Part::Unsure => true,
        Part::Is(_) | Part::Parent(_) => part.selectors().iter().any(|inner| inner.is_unsure),
        _ => false,
    });
    let is_never = parts().any(|part| match part {
        Part::Never => true,
        Part::Parent(list) => list.iter().all(|parent| parent.is_never),
        _ => false,
    });
    compounds.reverse();
    Ok(Selector {
        compounds,
        specificity,
        depth,
        is_unsure,
        is_never,
    })
}

fn parse_compound(input: &mut Parser, scope: &mut Scope) -> Result<Vec<Part>> {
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
            Token::Colon => parts.push(parse_pseudo(input, scope)?),
            Token::Delim('&') => {
                scope.has_parent = true;
                parts.push(match scope.parent {
                    Some(parent) => {
                        scope.pay(parent.len())?;
                        Part::Parent(parent.clone())
                    }
                    None => Part::Root,
                });
            }
            _ => {
                input.reset(&start);
                break;
            }
        }
        *scope.room = scope
            .room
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
        return Ok(Part::Attribute {
            name,
            test: AttributeTest::Exists,
            value: "".into(),
            ignore_case: false,
        });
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
    let mut value: Box<str> = (&**input.expect_ident_or_string()?).into();
    let flag = input.try_parse(|input| input.expect_ident().cloned());
    let ignore_case = match flag.as_deref() {
        Ok("i" | "I") => true,
        Ok("s" | "S") | Err(_) => false,
        Ok(_) => return Err(ParseError::unexpected_token()),
    };
    if ignore_case {
        value.make_ascii_lowercase();
    }
    Ok(Part::Attribute {
        name,
        test,
        value,
        ignore_case,
    })
}

/// Parses what follows the first colon.
fn parse_pseudo(input: &mut Parser, scope: &mut Scope) -> Result<Part> {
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
            Token::Function(_) => input.parse_nested_block(|input| {
                skip(input);
                Ok(Part::Never)
            }),
            _ => Err(ParseError::unexpected_token()),
        },
        Token::Ident(name) => Ok(match_ignore_ascii_case! { &name,
            "root" | "scope" => Part::Root,
            "empty" => Part::Empty,
            "link" | "any-link" | "-webkit-any-link" => Part::Link,
            "first-child" => nth(0, 1, false, false),
            "last-child" => nth(0, 1, true, false),
            "first-of-type" => nth(0, 1, false, true),
            "last-of-type" => nth(0, 1, true, true),
            "only-child" => Part::Only { of_type: false },
            "only-of-type" => Part::Only { of_type: true },
            "defined" => Part::Defined,
            "open" => Part::State(State::Open),
            "checked" => Part::State(State::Checked),
            "disabled" => Part::State(State::Disabled),
            "enabled" => Part::State(State::Enabled),
            "required" => Part::State(State::Required),
            "optional" => Part::State(State::Optional),
            "placeholder-shown" => Part::State(State::PlaceholderShown),
            "target" => Part::State(State::Target),
            // What nobody has done or can do here.
            "hover" | "active" | "focus" | "focus-within" | "focus-visible" | "visited"
            | "target-within" | "before" | "after" | "first-line" | "first-letter" | "autofill"
            | "-webkit-autofill" | "fullscreen" | "modal" | "popover-open" | "picture-in-picture"
            | "playing" | "user-valid" | "user-invalid" | "host" => Part::Never,
            "blank" | "default" | "in-range" | "indeterminate" | "invalid" | "local-link" | "muted"
            | "out-of-range" | "paused" | "read-only" | "read-write" | "valid" => Part::Unsure,
            _ => return Err(ParseError::unexpected_token()),
        }),
        Token::Function(name) => input.parse_nested_block(|input| {
            let (from_end, of_type) = match_ignore_ascii_case! { &name,
                "nth-child" => (false, false),
                "nth-last-child" => (true, false),
                "nth-of-type" => (false, true),
                "nth-last-of-type" => (true, true),
                // These go on without the selectors that they do not know.
                "is" | "-webkit-any" | "matches" => return parse_known(input, scope).map(Part::Is),
                "where" => {
                    let mut list = parse_known(input, scope)?;
                    list.iter_mut().for_each(|selector| selector.specificity = 0);
                    return Ok(Part::Is(list));
                },
                "not" => {
                    let list = parse_all(input, scope)?;
                    if list.iter().any(|selector| selector.is_unsure) {
                        return Err(ParseError::unexpected_token());
                    }
                    return Ok(Part::Not(list));
                },
                "has" | "lang" | "dir" | "state" => {
                    skip(input);
                    return Ok(Part::Unsure);
                },
                _ => return Err(ParseError::unexpected_token()),
            };
            let (step, offset) = parse_nth(input)?;
            if input
                .try_parse(|input| input.expect_ident_matching("of"))
                .is_ok()
            {
                skip(input);
                return Ok(Part::Unsure);
            }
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

fn parse_combinator(input: &mut Parser) -> Result<Combinator> {
    Ok(match input.next()? {
        Token::Delim('>') => Combinator::Child,
        Token::Delim('+') => Combinator::NextSibling,
        Token::Delim('~') => Combinator::LaterSibling,
        _ => return Err(ParseError::unexpected_token()),
    })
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
        .or_else(|| {
            // Saves trying rules inside of others on every element.
            find(|part| match part {
                Part::Parent(list) if list.len() == 1 => Some(list[0].key()),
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
            Self::Is(_) | Self::Not(_) | Self::Parent(_) => {
                let list = self.selectors();
                list.iter().map(|s| s.specificity).max().unwrap_or(0)
            }
            _ => CLASS,
        }
    }

    /// The selectors inside this one.
    fn selectors(&self) -> &[Selector] {
        match self {
            Self::Is(list) | Self::Not(list) => list,
            Self::Parent(list) => list,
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
            Self::Attribute {
                name,
                test,
                value: expected,
                ignore_case,
            } => matcher.attribute(element, name).is_some_and(|value| {
                if *ignore_case {
                    test.matches(&value.to_ascii_lowercase(), expected)
                } else {
                    test.matches(value, expected)
                }
            }),
            Self::Root => dom.node(node).parent == Some(Dom::DOCUMENT),
            Self::Empty => {
                let mut child = dom.node(node).first_child;
                while let Some(id) = child
                    && matches!(dom.node(id).data, NodeData::Comment)
                {
                    matcher.work(1);
                    child = dom.node(id).next_sibling;
                }
                child.is_none()
            }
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
            // Only scripts can define others.
            Self::Defined => element.name.ns != ns!(html) || !element.name.local.contains('-'),
            // Each level of rules can have a list, and all of them are tried.
            Self::Parent(list) => list
                .iter()
                .any(|selector| !matcher.is_exhausted() && selector.matches(matcher, node)),
            Self::State(state) => state.matches(matcher, node, element),
            Self::Never | Self::Unsure => false,
        }
    }
}

impl State {
    fn matches<'a>(self, matcher: &mut Matcher<'a>, node: NodeId, element: &'a Element) -> bool {
        let dom = matcher.dom;
        if element.name.ns != ns!(html) {
            return false;
        }
        let name = &*element.name.local;
        let mut get = |name: LocalName| matcher.attribute(element, &name);
        let is_field = matches!(name, "input" | "select" | "textarea");
        let is_one_of = |kind: &str, kinds: &[&str]| {
            let mut kinds = kinds.iter();
            kinds.any(|other| kind.eq_ignore_ascii_case(other))
        };
        match self {
            Self::Target => dom
                .target
                .as_deref()
                .is_some_and(|target| get(local_name!("id")) == Some(target)),
            Self::Open => {
                matches!(name, "details" | "dialog") && get(local_name!("open")).is_some()
            }
            Self::Checked if name == "option" => get(local_name!("selected")).is_some(),
            Self::Checked => {
                let kind = get(local_name!("type")).unwrap_or_default();
                name == "input"
                    && get(local_name!("checked")).is_some()
                    && is_one_of(kind, &["checkbox", "radio"])
            }
            Self::Disabled | Self::Enabled => {
                let is_disabled = get(local_name!("disabled")).is_some();
                (is_field || matches!(name, "button" | "fieldset" | "optgroup" | "option"))
                    && is_disabled == matches!(self, Self::Disabled)
            }
            Self::Required | Self::Optional => {
                let is_required = get(local_name!("required")).is_some();
                is_field && is_required == matches!(self, Self::Required)
            }
            Self::PlaceholderShown => {
                let without = [
                    "button",
                    "checkbox",
                    "color",
                    "date",
                    "datetime-local",
                    "file",
                    "hidden",
                    "image",
                    "month",
                    "radio",
                    "range",
                    "reset",
                    "submit",
                    "time",
                    "week",
                ];
                let placeholder = get(local_name!("placeholder")).unwrap_or_default();
                let value = get(local_name!("value")).unwrap_or_default();
                let kind = get(local_name!("type")).unwrap_or_default();
                let is_empty = match name {
                    "textarea" => dom.node(node).first_child.is_none(),
                    "input" => value.is_empty() && !is_one_of(kind, &without),
                    _ => false,
                };
                is_empty && !placeholder.is_empty()
            }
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
        assert_eq!(matching("[title='ONE Two']"), "");
        assert_eq!(matching("[title='ONE Two' i]"), "1");
        assert_eq!(matching("[title=ONE\\ Two I]"), "1");
        assert_eq!(matching("[title='one two' s]"), "1");
        assert!(parse("[title=one x]").is_none());
        assert!(parse("[title=one i i]").is_none());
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
    fn unknown_selectors_in_a_list_do_not_spoil_the_others() {
        assert_eq!(matching(":is(:unknown, section) > p"), "4");
        assert_eq!(matching(":where(p:unknown(a, b), .b)"), "2");
        assert_eq!(matching("p:is(:unknown)"), "");
        // This would match more than it should.
        assert!(parse(":not(:unknown, p)").is_none());
        for inner in [
            ":is(:unknown)",
            ":is(a, :where(:has(b)))",
            ":has(b)",
            ":valid",
            ":lang(en)",
            ":nth-child(1 of p)",
            ":is(:not(a):read-only)",
        ] {
            assert!(parse(&format!("p:not({inner})")).is_none(), "{inner}");
            assert!(parse(&format!("p{inner}")).is_some(), "{inner}");
        }
        assert_eq!(matching("p:is(:has(b), .b)"), "2");
        assert_eq!(matching("p:is()"), "");
        assert_eq!(matching("p::part(a b)"), "");
        // Errors inside of errors do not make it look again and again.
        let deep = ":is(".repeat(100) + "!" + &")!".repeat(100);
        assert_eq!(matching(&format!("p:is({deep}, .b)")), "2");
    }

    #[test]
    fn comments_and_text_count_for_empty_elements() {
        for (selector, page, expected) in [
            (":empty", "<p><!-- a --><!-- b --></p>", true),
            (":empty", "<p><!-- a --> </p>", false),
            (
                ":placeholder-shown",
                "<textarea placeholder=a></textarea>",
                true,
            ),
            (
                ":placeholder-shown",
                "<textarea placeholder=a>b</textarea>",
                false,
            ),
        ] {
            let dom = html::parse(page.as_bytes()).unwrap();
            let mut elements = dom
                .page_nodes()
                .filter(|&node| element(&dom, node).is_some());
            let last = elements.by_ref().last().unwrap();
            let selector = parse(selector).unwrap();
            assert_eq!(
                selector.matches(&mut Matcher::new(&dom), last),
                expected,
                "{page}"
            );
        }
    }

    #[test]
    fn states_are_those_of_a_page_that_was_just_opened() {
        for (element, yes, no) in [
            ("<details open>", ":open", ""),
            ("<details>", "", ":open"),
            ("<dialog open>", ":open", ""),
            (
                "<p open checked disabled>",
                "",
                ":open :checked :disabled :enabled :optional",
            ),
            (
                "<input type=Radio checked>",
                ":checked :enabled :optional",
                ":disabled",
            ),
            ("<input type=checkbox>", "", ":checked"),
            (
                "<input type=text checked required>",
                ":required",
                ":checked :optional",
            ),
            ("<select disabled>", ":disabled", ":enabled"),
            ("<input placeholder=a>", ":placeholder-shown", ""),
            (
                "<input type=search placeholder=a value=''>",
                ":placeholder-shown",
                "",
            ),
            ("<input placeholder=a value=b>", "", ":placeholder-shown"),
            ("<input placeholder=''>", "", ":placeholder-shown"),
            (
                "<input type=submit placeholder=a>",
                "",
                ":placeholder-shown",
            ),
            ("<input>", "", ":placeholder-shown"),
        ] {
            let tag = element[1..].split([' ', '>']).next().unwrap();
            for (states, expected) in [(yes, 1), (no, 0)] {
                for state in states.split_whitespace() {
                    let (matches, _) = count(element, &format!("{tag}{state}"));
                    assert_eq!(matches, expected, "{element} {state}");
                    let (matches, _) = count(element, &format!("{tag}:not({state})"));
                    assert_eq!(matches, 1 - expected, "{element} {state}");
                }
            }
        }
    }

    #[test]
    fn states_that_never_occur_do_not_match() {
        assert_eq!(matching("p:not(:popover-open)"), "124");
        assert_eq!(matching("p:fullscreen"), "");
        // Only scripts define elements with a dash in their name.
        let page = "<a-b>x</a-b><p>y";
        assert_eq!(count(page, "a-b:defined").0, 0);
        assert_eq!(count(page, "a-b:not(:defined)").0, 1);
        assert_eq!(count(page, "p:defined").0, 1);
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
