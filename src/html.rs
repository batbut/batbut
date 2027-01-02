//! Turns HTML into a [`Dom`], using html5ever for the parsing rules.

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashSet;
use std::io::{self, Read};
use std::time::{Duration, Instant};

use html5ever::interface::{
    AppendNode, AppendText, ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink,
};
use html5ever::tendril::fmt::UTF8;
use html5ever::tendril::stream::Utf8LossyDecoder;
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tokenizer::{BufferQueue, Token, TokenSink, TokenSinkResult, Tokenizer};
use html5ever::tree_builder::{TreeBuilder, TreeBuilderOpts};
use html5ever::{Attribute, LocalName, Namespace, QualName, TokenizerResult};

use crate::dom::{Dom, Element, NodeData, NodeId};

/// Most nodes and attributes a document can have; the rest of it is left out. The
/// parser opens unclosed formatting tags again in every paragraph, so a file of
/// 50 KB could otherwise ask for gigabytes.
const MAX_PARTS: usize = 2_000_000;
/// Longest time for putting together a document, which also leaves out the rest. For
/// many tags the parser goes through everything that is still open, so 1 MB of
/// unclosed tags would otherwise take an hour. It needs a second for 8 MB of short
/// paragraphs.
const MAX_TIME: Duration = Duration::from_secs(10);
/// How many tags or pieces of text to handle before looking at the clock.
const TOKENS_PER_LOOK: u32 = 32;

/// Parses a whole document. The input is read in pieces and treated as UTF-8;
/// like in every browser, malformed HTML is repaired rather than rejected.
pub fn parse(input: impl Read) -> io::Result<Dom> {
    parse_up_to(MAX_PARTS, MAX_TIME, input)
}

fn parse_up_to(max_parts: usize, max_time: Duration, mut input: impl Read) -> io::Result<Dom> {
    let options = TreeBuilderOpts {
        // There is no JavaScript yet, so <noscript> has to be shown.
        scripting_enabled: false,
        ..Default::default()
    };
    let builder = Limited {
        builder: TreeBuilder::new(Sink::default(), options),
        max_parts,
        deadline: Instant::now() + max_time,
        tokens: Cell::new(0),
        is_late: Cell::new(false),
    };
    let parser = Parser {
        tokenizer: Tokenizer::new(builder, Default::default()),
        input: BufferQueue::default(),
    };
    Utf8LossyDecoder::new(parser).read_from(&mut input)
}

/// Like the parser of html5ever, but with a limit.
struct Parser {
    tokenizer: Tokenizer<Limited>,
    input: BufferQueue,
}

impl TendrilSink<UTF8> for Parser {
    type Output = Dom;

    fn process(&mut self, text: StrTendril) {
        // The attributes of one tag can already take long, and do not get to the
        // tree before the tag ends.
        self.tokenizer.sink.look_at_clock();
        if self.tokenizer.sink.is_full() {
            return;
        }
        self.input.push_back(text);
        // It also stops after every script, for browsers that run them.
        while !matches!(self.tokenizer.feed(&self.input), TokenizerResult::Done) {}
    }

    fn error(&mut self, _message: Cow<'static, str>) {}

    fn finish(self) -> Dom {
        self.tokenizer.end();
        let is_cut = self.tokenizer.sink.is_full();
        let mut dom = self.tokenizer.sink.builder.sink.finish();
        dom.is_cut = is_cut;
        dom
    }
}

/// Builds the tree until the document has too many parts or takes too much work.
/// One tag can add as many parts as there already are, so this looks at every one.
struct Limited {
    builder: TreeBuilder<NodeId, Sink>,
    max_parts: usize,
    deadline: Instant,
    tokens: Cell<u32>,
    is_late: Cell<bool>,
}

impl Limited {
    fn look_at_clock(&self) {
        if Instant::now() > self.deadline {
            self.is_late.set(true);
        }
    }

    fn is_full(&self) -> bool {
        self.is_late.get() || self.builder.sink.parts.get() >= self.max_parts
    }
}

impl TokenSink for Limited {
    type Handle = NodeId;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<NodeId> {
        if self.is_full() && !matches!(token, Token::EOFToken) {
            return TokenSinkResult::Continue;
        }
        self.tokens.set(self.tokens.get().wrapping_add(1));
        if self.tokens.get().is_multiple_of(TOKENS_PER_LOOK) {
            self.look_at_clock();
        }
        self.builder.process_token(token, line)
    }

    fn end(&self) {
        self.builder.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.builder
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

/// Receives tree operations from the parser.
#[derive(Default)]
struct Sink {
    dom: RefCell<Dom>,
    /// Nodes and attributes made so far.
    parts: Cell<usize>,
}

impl Sink {
    fn create(&self, data: NodeData) -> NodeId {
        let attributes = match &data {
            NodeData::Element(element) => element.attributes.len(),
            _ => 0,
        };
        self.parts.set(self.parts.get() + 1 + attributes);
        self.dom.borrow_mut().create(data)
    }
}

#[derive(Debug)]
struct Name<'a>(Ref<'a, QualName>);

impl ElemName for Name<'_> {
    fn ns(&self) -> &Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

impl TreeSink for Sink {
    type Handle = NodeId;
    type Output = Dom;
    type ElemName<'a> = Name<'a>;

    fn finish(self) -> Dom {
        let mut dom = self.dom.into_inner();
        dom.shrink_to_fit();
        dom
    }

    fn parse_error(&self, _message: Cow<'static, str>) {}

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn get_document(&self) -> NodeId {
        Dom::DOCUMENT
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Name<'a> {
        Name(Ref::map(self.dom.borrow(), |dom| {
            match &dom.node(*target).data {
                NodeData::Element(element) => &element.name,
                other => unreachable!("parser asked for the name of {other:?}"),
            }
        }))
    }

    fn create_element(
        &self,
        name: QualName,
        attributes: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> NodeId {
        self.create(NodeData::Element(Element { name, attributes }))
    }

    fn create_comment(&self, _text: StrTendril) -> NodeId {
        self.create(NodeData::Comment)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> NodeId {
        self.create(NodeData::Comment)
    }

    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        let mut dom = self.dom.borrow_mut();
        match child {
            AppendNode(node) => dom.append(*parent, node),
            AppendText(text) => dom.append_text(*parent, text),
        }
    }

    fn append_before_sibling(&self, sibling: &NodeId, child: NodeOrText<NodeId>) {
        let mut dom = self.dom.borrow_mut();
        match child {
            AppendNode(node) => dom.insert_before(*sibling, node),
            AppendText(text) => dom.insert_text_before(*sibling, text),
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &NodeId,
        previous_element: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        let has_parent = self.dom.borrow().node(*element).parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(previous_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    /// Templates are never rendered, so their contents stay below the
    /// `<template>` element instead of in a separate document fragment.
    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        *target
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        x == y
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attributes: Vec<Attribute>) {
        let mut dom = self.dom.borrow_mut();
        if let NodeData::Element(element) = &mut dom.node_mut(*target).data {
            let old = element.attributes.len();
            // Comparing each with each would take forever if there are many.
            let names: HashSet<_> = element.attributes.iter().map(|a| a.name.clone()).collect();
            let is_new = |attribute: &Attribute| !names.contains(&attribute.name);
            element
                .attributes
                .extend(attributes.into_iter().filter(is_new));
            let added = element.attributes.len() - old;
            self.parts.set(self.parts.get() + added);
        }
    }

    fn associate_with_form(
        &self,
        target: &NodeId,
        form: &NodeId,
        _nodes: (&NodeId, Option<&NodeId>),
    ) {
        self.dom.borrow_mut().set_form(*target, *form);
    }

    fn remove_from_parent(&self, target: &NodeId) {
        self.dom.borrow_mut().detach(*target);
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        let mut dom = self.dom.borrow_mut();
        while let Some(child) = dom.node(*node).first_child {
            dom.append(*new_parent, child);
        }
    }
}

#[cfg(test)]
mod tests {
    use html5ever::{local_name, ns};

    use super::*;

    /// Writes the tree as `name[child child]`, with text in quotes.
    fn outline(dom: &Dom, id: NodeId) -> String {
        let node = dom.node(id);
        let name = match &node.data {
            NodeData::Document => "#document".into(),
            NodeData::Element(element) => element.name.local.to_string(),
            NodeData::Text(text) => return format!("{:?}", &**text),
            NodeData::Comment => return "#comment".into(),
        };
        let mut children = Vec::new();
        let mut child = node.first_child;
        while let Some(id) = child {
            assert_eq!(dom.node(id).previous_sibling.is_none(), children.is_empty());
            children.push(outline(dom, id));
            child = dom.node(id).next_sibling;
        }
        if children.is_empty() {
            name
        } else {
            format!("{name}[{}]", children.join(" "))
        }
    }

    fn body(html: &str) -> String {
        let dom = parse(html.as_bytes()).unwrap();
        let outline = outline(&dom, Dom::DOCUMENT);
        outline
            .strip_prefix("#document[html[head ")
            .and_then(|rest| rest.strip_suffix("]]"))
            .unwrap_or_else(|| panic!("unexpected tree: {outline}"))
            .to_string()
    }

    #[test]
    fn closes_implied_tags() {
        assert_eq!(body("<p>one<p>two"), r#"body[p["one"] p["two"]]"#);
    }

    #[test]
    fn repairs_misnested_formatting() {
        assert_eq!(
            body("<p><b>x<i>y</b>z</i></p>"),
            r#"body[p[b["x" i["y"]] i["z"]]]"#
        );
    }

    #[test]
    fn moves_stray_text_in_front_of_a_table() {
        assert_eq!(
            body("<table>a<tr><td>cell</td></tr>b</table>"),
            r#"body["ab" table[tbody[tr[td["cell"]]]]]"#
        );
    }

    #[test]
    fn decodes_entities_into_one_text_node() {
        assert_eq!(body("a &amp; b &eacute;"), r#"body["a & b é"]"#);
    }

    #[test]
    fn replaces_invalid_utf8() {
        let dom = parse(&b"<title>a\xffb</title>"[..]).unwrap();
        assert_eq!(dom.title().as_deref(), Some("a\u{fffd}b"));
    }

    /// Nodes and attributes in the whole document.
    fn parts(dom: &Dom) -> usize {
        let nodes = std::iter::successors(Some(Dom::DOCUMENT), |&id| dom.next(id, true));
        let parts = nodes.map(|id| match &dom.node(id).data {
            NodeData::Element(element) => 1 + element.attributes.len(),
            _ => 1,
        });
        parts.sum()
    }

    #[test]
    fn reopened_tags_do_not_fill_the_memory() {
        // Every <p> opens all the tags before it again.
        let tags: String = (0..1000).map(|i| format!("<b id={i}>")).collect();
        let attributes: String = (0..3000).map(|i| format!(" a{i}")).collect();
        for open in [tags, format!("<b{attributes}>")] {
            let html = format!("<p>{open}{}", "<p>a".repeat(3000));
            let parts = parts(&parse_up_to(100_000, MAX_TIME, html.as_bytes()).unwrap());
            assert!((100_000..110_000).contains(&parts), "{parts}");
        }
    }

    #[test]
    fn unclosed_tags_do_not_keep_the_parser_busy() {
        let different: String = (0..100_000).map(|i| format!("<b id={i}>")).collect();
        for tags in [
            "<div>".repeat(200_000),
            "<a><div>".repeat(100_000),
            different,
        ] {
            let start = Instant::now();
            let html = format!("first{tags}");
            let dom = parse_up_to(MAX_PARTS, Duration::from_millis(100), html.as_bytes());
            let dom = dom.unwrap();
            // Without the limit it would take minutes.
            assert!(start.elapsed() < Duration::from_secs(10));
            assert!(dom.is_cut && parts(&dom) > 10);
        }
        let attributes: String = (0..200_000).map(|i| format!(" a{i}")).collect();
        // The second one adds to the first.
        let html = format!("<html{attributes}>");
        for html in [
            format!("<p>first<p{attributes}>"),
            html.clone() + &html.replace('a', "b"),
        ] {
            let start = Instant::now();
            let dom = parse_up_to(MAX_PARTS, Duration::from_millis(100), html.as_bytes()).unwrap();
            assert!(start.elapsed() < Duration::from_secs(10));
            assert!(dom.is_cut);
        }
        let sink = Sink::default();
        let attributes = |letter: char| -> Vec<_> {
            let name = |i| QualName::new(None, ns!(), format!("{letter}{i}").into());
            let attribute = |i| Attribute {
                name: name(i),
                value: "".into(),
            };
            (0..50_000).map(attribute).collect()
        };
        let name = QualName::new(None, ns!(html), local_name!("html"));
        let root = sink.create(NodeData::Element(Element {
            name,
            attributes: attributes('a'),
        }));
        let start = Instant::now();
        sink.add_attrs_if_missing(&root, attributes('b'));
        sink.add_attrs_if_missing(&root, attributes('a'));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(sink.parts.get(), 100_001);
        assert!(!parse(&b"<p>a"[..]).unwrap().is_cut);
    }

    #[test]
    fn pieces_do_not_change_the_document() {
        // Longer than one read, with a character and a tag across the border.
        for length in 4080..4100 {
            let text = "a".repeat(length);
            let expected = format!(r#"body[p["{text}é>b" i["c"]]]"#);
            assert_eq!(body(&format!("<p>{text}é>b<i id='>'>c</i>")), expected);
        }
    }

    #[test]
    fn title_collapses_whitespace() {
        let title = |html: &str| parse(html.as_bytes()).unwrap().title();
        assert_eq!(
            title("<title>\n  Hello\n  world </title>").as_deref(),
            Some("Hello world")
        );
        assert_eq!(title("<title> </title>"), None);
        assert_eq!(title("<p>no title"), None);
    }
}
