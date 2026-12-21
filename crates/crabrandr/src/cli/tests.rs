use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use crabrandr_core::{
    backend::fake::FakeDisplay,
    lid::{LidReading, LidState},
    model::{
        Connection, ConnectorName, Edid, Fingerprint, Hooks, Layout, Mode, MonitorId, Output,
        OutputConfig, OutputSettings, Position, Profile, Reflection, RefreshRate, Rotation, Scale,
    },
    store::{ProfileStore, UnboundLayout},
};
use serde_json::Value;

use super::*;
use crabrandr_core::config::Config;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crabrandr-cli-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A valid EDID base block whose bytes differ per `seed`.
fn edid(seed: u8) -> Edid {
    let mut b = vec![0u8; 128];
    b[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    // Manufacturer "DEL".
    b[8] = 0x10;
    b[9] = 0xac;
    b[12] = seed;
    Edid::new(b)
}

const OPEN: Option<LidReading> = Some(LidReading::Lid(LidState::Open));

fn mode() -> Mode {
    Mode {
        width: 1920,
        height: 1080,
        refresh: RefreshRate::from_millihertz(60_000),
        interlaced: false,
    }
}

fn output(connector: &str, edid: Option<Edid>, x: i32, primary: bool) -> Output {
    Output {
        connector: ConnectorName::new(connector),
        connection: Connection::Connected,
        modes: vec![mode()],
        preferred_mode: Some(mode()),
        current: OutputConfig::Enabled(OutputSettings {
            mode: mode().into(),
            position: Position { x, y: 0 },
            rotation: Default::default(),
            reflection: Default::default(),
            scale: Default::default(),
            primary,
        }),
        edid,
    }
}

fn desk() -> FakeDisplay {
    FakeDisplay::new([
        output("eDP-1", Some(edid(1)), 0, true),
        output("DP-2", Some(edid(2)), 1920, false),
        Output {
            connection: Connection::Disconnected,
            current: OutputConfig::Disabled,
            edid: None,
            ..output("HDMI-1", None, 0, false)
        },
    ])
}

fn run_cli(
    args: &[&str],
    display: &FakeDisplay,
    root: &std::path::Path,
    lid: Option<LidReading>,
) -> (anyhow::Result<()>, String) {
    run_cli_with_socket(args, display, root, lid, None)
}

fn run_cli_with_socket(
    args: &[&str],
    display: &FakeDisplay,
    root: &std::path::Path,
    lid: Option<LidReading>,
    socket: Option<&std::path::Path>,
) -> (anyhow::Result<()>, String) {
    let cli =
        Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied())).unwrap();
    let mut backend = display.backend();
    let state = root.join("state");
    let mut env = Env {
        backend: &mut backend,
        store_root: root,
        state_dir: Some(&state),
        auto_save: true,
        lid,
        lid_aware: true,
        socket,
        hooks: Config::default().hooks,
        hook_runner: None,
    };
    let mut out = Vec::new();
    let result = run(&cli, &mut env, &mut out);
    (result, String::from_utf8(out).unwrap())
}

fn json(args: &[&str], display: &FakeDisplay, root: &std::path::Path) -> Value {
    let (result, out) = run_cli(args, display, root, OPEN);
    result.unwrap();
    serde_json::from_str(&out).unwrap()
}

fn layout_of(ids: &[MonitorId]) -> Layout {
    Layout {
        outputs: ids
            .iter()
            .map(|id| (id.clone(), OutputConfig::Disabled))
            .collect(),
    }
}

/// The fingerprint of the current setup, as `status --json` reports it.
fn current_fingerprint(display: &FakeDisplay, root: &std::path::Path) -> String {
    json(&["status", "--json"], display, root)["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn save_profile(root: &std::path::Path, name: &str, fingerprint: &str) {
    let store = ProfileStore::new(root);
    store
        .profiles()
        .create(Profile {
            name: name.to_owned(),
            fingerprint: Fingerprint::new(fingerprint),
            layout: layout_of(&[MonitorId::Internal]),
            hooks: Hooks::default(),
        })
        .unwrap();
}

#[test]
fn status_reports_the_setup_without_a_profile() {
    let tmp = TempDir::new();
    let v = json(&["status", "--json"], &desk(), &tmp.0);
    assert_eq!(v["fingerprint"].as_str().unwrap().len(), 64);
    assert_eq!(v["lid"], "open");
    assert_eq!(v["profile"], Value::Null);
    assert_eq!(v["connector_dependent"], false);
    let monitors = v["monitors"].as_array().unwrap();
    // The disconnected output is not a monitor.
    assert_eq!(monitors.len(), 2);
    assert_eq!(monitors[0]["connector"], "DP-2");
    assert!(
        monitors[0]["monitor"]
            .as_str()
            .unwrap()
            .starts_with("edid:")
    );
    assert_eq!(monitors[0]["model"], Value::Null);
    assert_eq!(monitors[1]["connector"], "eDP-1");
    assert_eq!(monitors[1]["monitor"], "internal");
    assert_eq!(monitors[1]["output"]["enabled"], true);
    assert_eq!(monitors[1]["output"]["x"], 0);
}

#[test]
fn status_names_the_matching_profile() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    save_profile(&tmp.0, "desk", &fp);
    let v = json(&["status", "--json"], &display, &tmp.0);
    assert_eq!(v["profile"], "desk");

    let (result, text) = run_cli(&["status"], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(text.contains("Profile: desk"), "{text}");
    assert!(text.contains("eDP-1"), "{text}");
    assert!(text.contains("1920x1080@60.00 +1920+0"), "{text}");
}

#[test]
fn unknown_lid_is_reported_and_not_an_error() {
    let tmp = TempDir::new();
    let (result, text) = run_cli(&["status", "--json"], &desk(), &tmp.0, None);
    result.unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["lid"], "unknown");
    // Unknown counts as no lid for the fingerprint.
    let (_, none) = run_cli(
        &["status", "--json"],
        &desk(),
        &tmp.0,
        Some(LidReading::NoLid),
    );
    let none: Value = serde_json::from_str(&none).unwrap();
    assert_eq!(v["fingerprint"], none["fingerprint"]);
}

#[test]
fn list_marks_the_current_profile_and_separates_layouts() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    save_profile(&tmp.0, "desk", &fp);
    save_profile(&tmp.0, "away", &"0".repeat(64));
    ProfileStore::new(&tmp.0)
        .layouts()
        .create(UnboundLayout {
            name: "imported".to_owned(),
            layout: layout_of(&[MonitorId::Internal]),
        })
        .unwrap();

    let v = json(&["list", "--json"], &display, &tmp.0);
    assert_eq!(v["current_fingerprint"], fp.as_str());
    let profiles = v["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0]["name"], "away");
    assert_eq!(profiles[0]["current"], false);
    assert_eq!(profiles[1]["name"], "desk");
    assert_eq!(profiles[1]["current"], true);
    assert_eq!(profiles[1]["monitors"][0], "internal");
    let layouts = v["layouts"].as_array().unwrap();
    assert_eq!(layouts.len(), 1);
    assert_eq!(layouts[0]["name"], "imported");
    assert!(v["problems"].as_array().unwrap().is_empty());

    let (result, text) = run_cli(&["list"], &display, &tmp.0, OPEN);
    result.unwrap();
    assert!(text.contains("* desk"), "{text}");
    assert!(text.contains("  away"), "{text}");
    let (profiles, layouts) = text.split_once("Unbound layouts:").unwrap();
    assert!(!profiles.contains("imported"), "{text}");
    assert!(layouts.contains("imported"), "{text}");
}

#[test]
fn list_with_an_empty_store_is_not_an_error() {
    let tmp = TempDir::new();
    let v = json(&["list", "--json"], &desk(), &tmp.0);
    assert_eq!(v["profiles"], Value::Array(vec![]));
    assert_eq!(v["layouts"], Value::Array(vec![]));
}

#[test]
fn a_broken_profile_is_reported_and_hides_nothing() {
    let tmp = TempDir::new();
    save_profile(&tmp.0, "good", &"1".repeat(64));
    fs::write(tmp.0.join("profiles/bad.toml"), "this is not [valid").unwrap();
    let v = json(&["list", "--json"], &desk(), &tmp.0);
    assert_eq!(v["profiles"].as_array().unwrap().len(), 1);
    let problems = v["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0]["kind"], "profile");
    assert_eq!(problems[0]["name"], "bad");
    assert!(!problems[0]["error"].as_str().unwrap().contains('\n'));
}

#[test]
fn a_backend_failure_is_a_one_line_error() {
    let tmp = TempDir::new();
    let display = desk();
    let mut backend = display.backend();
    display.drop_connection();
    let cli = Cli::try_parse_from(["crabrandr", "status", "--json"]).unwrap();
    let state = tmp.0.join("state");
    let mut env = Env {
        backend: &mut backend,
        store_root: &tmp.0,
        state_dir: Some(&state),
        auto_save: true,
        lid: None,
        lid_aware: true,
        socket: None,
        hooks: Config::default().hooks,
        hook_runner: None,
    };
    let mut out = Vec::new();
    let error = run(&cli, &mut env, &mut out).unwrap_err();
    assert!(out.is_empty());
    let line = error_line(&error);
    assert!(line.starts_with("crabrandr: "), "{line}");
    assert!(!line.contains('\n'));
}

#[test]
fn status_recognises_the_internal_panel_by_connector_type() {
    let tmp = TempDir::new();
    let display = FakeDisplay::new([
        output("LVDS1", Some(edid(1)), 0, true),
        output("HDMI-A-1", Some(edid(2)), 1920, false),
        output("DSIX-1", Some(edid(3)), 3840, false),
    ]);
    let v = json(&["status", "--json"], &display, &tmp.0);
    let id = |connector: &str| {
        v["monitors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["connector"] == connector)
            .unwrap()["monitor"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(id("LVDS1"), "internal");
    assert!(id("HDMI-A-1").starts_with("edid:"));
    assert!(id("DSIX-1").starts_with("edid:"));
}

#[test]
fn status_counts_unreadable_profile_files() {
    let tmp = TempDir::new();
    save_profile(&tmp.0, "good", &"1".repeat(64));
    fs::write(tmp.0.join("profiles/bad.toml"), "not [valid").unwrap();
    let v = json(&["status", "--json"], &desk(), &tmp.0);
    assert_eq!(v["unreadable_profiles"], 1);
    let (result, text) = run_cli(&["status"], &desk(), &tmp.0, OPEN);
    result.unwrap();
    assert!(text.contains("1 unreadable profile file(s)"), "{text}");
    let clean = TempDir::new();
    let v = json(&["status", "--json"], &desk(), &clean.0);
    assert_eq!(v["unreadable_profiles"], 0);
}

#[test]
fn json_describes_an_output_with_cli_owned_fields() {
    let tmp = TempDir::new();
    let display = FakeDisplay::new([Output {
        current: OutputConfig::Enabled(OutputSettings {
            mode: Mode {
                interlaced: true,
                ..mode()
            }
            .into(),
            position: Position { x: -10, y: 20 },
            rotation: Rotation::Left,
            reflection: Reflection::Xy,
            scale: Scale::new(1.5, 2.0).unwrap(),
            primary: true,
        }),
        ..output("DP-1", Some(edid(1)), 0, true)
    }]);
    let v = json(&["status", "--json"], &display, &tmp.0);
    assert_eq!(
        v["monitors"][0]["output"],
        serde_json::json!({
            "enabled": true, "width": 1920, "height": 1080, "refresh_hz": 60.0,
            "interlaced": true, "x": -10, "y": 20, "rotation": "left",
            "reflection": "xy", "scale_x": 1.5, "scale_y": 2.0, "primary": true
        })
    );
    // A disabled output has only `enabled`.
    let off = FakeDisplay::new([Output {
        current: OutputConfig::Disabled,
        ..output("DP-1", Some(edid(1)), 0, false)
    }]);
    let v = json(&["status", "--json"], &off, &tmp.0);
    assert_eq!(
        v["monitors"][0]["output"],
        serde_json::json!({"enabled": false})
    );
}

#[test]
fn json_flag_works_before_and_after_the_command() {
    assert!(
        Cli::try_parse_from(["crabrandr", "--json", "list"])
            .unwrap()
            .json
    );
    assert!(
        Cli::try_parse_from(["crabrandr", "list", "--json"])
            .unwrap()
            .json
    );
    assert!(Cli::try_parse_from(["crabrandr", "frobnicate"]).is_err());
}

#[test]
fn status_and_list_agree_when_two_profiles_share_a_fingerprint() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    save_profile(&tmp.0, "zulu", &fp);
    save_profile(&tmp.0, "alpha", &fp);
    let status = json(&["status", "--json"], &display, &tmp.0);
    let list = json(&["list", "--json"], &display, &tmp.0);
    // Core's rule: the first in the name-sorted listing wins.
    assert_eq!(status["profile"], "alpha");
    let marked: Vec<_> = list["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["current"] == true)
        .map(|p| p["name"].clone())
        .collect();
    assert_eq!(marked, vec![Value::from("alpha")]);
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

/// The keys documented in `docs/CLI.md` under `heading`: the first column of the tables
/// that follow it, up to the next heading of the same or higher level.
fn documented_keys(heading: &str, table: usize) -> Vec<String> {
    let doc = include_str!("../../../../docs/CLI.md");
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("no {heading} in CLI.md"));
    let section = &doc[start + heading.len()..];
    let end = section.find("\n## ").unwrap_or(section.len());
    let tables: Vec<Vec<String>> = section[..end]
        .split("\n\n")
        .filter(|block| block.starts_with("| Field"))
        .map(|block| {
            block
                .lines()
                .skip(2)
                .flat_map(|line| {
                    let first = line.trim_start_matches('|').split('|').next().unwrap();
                    first
                        .split(',')
                        .map(|k| k.trim().trim_matches('`').to_owned())
                        .collect::<Vec<_>>()
                })
                .collect()
        })
        .collect();
    let mut keys = tables[table].clone();
    keys.sort_unstable();
    keys
}

/// The exit codes CLI.md promises must match the code: 0, 1, 2, and the daemon's 3 and 4.
#[test]
fn cli_doc_states_the_exit_codes_the_code_uses() {
    // Line wrapping does not matter: compare the text with single spaces.
    let doc = include_str!("../../../../docs/CLI.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let start = doc
        .find("**Exit codes.**")
        .expect("CLI.md has an exit code paragraph");
    let codes = &doc[start
        ..doc[start..]
            .find("**`--json`")
            .map_or(doc.len(), |i| start + i)];
    for code in ["0 on success", "1 on failure", "2 for a usage error"] {
        assert!(codes.contains(code), "CLI.md exit codes lack `{code}`");
    }
    let daemon_code = crate::daemon::EXIT_ALREADY_RUNNING;
    assert_eq!(daemon_code, 3);
    assert!(
        codes.contains(&format!("{daemon_code} only from `crabrandr daemon`")),
        "CLI.md exit codes do not list {daemon_code} for the daemon"
    );
    assert!(
        doc.contains(&format!(
            "with {daemon_code} and one line on stderr, `another daemon is already running`"
        )),
        "CLI.md daemon section does not state exit status {daemon_code}"
    );
    let config_code = crate::daemon::EXIT_BAD_CONFIG;
    assert_eq!(config_code, 4);
    assert!(
        codes.contains(&format!("{config_code} only from `crabrandr daemon`")),
        "CLI.md exit codes do not list {config_code} for the daemon"
    );
    assert!(
        doc.contains(&format!(
            "it exits with {config_code} and one line on stderr, `crabrandr: cannot load"
        )),
        "CLI.md daemon section does not state exit status {config_code}"
    );
}

fn assert_documented(value: &Value, heading: &str, table: usize) {
    assert_eq!(keys(value), documented_keys(heading, table), "{heading}");
}

/// Every key of `value` is in the documented table (a table may list optional keys).
fn assert_documented_subset(value: &Value, heading: &str, table: usize) {
    let documented = documented_keys(heading, table);
    for key in keys(value) {
        assert!(
            documented.iter().any(|d| d == key),
            "{heading}: `{key}` is not documented"
        );
    }
}

#[test]
fn json_keys_are_exactly_the_documented_ones() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    save_profile(&tmp.0, "desk", &fp);
    ProfileStore::new(&tmp.0)
        .layouts()
        .create(UnboundLayout {
            name: "imported".to_owned(),
            layout: layout_of(&[MonitorId::Internal]),
        })
        .unwrap();
    fs::write(tmp.0.join("profiles/bad.toml"), "not [valid").unwrap();

    let status = json(&["status", "--json"], &display, &tmp.0);
    assert_documented(&status, "## `status`", 0);
    assert_documented(&status["monitors"][0], "## `status`", 1);
    assert_documented(&status["monitors"][0]["output"], "## `status`", 2);
    // The disabled form has only `enabled`.
    let off = FakeDisplay::new([Output {
        current: OutputConfig::Disabled,
        ..output("DP-1", Some(edid(1)), 0, false)
    }]);
    let v = json(&["status", "--json"], &off, &tmp.0);
    assert_eq!(keys(&v["monitors"][0]["output"]), ["enabled"]);

    let list = json(&["list", "--json"], &display, &tmp.0);
    assert_documented(&list, "## `list`", 0);
    assert_documented(&list["profiles"][0], "## `list`", 1);
    assert_documented(&list["layouts"][0], "## `list`", 2);
    assert_documented(&list["problems"][0], "## `list`", 3);
}

fn status_with_socket(socket: &std::path::Path, extra: &[&str]) -> (anyhow::Result<()>, String) {
    let tmp = TempDir::new();
    let args: Vec<&str> = ["status"]
        .into_iter()
        .chain(extra.iter().copied())
        .collect();
    run_cli_with_socket(&args, &desk(), &tmp.0, OPEN, Some(socket))
}

#[test]
fn status_says_no_daemon_runs() {
    let sockets = crate::testutil::TempDir::new();
    // No socket file, no socket path at all, and a stale socket all read the same.
    let stale = sockets.path().join("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    for socket in [Some(sockets.socket()), Some(stale), None] {
        let tmp = TempDir::new();
        let (result, text) =
            run_cli_with_socket(&["status"], &desk(), &tmp.0, OPEN, socket.as_deref());
        result.unwrap();
        assert!(text.ends_with("Daemon: not running\n"), "{text}");
        let (result, out) = run_cli_with_socket(
            &["status", "--json"],
            &desk(),
            &tmp.0,
            OPEN,
            socket.as_deref(),
        );
        result.unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["daemon"], serde_json::json!({"running": false}));
    }
}

#[test]
fn status_reports_a_running_daemon() {
    let sockets = crate::testutil::TempDir::new();
    let daemon = crate::testutil::TestDaemon::start(&sockets.socket()).unwrap();

    let (result, text) = status_with_socket(&sockets.socket(), &[]);
    result.unwrap();
    let expected = format!(
        "Daemon: running (version {}), active\n",
        env!("CARGO_PKG_VERSION")
    );
    assert!(text.ends_with(&expected), "{text}");

    let (result, out) = status_with_socket(&sockets.socket(), &["--json"]);
    result.unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["daemon"],
        serde_json::json!({
            "running": true,
            "version": env!("CARGO_PKG_VERSION"),
            "paused": false,
            "trial": false,
        })
    );
    assert_documented_subset(&v["daemon"], "## `status`", 3);
    daemon.stop();

    let (result, out) = status_with_socket(&sockets.socket(), &["--json"]);
    result.unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["daemon"]["running"], false);
}

#[test]
fn the_daemon_line_says_how_the_last_trial_stands() {
    let asked_line = |trial, revert_pending, revert_failed: Option<&str>, revert_asked| {
        status::daemon_line(&Ok(Some(crate::client::RunningDaemon {
            version: "1".into(),
            status: crate::protocol::StatusResult {
                setup: None,
                paused: false,
                paused_since: None,
                trial,
                revert_pending,
                revert_failed: revert_failed.map(Into::into),
                revert_asked,
            },
        })))
    };
    let line = |trial, pending, failed| asked_line(trial, pending, failed, false);
    assert_eq!(
        asked_line(true, true, None, true),
        "Daemon: running (version 1), active, trial revert pending"
    );
    assert_eq!(
        asked_line(false, false, Some("no such mode"), true),
        "Daemon: running (version 1), active, trial not taken back (no such mode)"
    );
    assert_eq!(
        line(false, false, None),
        "Daemon: running (version 1), active"
    );
    assert_eq!(
        line(true, false, None),
        "Daemon: running (version 1), active, trial apply pending"
    );
    assert_eq!(
        line(true, true, None),
        "Daemon: running (version 1), active, trial apply timed out, revert pending"
    );
    assert_eq!(
        line(false, false, Some("its record is gone")),
        "Daemon: running (version 1), active, trial apply timed out, not taken back \
         (its record is gone)"
    );
}

#[test]
fn status_shows_a_trial_the_daemon_could_not_take_back() {
    use crabrandr_core::backend::fake::FakeDisplay;
    let sockets = crate::testutil::TempDir::new();
    let dir = crate::testutil::TempDir::new();
    let display: FakeDisplay = crate::testutil::laptop_only();
    let config = crate::testutil::display_config(dir.path(), &display);
    let daemon =
        crate::testutil::TestDaemon::start_with_display(&sockets.socket(), config).unwrap();
    let mut client = crate::client::Client::connect(&sockets.socket())
        .unwrap()
        .unwrap();
    client.hello().unwrap();
    let target = crate::protocol::Target::Layout {
        layout: crate::testutil::extended(),
    };
    client.trial_apply(target, 180).unwrap();
    // Taking the trial back fails at its first step and is rolled back.
    let steps = display.steps(&crate::testutil::laptop_resolved());
    display.fail_apply_at(steps[0].clone(), "the monitor says no");
    client.revert().unwrap_err();

    let why = client
        .status()
        .unwrap()
        .revert_failed
        .expect("revert_failed");
    assert!(why.contains("the monitor says no"), "{why}");
    let (result, out) = status_with_socket(&sockets.socket(), &["--json"]);
    result.unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["daemon"]["revert_failed"], why.as_str(), "{v}");
    assert_eq!(v["daemon"]["trial"], false, "{v}");
    assert_eq!(v["daemon"]["revert_asked"], true, "{v}");
    assert_documented_subset(&v["daemon"], "## `status`", 3);
    daemon.stop();
}

/// Runs `status` against a daemon problem and checks that the display part is still there
/// and the command still succeeds. Returns the text and the `daemon` JSON object.
fn status_despite(socket: &std::path::Path) -> (String, Value) {
    let tmp = TempDir::new();
    let (result, text) = run_cli_with_socket(&["status"], &desk(), &tmp.0, OPEN, Some(socket));
    result.expect("a daemon problem failed `status`");
    assert!(
        text.contains("Fingerprint:") && text.contains("Monitors: 2"),
        "{text}"
    );
    let (result, out) =
        run_cli_with_socket(&["status", "--json"], &desk(), &tmp.0, OPEN, Some(socket));
    result.unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(v["fingerprint"].is_string());
    assert_documented_subset(&v["daemon"], "## `status`", 3);
    (text, v["daemon"].clone())
}

#[test]
fn status_reports_a_refused_runtime_directory() {
    use std::os::unix::fs::PermissionsExt;
    let sockets = crate::testutil::TempDir::new();
    fs::set_permissions(sockets.path(), fs::Permissions::from_mode(0o755)).unwrap();
    drop(std::os::unix::net::UnixListener::bind(sockets.socket()).unwrap());
    let (text, daemon) = status_despite(&sockets.socket());
    assert!(
        text.contains("Daemon: unknown (") && text.contains("must be 700"),
        "{text}"
    );
    assert_eq!(daemon["running"], false);
    assert!(daemon["error"].as_str().unwrap().contains("must be 700"));
}

/// A stand-in daemon that answers the first line of each of two connections (`status_despite`
/// runs the command twice) with `reply`.
fn answering(socket: &std::path::Path, reply: &'static str) -> std::thread::JoinHandle<()> {
    use std::io::{BufRead, Write};
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            writeln!(stream, "{reply}").unwrap();
        }
    })
}

#[test]
fn status_reports_a_version_mismatch() {
    let sockets = crate::testutil::TempDir::new();
    let stub = answering(
        &sockets.socket(),
        r#"{"id":1,"error":{"code":"unsupported_version","message":"this daemon speaks protocol versions 7 to 9","data":{"min":7,"max":9}}}"#,
    );
    let (text, daemon) = status_despite(&sockets.socket());
    assert!(
        text.contains("Daemon: unknown (") && text.contains("versions 7 to 9"),
        "{text}"
    );
    assert_eq!(daemon["running"], false);
    assert!(
        daemon["error"]
            .as_str()
            .unwrap()
            .contains("versions 7 to 9")
    );
    stub.join().unwrap();
}

#[test]
fn status_reports_a_daemon_that_answers_nonsense() {
    let sockets = crate::testutil::TempDir::new();
    let stub = answering(&sockets.socket(), "this is not json");
    let (text, daemon) = status_despite(&sockets.socket());
    assert!(text.contains("Daemon: unknown ("), "{text}");
    assert_eq!(daemon["running"], false);
    assert!(daemon["error"].is_string());
    stub.join().unwrap();
}

#[test]
fn pause_and_resume_drive_the_daemon_and_status_shows_it() {
    let sockets = crate::testutil::TempDir::new();
    let daemon = crate::testutil::TestDaemon::start(&sockets.socket()).unwrap();
    let tmp = TempDir::new();
    let run =
        |args: &[&str]| run_cli_with_socket(args, &desk(), &tmp.0, OPEN, Some(&sockets.socket()));

    let (result, out) = run(&["pause"]);
    result.unwrap();
    assert!(out.contains("paused"), "{out}");
    assert!(daemon.pause.is_paused());
    let (result, out) = run(&["status"]);
    result.unwrap();
    assert!(
        out.contains("Daemon: running") && out.contains("paused since 20"),
        "{out}"
    );
    let (result, out) = run(&["status", "--json"]);
    result.unwrap();
    let status: Value = serde_json::from_str(&out).unwrap();
    assert!(status["daemon"]["paused_since"].as_u64().is_some());
    assert_documented_subset(&status["daemon"], "## `status`", 3);

    let (result, out) = run(&["resume", "--json"]);
    result.unwrap();
    let value: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value, serde_json::json!({"paused": false}));
    assert_documented(&value, "## `pause` and `resume`", 0);
    assert!(!daemon.pause.is_paused());

    let (result, out) = run(&["--json", "pause"]);
    result.unwrap();
    let value: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value, serde_json::json!({"paused": true}));
    assert_documented(&value, "## `pause` and `resume`", 0);
    daemon.stop();
}

#[test]
fn a_pause_in_force_is_not_reported_as_failed() {
    let sockets = crate::testutil::TempDir::new();
    let daemon = crate::testutil::TestDaemon::start(&sockets.socket()).unwrap();
    let file = sockets.socket().with_extension("paused");
    let tmp = TempDir::new();
    let run =
        |args: &[&str]| run_cli_with_socket(args, &desk(), &tmp.0, OPEN, Some(&sockets.socket()));

    run(&["pause"]).0.unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    std::fs::write(file.join("keep"), "mine").unwrap();
    daemon.pause.chosen(Some(&"a".repeat(64)));
    let line = error_line(&run(&["pause"]).0.unwrap_err());
    assert!(line.contains("the pause took effect"), "{line}");
    assert!(line.contains("paused, but cannot save"), "{line}");
    assert!(!line.contains("cannot pause"), "{line}");
    daemon.stop();
}

#[test]
fn pause_without_a_daemon_fails_with_one_line() {
    let sockets = crate::testutil::TempDir::new();
    let tmp = TempDir::new();
    for command in ["pause", "resume"] {
        let (result, out) =
            run_cli_with_socket(&[command], &desk(), &tmp.0, OPEN, Some(&sockets.socket()));
        let line = error_line(&result.unwrap_err());
        assert_eq!(line, "crabrandr: no daemon is running");
        assert!(out.is_empty());
        let (result, _) = run_cli_with_socket(&[command], &desk(), &tmp.0, OPEN, None);
        assert!(error_line(&result.unwrap_err()).contains("XDG_RUNTIME_DIR"));
    }
}

#[test]
fn pause_and_resume_need_no_display() {
    for args in [["crabrandr", "pause"], ["crabrandr", "resume"]] {
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(!cli.command.needs_display());
    }
    let cli = Cli::try_parse_from(["crabrandr", "status"]).unwrap();
    assert!(cli.command.needs_display());
}

#[test]
fn unix_seconds_read_as_utc() {
    assert_eq!(super::status::utc(0), "1970-01-01 00:00:00 UTC");
    assert_eq!(super::status::utc(1_700_000_000), "2023-11-14 22:13:20 UTC");
    // A leap day.
    assert_eq!(super::status::utc(1_709_164_800), "2024-02-29 00:00:00 UTC");
}

mod apply_save;
mod migrate;
mod preset;
