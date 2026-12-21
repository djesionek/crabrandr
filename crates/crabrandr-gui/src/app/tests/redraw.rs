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

    // The panel's column, its row of outputs: the second, then the first again.
    for path in [[3, 0, 1], [3, 0, 0]] {
        click(&mut app, &path);
        surface.present(app.view());
        let left = surface.leftovers(app.view());
        assert_eq!(left, 0, "after selecting {path:?}");
    }
}
