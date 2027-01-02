use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use batbut::cache::Cache;
use batbut::dump::{self, Options, Outcome};
use batbut::net::{Client, Reach};
use batbut::proxy::Proxies;
use batbut::tabs::{Allowed, Command, Part, Scroll, Tabs};
use batbut::{text, window};
use url::{Host, Url};

const USAGE: &str = "\
Usage: batbut <address or file>               open a window
       batbut [flags] read <address>          print a page as text

In a tab, for programs and AI. What can be used is marked, as in [e12]:
       batbut [flags] open <address>          open a tab and print it
       batbut [flags] read                    print it again; --from BYTE, --all
       batbut [flags] click e12               follow a link, press a button
       batbut [flags] type e12 \"text\"         fill in a field; --enter sends it
       batbut [flags] select e12 \"option\"     choose from a list
       batbut [flags] scroll down             or up, top, bottom, e12
       batbut [flags] shot [file.png]         take a picture; --full for all of it
       batbut [flags] back | forward | reload
       batbut tabs | close                    close --all closes all tabs
  --tab N     which tab, if not the last one
  --links     also list where the links lead, for read

Flags are for what a person allows, and come before the command:
  --local     files, this computer and its network
  --site NAME only pages from this server; can be repeated
  --send      send a form that changes something
  --proxy ADDRESS  socks5h://127.0.0.1:9050, for example, or off; otherwise
              BATBUT_PROXY, HTTPS_PROXY, HTTP_PROXY or ALL_PROXY counts";

/// What text in a terminal is wrapped at. Longer lines are hard to read.
const TERMINAL_WIDTH: usize = 80;

/// On disk, in bytes.
const CACHE_SIZE: u64 = 100 << 20;

/// Release builds get the tagged version from CI; other builds use Cargo.toml.
const VERSION: &str = match option_env!("BATBUT_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Programs can tell by these what went wrong; they are in the README.
const FAILED: u8 = 1;
const MISUSED: u8 = 2;
const NEEDS_SCRIPT: u8 = 3;

/// What to do, from the arguments.
#[derive(Debug, PartialEq)]
enum Task {
    Version,
    Help,
    Window(OsString),
    /// Print a page without a tab.
    Read {
        target: OsString,
        links: bool,
    },
    Open {
        target: OsString,
        tab: Option<u32>,
    },
    Tab(Command),
}

/// What a person allows, from the flags in front of the command.
#[derive(Debug, Default, PartialEq)]
struct Flags {
    local: bool,
    sites: Vec<String>,
    proxy: Option<String>,
    send: bool,
}

fn main() -> ExitCode {
    let (flags, task) = match parse(std::env::args_os().skip(1)) {
        Ok(parsed) => parsed,
        Err(problem) => {
            say(&format!("batbut: {problem}\n{USAGE}"));
            return MISUSED.into();
        }
    };
    let result = match task {
        Task::Version => return print(&format!("batbut {VERSION}")),
        Task::Help => return print(USAGE),
        Task::Window(target) => about(&target, show(&target, flags)),
        Task::Read { target, links } => about(&target, read(&target, links, flags)),
        Task::Open { target, tab } => {
            let url = address(&target, flags.local);
            let opened = url.and_then(|url| use_tab(Command::Open { url, tab }, flags));
            about(&target, opened)
        }
        Task::Tab(command) => use_tab(command, flags).map_err(|error| error.to_string()),
    };
    match result {
        Ok(Outcome::Readable) => ExitCode::SUCCESS,
        Ok(Outcome::Failed) => FAILED.into(),
        Ok(Outcome::NeedsScript) => NEEDS_SCRIPT.into(),
        Err(error) => {
            say(&format!("batbut: {error}"));
            FAILED.into()
        }
    }
}

/// Says in an error what it is about.
fn about(target: &OsStr, result: Result<Outcome, Box<dyn Error>>) -> Result<Outcome, String> {
    let target = text::visible(&target.to_string_lossy());
    result.map_err(|error| format!("{target}: {error}"))
}

/// Unlike `eprintln`, this does not panic if nobody is listening.
fn print(text: &str) -> ExitCode {
    let mut output = io::stdout().lock();
    match writeln!(output, "{text}").and_then(|()| output.flush()) {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            say(&format!("batbut: the text cannot be written: {error}"));
            FAILED.into()
        }
        _ => ExitCode::SUCCESS,
    }
}

fn say(message: &str) {
    let _ = writeln!(io::stderr(), "{message}");
}

/// What a person allows comes before the command, and everything else after it. So a
/// person can allow an AI to run everything that starts with `batbut click`, and that
/// does not let it into their network.
fn parse(mut args: impl Iterator<Item = OsString>) -> Result<(Flags, Task), String> {
    let mut flags = Flags::default();
    let mut links = false;
    let first = loop {
        let arg = args.next().ok_or("an address or file is missing")?;
        match arg.to_str() {
            Some("--local") => flags.local = true,
            Some("--send") => flags.send = true,
            Some("--links") => links = true,
            Some("--site") => {
                let name = args.next().ok_or("--site needs the name of a server")?;
                let host = name.to_str().and_then(|name| Host::parse(name).ok());
                let host = host.ok_or("--site needs the name of a server, such as example.com")?;
                flags.sites.push(host.to_string());
            }
            Some("--proxy") => {
                let proxy = args.next().and_then(|proxy| proxy.into_string().ok());
                flags.proxy = Some(proxy.ok_or("--proxy needs an address, or off")?);
            }
            _ => break arg,
        }
    };

    let name = match first.to_str() {
        // What it was called at first.
        Some("--dump") => "read",
        Some(name) => name,
        None => "",
    };
    let is_command = [
        "back", "click", "close", "forward", "open", "read", "reload", "scroll", "select", "shot",
        "tabs", "type",
    ]
    .contains(&name);
    if is_command {
        let mut rest = Rest::new(args)?;
        rest.links |= links;
        let task = command(name, &mut rest)?;
        return match rest.unused() {
            Some(flag) => Err(format!("{flag} does not work with {name}")),
            None if name == "read" && first == "--dump" && matches!(task, Task::Tab(_)) => {
                Err("an address or file is missing".into())
            }
            None => Ok((flags, task)),
        };
    }

    let is_limited = flags.local || flags.send || !flags.sites.is_empty();
    let task = match first.to_str() {
        _ if is_limited => {
            return Err("--local, --site and --send need a command, such as read".into());
        }
        _ if links => return Err("--links only works with read".into()),
        Some("--help" | "-h") => Task::Help,
        Some("--version" | "-V") => Task::Version,
        Some(flag) if flag.starts_with('-') => {
            return Err(unknown(flag));
        }
        _ => Task::Window(first),
    };
    match args.next() {
        Some(_) => Err("only one address is possible".into()),
        None => Ok((flags, task)),
    }
}

/// The part of an argument that can be repeated. What comes after it can be the password
/// of a proxy, however the flag was written.
fn name_of(arg: &str) -> &str {
    let end = arg.find(|c: char| c.is_whitespace() || "=:/@".contains(c));
    &arg[..end.unwrap_or(arg.len())]
}

fn unknown(flag: &str) -> String {
    let name = name_of(flag);
    match name {
        "--proxy" | "--site" | "--tab" | "--from" if name != flag => {
            format!("{name} and what it needs have to be two arguments, with a space between them")
        }
        _ => format!("{} is unknown", text::visible(name)),
    }
}

/// What comes after a command.
#[derive(Default)]
struct Rest {
    words: std::collections::VecDeque<OsString>,
    tab: Option<u32>,
    from: Option<usize>,
    all: bool,
    full: bool,
    enter: bool,
    links: bool,
}

impl Rest {
    fn new(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut rest = Self::default();
        let mut is_text = false;
        while let Some(arg) = args.next() {
            let mut number = |flag: &str| {
                let value = args.next().and_then(|value| value.into_string().ok());
                value.ok_or(format!("{flag} needs a number"))
            };
            match arg.to_str() {
                _ if is_text => rest.words.push_back(arg),
                // For text that starts with a dash.
                Some("--") => is_text = true,
                Some("--tab") => {
                    let value = number("--tab")?;
                    let value = value.parse().map_err(|_| "--tab needs a number")?;
                    rest.tab = Some(value);
                }
                Some("--from") => {
                    let value = number("--from")?;
                    let value = value.parse().map_err(|_| "--from needs a number")?;
                    rest.from = Some(value);
                }
                Some("--all") => rest.all = true,
                Some("--full") => rest.full = true,
                Some("--enter") => rest.enter = true,
                Some("--links") => rest.links = true,
                Some(flag @ ("--local" | "--site" | "--proxy" | "--send")) => {
                    return Err(format!("{flag} has to come before the command"));
                }
                // With one dash, it is only text, unless it can have a password.
                Some(flag) if flag.starts_with("--") || name_of(flag) == "-proxy" => {
                    return Err(unknown(flag));
                }
                _ => rest.words.push_back(arg),
            }
        }
        Ok(rest)
    }

    fn word(&mut self, missing: &str) -> Result<OsString, String> {
        self.words.pop_front().ok_or(missing.into())
    }

    /// The number in `e12` or `[e12]`. Other numbers are not taken, because pages have
    /// many, such as `[3]` for a footnote.
    fn mark(&mut self) -> Result<usize, String> {
        let missing = "the number of what to use is missing, such as e12";
        let word = self.word(missing)?;
        let word = word.to_string_lossy();
        let number = word.trim_matches(['[', ']', ' ']);
        let number = number.strip_prefix(['e', 'E']);
        let number = number.and_then(|number| number.parse().ok());
        number.ok_or_else(|| {
            let word = text::visible(&word);
            format!("{word} is not a number such as e12")
        })
    }

    fn text(&mut self, missing: &str) -> Result<String, String> {
        let text = self.word(missing)?.into_string();
        text.map_err(|_| "this text has characters that make no sense".into())
    }

    /// The first thing that the command did not ask for.
    fn unused(&self) -> Option<String> {
        let flags = [
            (self.tab.is_some(), "--tab"),
            (self.from.is_some(), "--from"),
            (self.all, "--all"),
            (self.full, "--full"),
            (self.enter, "--enter"),
            (self.links, "--links"),
        ];
        let flag = flags.iter().find(|(is_set, _)| *is_set);
        let word = || {
            let word = self.words.front()?.to_string_lossy();
            let name = name_of(&word);
            let end = if name == word { "" } else { "…" };
            Some(format!("\"{}{end}\"", text::visible(name)))
        };
        flag.map(|(_, name)| (*name).to_owned()).or_else(word)
    }
}

/// Takes what `name` needs from `rest`.
fn command(name: &str, rest: &mut Rest) -> Result<Task, String> {
    use std::mem::take;
    let missing = "an address or file is missing";
    if name == "open" {
        let target = rest.word(missing)?;
        let tab = rest.tab.take();
        return Ok(Task::Open { target, tab });
    }
    if name == "read"
        && let Some(target) = rest.words.pop_front()
    {
        let links = take(&mut rest.links);
        return Ok(Task::Read { target, links });
    }
    let tab = match name {
        "tabs" => None,
        _ => rest.tab.take(),
    };
    Ok(Task::Tab(match name {
        "read" => Command::Read {
            tab,
            part: match (take(&mut rest.all), rest.from.take()) {
                (true, Some(_)) => return Err("--from and --all do not go together".into()),
                (true, None) => Part::All,
                (false, Some(from)) => Part::From(from),
                (false, None) => Part::Start,
            },
            links: take(&mut rest.links),
        },
        "click" => Command::Click {
            mark: rest.mark()?,
            tab,
        },
        "type" => Command::Type {
            mark: rest.mark()?,
            text: rest.text("the text is missing")?,
            enter: take(&mut rest.enter),
            tab,
        },
        "select" => Command::Select {
            mark: rest.mark()?,
            option: rest.text("the option is missing")?,
            tab,
        },
        "scroll" => {
            let to = match rest.words.front().and_then(|word| word.to_str()) {
                Some("up") => Scroll::Up,
                Some("down") | None => Scroll::Down,
                Some("top") => Scroll::Top,
                Some("bottom") => Scroll::Bottom,
                Some(_) => Scroll::To(rest.mark()?),
            };
            if !matches!(to, Scroll::To(_)) {
                rest.words.pop_front();
            }
            Command::Scroll { to, tab }
        }
        "shot" => Command::Shot {
            file: rest.words.pop_front().map(PathBuf::from),
            is_full: take(&mut rest.full),
            tab,
        },
        "back" => Command::Back(tab),
        "forward" => Command::Forward(tab),
        "reload" => Command::Reload(tab),
        "tabs" => Command::List,
        "close" if take(&mut rest.all) => match tab {
            Some(_) => return Err("--tab and --all do not go together".into()),
            None => Command::CloseAll,
        },
        "close" => Command::Close(tab),
        _ => return Err(format!("{name} is unknown")),
    }))
}

/// Without a cache everything still works, only slower.
fn cache() -> Option<Cache> {
    Cache::default_folder().and_then(|folder| Cache::open(folder, CACHE_SIZE).ok())
}

/// The address tells the owners of sites who is visiting them.
fn user_agent() -> String {
    format!("batbut/{VERSION} (+{})", env!("CARGO_PKG_HOMEPAGE"))
}

impl Flags {
    fn proxies(&self) -> Result<Proxies, String> {
        // One that cannot be read is still one that somebody wants to be used.
        let variable = |name: &str| {
            let value = std::env::var_os(name);
            value.map(|value| value.to_string_lossy().into_owned())
        };
        Proxies::choose(self.proxy.as_deref(), variable)
    }

    fn reach(&self) -> Reach {
        Reach {
            local: self.local,
            sites: self.sites.clone(),
        }
    }
}

/// The files of others, which are not for visits through a proxy: a website could tell
/// by them that it has seen the same visitor without one.
fn shared_cache(proxies: &Proxies) -> Option<Cache> {
    proxies.is_empty().then(cache).flatten()
}

fn show(target: &OsStr, flags: Flags) -> Result<Outcome, Box<dyn Error>> {
    let url = find(target)?;
    let proxies = flags.proxies()?;
    let client = Client::new(&user_agent(), shared_cache(&proxies));
    window::open(url, client.with_proxies(&proxies)?)?;
    Ok(Outcome::Readable)
}

fn read(target: &OsStr, links: bool, flags: Flags) -> Result<Outcome, Box<dyn Error>> {
    let url = address(target, flags.local)?;
    let proxies = flags.proxies()?;
    let client = Client::for_reading(&user_agent(), shared_cache(&proxies), flags.reach());
    let client = client.with_proxies(&proxies)?;
    let output = io::stdout();
    let options = Options {
        links,
        width: output.is_terminal().then_some(TERMINAL_WIDTH),
    };
    let outcome = dump::dump(url, client, options, &mut output.lock(), &mut io::stderr());
    Ok(outcome)
}

fn use_tab(command: Command, flags: Flags) -> Result<Outcome, Box<dyn Error>> {
    let folder = Cache::default_folder().ok_or("there is no folder for the tabs of this user")?;
    let allowed = Allowed {
        reach: flags.reach(),
        proxies: flags.proxies()?,
        sends: flags.send,
    };
    let output = io::stdout();
    let width = output.is_terminal().then_some(TERMINAL_WIDTH);
    let tabs = Tabs::new(folder.join("tabs"), user_agent(), allowed, width)?;
    Ok(tabs.run(command, &mut output.lock(), &mut io::stderr()))
}

/// The address of something that a program wants to read.
fn address(target: &OsStr, is_local: bool) -> Result<Url, Box<dyn Error>> {
    if is_local {
        return find(target);
    }
    // Looking for a file can reach another computer, but not if it is just a name.
    // `main.rs` could also be a website, and not the one that is meant.
    let text = target.to_str();
    if text.is_some_and(is_here) {
        return Err(
            "there is a file or folder with this name here, which needs --local \
             before the command. For a website, start with https://"
                .into(),
        );
    }
    let url = text.and_then(web_address);
    Ok(url.ok_or("this is not an address on the web, and files need --local before the command")?)
}

/// Turns what the user typed into an address: a file if there is one, otherwise
/// something on the web.
fn find(target: &OsStr) -> Result<Url, Box<dyn Error>> {
    // Opening a pipe would already take forever.
    let error = match fs::metadata(target) {
        Ok(_) => {
            let path = std::path::absolute(target)?;
            return Url::from_file_path(path).map_err(|()| "this path has no address".into());
        }
        Err(error) => error,
    };
    // `docs/b.html` is not on the web if there is a folder `docs` here.
    let text = target.to_str().filter(|text| !is_here(text));
    text.and_then(web_address).ok_or(error.into())
}

/// Whether there is something in this folder with the name that `text` starts with,
/// as in `main.rs:12`, `README.md#usage` or `docs/a.html`.
fn is_here(text: &str) -> bool {
    let name = text.split(['/', '\\', ':', '#', '?']).next();
    let name = name.filter(|name| !name.is_empty() && !["http", "https", "file"].contains(name));
    let path = name.map(Path::new);
    path.is_some_and(|path| path.is_file() || path.is_dir())
}

fn web_address(text: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(text)
        && matches!(url.scheme(), "http" | "https" | "file")
    {
        return Some(url);
    }

    // These are paths, even if the first folder has a dot in its name.
    if text.starts_with(['/', '.']) {
        return None;
    }
    let url = Url::parse(&format!("https://{text}")).ok()?;
    // Whatever follows the name, as in `README.md#usage`.
    let is_file = url.host_str().is_some_and(|host| {
        let known = [
            "htm", "html", "xhtml", "txt", "png", "jpg", "jpeg", "gif", "webp", "md", "py", "zip",
            "css", "csv", "doc", "docx", "ini", "js", "json", "log", "pdf", "toml", "ts", "xlsx",
            "xml", "yaml", "yml",
        ];
        let extension = host.rsplit('.').next();
        extension.is_some_and(|extension| known.contains(&extension))
    });
    match url.host()? {
        Host::Domain("localhost") | Host::Ipv4(_) | Host::Ipv6(_) => {
            Url::parse(&format!("http://{text}")).ok()
        }
        // `page.html` is a file with a wrong name rather than a server.
        Host::Domain(name) => {
            let is_server = name.contains('.') && !(is_file && url.path() == "/");
            (is_server && !text.contains('\\')).then_some(url)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(args: &str) -> Result<(Flags, Task), String> {
        parse(args.split_whitespace().map(OsString::from))
    }

    fn task(args: &str) -> Result<Task, String> {
        all(args).map(|(_, task)| task)
    }

    fn tab(args: &str) -> Command {
        match task(args) {
            Ok(Task::Tab(command)) => command,
            other => panic!("{args}: {other:?}"),
        }
    }

    #[test]
    fn what_a_person_allows_comes_first() {
        let read = |links| {
            let target = "a.test".into();
            Ok(Task::Read { target, links })
        };
        // The second is what it was called at first.
        for name in ["read", "--dump"] {
            assert_eq!(task(&format!("{name} a.test")), read(false));
            assert_eq!(task(&format!("{name} --links a.test")), read(true));
            assert_eq!(task(&format!("{name} a.test --links")), read(true));
            assert_eq!(task(&format!("--links {name} a.test")), read(true));
        }
        let (flags, _) = all("--site B.test --local --site 127.0.0.1 --dump a.test").unwrap();
        let sites = vec!["b.test".into(), "127.0.0.1".into()];
        let expected = Flags {
            local: true,
            sites,
            ..Flags::default()
        };
        assert_eq!(flags, expected);
        let (flags, _) = all("--send --proxy off click e1").unwrap();
        assert!(flags.send && !flags.local);
        assert_eq!(flags.proxy.as_deref(), Some("off"));
        for wrong in [
            "--dump --local a.test",
            "--dump a.test --local",
            "read --site a.test a.test",
            "click e1 --send",
            "click --send e1",
            "open a.test --proxy off",
            "type e1 x --local",
        ] {
            let error = task(wrong).unwrap_err();
            assert!(error.contains("before the command"), "{wrong}: {error}");
        }
        // This is only text.
        assert!(matches!(tab("type e1 -- --send"), Command::Type { text, .. } if text == "--send"));
    }

    #[test]
    fn commands_take_what_they_need() {
        let open = |tab| {
            let target = "a.test".into();
            Ok(Task::Open { target, tab })
        };
        assert_eq!(task("open a.test"), open(None));
        assert_eq!(task("open --tab 3 a.test"), open(Some(3)));
        let read = |tab, part, links| Command::Read { tab, part, links };
        assert_eq!(tab("read"), read(None, Part::Start, false));
        assert_eq!(
            tab("read --tab 2 --links"),
            read(Some(2), Part::Start, true)
        );
        assert_eq!(tab("read --from 60"), read(None, Part::From(60), false));
        assert_eq!(tab("read --all"), read(None, Part::All, false));
        for mark in ["e12", "[e12]", "E12"] {
            let click = Command::Click {
                mark: 12,
                tab: None,
            };
            assert_eq!(tab(&format!("click {mark}")), click);
        }
        let typed = Command::Type {
            mark: 5,
            text: "abc".into(),
            enter: true,
            tab: None,
        };
        assert_eq!(tab("type e5 abc --enter"), typed);
        assert_eq!(tab("type --enter e5 abc"), typed);
        let scroll = |to| Command::Scroll { to, tab: None };
        assert_eq!(tab("scroll"), scroll(Scroll::Down));
        assert_eq!(tab("scroll up"), scroll(Scroll::Up));
        assert_eq!(tab("scroll e7"), scroll(Scroll::To(7)));
        let shot = Command::Shot {
            file: Some("a.png".into()),
            is_full: true,
            tab: Some(1),
        };
        assert_eq!(tab("shot a.png --full --tab 1"), shot);
        assert_eq!(tab("back"), Command::Back(None));
        assert_eq!(tab("tabs"), Command::List);
        assert_eq!(tab("close"), Command::Close(None));
        assert_eq!(tab("close --all"), Command::CloseAll);
    }

    #[test]
    fn mistakes_are_not_guessed_at() {
        for wrong in [
            "",
            "--dump",
            "--dump --links",
            "--dump a.test b.test",
            "--dump --json a.test",
            "--site --dump a.test",
            "--site http://a.test --dump a.test",
            "--site a.test:80 --dump a.test",
            "--local",
            "--local a.test",
            "--send a.test",
            "--links a.test",
            "--local --version",
            "--nope",
            "a.test b.test",
            "a.test --dump",
            "--proxy",
            "open",
            "open a.test b.test",
            "read a.test --all",
            "read --all --from 3",
            "read --from x",
            "read --tab",
            "click",
            "click next",
            "click e",
            "click 12",
            "click [3]",
            "click e1 e2",
            "click e1 --enter",
            "type e1",
            "type e1 two words",
            "select e1",
            "scroll sideways",
            "shot a.png b.png",
            "tabs --tab 1",
            "close --all --tab 1",
        ] {
            assert!(task(wrong).is_err(), "{wrong}");
        }
        for wrong in [
            "--proxy=http://me:secret@a.test read b.test",
            "--proxy:http://me:secret@a.test read b.test",
            "-proxy=http://me:secret@a.test read b.test",
            "-proxy http://me:secret@a.test read b.test",
            "read b.test --proxy=http://me:secret@a.test",
            "read b.test --prox=http://me:secret@a.test",
            "read b.test -proxy=http://me:secret@a.test",
            "read -proxy=http://me:secret@a.test",
            "click -proxy=http://me:secret@a.test",
            "read b.test http://me:secret@a.test",
        ] {
            let error = task(wrong).unwrap_err();
            assert!(!error.contains("secret"), "{wrong}: {error}");
        }
        let flag = "--proxy http://me:secret@a.test";
        for args in [&[flag, "read", "b.test"][..], &["read", "b.test", flag]] {
            let error = parse(args.iter().map(OsString::from)).unwrap_err();
            assert!(error.contains("two arguments") && !error.contains("secret"));
        }
        // This is a number.
        assert!(matches!(tab("type e1 -5"), Command::Type { text, .. } if text == "-5"));
        assert_eq!(task("a.test"), Ok(Task::Window("a.test".into())));
        assert_eq!(task("./read"), Ok(Task::Window("./read".into())));
        assert_eq!(task("--version"), Ok(Task::Version));
        let (flags, _) = all("--proxy socks5h://127.0.0.1:9050 a.test").unwrap();
        assert!(flags.proxy.is_some());
    }

    #[test]
    fn short_addresses_are_completed() {
        let address = |text| web_address(text).map(String::from).unwrap_or_default();
        assert_eq!(address("example.com"), "https://example.com/");
        assert_eq!(address("example.com/a.html"), "https://example.com/a.html");
        assert_eq!(address("http://example.com"), "http://example.com/");
        assert_eq!(address("localhost:8000"), "http://localhost:8000/");
        assert_eq!(address("127.0.0.1/a"), "http://127.0.0.1/a");
        assert_eq!(address("docs.rs"), "https://docs.rs/");
        assert_eq!(address("docs.rs/a.md#b"), "https://docs.rs/a.md#b");
        assert_eq!(address("https://readme.md"), "https://readme.md/");
        for file in [
            "page.html",
            "page",
            r"C:\a\page.html",
            r"a.b\c",
            "README.md",
            "data.json",
            "/srv.data/secret",
            "./a.test",
            "../a.test/b",
            "//a.test",
            "README.md#usage",
            "README.md:10",
            "notes.txt?x",
            "javascript:x.y",
        ] {
            assert_eq!(address(file), "", "{file}");
        }
    }
}
