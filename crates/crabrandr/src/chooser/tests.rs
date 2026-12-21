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

#[test]
fn only_a_service_of_the_users_systemd_starts_it_in_a_scope() {
    let service = "0::/user.slice/user-7.slice/user@7.service/app.slice/crabrandr.service\n";
    assert!(in_user_service(service));
    let hybrid = "4:cpu:/\n1:name=systemd:/user.slice/user@7.service/app.slice/x.service\n";
    assert!(in_user_service(hybrid));
    for other in [
        // Started by i3 in the login session, or from a terminal.
        "0::/user.slice/user-7.slice/session-2.scope",
        "0::/user.slice/user-7.slice/user@7.service/app.slice/app-term.scope",
        // A system service has no user systemd to ask.
        "0::/system.slice/runner.service",
        "",
    ] {
        assert!(!in_user_service(other), "{other}");
    }

    // `sh` stands for `systemd-run`: a file that is there and runs.
    let path = OsStr::new("/bin");
    assert!(find_program(Path::new("sh"), Some(path)).is_some());
    assert!(find_program(Path::new("/bin/sh"), None).is_some());
    assert!(find_program(Path::new("no-such-program"), Some(path)).is_none());
    assert!(wrapper_for(service, Some(OsStr::new("/nonexistent"))).is_empty());
    assert!(wrapper_for("0::/user.slice/session-2.scope", Some(path)).is_empty());

    // What the daemon opens, with a `systemd-run` to be found: this test's own program.
    let me = std::env::current_exe().unwrap();
    let dir = me
        .parent()
        .unwrap()
        .join(format!("scope-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let link = dir.join("systemd-run");
    std::os::unix::fs::symlink(&me, &link).unwrap();
    let chooser = SystemChooser::installed(service, Some(dir.as_os_str()), Some(":0".into()));
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(chooser.wrapper, SCOPE.map(OsString::from));
}

#[test]
fn the_tray_is_started_on_the_display_only_when_it_is_enabled() {
    let start = |enabled, display: Option<&str>| {
        tray_command(enabled, "crabrandr-gui".into(), display.map(Into::into))
    };
    let command = start(true, Some(":7")).unwrap();
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["tray"]);
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "DISPLAY" && value == Some(":7".as_ref()))
    );
    assert!(start(false, Some(":7")).is_none());
    assert!(start(true, None).is_none());
    assert!(start(true, Some("")).is_none());
}
