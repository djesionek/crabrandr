//! Undo, redo and reset (R-GUI-9).

use crabrandr_core::model::Reflection;

use super::*;
use crate::editor::settings::{Edit, ROTATIONS, Resolution, SCALES};

const TURN: Edit = Edit::Rotation(Rotation::Left);

fn hz(hz: f64) -> Option<crabrandr_core::model::RefreshRate> {
    Some(crabrandr_core::model::RefreshRate::from_hz(hz).unwrap())
}

/// Monitors that offer something to choose for every setting.
fn random_rich_monitors(random: &mut Random) -> Vec<Monitor> {
    let mut modes = Vec::new();
    for (width, height) in [(1920, 1080), (1280, 720)] {
        for rate in [60.0, 75.0] {
            modes.push(Mode {
                width,
                height,
                refresh: hz(rate),
                interlaced: false,
            });
        }
    }
    let mut monitors = random_monitors(random);
    for monitor in &mut monitors {
        monitor.modes = modes.clone();
    }
    monitors
}

/// One thing a user may do: a drag, a choice in the sidebar, or now and then a reset.
fn random_action(random: &mut Random, editor: &mut Editor) {
    let edit = match random.below(12) {
        0..=2 => {
            let grab = random_grab(random, &editor.placed().1);
            let at = on_canvas(editor, grab);
            let snap = random.below(2) == 0;
            editor.update(Input::Press { at, canvas: CANVAS });
            for _ in 0..random.between(0, 3) {
                let at = random_pointer(random);
                editor.update(Input::Move { at, snap });
            }
            editor.update(Input::Release);
            return;
        }
        3 if random.below(4) == 0 => {
            editor.reset();
            return;
        }
        3 | 4 => Edit::Select(random.below(editor.monitors.len() as u64) as usize),
        5 => Edit::Enabled(random.below(2) == 0),
        6 => {
            let (width, height) = [(1920, 1080), (1280, 720)][random.below(2) as usize];
            Edit::Resolution(Resolution {
                width,
                height,
                interlaced: false,
            })
        }
        7 => Edit::Refresh(hz([60.0, 75.0][random.below(2) as usize])),
        8 => Edit::Rotation(ROTATIONS[random.below(4) as usize]),
        9 => Edit::Reflection([Reflection::Normal, Reflection::X][random.below(2) as usize]),
        10 => Edit::Scale(Scale::uniform(SCALES[random.below(8) as usize]).unwrap()),
        _ => Edit::Primary(random.below(2) == 0),
    };
    editor.edit(edit);
}

/// Each step on the way back and forth is a layout that was shown, and each thing done that
/// changed the layout is one step.
#[test]
fn as_many_undos_as_edits_give_the_starting_layout_and_redos_the_edited_one() {
    let mut random = Random(0x5851_F42D_4C95_7F2D);
    let mut all = 0;
    for _ in 0..300 {
        let mut editor = editor(random_rich_monitors(&mut random));
        let mut shown = vec![editor.monitors.clone()];
        for _ in 0..40 {
            random_action(&mut random, &mut editor);
            if shown.last() != Some(&editor.monitors) {
                shown.push(editor.monitors.clone());
            }
        }
        all += shown.len();

        for before in shown.iter().rev().skip(1) {
            assert!(editor.can_undo());
            editor.undo();
            assert_eq!(&editor.monitors, before);
        }
        assert!(!editor.can_undo() && !editor.has_edits());
        editor.undo();
        assert_eq!(editor.monitors, shown[0]);

        for after in &shown[1..] {
            assert!(editor.can_redo());
            editor.redo();
            assert_eq!(&editor.monitors, after);
        }
        assert!(!editor.can_redo());
        editor.redo();
        assert_eq!(Some(&editor.monitors), shown.last());
    }
    assert!(all > 5000, "{all}");
}

#[test]
fn a_drag_is_one_step_from_grab_to_release() {
    let mut editor = two();
    let at = on_canvas(&editor, RIGHT);
    editor.update(Input::Press { at, canvas: CANVAS });
    for step in 1..20 {
        let at = (at.0 - 10.0 * f64::from(step), at.1 + 5.0);
        editor.update(Input::Move { at, snap: false });
    }
    editor.update(Input::Release);
    assert_ne!(positions(&editor), [(0, 0), (1920, 0)]);

    editor.undo();
    assert_eq!(positions(&editor), [(0, 0), (1920, 0)]);
    assert!(!editor.can_undo());
}

#[test]
fn what_changes_nothing_is_no_step_and_leaves_what_can_be_done_again() {
    let mut editor = two();
    editor.edit(TURN);
    editor.undo();

    editor.edit(Edit::Select(1));
    editor.edit(Edit::Rotation(Rotation::Normal));
    editor.edit(Edit::Primary(false));
    editor.reset();
    // A click, and a drag there and back.
    let at = on_canvas(&editor, RIGHT);
    editor.update(Input::Press { at, canvas: CANVAS });
    editor.update(Input::Release);
    editor.update(Input::Press { at, canvas: CANVAS });
    for at in [(at.0 + 50.0, at.1), at] {
        editor.update(Input::Move { at, snap: false });
    }
    editor.update(Input::Release);

    assert!(!editor.can_undo() && editor.can_redo());
    // What is new takes the place of what was taken back.
    editor.edit(Edit::Primary(true));
    assert!(editor.can_undo() && !editor.can_redo());
}

#[test]
fn an_undo_during_a_drag_takes_that_drag_back() {
    let mut editor = two();
    editor.edit(Edit::Primary(true));
    hold(&mut editor, RIGHT, (-3800.0, 0.0), true);
    assert!(editor.can_undo());

    editor.undo();

    assert_eq!(positions(&editor), [(0, 0), (1920, 0)]);
    assert!(editor.monitors[0].config.settings().unwrap().primary);
    // The pointer is still down: moving it on moves nothing.
    editor.update(Input::Move {
        at: (0.0, 0.0),
        snap: true,
    });
    assert_eq!(positions(&editor), [(0, 0), (1920, 0)]);
    editor.redo();
    assert_eq!(positions(&editor), [(1920, 0), (0, 0)]);
}

#[test]
fn the_output_a_step_changed_is_selected_again() {
    let mut editor = two();
    editor.edit(Edit::Select(1));
    editor.edit(TURN);
    editor.edit(Edit::Select(0));
    editor.undo();
    assert_eq!(editor.selected, 1);
    editor.edit(Edit::Select(0));
    editor.redo();
    assert_eq!(editor.selected, 1);
}

#[test]
fn reset_shows_the_layout_on_screen_and_is_one_step() {
    let mut editor = two();
    let on_screen = editor.layout();
    editor.edit(TURN);
    drag(&mut editor, RIGHT, (0.0, 1500.0), true);
    let edited = editor.layout();

    editor.reset();

    assert_eq!(editor.layout(), on_screen);
    assert!(!editor.has_edits());
    editor.undo();
    assert_eq!(editor.layout(), edited);
    editor.redo();
    assert_eq!(editor.layout(), on_screen);
}

/// The screen as another program or a kept layout left it, not as it was at the start.
#[test]
fn reset_shows_the_layout_read_last() {
    let mut editor = two();
    editor.edit(TURN);
    let now = vec![on("eDP-1", 0, 1080), on("DP-1", 0, 0)];
    editor.follow(now.clone());
    assert!(editor.has_edits());
    editor.reset();
    assert_eq!(editor.monitors, now);

    editor.edit(TURN);
    let kept = editor.layout();
    editor.accept();
    assert!(!editor.has_edits());
    editor.edit(Edit::Primary(true));
    editor.reset();
    assert_eq!(editor.layout(), kept);
}

#[test]
fn the_mark_of_edits_kept_goes_with_a_reset_and_comes_back_with_its_undo() {
    let mut editor = two();
    editor.edit(TURN);
    editor.follow(vec![on("eDP-1", 0, 0)]);
    assert_eq!(editor.carried().len(), 1);
    editor.reset();
    // A new edit is not one that was kept.
    editor.edit(TURN);
    assert!(editor.carried().is_empty());
    editor.undo();
    editor.undo();
    assert_eq!(editor.carried().len(), 1);
}

/// As every change event brings, those of a trial that was taken back too.
#[test]
fn a_reading_that_says_nothing_new_leaves_the_steps_and_a_drag_alone() {
    // Off 0,0, where a new reading would have moved it.
    let monitors = vec![on("eDP-1", 100, 0), on("DP-1", 2020, 0)];
    let mut editor = editor(monitors.clone());
    editor.edit(Edit::Primary(true));
    editor.edit(Edit::Primary(false));
    editor.edit(Edit::Primary(true));
    editor.undo();
    editor.undo();
    let shown = editor.monitors.clone();

    assert!(!editor.follow(monitors.clone()).is_news());

    assert_eq!(editor.monitors, shown);
    assert!(editor.can_undo() && editor.can_redo());

    hold(&mut editor, (3000.0, 500.0), (-3800.0, 0.0), true);
    editor.follow(monitors);
    assert!(editor.drag.is_some());
    editor.update(Input::Release);
    assert_eq!(positions(&editor), [(1920, 0), (0, 0)]);
    editor.undo();
    assert_eq!(editor.monitors, shown);
}

#[test]
fn the_steps_start_anew_when_the_ground_changes() {
    let turned_right = {
        let mut monitor = on("DP-1", 1920, 0);
        let OutputConfig::Enabled(settings) = &mut monitor.config else {
            unreachable!()
        };
        settings.rotation = Rotation::Right;
        monitor
    };
    let other_modes = Monitor {
        modes: vec![Mode {
            width: 1280,
            height: 720,
            refresh: None,
            interlaced: false,
        }],
        ..on("DP-1", 1920, 0)
    };
    let left = on("eDP-1", 0, 0);
    for (what, now) in [
        ("a monitor gone", vec![left.clone()]),
        ("other modes", vec![left.clone(), other_modes]),
        ("another layout", vec![left.clone(), turned_right]),
        (
            "a monitor new",
            vec![left, on("DP-1", 1920, 0), on("DP-2", 3840, 0)],
        ),
    ] {
        let mut editor = two();
        editor.edit(Edit::Select(1));
        editor.edit(TURN);
        editor.edit(Edit::Primary(true));
        editor.undo();
        // A drag under way is of the ground from before as well.
        hold(&mut editor, (960.0, 540.0), (0.0, 1500.0), false);

        editor.follow(now);

        let after = editor.monitors.clone();
        assert!(!editor.can_undo() && !editor.can_redo(), "{what}");
        editor.undo();
        editor.redo();
        editor.update(Input::Release);
        // Nor does a click later end the drag from before.
        let at = on_canvas(&editor, (960.0, 540.0));
        editor.update(Input::Press { at, canvas: CANVAS });
        editor.update(Input::Release);
        assert_eq!(editor.monitors, after, "{what}");
        assert!(!editor.can_undo(), "{what}");
    }
}

#[test]
fn a_layout_taken_as_shown_starts_the_steps_anew() {
    let mut editor = two();
    editor.edit(TURN);
    editor.edit(Edit::Primary(true));
    editor.undo();
    editor.accept();
    assert!(!editor.can_undo() && !editor.can_redo());
}
