//! Checks the shipped systemd user unit and the README's daemon start-up section (R-DMN-6).
//! No display, i3 or systemd is needed: the files are read as text. The unit is parsed into
//! (section, key, value) triples, so the assertions compare values, not substrings.

const UNIT: &str = include_str!("../../../dist/systemd/crabrandr.service");
const README: &str = include_str!("../../../README.md");

/// Every `key=value` line of a unit file, with the section it is in.
fn parse(unit: &str) -> Vec<(String, String, String)> {
    let mut section = String::new();
    let mut settings = Vec::new();
    for line in unit.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name.to_owned();
        } else if let Some((key, value)) = line.split_once('=') {
            settings.push((
                section.clone(),
                key.trim().to_owned(),
                value.trim().to_owned(),
            ));
        }
    }
    settings
}

/// The one value of `key` in `[section]`. Panics if it is missing or set twice.
fn value<'a>(settings: &'a [(String, String, String)], section: &str, key: &str) -> &'a str {
    let found: Vec<&str> = settings
        .iter()
        .filter(|(s, k, _)| s == section && k == key)
        .map(|(_, _, v)| v.as_str())
        .collect();
    match found[..] {
        [one] => one,
        _ => panic!("expected exactly one `{key}` in [{section}], found {found:?}"),
    }
}

#[test]
fn unit_runs_the_daemon_in_the_foreground() {
    let settings = parse(UNIT);
    assert_eq!(
        value(&settings, "Service", "ExecStart"),
        "/usr/bin/crabrandr daemon"
    );
    assert_eq!(value(&settings, "Service", "Type"), "simple");
}

#[test]
fn unit_only_starts_in_a_graphical_session() {
    let settings = parse(UNIT);
    assert_eq!(value(&settings, "Unit", "ConditionEnvironment"), "DISPLAY");
    assert_eq!(
        value(&settings, "Unit", "After"),
        "graphical-session.target"
    );
    assert_eq!(
        value(&settings, "Unit", "PartOf"),
        "graphical-session.target"
    );
}

#[test]
fn unit_restarts_after_a_crash_but_only_a_finite_number_of_times() {
    let settings = parse(UNIT);
    assert_eq!(value(&settings, "Service", "Restart"), "on-failure");
    assert_eq!(value(&settings, "Service", "RestartSec"), "2");
    assert_eq!(value(&settings, "Unit", "StartLimitIntervalSec"), "60");
    assert_eq!(value(&settings, "Unit", "StartLimitBurst"), "5");
}

#[test]
fn a_second_daemon_is_not_restarted_and_not_reported_as_failed() {
    let settings = parse(UNIT);
    let codes = format!(
        "{} {}",
        crabrandr::daemon::EXIT_ALREADY_RUNNING,
        crabrandr::daemon::EXIT_BAD_CONFIG
    );
    assert_eq!(
        value(&settings, "Service", "RestartPreventExitStatus"),
        codes
    );
    assert_eq!(
        value(&settings, "Service", "SuccessExitStatus"),
        crabrandr::daemon::EXIT_ALREADY_RUNNING.to_string()
    );
}

#[test]
fn unit_gives_a_stopping_daemon_longer_than_it_waits_for_an_apply() {
    let settings = parse(UNIT);
    let stop: u64 = value(&settings, "Service", "TimeoutStopSec")
        .parse()
        .expect("TimeoutStopSec in seconds");
    assert!(stop > crabrandr::daemon::SHUTDOWN_WAIT.as_secs(), "{stop}");
}

#[test]
fn unit_is_wanted_by_the_graphical_session() {
    let settings = parse(UNIT);
    assert_eq!(
        value(&settings, "Install", "WantedBy"),
        "graphical-session.target"
    );
}

#[test]
fn unit_sets_no_environment_and_no_user_or_host_paths() {
    let settings = parse(UNIT);
    assert!(
        !settings
            .iter()
            .any(|(_, k, _)| k == "Environment" || k == "EnvironmentFile"),
        "the unit must take DISPLAY and XAUTHORITY from the manager, not set them"
    );
    for (section, key, v) in &settings {
        assert!(
            !v.starts_with("/home/"),
            "[{section}] {key}={v} is a home path"
        );
    }
}

#[test]
fn readme_documents_both_start_routes_and_the_session_end() {
    assert!(README.contains("### Recommended: systemd user unit"));
    assert!(README.contains("systemctl --user enable crabrandr.service"));
    assert!(README.contains("systemctl --user import-environment DISPLAY XAUTHORITY"));
    assert!(README.contains("exec --no-startup-id crabrandr daemon"));
    assert!(README.contains("dist/systemd/crabrandr.service"));
    assert!(README.contains("refuses to start"));
    assert!(README.contains("lingering"));
}
