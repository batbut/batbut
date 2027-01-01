use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use batbut::cache::Cache;
use batbut::dump::{self, Options, Outcome};
use batbut::net::{Client, Reach};
use batbut::{text, window};
use url::{Host, Url};

const USAGE: &str = "\
Usage: batbut <address or file>
       batbut [--local] [--site NAME]... --dump [--links] <address or file>
       batbut --version

  --dump    print the page as text instead of opening a window
  --links   number the links, and list where they lead
  --local   allow files, this computer and its network
  --site    only allow pages from this server; can be repeated";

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
    Open(OsString),
    Dump {
        target: OsString,
        links: bool,
        reach: Reach,
    },
}

fn main() -> ExitCode {
    let task = match parse(std::env::args_os().skip(1)) {
        Ok(task) => task,
        Err(problem) => {
            say(&format!("batbut: {problem}\n{USAGE}"));
            return MISUSED.into();
        }
    };
    match task {
        Task::Version => print(&format!("batbut {VERSION}")),
        Task::Help => print(USAGE),
        Task::Open(target) => match show(&target) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                say(&format!("batbut: {}: {error}", target.display()));
                FAILED.into()
            }
        },
        Task::Dump {
            target,
            links,
            reach,
        } => match dump(&target, links, reach) {
            Ok(Outcome::Readable) => ExitCode::SUCCESS,
            Ok(Outcome::Failed) => FAILED.into(),
            Ok(Outcome::NeedsScript) => NEEDS_SCRIPT.into(),
            Err(error) => {
                let target = target.to_string_lossy();
                say(&format!("batbut: {}: {error}", text::visible(&target)));
                FAILED.into()
            }
        },
    }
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

/// What a person allows comes before `--dump`, and what to read after it. So a
/// person can allow an AI to run everything that starts with `batbut --dump`, and
/// that does not let it into their network.
fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Task, String> {
    let mut reach = Reach {
        local: false,
        sites: Vec::new(),
    };
    let mut links = false;
    let first = loop {
        let arg = args.next().ok_or("an address or file is missing")?;
        match arg.to_str() {
            Some("--local") => reach.local = true,
            Some("--links") => links = true,
            Some("--site") => {
                let name = args.next().ok_or("--site needs the name of a server")?;
                let host = name.to_str().and_then(|name| Host::parse(name).ok());
                let host = host.ok_or("--site needs the name of a server, such as example.com")?;
                reach.sites.push(host.to_string());
            }
            _ => break arg,
        }
    };

    let is_limited = reach.local || !reach.sites.is_empty();
    let task = match first.to_str() {
        Some("--dump") => {
            let mut target = None;
            for arg in args.by_ref() {
                match arg.to_str() {
                    Some("--links") => links = true,
                    Some(flag @ ("--local" | "--site")) => {
                        return Err(format!("{flag} has to come before --dump"));
                    }
                    Some(flag) if flag.starts_with('-') => {
                        return Err(format!("{} is unknown", text::visible(flag)));
                    }
                    _ if target.is_some() => return Err("only one address is possible".into()),
                    _ => target = Some(arg),
                }
            }
            Task::Dump {
                target: target.ok_or("an address or file is missing")?,
                links,
                reach,
            }
        }
        _ if is_limited => return Err("--local and --site only work with --dump".into()),
        _ if links => return Err("--links only works with --dump".into()),
        Some("--help" | "-h") => Task::Help,
        Some("--version" | "-V") => Task::Version,
        Some(flag) if flag.starts_with('-') => {
            return Err(format!("{} is unknown", text::visible(flag)));
        }
        _ => Task::Open(first),
    };
    match args.next() {
        Some(_) => Err("only one address is possible".into()),
        None => Ok(task),
    }
}

/// Without a cache everything still works, only slower.
fn cache() -> Option<Cache> {
    Cache::default_folder().and_then(|folder| Cache::open(folder, CACHE_SIZE).ok())
}

/// The address tells the owners of sites who is visiting them.
fn user_agent() -> String {
    format!("batbut/{VERSION} (+{})", env!("CARGO_PKG_HOMEPAGE"))
}

fn show(target: &OsStr) -> Result<(), Box<dyn Error>> {
    let url = find(target)?;
    window::open(url, Client::new(&user_agent(), cache()))
}

fn dump(target: &OsStr, links: bool, reach: Reach) -> Result<Outcome, Box<dyn Error>> {
    let url = if reach.local {
        find(target)?
    } else {
        // Looking for a file can reach another computer, but not if it is just a
        // name. `main.rs` could also be a website, and not the one that is meant.
        let text = target.to_str();
        if text.is_some_and(is_here) {
            return Err(
                "there is a file or folder with this name here, which needs --local \
                 before --dump. For a website, start with https://"
                    .into(),
            );
        }
        text.and_then(web_address)
            .ok_or("this is not an address on the web, and files need --local before --dump")?
    };
    let client = Client::for_reading(&user_agent(), cache(), reach);
    let output = io::stdout();
    let options = Options {
        links,
        width: output.is_terminal().then_some(TERMINAL_WIDTH),
    };
    let outcome = dump::dump(url, client, options, &mut output.lock(), &mut io::stderr());
    Ok(outcome)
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

    fn task(args: &str) -> Result<Task, String> {
        parse(args.split_whitespace().map(OsString::from))
    }

    fn dumped(local: bool, sites: &[&str], links: bool) -> Result<Task, String> {
        Ok(Task::Dump {
            target: "a.test".into(),
            links,
            reach: Reach {
                local,
                sites: sites.iter().map(|&site| site.into()).collect(),
            },
        })
    }

    #[test]
    fn what_a_person_allows_comes_first() {
        assert_eq!(task("--dump a.test"), dumped(false, &[], false));
        assert_eq!(task("--dump --links a.test"), dumped(false, &[], true));
        assert_eq!(task("--dump a.test --links"), dumped(false, &[], true));
        assert_eq!(task("--links --dump a.test"), dumped(false, &[], true));
        assert_eq!(task("--local --dump a.test"), dumped(true, &[], false));
        let sites = "--site B.test --site 127.0.0.1 --dump a.test";
        let expected = dumped(false, &["b.test", "127.0.0.1"], false);
        assert_eq!(task(sites), expected);
        for wrong in [
            "--dump --local a.test",
            "--dump a.test --local",
            "--dump --site a.test a.test",
        ] {
            let error = task(wrong).unwrap_err();
            assert!(error.contains("before --dump"), "{wrong}: {error}");
        }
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
            "--links a.test",
            "--local --version",
            "--nope",
            "a.test b.test",
            "a.test --dump",
        ] {
            assert!(task(wrong).is_err(), "{wrong}");
        }
        assert_eq!(task("a.test"), Ok(Task::Open("a.test".into())));
        assert_eq!(task("--version"), Ok(Task::Version));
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
