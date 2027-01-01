//! Turns HTML into a [`Dom`], using html5ever for the parsing rules.

use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::io::{self, Read};

use html5ever::interface::{
    AppendNode, AppendText, ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink,
};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{Attribute, LocalName, Namespace, ParseOpts, QualName, parse_document};

use crate::dom::{Dom, Element, NodeData, NodeId};

/// Parses a whole document. The input is read in pieces and treated as UTF-8;
/// like in every browser, malformed HTML is repaired rather than rejected.
pub fn parse(mut input: impl Read) -> io::Result<Dom> {
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            // There is no JavaScript yet, so <noscript> has to be shown.
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    parse_document(Sink::default(), options)
        .from_utf8()
        .read_from(&mut input)
}

/// Receives tree operations from the parser.
#[derive(Default)]
struct Sink {
    dom: RefCell<Dom>,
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
        self.dom
            .borrow_mut()
            .create(NodeData::Element(Element { name, attributes }))
    }

    fn create_comment(&self, _text: StrTendril) -> NodeId {
        self.dom.borrow_mut().create(NodeData::Comment)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> NodeId {
        self.dom.borrow_mut().create(NodeData::Comment)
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
            for attribute in attributes {
                if !element.attributes.iter().any(|a| a.name == attribute.name) {
                    element.attributes.push(attribute);
                }
            }
        }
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
