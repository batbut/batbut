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
fn files_can_be_printed_if_a_person_allows_it() {
    let page = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pages/article.html");
    let run = |args: &[&str]| {
        let output = batbut().args(args).arg(page).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (
            output.status.code(),
            text(output.stdout),
            text(output.stderr),
        )
    };
    let (code, output, messages) = run(&["--local", "--dump"]);
    assert_eq!(code, Some(0), "{messages}");
    assert!(output.starts_with("# batbut: engine browser ringan\n\nIni paragraf pertama."));
    assert!(output.ends_with("\nBaris kedua\n"));
    assert!(messages.contains("left out 26 hidden characters"));

    let (code, output, messages) = run(&["--dump"]);
    assert_eq!((code, &*output), (Some(1), ""));
    assert!(messages.contains("--local"));
    let (code, output, _) = run(&["--dump", "--local"]);
    assert_eq!((code, &*output), (Some(2), ""));

    // A file could have the name of a website.
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    for name in ["main.rs", "main.rs:12", "main.rs#a"] {
        let mut command = batbut();
        let output = command.args(["--dump", name]).current_dir(folder).output();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(1));
        let messages = String::from_utf8(output.stderr).unwrap();
        assert!(messages.contains("there is a file"), "{messages}");
    }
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

#[test]
fn files_of_all_kinds_are_told_apart() {
    let folder = std::env::temp_dir().join(format!("batbut-kinds-{}", std::process::id()));
    std::fs::create_dir_all(folder.join("file")).unwrap();
    let run = |name: &str, content: &[u8]| {
        let path = folder.join(name);
        std::fs::write(&path, content).unwrap();
        let mut command = batbut();
        // A folder with this name does not make an address something else.
        let address = url::Url::from_file_path(path).unwrap();
        let command = command.args(["--local", "--dump", address.as_str()]);
        let output = command.current_dir(&folder).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), text)
    };
    let old = run("old.txt", b"12\r34\r\n\r\n56\n");
    assert_eq!(old, (Some(0), "12\n34\n\n56\n".into()));
    assert_eq!(
        run("a", b"<pre>1&#13;2"),
        (Some(0), "```\n1 2\n```\n".into())
    );
    let pdf = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n1 0 obj";
    assert_eq!(run("a.pdf", pdf), (Some(1), String::new()));
    let link = "<a href='https://M\u{DC}NCHEN.de/'>x</a>".as_bytes();
    assert_eq!(run("b.html", link), (Some(0), "x\n".into()));
    std::fs::remove_dir_all(folder).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn text_that_cannot_be_written_is_an_error() {
    for flag in ["--help", "--version"] {
        let full = std::fs::File::options().write(true).open("/dev/full");
        let output = batbut().arg(flag).stdout(full.unwrap()).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let messages = String::from_utf8(output.stderr).unwrap();
        assert!(messages.contains("cannot be written"), "{messages}");
    }
}

#[test]
fn help_is_not_a_mistake() {
    for flag in ["--help", "-h"] {
        let output = batbut().arg(flag).output().unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout).unwrap().contains("Usage:"));
    }
}

#[test]
fn a_missing_file_in_a_folder_here_is_not_on_the_web() {
    for args in [&["--local", "--dump"][..], &["--dump"]] {
        let mut command = batbut();
        let command = command.args(args).arg("src/missing.html");
        let output = command.current_dir(env!("CARGO_MANIFEST_DIR")).output();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
    }
}
