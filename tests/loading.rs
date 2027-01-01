//! Loads things from a server that runs inside the test.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use batbut::cache::Cache;
use batbut::dom::NodeId;
use batbut::dump::{self, Options, Outcome};
use batbut::fonts::Fonts;
use batbut::images::Image;
use batbut::layout::Layout;
use batbut::loader::{Event, Loader};
use batbut::net::{Client, Kind, Origin, Reach, Response};
use batbut::page::{Change, Page};
use cosmic_text::fontdb;
use url::Url;

const IMAGE: &[u8] = include_bytes!("images/lossless.webp");

/// Answers requests and remembers them.
struct Server {
    address: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// `answer` gets the path and the whole request, and returns everything from
    /// the status code on.
    fn start(answer: impl Fn(&str, &str) -> Vec<u8> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let answer = Arc::new(answer);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                thread::spawn(move || respond(stream, &log, &*answer));
            }
        });
        Self { address, requests }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("{}{path}", self.address)).unwrap()
    }

    /// The paths that were asked for, in alphabetical order.
    fn paths(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let path = |request: &String| request.split(' ').nth(1).unwrap().to_owned();
        let mut paths: Vec<_> = requests.iter().map(path).collect();
        paths.sort();
        paths
    }
}

fn respond(
    mut stream: TcpStream,
    log: &Mutex<Vec<String>>,
    answer: &dyn Fn(&str, &str) -> Vec<u8>,
) {
    let mut request = String::new();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    while !request.ends_with("\r\n\r\n") {
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return;
        }
    }
    let path = request.split(' ').nth(1).unwrap().to_owned();
    log.lock().unwrap().push(request.clone());
    let _ = stream.write_all(b"HTTP/1.1 ");
    let _ = stream.write_all(&answer(&path, &request));
}

fn answer(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut answer = format!("{status}\r\nConnection: close\r\n");
    for header in headers {
        answer.push_str(&format!("{header}\r\n"));
    }
    answer.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    [answer.as_bytes(), body].concat()
}

/// A cache in an empty folder that is removed again at the end.
struct TestCache(PathBuf);

impl TestCache {
    fn new(name: &str) -> Self {
        let name = format!("batbut-test-{}-{name}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    fn client(&self) -> Client {
        let cache = Cache::open(self.0.clone(), 1 << 20).unwrap();
        Client::new("test", Some(cache))
    }
}

impl Drop for TestCache {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn get(client: &Client, url: &Url) -> Result<Response, String> {
    let response = client.fetch(url, Kind::Document, None, false);
    response.map_err(|error| error.to_string())
}

/// For a page on the same server. Unlike pages, images of local servers are kept.
fn get_image(client: &Client, url: &Url) -> Result<Response, String> {
    let page = Origin {
        url: url.clone(),
        is_local: true,
    };
    let response = client.fetch(url, Kind::Image, Some(&page), false);
    response.map_err(|error| error.to_string())
}

fn gzip(body: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(body).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn says_little_about_the_user() {
    let server = Server::start(|_, _| answer("200 OK", &["Set-Cookie: a=b"], b"x"));
    let client = Client::new("test", None);
    for _ in 0..2 {
        let response = get(&client, &server.url("/?q#secret")).unwrap();
        assert_eq!(response.body, b"x");
    }
    for request in &*server.requests.lock().unwrap() {
        let request = request.to_ascii_lowercase();
        let mut names: Vec<_> = request
            .lines()
            .skip(1)
            .filter_map(|line| line.split(':').next())
            .filter(|name| !name.is_empty())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["accept", "accept-encoding", "host", "user-agent"]);
        assert!(!request.contains("secret"));
    }
}

#[test]
fn follows_redirects_but_not_forever() {
    let server = Server::start(|path, _| match path {
        "/a" => answer("302 Found", &["Location: b?c"], b""),
        "/b?c" => answer(
            "200 OK",
            &["Content-Type: text/html; charset=UTF-8"],
            b"here",
        ),
        "/file" => answer("301 Moved", &["Location: file:///etc/passwd"], b""),
        _ => answer("301 Moved", &["Location: /loop"], b""),
    });
    let client = Client::new("test", None);
    let response = get(&client, &server.url("/a")).unwrap();
    assert_eq!(response.url, server.url("/b?c"));
    assert_eq!(response.content_type, "text/html");
    assert_eq!(response.charset.as_deref(), Some("UTF-8"));
    assert!(response.is_local);
    assert!(get(&client, &server.url("/file")).is_err());

    assert!(get(&client, &server.url("/loop")).is_err());
    let loops = server
        .paths()
        .iter()
        .filter(|path| *path == "/loop")
        .count();
    assert_eq!(loops, 11);
}

#[test]
fn redirects_may_contain_other_characters() {
    let server = Server::start(|path, _| match path {
        "/a" => answer("301 Moved", &["Location: /caf\u{e9}?\u{e9}"], b""),
        "/b" => b"301 Moved\r\nConnection: close\r\nLocation: /caf\xE9\r\n\r\n".to_vec(),
        _ => answer("200 OK", &[], b"here"),
    });
    let client = Client::new("test", None);
    for (path, target) in [("/a", "/caf%C3%A9?%C3%A9"), ("/b", "/caf%E9")] {
        let response = get(&client, &server.url(path)).unwrap();
        assert_eq!(response.url, server.url(target));
    }
}

#[test]
fn only_files_are_read() {
    let client = Client::new("test", None);
    let error = |path: &str| {
        let url = Url::parse(&format!("file://{path}")).unwrap();
        client.fetch(&url, Kind::Image, None, false).unwrap_err()
    };
    let folder = Url::from_file_path(env!("CARGO_MANIFEST_DIR")).unwrap();
    assert_eq!(error(folder.path()).to_string(), "this is not a file");
    // Others, such as `/dev/tty`, would keep us waiting forever.
    #[cfg(unix)]
    assert_eq!(error("/dev/null").to_string(), "this is not a file");
}

#[test]
fn pages_on_the_web_cannot_reach_local_servers() {
    let server = Server::start(|_, _| answer("200 OK", &["Content-Type: image/png"], b"x"));
    let client = Client::new("test", None);
    let page = |is_local| Origin {
        url: Url::parse("http://example.com/").unwrap(),
        is_local,
    };
    let by_name = server.address.replace("127.0.0.1", "localhost");
    for url in [server.url("/"), Url::parse(&by_name).unwrap()] {
        let result = client.fetch(&url, Kind::Image, Some(&page(false)), false);
        assert!(result.is_err());
    }
    assert!(server.paths().is_empty());
    let result = client.fetch(&server.url("/"), Kind::Image, Some(&page(true)), false);
    assert!(result.is_ok());
}

#[test]
fn compressed_files_cannot_fill_the_memory() {
    let bomb = gzip(&vec![0; 40 << 20]);
    assert!(bomb.len() < 1 << 20);
    let server = Server::start(move |path, _| {
        let body = if path == "/bomb" {
            &bomb
        } else {
            &gzip(b"hello")
        };
        answer("200 OK", &["Content-Encoding: gzip"], body)
    });
    let client = Client::new("test", None);
    assert_eq!(get(&client, &server.url("/")).unwrap().body, b"hello");
    let error = get(&client, &server.url("/bomb")).unwrap_err();
    assert_eq!(error, "the file is too large");
}

#[test]
fn documents_for_programs_are_smaller() {
    let page = gzip(&vec![b' '; 9 << 20]);
    let server = Server::start(move |_, _| answer("200 OK", &["Content-Encoding: gzip"], &page));
    assert!(get(&Client::new("test", None), &server.url("/")).is_ok());
    let error = get(&reader(true), &server.url("/")).unwrap_err();
    assert_eq!(error, "the file is too large");
}

#[test]
fn files_that_end_early_are_not_used() {
    let server = Server::start(|_, _| {
        b"200 OK\r\nCache-Control: max-age=60\r\nContent-Length: 9\r\n\r\nshort".to_vec()
    });
    let folder = TestCache::new("early");
    let client = folder.client();
    for _ in 0..2 {
        assert!(get_image(&client, &server.url("/")).is_err());
    }
    assert_eq!(server.paths().len(), 2);
}

#[test]
fn cache_saves_requests_and_downloads() {
    let server = Server::start(|path, request| {
        let request = request.to_ascii_lowercase();
        let text = "Content-Type: text/plain";
        match path {
            "/fresh" => answer("200 OK", &["Cache-Control: max-age=60", text], b"fresh"),
            "/private" => answer("200 OK", &["Cache-Control: no-store", "ETag: x"], b"new"),
            _ if request.contains("if-none-match: w/\"1\"") => {
                b"304 Not Modified\r\nConnection: close\r\n\r\n".to_vec()
            }
            _ => answer("200 OK", &["ETag: W/\"1\"", text], b"checked"),
        }
    });
    let folder = TestCache::new("requests");
    let client = folder.client();
    for (path, body) in [
        ("/fresh", "fresh"),
        ("/checked", "checked"),
        ("/private", "new"),
    ] {
        for _ in 0..2 {
            let response = get_image(&client, &server.url(path)).unwrap();
            assert_eq!(response.body, body.as_bytes());
            if path != "/private" {
                assert_eq!(response.content_type, "text/plain");
            }
        }
    }
    let expected = ["/checked", "/checked", "/fresh", "/private", "/private"];
    assert_eq!(server.paths(), expected);

    // Without checking, when an image comes back into view.
    let page = |url| Origin {
        url,
        is_local: true,
    };
    let here = page(server.url("/"));
    let again = client.fetch(&server.url("/checked"), Kind::Image, Some(&here), true);
    assert_eq!(again.unwrap().body, b"checked");
    assert_eq!(server.paths().len(), expected.len());
    // Other sites cannot find out what is in there.
    let other = page(Url::parse("http://other.test/").unwrap());
    let other = client.fetch(&server.url("/fresh"), Kind::Image, Some(&other), false);
    assert!(other.is_ok());
    assert_eq!(server.paths().len(), expected.len() + 1);
}

#[test]
fn every_cache_control_line_counts() {
    let server = Server::start(|path, _| {
        let header = match path {
            "/a" => "Cache-Control: no-store",
            _ => "Vary: *",
        };
        let headers = ["Cache-Control: max-age=60", "Vary: Accept", header];
        answer("200 OK", &headers, b"x")
    });
    let folder = TestCache::new("lines");
    let client = folder.client();
    for path in ["/a", "/a", "/b", "/b"] {
        get_image(&client, &server.url(path)).unwrap();
    }
    assert_eq!(server.paths(), ["/a", "/a", "/b", "/b"]);
}

/// A page with everything around it that a window would have.
struct View {
    page: Page,
    events: Receiver<Event>,
    fonts: Fonts,
}

impl View {
    fn open(url: Url) -> Self {
        let (sender, events) = channel();
        let loader = Loader::new(Client::new("test", None), move |event| {
            let _ = sender.send(event);
        });
        let mut db = fontdb::Database::new();
        db.load_font_data(include_bytes!("fonts/Ahem.ttf").to_vec());
        db.set_serif_family("Ahem");
        db.set_sans_serif_family("Ahem");
        db.set_monospace_family("Ahem");
        Self {
            page: Page::open(url, loader),
            events,
            fonts: Fonts::new("en-US".into(), db),
        }
    }

    fn next(&mut self) -> Change {
        let event = self.events.recv_timeout(Duration::from_secs(20)).unwrap();
        self.page.handle(event, &self.fonts)
    }

    fn wait_for_content(&mut self) {
        while self.next() != Change::Content {}
    }

    fn lay_out(&mut self) -> Layout {
        let content = self.page.content().unwrap();
        batbut::layout::layout(content, &mut self.fonts, 800, 1.0)
    }

    fn text(&self) -> String {
        let dom = self.page.content().unwrap().dom;
        let mut next = Some(batbut::dom::Dom::DOCUMENT);
        let mut text = String::new();
        while let Some(node) = next {
            if let batbut::dom::NodeData::Text(part) = &dom.node(node).data {
                text.push_str(part);
            }
            next = dom.next(node, true);
        }
        text
    }

    /// Waits for `count` images and returns where they are.
    fn wait_for_images(&mut self, count: usize) -> Vec<NodeId> {
        let mut loaded = Vec::new();
        while loaded.len() < count {
            match self.next() {
                Change::Images(nodes) => loaded.extend(nodes),
                change => panic!("{change:?}"),
            }
        }
        loaded
    }

    fn has_bitmap(&self, node: NodeId) -> bool {
        let image = self.page.content().unwrap().images.get(node);
        matches!(
            image,
            Some(Image::Loaded {
                bitmap: Some(_),
                ..
            })
        )
    }

    fn is_idle(&self) -> bool {
        self.events
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    }
}

/// Serves the same files to everyone.
fn files(files: &[(&'static str, &'static str, &[u8])]) -> Server {
    let answers: HashMap<_, _> = files
        .iter()
        .map(|(path, kind, body)| {
            let header = format!("Content-Type: {kind}");
            (*path, answer("200 OK", &[&header], body))
        })
        .collect();
    Server::start(move |path, _| {
        let missing = || answer("404 Not Found", &["Content-Type: text/html"], b"<p>gone");
        answers.get(path).cloned().unwrap_or_else(missing)
    })
}

#[test]
fn pages_use_their_stylesheets() {
    let html = b"<base href=/css/><title>Test</title>\
        <link rel=stylesheet href=a.css><link rel=stylesheet href=missing.css>\
        <link rel=stylesheet href=not-css.css><link rel=stylesheet media=print href=print.css>\
        <link rel='alternate stylesheet' href=other.css><link rel=preload href=preload.css>\
        <script src=script.js></script><iframe src=frame.html></iframe>\
        <style>p { margin-left: 7px }</style><p>x";
    let server = files(&[
        ("/", "text/html", html),
        (
            "/css/a.css",
            "text/css",
            b"body { margin: 0 } p { margin-left: 5px; text-indent: 0 }",
        ),
        (
            "/css/not-css.css",
            "text/html",
            b"p { margin-left: 100px !important }",
        ),
    ]);
    let mut view = View::open(server.url("/"));
    assert!(view.page.content().is_none());
    view.wait_for_content();
    // The order on the page counts, and not where the rules are from.
    let layout = view.lay_out();
    assert_eq!(layout.glyphs(&layout.runs[0])[0].x, 7.0);
    assert_eq!(layout.lines[0].top, 16.0);
    let expected = ["/", "/css/a.css", "/css/missing.css", "/css/not-css.css"];
    assert_eq!(server.paths(), expected);
    assert_eq!(view.page.title(), "http://127.0.0.1 — Test");
    assert!(view.is_idle());
}

#[test]
fn images_are_loaded_near_the_window() {
    let page = format!(
        "<style>* {{ margin: 0 }} img {{ display: block }}</style>\
         <img src=a.webp><img src=a.webp><img src=broken.png alt=broken>\
         <pre>{}</pre><img src=far.webp width=10 height=10>",
        "x\n".repeat(300)
    );
    let server = files(&[
        ("/", "text/html", page.as_bytes()),
        ("/a.webp", "image/webp", IMAGE),
        ("/far.webp", "image/webp", IMAGE),
        ("/broken.png", "image/png", b"\x89PNG"),
    ]);
    let mut view = View::open(server.url("/"));
    view.wait_for_content();
    let layout = view.lay_out();
    assert_eq!(layout.images.len(), 4);
    view.page.update_images(&layout, 0.0, 600.0);
    view.page.update_images(&layout, 0.0, 600.0);
    let near = view.wait_for_images(3);
    assert!(view.is_idle());
    // The same image in two places is only loaded once.
    assert_eq!(server.paths(), ["/", "/a.webp", "/broken.png"]);

    let layout = view.lay_out();
    // The broken one became text.
    assert_eq!(layout.images.len(), 3);
    assert_eq!(
        (layout.images[0].width, layout.images[0].height),
        (102.0, 70.0)
    );
    assert_eq!(layout.images[1].top, 70.0);
    let far = layout.images[2];
    view.page.update_images(&layout, far.top, 600.0);
    assert_eq!(view.wait_for_images(1), [far.node]);
    assert!(view.has_bitmap(far.node));
    assert!(near.iter().all(|&node| !view.has_bitmap(node)));
    // Its bitmap is as large as it is shown.
    let content = view.page.content().unwrap();
    let Some(Image::Loaded { size, bitmap }) = content.images.get(far.node) else {
        panic!("it was loaded");
    };
    let bitmap = bitmap.as_ref().unwrap();
    assert_eq!((*size, bitmap.width, bitmap.height), ((102, 70), 10, 10));

    // Back at the top they are needed again.
    view.page.update_images(&layout, 0.0, 600.0);
    let again = view.wait_for_images(2);
    assert!(again.iter().all(|&node| view.has_bitmap(node)));
    assert!(!view.has_bitmap(far.node));
}

#[test]
fn images_that_keep_changing_are_not_loaded_forever() {
    let wide = {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, 1000, 10);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0; 10_000]).unwrap();
        writer.finish().unwrap();
        file
    };
    let count = Mutex::new(0);
    let server = Server::start(move |path, _| {
        if path == "/" {
            return answer(
                "200 OK",
                &["Content-Type: text/html"],
                b"<img src=a width=50>",
            );
        }
        *count.lock().unwrap() += 1;
        let body = if *count.lock().unwrap() == 1 {
            IMAGE
        } else {
            &wide
        };
        answer("200 OK", &["Cache-Control: no-store"], body)
    });
    let mut view = View::open(server.url("/"));
    view.wait_for_content();
    let layout = view.lay_out();
    view.page.update_images(&layout, 0.0, 600.0);
    view.wait_for_images(1);
    let layout = view.lay_out();
    view.page.forget_images();
    view.page.update_images(&layout, 0.0, 600.0);
    view.wait_for_images(1);
    view.page.update_images(&layout, 0.0, 600.0);
    assert!(view.is_idle());
    assert_eq!(server.paths(), ["/", "/a", "/a"]);
}

#[test]
fn other_kinds_of_files_are_shown_too() {
    let text = format!("<b>not bold</b>\n{}", "\u{e9}\n".repeat(5000));
    let server = files(&[
        ("/text", "text/plain", text.as_bytes()),
        ("/image", "image/webp", IMAGE),
        ("/program", "application/octet-stream", b"MZ"),
        ("/old", "text/html", b"<title>\xE9&#x202E;</title><p>\xE9"),
    ]);
    let open = |path| {
        let mut view = View::open(server.url(path));
        view.wait_for_content();
        view
    };
    assert!(open("/text").text().ends_with(&text));
    let old = open("/old");
    assert!(old.text().ends_with('\u{e9}'));
    assert_eq!(old.page.title(), "http://127.0.0.1 — \u{e9}");
    assert!(open("/missing").text().ends_with("gone"));
    assert!(open("/program").text().contains("application/octet-stream"));
    let mut view = open("/image");
    assert_eq!(view.lay_out().images.len(), 1);

    let mut view = View::open(Url::parse("http://127.0.0.1:1/<b>").unwrap());
    view.wait_for_content();
    assert!(view.text().contains("/%3Cb%3E"));
}

#[test]
fn long_lines_are_laid_out_in_pieces() {
    // About 300 KB each.
    let text = "1234567, ".repeat(33_000);
    let html = format!("<title>x</title><p>{text}");
    let css = format!("<body><style style='display: block'>{text}");
    let server = files(&[
        ("/json", "application/json", text.as_bytes()),
        ("/html", "text/html", html.as_bytes()),
        ("/css", "text/html", css.as_bytes()),
    ]);
    for path in ["/json", "/html", "/css"] {
        let mut view = View::open(server.url(path));
        view.wait_for_content();
        let content = view.page.content().unwrap();
        let mut layout = Layout::new(content, 800, 1.0);
        layout.extend_to(content, &mut view.fonts, 600.0);
        assert!(!layout.is_complete(), "{path}");
        assert!(view.text().ends_with(&text));
    }
}

#[test]
fn descriptions_of_images_are_not_endless() {
    let html = format!("<img alt='{}'>", "1234567, ".repeat(33_000));
    let server = files(&[("/", "text/html", html.as_bytes())]);
    let mut view = View::open(server.url("/"));
    view.wait_for_content();
    let layout = view.lay_out();
    let glyphs: usize = layout.runs.iter().map(|run| layout.glyphs(run).len()).sum();
    assert!((1000..10_000).contains(&glyphs), "{glyphs}");
}

#[test]
fn templates_do_not_style_the_page() {
    let html = b"<head><template><title>wrong</title><base href=/wrong/>\
        <link rel=stylesheet href=a.css><style>p { margin-left: 50px }</style></template>\
        <title>right</title><link rel=stylesheet href=b.css><p>x";
    let server = files(&[
        ("/", "text/html", html),
        ("/wrong/a.css", "text/css", b"p { margin-left: 90px }"),
        ("/b.css", "text/css", b"body { margin: 0 }"),
    ]);
    let mut view = View::open(server.url("/"));
    view.wait_for_content();
    assert_eq!(server.paths(), ["/", "/b.css"]);
    let layout = view.lay_out();
    assert_eq!(layout.glyphs(&layout.runs[0])[0].x, 0.0);
    assert_eq!(view.page.title(), "http://127.0.0.1 — right");
}

#[test]
fn files_do_not_look_like_websites() {
    let name = format!("batbut-test-{} title.html", std::process::id());
    let path = std::env::temp_dir().join(&name);
    std::fs::write(
        &path,
        "<meta charset=utf-8><title>\u{202E}bank.example\u{61C} — Login</title>x",
    )
    .unwrap();
    let mut view = View::open(Url::from_file_path(&path).unwrap());
    view.wait_for_content();
    let _ = std::fs::remove_file(&path);
    let expected = format!("file: {name} — bank.example — Login");
    assert_eq!(view.page.title(), expected);
}

#[test]
fn the_first_base_with_an_address_counts() {
    let html =
        b"<svg><base href=/svg/></svg><base target=_blank><base href=/css/><base href=/other/>\
        <link rel=stylesheet href=a.css>x";
    let server = files(&[("/", "text/html", html), ("/css/a.css", "text/css", b"")]);
    let mut view = View::open(server.url("/"));
    view.wait_for_content();
    assert_eq!(server.paths(), ["/", "/css/a.css"]);
}

/// Like `batbut --dump`, and with `--local` if `local` is set.
fn reader(local: bool) -> Client {
    let sites = Vec::new();
    Client::for_reading("test", None, Reach { local, sites })
}

/// Returns what is printed, and what is said about it.
fn dump(url: Url, client: Client) -> (Outcome, String, String) {
    let (mut output, mut messages) = (Vec::new(), Vec::new());
    let options = Options {
        links: true,
        width: None,
    };
    let outcome = dump::dump(url, client, options, &mut output, &mut messages);
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (outcome, text(output), text(messages))
}

#[test]
fn pages_are_printed_without_a_window() {
    let html = b"<title>T</title><link rel=stylesheet href=a.css><h1>Hi</h1>\
        <p class=x>secret<p>See <a href=/b>this</a> <img src=i.png alt=picture>";
    let server = files(&[
        ("/", "text/html", html),
        ("/a.css", "text/css", b".x { display: none }"),
    ]);
    let (outcome, output, messages) = dump(server.url("/"), reader(true));
    assert_eq!(outcome, Outcome::Readable);
    let (here, there) = (server.url("/"), server.url("/b"));
    assert_eq!(
        output,
        format!("# Hi\n\nSee this[L1] picture\n\n[L1] {there}\n")
    );
    let expected = format!("batbut: {here}, status 200\nbatbut: left out 6 hidden characters\n");
    assert_eq!(messages, expected);
    // Neither the image nor the link.
    assert_eq!(server.paths(), ["/", "/a.css"]);
}

#[test]
fn programs_can_tell_what_went_wrong() {
    let server = files(&[
        (
            "/app",
            "text/html",
            b"<div id=root></div><script src=a.js></script>",
        ),
        ("/image", "image/webp", IMAGE),
        ("/program", "application/octet-stream", b"MZ"),
        ("/text", "text/plain", b"\n<b>\x1B[2J\n\n\n  | x\n"),
    ]);
    let open = |path| dump(server.url(path), reader(true));
    let (outcome, output, messages) = open("/app");
    assert_eq!((outcome, &*output), (Outcome::NeedsScript, ""));
    assert!(messages.contains("JavaScript"));
    // What the server has to say about it can be useful.
    let (outcome, output, messages) = open("/missing");
    assert_eq!((outcome, &*output), (Outcome::Failed, "gone\n"));
    assert!(messages.contains("status 404"));
    for path in ["/image", "/program"] {
        let (outcome, output, messages) = open(path);
        assert_eq!((outcome, &*output), (Outcome::Failed, ""));
        assert_eq!(messages.lines().count(), 1, "{messages}");
    }
    let (outcome, output, _) = open("/text");
    assert_eq!(outcome, Outcome::Readable);
    assert_eq!(output, "<b>[2J\n\n\n  | x\n");

    let requests = server.paths().len();
    let (outcome, output, messages) = dump(server.url("/text"), reader(false));
    assert_eq!((outcome, &*output), (Outcome::Failed, ""));
    assert!(messages.contains("--local"), "{messages}");
    assert_eq!(server.paths().len(), requests);
}

#[test]
fn pages_that_lead_to_another_one_are_followed() {
    let refresh = |to: &str| format!("<meta http-equiv=refresh content='0; url={to}'>moved");
    let server = files(&[
        ("/", "text/html", refresh("/b#c").as_bytes()),
        ("/b", "text/html", b"<p>here"),
        ("/x", "text/html", refresh("/y").as_bytes()),
        ("/y", "text/html", refresh("/x").as_bytes()),
        ("/file", "text/html", refresh("file:///").as_bytes()),
        ("/data", "text/html", refresh("data:text/html,x").as_bytes()),
        ("/stub", "text/html", refresh("/zip").as_bytes()),
        (
            "/download",
            "text/html",
            refresh("/zip").replace("'0;", "'3;").as_bytes(),
        ),
        (
            "/search",
            "text/html",
            format!("<noscript>{}</noscript>", refresh("/enable")).as_bytes(),
        ),
        (
            "/enable",
            "text/html",
            format!("<p>Turn on JavaScript. {}", "Go to settings. ".repeat(40)).as_bytes(),
        ),
        (
            "/plain",
            "text/html",
            format!("<noscript>{}</noscript>", refresh("/b")).as_bytes(),
        ),
        (
            "/empty",
            "text/html",
            refresh("/zip").replace("moved", "").as_bytes(),
        ),
        ("/zip", "application/zip", b"PK"),
    ]);
    let open = |path| dump(server.url(path), reader(true));
    let (outcome, output, messages) = open("/");
    assert_eq!((outcome, &*output), (Outcome::Readable, "here\n"));
    let there = server.url("/b");
    assert_eq!(messages, format!("batbut: {there}, status 200\n"));
    // Two that lead to each other.
    let before = server.paths().len();
    let (outcome, output, messages) = open("/x");
    assert_eq!((outcome, &*output), (Outcome::Failed, "moved\n"));
    assert!(messages.contains("keeps leading"), "{messages}");
    assert_eq!(server.paths().len() - before, 6);
    // They cannot lead to what a page cannot use.
    for path in ["/file", "/data"] {
        let (outcome, output, messages) = open(path);
        assert_eq!((outcome, &*output), (Outcome::Readable, "moved\n"));
        assert_eq!(
            messages,
            format!("batbut: {}, status 200\n", server.url(path))
        );
    }
    // What can be read stays if the next one cannot be.
    let (outcome, output, messages) = open("/download");
    assert_eq!((outcome, &*output), (Outcome::Readable, "moved\n"));
    assert!(messages.contains("application/zip"), "{messages}");
    // But that is not what was asked for if nobody has time to read it.
    let (outcome, output, messages) = open("/stub");
    assert_eq!((outcome, &*output), (Outcome::Failed, "moved\n"));
    assert!(messages.contains("cannot be opened"), "{messages}");
    let (outcome, output, messages) = open("/empty");
    assert_eq!((outcome, &*output), (Outcome::Failed, ""));
    assert!(messages.contains("/zip: "), "{messages}");
    // Some pages for browsers without scripts only say that they need one.
    let (outcome, output, messages) = open("/search");
    assert_eq!(outcome, Outcome::NeedsScript);
    assert!(output.starts_with("Turn on"), "{output}");
    assert!(messages.contains("JavaScript"), "{messages}");
    assert_eq!(open("/plain").0, Outcome::Readable);
    // A missing page is not the page that it leads to.
    let missing = Server::start(|path, _| match path {
        "/" => answer("200 OK", &["Content-Type: text/html"], b"home"),
        _ => {
            let page = b"<meta http-equiv=refresh content='5; url=/'>gone";
            answer("404 Not Found", &["Content-Type: text/html"], page)
        }
    });
    let (outcome, output, messages) = dump(missing.url("/a"), reader(true));
    assert_eq!((outcome, &*output), (Outcome::Failed, "gone\n"));
    assert!(messages.contains("status 404"), "{messages}");

    // Neither can they leave the sites that a person allows.
    let sites = vec!["127.0.0.1".into()];
    let address = server.url("/").port().unwrap();
    let elsewhere = refresh(&format!("http://a:b@localhost:{address}/b"));
    let other = files(&[("/", "text/html", elsewhere.as_bytes())]);
    let client = Client::for_reading("test", None, Reach { local: true, sites });
    let before = server.paths().len();
    let (outcome, output, messages) = dump(other.url("/"), client);
    assert_eq!((outcome, &*output), (Outcome::Failed, "moved\n"));
    assert!(messages.contains("--site"), "{messages}");
    assert!(!messages.contains("a:b@"), "{messages}");
    assert_eq!(server.paths().len(), before);
}

#[test]
fn what_is_missing_is_mentioned() {
    let server = files(&[
        ("/", "text/html", b"<link rel=stylesheet href=a.css>x"),
        ("/empty", "text/html", b"<title>x</title><img src=a.png>"),
        ("/none", "text/plain", b""),
    ]);
    let open = |path| dump(server.url(path), reader(true));
    let (outcome, output, messages) = open("/");
    assert_eq!((outcome, &*output), (Outcome::Readable, "x\n"));
    assert!(messages.contains("1 stylesheets are missing"), "{messages}");
    let (outcome, output, messages) = open("/empty");
    assert_eq!((outcome, &*output), (Outcome::Failed, ""));
    assert!(messages.contains("no text"), "{messages}");
    assert_eq!(open("/none").0, Outcome::Readable);
}

#[test]
fn files_packed_in_unknown_ways_are_not_shown() {
    let server = Server::start(|path, _| {
        let packing = format!("Content-Encoding: {}", &path[1..]);
        answer("200 OK", &["Content-Type: text/plain", &packing], b"x")
    });
    for (packing, is_known) in [
        ("br", false),
        ("ZSTD", false),
        ("utf-8", true),
        ("none", true),
    ] {
        let (outcome, output, messages) = dump(server.url(&format!("/{packing}")), reader(true));
        let expected = if is_known {
            Outcome::Readable
        } else {
            Outcome::Failed
        };
        assert_eq!(outcome, expected, "{packing}: {output}{messages}");
    }
}

#[test]
fn nobody_has_to_listen_to_the_end() {
    struct Broken(std::io::ErrorKind);
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let server = files(&[("/", "text/html", b"<p>x")]);
    for (kind, expected) in [
        (std::io::ErrorKind::BrokenPipe, Outcome::Readable),
        (std::io::ErrorKind::StorageFull, Outcome::Failed),
    ] {
        let options = Options::default();
        let (mut output, mut messages) = (Broken(kind), Broken(kind));
        let url = server.url("/");
        let outcome = dump::dump(url, reader(true), options, &mut output, &mut messages);
        assert_eq!(outcome, expected);
    }
}
