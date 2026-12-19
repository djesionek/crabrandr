//! Backend parsing against dumps of four synthetic setups (R-Q-4). The dumps are built
//! by hand: no real machine's EDID is committed (issue #91 tracks real captures).

use crabrandr_core::model::{Connection, Output, Rotation};
use crabrandr_x11::dump;
use crabrandr_x11::translate;

const FIXTURES: [&str; 4] = [
    "laptop-only",
    "docked-identical-monitors",
    "desktop-rotated-scaled",
    "mirrored-clones",
];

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
fn mirrored_clones_share_one_crtc() {
    let (dump, outputs) = load("mirrored-clones");
    let (left, right) = (find(&outputs, "DP-1"), find(&outputs, "DP-2"));
    let (left_on, right_on) = (
        left.current.settings().unwrap(),
        right.current.settings().unwrap(),
    );
    assert_eq!(
        left_on.mode, right_on.mode,
        "mirrored outputs show the same area"
    );
    assert_eq!(left_on.position, right_on.position);
    assert!(left.current.is_enabled());
    let crtcs: Vec<u32> = dump
        .state
        .outputs
        .iter()
        .filter(|output| output.crtc != 0)
        .map(|output| output.crtc)
        .collect();
    assert_eq!(crtcs, [50, 50]);
    assert!(!find(&outputs, "eDP-1").current.is_enabled());
}

#[test]
fn enabled_crtcs_of_a_fixture_do_not_overlap_and_fit_the_screen() {
    for name in FIXTURES {
        let (dump, _) = load(name);
        let areas: Vec<(i32, i32, i32, i32)> = dump
            .state
            .crtcs
            .iter()
            .filter(|crtc| crtc.mode != 0)
            .map(|crtc| {
                let (x, y) = (i32::from(crtc.x), i32::from(crtc.y));
                (x, y, x + i32::from(crtc.width), y + i32::from(crtc.height))
            })
            .collect();
        for (index, a) in areas.iter().enumerate() {
            assert!(
                a.2 <= i32::from(dump.screen.width) && a.3 <= i32::from(dump.screen.height),
                "{name}: {a:?} is outside the screen"
            );
            for b in &areas[index + 1..] {
                let apart = a.2 <= b.0 || b.2 <= a.0 || a.3 <= b.1 || b.3 <= a.1;
                assert!(apart, "{name}: {a:?} overlaps {b:?}");
            }
        }
    }
}

/// The filter names the Render extension defines, and none at all.
const RENDER_FILTERS: [&[u8]; 10] = [
    b"",
    b"nearest",
    b"bilinear",
    b"fast",
    b"good",
    b"best",
    b"convolution",
    b"binomial",
    b"gaussian",
    b"separable-convolution",
];

#[test]
fn fixtures_hold_only_synthetic_serials_and_no_machine_names() {
    for name in FIXTURES {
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
        // The filter name is the one other free text a dump holds: only Render's own.
        for crtc in &dump.state.crtcs {
            assert!(
                RENDER_FILTERS.contains(&crtc.filter.as_slice()),
                "{name}: CRTC {:#x} has filter {:?}",
                crtc.id,
                String::from_utf8_lossy(&crtc.filter)
            );
        }
    }
}
