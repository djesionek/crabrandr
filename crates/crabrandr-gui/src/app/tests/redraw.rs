//! What is left on the screen as the window changes, frame after frame (issue #174).

use super::*;
use crate::repaint::tests::Surface;

const SIZE: iced::Size<u32> = iced::Size::new(1024, 768);

/// A panel and a larger monitor which offer different refresh rates.
fn monitors() -> Vec<Monitor> {
    let mut panel = monitor("eDP-1", 2600);
    let mut external = monitor("DP-2-3", 0);
    for (monitor, millihertz) in [(&mut panel, 60_010), (&mut external, 59_930)] {
        let rate = RefreshRate::from_millihertz(millihertz).unwrap();
        monitor.modes[0].refresh = Some(rate);
        let OutputConfig::Enabled(settings) = &mut monitor.config else {
            unreachable!();
        };
        settings.mode.refresh = Some(rate);
    }
    let OutputConfig::Enabled(settings) = &mut external.config else {
        unreachable!();
    };
    settings.position.y = 1500;
    vec![panel, external]
}

#[test]
fn a_fast_drag_leaves_nothing_behind() {
    let program = application(Err("no session".to_owned()));
    // Across and up, and level with the neighbour, where the line across the gap has no
    // height; then down past the edge of the canvas, where the labels go outside it.
    for (dx, dy) in [(60.0, -45.0), (-75.0, 0.0), (0.0, 100.0)] {
        let (mut app, _) = program.boot();
        app.update(Message::Loaded(Ok(monitors())));
        let mut surface = Surface::new(SIZE);
        surface.present(app.view());

        let bounds = canvas_bounds(&app);
        let size = (bounds.width.into(), bounds.height.into());
        let taken = app.editor().scene(size).boxes[0].area.center();
        let from = (f64::from(taken.x), f64::from(taken.y));
        app.update(Message::Canvas(Input::Press {
            at: from,
            canvas: size,
        }));
        surface.present(app.view());
        // Out and back, one frame for each position of the pointer.
        for step in [1, 2, 3, 4, 3, 2] {
            let by = f64::from(step);
            let at = (from.0 + by * dx, from.1 + by * dy);
            app.update(Message::Canvas(Input::Move { at, snap: true }));
            surface.present(app.view());
            if step == 4 {
                let left = surface.leftovers(app.view());
                assert_eq!(left, 0, "by {dx},{dy}, at the far end");
            }
        }
        app.update(Message::Canvas(Input::Release));
        surface.present(app.view());
        let left = surface.leftovers(app.view());
        assert_eq!(left, 0, "by {dx},{dy}, after letting go");
    }
}

#[test]
fn selecting_another_output_leaves_nothing_of_the_old_settings() {
    let program = application(Err("no session".to_owned()));
    let (mut app, _) = program.boot();
    app.update(Message::Loaded(Ok(monitors())));
    let mut surface = Surface::new(SIZE);
    surface.present(app.view());

    for output in ["DP-2-3", "eDP-1"] {
        click_text(&mut app, output);
        surface.present(app.view());
        let left = surface.leftovers(app.view());
        assert_eq!(left, 0, "after selecting {output}");
    }
}

/// The names are drawn over everything in their layer, so without one of its own the canvas
/// would write them over the settings.
#[test]
fn an_output_dragged_past_the_canvas_is_not_drawn_over_the_settings() {
    let program = application(Err("no session".to_owned()));
    let (mut app, _) = program.boot();
    app.update(Message::Loaded(Ok(monitors())));
    let canvas = canvas_bounds(&app);
    let sidebar = Shown::of(&app, WINDOW).part(SIDEBAR);
    let size = (canvas.width.into(), canvas.height.into());
    let boxes = app.editor().scene(size).boxes;
    let taken = boxes[0].area.center();
    let from = (f64::from(taken.x), f64::from(taken.y));
    app.update(Message::Canvas(Input::Press {
        at: from,
        canvas: size,
    }));
    let mut surface = Surface::new(SIZE);
    surface.present(app.view());
    let before = surface.part(sidebar);

    let over = f64::from(sidebar.center_x() - canvas.x);
    let snap = false;
    let at = (over, from.1);
    app.update(Message::Canvas(Input::Move { at, snap }));
    surface.present(app.view());

    assert!(surface.part(sidebar) == before, "drawn over the settings");
}
