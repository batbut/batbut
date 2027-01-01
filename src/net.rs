//! Gets files from the web, the cache and the disk.
//!
//! This is where the rules are that keep a page from reaching things it should
//! not: local files, devices in the home network, and anything unencrypted from
//! a page that is encrypted.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use ureq::config::Config;
use ureq::http::{HeaderValue, Uri, header};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use ureq::{Agent, Body, Timeout};
use url::{Host, Url};

use crate::cache::{Cache, Headers};

const MAX_REDIRECTS: u32 = 10;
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
            error => error.to_string(),
        })
    }
}

fn refuse<T>(reason: &str) -> Result<T, Error> {
    Err(Error(reason.into()))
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
    /// Only connects to addresses on the internet.
    public: Agent,
    /// Only connects to addresses of this computer and its network. Which of the
    /// two got an answer is what tells where it is from: names can change their
    /// addresses, and connections are used again.
    local: Agent,
    addresses: Addresses,
    cache: Option<Cache>,
    reach: Reach,
    /// On top of what [`Kind`] says.
    max_size: u64,
    max_time: Duration,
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
            Agent::with_parts(config(user_agent), DefaultConnector::new(), resolver)
        };
        Self {
            public: agent(false),
            local: agent(true),
            addresses,
            cache,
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

    /// Loads `url` for a page, or as a page of its own if `page` is `None`.
    /// Anything that was kept is used without checking if `reuse` is set.
    pub fn fetch(
        &self,
        url: &Url,
        kind: Kind,
        page: Option<&Origin>,
        reuse: bool,
    ) -> Result<Response, Error> {
        let url = self.permitted(url.clone(), kind, page)?;
        match url.scheme() {
            "file" => read_file(url, self.max_size(kind)),
            "data" => decode_data_url(url),
            _ => {
                let deadline = Instant::now() + kind.max_time().min(self.max_time);
                self.fetch_web(url, kind, page, reuse, deadline)
            }
        }
    }

    fn max_size(&self, kind: Kind) -> u64 {
        kind.max_size().min(self.max_size)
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
        permitted(url, kind, page)
    }

    fn fetch_web(
        &self,
        mut url: Url,
        kind: Kind,
        page: Option<&Origin>,
        reuse: bool,
        deadline: Instant,
    ) -> Result<Response, Error> {
        // The user can go anywhere, but a page can only point into the local
        // network if that is where it comes from.
        let mut trusted = self.reach.local && page.is_none_or(|page| page.is_local);
        let started_secure = url.scheme() == "https";
        let mut is_redirected = false;
        for _ in 0..=MAX_REDIRECTS {
            let site = page.map_or(&url, |page| &page.url);
            let site = site.host_str().unwrap_or_default();
            // What a person looked at must not show when something else reads.
            let reader = if self.reach.local { "" } else { "public " };
            let key = format!("{reader}{kind:?} {site} {url}");
            let cached = self.cache.as_ref().and_then(|cache| cache.get(&key));
            // What is out of reach must not be found in the cache either.
            let mut cached = cached.filter(|entry| trusted || !entry.is_local);
            if let Some(entry) = cached.take_if(|entry| reuse || entry.is_fresh()) {
                let (headers, is_local) = (entry.headers.clone(), entry.is_local);
                if let Ok(body) = entry.read() {
                    return Ok(response(url, 200, is_local, &headers, body));
                }
            }

            let ask = |agent: &Agent, is_local| {
                let mut request = agent
                    .get(url.as_str())
                    .header(header::ACCEPT, kind.accept())
                    .config()
                    .timeout_global(Some(deadline.saturating_duration_since(Instant::now())))
                    .build();
                if let Some(entry) = cached.as_ref().filter(|entry| entry.is_local == is_local) {
                    for (condition, validator) in [
                        (header::IF_NONE_MATCH, "etag"),
                        (header::IF_MODIFIED_SINCE, "last-modified"),
                    ] {
                        if let Some(validator) = entry.headers.get(validator) {
                            request = request.header(condition, validator);
                        }
                    }
                }
                request.call()
            };
            let (mut answer, is_local) = match ask(&self.public, false) {
                // It has no address on the internet, or does not listen there.
                Err(error) if trusted && is_out_of_reach(&error) => match ask(&self.local, true) {
                    Err(ureq::Error::HostNotFound) => return Err(error.into()),
                    answer => (answer?, true),
                },
                Err(ureq::Error::HostNotFound) if !trusted && self.addresses.has(&url) => {
                    let reason = match self.reach.local {
                        true => NOT_FOR_PAGES,
                        false => NEEDS_LOCAL,
                    };
                    return match is_redirected {
                        true => Err(Error(reason.into()).about(&url)),
                        false => refuse(reason),
                    };
                }
                answer => (answer?, false),
            };
            // A local server must not vouch for the page of a website.
            let cached = cached.filter(|entry| entry.is_local == is_local);

            let headers = Headers::new(|name| header_value(answer.headers().get_all(name), name));
            let status = answer.status().as_u16();
            if status == 304
                && let Some(entry) = cached
            {
                let mut updated = entry.headers.clone();
                updated.update(headers);
                let body = entry.read()?;
                self.store(&key, kind, is_local, &updated, &body);
                return Ok(response(url, 200, is_local, &updated, body));
            }
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = answer.headers().get(header::LOCATION)
            {
                let Ok(next) = url.join(&percent_encode(location.as_bytes())) else {
                    return refuse("the server points to an address that makes no sense");
                };
                if !matches!(next.scheme(), "http" | "https") {
                    return refuse("the server points to something that is not on the web");
                }
                trusted = is_local;
                let permitted = self.permitted(next.clone(), kind, page);
                url = permitted.map_err(|error| error.about(&next))?;
                is_redirected = true;
                if started_secure && url.scheme() != "https" {
                    return refuse("the server points to an address without encryption");
                }
                continue;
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
            let body = read_body(answer.body_mut(), self.max_size(kind))?;
            if status == 200 {
                self.store(&key, kind, is_local, &headers, &body);
            } else if kind != Kind::Document || body.is_empty() {
                return Err(Error(format!("the server answers with status {status}")));
            }
            return Ok(response(url, status, is_local, &headers, body));
        }
        refuse("the server keeps pointing to other addresses")
    }

    /// Pages of local servers are not kept. They can use the network they are
    /// shown in, and the cache may have them from another one, such as a café.
    fn store(&self, key: &str, kind: Kind, is_local: bool, headers: &Headers, body: &[u8]) {
        if let Some(cache) = &self.cache
            && !(is_local && kind == Kind::Document)
        {
            cache.put(key, is_local, headers, body);
        }
    }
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

fn response(url: Url, status: u16, is_local: bool, headers: &Headers, body: Vec<u8>) -> Response {
    let (content_type, charset) = parse_content_type(headers.get("content-type").unwrap_or(""));
    Response {
        url,
        status,
        is_local,
        content_type,
        charset,
        body,
    }
}

/// The value of a header. Several lines with a list mean the same as one.
fn header_value<'a>(
    lines: impl IntoIterator<Item = &'a HeaderValue>,
    name: &str,
) -> Option<String> {
    let mut lines = lines.into_iter();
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

fn config(user_agent: &str) -> Config {
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(crypto()))
        .build();
    let seconds = |seconds| Some(Duration::from_secs(seconds));
    Agent::config_builder()
        .tls_config(tls)
        .user_agent(user_agent)
        .http_status_as_error(false)
        // Every step has to be checked first.
        .max_redirects(0)
        .proxy(None)
        .timeout_connect(seconds(10))
        .timeout_per_read(seconds(15))
        // Each connection has two of each, and keeps them while it waits for
        // more work. The default is half a megabyte together.
        .input_buffer_size(32 << 10)
        .output_buffer_size(8 << 10)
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

fn percent_decode(text: &str) -> Vec<u8> {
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
            let ip = address.ip();
            let is_local =
                !is_public(ip) || (self.route)(ip).is_some_and(|own| is_neighbor(ip, own));
            if is_local == self.is_local {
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

/// Whether a name only means something in a local network.
fn is_nearby(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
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

    use ureq::unversioned::transport::{ConnectionDetails, Connector, Transport};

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
    }

    impl Resolver for Internet {
        fn resolve(
            &self,
            uri: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            let host = uri.host().unwrap();
            let names = self.names.lock().unwrap();
            let addresses = names.get(host).cloned();
            let mut found = self.empty();
            for address in addresses.unwrap_or_else(|| vec![host.parse().unwrap()]) {
                found.push(SocketAddr::new(address, uri.port_u16().unwrap()));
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
            let mut addrs = self.empty();
            let nobody: IpAddr = NOBODY.parse().unwrap();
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
            let internet = Internet { names, server };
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
            Agent::with_parts(config("test"), internet.clone(), resolver)
        };
        Client {
            public: agent(false),
            local: agent(true),
            addresses: addresses.clone(),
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
        let result = world
            .client
            .fetch_web(url, Kind::Stylesheet, None, false, deadline);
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
}
