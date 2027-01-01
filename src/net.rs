//! Gets files from the web, the cache and the disk.
//!
//! This is where the rules are that keep a page from reaching things it should
//! not: local files, devices in the home network, and anything unencrypted from
//! a page that is encrypted.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use ureq::config::Config;
use ureq::http::{Uri, header};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use ureq::{Agent, Body};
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

/// Why something could not be loaded, in words for the user.
#[derive(Debug)]
pub struct Error(String);

impl Error {
    pub(crate) fn unexpected() -> Self {
        Self("something went wrong".into())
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
            ureq::Error::Timeout(_) => "the server takes too long to answer".into(),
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
    pub is_local: bool,
    /// Without parameters, in lowercase. Empty if the server does not say.
    pub content_type: String,
    pub charset: Option<String>,
    pub body: Vec<u8>,
}

pub struct Client {
    /// Connects to any address.
    any: Agent,
    /// Refuses addresses of this computer and its network.
    public: Agent,
    addresses: Addresses,
    cache: Option<Cache>,
}

impl Client {
    pub fn new(user_agent: &str, cache: Option<Cache>) -> Self {
        let addresses = Addresses::default();
        let agent = |public_only| {
            let resolver = CachingResolver {
                addresses: addresses.clone(),
                public_only,
                system: DefaultResolver::default(),
            };
            Agent::with_parts(config(user_agent), DefaultConnector::new(), resolver)
        };
        Self {
            any: agent(false),
            public: agent(true),
            addresses,
            cache,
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
        let url = permitted(url.clone(), kind, page)?;
        match url.scheme() {
            "file" => read_file(url, kind),
            "data" => decode_data_url(url),
            _ => self.fetch_web(url, kind, page, reuse),
        }
    }

    fn fetch_web(
        &self,
        mut url: Url,
        kind: Kind,
        page: Option<&Origin>,
        reuse: bool,
    ) -> Result<Response, Error> {
        // The user can go anywhere, but a page can only point into the local
        // network if that is where it comes from.
        let mut trusted = page.is_none_or(|page| page.is_local);
        let started_secure = url.scheme() == "https";
        for _ in 0..=MAX_REDIRECTS {
            let site = page.map_or(&url, |page| &page.url);
            let key = format!("{kind:?} {} {url}", site.host_str().unwrap_or_default());
            let cached = self.cache.as_ref().and_then(|cache| cache.get(&key));
            let cached = match cached {
                Some(entry) if reuse || entry.is_fresh() => {
                    let headers = entry.headers.clone();
                    return Ok(self.response(url, &headers, entry.read()?));
                }
                cached => cached,
            };

            let agent = if trusted { &self.any } else { &self.public };
            let mut request = agent
                .get(url.as_str())
                .header(header::ACCEPT, kind.accept())
                .config()
                .timeout_global(Some(kind.max_time()))
                .build();
            if let Some(entry) = &cached {
                for (condition, validator) in [
                    (header::IF_NONE_MATCH, "etag"),
                    (header::IF_MODIFIED_SINCE, "last-modified"),
                ] {
                    if let Some(validator) = entry.headers.get(validator) {
                        request = request.header(condition, validator);
                    }
                }
            }
            let mut response = request.call()?;

            let header = |name: &str| response.headers().get(name)?.to_str().ok();
            let headers = Headers::new(header);
            let status = response.status().as_u16();
            if status == 304
                && let Some(entry) = cached
            {
                let mut updated = entry.headers.clone();
                updated.update(headers);
                let body = entry.read()?;
                self.store(&key, &updated, &body);
                return Ok(self.response(url, &updated, body));
            }
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = header("location")
            {
                let Ok(next) = url.join(location) else {
                    return refuse("the server points to an address that makes no sense");
                };
                if !matches!(next.scheme(), "http" | "https") {
                    return refuse("the server points to something that is not on the web");
                }
                trusted = trusted && self.addresses.is_local(&url);
                url = permitted(next, kind, page)?;
                if started_secure && url.scheme() != "https" {
                    return refuse("the server points to an address without encryption");
                }
                continue;
            }

            let body = read_body(response.body_mut(), kind)?;
            if status == 200 {
                self.store(&key, &headers, &body);
            } else if kind != Kind::Document || body.is_empty() {
                return Err(Error(format!("the server answers with status {status}")));
            }
            return Ok(self.response(url, &headers, body));
        }
        refuse("the server keeps pointing to other addresses")
    }

    fn store(&self, key: &str, headers: &Headers, body: &[u8]) {
        if let Some(cache) = &self.cache {
            cache.put(key, headers, body);
        }
    }

    fn response(&self, url: Url, headers: &Headers, body: Vec<u8>) -> Response {
        let (content_type, charset) = parse_content_type(headers.get("content-type").unwrap_or(""));
        Response {
            is_local: self.addresses.is_local(&url),
            url,
            content_type,
            charset,
            body,
        }
    }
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

/// Checks whether `page` can load `url`, and encrypts images where possible.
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
    if is_downgrade && (kind != Kind::Image || url.set_scheme("https").is_err()) {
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

fn read_body(body: &mut Body, kind: Kind) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let mut reader = body.with_config().limit(kind.max_size()).reader();
    reader.read_to_end(&mut bytes).map_err(|error| {
        // Limits and timeouts come wrapped.
        match error.downcast::<ureq::Error>() {
            Ok(error) => Error::from(error),
            Err(error) => Error::from(error),
        }
    })?;
    Ok(bytes)
}

fn read_file(url: Url, kind: Kind) -> Result<Response, Error> {
    let Ok(path) = url.to_file_path() else {
        return refuse("this is not the address of a file");
    };
    let file = fs::File::open(&path)?;
    // Growing step by step would take up to three times the memory for a moment.
    let length = file.metadata()?.len().min(kind.max_size());
    let mut body = Vec::with_capacity(length as usize + 1);
    file.take(kind.max_size() + 1).read_to_end(&mut body)?;
    if body.len() as u64 > kind.max_size() {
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
        is_local: false,
        content_type,
        charset,
        body,
    })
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

    fn insert(&self, server: String, addresses: &ResolvedSocketAddrs) {
        let mut known = self.0.lock().unwrap_or_else(|error| error.into_inner());
        known.retain(|_, (since, _)| since.elapsed() < ADDRESS_LIFETIME);
        known.insert(server, (Instant::now(), addresses.clone()));
    }

    /// Whether the server that `url` was just loaded from is on this computer or
    /// its network. Without having connected to it, as after using the cache,
    /// only the name can tell.
    fn is_local(&self, url: &Url) -> bool {
        match url.host() {
            Some(Host::Ipv4(address)) => !is_public(address.into()),
            Some(Host::Ipv6(address)) => !is_public(address.into()),
            Some(Host::Domain(name)) => {
                let port = url.port_or_known_default().unwrap_or_default();
                let addresses = self.get(&format!("{name}:{port}"));
                addresses.map_or_else(
                    || name == "localhost" || name.ends_with(".local") || !name.contains('.'),
                    |all| all.iter().any(|one| !is_public(one.ip())),
                )
            }
            None => false,
        }
    }
}

#[derive(Debug)]
struct CachingResolver {
    addresses: Addresses,
    public_only: bool,
    system: DefaultResolver,
}

impl Resolver for CachingResolver {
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
        let server = format!("{}:{port}", uri.host().unwrap_or_default());
        let addresses = match self.addresses.get(&server) {
            Some(addresses) => addresses,
            None => {
                let addresses = self.system.resolve(uri, config, timeout)?;
                self.addresses.insert(server, &addresses);
                addresses
            }
        };
        if !self.public_only {
            return Ok(addresses);
        }
        let mut public = self.empty();
        for address in addresses.iter().filter(|address| is_public(address.ip())) {
            public.push(*address);
        }
        if public.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(public)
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
        [0x2002, high, low, ..] => embedded(high, low),
        // Everything given out so far starts with 001 in binary.
        [first, second, ..] => first >> 13 == 1 && !(first == 0x2001 && second == 0xDB8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn addresses_lose_passwords_and_fragments() {
        let cleaned = permitted(url("https://a:b@c.test/d#e"), Kind::Document, None);
        assert_eq!(cleaned.unwrap().as_str(), "https://c.test/d");
    }

    #[test]
    fn knows_which_addresses_are_on_the_internet() {
        for address in ["1.1.1.1", "192.0.1.1", "2606:4700::1111", "::ffff:1.1.1.1"] {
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
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:192.168.1.1",
            "64:ff9b::7f00:1",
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
