use super::*;
use crate::model::{Connection, Mode, RefreshRate, Rotation, Scale, ScaleFactor};

fn mode(width: u32, height: u32) -> Mode {
    Mode {
        width,
        height,
        refresh: RefreshRate::from_millihertz(60_000),
        interlaced: false,
    }
}

fn output(name: &str, preferred: Mode) -> Output {
    Output {
        connector: ConnectorName::new(name),
        connection: Connection::Connected,
        modes: vec![preferred],
        preferred_mode: Some(preferred),
        current: OutputConfig::Disabled,
        edid: None,
    }
}

fn at(x: i32, y: i32, width: u32, height: u32) -> OutputSettings {
    OutputSettings {
        mode: mode(width, height).into(),
        position: Position { x, y },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary: false,
    }
}

fn layout(outputs: &[(&str, OutputSettings)]) -> ResolvedLayout {
    ResolvedLayout {
        outputs: outputs
            .iter()
            .map(|(name, settings)| (ConnectorName::new(*name), OutputConfig::Enabled(*settings)))
            .collect(),
    }
}

/// Fits `stored` on a laptop whose panel `eDP-1` offers only `panel`, beside 1920x1080
/// monitors, and returns where each output ends up, by connector.
fn fit(
    panel: Mode,
    stored: &[(&str, OutputSettings)],
) -> Result<Vec<(String, i32, i32)>, PanelUnfit> {
    let outputs: Vec<Output> = stored
        .iter()
        .map(|(name, _)| {
            let offered = if *name == "eDP-1" {
                panel
            } else {
                mode(1920, 1080)
            };
            output(name, offered)
        })
        .collect();
    let mut fitted = layout(stored);
    let before = fitted.clone();
    let result = use_preferred_modes(&outputs, &mut fitted);
    if result.is_err() {
        assert_eq!(fitted, before, "a refused layout is left alone");
    }
    result?;
    Ok(fitted
        .outputs
        .iter()
        .map(|(name, config)| {
            let position = config.settings().unwrap().position;
            (name.to_string(), position.x, position.y)
        })
        .collect())
}

fn positions(expected: &[(&str, i32, i32)]) -> Vec<(String, i32, i32)> {
    expected
        .iter()
        .map(|(name, x, y)| (name.to_string(), *x, *y))
        .collect()
}

#[test]
fn the_preferred_mode_replaces_only_the_missing_one_of_the_panel() {
    let panel = output("eDP-1", mode(2560, 1600));
    let external = output("DP-1", mode(1920, 1080));
    let mut target = layout(&[
        ("eDP-1", at(0, 0, 1920, 1080)),
        ("DP-1", at(1920, 0, 3840, 2160)),
    ]);
    let replaced = use_preferred_modes(&[panel, external], &mut target).unwrap();
    assert_eq!(
        replaced,
        [PanelMode {
            output: ConnectorName::new("eDP-1"),
            stored: mode(1920, 1080).into(),
            used: mode(2560, 1600).into(),
        }]
    );
    // The external monitor keeps the mode it does not offer, for the caller to refuse.
    assert_eq!(
        target,
        layout(&[
            ("eDP-1", at(0, 0, 2560, 1600)),
            ("DP-1", at(2560, 0, 3840, 2160)),
        ])
    );
}

#[test]
fn an_offered_mode_or_no_preferred_mode_changes_nothing() {
    let stored = layout(&[("eDP-1", at(0, 0, 1920, 1080))]);
    let mut target = stored.clone();
    let offered = output("eDP-1", mode(1920, 1080));
    assert_eq!(use_preferred_modes(&[offered], &mut target), Ok(Vec::new()));
    let mut unnamed = output("eDP-1", mode(1280, 720));
    unnamed.preferred_mode = None;
    assert_eq!(use_preferred_modes(&[unnamed], &mut target), Ok(Vec::new()));
    assert_eq!(target, stored);
}

#[test]
fn neighbours_right_and_below_follow_a_larger_and_a_smaller_panel() {
    for (panel, right, below) in [(mode(2560, 1440), 2560, 1440), (mode(1366, 768), 1366, 768)] {
        let fitted = fit(
            panel,
            &[
                ("eDP-1", at(0, 0, 1920, 1080)),
                ("DP-1", at(1920, 0, 1920, 1080)),
                ("DP-2", at(3840, 0, 1920, 1080)),
                ("DP-3", at(0, 1080, 1366, 1080)),
            ],
        );
        // DP-3 keeps its place under the panel's left edge.
        assert_eq!(
            fitted,
            Ok(positions(&[
                ("DP-1", right, 0),
                ("DP-2", right + 1920, 0),
                ("DP-3", 0, below),
                ("eDP-1", 0, 0),
            ]))
        );
    }
}

#[test]
fn a_neighbour_left_of_the_panel_stays() {
    let fitted = fit(
        mode(2560, 1440),
        &[
            ("DP-1", at(0, 0, 1920, 1080)),
            ("eDP-1", at(1920, 0, 1920, 1080)),
        ],
    );
    assert_eq!(fitted, Ok(positions(&[("DP-1", 0, 0), ("eDP-1", 1920, 0)])));
}

#[test]
fn rotation_and_scale_decide_how_far_neighbours_move() {
    let mut panel = at(0, 0, 1920, 1080);
    panel.rotation = Rotation::Left;
    let factor = ScaleFactor::from_f64(2.0).unwrap();
    panel.scale = Scale {
        x: factor,
        y: factor,
    };
    let fitted = fit(
        mode(1280, 800),
        &[("eDP-1", panel), ("DP-1", at(2160, 0, 1920, 1080))],
    );
    assert_eq!(fitted, Ok(positions(&[("DP-1", 1600, 0), ("eDP-1", 0, 0)])));
}

#[test]
fn a_gap_the_user_chose_is_kept() {
    let fitted = fit(
        mode(2560, 1440),
        &[
            ("eDP-1", at(0, 0, 1920, 1080)),
            ("DP-1", at(2000, 0, 1920, 1080)),
        ],
    );
    assert_eq!(fitted, Ok(positions(&[("DP-1", 2640, 0), ("eDP-1", 0, 0)])));
}

#[test]
fn a_new_overlap_is_refused() {
    // In a smaller panel the monitor below moves up and the one on the right moves left,
    // into each other.
    let unfit = fit(
        mode(1366, 768),
        &[
            ("eDP-1", at(0, 0, 1920, 1080)),
            ("DP-1", at(1920, 0, 1920, 1080)),
            ("DP-2", at(0, 1080, 1920, 1080)),
        ],
    );
    assert_eq!(
        unfit,
        Err(PanelUnfit {
            output: ConnectorName::new("eDP-1"),
            stored: mode(1920, 1080).into(),
            preferred: mode(1366, 768).into(),
        })
    );
}

#[test]
fn a_lost_shared_edge_is_refused() {
    // The monitor below touches only the right half of the panel, which a narrow panel no
    // longer reaches.
    let fitted = fit(
        mode(800, 600),
        &[
            ("eDP-1", at(0, 0, 1920, 1080)),
            ("DP-1", at(1000, 1080, 1920, 1080)),
        ],
    );
    assert!(fitted.is_err(), "{fitted:?}");
}

#[test]
fn a_new_gap_is_refused() {
    // As above with a narrow monitor below: the two now face each other across the space
    // left under the panel.
    let fitted = fit(
        mode(1366, 768),
        &[
            ("eDP-1", at(0, 0, 1920, 1080)),
            ("DP-1", at(1920, 0, 1920, 1080)),
            ("DP-2", at(0, 1080, 1000, 1080)),
        ],
    );
    assert!(fitted.is_err(), "{fitted:?}");
}

#[test]
fn a_mirror_that_would_no_longer_match_is_refused() {
    let fitted = fit(
        mode(1280, 720),
        &[
            ("eDP-1", at(0, 0, 1920, 1080)),
            ("DP-1", at(0, 0, 1920, 1080)),
        ],
    );
    assert!(fitted.is_err(), "{fitted:?}");
}

#[test]
fn a_monitor_in_another_row_stays_beside_a_panel_under_the_left_one() {
    for panel in [mode(2560, 1600), mode(1366, 768)] {
        let fitted = fit(
            panel,
            &[
                ("DP-1", at(0, 0, 1920, 1080)),
                ("DP-2", at(1920, 0, 1920, 1080)),
                ("eDP-1", at(0, 1080, 1920, 1080)),
            ],
        );
        assert_eq!(
            fitted,
            Ok(positions(&[
                ("DP-1", 0, 0),
                ("DP-2", 1920, 0),
                ("eDP-1", 0, 1080),
            ]))
        );
    }
}

#[test]
fn monitors_under_a_panel_above_the_left_one_move_down_or_up_together() {
    for (panel, below) in [(mode(2560, 1600), 1600), (mode(1366, 768), 768)] {
        let fitted = fit(
            panel,
            &[
                ("eDP-1", at(0, 0, 1920, 1080)),
                ("DP-1", at(0, 1080, 1920, 1080)),
                ("DP-2", at(1920, 1080, 1920, 1080)),
            ],
        );
        assert_eq!(
            fitted,
            Ok(positions(&[
                ("DP-1", 0, below),
                ("DP-2", 1920, below),
                ("eDP-1", 0, 0),
            ]))
        );
    }
}

#[test]
fn monitors_stacked_right_of_the_panel_stay_stacked() {
    for (panel, right) in [(mode(1920, 1200), 1920), (mode(2560, 1600), 2560)] {
        let fitted = fit(
            panel,
            &[
                ("eDP-1", at(0, 0, 1920, 1080)),
                ("DP-1", at(1920, 0, 1920, 1080)),
                ("DP-2", at(1920, 1080, 1920, 1080)),
            ],
        );
        assert_eq!(
            fitted,
            Ok(positions(&[
                ("DP-1", right, 0),
                ("DP-2", right, 1080),
                ("eDP-1", 0, 0),
            ]))
        );
    }
}

#[test]
fn a_preferred_mode_the_panel_does_not_offer_is_not_used() {
    let stored = layout(&[("eDP-1", at(0, 0, 1920, 1080))]);
    let mut target = stored.clone();
    let mut panel = output("eDP-1", mode(1280, 720));
    panel.preferred_mode = Some(mode(2560, 1440));
    assert_eq!(use_preferred_modes(&[panel], &mut target), Ok(Vec::new()));
    assert_eq!(target, stored);
}

#[test]
fn every_output_beyond_an_edge_moves_when_that_keeps_the_arrangement() {
    // DP-2 is right of the panel but in another row, so it could stay; nothing ties it to
    // an output that stays, so it moves with the rest (first rule).
    for (panel, right) in [(mode(2560, 1600), 2560), (mode(1366, 768), 1366)] {
        let fitted = fit(
            panel,
            &[
                ("DP-2", at(1920, 0, 1920, 1080)),
                ("eDP-1", at(0, 1080, 1920, 1080)),
            ],
        );
        assert_eq!(
            fitted,
            Ok(positions(&[("DP-2", right, 0), ("eDP-1", 0, 1080)]))
        );
    }
}

#[test]
fn only_outputs_level_with_the_panel_move_along_both_axes_as_a_last_resort() {
    // DP-2 stays next to DP-1 above the panel, and DP-4 stays under DP-3 beside it, so
    // neither axis can move every output: only DP-5, level with the panel's row, moves.
    let fitted = fit(
        mode(2560, 1600),
        &[
            ("DP-1", at(0, 0, 1920, 1080)),
            ("DP-2", at(1920, 0, 1920, 1080)),
            ("DP-3", at(-1920, 1080, 1920, 1080)),
            ("DP-4", at(-1920, 2160, 1920, 1080)),
            ("DP-5", at(1920, 1080, 1920, 1080)),
            ("eDP-1", at(0, 1080, 1920, 1080)),
        ],
    );
    assert_eq!(
        fitted,
        Ok(positions(&[
            ("DP-1", 0, 0),
            ("DP-2", 1920, 0),
            ("DP-3", -1920, 1080),
            ("DP-4", -1920, 2160),
            ("DP-5", 2560, 1080),
            ("eDP-1", 0, 1080),
        ]))
    );
}
