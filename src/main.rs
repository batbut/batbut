use std::error::Error;
use std::ffi::OsStr;
use std::fs::File;
use std::path::Path;
use std::process::ExitCode;

use batbut::cache::Cache;
use batbut::net::Client;
use batbut::window;
use url::{Host, Url};

const USAGE: &str = "Usage: batbut <address or file>\n       batbut --version";

/// On disk, in bytes.
const CACHE_SIZE: u64 = 100 << 20;

/// Release builds get the tagged version from CI; other builds use Cargo.toml.
const VERSION: &str = match option_env!("BATBUT_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(arg), None) = (args.next(), args.next()) else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };

    match arg.to_str() {
        Some("--version" | "-V") => {
            println!("batbut {VERSION}");
            ExitCode::SUCCESS
        }
        Some(flag) if flag.starts_with('-') => {
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
        _ => match show(&arg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("batbut: {}: {error}", arg.display());
                ExitCode::FAILURE
            }
        },
    }
}

fn show(target: &OsStr) -> Result<(), Box<dyn Error>> {
    let url = find(target)?;
    // Without a cache everything still works, only slower.
    let cache = Cache::default_folder().and_then(|folder| Cache::open(folder, CACHE_SIZE).ok());
    // The address tells the owners of sites who is visiting them.
    let user_agent = format!("batbut/{VERSION} (+{})", env!("CARGO_PKG_HOMEPAGE"));
    window::open(url, Client::new(&user_agent, cache))
}

/// Turns what the user typed into an address: a file if there is one, otherwise
/// something on the web.
fn find(target: &OsStr) -> Result<Url, Box<dyn Error>> {
    let error = match File::open(target) {
        Ok(_) => {
            let path = std::path::absolute(target)?;
            return Url::from_file_path(path).map_err(|()| "this path has no address".into());
        }
        Err(error) => error,
    };
    target.to_str().and_then(web_address).ok_or(error.into())
}

fn web_address(text: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(text)
        && matches!(url.scheme(), "http" | "https" | "file")
    {
        return Some(url);
    }

    let url = Url::parse(&format!("https://{text}")).ok()?;
    let is_file = Path::new(text).extension().is_some_and(|extension| {
        let known = [
            "htm", "html", "xhtml", "txt", "png", "jpg", "jpeg", "gif", "webp",
        ];
        known
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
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

    #[test]
    fn short_addresses_are_completed() {
        let address = |text| web_address(text).map(String::from).unwrap_or_default();
        assert_eq!(address("example.com"), "https://example.com/");
        assert_eq!(address("example.com/a.html"), "https://example.com/a.html");
        assert_eq!(address("http://example.com"), "http://example.com/");
        assert_eq!(address("localhost:8000"), "http://localhost:8000/");
        assert_eq!(address("127.0.0.1/a"), "http://127.0.0.1/a");
        for file in [
            "page.html",
            "page",
            r"C:\a\page.html",
            r"a.b\c",
            "javascript:x.y",
        ] {
            assert_eq!(address(file), "", "{file}");
        }
    }
}
