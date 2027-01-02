//! Which proxy to use for what: from `--proxy`, or from the environment as in other
//! programs.
//!
//! Who uses a proxy relies on it, for example to hide where they are. So whatever is
//! unclear here is an error, and never a reason to go without one.

use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::net::IpAddr;

use ureq::{Proxy, ProxyProtocol};
use url::{Host, Url};

use crate::net::percent_decode;

/// The one that Tor has, as an example.
const TOR: &str = "socks5h://127.0.0.1:9050";

/// Which proxy to use for what.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Proxies {
    /// For encrypted addresses, and for others. There are always both, so that
    /// nothing goes directly only because a link starts with `http:`.
    servers: Option<(Server, Server)>,
    /// What goes directly anyway.
    exceptions: Vec<Exception>,
}

/// One proxy.
#[derive(Clone, PartialEq)]
pub(crate) struct Server {
    proxy: Proxy,
    /// Its address without the name and the password of the user.
    name: String,
}

/// An entry of `NO_PROXY`.
#[derive(Clone, Debug, PartialEq)]
struct Exception {
    hosts: Hosts,
    port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq)]
enum Hosts {
    All,
    /// This name and everything below it, as in `example.com`.
    Name(String),
    /// Only what is below it, as in `.example.com`.
    Below(String),
    /// Everything that has this many bits in common with the address. Names are not
    /// looked up for this, because that would already tell others about them.
    Network(IpAddr, u8),
}

impl Proxies {
    /// `flag` is what follows `--proxy`, and `variable` reads the environment. It has
    /// to return what it cannot read, such as text that is not UTF-8, in any form that
    /// is not empty: a proxy that is left out is worse than one that does not work.
    pub fn choose(
        flag: Option<&str>,
        variable: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let read = |names: &[&'static str]| {
            names.iter().find_map(|&name| {
                let value = variable(name)?.trim().to_owned();
                (!value.is_empty()).then_some((name, value))
            })
        };
        let wanted = match flag {
            Some(flag) => Some(("--proxy", flag.trim().to_owned())),
            None => read(&["BATBUT_PROXY"]),
        };
        let is_wanted = wanted.is_some();
        let servers = match wanted {
            Some((_, value)) if value.eq_ignore_ascii_case("off") => None,
            Some((source, value)) => {
                let server = Server::parse(source, &value)?;
                Some((server.clone(), server))
            }
            None => {
                let server = |names| {
                    let found: Option<(&str, String)> = read(names);
                    found
                        .map(|(source, value)| Server::parse(source, &value))
                        .transpose()
                };
                let https = server(&["HTTPS_PROXY", "https_proxy"])?;
                let http = server(&["HTTP_PROXY", "http_proxy"])?;
                let all = server(&["ALL_PROXY", "all_proxy"])?;
                let (https, http) = (https.or(all.clone()), http.or(all));
                let other = https.clone().or(http.clone());
                https.or(other.clone()).zip(http.or(other))
            }
        };
        let Some(servers) = servers else {
            return Ok(Self::default());
        };

        let exceptions = match read(&["NO_PROXY", "no_proxy"]) {
            Some((source, value)) => Exception::parse_all(source, &value)?,
            None => Vec::new(),
        };
        let everything = Exception {
            hosts: Hosts::All,
            port: None,
        };
        if exceptions.contains(&everything) {
            // For the variables of other programs, this is how to turn them off.
            if is_wanted {
                return Err("NO_PROXY is *, so nothing would go through the proxy".into());
            }
            return Ok(Self::default());
        }
        Ok(Self {
            servers: Some(servers),
            exceptions,
        })
    }

    /// Whether everything goes directly.
    pub fn is_empty(&self) -> bool {
        self.servers.is_none()
    }

    /// What is used, without any user name or password. Empty if everything goes
    /// directly.
    ///
    /// Two commands on one tab need the same, or a website could tell that somebody
    /// has two addresses. So this also shows if the login is another one, which can be
    /// enough to get another address, and what goes directly.
    pub fn name(&self) -> String {
        let Some((https, http)) = &self.servers else {
            return String::new();
        };
        let mut name = https.label();
        if http != https {
            name = format!("{name} for https, {} for http", http.label());
        }
        for (i, exception) in self.exceptions.iter().enumerate() {
            name.push_str(if i == 0 { ", but not for " } else { " " });
            name.push_str(&exception.to_string());
        }
        name
    }

    /// The proxies for encrypted addresses, and for others.
    pub(crate) fn servers(&self) -> Option<&(Server, Server)> {
        self.servers.as_ref()
    }

    /// Whether `url` goes directly although there is a proxy.
    pub(crate) fn is_exception(&self, url: &Url) -> bool {
        self.exceptions
            .iter()
            .any(|exception| exception.matches(url))
    }
}

impl Server {
    /// `source` is where `address` comes from. Errors name that, because the address
    /// may have a password.
    fn parse(source: &str, address: &str) -> Result<Self, String> {
        let wrong = || format!("{source} has to be the address of a proxy, such as {TOR}");
        let (scheme, rest) = address.split_once("://").unwrap_or(("http", address));
        let scheme = scheme.to_ascii_lowercase();
        let protocol = match &*scheme {
            "http" => ProxyProtocol::Http,
            "https" => ProxyProtocol::Https,
            "socks4" => ProxyProtocol::Socks4,
            "socks4a" => ProxyProtocol::Socks4A,
            "socks5" => ProxyProtocol::Socks5,
            "socks5h" => ProxyProtocol::Socks5h,
            _ => {
                return Err(format!(
                    "{source} can only start with http, https, socks4, socks4a, socks5 or socks5h"
                ));
            }
        };
        // All of these would be skipped.
        if rest.starts_with(['/', '\\']) || rest.contains(|c: char| c.is_control() || c == ' ') {
            return Err(wrong());
        }
        let parse = |scheme| Url::parse(&format!("{scheme}://{rest}")).ok();
        // Ports that are usual for the scheme are left out, so that one alone cannot tell
        // whether there is a port.
        let (Some(url), Some(other)) = (parse("http"), parse("https")) else {
            return Err(wrong());
        };
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(wrong());
        }
        let port = match url.port().or(other.port()) {
            Some(0) => return Err(wrong()),
            Some(port) => port,
            None if protocol == ProxyProtocol::Https => 443,
            // As in curl.
            None => 1080,
        };
        let host = url.host_str().ok_or_else(wrong)?;

        let mut builder = Proxy::builder(protocol).host(host).port(port);
        if !url.username().is_empty() || url.password().is_some() {
            let decode = |text| String::from_utf8(percent_decode(text)).map_err(|_| wrong());
            let user = decode(url.username())?;
            let password = decode(url.password().unwrap_or_default())?;
            // What the protocol has room for.
            let fits = |part: &str| (1..=255).contains(&part.len());
            if scheme.starts_with("socks4") {
                return Err(format!("{source} has a login, which {scheme} cannot use"));
            }
            if scheme.starts_with("socks5") && !(fits(&user) && fits(&password)) {
                return Err(format!(
                    "{source} needs a name and a password for {scheme}, or none of them"
                ));
            }
            builder = builder.username(&user).password(&password);
        }
        Ok(Self {
            proxy: builder.build().map_err(|_| wrong())?,
            name: format!("{scheme}://{host}:{port}"),
        })
    }

    pub(crate) fn proxy(&self) -> &Proxy {
        &self.proxy
    }

    fn has_login(&self) -> bool {
        self.proxy.username().is_some()
    }

    /// Its name, and something to tell logins apart. That is only 16 bits, so that it
    /// does not help much to find out the password.
    fn label(&self) -> String {
        if !self.has_login() {
            return self.name.clone();
        }
        let mut hasher = DefaultHasher::new();
        (self.proxy.username(), self.proxy.password()).hash(&mut hasher);
        format!("{} with login {:04x}", self.name, hasher.finish() as u16)
    }

    /// Whether the proxy gets to see the request for `url` and answers it, instead of
    /// only passing on what it cannot read.
    pub(crate) fn forwards(&self, url: &Url) -> bool {
        let is_http = matches!(
            self.proxy.protocol(),
            ProxyProtocol::Http | ProxyProtocol::Https
        );
        is_http && url.scheme() == "http"
    }

    /// What to say if the proxy wants to know who we are.
    pub(crate) fn refusal(&self) -> String {
        match self.has_login() {
            true => format!("{self} does not accept the name and password"),
            false => format!("{self} needs a name and a password"),
        }
    }

    /// Puts into words why there is no connection. `is_first_step` is whether that was
    /// only about the proxy itself. Returns nothing if it is about the website.
    ///
    /// The errors of the library are only repeated where it is known what they can
    /// contain, because some may have the whole address of the proxy.
    pub(crate) fn explain(&self, error: &ureq::Error, is_first_step: bool) -> Option<String> {
        let unreachable = |reason: &str| Some(format!("{self} cannot be reached{reason}"));
        let error = match error {
            ureq::Error::HostNotFound => return unreachable(": its name was not found"),
            ureq::Error::Timeout(_) if is_first_step => {
                return unreachable(": it takes too long to answer");
            }
            ureq::Error::Timeout(_) => {
                return Some(format!("{self} takes too long to reach this server"));
            }
            ureq::Error::ConnectProxyFailed(reason) => {
                let mut words = reason.split([' ', '/']);
                return Some(match words.find_map(|word| word.parse::<u16>().ok()) {
                    Some(407) => self.refusal(),
                    Some(status) => {
                        format!("{self} cannot reach this server, and answers with status {status}")
                    }
                    None => format!("{self} does not answer"),
                });
            }
            ureq::Error::Rustls(error) => return self.explain_tls(error, is_first_step),
            ureq::Error::Io(error) => error,
            _ => return Some(format!("{self} cannot be used")),
        };
        if let Some(error) = error.get_ref().and_then(|error| error.downcast_ref()) {
            return self.explain_tls(error, is_first_step);
        }
        match error.kind() {
            io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable => return unreachable(""),
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe => {
                return Some(format!("{self} closes the connection"));
            }
            _ => {}
        }
        // Everything else comes from the system, or is one of a few fixed texts.
        let reason = error.to_string();
        let asks_who = ["password authentication failed", "auth method"];
        if asks_who.iter().any(|text| reason.contains(text)) {
            return Some(self.refusal());
        }
        Some(match error.kind() {
            _ if is_first_step => format!("{self} cannot be reached: {reason}"),
            io::ErrorKind::InvalidData => {
                let scheme = self.name.split(':').next().unwrap_or_default();
                format!("{self} does not answer like one for {scheme}")
            }
            _ => format!("{self} cannot reach this server: {reason}"),
        })
    }

    fn explain_tls(&self, error: &rustls::Error, is_first_step: bool) -> Option<String> {
        is_first_step.then(|| format!("{self} cannot be reached: {error}"))
    }
}

impl fmt::Display for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the proxy {}", self.name)
    }
}

/// The one of [`Proxy`] shows how the name of the user starts.
impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

impl Exception {
    fn parse_all(source: &str, list: &str) -> Result<Vec<Self>, String> {
        let entries = list.split([',', ' ']).filter(|entry| !entry.is_empty());
        let parsed = entries.enumerate().map(|(i, entry)| {
            Self::parse(&entry.to_ascii_lowercase()).ok_or_else(|| {
                let kinds = "a name, an address, or a network such as 10.0.0.0/8";
                format!("entry {} of {source} is not {kinds}", i + 1)
            })
        });
        parsed.collect()
    }

    fn parse(entry: &str) -> Option<Self> {
        if entry == "*" {
            let (hosts, port) = (Hosts::All, None);
            return Some(Self { hosts, port });
        }
        let (host, port) = match entry.rsplit_once(':') {
            // An address of IPv6 only has a port if it is in brackets.
            Some((host, port)) if !host.contains(':') || host.contains(']') => {
                (host, Some(port.parse().ok()?))
            }
            _ => (entry, None),
        };
        let (host, bits) = match host.split_once('/') {
            Some((host, bits)) => (host, Some(bits.parse::<u8>().ok()?)),
            None => (host, None),
        };
        let bare = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'));
        let address: Option<IpAddr> = bare.unwrap_or(host).parse().ok();
        let hosts = if let Some(address) = address {
            let most = if address.is_ipv4() { 32 } else { 128 };
            let bits = bits.unwrap_or(most);
            (bits <= most).then_some(Hosts::Network(address, bits))?
        } else if bits.is_some() {
            return None;
        } else {
            let below = host.strip_prefix('*').unwrap_or(host).strip_prefix('.');
            let name = below.unwrap_or(host).trim_end_matches('.');
            match Host::parse(name).ok()? {
                // Other uses of `*` mean something that nobody could know here.
                Host::Domain(name) if !name.contains('*') => match below {
                    Some(_) => Hosts::Below(name),
                    None => Hosts::Name(name),
                },
                _ => return None,
            }
        };
        Some(Self { hosts, port })
    }

    fn matches(&self, url: &Url) -> bool {
        if self.port.is_some() && self.port != url.port_or_known_default() {
            return false;
        }
        let is_below = |host: &str, name: &str| {
            let start = host.strip_suffix(name);
            start.is_some_and(|start| start.ends_with('.'))
        };
        match (&self.hosts, url.host()) {
            (Hosts::All, _) => true,
            (Hosts::Name(name), Some(Host::Domain(host))) => {
                let host = host.trim_end_matches('.');
                host == name || is_below(host, name)
            }
            (Hosts::Below(name), Some(Host::Domain(host))) => {
                is_below(host.trim_end_matches('.'), name)
            }
            (Hosts::Network(network, bits), Some(Host::Ipv4(address))) => {
                is_in(address.into(), *network, *bits)
            }
            (Hosts::Network(network, bits), Some(Host::Ipv6(address))) => {
                is_in(address.to_canonical(), *network, *bits)
                    || is_in(address.into(), *network, *bits)
            }
            _ => false,
        }
    }
}

/// Whether two addresses have the first `bits` in common.
fn is_in(address: IpAddr, network: IpAddr, bits: u8) -> bool {
    let bits = u32::from(bits);
    match (address, network) {
        (IpAddr::V4(address), IpAddr::V4(network)) => {
            let difference = address.to_bits() ^ network.to_bits();
            difference.leading_zeros() >= bits
        }
        (IpAddr::V6(address), IpAddr::V6(network)) => {
            let difference = address.to_bits() ^ network.to_bits();
            difference.leading_zeros() >= bits
        }
        _ => false,
    }
}

impl fmt::Display for Exception {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.hosts {
            Hosts::All => f.write_str("*")?,
            Hosts::Name(name) => f.write_str(name)?,
            Hosts::Below(name) => write!(f, ".{name}")?,
            Hosts::Network(IpAddr::V6(address), bits) => write!(f, "[{address}]/{bits}")?,
            Hosts::Network(address, bits) => write!(f, "{address}/{bits}")?,
        }
        self.port.map_or(Ok(()), |port| write!(f, ":{port}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choose(flag: Option<&str>, variables: &[(&str, &str)]) -> Result<Proxies, String> {
        Proxies::choose(flag, |wanted| {
            let found = variables.iter().find(|(name, _)| *name == wanted);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    fn name(flag: Option<&str>, variables: &[(&str, &str)]) -> String {
        choose(flag, variables).unwrap().name()
    }

    /// Whether `address` goes directly with this value of `NO_PROXY`.
    fn is_direct(list: &str, address: &str) -> bool {
        let proxies = choose(Some("http://p"), &[("NO_PROXY", list)]).unwrap();
        proxies.is_exception(&Url::parse(address).unwrap())
    }

    #[test]
    fn what_was_said_last_counts_most() {
        let all = [
            ("BATBUT_PROXY", "http://own:1"),
            ("HTTPS_PROXY", "http://upper:1"),
            ("https_proxy", "http://lower:1"),
            ("ALL_PROXY", "http://all:1"),
        ];
        assert_eq!(name(Some("http://flag:1"), &all), "http://flag:1");
        assert_eq!(name(None, &all), "http://own:1");
        assert_eq!(
            name(None, &all[1..]),
            "http://upper:1 for https, http://all:1 for http"
        );
        assert_eq!(
            name(None, &all[2..]),
            "http://lower:1 for https, http://all:1 for http"
        );
        assert_eq!(name(None, &all[3..]), "http://all:1");
        assert_eq!(name(None, &[]), "");
        assert!(choose(None, &[]).unwrap().is_empty());
        assert!(!choose(None, &all).unwrap().is_empty());
    }

    #[test]
    fn nothing_goes_directly_because_only_the_other_proxy_is_set() {
        for variable in ["HTTPS_PROXY", "http_proxy"] {
            let proxies = choose(None, &[(variable, "socks5h://a:1")]).unwrap();
            let (https, http) = proxies.servers().unwrap();
            assert_eq!(https, http);
            assert_eq!(proxies.name(), "socks5h://a:1");
        }
    }

    #[test]
    fn a_proxy_can_be_turned_off_but_not_by_accident() {
        let all = [("ALL_PROXY", "http://all:1"), ("BATBUT_PROXY", "off")];
        assert!(choose(None, &all).unwrap().is_empty());
        assert!(choose(Some("off"), &all[..1]).unwrap().is_empty());
        assert!(choose(Some("OFF"), &all[..1]).unwrap().is_empty());
        // Variables can be empty, but this is probably one that should have been set.
        let empty = [("ALL_PROXY", "http://all:1"), ("BATBUT_PROXY", " ")];
        assert_eq!(name(None, &empty), "http://all:1");
        assert_eq!(name(None, &[("ALL_PROXY", "")]), "");
        assert!(choose(Some(""), &[]).is_err());

        let none = [("ALL_PROXY", "http://all:1"), ("NO_PROXY", "a.test,*")];
        assert!(choose(None, &none).unwrap().is_empty());
        assert!(choose(Some("http://p"), &none).is_err());
        let own = [("BATBUT_PROXY", "http://p"), ("no_proxy", "*")];
        assert!(choose(None, &own).is_err());
    }

    #[test]
    fn addresses_are_completed_as_in_curl() {
        for (address, expected) in [
            ("proxy", "http://proxy:1080"),
            ("proxy:80", "http://proxy:80"),
            ("proxy:443", "http://proxy:443"),
            ("http://proxy/", "http://proxy:1080"),
            ("https://proxy", "https://proxy:443"),
            ("https://proxy:80", "https://proxy:80"),
            (" SOCKS5h://127.1:9050 ", "socks5h://127.0.0.1:9050"),
            ("socks5://[::1]", "socks5://[::1]:1080"),
            ("socks4://Proxy.Test", "socks4://proxy.test:1080"),
            ("socks4a://proxy:1", "socks4a://proxy:1"),
        ] {
            assert_eq!(name(Some(address), &[]), expected, "{address}");
        }
    }

    #[test]
    fn proxies_that_make_no_sense_are_errors_without_the_password() {
        for address in [
            "ftp://me:secret@proxy",
            "socks://me:secret@proxy",
            "me:secret@",
            "://me:secret@proxy",
            "http:///me:secret@proxy",
            "http://me:secret@proxy/path",
            "http://me:secret@proxy?query",
            "http://me:secret@proxy#part",
            "http://me:secret/more@proxy",
            "http://me:secret\\more@proxy",
            "http://me:secret@proxy:99999",
            "http://me:secret@proxy:0",
            "http://me:secret@proxy:port",
            "http://me:secret@pro xy",
            "http://me:secret@pro\nxy",
            "http://me:secret%FF@proxy",
            "socks4://me:secret@proxy",
            "socks4a://me:secret@proxy",
            "socks5://secret@proxy",
            "socks5h://:secret@proxy",
        ] {
            for (flag, variable) in [(Some(address), ""), (None, "HTTPS_PROXY")] {
                let error = choose(flag, &[(variable, address)]).unwrap_err();
                assert!(!error.contains("secret"), "{address:?}: {error}");
                let source = flag.map_or(variable, |_| "--proxy");
                assert!(error.contains(source), "{address:?}: {error}");
            }
        }
        // It is not skipped because there is another one.
        let variables = [("HTTPS_PROXY", "http://a b"), ("ALL_PROXY", "http://c")];
        assert!(choose(None, &variables).is_err());
        let long = format!("socks5h://a:{}@proxy", "x".repeat(256));
        assert!(choose(Some(&long), &[]).is_err());
    }

    #[test]
    fn passwords_are_used_but_not_shown() {
        let login = |address| choose(Some(address), &[]).unwrap();
        let proxies = login("http://qz%40vw:xj%3Akw@proxy:1");
        let (server, _) = proxies.servers().unwrap();
        assert_eq!(server.proxy().username(), Some("qz@vw"));
        assert_eq!(server.proxy().password(), Some("xj:kw"));
        for shown in [
            proxies.name(),
            format!("{proxies:?}"),
            server.refusal(),
            server.to_string(),
        ] {
            assert!(shown.contains("http://proxy:1"), "{shown}");
            assert!(!shown.contains(['q', 'z', 'j', 'k', '@', '*']), "{shown}");
        }
        // Each login can have its own way through the network.
        let again = login("http://qz%40vw:xj%3Akw@proxy:1");
        assert_eq!(proxies.name(), again.name());
        for other in ["http://qz%40vw:other@proxy:1", "http://proxy:1"] {
            assert_ne!(proxies.name(), login(other).name());
            assert_ne!(proxies, login(other));
        }
    }

    #[test]
    fn exceptions_are_by_name_address_and_port() {
        for (list, address) in [
            ("a.test", "https://a.test/"),
            ("A.Test.", "https://b.a.test./"),
            ("x, a.test", "http://a.test/"),
            ("x a.test", "http://a.test/"),
            (".a.test", "https://b.a.test/"),
            ("*.a.test", "https://c.b.a.test/"),
            ("a.test:443", "https://a.test/"),
            ("a.test:8080", "http://a.test:8080/"),
            ("1.2.3.4", "http://1.2.3.4/"),
            ("1.2.3.4:80", "http://1.2.3.4/"),
            ("1.2.0.0/16", "http://1.2.3.4/"),
            ("0.0.0.0/0", "http://1.2.3.4/"),
            ("1.2.3.0/31", "http://1.2.3.1/"),
            ("1.2.3.4", "http://[::ffff:1.2.3.4]/"),
            ("2001:db8::1", "http://[2001:db8::1]/"),
            ("[2001:db8::1]:80", "http://[2001:db8::1]/"),
            ("2001:db8::/32", "http://[2001:db8:1::1]/"),
        ] {
            assert!(is_direct(list, address), "{list}: {address}");
        }
        for (list, address) in [
            ("a.test", "https://ba.test/"),
            ("a.test", "https://a.test.evil.test/"),
            (".a.test", "https://a.test/"),
            ("*.a.test", "https://ba.test/"),
            ("a.test:80", "https://a.test/"),
            ("1.2.3.0/31", "http://1.2.3.2/"),
            ("1.2.3.4", "http://1.2.3.5/"),
            // Its address may be in there, but that is only known after asking.
            ("1.2.3.4", "http://a.test/"),
            ("0.0.0.0/0", "http://[2001:db8::1]/"),
            ("2001:db8::/32", "http://[2001:db9::1]/"),
            ("2001:db8::1:80", "http://[2001:db8::1]/"),
        ] {
            assert!(!is_direct(list, address), "{list}: {address}");
        }
    }

    #[test]
    fn exceptions_that_make_no_sense_are_errors() {
        for entry in [
            "10.0.0.0/33",
            "::/129",
            "10.0.0.0/x",
            "a.test/8",
            "a.test:x",
            "10.*",
            "a*.test",
            "**",
            ".",
            "<local>",
            "http://a.test",
        ] {
            let list = format!("b.test,{entry}");
            let error = choose(Some("http://p"), &[("NO_PROXY", &list)]).unwrap_err();
            assert!(error.starts_with("entry 2 of NO_PROXY"), "{entry}: {error}");
            // Without a proxy it does not matter.
            assert!(choose(None, &[("NO_PROXY", &list)]).unwrap().is_empty());
        }
    }

    #[test]
    fn a_tab_notices_if_something_else_goes_directly() {
        let name = |list| name(Some("http://p"), &[("NO_PROXY", list)]);
        assert_eq!(
            name("localhost,.a.test,10.0.0.0/8,[::1]:80"),
            "http://p:1080, but not for localhost .a.test 10.0.0.0/8 [::1]/128:80"
        );
        // It can be given again in the same way.
        assert_eq!(name("[::1]:80"), name("[::1]/128:80"));
        assert_ne!(name("a.test"), name("b.test"));
        assert_ne!(name("a.test"), name(""));
    }
}
