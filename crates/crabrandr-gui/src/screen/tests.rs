use super::*;

/// The window in pixels.
fn drawn(size: Size, scale: f32) -> (f32, f32) {
    (size.width * scale, size.height * scale)
}

const SCREENS: [(u32, u32); 6] = [
    (800, 480),
    (1024, 600),
    (1366, 768),
    (1920, 1080),
    (1080, 1920),
    (3840, 2160),
];
const SCALES: [f32; 6] = [0.5, 1.0, 1.5, 2.0, 3.0, 4.0];

#[test]
fn no_editor_window_is_larger_than_its_screen_or_too_small_to_use() {
    for screen in SCREENS {
        for asked in SCALES {
            let (size, scale) = editor(Some(screen), asked);
            let (width, height) = drawn(size, scale);
            assert!(width <= screen.0 as f32, "{screen:?} at {asked}: {width}");
            assert!(height <= screen.1 as f32, "{screen:?} at {asked}: {height}");
            assert!(scale <= asked);
            // Half a pixel for the rounding of the scale.
            assert!(size.width >= EDITOR_LEAST.width - 0.5, "{screen:?} {asked}");
            assert!(
                size.height >= EDITOR_LEAST.height - 0.5,
                "{screen:?} {asked}"
            );
        }
    }
}

#[test]
fn the_editor_keeps_the_scale_asked_for_where_it_can() {
    assert_eq!(editor(Some((1920, 1080)), 1.0), (EDITOR, 1.0));
    assert_eq!(editor(Some((3840, 2160)), 2.0), (EDITOR, 2.0));
    // Less room, the same size of text.
    assert_eq!(
        editor(Some((1920, 1080)), 1.5),
        (Size::new(1024.0, 688.0), 1.5)
    );
    assert_eq!(
        editor(Some((1920, 1080)), 2.0),
        (Size::new(956.0, 516.0), 2.0)
    );
    // Not even the least fits at 4.
    let (size, scale) = editor(Some((1920, 1080)), 4.0);
    assert_eq!(scale, 1032.0 / 480.0);
    assert_eq!(size.height, 480.0);
    assert_eq!(editor(None, 4.0), (EDITOR, 4.0));
}

#[test]
fn a_fixed_window_is_drawn_smaller_until_it_fits() {
    let popup = Size::new(420.0, 420.0);
    for screen in SCREENS {
        for asked in SCALES {
            let scale = fixed(Some(screen), popup, asked);
            let (width, height) = drawn(popup, scale);
            assert!(width <= screen.0 as f32 && height <= screen.1 as f32);
            assert!(scale <= asked);
        }
    }
    assert_eq!(fixed(Some((1920, 1080)), popup, 2.0), 2.0);
    assert_eq!(fixed(Some((1920, 1080)), popup, 4.0), 1032.0 / 420.0);
    assert_eq!(fixed(None, popup, 4.0), 4.0);
}

fn monitor(x: i32, width: i32) -> Rect {
    Rect {
        x,
        y: 0,
        width,
        height: 1080,
    }
}

#[test]
fn a_window_opens_on_the_monitor_of_the_focus_else_of_the_pointer() {
    let monitors = [monitor(0, 1366), monitor(1366, 3840)];
    let (left, right) = (Some((10, 10)), Some((2000, 10)));
    assert_eq!(pick(&monitors, right, left), Some(monitors[1]));
    assert_eq!(pick(&monitors, left, right), Some(monitors[0]));
    assert_eq!(pick(&monitors, None, right), Some(monitors[1]));
    // A focus that is on no monitor says nothing.
    assert_eq!(pick(&monitors, Some((-5, -5)), right), Some(monitors[1]));
    assert_eq!(pick(&monitors, None, None), Some(monitors[0]));
    assert_eq!(pick(&[], right, left), None);
}

#[test]
fn a_window_is_lifted_only_as_far_as_its_growth_needs() {
    let monitor = Rect {
        x: 1920,
        y: 200,
        width: 1366,
        height: 768,
    };
    let at = |y| (2000.0, y);
    // Room left below: 968 - 24 = 944.
    assert_eq!(lifted(monitor, at(300.0), 644.0), None);
    assert_eq!(lifted(monitor, at(300.0), 645.0), Some(299.0));
    assert_eq!(lifted(monitor, at(600.0), 400.0), Some(544.0));
    // Never above the monitor.
    assert_eq!(lifted(monitor, at(300.0), 900.0), Some(200.0));
    // A window that is not on that monitor is left where it is.
    assert_eq!(lifted(monitor, (100.0, 300.0), 900.0), None);
}

#[test]
fn with_the_lid_closed_the_chooser_belongs_on_a_monitor_beside_the_panel() {
    let lit = |x, internal| Monitor {
        area: monitor(x, 1000),
        internal,
    };
    let panel = lit(0, true);
    let (left, right) = (lit(1000, false), lit(2000, false));
    let on = |at: i32| Some((at + 10, 10));
    let closed = || Some(LidReading::Lid(LidState::Closed));
    let spot = |monitor: Monitor, move_there| {
        Some(Spot {
            monitor: monitor.area,
            move_there,
        })
    };
    let all = [panel, left, right];

    // The focus on the panel says nothing; the pointer does, else the first is taken.
    assert_eq!(choose(&all, on(0), on(2000), closed), spot(right, true));
    assert_eq!(choose(&all, on(0), on(0), closed), spot(left, true));
    // An empty workspace on the panel can have the focus, which nothing tells.
    assert_eq!(choose(&all, None, on(1000), closed), spot(left, true));
    assert_eq!(choose(&all, on(2000), on(0), closed), spot(right, true));

    // The lid is open, there is none, or it is not known: as the window manager does.
    for lid in [
        Some(LidReading::Lid(LidState::Open)),
        Some(LidReading::NoLid),
        None,
    ] {
        assert_eq!(choose(&all, on(0), None, || lid), spot(panel, false));
    }
    // Nowhere else to go, or not on the panel anyway: the lid is not even read.
    let unread = || panic!("the lid was read");
    assert_eq!(choose(&[panel], on(0), None, unread), spot(panel, false));
    let external = [left, right];
    assert_eq!(
        choose(&external, on(2000), None, unread),
        spot(right, false)
    );
    assert_eq!(choose(&[], None, None, unread), None);
}

#[test]
fn a_window_larger_than_its_monitor_starts_at_the_corner() {
    let monitor = monitor(1366, 800);
    assert_eq!(centred(monitor, Size::new(300.0, 101.0)), (1616.0, 489.0));
    assert_eq!(centred(monitor, Size::new(900.0, 2000.0)), (1366.0, 0.0));
}
