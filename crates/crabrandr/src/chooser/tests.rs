//! How the daemon's chooser process is set up. The tests that run one are in
//! `tests/chooser_process.rs`, a process of their own: a fork beside the tests that take the
//! apply lock would hold it for an instant.

use std::ffi::OsStr;

use super::*;

#[test]
fn the_window_is_asked_for_on_x_not_on_wayland() {
    let chooser = SystemChooser::new("crabrandr-gui".into(), Vec::new(), Some(":5".into()));
    let command = chooser.command().unwrap();
    let env: Vec<_> = command.get_envs().collect();
    assert!(env.contains(&(OsStr::new("DISPLAY"), Some(OsStr::new(":5")))));
    assert!(env.contains(&(OsStr::new("WAYLAND_DISPLAY"), None)));
    assert!(env.contains(&(OsStr::new("WAYLAND_SOCKET"), None)));
}
