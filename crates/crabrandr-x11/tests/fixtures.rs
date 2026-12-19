//! Backend parsing against dumps of three synthetic setups (R-Q-4). The dumps are built
//! by hand: no real machine's EDID is committed (issue #91 tracks real captures).

use crabrandr_core::model::{Connection, Output, Rotation};
use crabrandr_x11::dump;
use crabrandr_x11::translate;

fn load(name: &str) -> (dump::Dump, Vec<Output>) {
    let path = format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(path).unwrap();
    let dump = dump::parse(&text).unwrap();
    let outputs = translate::outputs(&dump.state).unwrap();
    (dump, outputs)
}

fn find<'a>(outputs: &'a [Output], name: &str) -> &'a Output {
    outputs
        .iter()
        .find(|output| output.connector.as_str() == name)
        .unwrap_or_else(|| panic!("no output {name}"))
}

#[test]
fn laptop_only() {
    let (_, outputs) = load("laptop-only");
    assert_eq!(outputs.len(), 3);
    let panel = find(&outputs, "eDP-1");
    assert_eq!(panel.connection, Connection::Connected);
    assert!(panel.edid.is_some());
    let settings = panel.current.settings().unwrap();
    assert!(settings.primary);
    assert_eq!(panel.modes.len(), 2);
    for name in ["HDMI-1", "DP-1"] {
        let output = find(&outputs, name);
        assert_eq!(output.connection, Connection::Disconnected);
        assert!(!output.current.is_enabled());
        assert!(output.edid.is_none() && output.modes.is_empty());
    }
}

#[test]
fn docked_with_two_identical_monitors() {
    let (_, outputs) = load("docked-identical-monitors");
    assert_eq!(outputs.len(), 4);
    // The lid is closed: the panel is connected but off.
    let panel = find(&outputs, "eDP-1");
    assert_eq!(panel.connection, Connection::Connected);
    assert!(!panel.current.is_enabled());
    let (left, right) = (find(&outputs, "DP-1"), find(&outputs, "DP-2"));
    assert_eq!(left.edid, right.edid, "identical monitors share an EDID");
    assert!(left.edid.is_some());
    assert_eq!(left.current.settings().unwrap().position.x, 0);
    assert_eq!(right.current.settings().unwrap().position.x, 2560);
    assert!(left.current.settings().unwrap().primary);
    assert!(!right.current.settings().unwrap().primary);
}

#[test]
fn desktop_with_rotated_scaled_and_interlaced_outputs() {
    let (_, outputs) = load("desktop-rotated-scaled");
    let uhd = find(&outputs, "DP-0").current.settings().unwrap();
    assert_eq!(uhd.scale.x.to_fixed(), 98_304);
    assert_eq!(uhd.rotation, Rotation::Normal);
    let tv = find(&outputs, "HDMI-0");
    assert_eq!(tv.current.settings().unwrap().rotation, Rotation::Left);
    assert!(tv.modes.iter().any(|mode| mode.interlaced));
    assert_eq!(find(&outputs, "DP-2").connection, Connection::Unknown);
}

#[test]
fn fixtures_hold_only_synthetic_serials_and_no_machine_names() {
    for name in [
        "laptop-only",
        "docked-identical-monitors",
        "desktop-rotated-scaled",
    ] {
        let (dump, _) = load(name);
        assert!(dump.redacted, "{name}");
        assert_eq!(
            dump::redact(&dump.state),
            dump.state,
            "{name} is not redacted"
        );
        let text = std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        assert!(
            !text.contains("/home") && !text.contains("localhost"),
            "{name}"
        );
    }
}
