//! The settings of the selected output (R-GUI-2).

use crabrandr_core::model::{Capabilities, Orientation, Reflection, RefreshRate, ScaleFactor};

use super::*;
use crate::editor::settings::{Edit, ROTATIONS, Resolution, SCALES, rate_label, scale_label};

fn hz(hz: f64) -> Option<RefreshRate> {
    Some(RefreshRate::from_hz(hz).unwrap())
}

fn mode(width: u32, height: u32, rate: f64) -> Mode {
    Mode {
        width,
        height,
        refresh: hz(rate),
        interlaced: false,
    }
}

const FULL_HD: Resolution = Resolution {
    width: 1920,
    height: 1080,
    interlaced: false,
};
const HD: Resolution = Resolution {
    width: 1280,
    height: 720,
    interlaced: false,
};

/// An output at 1920x1080 and 75 Hz that also does other things; it prefers 60 Hz.
fn rich(connector: &str, x: i32) -> Monitor {
    let mut settings = settings(x, 0, 1920, 1080);
    settings.mode.refresh = hz(75.0);
    Monitor {
        modes: vec![
            mode(1280, 720, 50.0),
            mode(1920, 1080, 60.0),
            mode(1920, 1080, 75.0),
            mode(1280, 720, 60.0),
            Mode {
                interlaced: true,
                ..mode(1920, 1080, 60.0)
            },
        ],
        preferred_mode: Some(mode(1920, 1080, 60.0)),
        ..monitor(connector, OutputConfig::Enabled(settings))
    }
}

fn current(editor: &Editor, monitor: usize) -> OutputSettings {
    *editor.monitors[monitor].config.settings().unwrap()
}

#[test]
fn only_the_modes_of_the_output_are_offered() {
    let output = rich("DP-1", 0);
    let interlaced = Resolution {
        interlaced: true,
        ..FULL_HD
    };
    assert_eq!(output.resolutions(), [FULL_HD, interlaced, HD]);
    assert_eq!(output.rates(FULL_HD), [hz(75.0), hz(60.0)]);
    assert_eq!(output.rates(HD), [hz(60.0), hz(50.0)]);
    assert_eq!(output.rates(interlaced), [hz(60.0)]);

    let mut editor = editor([output]);
    let before = editor.monitors.clone();
    let no = Resolution {
        width: 800,
        height: 600,
        interlaced: false,
    };
    for edit in [
        Edit::Resolution(no),
        Edit::Refresh(hz(50.0)),
        Edit::Refresh(None),
        Edit::Scale(Scale::uniform(3.0).unwrap()),
        Edit::Select(7),
    ] {
        editor.edit(edit);
        assert_eq!(editor.monitors, before, "{edit:?}");
    }
}

#[test]
fn a_new_resolution_keeps_the_rate_or_takes_the_preferred_or_the_highest() {
    let mut editor = editor([rich("DP-1", 0)]);
    let mode_of = |editor: &Editor| current(editor, 0).mode;
    // Chosen again, it keeps 75 Hz rather than going to the preferred 60.
    editor.edit(Edit::Resolution(FULL_HD));
    assert_eq!(mode_of(&editor), mode(1920, 1080, 75.0).into());
    // 75 Hz is not offered there, and the preferred mode is another size.
    editor.edit(Edit::Resolution(HD));
    assert_eq!(mode_of(&editor), mode(1280, 720, 60.0).into());
    editor.edit(Edit::Refresh(hz(50.0)));
    assert_eq!(mode_of(&editor), mode(1280, 720, 50.0).into());
    // 50 Hz is not offered there: the preferred 60, not the higher 75.
    editor.edit(Edit::Resolution(FULL_HD));
    assert_eq!(mode_of(&editor), mode(1920, 1080, 60.0).into());
    // Offered at both: kept.
    editor.edit(Edit::Resolution(HD));
    assert_eq!(mode_of(&editor), mode(1280, 720, 60.0).into());
}

#[test]
fn an_output_without_rates_offers_none() {
    let unrated = Mode {
        refresh: None,
        ..mode(1920, 1080, 60.0)
    };
    let output = Monitor {
        modes: vec![unrated],
        ..monitor("DP-1", OutputConfig::Disabled)
    };
    assert_eq!(output.rates(FULL_HD), [None]);
    assert_eq!(output.at(FULL_HD, hz(60.0)), Some(unrated.into()));
}

#[test]
fn rotation_reflection_scale_and_primary_are_set_on_the_selected_output() {
    let mut editor = editor([rich("eDP-1", 0), rich("DP-1", 1920)]);
    editor.edit(Edit::Select(1));
    let untouched = current(&editor, 0);
    let scale = Scale::uniform(1.5).unwrap();
    for edit in [
        Edit::Rotation(Rotation::Right),
        Edit::Reflection(Reflection::Xy),
        Edit::Scale(scale),
        Edit::Primary(true),
    ] {
        editor.edit(edit);
    }
    let set = current(&editor, 1);
    assert_eq!(
        (set.rotation, set.reflection, set.scale, set.primary),
        (Rotation::Right, Reflection::Xy, scale, true)
    );
    assert_eq!(footprint(&set), (1620, 2880));
    assert_eq!(current(&editor, 0), untouched);
}

#[test]
fn only_what_the_crtcs_can_do_is_offered() {
    let can = |rotation, reflection, scalable| Orientation {
        rotation,
        reflection,
        scalable,
    };
    let mut output = rich("DP-1", 0);
    output.capabilities = Some(Capabilities {
        orientations: vec![
            can(Rotation::Normal, Reflection::Normal, true),
            can(Rotation::Left, Reflection::Normal, false),
            can(Rotation::Normal, Reflection::X, false),
        ],
    });
    let settings = *output.config.settings().unwrap();
    assert_eq!(
        output.rotations(&settings),
        [Rotation::Normal, Rotation::Left]
    );
    assert_eq!(
        output.reflections(&settings),
        [Reflection::Normal, Reflection::X]
    );
    assert_eq!(output.scales(&settings).len(), SCALES.len());

    let mut editor = editor([output]);
    let before = editor.monitors.clone();
    editor.edit(Edit::Rotation(Rotation::Inverted));
    editor.edit(Edit::Reflection(Reflection::Y));
    assert_eq!(editor.monitors, before);

    // Turned left it cannot be scaled.
    editor.edit(Edit::Rotation(Rotation::Left));
    let turned = current(&editor, 0);
    assert_eq!(editor.monitors[0].scales(&turned), [Scale::ONE]);
    editor.edit(Edit::Scale(Scale::uniform(2.0).unwrap()));
    assert_eq!(current(&editor, 0), turned);

    // Scaled, it cannot be turned left.
    editor.edit(Edit::Rotation(Rotation::Normal));
    editor.edit(Edit::Scale(Scale::uniform(2.0).unwrap()));
    let scaled = current(&editor, 0);
    assert_eq!(editor.monitors[0].rotations(&scaled), [Rotation::Normal]);
}

#[test]
fn a_scale_from_elsewhere_stays_listed() {
    let mut output = rich("DP-1", 0);
    let odd = Scale::new(1.6, 1.2).unwrap();
    let OutputConfig::Enabled(settings) = &mut output.config else {
        panic!();
    };
    settings.scale = odd;
    let settings = *settings;
    let offered = output.scales(&settings);
    assert_eq!(offered.len(), SCALES.len() + 1);
    assert_eq!(scale_label(odd), "1.6x1.2");
    assert_eq!(scale_label(Scale::uniform(0.8).unwrap()), "0.8");
    assert!(offered.contains(&odd));
}

#[test]
fn only_one_output_is_primary() {
    let mut editor = editor([rich("eDP-1", 0), rich("DP-1", 1920)]);
    let primaries = |editor: &Editor| [0, 1].map(|i| current(editor, i).primary);
    editor.edit(Edit::Primary(true));
    editor.edit(Edit::Select(1));
    editor.edit(Edit::Primary(true));
    assert_eq!(primaries(&editor), [false, true]);
    editor.edit(Edit::Primary(false));
    assert_eq!(primaries(&editor), [false, false]);
}

#[test]
fn the_last_enabled_output_stays_on() {
    let mut editor = editor([rich("eDP-1", 0), rich("DP-1", 1920)]);
    assert!(editor.can_toggle());
    editor.edit(Edit::Enabled(false));
    // What is left starts at 0,0.
    assert_eq!(positions(&editor), [(0, 0)]);
    assert_eq!(editor.notes(), ["Off: eDP-1"]);

    editor.edit(Edit::Select(1));
    assert!(!editor.can_toggle());
    editor.edit(Edit::Enabled(false));
    assert!(editor.monitors[1].config.is_enabled());
}

#[test]
fn nothing_but_enabling_applies_to_an_output_that_is_off() {
    let off = Monitor {
        config: OutputConfig::Disabled,
        ..rich("DP-1", 0)
    };
    let mut editor = editor([rich("eDP-1", 0), off]);
    editor.edit(Edit::Select(1));
    let before = editor.monitors.clone();
    for edit in [
        Edit::Primary(true),
        Edit::Resolution(HD),
        Edit::Rotation(Rotation::Left),
    ] {
        editor.edit(edit);
        assert_eq!(editor.monitors, before, "{edit:?}");
    }
}

#[test]
fn an_output_turned_on_takes_its_preferred_mode_to_the_right_of_the_others() {
    let off = Monitor {
        config: OutputConfig::Disabled,
        ..rich("DP-1", 0)
    };
    let mut editor = editor([on("eDP-1", 0, 0), on("DP-2", 0, 1080), off]);
    editor.edit(Edit::Select(2));
    editor.edit(Edit::Enabled(true));
    let mut expected = settings(1920, 0, 1920, 1080);
    expected.mode = mode(1920, 1080, 60.0).into();
    assert_eq!(current(&editor, 2), expected);
    assert_eq!(current(&editor, 0).position, Position { x: 0, y: 0 });
    assert_eq!(current(&editor, 1).position, Position { x: 0, y: 1080 });
    assert!(editor.notes().is_empty());
}

#[test]
fn without_a_preferred_mode_the_best_one_is_taken() {
    let mut output = Monitor {
        config: OutputConfig::Disabled,
        preferred_mode: None,
        ..rich("DP-1", 0)
    };
    assert_eq!(output.default_mode(), Some(mode(1920, 1080, 75.0)));
    output.modes.clear();
    let mut editor = editor([on("eDP-1", 0, 0), output]);
    editor.edit(Edit::Select(1));
    assert!(!editor.can_toggle());
    editor.edit(Edit::Enabled(true));
    assert!(!editor.monitors[1].config.is_enabled());
}

#[test]
fn an_output_no_crtc_can_drive_cannot_be_turned_on() {
    let off = Monitor {
        config: OutputConfig::Disabled,
        capabilities: Some(Capabilities::default()),
        ..rich("DP-1", 0)
    };
    let mut editor = editor([on("eDP-1", 0, 0), off]);
    editor.edit(Edit::Select(1));
    assert!(!editor.can_toggle());
}

#[test]
fn a_change_of_size_leaves_the_others_together_and_shows_what_it_breaks() {
    let mut editor = editor([rich("A", 0), rich("B", 1920), rich("C", 3840)]);
    editor.edit(Edit::Select(1));
    editor.edit(Edit::Rotation(Rotation::Left));
    assert_eq!(positions(&editor), [(0, 0), (1920, 0), (3840, 0)]);
    assert_eq!(editor.notes(), ["Gap: B and C are 840 pixels apart across"]);
    editor.edit(Edit::Scale(Scale::uniform(2.0).unwrap()));
    assert_eq!(positions(&editor), [(0, 0), (1920, 0), (3840, 0)]);
    assert_eq!(editor.notes(), ["Overlap: B and C share 240x1080 pixels"]);
}

#[test]
fn a_change_that_covers_the_same_moves_nothing() {
    let mut editor = editor([rich("A", 100), rich("B", 2020)]);
    for edit in [
        Edit::Primary(true),
        Edit::Refresh(hz(60.0)),
        Edit::Reflection(Reflection::X),
        Edit::Rotation(Rotation::Inverted),
    ] {
        editor.edit(edit);
        assert_eq!(positions(&editor), [(100, 0), (2020, 0)], "{edit:?}");
    }
}

#[test]
fn random_edits_keep_the_layout_one_that_can_be_applied() {
    let mut random = Random(0x2545_F491_4F6C_DD1D);
    for _ in 0..500 {
        let mut editor = editor(random_monitors(&mut random).into_iter().map(|m| {
            let rich = rich("x", 0);
            Monitor {
                modes: rich.modes,
                preferred_mode: rich.preferred_mode,
                ..m
            }
        }));
        for _ in 0..40 {
            let before = editor.monitors.clone();
            let n = before.len() as u64;
            let edit = match random.below(7) {
                0 => Edit::Select(random.below(n) as usize),
                1 => Edit::Enabled(random.below(2) == 0),
                2 => Edit::Resolution(HD),
                3 => Edit::Resolution(FULL_HD),
                4 => Edit::Rotation(ROTATIONS[random.below(4) as usize]),
                5 => Edit::Scale(Scale::uniform(SCALES[random.below(8) as usize]).unwrap()),
                _ => Edit::Primary(random.below(2) == 0),
            };
            editor.edit(edit);

            let enabled = editor.placed().0.len();
            assert!(enabled >= 1, "{edit:?} {before:?}");
            let primary = editor
                .monitors
                .iter()
                .filter(|m| m.config.settings().is_some_and(|s| s.primary))
                .count();
            assert!(primary <= 1, "{edit:?}");
            // Every output not selected moved by the same amount.
            let shifts: std::collections::HashSet<_> = before
                .iter()
                .zip(&editor.monitors)
                .enumerate()
                .filter(|&(i, _)| i != editor.selected)
                .filter_map(|(_, (was, is))| {
                    let (was, is) = (was.config.settings()?, is.config.settings()?);
                    assert_eq!(
                        (was.mode, was.rotation, was.scale),
                        (is.mode, is.rotation, is.scale)
                    );
                    Some((
                        is.position.x - was.position.x,
                        is.position.y - was.position.y,
                    ))
                })
                .collect();
            assert!(shifts.len() <= 1, "{edit:?} {before:?}");
            assert_no_unreported_overlap(&editor);
            assert_eq!(origin(&editor.placed().1), (0, 0), "{edit:?} {before:?}");
        }
    }
}

#[test]
fn what_the_output_offers_and_can_do_is_read_from_the_display() {
    let mut harness = harness();
    let display = FakeDisplay::new([Output {
        connector: ConnectorName::new("DP-1"),
        connection: Connection::Connected,
        modes: vec![mode(1920, 1080, 60.0), mode(1280, 720, 60.0)],
        preferred_mode: Some(mode(1280, 720, 60.0)),
        current: OutputConfig::Disabled,
        edid: None,
    }]);
    let able = Capabilities {
        orientations: vec![Orientation {
            rotation: Rotation::Normal,
            reflection: Reflection::Normal,
            scalable: false,
        }],
    };
    display.set_capabilities(ConnectorName::new("DP-1"), able.clone());
    harness.session.connect = Box::new(move || Ok(Box::new(display.backend())));

    let [read] = &read(&harness.session).unwrap()[..] else {
        panic!();
    };
    assert_eq!(read.modes.len(), 2);
    assert_eq!(read.preferred_mode, Some(mode(1280, 720, 60.0)));
    assert_eq!(read.capabilities, Some(able));
}

#[test]
fn an_output_turned_on_starts_level_with_the_rightmost_one() {
    let off = Monitor {
        config: OutputConfig::Disabled,
        ..rich("DP-3", 0)
    };
    let mut editor = editor([on("eDP-1", 0, 0), on("DP-2", 1920, 300), off]);
    editor.edit(Edit::Select(2));
    editor.edit(Edit::Enabled(true));
    assert_eq!(current(&editor, 2).position, Position { x: 3840, y: 300 });
    assert!(editor.notes().is_empty());
}

/// `0.8` as RandR may hand it back, one step of 1/65536 off.
fn nearly(factor: f64, step: i64) -> Scale {
    let fixed = Scale::uniform(factor).unwrap().x.to_fixed();
    let off = ScaleFactor::from_fixed(u32::try_from(i64::from(fixed) + step).unwrap()).unwrap();
    Scale { x: off, y: off }
}

#[test]
fn a_scale_within_a_step_of_an_offered_one_is_that_one() {
    for step in [-1, 1] {
        let mut output = rich("DP-1", 0);
        let OutputConfig::Enabled(settings) = &mut output.config else {
            panic!();
        };
        settings.scale = nearly(0.8, step);
        let settings = *settings;
        let eight = Scale::uniform(0.8).unwrap();
        assert_ne!(settings.scale, eight);
        assert_eq!(output.shown_scale(&settings), eight);
        let offered = output.scales(&settings);
        assert_eq!(offered.len(), SCALES.len());
        let labels: Vec<String> = offered.into_iter().map(scale_label).collect();
        let mut unique = labels.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), labels.len(), "{labels:?}");
    }
    // Two steps off is another scale, kept apart.
    let mut output = rich("DP-1", 0);
    let OutputConfig::Enabled(settings) = &mut output.config else {
        panic!();
    };
    settings.scale = nearly(0.8, 2);
    let settings = *settings;
    assert_eq!(output.shown_scale(&settings), settings.scale);
    assert_eq!(output.scales(&settings).len(), SCALES.len() + 1);
}

#[test]
fn rates_that_read_alike_are_told_apart() {
    let rates = [hz(60.0), hz(59.999), hz(50.0), None];
    assert_eq!(rate_label(hz(60.0), &rates), "60.000 Hz");
    assert_eq!(rate_label(hz(59.999), &rates), "59.999 Hz");
    assert_eq!(rate_label(hz(50.0), &rates), "50.00 Hz");
    assert_eq!(rate_label(None, &rates), "Automatic");
    assert_eq!(rate_label(hz(60.0), &[hz(60.0), hz(59.94)]), "60.00 Hz");
}

#[test]
fn a_greyed_out_enabled_box_says_why() {
    let off = |output: Monitor| Monitor {
        config: OutputConfig::Disabled,
        ..output
    };
    let reason = |monitor: Monitor| {
        let mut editor = editor([on("eDP-1", 0, 0), monitor]);
        editor.edit(Edit::Select(1));
        editor.toggle_blocked()
    };
    assert_eq!(reason(off(rich("DP-1", 0))), None);
    let no_mode = Monitor {
        modes: Vec::new(),
        preferred_mode: None,
        ..off(rich("DP-1", 0))
    };
    assert!(reason(no_mode).unwrap().contains("no mode"));
    let no_crtc = Monitor {
        capabilities: Some(Capabilities::default()),
        ..off(rich("DP-1", 0))
    };
    assert!(reason(no_crtc).unwrap().contains("CRTC"));
    let only = editor([on("eDP-1", 0, 0)]);
    assert!(only.toggle_blocked().unwrap().contains("last enabled"));
}

/// The reason is part of the settings panel: one more row than when there is none.
#[test]
fn the_reason_is_shown_in_the_panel() {
    use iced_core::Widget as _;
    let rows = |editor: &Editor| editor.panel().as_widget().children().len();
    let mut free = editor([on("eDP-1", 0, 0), on("DP-1", 1920, 0)]);
    free.edit(Edit::Select(1));
    assert!(free.toggle_blocked().is_none());
    let only = editor([on("eDP-1", 0, 0)]);
    assert!(only.toggle_blocked().is_some());
    assert_eq!(rows(&only), rows(&free) + 1);
}

#[test]
fn an_edit_during_a_drag_ends_the_drag_first() {
    let mut editor = two();
    hold(&mut editor, RIGHT, (-3800.0, 30.0), true);
    assert_eq!(positions(&editor), [(0, 0), (-1920, 0)]);
    editor.edit(Edit::Primary(true));
    // The release came before the edit: the layout starts at 0,0 again, and the edit
    // went to the output that was selected by the press.
    assert_eq!(positions(&editor), [(1920, 0), (0, 0)]);
    assert!(editor.drag.is_none());
    assert!(current(&editor, 1).primary);
}
