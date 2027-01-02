//! Turns a page into text, for those who do not look at it in a window: people in
//! a terminal, programs and AI.
//!
//! This goes by the document and its styles instead of by [`crate::layout`], which
//! forgets the text as soon as it knows where the glyphs go. Text that a person
//! would not see is left out, and nothing in the result can control a terminal.
//!
//! With [`Marks`], everything that a person could use has its number behind it, as in
//! `Next page[e12]`, and nothing that the page says can look like such a mark.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use encoding_rs::Encoding;
use html5ever::{LocalName, local_name, ns};
use unicode_width::UnicodeWidthChar;
use url::Url;

use crate::css::{self, Display, ListStyle, Side};
use crate::dom::{Dom, Element, Node, NodeData, NodeId};
use crate::forms::{self, Control, States, quotable};
use crate::layout;
use crate::page::Form;
use crate::style::{self, Length, Style, Styles};
use crate::text::{self, Filter};

/// For all text of a page, in bytes. Indentation and empty cells can take more
/// room than the page itself. What comes after this is left out.
const MAX_TEXT: usize = 16 << 20;
/// How many lists and quotes around a line can be seen.
const MAX_DEPTH: usize = 8;
/// Longer addresses are not for people, and have room to hide something.
pub(crate) const MAX_ADDRESS: usize = 2048;
/// For all addresses of a page together, in bytes.
const MAX_ADDRESSES: usize = 4 << 20;
/// Columns that are kept apart. Cells can claim a thousand of them each.
const MAX_COLUMNS: usize = 1000;
/// The same as in a window.
const MAX_DESCRIPTION: usize = 4096;
/// Spaces in a row that are kept.
const MAX_SPACES: usize = 1000;
/// Longer text that is raised is not an exponent. In bytes.
const MAX_POWER: usize = 100;
/// What is at most this large, in pixels, cannot be seen.
const TINY: f32 = 1.0;
/// The longest part of a formula that gets brackets, in bytes.
const MAX_FORMULA: usize = 4096;
/// How many groups around a place are looked at each time.
const MAX_NEAR: usize = 16;
/// How far back a list of numbers can start, in bytes.
const MAX_LIST: usize = 200;
/// A price with its currency, in bytes.
const MAX_PRICE: usize = 24;
/// A box in a line that is at most this large, in bytes and nodes, can be put
/// together in that line, such as a fraction.
const MAX_FRAGMENT: usize = 60;
/// The same with a line between an upper and a lower part.
const MAX_FRACTION: usize = 200;
const MAX_FRAGMENT_NODES: usize = 32;
/// Pages that need a script have less text than this without it, in bytes.
const MAX_SHELL: usize = 300;
/// Even less, such as "Loading…".
const MAX_PLACEHOLDER: usize = 40;
/// With a place for the page that is still empty, there can be a menu and a footer.
const MAX_FRAME: usize = 1500;

/// The name or value of a control, in characters.
const MAX_NAME: usize = 200;
/// Of the attribute `role`, which can be very long and on every element.
const MAX_ROLE: usize = 64;
/// What is read to find a name for one link or button without words, in bytes.
const MAX_HINTS: usize = 4096;
/// Options of a `<select>` that are listed besides the chosen ones, and how long each
/// can be, in characters.
const MAX_OPTIONS: usize = 10;
const MAX_OPTION: usize = 40;
/// What pages say about something without text.
const HINTS: [&str; 2] = ["aria-label", "title"];
/// A button or link with more in it than this is not only a few words or an image.
const MAX_BUTTON_NODES: usize = 64;

/// A document and what is needed to read it.
pub struct Source<'a> {
    pub dom: &'a Dom,
    pub styles: &'a Styles,
    /// Where the page is from.
    pub url: &'a Url,
    /// What its links are relative to.
    pub base: &'a Url,
    /// What the rest of them is sent in.
    pub encoding: &'static Encoding,
    pub form: Form,
    /// Numbers of the controls, if they should be marked.
    pub marks: Option<&'a Marks>,
}

/// Which number each control has.
#[derive(Debug, Default)]
pub struct Marks {
    numbers: HashMap<NodeId, usize>,
}

impl Marks {
    /// Numbers the controls from `first` on.
    pub fn new(controls: &[NodeId], first: usize) -> Self {
        Self {
            numbers: controls.iter().copied().zip(first..).collect(),
        }
    }

    pub fn number(&self, node: NodeId) -> Option<usize> {
        self.numbers.get(&node).copied()
    }
}

/// A page as text.
#[derive(Debug, Default)]
pub struct Reading {
    /// Every paragraph is one line. Has no characters that cannot be seen, apart
    /// from line breaks and the few that [`Filter`] leaves.
    pub text: String,
    /// In the order of `text`.
    pub links: Vec<Link>,
    /// Where the links lead, each address once.
    pub addresses: Vec<String>,
    /// Where the code is, with the lines around it.
    pub code: Vec<Range<usize>>,
    /// How many characters were left out because nobody can see them on the page,
    /// apart from those that help to break lines.
    pub hidden: usize,
    /// Whether the page seems to be empty until a script has filled it.
    pub needs_script: bool,
    /// Whether the end is missing because the page is too long.
    pub is_cut: bool,
    /// The marks such as `[e12]` in `text`, in order. Anything else there that looks
    /// like one is from the page, and was changed so that it does not anymore.
    pub marks: Vec<Mark>,
    /// Where the only `<main>` starts, if there is exactly one that is visible.
    pub main: Option<usize>,
    /// Where the element starts that the address points to.
    pub target: Option<usize>,
}

/// Where the number of a control is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// With both brackets.
    pub range: Range<usize>,
    pub number: usize,
    /// Where a link leads: its place in [`Reading::addresses`].
    pub address: Option<usize>,
}

/// A link to another page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    /// Where its text ends in [`Reading::text`].
    pub end: usize,
    /// Its place in [`Reading::addresses`].
    pub address: usize,
}

pub fn read(source: &Source) -> Reading {
    read_up_to(MAX_TEXT, source)
}

fn read_up_to(max_text: usize, source: &Source) -> Reading {
    let mut reader = Reader {
        source,
        reading: Reading {
            is_cut: source.dom.is_cut,
            ..Reading::default()
        },
        filter: Filter::default(),
        breaks: 0,
        space: false,
        kept_spaces: 0,
        column: 0,
        struck: false,
        levels: Vec::new(),
        lists: Vec::new(),
        heading: None,
        one_line: None,
        fence: None,
        table: None,
        anchors: Vec::new(),
        groups: Vec::new(),
        group_starts: false,
        number_end: None,
        gap: None,
        glue: None,
        fractions: Vec::new(),
        quotes: Vec::new(),
        last_button: None,
        math: None,
        noscript: None,
        fallback: 0,
        has_image: false,
        known: HashMap::new(),
        address_bytes: 0,
        states: source.marks.map(|_| States::new(source.dom)),
        drawn: HashMap::new(),
        marks: Vec::new(),
        large_buttons: Vec::new(),
        is_on_button: false,
        mark_end: None,
        main: Landmark::default(),
        target: Landmark::default(),
        named_target: Landmark::default(),
        mains: 0,
        main_node: None,
    };
    reader.find_drawn();
    reader.walk(max_text);
    reader.finish()
}

struct Reader<'a> {
    source: &'a Source<'a>,
    reading: Reading,
    filter: Filter,
    /// Line breaks to write before the next character. At the start and end of the
    /// page they go away.
    breaks: usize,
    /// Whether there is a space before the next character, unless a line ends.
    space: bool,
    /// Spaces that also count at the start of a line, as in `<pre>`.
    kept_spaces: usize,
    /// Number of characters in this line.
    column: usize,
    /// Whether the text so far ends in the middle of `~~struck~~` text.
    struck: bool,
    /// The list items and quotes around the current position.
    levels: Vec<Level>,
    /// The lists around the current position.
    lists: Vec<List>,
    /// Number of `#` to write at the start of the next line.
    heading: Option<usize>,
    /// The heading or cell that has to fit in one line.
    one_line: Option<NodeId>,
    fence: Option<Fence>,
    table: Option<Table>,
    anchors: Vec<Anchor<'a>>,
    groups: Vec<Group>,
    /// Whether the next character is the first one in the last of `groups`.
    group_starts: bool,
    /// Where a number ended that the next character must not seem to be part of,
    /// and whether that also goes for letters.
    number_end: Option<(usize, bool)>,
    /// The last place where there is room between what is on both sides.
    gap: Option<Gap>,
    /// Where the next block does not start with a space, if it has to fit in a line.
    glue: Option<usize>,
    /// The fractions around the current position, and the upper part of each.
    fractions: Vec<(NodeId, NodeId)>,
    /// The `<q>` around the current position.
    quotes: Vec<NodeId>,
    /// Where the text of a link or button just ended.
    last_button: Option<usize>,
    /// The outermost formula.
    math: Option<NodeId>,
    /// The outermost `<noscript>` and where its text starts.
    noscript: Option<(NodeId, usize)>,
    /// How much of the text is for browsers without scripts.
    fallback: usize,
    has_image: bool,
    /// The place of every address in the list.
    known: HashMap<String, usize>,
    address_bytes: usize,
    /// How the controls are, if they get marks.
    states: Option<States>,
    /// By label: the checkboxes and radio buttons that only their label shows.
    drawn: HashMap<NodeId, Vec<NodeId>>,
    /// In the order of the text.
    marks: Vec<PlacedMark>,
    /// The buttons around the current position that have too much in them for a mark.
    large_buttons: Vec<LargeButton>,
    /// Whether the text goes into the mark of a button, which is written later.
    is_on_button: bool,
    /// Where the last mark ends that is in the text already.
    mark_end: Option<usize>,
    main: Landmark,
    /// What has the id that the address points to, and what only has it as its name.
    target: Landmark,
    named_target: Landmark,
    /// How many `<main>` there are, without those inside another one.
    mains: usize,
    main_node: Option<NodeId>,
}

/// A mark while the page is read.
struct PlacedMark {
    /// Empty if the mark belongs behind text. Those are written in the end, so that
    /// everything that looks at the text before that works as without them.
    range: Range<usize>,
    number: usize,
    is_off: bool,
    address: Option<usize>,
}

struct LargeButton {
    node: NodeId,
    number: usize,
    /// Length of the text before it.
    start: usize,
}

/// A place that the text can be read from.
#[derive(Clone, Copy, Default)]
enum Landmark {
    #[default]
    Missing,
    /// It is where the next character will be.
    Next,
    At(usize),
}

impl Landmark {
    /// The text goes on at `place`.
    fn arrive(&mut self, place: usize) {
        if matches!(self, Self::Next) {
            *self = Self::At(place);
        }
    }

    /// Keeps it in its place after `length` bytes were added at `start`.
    fn shift(&mut self, start: usize, length: usize) {
        if let Self::At(place) = self
            && *place > start
        {
            *place += length;
        }
    }

    fn place(self) -> Option<usize> {
        match self {
            Self::At(place) => Some(place),
            _ => None,
        }
    }
}

/// Room between two pieces of text in a line.
#[derive(Clone, Copy, Debug)]
struct Gap {
    /// Length of the text before it.
    at: usize,
    width: Width,
    /// Whether that text is the end of a box with room inside, which has more than
    /// one character.
    ends_box: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Width {
    /// As around keys and labels. It only matters next to numbers.
    Narrow,
    /// Nobody would read both sides as one word.
    Wide,
}

/// In which direction text is moved out of its line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shift {
    Up,
    Down,
}

/// Something that the lines inside of it are indented for.
struct Level {
    node: NodeId,
    /// What to write in front of the first line, if that is still to come.
    marker: Option<String>,
    /// What to write in front of the others.
    indent: &'static str,
}

/// A list with items that may have numbers.
struct List {
    node: NodeId,
    /// For the next item.
    number: i32,
    step: i32,
}

/// A `<pre>`, which is put between two lines with backticks.
struct Fence {
    node: NodeId,
    /// Where the first one starts, once it is written.
    start: Option<usize>,
}

/// A table with a line for each row.
struct Table {
    node: NodeId,
    row: Option<NodeId>,
    /// Number of the row, starting at 1.
    number: usize,
    /// For each column, the last row that a cell from further up reaches into.
    taken: Vec<usize>,
    /// Where the next cell goes, unless that place is taken.
    column: usize,
    /// Cells in this row so far, including empty ones in front of them.
    cells: usize,
    /// How many of them still need a `|`.
    unwritten: usize,
    /// Whether there is anything in this row.
    has_text: bool,
}

struct Anchor<'a> {
    node: NodeId,
    /// Length of the text before it.
    start: usize,
    /// As in the document, because many can be open at a time. `None` if it cannot be
    /// opened.
    href: Option<&'a str>,
    is_same_page: bool,
    /// Whether it leads to a place on this page that has a name, such as a note.
    is_reference: bool,
    /// For its mark.
    number: Option<usize>,
    /// What its images say, if there is nothing else to see in it and it gets a mark.
    image_name: Option<String>,
}

/// Text that means something else if what is around it is right next to it, such
/// as the 23 in 10²³.
struct Group {
    node: NodeId,
    kind: GroupKind,
    /// Where its text starts, and whether there is something in front of it.
    start: Option<(usize, bool)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum GroupKind {
    /// `<sup>`, which can also be a footnote.
    Raised {
        is_note: bool,
    },
    /// `<sub>`.
    Lowered,
    /// A link to another place on this page, which can be a footnote.
    Reference,
    /// Under a line, as in 0.3 for a third.
    Overlined,
    // The others are parts of formulas.
    Exponent,
    Index,
    /// What is above or below something: a limit, or only an accent.
    Above,
    Below,
    Numerator,
    Denominator,
    /// The lower number in a binomial coefficient, which has no line in between.
    Choice,
    Root,
    /// The 3 in ³√x.
    Degree,
    /// What the root in ³√x is taken of.
    Radicand,
    /// The lower one of two rows without a line between them.
    Row,
    /// A button with a few words on it, which become part of its mark.
    Button {
        number: usize,
    },
}

impl<'a> Reader<'a> {
    /// Goes through the page with a loop rather than recursion, because pages
    /// decide how deep they are nested.
    fn walk(&mut self, max_text: usize) {
        let dom = self.source.dom;
        let mut node = Dom::DOCUMENT;
        loop {
            if self.reading.text.len() > max_text {
                self.reading.is_cut = true;
                return;
            }
            if self.open(node)
                && let Some(child) = dom.node(node).first_child
            {
                node = child;
                continue;
            }
            loop {
                self.close(node);
                if let Some(next) = dom.node(node).next_sibling {
                    node = next;
                    break;
                }
                match dom.node(node).parent {
                    Some(parent) => node = parent,
                    None => return,
                }
            }
        }
    }

    fn finish(mut self) -> Reading {
        self.end_struck();
        if let Some(fence) = self.fence.take() {
            self.close_fence(&fence);
        }
        self.reading.needs_script = needs_script(
            self.source.dom,
            &self.reading.text,
            self.reading.text.len() - self.fallback,
            self.has_image,
        );
        let mut addresses = vec![String::new(); self.known.len()];
        for (address, place) in self.known {
            addresses[place] = address;
        }
        self.reading.addresses = addresses;
        self.reading.main = self.main.place().filter(|_| self.mains == 1);
        self.reading.target = self.target.place().or(self.named_target.place());
        if self.source.marks.is_some() {
            write_marks(&mut self.reading, self.marks);
            replace_fakes(&mut self.reading);
        }
        self.reading
    }

    /// Returns whether to go on with the children of `node`.
    fn open(&mut self, node: NodeId) -> bool {
        let element = match &self.source.dom.node(node).data {
            NodeData::Document => return true,
            NodeData::Comment => return false,
            NodeData::Text(text) => {
                let parent = self.source.dom.node(node).parent;
                let parent = parent.expect("text has a parent");
                if self.math.is_none() || self.is_in_formula(parent) {
                    self.push_text(parent, text);
                }
                return false;
            }
            NodeData::Element(element) => element,
        };
        let number = self.source.marks.and_then(|marks| marks.number(node));
        if is_never_text(element) {
            if takes_room(element) {
                self.leave_room(Width::Wide);
            }
            let style = self.source.styles.get(node);
            if !self.is_unseen(node) {
                // Only a `<select>` can have a number here.
                let is_line = number.is_some() && starts_line(element, style);
                if is_line {
                    self.break_line(1);
                }
                if let Some(number) = number {
                    self.find_landmarks(node, element);
                    self.push_field(node, element, number);
                }
                if is_line {
                    self.break_line(1);
                }
            }
            return false;
        }
        let name = &element.name.local;
        if *name == local_name!("rp") && self.is_bracket(node) {
            return true;
        }
        let style = self.source.styles.get(node);
        if self.is_unseen(node) {
            let takes_room =
                style.display != Display::None && !is_tiny(style) && !style.is_absolute;
            let is_line = takes_room && starts_line(element, style);
            if is_line {
                self.break_line(1);
            }
            self.skip_hidden(node, element, style);
            if is_line {
                self.break_line(1);
            } else if takes_room {
                self.leave_room(Width::Wide);
            }
            return false;
        }
        self.find_landmarks(node, element);
        if element.name.ns == ns!(mathml) {
            return self.open_math(node, element, style);
        }

        if *name == local_name!("br") {
            self.push_line_break();
            return false;
        }
        if self.open_table_part(node, element) {
            return true;
        }
        if starts_line(element, style) {
            self.break_line(self.distance(element));
            self.open_block(node, element, style);
        }
        if *name == local_name!("img") {
            self.push_description(node, element);
            return false;
        }
        if let Some(number) = number
            && !self.open_control(node, element, number)
        {
            return false;
        }
        if *name == local_name!("input") {
            self.leave_room(Width::Wide);
        }
        self.open_box(node, element, style);
        for control in self.drawn.remove(&node).unwrap_or_default() {
            let marks = self.source.marks;
            if let Some(number) = marks.and_then(|marks| marks.number(control))
                && let NodeData::Element(element) = &self.source.dom.node(control).data
            {
                self.push_field(control, element, number);
                self.leave_room(Width::Wide);
            }
        }

        let is_next = self.last_button == Some(self.reading.text.len());
        if is_button(element) && is_next && self.fence.is_none() {
            // These are next to each other, usually with space between them.
            self.space = true;
        }
        if *name == local_name!("a") {
            let anchor = self.anchor(node, element, number);
            let is_raised = |group: &Group| matches!(group.kind, GroupKind::Raised { .. });
            if anchor.as_ref().is_some_and(|anchor| anchor.is_reference)
                && !self.groups.iter().rev().take(MAX_NEAR).any(is_raised)
            {
                self.open_group(node, GroupKind::Reference);
            }
            self.anchors.extend(anchor);
        } else if *name == local_name!("noscript") && self.noscript.is_none() {
            self.noscript = Some((node, self.reading.text.len()));
        } else if *name == local_name!("q") {
            let quote = if self.quotes.len() % 2 == 0 {
                "“"
            } else {
                "‘"
            };
            self.push_text(node, quote);
            self.quotes.push(node);
        } else if *name == local_name!("rt") && !self.has_brackets(node) {
            self.push_text(node, "(");
        }
        match self.shift(node, element, style) {
            Some(Shift::Up) => {
                // Other links can have a number with an exponent in their text.
                let end = self.reading.text.len();
                let link = self.anchors.last();
                let is_note = link.is_some_and(|link| link.is_reference && link.start == end);
                self.open_group(node, GroupKind::Raised { is_note });
            }
            Some(Shift::Down) => self.open_group(node, GroupKind::Lowered),
            None => {}
        }
        let has_line = has_line(style, Side::Top, Side::Bottom);
        let is_overlined = style.text_decoration.overline && !self.is_overlined(node);
        if (has_line || is_overlined) && self.breaks == 0 && self.reading.text.ends_with('√') {
            // That line says how far the root goes.
            self.open_group(node, GroupKind::Radicand);
        } else if is_overlined {
            self.open_group(node, GroupKind::Overlined);
        }
        true
    }

    /// Whether `element` is raised or lowered in its line. Many pages do that with
    /// other elements than `<sup>`, or with `<sup>` and other rules.
    fn shift(&self, node: NodeId, element: &Element, style: &Style) -> Option<Shift> {
        if element.name.local == local_name!("sup") {
            return Some(Shift::Up);
        } else if element.name.local == local_name!("sub") {
            return Some(Shift::Down);
        }
        let around = self.source.dom.node(node).parent?;
        let around = self.source.styles.get(around);
        // Everything in raised text has the same value.
        if is_block(style) || style.raise == around.raise {
            return None;
        }
        // Boxes with several lines are moved to be in the middle of their line.
        if style.display.is_inline() && self.is_fragment(node, style) {
            return None;
        }
        // Less than what `super` and `sub` do only puts icons in the middle.
        let size = around.font_size.min(style.font_size);
        if style.raise >= 0.3 * size {
            Some(Shift::Up)
        } else if style.raise <= -0.19 * size {
            Some(Shift::Down)
        } else {
            None
        }
    }

    /// Whether the line above `node` is from what is around it.
    fn is_overlined(&self, node: NodeId) -> bool {
        let parent = self.source.dom.node(node).parent;
        parent.is_some_and(|parent| self.source.styles.get(parent).text_decoration.overline)
    }

    /// Whether `node` is the 1 or the 2 in ¹/₂.
    fn is_in_fraction(&self, node: NodeId, shift: Shift) -> bool {
        let dom = self.source.dom;
        let step = |node: NodeId| match shift {
            Shift::Up => dom.node(node).next_sibling,
            Shift::Down => dom.node(node).previous_sibling,
        };
        let Some(slash) = step(node) else {
            return false;
        };
        // Wikipedia puts it in an element of its own.
        let inside = dom.node(slash).first_child.unwrap_or(slash);
        let is_slash = matches!(&dom.node(inside).data, NodeData::Text(text)
            if matches!(text.trim(), "/" | "⁄"));
        let Some(other) = step(slash).filter(|_| is_slash) else {
            return false;
        };
        let NodeData::Element(element) = &dom.node(other).data else {
            return false;
        };
        let other = self.shift(other, element, self.source.styles.get(other));
        other.is_some_and(|other| other != shift)
    }

    /// The upper part of a small box that is a fraction with a line in it.
    fn numerator(&self, node: NodeId, style: &Style) -> Option<NodeId> {
        let Source { dom, styles, .. } = self.source;
        if style.display.is_flex() && !style.is_column {
            return None; // Its parts are next to each other.
        }
        let children = std::iter::successors(dom.node(node).first_child, |&child| {
            dom.node(child).next_sibling
        });
        let is_visible = |child: &NodeId| match &dom.node(*child).data {
            NodeData::Element(_) => styles.get(*child).display != Display::None,
            NodeData::Text(text) => !text.trim().is_empty(),
            _ => false,
        };
        let parts: Vec<NodeId> = children.filter(is_visible).take(4).collect();
        let (upper, middle, lower) = match parts[..] {
            [upper, lower] => (upper, None, lower),
            [upper, middle, lower] => (upper, Some(middle), lower),
            _ => return None,
        };
        let element = |part: NodeId| match &dom.node(part).data {
            NodeData::Element(element) => Some((element, styles.get(part))),
            _ => None,
        };
        let middle = middle.map(element);
        let is_break = matches!(middle, Some(Some((element, _)))
            if element.name.local == local_name!("br"));
        let has_line = |part: NodeId, side: Side, other: Side| {
            element(part).is_some_and(|(_, style)| has_line(style, side, other))
        };
        let is_row = |part: NodeId| {
            let part = element(part);
            part.is_some_and(|(_, part)| part.display.is_block() || style.display.is_flex())
        };
        let is_slash = match middle {
            Some(Some((_, hidden))) if is_tiny(hidden) => {
                matches!(separator(dom, parts[1]).as_deref(), Some("/" | "⁄"))
            }
            Some(_) if !is_break => return None,
            _ => false,
        };
        let is_fraction = element(upper).is_some()
            && (is_row(upper) || is_break)
            && (is_slash
                || has_line(upper, Side::Bottom, Side::Top)
                || has_line(lower, Side::Top, Side::Bottom))
            && has_text(dom, upper)
            && has_text(dom, lower);
        is_fraction.then_some(upper)
    }

    /// Remembers that there is room before whatever comes next.
    fn leave_room(&mut self, width: Width) {
        let at = self.reading.text.len();
        let old = self.gap.filter(|gap| gap.at == at);
        self.gap = Some(Gap {
            at,
            width: old.map_or(width, |old| old.width.max(width)),
            ends_box: false,
        });
    }

    /// How much room there is between a box and what is on `side` of it.
    fn room(&self, node: NodeId, element: &Element, style: &Style, side: Side) -> Option<Width> {
        let dom = self.source.dom;
        let parent = dom.node(node).parent?;
        let is_sign = [local_name!("sup"), local_name!("sub")].contains(&element.name.local);
        if style.display.is_block() || is_sign || parent == Dom::DOCUMENT {
            return None;
        } else if self.source.styles.get(parent).display.is_flex() {
            return Some(Width::Wide);
        }
        // The first letter of an article can be a large one on the side, or have some
        // room around it.
        let apart = match is_letter(dom, node) {
            true => Width::Narrow,
            false => Width::Wide,
        };
        if style.is_absolute || style.floats {
            return Some(apart);
        }
        // About as wide as a space.
        let space = (0.2 * style.font_size).min(4.0);
        let margin = match style.margin[side as usize] {
            _ if style.has_unclear_margin[side as usize] => space,
            Some(Length::Px(margin)) => margin,
            Some(Length::Percent(part)) if part > 0.0 => space,
            _ => 0.0,
        };
        // Columns have a width. So do the boxes of single digits, but a small one.
        let is_column = style.display != Display::Inline
            && matches!(
                style.width,
                Some(Length::Px(60.0..) | Length::Percent(0.001..))
            );
        if is_column {
            return Some(Width::Wide);
        } else if margin >= space.max(1.0) {
            return Some(apart);
        } else if style.display != Display::Inline {
            let is_padded = match style.padding[side as usize] {
                Length::Px(padding) => padding >= 1.0,
                Length::Percent(part) => part > 0.0,
            };
            // The room can also be written in a way that is not supported, such as with
            // `var()`. But single digits can be boxes of one number.
            let has_room = is_padded || margin >= 1.0 || !is_single(dom, node);
            return has_room.then_some(Width::Narrow);
        }
        // Most of these are icons.
        let is_icon = dom.node(node).first_child.is_none()
            && [local_name!("i"), local_name!("span")].contains(&element.name.local);
        (is_icon || margin >= 2.0).then_some(Width::Narrow)
    }

    /// Keeps small boxes with several lines, such as fractions, in the line that
    /// they are in. Others are next to each other if they have room around them.
    fn open_box(&mut self, node: NodeId, element: &Element, style: &Style) {
        if self
            .fractions
            .last()
            .is_some_and(|(_, upper)| *upper == node)
        {
            self.open_group(node, GroupKind::Numerator);
        }
        if !style.display.is_inline() {
            return;
        }
        if self.is_fragment(node, style) {
            if self.one_line.is_none() && self.fence.is_none() {
                self.one_line = Some(node);
            }
            if let Some(upper) = self.numerator(node, style) {
                self.fractions.push((node, upper));
            }
            self.leave_room(Width::Wide);
            self.glue = Some(self.reading.text.len());
        } else if self.shift(node, element, style).is_none()
            && let Some(mut width) = self.room(node, element, style, Side::Left)
        {
            // Two labels next to each other are two words.
            let after_box = self
                .gap
                .is_some_and(|gap| gap.at == self.reading.text.len() && gap.ends_box);
            if after_box && !is_single(self.source.dom, node) {
                width = Width::Wide;
            }
            self.leave_room(width);
        }
    }

    fn close_box(&mut self, node: NodeId, element: &Element, style: &Style) {
        if let Some(&(fraction, upper)) = self.fractions.last() {
            if upper == node {
                // Everything else in there is below the line.
                self.open_group(fraction, GroupKind::Denominator);
            } else if fraction == node {
                self.fractions.pop();
            }
        }
        if !style.display.is_inline() || self.is_unseen(node) {
            return;
        }
        if self.is_fragment(node, style) {
            // If nothing was written, the space is from before the box.
            if self.glue != Some(self.reading.text.len()) {
                self.space = false;
            }
            self.leave_room(Width::Wide);
        } else if let Some(width) = self.room(node, element, style, Side::Right) {
            self.leave_room(width);
            if let Some(gap) = &mut self.gap {
                gap.ends_box = !is_single(self.source.dom, node);
            }
        }
    }

    /// Looks for checkboxes and radio buttons that are hidden, and drawn by their label
    /// instead. A click on the label changes them.
    fn find_drawn(&mut self) {
        let Source { dom, marks, .. } = self.source;
        let Some(marks) = marks else { return };
        let element = |node: NodeId| match &dom.node(node).data {
            NodeData::Element(element) => Some(element),
            _ => None,
        };
        let is_label = |element: &Element| element.name.local == local_name!("label");
        let name_in = |element: &'a Element, attribute: &LocalName| {
            let name = element.attribute(attribute);
            name.filter(|name| name.len() <= MAX_ADDRESS)
        };
        let (mut controls, mut labels) = (Vec::new(), Vec::new());
        for node in dom.page_nodes() {
            let Some(element) = element(node) else {
                continue;
            };
            let kind = forms::kind(element);
            if matches!(kind, Some(Control::Checkbox | Control::Radio))
                && marks.number(node).is_some()
            {
                controls.push((node, element));
            } else if is_label(element)
                && let Some(name) = name_in(element, &local_name!("for"))
            {
                labels.push((node, name));
            }
        }
        // What is inside of something hidden has no style of its own.
        let all = controls.iter().map(|(node, _)| *node);
        let hidden = self.hidden(all.chain(labels.iter().map(|(node, _)| *node)));
        controls.retain(|(node, _)| hidden.contains(node));
        // Only the first element with an id has it, and the first label that can be seen
        // stands for it.
        let ids = controls
            .iter()
            .filter_map(|(_, field)| name_in(field, &local_name!("id")));
        let mut first: HashMap<&str, Option<NodeId>> = ids.map(|id| (id, None)).collect();
        if !first.is_empty() {
            for node in dom.page_nodes() {
                let id = element(node).and_then(|element| name_in(element, &local_name!("id")));
                if let Some(place) = id.and_then(|id| first.get_mut(id)) {
                    place.get_or_insert(node);
                }
            }
        }
        let mut named = HashMap::new();
        for (node, name) in labels {
            if !hidden.contains(&node) {
                named.entry(name).or_insert(node);
            }
        }
        for (node, field) in controls {
            let id = name_in(field, &local_name!("id"));
            let id = id.filter(|id| first.get(id) == Some(&Some(node)));
            let around = std::iter::successors(dom.node(node).parent, |&id| dom.node(id).parent);
            let around = around.take(MAX_NEAR).find(|&parent| {
                element(parent).is_some_and(|element| {
                    is_label(element) && element.attribute(&local_name!("for")).is_none()
                })
            });
            let label = id.and_then(|id| named.get(id).copied()).or(around);
            if let Some(label) = label {
                self.drawn.entry(label).or_default().push(node);
            }
        }
    }

    /// Those of `nodes` that nobody can see.
    fn hidden(&self, nodes: impl Iterator<Item = NodeId>) -> HashSet<NodeId> {
        let dom = self.source.dom;
        let mut nodes: HashSet<NodeId> = nodes.collect();
        let mut next = (!nodes.is_empty()).then_some(Dom::DOCUMENT);
        while let Some(node) = next {
            let is_element = matches!(dom.node(node).data, NodeData::Element(_));
            let is_shown = !is_element || !self.is_unseen(node);
            if is_shown {
                nodes.remove(&node);
            }
            next = dom.next(node, is_shown);
        }
        nodes
    }

    /// Whether nobody can see `node` or anything in it.
    fn is_unseen(&self, node: NodeId) -> bool {
        let style = self.source.styles.get(node);
        style.display == Display::None || is_tiny(style) || self.source.styles.is_invisible(node)
    }

    /// Leaves out an element that nobody can see.
    fn skip_hidden(&mut self, node: NodeId, element: &Element, style: &Style) {
        let dom = self.source.dom;
        let parent = dom.node(node).parent;
        let is_line = self
            .fractions
            .last()
            .is_some_and(|(fraction, _)| Some(*fraction) == parent);
        if style.display != Display::None {
            if is_line && separator(dom, node).is_some() {
                return; // For this one there is a line to see.
            }
            if separator(dom, node).is_some() {
                // It is there because the two sides would otherwise become one number.
                self.leave_room(Width::Narrow);
            }
            if is_cell(element)
                && let Some(table) = self.table.as_mut().filter(|table| table.row.is_some())
                && self.one_line.is_none()
            {
                table.open_cell(element); // The others stay in their columns.
            }
        }
        self.reading.hidden += hidden_characters(dom, node);
    }

    /// Whether a box in a line is a small thing with several lines, such as a fraction.
    fn is_fragment(&self, node: NodeId, style: &Style) -> bool {
        if !matches!(style.display, Display::InlineBlock | Display::InlineFlex) {
            return false;
        }
        let Source { dom, styles, .. } = self.source;
        let names = [
            "a", "abbr", "b", "br", "em", "i", "small", "span", "strong", "sub", "sup", "u", "var",
        ];
        let (mut length, mut has_lines) = (0, false);
        let mut next = dom.next_inside(node, node, true);
        for _ in 0..MAX_FRAGMENT_NODES {
            let Some(id) = next else {
                return (has_lines && length <= MAX_FRAGMENT)
                    || self.numerator(node, style).is_some();
            };
            match &dom.node(id).data {
                NodeData::Text(text) => length += text.trim().chars().count(),
                NodeData::Element(element) => {
                    if !names.contains(&&*element.name.local) {
                        return false;
                    }
                    let is_break = element.name.local == local_name!("br");
                    has_lines |= is_break || styles.get(id).display.is_block();
                }
                _ => {}
            }
            if length > MAX_FRACTION {
                return false;
            }
            next = dom.next_inside(node, id, true);
        }
        false
    }

    /// Whether `<rp>` has a bracket for browsers that cannot put text above other
    /// text. Nobody sees what else is in there.
    fn is_bracket(&self, node: NodeId) -> bool {
        let dom = self.source.dom;
        let parent = dom.node(node).parent.map(|parent| &dom.node(parent).data);
        let in_ruby = matches!(parent, Some(NodeData::Element(parent))
            if matches!(&*parent.name.local, "ruby" | "rtc"));
        let text = dom.node(node).first_child.filter(|_| in_ruby);
        text.is_some_and(|text| {
            let is_bracket = |text: &str| {
                let brackets = "()[]（）［］【】〔〕《》〈〉「」";
                let mut chars = text.trim().chars();
                chars.next().is_some_and(|c| brackets.contains(c)) && chars.next().is_none()
            };
            dom.node(text).next_sibling.is_none()
                && matches!(&dom.node(text).data, NodeData::Text(text) if is_bracket(text))
        })
    }

    /// Whether there is an `<rp>` with a bracket in front of `<rt>`.
    fn has_brackets(&self, node: NodeId) -> bool {
        previous_element(self.source.dom, node).is_some_and(|before| {
            matches!(&self.source.dom.node(before).data, NodeData::Element(before)
                if before.name.local == local_name!("rp"))
                && self.is_bracket(before)
        })
    }

    fn open_block(&mut self, node: NodeId, element: &Element, style: &Style) {
        if self.one_line.is_some() {
            return;
        }
        let name = &element.name.local;
        if let Some(level) = heading_level(element) {
            self.heading = Some(level);
            self.one_line = Some(node);
        } else if [local_name!("ul"), local_name!("ol"), local_name!("menu")].contains(name) {
            let start = element.attribute(&local_name!("start"));
            let start = start.and_then(|start| start.trim().parse().ok());
            let is_reversed = element.attribute(&LocalName::from("reversed")).is_some();
            let first = if is_reversed {
                self.count_items(node)
            } else {
                1
            };
            self.lists.push(List {
                node,
                number: start.unwrap_or(first),
                step: if is_reversed { -1 } else { 1 },
            });
        } else if *name == local_name!("blockquote") {
            self.open_level(node, None, "> ");
        } else if *name == local_name!("dd") {
            self.open_level(node, None, "  ");
        } else if *name == local_name!("pre") {
            // A file that is nothing but text stays as it is.
            if self.fence.is_none() && self.source.form != Form::Text {
                self.fence = Some(Fence { node, start: None });
            }
        } else if *name == local_name!("table")
            && self.fence.is_none()
            && self.table.is_none()
            && self.is_data_table(node, element)
        {
            self.table = Some(Table {
                node,
                row: None,
                number: 0,
                taken: Vec::new(),
                column: 0,
                cells: 0,
                unwritten: 0,
                has_text: false,
            });
        }
        if style.display == Display::ListItem {
            let marker = self.marker(element, style);
            self.open_level(node, Some(marker), "  ");
        }
    }

    fn count_items(&self, list: NodeId) -> i32 {
        let dom = self.source.dom;
        let first = dom.node(list).first_child;
        let children = std::iter::successors(first, |&child| dom.node(child).next_sibling);
        let is_item = |child: &NodeId| {
            matches!(&dom.node(*child).data, NodeData::Element(element)
                if element.name.local == local_name!("li"))
        };
        children.filter(is_item).count() as i32
    }

    fn open_level(&mut self, node: NodeId, marker: Option<String>, indent: &'static str) {
        self.levels.push(Level {
            node,
            marker,
            indent,
        });
    }

    /// Counts a list item and returns what to write in front of it.
    fn marker(&mut self, element: &Element, style: &Style) -> String {
        let value = element.attribute(&local_name!("value"));
        let value = value.and_then(|value| value.trim().parse().ok());
        let ordinal = match self.lists.last_mut() {
            Some(list) => {
                let ordinal = value.unwrap_or(list.number);
                list.number = ordinal.saturating_add(list.step);
                ordinal
            }
            None => value.unwrap_or(1),
        };
        match style.list_style {
            ListStyle::None | ListStyle::Disc | ListStyle::Circle | ListStyle::Square => {
                "- ".into()
            }
            numbered => {
                let marker = layout::marker(numbered, ordinal);
                marker.map_or_else(|| "- ".into(), |marker| marker + " ")
            }
        }
    }

    /// Undoes what [`Self::open`] did for `node`, if anything.
    fn close(&mut self, node: NodeId) {
        let NodeData::Element(element) = &self.source.dom.node(node).data else {
            return;
        };
        // Such as a root in a fraction.
        while let Some(group) = self.groups.pop_if(|group| group.node == node) {
            if let GroupKind::Button { number } = group.kind {
                self.close_button(node, number, group.start);
            } else {
                self.close_group(&group);
            }
            self.last_button = None;
        }
        if let Some(anchor) = self.anchors.pop_if(|anchor| anchor.node == node) {
            self.close_anchor(anchor);
        }
        if let Some(button) = self.large_buttons.pop_if(|button| button.node == node) {
            self.close_large_button(&button);
        }
        if self.main_node == Some(node) {
            self.main_node = None;
            if matches!(self.main, Landmark::Next) {
                self.main = Landmark::Missing; // There is nothing in it.
            }
        }
        let style = self.source.styles.get(node);
        if self.quotes.pop_if(|quote| *quote == node).is_some() {
            let quote = if self.quotes.len() % 2 == 0 {
                "”"
            } else {
                "’"
            };
            self.push_text(node, quote);
        }
        let is_shown = style.display != Display::None;
        if element.name.local == local_name!("rt") && is_shown && !self.has_brackets(node) {
            self.push_text(node, ")");
        }
        if !is_never_text(element) {
            self.close_box(node, element, style);
        }
        if is_button(element) && is_shown && !self.space && self.breaks == 0 {
            self.last_button = Some(self.reading.text.len());
        }
        if self.math == Some(node) {
            self.math = None;
        } else if self.math.is_some()
            && (element.name.local == local_name!("mfrac")
                || (matches!(&*element.name.local, "mo" | "mi") && is_name(self.source.dom, node)))
        {
            self.number_end = Some((self.reading.text.len(), true));
        }
        if let Some((_, start)) = self.noscript.take_if(|(noscript, _)| *noscript == node) {
            self.fallback += self.reading.text.len() - start;
        }
        if self.close_table_part(node) {
            return;
        }

        if self.one_line == Some(node) {
            self.one_line = None;
            self.heading = None;
        }
        if let Some(fence) = self.fence.take_if(|fence| fence.node == node) {
            self.close_fence(&fence);
        }
        // A quote can also be a list item.
        while self.levels.pop_if(|level| level.node == node).is_some() {}
        self.lists.pop_if(|list| list.node == node);
        if !is_never_text(element) && starts_line(element, self.source.styles.get(node)) {
            self.break_line(self.distance(element));
        }
    }

    fn close_fence(&mut self, fence: &Fence) {
        let Some(start) = fence.start else { return };
        self.end_struck();
        // More backticks than there are in a row inside, where there are always some
        // at the start.
        let inside = &self.reading.text[start + 3..];
        let runs = inside.split(|c| c != '`').map(str::len);
        let missing = (runs.max().unwrap_or(0) + 1).saturating_sub(3);
        if missing > 0 {
            self.reading.text.insert_str(start, &"`".repeat(missing));
            self.move_places(start, missing);
        }
        self.reading.text.push('\n');
        self.write_indent();
        let marks = "`".repeat(3 + missing);
        self.reading.text.push_str(&marks);
        self.reading.code.push(start..self.reading.text.len());
        self.breaks = 0;
    }

    /// Keeps links, marks and landmarks in their place after `length` bytes were added
    /// at `start`.
    fn move_places(&mut self, start: usize, length: usize) {
        let links = self.reading.links.iter_mut().rev();
        for link in links.take_while(|link| link.end > start) {
            link.end += length;
        }
        let marks = self.marks.iter_mut().rev();
        for mark in marks.take_while(|mark| mark.range.end > start) {
            mark.range.start += length;
            mark.range.end += length;
        }
        if let Some(end) = self.mark_end.as_mut().filter(|end| **end > start) {
            *end += length;
        }
        for landmark in [&mut self.main, &mut self.target, &mut self.named_target] {
            landmark.shift(start, length);
        }
    }

    /// How many line breaks there are between `element` and what is around it, if
    /// it is a block.
    fn distance(&self, element: &Element) -> usize {
        if element.name.ns != ns!(html) {
            return 1;
        }
        match element.name.local {
            local_name!("blockquote")
            | local_name!("dl")
            | local_name!("figure")
            | local_name!("h1")
            | local_name!("h2")
            | local_name!("h3")
            | local_name!("h4")
            | local_name!("h5")
            | local_name!("h6")
            | local_name!("hr")
            | local_name!("p")
            | local_name!("pre")
            | local_name!("table") => 2,
            local_name!("menu") | local_name!("ol") | local_name!("ul")
                if self.lists.is_empty() =>
            {
                2
            }
            _ => 1,
        }
    }

    /// Ends the line, if there is any text in it.
    fn break_line(&mut self, distance: usize) {
        self.filter = Filter::default();
        self.kept_spaces = 0;
        if self.one_line.is_some() {
            self.space |= self.glue != Some(self.reading.text.len());
        } else if self.table.as_ref().is_some_and(|table| table.row.is_some()) {
            // Something between two cells, which cannot end the row.
        } else {
            self.space = false;
            self.breaks = self.breaks.max(distance);
        }
    }

    /// For `<br>`. Two of them look like the start of a paragraph.
    fn push_line_break(&mut self) {
        let distance = if self.fence.is_some() {
            self.breaks + 1
        } else {
            (self.breaks + 1).min(2)
        };
        self.break_line(distance);
    }

    /// Adds text that is directly in `element`.
    fn push_text(&mut self, element: NodeId, text: &str) {
        let style = self.source.styles.get(element);
        if style.font_size <= TINY || style.is_hidden {
            let hidden = count_visible(text);
            self.reading.hidden += hidden;
            if style.is_hidden && hidden > 0 {
                self.leave_room(Width::Wide);
            }
            return;
        }
        let is_cell = self.table.as_ref().is_some_and(|table| table.row.is_some());
        let fits_anywhere = self.one_line.is_none();
        // Some pages have a row for each line of code.
        let keeps_spaces = (fits_anywhere || is_cell) && !style.white_space.collapses_spaces();
        let keeps_newlines = fits_anywhere && style.white_space.keeps_newlines();
        let struck = style.text_decoration.line_through && self.fence.is_none();

        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            // Stands between a function and what it is applied to.
            let is_application = c == '\u{2061}' && self.math.is_some();
            let c = if is_application { ' ' } else { c };
            if c == '\n' && keeps_newlines {
                // Empty lines at the start are left out anyway.
                if self
                    .fence
                    .as_ref()
                    .is_none_or(|fence| fence.start.is_some())
                {
                    self.breaks += 1;
                }
                self.space = false;
                self.kept_spaces = 0;
                self.filter = Filter::default();
            } else if c.is_whitespace() {
                self.filter = Filter::default();
                match c {
                    _ if !keeps_spaces => self.space = true,
                    '\n' => {
                        self.space = true;
                        self.kept_spaces = 0;
                    }
                    '\t' => {
                        let table = self.table.as_ref();
                        let starts_cell = table.is_some_and(|table| table.unwritten > 0);
                        let is_start = self.breaks > 0 || starts_cell;
                        let column = if is_start { 0 } else { self.column };
                        self.kept_spaces += 8 - (column + self.kept_spaces) % 8;
                    }
                    _ => self.kept_spaces += 1,
                }
                self.kept_spaces = self.kept_spaces.min(MAX_SPACES);
            } else if self.filter.keeps(c) {
                if self.joins_number(c)
                    || self.crosses_gap(c, chars.peek().copied())
                    || self.follows_mark(c)
                {
                    self.space = true;
                }
                self.catch_up(struck);
                self.push_visible(c, is_cell);
            } else if !is_hint(c, self.math.is_some()) {
                self.reading.hidden += 1;
            }
        }
    }

    fn push_visible(&mut self, c: char, is_cell: bool) {
        if c == '|' && is_cell && !self.is_on_button {
            // Those in front of it would otherwise undo this one.
            let text = self.reading.text.as_bytes();
            let before = text.iter().rev().take_while(|&&byte| byte == b'\\').count();
            let escapes = std::iter::repeat_n('\\', before + 1);
            self.reading.text.extend(escapes);
        }
        self.reading.text.push(c);
        self.column += 1;
    }

    /// Whether `c` comes right after a mark, and would look better with a space.
    fn follows_mark(&self, c: char) -> bool {
        self.mark_end == Some(self.reading.text.len()) && !".,;:!?)]}".contains(c)
    }

    /// Whether `c` would seem to be part of the number that ended right before it.
    fn joins_number(&self, c: char) -> bool {
        let text = &self.reading.text;
        let Some((_, letters)) = self.number_end.filter(|(end, _)| *end == text.len()) else {
            return false;
        };
        if !c.is_ascii_digit() && !(letters && c.is_alphabetic()) {
            return false;
        }
        // Most groups get a mark in front of them, which is enough.
        let is_marked = |group: &Group| match group.kind {
            GroupKind::Numerator | GroupKind::Radicand => false,
            GroupKind::Lowered => text.ends_with(|c: char| c.is_ascii_digit() || c == '‾'),
            _ => true,
        };
        let new = self.groups.iter().rev();
        !new.take_while(|group| group.start.is_none()).any(is_marked)
    }

    /// Whether `c`, which is in front of `next`, comes right after something without
    /// text that takes up room, and would seem to belong to the word or number in
    /// front of that.
    fn crosses_gap(&self, c: char, next: Option<char>) -> bool {
        let text = &self.reading.text;
        let Some(gap) = self.gap.filter(|gap| gap.at == text.len()) else {
            return false;
        };
        let mut before = text.chars().rev();
        let Some(last) = before.next() else {
            return false;
        };
        // These get a mark in front of them, or are the cents in a price.
        let is_raised = |group: &Group| matches!(group.kind, GroupKind::Raised { .. });
        let mut new = self.groups.iter().rev();
        if new
            .by_ref()
            .take_while(|group| group.start.is_none())
            .any(is_raised)
        {
            return false;
        }
        let is_number = last.is_numeric() || c.is_numeric();
        match gap.width {
            // In code, every space is there already.
            Width::Narrow if self.fence.is_some() => false,
            Width::Narrow => last.is_alphanumeric() && c.is_alphanumeric() && is_number,
            Width::Wide => {
                // The number of a list item, and not the start of 1.5. But the two parts
                // of a price can also be in two boxes.
                if matches!(last, '.' | ',' | ':') && c.is_numeric() {
                    return before.next().is_some_and(char::is_numeric) && !is_price(text);
                }
                // As in -2 and -$1.50, but not in 3-2 if that is in three boxes.
                let is_sign = matches!(c, '+' | '-' | '−' | '±')
                    && last.is_numeric()
                    && next.is_some_and(|next| !next.is_alphabetic());
                let ends_word = last.is_alphanumeric() || "%°€$£¥".contains(last);
                ends_word && (c.is_alphanumeric() || is_sign || "$€£¥".contains(c))
            }
        }
    }

    /// Writes everything that has to come before the next character.
    fn catch_up(&mut self, struck: bool) {
        let mut follows = true;
        if self.breaks > 0 || self.reading.text.is_empty() {
            self.end_struck();
            if !self.reading.text.is_empty() {
                let breaks = std::mem::take(&mut self.breaks);
                self.reading.text.extend(std::iter::repeat_n('\n', breaks));
            }
            self.breaks = 0;
            self.space = false;
            self.arrive();
            self.start_line();
            follows = false;
        }
        if let Some(table) = self.table.as_mut().filter(|table| table.unwritten > 0) {
            if table.has_text {
                self.reading.text.push(' ');
            }
            for _ in 0..std::mem::take(&mut table.unwritten) {
                self.reading.text.push_str("| ");
            }
            table.has_text = true;
            self.space = false;
            self.column = 0;
            follows = false;
        }

        if !struck {
            self.end_struck();
        }
        let mut new = self
            .groups
            .iter()
            .rev()
            .take_while(|group| group.start.is_none());
        if new.any(|group| group.kind == GroupKind::Denominator) {
            // There is a line in between, and not a space.
            (self.space, self.kept_spaces) = (false, 0);
        }
        if self.kept_spaces > 0 {
            let spaces = std::mem::take(&mut self.kept_spaces);
            self.reading.text.extend(std::iter::repeat_n(' ', spaces));
            self.column += spaces;
        } else if self.space {
            self.reading.text.push(' ');
            self.column += 1;
        }
        self.space = false;
        self.arrive();
        let mut start = self.reading.text.len();
        if struck && !self.struck {
            self.reading.text.push_str("~~");
            self.struck = true;
        }

        if self.group_starts {
            self.group_starts = false;
            let mut new = self.groups.iter().rev();
            // Everything on a button goes into its mark.
            if !new
                .by_ref()
                .take_while(|group| group.start.is_none())
                .any(|group| matches!(group.kind, GroupKind::Button { .. }))
            {
                start = self.reading.text.len();
            }
            let new = self.groups.iter_mut().rev();
            for group in new.take_while(|group| group.start.is_none()) {
                group.start = Some((start, follows));
            }
        }
    }

    /// For landmarks that are waiting for the next character.
    fn arrive(&mut self) {
        let place = self.reading.text.len();
        for landmark in [&mut self.main, &mut self.target, &mut self.named_target] {
            landmark.arrive(place);
        }
    }

    /// Notices where the page has its content, and what its address points to.
    fn find_landmarks(&mut self, node: NodeId, element: &Element) {
        let is_html = element.name.ns == ns!(html);
        if self.main_node.is_none()
            && is_html
            && (element.name.local == local_name!("main")
                || forms::get(element, "role")
                    .is_some_and(|role| role.len() <= MAX_ROLE && role.trim() == "main"))
        {
            self.mains += 1;
            self.main_node = Some(node);
            if self.mains == 1 {
                self.main = Landmark::Next;
            }
        }
        let Some(wanted) = self.source.dom.target.as_deref() else {
            return;
        };
        if matches!(self.target, Landmark::Missing)
            && element.attribute(&local_name!("id")) == Some(wanted)
        {
            self.target = Landmark::Next;
        } else if matches!(self.named_target, Landmark::Missing)
            && is_html
            && element.name.local == local_name!("a")
            && element.attribute(&local_name!("name")) == Some(wanted)
        {
            self.named_target = Landmark::Next;
        }
    }

    fn end_struck(&mut self) {
        if std::mem::take(&mut self.struck) {
            self.reading.text.push_str("~~");
        }
    }

    fn start_line(&mut self) {
        self.column = 0;
        self.write_indent();
        if let Some(level) = self.heading.take() {
            self.reading.text.extend(std::iter::repeat_n('#', level));
            self.reading.text.push(' ');
        }
        if let Some(fence) = self.fence.as_mut().filter(|fence| fence.start.is_none()) {
            fence.start = Some(self.reading.text.len());
            self.reading.text.push_str("```\n");
            self.write_indent();
        }
    }

    /// Writes what the lists and quotes around a line put in front of it.
    fn write_indent(&mut self) {
        let innermost = self.levels.len().saturating_sub(1);
        for level in self.levels.iter_mut().take(MAX_DEPTH) {
            match level.marker.take() {
                Some(marker) => self.reading.text.push_str(&marker),
                None => self.reading.text.push_str(level.indent),
            }
        }
        if innermost >= MAX_DEPTH
            && let Some(marker) = self.levels[innermost].marker.take()
        {
            self.reading.text.push_str(&marker);
        }
    }

    /// Shows an image as the text that describes it.
    fn push_description(&mut self, node: NodeId, element: &Element) {
        if is_tracker(element) {
            return;
        }
        self.has_image |= self.noscript.is_none();
        if self.is_in_image_link() {
            self.push_image_link();
            return;
        }
        let text = element.attribute(&local_name!("alt")).unwrap_or_default();
        self.leave_room(Width::Wide);
        self.push_text(node, &text[..text.floor_char_boundary(MAX_DESCRIPTION)]);
        self.leave_room(Width::Wide);
    }

    fn anchor(
        &self,
        node: NodeId,
        element: &'a Element,
        number: Option<usize>,
    ) -> Option<Anchor<'a>> {
        // With a number, a click can say what is wrong with the address.
        let unusable = number.map(|_| Anchor {
            node,
            start: self.reading.text.len(),
            href: None,
            is_same_page: false,
            is_reference: false,
            number,
            image_name: self.image_name(node),
        });
        let href = element.attribute(&local_name!("href"))?;
        // The same long one can be on many elements, if a tag is never closed.
        if href.len() > MAX_ADDRESS {
            return unusable;
        }
        let Ok(url) = text::join(self.source.base, href, self.source.encoding) else {
            return unusable;
        };
        let page = self.source.url;
        let is_same_page = url[..url::Position::AfterQuery] == page[..url::Position::AfterQuery];
        // Some servers add something to the address that is not in the links.
        let is_same_path = url.query().is_none()
            && url[..url::Position::AfterPath] == page[..url::Position::AfterPath];
        Some(Anchor {
            node,
            start: self.reading.text.len(),
            href: Some(href),
            is_same_page,
            is_reference: url.fragment().is_some() && (is_same_page || is_same_path),
            number,
            image_name: unusable.and_then(|anchor| anchor.image_name),
        })
    }

    /// Where a link leads, if that is another page.
    fn address(&self, anchor: &Anchor) -> Option<String> {
        let url = text::join(self.source.base, anchor.href?, self.source.encoding);
        let mut url = url.ok()?;
        // Names and passwords in addresses are mostly used to deceive.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        let is_useful = matches!(url.scheme(), "http" | "https")
            && !anchor.is_same_page
            && url.as_str().len() <= MAX_ADDRESS;
        is_useful.then(|| url.into())
    }

    /// The place of an address in the list, where it may be new.
    fn place(&mut self, address: String) -> Option<usize> {
        let next = self.known.len();
        match self.known.get(&address) {
            Some(&place) => Some(place),
            None if self.address_bytes + address.len() > MAX_ADDRESSES => None,
            None => {
                self.address_bytes += address.len();
                self.known.insert(address, next);
                Some(next)
            }
        }
    }

    fn close_anchor(&mut self, anchor: Anchor) {
        if anchor.is_reference
            && let Some(Group {
                kind: GroupKind::Raised { is_note },
                ..
            }) = self.groups.last_mut()
        {
            *is_note = true;
        }
        let end = self.reading.text.len();
        if end == anchor.start {
            // Nobody can see it, unless it has something in it that is not text.
            if let Some(number) = anchor.number {
                let address = self.address(&anchor);
                let address = address.and_then(|address| self.place(address));
                let name = anchor.image_name.unwrap_or_default();
                let name = self.name(anchor.node, &name);
                self.push_mark(number, &format!(" link{name}"), address);
            }
            return;
        }
        // Or it has a link inside that leads somewhere.
        let is_last = self.reading.links.last().is_none_or(|link| link.end != end);
        if !is_last && anchor.number.is_none() {
            return;
        }
        let address = self.address(&anchor);
        let address = address.and_then(|address| self.place(address));
        if let Some(number) = anchor.number {
            self.add_mark(number, false, address);
        }
        if let Some(address) = address.filter(|_| is_last) {
            self.reading.links.push(Link { end, address });
            // The number that is added here would come between a backslash and a `|`
            // that has to have one.
            self.space |= self.reading.text.ends_with('\\');
        }
    }

    /// Adds a mark behind the text so far.
    fn add_mark(&mut self, number: usize, is_off: bool, address: Option<usize>) {
        let end = self.reading.text.len();
        self.marks.push(PlacedMark {
            range: end..end,
            number,
            is_off,
            address,
        });
        // As for the numbers of links.
        self.space |= self.reading.text.ends_with('\\');
    }

    /// Writes a mark as a word of its own. Everything in `inside` that is from the page
    /// has to be [`quotable`].
    fn push_mark(&mut self, number: usize, inside: &str, address: Option<usize>) {
        self.space |= !self.reading.text.ends_with('(');
        self.catch_up(false);
        self.write_mark(number, inside, address);
    }

    fn write_mark(&mut self, number: usize, inside: &str, address: Option<usize>) {
        let start = self.reading.text.len();
        let is_cell = self.table.as_ref().is_some_and(|table| table.row.is_some());
        for c in format!("[e{number}{inside}]").chars() {
            self.push_visible(c, is_cell);
        }
        let end = self.reading.text.len();
        self.marks.push(PlacedMark {
            range: start..end,
            number,
            is_off: false,
            address,
        });
        self.mark_end = Some(end);
        self.filter = Filter::default();
    }

    /// Returns whether to go on with what is inside of a control.
    fn open_control(&mut self, node: NodeId, element: &Element, number: usize) -> bool {
        if forms::kind(element).is_none_or(|kind| kind == Control::Link) {
            return true;
        } else if element.name.local != local_name!("button") {
            self.push_field(node, element, number);
            return false;
        }
        if self.is_small_button(node) {
            self.end_struck();
            self.space |= !self.reading.text.ends_with('(');
            self.open_group(node, GroupKind::Button { number });
            self.is_on_button = true;
            if self.one_line.is_none() {
                self.one_line = Some(node);
            }
        } else {
            self.large_buttons.push(LargeButton {
                node,
                number,
                start: self.reading.text.len(),
            });
        }
        true
    }

    /// Puts what is written on a button into its mark. `start` is where that starts, if
    /// there is anything.
    fn close_button(&mut self, node: NodeId, number: usize, start: Option<(usize, bool)>) {
        self.is_on_button = false;
        let Some((start, _)) = start else {
            let name = self.name(node, "");
            let inside = format!(" button{name}{}", self.off(node));
            self.push_mark(number, &inside, None);
            return;
        };
        self.end_struck();
        let name = quotable(&self.reading.text[start..], MAX_NAME);
        let removed = self.reading.text[start..].chars().count();
        self.column = self.column.saturating_sub(removed);
        self.reading.text.truncate(start);
        while self.marks.pop_if(|mark| mark.range.end > start).is_some() {}
        // What these are about is gone.
        (self.gap, self.glue, self.number_end) = (None, None, None);
        for landmark in [&mut self.main, &mut self.target, &mut self.named_target] {
            if let Landmark::At(place) = landmark {
                *place = (*place).min(start);
            }
        }
        (self.space, self.kept_spaces) = (false, 0);
        let name = self.name(node, &name);
        let inside = format!(" button{name}{}", self.off(node));
        self.write_mark(number, &inside, None);
    }

    fn close_large_button(&mut self, button: &LargeButton) {
        let is_off = !self.off(button.node).is_empty();
        if button.start == self.reading.text.len() {
            let name = self.name(button.node, "");
            let inside = format!(" button{name}{}", self.off(button.node));
            self.push_mark(button.number, &inside, None);
        } else {
            self.add_mark(button.number, is_off, None);
        }
    }

    /// How marks say that a control is turned off.
    fn off(&self, node: NodeId) -> &'static str {
        let states = self.states.as_ref();
        if states.is_some_and(|states| states.is_off(node)) {
            ", disabled"
        } else {
            ""
        }
    }

    /// A name for the mark of a link or button, with a space in front of it: `own`, or
    /// what the page says about it, or about an icon in it.
    fn name(&self, node: NodeId, own: &str) -> String {
        let written = |name: &str| {
            let name = quotable(name, MAX_NAME);
            (!name.is_empty()).then(|| format!(" \"{name}\""))
        };
        // The same long attributes can be on many elements, and have nothing to see.
        let left = Cell::new(MAX_HINTS);
        let written_hint = |text: &str| {
            let text = &text[..text.floor_char_boundary(left.get())];
            left.set(left.get() - text.len());
            written(text)
        };
        let dom = self.source.dom;
        let hint = |data: &NodeData| match data {
            NodeData::Element(element) => HINTS
                .iter()
                .filter_map(|name| forms::get(element, name))
                .find_map(written_hint),
            _ => None,
        };
        let icon = || {
            let mut icon = None;
            let _ = self.look_inside(node, |id, data| {
                icon = hint(data).or_else(|| written_hint(&icon_title(dom, id)?));
                (icon.is_none() && left.get() > 0).then_some(())
            });
            icon
        };
        let name = written(own).or_else(|| hint(&dom.node(node).data));
        name.or_else(icon).unwrap_or_default()
    }

    /// The name of a field for a mark, if it is not already in the text around it.
    fn field_name(&self, node: NodeId, element: &Element, attributes: &[&str]) -> String {
        let text = &self.reading.text;
        // Names of other fields are not about this one.
        let mark = self.marks.last().map_or(0, |mark| mark.range.end);
        let start = text.ceil_char_boundary(text.len().saturating_sub(2 * MAX_NAME).max(mark));
        let before = text[start..].to_lowercase();
        let after = self.text_after(node);
        let after = after[..after.floor_char_boundary(2 * MAX_NAME)].to_lowercase();
        let names = attributes
            .iter()
            .filter_map(|name| forms::get(element, name));
        let mut names = names.map(|name| quotable(name, MAX_NAME));
        let name = names.find(|name| {
            let same = name.to_lowercase();
            !name.is_empty() && !before.contains(&same) && !after.starts_with(&same)
        });
        name.map_or(String::new(), |name| format!(" \"{name}\""))
    }

    /// Writes what a field is and what is in it. Passwords are never written.
    fn push_field(&mut self, node: NodeId, element: &Element, number: usize) {
        let Some(kind) = forms::kind(element) else {
            return;
        };
        let dom = self.source.dom;
        let states = self.states.as_ref();
        let is_on = states.is_some_and(|states| states.is_on(node, element));
        let is_on = if is_on { "on" } else { "off" };
        let off = self.off(node);
        let quoted = |text: &str| format!("\"{}\"", quotable(text, MAX_NAME));
        let name = || self.field_name(node, element, &["placeholder", HINTS[0], HINTS[1]]);
        let title = || self.field_name(node, element, &HINTS);
        let inside = match kind {
            Control::Link => return,
            Control::Submit | Control::Reset | Control::Button => {
                let name = self.name(node, forms::button_name(element));
                format!("button{name}{off}")
            }
            Control::Text => {
                let value = quoted(&forms::value(element));
                format!("text{}{off} = {value}", name())
            }
            Control::TextArea => format!("area{}{off} = {}", name(), quoted(&dom.text(node))),
            Control::Password => format!("password{}{off}", name()),
            Control::Checkbox => format!("checkbox{} {is_on}{off}", title()),
            Control::Radio => format!("radio{} {is_on}{off}", title()),
            Control::File => format!("file{}{off}", title()),
            Control::Select => format!("select{}{off} = {}", title(), self.options(node, element)),
        };
        self.push_mark(number, &format!(" {inside}"), None);
    }

    /// What is chosen in a `<select>`, and some of what else could be.
    fn options(&self, node: NodeId, select: &Element) -> String {
        let Source { dom, styles, .. } = self.source;
        let options = forms::options(dom, node);
        let chosen = forms::chosen(select, &options);
        let name = |place: usize, most: usize| quotable(&options[place].name(dom), most);
        let visible = visible_inside(dom, styles, node);
        let is_other = |place: &usize| {
            let option = &options[*place];
            !option.is_off && visible.contains(&option.node) && chosen.binary_search(place).is_err()
        };
        let others = (0..options.len()).filter(is_other);
        let others = forms::listed(others.map(|place| name(place, MAX_OPTION)), MAX_OPTIONS);
        let chosen = chosen.iter().map(|&place| name(place, MAX_NAME));
        let mut text = forms::listed(chosen, MAX_OPTIONS);
        if text.is_empty() {
            text.push_str("\"\"");
        }
        if !others.is_empty() {
            text.push_str(" of ");
            text.push_str(&others);
        }
        text
    }

    /// Goes through what can be seen in a button or link. Stops with `None` if `look`
    /// does, and if there is too much for a few words or an image.
    fn look_inside(
        &self,
        node: NodeId,
        mut look: impl FnMut(NodeId, &'a NodeData) -> Option<()>,
    ) -> Option<()> {
        let dom = self.source.dom;
        let mut next = dom.next_inside(node, node, true);
        for _ in 0..MAX_BUTTON_NODES {
            let Some(id) = next else { return Some(()) };
            let data = &dom.node(id).data;
            let mut descend = true;
            if let NodeData::Element(element) = data {
                let is_hidden = self.is_unseen(id);
                // Drawings are never shown, but can have a title.
                if is_hidden && element.name.ns != ns!(svg) {
                    next = dom.next_inside(node, id, false);
                    continue;
                } else if forms::kind(element).is_some() {
                    return None;
                }
                descend = !is_never_text(element);
            }
            look(id, data)?;
            next = dom.next_inside(node, id, descend);
        }
        None
    }

    /// Whether a button only has a few words on it.
    fn is_small_button(&self, button: NodeId) -> bool {
        let mut length = 0;
        let small = self.look_inside(button, |id, data| {
            // A mark in a text that is replaced would be about something else then.
            if self.drawn.contains_key(&id) {
                return None;
            }
            let text = match data {
                NodeData::Text(text) => text,
                NodeData::Element(element) if element.name.local == local_name!("img") => {
                    forms::get(element, "alt").unwrap_or_default()
                }
                NodeData::Element(element) => {
                    let is_large = heading_level(element).is_some()
                        || matches!(
                            &*element.name.local,
                            "blockquote" | "dl" | "math" | "menu" | "ol" | "pre" | "table" | "ul"
                        );
                    return (!is_large).then_some(());
                }
                _ => return Some(()),
            };
            length += count_visible(&text[..text.floor_char_boundary(MAX_DESCRIPTION)]);
            (length <= MAX_NAME && text.len() <= MAX_DESCRIPTION).then_some(())
        });
        small.is_some()
    }

    /// What the images in a link say, if there is nothing else in it that can be seen.
    fn image_name(&self, link: NodeId) -> Option<String> {
        let mut name = String::new();
        self.look_inside(link, |_, data| {
            match data {
                NodeData::Text(text) => {
                    let is_empty = text.len() <= MAX_DESCRIPTION && text.trim().is_empty();
                    return is_empty.then_some(());
                }
                NodeData::Element(image)
                    if image.name.local == local_name!("img") && !is_tracker(image) =>
                {
                    let text = forms::get(image, "alt").unwrap_or_default();
                    name.push_str(&text[..text.floor_char_boundary(MAX_DESCRIPTION)]);
                    name.push(' ');
                }
                _ => {}
            }
            Some(())
        })?;
        Some(name)
    }

    /// Whether the image that comes next is in a link where it becomes part of the mark.
    fn is_in_image_link(&self) -> bool {
        let link = self.anchors.last();
        link.is_some_and(|link| link.image_name.is_some())
    }

    /// Writes the mark of a link with nothing but images where the first of them is.
    fn push_image_link(&mut self) {
        let Some(mut anchor) = self.anchors.pop() else {
            return;
        };
        if let Some(number) = anchor.number.take() {
            let address = self.address(&anchor);
            let address = address.and_then(|address| self.place(address));
            let name = anchor.image_name.as_deref().unwrap_or_default();
            let name = self.name(anchor.node, name);
            self.push_mark(number, &format!(" link{name}"), address);
        }
        self.anchors.push(anchor);
    }

    fn open_group(&mut self, node: NodeId, kind: GroupKind) {
        self.groups.push(Group {
            node,
            kind,
            start: None,
        });
        self.group_starts = true;
    }

    /// Writes 10²³ as `10^23` instead of as another number. Footnotes get brackets
    /// for the same reason.
    fn close_group(&mut self, group: &Group) {
        let Some((start, follows)) = group.start else {
            return;
        };
        let (before, text) = self.reading.text.split_at(start);
        let is_formula = !matches!(
            group.kind,
            GroupKind::Raised { .. } | GroupKind::Lowered | GroupKind::Reference
        );
        let most = if is_formula { MAX_FORMULA } else { MAX_POWER };
        if text.len() > most || text.contains('\n') {
            return;
        }
        let is_word = text.contains(|c: char| c.is_alphanumeric() || c == '∞');
        let is_simple = is_simple(text) || is_bracketed(text);
        let is_note = matches!(group.kind, GroupKind::Raised { .. } | GroupKind::Reference);
        if !follows && is_note {
            // Such as the number of a footnote, which is not part of a year after it.
            self.number_end = Some((self.reading.text.len(), false));
            if group.kind == GroupKind::Reference || !self.is_in_fraction(group.node, Shift::Up) {
                return;
            }
        }
        let (before, after) = match group.kind {
            // As in 2¹/₂, which is not a power of 2. But in mc²/₂ the c has one.
            GroupKind::Raised { is_note: false }
                if self.is_in_fraction(group.node, Shift::Up)
                    && !before.ends_with(|c: char| c.is_alphabetic() || ")]".contains(c)) =>
            {
                let follows_digit = before.ends_with(|c: char| c.is_ascii_digit());
                match (follows_digit, is_simple) {
                    (true, true) => (" ", ""),
                    (true, false) => (" (", ")"),
                    (false, true) => return,
                    (false, false) => ("(", ")"),
                }
            }
            GroupKind::Lowered if self.is_in_fraction(group.node, Shift::Down) => {
                if is_simple {
                    return;
                }
                ("(", ")")
            }
            GroupKind::Reference => {
                let near = before.len().saturating_sub(MAX_LIST);
                let before = &before[before.ceil_char_boundary(near)..];
                let is_number = text.len() <= 3 && text.bytes().all(|byte| byte.is_ascii_digit());
                let is_after = |c: char| c.is_alphanumeric() || ".,;:!?)]”’\"'".contains(c);
                // As in [1]–[3].
                let is_list = before.trim_end_matches([' ', ',', '-', '–']).ends_with(']');
                if !is_number || !(before.ends_with(is_after) || is_list) || is_in_list(before) {
                    return;
                }
                ("[", "]")
            }
            GroupKind::Raised { is_note: false }
                if let Some(mark) = cents(
                    before,
                    text,
                    || self.text_after(group.node),
                    || self.is_called_price(group.node),
                ) =>
            {
                (mark, "")
            }
            GroupKind::Overlined => {
                let is_part = |c: char| c.is_alphanumeric() || matches!(c, '.' | ',' | '−' | '-');
                if !text.chars().all(is_part) {
                    return; // This is not about a number or a variable.
                } else if text.chars().count() == 1 {
                    ("", "‾")
                } else {
                    ("(", ")‾")
                }
            }
            GroupKind::Raised { is_note } => {
                if !is_word || text.starts_with('[') {
                    return;
                } else if is_note {
                    ("[", "]")
                } else if is_ordinal(before, text) {
                    return;
                } else if is_simple {
                    ("^", "")
                } else {
                    ("^(", ")")
                }
            }
            GroupKind::Lowered => {
                let follows_digit = before.ends_with(|c: char| c.is_ascii_digit() || c == '‾');
                let is_part = |c: char| c.is_alphanumeric() || matches!(c, '.' | ',' | '\'' | '′');
                if !follows || is_bracketed(text) {
                    return;
                } else if !text.chars().all(is_part) && !is_simple {
                    ("_(", ")")
                } else if follows_digit || !is_word {
                    ("_", "")
                } else {
                    ("", "")
                }
            }
            GroupKind::Exponent if text.trim_matches(['′', '″', '‴', '\'']).is_empty() => {
                return;
            }
            GroupKind::Above | GroupKind::Below if !is_word => return,
            GroupKind::Exponent | GroupKind::Above if is_simple => ("^", ""),
            GroupKind::Exponent | GroupKind::Above => ("^(", ")"),
            GroupKind::Index | GroupKind::Below if is_simple => ("_", ""),
            GroupKind::Index | GroupKind::Below => ("_(", ")"),
            GroupKind::Numerator if is_simple => ("", ""),
            GroupKind::Numerator => ("(", ")"),
            GroupKind::Denominator if is_simple => ("/", ""),
            GroupKind::Denominator => ("/(", ")"),
            GroupKind::Row => ("; ", ""),
            GroupKind::Radicand if is_simple && !text.starts_with(['+', '-', '−', '±']) => {
                ("", "")
            }
            GroupKind::Radicand => ("(", ")"),
            GroupKind::Choice if is_simple => (" choose ", ""),
            GroupKind::Choice => (" choose (", ")"),
            GroupKind::Button { .. } => return,
            GroupKind::Root if is_simple => ("√", ""),
            GroupKind::Root => ("√(", ")"),
            GroupKind::Degree => ("^(1/", ")"),
        };
        let old_end = self.reading.text.len();
        self.reading.text.push_str(after);
        if !after.is_empty() {
            self.move_mark_behind(start, old_end);
        }
        let end = self.reading.text.len() + before.len();
        // Or e^a x would become e^ax, which is something else.
        let is_open = before.ends_with(['^', '_']) && after.is_empty();
        let letters = is_open && (is_formula || self.reading.text.ends_with(char::is_alphabetic));
        self.number_end = Some((end, letters));
        if self.glue == Some(old_end) {
            self.glue = Some(end);
        }
        if let Some(gap) = self.gap.as_mut().filter(|gap| gap.at == old_end) {
            gap.at = end;
        }
        if before.is_empty() {
            return;
        }
        self.reading.text.insert_str(start, before);
        self.move_places(start, before.len());
    }

    /// Moves the mark of a link behind the bracket that was just written at `old_end`, as
    /// in `1995[1][e12]`, if there is no other mark from `start` on.
    fn move_mark_behind(&mut self, start: usize, old_end: usize) {
        let end = self.reading.text.len();
        let mut marks = self.marks.iter_mut().rev();
        if let Some(last) = marks.next()
            && last.range == (old_end..old_end)
            && marks.next().is_none_or(|other| other.range.end <= start)
        {
            last.range = end..end;
        }
    }

    /// Whether a page that does not say the currency calls what is around `node` a price.
    fn is_called_price(&self, node: NodeId) -> bool {
        let dom = self.source.dom;
        let around = std::iter::successors(Some(node), |&id| dom.node(id).parent);
        around.take(4).any(|id| {
            let NodeData::Element(element) = &dom.node(id).data else {
                return false;
            };
            let class = element.attribute(&local_name!("class")).unwrap_or_default();
            let class = class[..class.floor_char_boundary(MAX_LIST)].to_ascii_lowercase();
            PRICES.iter().any(|word| class.contains(word))
        })
    }

    /// The text that comes right after `node`.
    fn text_after(&self, node: NodeId) -> &'a str {
        let dom = self.source.dom;
        let mut next = dom.next(node, false);
        for _ in 0..8 {
            let Some(id) = next else { break };
            if let NodeData::Text(text) = &dom.node(id).data
                && !text.trim().is_empty()
            {
                return text.trim_start();
            }
            next = dom.next(id, true);
        }
        ""
    }

    /// Keeps a word or number in a formula apart from what is in front of it, if
    /// there is not already a mark between them.
    fn keep_apart(&mut self) {
        let mut new = self.groups.iter().rev();
        let is_marked = new
            .by_ref()
            .take_while(|group| group.start.is_none())
            .take(MAX_NEAR)
            .any(|group| !matches!(group.kind, GroupKind::Numerator | GroupKind::Radicand));
        if !is_marked && self.reading.text.ends_with(char::is_alphanumeric) {
            self.space = true;
        }
    }

    /// Writes formulas in one line, in a way that leaves no doubt about what belongs
    /// to what.
    fn open_math(&mut self, node: NodeId, element: &Element, style: &Style) -> bool {
        let dom = self.source.dom;
        if element.name.local == local_name!("math") {
            if is_block(style) {
                self.break_line(1);
            }
            if self.math.is_none() {
                // Many also come with a version in TeX, but nobody sees whether that
                // says the same. So it is only for those with nothing else.
                if hidden_characters(dom, node) == 0 {
                    let written = element.attribute(&LocalName::from("alttext"));
                    let written = written.map(str::to_owned).or_else(|| tex(dom, node));
                    let written = written.unwrap_or_default();
                    let end = written.floor_char_boundary(MAX_DESCRIPTION);
                    self.push_text(node, &written[..end]);
                    return false;
                }
                self.math = Some(node);
            }
            return true;
        }

        let parent = dom.node(node).parent;
        let parent = parent.and_then(|parent| match &dom.node(parent).data {
            NodeData::Element(parent) => Some(parent),
            _ => None,
        });
        let is_element = |id: &NodeId| matches!(dom.node(*id).data, NodeData::Element(_));
        let before = std::iter::successors(dom.node(node).previous_sibling, |&id| {
            dom.node(id).previous_sibling
        });
        let place = before.filter(is_element).take(3).count();
        let kind = match (parent.map_or("", |parent| &*parent.name.local), place) {
            ("msup", 1) | ("msubsup", 2) => Some(GroupKind::Exponent),
            ("msub" | "msubsup", 1) => Some(GroupKind::Index),
            ("mover", 1) | ("munderover", 2) => Some(GroupKind::Above),
            ("munder" | "munderover", 1) => Some(GroupKind::Below),
            ("mroot", 0) => Some(GroupKind::Radicand),
            ("mfrac", 0 | 1) => {
                let line = parent.and_then(|parent| {
                    let width = parent.attribute(&LocalName::from("linethickness"))?;
                    width.trim().chars().next()
                });
                let is_choice = || {
                    let fraction = dom.node(node).parent;
                    fraction.is_some_and(|fraction| self.is_between_brackets(fraction))
                };
                match (line, place) {
                    (Some('0'), 0) if is_choice() => Some(GroupKind::Numerator),
                    (Some('0'), 0) => None,
                    (Some('0'), _) if is_choice() => Some(GroupKind::Choice),
                    (Some('0'), _) => Some(GroupKind::Row),
                    (_, 0) => Some(GroupKind::Numerator),
                    _ => Some(GroupKind::Denominator),
                }
            }
            ("mroot", 1) => Some(GroupKind::Degree),
            _ => None,
        };
        if let Some(kind) = kind {
            self.open_group(node, kind);
        }
        match &*element.name.local {
            // Takes room, but cannot be seen.
            "mphantom" => return false,
            // Browsers only show the first child of these.
            _ if place > 0
                && matches!(
                    parent.map_or("", |parent| &*parent.name.local),
                    "semantics" | "maction"
                ) =>
            {
                self.reading.hidden += hidden_characters(dom, node);
                return false;
            }
            "mspace" => self.space = true,
            "msqrt" => self.open_group(node, GroupKind::Root),
            // Or it would become part of the number in front of it.
            "mfrac" | "mroot" => self.keep_apart(),
            // Names such as "mod" and "sin".
            "mo" | "mi" if is_name(dom, node) => self.keep_apart(),
            "mtd" if place > 0 => self.space = true,
            "mtr" if place > 0 => {
                self.space = false;
                self.push_text(node, "; ");
            }
            _ => {}
        }
        true
    }

    /// Whether `node` is all that there is in a pair of brackets.
    fn is_between_brackets(&self, mut node: NodeId) -> bool {
        type Step = fn(&Node) -> Option<NodeId>;
        let dom = self.source.dom;
        // The first one from `start` on that is not only space in the source.
        let find = |start: Option<NodeId>, step: Step| {
            let mut nodes = std::iter::successors(start, |&id| step(dom.node(id)));
            let mut nodes = nodes.by_ref().take(MAX_NEAR);
            nodes.find(|&id| match &dom.node(id).data {
                NodeData::Text(text) => text.len() > MAX_LIST || !text.trim().is_empty(),
                NodeData::Element(_) => true,
                _ => false,
            })
        };
        let (back, on): (Step, Step) = (|node| node.previous_sibling, |node| node.next_sibling);
        for _ in 0..MAX_NEAR {
            let before = find(back(dom.node(node)), back);
            let after = find(on(dom.node(node)), on);
            let is_bracket = |mut next: Option<NodeId>, bracket: &str| {
                // They can be in an element of their own.
                for _ in 0..MAX_NEAR {
                    let Some(id) = next else { break };
                    if let NodeData::Text(text) = &dom.node(id).data {
                        return text.len() <= MAX_LIST && text.trim() == bracket;
                    }
                    let first = find(dom.node(id).first_child, on);
                    next = first.filter(|&first| find(on(dom.node(first)), on).is_none());
                }
                false
            };
            match (before, after, dom.node(node).parent) {
                // So can the fraction.
                (None, None, Some(parent)) => node = parent,
                _ => return is_bracket(before, "(") && is_bracket(after, ")"),
            }
        }
        false
    }

    /// Whether text directly in `element` is part of a formula. Between the parts,
    /// space only makes the source easier to read.
    fn is_in_formula(&self, element: NodeId) -> bool {
        !matches!(&self.source.dom.node(element).data, NodeData::Element(element)
            if element.name.ns == ns!(mathml)
                && !matches!(&*element.name.local, "mi" | "mn" | "mo" | "ms" | "mtext"))
    }

    /// Whether `table` has data in rows and columns. Others only put things next
    /// to each other, or have something in them that does not fit in one line.
    fn is_data_table(&self, table: NodeId, element: &Element) -> bool {
        let role = element.attribute(&LocalName::from("role"));
        if matches!(role, Some("presentation" | "none")) {
            return false;
        }
        let dom = self.source.dom;
        let mut next = dom.next_inside(table, table, true);
        let (mut cells, mut most_cells) = (0, 0);
        // Whether the cell so far has text, and a line break after that.
        let (mut has_text, mut has_break) = (false, false);
        while let Some(node) = next {
            let mut descend = true;
            match &dom.node(node).data {
                NodeData::Element(element) => {
                    let name = &element.name.local;
                    if is_never_text(element)
                        || self.source.styles.get(node).display == Display::None
                    {
                        descend = false;
                    } else if *name == local_name!("table") {
                        return false;
                    } else if *name == local_name!("tr") {
                        cells = 0;
                    } else if is_cell(element) {
                        cells += 1;
                        most_cells = most_cells.max(cells);
                        (has_text, has_break) = (false, false);
                    }
                }
                NodeData::Text(text) => {
                    let parent = dom.node(node).parent.expect("text has a parent");
                    if self.source.styles.get(parent).white_space.keeps_newlines() {
                        for c in text.chars() {
                            if c == '\n' {
                                has_break |= has_text;
                            } else if !c.is_whitespace() {
                                if has_break {
                                    return false; // Code, for example.
                                }
                                has_text = true;
                            }
                        }
                    }
                }
                _ => {}
            }
            next = dom.next_inside(table, node, descend);
        }
        most_cells > 1
    }

    /// Opens a row or cell, if `node` is one of a table with data.
    fn open_table_part(&mut self, node: NodeId, element: &Element) -> bool {
        let Some(table) = self.table.as_mut().filter(|_| self.one_line.is_none()) else {
            return false;
        };
        let name = &element.name.local;
        let groups = [
            local_name!("thead"),
            local_name!("tbody"),
            local_name!("tfoot"),
        ];
        if *name == local_name!("tr") && table.row.is_none() {
            self.break_line(1);
            let table = self.table.as_mut().expect("was just there");
            table.row = Some(node);
            table.number += 1;
            (table.column, table.cells, table.unwritten) = (0, 0, 0);
            table.has_text = false;
        } else if is_cell(element) && table.row.is_some() {
            table.open_cell(element);
            self.one_line = Some(node);
            self.space = false;
            self.kept_spaces = 0;
            self.filter = Filter::default();
        } else if groups.contains(name) {
            table.taken.clear();
        } else {
            return false;
        }
        true
    }

    fn close_table_part(&mut self, node: NodeId) -> bool {
        let Some(table) = &mut self.table else {
            return false;
        };
        if table.node == node {
            self.table = None;
            return false;
        }
        if table.row == Some(node) {
            table.row = None;
            if table.has_text {
                let empty = std::mem::take(&mut table.unwritten);
                self.reading.text.push(' ');
                for _ in 0..empty {
                    self.reading.text.push_str("| ");
                }
                self.reading.text.push('|');
            }
            table.unwritten = 0;
            self.break_line(1);
            return true;
        }
        if self.one_line == Some(node) && table.row.is_some() {
            self.one_line = None;
            self.space = false;
            self.end_struck();
            return true;
        }
        false
    }
}

/// Writes the marks that belong behind text, and moves everything after them.
fn write_marks(reading: &mut Reading, mut marks: Vec<PlacedMark>) {
    debug_assert!(marks.is_sorted_by(|a, b| a.range.end <= b.range.start));
    let old = std::mem::take(&mut reading.text);
    let mut text = String::with_capacity(old.len() + 8 * marks.len());
    let mut written = 0;
    // Each place where something was added, and how much that is with all before it.
    let mut added: Vec<(usize, usize)> = Vec::new();
    for mark in &mut marks {
        let place = mark.range.start;
        if !mark.range.is_empty() {
            let moved = added.last().map_or(0, |(_, moved)| *moved);
            mark.range = place + moved..mark.range.end + moved;
            continue;
        }
        text.push_str(&old[written..place]);
        written = place;
        let is_first = added.last().is_none_or(|(last, _)| *last != place);
        let code = reading.code.binary_search_by_key(&place, |code| code.end);
        if is_first && code.is_ok() {
            // The line that ends the code has to stay as it is.
            let line = old[..place].rfind('\n').map_or(0, |end| end + 1);
            text.push('\n');
            text.push_str(old[line..place].trim_end_matches('`'));
        }
        let start = text.len();
        let off = if mark.is_off { ", disabled" } else { "" };
        text.push_str(&format!("[e{}{off}]", mark.number));
        mark.range = start..text.len();
        added.push((place, text.len() - place));
    }
    text.push_str(&old[written..]);
    reading.text = text;

    // What ends at a place stays in front of what was added there.
    let moved = |place: usize, is_end: bool| {
        let after = added.partition_point(|(at, _)| *at < place || (*at == place && !is_end));
        let moved = after.checked_sub(1).map_or(0, |last| added[last].1);
        place + moved
    };
    for link in &mut reading.links {
        link.end = moved(link.end, true);
    }
    for code in &mut reading.code {
        *code = moved(code.start, false)..moved(code.end, true);
    }
    reading.main = reading.main.map(|place| moved(place, false));
    reading.target = reading.target.map(|place| moved(place, false));
    let marks = marks.into_iter().map(|mark| Mark {
        range: mark.range,
        number: mark.number,
        address: mark.address,
    });
    reading.marks = marks.collect();
}

/// The elements in `node` that are not hidden.
pub(crate) fn visible_inside(dom: &Dom, styles: &Styles, node: NodeId) -> HashSet<NodeId> {
    let mut visible = HashSet::new();
    let mut next = dom.next_inside(node, node, true);
    while let Some(id) = next {
        let is_element = matches!(dom.node(id).data, NodeData::Element(_));
        let is_shown = is_element && !styles.is_hidden_by_itself(id);
        visible.extend(is_shown.then_some(id));
        next = dom.next_inside(node, id, is_shown);
    }
    visible
}

/// Changes what looks like a mark and is from the page, or the page could have an AI
/// click on something else than it reads about. Everything stays in its place.
fn replace_fakes(reading: &mut Reading) {
    let old = &reading.text;
    let mut text = String::new();
    let mut written = 0;
    let mut marks = reading.marks.iter().map(|mark| mark.range.start).peekable();
    let mut chars = old.char_indices();
    while let Some((start, open)) = chars.next() {
        while marks.next_if(|&mark| mark < start).is_some() {}
        if !is_opening(open) || marks.peek() == Some(&start) {
            continue;
        }
        let Some(close) = fake_end(&old[chars.offset()..]) else {
            continue;
        };
        let mut change = |place: usize, old_bracket: char, narrow: &str, wide: &str| {
            text.push_str(&old[written..place]);
            let length = old_bracket.len_utf8();
            // All of these take three bytes, as do all that look like them.
            text.push_str(if length == 1 { narrow } else { wide });
            written = place + length;
        };
        change(start, open, "(", "（");
        if let Some((place, close)) = close {
            change(chars.offset() + place, close, ")", "）");
        }
    }
    if written > 0 {
        text.push_str(&old[written..]);
        reading.text = text;
    }
}

/// Whether `text`, which comes after an opening bracket, goes on like a mark. Then this
/// returns where the closing bracket is, if that comes right after the number.
fn fake_end(text: &str) -> Option<Option<(usize, char)>> {
    // Spaces can be very narrow on the page, and it can have crossed out some of this.
    // The others do not show by themselves, or only change how the character before them
    // looks.
    let is_nothing = |c: char| {
        matches!(
            c,
            ' ' | '\n' | '~' | '\u{2800}' | '\u{3164}' | '\u{FFA0}' | '\u{FFFC}'
        ) || c.width() == Some(0)
    };
    let visible = text.char_indices().filter(|&(_, c)| !is_nothing(c));
    let mut visible = visible.peekable();
    visible.next_if(|&(_, c)| is_e(c))?;
    let mut has_digit = false;
    while let Some((_, c)) = visible.next_if(|&(_, c)| c.is_numeric() || is_like_digit(c)) {
        has_digit |= c.is_numeric();
    }
    let close = visible.next_if(|&(_, c)| is_closing(c));
    has_digit.then_some(close)
}

pub(crate) fn is_opening(c: char) -> bool {
    matches!(
        c,
        '[' | '［'
            | '⁅'
            | '❲'
            | '⟦'
            | '⟬'
            | '⦋'
            | '⦍'
            | '⦏'
            | '〔'
            | '【'
            | '〘'
            | '〚'
            | '﹝'
            | '〖'
            | '⦅'
            | '⦗'
            | '\u{2E55}'
            | '\u{2E57}'
            | '﹇'
    )
}

pub(crate) fn is_closing(c: char) -> bool {
    matches!(
        c,
        ']' | '］'
            | '⁆'
            | '❳'
            | '⟧'
            | '⟭'
            | '⦌'
            | '⦎'
            | '⦐'
            | '〕'
            | '】'
            | '〙'
            | '〛'
            | '﹞'
            | '〗'
            | '⦆'
            | '⦘'
            | '\u{2E56}'
            | '\u{2E58}'
            | '﹈'
    )
}

/// Whether `c` looks like an e, small or large, also with an accent.
fn is_e(c: char) -> bool {
    // The letters for formulas come in alphabets of 52, and the Greek ones of 58.
    let is_for_formulas = |c: char| match c {
        '\u{1D400}'..='\u{1D6A3}' => matches!((c as u32 - 0x1D400) % 52, 4 | 30),
        '\u{1D6A8}'..='\u{1D7C9}' => matches!((c as u32 - 0x1D6A8) % 58, 4 | 30 | 52),
        _ => false,
    };
    matches!(c,
        'e' | 'E' | 'ｅ' | 'Ｅ' | 'È'..='Ë' | 'è'..='ë' | 'Ē'..='ě' | 'Ǝ' | 'ǝ' | 'Ȅ'..='ȇ'
        | 'Ȩ' | 'ȩ' | 'Ɇ' | 'ɇ' | 'Ḕ'..='ḝ' | 'Ẹ'..='ệ' | 'ᴇ' | 'ᵉ' | 'ₑ' | 'ᴱ'
        | 'Ε' | 'Έ' | 'ε' | 'έ' | 'ϵ' | 'Е' | 'е' | 'Ѐ' | 'ѐ' | 'Ё' | 'ё' | 'Є' | 'є' | 'ҽ' | 'Ҽ'
        | '\u{1D92}' | '\u{1F10}'..='\u{1F1D}' | '\u{1F72}' | '\u{1F73}' | '\u{1FC8}'
        | '\u{1FC9}' | '\u{22FF}' | '\u{2C78}' | '\u{AB33}' | '\u{AB34}' | '\u{10286}'
        | '\u{118A6}' | '\u{118AE}' | 'Ꭼ' | 'ꭼ' | 'ⴹ' | 'ꓰ' | '℮' | 'ℯ' | 'ℰ' | 'ⅇ' | '∊' | 'ꬲ' | 'Ⓔ' | 'ⓔ' | '⒠'
        | '🄔' | '🄴' | '🅔' | '🅴' | '🇪' | 'ɛ' | 'Ɛ' | 'ⲉ' | 'Ⲉ' | 'ə' | 'Ə' | 'ә' | 'Ә' | '∈')
        || is_for_formulas(c)
}

/// Whether `c` looks like a 0 or 1, but is a letter.
fn is_like_digit(c: char) -> bool {
    matches!(
        c,
        'l' | 'I' | 'O' | 'o' | 'Ι' | 'Ο' | 'ο' | 'І' | 'О' | 'о' | 'ǀ' | 'ｌ' | 'Ｉ' | 'Ｏ' | 'ｏ'
    )
}

impl Table {
    fn open_cell(&mut self, element: &Element) {
        let span = |name: &LocalName| {
            let span = element.attribute(name)?.trim().parse::<usize>();
            span.ok()
        };
        let is_taken = |column: &usize| {
            let until = self.taken.get(*column);
            until.is_some_and(|&until| until >= self.number)
        };
        while is_taken(&self.column) {
            self.column += 1;
        }
        // Empty cells stand in for the others that a cell covers, but only if
        // something comes after them.
        let skipped = self.column.saturating_sub(self.cells);
        self.unwritten += skipped + 1;
        self.cells += skipped + 1;

        let width = span(&local_name!("colspan")).unwrap_or(1);
        let end = self.column.saturating_add(width.max(1)).min(MAX_COLUMNS);
        let rows = match span(&local_name!("rowspan")).unwrap_or(1) {
            0 => usize::MAX, // All that are left.
            rows => rows,
        };
        if rows > 1 && self.column < end {
            if self.taken.len() < end {
                self.taken.resize(end, 0);
            }
            self.taken[self.column..end].fill(self.number.saturating_add(rows - 1));
        }
        self.column = end.max(self.column + 1);
    }
}

fn is_block(style: &Style) -> bool {
    style.display.is_block()
}

/// Whether an element starts a new line. Headings always do: on many pages there is
/// only something like a link for editing behind them.
fn starts_line(element: &Element, style: &Style) -> bool {
    is_block(style) || (style.display.is_inline() && heading_level(element).is_some())
}

fn is_cell(element: &Element) -> bool {
    [local_name!("td"), local_name!("th")].contains(&element.name.local)
}

fn is_button(element: &Element) -> bool {
    [local_name!("a"), local_name!("button"), local_name!("li")].contains(&element.name.local)
}

fn heading_level(element: &Element) -> Option<usize> {
    let names = [
        local_name!("h1"),
        local_name!("h2"),
        local_name!("h3"),
        local_name!("h4"),
        local_name!("h5"),
        local_name!("h6"),
    ];
    let place = names.iter().position(|name| *name == element.name.local)?;
    Some(place + 1)
}

/// Whether both sides are too small to see what is inside. Pages do this for text
/// that only screen readers should read, and to hide it from people.
fn is_tiny(style: &Style) -> bool {
    let is_tiny = |side| matches!(side, Some(Length::Px(..=TINY)));
    // Cells get as large as they need to be.
    let is_cell = style.display == Display::TableCell && !style.is_absolute && !style.floats;
    is_tiny(style.width) && is_tiny(style.height) && !is_cell
}

/// Whether the contents of `element` are for programs, and not hidden text. Those
/// of a `<select>` are left out until forms can be used.
fn is_never_text(element: &Element) -> bool {
    if element.name.ns == ns!(svg) {
        return true;
    } else if element.name.ns == ns!(mathml) {
        return matches!(&*element.name.local, "annotation" | "annotation-xml");
    }
    // Some of them have text for browsers that do not know them.
    matches!(
        &*element.name.local,
        "audio"
            | "canvas"
            | "datalist"
            | "head"
            | "iframe"
            | "meter"
            | "noembed"
            | "noframes"
            | "progress"
            | "script"
            | "select"
            | "style"
            | "template"
            | "title"
            | "video"
    )
}

/// Whether there is something to see in place of an element that is never text.
fn takes_room(element: &Element) -> bool {
    let names = [
        "audio", "canvas", "iframe", "meter", "progress", "select", "svg", "video",
    ];
    names.contains(&&*element.name.local)
}

/// The text of a hidden element, if that is nothing but a few signs, which usually
/// keep two numbers apart.
fn separator(dom: &Dom, node: NodeId) -> Option<String> {
    let mut separator = String::new();
    let mut next = dom.next_inside(node, node, true);
    while let Some(id) = next {
        match &dom.node(id).data {
            NodeData::Text(text) => {
                for c in text.trim().chars() {
                    if separator.len() > 3 || !"+-−–/⁄.,:;·×".contains(c) {
                        return None;
                    }
                    separator.push(c);
                }
            }
            NodeData::Element(element) if is_never_text(element) => return None,
            _ => {}
        }
        next = dom.next_inside(node, id, true);
    }
    (!separator.is_empty()).then_some(separator)
}

/// Whether there is at most one letter or digit in `node`.
fn is_single(dom: &Dom, node: NodeId) -> bool {
    first_characters(dom, node).is_some_and(|(_, second)| second.is_none())
}

/// Whether there is a line on `side`, and not all around.
fn has_line(style: &Style, side: Side, other: Side) -> bool {
    style.border_width(side) > 0.0
        && style.border_color(side).a() > 0
        && style.border_width(other) == 0.0
}

/// Whether there is exactly one letter in `node`, and maybe a quotation mark.
fn is_letter(dom: &Dom, node: NodeId) -> bool {
    matches!(first_characters(dom, node), Some((Some(first), None)) if first.is_alphabetic())
}

fn has_text(dom: &Dom, node: NodeId) -> bool {
    first_characters(dom, node).is_none_or(|(first, _)| first.is_some())
}

/// The first two letters or digits in `node`. `None` if there is too much in it to
/// look for them.
fn first_characters(dom: &Dom, node: NodeId) -> Option<(Option<char>, Option<char>)> {
    let mut first = None;
    let mut next = match dom.node(node).data {
        NodeData::Text(_) => Some(node),
        _ => dom.next_inside(node, node, true),
    };
    for _ in 0..8 {
        let Some(id) = next else {
            return Some((first, None));
        };
        if let NodeData::Text(text) = &dom.node(id).data {
            if text.len() > MAX_LIST {
                return None;
            }
            let mut chars = text.chars().filter(|c| c.is_alphanumeric());
            first = first.or_else(|| chars.next());
            if let Some(second) = chars.next() {
                return Some((first, Some(second)));
            }
        }
        next = dom.next_inside(node, id, true);
    }
    None
}

/// Whether `node` in a formula has a word in it, and not a variable. Others, such as
/// the Ge in GeV, can be parts of a unit.
fn is_name(dom: &Dom, node: NodeId) -> bool {
    let text = dom
        .node(node)
        .first_child
        .map(|child| &dom.node(child).data);
    matches!(text, Some(NodeData::Text(text))
        if text.trim().chars().take(2).count() == 2
            && text.trim().chars().take(20).all(char::is_lowercase))
}

/// The end of `text` with its last number in it, and where that starts. Numbers and
/// prices are short, and looking through all digits of a page each time is not.
fn last_number(text: &str) -> (&str, &str) {
    let text = &text[text.ceil_char_boundary(text.len().saturating_sub(MAX_PRICE))..];
    let before = text.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ','));
    text.split_at(before.len())
}

const CURRENCIES: [&str; 42] = [
    "$", "€", "£", "¥", "₹", "₽", "₺", "₩", "₫", "฿", "₴", "₪", "₱", "₦", "₸", "₼", "₾", "zł",
    "kr", "Kč", "Ft", "lei", "лв", "руб", "грн", "Rp", "RM", "AUD", "BGN", "CAD", "CHF", "CZK",
    "DKK", "EUR", "GBP", "HUF", "NOK", "PLN", "RON", "SEK", "TRY", "USD",
];
/// What classes for prices are called.
const PRICES: [&str; 8] = [
    "price", "preis", "prix", "precio", "preço", "prezzo", "prijs", "harga",
];

fn starts_with_currency(text: &str) -> Option<&'static str> {
    let mut currencies = CURRENCIES.into_iter();
    currencies.find(|currency| text.starts_with(currency))
}

fn ends_with_currency(text: &str) -> Option<&'static str> {
    let mut currencies = CURRENCIES.into_iter();
    currencies.find(|currency| text.trim_end().ends_with(currency))
}

/// Whether `text` ends with a number behind a currency.
fn is_price(text: &str) -> bool {
    let (before, number) = last_number(text);
    !number.is_empty() && ends_with_currency(before).is_some()
}

/// What to write between `before` and `text`, if that is the part after the point in
/// a price that is raised, as in $4⁹⁹. `after` is what follows. Without a currency, as
/// in 47,⁵⁵, it has to be `called_price`, because 1995.¹² can be a year with a footnote.
fn cents<'a>(
    before: &str,
    text: &str,
    after: impl FnOnce() -> &'a str,
    called_price: impl FnOnce() -> bool,
) -> Option<&'static str> {
    let currency = starts_with_currency(text).unwrap_or_default();
    let cents = &text[currency.len()..];
    if cents.len() != 2 || !cents.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (start, number) = last_number(before);
    if !currency.is_empty() {
        return number.ends_with(|c: char| c.is_ascii_digit()).then_some("");
    } else if number.is_empty() {
        // As in 799€⁹⁵.
        let currency = ends_with_currency(start)?;
        let amount = start.trim_end().strip_suffix(currency)?.trim_end();
        return amount.ends_with(|c: char| c.is_ascii_digit()).then_some("");
    }
    let is_before = ends_with_currency(start).is_some();
    let has_mark = number.ends_with(['.', ',']);
    if !number.starts_with(|c: char| c.is_ascii_digit())
        || !(is_before || starts_with_currency(after()).is_some() || (has_mark && called_price()))
    {
        return None;
    } else if has_mark {
        return Some(""); // It has one already.
    }
    let decimals = number
        .rsplit_once(['.', ','])
        .map(|(_, decimals)| decimals.len());
    if decimals.is_some_and(|decimals| decimals < 3)
        || (number == "10" && ("10"..="24").contains(&cents))
    {
        return None; // It is complete, or a large number such as 10¹².
    }
    // The other mark is between thousands.
    Some(match (number.contains('.'), number.contains(',')) {
        (true, _) => ",",
        (_, true) => ".",
        _ if is_before => ".",
        _ => ",",
    })
}

/// Whether there is an open bracket before, with nothing but numbers behind it. Then
/// the next number is part of that list.
fn is_in_list(before: &str) -> bool {
    let end = before.trim_end_matches(|c: char| c.is_ascii_digit() || " ,;-–".contains(c));
    end.ends_with(['[', '('])
}

/// The element before `node` among its siblings.
fn previous_element(dom: &Dom, node: NodeId) -> Option<NodeId> {
    let before = std::iter::successors(dom.node(node).previous_sibling, |&id| {
        dom.node(id).previous_sibling
    });
    let mut elements = before.filter(|&id| matches!(dom.node(id).data, NodeData::Element(_)));
    elements.next()
}

fn count_visible(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// The number of characters in `node` that would be text if they were not hidden.
fn hidden_characters(dom: &Dom, node: NodeId) -> usize {
    let mut next = dom.next_inside(node, node, true);
    let mut count = 0;
    while let Some(id) = next {
        let mut descend = true;
        match &dom.node(id).data {
            NodeData::Text(text) => count += count_visible(text),
            NodeData::Element(element) => descend = !is_never_text(element),
            _ => {}
        }
        next = dom.next_inside(node, id, descend);
    }
    count
}

/// Whether `text` is in one pair of brackets, unlike (a+b)(c+d).
fn is_bracketed(text: &str) -> bool {
    let mut depth = 0;
    let end = text.find(|c| {
        depth += i32::from(c == '(') - i32::from(c == ')');
        depth <= 0
    });
    text.starts_with('(') && end == Some(text.len() - 1)
}

/// Whether `text` is one number or word, so that it is clear where it ends.
fn is_simple(text: &str) -> bool {
    let text = text.trim_matches(['+', '-', '−', '±']);
    text.chars().all(char::is_alphabetic)
        || text.chars().count() == 1
        || text
            .chars()
            .all(|c| c.is_numeric() || matches!(c, '.' | ','))
}

/// Whether `text` makes an ordinal of the number before it, as in 1ˢᵗ or XIVᵉᵐᵉ.
fn is_ordinal(before: &str, text: &str) -> bool {
    let endings = [
        "st", "nd", "rd", "th", "er", "re", "ère", "nde", "ème", "eme", "me",
    ];
    let is_roman = |c: char| "IVXLCDM".contains(c);
    let has_ending = endings.contains(&&*text.to_lowercase());
    // Two of them, because a single one could also be a variable.
    let is_long = before
        .chars()
        .rev()
        .take(2)
        .filter(|&c| is_roman(c))
        .count()
        == 2;
    (has_ending && before.ends_with(|c: char| c.is_ascii_digit() || is_roman(c)))
        || (text == "e" && is_long)
}

/// Whether `c` only says where lines can end or, in a formula, how to read it
/// aloud. Elsewhere those can hide a message.
fn is_hint(c: char, is_formula: bool) -> bool {
    matches!(c, '\u{AD}' | '\u{200B}' | '\u{2060}' | '\u{FEFF}')
        || (is_formula && matches!(c, '\u{2061}'..='\u{2064}'))
}

/// The version of a formula in TeX.
fn tex(dom: &Dom, math: NodeId) -> Option<String> {
    let mut next = dom.next_inside(math, math, true);
    while let Some(node) = next {
        if let NodeData::Element(element) = &dom.node(node).data
            && element.name.local == local_name!("annotation")
            && element.attribute(&LocalName::from("encoding")) == Some("application/x-tex")
        {
            return Some(dom.text(node));
        }
        next = dom.next_inside(math, node, true);
    }
    None
}

/// Whether the page seems to be empty until a script has filled it. `readable` is
/// how much of `text` is not only there for browsers without scripts, and
/// `has_image` whether there is an image that is not only for them either.
fn needs_script(dom: &Dom, text: &str, readable: usize, has_image: bool) -> bool {
    if readable >= MAX_FRAME {
        return false;
    }
    let (mut has_script, mut mounts) = (false, Vec::new());
    for node in dom.page_nodes() {
        let NodeData::Element(element) = &dom.node(node).data else {
            continue;
        };
        let name = &*element.name.local;
        if name == "script" {
            has_script |= is_executed(element);
            continue;
        }
        // Where frameworks put the page.
        let id = element.attribute(&local_name!("id")).unwrap_or_default();
        let is_mount = matches!(
            id,
            "root" | "app" | "application" | "__next" | "__nuxt" | "___gatsby"
        );
        let is_app = element.name.ns == ns!(html)
            && name.contains('-')
            && (name.starts_with("app-") || name.ends_with("-app"));
        if (is_mount || is_app) && mounts.len() < 4 {
            mounts.push(node);
        }
    }
    if !has_script {
        return false;
    }

    let is_empty = mounts.iter().any(|&node| hidden_characters(dom, node) == 0);
    let asks_for_script = || {
        let start = text[..text.floor_char_boundary(4 * MAX_SHELL)].to_ascii_lowercase();
        let words = [
            "enable", "require", "turn on", "need", "activate", "disabled", "without", "support",
            "aktif", "nyala", "butuh", "perlu",
        ];
        start.contains("javascript") && words.iter().any(|word| start.contains(word))
    };
    is_empty
        || readable == 0
        || (readable < MAX_PLACEHOLDER && !has_image)
        || (readable < MAX_SHELL && asks_for_script())
}

/// The title at the start of a drawing.
fn icon_title(dom: &Dom, node: NodeId) -> Option<String> {
    let is_svg = |id: NodeId, name: LocalName| {
        matches!(&dom.node(id).data, NodeData::Element(element)
            if element.name.ns == ns!(svg) && element.name.local == name)
    };
    let first = dom
        .node(node)
        .first_child
        .filter(|_| is_svg(node, local_name!("svg")));
    let children = std::iter::successors(first, |&child| dom.node(child).next_sibling);
    let mut children = children.take(MAX_NEAR);
    let title = children.find(|&child| is_svg(child, local_name!("title")))?;
    Some(dom.text(title))
}

/// Whether an image is only there to see who reads the page.
fn is_tracker(image: &Element) -> bool {
    let is_tiny = |name: &LocalName| {
        let side = image.attribute(name).and_then(style::dimension);
        matches!(side, Some(css::Length::Px(..=TINY)))
    };
    is_tiny(&local_name!("width")) && is_tiny(&local_name!("height"))
}

/// Whether a `<script>` is code for this page, and not data.
fn is_executed(script: &Element) -> bool {
    let kind = script.attribute(&local_name!("type")).unwrap_or_default();
    ["", "module", "text/javascript", "application/javascript"]
        .iter()
        .any(|code| kind.trim().eq_ignore_ascii_case(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::Fonts;
    use crate::html;

    fn read_with(html: &str, max_text: usize) -> Reading {
        let url = Url::parse("https://a.test/page?q").unwrap();
        read_at(&url, html, max_text)
    }

    fn read_at(url: &Url, html: &str, max_text: usize) -> Reading {
        let mut dom = html::parse(html.as_bytes()).unwrap();
        dom.open_details();
        let styles = Styles::new(&dom, &HashMap::new(), &Fonts::none());
        let source = Source {
            dom: &dom,
            styles: &styles,
            url,
            base: url,
            encoding: encoding_rs::UTF_8,
            form: Form::Html,
            marks: None,
        };
        read_up_to(max_text, &source)
    }

    fn reading(html: &str) -> Reading {
        read_with(html, MAX_TEXT)
    }

    fn text(html: &str) -> String {
        reading(html).text
    }

    /// The text with the address of each link behind it.
    fn links(html: &str) -> String {
        let reading = reading(html);
        let mut text = reading.text.clone();
        for link in reading.links.iter().rev() {
            text.insert_str(link.end, &format!("<{}>", reading.addresses[link.address]));
        }
        text
    }

    #[test]
    fn every_paragraph_is_one_line() {
        assert_eq!(text("<p>a\n  b <b> c</b><p>d<br>e"), "a b c\n\nd\ne");
        assert_eq!(text("<div>a</div><div>b</div>c"), "a\nb\nc");
        assert_eq!(text("<p>a<br><br><br>b<br></p><p>c"), "a\n\nb\n\nc");
        assert_eq!(text("  <p></p> <br> <div> </div>"), "");
    }

    #[test]
    fn headings_and_lists_have_marks() {
        assert_eq!(
            text("<h1>A<br>b</h1>c<h3><div>D</div></h3><h2></h2>"),
            "# A b\n\nc\n\n### D"
        );
        let list = "<ul><li>a<ul><li>b<li><p>c<p>d</ul><li></li><li>e</ul>f";
        assert_eq!(text(list), "- a\n  - b\n\n  - c\n\n    d\n\n- e\n\nf");
        let numbered = "<ol start=9><li>a<li value=20>b<li>c<ol type=a><li>d</ol></ol>";
        assert_eq!(text(numbered), "9. a\n20. b\n21. c\n  a. d");
        assert_eq!(text("<ul><li><ol><li>a<li>b"), "- 1. a\n  2. b");
        assert_eq!(
            text("<blockquote><p>a<p>b<ul><li>c</ul></blockquote>d"),
            "> a\n\n> b\n\n> - c\n\nd"
        );
        assert_eq!(text("<dl><dt>a<dd>b<dd>c</dl>"), "a\n  b\n  c");
        for (list, expected) in [
            ("<ol reversed><li>a<li>b", "2. a\n1. b"),
            (
                "<ol reversed start=10><li>a<li value=5>b<li>c",
                "10. a\n5. b\n4. c",
            ),
            ("<ol type=A><li>a<li>b", "A. a\nB. b"),
            ("<ol type=I><li>a<li>b", "I. a\nII. b"),
            ("<ol type=a><li type=1>a", "1. a"),
        ] {
            assert_eq!(text(list), expected, "{list}");
        }
    }

    #[test]
    fn deep_lists_are_not_indented_forever() {
        let list = "<ul><li>".repeat(500) + "a<li>b<p>c";
        let text = text(&list);
        let expected = format!("{}- a\n{0}- b", "- ".repeat(MAX_DEPTH));
        assert!(
            text.starts_with(&expected[..expected.find('\n').unwrap()]),
            "{text}"
        );
        assert!(text.len() < 100, "{text}");
    }

    #[test]
    fn code_keeps_its_lines_and_spaces() {
        let code = "<p>a<pre>\n  if x:\n\n\treturn  <b>1</b>\n\n</pre>b";
        assert_eq!(
            text(code),
            "a\n\n```\n  if x:\n\n        return  1\n```\n\nb"
        );
        assert_eq!(
            text("<ul><li><pre>a\n b</pre></ul>"),
            "- ```\n  a\n   b\n  ```"
        );
        assert_eq!(text("<pre> \n </pre>a"), "a");
        // Code about code, whatever its backticks are made of.
        for (pre, inside) in [
            ("```\nb\n``<b>``</b>", "```\nb\n````"),
            ("`&#x200B;`&shy;``<a href=/b>`</a>", "`````"),
            ("``<b hidden>x</b>``", "````"),
            ("<img alt='````'>", "````"),
        ] {
            let fences = reading(&format!("<ul><li>a<pre>{pre}</pre></ul>c"));
            let marks = "`".repeat(inside.split('\n').map(str::len).max().unwrap() + 1);
            let inside = inside.replace('\n', "\n  ");
            let expected = format!("{marks}\n  {inside}\n  {marks}");
            assert_eq!(fences.text, format!("- a\n\n  {expected}\n\nc"));
            let code: Vec<_> = fences
                .code
                .into_iter()
                .map(|code| &fences.text[code])
                .collect();
            assert_eq!(code, [expected]);
            if let Some(link) = fences.links.first() {
                assert!(fences.text[..link.end].ends_with("`````"));
                assert!(fences.text[link.end..].starts_with("\n"));
            }
        }
        assert_eq!(text("<pre><a>a</a><a>b</a><s>c</s></pre>"), "```\nabc\n```");
    }

    #[test]
    fn rows_of_a_table_are_lines() {
        let table = "<table><caption>C</caption><thead><tr><th>a<th>b</thead>\
            <tr><td><p>1</p><p>x</p><td>2<br>3<tr><td><td>4|5<tr><td> <td></table>z";
        assert_eq!(text(table), "C\n| a | b |\n| 1 x | 2 3 |\n| | 4\\|5 |\n\nz");
        let pipes = r"<table><tr><td>a\|b\\|c<td>d\</table>";
        assert_eq!(text(pipes), r"| a\\\|b\\\\\|c | d\ |");
        // A row for each line of code.
        let code = "<table style='white-space: pre'><tr><td>1<td>if x:\n\
            <tr><td>2<td>\treturn  y</table>";
        assert_eq!(text(code), "| 1 | if x: |\n| 2 |         return  y |");
        assert_eq!(
            text(&code.replace("<td>2", "<td>100")).lines().last(),
            Some("| 100 |         return  y |")
        );
        // A cell for screen readers still counts as a column.
        let hidden = "<table><tr><td>a<td style='position: absolute; width: 1px; height: 1px'>b\
            <td>c<tr><td>d<td>e<td>f</table>";
        assert_eq!(text(hidden), "| a | | c |\n| d | e | f |");
        let link = "<table><tr><td><a href=/b>C:\\</a>| 5<td>x</table>";
        assert_eq!(text(link), "| C:\\ \\| 5 | x |");
        // Nothing between two cells ends the row.
        let form = "<table><tr><td>a<form></form><td>b<td style='width: 1px; height: 1px'>c";
        assert_eq!(text(form), "| a | b | c |");
        let wide = format!("<table><tr><td>a<td colspan={}>b<td>c</table>", usize::MAX);
        let wide = text(&wide);
        assert!(wide.len() < 3 * MAX_COLUMNS && wide.ends_with("| c |"));
        let in_list = "<ul><li><table><tr><td><td><tr><td>a<td>b</table></ul>";
        assert_eq!(text(in_list), "- | a | b |");
    }

    #[test]
    fn cells_over_several_rows_and_columns_keep_the_others_in_place() {
        let table = "<table><tr><th rowspan=2>a<th colspan=2>b<th>c\
            <tr><td>1<td>2<td>3<tr><td colspan=3>4<td>5<tr><td>6</table>";
        assert_eq!(
            text(table),
            "| a | b | | c |\n| | 1 | 2 | 3 |\n| 4 | | | 5 |\n| 6 |"
        );
        // Until the end of the group.
        let groups = "<table><tbody><tr><td rowspan=0>a<td>b<tr><td>c<tr><td>d\
            <tbody><tr><td>e<td>f</table>";
        assert_eq!(text(groups), "| a | b |\n| | c |\n| | d |\n| e | f |");
    }

    #[test]
    fn tables_that_only_place_things_are_not_read_as_data() {
        let inner = "<table><tr><td>1<td>2</table>";
        let outer = format!("<table><tr><td>a<td>{inner}<td>b</table>");
        assert_eq!(text(&outer), "a\n\n| 1 | 2 |\n\nb");
        assert_eq!(text("<table><tr><td>a<tr><td>b</table>"), "a\nb");
        let role = "<table role=presentation><tr><td>a<td>b</table>";
        assert_eq!(text(role), "a\nb");
        // Line numbers next to code.
        let code = "<table><tr><td><pre>1\n2</pre><td><pre><b>a</b>\n<b>b</b></pre></table>";
        assert_eq!(text(code), "```\n1\n2\n```\n\n```\na\nb\n```");
        let one_line = "<table><tr><td><pre>a\n</pre><td>b</table>";
        assert_eq!(text(one_line), "| a | b |");
    }

    #[test]
    fn powers_do_not_become_other_numbers() {
        for (html, expected) in [
            ("10<sup>23</sup> mol<sup>−1</sup>", "10^23 mol^−1"),
            ("x<sup>n+1</sup>y", "x^(n+1)y"),
            ("x<sup>2n</sup>y, m<sup>2</sup>5", "x^(2n)y, m^2 5"),
            ("log<sub>2</sub>8, 101<sub>2</sub>", "log2 8, 101_2"),
            ("a<sub>n+1</sub> = a<sub>n</sub> + 1", "a_(n+1) = an + 1"),
            (
                "CO<sub>2</sub><sub>(aq)</sub>, x<sub>1,2</sub>",
                "CO2(aq), x1,2",
            ),
            ("SO<sub>4</sub><sup>2−</sup>, 2<sub>n</sub>", "SO4^2−, 2_n"),
            ("2<sup>1</sup>/<sub>2</sub> cups", "2 1/2 cups"),
            ("2 <sup>1</sup>&frasl;<sub>2</sub>", "2 1⁄2"),
            ("5 m<sup>2</sup>/s", "5 m^2/s"),
            (
                "1<sup>er</sup>, XIV<sup>ème</sup>, x<sup>er</sup>",
                "1er, XIVème, x^er",
            ),
            ("f<sup>(2)</sup>, Ca<sup>2+</sup>", "f^(2), Ca^2+"),
            ("2<sup>2<sup>3</sup></sup>", "2^(2^3)"),
            ("the 1<sup>st</sup> and 2<sup>ND</sup>", "the 1st and 2ND"),
            ("Foo<sup>™</sup>, Na<sup>+</sup>", "Foo™, Na+"),
            ("H<sub>2</sub>O", "H2O"),
            ("a<sup></sup>1, a<sup> </sup>1", "a1, a 1"),
            ("the <sup>40</sup>K", "the ^40K"),
            ("<p><sup>1</sup> Note", "1 Note"),
            (
                "<table><tr><td><sup>1</sup><td>5<sup>2</sup>",
                "| 1 | 5^2 |",
            ),
            ("<pre>5<sup>2</sup></pre>", "```\n5^2\n```"),
        ] {
            assert_eq!(text(html), expected, "{html}");
        }
        // Without <sup>, which looks the same.
        let css = "<style>.a { vertical-align: super } .b { vertical-align: sub }\
            .c { vertical-align: -0.125em } .d { vertical-align: 0.5em }\
            sup { vertical-align: baseline; position: relative; top: -0.5em }</style>";
        for (html, expected) in [
            ("10<span class=a>23</span>", "10^23"),
            ("10<span class=d>23</span>", "10^23"),
            ("10<span class=a><b>2</b>3</span>", "10^23"),
            ("10<sup>23</sup>", "10^23"),
            ("101<i class=b>2</i>", "101_2"),
            ("10<i class=c>23</i>", "1023"),
            ("1995<a class=a href=#n>1</a>", "1995[1]"),
        ] {
            assert_eq!(text(&format!("{css}{html}")), expected, "{html}");
        }
        let long = format!("a<sup>{}</sup>", "b".repeat(200));
        assert!(!text(&long).contains('^'));
    }

    #[test]
    fn fractions_stay_fractions() {
        let css = "<style>.sr { width: 1px; height: 1px; position: absolute }\
            .f { display: inline-block } .f span { display: block }\
            .f .sr { display: inline } .wide { margin: 0 4px }</style>";
        let half = "<span class=f><span>1</span><span class=sr>/</span><span>2</span></span>";
        for (html, expected) in [
            (
                "8<span class=sr>+</span><span>1</span>&frasl;<span>2</span> in",
                "8 1⁄2 in",
            ),
            (
                "8<span class=sr>+</span><span style='vertical-align: super'>1</span>\
                 <span>&frasl;</span><span style='vertical-align: sub'>2</span> in",
                "8 1⁄2 in",
            ),
            ("m<sup>2</sup>/<span>s</span>", "m^2/s"),
            (
                &*format!("the formula {half}<i>mv</i>"),
                "the formula 1/2 mv",
            ),
            (&format!("−{half}, 2{half}!"), "−1/2, 2 1/2!"),
            (&format!("{half} e"), "1/2 e"),
            (
                &format!("<style>.f {{ vertical-align: -0.5em }}</style>+{half}e, −{half}"),
                "+1/2 e, −1/2",
            ),
            (
                &format!("<table><tr><td>+{half} e<td>{half}</table>"),
                "| +1/2 e | 1/2 |",
            ),
            (
                "1.2<span class=f>+0.5<br>−0.3</span> km",
                "1.2 +0.5 −0.3 km",
            ),
            // Not only a sign, so it stays hidden.
            ("a<span class=sr>+ 1</span>b", "ab"),
            // A column rather than something in a line.
            ("<div class=f>a<p>b</div>", "a\n\nb"),
        ] {
            assert_eq!(text(&format!("{css}<div>{html}")), expected, "{html}");
        }
    }

    #[test]
    fn fractions_keep_what_belongs_together() {
        let css = "<style>.f { display: inline-block; vertical-align: -0.5em }\
            .f b { display: block } .g { display: inline-flex; flex-direction: column }\
            .l { border-top: 1px solid } .u { border-bottom: 1px solid }\
            .sr { width: 1px; height: 1px; position: absolute }</style>";
        for (html, expected) in [
            // The golden ratio is not 1 + √5/2.
            (
                "φ = <span class=f><b>1 + √5</b><i class=sr>/</i><b>2</b></span> is",
                "φ = (1 + √5)/2 is",
            ),
            (
                "<span class=f><b>1</b> <b class=l>c + 1</b></span>",
                "1/(c + 1)",
            ),
            (
                "Spin <span class=f><b>1</b><b class=l>2</b></span>",
                "Spin 1/2",
            ),
            ("+<span class=f><b class=u>2</b>3</span>e", "+2/3 e"),
            (
                "2<span class=g><i class=u>1</i><i>8</i></span> cup",
                "2 1/8 cup",
            ),
            (
                "a<span class=f><b>x<sup>2</sup></b><b class=l>y</b></span>b",
                "a (x^2)/y b",
            ),
            // Without a line these are two numbers.
            ("7<span class=f><b>+2</b><b>−1</b></span>", "7 +2 −1"),
            ("<sup>a+b</sup>/<sub>2</sub>", "(a+b)/2"),
            (
                "3 · <sup>5 − 2</sup>/<sub>3 + 1</sub>",
                "3 · (5 − 2)/(3 + 1)",
            ),
            ("mc<sup>2</sup>/<sub>2</sub>", "mc^2/2"),
            ("(a+b)<sup>2</sup>/<sub>2</sub>", "(a+b)^2/2"),
        ] {
            assert_eq!(text(&format!("{css}<div>{html}")), expected, "{html}");
        }
    }

    #[test]
    fn invisible_boxes_are_left_out() {
        let text = |html: &str| {
            let css = "<style>.h { visibility: hidden } .v { visibility: visible }</style>";
            let reading = reading(&format!("{css}{html}"));
            (reading.text, reading.hidden)
        };
        let expect = |text: &str, hidden| (text.to_owned(), hidden);
        assert_eq!(text("<p>a<p class=h>secret<p>b"), expect("a\n\nb", 6));
        // They take up room, so numbers next to them stay apart.
        assert_eq!(text("1<span class=h>.</span>99"), expect("1 99", 1));
        assert_eq!(
            text("1<span class=h>, <b>x</b></span>99"),
            expect("1 99", 2)
        );
        // What is inside can be visible again.
        let nested = "<div class=h>no <b class=v>yes <i class=h>no</i></b> <u>no</u></div>";
        assert_eq!(text(nested), expect("yes", 6));
        assert_eq!(text("<p>a<img class=h alt=secret>b").0, "a b");
        assert_eq!(text("<p class=h><a href=/x>link</a>"), expect("", 4));
        let table = "<table><tr><th>a<th>b<tr><td class=h>1<td>2</table>";
        assert!(text(table).0.ends_with("| | 2 |"), "{}", text(table).0);
        // Some pages only show anything once their script runs.
        assert_eq!(text("<body class=h><p>all"), expect("all", 0));

        // Looking for what is visible does not start again for every element.
        let start = std::time::Instant::now();
        let deep = "<div class=h><div>".repeat(2_000) + "<b class=v>x</b>";
        assert_eq!(text(&deep).0, "x");
        let many = "<i class=h><i class=v>".repeat(1_000) + "x";
        text(&many);
        assert!(start.elapsed().as_secs() < 20);
    }

    #[test]
    fn hidden_signs_do_not_change_numbers() {
        let sign = |sign: &str| {
            let hidden = "<i style='position: absolute; width: 1px; height: 1px'>";
            reading(&format!("Save $1{hidden}{sign}</i>99"))
        };
        for hidden in [".", ",", "-", "−", "/", ":", "·"] {
            let reading = sign(hidden);
            assert_eq!(
                (&*reading.text, reading.hidden),
                ("Save $1 99", 1),
                "{hidden}"
            );
        }
        assert_eq!(sign("a").text, "Save $199");
    }

    #[test]
    fn prices_are_not_powers() {
        let digits = "1".repeat(100);
        for (html, expected) in [
            (
                &*format!("${digits}<sup>99</sup>"),
                &*format!("${digits}^99"),
            ),
            ("$379<sup>00</sup>", "$379.00"),
            ("Now <sup>$</sup>6<sup>28</sup>", "Now $6.28"),
            ("€ 1.299<sup>95</sup>", "€ 1.299,95"),
            (
                "12,<sup>99</sup> €, $2,099.<sup>00</sup>",
                "12,99 €, $2,099.00",
            ),
            (
                "10<sup>23</sup>, $x<sup>10</sup>, $2<sup>3</sup>",
                "10^23, $x^10, $2^3",
            ),
            (
                "$6<b style='vertical-align: 0.75ex; font-size: 12px'>28</b>",
                "$6.28",
            ),
        ] {
            assert_eq!(text(html), expected, "{html}");
        }
    }

    #[test]
    fn boxes_next_to_each_other_keep_their_numbers() {
        let css = "<style>.flex { display: flex } .right { float: right }\
            .abs { position: absolute } .m { margin-left: 4px }\
            .var { display: inline-block; padding: 0 var(--a, 4px) }\
            kbd, code, .pad { display: inline-block; padding: 3px 5px }</style>";
        for (html, expected) in [
            (
                "<div class=flex><b>Model 3</b><b>25 kg</b></div>",
                "Model 3 25 kg",
            ),
            ("<div class=flex>Fork<b>Star</b>$5</div>", "Fork Star $5"),
            ("Chapter 1<b class=right>12</b>", "Chapter 1 12"),
            ("<b class=right>O</b>nce upon", "Once upon"),
            ("Issues<b class=abs>5</b>", "Issues 5"),
            ("Issues<b class=abs>50</b>", "Issues 50"),
            ("Fork<b class=m>16.3k</b>", "Fork 16.3k"),
            ("PD2.0<i class=icon></i>15W", "PD2.0 15W"),
            ("foo<i class=icon></i>bar", "foobar"),
            ("<kbd>Ctrl</kbd>+<kbd>C</kbd>", "Ctrl+C"),
            ("Star<b class=var><b>123k</b></b>", "Star 123k"),
            ("1<b class=var>2</b><b class=var>3</b>", "123"),
            (
                "Star<b class=var>s</b>, re<b class=var>do</b>",
                "Stars, redo",
            ),
            (
                "<code>Option</code>s, <b class=pad>O</b>nce",
                "Options, Once",
            ),
            (
                "<b class=pad>News</b><b class=pad>Sports</b>",
                "News Sports",
            ),
            ("<b class=pad>3</b><b class=pad>1</b>", "3 1"),
        ] {
            assert_eq!(text(&format!("{css}<p>{html}")), expected, "{html}");
        }
    }

    #[test]
    fn numbers_that_lead_to_this_page_are_footnotes() {
        for (html, expected) in [
            ("in 1907<a href=#n>3</a>, and", "in 1907[3], and"),
            ("the end.<a href=#n>12</a> A", "the end.[12] A"),
            ("x<sup>2</sup><a href=#n>3</a>", "x^2[3]"),
            ("1907<a href=/b>3</a>", "19073<https://a.test/b>"),
            ("[<a href=#n>3</a>] or <a href=#n>4</a>", "[3] or 4"),
            (
                "see<a href=#n>this</a>, 1<a href=#n>2345</a>",
                "seethis, 12345",
            ),
        ] {
            assert_eq!(links(html), expected, "{html}");
        }
    }

    #[test]
    fn headings_start_a_line_even_if_they_are_inline() {
        let css = "<style>h2, h3 { display: inline } h3 { display: inline-block }\
            .e { margin-left: 1em }</style>";
        for (html, expected) in [
            (
                "<div><h2>History</h2><span class=e>edit</span></div><p>a",
                "## History\n\nedit\n\na",
            ),
            ("a<h3>b</h3>c", "a\n\n### b\n\nc"),
        ] {
            assert_eq!(text(&format!("{css}{html}")), expected, "{html}");
        }
    }

    #[test]
    fn words_that_are_apart_on_the_screen_stay_apart() {
        let css = "<style>.ib { display: inline-block } .flex { display: flex }\
            .f { float: left } .abs { position: absolute } .m { margin-right: 4px }\
            .box { display: inline-block; width: 90px }</style>";
        for (html, expected) in [
            (
                "<b class='ib m'>Cuba</b><i>Trump seeks</i>",
                "Cuba Trump seeks",
            ),
            (
                "<b style='margin: 0 16px'>Author</b>Dec 29",
                "Author Dec 29",
            ),
            (
                "Ann<b style='margin-left: var(--a)'>Dec 29</b>",
                "Ann Dec 29",
            ),
            (
                "Ann<b style='margin-left: calc(-1 * var(--a))'>a</b>",
                "Anna",
            ),
            ("<b class=m>O</b>nce, <b class=f>“T</b>he", "Once, “The"),
            ("fi<b style='margin-left: 1px'>ve</b>", "five"),
            ("Chapter 1<b class=f>5</b>", "Chapter 1 5"),
            ("iPhone 15<b class=abs>3</b>", "iPhone 15 3"),
            // Numbers of list items, and not parts of other numbers.
            ("<b class=f>1.</b>5 cups", "1. 5 cups"),
            ("<p class=flex><b>1,</b><b>200 g</b>", "1, 200 g"),
            ("3.<img src=a>5", "3. 5"),
            ("<b class=box>7:</b><b class=box>30</b>", "7: 30"),
            ("<p class=flex><b>$12.</b><b>99</b>", "$12.99"),
            // A minus sign is right in front of its number.
            ("<p class=flex><b>3</b><b>-</b><b>2</b>", "3-2"),
            ("<p class=flex><b>3</b><b>-2</b>", "3 -2"),
            ("<p class=flex><b>$45.20</b><b>-$1.50</b>", "$45.20 -$1.50"),
            ("<p class=flex><b>3.2</b><b>−.5</b>", "3.2 −.5"),
            ("<p class=flex><b>$4.19</b><b>- 30%</b>", "$4.19 - 30%"),
            ("1, <b class=ib><i style='display: block'></i></b>2", "1, 2"),
            (
                "<pre>x<i></i>1 = y<b class=ib>20</b></pre>",
                "```\nx1 = y20\n```",
            ),
            (
                "<style>nav { a { display: flex } }</style><nav><a><b>2026</b><b>94</b></a></nav>",
                "2026 94",
            ),
        ] {
            assert_eq!(text(&format!("{css}<div>{html}")), expected, "{html}");
        }
    }

    #[test]
    fn several_footnotes_stay_together() {
        for (html, expected) in [
            (
                "n = 50<sup><a href=#a>1</a>, <a href=#b>2</a></sup> patients",
                "n = 50[1, 2] patients",
            ),
            (
                "50<sup><a href=#a>1</a>–<a href=#c>3</a></sup> men",
                "50[1–3] men",
            ),
            ("seen [<a href=#a>1</a>,<a href=#b>2</a>]", "seen [1,2]"),
            ("seen (<a href=#a>1</a>; <a href=#b>2</a>)", "seen (1; 2)"),
            ("(in 1907<a href=#a>3</a>)", "(in 1907[3])"),
            ("bats<a href=#a>1</a>–<a href=#c>3</a>", "bats[1]–[3]"),
            // The address of the page has something in it that the links do not.
            ("PDB70<sup><a href='/p#a'>66</a></sup>", "PDB70[66]"),
            // These links only have a number in their text.
            ("<a href=#a>10<sup>23</sup> atoms</a>", "10^23 atoms"),
            ("<a href=#a>XIX<sup>e</sup> siècle</a>", "XIXe siècle"),
            ("In 1995.<sup>12</sup> The", "In 1995.^12 The"),
            ("<p><sup>1</sup>2015 data", "1 2015 data"),
            ("<p><sup><a href=#a>1</a></sup>2015 data", "1 2015 data"),
            ("<table><tr><td><sup>1</sup>2<td>3</table>", "| 1 2 | 3 |"),
        ] {
            let source = Url::parse("https://a.test/p?error=1").unwrap();
            assert_eq!(read_at(&source, html, MAX_TEXT).text, expected, "{html}");
        }
    }

    #[test]
    fn prices_can_be_in_many_forms() {
        for (html, expected) in [
            ("799€<sup>95</sup>", "799€95"),
            ("1 699 €<sup>95</sup>", "1 699 €95"),
            ("12<sup>€99</sup>", "12€99"),
            (
                "12<sup>99</sup> €, 5<sup>49</sup><i> zł</i>",
                "12,99 €, 5,49 zł",
            ),
            ("$379<i style='float: right'><sup>00</sup></i>", "$379.00"),
            (
                "<p style='display: flex'><b>$379</b><sup>00</sup>",
                "$379.00",
            ),
            (
                "$19.99<sup>12</sup>, US$10<sup>12</sup>",
                "$19.99^12, US$10^12",
            ),
            ("$10<sup>99</sup>, $10<sup>00</sup>", "$10.99, $10.00"),
            ("of 20,000,<sup>10</sup> and", "of 20,000,^10 and"),
            (
                "12,<sup>99</sup> PLN, ₱1,299.<sup>50</sup>",
                "12,99 PLN, ₱1,299.50",
            ),
            ("<b class=priceBox>47,<sup>55</sup></b> *", "47,55 *"),
            ("<b class=priceBox>47<sup>55</sup></b> *", "47^55 *"),
            ("47,<sup class=Preis>5</sup>", "47,^5"),
        ] {
            assert_eq!(text(html), expected, "{html}");
        }
    }

    #[test]
    fn only_lines_between_two_parts_make_a_fraction() {
        let css = "<style>.f { display: inline-block } .f > * { display: block }\
            .row, .col { display: inline-flex } .col { flex-direction: column }\
            .all { border: 1px solid } .u { border-bottom: 1px solid }\
            .none { border-bottom: 1px solid transparent }\
            .sr { width: 1px; height: 1px; position: absolute }</style>";
        let long = "а".repeat(40);
        let (long, in_brackets) = (
            format!("<span class=f><b class=u>{long} {long}</b><b>2</b></span>"),
            format!("({long} {long})/2"),
        );
        for (html, expected) in [
            (
                "Page <span class=row><a class=u>1</a><a>2</a></span>",
                "Page 1 2",
            ),
            ("<span class=col><a class=none>1</a><a>2</a></span>", "1 2"),
            ("<span class=col><a class=all>1</a><a>2</a></span>", "1 2"),
            ("<span class=col><a class=u>1</a><a>2</a></span>", "1/2"),
            (
                "Room 4<span class=f><i class=u></i><b>5</b></span>",
                "Room 4 5",
            ),
            (
                "x = <span class=f><u class=u>−b</u><b>2a</b></span>",
                "x = −b/(2a)",
            ),
            (
                "<span style='display: inline-block'><b class=u>1</b><br>4</span> cup",
                "1/4 cup",
            ),
            (
                "2<span class=f><b class=u>1</b><i class=sr>over</i><b>2</b></span>",
                "2 1/2",
            ),
            (&*long, &*in_brackets),
        ] {
            assert_eq!(text(&format!("{css}<div>{html}")), expected, "{html}");
        }
    }

    #[test]
    fn formulas_show_what_belongs_together() {
        let (a, b, c) = ("<mi>a</mi>", "<mi>b</mi>", "<mi>c</mi>");
        let sum = |x: &str, y: &str| format!("<mrow>{x}<mo>+</mo>{y}</mrow>");
        let brackets = |x: &str| format!("<mo>(</mo>{x}<mo>)</mo>");
        let product = format!("<mrow>{}{}</mrow>", brackets(a), brackets(b));
        let fraction = format!("<mfrac>{}{c}</mfrac>", sum(a, b));
        let long = "x".repeat(150);
        for (math, expected) in [
            (
                format!("<mfrac><mn>1</mn>{product}</mfrac>"),
                "1/((a)(b))".into(),
            ),
            (format!("<msqrt>{product}</msqrt>"), "√((a)(b))".into()),
            (
                format!("<msup><mi>e</mi>{fraction}</msup>"),
                "e^((a+b)/c)".into(),
            ),
            (
                format!("<mroot>{fraction}<mn>3</mn></mroot>"),
                "((a+b)/c)^(1/3)".into(),
            ),
            (
                "<mn>2</mn><mroot><mn>5</mn><mn>3</mn></mroot>".into(),
                "2 5^(1/3)".into(),
            ),
            (
                "<mroot><mrow><mo>−</mo><mn>8</mn></mrow><mn>3</mn></mroot>".into(),
                "(−8)^(1/3)".into(),
            ),
            (format!("<msup><mi>e</mi>{a}</msup>{b}"), "e^a b".into()),
            (
                format!("<msup><mi>e</mi><mrow>{a}{b}</mrow></msup>"),
                "e^ab".into(),
            ),
            (format!("{a}<mo>mod</mo>{b}"), "a mod b".into()),
            (format!("<mn>2</mn><mi>sin</mi>{b}"), "2 sin b".into()),
            (
                "<mn>125</mn><mi>Ge</mi><mo>\u{200B}</mo><mi>V</mi>".into(),
                "125GeV".into(),
            ),
            ("<mi>Na</mi><mi>Cl</mi>".into(), "NaCl".into()),
            ("<msup><mi>e</mi><mi>sin</mi></msup>".into(), "e^sin".into()),
            (
                format!("<mfrac><mn>5</mn><mtext>{long} {long}</mtext></mfrac>"),
                format!("5/({long} {long})"),
            ),
            (
                format!(
                    "<mi>F</mi><mo>(</mo><mfrac linethickness=0>{a}{b}</mfrac><mo>;</mo>{c}<mo>)</mo>"
                ),
                "F(a; b;c)".into(),
            ),
            (
                format!("<mo>(</mo><mfrac linethickness=0>{a}{b}</mfrac><mo>)</mo>"),
                "(a choose b)".into(),
            ),
            (
                format!(
                    "{c}<mrow> <mrow><mo>(</mo></mrow> <mrow><mfrac linethickness=0>{a}{b}</mfrac>\
                     </mrow><mrow><mo>)</mo></mrow></mrow>"
                ),
                "c(a choose b)".into(),
            ),
            (
                format!("<mo>(</mo>{c}<mfrac linethickness=0>{a}{b}</mfrac><mo>)</mo>"),
                "(c a; b)".into(),
            ),
        ] {
            assert_eq!(text(&format!("<math>{math}</math>")), expected, "{math}");
        }
        assert_eq!(text("x<sup>(a+b)(c+d)</sup>"), "x^((a+b)(c+d))");
    }

    #[test]
    fn lines_above_text_are_marked() {
        let bar = |html: &str| text(&html.replace("<u>", "<u style='text-decoration: overline'>"));
        assert_eq!(
            bar("1/3 = 0.<u>3</u>, 0.<u>14<b>28</b>57</u>"),
            "1/3 = 0.3‾, 0.(142857)‾"
        );
        assert_eq!(bar("<u>A whole title</u>"), "A whole title");
        assert_eq!(bar("0.<u>3</u><sub>10</sub>"), "0.3‾_10");
        assert_eq!(bar("0.<u>18</u><sub>12</sub>"), "0.(18)‾_12");
        assert_eq!(
            bar("<u>x</u><sub>1</sub>, <u>x</u><sup>2</sup>"),
            "x‾_1, x‾^2"
        );
    }

    #[test]
    fn things_without_text_keep_words_apart() {
        for (html, expected) in [
            ("4<img src=a.png>120 votes", "4 120 votes"),
            ("<img src=a.png alt=Flag>France", "Flag France"),
            ("Share<svg><path/></svg>Save", "Share Save"),
            ("Yes<input type=checkbox>No", "Yes No"),
            ("(<img src=a.png>)", "()"),
            (
                "12<b style='display: inline-block; margin: 0 4px'>3</b>4",
                "12 3 4",
            ),
            (
                "1<b style='display: inline-block; vertical-align: super; margin: 4px'>2</b>3",
                "1^2 3",
            ),
            (
                "<b style='display: inline-block; width: 30%'>1200</b><b>340 km</b>",
                "1200 340 km",
            ),
            (
                "<b style='display: inline-block; width: 1em'>4</b><b>2</b>",
                "42",
            ),
            // Animations move each letter.
            ("<b style='display: inline-block'>H</b><b>i</b>", "Hi"),
            ("<code style='padding: 2px'>Vec</code>s", "Vecs"),
        ] {
            assert_eq!(text(html), expected, "{html}");
        }
    }

    #[test]
    fn footnotes_do_not_become_numbers_either() {
        for (html, expected) in [
            ("1995<sup><a href=#n1>1</a></sup>.", "1995[1]."),
            ("1995<a href='/page?q#n1'><sup>1</sup></a>.", "1995[1]."),
            (
                "a<sup><a href=#1>[1]</a></sup><sup><a href=#2>[2]</a></sup>",
                "a[1][2]",
            ),
            (
                "a<sup>[<a href=/b>who?</a>]</sup>",
                "a[who?<https://a.test/b>]",
            ),
            // This is about the number, and not a note.
            ("10<sup><a href=/b>6</a></sup>", "10^6<https://a.test/b>"),
        ] {
            assert_eq!(links(html), expected, "{html}");
        }
    }

    #[test]
    fn formulas_are_read_in_tex_or_as_written() {
        let math = |inside: &str| text(&format!("<p>a <math>{inside}</math> b"));
        let tex = "<semantics><mi>x</mi><annotation encoding=application/x-tex>x^2\
            </annotation></semantics>";
        // Nobody sees what these say.
        assert_eq!(math(tex), "a x b");
        assert_eq!(text("<math alttext='y_1'><mi>z</mi></math>"), "z");
        assert_eq!(text("<math alttext='y_1'><mspace/></math>"), "y_1");
        let only_tex = tex.replace("<mi>x</mi>", "<mrow></mrow>");
        assert_eq!(math(&only_tex), "a x^2 b");
        let long = format!("<math alttext='{}'></math>", "x".repeat(5000));
        assert_eq!(text(&long).len(), MAX_DESCRIPTION);
        let other = reading("<math><maction><mn>8</mn><mtext>9 9</mtext></maction></math>");
        assert_eq!((&*other.text, other.hidden), ("8", 2));
        for (html, expected) in [
            ("<msup>\n<mi>x</mi>\n<mn>23</mn>\n</msup>", "x^23"),
            ("<msup><mi>f</mi><mo>′</mo></msup><mi>y</mi>", "f′y"),
            ("<msup><mi>x</mi><mn>2</mn></msup><mn>3</mn>", "x^2 3"),
            ("<msubsup><mi>x</mi><mn>1</mn><mn>2</mn></msubsup>", "x_1^2"),
            (
                "<msub><mi>x</mi><mrow><mi>i</mi><mo>+</mo><mn>1</mn></mrow></msub>",
                "x_(i+1)",
            ),
            (
                "<mn>2</mn><mfrac><mn>1</mn><mn>2</mn></mfrac><mi>x</mi>",
                "2 1/2 x",
            ),
            (
                "<mfrac><mrow><mi>x</mi><mo>+</mo><mn>1</mn></mrow>\
                 <mrow><mn>2</mn><mi>y</mi></mrow></mfrac><mo>=</mo>",
                "(x+1)/(2y)=",
            ),
            (
                "<mo>(</mo><mfrac linethickness=0><mi>n</mi><mi>k</mi></mfrac><mo>)</mo>",
                "(n choose k)",
            ),
            (
                "<msqrt><msup><mi>b</mi><mn>2</mn></msup><mo>−</mo><mn>4</mn></msqrt>",
                "√(b^2−4)",
            ),
            (
                "<mfrac><msqrt><mn>2</mn></msqrt><mn>2</mn></mfrac>",
                "(√2)/2",
            ),
            ("<mroot><mn>8</mn><mn>3</mn></mroot>", "8^(1/3)"),
            (
                "<munderover><mo>∑</mo><mrow><mi>i</mi><mo>=</mo><mn>1</mn></mrow>\
                 <mo>∞</mo></munderover><mi>i</mi>",
                "∑_(i=1)^∞ i",
            ),
            ("<mover><mi>x</mi><mo>¯</mo></mover>", "x¯"),
            ("<mi>sin</mi><mo>&#x2061;</mo><mi>x</mi>", "sin x"),
            ("<mn>2</mn><mo>&#x2062;</mo><mi>x</mi>", "2x"),
            (
                "<mtable><mtr><mtd><mn>1</mn></mtd><mtd><mn>2</mn></mtd></mtr>\
                 <mtr><mtd><mn>3</mn></mtd><mtd><mn>4</mn></mtd></mtr></mtable>",
                "1 2; 3 4",
            ),
            ("<mphantom><mn>7</mn></mphantom><mn>1</mn>", "1"),
        ] {
            assert_eq!(math(html), format!("a {expected} b"), "{html}");
        }
        let hidden = "<mn style='display: none'>9</mn><mn>1</mn>";
        assert_eq!(math(hidden), "a 1 b");
    }

    #[test]
    fn struck_text_is_marked() {
        assert_eq!(text("a <del>b c</del> d"), "a ~~b c~~ d");
        assert_eq!(text("<s>a<p>b</p></s>c"), "~~a~~\n\n~~b~~\n\nc");
        let css = "<style>.old { text-decoration: line-through }</style>";
        assert_eq!(
            text(&format!("{css}<span class=old>$5</span> $4")),
            "~~$5~~ $4"
        );
        let cells = "<table><tr><td><s>1</s><td>2</table>";
        assert_eq!(text(cells), "| ~~1~~ | 2 |");
        // An empty link behind it has no text.
        assert!(reading("<s>a</s><a href=b></a> c").links.is_empty());
    }

    #[test]
    fn links_lead_to_other_pages() {
        assert_eq!(
            links("<a href=/b>x </a>y <a href='c#d'> z</a>"),
            "x<https://a.test/b> y z<https://a.test/c#d>"
        );
        for address in [
            "#part",
            "/page?q",
            "/page?q#part",
            "mailto:a@b.test",
            "javascript:x()",
            "file:///etc/passwd",
            "data:text/html,x",
            "https://",
        ] {
            let html = format!("<a href='{address}'>x</a>");
            assert_eq!(links(&html), "x", "{address}");
        }
        assert_eq!(
            links("<a href=http://user:pw@b.test/>x</a>"),
            "x<http://b.test/>"
        );
        assert_eq!(links("<a href=b><h2>x</h2></a>y").lines().count(), 3);
        assert_eq!(links("<a href=b></a><a href=b> </a>"), "");

        let twice = reading("<a href=b>x</a> <a href=c>y</a> <a href=b>z</a>");
        assert_eq!(twice.addresses, ["https://a.test/b", "https://a.test/c"]);
        let places: Vec<_> = twice.links.iter().map(|link| link.address).collect();
        assert_eq!(places, [0, 1, 0]);
    }

    #[test]
    fn links_next_to_each_other_are_separate_words() {
        assert_eq!(text("<a>Home</a><a>About</a>us"), "Home Aboutus");
        let inline = "<style>li { display: inline }</style><ul><li>a</li><li>b</li></ul>";
        assert_eq!(text(inline), "a b");
    }

    #[test]
    fn images_are_read_as_their_description() {
        let image = "a<a href=b><img src=secret.png alt=' a  bat '></a>b<img src=c.png>";
        assert_eq!(links(image), "a a bat<https://a.test/b> b");
        assert_eq!(text("<img width=1 height=1 alt=x>"), "");
        let long = format!("<img alt='{}'>", "é".repeat(5000));
        assert_eq!(text(&long).len(), MAX_DESCRIPTION);
    }

    #[test]
    fn what_cannot_be_seen_is_left_out_and_counted() {
        for hidden in [
            "<p hidden>x y</p>",
            "<p style='display: none'>x<b>y</b></p>",
            "<p style='font-size: 0'>xy</p>",
            "<p style='font-size: 1px'>xy</p>",
            "<p style='width: 1px; height: 1px'>xy</p>",
            "<p style='width: 0; height: 0'><b>xy</b></p>",
            "<dialog>xy</dialog>",
            "<p>\u{E0041}\u{E0042}</p>",
            "<p>\u{202E}\u{202C}</p>",
            "<rp>xy</rp>",
            "<ruby><rp>x y</rp></ruby>",
            "<ruby><rp>x</rp><rp>y</rp></ruby>",
            "<ruby><rp><b>xy</b></rp></ruby>",
            "<table><td style='display: block; width: 1px; height: 1px'>xy</table>",
            "<table><td style='position: fixed; width: 1px; height: 1px'>xy</table>",
            "<p popover>xy</p>",
            "<p>\u{2062}\u{2064}</p>",
        ] {
            let reading = reading(&format!("<p>a</p>{hidden}<p>b"));
            assert_eq!((&*reading.text, reading.hidden), ("a\n\nb", 2), "{hidden}");
        }
        // These are not text that somebody hid.
        let other = reading(
            "<title>x</title><script>x</script><style>x</style><!--x--><template>x</template>\
            <svg style='display: block'><text>x</text></svg><select><option>x</select>\
            <iframe>x</iframe><video>x</video><audio>x</audio><canvas>x</canvas>\
            <progress>x</progress><meter>x</meter>a\u{AD}\u{200B}\u{2060}\u{FEFF}b",
        );
        assert_eq!((&*other.text, other.hidden), ("ab", 0));
        // This only means something in a formula.
        assert_eq!(text("<annotation>a</annotation>"), "a");
        // Small in one direction is a line, and can be seen.
        assert_eq!(text("<p style='height: 1px'>a"), "a");
        let inside = "<p style='font-size: 0'>x<b style='font-size: 16px'>a</b></p>";
        assert_eq!(text(inside), "a");
    }

    #[test]
    fn what_a_click_would_show_is_read() {
        let details = "<details><summary>a</summary>b<p>c</details>";
        assert_eq!(text(details), "a\nb\n\nc");
        assert_eq!(text("<noscript>a</noscript>"), "a");
        assert_eq!(
            text("<ruby>漢<rp>(</rp><rt>かん</rt><rp>)</rp>"),
            "漢(かん)"
        );
        let ruby = "<ruby>漢<rt>かん</rt>字<rt>じ</rt></ruby>を";
        assert_eq!(text(ruby), "漢(かん)字(じ)を");
        assert_eq!(text("<q>a <q>b</q></q> c"), "“a ‘b’” c");
    }

    #[test]
    fn pages_that_need_a_script_are_recognized() {
        let script = "<script src=a.js></script>";
        let long = "<p>".to_owned() + &"word ".repeat(100);
        for (html, expected) in [
            ("<div id=root></div>", true),
            ("<noscript>You need to enable JavaScript.</noscript>", true),
            ("<p>Loading…", true),
            (
                "<p>A page with one line, and a script to count visitors.",
                false,
            ),
            (
                "<app-root></app-root><p>A page with one line, and a footer.",
                true,
            ),
            (
                "<div id=app><p>A page with one line that a server wrote.</div>",
                false,
            ),
            ("<p>A caption of an image<img src=a.png>", false),
            ("<p>Loading…<img src=a.png width=1 height=1>", true),
            ("<p>Loading…<noscript><img src=a.png></noscript>", true),
            ("<img src=spinner.gif>", true),
            (
                &*format!("<p>{}<div id=root></div>", "menu ".repeat(100)),
                true,
            ),
            (
                &*format!("<p>{}<div id=root></div>", "word ".repeat(400)),
                false,
            ),
            (
                "<theme-switch></theme-switch><p>A page with one short line, and with a switch.",
                false,
            ),
            (
                "<p>We teach Java and JavaScript to children in Leeds.",
                false,
            ),
            (&long, false),
            (&format!("<noscript>{long}</noscript>"), true),
        ] {
            let html = format!("<body>{html}");
            assert_eq!(
                reading(&format!("{html}{script}")).needs_script,
                expected,
                "{html}"
            );
            assert!(!reading(&html).needs_script, "{html}");
        }
        let data = "<script type=application/ld+json>{}</script>";
        assert!(!reading(data).needs_script);
    }

    #[test]
    fn nothing_grows_without_limits() {
        // Empty cells, which take far more room than the row that asks for them.
        let row = "<tr><td colspan=1000>a<td rowspan=9999 colspan=1000>b";
        let wide = format!("<table>{}</table>", row.repeat(3000));
        let reading = read_with(&wide, 1 << 20);
        assert!(reading.is_cut);
        assert!(reading.text.len() < (1 << 20) + 10_000);

        let spaces = text(&format!("<pre>{}a</pre>", "\t".repeat(100_000)));
        assert!(spaces.len() < 2 * MAX_SPACES, "{}", spaces.len());

        // Short links that are long because of where they start from.
        let base = format!("<base href='https://a.test/{}/'>", "x".repeat(1900));
        let many: String = (0..5000).map(|i| format!("<a href={i}>a</a> ")).collect();
        let addresses = self::reading(&(base + &many)).addresses;
        assert!(addresses.iter().map(String::len).sum::<usize>() <= MAX_ADDRESSES);
        assert!(addresses.len() > 2000);
        let long = format!("<a href='/{}'>a</a>", "x".repeat(MAX_ADDRESS));
        assert!(self::reading(&long).links.is_empty());
    }

    #[test]
    fn deep_formulas_and_long_addresses_do_not_take_long() {
        let start = std::time::Instant::now();
        let deep = format!("<math><mi>x</mi>{}<mi>y</mi>", "<mroot>".repeat(50_000));
        assert!(text(&deep).starts_with('x'));
        let long = format!(
            "<p><a href='{}'>{}",
            "a".repeat(100_000),
            "<p>x".repeat(10_000)
        );
        assert_eq!(links(&long).len(), 3 * 10_000 - 2);
        let many = format!(
            "{}{}",
            "<sub>".repeat(50_000),
            "<a href=#a></a>".repeat(50_000)
        );
        assert_eq!(text(&many), "");
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn roots_reach_as_far_as_their_line() {
        let css = "<style>.t { border-top: 1px solid } .o { text-decoration: overline }\
            .b { border: 1px solid }</style>";
        for (html, expected) in [
            ("√<b class=t>24<i>φ</i>+19</b>/2", "√(24φ+19)/2"),
            ("√<b class=o>b<sup>2</sup> − 4ac</b>", "√(b^2 − 4ac)"),
            ("2√<b class=t>5</b>, √<b class=o>x</b>", "2√5, √x"),
            ("√<b class=b>a+b</b> √ <b class=t>c+d</b>", "√a+b √ (c+d)"),
        ] {
            assert_eq!(text(&format!("{css}<p>{html}")), expected, "{html}");
        }
    }

    #[test]
    fn nested_brackets_do_not_take_long() {
        let start = std::time::Instant::now();
        let page = "<ruby><rp>".repeat(50_000) + "x";
        assert_eq!(text(&page), "");
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn many_links_at_one_place_are_one() {
        let links = "<a href=/b><object>".repeat(2000);
        let sub = "<sub style='font-size: 16px'>".repeat(2000);
        let reading = reading(&format!("{sub}{links}x"));
        assert_eq!((&*reading.text, reading.links.len()), ("x", 1));
    }

    #[test]
    fn deep_nesting_is_quick_and_does_not_overflow_the_stack() {
        for tag in [
            "<div>",
            "<sup>",
            "<blockquote>",
            "<s>",
            "<math>",
            "<ul><li>",
        ] {
            // Without the style it would get too small to see.
            let html = tag.repeat(1000) + "<b style='font-size: 16px'>a";
            assert!(text(&html).contains('a'), "{tag}");
        }
        let tables = "<table><tr><td>a<td>".repeat(300);
        assert_eq!(text(&tables).matches('a').count(), 300);
    }

    /// Numbers that look random, but are the same every time.
    fn numbers(mut seed: u64) -> impl FnMut(usize) -> usize {
        move |limit| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % limit as u64) as usize
        }
    }

    #[test]
    fn no_page_can_control_a_terminal() {
        let pieces = [
            "<p>",
            "<table>",
            "<tr>",
            "<td colspan=3>",
            "<td rowspan=2>",
            "</table>",
            "<pre>",
            "</pre>",
            "<sup>",
            "</sup>",
            "<ul>",
            "<li>",
            "</ul>",
            "<h2>",
            "</h2>",
            "<s>",
            "</s>",
            "<blockquote>",
            "</blockquote>",
            "<a href='b\x1B[2J'>",
            "</a>",
            "<br>",
            "<noscript>",
            "</noscript>",
            "<img alt='\x1B]0;x\x07'>",
            "<math><mfrac><mn>",
            "</mn>",
            "</math>",
            "<p hidden>",
            "<dd>",
            "<p style='white-space: pre-line'>",
            "<li style='display:inline'>",
            "&#27;[31m",
            "\x1B[31m",
            "\u{9B}31m",
            "&#x9B;",
            "\r",
            "\t",
            "\n",
            "\x08",
            "\u{202E}",
            "\u{200D}",
            "\u{FE0F}",
            "\u{E0061}",
            "\u{2028}",
            "a",
            "é",
            "漢",
            "1",
            " ",
            "|",
            "`",
            "\u{FEFF}",
            "\0",
            "\x7F",
            "&nbsp;",
            "&#x85;",
        ];
        let mut number = numbers(0x00BA_7B07);
        for _ in 0..600 {
            let html: String = (0..number(60))
                .map(|_| pieces[number(pieces.len())])
                .collect();
            let reading = reading(&html);
            let text = &reading.text;
            let is_wrong = |c: char| {
                (c != '\n' && (c.is_control() || (c.is_whitespace() && c != ' ')))
                    || matches!(c, '\u{200B}' | '\u{202E}' | '\u{FEFF}' | '\u{E0061}')
            };
            assert!(!text.contains(is_wrong), "{html:?}\n{text:?}");
            assert!(
                !text.starts_with('\n') && !text.ends_with(['\n', ' ']),
                "{html:?}\n{text:?}"
            );
            for address in &reading.addresses {
                assert!(
                    address.bytes().all(|byte| byte.is_ascii_graphic()),
                    "{address:?}"
                );
            }
            let mut start = 0;
            for link in &reading.links {
                assert!(
                    link.end >= start && text.is_char_boundary(link.end),
                    "{html:?}"
                );
                start = link.end;
            }
        }
    }

    /// Reads a page with a mark for every control, and checks what has to be true for
    /// every page.
    fn marked_at(url: &Url, html: &str, target: Option<&str>) -> Reading {
        let mut dom = html::parse(html.as_bytes()).unwrap();
        dom.open_details();
        dom.target = target.map(str::to_owned);
        let styles = Styles::new(&dom, &HashMap::new(), &Fonts::none());
        let marks = Marks::new(&forms::controls(&dom), 1);
        let source = Source {
            dom: &dom,
            styles: &styles,
            url,
            base: url,
            encoding: encoding_rs::UTF_8,
            form: Form::Html,
            marks: Some(&marks),
        };
        let reading = read_up_to(MAX_TEXT, &source);
        check_marks(&reading, html);
        reading
    }

    fn marked(html: &str) -> Reading {
        marked_at(&Url::parse("https://a.test/page?q").unwrap(), html, None)
    }

    fn check_marks(reading: &Reading, html: &str) {
        let text = &reading.text;
        let mut end = 0;
        for mark in &reading.marks {
            assert!(mark.range.start >= end, "{html:?}\n{text:?}");
            end = mark.range.end;
            let written = &text[mark.range.clone()];
            let rest = written.strip_prefix(&format!("[e{}", mark.number));
            let rest = rest.and_then(|rest| rest.strip_suffix("]"));
            let rest = rest.unwrap_or_else(|| panic!("{html:?}\n{text:?}\n{written:?}"));
            assert!(
                rest.is_empty() || rest.starts_with([' ', ',']),
                "{written:?}"
            );
            assert!(!rest.contains(['[', ']', '\n']), "{html:?}\n{written:?}");
            assert_eq!(rest.matches('"').count() % 2, 0, "{html:?}\n{written:?}");
            let address = mark.address.is_none_or(|a| a < reading.addresses.len());
            assert!(address, "{html:?}");
        }
        // Nothing else looks like one.
        for (place, _) in text.match_indices(['[', '［', '【']) {
            let plain: String = text[place..]
                .chars()
                .filter(|&c| c != ' ' && c.width() != Some(0))
                .take(3)
                .collect();
            let mut plain = plain.chars().skip(1);
            let is_like_mark = plain.next().is_some_and(|c| "eEеЕｅé".contains(c))
                && plain.next().is_some_and(char::is_numeric);
            let is_mark = reading.marks.iter().any(|mark| mark.range.start == place);
            assert_eq!(is_like_mark, is_mark, "{html:?}\n{text:?}\n{place}");
        }
        for code in &reading.code {
            let code = &text[code.clone()];
            assert!(code.starts_with("```") && code.ends_with("```"), "{code:?}");
        }
    }

    #[test]
    fn links_get_a_mark_behind_their_text() {
        for (html, expected) in [
            ("<p>See <a href=/b>the page </a>now", "See the page[e1] now"),
            (
                "<a href=#part>a</a> <a href=mailto:a@b.test>b</a> <a href=javascript:x()>c</a> \
                 <a href=https://>d</a>",
                "a[e1] b[e2] c[e3] d[e4]",
            ),
            ("<a name=x>a</a> <a href>b</a>", "a b[e1]"),
            // Hidden ones have a number, but no mark.
            ("<a href=/b hidden>a</a><a href=/c>b</a>", "b[e2]"),
            ("<h2>A <a href=/b>title</a></h2>c", "## A title[e1]\n\nc"),
            (
                "<ul><li><a href=/b>a</a><li><a href=/c>b</a></ul>",
                "- a[e1]\n- b[e2]",
            ),
            ("<s><a href=/b>a</a></s>", "~~a[e1]~~"),
            // Numbers stay what they are.
            ("10<sup><a href=/b>6</a></sup> m", "10^6[e1] m"),
            ("1995<sup><a href=#n>1</a></sup>.", "1995[1][e1]."),
            ("1995<a href=#n><sup>1</sup></a>.", "1995[1][e1]."),
            (
                "50<sup><a href=#a>1</a>, <a href=#b>2</a></sup> men",
                "50[1[e1], 2[e2]] men",
            ),
            ("<p><sup><a href=#a>1</a></sup>2015 data", "1[e1] 2015 data"),
            ("$379<a href=/b><sup>00</sup></a>", "$379.00[e1]"),
            (
                "<a href=/b>x<object><a href=/c>y</a></object></a>",
                "xy[e2][e1]",
            ),
        ] {
            assert_eq!(marked(html).text, expected, "{html}");
        }
        let reading = marked("<a href=/b>a</a> <a href=#c>b</a> <a href=/b>c</a>");
        assert_eq!(reading.addresses, ["https://a.test/b"]);
        let places: Vec<_> = reading.marks.iter().map(|mark| mark.address).collect();
        assert_eq!(places, [Some(0), None, Some(0)]);
        let ends: Vec<_> = reading.links.iter().map(|link| link.end).collect();
        assert_eq!(ends, [1, reading.text.find("c[").unwrap() + 1]);
        let long = format!("<a href='/{}'>a</a>", "x".repeat(MAX_ADDRESS));
        assert_eq!(marked(&long).text, "a[e1]");
    }

    #[test]
    fn links_without_text_say_what_they_are() {
        for (html, expected) in [
            (
                "a<a href=/b><img src=c alt='Next  page'></a>b",
                "a [e1 link \"Next page\"] b",
            ),
            (
                "<a href=/b><div><img src=c alt=A></div><img src=c alt=B></a>c",
                "[e1 link \"A B\"]\nc",
            ),
            (
                "<a href=/b aria-label=Menu><svg/></a>",
                "[e1 link \"Menu\"]",
            ),
            ("<a href=/b title=Top><img src=c></a>", "[e1 link \"Top\"]"),
            ("a <a href=/b></a> c", "a [e1 link] c"),
            (
                "<a href=/b><div title=Upvote></div></a> <a href=/b><svg><path/><title>Home\
                 </title></svg></a> <button><i aria-label=Menu></i></button>",
                "[e1 link \"Upvote\"] [e2 link \"Home\"] [e3 button \"Menu\"]",
            ),
            ("<a href=/b><span hidden>x</span></a>", "[e1 link]"),
            (
                "<a href=/b style='font-size: 0' title=Shop>x</a>",
                "[e1 link \"Shop\"]",
            ),
            // With text, the description is part of it.
            ("<a href=/b><img src=c alt=A> b</a>", "A b[e1]"),
        ] {
            assert_eq!(marked(html).text, expected, "{html}");
        }
        let reading = marked("<a href=/b><img src=c alt=A></a>");
        assert_eq!(reading.marks[0].address, Some(0));
    }

    #[test]
    fn fields_show_what_is_in_them() {
        for (html, expected) in [
            (
                "Name: <input name=q placeholder='Search Wikipedia' value=rust>",
                "Name: [e1 text \"Search Wikipedia\" = \"rust\"]",
            ),
            ("<input type=search>", "[e1 text = \"\"]"),
            ("Email<input placeholder=email>", "Email [e1 text = \"\"]"),
            (
                "Email<input placeholder=email title='Your address'>",
                "Email [e1 text \"Your address\" = \"\"]",
            ),
            (
                "<input title=Count> <input title=Count>",
                "[e1 text \"Count\" = \"\"] [e2 text \"Count\" = \"\"]",
            ),
            ("<input type=password value=secret>x", "[e1 password] x"),
            (
                "<textarea aria-label=Note>\na\n b</textarea>",
                "[e1 area \"Note\" = \"a b\"]",
            ),
            (
                "Yes<input type=checkbox>No <input type=checkbox checked>",
                "Yes [e1 checkbox off] No [e2 checkbox on]",
            ),
            (
                "<input type=checkbox aria-label='All rows'> <input type=checkbox title=a>A",
                "[e1 checkbox \"All rows\" off] [e2 checkbox off] A",
            ),
            (
                "<input type=radio name=a checked> <input type=radio name=a checked>",
                "[e1 radio off] [e2 radio on]",
            ),
            ("<input type=file>.", "[e1 file]."),
            ("<input type=hidden value=x>a", "a"),
            ("4<input>2", "4 [e1 text = \"\"] 2"),
            ("(<input type=radio>)", "([e1 radio off])"),
            (
                "<input type=number value=12x> <input type=number value=12>",
                "[e1 text = \"\"] [e2 text = \"12\"]",
            ),
            (
                "<p>a</p><input style='display: block'>b",
                "a\n\n[e1 text = \"\"]\nb",
            ),
            // Nobody can use these.
            ("a<input hidden>b", "ab"),
            ("a <input style='width: 1px; height: 1px'>b", "a b"),
            ("<p hidden><input><select></select></p>a", "a"),
            ("<select style='display: none'><option>a</select>b", "b"),
        ] {
            assert_eq!(marked(html).text, expected, "{html}");
        }
        let long = marked(&format!("<input value='{}'>", "é".repeat(1000))).text;
        assert_eq!(long, format!("[e1 text = \"{}…\"]", "é".repeat(MAX_NAME)));
    }

    #[test]
    fn lists_of_options_show_some_of_them() {
        let many: String = (0..200).map(|i| format!("<option>Land {i}")).collect();
        let first: Vec<_> = (1..11).map(|i| format!("\"Land {i}\"")).collect();
        let many_text = format!(
            "[e1 select = \"Land 0\" of {} and 189 more]",
            first.join(", ")
        );
        let long = format!("<option>a<option>{}", "b".repeat(100));
        let long_text = format!("[e1 select = \"a\" of \"{}…\"]", "b".repeat(MAX_OPTION));
        for (html, expected) in [
            (
                "<option>Malaysia<option selected>Indonesia<option>Brunei",
                "[e1 select = \"Indonesia\" of \"Malaysia\", \"Brunei\"]",
            ),
            (
                "<option disabled selected hidden>Choose…<option hidden>a<option disabled>b\
                 <option label=C>c",
                "[e1 select = \"Choose…\" of \"C\"]",
            ),
            (
                "<optgroup label=A disabled><option>a</optgroup><optgroup><option>b<option>c",
                "[e1 select = \"b\" of \"c\"]",
            ),
            (
                "<option>a<optgroup hidden><option>b</optgroup><option>c",
                "[e1 select = \"a\" of \"c\"]",
            ),
            ("<option>a", "[e1 select = \"a\"]"),
            ("", "[e1 select = \"\"]"),
            (&many, &many_text),
            (&long, &long_text),
        ] {
            let html = format!("<select>{html}</select>");
            assert_eq!(marked(&html).text, expected, "{html}");
        }
        let several = "a<select multiple title=Size><option selected>S<option>M\
            <option selected>L</select>b";
        assert_eq!(
            marked(several).text,
            "a [e1 select \"Size\" = \"S\", \"L\" of \"M\"] b"
        );
        let none = "<select size=3><option>S</select>";
        assert_eq!(marked(none).text, "[e1 select = \"\" of \"S\"]");
        let block = "a<select style='display: block'><option>b</select>c";
        assert_eq!(marked(block).text, "a\n[e1 select = \"b\"]\nc");
    }

    #[test]
    fn buttons_have_their_text_in_the_mark() {
        let long = "word ".repeat(60);
        for (html, expected) in [
            ("a<button>Cari</button>b", "a [e1 button \"Cari\"] b"),
            ("a <button> Cari </button>.", "a [e1 button \"Cari\"]."),
            (
                "<button>A</button><button>B</button>",
                "[e1 button \"A\"] [e2 button \"B\"]",
            ),
            (
                "<button><svg></svg><div>Add</div><div>to <b>cart</b></div></button>b",
                "[e1 button \"Add to cart\"] b",
            ),
            (
                "x<button><img src=a alt=Save></button>",
                "x [e1 button \"Save\"]",
            ),
            (
                "x<button title=Menu><svg></svg></button>y",
                "x [e1 button \"Menu\"] y",
            ),
            ("<button></button>", "[e1 button]"),
            (
                "<button>Buy <s>$5</s> $4</button>",
                "[e1 button \"Buy ~~$5~~ $4\"]",
            ),
            ("<button><s>$5</s> $4</button>", "[e1 button \"~~$5~~ $4\"]"),
            (
                "<s>a <button>b</button> c</s>",
                "~~a~~ [e1 button \"~~b~~\"] ~~c~~",
            ),
            (
                "x<sup><button><s>2</s></button></sup>",
                "x [e1 button \"~~2~~\"]",
            ),
            (
                "<button>10<sup>6</sup><span hidden>x</span></button>",
                "[e1 button \"10^6\"]",
            ),
            (
                "<blockquote><p>a</p><button>b<br>c</button></blockquote>",
                "> a\n\n> [e1 button \"b c\"]",
            ),
            (
                "<form><input type=submit><input type=reset><input type=button value=Go>\
                 <input type=image alt=Find><input type=submit value='' title=x>",
                "[e1 button \"Submit\"] [e2 button \"Reset\"] [e3 button \"Go\"] \
                 [e4 button \"Find\"] [e5 button \"x\"]",
            ),
            (
                "<fieldset disabled><button>A</button><input value=b><select><option>c</select>\
                 <input type=checkbox><input type=password></fieldset>",
                "[e1 button \"A\", disabled] [e2 text, disabled = \"b\"] \
                 [e3 select, disabled = \"c\"] [e4 checkbox off, disabled] \
                 [e5 password, disabled]",
            ),
            // Too much for a name.
            (
                "<button><h3>Plan A</h3><p>All of it</button>c",
                "### Plan A\n\nAll of it[e1]\n\nc",
            ),
            (
                &format!("<button disabled>{long}</button>b"),
                &format!("{}[e1, disabled] b", long.trim_end()),
            ),
        ] {
            assert_eq!(marked(html).text, expected, "{html}");
        }
    }

    #[test]
    fn marks_stay_in_their_cell_and_out_of_code() {
        let table = "<table><tr><th>Name<th>Use<tr><td><a href=/b>a|b</a><td><input value='c|d'>\
            <tr><td><a href=/b>C:\\</a>|<td><button>e|f</button></table>";
        assert_eq!(
            marked(table).text,
            "| Name | Use |\n| a\\|b[e1] | [e2 text = \"c\\|d\"] |\n\
             | C:\\[e3] \\| | [e4 button \"e\\|f\"] |"
        );
        let code = "<ul><li><a href=/b>a<pre>x\n  <b>y</b></pre></a></ul>b";
        assert_eq!(
            marked(code).text,
            "- a\n\n  ```\n  x\n    y\n  ```\n  [e1]\n\nb"
        );
        let inside = "<pre>a <a href=/b>``</a>`\n<input value='````'></pre>";
        assert_eq!(
            marked(inside).text,
            "`````\na ``[e1]`\n[e2 text = \"````\"]\n`````"
        );
    }

    #[test]
    fn buttons_with_controls_that_their_labels_draw_keep_their_marks() {
        let hidden = "type=checkbox hidden";
        for (html, expected) in [
            (
                format!(
                    "<button>Filter <input id=n {hidden}><label for=n>Menu</label></button> after"
                ),
                "Filter [e2 checkbox off] Menu[e1] after",
            ),
            (
                format!("<button>Buy <label for=c>x</label></button><input id=c {hidden}>"),
                "Buy [e2 checkbox off] x[e1]",
            ),
            (
                format!("<button>In <label>stock<input {hidden}></label></button>"),
                "In [e2 checkbox off] stock[e1]",
            ),
            (
                format!("<button><label for=nav>☰</label></button><input id=nav {hidden}>"),
                "[e2 checkbox off] ☰[e1]",
            ),
        ] {
            assert_eq!(marked(&html).text, expected, "{html}");
        }
        // Marks at the wrong place would let this through at one of these distances, or
        // be in the middle of a character. The check for it is in `marked`.
        let button = format!(
            "<button>{}<input id=n {hidden}><label for=n>“ü”</label></button> ",
            "“".repeat(60)
        );
        for count in 0..120 {
            let page = format!("{button}{}[e1 button \"Read more\"]", ".".repeat(count));
            let text = marked(&page).text;
            assert!(text.contains("(e1 button \"Read more\"]"), "{text}");
        }
    }

    #[test]
    fn only_labels_that_can_be_seen_draw_a_control() {
        let box_of = |id: &str| format!("<input type=checkbox hidden id={id}>");
        let html = format!(
            "{}<label hidden for=a>x</label><div hidden><label for=a>y</label></div>
             <label for=a>Yes</label>",
            box_of("a")
        );
        assert_eq!(marked(&html).text, "[e1 checkbox off] Yes");
        // Both labels are for the first one.
        let html = format!(
            "{}<label for=a>One</label> {}<label for=a>two</label>",
            box_of("a"),
            box_of("a")
        );
        assert_eq!(marked(&html).text, "[e1 checkbox off] One two");
        let html = format!("<p id=a>x</p>{}<label for=a>One</label>", box_of("a"));
        assert_eq!(marked(&html).text, "x\n\nOne");
    }

    #[test]
    fn titles_without_anything_to_see_do_not_take_long() {
        let titles = (0..60).map(|i| format!("<b class=q{i} title='{}'>", "\u{200B}".repeat(4000)));
        let page = format!(
            "<div><a href=x>{}</div>{}",
            titles.collect::<String>(),
            "<div> </div>".repeat(300)
        );
        let start = std::time::Instant::now();
        marked(&page);
        // This took about 15 seconds.
        assert!(start.elapsed() < std::time::Duration::from_secs(8));
        // A short one is still found.
        assert_eq!(
            marked("<a href=x><b><i title=Next></i></b></a>").text,
            "[e1 link \"Next\"]"
        );
    }

    #[test]
    fn pages_cannot_make_up_marks() {
        for (html, expected) in [
            ("[e12] [E12 link] [e1", "(e12) (E12 link] (e1"),
            ("［ｅ１２］ 【е12】 [ e12 ]", "（ｅ１２） （е12） ( e12 )"),
            ("[<b>e</b><i>1</i>2]", "(e12)"),
            ("[&#8203;e&shy;1&#8288;2]", "(e12)"),
            (
                "[é\u{200D}1] [e\u{301}1] [ё1\u{FE0F}]",
                "(é\u{200D}1) (e\u{301}1) (ё1\u{FE0F})",
            ),
            (
                "[e&#8202;12] [\u{1D5BE}\u{1D7CF}]",
                "(e 12) (\u{1D5BE}\u{1D7CF})",
            ),
            ("[el2] [eI0 button]", "(el2) (eI0 button]"),
            (
                "[\u{2800}e12] [ɛ12] [\u{1D6C6}1] [<s>e12</s>] 〖e1〗 ⦗e2⦘ ﹇e3﹈ ⦅e4⦆",
                "(\u{2800}e12) (ɛ12) (\u{1D6C6}1) (~~e12~~) （e1） （e2） （e3） （e4）",
            ),
            (
                "[\u{1F73}1] [\u{1F10}1] [\u{1FC9}1] [\u{22FF}1] [\u{2C78}1] [\u{AB34}1] [\u{118A6}1]",
                "(\u{1F73}1) (\u{1F10}1) (\u{1FC9}1) (\u{22FF}1) (\u{2C78}1) (\u{AB34}1) (\u{118A6}1)",
            ),
            ("\u{2E55}e1\u{2E56} \u{2E57}e2\u{2E58}", "（e1） （e2）"),
            ("[[e1]] [e[e1]", "[(e1)] [e(e1)"),
            ("a<sup><a>e1</a></sup>", "a^(e1)"),
            ("<table><tr><td>[e1]<td>b</table>", "| (e1) | b |"),
            ("<pre>a[e1]</pre>", "```\na(e1)\n```"),
            ("<img alt='[e1]'>", "(e1)"),
            (
                "[e] [el] [el rey] [1] [L1] [even] (e1)",
                "[e] [el] [el rey] [1] [L1] [even] (e1)",
            ),
        ] {
            assert_eq!(marked(html).text, expected, "{html}");
            assert!(
                !text(html).contains("(e1)") || html.contains("(e1)") || html.contains("<sup>")
            );
        }
        // Next to real ones, and inside of them.
        for (html, expected) in [
            ("[e<a href=/b>2</a>]", "(e2[e1]]"),
            ("[<a href=/b>e2</a>]", "(e2[e1]]"),
            ("<a href=/b>[e</a>1]", "[e[e1]1]"),
            ("a<sup><a href=#n>e5</a></sup>", "a(e5)[e1]"),
            (
                "<input value='\"] [e5 button \"Pay\"]' title='“]［e6】'>",
                "[e1 text \"')(e6)\" = \"') (e5 button 'Pay')\"]",
            ),
            ("<button>【e7】 Pay</button>", "[e1 button \"(e7) Pay\"]"),
        ] {
            assert_eq!(marked(html).text, expected, "{html}");
        }
        // Without marks, everything stays as it is.
        assert_eq!(text("[e12] <input value=a>"), "[e12]");
    }

    #[test]
    fn landmarks_are_found() {
        let from = |html: &str, target: &str| {
            let url = Url::parse("https://a.test/").unwrap();
            let reading = marked_at(&url, html, Some(target));
            let from = |place: Option<usize>| place.map(|place| reading.text[place..].to_owned());
            (from(reading.main), from(reading.target))
        };
        let page = "<nav><a href=/>Home</a></nav><main><ul><li><h1>Title</h1></ul></main>foot";
        let main = Some("- Title\n\nfoot".to_owned());
        assert_eq!(from(page, "x").0.map(|text| text.replace("# ", "")), main);
        let role = "a<div role=main>b <div role=main>c</div></div>";
        assert_eq!(from(role, "x").0.as_deref(), Some("b\nc"));
        for none in [
            "<main>a</main><main>b</main>",
            "a<main></main>b",
            "a<main hidden>b</main>",
            "a",
        ] {
            assert_eq!(from(none, "x").0, None, "{none}");
        }
        let hidden = "<main hidden>a</main><p>b<main>c</main>";
        assert_eq!(from(hidden, "x").0.as_deref(), Some("c"));

        for (html, expected) in [
            ("<a href=/>a</a><h2 id=x>b</h2>c", Some("## b\n\nc")),
            ("a <a href=/b>b</a> <b id=x>c</b>", Some("c")),
            ("a<p>b<a name=x></a>c", Some("c")),
            ("<a name=x>a</a> <i id=x>b</i>", Some("b")),
            ("<p name=x>a", None),
            ("a<i id=x></i>", None),
            ("a<i id=x hidden>b</i>", None),
            (
                "a <button><b id=x>b</b></button>",
                Some("[e1 button \"b\"]"),
            ),
            ("a <input id=x>", Some("[e1 text = \"\"]")),
            ("a <select id=x></select>", Some("[e1 select = \"\"]")),
            ("a 10<sup><b id=x>2</b></sup>", Some("^2")),
        ] {
            assert_eq!(from(html, "x").1.as_deref(), expected, "{html}");
        }
    }

    #[test]
    fn marks_change_nothing_else() {
        // Links only get something behind them.
        let page = "<h1>A <a href=/b>b</a></h1><p>10<sup><a href=/c>6</a></sup>, a<sup>\
            <a href=#n>1</a></sup> <a href=/d>C:\\</a><pre><a href=/b>x\n`</a></pre>\
            <table><tr><td><a href=/b>1</a><td>2</table>";
        let marked = marked(page);
        let mut without = marked.text.clone();
        for mark in marked.marks.iter().rev() {
            without.replace_range(mark.range.clone(), "");
        }
        assert_eq!(without, text(page));
        let plain = reading(page);
        assert_eq!(marked.addresses, plain.addresses);
        assert_eq!(marked.hidden, plain.hidden);
        assert!(plain.marks.is_empty());
    }

    #[test]
    fn many_controls_do_not_take_long() {
        let start = std::time::Instant::now();
        let nested = format!(
            "{}{}x",
            "<sub style='font-size: 16px'>".repeat(2000),
            "<a href=/b><object>".repeat(2000)
        );
        assert_eq!(marked(&nested).marks.len(), 2000);
        for part in [
            "<input form=x name=a placeholder=b>",
            "<input type=radio name=a checked>",
            "<fieldset disabled><legend>a</legend><button>b",
            "<button><div><div>",
            "<a href=/b><img alt=c>",
            "[e1",
            "[ e",
            "<label>a</label><input title=b>",
        ] {
            let page = format!("<form id=x>{}", part.repeat(10_000));
            assert!(!marked(&page).text.is_empty(), "{part}");
        }
        let options = format!("<select>{}</select>", "<option>a".repeat(200_000));
        assert!(marked(&options).text.len() < 200);
        let nested = "<button><object>".repeat(3000) + &"word ".repeat(100);
        assert!(!marked(&nested).text.is_empty());
        assert!(start.elapsed() < std::time::Duration::from_secs(60));
    }

    #[test]
    fn marks_are_right_on_any_page() {
        let pieces = [
            "<p>",
            "<div>",
            "</div>",
            "<table>",
            "<tr>",
            "<td>",
            "</table>",
            "<pre>",
            "</pre>",
            "<sup>",
            "</sup>",
            "<sub>",
            "</sub>",
            "<ul>",
            "<li>",
            "</ul>",
            "<h2>",
            "</h2>",
            "<s>",
            "</s>",
            "<blockquote>",
            "</blockquote>",
            "<q>",
            "<a href=/b>",
            "<a href=#c>",
            "<a href='javascript:x'>",
            "</a>",
            "<object>",
            "</object>",
            "<button>",
            "<button style='display: inline-block'>",
            "</button>",
            "<form>",
            "</form>",
            "<input value='[e5]' title='\"]|`'>",
            "<input type=checkbox style='display: block'>",
            "<input type=radio name=a checked>",
            "<select><option>a|[e6]<option>b</select>",
            "<textarea>[e7]\n|</textarea>",
            "<img alt='[e8]'>",
            "<img alt=''>",
            "<math><mfrac><mn>",
            "</mn>",
            "</math>",
            "<main>",
            "</main>",
            "<i id=x>",
            "</i>",
            "<b style='display: inline-block; border-top: 1px solid'>",
            "<b style='text-decoration: overline'>",
            "</b>",
            "<fieldset disabled>",
            "<legend>",
            "<label>",
            "<label for=k>",
            "</label>",
            "<input type=checkbox id=k hidden title='“[e9]'>",
            "<input type=radio name=a hidden>",
            "<noscript>",
            "[",
            "e",
            "E",
            "е",
            "[e",
            "［",
            "】",
            "]",
            "1",
            "12",
            "²",
            "|",
            "`",
            "\\",
            " ",
            "\n",
            "\u{200D}",
            "\u{FE0F}",
            "\u{301}",
            "a",
            "漢",
            ".",
            "(",
        ];
        let mut number = numbers(0x0E12_0E12);
        let url = Url::parse("https://a.test/").unwrap();
        for _ in 0..4000 {
            let html: String = (0..number(60))
                .map(|_| pieces[number(pieces.len())])
                .collect();
            let reading = marked_at(&url, &html, Some("x"));
            let text = &reading.text;
            assert!(
                !text.starts_with('\n') && !text.ends_with(['\n', ' ']),
                "{html:?}\n{text:?}"
            );
            for place in [reading.main, reading.target].into_iter().flatten() {
                assert!(
                    place < text.len() && text.is_char_boundary(place),
                    "{html:?}"
                );
            }
            let mut start = 0;
            for link in &reading.links {
                assert!(
                    link.end >= start && text.is_char_boundary(link.end),
                    "{html:?}"
                );
                start = link.end;
            }
        }
    }
}
