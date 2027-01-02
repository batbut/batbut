//! Lays out and paints pages with the Ahem font, where every glyph is a square
//! of 1em. At the default font size that makes a character 16 pixels wide.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use batbut::css::{FontFamily, Side};
use batbut::dom::{Dom, Element, NodeData, NodeId};
use batbut::fonts::Fonts;
use batbut::images::{Bitmap, Image, Images};
use batbut::layout::{Content, ImageBox, Layout, Line, Rect, layout};
use batbut::style::Styles;
use batbut::{html, paint};
use cosmic_text::{Color, SwashCache, fontdb};
use html5ever::{QualName, local_name, ns};

const EM: i32 = 16;
const RED: Color = Color::rgb(255, 0, 0);
const BLUE: Color = Color::rgb(0, 0, 255);

fn ahem() -> Fonts {
    let mut db = fontdb::Database::new();
    db.load_font_data(include_bytes!("fonts/Ahem.ttf").to_vec());
    db.set_serif_family("Ahem");
    db.set_sans_serif_family("Ahem");
    db.set_monospace_family("Ahem");
    Fonts::new("en-US".into(), db)
}

struct Page {
    dom: Dom,
    styles: Styles,
    images: Images,
    fonts: Fonts,
}

impl Page {
    fn new(html: &str) -> Self {
        Self::from_dom(html::parse(html.as_bytes()).unwrap())
    }

    fn from_dom(dom: Dom) -> Self {
        let fonts = ahem();
        Self {
            styles: Styles::new(&dom, &HashMap::new(), &fonts),
            dom,
            images: Images::default(),
            fonts,
        }
    }

    fn parts(&mut self) -> (Content<'_>, &mut Fonts) {
        let content = Content {
            dom: &self.dom,
            styles: &self.styles,
            images: &self.images,
        };
        (content, &mut self.fonts)
    }

    fn lay_out(&mut self, width: u32, scale: f32) -> Layout {
        let (content, fonts) = self.parts();
        layout(content, fonts, width, scale)
    }

    fn start(&mut self, width: u32) -> Layout {
        Layout::new(self.parts().0, width, 1.0)
    }

    fn extend(&mut self, layout: &mut Layout, bottom: f32) {
        let (content, fonts) = self.parts();
        layout.extend_to(content, fonts, bottom);
    }

    fn paint(&mut self, layout: &Layout, width: u32, height: u32, scroll: u32) -> Vec<u32> {
        let mut pixels = vec![0x0012_3456; (width * height) as usize];
        paint::paint(
            layout,
            &self.images,
            &mut self.fonts,
            &mut SwashCache::new(),
            &mut pixels,
            width,
            scroll,
        );
        pixels
    }
}

fn lay_out(page: &str, width: u32, scale: f32) -> Layout {
    Page::new(page).lay_out(width, scale)
}

/// The left edge and number of glyphs of every line, spaces included. Markers
/// of list items are lines of their own.
fn lines(page: &str, width: u32) -> Vec<(i32, usize)> {
    let layout = lay_out(page, width, 1.0);
    let line = |line| {
        let glyphs: Vec<_> = layout
            .runs(line)
            .iter()
            .flat_map(|run| layout.glyphs(run))
            .collect();
        (
            glyphs.first().map_or(0, |glyph| glyph.x as i32),
            glyphs.len(),
        )
    };
    layout.lines.iter().map(line).collect()
}

/// Every rect as left, top, right, bottom and color.
fn rects(page: &str, width: u32) -> Vec<([i32; 4], Color)> {
    let layout = lay_out(page, width, 1.0);
    let rect = |rect: &Rect| ([rect.left, rect.top, rect.right, rect.bottom], rect.color);
    layout.rects.iter().map(rect).collect()
}

/// Paints the top of a page and returns the color of every pixel.
fn pixels(page: &str, width: u32, height: u32) -> Vec<u32> {
    scrolled_pixels(page, width, height, 0)
}

fn scrolled_pixels(page: &str, width: u32, height: u32, scroll: u32) -> Vec<u32> {
    let mut page = Page::new(page);
    let layout = page.lay_out(width, 1.0);
    page.paint(&layout, width, height, scroll)
}

fn tops(page: &str) -> Vec<f32> {
    let layout = lay_out(page, 800, 1.0);
    layout.lines.iter().map(|line| line.top).collect()
}

fn assert_close(actual: &[f32], expected: &[f32]) {
    let close = actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(a, e)| (a - e).abs() < 0.01);
    assert!(close, "expected {expected:?}, got {actual:?}");
}

#[test]
fn text_starts_inside_the_body_margin() {
    assert_eq!(lines("hello", 800), [(8, 5)]);
    assert_close(&tops("hello"), &[8.0]);
}

#[test]
fn text_wraps_between_words() {
    // 8 characters fit: 144 pixels minus both body margins is 8em.
    let wrapped = lines("aaa bbb ccc", 144);
    assert_eq!(wrapped.len(), 2, "{wrapped:?}");
    assert_eq!(wrapped[1], (8, 3));
}

#[test]
fn long_words_overflow_instead_of_breaking() {
    assert_eq!(lines("aaaaaaaaaaaaaaaaaaaa", 144), [(8, 20)]);
}

#[test]
fn whitespace_collapses_across_inline_elements() {
    assert_eq!(lines("<p>\n  a <b> b</b>\n\tc  </p>", 800), [(8, 5)]);
    assert_eq!(lines("<div> <span> </span> </div>", 800), []);
}

#[test]
fn line_breaks_start_new_lines() {
    assert_eq!(lines("a<br>bb", 800), [(8, 1), (8, 2)]);
    assert_eq!(lines("a <br><br> bb<br>", 800), [(8, 1), (0, 0), (8, 2)]);
    assert_eq!(lines("<div><br></div>x", 800), [(0, 0), (8, 1)]);
}

#[test]
fn adjacent_margins_collapse_to_the_largest() {
    // The body margin (8) collapses with the paragraph margin (16).
    assert_close(&tops("<p>a</p><p>b</p>"), &[16.0, 16.0 + 19.2 + 16.0]);
    // h1: 32px text, 0.67em margins.
    let h1 = 32.0 * 0.67;
    assert_close(&tops("<h1>a</h1><p>b</p>"), &[h1, h1 + 38.4 + h1]);
}

#[test]
fn nested_blocks_are_indented() {
    let page = "<ul><li>a<ul><li>b</li></ul></li></ul><blockquote>c</blockquote>";
    // Each marker ends half an em before its item.
    let expected = [(24, 1), (48, 1), (64, 1), (88, 1), (48, 1)];
    assert_eq!(lines(page, 800), expected);
}

#[test]
fn text_around_a_block_is_separate() {
    assert_eq!(
        lines("<a>aa<div>b</div>ccc</a>", 800),
        [(8, 2), (8, 1), (8, 3)]
    );
}

#[test]
fn invisible_content_takes_no_space() {
    let page = "<title>t</title><style>p{}</style><script>s</script>\
        <template>t</template><p hidden>h</p><!-- c --><noscript>ok</noscript>";
    assert_eq!(lines(page, 800), [(8, 2)]);
}

#[test]
fn scale_applies_to_text_and_boxes() {
    let layout = lay_out("<p style='border-left: 1px solid'>ab", 800, 2.0);
    let [run] = layout.runs(&layout.lines[0]) else {
        panic!("expected one run");
    };
    let x: Vec<_> = layout.glyphs(run).iter().map(|g| g.x as i32).collect();
    assert_eq!(layout.lines[0].top, 32.0);
    assert_eq!(x, [18, 18 + 2 * EM]);
    assert_eq!(layout.rects[0].right - layout.rects[0].left, 2);
}

/// That many elements in each other around a text, and the innermost one. Built by hand
/// because the parser gets slow at this depth.
fn nested(depth: usize) -> (Dom, NodeId) {
    let mut dom = Dom::default();
    let mut parent = Dom::DOCUMENT;
    for _ in 0..depth {
        let div = dom.create(NodeData::Element(Element {
            name: QualName::new(None, ns!(html), local_name!("div")),
            attributes: Vec::new(),
        }));
        dom.append(parent, div);
        parent = div;
    }
    dom.append_text(parent, "deep".into());
    (dom, parent)
}

#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    let (dom, _) = nested(100_000);
    assert_eq!(Page::from_dom(dom).lay_out(800, 1.0).lines.len(), 1);
}

#[test]
fn padding_and_border_surround_the_content() {
    let page = "<body style='margin:0'><div style='margin:10px; padding:5px 6px; \
        border:2px solid red; background:blue'>a</div>";
    assert_eq!(lines(page, 100), [(10 + 2 + 6, 1)]);
    // Text is 19.2 pixels high.
    let (top, bottom) = (10, 10 + 2 + 5 + 19 + 5 + 2);
    assert_eq!(
        rects(page, 100),
        [
            ([10, top, 90, bottom], BLUE),
            ([10, top, 90, top + 2], RED),
            ([88, top, 90, bottom], RED),
            ([10, bottom - 2, 90, bottom], RED),
            ([10, top, 12, bottom], RED),
        ]
    );
}

#[test]
fn width_and_auto_margins_center_a_block() {
    let left_and_right = |css: &str| {
        let page = format!("<body style='margin:0'><div style='background:red; {css}'>a");
        let [left, _, right, _] = rects(&page, 200)[0].0;
        (left, right)
    };
    assert_eq!(left_and_right("width:100px"), (0, 100));
    assert_eq!(left_and_right("width:50%; margin:0 auto"), (50, 150));
    assert_eq!(left_and_right("max-width:60px; margin:auto"), (70, 130));
    assert_eq!(left_and_right("max-width:600px; margin:auto"), (0, 200));
    assert_eq!(left_and_right("width:20px; margin-left:auto"), (180, 200));
    assert_eq!(left_and_right("width:100px; padding:0 10px"), (0, 120));
    let border_box = "width:100px; padding:0 10px; box-sizing:border-box";
    assert_eq!(left_and_right(border_box), (0, 100));
}

#[test]
fn margins_collapse_through_parents_without_edges() {
    let top_of_background = |css: &str| {
        let page =
            format!("<body style='margin:0'><div style='background:red; {css}'><p>a</p></div>");
        let [_, top, _, bottom] = rects(&page, 200)[0].0;
        (top, bottom)
    };
    // The paragraph's margins stick out of the div, unless padding keeps them in.
    assert_eq!(top_of_background(""), (16, 35));
    assert_eq!(top_of_background("padding:1px"), (0, 1 + 16 + 19 + 16 + 1));
    assert_eq!(top_of_background("margin-top:20px"), (20, 39));
}

#[test]
fn negative_margins_pull_content_up() {
    let page = "<body style='margin:0'><p style='margin:10px 0'>a<p style='margin:-4px 0'>b";
    assert_close(&tops(page), &[10.0, 10.0 + 19.2 + 10.0 - 4.0]);
}

#[test]
fn empty_blocks_only_take_space_for_their_edges() {
    let page = "<body style='margin:0'>a<div style='margin:5px'></div>b<hr>c";
    // The rule has a margin of half an em and a border of one pixel all around.
    let b = 19.2 + 5.0;
    assert_close(&tops(page), &[0.0, b, b + 19.2 + 8.0 + 2.0 + 8.0]);
}

#[test]
fn text_align() {
    let left = |align: &str| {
        let page = format!("<body style='margin:0; text-align:{align}'>aa");
        lines(&page, 100)[0].0
    };
    assert_eq!(left("left"), 0);
    assert_eq!(left("center"), (100 - 2 * EM) / 2);
    assert_eq!(left("right"), 100 - 2 * EM);
}

#[test]
fn preformatted_text_keeps_spaces_and_line_breaks() {
    let page = "<pre style='font-size:16px'>\na  b\n\n  c d e f</pre>";
    assert_eq!(lines(page, 60), [(8, 4), (0, 0), (8, 9)]);
    // Collapsed lines still wrap with `pre-line`.
    let page = "<p style='white-space:pre-line'>a   b\nc";
    assert_eq!(lines(page, 800), [(8, 3), (8, 1)]);
}

#[test]
fn inline_elements_have_their_own_style() {
    let layout = lay_out("a<span style='color:red'>b<i>c</i></span>d", 800, 1.0);
    let runs = layout.runs(&layout.lines[0]);
    let summary: Vec<_> = runs
        .iter()
        .map(|run| (run.color, layout.glyphs(run).len()))
        .collect();
    let black = Color::rgb(0, 0, 0);
    assert_eq!(summary[0], (black, 1));
    assert_eq!(summary.last(), Some(&(black, 1)));
    let red: usize = summary.iter().filter(|r| r.0 == RED).map(|r| r.1).sum();
    assert_eq!(red, 2);
}

#[test]
fn larger_inline_text_makes_its_line_higher() {
    let page = "a<br>b<span style='font-size:32px'>c</span><br>d";
    assert_close(&tops(page), &[8.0, 8.0 + 19.2, 8.0 + 19.2 + 38.4]);
}

#[test]
fn inline_backgrounds_and_underlines_follow_the_text() {
    let page = "<body style='margin:0'>a <span style='background:red'>b<b>c</b></span> \
        <u style='color:blue'>d</u>";
    let horizontal: Vec<_> = rects(page, 800)
        .into_iter()
        .map(|([left, _, right, _], color)| (left / EM, right / EM, color))
        .collect();
    let (b, c) = ((2, 3, RED), (3, 4, RED));
    assert_eq!(horizontal, [b, c, (5, 6, BLUE)]);
}

#[test]
fn underlines_stop_before_the_space_a_line_wraps_at() {
    let page = "<body style='margin:0'><u>aaa bbb</u>";
    let right: Vec<_> = rects(page, 80).iter().map(|(rect, _)| rect[2]).collect();
    assert_eq!(right, [3 * EM, 3 * EM]);
}

#[test]
fn list_items_are_numbered() {
    // Only the number of digits is visible in this font, plus the period.
    let page = "<ol start=9><li>a<li>b<li value=100>c<li><p>d</ol>";
    let markers: Vec<_> = lines(page, 800).into_iter().step_by(2).collect();
    let ends: Vec<_> = markers
        .iter()
        .map(|&(left, glyphs)| left + glyphs as i32 * EM)
        .collect();
    assert_eq!(
        markers.iter().map(|m| m.1).collect::<Vec<_>>(),
        [2, 3, 4, 4]
    );
    assert_eq!(ends, [40; 4]);
}

#[test]
fn empty_list_items_keep_their_marker() {
    assert_eq!(lines("<ul><li></li><li>b</ul>", 800).len(), 4);
    assert_close(&tops("<ul><li></li><li>b</ul>"), &[16.0, 16.0, 35.2, 35.2]);
    assert_eq!(
        lines("<ul style='list-style:none'><li>b</ul>", 800),
        [(48, 1)]
    );
}

#[test]
fn zero_sizes_are_harmless() {
    let page = "<p style='font-size:0'>gone<p style='line-height:0'>a<sup>b</sup>\
        <p style='width:0; padding:0 50%'>c d";
    assert_eq!(lines(page, 0).len(), 3);
}

#[test]
fn paints_glyphs_black_on_white() {
    let width = 40;
    let pixels = pixels("X", width, 40);
    let black: Vec<_> = (0..pixels.len() as u32)
        .filter(|&i| pixels[i as usize] == 0)
        .map(|i| (i % width, i / width))
        .collect();
    let white = pixels.iter().filter(|&&pixel| pixel == 0x00FF_FFFF).count();

    assert_eq!(black.len(), 16 * 16);
    assert_eq!(black.len() + white, pixels.len());
    assert_eq!(black[0].0, 8);
    assert_eq!(black.last().unwrap().0, 8 + 15);
}

#[test]
fn page_background_covers_the_window() {
    let page = "<body style='background:#010203; margin:0'><p style='background:#040506'>\
        <span style='color:#070809'>X";
    let pixels = pixels(page, 32, 64);
    assert_eq!(pixels[0], 0x0001_0203);
    assert_eq!(pixels[32 * 64 - 1], 0x0001_0203);
    // The paragraph starts below its margin, with the glyph on its left half.
    assert_eq!(pixels[32 * 26 + 2], 0x0007_0809);
    assert_eq!(pixels[32 * 26 + 30], 0x0004_0506);
}

#[test]
fn painting_clips_to_the_buffer() {
    let pixels = pixels("<p>XXXXXXXXXX<p>X<p>X<p>X", 20, 20);
    assert!(pixels.contains(&0));
}

/// A page with something of everything that layout has to keep track of.
fn long_page() -> String {
    let section = "<section style='border: 1px solid; margin: 5px'><h2>aa</h2>\
        <p>bb <b>cc</b> dd ee ff gg</p><ol start=3><li>hh<li>ii</ol>\
        <pre>jj\nkk</pre></section>";
    format!("<body style='background: red'>{}", section.repeat(50))
}

#[test]
fn layout_stops_below_what_is_needed() {
    let mut page = Page::new(&long_page());
    let whole = page.lay_out(200, 1.0);

    let mut partial = page.start(200);
    page.extend(&mut partial, 1000.0);
    assert!(!partial.is_complete());
    assert!(partial.height >= 1000.0 && partial.height < 1200.0);
    // Every section is the same, so the guess should be good.
    let estimate = partial.estimated_height(&page.dom) / whole.height;
    assert!((0.9..1.1).contains(&estimate), "{estimate}");

    // The last section is not finished, but already has its borders.
    let bottom = partial.rects.iter().map(|rect| rect.bottom).max();
    assert_eq!(bottom, Some(partial.height.round() as i32));
}

fn assert_same_layout(actual: &Layout, expected: &Layout) {
    assert_eq!(actual.height, expected.height);
    assert_eq!(actual.rects, expected.rects);
    assert_eq!(actual.images, expected.images);
    assert_eq!(
        format!("{:?}", actual.lines),
        format!("{:?}", expected.lines)
    );
    assert_eq!(format!("{:?}", actual.runs), format!("{:?}", expected.runs));
}

#[test]
fn layout_in_steps_gives_the_same_result() {
    let mut page = Page::new(&long_page());
    let whole = page.lay_out(200, 1.0);

    let mut stepwise = page.start(200);
    let mut bottom = 0.0;
    while !stepwise.is_complete() {
        bottom += 10.0;
        page.extend(&mut stepwise, bottom);
    }
    assert_same_layout(&stepwise, &whole);
}

#[test]
fn preformatted_text_keeps_empty_lines() {
    assert_eq!(lines("<pre>a\n\nb</pre>", 800).len(), 3);
    assert_eq!(lines("<pre>a\n\n</pre>", 800).len(), 2);
    assert_eq!(lines("<pre>a\n</pre>", 800).len(), 1);
}

#[test]
fn many_line_breaks_are_laid_out_in_pieces() {
    for (line, count) in [
        ("<br>", 10_000),
        ("aaa bbb<br>", 2000),
        ("a <br> b<br>", 2000),
    ] {
        let mut page = Page::new(&line.repeat(count));
        let mut partial = page.start(800);
        page.extend(&mut partial, 600.0);
        assert!(!partial.is_complete(), "{line}");

        // Every line is still one line, and no line is added between pieces.
        let layout = page.lay_out(800, 1.0);
        let tops: Vec<_> = layout.lines.iter().map(|line| line.top).collect();
        assert_eq!(tops.len(), count * line.matches("<br>").count());
        let height = tops[1] - tops[0];
        assert!(
            tops.windows(2)
                .all(|two| (two[1] - two[0] - height).abs() < 0.1)
        );
    }
}

#[test]
fn long_preformatted_text_is_laid_out_in_pieces() {
    let line = "a".repeat(99);
    let page = format!(
        "<pre style='margin: 0'>{}</pre>",
        format!("{line}\n\n").repeat(100)
    );
    let lines = lines(&page, 800);
    assert_eq!(lines.len(), 200);
    assert_eq!((lines[0], lines[1]), ((8, 99), (0, 0)));
    assert_eq!((lines[198], lines[199]), ((8, 99), (0, 0)));
}

#[test]
fn position_survives_a_change_of_width() {
    let mut page = Page::new(&long_page());
    let wide = page.lay_out(800, 1.0);
    let narrow = page.lay_out(150, 1.0);

    for top in [0.0, 5.0, 1234.0] {
        let mut target = page.start(150);
        let (content, fonts) = page.parts();
        let moved = target.find(content, fonts, wide.anchor(top));
        assert!(!target.is_complete());
        assert_eq!(moved == 0.0, top == 0.0);

        let mut target = page.start(800);
        let (content, fonts) = page.parts();
        let back = target.find(content, fonts, narrow.anchor(moved));
        assert_close(&[back], &[top]);
    }
}

#[test]
fn scrolling_moves_everything_up() {
    let page = long_page();
    let whole = pixels(&page, 200, 900);
    let scrolled = scrolled_pixels(&page, 200, 300, 517);
    assert!(scrolled == whole[200 * 517..200 * 817]);
}

#[test]
fn scrollbar_shows_the_visible_part() {
    let bar = |scroll, page_height| {
        let mut pixels = vec![0; 100 * 100];
        paint::paint_scrollbar(&mut pixels, 100, scroll, page_height, 1.0);
        let rows: Vec<_> = (0..100).filter(|row| pixels[row * 100 + 99] != 0).collect();
        rows.first().copied().zip(rows.last().copied())
    };
    assert_eq!(bar(0, 100.0), None);
    assert_eq!(bar(0, 200.0), Some((0, 49)));
    assert_eq!(bar(100, 200.0), Some((50, 99)));
    // Still visible on a very long page.
    assert_eq!(bar(1_000_000 - 100, 1_000_000.0), Some((76, 99)));
}

#[test]
fn only_fonts_in_use_are_opened() {
    let mut db = fontdb::Database::new();
    db.load_font_data(include_bytes!("fonts/Ahem.ttf").to_vec());
    let ahem = db.faces().next().unwrap().clone();
    for name in ["Other", "Another"] {
        let mut face = ahem.clone();
        face.families[0].0 = name.into();
        db.push_face_info(face);
    }
    db.set_serif_family("Ahem");
    let mut fonts = Fonts::new("en-US".into(), db);
    let images = Images::default();
    let mut in_use = |page: &str| {
        let dom = &html::parse(page.as_bytes()).unwrap();
        let styles = &Styles::new(dom, &HashMap::new(), &fonts);
        let content = Content {
            dom,
            styles,
            images: &images,
        };
        layout(content, &mut fonts, 800, 1.0);
        fonts.system().db().len()
    };
    assert_eq!(in_use("<p style='font-family: Other'></p>a<b>b</b>"), 1);
    assert_eq!(in_use("<p style='font-family: other'>a</p>"), 2);
    assert_eq!(in_use("<p style='font-family: other'>a</p>"), 2);
}

#[test]
fn fallback_fonts_are_found_by_character() {
    let mut fonts = ahem();
    assert!(!fonts.add_fallbacks(['\u{10FFFF}'].into_iter()));
    assert!(fonts.add_fallbacks(['a'].into_iter()));
    // It is in use now, so there is nothing to gain from trying again.
    assert!(!fonts.add_fallbacks(['a', 'b'].into_iter()));
    assert!(fonts.find(&FontFamily::Named("AHEM".into())).is_some());
}

/// The node of the image with this `alt` text.
fn image_node(page: &Page, alt: &str) -> NodeId {
    let mut next = Some(Dom::DOCUMENT);
    while let Some(node) = next {
        if let NodeData::Element(element) = &page.dom.node(node).data
            && element.attribute(&local_name!("alt")) == Some(alt)
        {
            return node;
        }
        next = page.dom.next(node, true);
    }
    panic!("no image {alt}");
}

/// Left, top, width and height of every image.
fn places(layout: &Layout) -> Vec<[f32; 4]> {
    let place = |image: &ImageBox| [image.left, image.top, image.width, image.height];
    layout.images.iter().map(place).collect()
}

fn loaded(width: u32, height: u32) -> Image {
    Image::Loaded {
        size: (width, height),
        bitmap: None,
    }
}

#[test]
fn inline_images_stand_on_the_baseline() {
    let page = "<body style='margin: 0'>ab<img src=x width=20 height=100>cd<br>ef";
    let layout = lay_out(page, 800, 1.0);
    // Ahem text goes 12.8 pixels above and 3.2 below its baseline, and the line
    // is 19.2 pixels high.
    let baseline = 1.6 + 12.8;
    assert_eq!(places(&layout), [[32.0, 0.0, 20.0, 100.0]]);
    assert_close(&tops(page), &[0.0, 100.0 + 19.2 - baseline]);
    assert_eq!(layout.runs(&layout.lines[0])[0].baseline, 100.0);
    // Two glyphs, the image, and two more glyphs.
    let runs = layout.runs(&layout.lines[0]);
    let last = layout.glyphs(runs.last().unwrap()).last().unwrap();
    assert_eq!(last.x.round(), 32.0 + 20.0 + 16.0);
}

#[test]
fn images_can_be_aligned_to_the_line() {
    let top = |align: &str| {
        let page = format!(
            "<body style='margin: 0'>a<img src=x width=9 height=100 style='vertical-align: {align}'>"
        );
        let layout = lay_out(&page, 800, 1.0);
        (layout.height, layout.runs[0].baseline)
    };
    let baseline = 1.6 + 12.8_f32;
    assert_eq!(top("top"), (100.0, baseline.trunc()));
    assert_eq!(top("bottom").1, (100.0 - 19.2 + baseline).trunc());
    assert_eq!(top("middle").1, 50.0 + 4.0);
    assert_eq!(top("-10px").1, 100.0 - 10.0);
}

#[test]
fn block_images_are_centered_by_auto_margins() {
    let page = "<body style='margin: 0'>a<img src=x width=100 height=50 \
        style='display: block; margin: 10px auto; border: 1px solid'>b";
    let layout = lay_out(page, 300, 1.0);
    assert_eq!(places(&layout), [[100.0, 19.2 + 10.0 + 1.0, 100.0, 50.0]]);
    assert_close(&tops(page), &[0.0, 19.2 + 10.0 + 52.0 + 10.0]);
    assert_eq!(layout.rects[0].left, 99);
}

#[test]
fn css_overrides_image_attributes() {
    let size = |css: &str| {
        let page = format!("<style>img {{ {css} }}</style><img src=x width=400 height=200>");
        let [_, _, width, height] = places(&lay_out(&page, 216, 1.0))[0];
        (width, height)
    };
    assert_eq!(size(""), (400.0, 200.0));
    assert_eq!(size("max-width: 100%; height: auto"), (200.0, 100.0));
    assert_eq!(size("width: 50%; height: 10px"), (100.0, 10.0));
}

#[test]
fn images_without_source_show_their_text() {
    assert_eq!(lines("a<img alt='bcd'>", 800), [(8, 4)]);
    assert_eq!(lines("a<img alt=''>", 800), [(8, 1)]);
    let mut page = Page::new("<img src=x alt=abc>");
    assert_eq!(page.lay_out(800, 1.0).images.len(), 1);
    page.images.insert(image_node(&page, "abc"), Image::Failed);
    let layout = page.lay_out(800, 1.0);
    assert!(layout.images.is_empty());
    assert_eq!(layout.lines.len(), 1);
}

#[test]
fn huge_paragraphs_are_laid_out_in_pieces() {
    let text = "word ".repeat(40_000);
    let layout = lay_out(&format!("<p>a <b>{text}</b>"), 800, 1.0);
    let glyphs: usize = layout
        .lines
        .iter()
        .map(|line| glyph_count(&layout, line))
        .sum();
    // Spaces at the end of lines may be left out, but no words.
    assert!((160_000..=200_002).contains(&glyphs), "{glyphs}");
    // All lines are equally far apart, also where a piece ends.
    let gaps: Vec<_> = layout
        .lines
        .windows(2)
        .map(|two| two[1].top - two[0].top)
        .collect();
    assert!(gaps.iter().all(|gap| (gap - gaps[0]).abs() < 0.1));

    let layout = lay_out(&format!("<p>{}", "a".repeat(300_000)), 800, 1.0);
    assert_eq!(layout.lines.len(), 3);
}

#[test]
fn long_words_without_a_font_take_little_time() {
    let start = std::time::Instant::now();
    let layout = lay_out(&format!("<p>{}", "\u{10FFFF}".repeat(50_000)), 800, 1.0);
    assert!(!layout.lines.is_empty());
    // About a hundred times as long as it should take.
    assert!(start.elapsed().as_secs() < 60);
}

fn glyph_count(layout: &Layout, line: &Line) -> usize {
    let runs = layout.runs(line).iter();
    runs.map(|run| layout.glyphs(run).len()).sum()
}

#[test]
fn broken_images_become_text_of_their_own() {
    let html =
        "<style>img { color: red; display: block; margin: 0 }</style>a<img src=x alt='b c'>d";
    let mut page = Page::new(html);
    let image = page.lay_out(800, 1.0).images[0].node;
    page.images.insert(image, Image::Failed);
    let layout = page.lay_out(800, 1.0);
    assert!(layout.images.is_empty());
    let colors: Vec<_> = layout
        .lines
        .iter()
        .map(|line| layout.runs(line)[0].color)
        .collect();
    assert_eq!(colors, [Color::rgb(0, 0, 0), RED, Color::rgb(0, 0, 0)]);
}

#[test]
fn images_that_fail_later_give_the_same_page() {
    for html in [
        "<div style='background:red'><img src=x></div><p>text",
        "a<div style='border:1px solid'><div style='background:red'><img src=x></div></div>b",
        "<div style='background:red'><p style='background:lime'><img src=x></p>a</div>b",
    ] {
        let mut page = Page::new(html);
        let mut layout = page.lay_out(800, 1.0);
        let image = layout.images[0].node;
        page.images.insert(image, Image::Failed);
        assert!(layout.rewind(&HashSet::from([image])));
        page.extend(&mut layout, f32::INFINITY);
        assert_same_layout(&layout, &page.lay_out(800, 1.0));
    }
}

#[test]
fn an_image_that_failed_does_not_split_the_line_below_the_text() {
    let mut page = Page::new("<u>aa<img src=x>bb</u>");
    let image = page.lay_out(800, 1.0).images[0].node;
    page.images.insert(image, Image::Failed);
    let rects = page.lay_out(800, 1.0).rects;
    assert_eq!(rects.len(), 1);
    assert_eq!((rects[0].left, rects[0].right), (8, 8 + 4 * EM));
}

#[test]
fn images_for_counting_readers_are_left_out() {
    let page = "<img src=x width=1 height=1 alt=a><img src=x width=0 height=0>";
    assert!(lay_out(page, 800, 1.0).images.is_empty());
    assert_eq!(
        lay_out("<img src=x width=1 height=9>", 800, 1.0)
            .images
            .len(),
        1
    );
}

#[test]
fn layout_continues_from_an_image_once_its_size_is_known() {
    let text = "<p>aaa bbb ccc</p>".repeat(20);
    let html = format!(
        "{text}<div style='border: 1px solid'>x <b>y<img src=1 alt=first></b> z</div>{text}\
         <img src=2 alt=second width=10>{text}"
    );
    let mut page = Page::new(&html);
    let mut layout = page.lay_out(200, 1.0);
    for (alt, width, height) in [("second", 30, 60), ("first", 70, 90)] {
        let node = image_node(&page, alt);
        let before = layout.height;
        page.images.insert(node, loaded(width, height));
        layout.rewind(&HashSet::from([node]));
        page.extend(&mut layout, f32::INFINITY);
        assert!(layout.height > before);
        assert_same_layout(&layout, &page.lay_out(200, 1.0));

        // Its size is final now, so nothing has to be done again.
        layout.rewind(&HashSet::from([node]));
        assert!(layout.is_complete());
    }
}

#[test]
fn images_are_drawn_and_stretched() {
    let mut page = Page::new(
        "<body style='margin: 0; background: blue'><img src=x alt=i width=4 height=2 \
         style='vertical-align: top'>",
    );
    let node = image_node(&page, "i");
    let layout = page.lay_out(6, 1.0);
    let mut draw = |width, height, pixels: &[u32]| {
        let bitmap = Bitmap {
            width,
            height,
            pixels: pixels.into(),
            opaque: pixels.iter().all(|pixel| pixel >> 24 == 255),
        };
        let image = Image::Loaded {
            size: (width, height),
            bitmap: Some(Arc::new(bitmap)),
        };
        page.images.insert(node, image);
        page.paint(&layout, 6, 2, 0)
    };

    let (r, g) = (0xFFFF_0000, 0xFF00_FF00);
    let (red, green, blue) = (0xFF_0000, 0xFF00, 0xFF);
    assert_eq!(
        draw(4, 2, &[r, g, r, g, g, g, g, g]),
        [
            [red, green, red, green, blue, blue],
            [green, green, green, green, blue, blue]
        ]
        .concat()
    );
    // Half of the red and blue each, where alpha is half.
    let half = draw(4, 2, &[0x8080_0000; 8]);
    assert_eq!(half[0], 0x0080_007F);
    // Nothing at all where it is transparent.
    assert_eq!(draw(4, 2, &[0; 8]), [blue; 12]);
    // One pixel becomes eight.
    let stretched = draw(1, 1, &[r]);
    assert_eq!(stretched[..6], [red, red, red, red, blue, blue]);
}

/// Gives `node` its image, like the window does, and returns where `top` went.
fn arrive(page: &mut Page, layout: &mut Layout, node: NodeId, image: Image, top: f32) -> f32 {
    let anchor = layout.anchor(top);
    page.images.insert(node, image);
    layout.rewind(&HashSet::from([node]));
    let (content, fonts) = page.parts();
    let found = layout.find(content, fonts, anchor);
    page.extend(layout, f32::INFINITY);
    found
}

/// Scrolls to the tenth line from the end, lets the image called `i` arrive, and
/// checks that the line did not move.
fn assert_line_stays(html: &str) {
    let line = |layout: &Layout| layout.lines[layout.lines.len() - 10].top;
    // Also if the line before it is still partly visible.
    for distance in [0.0, 7.0] {
        let mut page = Page::new(html);
        let mut layout = page.lay_out(800, 1.0);
        let node = image_node(&page, "i");
        let top = line(&layout) - distance;
        let found = arrive(&mut page, &mut layout, node, loaded(100, 600), top);
        assert_close(&[found], &[line(&layout) - distance]);
    }
}

#[test]
fn an_image_does_not_move_the_text_around_it() {
    let lines = |letter: &str, count| format!("{letter}<br>").repeat(count);
    let body = "<body style='margin: 0'><p style='margin: 0'>";
    // In the same paragraph, below and above the line.
    assert_line_stays(&format!("{body}{}<img src=x alt=i>", lines("a", 20)));
    let image = format!("{}<img src=x alt=i><br>", lines("a", 5));
    assert_line_stays(&format!("{body}{image}{}", lines("b", 20)));
    // In a paragraph of its own.
    for style in ["", " style='display: block'"] {
        let image = format!("<div><img src=x alt=i{style}></div>");
        assert_line_stays(&format!("{body}a{image}{}", "<p>b".repeat(20)));
    }
}

#[test]
fn an_image_that_wraps_the_text_differently_hardly_moves_it() {
    let text = "aaa bbb ".repeat(50);
    let mut page = Page::new(&format!("{text}<img src=x alt=i> {text}"));
    let mut layout = page.lay_out(800, 1.0);
    let node = image_node(&page, "i");
    let (top, height) = (layout.lines[layout.lines.len() - 3].top, layout.height);
    let found = arrive(&mut page, &mut layout, node, loaded(100, 600), top);
    let moved = found - top - (layout.height - height);
    assert!(moved.abs() < 20.0, "{moved}");
}

#[test]
fn an_image_that_fails_does_not_move_the_text() {
    let after = "<p>b".repeat(50);
    for image in [
        "<div><img src=x></div>",
        "<div><img src=x style='display: block'></div>",
        "<ul><li><img src=x></ul><ul><li></li><li>a</ul>",
        // Long enough for several lines.
        "<div><img src=x alt='aaa bbb ccc ddd eee fff ggg hhh'></div>",
        "a<br>a<br><img src=x alt='aaa bbb ccc ddd eee fff ggg hhh'><br>a<br>a<br>a",
    ] {
        let mut page = Page::new(&format!("<p>a<p>a{image}{after}"));
        let mut layout = page.lay_out(200, 1.0);
        let node = layout.images[0].node;
        for below in [20, 51] {
            page.images = Images::default();
            layout.rewind(&HashSet::from([node]));
            page.extend(&mut layout, f32::INFINITY);
            let top = layout.lines[layout.lines.len() - below].top;
            let found = arrive(&mut page, &mut layout, node, Image::Failed, top);
            let line = &layout.lines[layout.lines.len() - below];
            assert_close(&[found], &[line.top]);
        }
    }
}

#[test]
fn an_icon_that_fails_in_many_places_does_not_move_the_text() {
    // Lines that are too short to hide a small mistake. The one to look at is the
    // tenth from the end.
    let (items, breaks) = ("<li>b".repeat(20), "b<br>".repeat(20));
    for page in [
        format!("<ul>{}{items}", "<li><img src=x> a".repeat(40)),
        format!("<p>{}{breaks}", "a <img src=x><br>".repeat(40)),
        format!("<p>{}{breaks}", "a <img src=x> a<br>".repeat(40)),
        format!("<pre>{}{}", "a<img src=x>a\n".repeat(40), "b\n".repeat(20)),
        format!(
            "<p style='white-space: pre-line'>{}{}",
            "a <img src=x>\n".repeat(40),
            "b\n".repeat(20)
        ),
    ] {
        let mut page = Page::new(&page);
        let mut layout = page.lay_out(800, 1.0);
        let line = |layout: &Layout| layout.lines[layout.lines.len() - 10].top;
        let top = line(&layout);
        for image in &layout.images {
            page.images.insert(image.node, Image::Failed);
        }
        let first = layout.images[0].node;
        let found = arrive(&mut page, &mut layout, first, Image::Failed, top);
        assert_close(&[found], &[line(&layout)]);
    }
}

#[test]
fn scrolling_past_the_layout_survives_an_image() {
    let mut page = Page::new(&format!("<img src=x alt=i>{}", "<p>a".repeat(500)));
    let mut layout = page.start(800);
    page.extend(&mut layout, 1200.0);
    let (node, top) = (image_node(&page, "i"), 5000.0);
    assert!(layout.height < top);
    let found = arrive(&mut page, &mut layout, node, loaded(10, 100), top);
    assert!((top..=top + 100.0).contains(&found), "{found}");
}

#[test]
fn an_image_does_not_move_other_images() {
    let image = "<img src=x width=100 height=100 style='display: block'>";
    let page = format!(
        "<img src=x alt=i style='display: block'>{}",
        image.repeat(20)
    );
    let mut page = Page::new(&page);
    let mut layout = page.lay_out(800, 1.0);
    let node = image_node(&page, "i");
    let top = layout.images[10].top;
    let found = arrive(&mut page, &mut layout, node, loaded(100, 600), top);
    assert_close(&[found], &[layout.images[10].top]);
}

#[test]
fn the_start_of_the_page_stays_visible() {
    for style in ["", " style='display: block'"] {
        let page = format!("<body style='margin: 0'><img src=x alt=i{style}><div>a</div><p>b");
        let mut page = Page::new(&page);
        let mut layout = page.lay_out(800, 1.0);
        let node = image_node(&page, "i");
        let found = arrive(&mut page, &mut layout, node, loaded(100, 600), 0.0);
        assert_eq!(found, 0.0);
    }
}

#[test]
fn the_end_can_be_remembered() {
    let mut page = Page::new(&long_page());
    let mut layout = page.lay_out(200, 1.0);
    let anchor = layout.anchor(f32::INFINITY);
    let (content, fonts) = page.parts();
    let found = layout.find(content, fonts, anchor);
    assert_close(&[found], &[layout.height]);
}

#[test]
fn large_glyphs_do_not_fill_the_memory() {
    let html: String = (0..40)
        .map(|i| {
            format!(
                "<p style='margin:0;line-height:0;font-size:{}px'>x",
                900 + i
            )
        })
        .collect();
    let mut page = Page::new(&html);
    let layout = page.lay_out(800, 1.0);
    let mut glyphs = SwashCache::new();
    let mut pixels = vec![0; 800 * 600];
    paint::paint(
        &layout,
        &page.images,
        &mut page.fonts,
        &mut glyphs,
        &mut pixels,
        800,
        0,
    );
    let images = glyphs.image_cache.values().flatten();
    let bytes: usize = images.map(|image| image.data.len()).sum();
    assert!(bytes <= 16 << 20, "{bytes}");
}

#[test]
fn extreme_sizes_do_not_hide_the_rest_of_the_page() {
    let image = "<img src=x width=0.000000000000000000000000000001 height=1000000000
        style='width:100px;height:auto'><p>after";
    let line = "<p style='font:1000px/1000000 serif'>a<br>b<br>c</p>
        <p style='border-top:1px solid'>after";
    let wide =
        "<div style='margin-left:-1000000px'>".repeat(3000) + "<img src=x width=5 height=5>after";
    for html in [image, line, &wide] {
        let mut page = Page::new(html);
        let layout = page.lay_out(800, 1.0);
        assert!(layout.is_complete(), "{html}");
        assert!(layout.height.is_finite(), "{html}");
        assert_eq!(lines(html, 800).last().unwrap().1, 5, "{html}");
        for scroll in [0, 1_000_000, u32::MAX] {
            page.paint(&layout, 100, 100, scroll);
        }
    }
}

#[test]
fn glyphs_outside_the_window_are_not_drawn() {
    let page = "<body style='margin:0'><p style='margin:0;white-space:nowrap'>";
    let text: String = ('A'..='Z').collect();
    let mut page = Page::new(&format!("{page}{text}"));
    let layout = page.lay_out(32, 1.0);
    let mut glyphs = SwashCache::new();
    let mut pixels = vec![0; 32 * 20];
    paint::paint(
        &layout,
        &page.images,
        &mut page.fonts,
        &mut glyphs,
        &mut pixels,
        32,
        0,
    );
    let count = glyphs.image_cache.len();
    assert!((2..=5).contains(&count), "{count}");
}

#[test]
fn piles_of_layers_are_cut_off() {
    let (width, height) = (20, 20);
    // The color of the pixel in the middle tells which layer was painted last.
    let last = |count: u32, element: &dyn Fn(u32) -> String| {
        let html: String = (1..=count).map(element).collect();
        let mut page = Page::new(&format!("<body style='margin: 0'>{html}"));
        let layout = page.lay_out(width, 1.0);
        for (i, place) in layout.images.iter().enumerate() {
            let bitmap = Bitmap {
                width: 1,
                height: 1,
                pixels: [0xFF00_0001 + i as u32].into(),
                opaque: true,
            };
            let bitmap = Some(Arc::new(bitmap));
            let image = Image::Loaded {
                size: (1, 1),
                bitmap,
            };
            page.images.insert(place.node, image);
        }
        page.paint(&layout, width, height, 0)[(width * height / 2 + width / 2) as usize]
    };
    let image = |_| {
        "<img src=x style='display: block; width: 90px; height: 90px; margin-bottom: -90px'>".into()
    };
    let rect = |i| {
        format!("<div style='background: #{i:06x}; padding-top: 90px; margin-bottom: -90px'></div>")
    };
    let text =
        |i| format!("<p style='margin: 0; line-height: 0; font-size: 90px; color: #{i:06x}'>x");
    for element in [&image as &dyn Fn(u32) -> String, &rect, &text] {
        assert_eq!(last(20, element), 20);
        let painted = last(200, element);
        assert!((50..100).contains(&painted), "{painted}");
    }

    // Tiny glyphs take time as well. Lines are at least 0.01 pixels high.
    let tiny = |i| {
        let style = "margin: 0 0 -0.01px 8px; line-height: 0; font-size: 5px";
        let first = if i == 1 { "padding-top: 10px" } else { "" };
        format!("<p style='{style}; color: #{i:06x}; {first}'>x")
    };
    assert_eq!(last(100, &tiny), 100);
    let painted = last(600, &tiny);
    assert!((200..400).contains(&painted), "{painted}");
}

const GRAY: Color = Color::rgb(128, 128, 128);
const FIELD: Color = Color::rgb(0xf4, 0xf4, 0xf4);
const BUTTON: Color = Color::rgb(0xdd, 0xdd, 0xdd);

/// Whether two pages look the same.
fn look_alike(a: &str, b: &str) -> bool {
    let size = |page| (lay_out(page, 600, 1.0).height, pixels(page, 600, 400));
    size(a) == size(b)
}

fn count(page: &str, color: Color) -> usize {
    let color = color.0 & 0xff_ffff;
    let pixels = pixels(page, 600, 400);
    pixels.iter().filter(|&&p| p & 0xff_ffff == color).count()
}

fn first(page: &Page, name: &str) -> NodeId {
    let is_it = |&node: &NodeId| matches!(&page.dom.node(node).data, NodeData::Element(element) if &*element.name.local == name);
    page.dom.page_nodes().find(is_it).unwrap()
}

#[test]
fn fields_show_their_value_in_a_box() {
    // A space, the text, half of an em for each of the 2 other characters, and the edge.
    let right = 8 + 16 * 3 + 21;
    let boxed = [
        ([8, 9, right, 31], FIELD),
        ([8, 9, right, 10], GRAY),
        ([right - 1, 9, right, 31], GRAY),
        ([8, 30, right, 31], GRAY),
        ([8, 9, 9, 31], GRAY),
    ];
    assert_eq!(rects("<input size=4 value=ab>", 800), boxed);
    assert_eq!(rects("<input size=4 placeholder=ab>", 800), boxed);
    assert_eq!(rects("<input type=new size=4 value=ab>", 800), boxed);

    // The hint is only there without a value, and not as dark.
    let filled = "<input value=ab placeholder=abcd>";
    assert!(look_alike(filled, "<input value=ab>"));
    assert!(look_alike(
        "<input value='' placeholder=ab>",
        "<input placeholder=ab>"
    ));
    let black = Color::rgb(0, 0, 0);
    assert!(count("<input value=ab>", black) > 300);
    assert_eq!(count("<input placeholder=ab>", black), 0);
    // The text around it stays where it is.
    assert_eq!(lines("aa <input> bb", 800)[0].0, 8);
    assert_eq!(tops("aa <input> bb").len(), 1);
}

#[test]
fn passwords_are_never_drawn() {
    let field = |value: &str| format!("<input type=PassWord size=30 value='{value}'>");
    assert!(look_alike(&field("secret"), &field("abcdef")));
    assert!(!look_alike(&field("secret"), &field("abc")));
    // Nor is the exact length of long ones.
    assert!(look_alike(
        &field(&"a".repeat(20)),
        &field(&"b c".repeat(500))
    ));
}

#[test]
fn hidden_controls_stay_away() {
    for control in [
        "<input type=hidden value=secret>",
        "<input type=HIDDEN value=secret style='display:block; width:99px'>",
        "<input value=x style='display:none'>",
        "<input type=checkbox style='width:1px; height:1px'>",
        "<select style='display:none'><option>x</select>",
        "<datalist><option value=x>x</datalist>",
        "<input value=x style='font-size:0'>",
    ] {
        assert!(look_alike(&format!("a{control}b"), "ab"), "{control}");
        assert!(
            look_alike(&format!("<p>a</p>{control}<p>b"), "<p>a</p><p>b"),
            "{control}"
        );
    }
}

#[test]
fn selects_show_only_what_is_chosen() {
    let options = "<option>aaa<option>b<optgroup label=g><option SELECTED>\n c  c\n</optgroup>";
    let alike = |a: &str, b: &str| {
        let select = |options: &str| format!("x<select{options}</select>y");
        assert!(look_alike(&select(a), &select(b)), "{a} and {b}");
    };
    alike(&format!(">{options}"), "><option>c c");
    alike("><option>a<option>b", "><option>a");
    alike("><option disabled>aaa<option>b", "><option>b");
    alike(
        "><optgroup disabled><option>aaa</optgroup><option>b",
        "><option>b",
    );
    alike("><option selected>a<option selected>b", "><option>b");
    alike("><option label=ab>x", "><option>ab");
    alike(" multiple><option>a<option>b", ">");
    alike(
        " multiple><option selected>a<option>b<option selected>c",
        "><option>a, c",
    );
}

#[test]
fn marks_show_whether_they_are_set() {
    for kind in ["checkbox", "radio"] {
        let plain = format!("<input type={kind}>a");
        let set = format!("<input type={kind} checked>a");
        assert!(!look_alike(&plain, &set));
        // A space behind it is part of the distance.
        assert!(look_alike(
            &plain,
            &format!("<input type={kind} value=x> a")
        ));
    }
    assert!(!look_alike("<input type=radio>", "<input type=checkbox>"));
}

#[test]
fn buttons_show_what_they_are_for() {
    let right = 8 + 16 * 3 + 5;
    assert_eq!(
        rects("<button>ab</button>", 800)[0],
        ([8, 9, right, 31], BUTTON)
    );
    for button in [
        "<input type=submit value=ab>",
        "<input type=button value=ab>",
        "<input type=reset value=ab>",
        "<input type=image alt=ab src=x>",
        "<button> <span>ab</span> </button>",
    ] {
        assert_eq!(rects(button, 800).len(), 5, "{button}");
        assert_eq!(rects(button, 800)[0].1, BUTTON, "{button}");
    }
    assert!(look_alike(
        "<input type=submit>",
        "<input type=submit value=Submit>"
    ));
    assert!(look_alike(
        "<input type=reset>",
        "<input type=reset value=Reset>"
    ));
    assert!(!look_alike(
        "<input type=submit value=''>",
        "<input type=submit>"
    ));
    // Blocks in a button do not leave its box.
    let blocks = "<button><div>a</div><div>b</div></button>";
    assert!(look_alike(blocks, "<button>a b </button>"));
}

#[test]
fn text_areas_have_their_rows() {
    let heights = |rows| {
        let page = format!("<textarea rows={rows} cols=5>a\nb</textarea>");
        let rects = rects(&page, 800);
        rects[0].0[3] - rects[0].0[1]
    };
    // 19.2 pixels for each, and the borders.
    assert_eq!([heights(1), heights(3), heights(10)], [21, 60, 194]);
    // More text than fits is not drawn.
    let text = "a\n".repeat(50_000);
    assert_eq!(
        lines(&format!("<textarea rows=3>{text}</textarea>"), 800).len(),
        3
    );
    assert_eq!(lines("<textarea>\na\nb</textarea>", 800).len(), 2);
    assert_eq!(lines("<textarea placeholder=abc></textarea>", 800).len(), 1);
}

#[test]
fn pages_can_style_their_controls() {
    for style in ["border:0", "border:none", "border-width:0"] {
        let page = format!("<input style='background:none; {style}' value=a>");
        assert_eq!(rects(&page, 800), [], "{style}");
        let page = format!("<button style='display:block; background:none; {style}'>a</button>");
        assert_eq!(rects(&page, 800), [], "{style}");
    }
    let colors = |page: &str| -> Vec<_> { rects(page, 800).iter().map(|rect| rect.1).collect() };
    let page = "<style>input { border-color: blue; background: red }</style><input>";
    assert_eq!(colors(page), [RED, BLUE, BLUE, BLUE, BLUE]);
    let page = "<button style='border-bottom:2px solid red'>a</button>";
    assert_eq!(colors(page), [BUTTON, GRAY, GRAY, RED, GRAY]);
    // Without a style, there is no border on anything else.
    assert_eq!(rects("<div style='border-width:1px'>a</div>", 800), []);

    // As blocks, they are as wide as the page says.
    let page = "<input style='display:block; width:100px; border:0' value=ab>";
    assert_eq!(rects(page, 800), [([8, 8, 108, 27], FIELD)]);
    let page = "<input style='display:block; width:50%; border:0'>";
    assert_eq!(rects(page, 216), [([8, 8, 108, 27], FIELD)]);
}

#[test]
fn controls_without_space_between_them_can_wrap() {
    let page = "<input size=8 value=abc>".repeat(20);
    let lines = lines(&page, 400);
    assert!(lines.len() > 5, "{lines:?}");
    assert_eq!(rects(&page, 400).len(), 20 * 5);
    assert!(rects(&page, 400).iter().all(|(rect, _)| rect[2] <= 400));
}

#[test]
fn controls_cannot_be_endless() {
    let long = "a-b ".repeat(100_000);
    let glyphs = |page: &str| lines(page, 800).iter().map(|line| line.1).sum::<usize>();
    for page in [
        format!("<input size=999999999 value='{long}'>"),
        format!("<input placeholder='{long}'>"),
        format!("<input style='width:1000000px' value='{long}'>"),
        format!("<input style='display:block' value='{long}'>"),
        format!("<input type=submit value='{long}'>"),
        format!("<input type=image alt='{long}'>"),
        format!("<select><option>{long}</select>"),
        format!("<select><option label='{long}'>x</select>"),
        format!(
            "<select multiple>{}</select>",
            "<option selected>abc".repeat(10_000)
        ),
    ] {
        // Punctuation is followed by something that is not visible.
        let glyphs = glyphs(&page);
        assert!(glyphs > 2 && glyphs < 250, "{glyphs} for {}", &page[..40]);
    }
    let page = format!("<textarea rows=99999999 cols=99999999>{long}</textarea>");
    assert!(glyphs(&page) <= 100 * 101);
    assert!(lay_out(&page, 800, 1.0).height < 5000.0);

    // Many of them are many lines at most.
    for control in ["<input>", "<button>", "<input type=checkbox>", "<select>"] {
        let layout = lay_out(&control.repeat(20_000), 800, 1.0);
        assert!(layout.height > 1000.0, "{control}");
    }
}

/// Where the first `name` is, rounded.
fn place(html: &str, name: &str) -> i32 {
    let mut page = Page::new(html);
    let node = first(&page, name);
    let mut layout = page.start(800);
    let (content, fonts) = page.parts();
    let top = layout.top_of(content, fonts, node).unwrap();
    top.round() as i32
}

#[test]
fn places_of_elements() {
    let html = "<p>a<br>b <b>c</b> d<div><i>e</i></div><u style='display:none'>f</u><s></s>\
                <form><input value=x></form>";
    let places = ["p", "b", "div", "i", "u", "s", "form", "input"].map(|name| place(html, name));
    // The second line, and what comes after the margin.
    let (second, below) = (16 + 19, 70);
    // What is not visible is where it would be.
    let after = 90;
    assert_eq!(
        places,
        [16, second, below, below, after, after, after, after]
    );
    assert_eq!(place("<table><tr><td>a</table><b>b</b>", "b"), 8 + 19);
    assert_eq!(place("<table>aa<tr><td>b</table>", "td"), 8 + 19);
    assert_eq!(place("<select><option>a<option>b</select>", "option"), 8);
    assert_eq!(place("<button>a<p>b</p></button><div>c</div>", "p"), 8);
}

#[test]
fn places_are_below_large_margins() {
    let far = "style='margin-top: 900px'";
    for (html, name) in [
        (format!("<p {far}>a"), "p"),
        (format!("<p {far}><b>a</b>"), "b"),
        (format!("<b><p {far}>a</p></b>"), "b"),
        (format!("<div><p {far}>a</div>"), "div"),
        (format!("<p {far}></p>"), "p"),
        (format!("<p {far}><input>"), "input"),
        (format!("<textarea {far}>a</textarea>"), "textarea"),
        (
            "<input style='display:block; margin-top:900px'>".into(),
            "input",
        ),
        (
            "<img src=a width=9 height=9 style='display:block; margin-top:900px'>".into(),
            "img",
        ),
        (
            "<p style='margin-top:900px; padding-top:500px'></p>".into(),
            "p",
        ),
        (
            "<p style='margin-top:900px; padding-top:500px'>a".into(),
            "p",
        ),
    ] {
        assert_eq!(place(&html, name), 900, "{name} in {html}");
    }
}

#[test]
fn nodes_that_are_not_on_the_page_have_no_place() {
    let mut page = Page::new("<p>a");
    let removed = page.dom.create(NodeData::Text("x".into()));
    let mut layout = page.start(800);
    let (content, fonts) = page.parts();
    assert_eq!(layout.top_of(content, fonts, removed), None);
}

#[test]
fn places_in_deep_nesting_are_found() {
    let (dom, innermost) = nested(100_000);
    let mut page = Page::from_dom(dom);
    for node in [first(&page, "div"), innermost] {
        let mut layout = page.start(800);
        let (content, fonts) = page.parts();
        assert_eq!(layout.top_of(content, fonts, node), Some(0.0));
    }
}

#[test]
fn built_in_styles_of_controls_do_not_change_how_they_are_read() {
    // Reading goes by everything but these. A border on one side is a line in a formula
    // there, so a page that removes one of four must not leave three.
    let html = "<u-b></u-b><button></button><input type=submit><select></select>";
    let page = Page::new(html);
    let plain = page.styles.get(first(&page, "u-b"));
    for name in ["button", "input", "select"] {
        let style = page.styles.get(first(&page, name));
        assert!(
            Side::ALL
                .iter()
                .all(|&side| style.border_width(side) == 0.0),
            "{name}"
        );
        let mut style = style.clone();
        style.color = plain.color;
        style.background_color = plain.background_color;
        style.text_align = plain.text_align;
        style.border = plain.border;
        assert_eq!(&style, plain, "{name}");
    }
}

#[test]
fn invisible_boxes_keep_their_place() {
    let page = |style: &str| {
        format!(
            "<body style='margin: 0'><div style='{style}'>
             <p style='background: red; border: 2px solid blue; margin: 0'>a <u>b</u></p>
             <input value=x> <img width=20 height=20></div>c"
        )
    };
    let (shown, hidden) = (page(""), page("visibility: hidden"));
    assert!(rects(&shown, 200).len() > rects(&hidden, 200).len());
    assert_eq!(rects(&hidden, 200), []);
    let place = lines(&shown, 200).last().copied();
    assert_eq!(lines(&hidden, 200).last().copied(), place);
    let height = |page: &str| lay_out(page, 200, 1.0).height;
    assert_eq!(height(&shown), height(&hidden));
    let black = pixels(&hidden, 200, 200);
    let black = black.iter().position(|&pixel| pixel != 0xff_ffff).unwrap();
    assert!(black / 200 > 40, "only the last letter can be seen");
    // Such as a menu that is not open.
    let menu = "visibility: hidden; position: absolute";
    assert_eq!(lines(&page(menu), 200), [(0, 1)]);
}
