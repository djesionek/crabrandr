//! `preset` against the fake display.

use crabrandr_core::{
    backend::DisplayBackend,
    model::ResolvedLayout,
    recovery::{ApplyJournal, ApplyRecord, RecordKind, current_layout},
};

use super::*;
use crabrandr_core::config::Config;

const CLOSED: Option<LidReading> = Some(LidReading::Lid(LidState::Closed));

fn run_preset(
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

fn on_screen(display: &FakeDisplay) -> ResolvedLayout {
    current_layout(&display.backend().query().unwrap())
}

fn saved_profiles(root: &std::path::Path) -> Vec<Profile> {
    ProfileStore::new(root)
        .profiles()
        .list()
        .unwrap()
        .items
        .into_iter()
        .map(|stored| stored.value)
        .collect()
}

fn enabled(x: i32, primary: bool) -> OutputConfig {
    output("any", None, x, primary).current
}

fn position_of(display: &FakeDisplay, connector: &str) -> (i32, i32) {
    let layout = on_screen(display);
    let settings = layout.outputs[&ConnectorName::new(connector)]
        .settings()
        .unwrap()
        .position;
    (settings.x, settings.y)
}

/// The desk, with the monitor on DP-2 a 2560x1440 one that also offers 1920x1080.
fn big_desk() -> FakeDisplay {
    let native = Mode {
        width: 2560,
        height: 1440,
        refresh: RefreshRate::from_millihertz(60_000),
        interlaced: false,
    };
    FakeDisplay::new([
        output("eDP-1", Some(edid(1)), 0, true),
        Output {
            modes: vec![native, mode()],
            preferred_mode: Some(native),
            ..output("DP-2", Some(edid(2)), 1920, false)
        },
    ])
}

#[test]
fn extend_right_applies_and_is_saved_as_the_profile_for_the_setup() {
    let tmp = TempDir::new();
    let display = big_desk();
    let (result, out) = run_preset(&["preset", "extend-right"], &display, &tmp.0, OPEN, None);
    result.unwrap();

    assert_eq!(position_of(&display, "eDP-1"), (0, 0));
    assert_eq!(position_of(&display, "DP-2"), (1920, 0));
    let screen = on_screen(&display);
    assert!(
        screen.outputs[&ConnectorName::new("DP-2")]
            .settings()
            .unwrap()
            .primary
    );
    assert!(
        !screen.outputs[&ConnectorName::new("eDP-1")]
            .settings()
            .unwrap()
            .primary
    );
    assert!(out.starts_with("Applied preset `extend-right`."), "{out}");
    assert!(out.contains("Saved as the new profile"), "{out}");

    // R-PROF-7: the profile for this setup now holds the layout.
    let profiles = saved_profiles(&tmp.0);
    assert_eq!(profiles.len(), 1);
    assert_eq!(
        profiles[0].fingerprint.to_string(),
        current_fingerprint(&display, &tmp.0)
    );
    let applied = display.applied();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0], on_screen(&display));
}

#[test]
fn a_later_preset_replaces_the_profile_of_the_setup() {
    let tmp = TempDir::new();
    let display = big_desk();
    run_preset(&["preset", "extend-right"], &display, &tmp.0, OPEN, None)
        .0
        .unwrap();
    let (result, out) = run_preset(&["preset", "extend-left"], &display, &tmp.0, OPEN, None);
    result.unwrap();
    assert!(out.contains("replacing it"), "{out}");
    assert_eq!(position_of(&display, "DP-2"), (0, 0));
    assert_eq!(position_of(&display, "eDP-1"), (2560, 0));
    assert_eq!(saved_profiles(&tmp.0).len(), 1);
}

#[test]
fn no_save_applies_without_writing_a_profile() {
    let tmp = TempDir::new();
    let display = big_desk();
    let (result, out) = run_preset(
        &["preset", "extend-above", "--no-save"],
        &display,
        &tmp.0,
        OPEN,
        None,
    );
    result.unwrap();
    assert_eq!(position_of(&display, "DP-2"), (0, 0));
    assert_eq!(position_of(&display, "eDP-1"), (0, 1440));
    assert!(out.contains("Not saved."), "{out}");
    assert!(saved_profiles(&tmp.0).is_empty());
}

#[test]
fn mirror_uses_the_highest_resolution_common_to_both_monitors() {
    let tmp = TempDir::new();
    let display = big_desk();
    run_preset(&["preset", "mirror"], &display, &tmp.0, OPEN, None)
        .0
        .unwrap();
    for connector in ["eDP-1", "DP-2"] {
        let layout = on_screen(&display);
        let settings = layout.outputs[&ConnectorName::new(connector)]
            .settings()
            .unwrap()
            .to_owned();
        assert_eq!((settings.position.x, settings.position.y), (0, 0));
        assert_eq!((settings.mode.width, settings.mode.height), (1920, 1080));
    }
}

#[test]
fn external_only_and_internal_only_switch_the_other_output_off() {
    let tmp = TempDir::new();
    let display = big_desk();
    run_preset(
        &["preset", "external-only", "--no-save"],
        &display,
        &tmp.0,
        OPEN,
        None,
    )
    .0
    .unwrap();
    let screen = on_screen(&display);
    assert_eq!(
        screen.outputs[&ConnectorName::new("eDP-1")],
        OutputConfig::Disabled
    );
    assert!(screen.outputs[&ConnectorName::new("DP-2")].is_enabled());

    run_preset(
        &["preset", "internal-only", "--no-save"],
        &display,
        &tmp.0,
        OPEN,
        None,
    )
    .0
    .unwrap();
    let screen = on_screen(&display);
    assert_eq!(
        screen.outputs[&ConnectorName::new("DP-2")],
        OutputConfig::Disabled
    );
    assert!(screen.outputs[&ConnectorName::new("eDP-1")].is_enabled());
}

#[test]
fn a_closed_lid_leaves_the_panel_off() {
    let tmp = TempDir::new();
    let display = big_desk();
    run_preset(
        &["preset", "extend-right", "--no-save"],
        &display,
        &tmp.0,
        CLOSED,
        None,
    )
    .0
    .unwrap();
    let screen = on_screen(&display);
    assert_eq!(
        screen.outputs[&ConnectorName::new("eDP-1")],
        OutputConfig::Disabled
    );
    assert_eq!(position_of(&display, "DP-2"), (0, 0));
}

#[test]
fn a_preset_that_cannot_be_made_changes_nothing() {
    let tmp = TempDir::new();
    let display = big_desk();
    let before = on_screen(&display);
    let (result, out) = run_preset(&["preset", "internal-only"], &display, &tmp.0, CLOSED, None);
    let line = error_line(&result.unwrap_err());
    assert!(
        line.starts_with("crabrandr: cannot apply the preset `internal-only`")
            && line.contains("the lid is closed"),
        "{line}"
    );
    assert!(out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(display.applied().is_empty());
    assert!(saved_profiles(&tmp.0).is_empty());

    // No resolution in common.
    let odd = Mode {
        width: 1024,
        height: 768,
        ..mode()
    };
    let display = FakeDisplay::new([
        output("eDP-1", Some(edid(1)), 0, true),
        Output {
            modes: vec![odd],
            preferred_mode: Some(odd),
            ..output("DP-2", Some(edid(2)), 1920, false)
        },
    ]);
    let (result, _) = run_preset(&["preset", "mirror"], &display, &tmp.0, OPEN, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("no resolution in common"), "{line}");
    assert!(display.applied().is_empty());
}

#[test]
fn an_unknown_preset_name_is_a_usage_error_naming_the_presets() {
    let error = Cli::try_parse_from(["crabrandr", "preset", "side-by-side"]).unwrap_err();
    assert_eq!(error.exit_code(), 2);
    let text = error.to_string();
    assert!(
        text.contains("extend-right") && text.contains("internal-only"),
        "{text}"
    );
}

#[test]
fn with_a_daemon_running_a_preset_goes_through_it_with_the_same_output() {
    let tmp = TempDir::new();
    let display = big_desk();
    let sockets = crate::testutil::TempDir::new();
    let socket = sockets.socket();
    let mut config = crate::testutil::display_config(&tmp.0, &display);
    config.store_root = tmp.0.clone();
    config.state_dir = tmp.0.join("state");
    let daemon = crate::testutil::TestDaemon::start_with_display(&socket, config).unwrap();
    // The CLI reads its own display to build the preset but applies nothing to it.
    let unused = big_desk();
    let commands: [&[&str]; 2] = [
        &["preset", "mirror", "--no-save"],
        &["preset", "extend-right", "--json", "--no-save"],
    ];
    let outputs = |display: &FakeDisplay| {
        commands.map(|args| {
            let (result, out) = run_preset(args, display, &tmp.0, OPEN, Some(&socket));
            (result.map_err(|error| error_line(&error)), out)
        })
    };
    let through_daemon = outputs(&unused);
    assert!(unused.applied().is_empty());
    assert_eq!(
        display.applied().len(),
        2,
        "the daemon applied both presets"
    );
    let on_screen_through_daemon = on_screen(&display);
    daemon.stop();

    let direct_display = big_desk();
    let direct = outputs(&direct_display);
    assert_eq!(direct_display.applied().len(), 2, "applied in-process");
    assert_eq!(through_daemon, direct);
    assert_eq!(on_screen(&direct_display), on_screen_through_daemon);
    assert_eq!(
        direct[0],
        (Ok(()), "Applied preset `mirror`.\nNot saved.\n".to_owned())
    );
    assert!(saved_profiles(&tmp.0).is_empty());
}

/// Every preset in turn, saved, with the lid `lid`: on one display through a daemon and on
/// another in-process, each with a store of its own. Output, screen and saved profiles are
/// the same after every step.
fn presets_saved_on_both_routes_agree(lid: Option<LidReading>) {
    let presets = [
        "extend-right",
        "extend-left",
        "extend-above",
        "mirror",
        "external-only",
        "internal-only",
        "extend-right",
    ];
    // What each step leads to: the command's result and output, the screen, the profiles.
    type Step = (Result<(), String>, String, ResolvedLayout, Vec<Profile>);
    let run_all =
        |display: &FakeDisplay, root: &std::path::Path, socket: Option<&std::path::Path>| {
            presets
                .iter()
                .map(|name| {
                    let (result, out) = run_preset(&["preset", name], display, root, lid, socket);
                    (
                        result.map_err(|error| error_line(&error)),
                        out,
                        on_screen(display),
                        saved_profiles(root),
                    )
                })
                .collect::<Vec<Step>>()
        };

    let tmp = TempDir::new();
    let display = big_desk();
    let sockets = crate::testutil::TempDir::new();
    let socket = sockets.socket();
    let mut config = crate::testutil::display_config(&tmp.0, &display);
    config.store_root = tmp.0.clone();
    config.state_dir = tmp.0.join("state");
    config.lid = Box::new(move || lid);
    let daemon = crate::testutil::TestDaemon::start_with_display(&socket, config).unwrap();
    // The CLI reads the display the daemon applies to, as it would on one X server.
    let through_daemon = run_all(&display, &tmp.0, Some(&socket));
    daemon.stop();

    let direct_tmp = TempDir::new();
    let direct_display = big_desk();
    let direct = run_all(&direct_display, &direct_tmp.0, None);

    assert_eq!(through_daemon, direct);
    assert_eq!(display.applied(), direct_display.applied());
    assert!(
        direct.iter().any(|(result, ..)| result.is_ok()),
        "nothing was applied"
    );
    assert!(
        direct.iter().any(|(.., profiles)| !profiles.is_empty()),
        "nothing was saved"
    );
}

#[test]
fn presets_saved_through_a_daemon_match_the_direct_route() {
    presets_saved_on_both_routes_agree(OPEN);
}

#[test]
fn presets_saved_through_a_daemon_match_the_direct_route_with_the_lid_closed() {
    presets_saved_on_both_routes_agree(CLOSED);
}

#[test]
fn an_interrupted_apply_is_settled_before_the_preset() {
    let tmp = TempDir::new();
    let display = big_desk();
    let before = on_screen(&display);
    let mut half = before.clone();
    half.outputs
        .insert(ConnectorName::new("DP-2"), enabled(5000, false));
    display.backend().apply(&half).unwrap();
    let journal = ApplyJournal::new(tmp.0.join("state"));
    journal
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous: before.clone(),
            target: before.clone(),
        })
        .unwrap();
    let applied_before = display.applied().len();

    let (result, out) = run_preset(
        &["preset", "mirror", "--no-save"],
        &display,
        &tmp.0,
        OPEN,
        None,
    );
    result.unwrap();
    assert!(out.contains("cut short"), "{out}");
    let applied = display.applied();
    assert_eq!(
        applied[applied_before], before,
        "the old layout comes back first"
    );
    assert_eq!(applied.len(), applied_before + 2);
    assert!(!journal.path().exists());
}

#[test]
fn preset_json_is_documented() {
    let tmp = TempDir::new();
    let display = big_desk();
    let value = {
        let (result, out) = run_preset(
            &["preset", "extend-right", "--json"],
            &display,
            &tmp.0,
            OPEN,
            None,
        );
        result.unwrap();
        serde_json::from_str::<Value>(&out).unwrap()
    };
    assert_documented(&value, "## `preset`", 0);
    assert_documented(&value["source"], "## `preset`", 1);
    assert_documented(&value["saved"], "## `preset`", 2);
    assert_eq!(value["source"]["kind"], "preset");
    assert_eq!(value["source"]["name"], "extend-right");
    assert_eq!(value["saved"]["result"], "created");
    assert_eq!(
        value["fingerprint"].as_str().unwrap(),
        current_fingerprint(&display, &tmp.0)
    );
}
