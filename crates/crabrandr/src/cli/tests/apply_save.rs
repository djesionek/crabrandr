//! `apply` and `save` against the fake display.

use crabrandr_core::{
    backend::DisplayBackend,
    model::{Hooks, ResolvedLayout},
    recovery::{ApplyJournal, ApplyRecord, RecordKind, current_layout},
};

use super::*;

/// Runs a command with the given `auto_save` and socket; the state directory is in `root`.
fn run_with(
    args: &[&str],
    display: &FakeDisplay,
    root: &std::path::Path,
    auto_save: bool,
    socket: Option<&std::path::Path>,
) -> (anyhow::Result<()>, String) {
    let cli =
        Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied())).unwrap();
    let mut backend = display.backend();
    let state = root.join("state");
    let mut env = Env {
        backend: &mut backend,
        store_root: root,
        state_dir: &state,
        auto_save,
        lid: OPEN,
        lid_aware: true,
        socket,
    };
    let mut out = Vec::new();
    let result = run(&cli, &mut env, &mut out);
    (result, String::from_utf8(out).unwrap())
}

fn ok_json(args: &[&str], display: &FakeDisplay, root: &std::path::Path) -> Value {
    let (result, out) = run_with(args, display, root, true, None);
    result.unwrap();
    serde_json::from_str(&out).unwrap()
}

fn on_screen(display: &FakeDisplay) -> ResolvedLayout {
    current_layout(&display.backend().query().unwrap())
}

fn enabled(x: i32, primary: bool) -> OutputConfig {
    output("any", None, x, primary).current
}

/// The identities of the desk's two monitors: the internal panel and DP-2.
fn dp2(display: &FakeDisplay, root: &std::path::Path) -> MonitorId {
    let status = json(&["status", "--json"], display, root);
    let monitors = status["monitors"].as_array().unwrap();
    let found = monitors.iter().find(|m| m["connector"] == "DP-2").unwrap();
    found["monitor"].as_str().unwrap().parse().unwrap()
}

/// A layout with the internal panel alone, at the origin.
fn panel_only(display: &FakeDisplay, root: &std::path::Path) -> Layout {
    Layout {
        outputs: [
            (MonitorId::Internal, enabled(0, true)),
            (dp2(display, root), OutputConfig::Disabled),
        ]
        .into(),
    }
}

fn panel_only_on_screen() -> ResolvedLayout {
    ResolvedLayout {
        outputs: [
            (ConnectorName::new("eDP-1"), enabled(0, true)),
            (ConnectorName::new("DP-2"), OutputConfig::Disabled),
        ]
        .into(),
    }
}

fn create_layout(root: &std::path::Path, name: &str, layout: Layout) {
    ProfileStore::new(root)
        .layouts()
        .create(UnboundLayout {
            name: name.to_owned(),
            layout,
        })
        .unwrap();
}

fn create_profile(root: &std::path::Path, name: &str, fingerprint: &str, layout: Layout) {
    ProfileStore::new(root)
        .profiles()
        .create(Profile {
            name: name.to_owned(),
            fingerprint: Fingerprint::new(fingerprint),
            layout,
            hooks: Hooks::default(),
        })
        .unwrap();
}

fn profiles(root: &std::path::Path) -> Vec<Profile> {
    ProfileStore::new(root)
        .profiles()
        .list()
        .unwrap()
        .items
        .into_iter()
        .map(|stored| stored.value)
        .collect()
}

fn journal_path(root: &std::path::Path) -> PathBuf {
    ApplyJournal::new(root.join("state")).path().to_owned()
}

// ---- save ----

#[test]
fn save_binds_the_screen_to_the_current_fingerprint_under_a_generated_name() {
    let tmp = TempDir::new();
    let display = desk();
    let v = ok_json(&["save", "--json"], &display, &tmp.0);
    assert_eq!(v["result"], "created");
    assert_eq!(v["profile"], "laptop+del-0000");
    assert_eq!(
        v["fingerprint"],
        current_fingerprint(&display, &tmp.0).as_str()
    );
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].fingerprint.as_str(), v["fingerprint"]);
    assert_eq!(
        saved[0].layout.outputs,
        [
            (MonitorId::Internal, enabled(0, true)),
            (dp2(&display, &tmp.0), enabled(1920, false)),
        ]
        .into()
    );
    // `status` now finds it.
    assert_eq!(
        json(&["status", "--json"], &display, &tmp.0)["profile"],
        "laptop+del-0000"
    );
    assert!(display.applied().is_empty(), "save changes nothing");
}

#[test]
fn save_replaces_the_profile_of_the_setup_and_keeps_its_name() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "mine", &fp, panel_only(&display, &tmp.0));

    let v = ok_json(&["save", "--json"], &display, &tmp.0);
    assert_eq!(
        (&v["result"], &v["profile"]),
        (&"replaced".into(), &"mine".into())
    );
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].layout.outputs.len(), 2);
    assert_eq!(
        saved[0].layout.outputs[&dp2(&display, &tmp.0)],
        enabled(1920, false)
    );

    let again = ok_json(&["save", "--json"], &display, &tmp.0);
    assert_eq!(again["result"], "unchanged");
    assert_eq!(profiles(&tmp.0).len(), 1);
}

#[test]
fn save_with_a_name_names_the_profile_of_the_setup() {
    let tmp = TempDir::new();
    let display = desk();
    let v = ok_json(&["save", "office", "--json"], &display, &tmp.0);
    assert_eq!(
        (&v["result"], &v["profile"]),
        (&"created".into(), &"office".into())
    );
    assert!(v.get("renamed_from").is_none());

    // The setup has a profile: the name renames it, there is no second one.
    let v = ok_json(&["save", "work", "--json"], &display, &tmp.0);
    assert_eq!(v["profile"], "work");
    assert_eq!(v["renamed_from"], "office");
    assert_eq!(v["result"], "unchanged");
    let names: Vec<_> = profiles(&tmp.0).into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["work"]);
}

#[test]
fn save_does_not_take_over_a_profile_of_another_setup() {
    let tmp = TempDir::new();
    let display = desk();
    create_profile(
        &tmp.0,
        "other",
        &"7".repeat(64),
        layout_of(&[MonitorId::Internal]),
    );
    for existing in [false, true] {
        if existing {
            ok_json(&["save", "office", "--json"], &display, &tmp.0);
        }
        let (result, out) = run_with(&["save", "other"], &display, &tmp.0, true, None);
        let error = error_line(&result.unwrap_err());
        assert!(error.contains("`other` exists already"), "{error}");
        assert!(out.is_empty());
    }
    let other = ProfileStore::new(&tmp.0)
        .profiles()
        .load("other")
        .unwrap()
        .value;
    assert_eq!(other.fingerprint.as_str(), "7".repeat(64));
    assert_eq!(other.layout, layout_of(&[MonitorId::Internal]));
    assert!(profiles(&tmp.0).iter().any(|p| p.name == "office"));
}

#[test]
fn save_refuses_a_screen_with_nothing_on() {
    let tmp = TempDir::new();
    let dark = FakeDisplay::new([Output {
        current: OutputConfig::Disabled,
        ..output("DP-1", Some(edid(1)), 0, false)
    }]);
    let (result, _) = run_with(&["save"], &dark, &tmp.0, true, None);
    assert!(error_line(&result.unwrap_err()).contains("no connected output is enabled"));
    assert!(profiles(&tmp.0).is_empty());
}

#[test]
fn save_ignores_auto_save() {
    let tmp = TempDir::new();
    let (result, _) = run_with(&["save"], &desk(), &tmp.0, false, None);
    result.unwrap();
    assert_eq!(profiles(&tmp.0).len(), 1);
}

#[test]
fn save_says_in_words_what_it_did() {
    let tmp = TempDir::new();
    let display = desk();
    let (result, text) = run_with(&["save", "office"], &display, &tmp.0, true, None);
    result.unwrap();
    assert!(text.contains("new profile `office`"), "{text}");
    let (_, text) = run_with(&["save", "work"], &display, &tmp.0, true, None);
    assert!(
        text.contains("Renamed profile `office` to `work`"),
        "{text}"
    );
}

// ---- apply ----

#[test]
fn apply_a_profile_puts_its_layout_on_screen() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));

    let v = ok_json(&["apply", "solo", "--json"], &display, &tmp.0);
    assert_eq!(on_screen(&display), panel_only_on_screen());
    assert_eq!(
        v["source"],
        serde_json::json!({"kind": "profile", "name": "solo"})
    );
    assert_eq!(v["fingerprint"], fp.as_str());
    assert_eq!(
        v["saved"],
        serde_json::json!({"result": "unchanged", "profile": "solo"})
    );
    assert_eq!(v["warnings"], serde_json::json!([]));
    assert!(!journal_path(&tmp.0).exists(), "the apply record is gone");
    assert_eq!(profiles(&tmp.0).len(), 1);
}

#[test]
fn apply_an_unbound_layout_binds_it_to_the_current_setup() {
    let tmp = TempDir::new();
    let display = desk();
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));

    let (result, text) = run_with(&["apply", "imported"], &display, &tmp.0, true, None);
    result.unwrap();
    assert!(text.contains("Applied layout `imported`."), "{text}");
    assert!(text.contains("new profile `laptop+del-0000`"), "{text}");
    assert_eq!(on_screen(&display), panel_only_on_screen());
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].fingerprint.as_str(),
        current_fingerprint(&display, &tmp.0)
    );
    assert_eq!(saved[0].layout, panel_only(&display, &tmp.0));
    // The layout file stays: applying binds, it does not move.
    assert!(
        ProfileStore::new(&tmp.0)
            .layouts()
            .contains("imported")
            .unwrap()
    );
}

#[test]
fn apply_replaces_the_profile_of_the_setup() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "mine", &fp, layout_of(&[MonitorId::Internal]));
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));

    let v = ok_json(&["apply", "imported", "--json"], &display, &tmp.0);
    assert_eq!(
        v["saved"],
        serde_json::json!({"result": "replaced", "profile": "mine"})
    );
    let saved = profiles(&tmp.0);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].layout, panel_only(&display, &tmp.0));
}

#[test]
fn no_save_and_auto_save_off_apply_without_saving() {
    let display = desk();
    for (args, auto_save) in [
        (&["apply", "imported", "--no-save", "--json"][..], true),
        (&["apply", "--no-save", "imported", "--json"][..], true),
        (&["apply", "imported", "--json"][..], false),
    ] {
        let tmp = TempDir::new();
        create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));
        let (result, out) = run_with(args, &display, &tmp.0, auto_save, None);
        result.unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["saved"],
            serde_json::json!({"result": "off", "profile": null})
        );
        assert_eq!(on_screen(&display), panel_only_on_screen());
        assert!(profiles(&tmp.0).is_empty(), "{args:?}");
        let (_, text) = run_with(
            &["apply", "imported", "--no-save"],
            &display,
            &tmp.0,
            true,
            None,
        );
        assert!(text.contains("Not saved."), "{text}");
    }
}

#[test]
fn a_profile_wins_over_a_layout_of_the_same_name() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "same", &fp, panel_only(&display, &tmp.0));
    create_layout(&tmp.0, "same", layout_of(&[MonitorId::Internal]));
    let v = ok_json(&["apply", "same", "--json"], &display, &tmp.0);
    assert_eq!(v["source"]["kind"], "profile");
}

#[test]
fn apply_of_an_unknown_name_fails_and_changes_nothing() {
    let tmp = TempDir::new();
    let display = desk();
    let (result, out) = run_with(&["apply", "nope"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("no profile or layout named `nope`"), "{line}");
    assert!(out.is_empty() && display.applied().is_empty());
}

#[test]
fn a_layout_for_other_monitors_is_refused_before_anything_changes() {
    let tmp = TempDir::new();
    let display = desk();
    let unplugged: MonitorId = format!("edid:{}", "e".repeat(64)).parse().unwrap();
    create_layout(
        &tmp.0,
        "elsewhere",
        Layout {
            outputs: [
                (MonitorId::Internal, enabled(0, true)),
                (unplugged, enabled(1920, false)),
            ]
            .into(),
        },
    );
    let before = on_screen(&display);
    let (result, out) = run_with(&["apply", "elsewhere"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(
        line.contains("is in the layout but not connected"),
        "{line}"
    );
    assert!(!line.contains('\n') && out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(display.applied().is_empty());
    assert!(profiles(&tmp.0).is_empty());
}

#[test]
fn a_failed_step_is_one_error_line_and_the_screen_is_back() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let before = on_screen(&display);
    display.fail_apply_at(
        crabrandr_core::backend::fake::Step::on(
            ConnectorName::new("DP-2"),
            crabrandr_core::backend::ApplyStep::Disable,
        ),
        "refused",
    );
    let (result, out) = run_with(&["apply", "solo"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(
        line.contains("refused") && line.contains("previous layout restored"),
        "{line}"
    );
    assert!(!line.contains('\n') && out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(!journal_path(&tmp.0).exists());
}

#[test]
fn an_interrupted_apply_is_settled_before_the_new_one() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    // An earlier process died halfway: the screen shows neither its layout before nor its
    // target.
    let before = on_screen(&display);
    let mut half = before.clone();
    half.outputs
        .insert(ConnectorName::new("DP-2"), enabled(5000, false));
    display.backend().apply(&half).unwrap();
    let target = ResolvedLayout {
        outputs: [(ConnectorName::new("eDP-1"), enabled(0, true))].into(),
    };
    ApplyJournal::new(tmp.0.join("state"))
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous: before.clone(),
            target,
        })
        .unwrap();
    let applied_before = display.applied().len();

    let v = ok_json(&["apply", "solo", "--json"], &display, &tmp.0);
    let applied = display.applied();
    assert_eq!(
        applied[applied_before], before,
        "the old layout comes back first"
    );
    assert_eq!(applied.last().unwrap(), &panel_only_on_screen());
    assert_eq!(applied.len(), applied_before + 2);
    let warnings = v["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].as_str().unwrap().contains("cut short"));
    assert!(!journal_path(&tmp.0).exists());
}

#[test]
fn an_apply_that_cannot_settle_the_old_one_stops() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let before = on_screen(&display);
    // The layout before names an output that is gone: it cannot be had again.
    let mut previous = before.clone();
    previous
        .outputs
        .insert(ConnectorName::new("GONE-1"), enabled(5000, false));
    ApplyJournal::new(tmp.0.join("state"))
        .write(&ApplyRecord {
            kind: RecordKind::Apply,
            previous,
            target: ResolvedLayout {
                outputs: [(ConnectorName::new("eDP-1"), enabled(10, true))].into(),
            },
        })
        .unwrap();
    let (result, _) = run_with(&["apply", "solo"], &display, &tmp.0, true, None);
    let line = error_line(&result.unwrap_err());
    assert!(line.contains("could not be restored"), "{line}");
    assert_eq!(on_screen(&display), before);
}

#[test]
fn a_running_daemon_means_no_direct_apply() {
    let tmp = TempDir::new();
    let display = desk();
    let fp = current_fingerprint(&display, &tmp.0);
    create_profile(&tmp.0, "solo", &fp, panel_only(&display, &tmp.0));
    let sockets = crate::testutil::TempDir::new();
    let daemon = crate::testutil::TestDaemon::start(&sockets.socket()).unwrap();
    let before = on_screen(&display);

    let (result, out) = run_with(
        &["apply", "solo"],
        &display,
        &tmp.0,
        true,
        Some(&sockets.socket()),
    );
    let line = error_line(&result.unwrap_err());
    assert!(
        line.contains("a daemon (version") && line.contains("not supported yet"),
        "{line}"
    );
    assert!(out.is_empty());
    assert_eq!(on_screen(&display), before);
    assert!(display.applied().is_empty());
    assert!(!journal_path(&tmp.0).exists());
    daemon.stop();

    // With the daemon gone, the same command applies.
    let (result, _) = run_with(
        &["apply", "solo"],
        &display,
        &tmp.0,
        true,
        Some(&sockets.socket()),
    );
    result.unwrap();
    assert_eq!(on_screen(&display), panel_only_on_screen());
}

#[test]
fn apply_and_save_parse_as_documented() {
    let parse = |args: &[&str]| {
        Cli::try_parse_from(std::iter::once("crabrandr").chain(args.iter().copied()))
    };
    assert!(parse(&["apply"]).is_err());
    assert!(parse(&["apply", "a", "b"]).is_err());
    assert!(parse(&["save", "a", "b"]).is_err());
    let cli = parse(&["apply", "--json", "x", "--no-save"]).unwrap();
    assert!(cli.json && cli.command.needs_display());
    let Command::Apply(args) = cli.command else {
        panic!("not an apply")
    };
    assert_eq!((args.name.as_str(), args.no_save), ("x", true));
    let Command::Save(args) = parse(&["save"]).unwrap().command else {
        panic!("not a save")
    };
    assert_eq!(args.name, None);
}

#[test]
fn json_keys_are_exactly_the_documented_ones() {
    let tmp = TempDir::new();
    let display = desk();
    create_layout(&tmp.0, "imported", panel_only(&display, &tmp.0));
    let applied = ok_json(&["apply", "imported", "--json"], &display, &tmp.0);
    assert_documented(&applied, "## `apply`", 0);
    assert_documented(&applied["source"], "## `apply`", 1);
    assert_documented(&applied["saved"], "## `apply`", 2);

    let saved = ok_json(&["save", "renamed", "--json"], &display, &tmp.0);
    assert_eq!(saved["renamed_from"], "laptop+del-0000");
    assert_documented(&saved, "## `save`", 0);
    let plain = ok_json(&["save", "--json"], &display, &tmp.0);
    assert_documented_subset(&plain, "## `save`", 0);
}
