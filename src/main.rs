use std::process::ExitCode;

const USAGE: &str = "Usage: batbut --version";

/// Release builds get the tagged version from CI; other builds use Cargo.toml.
const VERSION: &str = match option_env!("BATBUT_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("batbut {VERSION}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}
