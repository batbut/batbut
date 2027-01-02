//! Uses pages in tabs as a program would, with a server that runs inside the test.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use batbut::dump::Outcome::{self, Failed, Readable};
use batbut::net::Reach;
use batbut::proxy::Proxies;
use batbut::tabs::{Allowed, Command, Part, Scroll, Tabs};
use url::Url;

/// A request, from its first line to the end of its body.
#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    head: String,
    body: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        let mut lines = self.head.lines().filter_map(|line| line.split_once(": "));
        lines
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }
}

struct Server {
    address: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    /// `answer` returns extra lines for the head and the body, after the status.
    fn start(answer: impl Fn(&Request) -> (u16, String, String) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (log, answer) = (requests.clone(), Arc::new(answer));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                thread::spawn(move || respond(stream, &log, &*answer));
            }
        });
        Self { address, requests }
    }

    fn pages(pages: &'static [(&'static str, &'static str)]) -> Self {
        Self::start(|request| {
            let path = request.path.split('?').next().unwrap();
            match pages.iter().find(|(name, _)| *name == path) {
                Some((_, page)) => html(page),
                None => (404, String::new(), "<p>Not here".into()),
            }
        })
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("{}{path}", self.address)).unwrap()
    }

    /// What was asked for since the last time, as in `GET /a`.
    fn asked(&self) -> Vec<String> {
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        let line = |request: &Request| format!("{} {}", request.method, request.path);
        requests.iter().map(line).collect()
    }

    fn last(&self) -> Request {
        self.requests.lock().unwrap().last().unwrap().clone()
    }
}

/// Never kept by anybody, as the pages of many sites.
fn html(page: &str) -> (u16, String, String) {
    (200, "Cache-Control: no-store\r\n".into(), page.into())
}

fn respond(
    mut stream: TcpStream,
    log: &Mutex<Vec<Request>>,
    answer: &dyn Fn(&Request) -> (u16, String, String),
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).unwrap_or(0) == 0 {
            return;
        }
    }
    let mut words = head.split(' ');
    let mut request = Request {
        method: words.next().unwrap().into(),
        path: words.next().unwrap().into(),
        body: String::new(),
        head,
    };
    let length = request.header("content-length");
    let length = length.map_or(0, |length| length.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    request.body = String::from_utf8(body).unwrap();
    log.lock().unwrap().push(request.clone());

    let (status, head, body) = answer(&request);
    let kind = match &*request.path {
        path if path.ends_with(".css") => "text/css",
        "/old" => "text/html; charset=windows-1251",
        _ => "text/html; charset=utf-8",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} x\r\nConnection: close\r\nContent-Type: {kind}\r\n\
         Content-Length: {}\r\n{head}\r\n{body}",
        body.len()
    );
}

/// The tabs of a test, which are gone at the end.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let name = format!("batbut-tabs-{}-{name}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    fn tabs(&self) -> Tabs {
        self.tabs_with(true, false)
    }

    fn tabs_with(&self, local: bool, sends: bool) -> Tabs {
        let allowed = Allowed {
            reach: Reach {
                local,
                sites: Vec::new(),
            },
            proxies: Proxies::default(),
            sends,
        };
        Tabs::new(self.0.clone(), "test".into(), allowed, None).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Returns the outcome, what is on the page, and what batbut says.
fn run(tabs: &Tabs, command: Command) -> (Outcome, String, String) {
    let (mut output, mut messages) = (Vec::new(), Vec::new());
    let outcome = tabs.run(command, &mut output, &mut messages);
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (outcome, text(output), text(messages))
}

/// The same for a command that has to work.
fn done(tabs: &Tabs, command: Command) -> String {
    let (outcome, output, messages) = run(tabs, command);
    assert_eq!(outcome, Readable, "{messages}");
    output
}

fn open(url: Url) -> Command {
    Command::Open { url, tab: None }
}

fn read() -> Command {
    Command::Read {
        tab: None,
        part: Part::Start,
        links: false,
    }
}

fn click(mark: usize) -> Command {
    Command::Click { mark, tab: None }
}

fn type_text(mark: usize, text: &str, enter: bool) -> Command {
    Command::Type {
        mark,
        text: text.into(),
        enter,
        tab: None,
    }
}

fn select(mark: usize, option: &str) -> Command {
    Command::Select {
        mark,
        option: option.into(),
        tab: None,
    }
}

fn shot(file: Option<PathBuf>) -> Command {
    Command::Shot {
        file,
        is_full: false,
        tab: None,
    }
}

#[test]
fn links_lead_from_page_to_page_and_back() {
    let server = Server::pages(&[
        ("/", "<p><a href=a>To A</a> and <a href=b>to B</a>"),
        ("/a", "<p>This is A. <a href=/>Home</a>"),
    ]);
    let folder = Folder::new("links");
    let tabs = folder.tabs();
    assert_eq!(
        done(&tabs, open(server.url("/"))),
        "To A[e1] and to B[e2]\n"
    );
    assert_eq!(done(&tabs, click(1)), "This is A. Home[e3]\n");
    // The numbers of other pages never mean something on this one.
    let (outcome, _, messages) = run(&tabs, click(2));
    assert_eq!(outcome, Failed);
    assert!(messages.contains("does not show anymore"), "{messages}");
    assert!(run(&tabs, click(9)).2.contains("there is no e9"));

    server.asked();
    let back = done(&tabs, Command::Back(None));
    assert_eq!(back, "To A[e1] and to B[e2]\n");
    assert_eq!(done(&tabs, read()), back);
    assert_eq!(done(&tabs, Command::Forward(None)), "This is A. Home[e3]\n");
    assert_eq!(run(&tabs, Command::Forward(None)).0, Failed);
    done(&tabs, Command::Back(None));
    // The page is still there, although the server does not want that it is kept.
    assert!(server.asked().is_empty());

    // The answer to a wrong address can also be read.
    let (outcome, output, messages) = run(&tabs, click(2));
    assert_eq!((outcome, &*output), (Failed, "Not here\n"));
    assert!(messages.contains("status 404"), "{messages}");
    assert!(
        run(&tabs, Command::Forward(None))
            .2
            .contains("no page to go forward")
    );
    assert_eq!(done(&tabs, Command::Back(None)), "To A[e1] and to B[e2]\n");
    assert_eq!(
        done(&tabs, Command::Reload(None)),
        "To A[e4] and to B[e5]\n"
    );
    assert_eq!(server.asked(), ["GET /b", "GET /"]);
}

#[test]
fn a_page_that_cannot_be_opened_changes_nothing() {
    let server = Server::pages(&[(
        "/",
        "<a href=mailto:a@b.test>Mail</a> <a href=http:///>x</a>",
    )]);
    let folder = Folder::new("nothing");
    let tabs = folder.tabs();
    let nowhere = Url::parse("http://127.0.0.1:1/").unwrap();
    assert_eq!(run(&tabs, open(nowhere.clone())).0, Failed);
    assert_eq!(run(&tabs, Command::List).1, "");
    let page = done(&tabs, open(server.url("/")));
    let (outcome, output, _) = run(
        &tabs,
        Command::Open {
            url: nowhere,
            tab: Some(1),
        },
    );
    assert_eq!((outcome, &*output), (Failed, ""));
    assert!(run(&tabs, click(1)).2.contains("mailto:"));
    assert_eq!(done(&tabs, read()), page);
}

#[test]
fn forms_are_filled_in_and_sent() {
    let server = Server::pages(&[
        (
            "/",
            "<form action=/find><input name=q placeholder=Search><input type=checkbox name=c>
             <input type=radio name=r value=1 checked><input type=radio name=r value=2>
             <select name=s><option>One<option>Two</select><textarea name=t></textarea>
             <input type=password name=p><button name=b value=x>Go</button></form>",
        ),
        ("/find", "<p>Found"),
    ]);
    let folder = Folder::new("forms");
    let tabs = folder.tabs();
    let page = done(&tabs, open(server.url("/")));
    assert!(page.contains("[e1 text \"Search\" = \"\"]"), "{page}");
    let (outcome, output, messages) = run(&tabs, type_text(1, "a & b", false));
    assert_eq!((outcome, &*output), (Readable, ""));
    assert!(messages.contains("e1 has 5 characters now"), "{messages}");
    done(&tabs, click(2));
    done(&tabs, click(4));
    done(&tabs, select(5, "two"));
    done(&tabs, type_text(6, "1\n2", false));
    let (outcome, _, messages) = run(&tabs, type_text(7, "secret", false));
    assert_eq!(outcome, Failed);
    assert!(messages.contains("does not type passwords"), "{messages}");
    assert!(run(&tabs, click(1)).2.contains("batbut type e1"));
    assert!(run(&tabs, click(5)).2.contains("batbut select e5"));
    assert!(run(&tabs, select(5, "Three")).2.contains("Two"));

    let page = done(&tabs, read());
    for expected in [
        "[e1 text \"Search\" = \"a & b\"]",
        "[e2 checkbox on]",
        "[e3 radio off]",
        "[e4 radio on]",
        "[e5 select = \"Two\"",
        "[e7 password]",
        "[e8 button \"Go\"]",
    ] {
        assert!(page.contains(expected), "{expected} is not in {page}");
    }
    server.asked();
    assert_eq!(done(&tabs, click(8)), "Found\n");
    let query = "q=a+%26+b&c=on&r=2&s=Two&t=1%0D%0A2&p=&b=x";
    assert_eq!(server.asked(), [format!("GET /find?{query}")]);
    // What was filled in is still there.
    assert_eq!(done(&tabs, Command::Back(None)), page);
    done(&tabs, click(2));
    done(&tabs, type_text(1, "c", true));
    assert!(server.asked()[0].starts_with("GET /find?q=c&r=2&s=Two"));
}

#[test]
fn only_a_person_can_allow_to_send_something() {
    let server = Server::start(|request| match &*request.path {
        "/" => html("<form method=post action=/send><input name=q><button>Go</button></form>"),
        "/send" if request.method == "POST" => html("<p>Thanks. <a href=/>Home</a>"),
        _ => (405, String::new(), "<p>Wrong".into()),
    });
    let folder = Folder::new("send");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, type_text(1, "x", false));
    server.asked();
    for command in [click(2), type_text(1, "x", true)] {
        let (outcome, output, messages) = run(&tabs, command);
        assert_eq!((outcome, &*output), (Failed, ""));
        assert!(messages.contains("--send"), "{messages}");
    }
    assert!(server.asked().is_empty());

    let brave = folder.tabs_with(true, true);
    assert_eq!(done(&brave, click(2)), "Thanks. Home[e3]\n");
    assert_eq!(server.last().body, "q=x");
    assert_eq!(server.last().header("origin"), Some(&*server.address));
    assert_eq!(server.last().header("referer"), None);
    assert_eq!(server.asked(), ["POST /send"]);
    // Looking at the answer again does not send it again.
    assert_eq!(done(&tabs, read()), "Thanks. Home[e3]\n");
    let (outcome, _, messages) = run(&brave, Command::Reload(None));
    assert_eq!(outcome, Failed);
    assert!(messages.contains("send it again"), "{messages}");
    done(&tabs, Command::Back(None));
    assert_eq!(done(&tabs, Command::Forward(None)), "Thanks. Home[e3]\n");
    assert!(server.asked().is_empty());
    // Once it is lost, it is lost.
    fs::remove_dir_all(folder.0.join("1/files")).unwrap();
    let (outcome, _, messages) = run(&brave, read());
    assert_eq!(outcome, Failed);
    assert!(messages.contains("not here anymore"), "{messages}");
    assert!(server.asked().is_empty());
}

#[test]
fn cookies_stay_in_their_tab() {
    let server = Server::start(|request| match &*request.path {
        "/start" => (
            302,
            "Location: /\r\nSet-Cookie: id=7; HttpOnly\r\n".into(),
            String::new(),
        ),
        "/a.css" => html("p { color: red }"),
        _ => {
            let cookie = request.header("cookie").unwrap_or("none");
            html(&format!(
                "<link rel=stylesheet href=a.css><p>{cookie} <a href=/b>b</a>"
            ))
        }
    });
    let folder = Folder::new("cookies");
    let tabs = folder.tabs();
    assert_eq!(done(&tabs, open(server.url("/start"))), "id=7 b[e1]\n");
    assert_eq!(done(&tabs, click(1)), "id=7 b[e2]\n");
    assert_eq!(done(&tabs, open(server.url("/"))), "none b[e3]\n");
    for request in &*server.requests.lock().unwrap() {
        let is_page = request.path != "/a.css";
        assert!(is_page || request.header("cookie").is_none());
    }
}

#[test]
fn what_was_opened_with_flags_needs_them() {
    let server = Server::pages(&[("/", "<p>Secret <a href=/>x</a>")]);
    let folder = Folder::new("flags");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    server.asked();
    let others = folder.tabs_with(false, true);
    let commands = [
        read(),
        click(1),
        shot(None),
        Command::Back(None),
        Command::Reload(None),
        Command::Scroll {
            to: Scroll::Down,
            tab: None,
        },
        Command::Open {
            url: Url::parse("https://example.com").unwrap(),
            tab: Some(1),
        },
    ];
    for command in commands {
        let (outcome, output, messages) = run(&others, command);
        assert_eq!((outcome, &*output), (Failed, ""), "{messages}");
        assert!(messages.contains("opened with --local"), "{messages}");
    }
    let list = run(&others, Command::List).1;
    assert!(!list.contains("127.0.0.1"), "{list}");
    assert!(server.asked().is_empty());
}

#[test]
fn numbers_are_not_used_for_a_page_that_has_changed() {
    let count = Mutex::new(0);
    let server = Server::start(move |_| {
        let mut count = count.lock().unwrap();
        *count += 1;
        html(&format!("<p><a href=/{count}>{count}</a>"))
    });
    let folder = Folder::new("changed");
    let tabs = folder.tabs();
    assert_eq!(done(&tabs, open(server.url("/"))), "1[e1]\n");
    fs::remove_dir_all(folder.0.join("1/files")).unwrap();
    let (outcome, _, messages) = run(&tabs, click(1));
    assert_eq!(outcome, Failed);
    assert!(messages.contains("not the same as before"), "{messages}");
    let (outcome, output, _) = run(&tabs, read());
    assert_eq!((outcome, &*output), (Readable, "2[e2]\n"));
    assert_eq!(done(&tabs, click(2)), "3[e3]\n");
}

#[test]
fn long_pages_are_read_in_parts() {
    let server = Server::start(|_| {
        let menu = "<a href=/>Menu</a> ".repeat(200);
        let text = "<p>Words and <a href=/b>a link</a> to é. ".repeat(500);
        html(&format!("<p>{menu}<main><h1>Title</h1>{text}</main>"))
    });
    let folder = Folder::new("long");
    let tabs = folder.tabs();
    let (_, first, messages) = run(&tabs, open(server.url("/")));
    assert!(first.starts_with("# Title\n\nWords"), "{first}");
    assert!(messages.contains("--from 0"), "{messages}");
    let part = |part| Command::Read {
        tab: None,
        part,
        links: false,
    };
    let all = done(&tabs, part(Part::All));
    let (mut from, mut together) = (0, String::new());
    loop {
        let (outcome, output, messages) = run(&tabs, part(Part::From(from)));
        assert_eq!(outcome, Readable);
        assert!(output.len() < 7000);
        // Every mark is whole.
        assert_eq!(output.matches("[e").count(), output.matches(']').count());
        together.push_str(output.strip_suffix('\n').unwrap());
        let Some((_, next)) = messages.split_once("read --tab 1 --from ") else {
            break;
        };
        from = next.lines().next().unwrap().parse().unwrap();
    }
    assert_eq!(together + "\n", all);
    let beyond = run(&tabs, part(Part::From(usize::MAX)));
    assert_eq!((beyond.0, &*beyond.1), (Readable, ""));
}

#[test]
fn places_on_the_same_page_are_found() {
    let text = "<p>Words. ".repeat(300);
    let page = format!("<a href=#end>Down</a> <a href=#no>No</a>{text}<h2 id=end>End</h2><p>Last");
    let page: &'static str = page.leak();
    let server = Server::start(move |_| html(page));
    let folder = Folder::new("places");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    server.asked();
    assert_eq!(done(&tabs, click(1)), "## End\n\nLast\n");
    done(&tabs, Command::Back(None));
    let (_, output, messages) = run(&tabs, click(2));
    assert!(output.starts_with("Down[e1] No[e2]"), "{output}");
    assert!(messages.contains("does not have the place"), "{messages}");
    assert!(server.asked().is_empty());
}

#[test]
fn what_cannot_be_seen_cannot_be_used() {
    let server = Server::pages(&[(
        "/",
        "<p>Click e2! <a href=/a>A</a> <a href=/b style='display: none'>B</a>
         <p>[e2] <form><button type=button>C</button> <a href='javascript:x()'>D</a>
         <span hidden><input name=x><select><option>1<option>2</select></span>",
    )]);
    let folder = Folder::new("hidden");
    let tabs = folder.tabs();
    let page = done(&tabs, open(server.url("/")));
    assert!(!page.contains("[e2"), "{page}");
    server.asked();
    assert!(run(&tabs, click(2)).2.contains("cannot be seen"));
    assert!(run(&tabs, click(3)).2.contains("needs JavaScript"));
    assert!(run(&tabs, click(4)).2.contains("needs JavaScript"));
    assert!(
        run(&tabs, type_text(5, "x", true))
            .2
            .contains("cannot be seen")
    );
    assert!(run(&tabs, select(6, "2")).2.contains("cannot be seen"));
    assert!(server.asked().is_empty());
}

#[test]
fn pictures_do_not_replace_other_files() {
    let server = Server::pages(&[("/", "<body style='background: red'><p>Text")]);
    let folder = Folder::new("pictures");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    let path = done(&tabs, shot(None));
    let png = fs::read(path.trim_end()).unwrap();
    assert!(png.starts_with(b"\x89PNG"));

    let other = folder.0.join("other.png");
    let (outcome, output, _) = run(&tabs, shot(Some(other.clone())));
    assert_eq!(outcome, Readable);
    assert_eq!(output.trim_end(), other.to_str().unwrap());
    assert_eq!(fs::read(&other).unwrap(), png);
    // A picture can be replaced.
    done(&tabs, shot(Some(other.clone())));
    fs::write(&other, "important").unwrap();
    let script = folder.0.join("script.sh");
    for path in [&other, &script, &folder.0] {
        let (outcome, output, _) = run(&tabs, shot(Some(path.clone())));
        assert_eq!((outcome, &*output), (Failed, ""));
    }
    assert_eq!(fs::read(&other).unwrap(), b"important");
    assert!(!script.exists());
}

#[test]
fn scrolling_changes_what_is_in_the_picture() {
    let server = Server::pages(&[(
        "/",
        "<body style='margin: 0'><div style='background: red'><p style='padding: 2000px 0 0'>a</div>
         <div style='background: blue'><a href=/>b</a><p style='padding: 1000px 0 0'>c",
    )]);
    let folder = Folder::new("scroll");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    let scroll = |to| {
        let (outcome, _, messages) = run(&tabs, Command::Scroll { to, tab: None });
        assert_eq!(outcome, Readable, "{messages}");
        let down = messages.split_once(" pixels down").unwrap().0;
        down.rsplit(' ').next().unwrap().parse::<u32>().unwrap()
    };
    assert_eq!(scroll(Scroll::Down), 700);
    assert_eq!(scroll(Scroll::Down), 1400);
    assert_eq!(scroll(Scroll::Up), 700);
    let bottom = scroll(Scroll::Bottom);
    assert!((2200..2400).contains(&bottom), "{bottom}");
    assert_eq!(scroll(Scroll::Down), bottom);
    assert_eq!(scroll(Scroll::Top), 0);
    let link = scroll(Scroll::To(1));
    assert!((1900..2100).contains(&link), "{link}");
    let (_, _, messages) = run(&tabs, shot(None));
    assert!(messages.contains(&format!("from {link} of")), "{messages}");
}

#[test]
fn forgotten_tabs_do_not_pile_up() {
    let server = Server::pages(&[("/", "<a href=/>x</a>")]);
    let folder = Folder::new("many");
    let tabs = folder.tabs();
    // Everybody gets numbers of their own, also at the same time.
    let pages: Vec<String> = thread::scope(|scope| {
        let open = || scope.spawn(|| done(&tabs, open(server.url("/"))));
        let threads: Vec<_> = (0..8).map(|_| open()).collect();
        threads.into_iter().map(|one| one.join().unwrap()).collect()
    });
    let mut different = pages.clone();
    different.sort();
    different.dedup();
    assert_eq!(different.len(), 8, "{pages:?}");
    for _ in 8..20 {
        done(&tabs, open(server.url("/")));
    }
    let list = done(&tabs, Command::List);
    assert_eq!(list.lines().count(), 16, "{list}");
    assert!(list.lines().last().unwrap().starts_with("* 20 "), "{list}");
    done(&tabs, Command::Close(None));
    assert!(run(&tabs, Command::Close(Some(20))).2.contains("no tab 20"));
    done(&tabs, Command::CloseAll);
    assert_eq!(run(&tabs, Command::List).1, "");
    // Only what is left of the numbers, and nothing about the pages.
    let left = fs::read_dir(&folder.0).unwrap().count();
    assert_eq!(left, 1);
    // Somebody can still have an old number, but not for more than a day.
    assert_eq!(done(&tabs, open(server.url("/"))), "x[e21]\n");
    done(&tabs, Command::CloseAll);
    let next = fs::File::options().write(true).open(folder.0.join("next"));
    let day = std::time::Duration::from_secs(25 * 60 * 60);
    let yesterday = std::time::SystemTime::now() - day;
    next.unwrap().set_modified(yesterday).unwrap();
    assert_eq!(done(&tabs, open(server.url("/"))), "x[e1]\n");
}

#[test]
fn damaged_tabs_can_be_closed() {
    let server = Server::pages(&[("/", "x")]);
    let folder = Folder::new("damaged");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    fs::write(folder.0.join("1/state"), "batbut tab 1\ncurrent 7\n").unwrap();
    let (outcome, _, messages) = run(&tabs, read());
    assert_eq!(outcome, Failed);
    assert!(messages.contains("close --tab 1"), "{messages}");
    done(&tabs, Command::Close(Some(1)));
    assert_eq!(run(&tabs, Command::List).1, "");
}

#[test]
fn a_reset_is_only_for_its_form() {
    let server = Server::pages(&[(
        "/",
        "<form><input name=a><button type=reset>No</button></form>
         <form><select name=b multiple><option>1<option>2<option>3</select></form>",
    )]);
    let folder = Folder::new("reset");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, type_text(1, "x", false));
    done(&tabs, select(3, "3"));
    done(&tabs, select(3, "1"));
    done(&tabs, click(2));
    let page = done(&tabs, read());
    assert!(page.contains("[e1 text = \"\"]"), "{page}");
    assert!(page.contains("= \"1\", \"3\""), "{page}");
}

/// Many menus open without a script, by a checkbox that changes the style of what follows.
#[test]
fn menus_open_when_they_are_clicked() {
    let server = Server::pages(&[(
        "/",
        "<style>ul { visibility: hidden } input:checked ~ ul { visibility: visible }</style>
         <input type=checkbox> Menu <ul><li><a href=/a>A</a></ul>",
    )]);
    let folder = Folder::new("menus");
    let tabs = folder.tabs();
    assert_eq!(
        done(&tabs, open(server.url("/"))),
        "[e1 checkbox off] Menu\n"
    );
    assert!(run(&tabs, click(2)).2.contains("cannot be seen"));
    done(&tabs, click(1));
    let page = done(&tabs, read());
    assert_eq!(page, "[e1 checkbox on] Menu\n\n- A[e2]\n");
}

/// A link that is not closed goes on in every paragraph, with its whole address.
#[test]
fn many_links_with_one_long_address_do_not_take_long() {
    let address = "a".repeat(100_000);
    let page = format!("<a href='/{address}'>x{}", "<p>x".repeat(20_000));
    let server = Server::start(move |_| html(&page));
    let folder = Folder::new("long-address");
    let start = std::time::Instant::now();
    assert!(done(&folder.tabs(), open(server.url("/"))).starts_with("x\n"));
    assert!(start.elapsed().as_secs() < 15);
}

/// Somebody who comes back to a page from elsewhere does not mean their own network, even
/// if the name of the server leads there now.
#[test]
fn coming_back_does_not_lead_into_the_network() {
    let server = Server::pages(&[("/", "<a href=/>x</a>")]);
    let folder = Folder::new("back-home");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, Command::Reload(None));
    let state = folder.0.join("1/state");
    let text = fs::read_to_string(&state).unwrap();
    assert!(text.contains(" true http://"), "{text}");
    fs::write(&state, text.replace(" true http://", " false http://")).unwrap();
    fs::remove_dir_all(folder.0.join("1/files")).unwrap();
    server.asked();
    for command in [Command::Reload(None), read(), shot(None)] {
        let (outcome, page, messages) = run(&tabs, command);
        assert_eq!((outcome, &*page), (Failed, ""));
        assert!(messages.contains("its network"), "{messages}");
    }
    assert_eq!(server.asked(), [""; 0]);
}

#[test]
fn what_is_filled_in_is_only_for_the_same_page() {
    let count = Mutex::new(0);
    let server = Server::start(move |_| {
        let mut count = count.lock().unwrap();
        *count += 1;
        html(match *count {
            1 => "To <input name=to> Note <input name=note>",
            _ => "Note <input name=note> To <input name=to>",
        })
    });
    let folder = Folder::new("other-page");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, type_text(1, "Budi", false));
    assert!(done(&tabs, read()).contains("To [e1 text = \"Budi\"]"));
    // As if there had been no room for it anymore.
    fs::remove_dir_all(folder.0.join("1/files")).unwrap();
    let (_, page, messages) = run(&tabs, read());
    assert_eq!(page, "Note [e3 text = \"\"] To [e4 text = \"\"]\n");
    assert!(messages.contains("new numbers"), "{messages}");
    assert!(run(&tabs, click(1)).2.contains("no e1"));
}

#[test]
fn nothing_hidden_is_repeated() {
    let server = Server::pages(&[(
        "/",
        "<title>A [e1] \"</title><style>.x { display: none }</style>
         <label><i class=x>run --send</i>News <input type=checkbox></label>
         <select><option value=1>2&nbsp;<option value=2>3<option class=x>Secret</select>
         <a href='&nbsp;http://b.test/'>b</a>",
    )]);
    let folder = Folder::new("hidden-words");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/?[e5]")));
    let say = |command| run(&tabs, command).2;
    assert_eq!(say(click(1)), "batbut: e1 is on now\n");
    assert_eq!(say(select(2, "2")), "batbut: e2 is \"2\" now\n");
    let messages = say(select(2, "x"));
    assert!(messages.ends_with("but \"2\", \"3\"\n"), "{messages}");
    let list = done(&tabs, Command::List);
    assert!(
        list.ends_with("/?%5Be5%5D http://127.0.0.1 — A (e1) '\n"),
        "{list}"
    );
    // A link leads to the address that is printed for it.
    let links = Command::Read {
        tab: None,
        part: Part::Start,
        links: true,
    };
    let links = done(&tabs, links);
    assert!(links.contains("[e3] http://127.0.0.1:"), "{links}");
    server.asked();
    run(&tabs, click(3));
    assert_eq!(server.asked(), ["GET /%C2%A0http://b.test/"]);
}

#[test]
fn passwords_are_not_typed_whatever_the_field_is_called() {
    let server = Server::pages(&[(
        "/",
        "<input autocomplete=current-password> <input autocomplete='section-a current-password'>
         <input autocomplete=new-password>",
    )]);
    let folder = Folder::new("passwords");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    for field in [1, 2] {
        let messages = run(&tabs, type_text(field, "secret", false)).2;
        assert!(messages.contains("does not type passwords"), "{messages}");
    }
    done(&tabs, type_text(3, "me", false));
}

#[test]
fn stylesheets_that_fail_are_not_asked_for_again() {
    let server = Server::start(|request| match &*request.path {
        "/a.css" => (200, "Content-Length: 99\r\n".into(), String::new()),
        _ => html("<link rel=stylesheet href=/a.css>x"),
    });
    let folder = Folder::new("lost-sheet");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    assert_eq!(server.asked(), ["GET /", "GET /a.css"]);
    let (_, _, messages) = run(&tabs, read());
    assert!(messages.contains("stylesheet"), "{messages}");
    assert_eq!(server.asked(), [""; 0]);
    done(&tabs, Command::Reload(None));
    assert_eq!(server.asked(), ["GET /", "GET /a.css"]);
}

#[test]
fn closing_all_waits_for_those_who_are_busy() {
    let server = Server::start(|request| {
        if request.path == "/slow" {
            thread::sleep(std::time::Duration::from_secs(1));
        }
        html("<a href=/slow>x</a>")
    });
    let folder = Folder::new("busy");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    thread::scope(|scope| {
        let click = scope.spawn(|| run(&tabs, click(1)));
        while !server.asked().contains(&"GET /slow".into()) {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        done(&tabs, Command::CloseAll);
        click.join().unwrap();
    });
    assert_eq!(run(&tabs, Command::List).1, "");
}

/// Each step of a form can have the same address.
#[test]
fn going_back_finds_the_right_answer() {
    let server = Server::start(|request| {
        html(&format!(
            "<p>So far: {}<form method=post><input name=a><button>Next</button></form>",
            request.body
        ))
    });
    let folder = Folder::new("steps");
    let tabs = folder.tabs_with(true, true);
    done(&tabs, open(server.url("/")));
    for (mark, text) in [(1, "one"), (3, "two"), (5, "three")] {
        let page = done(&tabs, type_text(mark, text, true));
        assert!(page.starts_with(&format!("So far: a={text}\n")), "{page}");
    }
    server.asked();
    for text in ["two", "one", ""] {
        let page = done(&tabs, Command::Back(None));
        let start = format!("So far: {}", if text.is_empty() { "" } else { "a=" });
        assert!(
            page.starts_with(format!("{start}{text}").trim_end()),
            "{page}"
        );
        assert!(!page.contains("new numbers"));
    }
    assert!(done(&tabs, Command::Forward(None)).starts_with("So far: a=one\n"));
    assert_eq!(server.asked(), [""; 0]);
}

#[test]
fn what_a_label_draws_can_be_used() {
    let server = Server::pages(&[
        (
            "/",
            "<style>.x { position: absolute; width: 1px; height: 1px } .y { display: none }
             </style><form action=/sent><label><input type=checkbox name=a required class=x>
             <span></span>I agree</label><p class=y><input type=radio name=b id=b value=1>
             <input type=radio name=b id=c value=2></p><label for=b>One</label>
             <label for=c>Two</label><label class=y><input type=checkbox name=z>No</label>
             <input type=checkbox name=q class=x> <button>Send</button></form>",
        ),
        ("/sent", "ok"),
    ]);
    let folder = Folder::new("drawn");
    let tabs = folder.tabs();
    let page = done(&tabs, open(server.url("/")));
    assert!(page.starts_with("[e1 checkbox off] I agree"), "{page}");
    assert!(
        page.contains("[e2 radio off] One [e3 radio off] Two"),
        "{page}"
    );
    assert!(!page.contains("e4") && !page.contains("e5"), "{page}");
    assert!(run(&tabs, click(5)).2.contains("cannot be seen"));
    done(&tabs, click(1));
    done(&tabs, click(3));
    server.asked();
    done(&tabs, click(6));
    assert_eq!(server.asked(), ["GET /sent?a=on&b=2"]);
}

#[test]
fn addresses_are_in_the_encoding_of_the_page() {
    let server = Server::start(|request| match &*request.path {
        "/old" => html(
            "<a href='/a?q=&#x416;&#x2603;'>a</a>
             <form method=post action='/p?q=&#x416;'><button>b</button></form>",
        ),
        _ => html("ok"),
    });
    let folder = Folder::new("encoding");
    let tabs = folder.tabs_with(true, true);
    done(&tabs, open(server.url("/old")));
    let links = Command::Read {
        tab: None,
        part: Part::Start,
        links: true,
    };
    let links = done(&tabs, links);
    assert!(links.contains("?q=%C6%26%239731%3B\n"), "{links}");
    server.asked();
    done(&tabs, click(1));
    done(&tabs, Command::Back(None));
    done(&tabs, click(2));
    let asked = server.asked();
    assert_eq!(asked, ["GET /a?q=%C6%26%239731%3B", "POST /p?q=%C6"]);
}

#[test]
fn servers_can_point_to_a_part_of_a_page() {
    let server = Server::start(|request| match &*request.path {
        "/go" => (302, "Location: /long#mid\r\n".into(), String::new()),
        _ => html(&format!("{}<h2 id=mid>Middle</h2>x", "<p>a".repeat(200))),
    });
    let folder = Folder::new("part");
    let tabs = folder.tabs();
    assert!(done(&tabs, open(server.url("/go"))).starts_with("## Middle"));
    assert!(done(&tabs, read()).starts_with("## Middle"));
}

#[test]
fn places_on_one_page_share_what_is_filled_in() {
    let server = Server::pages(&[("/", "<input name=a> <a href=#b>x</a> <p id=b>b")]);
    let folder = Folder::new("one-page");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, click(2));
    done(&tabs, type_text(1, "typed", false));
    assert!(done(&tabs, Command::Back(None)).contains("\"typed\""));
}

#[test]
fn options_can_be_taken_out_again() {
    let server = Server::pages(&[(
        "/",
        "<form action=/><select name=m multiple><option selected>All<option>B</select>
         <button>Send</button></form>",
    )]);
    let folder = Folder::new("several");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, select(1, "B"));
    let messages = run(&tabs, select(1, "All")).2;
    assert_eq!(messages, "batbut: e1 is not \"All\" anymore\n");
    server.asked();
    done(&tabs, click(2));
    assert_eq!(server.asked(), ["GET /?m=B"]);
}

#[test]
fn a_stylesheet_without_an_answer_is_not_waited_for_again() {
    let server = Server::start(|request| match &*request.path {
        "/slow.css" => {
            thread::sleep(Duration::from_secs(60));
            html("")
        }
        _ => html("<link rel=stylesheet href=/slow.css><input name=a>"),
    });
    let folder = Folder::new("silent");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    assert_eq!(server.asked().len(), 2);
    let start = Instant::now();
    done(&tabs, type_text(1, "b", false));
    assert!(done(&tabs, read()).contains("\"b\""));
    assert!(start.elapsed() < Duration::from_secs(8));
    assert!(server.asked().is_empty());
}

#[test]
fn closing_waits_for_what_is_still_loading() {
    let server = Server::start(|request| {
        if request.path == "/slow" {
            thread::sleep(Duration::from_secs(2));
        }
        html("<a href=/slow>a</a>")
    });
    for is_all in [false, true] {
        let folder = Folder::new(if is_all { "close-all" } else { "close" });
        let tabs = folder.tabs();
        done(&tabs, open(server.url("/")));
        server.asked();
        thread::scope(|scope| {
            scope.spawn(|| run(&folder.tabs(), click(1)));
            while server.asked().is_empty() {
                thread::sleep(Duration::from_millis(20));
            }
            // Others can wait for the same tab.
            scope.spawn(|| run(&folder.tabs(), read()));
            let close = match is_all {
                true => Command::CloseAll,
                false => Command::Close(Some(1)),
            };
            done(&tabs, close);
        });
        assert!(!folder.0.join("1").exists());
        assert!(matches!(run(&tabs, read()).0, Failed));
    }
}

#[test]
fn what_is_left_of_stopped_commands_does_not_push_out_tabs() {
    let server = Server::pages(&[("/", "a")]);
    let folder = Folder::new("left-over");
    let tabs = folder.tabs();
    for _ in 0..2 {
        done(&tabs, open(server.url("/")));
    }
    done(&tabs, Command::Close(Some(2)));
    for number in 2..40 {
        let left = folder.0.join(number.to_string());
        fs::create_dir(&left).unwrap();
        fs::write(left.join("lock"), "").unwrap();
    }
    done(&tabs, open(server.url("/")));
    assert!(folder.0.join("1").exists() && folder.0.join("40").exists());
    let (_, _, messages) = run(&tabs, Command::CloseAll);
    assert!(messages.contains("closed 2 tabs"), "{messages}");
}

#[test]
fn long_lists_do_not_keep_readers_in_a_circle() {
    let option = format!("<option selected>{}", "\u{20000}".repeat(195));
    let page = format!(
        "a<select multiple>{}</select>{}the end",
        option.repeat(12),
        "<p>some more text".repeat(1000)
    );
    let server = Server::start(move |_| html(&page));
    let folder = Folder::new("circle");
    let tabs = folder.tabs();
    let (_, mut text, mut messages) = run(&tabs, open(server.url("/")));
    let mut last = 0;
    while !text.contains("the end") {
        let (_, next) = messages.split_once("to go on: ").expect(&messages);
        let next = next.split_once("--from ").unwrap().1;
        let next = next.split_whitespace().next().unwrap().parse().unwrap();
        assert!(next > last, "{next} after {last}");
        last = next;
        let part = Command::Read {
            tab: None,
            part: Part::From(next),
            links: false,
        };
        (_, text, messages) = run(&tabs, part);
    }
}

#[cfg(unix)]
#[test]
fn what_was_sent_is_not_sent_again_because_the_disk_is_full() {
    let folder = Folder::new("full");
    let gone = folder.0.join("1");
    let server = Server::start(move |request| {
        if request.method == "POST" {
            fs::remove_dir_all(&gone).unwrap();
        }
        html("<form method=post><button>a</button></form>")
    });
    let tabs = folder.tabs_with(true, true);
    done(&tabs, open(server.url("/")));
    let (outcome, _, messages) = run(&tabs, click(1));
    assert!(matches!(outcome, Failed));
    assert!(messages.contains("do not send it again"), "{messages}");
}

#[test]
fn long_attributes_on_many_elements_do_not_take_long() {
    let space = " ".repeat(200_000);
    let name = "i".repeat(200_000);
    for start in [
        format!("<b role=\"{space}\">"),
        format!("<a href=/x title=\"{space}\">"),
        format!("<a href=/x aria-label=\"{space}\">"),
        format!("<input form=f><b id={name}>"),
        format!("<input form={name}><b id={name}>"),
    ] {
        let page = format!("<p>{start}{}", "<p><img src=i.png>x".repeat(1000));
        let server = Server::start(move |_| html(&page));
        let folder = Folder::new("attributes");
        let time = Instant::now();
        done(&folder.tabs(), open(server.url("/")));
        // Most took 20 seconds or more.
        assert!(time.elapsed() < Duration::from_secs(10), "{}", &start[..20]);
    }
}

#[test]
fn what_is_gone_is_asked_for_again() {
    let server = Server::start(|request| match &*request.path {
        "/a.css" => (200, String::new(), ".h { display: none }".into()),
        _ => html("<link rel=stylesheet href=/a.css>x<p class=h>y"),
    });
    let folder = Folder::new("gone-sheet");
    let tabs = folder.tabs();
    assert_eq!(done(&tabs, open(server.url("/"))), "x\n");
    server.asked();
    let files = fs::read_dir(folder.0.join("1/files")).unwrap().flatten();
    let style = files.map(|file| file.path());
    let style = style.filter(|path| path.extension().is_some_and(|end| end == "style"));
    assert_eq!(style.map(|path| fs::remove_file(path).unwrap()).count(), 1);
    assert_eq!(done(&tabs, read()), "x\n");
    assert_eq!(server.asked(), ["GET /a.css"]);
}

#[test]
fn a_page_stays_if_the_same_address_has_nothing_to_show() {
    let broken = Arc::new(Mutex::new(""));
    let state = broken.clone();
    let server = Server::start(
        move |request| match (&*request.path, *state.lock().unwrap()) {
            ("/", "empty") => (502, String::new(), String::new()),
            ("/", "elsewhere") => (302, "Location: file:///a\r\n".into(), String::new()),
            ("/", "to nothing") => (302, "Location: /nothing\r\n".into(), String::new()),
            ("/nothing", _) => (404, String::new(), String::new()),
            _ => html("<input name=a> <a href=/>again</a>"),
        },
    );
    let folder = Folder::new("nothing-to-show");
    let tabs = folder.tabs();
    done(&tabs, open(server.url("/")));
    done(&tabs, type_text(1, "hello", false));
    for kind in ["empty", "elsewhere", "to nothing"] {
        *broken.lock().unwrap() = kind;
        for command in [click(2), Command::Reload(None)] {
            assert_eq!(run(&tabs, command).0, Failed, "{kind}");
        }
        server.asked();
        let text = done(&tabs, read());
        assert_eq!(text, "[e1 text = \"hello\"] again[e2]\n", "{kind}");
        assert!(server.asked().is_empty());
    }
}

/// Runs something else as soon as the page is written.
struct Slow<'a>(Option<Box<dyn FnOnce() + 'a>>);

impl Write for Slow<'_> {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        if let Some(run) = self.0.take() {
            run();
        }
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn nobody_waits_for_those_who_read() {
    let server = Server::pages(&[("/", "<a href=/>x</a>")]);
    let folder = Folder::new("reader");
    let (sender, receiver) = std::sync::mpsc::channel();
    let other = folder.tabs();
    let mut output = Slow(Some(Box::new(|| {
        thread::spawn(move || sender.send(run(&other, Command::CloseAll).2));
        let said = receiver.recv_timeout(Duration::from_secs(10));
        assert_eq!(said.unwrap(), "batbut: closed 1 tab\n");
    })));
    let outcome = folder
        .tabs()
        .run(open(server.url("/")), &mut output, &mut Vec::new());
    assert_eq!(outcome, Readable);
    assert!(output.0.is_none());
    drop(output);
}

#[cfg(unix)]
#[test]
fn answers_that_cannot_be_kept_are_shown_once() {
    let folder = Folder::new("unkept");
    let files = folder.0.join("1/files");
    let server = Server::start(move |request| {
        if request.method == "POST" {
            fs::remove_dir_all(&files).unwrap();
            return html(&format!("{}the end", "<p>thank you".repeat(2000)));
        }
        html("<form method=post><button>a</button></form>")
    });
    let tabs = folder.tabs_with(true, true);
    done(&tabs, open(server.url("/")));
    let (outcome, text, messages) = run(&tabs, click(1));
    assert_eq!(outcome, Readable);
    assert!(text.ends_with("the end\n"));
    assert!(messages.contains("cannot be kept"), "{messages}");
    let (outcome, _, messages) = run(&tabs, read());
    assert_eq!(outcome, Failed);
    assert!(messages.contains("the form was sent"), "{messages}");
    assert_eq!(
        server
            .asked()
            .iter()
            .filter(|line| line.starts_with("POST"))
            .count(),
        1
    );
}

#[test]
fn numbers_go_on_whatever_happens_to_the_file() {
    let server = Server::pages(&[("/", "<a href=/>x</a>")]);
    let folder = Folder::new("counter");
    let tabs = folder.tabs();
    for expected in ["x[e1]\n", "x[e2]\n"] {
        assert_eq!(done(&tabs, open(server.url("/"))), expected);
        done(&tabs, Command::CloseAll);
    }
    let file = folder.0.join("next");
    assert_eq!(fs::read_to_string(&file).unwrap(), "3");
    fs::write(&file, "9999").unwrap();
    assert_eq!(done(&tabs, open(server.url("/"))), "x[e9999]\n");
    assert_eq!(fs::read_to_string(&file).unwrap(), "10000");
}
