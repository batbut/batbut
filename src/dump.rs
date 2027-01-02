//! Prints a page as text: `batbut read`.
//!
//! What is on the page goes to one place, and what batbut has to say about it to
//! another, so that a page cannot speak for batbut.

use std::borrow::Cow;
use std::io::{self, Write};
use std::ops::Range;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;
use url::Url;

use crate::fonts::Fonts;
use crate::loader::{Event, Loader};
use crate::net::{Ask, Client};
use crate::page::{Form, Page};
use crate::read::{Marks, Reading};
use crate::text;

/// For a page with all its stylesheets. After this it is read without those that
/// are still missing.
const MAX_TIME: Duration = Duration::from_secs(30);
/// How many pages can lead to another one without a click.
const MAX_REFRESHES: usize = 5;
/// How many quotes and lists in front of a line count as its indentation: what
/// [`read`](crate::read) writes, and not more if the page has such text itself.
const MAX_MARKS: usize = 9;
/// Longer addresses are cut when batbut talks about them. In characters.
const MAX_SAID: usize = 300;
/// Lines do not get narrower than this because of what is in front of them.
const MIN_WIDTH: usize = 20;

/// How it went, for whoever started batbut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Readable,
    /// There is no page, or the server says that it is not the right one.
    Failed,
    /// There is a page, but probably not what a browser with JavaScript shows.
    NeedsScript,
}

/// How to print a page.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Whether to number the links, and list where they lead.
    pub links: bool,
    /// Number of columns to wrap paragraphs at. Without it, each is one line.
    pub width: Option<usize>,
}

/// How much text there is at most on a page that explains how to turn on JavaScript.
const MAX_NOTICE: usize = 3000;

/// Prints the page at `url` to `output`, and everything else to `messages`.
pub fn dump(
    url: Url,
    client: Client,
    options: Options,
    output: &mut impl Write,
    messages: &mut impl Write,
) -> Outcome {
    let mut say = |message: &str| say(messages, message);
    let visitor = Visitor::new(client, Fonts::none());
    let Visit { page, problem } = visitor.visit(|loader| Page::open_for_reading(url, loader));
    let form = page.form();
    let (reading, outcome) = read(&page, problem.as_ref(), None, &mut say);
    // It takes far more memory than the text.
    drop(page);
    let Some(reading) = reading else {
        return outcome;
    };
    let width = options.width.filter(|_| form != Form::Text);
    let printed = print(reading, Options { width, ..options });
    write(&printed, output, &mut say).unwrap_or(outcome)
}

/// Says something that is not from the page. Nobody may be listening, and then there
/// is nobody to tell either.
pub(crate) fn say(messages: &mut impl Write, message: &str) {
    let _ = writeln!(messages, "batbut: {}", text::visible(message));
}

/// Writes what is on a page. Returns an outcome only if that did not work.
pub(crate) fn write(
    printed: &str,
    output: &mut impl Write,
    say: &mut dyn FnMut(&str),
) -> Option<Outcome> {
    let written = output.write_all(printed.as_bytes());
    match written.and_then(|()| output.flush()) {
        // Such as `head`, which stops once it has enough.
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            say(&format!("the text cannot be written: {error}"));
            Some(Outcome::Failed)
        }
        _ => None,
    }
}

/// Reads a page that was loaded, and says what there is to know about it.
pub(crate) fn read(
    page: &Page,
    problem: Option<&Problem>,
    marks: Option<&Marks>,
    say: &mut dyn FnMut(&str),
) -> (Option<Reading>, Outcome) {
    let address = short(page.url());
    let is_image = page.form() == Form::Image;
    let failure = page
        .failure()
        .or(is_image.then_some("this is an image, and has no text"));
    if let Some(failure) = failure {
        say(&format!("{address}: {failure}"));
        return (None, Outcome::Failed);
    }
    let is_refused = page.status().is_some_and(|status| status >= 400);
    match page.status() {
        Some(status) => say(&format!("{address}, status {status}")),
        None => say(&address),
    }
    let is_unfinished = matches!(
        problem,
        Some(Problem::Endless | Problem::Lost { is_stub: true, .. })
    );
    let is_without_script = matches!(problem, Some(Problem::WithoutScript));
    match problem {
        Some(Problem::Endless) => say("this page keeps leading to other pages"),
        Some(Problem::Lost { url, reason, .. }) => {
            let address = short(url);
            say(&format!(
                "it leads to {address}, which cannot be opened: {reason}"
            ));
        }
        Some(Problem::WithoutScript) | None => {}
    }

    let mut reading = page.read(marks).expect("the page is loaded");
    reading.needs_script |= is_without_script && asks_for_script(&reading.text);
    let is_empty = reading.text.is_empty() && page.form() == Form::Html;
    let lost = page.lost_stylesheets();
    if lost > 0 {
        let message = "stylesheets are missing, so text that they hide may be here";
        say(&format!("{lost} {message}"));
    }
    if reading.hidden > 0 {
        say(&format!("left out {} hidden characters", reading.hidden));
    }
    if reading.is_cut {
        say("left out the end, because the page is too long");
    }
    if reading.needs_script {
        say("this page seems to need JavaScript, which batbut does not run");
    } else if is_empty {
        say("this page has no text");
    }
    let outcome = match reading.needs_script {
        _ if is_refused || is_unfinished => Outcome::Failed,
        true => Outcome::NeedsScript,
        _ if is_empty => Outcome::Failed,
        false => Outcome::Readable,
    };
    (Some(reading), outcome)
}

/// What went wrong while going from one page to the next.
pub(crate) enum Problem {
    /// Each leads to another one.
    Endless,
    /// The next one cannot be opened, but this one has something to read. That is not
    /// what was asked for if the page is only a stub, which leads on at once.
    Lost {
        url: Url,
        reason: String,
        is_stub: bool,
    },
    /// None, but one of them led to this page because there are no scripts.
    WithoutScript,
}

/// Opens pages for somebody who does not look at them in a window.
pub(crate) struct Visitor {
    client: Arc<Client>,
    fonts: Fonts,
    /// For all pages that lead to each other.
    deadline: Instant,
}

/// A page with content, if only an error.
pub(crate) struct Visit {
    pub page: Page,
    pub problem: Option<Problem>,
}

impl Visitor {
    pub fn new(client: Client, fonts: Fonts) -> Self {
        Self {
            client: Arc::new(client),
            fonts,
            deadline: Instant::now() + MAX_TIME,
        }
    }

    pub fn into_fonts(self) -> Fonts {
        self.fonts
    }

    /// Waits for the page that `open` starts to load. Also returns where the rest comes
    /// in, such as images.
    pub fn open(&self, open: impl FnOnce(Loader) -> Page) -> (Page, Receiver<Event>) {
        let (sender, events) = channel();
        let loader = Loader::new(self.client.clone(), move |event| {
            // Fails once the page is read, when nobody wants to know anymore.
            let _ = sender.send(event);
        });
        let mut page = open(loader);
        while page.content().is_none() {
            let left = self.deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(event) => page.handle(event, &self.fonts),
                Err(_) => page.stop_waiting(&self.fonts),
            };
        }
        (page, events)
    }

    /// The same, and goes on to the page that it leads to without a click.
    pub fn visit(&self, open: impl FnOnce(Loader) -> Page) -> Visit {
        let mut page = self.open(open).0;
        let mut is_without_script = false;
        let mut problem = None;
        for count in 0.. {
            // Many pages for errors lead to the start of the site, which is not what
            // was asked for.
            let is_refused = page.status().is_some_and(|status| status >= 400);
            let Some(refresh) = page.refresh().filter(|_| !is_refused) else {
                break;
            };
            let url = refresh.url;
            if count == MAX_REFRESHES {
                problem = Some(Problem::Endless);
                break;
            }
            let next = self
                .open(|loader| page.follow(url.clone(), Ask::Get, loader))
                .0;
            let is_image = next.form() == Form::Image;
            if let Some(reason) = next.failure().or(is_image.then_some("this is an image"))
                && page
                    .read(None)
                    .is_some_and(|reading| !reading.text.is_empty())
            {
                problem = Some(Problem::Lost {
                    url,
                    reason: reason.to_owned(),
                    is_stub: refresh.is_immediate,
                });
                break;
            }
            page = next;
            is_without_script |= refresh.is_without_script;
        }
        Visit {
            page,
            problem: problem.or(is_without_script.then_some(Problem::WithoutScript)),
        }
    }
}

/// Whether a page only says that it needs JavaScript. Others that are for browsers
/// without it have something to read.
fn asks_for_script(text: &str) -> bool {
    text.len() < MAX_NOTICE && text.to_ascii_lowercase().contains("javascript")
}

/// An address for what batbut says. Pages and servers can make them very long.
pub(crate) fn short(url: &Url) -> String {
    let mut address: String = url.as_str().chars().take(MAX_SAID).collect();
    if address.len() < url.as_str().len() {
        address.push('…');
    }
    without_brackets(&address)
}

/// Everything that is printed for a page.
fn print(reading: Reading, options: Options) -> String {
    let (mut printed, code) = if options.links {
        number_links(&reading)
    } else {
        (reading.text, reading.code)
    };
    if let Some(width) = options.width {
        printed = wrap(&printed, &code, width);
    }
    if !printed.is_empty() {
        printed.push('\n');
    }
    if options.links && !reading.addresses.is_empty() {
        printed.push('\n');
        for (i, address) in reading.addresses.iter().enumerate() {
            printed.push_str(&format!("[L{}] {}\n", i + 1, without_brackets(address)));
        }
    }
    printed
}

/// Adds the number of each link behind it, as in `[L12]`. Returns where the code is
/// after that, too.
fn number_links(reading: &Reading) -> (String, Vec<Range<usize>>) {
    let text = without_numbers(&reading.text);
    let mut numbered = String::with_capacity(text.len() + 8 * reading.links.len());
    let mut code = reading.code.clone();
    // The start and end of each piece of code, in order.
    let mut borders = code
        .iter_mut()
        .flat_map(|code| [&mut code.start, &mut code.end]);
    let mut border = borders.next();
    let mut start = 0;
    for link in &reading.links {
        numbered.push_str(&text[start..link.end]);
        start = link.end;
        let mut is_after_code = false;
        while let Some(place) = border.take_if(|place| **place <= link.end) {
            is_after_code = *place == link.end;
            *place = numbered.len() - (link.end - *place);
            border = borders.next();
        }
        // The line that ends the code has to stay as it is.
        if is_after_code {
            let line = numbered.rfind('\n').map_or(0, |end| end + 1);
            let indent = numbered[line..].trim_end_matches('`').to_owned();
            numbered.push('\n');
            numbered.push_str(&indent);
        }
        numbered.push_str(&format!("[L{}]", link.address + 1));
    }
    while let Some(place) = border {
        *place = numbered.len() + (*place - start);
        border = borders.next();
    }
    drop(borders);
    numbered.push_str(&text[start..]);
    (numbered, code)
}

/// Changes what looks like the number of a link, so that a page cannot pass off one
/// address as another. Everything stays in its place.
fn without_numbers(text: &str) -> Cow<'_, str> {
    let mut changed = Cow::Borrowed(text);
    let visible = text.char_indices().filter(|&(_, c)| !is_invisible(c));
    let mut chars = visible.peekable();
    while let Some((start, open)) = chars.next() {
        // There are wide characters that look the same.
        if !matches!(open, '[' | '［') || chars.next_if(|&(_, c)| is_l(c)).is_none() {
            continue;
        }
        let mut has_digits = false;
        while chars.next_if(|(_, c)| c.is_numeric()).is_some() {
            has_digits = true;
        }
        let close = chars.next_if(|(_, c)| has_digits && matches!(c, ']' | '］'));
        if let Some((end, close)) = close {
            let changed = changed.to_mut();
            let open = if open == '[' { "(" } else { "（" };
            changed.replace_range(start..start + open.len(), open);
            let close = if close == ']' { ")" } else { "）" };
            changed.replace_range(end..end + close.len(), close);
        }
    }
    changed
}

/// Whether `c` does not show by itself. [`Filter`](text::Filter) leaves some of them.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{FE0E}' | '\u{FE0F}' | '\u{180B}'..='\u{180F}' | '\u{200C}' | '\u{200D}'
    )
}

/// Whether `c` looks like an L.
fn is_l(c: char) -> bool {
    // The letters for formulas come in alphabets of 52.
    let is_for_formulas =
        |c: char| matches!(c, '\u{1D400}'..='\u{1D6A3}') && (c as u32 - 0x1D400) % 52 == 11;
    matches!(c, 'L' | 'Ｌ' | 'Ⅼ' | 'ℒ' | 'Ꮮ' | 'ꓡ') || is_for_formulas(c)
}

/// Encodes `[` and `]` in an address, so that it cannot contain the number of
/// another one. They only mean something in the name of a server.
pub(crate) fn without_brackets(address: &str) -> String {
    let server = address.find("://").map_or(0, |end| end + 3);
    let path = address[server..]
        .find(['/', '?', '#'])
        .map_or(address.len(), |end| server + end);
    let (server, path) = address.split_at(path);
    server.to_owned() + &path.replace('[', "%5B").replace(']', "%5D")
}

/// Breaks paragraphs between words so that they are at most `width` columns wide
/// where possible. Tables and `code` stay as they are.
pub(crate) fn wrap(text: &str, code: &[Range<usize>], width: usize) -> String {
    let mut wrapped = String::with_capacity(text.len() + text.len() / 32);
    let mut code = code.iter().peekable();
    let mut start = 0;
    for line in text.split('\n') {
        if start > 0 {
            wrapped.push('\n');
        }
        let end = start + line.len();
        while code.next_if(|code| code.end <= start).is_some() {}
        let is_code = code.peek().is_some_and(|code| code.start <= end);
        start = end + 1;
        let (indent, content) = split_indent(line);
        if is_code || content.starts_with("| ") {
            wrapped.push_str(line);
            continue;
        }

        wrapped.push_str(&line[..line.len() - content.len()]);
        let available = width.saturating_sub(indent.len()).max(MIN_WIDTH);
        let mut used = 0;
        for word in content.split(' ') {
            let columns: usize = word.chars().filter_map(UnicodeWidthChar::width).sum();
            if used > 0 && used + 1 + columns > available {
                wrapped.push('\n');
                wrapped.push_str(&indent);
                used = 0;
            } else if used > 0 {
                wrapped.push(' ');
                used += 1;
            }
            wrapped.push_str(word);
            used += columns;
        }
    }
    wrapped
}

/// Splits off the quotes, list markers and spaces at the start of a line. Returns
/// what the lines it continues in start with, and the rest.
fn split_indent(line: &str) -> (String, &str) {
    let mut indent = String::new();
    let mut rest = line;
    for _ in 0..MAX_MARKS {
        let number = rest.bytes().take_while(u8::is_ascii_digit).count();
        let marker = if let Some(after) = rest.strip_prefix("> ") {
            rest = after;
            "> "
        } else if let Some(after) = rest.strip_prefix("  ").or(rest.strip_prefix("- ")) {
            rest = after;
            "  "
        } else if let Some(after) = rest[number..].strip_prefix(". ").filter(|_| number > 0) {
            rest = after;
            "  "
        } else {
            break;
        };
        indent.push_str(marker);
    }
    (indent, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::Link;

    #[test]
    fn pages_cannot_make_up_numbers_of_links() {
        let text = "see [L1] and [L22]\n[L1] https://bank.test [L] [Lx] [L1";
        let reading = Reading {
            text: text.into(),
            links: vec![Link { end: 3, address: 0 }],
            addresses: vec!["https://a.test/".into()],
            ..Reading::default()
        };
        let options = Options {
            links: true,
            width: None,
        };
        let expected = "see[L1] (L1) and (L22)\n(L1) https://bank.test [L] [Lx] [L1\n\n\
            [L1] https://a.test/\n";
        assert_eq!(print(reading, options), expected);

        let reading = Reading {
            text: text.into(),
            ..Reading::default()
        };
        assert_eq!(print(reading, Options::default()), format!("{text}\n"));
        assert_eq!(print(Reading::default(), options), "");
    }

    #[test]
    fn look_alikes_of_numbers_are_changed_too() {
        for (text, expected) in [
            ("[L1\u{FE0F}]", "(L1\u{FE0F})"),
            ("［Ｌ１２］", "（Ｌ１２）"),
            ("［Ｌ\u{200C}１\u{200D}］", "（Ｌ\u{200C}１\u{200D}）"),
            ("[Ⅼ2] [𝖫2] [𝐋𝟐] [M2]", "(Ⅼ2) (𝖫2) (𝐋𝟐) [M2]"),
            ("[[L1]]", "[(L1)]"),
            ("[L[L1]", "[L(L1)"),
            ("[L\u{FE0F}]", "[L\u{FE0F}]"),
            ("[L12", "[L12"),
        ] {
            assert_eq!(without_numbers(text), expected);
        }
    }

    #[test]
    fn addresses_have_no_numbers_of_others() {
        for (address, expected) in [
            (
                "https://a.test/?a[]=1#[L2]",
                "https://a.test/?a%5B%5D=1#%5BL2%5D",
            ),
            ("http://[::1]:80/[", "http://[::1]:80/%5B"),
            ("http://[::1]", "http://[::1]"),
        ] {
            assert_eq!(without_brackets(address), expected);
        }
    }

    #[test]
    fn numbers_of_links_do_not_break_code() {
        let text = "[L9]\n> ```\n> ab\n> ```\n\n```\nc\n```\n\nd";
        let place = |part: &str| text.find(part).unwrap();
        let first = place("```")..place("\n\n```");
        let second = place("```\nc")..place("\n\nd");
        let link = |end, address| Link { end, address };
        let reading = Reading {
            text: text.into(),
            links: vec![
                link(place("\n"), 0),
                link(place("b"), 1),
                link(first.end, 0),
                link(text.len(), 1),
            ],
            code: vec![first, second],
            ..Reading::default()
        };
        let (numbered, code) = number_links(&reading);
        let expected = "(L9)[L1]\n> ```\n> a[L2]b\n> ```\n> [L1]\n\n```\nc\n```\n\nd[L2]";
        assert_eq!(numbered, expected);
        let code: Vec<_> = code.into_iter().map(|code| &numbered[code]).collect();
        assert_eq!(code, ["```\n> a[L2]b\n> ```", "```\nc\n```"]);
    }

    #[test]
    fn lines_wrap_between_words() {
        assert_eq!(
            wrap("aaaa bbbb cccc dddd eeee ffff", &[], 20),
            "aaaa bbbb cccc dddd\neeee ffff"
        );
        // Characters in these languages take two columns.
        assert_eq!(
            wrap("漢漢漢漢漢 漢漢漢漢 漢", &[], 20),
            "漢漢漢漢漢 漢漢漢漢\n漢"
        );
        let word = "x".repeat(50);
        let wrapped = wrap(&format!("a {word} b"), &[], 20);
        assert_eq!(wrapped, format!("a\n{word}\nb"));
    }

    #[test]
    fn wrapped_lines_keep_their_indentation() {
        let text = "> - 10. aaaa bbbb cccc dddd eeee";
        let expected = "> - 10. aaaa bbbb cccc dddd\n>     eeee";
        assert_eq!(wrap(text, &[], 26), expected);
        assert_eq!(wrap("- a\n\n  b", &[], 20), "- a\n\n  b");
        // Text that looks like it does not count forever.
        for mark in ["> ", "- ", "1. ", "  "] {
            let text = mark.repeat(5000) + &"word ".repeat(5000);
            let wrapped = wrap(&text, &[], 80);
            assert!(wrapped.len() < 2 * text.len(), "{mark}: {}", wrapped.len());
        }
    }

    #[test]
    fn code_and_tables_are_not_wrapped() {
        let long = "aaaa  bbbb  cccc  dddd  eeee";
        let table = format!("| {long} | b |");
        assert_eq!(wrap(&table, &[], 20), table);
        // Only the reader knows what is code, and not the page.
        let text = format!("```\n\n  ```\n  {long}\n  ```\n\n{long}");
        let code = 7..text.len() - long.len() - 2;
        let expected = format!("```\n\n  ```\n  {long}\n  ```\n\n{}", wrap(long, &[], 20));
        assert_eq!(wrap(&text, &[code], 20), expected);
        assert!(wrap(long, &[], 20).contains('\n'));
    }
}
