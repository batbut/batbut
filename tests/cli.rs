use std::process::Command;

fn batbut() -> Command {
    Command::new(env!("CARGO_BIN_EXE_batbut"))
}

#[test]
fn version_matches_cargo_toml() {
    let output = batbut().arg("--version").output().unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("batbut {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn unknown_argument_fails_with_usage() {
    let output = batbut().arg("--nope").output().unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr).unwrap().contains("Usage:"));
}

#[test]
fn missing_file_is_reported() {
    let output = batbut().arg("no-such-file.html").output().unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("no-such-file.html")
    );
}
