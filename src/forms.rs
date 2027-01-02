//! What a person can use on a page: links and forms. How that changes the page, and
//! what it sends.
//!
//! The document is the only place for the state of a form: the attributes `value`,
//! `checked` and `selected`, and the text in a `<textarea>`. So selectors, layout and
//! [`read`](crate::read) follow what somebody typed without knowing about forms.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use encoding_rs::{Encoding, UTF_8};
use html5ever::{local_name, ns};
use url::{Url, form_urlencoded};

use crate::dom::{Dom, Element, NodeData, NodeId};
use crate::net::Submission;
use crate::read;
use crate::text::{self, Filter};

/// Pages for people have a few thousand links at most. What comes after this has no
/// number, and cannot be used.
pub const MAX_CONTROLS: usize = 100_000;
/// For the text of one field, in bytes.
pub const MAX_TYPED: usize = 64 << 10;
/// For everything that a form sends, in bytes.
pub const MAX_SENT: usize = 1 << 20;
/// Names are for messages. In characters.
const MAX_LABEL: usize = 80;
/// How much text is looked at to find a name, in bytes.
const MAX_WORDS: usize = 4096;
/// Of the name by which a field finds its form. Longer ones are not looked for.
const MAX_FORM_NAME: usize = 2048;
/// How many options a message lists.
const MAX_LISTED: usize = 10;
/// The start of what separates the parts of a form from each other. A number with this
/// many digits follows.
const BOUNDARY: &str = "----batbut";
const BOUNDARY_DIGITS: usize = 10;

const IS_OFF: &str = "this is turned off on the page";

/// What a person could use on a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Link,
    Submit,
    Reset,
    Button,
    Text,
    Password,
    Checkbox,
    Radio,
    Select,
    TextArea,
    File,
}

/// A change to a page, as the tab remembers it.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Text(String),
    /// On or off.
    Check(bool),
    /// Number of the option, starting at 0. If a `<select>` can have several, this one
    /// is added to those that are chosen, and `Drop` takes it out again.
    Choose(usize),
    Drop(usize),
}

/// What is sent, and where.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    pub url: Url,
    /// `None` is GET, with everything in the address.
    pub submission: Option<Submission>,
}

impl Control {
    /// For messages.
    fn name(self) -> &'static str {
        match self {
            Self::Link => "a link",
            Self::Submit | Self::Reset | Self::Button => "a button",
            Self::Text | Self::TextArea => "a field for text",
            Self::Password => "a field for a password",
            Self::Checkbox => "a checkbox",
            Self::Radio => "a radio button",
            Self::Select => "a list of options",
            Self::File => "a field for a file",
        }
    }
}

/// Every control of the page in document order, at most [`MAX_CONTROLS`]. Also hidden
/// ones and those that are turned off, so that the numbers do not depend on styles or
/// on what was typed.
pub fn controls(dom: &Dom) -> Vec<NodeId> {
    let mut controls = Vec::new();
    let mut next = Some(Dom::DOCUMENT);
    while let Some(node) = next {
        let element = element(dom, node);
        if element.and_then(kind).is_some() {
            controls.push(node);
            if controls.len() == MAX_CONTROLS {
                break;
            }
        }
        next = dom.next(node, !element.is_some_and(is_closed));
    }
    controls
}

/// What `node` is, if it is a control. This can take as long as going through the page
/// once, so it is not for every node.
pub fn control(dom: &Dom, node: NodeId) -> Option<Control> {
    let element = element(dom, node)?;
    let kind = kind(element)?;
    let mut parents = std::iter::successors(dom.node(node).parent, |&id| dom.node(id).parent);
    if parents.any(|parent| self::element(dom, parent).is_some_and(is_closed)) {
        return None;
    }
    // Without a type, it depends on where the button is.
    let is_unclear = kind == Control::Submit
        && element.name.local == local_name!("button")
        && !get(element, "type").is_some_and(|kind| kind.eq_ignore_ascii_case("submit"));
    if is_unclear && form_of(dom, node).is_none() {
        return Some(Control::Button);
    }
    Some(kind)
}

/// All controls of the form that `node` belongs to: what a [`Control::Reset`] brings
/// back to how it was. Empty if there is no form.
pub fn form_controls(dom: &Dom, node: NodeId) -> Vec<NodeId> {
    let fields = fields(dom);
    let own = fields.iter().find(|field| field.node == node);
    let Some(form) = own.and_then(|own| own.form) else {
        return Vec::new();
    };
    let inside = fields.iter().filter(|field| field.form == Some(form));
    let controls = inside.filter(|field| element(dom, field.node).and_then(kind).is_some());
    controls.map(|field| field.node).collect()
}

/// What an element is for people, going only by itself. A [`Control::Submit`] may turn
/// out to be a [`Control::Button`].
pub(crate) fn kind(element: &Element) -> Option<Control> {
    if element.name.ns != ns!(html) {
        return None;
    }
    Some(match element.name.local {
        local_name!("a") => {
            get(element, "href")?;
            Control::Link
        }
        local_name!("button") => match get(element, "type") {
            Some(kind) if kind.eq_ignore_ascii_case("reset") => Control::Reset,
            Some(kind) if kind.eq_ignore_ascii_case("button") => Control::Button,
            _ => Control::Submit,
        },
        local_name!("select") => Control::Select,
        local_name!("textarea") => Control::TextArea,
        local_name!("input") => match input_type(element) {
            "hidden" => return None,
            "submit" | "image" => Control::Submit,
            "reset" => Control::Reset,
            "button" => Control::Button,
            "password" => Control::Password,
            "checkbox" => Control::Checkbox,
            "radio" => Control::Radio,
            "file" => Control::File,
            _ => Control::Text,
        },
        _ => return None,
    })
}

/// The type of an `<input>`. Those that do not exist are for text.
fn input_type(input: &Element) -> &'static str {
    let types = [
        "button",
        "checkbox",
        "color",
        "date",
        "datetime-local",
        "email",
        "file",
        "hidden",
        "image",
        "month",
        "number",
        "password",
        "radio",
        "range",
        "reset",
        "search",
        "submit",
        "tel",
        "time",
        "url",
        "week",
    ];
    let kind = get(input, "type").unwrap_or_default();
    let mut known = types.into_iter();
    known
        .find(|name| kind.eq_ignore_ascii_case(name))
        .unwrap_or("text")
}

fn element(dom: &Dom, node: NodeId) -> Option<&Element> {
    match &dom.node(node).data {
        NodeData::Element(element) => Some(element),
        _ => None,
    }
}

pub(crate) fn get<'a>(element: &'a Element, name: &str) -> Option<&'a str> {
    let mut attributes = element.attributes.iter();
    let attribute = attributes.find(|attribute| &*attribute.name.local == name);
    attribute.map(|attribute| &*attribute.value)
}

/// Whether nothing inside of `element` can be used by itself: a `<template>` is for
/// scripts, and a list of options can have anything in it that describes them.
fn is_closed(element: &Element) -> bool {
    let names = [local_name!("template"), local_name!("select")];
    element.name.ns == ns!(html) && names.contains(&element.name.local)
}

/// A part of a form, or what would be one if there were a form.
struct Field {
    node: NodeId,
    form: Option<NodeId>,
    /// Whether it is turned off, maybe by a `<fieldset>` around it.
    is_off: bool,
    /// Whether it is in a `<datalist>`, which is only for suggestions.
    is_suggestion: bool,
}

/// What the elements around a place mean for the fields there.
#[derive(Clone, Copy, Default)]
struct Around {
    form: Option<NodeId>,
    is_off: bool,
    is_suggestion: bool,
}

/// An element that changes what is around the fields inside of it.
struct Change {
    node: NodeId,
    /// How it is outside.
    before: Around,
    /// Whether it is a `<fieldset>` that turns off what is in it, apart from its first
    /// `<legend>`, which is still to come.
    spares_legend: bool,
}

/// Every field of the page in document order. This goes through the page only once or
/// twice, because there can be very many fields, all in the same form.
fn fields(dom: &Dom) -> Vec<Field> {
    let mut fields = Vec::new();
    // The elements that attributes such as `form=search` name.
    let mut named: HashMap<&str, Option<NodeId>> = HashMap::new();
    let mut around = Around::default();
    let mut changes: Vec<Change> = Vec::new();
    let mut node = Dom::DOCUMENT;
    'page: loop {
        let element = element(dom, node).filter(|element| element.name.ns == ns!(html));
        if let Some(element) = element {
            let before = around;
            let mut spares_legend = false;
            match element.name.local {
                local_name!("button")
                | local_name!("input")
                | local_name!("select")
                | local_name!("textarea") => {
                    let form = match get(element, "form") {
                        Some(name) => {
                            named.insert(name, None);
                            None // See below.
                        }
                        None => dom.form(node).or(around.form),
                    };
                    fields.push(Field {
                        node,
                        form,
                        is_off: around.is_off || get(element, "disabled").is_some(),
                        is_suggestion: around.is_suggestion,
                    });
                }
                local_name!("form") => around.form = Some(node),
                local_name!("datalist") => around.is_suggestion = true,
                local_name!("fieldset") if get(element, "disabled").is_some() => {
                    around.is_off = true;
                    spares_legend = true;
                }
                local_name!("legend") => {
                    let parent = dom.node(node).parent;
                    let fieldset = changes
                        .last_mut()
                        .filter(|change| change.spares_legend && Some(change.node) == parent);
                    if let Some(fieldset) = fieldset {
                        fieldset.spares_legend = false;
                        around.is_off = fieldset.before.is_off;
                    }
                }
                _ => {}
            }
            let is_changed = around.form != before.form
                || around.is_off != before.is_off
                || around.is_suggestion != before.is_suggestion;
            if is_changed || spares_legend {
                changes.push(Change {
                    node,
                    before,
                    spares_legend,
                });
            }
        }
        if !element.is_some_and(is_closed)
            && let Some(child) = dom.node(node).first_child
        {
            node = child;
            continue;
        }
        loop {
            if let Some(change) = changes.pop_if(|change| change.node == node) {
                around = change.before;
            }
            if let Some(next) = dom.node(node).next_sibling {
                node = next;
                break;
            }
            match dom.node(node).parent {
                Some(parent) => node = parent,
                None => break 'page,
            }
        }
    }

    if named.is_empty() {
        return fields;
    }
    // Only the first element with a name has it, also if that is not a form.
    for node in dom.page_nodes() {
        if let Some(element) = element(dom, node)
            && let Some(id) = get(element, "id").filter(|id| id.len() <= MAX_FORM_NAME)
            && let Some(place) = named.get_mut(id)
        {
            place.get_or_insert(node);
        }
    }
    for field in &mut fields {
        if let Some(name) = element(dom, field.node).and_then(|element| get(element, "form")) {
            let owner = named.get(name).copied().flatten();
            field.form = owner.filter(|&owner| {
                element(dom, owner).is_some_and(|owner| {
                    owner.name.ns == ns!(html) && owner.name.local == local_name!("form")
                })
            });
        }
    }
    fields
}

fn form_of(dom: &Dom, node: NodeId) -> Option<NodeId> {
    let fields = fields(dom);
    let own = fields.iter().find(|field| field.node == node);
    own.and_then(|own| own.form)
}

/// Radio buttons that are off although the page says that they are on, because that is
/// also so for a later one of the same group.
fn overruled(dom: &Dom, fields: &[Field]) -> HashSet<NodeId> {
    let mut last: HashMap<(Option<NodeId>, &str), NodeId> = HashMap::new();
    let mut overruled = HashSet::new();
    for field in fields {
        if let Some(element) = element(dom, field.node)
            && let Some(group) = group(element)
            && get(element, "checked").is_some()
        {
            overruled.extend(last.insert((field.form, group), field.node));
        }
    }
    overruled
}

/// The name that a radio button has in common with the others of its group.
fn group(element: &Element) -> Option<&str> {
    let is_radio = kind(element) == Some(Control::Radio);
    get(element, "name").filter(|name| is_radio && !name.is_empty())
}

/// What is not in the attributes of a control itself, for all controls of a page.
pub(crate) struct States {
    off: HashSet<NodeId>,
    overruled: HashSet<NodeId>,
}

impl States {
    pub fn new(dom: &Dom) -> Self {
        let fields = fields(dom);
        let off = fields.iter().filter(|field| field.is_off);
        Self {
            off: off.map(|field| field.node).collect(),
            overruled: overruled(dom, &fields),
        }
    }

    /// Whether a control is turned off.
    pub fn is_off(&self, node: NodeId) -> bool {
        self.off.contains(&node)
    }

    /// Whether a checkbox or radio button is on.
    pub fn is_on(&self, node: NodeId, element: &Element) -> bool {
        get(element, "checked").is_some() && !self.overruled.contains(&node)
    }
}

/// Checks and applies a change. The errors are for the person or AI that asked.
pub fn edit(dom: &mut Dom, node: NodeId, edit: &Edit) -> Result<(), String> {
    let kind = control(dom, node).ok_or("there is nothing here that can be changed")?;
    let element = element(dom, node).expect("controls are elements");
    match kind {
        Control::File => return Err("batbut does not send files".into()),
        // Many pages have `new-password` on other fields, against what browsers fill in.
        _ if kind == Control::Password || has_hint(element, &["current-password"]) => {
            return Err("batbut does not type passwords".into());
        }
        // Also for what else is needed to pay with one.
        _ if has_hint(element, &["cc-number", "cc-csc", "cc-exp"]) => {
            return Err("batbut does not fill in card numbers".into());
        }
        _ => {}
    }
    let fields = fields(dom);
    if fields
        .iter()
        .any(|field| field.node == node && field.is_off)
    {
        return Err(IS_OFF.into());
    }
    match (kind, edit) {
        (Control::Text, Edit::Text(text)) => {
            let text = typed(element, text)?;
            dom.set_attribute(node, &local_name!("value"), Some(&text));
        }
        (Control::TextArea, Edit::Text(text)) => {
            let text = typed(element, text)?;
            dom.set_text(node, &text);
        }
        (Control::Checkbox, Edit::Check(is_on)) => {
            dom.set_attribute(node, &local_name!("checked"), is_on.then_some(""));
        }
        (Control::Radio, Edit::Check(false)) => {
            return Err("a radio button only goes off when another one goes on".into());
        }
        (Control::Radio, Edit::Check(true)) => {
            let own = group(element);
            let form = fields.iter().find(|field| field.node == node);
            let form = form.and_then(|own| own.form);
            let is_other = |field: &&Field| {
                own.is_some()
                    && field.form == form
                    && self::element(dom, field.node).and_then(group) == own
            };
            let others: Vec<_> = fields.iter().filter(is_other).map(|f| f.node).collect();
            for other in others {
                dom.set_attribute(other, &local_name!("checked"), None);
            }
            dom.set_attribute(node, &local_name!("checked"), Some(""));
        }
        (Control::Select, Edit::Choose(place)) => {
            let is_multiple = get(element, "multiple").is_some();
            let options = options(dom, node);
            let chosen = options.get(*place).ok_or("there is no such option")?;
            if chosen.is_off {
                return Err("this option is turned off on the page".into());
            }
            let chosen = chosen.node;
            let others: Vec<_> = options.iter().map(|option| option.node).collect();
            for other in others.into_iter().filter(|_| !is_multiple) {
                dom.set_attribute(other, &local_name!("selected"), None);
            }
            dom.set_attribute(chosen, &local_name!("selected"), Some(""));
        }
        (Control::Select, Edit::Drop(place)) if get(element, "multiple").is_some() => {
            let options = options(dom, node);
            let dropped = options.get(*place).ok_or("there is no such option")?.node;
            dom.set_attribute(dropped, &local_name!("selected"), None);
        }
        (kind, edit) => {
            let what = match edit {
                Edit::Text(_) => "nothing can be typed there",
                Edit::Check(_) => "it does not go on and off",
                Edit::Choose(_) => "it has no options",
                Edit::Drop(_) => "nothing can be taken out of it",
            };
            return Err(format!("this is {}, so {what}", kind.name()));
        }
    }
    Ok(())
}

/// Whether the page says that a field is for something that starts with one of `names`.
fn has_hint(element: &Element, names: &[&str]) -> bool {
    let hints = get(element, "autocomplete").unwrap_or_default();
    hints.split_ascii_whitespace().any(|hint| {
        names.iter().any(|start| {
            let hint = hint.get(..start.len());
            hint.is_some_and(|hint| hint.eq_ignore_ascii_case(start))
        })
    })
}

/// What is in a field after somebody typed `text`.
fn typed(element: &Element, text: &str) -> Result<String, String> {
    if text.len() > MAX_TYPED {
        let most = MAX_TYPED >> 10;
        return Err(format!(
            "this is too long: batbut types at most {most} KiB into a field"
        ));
    }
    let is_area = element.name.local == local_name!("textarea");
    let kind = if is_area { "" } else { input_type(element) };
    let is_written = is_area || matches!(kind, "text" | "search" | "url" | "tel" | "email");
    if get(element, "readonly").is_some() && !matches!(kind, "range" | "color") {
        return Err("this field can only be read".into());
    }
    let text = if is_area {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else if is_written {
        text.replace(['\r', '\n'], "")
    } else {
        text.trim().to_owned()
    };
    if !is_written && !text.is_empty() && !is_valid(kind, &text) {
        let wanted = match kind {
            "number" | "range" => "a number, such as 12.5",
            "date" => "a date, such as 2026-12-31",
            "month" => "a month, such as 2026-12",
            "week" => "a week, such as 2026-W52",
            "time" => "a time, such as 18:30",
            "datetime-local" => "a date and time, such as 2026-12-31T18:30",
            _ => "a color, such as #ff8800",
        };
        return Err(format!("this field takes {wanted}"));
    }
    if let Ok(typed) = text.parse::<f64>()
        && matches!(kind, "number" | "range")
    {
        let usual = |limit| (kind == "range").then_some(limit);
        let least = number(element, "min").or(usual(0.0));
        let most = number(element, "max").or(usual(100.0));
        if let Some(least) = least.filter(|&least| typed < least) {
            return Err(format!("the page wants a number from {least} on"));
        }
        if let Some(most) = most.filter(|&most| typed > most) {
            return Err(format!("the page wants a number up to {most}"));
        }
        if kind == "range" {
            return Ok(nearest(element, &text).to_string());
        }
    }
    // Browsers count like JavaScript.
    let length = text.encode_utf16().count();
    let most = get(element, "maxlength").and_then(whole_number);
    if let Some(most) = most.filter(|&most| is_written && length > most) {
        return Err(format!(
            "this field takes at most {most} characters, and this has {length}"
        ));
    }
    Ok(text)
}

/// The number at the start of an attribute, as browsers read it.
fn whole_number(text: &str) -> Option<usize> {
    let text = text.trim_ascii_start();
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text.find(|c: char| !c.is_ascii_digit());
    text[..end.unwrap_or(text.len())].parse().ok()
}

/// Whether `text` is what a field of this type can have in it. Browsers empty others.
fn is_valid(kind: &str, text: &str) -> bool {
    match kind {
        "number" | "range" => {
            let is_part = |c: char| c.is_ascii_digit() || "+-.eE".contains(c);
            text.chars().all(is_part)
                && !text.starts_with('+')
                && text.ends_with(|c: char| c.is_ascii_digit())
                && text.parse().is_ok_and(f64::is_finite)
        }
        "date" => is_date(text),
        "month" => is_date(&format!("{text}-01")),
        "week" => text.split_once("-W").is_some_and(|(year, week)| {
            is_date(&format!("{year}-01-01")) && digits(week, 2, 1..=53).is_some()
        }),
        "time" => is_time(text),
        "datetime-local" => {
            let parts = text.split_once(['T', ' ']);
            parts.is_some_and(|(date, time)| is_date(date) && is_time(time))
        }
        "color" => {
            let digits = text.strip_prefix('#');
            digits.is_some_and(|digits| {
                digits.len() == 6 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        }
        _ => true,
    }
}

/// A number that is written with exactly `length` digits, if it is in `range`.
fn digits(text: &str, length: usize, range: std::ops::RangeInclusive<u32>) -> Option<u32> {
    let is_written = text.len() == length && text.bytes().all(|byte| byte.is_ascii_digit());
    let number = text.parse().ok().filter(|_| is_written)?;
    range.contains(&number).then_some(number)
}

fn is_date(text: &str) -> bool {
    let mut parts = text.splitn(3, '-');
    let mut part = |length, range| digits(parts.next()?, length, range);
    let (Some(year), Some(month)) = (part(4, 1..=9999), part(2, 1..=12)) else {
        return false;
    };
    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        2 if is_leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    part(2, 1..=days).is_some()
}

fn is_time(text: &str) -> bool {
    let (time, fraction) = text.split_once('.').unwrap_or((text, "0"));
    let parts: Vec<&str> = time.splitn(4, ':').collect();
    let (hour, minute, second) = match parts[..] {
        [hour, minute] if time.len() == text.len() => (hour, minute, "00"),
        [hour, minute, second] => (hour, minute, second),
        _ => return false,
    };
    digits(hour, 2, 0..=23).is_some()
        && digits(minute, 2, 0..=59).is_some()
        && digits(second, 2, 0..=59).is_some()
        && (1..=3).contains(&fraction.len())
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
}

/// What is in an `<input>` for text, and would be sent. Browsers do not take every
/// value that a page sets.
pub(crate) fn value(input: &Element) -> Cow<'_, str> {
    let value = get(input, "value").unwrap_or_default();
    match input_type(input) {
        "range" => nearest(input, value).to_string().into(),
        "datetime-local" if is_valid("datetime-local", value) => short_time(value).into(),
        "color" if !is_valid("color", value) => "#000000".into(),
        kind if !value.is_empty() && !is_valid(kind, value) => "".into(),
        kind => {
            let value = match kind {
                "email" | "url" => value.trim_ascii(),
                _ => value,
            };
            if value.contains(['\r', '\n']) {
                value.replace(['\r', '\n'], "").into()
            } else {
                value.into()
            }
        }
    }
}

/// The number in an attribute.
fn number(input: &Element, name: &str) -> Option<f64> {
    let number = get(input, name).filter(|number| is_valid("number", number))?;
    number.parse().ok()
}

/// More steps than this are not exact anyway.
const MAX_STEPS: f64 = 1e9;

/// What a slider has for `value`: a whole number of steps away from `min`, or else from
/// what the page has in it.
fn nearest(input: &Element, value: &str) -> f64 {
    let least = number(input, "min").unwrap_or(0.0);
    let most = number(input, "max").unwrap_or(100.0).max(least);
    let value = value.parse().ok().filter(|_| is_valid("range", value));
    let value = value.unwrap_or(least / 2.0 + most / 2.0).clamp(least, most);
    let step = get(input, "step").unwrap_or_default().trim_ascii();
    if step.eq_ignore_ascii_case("any") {
        return value;
    }
    let step = number(input, "step").filter(|&step| step > 0.0);
    let step = step.unwrap_or(1.0);
    let first = number(input, "min").or_else(|| number(input, "value"));
    let first = first.unwrap_or(0.0);

    // Without this, three steps of 0.1 would be 0.30000000000000004.
    let digits = |number: f64| {
        let number = number.to_string();
        number.split_once('.').map_or(0, |(_, end)| end.len())
    };
    let digits = digits(first).max(digits(step));
    let after = |steps: f64| {
        let exact = first + steps * step;
        let scale = 10_f64.powi(digits.min(15) as i32);
        let is_exact = digits > 15 || (exact * scale).abs() > MAX_EXACT;
        if is_exact {
            exact
        } else {
            (exact * scale).round() / scale
        }
    };
    let mut steps = ((value - first) / step + 0.5).floor();
    if steps.abs() > MAX_STEPS {
        return value;
    }
    if after(steps) > most {
        steps -= 1.0;
    } else if after(steps) < least {
        steps += 1.0;
    }
    Some(after(steps))
        .filter(|found| (least..=most).contains(found))
        .unwrap_or(value)
}

/// Whole numbers up to here have all their digits.
const MAX_EXACT: f64 = 9e15;

/// A date and time in the shortest form, as browsers send it.
fn short_time(value: &str) -> String {
    let value = value.replace(' ', "T");
    let (value, part) = value.split_once('.').unwrap_or((&value, ""));
    let part = part.trim_end_matches('0');
    if !part.is_empty() {
        return format!("{value}.{part}");
    }
    let has_seconds = value.matches(':').count() == 2;
    let short = value.strip_suffix(":00").filter(|_| has_seconds);
    short.unwrap_or(value).to_owned()
}

/// An option of a `<select>`.
pub(crate) struct Choice<'a> {
    pub node: NodeId,
    element: &'a Element,
    /// Whether it can be seen, but not chosen.
    pub is_off: bool,
    is_in_group: bool,
}

impl<'a> Choice<'a> {
    fn text(&self, dom: &Dom) -> String {
        let mut text = String::new();
        let mut next = dom.next_inside(self.node, self.node, true);
        while let Some(id) = next {
            let mut descend = true;
            match &dom.node(id).data {
                NodeData::Text(part) => text.push_str(part),
                NodeData::Element(element) => descend = element.name.local != local_name!("script"),
                _ => {}
            }
            next = dom.next_inside(self.node, id, descend);
        }
        let words: Vec<&str> = text.split_ascii_whitespace().collect();
        words.join(" ")
    }

    /// What people see.
    pub fn name(&self, dom: &Dom) -> Cow<'a, str> {
        match get(self.element, "label").filter(|label| !label.is_empty()) {
            Some(label) => label.into(),
            None => self.text(dom).into(),
        }
    }

    /// What is sent.
    fn value(&self, dom: &Dom) -> Cow<'a, str> {
        match get(self.element, "value") {
            Some(value) => value.into(),
            None => self.text(dom).into(),
        }
    }
}

/// The options of a `<select>`, in the order of their numbers.
pub(crate) fn options(dom: &Dom, select: NodeId) -> Vec<Choice<'_>> {
    let mut options = Vec::new();
    let mut next = dom.next_inside(select, select, true);
    while let Some(node) = next {
        let mut descend = true;
        if let Some(element) = element(dom, node).filter(|element| element.name.ns == ns!(html)) {
            descend = element.name.local != local_name!("template");
            if element.name.local == local_name!("option") {
                descend = false;
                let parent = dom.node(node).parent.and_then(|id| self::element(dom, id));
                let group = parent.filter(|parent| parent.name.local == local_name!("optgroup"));
                let is_group_off = group.is_some_and(|group| get(group, "disabled").is_some());
                options.push(Choice {
                    node,
                    element,
                    is_off: is_group_off || get(element, "disabled").is_some(),
                    is_in_group: group.is_some(),
                });
            }
        }
        next = dom.next_inside(select, node, descend);
    }
    options
}

/// The numbers of the options that are chosen. Browsers choose the first one if nobody
/// else did.
pub(crate) fn chosen(select: &Element, options: &[Choice]) -> Vec<usize> {
    let is_chosen = |option: &Choice| get(option.element, "selected").is_some();
    if get(select, "multiple").is_some() {
        let places = options.iter().enumerate();
        let chosen = places.filter(|(_, option)| is_chosen(option));
        return chosen.map(|(place, _)| place).collect();
    }
    let last = options.iter().rposition(is_chosen);
    let first = || {
        let first = options.iter().position(|option| !option.is_off);
        first.filter(|_| is_closed_list(select))
    };
    last.or_else(first).into_iter().collect()
}

/// Whether a `<select>` only shows what is chosen until somebody opens it.
fn is_closed_list(select: &Element) -> bool {
    let size = get(select, "size").and_then(whole_number).unwrap_or(0);
    size <= 1 && get(select, "multiple").is_none()
}

/// The option that `wanted` means: its text as it is printed, then its value, and then
/// the only one that contains it. Errors list some of the options. Those that cannot be
/// seen do not count.
pub fn option(
    dom: &Dom,
    select: NodeId,
    wanted: &str,
    is_visible: impl Fn(NodeId) -> bool,
) -> Result<usize, String> {
    let kind = control(dom, select).ok_or("there are no options here")?;
    if kind != Control::Select {
        return Err(format!("this is {}, so it has no options", kind.name()));
    }
    let options = options(dom, select);
    let names = options
        .iter()
        .map(|option| quotable(&option.name(dom), usize::MAX));
    let names: Vec<String> = names.collect();
    let values: Vec<_> = options.iter().map(|option| option.value(dom)).collect();
    let all: Vec<usize> = (0..options.len())
        .filter(|&place| is_visible(options[place].node))
        .collect();
    let printed = quotable(wanted, usize::MAX);
    let loose = printed.to_lowercase();
    let loose_names: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let choose = |is_meant: &dyn Fn(usize) -> bool| -> Vec<usize> {
        let meant = all.iter().copied().filter(|&place| is_meant(place));
        meant.collect()
    };
    // No value may come before a text, because only the text can be seen.
    let is_a_name = loose_names.contains(&loose);
    let same = [
        choose(&|place| names[place] == printed),
        choose(&|place| !is_a_name && values[place] == wanted),
    ];
    if let Some(same) = same.iter().find(|same| !same.is_empty()) {
        // Some lists have a heading with the same text, which is turned off.
        let usable = same.iter().find(|&&place| !options[place].is_off);
        return Ok(*usable.unwrap_or(&same[0]));
    }
    let part = loose.trim_end_matches('…').trim_end();
    let places = [
        choose(&|place| loose_names[place] == loose),
        choose(&|place| quotable(&values[place], usize::MAX).to_lowercase() == loose),
        choose(&|place| !part.is_empty() && loose_names[place].contains(part)),
    ];
    let name = |place: usize| quotable(&names[place], MAX_LABEL);
    let asked = quotable(wanted, MAX_LABEL);
    match places.iter().find(|places| !places.is_empty()) {
        Some(places) if places.len() == 1 => Ok(places[0]),
        Some(places) => {
            let listed = listed(places.iter().map(|&place| name(place)), MAX_LISTED);
            Err(format!("\"{asked}\" can be any of {listed}"))
        }
        None => {
            let usable = all.iter().filter(|&&place| !options[place].is_off);
            let listed = listed(usable.map(|&place| name(place)), MAX_LISTED);
            Err(match &*listed {
                "" => "this list has no options".into(),
                _ => format!("there is no option \"{asked}\", but {listed}"),
            })
        }
    }
}

/// Whether several options of a list can be chosen, and `place` is one of them.
pub fn is_one_of_many(dom: &Dom, select: NodeId, place: usize) -> bool {
    element(dom, select).is_some_and(|element| {
        get(element, "multiple").is_some()
            && chosen(element, &options(dom, select)).contains(&place)
    })
}

/// What is printed for an option.
pub fn option_name(dom: &Dom, select: NodeId, place: usize) -> String {
    let options = options(dom, select);
    let option = options.get(place);
    option.map_or(String::new(), |option| {
        quotable(&option.name(dom), MAX_LABEL)
    })
}

/// Writes names as in `"a", "b" and 3 more`.
pub(crate) fn listed(names: impl Iterator<Item = String>, most: usize) -> String {
    let mut names = names.into_iter();
    let first: Vec<String> = names
        .by_ref()
        .take(most)
        .map(|name| format!("\"{name}\""))
        .collect();
    let listed = first.join(", ");
    match names.count() {
        0 => listed,
        others => format!("{listed} and {others} more"),
    }
}

/// Text from a page or person as a name in something that batbut says or writes: at
/// most `most` characters in one line, and nothing that could end the name.
pub(crate) fn quotable(text: &str, most: usize) -> String {
    let mut filter = Filter::default();
    let (mut name, mut length, mut space) = (String::new(), 0, false);
    // The same long attribute can be on many elements.
    for c in text.chars().take(MAX_WORDS) {
        if c.is_whitespace() {
            space = length > 0;
            filter = Filter::default();
            continue;
        } else if !filter.keeps(c) {
            continue;
        }
        if length + usize::from(space) >= most {
            name.push('…');
            break;
        }
        if std::mem::take(&mut space) {
            name.push(' ');
            length += 1;
        }
        name.push(match c {
            '"' | '“' | '”' | '„' | '‟' | '〝' | '〞' | '〟' | '＂' | '″' => '\'',
            c if read::is_opening(c) => '(',
            c if read::is_closing(c) => ')',
            c => c,
        });
        length += 1;
    }
    name
}

/// What a field or button is called: its text, value, label, `aria-label`, title,
/// placeholder or name. One short line without anything that controls a terminal, and
/// empty if there is nothing.
fn label(dom: &Dom, node: NodeId, is_unseen: &dyn Fn(NodeId) -> bool) -> String {
    let Some(element) = element(dom, node) else {
        return String::new();
    };
    let is_input = element.name.local == local_name!("input");
    let own = match kind(element) {
        Some(Control::Submit | Control::Reset | Control::Button) if is_input => {
            button_name(element).into()
        }
        Some(Control::Link | Control::Submit | Control::Reset | Control::Button) => {
            words(dom, node, is_unseen)
        }
        _ => label_around(dom, node, element)
            .map_or(String::new(), |label| words(dom, label, is_unseen)),
    };
    let names = ["aria-label", "title", "placeholder", "name"];
    let others = names.iter().filter_map(|name| get(element, name));
    let mut names = std::iter::once(&*own)
        .chain(others)
        .map(|name| quotable(name, MAX_LABEL));
    names.find(|name| !name.is_empty()).unwrap_or_default()
}

/// What is written on an `<input>` that is a button.
pub(crate) fn button_name(input: &Element) -> &str {
    let kind = input_type(input);
    let name = match kind {
        "image" => get(input, "alt").or(get(input, "value")),
        _ => get(input, "value"),
    };
    name.unwrap_or(match kind {
        "submit" | "image" => "Submit",
        "reset" => "Reset",
        _ => "",
    })
}

/// The `<label>` for a field.
fn label_around(dom: &Dom, node: NodeId, field: &Element) -> Option<NodeId> {
    let label = |id: NodeId| {
        let label = element(dom, id)?;
        let is_label = label.name.ns == ns!(html) && label.name.local == local_name!("label");
        is_label.then(|| get(label, "for"))
    };
    let id = get(field, "id").filter(|id| !id.is_empty());
    let named = id.and_then(|id| {
        let mut nodes = dom.page_nodes();
        nodes.find(|&other| label(other) == Some(Some(id)))
    });
    let mut parents = std::iter::successors(dom.node(node).parent, |&id| dom.node(id).parent);
    named.or_else(|| parents.find(|&parent| label(parent) == Some(None)))
}

/// The start of the text in `node`, with the descriptions of its images.
fn words(dom: &Dom, node: NodeId, is_unseen: &dyn Fn(NodeId) -> bool) -> String {
    let mut words = String::new();
    let mut next = dom.next_inside(node, node, true);
    while let Some(id) = next {
        if words.len() >= MAX_WORDS {
            break;
        }
        let mut descend = true;
        match &dom.node(id).data {
            NodeData::Text(text) if text.trim().is_empty() => words.push(' '),
            NodeData::Text(text) => {
                words.extend(text.chars().next().filter(|c| c.is_whitespace()));
                let text = text.trim_start();
                words.push_str(&text[..text.floor_char_boundary(MAX_WORDS)]);
            }
            NodeData::Element(element) => {
                let name = &*element.name.local;
                descend = get(element, "hidden").is_none()
                    && !is_unseen(id)
                    && !matches!(
                        name,
                        "button" | "script" | "select" | "style" | "svg" | "template" | "textarea"
                    );
                if name == "img" && !is_unseen(id) {
                    let text = get(element, "alt").unwrap_or_default();
                    words.push(' ');
                    words.push_str(&text[..text.floor_char_boundary(MAX_WORDS)]);
                    words.push(' ');
                } else if matches!(name, "br" | "div" | "li" | "p") {
                    words.push(' ');
                }
            }
            _ => {}
        }
        next = dom.next_inside(node, id, descend);
    }
    words
}

/// What using `node` sends: a submit button, or a field in which Enter was pressed.
/// `url` is where the page is from, and `base` what its links are relative to.
pub fn submit(
    dom: &Dom,
    node: NodeId,
    url: &Url,
    base: &Url,
    encoding: &'static Encoding,
    is_unseen: &dyn Fn(NodeId) -> bool,
) -> Result<Sent, String> {
    let kind = control(dom, node).ok_or("there is nothing here that sends a form")?;
    match kind {
        Control::Submit
        | Control::Text
        | Control::Password
        | Control::Checkbox
        | Control::Radio => {}
        Control::Button => {
            return Err("this button needs JavaScript, which batbut does not run".into());
        }
        Control::Reset => return Err("this button empties the form, and sends nothing".into()),
        Control::TextArea => {
            return Err("Enter starts a new line here, so click a button of the form".into());
        }
        Control::Link | Control::Select | Control::File => {
            return Err(format!("this is {}, which sends nothing", kind.name()));
        }
    }
    let all = fields(dom);
    let used = all.iter().find(|field| field.node == node);
    let used = used.expect("controls that are not links are fields");
    let Some(form) = used.form else {
        return Err("this is not part of a form, so it needs JavaScript, \
            which batbut does not run"
            .into());
    };
    if used.is_off {
        return Err(IS_OFF.into());
    }
    let fields: Vec<&Field> = all
        .iter()
        .filter(|field| field.form == Some(form) && !field.is_suggestion)
        .collect();
    let button = match kind {
        Control::Submit => Some(used),
        _ => button_for_enter(dom, &fields)?,
    };

    let form = element(dom, form).expect("forms are elements");
    let button = button.map(|button| (button.node, element(dom, button.node)));
    let button = button.and_then(|(node, button)| Some((node, button?)));
    // Buttons can have their own way to send the form.
    let setting = |of_button: &str, of_form: &str| {
        let own = button.and_then(|(_, button)| get(button, of_button));
        own.or(get(form, of_form)).unwrap_or_default()
    };
    let method = setting("formmethod", "method");
    if method.eq_ignore_ascii_case("dialog") {
        return Err("this only closes a dialog, which needs JavaScript".into());
    }
    let is_post = method.eq_ignore_ascii_case("post");
    let mut target = target(
        setting("formaction", "action"),
        is_post,
        url,
        base,
        encoding,
    )?;

    let overruled = overruled(dom, &all);
    let is_checked = get(form, "novalidate").is_none()
        && button.is_none_or(|(_, button)| get(button, "formnovalidate").is_none());
    if is_checked {
        check_required(dom, &fields, &overruled, is_unseen)?;
    }

    let encoding = match get(form, "accept-charset") {
        Some(names) => {
            let mut names = names.split(|c: char| c.is_ascii_whitespace() || c == ',');
            let known = names.find_map(|name| Encoding::for_label(name.as_bytes()));
            known.unwrap_or(UTF_8)
        }
        None => encoding,
    };
    let encoding = encoding.output_encoding();
    let button = button.map(|(node, _)| node);
    let entries = entries(dom, &fields, &overruled, button, encoding)?;

    let submission = if is_post {
        let kind = setting("formenctype", "enctype");
        Some(if kind.eq_ignore_ascii_case("multipart/form-data") {
            multipart(&entries, encoding)
        } else if kind.eq_ignore_ascii_case("text/plain") {
            return Err("this form is sent as text/plain, which batbut does not do".into());
        } else {
            Submission {
                content_type: "application/x-www-form-urlencoded".into(),
                body: urlencoded(&entries, encoding).into_bytes(),
            }
        })
    } else {
        target.set_query(Some(&urlencoded(&entries, encoding)));
        None
    };
    let body = submission
        .as_ref()
        .map_or(0, |submission| submission.body.len());
    if body.max(target.as_str().len()) > MAX_SENT {
        return Err(too_much());
    }
    Ok(Sent {
        url: target,
        submission,
    })
}

fn too_much() -> String {
    format!(
        "this form has too much in it: batbut sends at most {} MiB",
        MAX_SENT >> 20
    )
}

/// The button that Enter presses in a field of a form with these fields, if it has one.
fn button_for_enter<'a>(dom: &Dom, fields: &[&'a Field]) -> Result<Option<&'a Field>, String> {
    let is = |field: &Field, wanted: &[Control]| {
        let kind = element(dom, field.node).and_then(kind);
        kind.is_some_and(|kind| wanted.contains(&kind))
    };
    let button = fields.iter().find(|field| is(field, &[Control::Submit]));
    match button {
        Some(button) if button.is_off => {
            Err("Enter does nothing here, because the button of the form is turned off".into())
        }
        Some(button) => Ok(Some(button)),
        None => {
            let texts = [Control::Text, Control::Password];
            let texts = fields.iter().filter(|field| is(field, &texts));
            if texts.take(2).count() > 1 {
                return Err(
                    "Enter does nothing here, because the form has several fields \
                    and no button"
                        .into(),
                );
            }
            Ok(None)
        }
    }
}

/// Where a form is sent.
fn target(
    action: &str,
    is_post: bool,
    url: &Url,
    base: &Url,
    encoding: &'static Encoding,
) -> Result<Url, String> {
    let mut target = if action.is_empty() {
        url.clone()
    } else {
        let target = text::join(base, action, encoding);
        target.map_err(|_| "the address that this form is sent to is not valid")?
    };
    // As with links, these are mostly used to deceive.
    let _ = target.set_username("");
    let _ = target.set_password(None);
    match target.scheme() {
        "http" | "https" => Ok(target),
        "file" if url.scheme() == "file" && !is_post => Ok(target),
        "javascript" => Err("this form needs JavaScript, which batbut does not run".into()),
        scheme => {
            let scheme = &scheme[..scheme.floor_char_boundary(MAX_LABEL)];
            Err(format!(
                "this form is sent to a {scheme}: address, which batbut cannot do"
            ))
        }
    }
}

/// Looks for a field that has to be filled in, as browsers do before they send a form.
fn check_required(
    dom: &Dom,
    fields: &[&Field],
    overruled: &HashSet<NodeId>,
    is_unseen: &dyn Fn(NodeId) -> bool,
) -> Result<(), String> {
    let is_on =
        |node: NodeId, element| get(element, "checked").is_some() && !overruled.contains(&node);
    let mut groups = HashSet::new();
    for field in fields {
        if let Some(element) = element(dom, field.node).filter(|_| is_on_page(field)) {
            groups.extend(group(element).filter(|_| is_on(field.node, element)));
        }
    }
    for field in fields.iter().filter(|field| is_on_page(field)) {
        let Some(element) = element(dom, field.node) else {
            continue;
        };
        let Some(kind) = kind(element).filter(|_| get(element, "required").is_some()) else {
            continue;
        };
        let can_be_written = get(element, "readonly").is_none();
        let problem = match kind {
            Control::Text if can_be_written && value(element).is_empty() => "is still empty",
            Control::TextArea if can_be_written && dom.text(field.node).is_empty() => {
                "is still empty"
            }
            Control::Password if can_be_written && value(element).is_empty() => {
                "is still empty, and batbut does not type passwords"
            }
            Control::File => "needs a file, and batbut does not send files",
            Control::Checkbox if !is_on(field.node, element) => "is not checked",
            Control::Radio
                if !is_on(field.node, element)
                    && group(element).is_none_or(|group| !groups.contains(group)) =>
            {
                "is not chosen, and neither is another one of its group"
            }
            Control::Select if is_without_choice(dom, field.node, element) => {
                "has no option chosen"
            }
            _ => continue,
        };
        return Err(match &*label(dom, field.node, is_unseen) {
            "" => format!("the form cannot be sent: a field without a name {problem}"),
            name => format!("the form cannot be sent: \"{name}\" {problem}"),
        });
    }
    Ok(())
}

/// Whether a person could do something with the field.
fn is_on_page(field: &Field) -> bool {
    !field.is_off && !field.is_suggestion
}

/// Whether nothing is chosen in a `<select>`, or only what stands for that.
fn is_without_choice(dom: &Dom, node: NodeId, select: &Element) -> bool {
    let options = options(dom, node);
    match chosen(select, &options)[..] {
        [] => true,
        [0] => {
            let first = &options[0];
            is_closed_list(select) && !first.is_in_group && first.value(dom).is_empty()
        }
        _ => false,
    }
}

/// A name with what is sent for it.
struct Entry<'a> {
    name: Cow<'a, str>,
    value: Cow<'a, str>,
    /// Whether this is for a file, which is always missing.
    is_file: bool,
}

/// What the fields of a form send.
fn entries<'a>(
    dom: &'a Dom,
    fields: &[&Field],
    overruled: &HashSet<NodeId>,
    button: Option<NodeId>,
    encoding: &'static Encoding,
) -> Result<Vec<Entry<'a>>, String> {
    let mut entries = Vec::new();
    let mut size = 0;
    let mut add = |name: Cow<'a, str>, value: Cow<'a, str>, is_file: bool| {
        // There can be many of them without anything in them.
        size += name.len() + value.len() + 2;
        if size > MAX_SENT {
            return Err(too_much());
        }
        entries.push(Entry {
            name,
            value,
            is_file,
        });
        Ok(())
    };
    for field in fields.iter().filter(|field| !field.is_off) {
        let Some(element) = element(dom, field.node) else {
            continue;
        };
        let name = get(element, "name").unwrap_or_default();
        let is_input = element.name.local == local_name!("input");
        let is_button = button == Some(field.node);
        if is_input && is_button && input_type(element) == "image" {
            // Where it was clicked.
            for side in ["x", "y"] {
                let name = match name {
                    "" => side.into(),
                    _ => format!("{name}.{side}").into(),
                };
                add(name, "0".into(), false)?;
            }
            continue;
        }
        if name.is_empty() {
            continue;
        }
        match kind(element) {
            Some(Control::Submit | Control::Reset | Control::Button) => {
                if is_button {
                    let value = match is_input {
                        true => button_name(element),
                        false => get(element, "value").unwrap_or_default(),
                    };
                    add(name.into(), value.into(), false)?;
                }
            }
            Some(Control::Checkbox | Control::Radio) => {
                let is_on = get(element, "checked").is_some() && !overruled.contains(&field.node);
                if is_on {
                    let value = get(element, "value").unwrap_or("on");
                    add(name.into(), value.into(), false)?;
                }
            }
            Some(Control::Select) => {
                let options = options(dom, field.node);
                for place in chosen(element, &options) {
                    let option = &options[place];
                    if !option.is_off {
                        add(name.into(), option.value(dom), false)?;
                    }
                }
            }
            Some(Control::TextArea) => add(name.into(), dom.text(field.node).into(), false)?,
            Some(Control::File) => add(name.into(), "".into(), true)?,
            Some(Control::Text | Control::Password) => add(name.into(), value(element), false)?,
            None if name.eq_ignore_ascii_case("_charset_") => {
                add(name.into(), encoding.name().into(), false)?;
            }
            None => {
                let value = get(element, "value").unwrap_or_default();
                add(name.into(), value.into(), false)?;
            }
            Some(Control::Link) => {}
        }
    }
    Ok(entries)
}

/// Every line break as the two characters that they are on the web.
fn with_line_breaks(text: &str) -> Cow<'_, str> {
    if !text.contains(['\r', '\n']) {
        return text.into();
    }
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.replace('\n', "\r\n").into()
}

/// Characters that `encoding` does not have become `&#1234;`, as in browsers.
fn encoded<'a>(text: &'a str, encoding: &'static Encoding) -> Cow<'a, [u8]> {
    encoding.encode(text).0
}

fn urlencoded(entries: &[Entry], encoding: &'static Encoding) -> String {
    let pairs = entries.iter().map(|entry| {
        let name = with_line_breaks(&entry.name);
        (name, with_line_breaks(&entry.value))
    });
    form_urlencoded::Serializer::new(String::new())
        .encoding_override(Some(&|text| encoded(text, encoding)))
        .extend_pairs(pairs)
        .finish()
}

fn multipart(entries: &[Entry], encoding: &'static Encoding) -> Submission {
    let parts: Vec<(Vec<u8>, Vec<u8>)> = entries
        .iter()
        .map(|entry| {
            // Or a name could add lines of its own.
            let name = with_line_breaks(&entry.name)
                .replace('\r', "%0D")
                .replace('\n', "%0A")
                .replace('"', "%22");
            let mut head = b"Content-Disposition: form-data; name=\"".to_vec();
            head.extend_from_slice(&encoded(&name, encoding));
            head.push(b'"');
            if entry.is_file {
                head.extend_from_slice(
                    b"; filename=\"\"\r\nContent-Type: application/octet-stream",
                );
            }
            let value = with_line_breaks(&entry.value);
            (head, encoded(&value, encoding).into_owned())
        })
        .collect();
    let boundary = boundary(parts.iter().flat_map(|(head, value)| [&**head, &**value]));
    let mut body = Vec::new();
    for (head, value) in &parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(head);
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(value);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Submission {
        content_type: format!("multipart/form-data; boundary={boundary}"),
        body,
    }
}

/// A line that is nowhere in `data`. Somebody who knows how they are made can put many
/// of them there, so this collects those that are taken instead of trying one by one.
fn boundary<'a>(data: impl Iterator<Item = &'a [u8]>) -> String {
    let mut taken = HashSet::new();
    for data in data {
        for (place, start) in data.windows(BOUNDARY.len()).enumerate() {
            if start == BOUNDARY.as_bytes() {
                let number = &data[place + BOUNDARY.len()..];
                let number = number.get(..BOUNDARY_DIGITS);
                let number = number.and_then(|number| std::str::from_utf8(number).ok());
                taken.extend(number.and_then(|number| number.parse::<u64>().ok()));
            }
        }
    }
    let free = (0..).find(|number| !taken.contains(number));
    format!(
        "{BOUNDARY}{:0BOUNDARY_DIGITS$}",
        free.expect("the data is not that long")
    )
}

#[cfg(test)]
mod tests {
    use encoding_rs::{SHIFT_JIS, UTF_16LE, WINDOWS_1252};

    use super::*;
    use crate::html;

    fn page(html: &str) -> Dom {
        html::parse(html.as_bytes()).unwrap()
    }

    /// The element with this id.
    fn find(dom: &Dom, id: &str) -> NodeId {
        let mut nodes = dom.page_nodes();
        let node = nodes
            .find(|&node| element(dom, node).is_some_and(|element| get(element, "id") == Some(id)));
        node.unwrap_or_else(|| panic!("there is no {id}"))
    }

    /// Uses the element with the id `x`.
    fn send_from(html: &str, encoding: &'static Encoding) -> Result<Sent, String> {
        let dom = page(html);
        let url = Url::parse("https://a.test/dir/page?old#part").unwrap();
        let base = Url::parse("https://a.test/base/").unwrap();
        submit(&dom, find(&dom, "x"), &url, &base, encoding, &|_| false)
    }

    fn send(html: &str) -> Result<Sent, String> {
        send_from(html, UTF_8)
    }

    /// The part after `?` of what a form sends with GET.
    fn query(html: &str) -> String {
        let sent = send(html).unwrap_or_else(|error| panic!("{html}: {error}"));
        assert_eq!(sent.submission, None, "{html}");
        sent.url.query().unwrap().to_owned()
    }

    fn body(html: &str) -> (String, String) {
        let submission = send(html).unwrap().submission.unwrap();
        let body = String::from_utf8(submission.body).unwrap();
        (submission.content_type, body)
    }

    fn values(dom: &Dom, attribute: &str) -> Vec<String> {
        let nodes = dom.page_nodes().filter_map(|node| element(dom, node));
        let with = nodes.filter(|element| get(element, attribute).is_some());
        with.map(|element| get(element, "id").unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn every_control_has_its_kind() {
        use Control::*;
        for (html, expected) in [
            ("<a href=/>", Some(Link)),
            ("<a href>", Some(Link)),
            ("<a name=b>", None),
            ("<area href=/>", None),
            ("<form><button>", Some(Submit)),
            ("<form><button type=x>", Some(Submit)),
            ("<button>", Some(Button)),
            ("<button type=Submit>", Some(Submit)),
            ("<button type=RESET>", Some(Reset)),
            ("<form><button type=button>", Some(Button)),
            ("<form id=f></form><button form=f>", Some(Submit)),
            ("<form><button form=g>", Some(Button)),
            ("<input>", Some(Text)),
            ("<input type=DATE>", Some(Text)),
            ("<input type=new>", Some(Text)),
            ("<input type=Password>", Some(Password)),
            ("<input type=hidden>", None),
            ("<input type=image>", Some(Submit)),
            ("<input type=reset>", Some(Reset)),
            ("<input type=button>", Some(Button)),
            ("<input type=checkbox>", Some(Checkbox)),
            ("<input type=radio>", Some(Radio)),
            ("<input type=file>", Some(File)),
            ("<select>", Some(Select)),
            ("<textarea>", Some(TextArea)),
            ("<p>", None),
            ("<svg><a href=/>", None),
            ("<template><input>", None),
            ("<select><button>", None),
        ] {
            let (start, last) = html.rsplit_once('<').unwrap();
            let end = last.find([' ', '>']).unwrap();
            let html = format!("{start}<{} id=x{}", &last[..end], &last[end..]);
            let dom = page(&html);
            let node = find_anywhere(&dom);
            assert_eq!(control(&dom, node), expected, "{html}");
            let is_listed = controls(&dom).contains(&node);
            assert_eq!(is_listed, expected.is_some(), "{html}");
        }
    }

    /// Like [`find`], but also in a `<template>`.
    fn find_anywhere(dom: &Dom) -> NodeId {
        let mut nodes = std::iter::successors(Some(Dom::DOCUMENT), |&node| dom.next(node, true));
        let is_wanted = |node: NodeId| {
            element(dom, node).is_some_and(|element| get(element, "id") == Some("x"))
        };
        nodes.find(|&node| is_wanted(node)).unwrap()
    }

    #[test]
    fn numbers_do_not_depend_on_what_is_hidden_or_typed() {
        let mut dom = page(
            "<a href=/>a</a><p hidden><input id=b></p><input type=hidden>\
            <button disabled>c</button><textarea id=d></textarea>",
        );
        let before = controls(&dom);
        assert_eq!(before.len(), 4);
        edit(&mut dom, before[1], &Edit::Text("x".into())).unwrap();
        edit(&mut dom, before[3], &Edit::Text("y".into())).unwrap();
        assert_eq!(controls(&dom), before);
        let many = page(&"<input>".repeat(MAX_CONTROLS + 10));
        assert_eq!(controls(&many).len(), MAX_CONTROLS);
    }

    #[test]
    fn typing_changes_the_page() {
        for (html, typed, expected) in [
            ("<input id=x>", "a b", Ok("a b")),
            ("<input id=x value=old>", "", Ok("")),
            ("<input id=x>", "a\r\nb\n", Ok("ab")),
            ("<input id=x maxlength=3>", "añ𝐚", Err("at most 3")),
            ("<input id=x maxlength=4>", "añ𝐚", Ok("añ𝐚")),
            ("<input id=x maxlength=x>", "abc", Ok("abc")),
            ("<input id=x type=number>", " -1.5e3 ", Ok("-1.5e3")),
            ("<input id=x type=number>", "1,5", Err("a number")),
            ("<input id=x type=number>", "inf", Err("a number")),
            ("<input id=x type=number>", "", Ok("")),
            ("<input id=x type=date>", "2024-02-29", Ok("2024-02-29")),
            ("<input id=x type=date>", "2026-02-29", Err("a date")),
            ("<input id=x type=date>", "29/2/2024", Err("a date")),
            ("<input id=x type=month>", "2026-13", Err("a month")),
            ("<input id=x type=week>", "2026-W07", Ok("2026-W07")),
            ("<input id=x type=time>", "18:30", Ok("18:30")),
            ("<input id=x type=time>", "18:60", Err("a time")),
            (
                "<input id=x type=datetime-local>",
                "2026-01-02T03:04:05.6",
                Ok("2026-01-02T03:04:05.6"),
            ),
            ("<input id=x type=color>", "red", Err("a color")),
            ("<input id=x readonly>", "a", Err("only be read")),
            ("<input id=x disabled>", "a", Err("turned off")),
            (
                "<input id=x type=password>",
                "a",
                Err("does not type passwords"),
            ),
            ("<input id=x type=file>", "a", Err("does not send files")),
            (
                "<input id=x autocomplete='billing CC-Number'>",
                "4",
                Err("card"),
            ),
            ("<input id=x autocomplete=cc-exp-month>", "4", Err("card")),
            ("<input id=x type=checkbox>", "a", Err("a checkbox")),
            ("<button id=x>", "a", Err("a button")),
            ("<a id=x href=/>", "a", Err("a link")),
            ("<p id=x>", "a", Err("nothing here")),
        ] {
            let mut dom = page(html);
            let node = find(&dom, "x");
            let result = edit(&mut dom, node, &Edit::Text(typed.into()));
            let value = result.map(|()| {
                let element = element(&dom, node).unwrap();
                get(element, "value").unwrap().to_owned()
            });
            match (&value, expected) {
                (Ok(value), Ok(expected)) => assert_eq!(value, expected, "{html}"),
                (Err(error), Err(part)) => assert!(error.contains(part), "{html}: {error}"),
                _ => panic!("{html}: {value:?}"),
            }
        }
        let mut dom = page("<input id=x>");
        let node = find(&dom, "x");
        let most = Edit::Text("a".repeat(MAX_TYPED));
        assert_eq!(edit(&mut dom, node, &most), Ok(()));
        let more = Edit::Text("a".repeat(MAX_TYPED + 1));
        assert!(edit(&mut dom, node, &more).unwrap_err().contains("64 KiB"));
    }

    #[test]
    fn text_areas_keep_their_lines() {
        let mut dom = page("<textarea id=x>old</textarea><textarea id=y></textarea>");
        let nodes = dom.len();
        let node = find(&dom, "x");
        edit(&mut dom, node, &Edit::Text("a\r\nb\rc\n".into())).unwrap();
        assert_eq!(dom.text(node), "a\nb\nc\n");
        // New nodes would have numbers that are not in order.
        assert_eq!(dom.len(), nodes);
        edit(&mut dom, node, &Edit::Text(String::new())).unwrap();
        assert_eq!(dom.node(node).first_child, None);
        let node = find(&dom, "y");
        edit(&mut dom, node, &Edit::Text("a".into())).unwrap();
        assert_eq!(dom.text(node), "a");
    }

    #[test]
    fn only_one_radio_button_of_a_group_is_on() {
        let mut dom = page(
            "<form><input type=radio name=a id=a1 checked><input type=radio name=a id=a2>\
            <input type=radio name=b id=b1 checked><input type=checkbox name=a id=c checked>\
            <input type=radio id=n1 checked><input type=radio id=n2></form>\
            <form><input type=radio name=a id=other checked></form>\
            <input type=radio name=a id=loose checked>",
        );
        let check = |dom: &mut Dom, id: &str, is_on: bool| {
            let node = find(dom, id);
            edit(dom, node, &Edit::Check(is_on))
        };
        check(&mut dom, "a2", true).unwrap();
        let on = ["a2", "b1", "c", "n1", "other", "loose"];
        assert_eq!(values(&dom, "checked"), on);
        check(&mut dom, "n2", true).unwrap();
        check(&mut dom, "c", false).unwrap();
        check(&mut dom, "c", false).unwrap();
        let on = ["a2", "b1", "n1", "n2", "other", "loose"];
        assert_eq!(values(&dom, "checked"), on);
        check(&mut dom, "c", true).unwrap();
        check(&mut dom, "c", true).unwrap();
        assert_eq!(values(&dom, "checked").len(), 7);
        assert!(check(&mut dom, "a2", false).is_err());
    }

    #[test]
    fn fieldsets_turn_off_what_is_in_them() {
        let html = "<fieldset disabled><p><legend><input id=a></legend></p><legend>\
            <input id=b><fieldset disabled><input id=c></fieldset></legend>\
            <legend><input id=d></legend><div><input id=e></div></fieldset><input id=f>\
            <fieldset><input id=g></fieldset>";
        let dom = page(html);
        let states = States::new(&dom);
        let off: Vec<_> = ["a", "b", "c", "d", "e", "f", "g"]
            .into_iter()
            .filter(|id| states.is_off(find(&dom, id)))
            .collect();
        assert_eq!(off, ["a", "c", "d", "e"]);
        let mut dom = dom;
        for (id, works) in [("b", true), ("e", false)] {
            let node = find(&dom, id);
            let result = edit(&mut dom, node, &Edit::Text("a".into()));
            assert_eq!(result.is_ok(), works, "{id}");
        }
    }

    #[test]
    fn options_are_found_by_what_people_call_them() {
        let dom = page(
            "<select id=x><option value=''>Choose…<option value=ID>Indonesia\
            <option value=MY> Malaysia\n  Timur <option>Malaysia Barat<option disabled>Brunei\
            <option>Brunei<option label='C\"D [x]'>y<option>no<option value=no>yes<option>NO\
            </select><p id=p>",
        );
        let select = find(&dom, "x");
        for (wanted, expected) in [
            ("Indonesia", 1),
            ("ID", 1),
            ("id", 1),
            ("indonesia ", 1),
            ("Malaysia Timur", 2),
            ("TIMUR", 2),
            ("Brunei", 5),
            ("C'D (x)", 6),
            ("no", 7),
            ("NO", 9),
            ("Malaysia Ba…", 3),
            ("Choose…", 0),
            ("", 0),
        ] {
            assert_eq!(
                option(&dom, select, wanted, |_| true),
                Ok(expected),
                "{wanted}"
            );
        }
        for (wanted, part) in [
            ("malaysia", "\"Malaysia Timur\", \"Malaysia Barat\""),
            ("Peru", "no option \"Peru\", but \"Choose…\", \"Indonesia\""),
            ("…", "no option"),
            ("\x1B[2J\"", "no option \"(2J'\""),
        ] {
            let error = option(&dom, select, wanted, |_| true).unwrap_err();
            assert!(error.contains(part), "{error}");
        }
        assert!(option(&dom, find(&dom, "p"), "a", |_| true).is_err());
        let many = page(&format!("<select id=x>{}", "<option>a".repeat(1000)));
        let error = option(&many, find(&many, "x"), "b", |_| true).unwrap_err();
        assert!(error.ends_with("\"a\" and 990 more"), "{error}");

        // The text that is printed comes before any value, or a page could have somebody
        // choose something else.
        let dom = page(
            "<select id=x><option id=a value=1>2&nbsp;<option value=2>3\
            <option value=basic>Free&#8203; plan<option value='Free plan'>Premium\
            <option>Free PLAN</select>",
        );
        let select = find(&dom, "x");
        let choose = |wanted| option(&dom, select, wanted, |_| true).unwrap();
        assert_eq!(["2", "3", "Free plan", "basic"].map(choose), [0, 1, 2, 2]);
        assert_eq!(option_name(&dom, select, 2), "Free plan");
        let hidden = find(&dom, "a");
        let error = option(&dom, select, "4", |node| node != hidden).unwrap_err();
        assert!(!error.contains("\"2\""), "{error}");
        assert_eq!(option(&dom, select, "2", |node| node != hidden), Ok(1));
    }

    #[test]
    fn choosing_changes_what_is_selected() {
        let mut dom = page(
            "<select id=x><option id=a selected>a<option id=b>b<option id=c disabled>c\
            <optgroup disabled><option id=d>d</optgroup></select>\
            <select id=y multiple><option id=e selected>e<option id=f>f</select>",
        );
        let choose = |dom: &mut Dom, id: &str, place: usize| {
            let node = find(dom, id);
            edit(dom, node, &Edit::Choose(place))
        };
        choose(&mut dom, "x", 1).unwrap();
        choose(&mut dom, "y", 1).unwrap();
        assert_eq!(values(&dom, "selected"), ["b", "e", "f"]);
        for off in [2, 3, 4] {
            assert!(choose(&mut dom, "x", off).is_err());
        }
        assert_eq!(values(&dom, "selected"), ["b", "e", "f"]);
    }

    #[test]
    fn forms_send_what_browsers_send() {
        for (fields, expected) in [
            ("<input name=q value='a b&c=ü'>", "q=a+b%26c%3D%C3%BC"),
            ("<input value=a><input name='' value=b>", ""),
            (
                "<input name=a value=1 disabled><input type=hidden name=b value=2>",
                "b=2",
            ),
            (
                "<input type=checkbox name=a><input type=checkbox name=b checked>\
                 <input type=checkbox name=c value=d checked>",
                "b=on&c=d",
            ),
            (
                "<input type=radio name=a value=1 checked><input type=radio name=a value=2 checked>",
                "a=2",
            ),
            (
                "<select name=a><option>b<option value=c selected>d</select>\
                 <select name=e><option disabled>f<option> g  h </select>\
                 <select name=i multiple><option>j</select>\
                 <select name=k multiple><option selected>l<option selected>m</select>\
                 <select name=n><option selected disabled>o</select>\
                 <select name=p size=2><option>q</select>",
                "a=c&e=g+h&k=l&k=m",
            ),
            ("<textarea name=a>\n b\nc</textarea>", "a=+b%0D%0Ac"),
            ("<input type=file name=a>", "a="),
            (
                "<input type=hidden name=_charset_ value=x>",
                "_charset_=UTF-8",
            ),
            (
                "<input type=range name=a max=50><input type=color name=b>\
                 <input type=number name=c value=x><input type=email name=d value=' e@f.test '>",
                "a=25&b=%23000000&c=&d=e%40f.test",
            ),
            (
                "<input type=submit name=a value=1><button name=b value=2>c</button>\
                 <input type=image name=d><input type=button name=e value=3>",
                "",
            ),
            ("<datalist><input name=a><option>b</datalist>", ""),
            ("<fieldset disabled><input name=a></fieldset>", ""),
            (
                "<template><input name=a></template><output name=b>c</output>",
                "",
            ),
        ] {
            let html = format!("<form>{fields}<button id=x>Go</button></form>");
            assert_eq!(query(&html), expected, "{html}");
        }
    }

    #[test]
    fn only_the_button_that_was_used_is_sent() {
        let form = |used: &str| {
            let html = "<form><input name=q><input type=submit name=a value=1 id=a>\
                <button name=b value=2 id=b></button><input type=image name=c id=c>\
                <input type=image id=d></form>";
            query(&html.replace(&format!("id={used}"), "id=x"))
        };
        assert_eq!(form("a"), "q=&a=1");
        assert_eq!(form("b"), "q=&b=2");
        assert_eq!(form("c"), "q=&c.x=0&c.y=0");
        assert_eq!(form("d"), "q=&x=0&y=0");
    }

    #[test]
    fn enter_uses_the_first_button() {
        for (fields, expected) in [
            ("<input id=x name=q>", Ok("q=")),
            ("<input id=x name=q><input name=r>", Err("no button")),
            ("<input id=x name=q><input type=checkbox name=r>", Ok("q=")),
            (
                "<input id=x name=q><button name=a value=1></button><button name=b></button>",
                Ok("q=&a=1"),
            ),
            (
                "<input id=x name=q><button type=button></button><button disabled></button>\
                 <button name=b></button>",
                Err("turned off"),
            ),
            ("<textarea id=x></textarea>", Err("new line")),
            ("<select id=x></select>", Err("sends nothing")),
            ("<input id=x disabled>", Err("turned off")),
        ] {
            let html = format!("<form>{fields}</form>");
            let sent = send(&html);
            match (&sent, expected) {
                (Ok(sent), Ok(expected)) => {
                    assert_eq!(sent.url.query(), Some(expected), "{html}");
                }
                (Err(error), Err(part)) => assert!(error.contains(part), "{html}: {error}"),
                _ => panic!("{html}: {sent:?}"),
            }
        }
    }

    #[test]
    fn what_needs_a_script_is_refused() {
        for (html, part) in [
            ("<form><button type=button id=x>", "JavaScript"),
            ("<button id=x>", "JavaScript"),
            ("<button type=submit id=x>", "JavaScript"),
            ("<input id=x>", "JavaScript"),
            ("<form><button form=none id=x>", "JavaScript"),
            ("<form method=dialog><button id=x>", "JavaScript"),
            ("<form><button formmethod=DIALOG id=x>", "JavaScript"),
            ("<form action='javascript:x()'><button id=x>", "JavaScript"),
            ("<form action=mailto:a@b.test><button id=x>", "mailto:"),
            ("<form action=file:///etc/passwd><button id=x>", "file:"),
            ("<form action=data:text/html,a><button id=x>", "data:"),
            ("<form action=https://><button id=x>", "not valid"),
            (
                "<form method=post enctype=text/plain><button id=x>",
                "text/plain",
            ),
            ("<form><button disabled id=x>", "turned off"),
            ("<form><button type=reset id=x>", "empties"),
            ("<a href=/ id=x>", "a link"),
            ("<p id=x>", "nothing here"),
        ] {
            let error = send(html).unwrap_err();
            assert!(error.contains(part), "{html}: {error}");
        }
    }

    #[test]
    fn forms_are_sent_to_the_right_place() {
        for (html, expected) in [
            // Without an address it is the page itself, and not what its links start from.
            ("<form>", "https://a.test/dir/page?a=1#part"),
            ("<form action=''>", "https://a.test/dir/page?a=1#part"),
            ("<form action=s?b=2>", "https://a.test/base/s?a=1"),
            ("<form action=//b.test/#c>", "https://b.test/?a=1#c"),
            ("<form action=http://user:pw@b.test/>", "http://b.test/?a=1"),
        ] {
            let html = format!("{html}<input name=a value=1><button id=x>");
            assert_eq!(send(&html).unwrap().url.as_str(), expected, "{html}");
        }
        let own = "<form action=/a method=post enctype=multipart/form-data><input name=a>\
            <button formaction=/b formmethod=get formenctype=x id=x>";
        let sent = send(own).unwrap();
        assert_eq!(sent.url.as_str(), "https://a.test/b?a=");
        assert_eq!(sent.submission, None);
        let post = "<form action=/a?b=1><button name=c formmethod=POST id=x>";
        let sent = send(post).unwrap();
        assert_eq!(sent.url.as_str(), "https://a.test/a?b=1");
        assert_eq!(sent.submission.unwrap().body, b"c=");

        // Pages on this computer can lead to others, but there is no server.
        let dom = page("<form action=b.html><button id=x></button></form>");
        let url = Url::parse("file:///dir/a.html").unwrap();
        let sent = submit(&dom, find(&dom, "x"), &url, &url, UTF_8, &|_| false).unwrap();
        assert_eq!(sent.url.as_str(), "file:///dir/b.html?");
        let dom = page("<form method=post><button id=x></button></form>");
        assert!(submit(&dom, find(&dom, "x"), &url, &url, UTF_8, &|_| false).is_err());
    }

    #[test]
    fn fields_belong_to_the_form_that_they_name() {
        for (html, expected) in [
            (
                "<input form=f name=a><form id=f><input name=b><input form=g name=c>\
                 <button id=x></button></form><input name=d><input form=f name=e>",
                "a=&b=&e=",
            ),
            // The name is that of the first element that has it.
            (
                "<form id=f><input name=a></form><form id=f><input name=b></form>\
                 <button form=f id=x>",
                "a=",
            ),
            (
                "<form id=f><input name=a></form><form id=g><input name=b></form>\
                 <button form=g id=x>",
                "b=",
            ),
            // In tables, the form has nothing inside of it.
            (
                "<table><form><tr><td><input name=a><td><button id=x></button></tr></form></table>",
                "a=",
            ),
        ] {
            assert_eq!(query(html), expected, "{html}");
        }
        for none in [
            "<p id=f><form id=f></form><button type=submit form=f id=x>",
            "<form><button type=submit form='' id=x>",
        ] {
            assert!(send(none).is_err(), "{none}");
        }
        let dom = page(
            "<form><input id=x><a href=/>a</a><input type=hidden><button></button></form><input>",
        );
        assert_eq!(form_controls(&dom, find(&dom, "x")).len(), 2);
    }

    #[test]
    fn fields_that_have_to_be_filled_in_are_named() {
        for (field, part) in [
            (
                "<label for=a>Your <b>name</b></label><input id=a required>",
                "\"Your name\" is",
            ),
            (
                "<label>Mail <input required></label>",
                "\"Mail\" is still empty",
            ),
            ("<input required placeholder='\x1B[2JCity'>", "\"(2JCity\""),
            ("<input required name=zip>", "\"zip\""),
            ("<input required>", "without a name"),
            ("<textarea required name=a></textarea>", "still empty"),
            (
                "<input type=password required name=a>",
                "does not type passwords",
            ),
            ("<input type=file required name=a>", "does not send files"),
            (
                "<label><input type=checkbox required> I agree</label>",
                "\"I agree\" is not checked",
            ),
            (
                "<input type=radio name=a><input type=radio name=a required>",
                "not chosen",
            ),
            (
                "<select name=a required><option value=''>Choose<option>b</select>",
                "option",
            ),
            ("<select name=a required></select>", "option"),
        ] {
            let html = format!("<form>{field}<button id=x></form>");
            let error = send(&html).unwrap_err();
            assert!(error.contains(part), "{html}: {error}");
            let without = html.replace("<form>", "<form novalidate>");
            assert!(send(&without).is_ok(), "{html}");
            let without = html.replace("id=x", "id=x formnovalidate");
            assert!(send(&without).is_ok(), "{html}");
        }
        for fine in [
            "<input required value=a>",
            "<input required disabled>",
            "<input required readonly>",
            "<input type=hidden required>",
            "<input type=range required>",
            "<textarea required>a</textarea>",
            "<input type=radio name=a checked><input type=radio name=a required>",
            "<select required><option>a</select>",
            "<select required><optgroup><option value=''>a</optgroup></select>",
            "<datalist><input required></datalist>",
        ] {
            assert!(
                send(&format!("<form>{fine}<button id=x></form>")).is_ok(),
                "{fine}"
            );
        }
    }

    #[test]
    fn text_is_sent_in_the_encoding_of_the_page() {
        let sent = |attributes: &str, encoding| {
            let html = format!(
                "<form {attributes}><input name=ä value='é漢'><input type=hidden name=_charset_>\
                <button id=x>"
            );
            let url = send_from(&html, encoding).unwrap().url;
            url.query().unwrap().to_owned()
        };
        // Characters that an encoding does not have become numbers.
        let latin = "%E4=%E9%26%2328450%3B&_charset_=windows-1252";
        assert_eq!(sent("", WINDOWS_1252), latin);
        assert_eq!(sent("accept-charset='x, latin1'", UTF_8), latin);
        let utf_8 = "%C3%A4=%C3%A9%E6%BC%A2&_charset_=UTF-8";
        assert_eq!(sent("", UTF_16LE), utf_8);
        assert_eq!(sent("accept-charset=x", WINDOWS_1252), utf_8);
        assert!(sent("", SHIFT_JIS).contains("%8A%BF"));
    }

    #[test]
    fn multipart_forms_have_a_part_for_each_field() {
        let (kind, sent) = body(
            "<form method=post enctype=multipart/form-data><input name='a\"b' value='c;d'>\
            <input type=hidden name='e\r\nf: g' value='h\ni'><input type=file name=j>\
            <button id=x>",
        );
        let boundary = "----batbut0000000000";
        assert_eq!(kind, format!("multipart/form-data; boundary={boundary}"));
        let expected = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"a%22b\"\r\n\r\nc;d\r\n\
            --{boundary}\r\nContent-Disposition: form-data; name=\"e%0D%0Af: g\"\r\n\r\nh\r\ni\r\n\
            --{boundary}\r\nContent-Disposition: form-data; name=\"j\"; filename=\"\"\r\n\
            Content-Type: application/octet-stream\r\n\r\n\r\n--{boundary}--\r\n"
        );
        assert_eq!(sent, expected);
    }

    #[test]
    fn no_field_can_end_a_part() {
        let numbers: String = (0..30_000).map(|n| format!("{BOUNDARY}{n:010}")).collect();
        let html = format!(
            "<form method=post enctype=multipart/form-data><textarea name=a>{numbers}\
            {BOUNDARY}0000030000</textarea><input name=----batbut0000030001><button id=x>"
        );
        let start = std::time::Instant::now();
        let (kind, sent) = body(&html);
        let boundary = "----batbut0000030002";
        assert!(kind.ends_with(boundary), "{kind}");
        assert_eq!(sent.matches(boundary).count(), 3);
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn forms_send_only_so_much() {
        let large = |count: usize, method: &str| {
            format!(
                "<form method={method}><textarea name=a>{}</textarea><button id=x>",
                "a".repeat(count)
            )
        };
        for method in ["get", "post"] {
            assert!(send(&large(MAX_SENT - 100, method)).is_ok());
            let error = send(&large(MAX_SENT + 1, method)).unwrap_err();
            assert!(error.contains("1 MiB"), "{error}");
        }
        // They take three times as much room in an address.
        let wide = large(MAX_SENT / 2, "post").replace("aaaa", "&&&&");
        assert!(send(&wide).is_err());
        let many = format!(
            "<form>{}<button id=x>",
            format!("<input name={}>", "a".repeat(100)).repeat(12_000)
        );
        assert!(send(&many).unwrap_err().contains("1 MiB"));
    }

    #[test]
    fn large_forms_do_not_take_long() {
        let start = std::time::Instant::now();
        for part in [
            "<input form=f name=a>",
            "<input type=radio name=a required>",
            "<fieldset disabled><legend><input name=a></legend></fieldset>",
            "<select name=a required><option value=b selected></select>",
            "<form><input name=a></form>",
        ] {
            let html = format!(
                "{}<form id=f><input type=radio name=a checked id=r><button id=x></form>",
                part.repeat(20_000)
            );
            let mut dom = page(&html);
            let url = Url::parse("https://a.test/").unwrap();
            let node = find(&dom, "x");
            submit(&dom, node, &url, &url, UTF_8, &|_| false).unwrap();
            assert!(!label(&dom, node, &|_| false).contains('a'));
            let radio = find(&dom, "r");
            edit(&mut dom, radio, &Edit::Check(true)).unwrap();
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(60));
    }

    #[test]
    fn many_options_with_one_value_do_not_take_long() {
        let dom = page(&format!(
            "<select id=x>{}",
            "<option value=y>a".repeat(60_000)
        ));
        let start = std::time::Instant::now();
        assert_eq!(option(&dom, find(&dom, "x"), "y", |_| true), Ok(0));
        // This took minutes.
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn sliders_and_times_are_sent_as_browsers_do() {
        for (html, expected) in [
            ("type=range value=5 min=10 max=20", "10"),
            ("type=range value=50 min=10 max=20", "20"),
            ("type=range min=0 max=5", "3"),
            ("type=range min=0 max=10 step=3 value=5", "6"),
            ("type=range step=3 value=5", "5"),
            ("type=range min=0 max=10 step=3 value=10", "9"),
            ("type=range max=1 step=0.1 value=0.3", "0.3"),
            ("type=range max=1 step=any value=0.25", "0.25"),
            ("type=range min=5 max=1", "5"),
            ("type=range step=0", "50"),
            ("type=range min=-1e308 max=1e308 step=1e-300", "0"),
            (
                "type=datetime-local value='2026-01-02 03:04'",
                "2026-01-02T03:04",
            ),
            ("type=datetime-local value='2026-01-02'", ""),
            (
                "type=datetime-local value=2026-01-02T03:00",
                "2026-01-02T03:00",
            ),
            (
                "type=datetime-local value=2026-01-02T03:04:00",
                "2026-01-02T03:04",
            ),
            (
                "type=datetime-local value=2026-01-02T03:04:00.000",
                "2026-01-02T03:04",
            ),
            (
                "type=datetime-local value=2026-01-02T03:04:00.5",
                "2026-01-02T03:04:00.5",
            ),
            (
                "type=datetime-local value=2026-01-02T03:04:05.120",
                "2026-01-02T03:04:05.12",
            ),
            ("type=time value=03:04:00", "03:04:00"),
            ("type=range min=0 max=1 step=1e-3 value=0.5", "0.5"),
            ("type=range min=0 max=1 step=1e-1 value=0.3", "0.3"),
            ("type=range min=1e-2 max=1 step=1e-2 value=0.07", "0.07"),
            ("type=range min=5e-1 max=10 step=1 value=2.5", "2.5"),
            ("type=range min=0 max=1000 step=1.5e1 value=46", "45"),
            ("type=range max=0.3 step=0.1 value=0.3", "0.3"),
            ("type=range max=50 step=7 value=120", "50"),
            ("type=range min=-10 max=10 step=4 value=-9", "-10"),
        ] {
            let dom = page(&format!("<input id=x {html}>"));
            let input = element(&dom, find(&dom, "x")).unwrap();
            assert_eq!(value(input), expected, "{html}");
        }
        for (html, typed, expected) in [
            ("max=50 step=5 value=10", "12", "10"),
            ("max=50 step=5 value=12", "3", "2"),
            ("max=50 step=5 value=12", "0", "2"),
            ("max=50 step=5 value=12", "50", "47"),
            ("min=0 max=1 step=1e-2", "0.25", "0.25"),
            ("min=0 max=1 step=any", "0.123", "0.123"),
        ] {
            let mut dom = page(&format!("<input id=x type=range {html}>"));
            let node = find(&dom, "x");
            // The steps are still the same the second time.
            for _ in 0..2 {
                edit(&mut dom, node, &Edit::Text(typed.into())).unwrap();
                assert_eq!(value(element(&dom, node).unwrap()), expected, "{html}");
            }
        }
        for (html, typed, works) in [
            ("type=range max=10", "99", false),
            ("type=range", "-1", false),
            ("type=number max=10", "10", true),
            ("type=number min=1", "0", false),
            ("type=number", "-5", true),
        ] {
            let mut dom = page(&format!("<input id=x {html}>"));
            let node = find(&dom, "x");
            let result = edit(&mut dom, node, &Edit::Text(typed.into()));
            assert_eq!(result.is_ok(), works, "{html}");
        }
        let dom = page("<form><input type=submit name=a id=x></form>");
        let url = Url::parse("https://a.test/").unwrap();
        let sent = submit(&dom, find(&dom, "x"), &url, &url, UTF_8, &|_| false).unwrap();
        assert_eq!(sent.url.query(), Some("a=Submit"));
    }

    #[test]
    fn labels_are_short_names() {
        for (html, expected) in [
            ("<a href=/ id=x> Next\n <b>page</b></a>", "Next page"),
            ("<a href=/ id=x><img alt='The logo'></a>", "The logo"),
            (
                "<a href=/ id=x aria-label=Menu><svg><title>x</title></svg></a>",
                "Menu",
            ),
            ("<a href=/ id=x><i hidden>a</i></a>", ""),
            ("<button id=x title=b>a</button>", "a"),
            ("<input type=submit id=x>", "Submit"),
            ("<input type=reset id=x value=Clear>", "Clear"),
            ("<input type=image id=x alt=Go>", "Go"),
            ("<input id=x value=typed name=q>", "q"),
            ("<input id=x type=password value=secret>", ""),
            (
                "<label for=y>a</label><label for=x>b</label><input id=x>",
                "b",
            ),
            ("<label>a <select id=x><option>b</select></label>", "a"),
            ("<label for=y>a <input id=x title=b></label>", "b"),
            (
                "<input id=x placeholder='[e1] \"a\"\u{202E}' name=q>",
                "(e1) 'a'",
            ),
            ("<p id=x>", ""),
        ] {
            let dom = page(html);
            assert_eq!(label(&dom, find(&dom, "x"), &|_| false), expected, "{html}");
        }
        let long = page(&format!("<button id=x>{}", "é".repeat(5000)));
        let name = label(&long, find(&long, "x"), &|_| false);
        assert_eq!(name, "é".repeat(MAX_LABEL) + "…");
    }
}
