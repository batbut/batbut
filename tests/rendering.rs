//! Lays out and paints pages with the Ahem font, where every glyph is a square
//! of 1em. At the default font size that makes a character 16 pixels wide.

use batbut::dom::{Dom, Element, NodeData};
use batbut::layout::{Layout, layout};
use batbut::{html, paint};
use cosmic_text::{FontSystem, SwashCache, fontdb};
use html5ever::{QualName, local_name, ns};

const EM: i32 = 16;

fn ahem() -> FontSystem {
    let mut db = fontdb::Database::new();
    db.load_font_data(include_bytes!("fonts/Ahem.ttf").to_vec());
    db.set_serif_family("Ahem");
    FontSystem::new_with_locale_and_db("en-US".into(), db)
}

fn lay_out(page: &str, width: u32, scale: f32) -> Layout {
    let dom = html::parse(page.as_bytes()).unwrap();
    layout(&dom, &mut ahem(), width, scale)
}

/// The left edge and number of glyphs of every line, spaces included.
fn lines(page: &str, width: u32) -> Vec<(i32, usize)> {
    let layout = lay_out(page, width, 1.0);
    let line = |line| {
        let glyphs = layout.glyphs(line);
        (glyphs.first().map_or(0, |glyph| glyph.x), glyphs.len())
    };
    layout.lines.iter().map(line).collect()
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
    assert_eq!(lines(page, 800), [(48, 1), (88, 1), (48, 1)]);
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
fn scale_applies_to_text_and_margins() {
    let layout = lay_out("<p>ab", 800, 2.0);
    let glyphs = layout.glyphs(&layout.lines[0]);
    assert_eq!(layout.lines[0].top, 32.0);
    assert_eq!([glyphs[0].x, glyphs[1].x], [16, 16 + 2 * EM]);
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

    let layout = layout(&dom, &mut ahem(), 800, 1.0);
    assert_eq!(layout.lines.len(), 1);
}

#[test]
fn paints_glyphs_black_on_white() {
    let (width, height) = (40_u32, 40_u32);
    let mut fonts = ahem();
    let dom = html::parse("X".as_bytes()).unwrap();
    let layout = layout(&dom, &mut fonts, width, 1.0);
    let mut pixels = vec![0x0012_3456; (width * height) as usize];
    paint::paint(
        &layout,
        &mut fonts,
        &mut SwashCache::new(),
        &mut pixels,
        width,
    );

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
fn painting_clips_to_the_buffer() {
    let mut fonts = ahem();
    let dom = html::parse("<p>XXXXXXXXXX<p>X<p>X<p>X".as_bytes()).unwrap();
    let layout = layout(&dom, &mut fonts, 20, 1.0);
    let mut pixels = vec![0; 20 * 20];
    paint::paint(&layout, &mut fonts, &mut SwashCache::new(), &mut pixels, 20);
    assert!(pixels.contains(&0));
}
