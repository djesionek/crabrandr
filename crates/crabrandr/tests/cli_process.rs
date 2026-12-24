//! The `crabrandr` binary as a real process, for what only shows there: the error line
//! `main` prints. No display, no i3, no network.

use std::{
    io::{Read as _, Write as _},
    net::TcpListener,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
};

/// A directory of the test's own, removed when the test ends, failed or not.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-cli-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `crabrandr` alone in a directory of the build, as installed. A hard link: copying it
/// would hold a descriptor another test's child inherits, and running it could then fail.
fn installed(name: &str) -> (TempDir, PathBuf) {
    let dir = TempDir(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id())),
    );
    std::fs::create_dir_all(&dir.0).unwrap();
    let binary = dir.0.join("crabrandr");
    std::fs::hard_link(env!("CARGO_BIN_EXE_crabrandr"), &binary).unwrap();
    (dir, binary)
}

#[test]
fn chooser_becomes_the_graphical_program_beside_it() {
    let (dir, binary) = installed("chooser-beside");
    // In the place of `crabrandr-gui` a shell: it runs the file named `chooser`.
    std::os::unix::fs::symlink("/bin/sh", dir.0.join("crabrandr-gui")).unwrap();
    std::fs::write(dir.0.join("chooser"), "echo opened; exit 7\n").unwrap();
    let output = Command::new(binary)
        .arg("chooser")
        .current_dir(&dir.0)
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"opened\n");
    assert_eq!(output.stderr, b"");
}

#[test]
fn chooser_without_the_graphical_program_says_so() {
    let (dir, binary) = installed("chooser-missing");
    let output = Command::new(binary)
        .arg("chooser")
        .env_clear()
        .env("PATH", &dir.0)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("crabrandr: cannot start crabrandr-gui: ")
            && stderr.lines().count() == 1,
        "{stderr}"
    );
}

#[test]
fn without_a_display_the_cli_says_why_once() {
    let tmp = TempDir::new();
    let home = &tmp.0;
    let output = Command::new(env!("CARGO_BIN_EXE_crabrandr"))
        .arg("status")
        .env_remove("DISPLAY")
        .env_remove("XDG_RUNTIME_DIR")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_STATE_HOME", home)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let line = stderr.trim_end();
    let reason = line.rsplit(": ").next().unwrap();
    assert!(
        line.starts_with("crabrandr: cannot connect to the X server: ")
            && line.matches("cannot connect to the X server").count() == 1
            && line.matches(reason).count() == 1,
        "{stderr}"
    );
}

/// An X server on the loopback that refuses one client, with a reason ending in a
/// newline, as a real one does without the right cookie. Returns the `DISPLAY` for it.
///
/// Over TCP: for a socket path in `DISPLAY`, x11rb connects to the socket of display 0.
fn refusing_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The display number is the port above 6000.
    let display = listener.local_addr().unwrap().port() - 6000;
    std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client.read_exact(&mut [0; 12]).unwrap();
        let reason = b"No cookie\n\0\0";
        let mut reply = vec![0, 10];
        for field in [11u16, 0, 3] {
            reply.extend(field.to_ne_bytes());
        }
        reply.extend(reason);
        client.write_all(&reply).unwrap();
    });
    format!("127.0.0.1:{display}")
}

#[test]
fn a_refused_connection_is_one_line() {
    let tmp = TempDir::new();
    for args in [&["debug", "dump"][..], &["status"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_crabrandr"))
            .args(args)
            .current_dir(&tmp.0)
            .env_clear()
            .env("HOME", &tmp.0)
            .env("DISPLAY", refusing_server())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("No cookie"), "{args:?}: {stderr}");
        assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
    }
}

/// A socket path that cannot exist, as nothing is below `/dev/null`: no display can be
/// opened for it, even by a program that does not refuse it (R-X11-6).
const SOCKET_PATH: &str = "/dev/null/no-x-server:0";

#[test]
fn a_socket_path_as_the_display_is_refused_by_name() {
    assert!(!std::path::Path::new(SOCKET_PATH).exists());
    let tmp = TempDir::new();
    for args in [&["debug", "dump"][..], &["status"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_crabrandr"))
            .args(args)
            .current_dir(&tmp.0)
            .env_clear()
            .env("HOME", &tmp.0)
            .env("DISPLAY", SOCKET_PATH)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("{SOCKET_PATH:?} is a socket path")),
            "{args:?}: {stderr}"
        );
        assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
    }
}

/// Runs `crabrandr` with `args` in a home of its own, without a display.
fn without_display(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_crabrandr"))
        .args(args)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .output()
        .unwrap()
}

#[test]
fn debug_dump_is_in_the_help() {
    let tmp = TempDir::new();
    for (args, named) in [(&["--help"][..], "debug"), (&["debug", "--help"], "dump")] {
        let output = without_display(&tmp.0, args);
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout
                .lines()
                .any(|line| line.split_whitespace().next() == Some(named)),
            "{stdout}"
        );
    }
    // `--json` is not offered where it is not taken.
    for args in [&["debug", "--help"][..], &["debug", "dump", "--help"]] {
        let stdout = String::from_utf8(without_display(&tmp.0, args).stdout).unwrap();
        assert!(!stdout.contains("--json"), "{stdout}");
    }
}

#[test]
fn a_debug_dump_usage_error_exits_2() {
    let tmp = TempDir::new();
    for args in [
        &["debug"][..],
        &["debug", "dump", "--bogus"],
        &["debug", "dump", "-o"],
        &["debug", "dump", "--json"],
        &["debug", "--json", "dump"],
        &["--json", "debug", "dump"],
    ] {
        let output = without_display(&tmp.0, args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(output.stdout, b"", "{args:?}");
    }
    assert!(!tmp.0.join("crabrandr-dump.json").exists());
}

#[test]
fn a_debug_dump_failure_is_one_line_and_reads_no_configuration() {
    let tmp = TempDir::new();
    let config = tmp.0.join(".config/crabrandr");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), "not toml [").unwrap();
    let output = without_display(&tmp.0, &["debug", "dump"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("crabrandr: cannot connect to the X server")
            && stderr.lines().count() == 1,
        "{stderr}"
    );
}

/// `--json` is one global flag; its help says what it does, and names the two commands that
/// take it without effect (R-CLI-1). Clap wraps the help, so the words are compared joined.
#[test]
fn the_json_help_names_the_commands_that_ignore_it() {
    let tmp = TempDir::new();
    for args in [
        &["status", "--help"][..],
        &["daemon", "--help"],
        &["chooser", "--help"],
    ] {
        let stdout = String::from_utf8(without_display(&tmp.0, args).stdout).unwrap();
        let text = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            text.contains(
                "Print machine-readable JSON instead of text; `daemon` and `chooser` ignore it"
            ),
            "{args:?}: {stdout}"
        );
    }
}

/// `chooser` takes `--json` and ignores it: the flag is no usage error (R-CLI-1). `PATH` is
/// empty, so no popup can open; the failure is the one the chooser gives without the GUI.
#[test]
fn chooser_accepts_json_without_effect() {
    let (dir, binary) = installed("chooser-json");
    let output = Command::new(binary)
        .args(["chooser", "--json"])
        .env_clear()
        .env("PATH", &dir.0)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(
        stderr.starts_with("crabrandr: cannot start crabrandr-gui: ")
            && stderr.lines().count() == 1,
        "{stderr}"
    );
}

#[test]
fn daemon_accepts_json_without_effect() {
    let tmp = TempDir::new();
    let output = without_display(&tmp.0, &["daemon", "--json", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(!String::from_utf8(output.stdout).unwrap().is_empty());
}
