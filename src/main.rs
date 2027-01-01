use std::error::Error;
use std::ffi::OsStr;
use std::fs::File;
use std::process::ExitCode;

use batbut::{html, window};

const USAGE: &str = "Usage: batbut <file.html>\n       batbut --version";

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

fn show(path: &OsStr) -> Result<(), Box<dyn Error>> {
    let dom = html::parse(File::open(path)?)?;
    window::open(dom)
}
