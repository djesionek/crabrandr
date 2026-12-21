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
