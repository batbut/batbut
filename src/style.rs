//! Default styles per element.
//!
//! These stand in for the browser's built-in stylesheet until there is a CSS
//! cascade. They are cheap to work out, so they are not stored on the nodes.

use html5ever::local_name;

use crate::dom::Element;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Block,
    Inline,
    None,
}

/// Lengths are in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub display: Display,
    pub font_size: f32,
    pub bold: bool,
    /// Top and bottom margin.
    pub margin_block: f32,
    pub margin_left: f32,
    pub margin_right: f32,
}

impl Style {
    /// What the root of the document inherits from.
    pub const INITIAL: Self = Self {
        display: Display::Block,
        font_size: 16.0,
        bold: false,
        margin_block: 0.0,
        margin_left: 0.0,
        margin_right: 0.0,
    };

    pub fn of(element: &Element, parent: &Self) -> Self {
        let mut style = Self {
            display: Display::Block,
            margin_block: 0.0,
            margin_left: 0.0,
            margin_right: 0.0,
            ..*parent
        };
        if element.has_attribute(&local_name!("hidden")) {
            style.display = Display::None;
            return style;
        }

        let em = parent.font_size;
        match element.name.local {
            local_name!("h1") => style.heading(2.0, 0.67),
            local_name!("h2") => style.heading(1.5, 0.83),
            local_name!("h3") => style.heading(1.17, 1.0),
            local_name!("h4") => style.heading(1.0, 1.33),
            local_name!("h5") => style.heading(0.83, 1.67),
            local_name!("h6") => style.heading(0.67, 2.33),

            local_name!("p") | local_name!("dl") | local_name!("pre") => style.margin_block = em,
            local_name!("ul") | local_name!("ol") | local_name!("menu") => {
                style.margin_block = em;
                style.margin_left = 40.0;
            }
            local_name!("blockquote") | local_name!("figure") => {
                style.margin_block = em;
                style.margin_left = 40.0;
                style.margin_right = 40.0;
            }
            local_name!("dd") => style.margin_left = 40.0,
            local_name!("body") => {
                style.margin_block = 8.0;
                style.margin_left = 8.0;
                style.margin_right = 8.0;
            }
            local_name!("th") => style.bold = true,

            local_name!("html")
            | local_name!("address")
            | local_name!("article")
            | local_name!("aside")
            | local_name!("caption")
            | local_name!("center")
            | local_name!("details")
            | local_name!("dialog")
            | local_name!("div")
            | local_name!("dt")
            | local_name!("fieldset")
            | local_name!("figcaption")
            | local_name!("footer")
            | local_name!("form")
            | local_name!("header")
            | local_name!("hgroup")
            | local_name!("hr")
            | local_name!("legend")
            | local_name!("li")
            | local_name!("main")
            | local_name!("nav")
            | local_name!("search")
            | local_name!("section")
            | local_name!("summary")
            // Stacked until there is table layout.
            | local_name!("table")
            | local_name!("tbody")
            | local_name!("td")
            | local_name!("tfoot")
            | local_name!("thead")
            | local_name!("tr") => {}

            local_name!("area")
            | local_name!("base")
            | local_name!("datalist")
            | local_name!("head")
            | local_name!("iframe")
            | local_name!("link")
            | local_name!("meta")
            | local_name!("noembed")
            | local_name!("noframes")
            | local_name!("param")
            | local_name!("rp")
            | local_name!("script")
            | local_name!("style")
            | local_name!("template")
            | local_name!("title") => style.display = Display::None,

            _ => style.display = Display::Inline,
        }
        style
    }

    /// `margin` is relative to the heading's own font size.
    fn heading(&mut self, scale: f32, margin: f32) {
        self.font_size *= scale;
        self.margin_block = self.font_size * margin;
        self.bold = true;
    }
}
