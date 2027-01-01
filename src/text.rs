//! Works out which encoding a file is in and turns it into text.

use std::borrow::Cow;

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};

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

/// Goes by the first of these that is there: a mark at the start of the file,
/// what the server says, `declared`, and what the bytes look like.
fn decode<'a>(response: &'a Response, declared: Option<&'static Encoding>) -> Cow<'a, [u8]> {
    let body = &response.body;
    let encoding = Encoding::for_bom(body)
        .map(|(encoding, _)| encoding)
        .or_else(|| Encoding::for_label(response.charset.as_ref()?.as_bytes()))
        .or(declared)
        .unwrap_or_else(|| {
            if std::str::from_utf8(body).is_ok() {
                UTF_8
            } else {
                WINDOWS_1252
            }
        });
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

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn html(body: &[u8], charset: Option<&str>) -> String {
        let response = Response {
            url: Url::parse("http://a.test/").unwrap(),
            is_local: false,
            content_type: "text/html".into(),
            charset: charset.map(Into::into),
            body: body.into(),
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
