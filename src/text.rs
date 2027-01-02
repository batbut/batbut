//! Works out which encoding a file is in and turns it into text, and takes out
//! characters that are only there to deceive.

use std::borrow::Cow;

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use url::{ParseError, Url};

use crate::net::Response;

/// How far into a document the encoding can be declared.
const DECLARATION_DISTANCE: usize = 1024;

/// Decodes an HTML document to UTF-8. Broken characters may be left in it.
pub fn decode_html(response: &Response) -> Cow<'_, [u8]> {
    decode(response, declared_encoding(&response.body))
}

pub fn decode_plain(response: &Response) -> Cow<'_, [u8]> {
    decode(response, None)
}

pub fn decode_css(response: &Response) -> String {
    let css = decode(response, Some(UTF_8));
    String::from_utf8_lossy(&css).into_owned()
}

/// What an HTML document is in.
pub fn encoding(response: &Response) -> &'static Encoding {
    find_encoding(response, declared_encoding(&response.body))
}

/// Goes by the first of these that is there: a mark at the start of the file,
/// what the server says, `declared`, and what the bytes look like.
fn find_encoding(response: &Response, declared: Option<&'static Encoding>) -> &'static Encoding {
    let body = &response.body;
    Encoding::for_bom(body)
        .map(|(encoding, _)| encoding)
        .or_else(|| Encoding::for_label(response.charset.as_ref()?.as_bytes()))
        .or(declared)
        .unwrap_or_else(|| {
            if std::str::from_utf8(body).is_ok() {
                UTF_8
            } else {
                WINDOWS_1252
            }
        })
}

fn decode<'a>(response: &'a Response, declared: Option<&'static Encoding>) -> Cow<'a, [u8]> {
    let body = &response.body;
    let encoding = find_encoding(response, declared);
    if encoding == UTF_8 {
        return Cow::Borrowed(body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body));
    }
    match encoding.decode_with_bom_removal(body).0 {
        Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
    }
}

/// Looks for `<meta charset=…>` and its older form.
fn declared_encoding(html: &[u8]) -> Option<&'static Encoding> {
    let start = html[..html.len().min(DECLARATION_DISTANCE)].to_ascii_lowercase();
    let start = String::from_utf8_lossy(&start);
    let encoding = start.split("<meta").skip(1).find_map(|tag| {
        let tag = tag.split('>').next()?;
        let value = tag
            .split_once("charset")?
            .1
            .trim_start()
            .strip_prefix('=')?;
        let value = value.trim_start().trim_start_matches(['"', '\'']);
        let is_end = |c: char| c.is_whitespace() || ['"', '\'', ';', '/'].contains(&c);
        Encoding::for_label(value.split(is_end).next()?.as_bytes())
    })?;
    // It could be read, so it cannot be one of these.
    let is_wide = encoding == UTF_16LE || encoding == UTF_16BE;
    Some(if is_wide { UTF_8 } else { encoding })
}

/// Takes characters out of text that cannot be seen, but still do something: make
/// a terminal obey, show text in another order than it is in, or tell an AI what
/// its user does not know about. Some languages and emoji need a few of them, so
/// those can follow a visible character, but never each other. English does not, so
/// what programs look for, such as `[L12]`, cannot have any inside.
#[derive(Debug, Default)]
pub struct Filter {
    last: Last,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Last {
    #[default]
    Space,
    Ascii,
    /// What can become a key, as in 1️⃣.
    Key,
    Visible,
    Selector,
    Joiner,
}

impl Filter {
    /// Whether `c`, the next character of the text, stays. Line breaks and tabs do
    /// not, so callers have to look at whitespace first if it means something.
    pub fn keeps(&mut self, c: char) -> bool {
        let next = match c {
            '0'..='9' | '#' | '*' => Last::Key,
            '!'..='~' => Last::Ascii,
            // How the character before it looks. There are hundreds more, enough to
            // hide a byte behind each character, and only for rare variants.
            '\u{FE0E}' | '\u{FE0F}' | '\u{180B}'..='\u{180F}' => Last::Selector,
            '\u{200C}' | '\u{200D}' => Last::Joiner,
            _ if c.is_control() || is_invisible(c) => return false,
            _ if c.is_whitespace() => Last::Space,
            _ => Last::Visible,
        };
        let fits = match next {
            Last::Selector => matches!(self.last, Last::Key | Last::Visible),
            Last::Joiner => matches!(self.last, Last::Visible | Last::Selector),
            _ => true,
        };
        if fits {
            self.last = next;
        }
        fits
    }
}

/// What Unicode calls default ignorable, and a few more that only mean something
/// to programs.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
        | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}' | '\u{13430}'..='\u{1343F}'
        | '\u{16FE4}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
}

/// Text from a page or server that is shown outside of the page, in one line.
pub fn visible(text: &str) -> String {
    let mut filter = Filter::default();
    let spaced = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c });
    spaced.filter(|&c| filter.keeps(c)).collect()
}

/// The address that `address` on a page means. Browsers send what comes after the `?` in
/// the encoding of the page.
pub fn join(base: &Url, address: &str, encoding: &'static Encoding) -> Result<Url, ParseError> {
    Url::options()
        .base_url(Some(base))
        .encoding_override(Some(&|text| for_query(text, encoding.output_encoding())))
        .parse(address)
}

/// Characters that `encoding` does not have become `&#1234;`, as in forms, but so that
/// this does not end a part of the query.
fn for_query<'a>(text: &'a str, encoding: &'static Encoding) -> Cow<'a, [u8]> {
    let (bytes, _, has_others) = encoding.encode(text);
    if !has_others {
        return bytes;
    }
    let mut bytes = Vec::new();
    for c in text.chars() {
        let mut buffer = [0; 4];
        match encoding.encode(c.encode_utf8(&mut buffer)) {
            (_, _, true) => bytes.extend(format!("%26%23{}%3B", c as u32).into_bytes()),
            (encoded, ..) => bytes.extend_from_slice(&encoded),
        }
    }
    bytes.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn html(body: &[u8], charset: Option<&str>) -> String {
        let response = Response {
            url: Url::parse("http://a.test/").unwrap(),
            status: 200,
            is_local: false,
            content_type: "text/html".into(),
            charset: charset.map(Into::into),
            body: body.into(),
            is_answer: false,
            is_kept: true,
        };
        String::from_utf8_lossy(&decode_html(&response)).into_owned()
    }

    #[test]
    fn encoding_comes_from_the_best_source() {
        // "é" in UTF-8 and in Windows-1252.
        assert_eq!(html(b"\xC3\xA9", None), "é");
        assert_eq!(html(b"\xE9", None), "é");
        assert_eq!(html(b"\xC3\xA9", Some("latin1")), "Ã©");
        assert_eq!(html(b"\xEF\xBB\xBF\xC3\xA9", Some("latin1")), "é");
        assert_eq!(html(b"\xFF\xFEa\0", None), "a");
    }

    #[test]
    fn what_cannot_be_seen_is_taken_out() {
        for hidden in [
            "\0",
            "\x1B",
            "\x07",
            "\x7F",
            "\u{9B}",
            "\u{AD}",
            "\u{61C}",
            "\u{200B}",
            "\u{200E}",
            "\u{202E}",
            "\u{2060}",
            "\u{2066}",
            "\u{FEFF}",
            "\u{FE01}",
            "\u{FFFA}",
            "\u{E0041}",
            "\u{E0101}",
        ] {
            let text = format!("a{hidden}b{hidden}{hidden}");
            assert_eq!(visible(&text), "ab", "{}", hidden.escape_unicode());
        }
        assert_eq!(visible("a\r\n\tb\u{2028}c"), "a   b c");
    }

    #[test]
    fn languages_and_emoji_keep_what_they_need() {
        for text in [
            "می\u{200C}خواهم",
            "क्\u{200D}ष",
            "❤\u{FE0F}\u{200D}🔥",
            "👩\u{200D}👩\u{200D}👧",
            "1\u{FE0F}\u{20E3}",
            "e\u{301} é ﷺ 日本語",
        ] {
            assert_eq!(visible(text), text);
        }
        // But only where they can do something.
        assert_eq!(visible("\u{200D}a \u{200D}b"), "a b");
        assert_eq!(visible("क\u{200D}\u{200D}\u{200C}b"), "क\u{200D}b");
        assert_eq!(
            visible("❤\u{FE0F}\u{FE0E}\u{200D}\u{FE0F}b"),
            "❤\u{FE0F}\u{200D}b"
        );
        assert_eq!(visible("[\u{200D}L\u{FE0F}1\u{200C}]\u{200D}"), "[L1]");
    }

    #[test]
    fn encoding_can_be_declared_in_the_document() {
        let cyrillic = |tag: &str| {
            let text = html(&[tag.as_bytes(), b"\xC4\xC1"].concat(), None);
            text.ends_with("да")
        };
        assert!(cyrillic("<META charset=KOI8-R>"));
        assert!(cyrillic("<meta charset = 'koi8-r' />"));
        let old = "<meta http-equiv=Content-Type content='text/html; charset=koi8-r'>";
        assert!(cyrillic(old));
        assert!(!cyrillic("<p charset=koi8-r>"));
        assert!(!cyrillic(&format!(
            "{}<meta charset=koi8-r>",
            " ".repeat(1024)
        )));
        assert_eq!(
            html(b"<meta charset=utf-16>\xC3\xA9", None),
            "<meta charset=utf-16>é"
        );
    }
}
