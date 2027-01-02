//! Keeps downloaded files on disk, following the rules of RFC 9111.
//!
//! There is one for everything that is read, and each tab has its own. That one is more
//! like the memory of a browser: it keeps everything, so that the next command sees the
//! same page.
//!
//! Every file starts with a few lines about the response it came from, so there
//! is no index that could get lost or grow large in memory.

use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long to use a response whose server does not say how long it lasts.
const MAX_GUESSED_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Part of the limit that stays when files are removed to make room.
const KEPT_PART: f64 = 0.8;

const SIGNATURE: &str = "batbut cache 3";
/// What disks are divided into, so that even the smallest file takes this much.
const BLOCK: u64 = 4096;
/// Limit for the address and the headers of one response.
const MAX_START: usize = 8 << 10;
/// The same for a tab. That is more than a server can send, or an address have.
const MAX_TAB_START: usize = 128 << 10;
/// At the end of the names of files that are removed last in a tab.
const PAGE: &str = ".page";
/// The same for the stylesheets of a tab.
const STYLE: &str = ".style";
/// Everything that is needed to use the response again.
const KEPT_HEADERS: [&str; 9] = [
    "age",
    "cache-control",
    "content-type",
    "date",
    "etag",
    "expires",
    "last-modified",
    "location",
    "vary",
];

pub struct Cache {
    folder: PathBuf,
    limit: u64,
    /// Whether it is for one tab, and keeps everything.
    is_tab: bool,
    /// Size of all files together, once it has been looked up.
    size: Mutex<Option<u64>>,
}

/// The headers of a response that matter for using it later.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Headers(Vec<(String, String)>);

/// A response found in the cache.
pub struct Entry {
    pub status: u16,
    /// Whether it came from this computer or its network.
    pub is_local: bool,
    pub headers: Headers,
    stored: SystemTime,
    body: BufReader<File>,
    length: u64,
}

impl Cache {
    /// Where the cache of this user belongs.
    pub fn default_folder() -> Option<PathBuf> {
        let variable = |name| std::env::var_os(name).filter(|value: &OsString| !value.is_empty());
        let folder = if cfg!(windows) {
            PathBuf::from(variable("LOCALAPPDATA")?)
        } else if cfg!(target_os = "macos") {
            PathBuf::from(variable("HOME")?).join("Library/Caches")
        } else if let Some(folder) = variable("XDG_CACHE_HOME") {
            PathBuf::from(folder)
        } else {
            PathBuf::from(variable("HOME")?).join(".cache")
        };
        Some(folder.join("batbut"))
    }

    /// Uses `folder`, which is created if needed, for at most `limit` bytes.
    pub fn open(folder: PathBuf, limit: u64) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        // Nobody else should see which pages were visited.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&folder)?;
        // It may be from a version that did not do this. If it cannot be changed, the
        // files are still private.
        #[cfg(unix)]
        let _ = fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        Ok(Self {
            folder,
            limit,
            is_tab: false,
            size: Mutex::new(None),
        })
    }

    /// Keeps everything from now on, also what the rules do not allow others to keep.
    pub(crate) fn for_tab(self) -> Self {
        Self {
            is_tab: true,
            ..self
        }
    }

    pub fn get(&self, key: &str) -> Option<Entry> {
        // Windows only lets us change the time if we could also write.
        let mut options = File::options();
        let file = options.read(true).write(true).open(self.path(key)).ok()?;
        let total = file.metadata().ok()?.len();
        // Marks it as used, so that it is kept for longer.
        let _ = file.set_modified(SystemTime::now());

        let mut body = BufReader::new(file);
        let mut read = 0;
        let mut line = || {
            let mut line = String::new();
            read += body.read_line(&mut line).ok()? as u64;
            line.pop().filter(|&end| end == '\n').map(|_| line)
        };
        // Different addresses can end up in the same file.
        if line()? != SIGNATURE || line()? != key {
            return None;
        }
        let status = line()?.parse().ok()?;
        let is_local = line()?.parse().ok()?;
        let stored = UNIX_EPOCH.checked_add(Duration::from_secs(line()?.parse().ok()?))?;
        let length = line()?.parse().ok()?;
        let mut headers = Vec::new();
        loop {
            let line = line()?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(": ")?;
            headers.push((name.to_owned(), value.to_owned()));
        }
        // A file that was cut off is as good as none.
        (total - read == length).then_some(Entry {
            status,
            is_local,
            headers: Headers(headers),
            stored,
            body,
            length,
        })
    }

    /// Keeps a response if that is allowed and useful. Problems with the disk usually
    /// only mean that it has to be downloaded again. Returns whether it is there now.
    pub fn put(
        &self,
        key: &str,
        status: u16,
        is_local: bool,
        headers: &Headers,
        body: &[u8],
    ) -> bool {
        if !(self.is_tab || headers.can_be_stored()) {
            return false;
        }
        let now = seconds(SystemTime::now());
        let length = body.len();
        let mut start = format!("{SIGNATURE}\n{key}\n{status}\n{is_local}\n{now}\n{length}\n");
        for (name, value) in &headers.0 {
            start.push_str(&format!("{name}: {value}\n"));
        }
        start.push('\n');
        let most = if self.is_tab {
            MAX_TAB_START
        } else {
            MAX_START
        };
        let is_kept = start.len() <= most && self.write(key, start.as_bytes(), body).is_ok();
        if is_kept {
            let _ = self.make_room((start.len() + length) as u64);
        }
        is_kept
    }

    /// Makes sure that the server is asked before a response is used again, because
    /// something was sent there that may have changed it.
    pub fn expire(&self, key: &str) {
        let Some(entry) = self.get(key) else {
            return;
        };
        let (status, is_local) = (entry.status, entry.is_local);
        let mut headers = entry.headers.clone();
        headers.update(Headers(vec![("cache-control".into(), "no-cache".into())]));
        let body = entry.read();
        // If it cannot be kept like this, it must not stay as it was either.
        let _ = fs::remove_file(self.path(key));
        if let Ok(body) = body {
            self.put(key, status, is_local, &headers, &body);
        }
    }

    fn write(&self, key: &str, start: &[u8], body: &[u8]) -> io::Result<()> {
        // Written next to its place and then moved, so that others never see a
        // file that is not finished.
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let number = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-{number}.tmp", std::process::id());
        let temporary = self.folder.join(name);

        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options.open(&temporary).and_then(|mut file| {
            file.write_all(start)?;
            file.write_all(body)
        });
        let moved = written.and_then(|()| fs::rename(&temporary, self.path(key)));
        if moved.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        moved
    }

    /// Removes what was not used for the longest time once there is too much.
    fn make_room(&self, added: u64) -> io::Result<()> {
        let mut size = self.size.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(size) = &mut *size {
            *size += added.next_multiple_of(BLOCK);
            if *size <= self.limit {
                return Ok(());
            }
        }

        let mut files = Vec::new();
        for file in fs::read_dir(&self.folder)? {
            let file = file?;
            let metadata = file.metadata()?;
            if metadata.is_file() {
                let length = metadata.len().next_multiple_of(BLOCK);
                let path = file.path();
                // Without its page, a tab would have to ask for it again, and what is
                // used next may not be what was read. Without its stylesheets, hidden
                // text appears until they are there again. Images are only missing.
                let name = path.to_string_lossy();
                let rank = match () {
                    () if name.ends_with(PAGE) => 2,
                    () if name.ends_with(STYLE) => 1,
                    () => 0,
                };
                files.push((rank, metadata.modified()?, length, path));
            }
        }
        let mut total: u64 = files.iter().map(|(_, _, length, _)| length).sum();
        if total > self.limit {
            files.sort();
            let wanted = (self.limit as f64 * KEPT_PART) as u64;
            for (_, _, length, path) in files {
                if total <= wanted {
                    break;
                }
                if fs::remove_file(path).is_ok() {
                    total -= length;
                }
            }
        }
        *size = Some(total);
        Ok(())
    }

    fn path(&self, key: &str) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        // The key starts with the kind of the file, or says that a form was answered.
        let end = match key.split(' ').next() {
            Some("Document" | "Answer") if self.is_tab => PAGE,
            Some("Stylesheet") if self.is_tab => STYLE,
            _ => "",
        };
        self.folder.join(format!("{:016x}{end}", hasher.finish()))
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }
}

impl Entry {
    /// Whether the response can be used without asking the server.
    pub fn is_fresh(&self) -> bool {
        self.headers.is_fresh(self.stored, SystemTime::now())
    }

    /// Whether it can be used at all for a new visit, if only after asking the server
    /// whether it is still right. A tab has more than that, for the same visit.
    pub fn is_for_later(&self) -> bool {
        self.status == 200 && self.headers.is_for_later()
    }

    pub fn read(mut self) -> io::Result<Vec<u8>> {
        let mut body = Vec::with_capacity(self.length as usize);
        self.body.read_to_end(&mut body)?;
        Ok(body)
    }
}

impl Headers {
    /// Takes the headers that matter from a response.
    pub fn new(get: impl Fn(&str) -> Option<String>) -> Self {
        let keep = |name: &&str| Some(((*name).to_owned(), get(name)?));
        Self(KEPT_HEADERS.iter().filter_map(keep).collect())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let header = self.0.iter().find(|(header, _)| header == name);
        header.map(|(_, value)| value.as_str())
    }

    /// Applies what a server says when its response has not changed.
    pub fn update(&mut self, newer: Self) {
        self.0
            .retain(|(name, _)| newer.get(name).is_none() && name != "age");
        self.0.extend(newer.0);
    }

    fn cache_control(&self, wanted: &str) -> Option<&str> {
        let directives = self.get("cache-control")?.split(',');
        directives
            .map(|directive| {
                directive
                    .trim()
                    .split_once('=')
                    .unwrap_or((directive.trim(), ""))
            })
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.trim_matches('"'))
    }

    fn time(&self, name: &str) -> Option<SystemTime> {
        httpdate::parse_http_date(self.get(name)?).ok()
    }

    /// Requests only differ in ways that are part of the key, so any `Vary` but
    /// `*` is fine.
    fn is_for_later(&self) -> bool {
        let varies = self.get("vary").is_some_and(|vary| vary.contains('*'));
        self.cache_control("no-store").is_none() && !varies
    }

    fn can_be_stored(&self) -> bool {
        let can_be_checked = self.get("etag").or(self.get("last-modified")).is_some();
        self.is_for_later() && (can_be_checked || self.lifetime() > Duration::ZERO)
    }

    /// Whether the answer depends on the cookies, which change.
    pub fn depends_on_cookies(&self) -> bool {
        self.get("vary")
            .is_some_and(|vary| vary.to_ascii_lowercase().contains("cookie"))
    }

    /// How long the server lets others keep the response without asking again.
    fn lifetime(&self) -> Duration {
        if self.cache_control("no-cache").is_some() {
            return Duration::ZERO;
        }
        if let Some(seconds) = self.cache_control("max-age") {
            return seconds.parse().map_or(Duration::ZERO, Duration::from_secs);
        }
        let Some(date) = self.time("date") else {
            return Duration::ZERO;
        };
        if self.get("expires").is_some() {
            let expires = self.time("expires");
            return expires
                .and_then(|expires| expires.duration_since(date).ok())
                .unwrap_or_default();
        }
        // What has not changed in a long time will probably not change soon.
        let unchanged = self
            .time("last-modified")
            .and_then(|modified| date.duration_since(modified).ok())
            .unwrap_or_default();
        (unchanged / 10).min(MAX_GUESSED_LIFETIME)
    }

    fn is_fresh(&self, stored: SystemTime, now: SystemTime) -> bool {
        let Ok(kept) = now.duration_since(stored) else {
            return false; // The clock was changed.
        };
        let said = self.get("age").and_then(|age| age.parse().ok());
        let said = said.map_or(Duration::ZERO, Duration::from_secs);
        let seen = self
            .time("date")
            .and_then(|date| stored.duration_since(date).ok())
            // A server with a wrong clock should not make everything stale.
            .filter(|&seen| seen < DAY)
            .unwrap_or_default();
        kept.saturating_add(said.max(seen)) < self.lifetime()
    }
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NOON: &str = "Fri, 01 Jan 2027 12:00:00 GMT";

    fn headers(list: &[(&str, &str)]) -> Headers {
        Headers::new(|name| {
            let header = list.iter().find(|(header, _)| *header == name);
            header.map(|(_, value)| (*value).to_owned())
        })
    }

    /// An empty folder that is removed again at the end.
    pub(crate) struct Folder(pub(crate) PathBuf);

    impl Folder {
        pub(crate) fn new(name: &str) -> Self {
            let name = format!("batbut-test-{}-{name}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn lifetime(list: &[(&str, &str)]) -> u64 {
        headers(list).lifetime().as_secs()
    }

    #[test]
    fn lifetime_comes_from_the_most_specific_header() {
        let (date, expires) = (("date", NOON), ("expires", "Fri, 01 Jan 2027 12:01:00 GMT"));
        assert_eq!(lifetime(&[date, expires]), 60);
        let control = ("cache-control", "public, Max-Age=\"10\"");
        assert_eq!(lifetime(&[date, expires, control]), 10);
        let control = ("cache-control", "max-age=10, no-cache");
        assert_eq!(lifetime(&[control]), 0);
        assert_eq!(lifetime(&[("cache-control", "max-age=x")]), 0);
        assert_eq!(lifetime(&[date, ("expires", "0")]), 0);
        // A tenth of the time it has not changed, but not forever.
        let modified = ("last-modified", "Fri, 01 Jan 2027 11:50:00 GMT");
        assert_eq!(lifetime(&[date, modified]), 60);
        let modified = ("last-modified", "Mon, 01 Jan 2001 00:00:00 GMT");
        assert_eq!(lifetime(&[date, modified]), 7 * 24 * 60 * 60);
        assert_eq!(lifetime(&[]), 0);
    }

    #[test]
    fn age_counts_from_when_the_server_sent_it() {
        let stored = httpdate::parse_http_date(NOON).unwrap();
        let fresh_after = |list: &[(&str, &str)], seconds| {
            headers(list).is_fresh(stored, stored + Duration::from_secs(seconds))
        };
        let control = ("cache-control", "max-age=100");
        assert!(fresh_after(&[control], 99));
        assert!(!fresh_after(&[control], 100));
        // It already spent time in another cache on the way.
        assert!(!fresh_after(&[control, ("age", "50")], 50));
        let date = ("date", "Fri, 01 Jan 2027 11:59:00 GMT");
        assert!(fresh_after(&[control, date], 39));
        assert!(!fresh_after(&[control, date], 40));
        let later = stored + Duration::from_secs(1);
        assert!(!headers(&[control]).is_fresh(later, stored));
    }

    #[test]
    fn a_huge_age_is_just_old() {
        let stored = httpdate::parse_http_date(NOON).unwrap();
        let age = u64::MAX.to_string();
        let headers = headers(&[("cache-control", "max-age=60"), ("age", &age)]);
        assert!(!headers.is_fresh(stored, stored + Duration::from_secs(1)));
    }

    #[test]
    fn only_stores_what_is_allowed_and_useful() {
        let stored = |list: &[(&str, &str)]| headers(list).can_be_stored();
        assert!(stored(&[("etag", "x")]));
        assert!(stored(&[("cache-control", "max-age=5")]));
        assert!(stored(&[
            ("etag", "x"),
            ("vary", "Accept-Encoding, Cookie")
        ]));
        assert!(!stored(&[("etag", "x"), ("vary", "*")]));
        assert!(!stored(&[("etag", "x"), ("cache-control", "no-store")]));
        assert!(!stored(&[("date", NOON)]));
    }

    #[test]
    fn keeps_responses_and_notices_damage() {
        let folder = Folder::new("responses");
        let cache = Cache::open(folder.0.clone(), 10_000).unwrap();
        let headers = headers(&[("etag", "\"a: b\""), ("cache-control", "max-age=60")]);
        assert!(cache.get("key").is_none());
        cache.put("key", 200, true, &headers, b"line\n\nbody");
        let entry = cache.get("key").unwrap();
        assert!(entry.is_local);
        assert_eq!(entry.headers, headers);
        assert!(entry.is_fresh());
        assert_eq!(entry.read().unwrap(), b"line\n\nbody");
        assert!(cache.get("other").is_none());

        // Another address that happens to use the same file.
        fs::rename(cache.path("key"), cache.path("other")).unwrap();
        assert!(cache.get("other").is_none());
        fs::rename(cache.path("other"), cache.path("key")).unwrap();
        let file = File::options().write(true).open(cache.path("key")).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        assert!(cache.get("key").is_none());
    }

    #[test]
    fn removes_the_oldest_files_when_full() {
        let folder = Folder::new("full");
        let cache = Cache::open(folder.0.clone(), 18_000).unwrap();
        let headers = headers(&[("etag", "x")]);
        for i in 0..4 {
            cache.put(&i.to_string(), 200, false, &headers, &[0; 1000]);
            let file = File::options().write(true).open(cache.path(&i.to_string()));
            let time = UNIX_EPOCH + Duration::from_secs(1000 * (i + 1));
            file.unwrap().set_modified(time).unwrap();
        }
        // Used just now, so it stays.
        assert!(cache.get("0").is_some());
        cache.put("4", 200, false, &headers, &[0; 1000]);
        let left: Vec<_> = (0..5)
            .filter(|i| cache.get(&i.to_string()).is_some())
            .collect();
        assert_eq!(left, [0, 3, 4]);
    }

    #[test]
    fn small_files_take_space_too() {
        let headers = headers(&[("etag", "x")]);
        // Disks are divided into blocks of 4 KB. The address is in the file too,
        // so a long one needs a second block.
        for (length, most) in [(1, 10), (5000, 5)] {
            let folder = Folder::new("small");
            let cache = Cache::open(folder.0.clone(), 40_960).unwrap();
            for i in 0..50 {
                let address = format!("{i}{}", "x".repeat(length));
                cache.put(&address, 200, false, &headers, b"x");
                let count = fs::read_dir(&folder.0).unwrap().count();
                assert!(count <= most, "{count} of {length}");
            }
        }
    }

    #[test]
    fn long_addresses_and_headers_are_not_kept() {
        let folder = Folder::new("long");
        let cache = Cache::open(folder.0.clone(), 1 << 20).unwrap();
        let long = "x".repeat(30_000);
        cache.put(&long, 200, false, &headers(&[("etag", "x")]), b"x");
        cache.put("key", 200, false, &headers(&[("etag", &long)]), b"x");
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 0);
    }

    #[test]
    fn a_tab_keeps_everything() {
        let folder = Folder::new("everything");
        let others = Cache::open(folder.0.clone(), 1 << 20).unwrap();
        let tab = Cache::open(folder.0.clone(), 1 << 20).unwrap().for_tab();
        let secret = headers(&[("cache-control", "no-store"), ("last-modified", NOON)]);
        let long = "x".repeat(30_000);
        for (key, status, headers) in [
            ("none", 200, Headers::default()),
            ("secret", 200, secret),
            ("missing", 404, headers(&[("etag", "x")])),
            ("moved", 302, headers(&[("location", "/b: c")])),
            ("any", 200, headers(&[("vary", "*"), ("etag", "x")])),
            (&long, 200, headers(&[("etag", &long)])),
        ] {
            others.put(key, status, false, &headers, b"x");
            let is_kept = others.get(key).is_some();
            assert_eq!(is_kept, key == "missing", "{key:.9}");
            tab.put(key, status, false, &headers, b"x");
            let entry = tab.get(key).unwrap();
            assert_eq!((entry.status, &entry.headers), (status, &headers));
            // For a new visit, the server is asked as if it were not there.
            assert_eq!(
                entry.is_for_later(),
                ["none", &long].contains(&key),
                "{key:.9}"
            );
        }
    }

    #[test]
    fn a_tab_loses_its_images_before_its_page() {
        let folder = Folder::new("images");
        let tab = Cache::open(folder.0.clone(), 50_000).unwrap().for_tab();
        let none = Headers::default();
        tab.put("Document a", 200, false, &none, &[0; 5000]);
        tab.put("Answer a", 200, false, &none, &[0; 5000]);
        tab.put("Stylesheet a", 200, false, &none, &[0; 5000]);
        for i in 0..50 {
            tab.put(&format!("Image {i}"), 200, false, &none, &[0; 5000]);
        }
        assert!(tab.get("Document a").is_some());
        assert!(tab.get("Answer a").is_some());
        assert!(tab.get("Stylesheet a").is_some());
        assert!(tab.get("Image 0").is_none());
        // Nor can many stylesheets push out the page.
        for i in 0..50 {
            tab.put(&format!("Stylesheet {i}"), 200, false, &none, &[0; 5000]);
        }
        assert!(tab.get("Document a").is_some());
        assert!(tab.get("Stylesheet a").is_none());
        let size = || {
            let files = fs::read_dir(&folder.0).unwrap();
            files
                .map(|file| file.unwrap().metadata().unwrap().len())
                .sum::<u64>()
        };
        assert!(size() <= 50_000);
        for i in 0..50 {
            tab.put(&format!("Document {i}"), 200, false, &none, &[0; 5000]);
        }
        assert!(tab.get("Document a").is_none());
        assert!(size() <= 50_000);
    }

    #[test]
    fn expired_responses_are_still_there() {
        let folder = Folder::new("expired");
        let cache = Cache::open(folder.0.clone(), 1 << 20).unwrap();
        let headers = headers(&[("cache-control", "max-age=60"), ("etag", "x")]);
        cache.put("key", 200, true, &headers, b"x");
        assert!(cache.get("key").unwrap().is_fresh());
        cache.expire("key");
        cache.expire("other");
        let entry = cache.get("key").unwrap();
        assert!(!entry.is_fresh());
        assert!(entry.is_local);
        assert_eq!(entry.headers.get("etag"), Some("x"));
        assert_eq!(entry.read().unwrap(), b"x");

        // Without a way to ask whether it is still right, it is of no use.
        let headers = self::headers(&[("cache-control", "max-age=60")]);
        cache.put("key", 200, true, &headers, b"x");
        cache.expire("key");
        assert!(cache.get("key").is_none());
        let tab = cache.for_tab();
        tab.put("key", 200, true, &headers, b"x");
        tab.expire("key");
        assert!(!tab.get("key").unwrap().is_fresh());
    }

    #[cfg(unix)]
    #[test]
    fn nobody_else_can_see_what_was_visited() {
        use std::os::unix::fs::PermissionsExt;

        let folder = Folder::new("private");
        // As older versions left it.
        fs::create_dir(&folder.0).unwrap();
        fs::set_permissions(&folder.0, PermissionsExt::from_mode(0o755)).unwrap();
        let cache = Cache::open(folder.0.clone(), 1 << 20).unwrap();
        cache.put("key", 200, false, &headers(&[("etag", "x")]), b"x");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder.0), 0o700);
        assert_eq!(mode(&cache.path("key")), 0o600);
    }

    #[test]
    fn unchanged_responses_get_newer_headers() {
        let mut old = headers(&[("etag", "1"), ("age", "9"), ("content-type", "text/html")]);
        old.update(headers(&[("etag", "2"), ("cache-control", "max-age=5")]));
        assert_eq!(old.get("etag"), Some("2"));
        assert_eq!(old.get("age"), None);
        assert_eq!(old.get("content-type"), Some("text/html"));
        assert_eq!(old.lifetime().as_secs(), 5);
    }
}
