//! The binary without a display it can open.
//!
//! It gets an empty environment, so no display variable is inherited and no window can
//! open, whatever runs the tests.

use std::process::{Command, Output};

fn run(display: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr-gui"));
    command.env_clear();
    if let Some(display) = display {
        command.env("DISPLAY", display);
    }
    command.output().unwrap()
}

fn assert_refused(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("crabrandr-gui: cannot open the X display: "),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

#[test]
fn without_a_display_variable_it_says_why_and_fails() {
    assert_refused(&run(None));
}

#[test]
fn with_an_unreachable_display_it_says_why_and_fails() {
    // A socket path that cannot exist: nothing below /dev/null can be created.
    assert_refused(&run(Some("/dev/null/no-x-server:0")));
}

#[test]
fn the_chooser_without_a_display_says_why_and_fails() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr-gui"));
    command.env_clear().arg("chooser");
    assert_refused(&command.output().unwrap());
}

#[test]
fn unknown_arguments_are_refused() {
    for args in [&["editr"][..], &["chooser", "extra"]] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr-gui"));
        let output = command.env_clear().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "usage: crabrandr-gui [--scale <factor>] [chooser|tray]\n"
        );
    }
}

#[test]
fn a_bad_scale_is_refused_before_anything_else() {
    for args in [
        &["--scale", "huge", "chooser"][..],
        &["--scale=0"],
        &["--scale"],
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr-gui"));
        let output = command.env_clear().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with("crabrandr-gui: "), "{stderr}");
        assert!(stderr.contains("scale"), "{stderr}");
    }
}

/// `crabrandr-gui tray` with `config` as its configuration.
fn tray(name: &str, config: &str) -> Output {
    let home = std::env::temp_dir().join(format!("cg-tray-{name}-{}", std::process::id()));
    std::fs::create_dir_all(home.join(".config/crabrandr")).unwrap();
    std::fs::write(home.join(".config/crabrandr/config.toml"), config).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_crabrandr-gui"));
    command.env_clear().env("HOME", &home).arg("tray");
    let output = command.output().unwrap();
    std::fs::remove_dir_all(home).unwrap();
    output
}

#[test]
fn a_disabled_tray_does_not_look_for_a_display() {
    let output = tray("off", "tray = false");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr, "");
}

#[test]
fn an_enabled_tray_without_a_display_says_why_and_fails() {
    let output = tray("on", "tray = true");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("crabrandr-gui: cannot connect to the X server: "),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}
