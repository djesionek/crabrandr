//! The `crabrandr` binary as a real process, for what only shows there: the error line
//! `main` prints. No display, no i3, no network.

use std::process::Command;

#[test]
fn without_a_display_the_cli_says_why_once() {
    let home = std::env::temp_dir().join(format!("crabrandr-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_crabrandr"))
        .arg("status")
        .env_remove("DISPLAY")
        .env_remove("XDG_RUNTIME_DIR")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_STATE_HOME", &home)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&home);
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
