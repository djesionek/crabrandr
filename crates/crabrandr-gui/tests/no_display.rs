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
