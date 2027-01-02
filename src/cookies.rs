//! The cookies of one tab, following RFC 6265bis where it matters for pages without
//! scripts.
//!
//! They are only for documents. Images and stylesheets never get any, so nobody can
//! follow a person from site to site with them.

use std::cmp::Reverse;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use url::{Host, Url};

/// Limits for what a server can make us keep and send. Each is for the name and the
/// value together, in bytes.
const MAX_SIZE: usize = 4096;
const MAX_ATTRIBUTE: usize = 1024;
const MAX_PER_HOST: usize = 50;
const MAX_COOKIES: usize = 300;
/// For all that are sent at once. Many servers refuse lines of more than 8 KB.
const MAX_HEADER: usize = 8000;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
/// In seconds. No cookie is kept for longer than 400 days.
const MAX_LIFETIME: u64 = 400 * 24 * 60 * 60;

/// Where everybody can have a name of their own. Together with [`is_public_suffix`],
/// this is instead of the public suffix list, which is larger than batbut itself.
const SHARED_DOMAINS: [&str; 40] = [
    "amazonaws.com",
    "appspot.com",
    "azurewebsites.net",
    "blogspot.com",
    "cloudfront.net",
    "ddns.net",
    "deno.dev",
    "duckdns.org",
    "dyndns.org",
    "eu.org",
    "firebaseapp.com",
    "fly.dev",
    "framer.app",
    "github.io",
    "githubusercontent.com",
    "gitlab.io",
    "glitch.me",
    "herokuapp.com",
    "myshopify.com",
    "neocities.org",
    "netlify.app",
    "ngrok-free.app",
    "ngrok.app",
    "ngrok.io",
    "no-ip.org",
    "onrender.com",
    "pages.dev",
    "railway.app",
    "readthedocs.io",
    "repl.co",
    "replit.app",
    "surge.sh",
    "trycloudflare.com",
    "vercel.app",
    "web.app",
    "webflow.io",
    "weebly.com",
    "wixsite.com",
    "wordpress.com",
    "workers.dev",
];
/// The same below the two letters of a country, apart from the many short ones.
const SHARED_NAMES: [&str; 12] = [
    "asso", "blog", "blogspot", "desa", "firm", "info", "name", "police", "ponpes", "shop",
    "store", "tokyo",
];

/// What the servers of a tab want to be told again. The oldest is first.
#[derive(Default)]
pub struct Cookies(Mutex<Vec<Cookie>>);

#[derive(Clone, PartialEq)]
struct Cookie {
    name: String,
    value: String,
    /// The host that it is for.
    domain: String,
    /// Whether it is also for the hosts below that one.
    is_shared: bool,
    path: String,
    is_secure: bool,
    same_site: SameSite,
    /// In seconds since 1970. Without it, it is kept for as long as the tab.
    end: Option<u64>,
}

/// Whether other sites can cause a cookie to be sent.
#[derive(Clone, Copy, PartialEq)]
enum SameSite {
    Strict,
    /// By leading there, but not by sending something.
    Lax,
    None,
}

/// Shows no values, because whoever has those can be logged in as somebody else.
impl fmt::Debug for Cookies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} cookies", self.list().len())
    }
}

impl Cookies {
    /// Reads what [`Self::write`] returned. Lines that are damaged are skipped.
    pub fn read(text: &str) -> Self {
        let mut list = Vec::new();
        for cookie in text.lines().filter_map(Cookie::read) {
            insert(&mut list, cookie, now());
        }
        Self(Mutex::new(list))
    }

    /// Everything that is still valid, with one cookie per line.
    pub fn write(&self) -> String {
        let now = now();
        let list = self.list();
        let valid = list.iter().filter(|cookie| cookie.is_valid(now));
        valid.map(|cookie| cookie.write() + "\n").collect()
    }

    /// What to tell the server of `url`. `is_same_site` is whether nobody but that site
    /// and the person had a part in this, and `is_post` whether something is sent.
    pub(crate) fn header(&self, url: &Url, is_same_site: bool, is_post: bool) -> Option<String> {
        let now = now();
        let list = self.list();
        let mut sent: Vec<&Cookie> = list
            .iter()
            .filter(|cookie| cookie.is_valid(now) && cookie.is_for(url))
            .filter(|cookie| match cookie.same_site {
                _ if is_same_site => true,
                SameSite::Strict => false,
                SameSite::Lax => !is_post,
                SameSite::None => true,
            })
            .collect();
        // Servers often only look at the first one with a name.
        sent.sort_by_key(|cookie| Reverse(cookie.path.len()));
        let mut header = String::new();
        for Cookie { name, value, .. } in sent {
            let start = if header.is_empty() { "" } else { "; " };
            let part = format!("{start}{name}={value}");
            if header.len() + part.len() <= MAX_HEADER {
                header.push_str(&part);
            }
        }
        (!header.is_empty()).then_some(header)
    }

    /// Keeps what the server of `url` sent in its `Set-Cookie` lines.
    pub(crate) fn store<'a>(&self, url: &Url, lines: impl Iterator<Item = &'a str>) {
        let now = now();
        let mut list = self.list();
        for cookie in lines.filter_map(|line| Cookie::parse(url, line, now)) {
            // Somebody in between could otherwise replace what was sent encrypted.
            let hides = |old: &Cookie| {
                old.is_secure
                    && old.name == cookie.name
                    && (old.has_host(&cookie.domain) || cookie.has_host(&old.domain))
                    && is_path_in(&cookie.path, &old.path)
            };
            if url.scheme() == "https" || !list.iter().any(hides) {
                insert(&mut list, cookie, now);
            }
        }
    }

    fn list(&self) -> MutexGuard<'_, Vec<Cookie>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Adds a cookie instead of the one that it replaces. One that already ended only
/// removes that.
fn insert(list: &mut Vec<Cookie>, cookie: Cookie, now: u64) {
    list.retain(|old| old.is_valid(now) && !cookie.replaces(old));
    if !cookie.is_valid(now) {
        return;
    }
    let is_near = |old: &Cookie| old.domain == cookie.domain;
    if list.iter().filter(|old| is_near(old)).count() >= MAX_PER_HOST {
        let oldest = list.iter().position(is_near);
        oldest.map(|oldest| list.remove(oldest));
    }
    if list.len() >= MAX_COOKIES {
        list.remove(0);
    }
    list.push(cookie);
}

impl Cookie {
    /// Reads a `Set-Cookie` line from the server of `url`.
    fn parse(url: &Url, line: &str, now: u64) -> Option<Self> {
        let mut parts = line.split(';');
        let (name, value) = parts.next()?.split_once('=')?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || name.len() + value.len() > MAX_SIZE || line.contains(char::is_control)
        {
            return None;
        }

        let host = url.host_str()?;
        let (mut domain, mut path) = (None, None);
        let (mut age, mut date) = (None, None);
        let mut is_secure = false;
        let mut same_site = SameSite::Lax;
        for part in parts {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let value = value.trim();
            if value.len() > MAX_ATTRIBUTE {
                continue;
            }
            match &*key.trim().to_ascii_lowercase() {
                "domain" => domain = Some(value.strip_prefix('.').unwrap_or(value)),
                "path" => path = Some(value).filter(|path| path.starts_with('/')),
                "secure" => is_secure = true,
                "max-age" => age = parse_age(value).or(age),
                "expires" => date = parse_date(value).or(date),
                "samesite" => {
                    same_site = match &*value.to_ascii_lowercase() {
                        "strict" => SameSite::Strict,
                        "none" => SameSite::None,
                        _ => SameSite::Lax,
                    }
                }
                _ => {}
            }
        }

        let domain = domain.filter(|domain| !domain.is_empty());
        let has_domain = domain.is_some();
        let (domain, is_shared) = match domain {
            None => (host.to_owned(), false),
            Some(domain) => {
                let domain = Host::parse(domain).ok()?.to_string();
                let is_name = matches!(url.host(), Some(Host::Domain(_)));
                // Every host can name itself. Others have to be above it.
                if domain != host && !(is_name && is_below(host, &domain)) {
                    return None;
                }
                // If they seem to belong to other people, only the host gets it, and
                // those below it. That is a guess, and a login should not fail because of
                // it. It stays apart from one that is set without a domain.
                let can_share = |domain: &str| is_name && !is_public_suffix(domain);
                let is_top = !domain.trim_end_matches('.').contains('.');
                if can_share(&domain) {
                    (domain, true)
                } else if is_top && domain != host {
                    return None;
                } else {
                    (host.to_owned(), can_share(host))
                }
            }
        };

        // These names are a promise to the server about how the cookie was set.
        let prefix = name.to_ascii_lowercase();
        let is_host_only = !has_domain && path == Some("/");
        if (is_secure && url.scheme() != "https")
            || (same_site == SameSite::None && !is_secure)
            || (prefix.starts_with("__secure-") && !is_secure)
            || (prefix.starts_with("__host-") && !(is_secure && is_host_only))
        {
            return None;
        }

        let end = age.map(|age| now.saturating_add(age) * u64::from(age > 0));
        let end = end.or(date).map(|end| end.min(now + MAX_LIFETIME));
        Some(Self {
            name: name.into(),
            value: value.into(),
            domain,
            is_shared,
            path: path.unwrap_or_else(|| folder(url.path())).into(),
            is_secure,
            same_site,
            end,
        })
    }

    fn is_valid(&self, now: u64) -> bool {
        self.end.is_none_or(|end| end > now)
    }

    fn replaces(&self, old: &Self) -> bool {
        self.name == old.name
            && self.domain == old.domain
            && self.is_shared == old.is_shared
            && self.path == old.path
    }

    fn has_host(&self, host: &str) -> bool {
        host == self.domain || (self.is_shared && is_below(host, &self.domain))
    }

    fn is_for(&self, url: &Url) -> bool {
        self.has_host(url.host_str().unwrap_or_default())
            && is_path_in(url.path(), &self.path)
            && (!self.is_secure || url.scheme() == "https")
    }

    /// Without control characters in the parts, tabs can be between them.
    fn write(&self) -> String {
        let same_site = match self.same_site {
            SameSite::Strict => "strict",
            SameSite::Lax => "lax",
            SameSite::None => "none",
        };
        let end = self.end.map_or("-".into(), |end| end.to_string());
        [
            &self.domain,
            &*self.is_shared.to_string(),
            &self.path,
            &*self.is_secure.to_string(),
            same_site,
            &*end,
            &self.name,
            &self.value,
        ]
        .join("\t")
    }

    fn read(line: &str) -> Option<Self> {
        let parts: Vec<&str> = line.split('\t').collect();
        let &[
            domain,
            is_shared,
            path,
            is_secure,
            same_site,
            end,
            name,
            value,
        ] = &parts[..]
        else {
            return None;
        };
        let is_whole = Host::parse(domain).is_ok_and(|host| host.to_string() == domain)
            && path.starts_with('/')
            && !name.is_empty()
            && name.len() + value.len() <= MAX_SIZE
            && !parts.iter().any(|part| part.contains(char::is_control));
        is_whole.then_some(Self {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            is_shared: is_shared.parse().ok()?,
            path: path.into(),
            is_secure: is_secure.parse().ok()?,
            same_site: match same_site {
                "strict" => SameSite::Strict,
                "lax" => SameSite::Lax,
                "none" => SameSite::None,
                _ => return None,
            },
            end: match end {
                "-" => None,
                end => Some(end.parse().ok()?),
            },
        })
    }
}

/// Whether two addresses belong to the same people, as far as that can be known.
pub(crate) fn is_same_site(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && site(a) == site(b)
}

/// The part of the host that somebody registered, such as `example.co.id`.
fn site(url: &Url) -> &str {
    let host = url.host_str().unwrap_or_default();
    if !matches!(url.host(), Some(Host::Domain(_))) {
        return host;
    }
    let endings = host.rmatch_indices('.').map(|(dot, _)| &host[dot + 1..]);
    let mut endings = endings.filter(|ending| !ending.is_empty());
    let site = endings.find(|ending| !is_public_suffix(ending));
    site.unwrap_or(host)
}

/// Whether the names right below `domain` belong to different people, such as
/// `com` or `co.id`. This is a guess: it also says so for some short names that belong
/// to somebody, such as `t.co`, which then just cannot share cookies with others.
fn is_public_suffix(domain: &str) -> bool {
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    let Some((name, end)) = domain.split_once('.') else {
        return true;
    };
    let is_short = name.len() <= 3 || SHARED_NAMES.contains(&name);
    // Here the names are further down, such as a.s3.amazonaws.com or a.uc.r.appspot.com.
    let is_deep = ["amazonaws.com", "r.appspot.com"]
        .iter()
        .any(|end| domain == *end || is_below(domain, end));
    is_deep
        || SHARED_DOMAINS.contains(&domain)
        || (end.len() == 2 && is_short)
        || (name == "blogspot" && is_public_suffix(end))
}

fn is_below(host: &str, domain: &str) -> bool {
    let start = host.strip_suffix(domain);
    start.is_some_and(|start| start.ends_with('.'))
}

/// Whether `path` is `folder` or in it.
fn is_path_in(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || folder.ends_with('/') || rest.starts_with('/'))
}

/// Where a cookie is for if the server does not say: everything next to `path`.
fn folder(path: &str) -> &str {
    match path.rfind('/') {
        None | Some(0) => "/",
        Some(end) => &path[..end],
    }
}

/// In seconds. Everything below 1 means that the cookie is over.
fn parse_age(text: &str) -> Option<u64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    // What is too large for a number is also too long for a cookie.
    let age = digits.parse().unwrap_or(MAX_LIFETIME);
    Some(if text == digits { age } else { 0 })
}

/// Reads a date in any of the ways in which servers write them, as browsers do (RFC 6265,
/// section 5.1.1).
fn parse_date(text: &str) -> Option<u64> {
    let is_between = |c: char| matches!(c, '\t' | ' '..='/' | ';'..='@' | '['..='`' | '{'..='~');
    let digits = |word: &str, most: usize| -> Option<(u64, usize)> {
        let end = word.find(|c: char| !c.is_ascii_digit());
        let end = end.unwrap_or(word.len());
        let number = word[..end].parse().ok().filter(|_| end <= most)?;
        Some((number, end))
    };
    let clock = |word: &str| -> Option<u64> {
        let mut parts = word.splitn(3, ':');
        let mut part = |limit| {
            let (number, _) = digits(parts.next()?, 2)?;
            (number < limit).then_some(number)
        };
        Some(part(24)? * 3600 + part(60)? * 60 + part(60)?)
    };
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for word in text.split(is_between).filter(|word| !word.is_empty()) {
        if time.is_none() && word.contains(':') {
            time = clock(word);
        } else if day.is_none()
            && let Some((number, _)) = digits(word, 2)
        {
            day = Some(number);
        } else if let Some(name) = word.get(..3)
            && month.is_none()
            && let Some(place) = MONTHS
                .iter()
                .position(|month| month.eq_ignore_ascii_case(name))
        {
            month = Some(place as u64 + 1);
        } else if year.is_none()
            && let Some((number, 2..)) = digits(word, 4)
        {
            year = Some(match number {
                0..=69 => number + 2000,
                70..=99 => number + 1900,
                _ => number,
            });
        }
    }
    let (day, month, year) = (day?, month?, year?);
    if !(1..=31).contains(&day) || year < 1601 {
        return None;
    }
    // Days since March of the year 0, so that leap days are at the end of a year.
    let (month, year) = if month > 2 {
        (month - 3, year)
    } else {
        (month + 9, year - 1)
    };
    let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 1;
    let days = days.saturating_sub(719_468);
    Some(days * 86_400 + time?)
}

fn seconds(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

fn now() -> u64 {
    seconds(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    /// What is sent to `to`, by the site itself, after `from` sent `lines`.
    fn sent(from: &str, lines: &[&str], to: &str) -> String {
        let cookies = Cookies::default();
        cookies.store(&url(from), lines.iter().copied());
        cookies.header(&url(to), true, false).unwrap_or_default()
    }

    #[test]
    fn cookies_go_back_to_where_they_came_from() {
        let from = "https://www.a.test/x/y";
        let both = ["a=1; Path=/", "b=\"2 3\"; HttpOnly; Path=/"];
        assert_eq!(sent(from, &both, from), "a=1; b=\"2 3\"");
        for other in [
            "https://a.test/",
            "https://b.www.a.test/",
            "https://b.test/",
            "https://wwwwa.test/",
        ] {
            assert_eq!(sent(from, &both, other), "", "{other}");
        }
        assert_eq!(sent(from, &["a=1=2; Path=/"], from), "a=1=2");
        assert_eq!(sent(from, &["a=; Path=/"], from), "a=");
        for nothing in ["", "a", "=a", ";a=1", " = "] {
            assert_eq!(sent(from, &[nothing], from), "", "{nothing}");
        }
    }

    #[test]
    fn dates_are_read_as_browsers_do() {
        for date in [
            "Thu, 01 Jan 1970 00:00:09 GMT",
            "Thu, 1 Jan 1970 00:00:09 GMT",
            "Thu, 01-Jan-70 00:00:09 GMT",
            "Thu, 01 Jan 1970 00:00:09 UTC",
            "Thu, 01 Jan 1970 00:00:09 +0000",
            "Thu Jan 01 1970 00:00:09 GMT+0000",
            "1970 january 1 0:0:9",
        ] {
            assert_eq!(parse_date(date), Some(9), "{date}");
        }
        let date = "Thu, 29 Feb 2024 12:30:00 GMT";
        assert_eq!(parse_date(date), Some(1_709_209_800));
        assert_eq!(parse_date("Mon, 26 Jul 1937 05:00:00 GMT"), Some(5 * 3600));
        assert_eq!(parse_date("31 Dec 9999 23:59:59"), Some(253_402_300_799));
        for wrong in [
            "",
            "never",
            "1 Jan 1970",
            "32 Jan 1970 0:0:0",
            "1 Jan 1970 25:0:0",
            "ä",
        ] {
            assert_eq!(parse_date(wrong), None, "{wrong}");
        }
    }

    /// Short names below a country can belong to anybody.
    #[test]
    fn a_login_works_whatever_the_site_is_called() {
        let from = "https://www.ing.nl/";
        let line = ["s=1; Domain=ing.nl; Path=/"];
        assert_eq!(sent(from, &line, from), "s=1");
        assert_eq!(sent(from, &line, "https://a.ing.nl/"), "");
        // One with a domain and one without are not the same.
        let over = "s=; Domain=ing.nl; Path=/; Max-Age=0";
        assert_eq!(sent(from, &["s=2; Path=/", over], from), "s=2");
        assert_eq!(sent(from, &[line[0], over], from), "");
        let from = "https://www.weebly.com/";
        let line = ["s=1; Domain=.weebly.com; Path=/"];
        assert_eq!(sent(from, &line, from), "s=1");
        assert_eq!(sent(from, &line, "https://a.weebly.com/"), "");
    }

    #[test]
    fn sites_share_cookies_only_among_themselves() {
        let share = |from: &str, domain: &str, to: &str| {
            let line = format!("a=1; Path=/; Domain={domain}");
            let (from, to) = (format!("https://{from}/"), format!("https://{to}/"));
            !sent(&from, &[&line], &to).is_empty()
        };
        assert!(share("www.a.test", "a.test", "a.test"));
        assert!(share("www.a.test", ".A.test", "b.a.test"));
        assert!(share("www.a.co.id", "a.co.id", "b.a.co.id"));
        assert!(share("a.test", "a.test", "b.a.test"));
        assert!(share("a.test", "", "a.test"));
        assert!(!share("a.test", "", "b.a.test"));
        // For others, and below itself.
        assert!(!share("a.test", "b.test", "b.test"));
        assert!(!share("a.test", "b.a.test", "b.a.test"));
        assert!(!share("ba.test", "a.test", "a.test"));
        // For everybody.
        for (host, suffix) in [
            ("a.test", "test"),
            ("a.co.id", "co.id"),
            ("a.ac.uk", "ac.uk"),
            ("a.com.au", "com.au"),
            ("a.github.io", "github.io"),
            ("a.web.app", "web.app"),
            ("a.desa.id", "desa.id"),
            ("a.workers.dev", "workers.dev"),
            ("a.amazonaws.com", "amazonaws.com"),
            ("a.s3.amazonaws.com", "s3.amazonaws.com"),
            ("a.uc.r.appspot.com", "uc.r.appspot.com"),
            ("a.blogspot.co.id", "blogspot.co.id"),
            ("a.test.", "test."),
            ("a.co.id.", "co.id."),
        ] {
            assert!(!share(host, suffix, &format!("b.{suffix}")), "{suffix}");
            assert!(!share(host, suffix, suffix), "{suffix}");
            // The site at the top may have one, but only for itself.
            assert!(share(suffix, suffix, suffix), "{suffix}");
            assert!(!share(suffix, suffix, host), "{suffix}");
        }
        // Addresses have no parts that could belong together.
        assert!(share("1.2.3.4", "", "1.2.3.4"));
        assert!(share("1.2.3.4", "1.2.3.4", "1.2.3.4"));
        assert!(!share("1.2.3.4", "3.4", "1.2.3.4"));
        assert!(!share("1.2.3.4", "2.3.4", "1.2.3.4"));
        assert!(!share("[2001:db8::1]", "1", "[2001:db8::1]"));
        assert!(share("localhost", "localhost", "localhost"));
        assert!(!share("a.test", "a b", "a.test"));
    }

    #[test]
    fn paths_limit_where_cookies_go() {
        let sent = |path: &str, to: &str| {
            let line = format!("a=1{path}");
            let to = format!("https://a.test{to}");
            !sent("https://a.test/docs/page", &[&line], &to).is_empty()
        };
        for (path, to) in [
            ("", "/docs"),
            ("", "/docs/"),
            ("", "/docs/other/page?x"),
            ("; Path=/", "/"),
            ("; Path=/docs/", "/docs/x"),
            ("; Path=docs", "/docs/x"),
            ("; Path=", "/docs/x"),
        ] {
            assert!(sent(path, to), "{path}: {to}");
        }
        for (path, to) in [
            ("", "/"),
            ("", "/docs2"),
            ("; Path=/docs/", "/docs"),
            ("; Path=/other", "/docs/x"),
        ] {
            assert!(!sent(path, to), "{path}: {to}");
        }
        // The one that is meant for less comes first.
        let lines = ["a=1; Path=/", "a=2; Path=/docs"];
        let page = "https://a.test/docs/page";
        assert_eq!(self::sent(page, &lines, page), "a=2; a=1");
    }

    #[test]
    fn encrypted_cookies_stay_encrypted() {
        let (plain, secure) = ("http://a.test/", "https://a.test/");
        assert_eq!(sent(secure, &["a=1; Secure"], secure), "a=1");
        assert_eq!(sent(secure, &["a=1; Secure"], plain), "");
        assert_eq!(sent(plain, &["a=1; Secure"], secure), "");
        assert_eq!(sent(plain, &["a=1"], secure), "a=1");

        // Nobody can replace or hide them without encryption either.
        let cookies = Cookies::default();
        cookies.store(&url(secure), ["a=1; Secure; Domain=a.test"].into_iter());
        for (from, line) in [
            (plain, "a=2"),
            (plain, "a=2; Domain=a.test"),
            (plain, "a=2; Max-Age=0; Domain=a.test"),
            (plain, "a=2; Path=/login"),
            ("http://b.a.test/", "a=2"),
            ("http://b.a.test/", "a=2; Domain=a.test"),
        ] {
            cookies.store(&url(from), [line].into_iter());
            for to in ["https://a.test/login", "https://b.a.test/"] {
                let header = cookies.header(&url(to), true, false);
                assert_eq!(header.as_deref(), Some("a=1"), "{from}: {line}");
            }
        }
        cookies.store(&url(plain), ["b=2"].into_iter());
        assert_eq!(cookies.header(&url(plain), true, false).unwrap(), "b=2");
        cookies.store(&url(secure), ["a=3; Secure; Domain=a.test"].into_iter());
        let header = cookies.header(&url("https://b.a.test/"), true, false);
        assert_eq!(header.unwrap(), "a=3");
    }

    #[test]
    fn names_can_promise_how_a_cookie_was_set() {
        let page = "https://a.test/";
        let is_kept = |from, line| !sent(from, &[line], page).is_empty();
        assert!(is_kept(page, "__Host-a=1; Secure; Path=/"));
        assert!(is_kept(page, "__Secure-a=1; Secure; Domain=a.test"));
        for line in [
            "__Host-a=1; Path=/",
            "__Host-a=1; Secure",
            "__Host-a=1; Secure; Path=/x",
            "__Host-a=1; Secure; Path=/; Domain=a.test",
            "__HOST-a=1; Secure",
            "__Secure-a=1",
            "__secure-a=1",
        ] {
            assert!(!is_kept(page, line), "{line}");
        }
        assert!(!is_kept("http://a.test/", "__Host-a=1; Secure; Path=/"));
    }

    #[test]
    fn other_sites_cannot_use_a_login() {
        let page = url("https://a.test/");
        let cookies = Cookies::default();
        let lines = [
            "strict=1; SameSite=Strict",
            "lax=1; SameSite=lax",
            "missing=1",
            "unknown=1; SameSite=x",
            "none=1; SameSite=None; Secure",
            "refused=1; SameSite=None",
        ];
        cookies.store(&page, lines.into_iter());
        let header = |is_same_site, is_post| cookies.header(&page, is_same_site, is_post);
        let all = "strict=1; lax=1; missing=1; unknown=1; none=1";
        assert_eq!(header(true, false).unwrap(), all);
        assert_eq!(header(true, true).unwrap(), all);
        let some = "lax=1; missing=1; unknown=1; none=1";
        assert_eq!(header(false, false).unwrap(), some);
        assert_eq!(header(false, true).unwrap(), "none=1");
    }

    #[test]
    fn knows_who_belongs_together() {
        let is_same = |a: &str, b: &str| is_same_site(&url(a), &url(b));
        assert!(is_same("https://a.test/x", "https://b.a.test:8080/y"));
        assert!(is_same("https://x.a.co.id/", "https://y.a.co.id/"));
        assert!(is_same("https://x.y.a.github.io/", "https://a.github.io/"));
        assert!(is_same("http://1.2.3.4/", "http://1.2.3.4:81/"));
        assert!(!is_same("http://a.test/", "https://a.test/"));
        assert!(!is_same("https://a.test/", "https://b.test/"));
        assert!(!is_same("https://a.co.id/", "https://b.co.id/"));
        assert!(!is_same("https://a.github.io/", "https://b.github.io/"));
        assert!(!is_same("https://a.test./", "https://b.test./"));
        assert!(!is_same("http://1.2.3.4/", "http://5.2.3.4/"));
        assert!(!is_same("http://[::1:2]/", "http://[::2:2]/"));
    }

    #[test]
    fn cookies_end_when_the_server_says() {
        let page = url("https://a.test/");
        let end = |attributes: &str| {
            let cookie = Cookie::parse(&page, &format!("a=1{attributes}"), 1_000_000);
            cookie.unwrap().end
        };
        assert_eq!(end(""), None);
        assert_eq!(end("; Max-Age=60"), Some(1_000_060));
        assert_eq!(end("; Max-Age=0"), Some(0));
        assert_eq!(end("; Max-Age=-5"), Some(0));
        for nothing in ["", "x", "-", "1.5", "+1"] {
            assert_eq!(end(&format!("; Max-Age={nothing}")), None, "{nothing}");
        }
        let most = Some(1_000_000 + MAX_LIFETIME);
        assert_eq!(end("; Max-Age=99999999999999999999999"), most);
        assert_eq!(end("; Max-Age=18446744073709551615"), most);
        assert_eq!(end("; Expires=Fri, 31 Dec 9999 23:59:59 GMT"), most);
        for date in [
            "Mon, 12 Jan 1970 13:47:40 GMT",
            "Mon, 12-Jan-1970 13:47:40 GMT",
            "Monday, 12-Jan-70 13:47:40 GMT",
        ] {
            assert_eq!(end(&format!("; expires={date}")), Some(1_000_060), "{date}");
        }
        assert_eq!(end("; Expires=soon"), None);
        // The age is more certain, because clocks can be wrong.
        let both = "; Max-Age=60; Expires=Thu, 01 Jan 1970 00:00:01 GMT";
        assert_eq!(end(both), Some(1_000_060));

        let removed = ["a=1", "b=2", "a=1; Expires=Thu, 01-Jan-1970 00:00:01 GMT"];
        assert_eq!(sent(page.as_str(), &removed, page.as_str()), "b=2");
    }

    #[test]
    fn servers_cannot_fill_the_memory() {
        let page = "https://a.test/";
        let line = |length| format!("a={}", "x".repeat(length));
        assert!(!sent(page, &[&line(MAX_SIZE - 1)], page).is_empty());
        assert!(sent(page, &[&line(MAX_SIZE)], page).is_empty());
        let long = format!("a=1; Path=/{}", "x".repeat(MAX_ATTRIBUTE));
        assert_eq!(sent(page, &[&long], page), "a=1");

        let cookies = Cookies::default();
        let count = || cookies.list().len();
        for host in 0..10 {
            let page = url(&format!("https://{host}.test/"));
            for i in 0..MAX_PER_HOST + 10 {
                cookies.store(&page, [&*format!("{i}=1")].into_iter());
                assert!(count() <= MAX_COOKIES);
            }
            let header = cookies.header(&page, true, false).unwrap();
            assert!(header.starts_with("10=1; 11=1; "), "{header}");
            assert!(header.ends_with("; 59=1"), "{header}");
        }
        assert_eq!(count(), MAX_COOKIES);
        assert!(
            cookies
                .header(&url("https://3.test/"), true, false)
                .is_none()
        );
        assert!(
            cookies
                .header(&url("https://4.test/"), true, false)
                .is_some()
        );

        // What is set again is not old, and not there twice.
        let lines: Vec<_> = (0..MAX_PER_HOST).map(|i| format!("{i}=1")).collect();
        let mut lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        lines.extend(["0=2", "new=1"]);
        let header = sent(page, &lines, page);
        assert!(header.starts_with("2=1; "), "{header}");
        assert!(header.ends_with("; 0=2; new=1"), "{header}");
    }

    #[test]
    fn what_is_sent_at_once_has_a_limit() {
        let page = "https://a.test/";
        let lines = ["a", "b", "c"].map(|name| format!("{name}={}", "x".repeat(3000)));
        let small = "d=1";
        let header = sent(page, &[&lines[0], &lines[1], &lines[2], small], page);
        assert!(header.len() <= MAX_HEADER);
        assert!(header.ends_with("; d=1"));
        assert!(!header.contains("c="));
    }

    #[test]
    fn control_characters_cannot_get_into_requests() {
        let page = "https://a.test/";
        for line in [
            "a=1\r\nX: y",
            "a=1\0",
            "a\t=1",
            "a=1; Path=/\n",
            "a=\u{85}",
            "a=\u{7f}",
        ] {
            assert_eq!(sent(page, &[line], page), "", "{line:?}");
        }
        assert_eq!(sent(page, &["a=\u{e9}"], page), "a=\u{e9}");
    }

    #[test]
    fn a_tab_can_keep_cookies() {
        let page = url("https://www.a.test/x/");
        let cookies = Cookies::default();
        let lines = [
            "a=1; Domain=a.test; Path=/; Secure; SameSite=Strict",
            "b=\"x = y\"; Max-Age=600",
            "c=\u{e9}; SameSite=None; Secure",
            "d=",
        ];
        cookies.store(&page, lines.into_iter());
        let text = cookies.write();
        assert_eq!(text.lines().count(), 4);
        let copy = Cookies::read(&text);
        assert!(*copy.list() == *cookies.list());
        assert_eq!(copy.write(), text);
        assert_eq!(format!("{copy:?}"), "4 cookies");

        let whole = "a.test\tfalse\t/\tfalse\tlax\t-\ta\t1";
        assert_eq!(Cookies::read(whole).list().len(), 1);
        for (from, to) in [
            ("a.test", "A.test"),
            ("a.test", ""),
            ("a.test", "a b"),
            ("false", "0"),
            ("/", "x"),
            ("lax", "x"),
            ("-", "x"),
            ("-", "1"),
            ("\ta\t", "\t\t"),
            ("\t1", ""),
            ("1", "1\t2"),
            ("1", "\u{1b}"),
        ] {
            let text = whole.replacen(from, to, 1);
            assert_eq!(Cookies::read(&text).list().len(), 0, "{text:?}");
        }
        let text = format!("x\n{whole}\n\n{}", &whole[..20]);
        assert_eq!(Cookies::read(&text).list().len(), 1);
        let many: String = (0..1000)
            .map(|i| whole.replacen("a.test", &format!("{i}.test"), 1) + "\n")
            .collect();
        assert_eq!(Cookies::read(&many).list().len(), MAX_COOKIES);
    }
}
