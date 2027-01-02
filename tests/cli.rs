use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::{fs, io, thread};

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

/// A home folder of its own, without what the user has set for proxies.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let name = format!("batbut-cli-{}-{name}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    fn batbut(&self) -> Command {
        let mut command = batbut();
        for name in ["HOME", "XDG_CACHE_HOME", "LOCALAPPDATA"] {
            command.env(name, &self.0);
        }
        for name in ["BATBUT", "HTTPS", "HTTP", "ALL", "NO"] {
            let name = format!("{name}_PROXY");
            command.env_remove(name.to_lowercase()).env_remove(name);
        }
        command
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Returns the exit code, what is on the page, and what batbut says.
fn run(command: &mut Command) -> (i32, String, String) {
    let output = command.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let code = output.status.code().unwrap();
    (code, text(output.stdout), text(output.stderr))
}

#[test]
fn nothing_goes_around_a_proxy() {
    let home = Home::new("proxy");
    // Takes connections and ends them.
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("socks5h://u:secret@{}", proxy.local_addr().unwrap());
    thread::spawn(move || {
        for stream in proxy.incoming().flatten() {
            let _ = io::copy(&mut io::Read::take(stream, 3), &mut io::sink());
        }
    });
    // Nobody can have registered this one.
    let site = "http://a.invalid/";
    for command in ["read", "open", "--dump"] {
        for name in ["BATBUT_PROXY", "ALL_PROXY", "https_proxy"] {
            let (code, page, said) = run(home.batbut().env(name, &address).args([command, site]));
            assert_eq!((code, &*page), (1, ""), "{said}");
            assert!(said.contains("the proxy socks5h://127.0.0.1:"), "{said}");
            assert!(!said.contains("secret"), "{said}");
        }
        let flag = ["--proxy", &address, command, site];
        assert!(
            run(home.batbut().args(flag))
                .2
                .contains("the proxy socks5h")
        );
        let flag = ["--proxy", "off", command, site];
        let (_, _, said) = run(home.batbut().env("ALL_PROXY", &address).args(flag));
        assert!(!said.contains("proxy"), "{said}");
    }
    for wrong in ["", "nonsense://a", "socks5h://", "http://a b"] {
        let (code, page, said) = run(home.batbut().args(["--proxy", wrong, "read", site]));
        assert_eq!((code, &*page), (1, ""));
        assert!(
            said.contains("--proxy has to be") || said.contains("--proxy can only"),
            "{said}"
        );
    }
    // One that cannot be read is still one that somebody wants.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let value = std::ffi::OsStr::from_bytes(b"socks5h://\xff:1");
        let (code, _, said) = run(home.batbut().env("HTTPS_PROXY", value).args(["read", site]));
        assert_eq!(code, 1);
        assert!(said.contains("HTTPS_PROXY has to be"), "{said}");
    }
    // Only what was opened without the proxy could have left something in the cache.
    let folder = home.0.join("batbut");
    let left = fs::read_dir(folder).map_or(0, |files| files.count());
    assert!(left <= 2, "{left}");
}

#[test]
fn pages_stay_open_between_commands() {
    let home = Home::new("tabs");
    let page = home.0.join("page.html");
    fs::create_dir_all(&home.0).unwrap();
    fs::write(
        &page,
        "<p>Say <input name=a aria-label=Word> <a href=#b>B</a>",
    )
    .unwrap();
    let local = |args: &[&str]| run(home.batbut().arg("--local").args(args));

    let (code, text, said) = local(&["open", page.to_str().unwrap()]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(text, "Say [e1 text \"Word\" = \"\"] B[e2]\n");
    assert_eq!(local(&["type", "e1", "two words"]).0, 0);
    let (_, text, _) = local(&["read"]);
    assert_eq!(text, "Say [e1 text \"Word\" = \"two words\"] B[e2]\n");
    let (code, text, said) = run(home.batbut().arg("read"));
    assert_eq!((code, &*text), (1, ""));
    assert!(said.contains("--local"), "{said}");
    assert!(run(home.batbut().arg("tabs")).1.starts_with("* 1 "));
    assert_eq!(run(home.batbut().args(["close", "--all"])).0, 0);
    assert_eq!(local(&["read"]).0, 1);
}

/// The instructions for AI have to be about the commands that there are.
#[test]
fn the_skill_only_has_commands_that_exist() {
    let home = Home::new("skill");
    // Git can write it with other ends of lines on Windows.
    let skill = include_str!("../skills/batbut/SKILL.md").replace("\r\n", "\n");
    let examples = skill.split("```sh\n").nth(1).unwrap();
    let examples = examples.split("```").next().unwrap();
    let mut count = 0;
    for line in examples.lines() {
        let line = line.split('#').next().unwrap();
        // Arguments in quotes are one.
        let words = line
            .split('"')
            .enumerate()
            .flat_map(|(i, part)| match i % 2 {
                0 => part.split_whitespace().collect(),
                _ => vec![part],
            });
        let words: Vec<&str> = words.collect();
        assert_eq!(words[0], "batbut");
        // Without tabs, and without a way to the internet, all of them fail. But those that
        // do not exist are mistakes.
        let mut command = home.batbut();
        command.env("BATBUT_PROXY", "socks5h://127.0.0.1:1");
        let (code, _, said) = run(command.args(&words[1..]));
        assert_ne!(code, 2, "{line}: {said}");
        count += 1;
    }
    assert!(count > 12, "{count}");
}
