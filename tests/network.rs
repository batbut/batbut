//! Sends forms, and keeps cookies and files for a tab, with a server that runs inside the
//! test.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use batbut::cache::Cache;
use batbut::cookies::Cookies;
use batbut::net::{Ask, Client, Kind, Origin, Reach, Response, Submission, fingerprint};
use batbut::proxy::Proxies;
use url::Url;

/// A request as the server got it.
#[derive(Clone)]
struct Request {
    /// The first line without the version.
    line: String,
    /// In lowercase, and in alphabetical order.
    headers: Vec<(String, String)>,
    body: String,
    /// Which connection it came from.
    connection: usize,
}

impl Request {
    fn header(&self, wanted: &str) -> Option<&str> {
        let header = self.headers.iter().find(|(name, _)| name == wanted);
        header.map(|(_, value)| value.as_str())
    }
}

/// Answers requests and remembers them.
struct Server {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    /// `answer` returns everything from the status code on. Without an answer, the
    /// connection is closed. So it is after answers with `Connection: last`, which do not
    /// say that.
    fn start(answer: impl Fn(&Request) -> Option<String> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let answer = Arc::new(answer);
        thread::spawn(move || {
            for (connection, stream) in listener.incoming().flatten().enumerate() {
                let (log, answer) = (log.clone(), answer.clone());
                thread::spawn(move || respond(stream, connection, &log, &*answer));
            }
        });
        Self { port, requests }
    }

    /// The same server can be another site, if that has another name.
    fn at(&self, host: &str, path: &str) -> Url {
        Url::parse(&format!("http://{host}:{}{path}", self.port)).unwrap()
    }

    fn url(&self, path: &str) -> Url {
        self.at("127.0.0.1", path)
    }

    fn taken(&self) -> Vec<Request> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }

    fn lines(&self) -> Vec<String> {
        let requests = self.taken();
        requests.into_iter().map(|request| request.line).collect()
    }
}

fn respond(
    stream: TcpStream,
    connection: usize,
    log: &Mutex<Vec<Request>>,
    answer: &dyn Fn(&Request) -> Option<String>,
) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut stream = stream;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.strip_suffix(" HTTP/1.1\r\n")?.to_owned();
        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).ok()?;
            let Some((name, value)) = header.trim_end().split_once(": ") else {
                break;
            };
            headers.push((name.to_lowercase(), value.to_owned()));
        }
        headers.sort();
        let mut request = Request {
            line,
            headers,
            body: String::new(),
            connection,
        };
        let length = request.header("content-length").unwrap_or("0");
        let length = length.parse().ok()?;
        reader
            .by_ref()
            .take(length)
            .read_to_string(&mut request.body)
            .ok()?;
        log.lock().unwrap().push(request.clone());
        let answer = answer(&request)?;
        write!(stream, "HTTP/1.1 {answer}").ok()?;
        if answer.contains("Connection: last") {
            return None;
        }
    }
}

fn answer(status: &str, headers: &[&str], body: &str) -> Option<String> {
    let headers: String = headers
        .iter()
        .map(|header| format!("{header}\r\n"))
        .collect();
    let length = body.len();
    Some(format!(
        "{status}\r\n{headers}Content-Length: {length}\r\n\r\n{body}"
    ))
}

fn page(body: &str) -> Option<String> {
    answer("200 OK", &[], body)
}

fn redirect(status: u16, target: impl std::fmt::Display) -> Option<String> {
    answer(
        &format!("{status} There"),
        &[&format!("Location: {target}")],
        "",
    )
}

/// The folder of a tab, which is removed again at the end.
struct Tab(PathBuf);

impl Tab {
    fn new(name: &str) -> Self {
        let name = format!("batbut-test-{}-tab-{name}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    /// As each command does.
    fn client(&self) -> Client {
        self.client_for(reach(true))
    }

    fn client_for(&self, reach: Reach) -> Client {
        let cache = Cache::open(self.0.clone(), 1 << 20).unwrap();
        Client::for_tab("test", cache, reach)
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reach(local: bool) -> Reach {
    Reach {
        local,
        sites: Vec::new(),
    }
}

fn client() -> Client {
    Client::for_reading("test", None, reach(true))
}

fn form(body: &str) -> Ask {
    Ask::Post(Arc::new(Submission {
        content_type: "application/x-www-form-urlencoded".into(),
        body: body.into(),
    }))
}

fn origin(url: Url) -> Origin {
    Origin {
        url,
        is_local: true,
    }
}

fn open(client: &Client, url: &Url, ask: &Ask, page: Option<Url>) -> Result<Response, String> {
    let response = client.fetch_document(url, ask, page.map(origin).as_ref());
    response.map_err(|error| error.to_string())
}

fn get(client: &Client, url: &Url) -> Result<String, String> {
    let response = open(client, url, &Ask::Get, None)?;
    assert!(!response.is_answer);
    Ok(String::from_utf8(response.body).unwrap())
}

fn get_file(client: &Client, url: &Url, kind: Kind) -> Result<Vec<u8>, String> {
    let page = origin(url.clone());
    let response = client.fetch(url, kind, Some(&page), false);
    let response = response.map_err(|error| error.to_string())?;
    Ok(response.body)
}

#[test]
fn forms_say_where_they_are_from_and_nothing_else() {
    let server = Server::start(|request| page(&request.body));
    let from = server.at("localhost", "/form?private");
    for body in ["a=1&b=%20", ""] {
        let response = open(
            &client(),
            &server.url("/to"),
            &form(body),
            Some(from.clone()),
        );
        let response = response.unwrap();
        assert!(response.is_answer);
        assert_eq!(response.body, body.as_bytes());
        let [request] = &server.taken()[..] else {
            panic!("it was sent more than once");
        };
        assert_eq!(request.line, "POST /to");
        assert_eq!(request.body, body);
        let origin = format!("http://localhost:{}", server.port);
        assert_eq!(request.header("origin"), Some(&*origin));
        let content_type = "application/x-www-form-urlencoded";
        assert_eq!(request.header("content-type"), Some(content_type));
        let names: Vec<_> = request.headers.iter().map(|(name, _)| &**name).collect();
        let expected = [
            "accept",
            "accept-encoding",
            "content-length",
            "content-type",
            "host",
            "origin",
            "user-agent",
        ];
        assert_eq!(names, expected);
        assert!(!format!("{:?}", request.headers).contains("private"));
    }

    // A file has no address that others should see.
    let file = Url::parse("file:///home/me/form.html").unwrap();
    let page = Origin {
        url: file.clone(),
        is_local: true,
    };
    let response = client().fetch_document(&server.url("/"), &form("a"), Some(&page));
    assert!(response.is_ok());
    assert_eq!(server.taken()[0].header("origin"), Some("null"));
    for ask in [form("a"), Ask::Answer(0)] {
        let error = open(&client(), &file, &ask, None).unwrap_err();
        assert!(error.contains("forms"), "{error}");
    }
}

#[test]
fn redirects_only_repeat_forms_if_they_say_so() {
    let server = Server::start(|request| {
        let (_, path) = request.line.split_once(' ').unwrap();
        match path.strip_prefix("/to/") {
            Some(status) => redirect(status.parse().unwrap(), "/there"),
            None => page("there"),
        }
    });
    for status in [301, 302, 303, 307, 308] {
        let url = server.url(&format!("/to/{status}"));
        let response = open(&client(), &url, &form("a=1"), Some(server.url("/"))).unwrap();
        assert_eq!(response.url, server.url("/there"));
        let is_again = status > 303;
        assert_eq!(response.is_answer, is_again, "{status}");
        let requests = server.taken();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, "a=1");
        let last = &requests[1];
        if is_again {
            assert_eq!((&*last.line, &*last.body), ("POST /there", "a=1"));
        } else {
            assert_eq!((&*last.line, &*last.body), ("GET /there", ""));
            for name in ["origin", "content-type", "content-length"] {
                assert_eq!(last.header(name), None);
            }
        }
    }
}

#[test]
fn forms_are_not_passed_on_to_other_servers() {
    let other = Server::start(|_| page("other"));
    let port = other.port;
    let server = Server::start(move |request| {
        let (_, path) = request.line.split_once(' ').unwrap();
        let status = path[1..4].parse().unwrap();
        redirect(status, format!("http://{}:{port}/", &path[5..]))
    });
    for host in ["localhost", "127.0.0.1"] {
        for status in [307, 308] {
            let url = server.url(&format!("/{status}/{host}"));
            let error = open(&client(), &url, &form("secret"), None).unwrap_err();
            let start = format!("the server points to {host}: the form");
            assert!(error.starts_with(&start), "{error}");
            assert!(other.taken().is_empty());
        }
        // Without what was filled in, it can go on.
        let url = server.url(&format!("/303/{host}"));
        assert!(open(&client(), &url, &form("secret"), None).is_ok());
        assert_eq!(other.taken()[0].body, "");
    }
    // What a person allows counts for every step.
    let sites = vec!["127.0.0.1".into()];
    let client = Client::for_reading("test", None, Reach { local: true, sites });
    let url = server.url("/303/localhost");
    let error = open(&client, &url, &form("a"), None).unwrap_err();
    assert!(error.contains("--site"), "{error}");
    assert!(other.taken().is_empty());
}

#[test]
fn forms_are_never_sent_twice() {
    // Whoever gets it may have done what it asks for, even without an answer.
    let server = Server::start(|request| match &*request.line {
        "POST /order" => None,
        _ => answer("200 OK", &["Connection: last"], "form"),
    });
    for _ in 0..3 {
        let client = client();
        assert_eq!(get(&client, &server.url("/")).unwrap(), "form");
        assert!(open(&client, &server.url("/order"), &form("a=1"), None).is_err());
        assert_eq!(server.lines(), ["GET /", "POST /order"]);
    }
}

#[test]
fn forms_do_not_use_connections_that_may_be_closed() {
    let server = Server::start(|_| page("x"));
    let client = client();
    for _ in 0..2 {
        get(&client, &server.url("/")).unwrap();
    }
    open(&client, &server.url("/"), &form("a=1"), None).unwrap();
    let connections: Vec<_> = server.taken().iter().map(|one| one.connection).collect();
    assert_eq!(connections, [0, 0, 1]);
}

#[test]
fn addresses_that_are_too_long_are_not_sent() {
    let server = Server::start(|_| page("x"));
    let url = server.url(&format!("/?{}", "x".repeat(8100)));
    assert!(get(&client(), &url).is_ok());
    let url = server.url(&format!("/?{}", "x".repeat(9000)));
    assert_eq!(
        get(&client(), &url).unwrap_err(),
        "this address is too long"
    );
    assert_eq!(server.taken().len(), 1);
}

#[test]
fn a_server_cannot_give_a_tab_more_than_can_be_sent() {
    let server = Server::start(|_| {
        let tag = format!("ETag: {}", "x".repeat(20_000));
        let cookie = format!("Set-Cookie: a={}", "x".repeat(4000));
        let others = [cookie.replace("a=", "b="), cookie.replace("a=", "c=")];
        answer("200 OK", &[&tag, &cookie, &others[0], &others[1]], "x")
    });
    let tab = Tab::new("more");
    let client = tab.client().with_cookies(Arc::new(Cookies::default()));
    for _ in 0..2 {
        assert_eq!(get(&client, &server.url("/")).unwrap(), "x");
    }
    let requests = server.taken();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("if-none-match"), None);
    assert!(requests[1].header("cookie").is_some());
}

/// A server with files of all kinds that other caches would not keep.
fn all_kinds() -> Server {
    Server::start(|request| {
        let (_, path) = request.line.split_once(' ').unwrap();
        let no_store = "Cache-Control: no-store";
        match path {
            "/private" => answer("200 OK", &[no_store, "ETag: x"], "private"),
            "/missing" => answer("404 Not Found", &["Content-Type: text/html"], "missing"),
            "/old" => redirect(302, "/new"),
            "/fresh" => answer("200 OK", &["Cache-Control: max-age=60"], "fresh"),
            "/checked" => match request.header("if-none-match") {
                Some("y") => Some("304 Not Modified\r\n\r\n".into()),
                _ => answer("200 OK", &["ETag: y"], "checked"),
            },
            _ => page(path),
        }
    })
}

#[test]
fn a_tab_sees_the_same_page_again() {
    let server = all_kinds();
    let tab = Tab::new("again");
    let see = |client: &Client| {
        let mut seen = Vec::new();
        for path in ["/private", "/missing", "/old", "/fresh", "/checked", "/x"] {
            let url = server.url(path);
            let page = open(client, &url, &Ask::Get, None).unwrap();
            let body = String::from_utf8(page.body).unwrap();
            seen.push(format!(
                "{} {} {} {body}",
                page.url, page.status, page.is_local
            ));
            for kind in [Kind::Stylesheet, Kind::Image] {
                seen.push(format!("{:?}", get_file(client, &url, kind)));
            }
        }
        seen
    };
    let first = see(&tab.client());
    assert!(first.contains(&format!("{} 404 true missing", server.url("/missing"))));
    assert!(first.contains(&format!("{} 200 true /new", server.url("/new"))));
    assert!(!server.taken().is_empty());
    for _ in 0..2 {
        assert_eq!(see(&tab.client().resuming()), first);
        assert_eq!(server.lines(), [""; 0]);
    }
    // What is missing is loaded.
    let client = tab.client().resuming();
    assert_eq!(get(&client, &server.url("/more")).unwrap(), "/more");
    assert_eq!(server.lines(), ["GET /more"]);
    assert_eq!(get(&client, &server.url("/more")).unwrap(), "/more");
    assert_eq!(server.lines(), [""; 0]);
    // Each tab only has its own.
    let other = Tab::new("other");
    assert!(get(&other.client().resuming(), &server.url("/fresh")).is_ok());
    assert_eq!(server.lines(), ["GET /fresh"]);
}

#[test]
fn a_new_visit_follows_the_usual_rules() {
    let server = all_kinds();
    let tab = Tab::new("visit");
    for round in 0..2 {
        for path in ["/private", "/missing", "/old", "/fresh", "/checked"] {
            open(&tab.client(), &server.url(path), &Ask::Get, None).unwrap();
        }
        let requests = server.taken();
        let asked: Vec<_> = requests.iter().map(|request| &*request.line).collect();
        let mut expected = vec![
            "GET /private",
            "GET /missing",
            "GET /old",
            "GET /new",
            "GET /fresh",
            "GET /checked",
        ];
        if round > 0 {
            expected.remove(4);
        }
        assert_eq!(asked, expected);
        // As if the tab did not have it, because it should not.
        assert_eq!(requests[0].header("if-none-match"), None);
    }
}

#[test]
fn a_tab_does_not_lend_its_permissions() {
    let server = Server::start(|_| page("x"));
    let tab = Tab::new("permissions");
    let url = server.url("/");
    get(&tab.client(), &url).unwrap();
    open(&tab.client(), &url, &form("a"), None).unwrap();
    for ask in [Ask::Get, Ask::Answer(fingerprint(b"x"))] {
        let client = tab.client_for(reach(false)).resuming();
        assert!(open(&client, &url, &ask, None).is_err());
        let client = tab.client_for(Reach {
            local: true,
            sites: vec!["a.test".into()],
        });
        let error = open(&client.resuming(), &url, &ask, None).unwrap_err();
        assert!(error.contains("--site"), "{error}");
    }
}

#[test]
fn a_tab_keeps_the_answers_to_forms_apart() {
    let server = Server::start(|request| match &*request.line {
        "POST /moved" => redirect(303, "/done"),
        "POST /wrong" => answer("422 Wrong", &["Cache-Control: no-store"], "wrong"),
        line => page(&format!("{line} {}", request.body)),
    });
    let tab = Tab::new("answers");
    let url = server.url("/page");
    let gone = "the form was sent, but its answer is not here anymore. Sending it again can do \
                the same thing twice";
    let kept = |body: &str| Ask::Answer(fingerprint(body.as_bytes()));
    assert_eq!(get(&tab.client(), &url).unwrap(), "GET /page ");
    assert_eq!(
        open(&tab.client(), &url, &kept("GET /page "), None).unwrap_err(),
        gone
    );

    for form in [form("a=1"), form("a=2")] {
        open(&tab.client(), &url, &form, None).unwrap();
    }
    open(&tab.client(), &server.url("/wrong"), &form("a=1"), None).unwrap();
    server.taken();
    let client = tab.client().resuming();
    for body in ["POST /page a=1", "POST /page a=2"] {
        let answer = open(&client, &url, &kept(body), None).unwrap();
        assert_eq!((&*answer.body, answer.is_answer), (body.as_bytes(), true));
    }
    let answer = open(&client, &server.url("/wrong"), &kept("wrong"), None).unwrap();
    assert_eq!((answer.status, answer.is_answer), (422, true));
    assert_eq!(get(&client, &url).unwrap(), "GET /page ");
    assert!(server.taken().is_empty());

    // This one is a page with an address of its own.
    let moved = server.url("/moved");
    let response = open(&client, &moved, &form("a=1"), None).unwrap();
    assert!(!response.is_answer);
    assert_eq!(server.lines(), ["POST /moved", "GET /done"]);
    assert_eq!(get(&client, &response.url).unwrap(), "GET /done ");
    let answer = open(&client, &moved, &kept("GET /done "), None);
    assert_eq!(answer.unwrap_err(), gone);

    // Nobody else keeps them.
    let other = Tab::new("answers-other");
    let cache = || Cache::open(other.0.clone(), 1 << 20).ok();
    let client = Client::for_reading("test", cache(), reach(true));
    open(&client, &url, &form("a=1"), None).unwrap();
    assert_eq!(std::fs::read_dir(&other.0).unwrap().count(), 0);
    let answer = open(&client, &url, &kept("POST /page a=1"), None);
    assert_eq!(answer.unwrap_err(), gone);
}

#[test]
fn a_form_can_change_pages_that_were_kept() {
    let server = Server::start(|request| match &*request.line {
        "POST /add" => redirect(303, "/list"),
        _ => answer("200 OK", &["Cache-Control: max-age=60"], "list"),
    });
    let tab = Tab::new("change");
    for _ in 0..2 {
        get(&tab.client(), &server.url("/list")).unwrap();
    }
    assert_eq!(server.lines(), ["GET /list"]);
    open(&tab.client(), &server.url("/add"), &form("a"), None).unwrap();
    assert_eq!(server.lines(), ["POST /add", "GET /list"]);
    // And so can one that is sent to the page itself.
    open(&tab.client(), &server.url("/list"), &form("a"), None).unwrap();
    get(&tab.client().resuming(), &server.url("/list")).unwrap();
    assert_eq!(server.lines(), ["POST /list"]);
    get(&tab.client(), &server.url("/list")).unwrap();
    assert_eq!(server.lines(), ["GET /list"]);
}

#[test]
fn a_login_lasts_for_the_documents_of_a_tab() {
    let server = Server::start(|request| match &*request.line {
        "POST /login" => answer(
            "303 See Other",
            &[
                "Set-Cookie: id=7; HttpOnly",
                "Set-Cookie: b=2",
                "Location: /home",
            ],
            "",
        ),
        "GET /logout" => answer("200 OK", &["Set-Cookie: id=; Max-Age=0"], "bye"),
        _ => page(request.header("cookie").unwrap_or("nobody")),
    });
    let cookies = Arc::new(Cookies::default());
    let client = client().with_cookies(cookies.clone());
    assert_eq!(get(&client, &server.url("/")).unwrap(), "nobody");
    let from = server.url("/");
    let home = open(&client, &server.url("/login"), &form("me"), Some(from)).unwrap();
    assert_eq!(home.body, b"id=7; b=2");
    for kind in [Kind::Stylesheet, Kind::Image] {
        let file = get_file(&client, &server.url("/x"), kind).unwrap();
        assert_eq!(file, b"nobody");
    }
    assert_eq!(
        get(&client, &server.at("localhost", "/")).unwrap(),
        "nobody"
    );

    // The next command has them again.
    let cookies = Arc::new(Cookies::read(&cookies.write()));
    let client = self::client().with_cookies(cookies);
    assert_eq!(get(&client, &server.url("/")).unwrap(), "id=7; b=2");
    assert_eq!(get(&client, &server.url("/logout")).unwrap(), "bye");
    assert_eq!(get(&client, &server.url("/")).unwrap(), "b=2");
}

#[test]
fn files_cannot_set_cookies() {
    let server = Server::start(|_| answer("200 OK", &["Set-Cookie: a=1"], "x"));
    let cookies = Arc::new(Cookies::default());
    let client = client().with_cookies(cookies.clone());
    for kind in [Kind::Stylesheet, Kind::Image] {
        get_file(&client, &server.url("/"), kind).unwrap();
    }
    assert_eq!(cookies.write(), "");
    get(&client, &server.url("/")).unwrap();
    assert_ne!(cookies.write(), "");
}

#[test]
fn other_sites_cannot_use_a_login() {
    let server = Server::start(|request| match request.line.split_once("/to?") {
        Some((_, target)) => redirect(302, target),
        None => answer(
            "200 OK",
            &["Set-Cookie: strict=1; SameSite=Strict", "Set-Cookie: lax=1"],
            request.header("cookie").unwrap_or("nobody"),
        ),
    });
    let client = client().with_cookies(Arc::new(Cookies::default()));
    let url = server.url("/");
    get(&client, &url).unwrap();
    let seen = |url: &Url, ask: &Ask, from: Option<&str>| {
        let from = from.map(|host| server.at(host, "/"));
        String::from_utf8(open(&client, url, ask, from).unwrap().body).unwrap()
    };
    let both = "strict=1; lax=1";
    assert_eq!(seen(&url, &Ask::Get, None), both);
    assert_eq!(seen(&url, &Ask::Get, Some("127.0.0.1")), both);
    assert_eq!(seen(&url, &form("a"), Some("127.0.0.1")), both);
    assert_eq!(seen(&url, &Ask::Get, Some("localhost")), "lax=1");
    assert_eq!(seen(&url, &form("a"), Some("localhost")), "nobody");
    // Not on a detour either.
    let back = server.at("localhost", &format!("/to?{url}"));
    assert_eq!(seen(&back, &Ask::Get, None), "lax=1");
    let away = server.url(&format!("/to?{back}"));
    assert_eq!(seen(&away, &Ask::Get, Some("127.0.0.1")), "lax=1");
}

#[test]
fn pages_for_somebody_are_not_shown_to_others() {
    let server = Server::start(|request| {
        let headers = [
            "Cache-Control: max-age=60",
            "Vary: Cookie",
            "Set-Cookie: a=1",
        ];
        answer(
            "200 OK",
            &headers,
            request.header("cookie").unwrap_or("nobody"),
        )
    });
    // The same address can be another page after logging in.
    let tab = Tab::new("somebody");
    let cookies = Arc::new(Cookies::default());
    let client = || tab.client().with_cookies(cookies.clone());
    assert_eq!(get(&client(), &server.url("/")).unwrap(), "nobody");
    assert_eq!(
        get(&client().resuming(), &server.url("/")).unwrap(),
        "nobody"
    );
    assert_eq!(get(&client(), &server.url("/")).unwrap(), "a=1");

    let shared = Tab::new("shared");
    let cache = Cache::open(shared.0.clone(), 1 << 20).ok();
    let client = Client::for_reading("test", cache, reach(true)).with_cookies(cookies);
    get(&client, &server.url("/")).unwrap();
    assert_eq!(std::fs::read_dir(&shared.0).unwrap().count(), 0);
}

#[test]
fn everything_but_this_computer_goes_through_the_proxy() {
    // It gets whole addresses, and no name has to exist.
    let proxy = Server::start(|request| match &*request.line {
        "POST http://site.invalid/login" => answer(
            "303 See Other",
            &["Set-Cookie: id=7", "Location: /home"],
            "",
        ),
        "GET http://site.invalid/wrong" => answer("407 No", &["Set-Cookie: x=1"], "log in here"),
        line => page(&format!("{line} {:?}", request.header("cookie"))),
    });
    let address = format!("127.0.0.1:{}", proxy.port);
    let proxies = Proxies::choose(None, |name| {
        (name == "HTTPS_PROXY").then(|| format!("http://me:secret@{address}"))
    });
    let proxies = proxies.unwrap();
    let tab = Tab::new("proxy");
    let cookies = Arc::new(Cookies::default());
    let client = tab.client().with_cookies(cookies.clone());
    let client = client.with_proxies(&proxies).unwrap();
    let site = |path: &str| Url::parse(&format!("http://site.invalid{path}")).unwrap();
    let home = open(&client, &site("/login"), &form("me"), Some(site("/"))).unwrap();
    assert_eq!(home.body, b"GET http://site.invalid/home Some(\"id=7\")");
    assert!(!home.is_local);
    let error = get(&client, &site("/wrong")).unwrap_err();
    let expected = format!("the proxy http://{address} does not accept the name and password");
    assert_eq!(error, expected);
    assert_eq!(cookies.write().lines().count(), 1);
    let image = get_file(&client, &site("/image"), Kind::Image).unwrap();
    assert_eq!(image, b"GET http://site.invalid/image None");
    for request in proxy.taken() {
        let login = request.header("proxy-authorization");
        assert_eq!(login, Some("Basic bWU6c2VjcmV0"));
    }

    let window = Client::new("test", None).with_proxies(&proxies).unwrap();
    assert!(get(&window, &site("/")).is_ok());
    assert_eq!(proxy.lines(), ["GET http://site.invalid/"]);
    let server = Server::start(|request| page(&format!("{:?}", request.headers)));
    let here = get(&window, &server.url("/")).unwrap();
    assert!(!here.contains("proxy"), "{here}");
    assert!(proxy.taken().is_empty());
}
