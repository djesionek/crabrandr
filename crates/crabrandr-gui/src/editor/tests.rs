use crabrandr_core::{
    backend::fake::FakeDisplay,
    model::{Connection, EdidHash, Mode, Output, RequestedMode, Rotation, Scale},
};
use iced::{Color, Font, Pixels, widget::canvas::Program as _};
use iced_core::{
    layout::Limits,
    renderer::{Headless, Style},
    widget::Tree,
};

use super::*;
use crate::session::tests::harness;

const CANVAS: (f64, f64) = (800.0, 500.0);

fn settings(x: i32, y: i32, width: u32, height: u32) -> OutputSettings {
    OutputSettings {
        mode: RequestedMode {
            width,
            height,
            refresh: None,
            interlaced: false,
        },
        position: Position { x, y },
        rotation: Default::default(),
        reflection: Default::default(),
        scale: Default::default(),
        primary: false,
    }
}

fn monitor(connector: &str, config: OutputConfig) -> Monitor {
    let id = connector
        .bytes()
        .fold(0u128, |id, byte| id << 8 | u128::from(byte));
    Monitor {
        connector: ConnectorName::new(connector),
        monitor: MonitorId::Edid(EdidHash::from_hex(&format!("{id:064x}")).unwrap()),
        config,
        modes: Vec::new(),
        preferred_mode: None,
        capabilities: None,
    }
}

fn on(connector: &str, x: i32, y: i32) -> Monitor {
    monitor(connector, OutputConfig::Enabled(settings(x, y, 1920, 1080)))
}

fn editor(monitors: impl IntoIterator<Item = Monitor>) -> Editor {
    let mut editor = Editor::default();
    editor.load(monitors.into_iter().collect());
    editor
}

/// A panel with a monitor to its right.
fn two() -> Editor {
    editor([on("eDP-1", 0, 0), on("DP-1", 1920, 0)])
}

fn positions(editor: &Editor) -> Vec<(i32, i32)> {
    editor
        .monitors
        .iter()
        .filter_map(|m| m.config.settings())
        .map(|s| (s.position.x, s.position.y))
        .collect()
}

/// Where the screen point is on the canvas as it is now.
fn on_canvas(editor: &Editor, point: (f64, f64)) -> (f64, f64) {
    Viewport::fit(&editor.placed().1, CANVAS).point_to_canvas(point)
}

/// Takes the output at the screen point `from` and moves the pointer by `by` screen
/// pixels, without letting go.
fn hold(editor: &mut Editor, from: (f64, f64), by: (f64, f64), snap: bool) {
    let at = on_canvas(editor, from);
    let to = on_canvas(editor, (from.0 + by.0, from.1 + by.1));
    editor.update(Input::Press { at, canvas: CANVAS });
    editor.update(Input::Move { at: to, snap });
}

fn drag(editor: &mut Editor, from: (f64, f64), by: (f64, f64), snap: bool) {
    hold(editor, from, by, snap);
    editor.update(Input::Release);
}

/// A point on the right monitor of [`two`].
const RIGHT: (f64, f64) = (2880.0, 540.0);

#[test]
fn what_is_connected_is_read_from_the_display_and_dragging_applies_nothing() {
    let mut harness = harness();
    let mode = Mode {
        width: 1920,
        height: 1080,
        refresh: None,
        interlaced: false,
    };
    let output = |name: &str, connection, current| Output {
        connector: ConnectorName::new(name),
        connection,
        modes: vec![mode],
        preferred_mode: Some(mode),
        current,
        edid: None,
    };
    let display = FakeDisplay::new([
        output(
            "DP-1",
            Connection::Connected,
            OutputConfig::Enabled(settings(100, 0, 1920, 1080)),
        ),
        output("DP-2", Connection::Connected, OutputConfig::Disabled),
        output("HDMI-1", Connection::Disconnected, OutputConfig::Disabled),
    ]);
    let backend = display.clone();
    harness.session.connect = Box::new(move || Ok(Box::new(backend.backend())));

    let monitors = read(&harness.session).unwrap();

    let names: Vec<_> = monitors.iter().map(|m| m.connector.as_str()).collect();
    assert_eq!(names, ["DP-1", "DP-2"]);
    let mut editor = editor(monitors);
    // Shown as it is: nothing is moved until the user drags.
    assert_eq!(positions(&editor), [(100, 0)]);
    // Said by the output's button, not by a note.
    assert!(editor.notes().is_empty());
    assert_eq!(editor.layout().outputs.len(), 2);

    drag(&mut editor, (1000.0, 500.0), (500.0, 500.0), true);
    assert_eq!(positions(&editor), [(0, 0)]);
    assert!(display.applied().is_empty());
}

#[test]
fn outputs_are_drawn_to_scale_with_name_and_resolution() {
    let small = monitor("DP-1", OutputConfig::Enabled(settings(1920, 0, 640, 480)));
    let scene = editor([on("eDP-1", 0, 0), small]).scene(CANVAS);
    let [large, small] = &scene.boxes[..] else {
        panic!("{scene:?}");
    };
    assert!((large.area.width / small.area.width - 3.0).abs() < 1e-3);
    assert!((large.area.height / small.area.height - 2.25).abs() < 1e-3);
    assert!((small.area.x - large.area.x - large.area.width).abs() < 1e-3);
    let labels: Vec<_> = scene.labels.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(labels, ["eDP-1\n1920x1080", "DP-1\n640x480"]);
    assert_eq!(scene.labels[0].0, large.area);
    assert!(scene.overlaps.is_empty() && scene.gaps.is_empty());
}

#[test]
fn rotated_and_scaled_outputs_are_drawn_as_the_screen_they_cover() {
    let turned = OutputSettings {
        rotation: Rotation::Left,
        ..settings(0, 0, 1920, 1080)
    };
    let scaled = OutputSettings {
        scale: Scale::uniform(2.0).unwrap(),
        ..settings(1080, 0, 1920, 1080)
    };
    let scene = editor([
        monitor("DP-1", OutputConfig::Enabled(turned)),
        monitor("HDMI-1", OutputConfig::Enabled(scaled)),
    ])
    .scene(CANVAS);
    let labels: Vec<_> = scene.labels.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(
        labels,
        [
            "DP-1\n1920x1080 as 1080x1920",
            "HDMI-1\n1920x1080 as 3840x2160"
        ]
    );
    let turned = scene.labels[0].0;
    assert!((turned.height / turned.width - 16.0 / 9.0).abs() < 1e-3);
    assert!((scene.labels[1].0.width / turned.width - 3840.0 / 1080.0).abs() < 1e-3);
}

#[test]
fn mirrored_outputs_share_a_label_and_are_not_flagged() {
    let editor = editor([on("eDP-1", 0, 0), on("DP-1", 0, 0)]);
    let scene = editor.scene(CANVAS);
    assert_eq!(scene.labels.len(), 1);
    assert_eq!(scene.labels[0].1, "eDP-1, DP-1\n1920x1080");
    assert!(scene.boxes.iter().all(|shape| !shape.flagged));
    assert!(scene.overlaps.is_empty() && scene.gaps.is_empty());
    assert_eq!(editor.notes(), ["Mirrored: eDP-1 and DP-1"]);
}

#[test]
fn an_overlap_is_shown() {
    let editor = editor([on("eDP-1", 0, 0), on("DP-1", 1820, 80)]);
    let scene = editor.scene(CANVAS);
    assert_eq!(scene.overlaps.len(), 1);
    assert!((scene.overlaps[0].width / scene.boxes[0].area.width - 100.0 / 1920.0).abs() < 1e-3);
    assert!(scene.boxes.iter().all(|shape| shape.flagged));
    assert_eq!(
        editor.notes(),
        ["Overlap: eDP-1 and DP-1 share 100x1000 pixels"]
    );
}

#[test]
fn a_gap_is_shown() {
    for (x, y, how) in [
        (2000, 0, "are 80 pixels apart across"),
        (0, 1100, "are 20 pixels apart down"),
        (2000, 1100, "are 80 pixels apart across and 20 down"),
        (1920, 1080, "touch at a corner only"),
    ] {
        let editor = editor([on("eDP-1", 0, 0), on("DP-1", x, y)]);
        let scene = editor.scene(CANVAS);
        assert_eq!(scene.gaps.len(), 1, "{how}");
        assert!(scene.boxes.iter().all(|shape| shape.flagged));
        assert_eq!(editor.notes(), [format!("Gap: eDP-1 and DP-1 {how}")]);
    }
}

#[test]
fn a_dragged_output_snaps_and_the_layout_starts_at_0_0_again() {
    // To the left of the panel, roughly: it lands against it, and both move right.
    let mut editor = two();
    hold(&mut editor, RIGHT, (-3800.0, 30.0), true);
    assert_eq!(positions(&editor), [(0, 0), (-1920, 0)]);
    editor.update(Input::Release);
    assert_eq!(positions(&editor), [(1920, 0), (0, 0)]);
    assert!(editor.notes().is_empty());

    // Above, left edges flush.
    let mut editor = two();
    drag(&mut editor, RIGHT, (-1870.0, -1120.0), true);
    assert_eq!(positions(&editor), [(0, 1080), (0, 0)]);

    // Onto the panel: mirrored.
    let mut editor = two();
    drag(&mut editor, RIGHT, (-1880.0, 40.0), true);
    assert_eq!(positions(&editor), [(0, 0), (0, 0)]);
}

#[test]
fn without_snapping_an_output_stays_where_it_is_put_and_problems_show() {
    let mut editor = two();
    drag(&mut editor, RIGHT, (50.0, 30.0), false);
    let [a, b] = positions(&editor)[..] else {
        panic!()
    };
    assert_eq!(a, (0, 0));
    assert!((b.0 - 1970).abs() <= 1 && (b.1 - 30).abs() <= 1, "{b:?}");
    assert_eq!(editor.scene(CANVAS).gaps.len(), 1);

    let mut editor = two();
    hold(&mut editor, RIGHT, (-50.0, 0.0), false);
    // Shown while still being dragged.
    assert_eq!(editor.scene(CANVAS).overlaps.len(), 1);
}

#[test]
fn the_canvas_keeps_its_scale_until_the_drag_ends() {
    let mut editor = two();
    let left = editor.scene(CANVAS).labels[0].0;
    hold(&mut editor, RIGHT, (0.0, 2000.0), false);
    let during = editor.scene(CANVAS);
    assert_eq!(during.labels[0].0, left);
    assert!(!during.boxes[0].dragged && during.boxes[1].dragged);
    editor.update(Input::Release);
    let after = editor.scene(CANVAS);
    assert_ne!(after.labels[0].0, left);
    assert!(after.boxes.iter().all(|shape| !shape.dragged));
}

#[test]
fn the_dragged_output_is_drawn_on_top_of_a_smaller_one() {
    let small = monitor("DP-1", OutputConfig::Enabled(settings(1920, 0, 640, 480)));
    let mut editor = editor([on("eDP-1", 0, 0), small]);
    hold(&mut editor, (100.0, 100.0), (500.0, 0.0), false);
    let scene = editor.scene(CANVAS);
    assert!(scene.boxes[1].dragged, "{:?}", scene.boxes);
}

#[test]
fn a_click_or_a_press_beside_the_outputs_moves_nothing() {
    // Near enough to snap if it counted as a drag, and not starting at 0,0.
    let mut editor = editor([on("eDP-1", 100, 0), on("DP-1", 2070, 0)]);
    let at = on_canvas(&editor, (3000.0, 500.0));
    editor.update(Input::Press { at, canvas: CANVAS });
    let jitter = (at.0 + 2.0, at.1 + 1.0);
    editor.update(Input::Move {
        at: jitter,
        snap: true,
    });
    editor.update(Input::Release);
    assert_eq!(positions(&editor), [(100, 0), (2070, 0)]);

    drag(&mut editor, (1000.0, 3000.0), (500.0, -500.0), true);
    assert_eq!(positions(&editor), [(100, 0), (2070, 0)]);
}

#[test]
fn a_single_output_dragged_stays_at_0_0() {
    let mut editor = editor([on("eDP-1", 0, 0)]);
    drag(&mut editor, (100.0, 100.0), (700.0, -300.0), true);
    assert_eq!(positions(&editor), [(0, 0)]);
}

#[test]
fn a_press_ends_a_drag_whose_release_never_came() {
    let mut editor = two();
    hold(&mut editor, RIGHT, (-3800.0, 0.0), true);
    editor.update(Input::Press {
        at: (0.0, 0.0),
        canvas: CANVAS,
    });
    assert_eq!(positions(&editor), [(1920, 0), (0, 0)]);
}

#[test]
fn a_drag_changes_only_the_positions_in_the_layout() {
    let off = monitor("DP-2", OutputConfig::Disabled);
    let mut editor = editor([on("eDP-1", 0, 0), on("DP-1", 1920, 0), off.clone()]);
    let mut expected = editor.layout();
    drag(&mut editor, RIGHT, (-1920.0, 1080.0), true);
    expected.outputs.insert(
        on("DP-1", 0, 0).monitor,
        OutputConfig::Enabled(settings(0, 1080, 1920, 1080)),
    );
    assert_eq!(editor.layout(), expected);
    assert_eq!(
        editor.layout().outputs[&off.monitor],
        OutputConfig::Disabled
    );
}

#[test]
fn a_drag_stops_at_what_randr_can_address() {
    let mut editor = two();
    let at = on_canvas(&editor, RIGHT);
    editor.update(Input::Press { at, canvas: CANVAS });
    editor.update(Input::Move {
        at: (1e9, 1e9),
        snap: true,
    });
    assert_eq!(positions(&editor)[1], (32767, 32767));
}

#[test]
fn shifting_back_to_0_0_keeps_within_what_randr_can_address() {
    let mut editor = two();
    // The left one far away to the left: the right one is shifted by as much.
    let at = on_canvas(&editor, (960.0, 540.0));
    editor.update(Input::Press { at, canvas: CANVAS });
    editor.update(Input::Move {
        at: (-1e9, at.1),
        snap: false,
    });
    editor.update(Input::Release);
    let [a, b] = positions(&editor)[..] else {
        panic!()
    };
    assert_eq!((a.0, b.0), (0, 32767));
}

#[test]
fn dragging_one_output_far_away_twice_leaves_the_others_as_they_were() {
    let mut editor = editor([on("A", 0, 0), on("B", 1920, 0), on("C", 3840, 0)]);
    for _ in 0..2 {
        let a = positions(&editor)[0];
        let at = on_canvas(&editor, (f64::from(a.0) + 960.0, f64::from(a.1) + 540.0));
        editor.update(Input::Press { at, canvas: CANVAS });
        editor.update(Input::Move {
            at: (-1500.0, at.1),
            snap: false,
        });
        editor.update(Input::Release);
        let [a, b, c] = positions(&editor)[..] else {
            panic!()
        };
        assert_eq!(
            (a.0, c.0 - b.0, c.1 - b.1),
            (0, 1920, 0),
            "{a:?} {b:?} {c:?}"
        );
        assert!(c.0 <= 32767);
    }
}

/// xorshift64: the same layouts and drags on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn between(&mut self, from: i64, to: i64) -> i64 {
        from + self.below((to - from + 1) as u64) as i64
    }
}

/// One to five outputs, some off, in a layout that starts at 0,0: near each other, so that
/// they overlap and mirror often, or as far apart as positions go.
fn random_monitors(random: &mut Random) -> Vec<Monitor> {
    let far = random.below(4) == 0;
    let mut monitors: Vec<Monitor> = (0..random.between(1, 5))
        .map(|i| {
            let (w, h) = [(1920, 1080), (1280, 1024), (3840, 2160)][random.below(3) as usize];
            let place = |random: &mut Random| {
                let v = if far {
                    [0, 1920, 30000, 32767][random.below(4) as usize]
                } else {
                    random.between(0, 4) * 960
                };
                v as i32
            };
            let config = if i > 0 && random.below(6) == 0 {
                OutputConfig::Disabled
            } else {
                OutputConfig::Enabled(settings(place(random), place(random), w, h))
            };
            monitor(&format!("DP-{i}"), config)
        })
        .collect();
    let (x, y) = origin(&editor(monitors.clone()).placed().1);
    for monitor in &mut monitors {
        if let OutputConfig::Enabled(settings) = &mut monitor.config {
            settings.position.x -= x as i32;
            settings.position.y -= y as i32;
        }
    }
    monitors
}

/// Anywhere on or around the canvas, now and then very far out.
fn random_pointer(random: &mut Random) -> (f64, f64) {
    let far = if random.below(5) == 0 { 1000 } else { 1 };
    (
        (random.between(-1600, 2400) * far) as f64,
        (random.between(-1000, 1500) * far) as f64,
    )
}

/// A screen point inside one of the outputs, whichever is seen there.
fn random_grab(random: &mut Random, rects: &[Rect]) -> (f64, f64) {
    let r = rects[random.below(rects.len() as u64) as usize];
    (
        (r.x + random.between(0, r.w - 1)) as f64 + 0.5,
        (r.y + random.between(0, r.h - 1)) as f64 + 0.5,
    )
}

/// Every pair sharing screen pixels is named under the canvas.
fn assert_no_unreported_overlap(editor: &Editor) {
    let (monitors, rects) = editor.placed();
    let notes = editor.notes();
    for a in 0..rects.len() {
        for b in a + 1..rects.len() {
            let Some(area) = rects[a].intersection(rects[b]) else {
                continue;
            };
            let name = |i: usize| &editor.monitors[monitors[i]].connector;
            let note = if rects[a] == rects[b] {
                format!("Mirrored: {} and {}", name(a), name(b))
            } else {
                format!(
                    "Overlap: {} and {} share {}x{} pixels",
                    name(a),
                    name(b),
                    area.w,
                    area.h
                )
            };
            assert!(notes.contains(&note), "{note} not in {notes:?}");
        }
    }
}

/// Every monitor but the dragged one keeps all its settings, and they all move by the same
/// amount.
fn assert_only_moved_together(before: &[Monitor], after: &[Monitor], dragged: usize) {
    let mut shift = None;
    for (i, (was, is)) in before.iter().zip(after).enumerate() {
        let (Some(was_on), Some(is_on)) = (was.config.settings(), is.config.settings()) else {
            assert_eq!(was, is);
            continue;
        };
        let mut unmoved = *is_on;
        unmoved.position = was_on.position;
        assert_eq!(&unmoved, was_on);
        if i != dragged {
            let by = (
                is_on.position.x - was_on.position.x,
                is_on.position.y - was_on.position.y,
            );
            assert_eq!(*shift.get_or_insert(by), by, "{before:?} {after:?}");
        }
    }
}

/// Drags the monitor back to where it was among the others, if any of it can be seen.
fn drag_back(editor: &mut Editor, before: &[Monitor], dragged: usize) -> bool {
    let (monitors, rects) = editor.placed();
    let i = monitors.iter().position(|&m| m == dragged).unwrap();
    let r = rects[i];
    let grab = (1..8)
        .flat_map(|x| (1..8).map(move |y| (r.x + r.w * x / 8, r.y + r.h * y / 8)))
        // Between pixels, so that rounding cannot carry the point onto an edge.
        .map(|(x, y)| (x as f64 + 0.5, y as f64 + 0.5))
        .find(|&point| hit(&rects, point) == Some(i));
    let Some(grab) = grab else { return false };
    let was = |m: usize| before[m].config.settings().unwrap().position;
    // Where it has to go, measured from any other output.
    let to = monitors.iter().position(|&m| m != dragged).map(|j| {
        let other = monitors[j];
        (
            rects[j].x + i64::from(was(dragged).x - was(other).x),
            rects[j].y + i64::from(was(dragged).y - was(other).y),
        )
    });
    let Some(to) = to else { return false };
    let at = on_canvas(editor, grab);
    let target = on_canvas(
        editor,
        (grab.0 + (to.0 - r.x) as f64, grab.1 + (to.1 - r.y) as f64),
    );
    editor.update(Input::Press { at, canvas: CANVAS });
    // Far off first, so that a short way back still counts as a drag.
    for at in [(at.0 + 100.0, at.1), target] {
        editor.update(Input::Move { at, snap: false });
    }
    editor.update(Input::Release);
    true
}

#[test]
fn random_drags_move_only_the_dragged_output_and_hide_no_overlap() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let mut returned = 0;
    for _ in 0..2000 {
        let mut kept = editor(random_monitors(&mut random));
        for _ in 0..6 {
            let before = kept.monitors.clone();
            let grab = random_grab(&mut random, &kept.placed().1);
            let at = on_canvas(&kept, grab);

            // There and back in one drag.
            let mut there = editor(before.clone());
            there.update(Input::Press { at, canvas: CANVAS });
            for to in [random_pointer(&mut random), at] {
                there.update(Input::Move {
                    at: to,
                    snap: false,
                });
            }
            there.update(Input::Release);
            assert_eq!(there.monitors, before);

            kept.update(Input::Press { at, canvas: CANVAS });
            let dragged = kept.drag.unwrap().monitor;
            let snap = random.below(2) == 0;
            for _ in 0..random.between(1, 3) {
                let at = random_pointer(&mut random);
                kept.update(Input::Move { at, snap });
                assert_only_moved_together(&before, &kept.monitors, dragged);
                assert_no_unreported_overlap(&kept);
            }
            kept.update(Input::Release);
            assert_only_moved_together(&before, &kept.monitors, dragged);
            assert_no_unreported_overlap(&kept);
            // `Position` holds integers; they also have to be ones RandR takes.
            let after = positions(&kept);
            assert!(
                after
                    .iter()
                    .all(|&(x, y)| (0..=32767).contains(&x) && (0..=32767).contains(&y)),
                "{after:?}"
            );
            assert_eq!(origin(&kept.placed().1), (0, 0));

            // And back in a second drag, on the refitted canvas.
            let mut back = editor(kept.monitors.clone());
            if drag_back(&mut back, &before, dragged) {
                assert_eq!(back.monitors, before);
                returned += 1;
            }
        }
    }
    assert!(returned > 5000, "{returned}");
}

const BOUNDS: Rectangle = Rectangle {
    x: 16.0,
    y: 40.0,
    width: 800.0,
    height: 500.0,
};

/// What the canvas sends for an event with the pointer at this window position.
fn sent(editor: &Editor, held: &mut Held, event: &canvas::Event, at: (f32, f32)) -> Option<Input> {
    let cursor = mouse::Cursor::Available(Point::new(at.0, at.1));
    let action = Canvas(editor).update(held, event, BOUNDS, cursor)?;
    action.into_inner().0
}

#[test]
fn the_canvas_turns_the_pointer_into_inputs() {
    let pressed = canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let moved = canvas::Event::Mouse(mouse::Event::CursorMoved {
        position: Point::ORIGIN,
    });
    let released = canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    let shift = |modifiers| canvas::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers));
    let mut held = Held::default();
    let mut editor = two();

    assert_eq!(sent(&editor, &mut held, &moved, (100.0, 100.0)), None);
    assert_eq!(sent(&editor, &mut held, &released, (100.0, 100.0)), None);
    assert_eq!(sent(&editor, &mut held, &pressed, (5.0, 5.0)), None);
    let press = sent(&editor, &mut held, &pressed, (516.0, 290.0)).unwrap();
    assert_eq!(
        press,
        Input::Press {
            at: (500.0, 250.0),
            canvas: CANVAS
        }
    );
    editor.update(press);
    assert!(editor.drag.is_some(), "the right output is there");

    // Outside the canvas the drag goes on.
    assert_eq!(
        sent(&editor, &mut held, &moved, (6.0, 30.0)),
        Some(Input::Move {
            at: (-10.0, -10.0),
            snap: true
        })
    );
    sent(
        &editor,
        &mut held,
        &shift(keyboard::Modifiers::SHIFT),
        (6.0, 30.0),
    );
    assert_eq!(
        sent(&editor, &mut held, &moved, (26.0, 50.0)),
        Some(Input::Move {
            at: (10.0, 10.0),
            snap: false
        })
    );
    sent(
        &editor,
        &mut held,
        &shift(keyboard::Modifiers::empty()),
        (6.0, 30.0),
    );
    assert!(matches!(
        sent(&editor, &mut held, &moved, (26.0, 50.0)),
        Some(Input::Move { snap: true, .. })
    ));
    assert_eq!(
        sent(&editor, &mut held, &released, (900.0, 900.0)),
        Some(Input::Release)
    );
}

#[test]
fn the_pointer_shows_what_can_be_dragged() {
    let mut editor = two();
    let held = Held::default();
    let shape = |editor: &Editor, at: (f64, f64)| {
        let at = Point::new(BOUNDS.x + at.0 as f32, BOUNDS.y + at.1 as f32);
        Canvas(editor).mouse_interaction(&held, BOUNDS, mouse::Cursor::Available(at))
    };
    let at = on_canvas(&editor, RIGHT);
    assert_eq!(shape(&editor, at), mouse::Interaction::Grab);
    assert_eq!(shape(&editor, (2.0, 2.0)), mouse::Interaction::default());
    editor.update(Input::Press { at, canvas: CANVAS });
    assert_eq!(shape(&editor, at), mouse::Interaction::Grabbing);
}

/// The canvas's labels use the default font, which finds nothing on a machine without system
/// fonts: makes that the bundled one.
pub(crate) fn use_the_bundled_font() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut fonts = iced_graphics::text::font_system().write().unwrap();
        fonts.raw().db_mut().set_sans_serif_family("Fira Sans");
    });
}

/// The canvas as the window would draw it, without a window: RGBA rows.
fn pixels(editor: &Editor) -> Vec<u8> {
    pixels_at(editor, CANVAS, 1.0)
}

/// [`pixels`] of a canvas of this size in a window at this scale.
pub(crate) fn pixels_at(editor: &Editor, canvas: (f64, f64), scale: f32) -> Vec<u8> {
    let size = iced::Size::new(canvas.0 as f32, canvas.1 as f32);
    use_the_bundled_font();
    let mut renderer = iced::Renderer::new(Font::DEFAULT, Pixels(16.0));
    let mut view = editor.view();
    let mut tree = Tree::new(view.as_widget());
    let limits = Limits::new(iced::Size::ZERO, size);
    let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
    view.as_widget().draw(
        &tree,
        &mut renderer,
        &Theme::Light,
        &Style {
            text_color: Color::BLACK,
        },
        iced_core::Layout::new(&node),
        mouse::Cursor::Unavailable,
        &Rectangle::with_size(size),
    );
    let size = iced::Size::new((size.width * scale) as u32, (size.height * scale) as u32);
    renderer.screenshot(size, scale, Color::WHITE)
}

fn pixel(image: &[u8], (x, y): (f32, f32)) -> [u8; 3] {
    let at = (y as usize * CANVAS.0 as usize + x as usize) * 4;
    [image[at], image[at + 1], image[at + 2]]
}

fn reddish(pixel: &[u8]) -> bool {
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]];
    r > g.saturating_add(40) && r > b.saturating_add(40)
}

#[test]
fn the_outputs_and_their_names_are_drawn() {
    let named = |name: &str| editor([on(name, 0, 0)]);
    let editor = named("eDP-1");
    let area = editor.scene(CANVAS).boxes[0].area;
    let image = pixels(&editor);
    // Filled inside, the background beside it.
    assert_ne!(pixel(&image, (area.x + 5.0, area.y + 5.0)), [255; 3]);
    assert_eq!(pixel(&image, (area.x - 5.0, area.y + 5.0)), [255; 3]);
    // Another name makes another picture.
    assert!(image != pixels(&named("HDMI-9")), "no name was drawn");
}

#[test]
fn overlaps_and_gaps_are_drawn_in_red() {
    let overlap = editor([on("eDP-1", 0, 0), on("DP-1", 960, 0)]);
    let shared = overlap.scene(CANVAS).overlaps[0];
    let inside = (shared.x + 5.0, shared.y + 5.0);
    assert!(reddish(&pixel(&pixels(&overlap), inside)));

    let gap = editor([on("eDP-1", 0, 0), on("DP-1", 2400, 0)]);
    let (from, to) = gap.scene(CANVAS).gaps[0];
    let middle = ((from.x + to.x) / 2.0, from.y);
    assert!(reddish(&pixel(&pixels(&gap), middle)));

    assert!(!pixels(&two()).chunks(4).any(reddish));
}

mod settings;
mod steps;

mod following;

/// Two lines, or three as with a rotated output or edits kept, from tiny to large.
#[test]
fn the_primary_mark_stays_inside_its_output_and_covers_no_line_of_the_label() {
    for lines in [2usize, 3] {
        let mut sizes = std::collections::BTreeSet::new();
        for (width, height) in (10..400).flat_map(|n| [(60, n), (n, 300), (n, n)]) {
            let size = Size::new(width as f32, height as f32);
            let area = Rectangle::new(Point::new(50.0, 50.0), size);
            // The name and the smaller lines below it, as high as the usual sizes make them.
            let name = (area.height / 6.0).clamp(10.0, 17.0);
            let small = (name - 3.0).max(10.0);
            let label = (name + small * (lines - 1) as f32) * 1.35;
            let top = area.center_y() - label / 2.0;
            let Some(Badge { area: badge, .. }) = badge(area, label) else {
                sizes.insert(None);
                continue;
            };
            sizes.insert(Some(badge.width as u32));
            assert!(
                badge.x >= area.x
                    && badge.y >= area.y
                    && badge.x + badge.width <= area.x + area.width
                    && badge.y + badge.height <= top,
                "{lines} lines, {size:?}: {badge:?}, label from {top}"
            );
        }
        // Left out, smaller and as usual.
        assert_eq!(
            sizes.into_iter().collect::<Vec<_>>(),
            [None, Some(40), Some(56)]
        );
    }
}

/// A portrait output between two others: `mode` turned by `rotation` and scaled.
fn portrait(mode: (u32, u32), scale: f64, rotation: Rotation, primary: bool) -> Editor {
    let turned = OutputSettings {
        rotation,
        scale: Scale::uniform(scale).unwrap(),
        primary,
        ..settings(2560, 0, mode.0, mode.1)
    };
    let right = 2560 + footprint(&turned).0 as i32;
    let side = |name: &str, x| monitor(name, OutputConfig::Enabled(settings(x, 0, 2560, 1440)));
    editor([
        side("eDP-1", 0),
        monitor("DisplayPort-1", OutputConfig::Enabled(turned)),
        side("HDMI-1", right),
    ])
}

/// The window's scales, with the canvas each leaves of the same screen pixels, and a smaller
/// window.
const SCALES: [(f32, (f64, f64)); 6] = [
    (1.0, (900.0, 500.0)),
    (1.5, (600.0, 333.0)),
    (2.0, (450.0, 250.0)),
    (1.0, (500.0, 300.0)),
    (1.5, (333.0, 200.0)),
    (2.0, (250.0, 150.0)),
];

/// Modes that all cover 1440x2560 of the screen, or 1080x1920.
const SAME_BOX: [[((u32, u32), f64); 2]; 2] = [
    [((2560, 1440), 1.0), ((5120, 2880), 0.5)],
    [((1920, 1080), 1.0), ((1280, 720), 1.5)],
];

/// A portrait output named `name` under two others, which stay where they are on the canvas
/// however the name is written.
fn named(name: &str, mirrored: bool, rotation: Rotation) -> Editor {
    let turned = OutputSettings {
        rotation,
        primary: true,
        ..settings(0, 0, 2560, 1440)
    };
    let side = |name: &str, x| monitor(name, OutputConfig::Enabled(settings(x, 0, 2560, 1440)));
    let mut monitors = vec![
        monitor(name, OutputConfig::Enabled(turned)),
        side("HDMI-1", 1440),
    ];
    if mirrored {
        monitors.push(monitor("DisplayPort-2", OutputConfig::Enabled(turned)));
    }
    editor(monitors)
}

#[test]
fn the_text_of_a_portrait_output_stays_inside_its_box() {
    // Every pixel of an output's label and mark, found by drawing the scene with and
    // without them, is in its box and clear of the edges.
    // The smaller mark keeps 2 from the edge, and its outline is smoothed over a pixel.
    const CLEAR: f32 = label::PADDING / 2.0 - 0.5;
    let mut written = 0;
    for (scale, (width, height)) in SCALES {
        // From this window down to half of it, so that the boxes pass through many widths.
        for step in 0..8 {
            let less = 1.0 - f64::from(step) / 14.0;
            let canvas = ((width * less).floor(), (height * less).floor());
            for (name, mirrored) in [
                ("DisplayPort-1", false),
                ("DisplayPort-1-1", false),
                ("DisplayPort-1", true),
            ] {
                let rotation = [Rotation::Left, Rotation::Right][step as usize % 2];
                let editor = named(name, mirrored, rotation);
                let area = editor.scene(canvas).labels[0].0;
                assert!(area.height > area.width);
                let with = pixels_at(&editor, canvas, scale);
                UNWRITTEN.set(Some(0));
                let without = pixels_at(&editor, canvas, scale);
                UNWRITTEN.set(None);
                let inner = inset(area, CLEAR);
                let across = (canvas.0 as f32 * scale) as usize;
                for (i, (a, b)) in with.chunks(4).zip(without.chunks(4)).enumerate() {
                    if a == b {
                        continue;
                    }
                    let x = ((i % across) as f32 + 0.5) / scale;
                    let y = ((i / across) as f32 + 0.5) / scale;
                    assert!(
                        inner.contains(Point::new(x, y)),
                        "{name}, mirrored {mirrored}, at {scale} on {canvas:?}: text at \
                         {x},{y}, not inside {inner:?} of {area:?}"
                    );
                    written += 1;
                }
            }
        }
    }
    assert!(written > 0, "the two never differ: no text was compared");
}

#[test]
fn an_output_too_small_for_its_name_has_no_primary_mark() {
    let canvas = (450.0, 250.0);
    let primary = portrait((2560, 1440), 1.0, Rotation::Left, true);
    let other = portrait((2560, 1440), 1.0, Rotation::Left, false);
    let (area, content) = primary.scene(canvas).labels.remove(1);
    assert!(fitted(area, &content).is_empty(), "the name fits {area:?}");
    assert!(
        badge(area, 0.0).is_some(),
        "no room for the mark in {area:?}"
    );
    assert_eq!(
        pixels_at(&primary, canvas, 2.0),
        pixels_at(&other, canvas, 2.0)
    );
}

#[test]
fn every_line_of_a_portrait_output_is_narrower_than_its_box() {
    use_the_bundled_font();
    let mut broken = false;
    for (_, canvas) in SCALES {
        for pair in SAME_BOX {
            let editor = portrait(pair[0].0, pair[0].1, Rotation::Left, true);
            for (area, content) in editor.scene(canvas).labels {
                let lines = fitted(area, &content);
                broken |= lines.len() > content.lines().count();
                assert!(lines.iter().all(|line| super::width(line) <= area.width));
                assert!(label::height(&lines) <= area.height);
            }
        }
    }
    assert!(broken, "no line was broken: the boxes are all wide");
}
