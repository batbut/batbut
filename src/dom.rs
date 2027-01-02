//! The document tree.
//!
//! Nodes live in one `Vec` and link to each other with 4-byte ids instead of
//! pointers, which keeps them small, close together in memory, and free of
//! reference counting.

use std::num::NonZeroU32;

use html5ever::tendril::StrTendril;
use html5ever::{Attribute, LocalName, QualName, local_name, ns};

/// Longer text continues in another node, because layout stops between nodes. It
/// joins them again, so this cannot be seen.
const MAX_TEXT: usize = 16 << 10;

/// Number of a node in its [`Dom`]. Never zero, so `Option<NodeId>` is 4 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(NonZeroU32);

impl NodeId {
    /// Position in a list with one entry per node.
    pub fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

#[derive(Debug)]
pub struct Node {
    pub data: NodeData,
    pub parent: Option<NodeId>,
    pub previous_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    pub first_child: Option<NodeId>,
    pub last_child: Option<NodeId>,
}

#[derive(Debug)]
pub enum NodeData {
    Document,
    Element(Element),
    Text(StrTendril),
    /// A comment or processing instruction. Nothing reads the contents yet, so
    /// they are not kept.
    Comment,
}

#[derive(Debug)]
pub struct Element {
    pub name: QualName,
    pub attributes: Vec<Attribute>,
}

// Pages easily have tens of thousands of nodes; growing this should be a choice.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Node>() <= 72);

#[derive(Debug)]
pub struct Dom {
    nodes: Vec<Node>,
    /// Whether the end was left out, because the document asks for too much.
    pub is_cut: bool,
    /// The name of the element that the address points to, if it points to one.
    pub target: Option<String>,
    /// Parts of forms and the form that was open when they came, in the order of
    /// their numbers. In old pages with tables, they are often not inside of it.
    forms: Vec<(NodeId, NodeId)>,
}

impl Default for Dom {
    fn default() -> Self {
        let mut dom = Self {
            nodes: Vec::new(),
            is_cut: false,
            target: None,
            forms: Vec::new(),
        };
        dom.create(NodeData::Document);
        dom
    }
}

impl Dom {
    /// The root of every tree.
    pub const DOCUMENT: NodeId = NodeId(NonZeroU32::MIN);

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.index()]
    }

    pub(crate) fn node_mut(&mut self, id: NodeId) -> &mut Node {
        &mut self.nodes[id.index()]
    }

    /// Number of nodes, including ones that are not in the tree.
    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// The node after `id` in document order, going into its children only if
    /// `descend` is set.
    pub fn next(&self, id: NodeId, descend: bool) -> Option<NodeId> {
        if let Some(child) = self.node(id).first_child.filter(|_| descend) {
            return Some(child);
        }
        let mut node = self.node(id);
        while node.next_sibling.is_none() {
            node = self.node(node.parent?);
        }
        node.next_sibling
    }

    /// Like `next`, but only for what is inside `root`. It does not look at what is
    /// around that, which takes long in deeply nested pages.
    pub fn next_inside(&self, root: NodeId, mut id: NodeId, descend: bool) -> Option<NodeId> {
        if let Some(child) = self.node(id).first_child.filter(|_| descend) {
            return Some(child);
        }
        while id != root {
            let node = self.node(id);
            if node.next_sibling.is_some() {
                return node.next_sibling;
            }
            id = node.parent?;
        }
        None
    }

    /// The nodes of the page in document order. What is inside a `<template>` is
    /// only there for scripts, and not part of it.
    pub fn page_nodes(&self) -> impl Iterator<Item = NodeId> {
        std::iter::successors(Some(Self::DOCUMENT), |&id| {
            let is_template = matches!(&self.node(id).data, NodeData::Element(element)
                if element.name.ns == ns!(html) && element.name.local == local_name!("template"));
            self.next(id, !is_template)
        })
    }

    /// Adds a node that is not in the tree yet.
    pub fn create(&mut self, data: NodeData) -> NodeId {
        self.nodes.push(Node {
            data,
            parent: None,
            previous_sibling: None,
            next_sibling: None,
            first_child: None,
            last_child: None,
        });
        let id = u32::try_from(self.nodes.len()).expect("document has more than 2^32 nodes");
        NodeId(NonZeroU32::new(id).expect("a node was just added"))
    }

    /// Moves `child` to the end of `parent`.
    pub fn append(&mut self, parent: NodeId, child: NodeId) {
        self.detach(child);
        let previous = self.node(parent).last_child;
        self.link(parent, previous, child, None);
    }

    /// Moves `child` in front of `sibling`. Does nothing if `sibling` has no parent.
    pub fn insert_before(&mut self, sibling: NodeId, child: NodeId) {
        self.detach(child);
        if let Some(parent) = self.node(sibling).parent {
            let previous = self.node(sibling).previous_sibling;
            self.link(parent, previous, child, Some(sibling));
        }
    }

    /// Adds text to the end of `parent`, extending a text node that is already there.
    pub fn append_text(&mut self, parent: NodeId, text: StrTendril) {
        let previous = self.node(parent).last_child;
        if let Some(text) = self.extend_text(previous, text) {
            let child = self.create(NodeData::Text(text));
            self.append(parent, child);
        }
    }

    /// Adds text in front of `sibling`, extending a text node that is already there.
    pub fn insert_text_before(&mut self, sibling: NodeId, text: StrTendril) {
        let previous = self.node(sibling).previous_sibling;
        if let Some(text) = self.extend_text(previous, text) {
            let child = self.create(NodeData::Text(text));
            self.insert_before(sibling, child);
        }
    }

    /// Remembers that `form` was open when the parser made `part`, which has to be the
    /// newest one.
    pub(crate) fn set_form(&mut self, part: NodeId, form: NodeId) {
        if self.forms.last().is_none_or(|(last, _)| *last < part) {
            self.forms.push((part, form));
        }
    }

    /// The form that was open when the parser made `part`.
    pub(crate) fn form(&self, part: NodeId) -> Option<NodeId> {
        let place = self.forms.binary_search_by_key(&part, |(part, _)| *part);
        place.ok().map(|place| self.forms[place].1)
    }

    /// Changes an attribute, or takes it away if there is no value. Does nothing if
    /// `id` is not an element.
    pub(crate) fn set_attribute(&mut self, id: NodeId, name: &LocalName, value: Option<&str>) {
        let NodeData::Element(element) = &mut self.node_mut(id).data else {
            return;
        };
        let attributes = &mut element.attributes;
        let old = attributes
            .iter()
            .position(|attribute| attribute.name.local == *name);
        match (old, value) {
            (Some(old), Some(value)) => attributes[old].value = StrTendril::from(value),
            (Some(_), None) => attributes.retain(|attribute| attribute.name.local != *name),
            (None, Some(value)) => attributes.push(Attribute {
                name: QualName::new(None, ns!(), name.clone()),
                value: StrTendril::from(value),
            }),
            (None, None) => {}
        }
    }

    /// Replaces everything in `parent` with `text`. The first text that was there is
    /// used again, because the numbers of nodes follow the order of the page.
    pub(crate) fn set_text(&mut self, parent: NodeId, text: &str) {
        let is_text = |child: &NodeId| matches!(self.node(*child).data, NodeData::Text(_));
        let old = self.node(parent).first_child.filter(is_text);
        while let Some(child) = self.node(parent).first_child {
            self.detach(child);
        }
        if text.is_empty() {
            return;
        }
        let text = NodeData::Text(StrTendril::from(text));
        let child = match old {
            Some(old) => {
                self.node_mut(old).data = text;
                old
            }
            None => self.create(text),
        };
        self.append(parent, child);
    }

    /// Opens every `<details>`, for those who cannot click on it.
    pub fn open_details(&mut self) {
        let open = QualName::new(None, ns!(), local_name!("open"));
        for node in &mut self.nodes {
            if let NodeData::Element(element) = &mut node.data
                && element.name.ns == ns!(html)
                && element.name.local == local_name!("details")
                && element.attribute(&open.local).is_none()
            {
                element.attributes.push(Attribute {
                    name: open.clone(),
                    value: StrTendril::new(),
                });
            }
        }
    }

    /// Takes a node and everything below it out of the tree.
    pub fn detach(&mut self, id: NodeId) {
        let node = self.node_mut(id);
        let parent = node.parent.take();
        let previous = node.previous_sibling.take();
        let next = node.next_sibling.take();

        if let Some(previous) = previous {
            self.node_mut(previous).next_sibling = next;
        } else if let Some(parent) = parent {
            self.node_mut(parent).first_child = next;
        }
        if let Some(next) = next {
            self.node_mut(next).previous_sibling = previous;
        } else if let Some(parent) = parent {
            self.node_mut(parent).last_child = previous;
        }
    }

    /// The text of the first `<title>`, with whitespace collapsed.
    pub fn title(&self) -> Option<String> {
        let title = self.page_nodes().find(|&node| {
            matches!(&self.node(node).data, NodeData::Element(element)
                if element.name.ns == ns!(html) && element.name.local == local_name!("title"))
        })?;
        // The parser only ever puts text inside <title>, and one node is enough.
        let NodeData::Text(text) = &self.node(self.node(title).first_child?).data else {
            return None;
        };
        let words: Vec<&str> = text.split_ascii_whitespace().collect();
        (!words.is_empty()).then(|| words.join(" "))
    }

    /// The text directly in `id`, which can be spread over several nodes.
    pub fn text(&self, id: NodeId) -> String {
        let children = std::iter::successors(self.node(id).first_child, |&child| {
            self.node(child).next_sibling
        });
        let texts = children.filter_map(|child| match &self.node(child).data {
            NodeData::Text(text) => Some(&**text),
            _ => None,
        });
        texts.collect()
    }

    /// Releases memory reserved for nodes that were never added.
    pub(crate) fn shrink_to_fit(&mut self) {
        self.nodes.shrink_to_fit();
        self.forms.shrink_to_fit();
    }

    fn link(
        &mut self,
        parent: NodeId,
        previous: Option<NodeId>,
        child: NodeId,
        next: Option<NodeId>,
    ) {
        let node = self.node_mut(child);
        node.parent = Some(parent);
        node.previous_sibling = previous;
        node.next_sibling = next;

        match previous {
            Some(previous) => self.node_mut(previous).next_sibling = Some(child),
            None => self.node_mut(parent).first_child = Some(child),
        }
        match next {
            Some(next) => self.node_mut(next).previous_sibling = Some(child),
            None => self.node_mut(parent).last_child = Some(child),
        }
    }

    /// Returns the text back if `node` is not a text node that could take it.
    fn extend_text(&mut self, node: Option<NodeId>, text: StrTendril) -> Option<StrTendril> {
        if let Some(node) = node
            && let NodeData::Text(existing) = &mut self.node_mut(node).data
            && existing.len() < MAX_TEXT
        {
            existing.push_tendril(&text);
            return None;
        }
        Some(text)
    }
}

impl Element {
    pub fn attribute(&self, name: &LocalName) -> Option<&str> {
        self.attributes
            .iter()
            .find(|attribute| attribute.name.local == *name)
            .map(|attribute| &*attribute.value)
    }

    pub fn classes(&self) -> impl Iterator<Item = &str> {
        self.attribute(&local_name!("class"))
            .unwrap_or_default()
            .split_ascii_whitespace()
    }
}
