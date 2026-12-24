//! The `crabrandr` binary as a real process, for what only shows there: the error line
//! `main` prints. No display, no i3, no network.

use std::{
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
