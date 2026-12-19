//! Checks the shipped systemd user unit and the README's daemon start-up section (R-DMN-6).
//! No display, i3 or systemd is needed: the files are read as text.

const UNIT: &str = include_str!("../../../dist/systemd/crabrandr.service");
const README: &str = include_str!("../../../README.md");

/// The value of `key` in the `[section]` of a unit file, if set.
fn setting<'a>(unit: &'a str, section: &str, key: &str) -> Option<&'a str> {
    let mut in_section = false;
    for line in unit.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == format!("[{section}]");
        } else if in_section
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
        {
            return Some(value.trim());
        }
    }
    None
}

#[test]
fn unit_runs_the_daemon_in_the_foreground() {
    assert_eq!(
        setting(UNIT, "Service", "ExecStart"),
        Some("/usr/bin/crabrandr daemon")
    );
    assert_eq!(setting(UNIT, "Service", "Type"), Some("simple"));
}

#[test]
fn unit_only_starts_in_a_graphical_session() {
    assert_eq!(
        setting(UNIT, "Unit", "ConditionEnvironment"),
        Some("DISPLAY")
    );
}

#[test]
fn unit_keeps_retrying_while_x_is_not_up() {
    assert_eq!(setting(UNIT, "Service", "Restart"), Some("on-failure"));
    assert_eq!(setting(UNIT, "Unit", "StartLimitIntervalSec"), Some("0"));
    assert!(setting(UNIT, "Service", "RestartSec").is_some());
}

#[test]
fn unit_is_wanted_by_the_graphical_session() {
    assert_eq!(
        setting(UNIT, "Install", "WantedBy"),
        Some("graphical-session.target")
    );
}

#[test]
fn unit_does_not_hardcode_user_or_host_paths() {
    for line in UNIT.lines() {
        assert!(!line.contains("/home/"), "home path in unit: {line}");
        assert!(!line.contains("DISPLAY="), "fixed DISPLAY in unit: {line}");
    }
}

#[test]
fn readme_documents_both_start_routes() {
    assert!(README.contains("systemctl --user import-environment DISPLAY XAUTHORITY"));
    assert!(README.contains("exec --no-startup-id crabrandr daemon"));
    assert!(README.contains("dist/systemd/crabrandr.service"));
    assert!(README.contains("### Recommended: systemd user unit"));
}
