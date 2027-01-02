//! Gets files from the web, the cache and the disk.
//!
//! This is where the rules are that keep a page from reaching things it should
//! not: local files, devices in the home network, and anything unencrypted from
//! a page that is encrypted.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use ureq::config::Config;
use ureq::http::{self, HeaderValue, Method, Request, Uri, header};
use ureq::tls::{Certificate, RootCerts, TlsConfig};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};
use ureq::{Agent, Body, ProxyProtocol, SendBody, Timeout};
use url::{Host, Url};

use crate::cache::{Cache, Entry, Headers};
use crate::cookies::{self, Cookies};
use crate::proxy::{Proxies, Server};

const MAX_REDIRECTS: u32 = 10;
/// What a tab remembers about a stylesheet if there was no answer.
const NO_ANSWER: u16 = 504;
/// For one line of a request, in bytes. Most servers refuse longer ones.
const MAX_LINE: usize = 8 << 10;
/// How long to remember where a server is.
const ADDRESS_LIFETIME: Duration = Duration::from_secs(60);
/// Ports of services that must not be confused by a web request.
/// See <https://fetch.spec.whatwg.org/#port-blocking>.
const BLOCKED_PORTS: [u16; 83] = [
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

/// For documents that are read by a program, which nobody can stop once it takes
/// too much. In bytes.
const MAX_READING_SIZE: u64 = 8 << 20;
const MAX_READING_TIME: Duration = Duration::from_secs(30);

/// What names end with that only mean something in a local network.
const LOCAL_NAMES: [&str; 8] = [
    ".corp",
    ".home",
    ".home.arpa",
    ".internal",
    ".lan",
    ".local",
    ".localdomain",
    ".localhost",
];

/// How files can be packed. Only gzip is asked for, and unpacked on the way.
const PACKINGS: [&str; 7] = ["br", "zstd", "deflate", "compress", "gzip", "dcb", "dcz"];

const NEEDS_LOCAL: &str = "this address is on this computer or its network, which needs --local";
const NOT_FOR_PAGES: &str = "pages from elsewhere cannot use this computer or its network";
const NEEDS_NO_PROXY: &str =
    "this server is on this computer or its network; to go there, put its name in NO_PROXY";

/// Why something could not be loaded, in words for the user.
#[derive(Debug)]
pub struct Error(String);

impl Error {
    pub(crate) fn unexpected() -> Self {
        Self("something went wrong".into())
    }

    /// Names the server that it is about, if that is not the one that was asked.
    fn about(self, url: &Url) -> Self {
        // Names of servers have no spaces, so they cannot say anything else.
        let host: String = url
            .host_str()
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect();
        Self(format!("the server points to {host}: {self}"))
    }

    pub(crate) fn too_slow() -> Self {
        Self("the server takes too long to answer".into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<ureq::Error> for Error {
    fn from(error: ureq::Error) -> Self {
        Self(match error {
            ureq::Error::HostNotFound => "the server was not found".into(),
            ureq::Error::BodyExceedsLimit(_) => "the file is too large".into(),
            ureq::Error::Timeout(_) => return Self::too_slow(),
            // What is known about a proxy.
            ureq::Error::Other(error) => match error.downcast::<Self>() {
                Ok(error) => return *error,
                Err(error) => error.to_string(),
            },
            error => error.to_string(),
        })
    }
}

impl From<http::Error> for Error {
    fn from(error: http::Error) -> Self {
        Self(error.to_string())
    }
}

fn refuse<T>(reason: &str) -> Result<T, Error> {
    Err(Error(reason.into()))
}

/// A form as it is sent.
#[derive(Clone, Debug, PartialEq)]
pub struct Submission {
    pub content_type: String,
    pub body: Vec<u8>,
}

/// What a file is for, which decides how to ask for it and how large it can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Document,
    Stylesheet,
    Image,
}

impl Kind {
    fn accept(self) -> &'static str {
        match self {
            Self::Document => "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5",
            Self::Stylesheet => "text/css,*/*;q=0.1",
            Self::Image => "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.1",
        }
    }

    fn max_size(self) -> u64 {
        match self {
            Self::Document => 32 << 20,
            Self::Stylesheet => 4 << 20,
            Self::Image => 32 << 20,
        }
    }

    /// Nothing is shown before all stylesheets are there, so a slow server must
    /// not hold up the page for long.
    fn max_time(self) -> Duration {
        Duration::from_secs(match self {
            Self::Document | Self::Image => 60,
            Self::Stylesheet => 10,
        })
    }
}

/// The page that other files are loaded for.
#[derive(Clone, Debug)]
pub struct Origin {
    pub url: Url,
    /// Whether it comes from a server on this computer or its network, and so can
    /// use others there.
    pub is_local: bool,
}

/// How to ask for a document.
#[derive(Clone, Debug, Default)]
pub enum Ask {
    #[default]
    Get,
    /// By sending a form. This is never repeated, because that could order something
    /// twice.
    Post(Arc<Submission>),
    /// What a form was answered with before, only from what the tab kept. The number is
    /// the [`fingerprint`] of that answer, because many can have the same address.
    Answer(u64),
}

#[derive(Debug)]
pub struct Response {
    /// Where it was found in the end.
    pub url: Url,
    /// What the server says about it. 200 if it is not from a server.
    pub status: u16,
    pub is_local: bool,
    /// Without parameters, in lowercase. Empty if the server does not say.
    pub content_type: String,
    pub charset: Option<String>,
    pub body: Vec<u8>,
    /// Whether this is what the server said to a form, without leading elsewhere. So
    /// the address alone is not enough to get it again; see [`Ask::Answer`].
    pub is_answer: bool,
    /// Whether a tab can show it again. Only matters for answers, because others can be
    /// asked for again.
    pub is_kept: bool,
}

/// What a [`Client`] can get. A person at a window can go anywhere, but programs
/// and AI can be talked into things by the pages they read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reach {
    /// Whether that includes files, servers on this computer, and its network.
    pub local: bool,
    /// The only servers that documents can be from, or none to allow all.
    pub sites: Vec<String>,
}

pub struct Client {
    user_agent: String,
    /// Only connects to addresses on the internet.
    public: Agent,
    /// Only connects to addresses of this computer and its network. Which of the
    /// two got an answer is what tells where it is from: names can change their
    /// addresses, and connections are used again.
    local: Agent,
    /// What to use instead of both for everything that is not nearby.
    proxied: Option<Proxied>,
    addresses: Addresses,
    /// Finds the address of this computer that it would use to reach another one.
    route: fn(IpAddr) -> Option<IpAddr>,
    cache: Option<Cache>,
    /// Whether the cache belongs to a tab.
    is_tab: bool,
    /// Whether to use what the tab has as it is.
    is_resuming: bool,
    /// Whether to ask for the document again even if the one that is there is fresh.
    is_reloading: bool,
    cookies: Option<Arc<Cookies>>,
    reach: Reach,
    /// On top of what [`Kind`] says.
    max_size: u64,
    max_time: Duration,
}

/// The agents that only connect to proxies.
struct Proxied {
    proxies: Proxies,
    /// For encrypted addresses.
    https: (Server, Agent),
    /// For others.
    http: (Server, Agent),
}

/// How to get to a server.
enum Way<'a> {
    /// On the internet or nearby: only the answer tells.
    Direct,
    /// It can only be nearby, where no proxy should look for it.
    Nearby,
    Proxy(&'a Server, &'a Agent),
}

/// One request on the way to what was asked for.
struct Step<'a> {
    url: &'a Url,
    kind: Kind,
    page: Option<&'a Origin>,
    /// What is sent, or none to only ask.
    form: Option<&'a Submission>,
    /// Whether anything of it was.
    has_started: Cell<bool>,
    /// What to use if the server says that it is still right.
    cached: Option<Entry>,
    /// Whether it can be nearby.
    trusted: bool,
    /// Whether nobody but this site and the person had a part in it.
    is_same_site: bool,
    is_redirected: bool,
    deadline: Instant,
}

/// What a server said, now or before.
struct Answer {
    status: u16,
    is_local: bool,
    headers: Headers,
    body: Vec<u8>,
}

impl Client {
    /// For a window.
    pub fn new(user_agent: &str, cache: Option<Cache>) -> Self {
        let addresses = Addresses::default();
        let agent = |is_local| {
            let resolver = CachingResolver {
                addresses: addresses.clone(),
                is_local,
                route,
                system: DefaultResolver::default(),
            };
            let config = config(user_agent, RootCerts::PlatformVerifier, None);
            Agent::with_parts(config, DefaultConnector::new(), resolver)
        };
        Self {
            user_agent: user_agent.into(),
            public: agent(false),
            local: agent(true),
            proxied: None,
            addresses,
            route,
            cache,
            is_tab: false,
            is_resuming: false,
            is_reloading: false,
            cookies: None,
            reach: Reach {
                local: true,
                sites: Vec::new(),
            },
            max_size: u64::MAX,
            max_time: Duration::MAX,
        }
    }

    /// For reading pages without a window.
    pub fn for_reading(user_agent: &str, cache: Option<Cache>, reach: Reach) -> Self {
        Self {
            reach,
            max_size: MAX_READING_SIZE,
            max_time: MAX_READING_TIME,
            ..Self::new(user_agent, cache)
        }
    }

    /// For a tab: keeps everything in `cache`, also what other caches must not,
    /// because the next command has to see the same page. It cannot be a cache that
    /// is also used for something else.
    pub fn for_tab(user_agent: &str, cache: Cache, reach: Reach) -> Self {
        Self {
            is_tab: true,
            ..Self::for_reading(user_agent, Some(cache.for_tab()), reach)
        }
    }

    /// Uses what the tab has without asking the server, where there is something.
    pub fn resuming(self) -> Self {
        Self {
            is_resuming: true,
            ..self
        }
    }

    /// Asks the server whether the document has changed, whatever the tab has.
    pub fn reloading(self) -> Self {
        Self {
            is_reloading: true,
            ..self
        }
    }

    /// Sends and keeps cookies, but only for documents.
    pub fn with_cookies(self, cookies: Arc<Cookies>) -> Self {
        Self {
            cookies: Some(cookies),
            ..self
        }
    }

    /// Goes through `proxies` to everything but what is nearby, and what they have as
    /// exceptions. If that does not work, nothing goes directly instead.
    ///
    /// The client should not have a cache that is also used without these proxies:
    /// what is in there, and is not asked for, tells websites that it is the same
    /// person.
    pub fn with_proxies(self, proxies: &Proxies) -> Result<Self, String> {
        if proxies.is_empty() {
            return Ok(self);
        }
        // The verifiers of Windows and macOS can ask others about a certificate, and do
        // not know about the proxy. So only their lists are used.
        let roots = rustls_native_certs::load_native_certs().certs;
        if roots.is_empty() {
            return Err("this computer has no certificates to check websites with".into());
        }
        let roots = roots
            .iter()
            .map(|root| Certificate::from_der(root).to_owned());
        let roots = RootCerts::from(roots.collect::<Vec<_>>());
        Ok(self.through(
            proxies,
            roots,
            DefaultConnector::new,
            DefaultResolver::default,
        ))
    }

    /// `connector` is what opens connections, and `system` what looks up names.
    fn through<C, R>(
        self,
        proxies: &Proxies,
        roots: RootCerts,
        connector: impl Fn() -> C,
        system: impl Fn() -> R,
    ) -> Self
    where
        C: Connector<(), Out = Box<dyn Transport>>,
        R: Resolver,
    {
        let names = |is_local| CachingResolver {
            addresses: self.addresses.clone(),
            is_local,
            route: self.route,
            system: system(),
        };
        let agent = |server: &Server| {
            let connector = ProxyConnector {
                server: server.clone(),
                inner: connector(),
            };
            let resolver = ProxyResolver {
                server: server.clone(),
                system: system(),
                names: names(false),
            };
            let config = config(&self.user_agent, roots.clone(), Some(server));
            let agent = Agent::with_parts(config, connector, resolver);
            (server.clone(), agent)
        };
        let proxied = proxies.servers().map(|(https, http)| Proxied {
            proxies: proxies.clone(),
            https: agent(https),
            http: agent(http),
        });
        // Certificates of servers nearby must not make the system ask others either.
        let config = config(&self.user_agent, roots.clone(), None);
        let local = Agent::with_parts(config, connector(), names(true));
        Self {
            proxied,
            local,
            ..self
        }
    }

    /// Loads `url` for a page, or as a page of its own if `page` is `None`.
    /// Anything that was kept is used without checking if `reuse` is set.
    pub fn fetch(
        &self,
        url: &Url,
        kind: Kind,
        page: Option<&Origin>,
        reuse: bool,
    ) -> Result<Response, Error> {
        self.fetch_any(url, kind, &Ask::Get, page, reuse)
    }

    /// Loads a document that `page` leads to, or that a person asked for.
    pub fn fetch_document(
        &self,
        url: &Url,
        ask: &Ask,
        page: Option<&Origin>,
    ) -> Result<Response, Error> {
        self.fetch_any(url, Kind::Document, ask, page, false)
    }

    fn fetch_any(
        &self,
        url: &Url,
        kind: Kind,
        ask: &Ask,
        page: Option<&Origin>,
        reuse: bool,
    ) -> Result<Response, Error> {
        let url = self.permitted(url.clone(), kind, page)?;
        match (url.scheme(), ask) {
            ("http" | "https", &Ask::Answer(fingerprint)) => {
                self.kept_answer(url, fingerprint, page)
            }
            ("http" | "https", _) => {
                let deadline = Instant::now() + kind.max_time().min(self.max_time);
                self.fetch_web(url, kind, ask, page, reuse, deadline)
            }
            (_, Ask::Post(_) | Ask::Answer(_)) => refuse("forms can only be sent to servers"),
            ("file", Ask::Get) => read_file(url, self.max_size(kind)),
            _ => decode_data_url(url),
        }
    }

    /// Finds what a form was answered with before.
    fn kept_answer(
        &self,
        url: Url,
        fingerprint: u64,
        page: Option<&Origin>,
    ) -> Result<Response, Error> {
        let gone = "the form was sent, but its answer is not here anymore. Sending it again can \
                    do the same thing twice";
        let gone = || Error(gone.into());
        let trusted = self.trusts(page);
        let cache = self.cache.as_ref().filter(|_| self.is_tab);
        let entry = cache.and_then(|cache| cache.get(&answer_key(&url, fingerprint)));
        let entry = entry.filter(|entry| trusted || !entry.is_local);
        let answer = entry.and_then(|entry| Answer::kept(entry).ok());
        answer
            .ok_or_else(gone)?
            .into_response(url, Kind::Document, true)
    }

    fn max_size(&self, kind: Kind) -> u64 {
        kind.max_size().min(self.max_size)
    }

    /// Whether something that `page` leads to can be nearby. The user can go anywhere,
    /// but a page can only point into the local network if that is where it comes from.
    fn trusts(&self, page: Option<&Origin>) -> bool {
        self.reach.local && page.is_none_or(|page| page.is_local)
    }

    /// Checks whether `url` is within reach, and whether `page` can load it. This
    /// has to come before looking up the server, because asking for its address
    /// already tells others something.
    fn permitted(&self, url: Url, kind: Kind, page: Option<&Origin>) -> Result<Url, Error> {
        let Reach { local, sites } = &self.reach;
        if url.scheme() == "file" && !local {
            return refuse("files on this computer can only be read with --local");
        }
        if matches!(url.host(), Some(Host::Domain(name)) if is_nearby(name)) && !local {
            return refuse(NEEDS_LOCAL);
        }
        let host = url.host_str().unwrap_or_default();
        if kind == Kind::Document && !sites.is_empty() && !sites.iter().any(|site| site == host) {
            return refuse("this is not on a server that --site allows");
        }
        // This can change the scheme, and so the proxy.
        let url = permitted(url, kind, page)?;
        let host = url.host_str().unwrap_or_default();
        // Only Tor knows these. Asking anybody else would just tell them about it.
        if host.trim_end_matches('.').ends_with(".onion")
            && !matches!(self.way(&url), Way::Proxy(server, _) if !server.proxy().resolve_target())
        {
            return refuse("names with .onion need a proxy for Tor: socks5h://127.0.0.1:9050");
        }
        Ok(url)
    }

    fn way(&self, url: &Url) -> Way<'_> {
        let proxied = self.proxied.as_ref();
        let Some(proxied) = proxied.filter(|proxied| !proxied.proxies.is_exception(url)) else {
            return Way::Direct;
        };
        let is_nearby = match url.host() {
            Some(Host::Domain(name)) => is_nearby(name),
            Some(Host::Ipv4(address)) => is_around(address.into(), self.route),
            Some(Host::Ipv6(address)) => is_around(address.into(), self.route),
            None => true,
        };
        if is_nearby {
            return Way::Nearby;
        }
        let (server, agent) = match url.scheme() {
            "https" => &proxied.https,
            _ => &proxied.http,
        };
        Way::Proxy(server, agent)
    }

    fn fetch_web(
        &self,
        mut url: Url,
        kind: Kind,
        ask: &Ask,
        page: Option<&Origin>,
        reuse: bool,
        deadline: Instant,
    ) -> Result<Response, Error> {
        let mut trusted = self.trusts(page);
        let started_secure = url.scheme() == "https";
        let mut is_redirected = false;
        let mut fragment = None;
        let mut is_same_site = page.is_none_or(|page| cookies::is_same_site(&page.url, &url));
        // What is sent, until a server says to go on without it.
        let mut form = match ask {
            Ask::Post(form) => Some(&**form),
            Ask::Get | Ask::Answer(_) => None,
        };
        // It may have changed the pages that follow.
        let was_sent = form.is_some();
        let reuse = (reuse || self.is_resuming) && !was_sent;
        // What is only for somebody who is logged in must not be found by others.
        let has_cookies = kind == Kind::Document && self.cookies.is_some();
        let cache = self.cache.as_ref();
        let cache = cache.filter(|_| self.is_tab || !has_cookies);

        // The answers that only lead elsewhere.
        let mut waiting: Vec<(String, Answer)> = Vec::new();

        for _ in 0..=MAX_REDIRECTS {
            let key = self.key(&url, kind, page);
            let cached = cache.filter(|_| form.is_none());
            let cached = cached.and_then(|cache| cache.get(&key));
            // What is out of reach must not be found in the cache either.
            let mut cached = cached.filter(|entry| trusted || !entry.is_local);
            let usable = cached.take_if(|entry| {
                let may_differ = has_cookies && entry.headers.depends_on_cookies();
                let is_wanted = !(self.is_reloading && kind == Kind::Document);
                let is_fresh = is_wanted && entry.is_for_later() && entry.is_fresh();
                reuse || (is_fresh && !was_sent && !may_differ)
            });
            let usable = usable.and_then(|entry| Answer::kept(entry).ok());
            // What a tab shows must not be lost if there is nothing to show instead.
            let waits = self.is_tab && kind == Kind::Document && form.is_none();
            let is_new = usable.is_none();
            let mut is_kept = true;
            let answer = match usable {
                Some(answer) => answer,
                None => {
                    let was_there = cached.is_some();
                    let answer = self.ask(Step {
                        url: &url,
                        kind,
                        page,
                        form,
                        has_started: Cell::new(false),
                        cached: cached.filter(Entry::is_for_later),
                        trusted,
                        is_same_site,
                        is_redirected,
                        deadline,
                    });
                    // Waiting for it again each time somebody types something would take
                    // long.
                    if answer.is_err()
                        && let Some(cache) = cache
                        && self.is_tab
                        && kind == Kind::Stylesheet
                        && !was_there
                    {
                        cache.put(&key, NO_ANSWER, false, &Headers::default(), b"");
                    }
                    let answer = answer?;
                    if let Some(cache) = cache.filter(|_| !waits) {
                        is_kept = self.keep(cache, &url, &key, kind, form.is_some(), &answer);
                    }
                    answer
                }
            };

            let Some(location) = answer.location() else {
                if let Some(cache) = cache.filter(|_| waits && answer.has_content()) {
                    for (key, answer) in &waiting {
                        self.keep(cache, &url, key, kind, false, answer);
                    }
                    if is_new {
                        self.keep(cache, &url, &key, kind, false, &answer);
                    }
                }
                let mut response = answer.into_response(url, kind, form.is_some())?;
                response.url.set_fragment(fragment.as_deref());
                response.is_kept = is_kept;
                return Ok(response);
            };
            let Ok(next) = url.join(location) else {
                return refuse("the server points to an address that makes no sense");
            };
            if !matches!(next.scheme(), "http" | "https") {
                return refuse("the server points to something that is not on the web");
            }
            trusted = answer.is_local;
            // Which part of the page it is about.
            fragment = next.fragment().map(str::to_owned).or(fragment);
            let permitted = self.permitted(next.clone(), kind, page);
            let next = permitted.map_err(|error| error.about(&next))?;
            if started_secure && next.scheme() != "https" {
                return refuse("the server points to an address without encryption");
            }
            if matches!(answer.status, 307 | 308) {
                // Who fills in a form only knows about the first server.
                if form.is_some() && !is_same_server(&url, &next) {
                    let reason = "the form would be sent to another server than it was made for";
                    return Err(Error(reason.into()).about(&next));
                }
            } else {
                form = None;
            }
            is_same_site &= cookies::is_same_site(&url, &next);
            is_redirected = true;
            url = next;
            if waits && is_new {
                waiting.push((key, answer));
            }
        }
        refuse("the server keeps pointing to other addresses")
    }

    /// Under which name the cache has something.
    fn key(&self, url: &Url, kind: Kind, page: Option<&Origin>) -> String {
        if self.is_tab {
            return format!("{kind:?} {url}");
        }
        let site = page.map_or(url, |page| &page.url);
        let site = site.host_str().unwrap_or_default();
        // What a person looked at must not show when something else reads.
        let reader = if self.reach.local { "" } else { "public " };
        format!("{reader}{kind:?} {site} {url}")
    }

    /// Returns whether the page that was asked for is in the cache now.
    fn keep(
        &self,
        cache: &Cache,
        url: &Url,
        key: &str,
        kind: Kind,
        was_sent: bool,
        answer: &Answer,
    ) -> bool {
        let Answer {
            status,
            is_local,
            headers,
            body,
        } = answer;
        if was_sent {
            cache.expire(key);
            // One that leads elsewhere is not what a person gets to see.
            if self.is_tab && answer.location().is_none() {
                let key = answer_key(url, fingerprint(body));
                return cache.put(&key, *status, *is_local, headers, body);
            }
        } else if self.is_tab || (*status == 200 && !(*is_local && kind == Kind::Document)) {
            // Pages of local servers are only kept for the tab. They can use the network
            // they are shown in, and the cache may have them from another one, such as a
            // café.
            return cache.put(key, *status, *is_local, headers, body);
        }
        false
    }

    /// Asks the server, or sends it the form.
    fn ask(&self, mut step: Step) -> Result<Answer, Error> {
        let (url, kind) = (step.url, step.kind);
        if url.as_str().len() + 32 > MAX_LINE {
            return refuse("this address is too long");
        }
        let cookies = self.cookies.as_ref().filter(|_| kind == Kind::Document);
        let cookie = cookies.and_then(|cookies| {
            let is_post = step.form.is_some();
            let cookie = cookies.header(url, step.is_same_site, is_post)?;
            HeaderValue::from_bytes(cookie.as_bytes()).ok()
        });
        let send = |agent, is_local| step.send(agent, is_local, cookie.as_ref());
        let (mut answer, is_local) = match self.way(url) {
            Way::Proxy(server, agent) => match send(agent, false) {
                Err(ureq::Error::HostNotFound) if self.addresses.has(url) => {
                    let is_here = step.trusted;
                    let reason = if is_here {
                        NEEDS_NO_PROXY
                    } else {
                        self.needed()
                    };
                    return Err(step.refused(reason));
                }
                // This is not from the website.
                Ok(answer) if answer.status() == 407 && server.forwards(url) => {
                    return Err(Error(server.refusal()));
                }
                answer => (answer?, false),
            },
            Way::Nearby if step.trusted => (send(&self.local, true)?, true),
            Way::Nearby => return Err(step.refused(self.needed())),
            Way::Direct => match send(&self.public, false) {
                // It has no address on the internet, or does not listen there.
                Err(error)
                    if step.trusted && is_out_of_reach(&error) && !step.may_be_sent(&error) =>
                {
                    match send(&self.local, true) {
                        Err(ureq::Error::HostNotFound) => return Err(error.into()),
                        answer => (answer?, true),
                    }
                }
                Err(ureq::Error::HostNotFound) if !step.trusted && self.addresses.has(url) => {
                    return Err(step.refused(self.needed()));
                }
                answer => (answer?, false),
            },
        };
        if let Some(cookies) = cookies {
            let lines = answer.headers().get_all(header::SET_COOKIE).iter();
            cookies.store(
                url,
                lines.filter_map(|line| str::from_utf8(line.as_bytes()).ok()),
            );
        }

        let status = answer.status().as_u16();
        let headers = Headers::new(|name| header_value(answer.headers().get_all(name), name));
        // A local server must not vouch for the page of a website.
        let cached = step.cached.take_if(|entry| entry.is_local == is_local);
        if status == 304
            && let Some(entry) = cached
        {
            let mut updated = Answer::kept(entry)?;
            updated.headers.update(headers);
            return Ok(updated);
        }
        let mut kept = Answer {
            status,
            is_local,
            headers,
            body: Vec::new(),
        };
        if kept.location().is_some() {
            return Ok(kept);
        }
        let packing = answer.headers().get(header::CONTENT_ENCODING);
        let packing = packing.and_then(|packing| packing.to_str().ok());
        if packing.is_some_and(|packing| {
            let packing = packing.to_ascii_lowercase();
            let mut steps = packing.split(',').map(str::trim);
            steps.any(|step| PACKINGS.contains(&step.trim_start_matches("x-")))
        }) {
            return refuse("the server packs the file in a way that batbut does not know");
        }
        kept.body = read_body(answer.body_mut(), self.max_size(kind))?;
        Ok(kept)
    }

    /// Why something nearby is out of reach.
    fn needed(&self) -> &'static str {
        match self.reach.local {
            true => NOT_FOR_PAGES,
            false => NEEDS_LOCAL,
        }
    }
}

impl Step<'_> {
    fn send(
        &self,
        agent: &Agent,
        is_local: bool,
        cookie: Option<&HeaderValue>,
    ) -> Result<http::Response<Body>, ureq::Error> {
        let mut request = Request::builder()
            .uri(self.url.as_str())
            .header(header::ACCEPT, self.kind.accept());
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let cached = self.cached.as_ref();
        if let Some(entry) = cached.filter(|entry| entry.is_local == is_local) {
            for (condition, validator) in [
                (header::IF_NONE_MATCH, "etag"),
                (header::IF_MODIFIED_SINCE, "last-modified"),
            ] {
                let validator = entry.headers.get(validator);
                // A tab also keeps those that are too long to be sent.
                if let Some(validator) = validator.filter(|one| one.len() + 32 <= MAX_LINE) {
                    request = request.header(condition, validator);
                }
            }
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        let Some(Submission { content_type, body }) = self.form else {
            let request = request.body(())?;
            let request = agent.configure_request(request);
            return agent.run(request.timeout_global(Some(left)).build());
        };

        // Without this, many servers refuse forms, because they cannot know which site
        // they come from.
        if let Some(page) = self.page {
            request = request.header(header::ORIGIN, page.url.origin().ascii_serialization());
        }
        let mut body = Outgoing {
            rest: body,
            has_started: &self.has_started,
        };
        let request = request
            .method(Method::POST)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, body.rest.len())
            .body(SendBody::from_reader(&mut body))?;
        let request = agent
            .configure_request(request)
            .timeout_global(Some(left))
            // A connection that was kept may be closed by now. Then nobody could tell
            // whether the form arrived.
            .max_idle_age(Duration::ZERO)
            .build();
        agent.run(request)
    }

    /// Whether the server may have got the form, so that it cannot be sent again.
    fn may_be_sent(&self, error: &ureq::Error) -> bool {
        // An empty one is complete without its body, and then these are only certain to
        // be from before there was a connection.
        let is_unsent = match error {
            ureq::Error::HostNotFound | ureq::Error::Timeout(Timeout::Connect) => true,
            ureq::Error::Io(error) => error.kind() == io::ErrorKind::ConnectionRefused,
            _ => false,
        };
        let is_empty = self.form.is_some_and(|form| form.body.is_empty());
        self.has_started.get() || (is_empty && !is_unsent)
    }

    fn refused(&self, reason: &str) -> Error {
        let error = Error(reason.into());
        match self.is_redirected {
            true => error.about(self.url),
            false => error,
        }
    }
}

/// What a form sends. It notices when somebody may have got a part of it.
struct Outgoing<'a> {
    rest: &'a [u8],
    has_started: &'a Cell<bool>,
}

impl Read for Outgoing<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.has_started.set(true);
        self.rest.read(buffer)
    }
}

impl Answer {
    fn kept(entry: Entry) -> io::Result<Self> {
        Ok(Self {
            status: entry.status,
            is_local: entry.is_local,
            headers: entry.headers.clone(),
            body: entry.read()?,
        })
    }

    /// Where to go on, if the server says so.
    fn location(&self) -> Option<&str> {
        let is_elsewhere = matches!(self.status, 301 | 302 | 303 | 307 | 308);
        self.headers.get("location").filter(|_| is_elsewhere)
    }

    /// Whether there is anything to show. Pages can explain what is wrong.
    fn has_content(&self) -> bool {
        self.status == 200 || !self.body.is_empty()
    }

    fn into_response(self, url: Url, kind: Kind, is_answer: bool) -> Result<Response, Error> {
        let Self {
            status,
            is_local,
            headers,
            body,
        } = self;
        // Pages can explain what is wrong, but nothing else can.
        if status != 200 && (kind != Kind::Document || body.is_empty()) {
            return Err(Error(format!("the server answers with status {status}")));
        }
        let content_type = headers.get("content-type").unwrap_or("");
        let (content_type, charset) = parse_content_type(content_type);
        Ok(Response {
            url,
            status,
            is_local,
            content_type,
            charset,
            body,
            is_answer,
            is_kept: true,
        })
    }
}

/// Under which name a tab has the answer to a form, apart from the page at the same
/// address and from other answers.
fn answer_key(url: &Url, fingerprint: u64) -> String {
    format!("Answer {fingerprint} {url}")
}

/// Tells documents from each other.
pub fn fingerprint(body: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

/// Whether two addresses lead to the same server, or at least to the one for
/// encrypted connections next to it.
fn is_same_server(from: &Url, to: &Url) -> bool {
    let is_upgrade = from.scheme() == "http" && to.scheme() == "https";
    let has_usual_ports = from.port().is_none() && to.port().is_none();
    from.host() == to.host()
        && (from.port_or_known_default() == to.port_or_known_default()
            || (is_upgrade && has_usual_ports))
}

/// Whether nothing answers at any address of a server.
fn is_out_of_reach(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::HostNotFound | ureq::Error::Timeout(Timeout::Connect) => true,
        ureq::Error::Io(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::AddrNotAvailable
        ),
        _ => false,
    }
}

/// The value of a header. Several lines with a list mean the same as one.
fn header_value<'a>(
    lines: impl IntoIterator<Item = &'a HeaderValue>,
    name: &str,
) -> Option<String> {
    let mut lines = lines.into_iter();
    if name == "location" {
        return Some(percent_encode(lines.next()?.as_bytes()));
    }
    if !matches!(name, "cache-control" | "vary") {
        return Some(lines.next()?.to_str().ok()?.to_owned());
    }
    let lines: Vec<_> = lines
        .map(|line| String::from_utf8_lossy(line.as_bytes()))
        .collect();
    (!lines.is_empty()).then(|| lines.join(", "))
}

/// What encrypts the connections. With a server that supports it, the keys are
/// agreed on in a way that is also safe from quantum computers.
fn crypto() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// For an agent that goes through `server`, if there is one.
fn config(user_agent: &str, roots: RootCerts, server: Option<&Server>) -> Config {
    let tls = TlsConfig::builder()
        .root_certs(roots)
        .unversioned_rustls_crypto_provider(Arc::new(crypto()))
        .build();
    let seconds = |seconds| Some(Duration::from_secs(seconds));
    // Tor first has to find a way through its network.
    let (to_connect, to_read) = if server.is_some() { (30, 30) } else { (10, 15) };
    Agent::config_builder()
        .tls_config(tls)
        .user_agent(user_agent)
        .http_status_as_error(false)
        // Every step has to be checked first.
        .max_redirects(0)
        .proxy(server.map(|server| server.proxy().clone()))
        .timeout_connect(seconds(to_connect))
        .timeout_per_read(seconds(to_read))
        // Each connection has two of each, and keeps them while it waits for
        // more work. The default is half a megabyte together.
        .input_buffer_size(32 << 10)
        .output_buffer_size(MAX_LINE)
        .max_response_header_size(32 << 10)
        .max_idle_connections(4)
        .max_idle_connections_per_host(2)
        .build()
}

/// Checks whether `page` can load `url`, and encrypts images and the pages that it
/// leads to where possible.
fn permitted(mut url: Url, kind: Kind, page: Option<&Origin>) -> Result<Url, Error> {
    match url.scheme() {
        "http" | "https" => {}
        // Windows sends a name and a proof of the password to other computers.
        "file" if page.is_some() && url.host().is_some() => {
            return refuse("pages cannot use files on other computers");
        }
        "file" if page.is_none_or(|page| page.url.scheme() == "file") => return Ok(url),
        "file" => return refuse("pages on the web cannot use files on this computer"),
        "data" if kind == Kind::Image => return Ok(url),
        scheme => return Err(Error(format!("addresses with {scheme}: do not work here"))),
    }
    let is_downgrade =
        page.is_some_and(|page| page.url.scheme() == "https") && url.scheme() == "http";
    if is_downgrade && (kind == Kind::Stylesheet || url.set_scheme("https").is_err()) {
        return refuse("encrypted pages cannot use files without encryption");
    }
    if url.port().is_some_and(|port| BLOCKED_PORTS.contains(&port)) {
        return refuse("this port is not for the web");
    }
    // Names and passwords in addresses are mostly used to deceive.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    Ok(url)
}

fn read_body(body: &mut Body, max_size: u64) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let mut reader = body.with_config().limit(max_size).reader();
    reader.read_to_end(&mut bytes).map_err(|error| {
        // Limits and timeouts come wrapped.
        match error.downcast::<ureq::Error>() {
            Ok(error) => Error::from(error),
            Err(error) => Error::from(error),
        }
    })?;
    Ok(bytes)
}

fn read_file(url: Url, max_size: u64) -> Result<Response, Error> {
    let Ok(path) = url.to_file_path() else {
        return refuse("this is not the address of a file");
    };
    // Opening a pipe or a device can already take forever.
    let metadata = fs::metadata(&path)?;
    if !metadata.is_file() {
        return refuse("this is not a file");
    }
    // Growing step by step would take up to three times the memory for a moment.
    let length = metadata.len().min(max_size);
    let mut body = Vec::with_capacity(length as usize + 1);
    let file = fs::File::open(&path)?;
    file.take(max_size + 1).read_to_end(&mut body)?;
    if body.len() as u64 > max_size {
        return refuse("the file is too large");
    }
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    let content_type = match extension.to_str().unwrap_or_default() {
        "html" | "htm" | "xhtml" => "text/html",
        "css" => "text/css",
        "txt" | "md" | "log" | "csv" | "json" | "xml" | "js" | "rs" => "text/plain",
        _ => "",
    };
    Ok(Response {
        url,
        status: 200,
        // The file may have been downloaded, so it cannot use the network more
        // than a page on the web.
        is_local: false,
        content_type: content_type.into(),
        charset: None,
        body,
        is_answer: false,
        is_kept: true,
    })
}

/// Reads an address that contains the file itself, such as
/// `data:image/png;base64,iVBO…`.
fn decode_data_url(url: Url) -> Result<Response, Error> {
    let Some((description, data)) = url.path().split_once(',') else {
        return refuse("this address has no data");
    };
    let bytes = percent_decode(data);
    let (description, body) = match description.strip_suffix(";base64") {
        Some(description) => (description, decode_base64(&bytes)),
        None => (description, bytes),
    };
    let (content_type, charset) = parse_content_type(description);
    Ok(Response {
        url,
        status: 200,
        is_local: false,
        content_type,
        charset,
        body,
        is_answer: false,
        is_kept: true,
    })
}

/// Makes a redirect usable that contains other characters than ASCII, in any
/// encoding.
fn percent_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii() {
            encoded.push(byte.into());
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(crate) fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let digit = |index: usize| Some(char::from(*bytes.get(index)?).to_digit(16)? as u8);
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (digit(i + 1), digit(i + 2))
        {
            decoded.push(high << 4 | low);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    decoded
}

/// Skips anything that is not part of the alphabet.
fn decode_base64(text: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0_u32, 0);
    for &byte in text {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
        }
    }
    decoded
}

/// Splits `text/html; charset=utf-8` into type and charset.
fn parse_content_type(value: &str) -> (String, Option<String>) {
    let mut parts = value.split(';');
    let content_type = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let charset = parts.find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        let value = value.trim().trim_matches(['"', '\'']);
        (name.trim().eq_ignore_ascii_case("charset")).then(|| value.to_owned())
    });
    (content_type, charset)
}

/// Where servers are, by host and port.
#[derive(Clone, Debug, Default)]
struct Addresses(Arc<Mutex<HashMap<String, (Instant, ResolvedSocketAddrs)>>>);

impl Addresses {
    fn get(&self, server: &str) -> Option<ResolvedSocketAddrs> {
        let known = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let (since, addresses) = known.get(server)?;
        (since.elapsed() < ADDRESS_LIFETIME).then(|| addresses.clone())
    }

    /// Whether the server of `url` was found, at whatever address.
    fn has(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        let port = url.port_or_known_default().unwrap_or_default();
        let addresses = self.get(&format!("{host}:{port}"));
        addresses.is_some_and(|addresses| !addresses.is_empty())
    }

    fn insert(&self, server: String, addresses: &ResolvedSocketAddrs) {
        let mut known = self.0.lock().unwrap_or_else(|error| error.into_inner());
        known.retain(|_, (since, _)| since.elapsed() < ADDRESS_LIFETIME);
        known.insert(server, (Instant::now(), addresses.clone()));
    }
}

#[derive(Debug)]
struct CachingResolver<R> {
    addresses: Addresses,
    /// Whether to only give addresses of this computer and its network, or only
    /// others.
    is_local: bool,
    /// Finds the address of this computer that it would use to reach another one.
    route: fn(IpAddr) -> Option<IpAddr>,
    system: R,
}

impl<R: Resolver> Resolver for CachingResolver<R> {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let default_port = if uri.scheme_str() == Some("http") {
            80
        } else {
            443
        };
        let port = uri.port_u16().unwrap_or(default_port);
        let host = uri.host().unwrap_or_default();
        let server = format!("{host}:{port}");
        let all = match self.addresses.get(&server) {
            Some(all) => all,
            None => {
                let all = self.system.resolve(uri, config, timeout)?;
                self.addresses.insert(server, &all);
                all
            }
        };
        let mut addresses = self.empty();
        for address in &all[..] {
            if is_around(address.ip(), self.route) == self.is_local {
                addresses.push(*address);
            }
        }
        // Computers nearby can also be on the internet, but no website can have
        // their names.
        let is_elsewhere = is_nearby(host) && !self.is_local && addresses.len() < all.len();
        if addresses.is_empty() || is_elsewhere {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}

/// Looks up names for an agent that goes through a proxy.
#[derive(Debug)]
struct ProxyResolver<R> {
    server: Server,
    /// For the proxy itself, which can be anywhere, also on this computer.
    system: R,
    /// For websites, if the proxy only takes addresses. Those nearby are left out.
    names: CachingResolver<R>,
}

impl<R: Resolver> Resolver for ProxyResolver<R> {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let proxy = self.server.proxy();
        if uri == proxy.uri() {
            return self.system.resolve(uri, config, timeout);
        }
        // Everything else would tell others where we go.
        if !proxy.resolve_target() {
            return Err(ureq::Error::ConnectionFailed);
        }
        let found = self.names.resolve(uri, config, timeout)?;
        let only_old = proxy.protocol() == ProxyProtocol::Socks4;
        // Only the first one is tried, and not every proxy can use IPv6.
        let mut addresses = self.empty();
        for is_old in [true, false] {
            let wanted = found.iter().filter(|one| one.is_ipv4() == is_old);
            for address in wanted.filter(|_| is_old || !only_old) {
                addresses.push(*address);
            }
        }
        if addresses.is_empty() {
            let reason = format!("this server has no address that {} can use", self.server);
            return Err(ureq::Error::Other(Box::new(Error(reason))));
        }
        Ok(addresses)
    }
}

/// Only connects to a proxy, and explains what goes wrong with it.
#[derive(Debug)]
struct ProxyConnector<C> {
    server: Server,
    inner: C,
}

impl<C: Connector<(), Out = Box<dyn Transport>>> Connector for ProxyConnector<C> {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        // A tunnel starts with a connection to the proxy alone, which has no proxy.
        // Nothing else can be without one, even if the library gets that wrong.
        let is_first_step = details.config.proxy().is_none();
        if is_first_step && details.uri != self.server.proxy().uri() {
            return Err(ureq::Error::ConnectionFailed);
        }
        let result = self.inner.connect(details, chained);
        result.map_err(|error| match error {
            // From the first step, or from looking up a name.
            ureq::Error::Other(_) => error,
            _ => match self.server.explain(&error, is_first_step) {
                Some(reason) => ureq::Error::Other(Box::new(Error(reason))),
                None => error,
            },
        })
    }
}

/// Whether an address belongs to this computer or its network. `route` finds the
/// address of this computer that it would use to reach another one.
fn is_around(address: IpAddr, route: fn(IpAddr) -> Option<IpAddr>) -> bool {
    !is_public(address) || route(address).is_some_and(|own| is_neighbor(address, own))
}

/// Whether a name only means something in a local network.
fn is_nearby(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    !host.contains('.') || LOCAL_NAMES.iter().any(|end| host.ends_with(end))
}

/// The address of this computer that others see if it connects to `address`. This
/// only asks the system, and sends nothing.
fn route(address: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = match address {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect((address, 443)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Whether an address that could be anywhere on the internet is `own`, the one of
/// this computer, or in the same network. Websites know who visits them, so they
/// could send us there.
fn is_neighbor(address: IpAddr, own: IpAddr) -> bool {
    match (address.to_canonical(), own.to_canonical()) {
        // A network at home or in an office has the first half in common.
        (IpAddr::V6(address), IpAddr::V6(own)) => address.segments()[..4] == own.segments()[..4],
        (address, own) => address == own,
    }
}

/// Whether an address is on the internet, and not on this computer, in its
/// network, or reserved.
fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

/// Looks like any other address, but leads to the services that Azure has for the
/// computer that asks.
const AZURE: Ipv4Addr = Ipv4Addr::new(168, 63, 129, 16);

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b)) // Shared by customers of a provider.
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)) // For benchmarks.
        || address == AZURE
        || a >= 224) // Groups of computers, and reserved.
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    let embedded = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match segments {
        // Ways to write IPv4 addresses.
        [0, 0, 0, 0, 0, 0xFFFF, high, low] => embedded(high, low),
        [0x64, 0xFF9B, 0, 0, 0, 0, high, low] => embedded(high, low),
        // Networks can choose between two places for this one, so the rest has to
        // be empty.
        [0x64, 0xFF9B, 1, 0, 0, 0, high, low] => embedded(high, low),
        [0x64, 0xFF9B, 1, high, middle @ 0..0x100, low, 0, 0] if low & 0xFF == 0 => {
            embedded(high, middle << 8 | low >> 8)
        }
        [0x2002, high, low, ..] => embedded(high, low),
        // Everything given out so far starts with 001 in binary.
        [first, second, ..] => first >> 13 == 1 && !(first == 0x2001 && second == 0xDB8),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::thread;

    use ureq::unversioned::transport::{Buffers, LazyBuffers};

    use super::*;
    use crate::cache::tests::Folder;

    /// An address on the internet where nothing answers.
    const NOBODY: &str = "9.9.9.9";
    /// An address on the internet that this computer has.
    const OWN: &str = "2a00:1:2:3::4";

    /// Leads all other addresses on the internet to one server in the test.
    #[derive(Clone, Debug)]
    struct Internet {
        names: Arc<Mutex<HashMap<String, Vec<IpAddr>>>>,
        server: SocketAddr,
        /// The names that were looked up, and the addresses of all connections.
        log: Log,
    }

    impl Internet {
        fn note(&self, what: impl fmt::Display) {
            self.log.lock().unwrap().push(what.to_string());
        }
    }

    impl Resolver for Internet {
        fn resolve(
            &self,
            uri: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            let host = uri.host().unwrap();
            self.note(host);
            let names = self.names.lock().unwrap();
            let addresses = names.get(host).cloned();
            let mut found = self.empty();
            let usual = if uri.scheme_str() == Some("http") {
                80
            } else {
                443
            };
            for address in addresses.unwrap_or_else(|| vec![host.parse().unwrap()]) {
                found.push(SocketAddr::new(address, uri.port_u16().unwrap_or(usual)));
            }
            Ok(found)
        }
    }

    impl Connector for Internet {
        type Out = Box<dyn Transport>;

        fn connect(
            &self,
            details: &ConnectionDetails,
            chained: Option<()>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            // The library connects to these, or asks for a connection without a proxy.
            if details.config.proxy().is_some() {
                return DefaultConnector::new().connect(details, chained);
            }
            let mut addrs = self.empty();
            let nobody: IpAddr = NOBODY.parse().unwrap();
            details.addrs.iter().for_each(|one| self.note(one));
            for &address in details.addrs.iter().filter(|one| one.ip() != nobody) {
                addrs.push(if is_public(address.ip()) {
                    self.server
                } else {
                    address
                });
            }
            if addrs.is_empty() {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused).into());
            }
            let details = ConnectionDetails {
                uri: details.uri,
                addrs,
                config: details.config,
                request_level: details.request_level,
                resolver: details.resolver,
                now: details.now,
                timeout: details.timeout,
                current_time: details.current_time.clone(),
                run_connector: details.run_connector.clone(),
                register_shutdown: details.register_shutdown.clone(),
            };
            DefaultConnector::new().connect(&details, chained)
        }
    }

    type Log = Arc<Mutex<Vec<String>>>;

    /// Starts a server that keeps connections open and remembers the paths that
    /// were asked for. `answer` gets the path and the whole request.
    fn serve(answer: fn(&str, &str) -> String) -> (SocketAddr, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let log = Log::default();
        let paths = log.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let paths = paths.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    while reader.read_line(&mut request).unwrap_or(0) > 0 {
                        if request.ends_with("\r\n\r\n") {
                            let path = request.split(' ').nth(1).unwrap();
                            paths.lock().unwrap().push(path.to_owned());
                            let answer = answer(path, &request);
                            stream.write_all(answer.as_bytes()).unwrap();
                            request.clear();
                        }
                    }
                });
            }
        });
        (address, log)
    }

    fn answer(headers: &str, body: &str) -> String {
        let length = body.len();
        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n{headers}\r\n{body}")
    }

    fn redirect(target: &str) -> String {
        format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n")
    }

    /// A website, a server in the local network, and somebody who uses both.
    struct World {
        internet: Internet,
        local: SocketAddr,
        local_paths: Log,
        addresses: Addresses,
        client: Client,
    }

    impl World {
        fn new(cache: Option<Cache>) -> Self {
            let (server, _) = serve(|path, _| match path.split_once('?') {
                Some(("/to", target)) => redirect(target),
                Some(("/slow", _)) => {
                    thread::sleep(Duration::from_millis(200));
                    redirect("/slow?")
                }
                _ => answer("ETag: *\r\n", "web"),
            });
            let (local, local_paths) = serve(|path, request| match path.split_once('?') {
                Some(("/to", target)) => redirect(target),
                // Servers say that nothing changed if the question allows it,
                // and broken ones always do.
                _ if path == "/unchanged"
                    || request.to_ascii_lowercase().contains("if-none-match: *") =>
                {
                    "HTTP/1.1 304 Not Modified\r\n\r\n".into()
                }
                _ => answer("Cache-Control: max-age=60\r\nETag: x\r\n", "local"),
            });
            let names = Arc::default();
            let internet = Internet {
                names,
                server,
                log: Log::default(),
            };
            let addresses = Addresses::default();
            Self {
                client: client(&internet, &addresses, cache),
                internet,
                local,
                local_paths,
                addresses,
            }
        }

        /// Changes where `name` leads, and lets the old addresses expire.
        fn name(&self, name: &str, addresses: &[&str]) {
            let addresses = addresses.iter().map(|one| one.parse().unwrap()).collect();
            let mut names = self.internet.names.lock().unwrap();
            names.insert(name.to_owned(), addresses);
            self.addresses.0.lock().unwrap().clear();
        }

        /// With the port of the local server, which is the same for a website.
        fn url(&self, host: &str, path: &str) -> Url {
            url(&format!("http://{host}:{}{path}", self.local.port()))
        }

        fn open(&self, host: &str, path: &str) -> Result<Response, Error> {
            let url = self.url(host, path);
            self.client.fetch(&url, Kind::Document, None, false)
        }

        /// Loads an image for `page`.
        fn image(&self, page: &Response, host: &str, path: &str) -> Result<Response, Error> {
            let page = Origin {
                url: page.url.clone(),
                is_local: page.is_local,
            };
            let url = self.url(host, path);
            self.client.fetch(&url, Kind::Image, Some(&page), false)
        }
    }

    fn client(internet: &Internet, addresses: &Addresses, cache: Option<Cache>) -> Client {
        let agent = |is_local| {
            let resolver = CachingResolver {
                addresses: addresses.clone(),
                is_local,
                // As if this computer were on the internet too.
                route: |_| Some(OWN.parse().unwrap()),
                system: internet.clone(),
            };
            let config = config("test", RootCerts::PlatformVerifier, None);
            Agent::with_parts(config, internet.clone(), resolver)
        };
        Client {
            public: agent(false),
            local: agent(true),
            addresses: addresses.clone(),
            route: |_| Some(OWN.parse().unwrap()),
            ..Client::new("test", cache)
        }
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn page(text: &str) -> Origin {
        Origin {
            url: url(text),
            is_local: false,
        }
    }

    #[test]
    fn keys_are_first_offered_in_a_quantum_safe_way() {
        let first = crypto().kx_groups[0].name();
        assert_eq!(first, rustls::NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn pages_cannot_reach_what_they_should_not() {
        let result = |target: &str, kind, from: &str| {
            permitted(url(target), kind, Some(&page(from)))
                .map(String::from)
                .ok()
        };
        let secure = "https://a.test/";
        assert_eq!(result("file:///etc/passwd", Kind::Image, secure), None);
        assert_eq!(result("ftp://a.test/", Kind::Image, secure), None);
        assert_eq!(
            result("http://a.test/x.css", Kind::Stylesheet, secure),
            None
        );
        assert_eq!(result("data:text/css,x", Kind::Stylesheet, secure), None);
        assert_eq!(result("https://a.test:25/", Kind::Image, secure), None);
        let upgraded = result("http://b.test/x.png", Kind::Image, secure);
        assert_eq!(upgraded.as_deref(), Some("https://b.test/x.png"));
        let plain = result("http://b.test/x.css", Kind::Stylesheet, "http://a.test/");
        assert_eq!(plain.as_deref(), Some("http://b.test/x.css"));
        let file = result("file:///x.css", Kind::Stylesheet, "file:///a.html");
        assert_eq!(file.as_deref(), Some("file:///x.css"));
        let share = "file://server/share/x.png";
        assert_eq!(result(share, Kind::Image, "file:///a.html"), None);
    }

    #[test]
    fn websites_with_a_private_address_are_still_websites() {
        for addresses in [["1.1.1.1", "127.0.0.1"], ["127.0.0.1", "1.1.1.1"]] {
            let world = World::new(None);
            world.name("site.test", &addresses);
            world.name("router.test", &["127.0.0.1"]);
            let page = world.open("site.test", "/").unwrap();
            assert_eq!(page.body, b"web");
            assert!(!page.is_local);
            assert!(world.image(&page, "router.test", "/").is_err());
            assert!(world.image(&page, "127.0.0.1", "/").is_err());
            let image = world.image(&page, "site.test", "/").unwrap();
            assert_eq!(image.body, b"web");
            for target in ["router.test", "127.0.0.1"] {
                let path = format!("/to?{}", world.url(target, "/"));
                assert!(world.open("site.test", &path).is_err());
                assert!(world.image(&page, "site.test", &path).is_err());
            }
            assert!(world.local_paths.lock().unwrap().is_empty());

            // Not even with the help of a local page.
            let page = world.open("router.test", "/").unwrap();
            assert!(page.is_local);
            let path = format!("/to?{}", world.url("127.0.0.1", "/secret"));
            assert!(world.image(&page, "router.test", &path).is_ok());
            let path = format!("/to?{}", world.url("site.test", &path));
            assert!(world.image(&page, "router.test", &path).is_err());
        }
    }

    #[test]
    fn websites_cannot_move_into_the_local_network() {
        let world = World::new(None);
        world.name("site.test", &["1.1.1.1"]);
        let page = world.open("site.test", "/").unwrap();
        world.name("site.test", &["127.0.0.1"]);
        assert!(world.image(&page, "site.test", "/").is_err());
        assert!(world.local_paths.lock().unwrap().is_empty());

        // The connection to the website is still open, but what comes from there
        // must not count as local.
        let page = world.open("site.test", "/").unwrap();
        assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
        world.name("site.test", &["1.1.1.1"]);
        let page = world.open("site.test", "/").unwrap();
        assert_eq!((&*page.body, page.is_local), (&b"web"[..], false));
    }

    #[test]
    fn websites_cannot_use_the_cache_to_look_local() {
        let folder = Folder::new("look-local");
        let world = World::new(Cache::open(folder.0.clone(), 1 << 20).ok());
        world.name("site.test", &["1.1.1.1"]);
        world.open("site.test", "/").unwrap();
        world.open("site.test", "/unchanged").unwrap();
        // Now a local server is asked whether the page of the website changed.
        world.name("site.test", &["127.0.0.1"]);
        let page = world.open("site.test", "/").unwrap();
        assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
        assert!(world.open("site.test", "/unchanged").is_err());
    }

    #[test]
    fn websites_cannot_see_what_the_cache_has_from_local_servers() {
        let folder = Folder::new("see-local");
        let world = World::new(Cache::open(folder.0.clone(), 1 << 20).ok());
        world.name("site.test", &["127.0.0.1"]);
        let page = world.open("site.test", "/").unwrap();
        let image = world.image(&page, "site.test", "/image").unwrap();
        assert_eq!(image.body, b"local");
        world.name("site.test", &["1.1.1.1"]);
        let page = world.open("site.test", "/").unwrap();
        let image = world.image(&page, "site.test", "/image").unwrap();
        assert_eq!(image.body, b"web");

        // A website cannot send the user to a local page either.
        world.name("router.test", &["127.0.0.1"]);
        world.open("router.test", "/").unwrap();
        let path = format!("/to?{}", world.url("router.test", "/"));
        assert!(world.open("site.test", &path).is_err());
    }

    #[test]
    fn pages_in_the_local_network_keep_working() {
        let folder = Folder::new("keep-working");
        let cache = || Cache::open(folder.0.clone(), 1 << 20).ok();
        let mut world = World::new(cache());
        world.name("wiki.corp.test", &["127.0.0.1"]);
        world.name("images.corp.test", &["127.0.0.1"]);
        for start in 0..2 {
            let page = world.open("wiki.corp.test", "/").unwrap();
            assert!(page.is_local, "{start}");
            let path = format!("/{start}");
            assert!(world.image(&page, "images.corp.test", &path).is_ok());
            assert!(world.image(&page, "127.0.0.1", &path).is_ok());
            // After a start, only the cache is left.
            world.addresses = Addresses::default();
            world.client = client(&world.internet, &world.addresses, cache());
        }
        // The page itself is asked for again, because the cache cannot know
        // whether this is still the same network.
        let paths = world.local_paths.lock().unwrap();
        assert_eq!(paths.iter().filter(|path| *path == "/").count(), 2);
    }

    #[test]
    fn computers_nearby_may_also_be_on_the_internet() {
        let world = World::new(None);
        for name in ["nas", "nas.local", "nas.lan", "nas.home.arpa"] {
            // The server may only listen on the private address.
            world.name(name, &["1.1.1.1", "127.0.0.1"]);
            let page = world.open(name, "/").unwrap();
            assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
            world.name("site.test", &["1.1.1.1"]);
            let page = world.open("site.test", "/").unwrap();
            assert!(world.image(&page, name, "/").is_err());
        }
    }

    #[test]
    fn local_servers_may_not_listen_on_all_their_addresses() {
        let world = World::new(None);
        world.name("nas.example.test", &[NOBODY, "127.0.0.1"]);
        let page = world.open("nas.example.test", "/").unwrap();
        assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
        assert!(world.image(&page, "nas.example.test", "/").is_ok());

        // This is not a way in for websites.
        world.local_paths.lock().unwrap().clear();
        world.name("site.test", &["1.1.1.1"]);
        let page = world.open("site.test", "/").unwrap();
        assert!(world.image(&page, "nas.example.test", "/").is_err());
        let path = format!("/to?{}", world.url("nas.example.test", "/"));
        assert!(world.open("site.test", &path).is_err());
        assert!(world.local_paths.lock().unwrap().is_empty());

        world.name("gone.test", &[NOBODY]);
        let error = world.open("gone.test", "/").unwrap_err().to_string();
        assert!(error.contains("refused"), "{error}");
    }

    /// A connection that breaks once something was sent, as if the network were gone.
    #[derive(Debug)]
    struct Breaking(LazyBuffers);

    #[derive(Debug)]
    struct BreakingNetwork;

    impl Transport for Breaking {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.0
        }

        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), ureq::Error> {
            Ok(())
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, ureq::Error> {
            Err(io::Error::from(io::ErrorKind::HostUnreachable).into())
        }

        fn is_open(&mut self) -> bool {
            false
        }
    }

    impl Connector for BreakingNetwork {
        type Out = Breaking;

        fn connect(
            &self,
            _: &ConnectionDetails,
            _: Option<()>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            Ok(Some(Breaking(LazyBuffers::new(MAX_LINE, MAX_LINE))))
        }
    }

    #[test]
    fn forms_are_not_sent_again_to_another_address() {
        let form = |body: &str| {
            Ask::Post(Arc::new(Submission {
                content_type: "text/plain".into(),
                body: body.into(),
            }))
        };
        let mut world = World::new(None);
        world.name("nas.example.test", &[NOBODY, "127.0.0.1"]);
        let url = world.url("nas.example.test", "/");
        // It was not sent if nobody listens.
        for ask in [Ask::Get, form("")] {
            let page = world.client.fetch_document(&url, &ask, None).unwrap();
            assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
        }
        let config = config("test", RootCerts::PlatformVerifier, None);
        world.client.public = Agent::with_parts(config, BreakingNetwork, world.internet.clone());
        assert!(world.client.fetch_document(&url, &Ask::Get, None).is_ok());
        world.local_paths.lock().unwrap().clear();
        for body in ["a=1", ""] {
            let result = world.client.fetch_document(&url, &form(body), None);
            assert!(result.is_err());
            assert!(world.local_paths.lock().unwrap().is_empty(), "{body}");
        }
    }

    #[test]
    fn forms_only_go_on_to_the_same_server() {
        let is_same = |from: &str, to: &str| is_same_server(&url(from), &url(to));
        assert!(is_same("https://a.test/", "https://a.test/b"));
        assert!(is_same("https://a.test/", "https://a.test:443/"));
        assert!(is_same("http://a.test/", "https://a.test/"));
        assert!(!is_same("https://a.test/", "https://b.test/"));
        assert!(!is_same("https://a.test/", "https://b.a.test/"));
        assert!(!is_same("https://a.test/", "https://a.test:8443/"));
        assert!(!is_same("https://a.test/", "http://a.test/"));
        assert!(!is_same("http://a.test:81/", "https://a.test/"));
        assert!(!is_same("http://a.test/", "https://a.test:8443/"));
    }

    #[test]
    fn programs_stay_out_of_the_local_network() {
        let mut world = World::new(None);
        world.client.reach.local = false;
        world.name("router.test", &["127.0.0.1"]);
        world.name("localhost", &["127.0.0.1"]);
        world.name("[::1]", &["::1"]);
        world.name("nas", &["1.1.1.1", "127.0.0.1"]);
        world.name("site.test", &["127.0.0.1", "1.1.1.1"]);
        for host in ["router.test", "localhost", "nas", "127.0.0.1", "[::1]"] {
            let error = world.open(host, "/").unwrap_err().to_string();
            assert!(error.contains("--local"), "{host}: {error}");
            let path = format!("/to?{}", world.url(host, "/"));
            let error = world.open("site.test", &path).unwrap_err().to_string();
            let about = format!("the server points to {host}: ");
            assert!(error.starts_with(&about), "{host}: {error}");
            assert!(error.contains("--local"), "{host}: {error}");
        }
        let file = url("file:///etc/hostname");
        let error = world.client.fetch(&file, Kind::Document, None, false);
        assert!(error.unwrap_err().to_string().contains("--local"));
        assert!(world.local_paths.lock().unwrap().is_empty());

        // These are on the internet, but also here.
        world.name("own.test", &[OWN]);
        world.name("neighbor.test", &["2a00:1:2:3:5::6"]);
        world.name("nas.local", &["1.1.1.1"]);
        world.name("nas.lan.", &["1.1.1.1"]);
        world.name("server", &["1.1.1.1"]);
        for host in [
            "own.test",
            "neighbor.test",
            "nas.local",
            "nas.lan.",
            "server",
        ] {
            let error = world.open(host, "/").unwrap_err().to_string();
            assert!(error.contains("--local"), "{host}: {error}");
        }

        let page = world.open("site.test", "/").unwrap();
        assert_eq!((&*page.body, page.is_local), (&b"web"[..], false));
        // It is not enough to listen on an address that looks like the internet.
        world.name("gone.test", &[NOBODY]);
        let error = world.open("gone.test", "/").unwrap_err().to_string();
        assert!(!error.contains("--local"), "{error}");
    }

    #[test]
    fn the_own_address_is_known() {
        for own in ["127.0.0.1", "::1"] {
            let own: IpAddr = own.parse().unwrap();
            // Some computers have no IPv6.
            assert!(route(own).is_none_or(|source| source == own));
        }
        let is_neighbor = |a: &str, b: &str| is_neighbor(a.parse().unwrap(), b.parse().unwrap());
        assert!(is_neighbor("8.8.8.8", "::ffff:8.8.8.8"));
        assert!(is_neighbor("2a00:1:2:3::4", "2a00:1:2:3:5:6:7:8"));
        assert!(!is_neighbor("2a00:1:2:3::4", "2a00:1:2:4::4"));
        assert!(!is_neighbor("::ffff:8.8.8.8", "::ffff:8.8.4.4"));
        assert!(!is_neighbor("8.8.8.8", "192.168.1.2"));
    }

    #[test]
    fn documents_only_come_from_sites_that_are_allowed() {
        let mut world = World::new(None);
        world.client.reach.sites = vec!["site.test".into()];
        for name in ["site.test", "other.test", "a.site.test", "site.test."] {
            world.name(name, &["1.1.1.1"]);
        }
        let page = world.open("site.test", "/").unwrap();
        for host in ["other.test", "a.site.test", "site.test."] {
            // Not even its address is asked for.
            let error = world.open(host, "/").unwrap_err().to_string();
            assert!(error.contains("--site"), "{host}: {error}");
            assert!(!world.addresses.has(&world.url(host, "/")));
            let path = format!("/to?{}", world.url(host, "/"));
            assert!(world.open("site.test", &path).is_err());
            // Stylesheets often come from somewhere else.
            assert!(world.image(&page, host, "/").is_ok());
        }
        let file = url("file:///etc/hostname");
        let error = world.client.fetch(&file, Kind::Document, None, false);
        assert!(error.unwrap_err().to_string().contains("--site"));
    }

    #[test]
    fn programs_cannot_see_what_a_person_looked_at() {
        let folder = Folder::new("looked-at");
        let mut world = World::new(Cache::open(folder.0.clone(), 1 << 20).ok());
        world.name("site.test", &["1.1.1.1"]);
        let count = || fs::read_dir(&folder.0).unwrap().count();
        let empty = count();
        for (is_person, files) in [(true, 1), (true, 1), (false, 2), (false, 2)] {
            world.client.reach.local = is_person;
            world.open("site.test", "/").unwrap();
            assert_eq!(count(), empty + files);
        }
    }

    #[test]
    fn redirects_share_one_time_limit() {
        let world = World::new(None);
        world.name("site.test", &["1.1.1.1"]);
        let url = world.url("site.test", "/slow?");
        let deadline = Instant::now() + Duration::from_millis(500);
        let result =
            world
                .client
                .fetch_web(url, Kind::Stylesheet, &Ask::Get, None, false, deadline);
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "the server takes too long to answer");
    }

    #[test]
    fn addresses_lose_passwords_and_fragments() {
        let cleaned = permitted(url("https://a:b@c.test/d#e"), Kind::Document, None);
        assert_eq!(cleaned.unwrap().as_str(), "https://c.test/d");
    }

    #[test]
    fn knows_which_addresses_are_on_the_internet() {
        for address in [
            "1.1.1.1",
            "192.0.1.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::1.1.1.1",
            "64:ff9b:1::1.1.1.1",
            "64:ff9b:1:101:1:100::",
        ] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
        for address in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "168.63.129.16",
            "::ffff:168.63.129.16",
            "64:ff9b:1:c0a8:1:100:808:808",
            "64:ff9b:1:808:a:0:100:0",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:192.168.1.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::192.168.1.1",
            "64:ff9b:1:c0a8:1:100::",
            "2002:7f00:1::",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn reads_files_inside_addresses() {
        let body = |address: &str| {
            let response = decode_data_url(url(address)).unwrap();
            (response.content_type, response.body)
        };
        let image = ("image/png".into(), b"Hello!?".to_vec());
        assert_eq!(body("data:image/png;base64,SGVsbG8hPw=="), image);
        assert_eq!(body("data:image/png;base64,SGVs%62G8h%50w"), image);
        assert_eq!(body("data:image/png,Hello!%3F"), image);
        assert_eq!(
            body("data:image/png,%zz%"),
            ("image/png".into(), b"%zz%".to_vec())
        );
        assert!(decode_data_url(url("data:image/png")).is_err());
    }

    #[test]
    fn content_type_has_an_optional_charset() {
        let parse = |value| {
            let (content_type, charset) = parse_content_type(value);
            (content_type, charset.unwrap_or_default())
        };
        let expected = ("text/html".to_owned(), "UTF-8".to_owned());
        assert_eq!(parse("Text/HTML ; a=b; Charset=\"UTF-8\""), expected);
        assert_eq!(parse("text/html"), ("text/html".into(), String::new()));
        assert_eq!(parse(""), Default::default());
    }

    /// Proxies that answer everything themselves, as if they were all websites.
    mod proxies {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use rustls::{ServerConfig, ServerConnection, StreamOwned};

        use super::*;

        /// For `site.test` and `proxy.test`. Only these tests trust it, so its key is no
        /// secret.
        const CERTIFICATE: &[u8] = include_bytes!("../tests/certificate/certificate.der");
        const KEY: &[u8] = include_bytes!("../tests/certificate/key.der");
        const SCHEMES: [&str; 6] = ["http", "https", "socks4", "socks4a", "socks5", "socks5h"];

        trait Stream: Read + Write + Send {}
        impl<T: Read + Write + Send> Stream for T {}

        #[derive(Clone, Copy, PartialEq)]
        enum Mood {
            Normal,
            /// Only lets in who says `me` and `secret`.
            Strict,
            /// Cannot reach any website.
            Lost,
            /// Closes the connection at once.
            Silent,
        }

        /// What a proxy on this computer was asked for, and its port.
        struct FakeProxy {
            port: u16,
            log: Log,
        }

        impl FakeProxy {
            fn start(is_encrypted: bool, mood: Mood) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                let log = Log::default();
                let kept = log.clone();
                thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let log = kept.clone();
                        let stream: Box<dyn Stream> = Box::new(stream);
                        thread::spawn(move || {
                            let stream = if is_encrypted {
                                encrypt(stream)
                            } else {
                                stream
                            };
                            let _ = serve_as_proxy(stream, &log, mood);
                        });
                    }
                });
                Self { port, log }
            }

            fn url(&self, scheme: &str) -> String {
                format!("{scheme}://proxy.test:{}", self.port)
            }

            fn taken(&self) -> Vec<String> {
                std::mem::take(&mut self.log.lock().unwrap())
            }
        }

        fn encrypt(stream: Box<dyn Stream>) -> Box<dyn Stream> {
            let config = ServerConfig::builder_with_provider(Arc::new(crypto()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(CERTIFICATE)],
                    PrivatePkcs8KeyDer::from(KEY).into(),
                );
            let connection = ServerConnection::new(Arc::new(config.unwrap())).unwrap();
            Box::new(StreamOwned::new(connection, stream))
        }

        fn take<const N: usize>(stream: &mut dyn Stream) -> io::Result<[u8; N]> {
            let mut bytes = [0; N];
            stream.read_exact(&mut bytes)?;
            Ok(bytes)
        }

        fn take_text(stream: &mut dyn Stream, length: u8) -> io::Result<String> {
            let mut bytes = vec![0; length.into()];
            stream.read_exact(&mut bytes)?;
            Ok(String::from_utf8(bytes).unwrap())
        }

        /// Reads up to `end`, and leaves the rest.
        fn take_until(stream: &mut dyn Stream, end: &str) -> io::Result<String> {
            let mut text = String::new();
            while !text.ends_with(end) {
                text.push(take::<1>(stream)?[0].into());
            }
            Ok(text)
        }

        fn serve_as_proxy(mut stream: Box<dyn Stream>, log: &Log, mood: Mood) -> io::Result<()> {
            let note = |text: String| log.lock().unwrap().push(text);
            let [first] = take(&mut *stream)?;
            if mood == Mood::Silent {
                return Ok(());
            }
            let port = match first {
                4 => {
                    let [_, high, low, a, b, c, d] = take(&mut *stream)?;
                    take_until(&mut *stream, "\0")?;
                    let host = match [a, b, c, d] {
                        [0, 0, 0, _] => take_until(&mut *stream, "\0")?.replace('\0', ""),
                        address => Ipv4Addr::from(address).to_string(),
                    };
                    let port = u16::from_be_bytes([high, low]);
                    note(format!("{host}:{port}"));
                    let status = if mood == Mood::Lost { 91 } else { 90 };
                    stream.write_all(&[0, status, 0, 0, 0, 0, 0, 0])?;
                    port
                }
                5 => {
                    let [count] = take(&mut *stream)?;
                    let methods = take_text(&mut *stream, count)?;
                    if mood != Mood::Strict {
                        stream.write_all(&[5, 0])?;
                    } else if !methods.contains('\u{2}') {
                        stream.write_all(&[5, 0xFF])?;
                        return Ok(());
                    } else {
                        stream.write_all(&[5, 2])?;
                        let [_, length] = take(&mut *stream)?;
                        let user = take_text(&mut *stream, length)?;
                        let [length] = take(&mut *stream)?;
                        let password = take_text(&mut *stream, length)?;
                        let is_right = (&*user, &*password) == ("me", "secret");
                        stream.write_all(&[1, u8::from(!is_right)])?;
                    }
                    let [_, _, _, kind] = take(&mut *stream)?;
                    let host = match kind {
                        1 => Ipv4Addr::from(take::<4>(&mut *stream)?).to_string(),
                        3 => {
                            let [length] = take(&mut *stream)?;
                            take_text(&mut *stream, length)?
                        }
                        _ => Ipv6Addr::from(take::<16>(&mut *stream)?).to_string(),
                    };
                    let port = u16::from_be_bytes(take(&mut *stream)?);
                    note(format!("{host}:{port}"));
                    let status = if mood == Mood::Lost { 4 } else { 0 };
                    stream.write_all(&[5, status, 0, 1, 0, 0, 0, 0, 0, 0])?;
                    port
                }
                first => {
                    let head = take_until(&mut *stream, "\r\n\r\n")?;
                    let head = format!("{}{head}", char::from(first));
                    let target = head.split(' ').nth(1).unwrap();
                    note(target.to_owned());
                    // This is `me:secret`.
                    let is_known = head.contains("Basic bWU6c2VjcmV0\r\n");
                    let status = match mood {
                        Mood::Strict if !is_known => "407 Who Are You",
                        Mood::Lost => "502 Bad Gateway",
                        _ => "200 OK",
                    };
                    if !head.starts_with("CONNECT") {
                        let answer = answer("", "web").replace("200 OK", status);
                        return stream.write_all(answer.as_bytes());
                    }
                    write!(stream, "HTTP/1.1 {status}\r\n\r\n")?;
                    target.rsplit(':').next().unwrap().parse().unwrap()
                }
            };
            // What follows is for the website.
            if port == 443 {
                stream = encrypt(stream);
            }
            loop {
                let head = take_until(&mut *stream, "\r\n\r\n")?;
                assert!(!head.to_ascii_lowercase().contains("proxy"), "{head}");
                let path = head.split(' ').nth(1).unwrap();
                let answer = match path.split_once('?') {
                    Some(("/to", target)) => redirect(target),
                    _ => answer("", "web"),
                };
                stream.write_all(answer.as_bytes())?;
            }
        }

        impl World {
            /// The same, but with a proxy.
            fn through(proxy: &str, exceptions: &str) -> Self {
                let mut world = Self::new(None);
                world.name("proxy.test", &["127.0.0.1"]);
                world.name("site.test", &["2606:4700::1111", "1.1.1.1"]);
                world.name("router.test", &["127.0.0.1"]);
                world.name("localhost", &["127.0.0.1"]);
                let proxies = Proxies::choose(Some(proxy), |name| {
                    (name == "NO_PROXY").then(|| exceptions.to_owned())
                });
                let roots = RootCerts::from([Certificate::from_der(CERTIFICATE)]);
                let internet = || world.internet.clone();
                let client = client(&world.internet, &world.addresses, None);
                world.client = client.through(&proxies.unwrap(), roots, internet, internet);
                world
            }

            fn fetch(&self, address: &str) -> Result<Response, String> {
                let result = self
                    .client
                    .fetch(&url(address), Kind::Document, None, false);
                result.map_err(|error| error.to_string())
            }

            /// The names that were looked up here, and the addresses of connections.
            fn taken(&self) -> Vec<String> {
                let mut log = std::mem::take(&mut *self.internet.log.lock().unwrap());
                log.sort();
                log.dedup();
                log
            }
        }

        #[test]
        fn only_the_proxy_hears_about_websites() {
            for scheme in SCHEMES {
                let proxy = FakeProxy::start(scheme == "https", Mood::Normal);
                let world = World::through(&proxy.url(scheme), "");
                let is_http = scheme.starts_with("http");
                // These two are for proxies that only know addresses, as in curl.
                let looks_up = ["socks4", "socks5"].contains(&scheme);
                let host = if looks_up { "1.1.1.1" } else { "site.test" };
                for (address, asked) in [
                    ("https://site.test/", format!("{host}:443")),
                    ("http://site.test:8080/a", format!("{host}:8080")),
                ] {
                    let page = world.fetch(address).unwrap();
                    assert_eq!((&*page.body, page.is_local), (&b"web"[..], false));
                    let asked = match address {
                        "http://site.test:8080/a" if is_http => address.to_owned(),
                        _ => asked,
                    };
                    assert_eq!(proxy.taken(), [asked], "{scheme}");
                }
                let mut expected = Vec::new();
                if is_http {
                    expected.push(format!("127.0.0.1:{}", proxy.port));
                }
                expected.push("proxy.test".into());
                if looks_up {
                    expected.push("site.test".into());
                }
                assert_eq!(world.taken(), expected, "{scheme}");

                // Files for the page take the same way.
                let page = page("https://site.test/");
                for kind in [Kind::Stylesheet, Kind::Image] {
                    let world = World::through(&proxy.url(scheme), "");
                    let url = url("https://site.test/x");
                    let file = world.client.fetch(&url, kind, Some(&page), false);
                    assert_eq!(file.unwrap().body, b"web");
                    assert_eq!(world.taken(), expected, "{scheme}");
                    assert_eq!(proxy.taken(), [format!("{host}:443")]);
                }
            }
        }

        #[test]
        fn nothing_goes_directly_if_the_proxy_fails() {
            let gone = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = gone.local_addr().unwrap().port();
            drop(gone);
            for scheme in SCHEMES {
                let world = World::through(&format!("{scheme}://proxy.test:{port}"), "");
                let page = page("https://site.test/");
                for address in ["https://site.test/", "http://1.1.1.1:8080/"] {
                    let expected =
                        format!("the proxy {scheme}://proxy.test:{port} cannot be reached");
                    assert_eq!(world.fetch(address).unwrap_err(), expected);
                    for kind in [Kind::Stylesheet, Kind::Image] {
                        let address = address.replace("http:", "https:");
                        let result = world.client.fetch(&url(&address), kind, Some(&page), false);
                        assert_eq!(result.unwrap_err().to_string(), expected);
                    }
                }
                world.name("proxy.test", &[]);
                let error = world.fetch("http://site.test:80/").unwrap_err();
                assert!(error.contains("the proxy"), "{scheme}: {error}");
                let mut looked_up = world.taken();
                looked_up.retain(|entry| !entry.starts_with("127.0.0.1:"));
                match scheme {
                    "socks4" | "socks5" => {
                        // An address does not have to be looked up, but this resolver is
                        // asked anyway.
                        assert_eq!(looked_up, ["1.1.1.1", "proxy.test", "site.test"]);
                    }
                    _ => assert_eq!(looked_up, ["proxy.test"], "{scheme}"),
                }
            }
        }

        #[test]
        fn proxies_are_not_asked_for_what_is_nearby() {
            for scheme in SCHEMES {
                let proxy = FakeProxy::start(scheme == "https", Mood::Normal);
                let mut world = World::through(&proxy.url(scheme), "");
                let nearby = [
                    "localhost",
                    "127.0.0.1",
                    "192.168.1.1",
                    "nas",
                    "nas.local",
                    "[::1]",
                    "[::ffff:127.0.0.1]",
                    "169.254.169.254",
                    // On the internet, but here or next to it.
                    &format!("[{OWN}]"),
                    "[2a00:1:2:3:5::6]",
                ];
                world.client.reach.local = false;
                for host in nearby {
                    let error = world.fetch(&format!("http://{host}/")).unwrap_err();
                    assert!(error.contains("--local"), "{scheme}: {host}: {error}");
                }
                assert_eq!((world.taken(), proxy.taken()), Default::default());

                // A person can go there, but websites cannot.
                world.client.reach.local = true;
                let page = world.open("127.0.0.1", "/").unwrap();
                assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
                let page = world.open("localhost", "/").unwrap();
                assert_eq!((&*page.body, page.is_local), (&b"local"[..], true));
                assert!(world.image(&page, "127.0.0.1", "/").is_ok());
                world.local_paths.lock().unwrap().clear();
                world.taken();
                let site = world.fetch("https://site.test/").unwrap();
                for host in nearby {
                    assert!(world.image(&site, host, "/").is_err(), "{host}");
                    let target =
                        format!("https://site.test/to?http://{host}:{}/", world.local.port());
                    assert!(world.fetch(&target).is_err(), "{host}");
                    let target = target
                        .replace("https:", "http:")
                        .replace("test/", "test:81/");
                    // This proxy answers itself.
                    if !scheme.starts_with("http") {
                        let error = world.fetch(&target).unwrap_err();
                        assert!(error.starts_with("the server points to"), "{error}");
                    }
                }
                assert!(world.local_paths.lock().unwrap().is_empty());
                let asked = proxy.taken();
                assert!(!asked.is_empty());
                assert!(!asked.iter().any(|one| one.contains("nas")), "{asked:?}");
            }
        }

        #[test]
        fn names_that_lead_nearby_are_refused_if_they_are_looked_up_here() {
            for scheme in ["socks4", "socks5"] {
                let proxy = FakeProxy::start(false, Mood::Normal);
                let mut world = World::through(&proxy.url(scheme), "");
                let error = world.fetch("http://router.test/").unwrap_err();
                assert!(error.contains("NO_PROXY"), "{error}");
                world.client.reach.local = false;
                let error = world.fetch("http://router.test/").unwrap_err();
                assert!(error.contains("--local"), "{error}");
                assert!(proxy.taken().is_empty());

                world.name("new.test", &["2606:4700::1111"]);
                let result = world.fetch("http://new.test/");
                if scheme == "socks4" {
                    let error = result.unwrap_err();
                    assert!(error.contains("no address that the proxy"), "{error}");
                    assert!(proxy.taken().is_empty());
                } else {
                    assert!(result.is_ok());
                    assert_eq!(proxy.taken(), ["2606:4700::1111:80"]);
                }
            }
        }

        #[test]
        fn exceptions_follow_the_rules_without_a_proxy() {
            let proxy = FakeProxy::start(false, Mood::Normal);
            let exceptions = "site.test:8080,router.test,127.0.0.0/8";
            let mut world = World::through(&proxy.url("socks5h"), exceptions);
            let page = world.fetch("http://site.test:8080/").unwrap();
            assert_eq!((&*page.body, page.is_local), (&b"web"[..], false));
            assert!(proxy.taken().is_empty());
            assert!(world.taken().contains(&"1.1.1.1:8080".to_owned()));
            // They are still not a way in for websites.
            for host in ["router.test", "127.0.0.1"] {
                let local = world.open(host, "/").unwrap();
                assert_eq!((&*local.body, local.is_local), (&b"local"[..], true));
                assert!(world.image(&page, host, "/").is_err());
            }
            world.client.reach.local = false;
            for host in ["router.test", "127.0.0.1"] {
                let error = world.open(host, "/").unwrap_err().to_string();
                assert!(error.contains("--local"), "{host}: {error}");
            }
            assert!(proxy.taken().is_empty());
            world.taken();
            assert!(world.fetch("https://site.test/").is_ok());
            assert_eq!(proxy.taken(), ["site.test:443"]);
            assert_eq!(world.taken(), ["proxy.test"]);
        }

        #[test]
        fn logins_are_sent_but_never_shown() {
            for scheme in ["http", "https", "socks5", "socks5h"] {
                let proxy = FakeProxy::start(scheme == "https", Mood::Strict);
                let address = proxy.url(scheme);
                let with = |login: &str| {
                    let address = address.replace("://", &format!("://{login}@"));
                    World::through(&address, "")
                };
                for target in ["https://site.test/", "http://site.test:8080/"] {
                    assert_eq!(with("me:secret").fetch(target).unwrap().body, b"web");
                    let error = with("me:secret2").fetch(target).unwrap_err();
                    let expected =
                        format!("the proxy {address} does not accept the name and password");
                    assert_eq!(error, expected, "{target}");
                    let error = World::through(&address, "").fetch(target).unwrap_err();
                    let expected = format!("the proxy {address} needs a name and a password");
                    assert_eq!(error, expected, "{target}");
                }
            }
        }

        #[test]
        fn errors_say_whether_it_is_the_proxy() {
            let encrypted = FakeProxy::start(true, Mood::Normal);
            let [normal, lost, silent] =
                [Mood::Normal, Mood::Lost, Mood::Silent].map(|mood| FakeProxy::start(false, mood));
            let target = "https://site.test/";
            for (proxy, scheme, expected) in [
                (
                    &lost,
                    "http",
                    "cannot reach this server, and answers with status 502",
                ),
                (
                    &lost,
                    "socks4",
                    "cannot reach this server: request rejected or failed",
                ),
                (
                    &lost,
                    "socks5h",
                    "cannot reach this server: host unreachable",
                ),
                (&silent, "socks5h", "closes the connection"),
                (&silent, "http", ""),
                // Something else is there.
                (&encrypted, "http", ""),
                (&silent, "https", ""),
            ] {
                let login = if scheme == "socks4" { "" } else { "me:secret@" };
                let address = proxy.url(scheme);
                let given = address.replace("://", &format!("://{login}"));
                let error = World::through(&given, "").fetch(target).unwrap_err();
                let start = format!("the proxy {address} ");
                assert!(error.starts_with(&start), "{scheme}: {error}");
                assert!(error.contains(expected), "{scheme}: {error}");
                assert!(!error.contains("secret"), "{error}");
            }
            // The website is checked in the same way as without a proxy.
            let world = World::through(&normal.url("socks5h"), "");
            let error = world.fetch("https://other.test/").unwrap_err();
            assert!(error.contains("certificate"), "{error}");
            assert!(!error.contains("the proxy"), "{error}");
            // And so is the proxy.
            world.name("wrong.test", &["127.0.0.1"]);
            let address = encrypted.url("https").replace("proxy.test", "wrong.test");
            let world = World::through(&address, "");
            world.name("wrong.test", &["127.0.0.1"]);
            let error = world.fetch(target).unwrap_err();
            assert!(error.contains("cannot be reached: "), "{error}");
            assert!(error.contains("certificate"), "{error}");
        }

        #[test]
        fn names_of_tor_are_only_for_tor() {
            let onion = "http://example.onion:80/";
            let error = World::new(None).fetch(onion).unwrap_err();
            assert!(error.contains("proxy for Tor"), "{error}");
            for (scheme, exceptions, works) in [
                ("socks5h", "", true),
                ("socks4a", "", true),
                ("http", "", true),
                ("socks5", "", false),
                ("socks5h", "example.onion", false),
            ] {
                let proxy = FakeProxy::start(false, Mood::Normal);
                let world = World::through(&proxy.url(scheme), exceptions);
                let result = world.fetch(onion);
                assert_eq!(result.is_ok(), works, "{scheme}");
                assert_eq!(proxy.taken().len(), usize::from(works));
                let looked_up = world.taken();
                assert!(!looked_up.iter().any(|name| name.contains("onion")));
            }
        }

        #[test]
        fn names_of_tor_are_checked_as_they_are_loaded() {
            let tor = FakeProxy::start(false, Mood::Normal);
            let other = FakeProxy::start(false, Mood::Normal);
            let mut world = World::through(&tor.url("socks5h"), "");
            let proxied = world.client.proxied.as_mut().unwrap();
            // This one only takes addresses.
            let other = World::through(&other.url("socks5"), "");
            proxied.https = other.client.proxied.unwrap().https;
            assert!(world.fetch("http://example.onion/").is_ok());
            other.internet.log.lock().unwrap().clear();
            let page = page("https://site.test/");
            let image = url("http://example.onion/");
            let result = world.client.fetch(&image, Kind::Image, Some(&page), false);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("proxy for Tor"), "{error}");
            assert!(other.internet.log.lock().unwrap().is_empty());
        }

        /// What the library does today should not be all that keeps it from others.
        #[test]
        fn the_agent_of_a_proxy_cannot_be_used_for_anything_else() {
            let proxy = FakeProxy::start(false, Mood::Normal);
            let world = World::through(&proxy.url("socks5h"), "");
            let (_, agent) = &world.client.proxied.as_ref().unwrap().https;
            let request = agent
                .get("http://site.test:80/")
                .config()
                .proxy(None)
                .build();
            assert!(request.call().is_err());
            assert!(world.taken().is_empty());
            assert!(proxy.taken().is_empty());

            let timeouts = agent.config().timeouts();
            assert_eq!(timeouts.connect, Some(Duration::from_secs(30)));
            assert!(!format!("{agent:?}").contains("secret"));
        }
    }
}
