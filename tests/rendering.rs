//! Lays out and paints pages with the Ahem font, where every glyph is a square
//! of 1em. At the default font size that makes a character 16 pixels wide.

use batbut::css::FontFamily;
use batbut::dom::{Dom, Element, NodeData};
use batbut::fonts::Fonts;
use batbut::layout::{Layout, Rect, layout};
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

fn lay_out(page: &str, width: u32, scale: f32) -> Layout {
    let mut fonts = ahem();
    let dom = html::parse(page.as_bytes()).unwrap();
    let styles = Styles::new(&dom, &fonts);
    layout(&dom, &styles, &mut fonts, width, scale)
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
    let mut fonts = ahem();
    let dom = html::parse(page.as_bytes()).unwrap();
    let styles = Styles::new(&dom, &fonts);
    let layout = layout(&dom, &styles, &mut fonts, width, 1.0);
    let mut pixels = vec![0x0012_3456; (width * height) as usize];
    paint::paint(
        &layout,
        &mut fonts,
        &mut SwashCache::new(),
        &mut pixels,
        width,
        scroll,
    );
    pixels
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

#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    // Built by hand because the parser gets slow at this depth.
    let mut dom = Dom::default();
    let mut parent = Dom::DOCUMENT;
    for _ in 0..100_000 {
        let div = dom.create(NodeData::Element(Element {
            name: QualName::new(None, ns!(html), local_name!("div")),
            attributes: Vec::new(),
        }));
        dom.append(parent, div);
        parent = div;
    }
    dom.append_text(parent, "deep".into());

    let mut fonts = ahem();
    let styles = Styles::new(&dom, &fonts);
    let layout = layout(&dom, &styles, &mut fonts, 800, 1.0);
    assert_eq!(layout.lines.len(), 1);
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
    let (mut fonts, page) = (ahem(), long_page());
    let dom = html::parse(page.as_bytes()).unwrap();
    let styles = Styles::new(&dom, &fonts);
    let whole = layout(&dom, &styles, &mut fonts, 200, 1.0);

    let mut partial = Layout::new(&dom, &styles, 200, 1.0);
    partial.extend_to(&dom, &styles, &mut fonts, 1000.0);
    assert!(!partial.is_complete());
    assert!(partial.height >= 1000.0 && partial.height < 1200.0);
    // Every section is the same, so the guess should be good.
    let estimate = partial.estimated_height(&dom) / whole.height;
    assert!((0.9..1.1).contains(&estimate), "{estimate}");

    // The last section is not finished, but already has its borders.
    let bottom = partial.rects.iter().map(|rect| rect.bottom).max();
    assert_eq!(bottom, Some(partial.height.round() as i32));
}

#[test]
fn layout_in_steps_gives_the_same_result() {
    let (mut fonts, page) = (ahem(), long_page());
    let dom = html::parse(page.as_bytes()).unwrap();
    let styles = Styles::new(&dom, &fonts);
    let whole = layout(&dom, &styles, &mut fonts, 200, 1.0);

    let mut stepwise = Layout::new(&dom, &styles, 200, 1.0);
    let mut bottom = 0.0;
    while !stepwise.is_complete() {
        bottom += 10.0;
        stepwise.extend_to(&dom, &styles, &mut fonts, bottom);
    }
    assert_eq!(stepwise.height, whole.height);
    assert_eq!(stepwise.rects, whole.rects);
    assert_eq!(
        format!("{:?}", stepwise.lines),
        format!("{:?}", whole.lines)
    );
    assert_eq!(format!("{:?}", stepwise.runs), format!("{:?}", whole.runs));
}

#[test]
fn preformatted_text_keeps_empty_lines() {
    assert_eq!(lines("<pre>a\n\nb</pre>", 800).len(), 3);
    assert_eq!(lines("<pre>a\n\n</pre>", 800).len(), 2);
    assert_eq!(lines("<pre>a\n</pre>", 800).len(), 1);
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
    let (mut fonts, page) = (ahem(), long_page());
    let dom = html::parse(page.as_bytes()).unwrap();
    let styles = Styles::new(&dom, &fonts);
    let wide = layout(&dom, &styles, &mut fonts, 800, 1.0);
    let narrow = layout(&dom, &styles, &mut fonts, 150, 1.0);

    for top in [0.0, 5.0, 1234.0] {
        let mut target = Layout::new(&dom, &styles, 150, 1.0);
        let moved = target.find(&dom, &styles, &mut fonts, wide.anchor(top));
        assert!(!target.is_complete());
        assert_eq!(moved == 0.0, top == 0.0);

        let mut target = Layout::new(&dom, &styles, 800, 1.0);
        let back = target.find(&dom, &styles, &mut fonts, narrow.anchor(moved));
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
    let mut in_use = |page: &str| {
        let dom = html::parse(page.as_bytes()).unwrap();
        let styles = Styles::new(&dom, &fonts);
        layout(&dom, &styles, &mut fonts, 800, 1.0);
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
