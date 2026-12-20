//! `import_script` and `export_script` (R-MIG-1 to R-MIG-3) against the fake display.

use crabrandr_core::{
    arandr::{emit_script, parse_script},
    recovery::current_layout,
};

use super::*;

/// The script ARandR would write for the laptop panel alone, plus the external monitor off.
const FITTING: &str = "#!/bin/sh\nxrandr --output eDP-1 --primary --mode 1920x1080 --rate 60 \
                       --pos 0x0 --rotate normal --output DP-1 --off\n";
/// The same, but with an output that is not connected, on.
const FOREIGN: &str = "#!/bin/sh\nxrandr --output eDP-1 --mode 1920x1080 --rate 60 --pos 0x0 \
                       --rotate normal --output DP-9 --primary --mode 1280x720 --pos 1920x0 --rotate normal\n";

/// A script written when only the laptop panel existed.
const LAPTOP_ONLY_SCRIPT: &str = "#!/bin/sh\nxrandr --output eDP-1 --primary --mode 1920x1080 \
                       --rate 60 --pos 0x0 --rotate normal\n";

fn import(
    fixture: &Fixture,
    text: &str,
    name: Option<&str>,
    fallback: Option<&str>,
) -> Result<Imported, ImportError> {
    import_with(fixture, text, name, fallback, false)
}

fn import_with(
    fixture: &Fixture,
    text: &str,
    name: Option<&str>,
    fallback: Option<&str>,
    replace: bool,
) -> Result<Imported, ImportError> {
    fixture.engine.import_script(
        &fixture.backend.query().unwrap(),
        OPEN,
        text,
        name,
        fallback,
        replace,
    )
}

fn unmatched_of(imported: &Imported) -> Vec<(String, UnmatchedReason)> {
    match &imported.stored {
        ImportedAs::Layout { unmatched, .. } => unmatched
            .iter()
            .map(|(connector, reason)| (connector.to_string(), *reason))
            .collect(),
        other => panic!("an unbound layout expected, got {other:?}"),
    }
}

fn export(fixture: &Fixture, name: Option<&str>) -> Result<String, ExportError> {
    fixture
        .engine
        .export_script(&fixture.backend.query().unwrap(), OPEN, name)
}

fn assert_nothing_stored(fixture: &Fixture) {
    assert!(fixture.profiles().is_empty());
    assert!(fixture.store().layouts().list().unwrap().items.is_empty());
}

#[test]
fn a_script_for_the_connected_outputs_is_bound_to_the_current_setup() {
    let fixture = Fixture::new(laptop_only());
    let imported = import(&fixture, FITTING, None, Some("desk")).unwrap();
    assert!(imported.warnings.is_empty());
    let profiles = fixture.profiles();
    let [profile] = profiles.as_slice() else {
        panic!("one profile expected, got {profiles:?}");
    };
    assert_eq!(
        imported.stored,
        ImportedAs::Profile {
            fingerprint: fixture.fingerprint(),
            result: SaveKind::Created,
            name: profile.name.clone(),
        }
    );
    assert_eq!(profile.fingerprint, fixture.fingerprint());
    assert_eq!(
        profile.layout,
        Layout {
            outputs: [
                (MonitorId::Internal, settings(0, true)),
                (monitor(1), OutputConfig::Disabled),
            ]
            .into(),
        }
    );
    // The file name is not used for a profile: R-PROF-6 names it after the monitors.
    assert_ne!(profile.name, "desk");
    // The display is untouched.
    assert!(fixture.shows(&laptop_resolved()));
    assert!(!fixture.journal_exists());
}

#[test]
fn a_given_name_is_the_profile_name() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FITTING, Some("work"), None).unwrap();
    assert_eq!(fixture.profiles()[0].name, "work");
}

#[test]
fn an_output_that_is_off_and_not_connected_still_fits() {
    let fixture = Fixture::new(laptop_only());
    let text = format!("{FITTING}xrandr --output HDMI-1 --off\n");
    let imported = import(&fixture, &text, None, None).unwrap();
    assert!(matches!(imported.stored, ImportedAs::Profile { .. }));
    // The entry for the absent connector is not kept: it has no monitor.
    assert_eq!(fixture.profiles()[0].layout.outputs.len(), 2);
}

#[test]
fn a_script_with_an_output_that_is_not_connected_is_stored_unbound() {
    let fixture = Fixture::new(laptop_only());
    let imported = import(&fixture, FOREIGN, None, Some("travel")).unwrap();
    assert!(matches!(
        &imported.stored,
        ImportedAs::Layout { name, existing_profile: None, .. } if name == "travel"
    ));
    assert!(fixture.profiles().is_empty());
    let layout = fixture
        .store()
        .layouts()
        .load("travel")
        .unwrap()
        .value
        .layout;
    assert_eq!(layout.outputs.len(), 2);
    // The connected panel keeps its identity; the absent connector gets one of its own.
    assert_eq!(layout.outputs[&MonitorId::Internal], settings(0, false));
    let foreign = layout
        .outputs
        .keys()
        .find(|id| **id != MonitorId::Internal)
        .unwrap();
    assert!(foreign.is_low_confidence());
    // Not for this setup, so applying it names the monitor and changes nothing.
    let (setup, _) = fingerprint(&fixture.backend.query().unwrap(), OPEN, true).unwrap();
    assert!(matches!(
        layout.resolve(&setup.setup),
        Err(ResolveError::MonitorNotConnected(_))
    ));
}

#[test]
fn an_explicit_name_beats_the_file_name_for_an_unbound_layout() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FOREIGN, Some("mine"), Some("travel")).unwrap();
    assert!(fixture.store().layouts().contains("mine").unwrap());
    assert!(!fixture.store().layouts().contains("travel").unwrap());
}

#[test]
fn an_unbound_layout_needs_a_name() {
    let fixture = Fixture::new(laptop_only());
    let error = import(&fixture, FOREIGN, None, None).unwrap_err();
    assert!(matches!(error, ImportError::NameRequired), "{error}");
    assert_nothing_stored(&fixture);
}

#[test]
fn an_existing_layout_is_never_overwritten() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FOREIGN, Some("travel"), None).unwrap();
    let before = fixture.store().layouts().load("travel").unwrap().value;
    let other = FOREIGN.replace("1280x720", "1920x1080");
    let error = import(&fixture, &other, Some("travel"), None).unwrap_err();
    assert!(
        matches!(&error, ImportError::NameTaken { kind: "layout", .. }),
        "{error}"
    );
    assert_eq!(
        fixture.store().layouts().load("travel").unwrap().value,
        before
    );
}

#[test]
fn importing_the_same_layout_again_changes_nothing() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FITTING, None, None).unwrap();
    let imported = import(&fixture, FITTING, None, None).unwrap();
    assert!(matches!(
        imported.stored,
        ImportedAs::Profile {
            result: SaveKind::Unchanged,
            ..
        }
    ));
    assert_eq!(fixture.profiles().len(), 1);
}

#[test]
fn a_setup_with_a_profile_keeps_it_and_the_import_is_stored_unbound() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FITTING, Some("first"), None).unwrap();
    let before = fixture.profiles();
    let changed = FITTING.replace("--primary ", "");

    let error = import(&fixture, &changed, None, None).unwrap_err();
    assert!(matches!(error, ImportError::NameRequired), "{error}");

    let imported = import(&fixture, &changed, None, Some("file")).unwrap();
    assert_eq!(
        imported.stored,
        ImportedAs::Layout {
            name: "file".to_owned(),
            unmatched: Vec::new(),
            existing_profile: Some("first".to_owned()),
        }
    );
    // `--name` names the unbound layout.
    let imported = import(&fixture, &changed, Some("mine"), Some("file")).unwrap();
    assert!(matches!(
        &imported.stored,
        ImportedAs::Layout { name, .. } if name == "mine"
    ));
    assert_eq!(fixture.profiles(), before);
    // The unbound layout is bound to the connected monitors, so it can be applied.
    let layout = fixture.store().layouts().load("mine").unwrap().value.layout;
    assert_eq!(layout.outputs[&MonitorId::Internal], settings(0, false));
    assert!(layout.outputs.contains_key(&monitor(1)));
}

#[test]
fn replace_changes_the_layout_of_the_profile_of_the_setup() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FITTING, None, None).unwrap();
    let name = fixture.profiles()[0].name.clone();
    let changed = FITTING.replace("--primary ", "");
    let imported = import_with(&fixture, &changed, None, None, true).unwrap();
    assert!(matches!(
        imported.stored,
        ImportedAs::Profile {
            result: SaveKind::Replaced,
            ..
        }
    ));
    let profiles = fixture.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].name, name);
    assert_eq!(
        profiles[0].layout.outputs[&MonitorId::Internal],
        settings(0, false)
    );
    // Without a profile it is just a new one.
    let empty = Fixture::new(laptop_only());
    let imported = import_with(&empty, FITTING, None, None, true).unwrap();
    assert!(matches!(
        imported.stored,
        ImportedAs::Profile {
            result: SaveKind::Created,
            ..
        }
    ));
}

#[test]
fn replace_with_a_name_is_refused_and_changes_nothing() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FITTING, Some("first"), None).unwrap();
    let before = fixture.profiles();
    let changed = FITTING.replace("--primary ", "");
    let error = import_with(&fixture, &changed, Some("second"), None, true).unwrap_err();
    assert!(matches!(error, ImportError::ReplaceWithName), "{error}");
    assert_eq!(fixture.profiles(), before);
    assert!(fixture.store().layouts().list().unwrap().items.is_empty());
}

#[test]
fn a_laptop_only_script_does_not_bind_to_the_docked_setup() {
    let fixture = Fixture::new(laptop_only());
    let imported = import(&fixture, LAPTOP_ONLY_SCRIPT, None, Some("laptop")).unwrap();
    // The connected monitor the script does not mention would be switched off on apply.
    assert_eq!(
        unmatched_of(&imported),
        [("DP-1".to_owned(), UnmatchedReason::NotInScript)]
    );
    assert!(fixture.profiles().is_empty());
    let layout = fixture
        .store()
        .layouts()
        .load("laptop")
        .unwrap()
        .value
        .layout;
    assert_eq!(layout.outputs.len(), 1);
    // The same script matches when the laptop is alone.
    let alone = Fixture::new(FakeDisplay::new([output("eDP-1", None, settings(0, true))]));
    let imported = import(&alone, LAPTOP_ONLY_SCRIPT, None, None).unwrap();
    assert!(matches!(imported.stored, ImportedAs::Profile { .. }));
}

#[test]
fn an_unmatched_import_names_every_output_that_did_not_match() {
    let fixture = Fixture::new(laptop_only());
    // DP-9 is enabled but absent, DP-1 is connected but unmentioned.
    let imported = import(&fixture, FOREIGN, None, Some("travel")).unwrap();
    assert_eq!(
        unmatched_of(&imported),
        [
            ("DP-9".to_owned(), UnmatchedReason::NotConnected),
            ("DP-1".to_owned(), UnmatchedReason::NotInScript),
        ]
    );
}

#[test]
fn a_script_for_other_machines_connector_names_binds_to_what_sits_there() {
    // No EDID in a script: the same connector names bind to whatever monitor is on them.
    let fixture = Fixture::new(FakeDisplay::new([
        output("eDP-1", None, settings(0, true)),
        output("DP-1", Some(edid(9)), OutputConfig::Disabled),
    ]));
    import(&fixture, FITTING, None, None).unwrap();
    assert!(
        fixture.profiles()[0]
            .layout
            .outputs
            .contains_key(&monitor(9))
    );
}

#[test]
fn a_profile_of_another_setup_is_not_overwritten_by_name() {
    let fixture = Fixture::new(laptop_only());
    fixture
        .store()
        .profiles()
        .create(Profile {
            name: "taken".to_owned(),
            fingerprint: Fingerprint::new("other"),
            layout: extended(),
            hooks: Hooks::default(),
        })
        .unwrap();
    let error = import(&fixture, FITTING, Some("taken"), None).unwrap_err();
    assert!(
        matches!(
            &error,
            ImportError::NameTaken {
                kind: "profile",
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(fixture.profiles().len(), 1);
}

#[test]
fn an_unreadable_profile_file_stops_a_bound_import() {
    let fixture = Fixture::new(laptop_only());
    let profiles = fixture.dir.path().join("config/profiles");
    fs::create_dir_all(&profiles).unwrap();
    fs::write(profiles.join("bad.toml"), "not [valid").unwrap();
    let error = import(&fixture, FITTING, None, None).unwrap_err();
    assert!(
        matches!(&error, ImportError::Unreadable(files) if *files == ["bad.toml"]),
        "{error}"
    );
}

#[test]
fn a_script_without_an_enabled_output_is_refused_and_says_what_it_skipped() {
    let fixture = Fixture::new(laptop_only());
    for text in [
        "",
        "#!/bin/sh\necho hello\n",
        "xrandr --output eDP-1 --off\n",
    ] {
        let error = import(&fixture, text, Some("x"), None).unwrap_err();
        assert!(matches!(error, ImportError::NothingOn(_)), "{text}");
    }
    let error = import(&fixture, "#!/bin/sh\nrm -rf ~\n", Some("x"), None).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("line 2: not an xrandr command: rm"),
        "{error}"
    );
    assert_nothing_stored(&fixture);
}

#[test]
fn a_script_that_cannot_be_applied_is_refused() {
    let fixture = Fixture::new(laptop_only());
    let text = FITTING.replace("--pos 0x0", "--pos -10x0");
    let error = import(&fixture, &text, Some("x"), None).unwrap_err();
    assert!(matches!(error, ImportError::Invalid(_)), "{error}");
    assert_nothing_stored(&fixture);
}

#[test]
fn lines_that_cannot_be_read_are_reported_with_the_import() {
    let fixture = Fixture::new(laptop_only());
    let text = format!("{FITTING}sleep 1\nxrandr --output DP-1 --off --bogus\n");
    let imported = import(&fixture, &text, None, None).unwrap();
    assert!(!imported.warnings.is_empty());
    assert!(
        imported
            .warnings
            .iter()
            .any(|w| w.message.contains("sleep"))
    );
    assert_eq!(fixture.profiles().len(), 1);
}

#[test]
fn an_imported_script_is_never_run() {
    let fixture = Fixture::new(laptop_only());
    let marker = fixture.dir.path().join("ran");
    let text = format!("{FITTING}touch {}\n", marker.display());
    import(&fixture, &text, None, None).unwrap();
    assert!(!marker.exists());
}

#[test]
fn export_of_the_current_layout_reads_back_as_the_same_layout() {
    let fixture = Fixture::new(FakeDisplay::new([
        output("eDP-1", None, settings(0, false)),
        output("DP-1", Some(edid(1)), settings(1920, true)),
        Output {
            connection: Connection::Disconnected,
            current: OutputConfig::Disabled,
            ..output("HDMI-1", None, OutputConfig::Disabled)
        },
    ]));
    let script = export(&fixture, None).unwrap();
    assert!(script.starts_with("#!/bin/sh\n"));
    let current = current_layout(&fixture.backend.query().unwrap());
    let parsed = parse_script(&script);
    assert!(parsed.warnings.is_empty());
    assert_eq!(parsed.layout, current);
    assert_eq!(script, emit_script(&current));
}

#[test]
fn export_of_a_profile_names_the_connectors_its_monitors_are_on_now() {
    let fixture = Fixture::new(laptop_only());
    // Saved when the external monitor sat on another connector.
    fixture
        .store()
        .profiles()
        .create(Profile {
            name: "desk".to_owned(),
            fingerprint: Fingerprint::new("other"),
            layout: extended(),
            hooks: Hooks::default(),
        })
        .unwrap();
    let script = export(&fixture, Some("desk")).unwrap();
    assert_eq!(parse_script(&script).layout, extended_resolved());
}

#[test]
fn export_finds_an_unbound_layout_and_prefers_a_profile_of_the_same_name() {
    let fixture = Fixture::new(laptop_only());
    fixture
        .store()
        .layouts()
        .create(UnboundLayout {
            name: "both".to_owned(),
            layout: extended(),
        })
        .unwrap();
    let script = export(&fixture, Some("both")).unwrap();
    assert_eq!(parse_script(&script).layout, extended_resolved());

    fixture
        .store()
        .profiles()
        .create(Profile {
            name: "both".to_owned(),
            fingerprint: Fingerprint::new("other"),
            layout: Layout {
                outputs: [(MonitorId::Internal, settings(0, true))].into(),
            },
            hooks: Hooks::default(),
        })
        .unwrap();
    let script = export(&fixture, Some("both")).unwrap();
    assert_eq!(parse_script(&script).layout, laptop_resolved());
}

#[test]
fn export_fails_for_an_unknown_name_and_for_monitors_that_are_not_connected() {
    let fixture = Fixture::new(laptop_only());
    assert!(matches!(
        export(&fixture, Some("nope")).unwrap_err(),
        ExportError::NotFound(_)
    ));
    fixture
        .store()
        .layouts()
        .create(UnboundLayout {
            name: "far".to_owned(),
            layout: Layout {
                outputs: [(monitor(7), settings(0, true))].into(),
            },
        })
        .unwrap();
    let error = export(&fixture, Some("far")).unwrap_err();
    assert!(matches!(error, ExportError::Resolve(_)), "{error}");
    let message = error.to_string();
    assert!(message.contains("not connected"), "{message}");
    assert!(!message.contains("MonitorNotConnected"), "{message}");
}

#[test]
fn export_of_an_imported_layout_for_an_absent_connector_says_why() {
    let fixture = Fixture::new(laptop_only());
    import(&fixture, FOREIGN, None, Some("travel")).unwrap();
    let error = export(&fixture, Some("travel")).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("known only by its fallback identity (fallback:"),
        "{message}"
    );
    assert!(
        message.contains("imported again on the machine it is exported on"),
        "{message}"
    );
    // Only the start of the 64-digit id is shown.
    let shown = message
        .split("(fallback:")
        .nth(1)
        .unwrap()
        .split("...)")
        .next()
        .unwrap();
    assert_eq!(shown.len(), 8, "{message}");
    assert!(!message.contains("MonitorNotConnected"), "{message}");
}

#[test]
fn export_refuses_a_layout_a_script_cannot_say() {
    let fixture = Fixture::new(laptop_only());
    fixture
        .store()
        .layouts()
        .create(UnboundLayout {
            name: "twice".to_owned(),
            layout: Layout {
                outputs: [
                    (MonitorId::Internal, settings(0, true)),
                    (monitor(1), settings(1920, true)),
                ]
                .into(),
            },
        })
        .unwrap();
    assert!(matches!(
        export(&fixture, Some("twice")).unwrap_err(),
        ExportError::Invalid(_)
    ));
}

#[test]
fn what_export_writes_imports_back_to_the_same_profile_layout() {
    let source = Fixture::new(FakeDisplay::new([
        output("eDP-1", None, settings(0, false)),
        output("DP-1", Some(edid(1)), settings(1920, true)),
    ]));
    let script = export(&source, None).unwrap();
    let target = Fixture::new(FakeDisplay::new([
        output("eDP-1", None, OutputConfig::Disabled),
        output("DP-1", Some(edid(1)), OutputConfig::Disabled),
    ]));
    import(&target, &script, None, None).unwrap();
    assert_eq!(target.profiles()[0].layout, extended());
}
